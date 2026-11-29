//! The per-user LaunchAgent that runs `hxprobe service` on macOS.
//!
//! A job started by launchd is its own responsible process, so the Full
//! Disk Access grant of the program applies whatever app runs the MCP
//! server. The agent is an on-demand job (no `RunAtLoad`, no `KeepAlive`)
//! that the client starts with `launchctl kickstart`. The plist is written
//! and compared as text; nothing parses a plist.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::mcp::{cache, client, proto, service};

/// Label of the agent for the default cache directory; the label of any
/// other directory is this, a dot and a hash of the directory.
pub const LABEL: &str = "io.github.oleggohman.hxprobe.service";

/// `ThrottleInterval` of the agent, in seconds. launchd spawns a job no
/// sooner than this after its previous spawn, and `kickstart` blocks for
/// that wait: 10 s by default (Task 1 spike: up to 10.02 s), about 1 s with
/// the key set to 1 (Task 1b spike: at most 1.03 s; 0 is raised to 1).
pub const THROTTLE_SECS: u64 = 1;

/// `dir` as [`label`] takes it, the same for every spelling of one
/// directory: absolute, without `.`, `..` and a trailing slash, the links
/// in it resolved. The longest part that exists is resolved by the file
/// system and the rest appended as given, so a directory that is gone (as
/// for `--uninstall` after its removal) keeps the path it had when the
/// removed part is spelled as it was (same case, no link). An error is a
/// path that cannot be made absolute (an empty one).
pub fn normal_dir(dir: &Path) -> std::io::Result<PathBuf> {
    use std::path::Component;
    let abs = std::path::absolute(dir)?;
    let parts: Vec<Component> = abs.components().collect();
    let mut n = parts.len();
    let mut out = loop {
        let head: PathBuf = parts[..n].iter().collect();
        match std::fs::canonicalize(&head) {
            Ok(real) => break real,
            Err(_) if n > 1 => n -= 1,
            Err(_) => break head,
        }
    };
    for part in &parts[n..] {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            part => out.push(part),
        }
    }
    Ok(out)
}

/// The label of the agent for `cache_dir`, a path from [`normal_dir`] (as
/// is `default_dir`): [`LABEL`] for `default_dir`, otherwise [`LABEL`], a dot and the FNV-1a
/// 64 hash of the bytes of the path in 16 lowercase hex digits.
pub fn label(cache_dir: &Path, default_dir: Option<&Path>) -> String {
    if default_dir == Some(cache_dir) {
        return LABEL.to_string();
    }
    format!("{LABEL}.{:016x}", fnv1a64(cache_dir.as_os_str().as_bytes()))
}

/// FNV-1a 64 of `bytes`.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Where the plist of `label` lives: `<home>/Library/LaunchAgents/<label>.plist`.
pub fn plist_path(home: &Path, label: &str) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{label}.plist"))
}

/// The plist text of the agent `label` that runs `program` with `args` and
/// writes stdout and stderr to `log`. The same input gives the same bytes;
/// a path or argument that is not UTF-8 is an error.
pub fn plist(label: &str, program: &Path, args: &[OsString], log: &Path) -> Result<String, String> {
    let mut items = String::new();
    for arg in std::iter::once(program.as_os_str()).chain(args.iter().map(|a| a.as_os_str())) {
        items.push_str(&format!("\t\t<string>{}</string>\n", xml(utf8(arg)?)));
    }
    let log = xml(utf8(log.as_os_str())?);
    Ok(format!(
        "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
\t<key>Label</key>
\t<string>{label}</string>
\t<key>ProgramArguments</key>
\t<array>
{items}\t</array>
\t<key>StandardErrorPath</key>
\t<string>{log}</string>
\t<key>StandardOutPath</key>
\t<string>{log}</string>
\t<key>ThrottleInterval</key>
\t<integer>{THROTTLE_SECS}</integer>
</dict>
</plist>
",
        label = xml(label),
    ))
}

/// `s` as text; a value that is not UTF-8 is an error naming it.
fn utf8(s: &OsStr) -> Result<&str, String> {
    s.to_str()
        .ok_or_else(|| format!("{} is not UTF-8", s.to_string_lossy()))
}

/// `s` escaped for XML element content.
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The `launchctl` the client runs, by absolute path.
pub const PROGRAM: &str = "/bin/launchctl";

/// Most bytes kept of the stdout and of the stderr of one run.
const MAX_OUTPUT: u64 = 1 << 20;

/// How long the output of a run that has ended is still read: what it
/// wrote is in the pipe by then, so this only bounds the wait for an end
/// of file that a process it left behind would hold off. Long enough for
/// the readers to empty the pipes on a loaded machine; the wait ends as
/// soon as both are done.
const DRAIN: Duration = Duration::from_secs(1);

/// How often the exit of a running `launchctl` is checked.
const POLL: Duration = Duration::from_millis(5);

/// What one run of `launchctl` gave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ran {
    /// The exit status; `None` when it was killed (by a signal or at its
    /// timeout).
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// It ran past its timeout and was killed. Not a failure of the
    /// command: a `kickstart` that was cut off still spawns the job.
    pub timed_out: bool,
}

/// Runs `launchctl` with `args`, killing it after `timeout`. An error is
/// a `launchctl` that could not be started.
pub trait Launchctl: std::fmt::Debug + Send {
    fn run(&mut self, args: &[&str], timeout: Duration) -> Result<Ran, String>;
}

/// The real `launchctl` (or a stand-in program in tests).
#[derive(Debug, Clone)]
pub struct SystemLaunchctl {
    program: PathBuf,
}

impl Default for SystemLaunchctl {
    fn default() -> SystemLaunchctl {
        SystemLaunchctl::new(PathBuf::from(PROGRAM))
    }
}

impl SystemLaunchctl {
    pub fn new(program: PathBuf) -> SystemLaunchctl {
        SystemLaunchctl { program }
    }

    /// The program it runs.
    pub fn program(&self) -> &Path {
        &self.program
    }
}

impl Launchctl for SystemLaunchctl {
    /// Run the program in a process group of its own, stdin null, with no
    /// descriptor beyond its standard three ([`client::inherit_only_std`]);
    /// past `timeout` the group is killed. Its output is read until it has
    /// exited or was killed, not until the pipes close: a process it left
    /// behind may keep them open.
    fn run(&mut self, args: &[&str], timeout: Duration) -> Result<Ran, String> {
        let started = Instant::now();
        let mut cmd = Command::new(&self.program);
        cmd.args(args)
            .current_dir("/")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        client::inherit_only_std(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("{}: {e}", self.program.display()))?;
        let pid = child.id();
        let (tx, rx) = mpsc::channel();
        let out = child.stdout.take().map(|s| collect(s, tx.clone()));
        let err = child.stderr.take().map(|s| collect(s, tx));

        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) if started.elapsed() < timeout => thread::sleep(POLL),
                _ => {
                    stop(&mut child, pid);
                    break None;
                }
            }
        };
        // Each reader reports its end of file; wait a moment for both.
        let drained = Instant::now() + DRAIN;
        for _ in 0..2 {
            let left = drained.saturating_duration_since(Instant::now());
            if rx.recv_timeout(left).is_err() {
                break;
            }
        }
        Ok(Ran {
            code: status.and_then(|s| s.code()),
            stdout: out.map(text).unwrap_or_default(),
            stderr: err.map(text).unwrap_or_default(),
            timed_out: status.is_none(),
        })
    }
}

/// Read `pipe` into a shared buffer on a thread of its own, which sends on
/// `done` at the end of file. The thread is never joined: a process that
/// holds the pipe open past the run ends it when it exits.
fn collect(pipe: impl Read + Send + 'static, done: mpsc::Sender<()>) -> Arc<Mutex<Vec<u8>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let shared = buf.clone();
    thread::spawn(move || {
        let mut pipe = pipe.take(MAX_OUTPUT);
        let mut chunk = [0u8; 4096];
        while let Ok(n @ 1..) = pipe.read(&mut chunk) {
            shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(&chunk[..n]);
        }
        let _ = done.send(());
    });
    buf
}

/// The text read so far into `buf`.
fn text(buf: Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
}

/// Kill the group of the child `pid`, not yet reaped (so the id cannot have
/// been reused), then reap it.
fn stop(child: &mut Child, pid: u32) {
    if !client::kill_group(pid) {
        let _ = child.kill();
    }
    let _ = child.wait();
}

/// Exit status of `kickstart` for a label that is not loaded (Task 1 spike).
pub const NOT_LOADED: i32 = 113;

/// Exit status of `bootout` for a label that is not loaded ("No such
/// process"; seen on macOS 27 for a label that never existed).
pub const BOOTOUT_NOT_LOADED: i32 = 3;

/// Exit status of `bootstrap` for a job that is loaded already (Task 1
/// spike). A real failure can have it too, so it is believed only when the
/// `kickstart` after it does not say [`NOT_LOADED`].
pub const ALREADY_LOADED: i32 = 5;

/// Timeout of `kickstart`: it blocks until launchd spawns the job, which
/// is up to [`THROTTLE_SECS`] after the previous spawn.
pub const KICKSTART_TIMEOUT: Duration = Duration::from_secs(THROTTLE_SECS + 5);

/// Timeout of every other `launchctl` verb.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(10);

/// After this long no new `bootstrap` is begun (Task 1 spike: `bootstrap`
/// right after `bootout` works at once, so this is a reserve).
const LOAD_WAIT: Duration = Duration::from_secs(3);

/// Pause between a `kickstart` that found the job not loaded and the next
/// `bootstrap`.
const LOAD_RETRY: Duration = Duration::from_millis(100);

/// How a start of the agent ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    /// launchd spawned the job, or it was running already.
    Spawned,
    /// `kickstart` ran past its timeout; the spawn is still pending in
    /// launchd (killing `launchctl` does not cancel it).
    Pending,
}

/// The LaunchAgent `label` of the user `uid` whose plist lives in `home`.
#[derive(Debug)]
pub struct Agent {
    label: String,
    home: PathBuf,
    uid: u32,
    ctl: Box<dyn Launchctl>,
    /// The service log, named in error texts.
    log: PathBuf,
    /// After this long no new `bootstrap` is begun; tests shorten it.
    pub(crate) load_wait: Duration,
}

impl Agent {
    pub fn new(
        label: String,
        home: PathBuf,
        uid: u32,
        ctl: Box<dyn Launchctl>,
        log: PathBuf,
    ) -> Agent {
        Agent {
            label,
            home,
            uid,
            ctl,
            log,
            load_wait: LOAD_WAIT,
        }
    }

    /// The path of the plist.
    pub fn plist_path(&self) -> PathBuf {
        plist_path(&self.home, &self.label)
    }

    /// Make the agent's plist `want` and start the job: with the plist
    /// current only `kickstart` it (loading it when launchd does not know
    /// it), otherwise `bootout` the old job, write the plist and load and
    /// start the new one. Returns when the job was spawned, or when the
    /// spawn is pending after a `kickstart` that timed out. An error is the
    /// text for the user, naming the `launchctl` step that failed.
    ///
    /// When the `bootout` did not show that the old job is gone and the
    /// `bootstrap` then does not load the new plist, launchd may still hold
    /// the old definition: that is an error, and the plist is put back as
    /// it was, so that the next start replaces the job again instead of
    /// taking a current plist for a current job.
    pub fn ensure_started(&mut self, want: &str) -> Result<Started, String> {
        let path = self.plist_path();
        let target = format!("gui/{}/{}", self.uid, self.label);
        let old = std::fs::read(&path).ok();
        if old.as_deref() == Some(want.as_bytes()) {
            let k = self.run(&["kickstart", &target], KICKSTART_TIMEOUT)?;
            return match k {
                k if k.timed_out => Ok(Started::Pending),
                k if k.code == Some(0) => Ok(Started::Spawned),
                k if k.code == Some(NOT_LOADED) => self
                    .load_and_start(&path, &target, true)
                    .map_err(|e| e.text),
                k => Err(self.failed("kickstart", &k)),
            };
        }
        // Before the plist is written: a process that ends in between
        // leaves the old plist, never a new one beside the old job.
        let gone = matches!(
            self.ctl.run(&["bootout", &target], RUN_TIMEOUT),
            Ok(Ran {
                code: Some(0 | BOOTOUT_NOT_LOADED | NOT_LOADED),
                timed_out: false,
                ..
            })
        );
        write_plist(&path, want.as_bytes()).map_err(|e| self.text(&e))?;
        self.load_and_start(&path, &target, gone).map_err(|e| {
            if !e.loaded {
                put_back(&path, old.as_deref());
            }
            e.text
        })
    }

    /// `bootstrap` the plist at `path` and `kickstart` the job, again while
    /// the `kickstart` finds it not loaded, until [`Agent::load_wait`] has
    /// passed. A `bootstrap` of [`ALREADY_LOADED`] counts as loaded (another
    /// client was first) unless the `kickstart` after it disagrees; without
    /// `gone` (a job with another definition may be loaded) only once a
    /// `bootstrap` of this call has loaded the plist.
    fn load_and_start(
        &mut self,
        path: &Path,
        target: &str,
        gone: bool,
    ) -> Result<Started, LoadError> {
        // Whether what launchd holds is known to be the plist at `path`.
        let mut loaded = gone;
        let plist = match utf8(path.as_os_str()) {
            Ok(p) => p.to_string(),
            Err(e) => {
                let text = self.text(&e);
                return Err(LoadError { text, loaded });
            }
        };
        let domain = format!("gui/{}", self.uid);
        let begun = Instant::now();
        loop {
            let b = self
                .run(&["bootstrap", &domain, &plist], RUN_TIMEOUT)
                .map_err(|text| LoadError { text, loaded })?;
            let accepted = match b.code {
                _ if b.timed_out => false,
                Some(0) => true,
                Some(ALREADY_LOADED) => loaded,
                _ => false,
            };
            if !accepted {
                let text = self.failed("bootstrap", &b);
                return Err(LoadError { text, loaded });
            }
            loaded = true;
            let k = self
                .run(&["kickstart", target], KICKSTART_TIMEOUT)
                .map_err(|text| LoadError { text, loaded })?;
            if k.timed_out {
                return Ok(Started::Pending);
            }
            let text = match k.code {
                Some(0) => return Ok(Started::Spawned),
                Some(NOT_LOADED) if begun.elapsed() < self.load_wait => {
                    thread::sleep(LOAD_RETRY);
                    continue;
                }
                Some(NOT_LOADED) if b.code == Some(ALREADY_LOADED) => self.failed("bootstrap", &b),
                _ => self.failed("kickstart", &k),
            };
            return Err(LoadError { text, loaded });
        }
    }

    /// `bootout` the job (one that is not loaded is fine) and remove the
    /// plist (a missing file is fine). Idempotent; the message says what
    /// was removed or that nothing was installed. An error is a plist that
    /// cannot be removed.
    pub fn uninstall(&mut self) -> Result<String, String> {
        let path = self.plist_path();
        let target = format!("gui/{}/{}", self.uid, self.label);
        let loaded = matches!(
            self.ctl.run(&["bootout", &target], RUN_TIMEOUT),
            Ok(Ran { code: Some(0), .. })
        );
        let removed = match std::fs::remove_file(&path) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(format!("cannot remove {}: {e}", path.display())),
        };
        Ok(if loaded || removed {
            format!(
                "removed the launch agent {} ({})",
                self.label,
                path.display()
            )
        } else {
            format!("the launch agent {} was not installed", self.label)
        })
    }

    /// The agent for `store_status`: how its plist compares with `want`
    /// and what `launchctl print` says. Of the output only the top-level
    /// `state`, `pid` and `last exit code` are read; nothing else of it
    /// (it lists the environment, with credentials of other software)
    /// leaves this function, nor its stderr.
    pub fn view(&mut self, want: &str) -> proto::AgentView {
        let path = self.plist_path();
        let plist = match std::fs::read(&path) {
            Ok(text) if text == want.as_bytes() => "current",
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "missing",
            _ => "differs",
        };
        let target = format!("gui/{}/{}", self.uid, self.label);
        let ran = self.ctl.run(&["print", &target], RUN_TIMEOUT);
        let mut view = proto::AgentView {
            label: self.label.clone(),
            plist,
            state: "unknown",
            pid: None,
            last_exit_code: None,
        };
        match ran {
            Ok(r) if !r.timed_out && r.code == Some(0) => {
                let p = parse_print(&r.stdout);
                view.state = if p.state.as_deref() == Some("running") {
                    "running"
                } else {
                    "loaded"
                };
                view.pid = p.pid;
                view.last_exit_code = p.last_exit_code;
            }
            Ok(r) if !r.timed_out && r.code == Some(NOT_LOADED) => {
                view.state = if plist == "missing" {
                    "not installed"
                } else {
                    "not loaded"
                };
            }
            _ => {}
        }
        view
    }

    /// Run `launchctl` with `args`; one that cannot be run is an error text.
    fn run(&mut self, args: &[&str], timeout: Duration) -> Result<Ran, String> {
        self.ctl.run(args, timeout).map_err(|e| {
            self.text(&format!(
                "launchctl {} could not be run: {e}",
                args.first().unwrap_or(&"")
            ))
        })
    }

    /// The error text of `launchctl <verb>` that ended with `ran`: its
    /// status and the first line of its stderr.
    fn failed(&self, verb: &str, ran: &Ran) -> String {
        let status = match ran.code {
            _ if ran.timed_out => "timed out".to_string(),
            Some(code) => code.to_string(),
            None => "killed".to_string(),
        };
        let first = ran.stderr.lines().find(|l| !l.trim().is_empty());
        let stderr = proto::one_line(first.unwrap_or(""));
        let detail = if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        };
        self.text(&format!("launchctl {verb} failed ({status}){detail}"))
    }

    /// The text for the user of a start that failed with `what`.
    fn text(&self, what: &str) -> String {
        format!(
            "the refresh service could not be started: {what}. If hxprobe is turned off in \
             System Settings, General, Login Items & Extensions, turn it on, then call \
             again. Log: {}",
            self.log.display()
        )
    }
}

/// The top-level fields of `launchctl print` that [`Agent::view`] shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Printed {
    pub state: Option<String>,
    pub pid: Option<u32>,
    /// `None` for `(never exited)`.
    pub last_exit_code: Option<i32>,
}

/// The top-level `state`, `pid` and `last exit code` of `launchctl print`
/// output: lines indented by exactly one tab (nested dictionaries have
/// more), the first of each key. The output "is NOT API" (man page), so
/// anything else gives no field.
pub fn parse_print(out: &str) -> Printed {
    let mut p = Printed::default();
    for line in out.lines() {
        let Some(rest) = line.strip_prefix('\t') else {
            continue;
        };
        if rest.starts_with('\t') {
            continue;
        }
        let Some((key, value)) = rest.split_once(" = ") else {
            continue;
        };
        let value = value.trim();
        match key {
            "state" if p.state.is_none() => p.state = Some(value.to_string()),
            "pid" if p.pid.is_none() => p.pid = value.parse().ok(),
            "last exit code" if p.last_exit_code.is_none() => {
                // A number, sometimes with its name: `78: EX_CONFIG`.
                let code = value.split(':').next().unwrap_or("").trim();
                p.last_exit_code = code.parse().ok();
            }
            _ => {}
        }
    }
    p
}

/// Why [`Agent::load_and_start`] failed.
struct LoadError {
    /// The text for the user.
    text: String,
    /// Whether launchd holds the plist that was to be loaded, as far as
    /// known: false when a job with another definition may be loaded.
    loaded: bool,
}

/// Make the plist at `path` what it was before a rewrite: `old`, or no
/// file. Best effort; when `old` cannot be written the file is removed, so
/// that it is never taken for the plist of the loaded job.
fn put_back(path: &Path, old: Option<&[u8]>) {
    if old.is_some_and(|text| write_plist(path, text).is_ok()) {
        return;
    }
    let _ = std::fs::remove_file(path);
}

/// Write `text` to the plist at `path`, mode 0644, through a temporary file
/// in the same directory that is renamed over it; the directory is created
/// when missing.
fn write_plist(path: &Path, text: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let fail = |p: &Path, e: std::io::Error| format!("cannot write {}: {e}", p.display());
    let dir = path.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(dir).map_err(|e| fail(dir, e))?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let written = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)?;
        // The mode above is narrowed by the umask; the plist must be 0644.
        f.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        f.write_all(text)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(fail(path, e));
    }
    Ok(())
}

/// Starts the service as the LaunchAgent [`Agent`]: the only starter of
/// `hxprobe mcp` on macOS. What became of a start comes from the exit
/// record the service writes (`service.exit`), not from `launchctl`.
#[derive(Debug)]
pub struct LaunchdStarter {
    agent: Agent,
    /// The cache directory of the last start, where its exit record is.
    dir: Option<PathBuf>,
    /// When the last start returned.
    returned: Option<Instant>,
    /// Until then a `kickstart` that timed out is pending in launchd.
    pending_until: Option<Instant>,
    /// How long a `kickstart` that timed out stays pending; tests shorten
    /// it.
    pub(crate) throttle: Duration,
}

impl LaunchdStarter {
    /// A starter of the agent `label` of the user `uid` whose plist lives
    /// in `home`, run through `ctl`.
    pub fn new(label: String, home: PathBuf, uid: u32, ctl: Box<dyn Launchctl>) -> LaunchdStarter {
        LaunchdStarter {
            // The log is that of each start's cache directory (`want`).
            agent: Agent::new(label, home, uid, ctl, PathBuf::new()),
            dir: None,
            returned: None,
            pending_until: None,
            throttle: Duration::from_secs(THROTTLE_SECS),
        }
    }

    /// The plist text of `spec`, its log the `service.log` of its cache
    /// directory, which the agent's error texts name from now on.
    fn want(&mut self, spec: &client::StartSpec) -> Result<String, String> {
        self.agent.log = spec.dir.join(proto::LOG_NAME);
        plist(
            &self.agent.label,
            &spec.program,
            &spec.args,
            &self.agent.log,
        )
        .map_err(|e| format!("the refresh service could not be started: {e}"))
    }
}

/// Clear the exit record of `dir` before a start. One is kept only when
/// its pid is alive and it was written within [`proto::START_TIMEOUT`]:
/// that process is still exiting, a `kickstart` now does nothing and no
/// new record follows, so it is the outcome of this start too. Any other
/// (a pid that is gone, an old record whose pid was reused, one that
/// cannot be parsed) is removed.
fn clear_exit_record(dir: &Path) -> Result<(), String> {
    let path = dir.join(proto::EXIT_NAME);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return Ok(());
    };
    let fresh = meta
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age <= proto::START_TIMEOUT);
    let alive = service::read_exit_record(dir).is_some_and(|(pid, _)| !proto::pid_gone(pid));
    if fresh && alive {
        return Ok(());
    }
    service::remove_exit_record(dir).map_err(|e| format!("{}: {e}", path.display()))
}

impl client::Starter for LaunchdStarter {
    fn start(&mut self, spec: &client::StartSpec) -> Result<(), String> {
        cache::ensure_dir(&spec.dir)?;
        // launchd writes to the log; this creates it private and rotates it.
        drop(
            client::open_log(&spec.dir)
                .map_err(|e| format!("{}: {e}", spec.dir.join(proto::LOG_NAME).display()))?,
        );
        clear_exit_record(&spec.dir)?;
        let want = self.want(spec)?;
        self.dir = Some(spec.dir.clone());
        let started = self.agent.ensure_started(&want);
        let now = Instant::now();
        self.returned = Some(now);
        if started? == Started::Pending {
            self.pending_until = Some(now + self.throttle);
        }
        Ok(())
    }

    /// The exit record of the last start; without one `Running` until
    /// [`proto::SILENT_PEER`] after the start returned, then `Lost`: nothing
    /// answered and nothing was recorded, so the `kickstart` met an
    /// instance on its way out, and the client starts again.
    fn outcome(&mut self) -> client::StartOutcome {
        let Some(dir) = self.dir.as_deref() else {
            return client::StartOutcome::Failed("status unknown".into());
        };
        match service::read_exit_record(dir) {
            Some((_, service::EXIT_BUSY)) => client::StartOutcome::Lost,
            Some((_, service::EXIT_PERMISSION)) => client::StartOutcome::Denied,
            Some((_, status)) => client::StartOutcome::Failed(format!("exit status: {status}")),
            None if self
                .returned
                .is_some_and(|t| t.elapsed() < proto::SILENT_PEER) =>
            {
                client::StartOutcome::Running
            }
            None => client::StartOutcome::Lost,
        }
    }

    /// Only while a `kickstart` that timed out is pending: a `kickstart` of
    /// a running job does nothing, so there is nothing else to wait for.
    fn busy(&mut self) -> bool {
        match self.pending_until {
            Some(t) if Instant::now() < t => true,
            _ => {
                self.pending_until = None;
                false
            }
        }
    }

    /// The job runs the program file of this version.
    fn is_own(&mut self, st: &proto::ServiceStatus) -> bool {
        st.version == proto::VERSION
    }

    /// The job has an access of its own, not this process's.
    fn shares_access(&self) -> bool {
        false
    }

    fn view(&mut self, spec: &client::StartSpec) -> Option<proto::AgentView> {
        let want = self.want(spec).ok()?;
        Some(self.agent.view(&want))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn is_hashed(l: &str) -> bool {
        let Some(hash) = l.strip_prefix(LABEL).and_then(|r| r.strip_prefix('.')) else {
            return false;
        };
        hash.len() == 16
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    #[test]
    fn default_dir_gives_the_plain_label() {
        let dir = Path::new("/Users/u/Library/Caches/hxprobe-mcp");
        assert_eq!(label(dir, Some(dir)), LABEL);
        assert_eq!(LABEL, "io.github.oleggohman.hxprobe.service");
    }

    #[test]
    fn other_dir_gives_a_hashed_label() {
        let default = Path::new("/Users/u/Library/Caches/hxprobe-mcp");
        let l = label(Path::new("/tmp/other"), Some(default));
        assert!(is_hashed(&l), "{l}");
    }

    #[test]
    fn label_is_stable_and_differs_by_dir() {
        let default = Path::new("/d");
        let a = label(Path::new("/tmp/a"), Some(default));
        assert_eq!(a, label(Path::new("/tmp/a"), Some(default)));
        assert_eq!(a, label(Path::new("/tmp/a"), None));
        assert_ne!(a, label(Path::new("/tmp/b"), Some(default)));
    }

    #[test]
    fn no_default_dir_always_hashes() {
        let dir = Path::new("/Users/u/Library/Caches/hxprobe-mcp");
        assert!(is_hashed(&label(dir, None)));
    }

    #[test]
    fn label_hash_is_fnv1a_64() {
        // FNV-1a 64 of the empty input is the offset basis, of "a" a
        // published test vector.
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(
            label(Path::new("a"), None),
            format!("{LABEL}.af63dc4c8601ec8c")
        );
    }

    #[test]
    fn normal_dir_drops_a_trailing_slash_and_dot_components() {
        let t = StubDir::new("norm-slash");
        let c = t.0.join("c");
        std::fs::create_dir(&c).unwrap();
        let want = std::fs::canonicalize(&c).unwrap();
        let text = c.to_str().unwrap();
        for spelled in [
            text.to_string(),
            format!("{text}/"),
            format!("{text}/."),
            format!("{}/./c", t.0.display()),
            format!("{}//c//", t.0.display()),
        ] {
            assert_eq!(normal_dir(Path::new(&spelled)).unwrap(), want, "{spelled}");
        }
        assert_eq!(normal_dir(Path::new("/")).unwrap(), PathBuf::from("/"));
    }

    #[test]
    fn normal_dir_resolves_a_symlinked_ancestor() {
        let t = StubDir::new("norm-link");
        std::fs::create_dir_all(t.0.join("real/c")).unwrap();
        std::os::unix::fs::symlink("real", t.0.join("link")).unwrap();
        let want = std::fs::canonicalize(&t.0).unwrap().join("real/c");
        assert_eq!(normal_dir(&t.0.join("link/c")).unwrap(), want);
        assert_eq!(normal_dir(&t.0.join("real/c")).unwrap(), want);
        assert_eq!(normal_dir(&want).unwrap(), want);
    }

    #[test]
    fn normal_dir_of_a_missing_directory_is_what_it_was_while_it_existed() {
        let t = StubDir::new("norm-gone");
        std::fs::create_dir_all(t.0.join("real/c/deep")).unwrap();
        std::os::unix::fs::symlink("real", t.0.join("link")).unwrap();
        let spelled = t.0.join("link/c/deep/");
        let before = normal_dir(&spelled).unwrap();
        assert_eq!(
            before,
            std::fs::canonicalize(&t.0).unwrap().join("real/c/deep")
        );
        std::fs::remove_dir_all(t.0.join("real/c")).unwrap();
        assert_eq!(normal_dir(&spelled).unwrap(), before);
    }

    #[test]
    fn normal_dir_resolves_parent_components() {
        let t = StubDir::new("norm-parent");
        std::fs::create_dir_all(t.0.join("real/a")).unwrap();
        std::os::unix::fs::symlink("real", t.0.join("link")).unwrap();
        let real = std::fs::canonicalize(&t.0).unwrap().join("real");
        // Through a directory that exists, and through ones that do not.
        assert_eq!(
            normal_dir(&t.0.join("link/a/../c")).unwrap(),
            real.join("c")
        );
        assert_eq!(
            normal_dir(&t.0.join("link/no/such/../../c")).unwrap(),
            real.join("c")
        );
        assert_eq!(
            normal_dir(&t.0.join("link/no/../../real/c")).unwrap(),
            real.join("c")
        );
    }

    #[test]
    fn normal_dir_makes_a_relative_path_absolute() {
        let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert_eq!(
            normal_dir(Path::new("no-such-dir/x/")).unwrap(),
            cwd.join("no-such-dir/x")
        );
        assert!(normal_dir(Path::new("")).is_err());
    }

    #[test]
    fn plist_path_is_under_launch_agents() {
        assert_eq!(
            plist_path(Path::new("/Users/u"), LABEL),
            PathBuf::from(
                "/Users/u/Library/LaunchAgents/io.github.oleggohman.hxprobe.service.plist"
            )
        );
    }

    #[test]
    fn plist_golden_text() {
        let text = plist(
            LABEL,
            Path::new("/Users/Shared/hxprobe/bin/hxprobe"),
            &args(&[
                "service",
                "--store",
                "/s/Main Profile.hxd",
                "--cache-dir",
                "/c",
                "--refresh-secs",
                "60",
                "--idle-secs",
                "1800",
            ]),
            Path::new("/c/service.log"),
        )
        .unwrap();
        let want = "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
\t<key>Label</key>
\t<string>io.github.oleggohman.hxprobe.service</string>
\t<key>ProgramArguments</key>
\t<array>
\t\t<string>/Users/Shared/hxprobe/bin/hxprobe</string>
\t\t<string>service</string>
\t\t<string>--store</string>
\t\t<string>/s/Main Profile.hxd</string>
\t\t<string>--cache-dir</string>
\t\t<string>/c</string>
\t\t<string>--refresh-secs</string>
\t\t<string>60</string>
\t\t<string>--idle-secs</string>
\t\t<string>1800</string>
\t</array>
\t<key>StandardErrorPath</key>
\t<string>/c/service.log</string>
\t<key>StandardOutPath</key>
\t<string>/c/service.log</string>
\t<key>ThrottleInterval</key>
\t<integer>1</integer>
</dict>
</plist>
";
        assert_eq!(text, want);
    }

    #[test]
    fn plist_escapes_xml() {
        let text = plist(
            "l",
            Path::new("/a&b/<p>"),
            &args(&["x>y"]),
            Path::new("/l&<>.log"),
        )
        .unwrap();
        assert!(
            text.contains("<string>/a&amp;b/&lt;p&gt;</string>"),
            "{text}"
        );
        assert!(text.contains("<string>x&gt;y</string>"), "{text}");
        assert!(
            text.contains("<string>/l&amp;&lt;&gt;.log</string>"),
            "{text}"
        );
        assert!(!text.contains("a&b"));
    }

    #[test]
    fn plist_rejects_non_utf8() {
        let bad = OsStr::from_bytes(b"/x\xff");
        assert!(plist("l", Path::new(bad), &[], Path::new("/l")).is_err());
        assert!(plist("l", Path::new("/p"), &[bad.to_os_string()], Path::new("/l")).is_err());
        assert!(plist("l", Path::new("/p"), &[], Path::new(bad)).is_err());
    }

    #[test]
    fn plist_has_no_keep_alive_keys_and_has_the_throttle() {
        let text = plist(LABEL, Path::new("/p"), &args(&["service"]), Path::new("/l")).unwrap();
        for key in ["RunAtLoad", "KeepAlive", "ProcessType"] {
            assert!(!text.contains(key), "{key}");
        }
        // Branch A of the Task 1b spike.
        assert!(text.contains(&format!(
            "<key>ThrottleInterval</key>\n\t<integer>{THROTTLE_SECS}</integer>\n"
        )));
    }

    #[test]
    fn plist_is_reproducible() {
        let make = || plist(LABEL, Path::new("/p"), &args(&["a", "b"]), Path::new("/l")).unwrap();
        assert_eq!(make().into_bytes(), make().into_bytes());
    }

    /// Placed in the environment parts of [`sample_print`], the way the
    /// real output holds credentials of other software.
    const SECRET: &str = "MARKER-7f3a-secret";

    /// `launchctl print` of a loaded job, shortened, with nested `state`,
    /// `pid` and `last exit code` lines before the top-level ones.
    fn sample_print(state: &str, pid: Option<u32>, exit: &str) -> String {
        let pid = pid.map(|p| format!("\tpid = {p}\n")).unwrap_or_default();
        format!(
            "gui/501/l = {{\n\
             \tactive count = 1\n\
             \tpath = /Users/u/Library/LaunchAgents/l.plist\n\
             \ttype = LaunchAgent\n\
             \tendpoints = {{\n\
             \t\t\"x\" = {{\n\
             \t\t\tport = 0x1\n\
             \t\t}}\n\
             \t\tstate = active\n\
             \t\tpid = 999\n\
             \t}}\n\
             \tinherited environment = {{\n\
             \t\tAPI_TOKEN => {SECRET}\n\
             \t\tstate = {SECRET}\n\
             \t\tlast exit code = 12\n\
             \t}}\n\
             \n\
             \tstate = {state}\n\
             \tprogram = /Users/Shared/hxprobe/bin/hxprobe\n\
             \tenvironment = {{\n\
             \t\tXPC_SERVICE_NAME => {SECRET}\n\
             \t}}\n\
             \n\
             \tdomain = gui/501 [100005]\n\
             \truns = 3\n\
             {pid}\
             \tlast exit code = {exit}\n\
             \tforks = 0\n\
             }}\n"
        )
    }

    #[test]
    fn parse_print_reads_the_top_level_fields() {
        let p = parse_print(&sample_print("running", Some(4242), "77"));
        assert_eq!(
            p,
            Printed {
                state: Some("running".into()),
                pid: Some(4242),
                last_exit_code: Some(77),
            }
        );
    }

    #[test]
    fn parse_print_ignores_nested_lines() {
        // The nested `state = active` and `pid = 999` come first.
        let p = parse_print(&sample_print("not running", None, "1"));
        assert_eq!(p.state.as_deref(), Some("not running"));
        assert_eq!(p.pid, None);
        assert_eq!(p.last_exit_code, Some(1));
    }

    #[test]
    fn parse_print_never_exited_is_no_exit_code() {
        let p = parse_print(&sample_print("not running", None, "(never exited)"));
        assert_eq!(p.last_exit_code, None);
        // A code with its name after it is still read.
        let p = parse_print(&sample_print("not running", None, "78: EX_CONFIG"));
        assert_eq!(p.last_exit_code, Some(78));
    }

    #[test]
    fn parse_print_of_empty_or_unknown_output_gives_no_field() {
        assert_eq!(parse_print(""), Printed::default());
        assert_eq!(
            parse_print("garbage\n\tno equals here\n\t\tstate = running\n"),
            Printed::default()
        );
        assert_eq!(parse_print("\tpid = many\n"), Printed::default());
    }

    /// A temporary directory for stub programs, removed when dropped.
    struct StubDir(PathBuf);

    impl StubDir {
        fn new(name: &str) -> StubDir {
            let dir =
                std::env::temp_dir().join(format!("hxprobe-launchd-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            StubDir(dir)
        }
    }

    impl Drop for StubDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const LONG: Duration = Duration::from_secs(10);

    #[test]
    fn system_launchctl_captures_status_and_output() {
        let _p = crate::testutil::process_lock();
        let t = StubDir::new("capture");
        let stub = crate::testutil::stand_in(
            &t.0,
            "launchctl",
            "echo \"out $1 $2\"; echo \"err line\" >&2; exit 7",
        );
        let ran = SystemLaunchctl::new(stub)
            .run(&["kickstart", "gui/1/x"], LONG)
            .unwrap();
        assert_eq!(
            ran,
            Ran {
                code: Some(7),
                stdout: "out kickstart gui/1/x\n".into(),
                stderr: "err line\n".into(),
                timed_out: false,
            }
        );
    }

    #[test]
    fn system_launchctl_that_cannot_run_names_its_path() {
        let _p = crate::testutil::process_lock();
        let t = StubDir::new("missing");
        let missing = t.0.join("no-launchctl");
        let err = SystemLaunchctl::new(missing.clone())
            .run(&["print"], LONG)
            .unwrap_err();
        assert!(err.contains(missing.to_str().unwrap()), "{err}");
    }

    #[test]
    fn system_launchctl_kills_a_run_past_its_timeout() {
        let _p = crate::testutil::process_lock();
        let t = StubDir::new("timeout");
        let stub = crate::testutil::stand_in(&t.0, "launchctl", "/bin/sleep \"$1\"; echo done");
        let mut ctl = SystemLaunchctl::new(stub);
        let started = Instant::now();
        let ran = ctl.run(&["30"], Duration::from_millis(300)).unwrap();
        assert!(ran.timed_out, "{ran:?}");
        assert_eq!(ran.code, None);
        assert!(started.elapsed() < Duration::from_secs(5));
        // The timeout is per call: the same program given more time ends.
        let ran = ctl.run(&["0.2"], LONG).unwrap();
        assert!(!ran.timed_out, "{ran:?}");
        assert_eq!((ran.code, ran.stdout.as_str()), (Some(0), "done\n"));
    }

    #[test]
    fn system_launchctl_does_not_wait_for_a_grandchild_holding_the_pipes() {
        let _p = crate::testutil::process_lock();
        let t = StubDir::new("grandchild");
        let stub = crate::testutil::stand_in(&t.0, "launchctl", "/bin/sleep 30 &\necho $!; exit 0");
        let started = Instant::now();
        let ran = SystemLaunchctl::new(stub)
            .run(&["bootstrap"], LONG)
            .unwrap();
        let elapsed = started.elapsed();
        // The grandchild is not ours to wait for; end it.
        if let Ok(pid) = ran.stdout.trim().parse::<libc::pid_t>() {
            // SAFETY: kill() of the background sleep the stub reported.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert_eq!((ran.code, ran.timed_out), (Some(0), false), "{ran:?}");
        assert!(ran.stdout.trim().parse::<u32>().is_ok(), "{ran:?}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    #[test]
    fn system_launchctl_inherits_no_extra_descriptor() {
        use std::os::fd::AsRawFd;
        let _p = crate::testutil::process_lock();
        let t = StubDir::new("fds");
        let extra = std::fs::File::create(t.0.join("extra")).unwrap();
        // As if another thread created it and was not yet done marking it
        // close-on-exec.
        // SAFETY: fcntl() on a descriptor owned by `extra`.
        assert_eq!(
            unsafe { libc::fcntl(extra.as_raw_fd(), libc::F_SETFD, 0) },
            0
        );
        let stub = crate::testutil::stand_in(
            &t.0,
            "launchctl",
            "if [ -e \"/dev/fd/$1\" ]; then echo open; else echo closed; fi",
        );
        let fd = extra.as_raw_fd().to_string();
        let ran = SystemLaunchctl::new(stub).run(&[&fd], LONG).unwrap();
        assert_eq!(ran.stdout, "closed\n", "{ran:?}");
    }

    #[test]
    fn system_launchctl_default_program_is_bin_launchctl() {
        assert_eq!(SystemLaunchctl::default().program(), Path::new(PROGRAM));
        assert_eq!(PROGRAM, "/bin/launchctl");
    }

    mod agent {
        use super::super::*;
        use super::StubDir;
        use crate::testutil::{fake_ran, fake_timed_out, FakeLaunchctl};
        use std::os::unix::fs::PermissionsExt;

        const WANT: &str = "<plist>wanted</plist>\n";

        fn kick() -> Vec<String> {
            vec!["kickstart".into(), "gui/501/l".into()]
        }

        fn boot(home: &Path) -> Vec<String> {
            vec![
                "bootstrap".into(),
                "gui/501".into(),
                plist_path(home, "l").to_str().unwrap().into(),
            ]
        }

        fn out() -> Vec<String> {
            vec!["bootout".into(), "gui/501/l".into()]
        }

        /// An agent `l` of uid 501 in a temporary home, with the load wait
        /// shortened.
        fn agent(t: &StubDir, fake: &FakeLaunchctl) -> Agent {
            let mut a = Agent::new(
                "l".into(),
                t.0.clone(),
                501,
                Box::new(fake.clone()),
                PathBuf::from("/c/service.log"),
            );
            a.load_wait = Duration::from_millis(300);
            a
        }

        /// The plist in the home of `t` holds `text`.
        fn install(t: &StubDir, text: &str) {
            let path = plist_path(&t.0, "l");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn ran(code: i32, stderr: &str) -> Result<Ran, String> {
            Ok(fake_ran(code, "", stderr))
        }

        #[test]
        fn current_plist_and_kickstart_0_is_one_call() {
            let t = StubDir::new("agent-one");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            assert_eq!(agent(&t, &fake).ensure_started(WANT), Ok(Started::Spawned));
            assert_eq!(fake.calls(), vec![kick()]);
        }

        #[test]
        fn current_plist_not_loaded_is_bootstrapped() {
            let t = StubDir::new("agent-113");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            fake.answer("kickstart", vec![ran(NOT_LOADED, ""), ran(0, "")]);
            assert_eq!(agent(&t, &fake).ensure_started(WANT), Ok(Started::Spawned));
            assert_eq!(fake.calls(), vec![kick(), boot(&t.0), kick()]);
        }

        #[test]
        fn current_plist_other_kickstart_status_is_an_error_without_bootstrap() {
            let t = StubDir::new("agent-k5");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            fake.answer("kickstart", vec![ran(5, "Input/output error")]);
            let err = agent(&t, &fake).ensure_started(WANT).unwrap_err();
            assert!(
                err.contains("launchctl kickstart failed (5): Input/output error"),
                "{err}"
            );
            assert_eq!(fake.calls(), vec![kick()]);
        }

        #[test]
        fn bootstrap_5_counts_as_already_loaded() {
            let t = StubDir::new("agent-race");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            fake.answer("kickstart", vec![ran(NOT_LOADED, ""), ran(0, "")]);
            fake.answer(
                "bootstrap",
                vec![ran(ALREADY_LOADED, "Bootstrap failed: 5")],
            );
            assert_eq!(agent(&t, &fake).ensure_started(WANT), Ok(Started::Spawned));
            assert_eq!(fake.calls(), vec![kick(), boot(&t.0), kick()]);
        }

        #[test]
        fn bootstrap_5_and_never_loaded_names_bootstrap() {
            let t = StubDir::new("agent-race-fail");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            fake.answer("kickstart", vec![ran(NOT_LOADED, "Could not find service")]);
            fake.answer(
                "bootstrap",
                vec![ran(ALREADY_LOADED, "Bootstrap failed: 5")],
            );
            let started = Instant::now();
            let err = agent(&t, &fake).ensure_started(WANT).unwrap_err();
            assert!(started.elapsed() >= Duration::from_millis(300));
            assert!(
                err.contains("launchctl bootstrap failed (5): Bootstrap failed: 5"),
                "{err}"
            );
            let calls = fake.calls();
            // Retried, and always a bootstrap followed by a kickstart.
            assert!(calls.len() >= 5, "{calls:?}");
            assert_eq!(calls[0], kick());
            for pair in calls[1..].chunks(2) {
                assert_eq!(pair, [boot(&t.0), kick()]);
            }
        }

        #[test]
        fn other_bootstrap_status_is_an_error_at_once() {
            let t = StubDir::new("agent-b1");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            fake.answer("kickstart", vec![ran(NOT_LOADED, "")]);
            fake.answer("bootstrap", vec![ran(1, "Operation not permitted")]);
            let err = agent(&t, &fake).ensure_started(WANT).unwrap_err();
            assert!(
                err.contains("launchctl bootstrap failed (1): Operation not permitted"),
                "{err}"
            );
            assert_eq!(fake.calls(), vec![kick(), boot(&t.0)]);
        }

        #[test]
        fn missing_plist_is_written_and_loaded() {
            let t = StubDir::new("agent-missing");
            let fake = FakeLaunchctl::new();
            assert_eq!(agent(&t, &fake).ensure_started(WANT), Ok(Started::Spawned));
            let path = plist_path(&t.0, "l");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), WANT);
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o644);
            let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names, vec![OsString::from("l.plist")]);
            assert_eq!(fake.calls(), vec![out(), boot(&t.0), kick()]);
        }

        #[test]
        fn different_plist_is_replaced() {
            let t = StubDir::new("agent-differs");
            install(&t, "<plist>old</plist>\n");
            let fake = FakeLaunchctl::new();
            fake.answer("bootout", vec![ran(5, "Boot-out failed")]);
            assert_eq!(agent(&t, &fake).ensure_started(WANT), Ok(Started::Spawned));
            assert_eq!(
                std::fs::read_to_string(plist_path(&t.0, "l")).unwrap(),
                WANT
            );
            assert_eq!(fake.calls(), vec![out(), boot(&t.0), kick()]);
        }

        #[test]
        fn old_job_is_booted_out_before_the_plist_is_written() {
            let t = StubDir::new("agent-order");
            install(&t, "<plist>old</plist>\n");
            let fake = FakeLaunchctl::new();
            let path = plist_path(&t.0, "l");
            let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
            let (file, at_bootout) = (path.clone(), seen.clone());
            fake.on(
                "bootout",
                Box::new(move |_| {
                    *at_bootout.lock().unwrap() = std::fs::read_to_string(&file).ok();
                    None
                }),
            );
            assert_eq!(agent(&t, &fake).ensure_started(WANT), Ok(Started::Spawned));
            assert_eq!(
                seen.lock().unwrap().as_deref(),
                Some("<plist>old</plist>\n")
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), WANT);
        }

        #[test]
        fn failed_bootout_then_bootstrap_5_is_an_error_and_keeps_the_old_plist() {
            let t = StubDir::new("agent-stale");
            install(&t, "<plist>old</plist>\n");
            let fake = FakeLaunchctl::new();
            fake.answer("bootout", vec![ran(5, "Boot-out failed: 5")]);
            fake.answer(
                "bootstrap",
                vec![ran(ALREADY_LOADED, "Bootstrap failed: 5")],
            );
            let mut a = agent(&t, &fake);
            let err = a.ensure_started(WANT).unwrap_err();
            assert!(
                err.contains("launchctl bootstrap failed (5): Bootstrap failed: 5"),
                "{err}"
            );
            // The old definition may still be loaded: nothing was started,
            // and the old plist makes the next start replace it again.
            assert_eq!(fake.calls(), vec![out(), boot(&t.0)]);
            let path = plist_path(&t.0, "l");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "<plist>old</plist>\n"
            );
            let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names, vec![OsString::from("l.plist")]);

            // The next start, with a bootout that works, replaces it.
            fake.answer("bootout", vec![ran(0, "")]);
            fake.answer("bootstrap", vec![ran(0, "")]);
            assert_eq!(a.ensure_started(WANT), Ok(Started::Spawned));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), WANT);
        }

        #[test]
        fn failed_bootout_then_bootstrap_5_without_an_old_plist_leaves_none() {
            for (name, bootout) in [
                ("agent-stale-none", ran(1, "Boot-out failed: 1")),
                ("agent-stale-err", Err("no launchctl".into())),
                ("agent-stale-timeout", Ok(fake_timed_out())),
            ] {
                let t = StubDir::new(name);
                let fake = FakeLaunchctl::new();
                fake.answer("bootout", vec![bootout]);
                fake.answer("bootstrap", vec![ran(ALREADY_LOADED, "")]);
                let err = agent(&t, &fake).ensure_started(WANT).unwrap_err();
                assert!(err.contains("launchctl bootstrap failed (5)"), "{err}");
                assert_eq!(fake.calls(), vec![out(), boot(&t.0)]);
                assert!(!plist_path(&t.0, "l").exists(), "{name}");
            }
        }

        #[test]
        fn failed_bootout_and_failed_bootstrap_keep_the_old_plist() {
            let t = StubDir::new("agent-stale-b1");
            install(&t, "<plist>old</plist>\n");
            let fake = FakeLaunchctl::new();
            fake.answer("bootout", vec![ran(5, "Boot-out failed: 5")]);
            fake.answer("bootstrap", vec![ran(1, "Operation not permitted")]);
            let err = agent(&t, &fake).ensure_started(WANT).unwrap_err();
            assert!(err.contains("launchctl bootstrap failed (1)"), "{err}");
            assert_eq!(
                std::fs::read_to_string(plist_path(&t.0, "l")).unwrap(),
                "<plist>old</plist>\n"
            );
        }

        #[test]
        fn bootout_of_a_job_that_is_not_loaded_still_accepts_bootstrap_5() {
            // Another client loaded the same plist in between.
            for (name, code) in [
                ("agent-gone-3", BOOTOUT_NOT_LOADED),
                ("agent-gone-113", NOT_LOADED),
            ] {
                let t = StubDir::new(name);
                let fake = FakeLaunchctl::new();
                fake.answer("bootout", vec![ran(code, "Boot-out failed")]);
                fake.answer("bootstrap", vec![ran(ALREADY_LOADED, "")]);
                assert_eq!(agent(&t, &fake).ensure_started(WANT), Ok(Started::Spawned));
                assert_eq!(fake.calls(), vec![out(), boot(&t.0), kick()]);
                assert_eq!(
                    std::fs::read_to_string(plist_path(&t.0, "l")).unwrap(),
                    WANT
                );
            }
        }

        #[test]
        fn failed_bootout_then_a_kickstart_that_fails_keeps_the_new_plist() {
            // The bootstrap loaded the new definition; the file is right.
            let t = StubDir::new("agent-stale-k5");
            install(&t, "<plist>old</plist>\n");
            let fake = FakeLaunchctl::new();
            fake.answer("bootout", vec![ran(5, "Boot-out failed: 5")]);
            fake.answer("kickstart", vec![ran(5, "Input/output error")]);
            let err = agent(&t, &fake).ensure_started(WANT).unwrap_err();
            assert!(err.contains("launchctl kickstart failed (5)"), "{err}");
            assert_eq!(
                std::fs::read_to_string(plist_path(&t.0, "l")).unwrap(),
                WANT
            );
        }

        #[test]
        fn a_bootout_that_cannot_run_is_ignored() {
            let t = StubDir::new("agent-bootout-err");
            let fake = FakeLaunchctl::new();
            fake.answer("bootout", vec![Err("no launchctl".into())]);
            assert_eq!(agent(&t, &fake).ensure_started(WANT), Ok(Started::Spawned));
            assert_eq!(fake.calls(), vec![out(), boot(&t.0), kick()]);
        }

        #[test]
        fn load_is_retried_while_the_bootout_is_in_progress() {
            let t = StubDir::new("agent-retry");
            let fake = FakeLaunchctl::new();
            fake.answer(
                "bootstrap",
                vec![ran(ALREADY_LOADED, ""), ran(ALREADY_LOADED, ""), ran(0, "")],
            );
            fake.answer(
                "kickstart",
                vec![ran(NOT_LOADED, ""), ran(NOT_LOADED, ""), ran(0, "")],
            );
            let mut a = agent(&t, &fake);
            a.load_wait = Duration::from_secs(3);
            assert_eq!(a.ensure_started(WANT), Ok(Started::Spawned));
            let b = boot(&t.0);
            assert_eq!(
                fake.calls(),
                vec![out(), b.clone(), kick(), b.clone(), kick(), b, kick()]
            );
        }

        #[test]
        fn failing_kickstart_after_a_load_names_kickstart() {
            let t = StubDir::new("agent-load-k5");
            let fake = FakeLaunchctl::new();
            fake.answer("kickstart", vec![ran(5, "Input/output error")]);
            let err = agent(&t, &fake).ensure_started(WANT).unwrap_err();
            assert!(err.contains("launchctl kickstart failed (5)"), "{err}");
            assert_eq!(fake.calls(), vec![out(), boot(&t.0), kick()]);
        }

        #[test]
        fn kickstart_has_its_own_timeout_and_other_verbs_ten_seconds() {
            assert_eq!(KICKSTART_TIMEOUT, Duration::from_secs(THROTTLE_SECS + 5));
            let t = StubDir::new("agent-timeouts");
            let fake = FakeLaunchctl::new();
            fake.answer("kickstart", vec![ran(NOT_LOADED, ""), ran(0, "")]);
            fake.answer("bootstrap", vec![ran(ALREADY_LOADED, ""), ran(0, "")]);
            let mut a = agent(&t, &fake);
            a.load_wait = Duration::from_secs(3);
            assert_eq!(a.ensure_started(WANT), Ok(Started::Spawned));
            let ten = Duration::from_secs(10);
            assert_eq!(
                fake.timeouts(),
                vec![ten, ten, KICKSTART_TIMEOUT, ten, KICKSTART_TIMEOUT]
            );
        }

        #[test]
        fn a_kickstart_that_times_out_is_pending() {
            let t = StubDir::new("agent-pending");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            fake.answer("kickstart", vec![Ok(fake_timed_out())]);
            assert_eq!(agent(&t, &fake).ensure_started(WANT), Ok(Started::Pending));
            assert_eq!(fake.calls(), vec![kick()]);

            // The same after a load.
            let t = StubDir::new("agent-pending-load");
            let fake = FakeLaunchctl::new();
            fake.answer("kickstart", vec![Ok(fake_timed_out())]);
            assert_eq!(agent(&t, &fake).ensure_started(WANT), Ok(Started::Pending));
            assert_eq!(fake.calls(), vec![out(), boot(&t.0), kick()]);
        }

        #[test]
        fn error_text_is_the_documented_one_with_one_line_of_stderr() {
            let t = StubDir::new("agent-text");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            let long = "x".repeat(400);
            fake.answer(
                "kickstart",
                vec![ran(5, &format!("first\tline {long}\nsecond line\n"))],
            );
            let err = agent(&t, &fake).ensure_started(WANT).unwrap_err();
            let stderr = crate::mcp::proto::one_line(&format!("first\tline {long}"));
            assert_eq!(stderr.chars().count(), 300);
            assert_eq!(
                err,
                format!(
                    "the refresh service could not be started: launchctl kickstart failed \
                     (5): {stderr}. If hxprobe is turned off in System Settings, General, \
                     Login Items & Extensions, turn it on, then call again. \
                     Log: /c/service.log"
                )
            );
            assert!(!err.contains("second line"));
        }

        #[test]
        fn a_killed_launchctl_has_no_status_number() {
            let t = StubDir::new("agent-killed");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            fake.answer("kickstart", vec![ran(NOT_LOADED, "")]);
            fake.answer("bootstrap", vec![Ok(fake_timed_out())]);
            let err = agent(&t, &fake).ensure_started(WANT).unwrap_err();
            assert!(
                err.contains("launchctl bootstrap failed (timed out). "),
                "{err}"
            );
            fake.answer(
                "bootstrap",
                vec![Ok(Ran {
                    stderr: "gone".into(),
                    ..Default::default()
                })],
            );
            let err = agent(&t, &fake).ensure_started(WANT).unwrap_err();
            assert!(
                err.contains("launchctl bootstrap failed (killed): gone. "),
                "{err}"
            );
        }

        fn print() -> Vec<String> {
            vec!["print".into(), "gui/501/l".into()]
        }

        #[test]
        fn uninstall_boots_out_and_removes_the_plist() {
            let t = StubDir::new("agent-uninstall");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            let msg = agent(&t, &fake).uninstall().unwrap();
            assert!(msg.contains("removed"), "{msg}");
            assert!(!plist_path(&t.0, "l").exists());
            assert_eq!(fake.calls(), vec![out()]);
            assert_eq!(fake.timeouts(), vec![RUN_TIMEOUT]);
        }

        #[test]
        fn uninstall_of_nothing_succeeds_and_says_so() {
            let t = StubDir::new("agent-uninstall-none");
            let fake = FakeLaunchctl::new();
            fake.answer("bootout", vec![ran(NOT_LOADED, "Boot-out failed: 113")]);
            let msg = agent(&t, &fake).uninstall().unwrap();
            assert!(msg.contains("was not installed"), "{msg}");
            assert_eq!(fake.calls(), vec![out()]);
            // A launchctl that cannot run is the same.
            fake.answer("bootout", vec![Err("no launchctl".into())]);
            let msg = agent(&t, &fake).uninstall().unwrap();
            assert!(msg.contains("was not installed"), "{msg}");
        }

        #[test]
        fn uninstall_twice_gives_the_same_result() {
            let t = StubDir::new("agent-uninstall-twice");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            fake.answer("bootout", vec![ran(0, ""), ran(NOT_LOADED, "")]);
            let mut a = agent(&t, &fake);
            assert!(a.uninstall().unwrap().contains("removed"));
            let second = a.uninstall().unwrap();
            assert!(second.contains("was not installed"), "{second}");
            assert_eq!(a.uninstall(), Ok(second));
            assert!(!plist_path(&t.0, "l").exists());
        }

        #[test]
        fn uninstall_of_a_plist_that_cannot_be_removed_is_an_error() {
            let t = StubDir::new("agent-uninstall-err");
            // A directory in place of the plist cannot be removed as a file.
            let path = plist_path(&t.0, "l");
            std::fs::create_dir_all(&path).unwrap();
            let fake = FakeLaunchctl::new();
            let err = agent(&t, &fake).uninstall().unwrap_err();
            assert!(err.contains(path.to_str().unwrap()), "{err}");
            assert!(path.exists());
        }

        fn view_of(t: &StubDir, fake: &FakeLaunchctl) -> proto::AgentView {
            agent(t, fake).view(WANT)
        }

        fn printed(code: i32, out: &str) -> Vec<Result<Ran, String>> {
            vec![Ok(fake_ran(code, out, ""))]
        }

        #[test]
        fn view_of_a_running_job() {
            let t = StubDir::new("agent-view-running");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            let out = super::sample_print("running", Some(4242), "77");
            fake.answer("print", printed(0, &out));
            assert_eq!(
                view_of(&t, &fake),
                proto::AgentView {
                    label: "l".into(),
                    plist: "current",
                    state: "running",
                    pid: Some(4242),
                    last_exit_code: Some(77),
                }
            );
            assert_eq!(fake.calls(), vec![print()]);
            assert_eq!(fake.timeouts(), vec![RUN_TIMEOUT]);
        }

        #[test]
        fn view_of_a_loaded_job_that_does_not_run() {
            let t = StubDir::new("agent-view-loaded");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            let out = super::sample_print("not running", None, "(never exited)");
            fake.answer("print", printed(0, &out));
            let v = view_of(&t, &fake);
            assert_eq!((v.state, v.pid, v.last_exit_code), ("loaded", None, None));
            // A pid printed with another state is still shown.
            let out = super::sample_print("spawn scheduled", Some(5), "1");
            fake.answer("print", printed(0, &out));
            let v = view_of(&t, &fake);
            assert_eq!(
                (v.state, v.pid, v.last_exit_code),
                ("loaded", Some(5), Some(1))
            );
        }

        #[test]
        fn view_of_an_unloaded_job() {
            let t = StubDir::new("agent-view-113");
            let fake = FakeLaunchctl::new();
            fake.answer("print", printed(NOT_LOADED, "Could not find service"));
            let v = view_of(&t, &fake);
            assert_eq!((v.plist, v.state), ("missing", "not installed"));
            install(&t, "<plist>old</plist>\n");
            let v = view_of(&t, &fake);
            assert_eq!((v.plist, v.state), ("differs", "not loaded"));
            install(&t, WANT);
            let v = view_of(&t, &fake);
            assert_eq!((v.plist, v.state, v.pid), ("current", "not loaded", None));
        }

        #[test]
        fn view_of_another_status_is_unknown() {
            let t = StubDir::new("agent-view-unknown");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            let out = super::sample_print("running", Some(1), "0");
            fake.answer("print", printed(1, &out));
            let v = view_of(&t, &fake);
            assert_eq!((v.state, v.pid, v.last_exit_code), ("unknown", None, None));
            fake.answer("print", vec![Ok(fake_timed_out())]);
            assert_eq!(view_of(&t, &fake).state, "unknown");
            fake.answer("print", vec![Err("no launchctl".into())]);
            assert_eq!(view_of(&t, &fake).state, "unknown");
        }

        #[test]
        fn view_holds_nothing_of_the_environment() {
            let t = StubDir::new("agent-view-secret");
            install(&t, WANT);
            let fake = FakeLaunchctl::new();
            let cases = [
                (0, "running"),
                (0, "not running"),
                (0, super::SECRET),
                (NOT_LOADED, ""),
                (3, ""),
            ];
            for (code, state) in cases {
                let out = super::sample_print(state, Some(7), super::SECRET);
                let err = format!("err {}", super::SECRET);
                fake.answer("print", vec![Ok(fake_ran(code, &out, &err))]);
                let v = view_of(&t, &fake);
                assert!(!format!("{v:?}").contains(super::SECRET), "{v:?}");
            }
        }

        #[test]
        fn a_launchctl_that_cannot_run_names_its_path() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("agent-norun");
            install(&t, WANT);
            let missing = t.0.join("no-launchctl");
            let mut a = Agent::new(
                "l".into(),
                t.0.clone(),
                501,
                Box::new(SystemLaunchctl::new(missing.clone())),
                PathBuf::from("/c/service.log"),
            );
            let err = a.ensure_started(WANT).unwrap_err();
            assert!(
                err.starts_with("the refresh service could not be started: "),
                "{err}"
            );
            assert!(err.contains(missing.to_str().unwrap()), "{err}");
        }
    }

    mod starter {
        use super::super::*;
        use super::StubDir;
        use crate::mcp::client::{StartOutcome, StartSpec, Starter};
        use crate::mcp::service;
        use crate::testutil::{fake_ran, fake_timed_out, FakeLaunchctl};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        use std::sync::atomic::{AtomicBool, Ordering};

        /// The spec of a start for the cache directory `c` of `t`, with the
        /// nine arguments of the client.
        fn spec(t: &StubDir) -> StartSpec {
            let dir = t.0.join("c");
            let mut args: Vec<OsString> = ["service", "--store", "/s/HxStore.hxd", "--cache-dir"]
                .iter()
                .map(OsString::from)
                .collect();
            args.push(dir.clone().into_os_string());
            for a in ["--refresh-secs", "900", "--idle-secs", "1800"] {
                args.push(a.into());
            }
            StartSpec {
                program: PathBuf::from("/p/hxprobe"),
                args,
                dir,
            }
        }

        /// A starter of the agent `l` of uid 501 in the home of `t`.
        fn starter(t: &StubDir, fake: &FakeLaunchctl) -> LaunchdStarter {
            LaunchdStarter::new("l".into(), t.0.clone(), 501, Box::new(fake.clone()))
        }

        fn verbs(fake: &FakeLaunchctl) -> Vec<String> {
            fake.calls().into_iter().map(|c| c[0].clone()).collect()
        }

        /// The pid of a process that existed and is gone.
        fn gone_pid() -> u32 {
            let mut c = std::process::Command::new("true").spawn().unwrap();
            let pid = c.id();
            c.wait().unwrap();
            pid
        }

        fn record(dir: &Path) -> PathBuf {
            dir.join(proto::EXIT_NAME)
        }

        /// Write the exit record `pid status` into `dir`, created 0700.
        fn put_record(dir: &Path, pid: u32, status: i32) {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            service::write_exit_record(dir, pid, status).unwrap();
        }

        /// Move the modification time of `path` back by `by`.
        fn age(path: &Path, by: Duration) {
            let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            f.set_modified(std::time::SystemTime::now() - by).unwrap();
        }

        /// Whether the exit record of `dir` was there at the last
        /// `kickstart`.
        fn record_seen_at_kickstart(fake: &FakeLaunchctl, dir: &Path) -> Arc<AtomicBool> {
            let seen = Arc::new(AtomicBool::new(false));
            let (s, path) = (Arc::clone(&seen), record(dir));
            fake.on(
                "kickstart",
                Box::new(move |_| {
                    s.store(path.exists(), Ordering::SeqCst);
                    None
                }),
            );
            seen
        }

        #[test]
        fn start_creates_the_cache_dir_and_a_private_log_then_runs_launchctl() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-start");
            let fake = FakeLaunchctl::new();
            let spec = spec(&t);
            assert!(!spec.dir.exists());
            starter(&t, &fake).start(&spec).unwrap();
            let m = std::fs::symlink_metadata(&spec.dir).unwrap();
            assert!(m.is_dir());
            assert_eq!(m.mode() & 0o777, 0o700);
            let log = std::fs::symlink_metadata(spec.dir.join(proto::LOG_NAME)).unwrap();
            assert!(log.is_file());
            assert_eq!(log.mode() & 0o777, 0o600);
            // The plist was missing: written, the old job booted out, the
            // new one loaded and started.
            assert_eq!(verbs(&fake), ["bootout", "bootstrap", "kickstart"]);
        }

        #[test]
        fn start_rotates_a_large_log() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-rotate");
            let fake = FakeLaunchctl::new();
            let spec = spec(&t);
            std::fs::create_dir_all(&spec.dir).unwrap();
            std::fs::set_permissions(&spec.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let log = spec.dir.join(proto::LOG_NAME);
            let f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&log)
                .unwrap();
            f.set_len(proto::LOG_ROTATE_BYTES + 1).unwrap();
            drop(f);
            starter(&t, &fake).start(&spec).unwrap();
            assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
            assert_eq!(
                std::fs::metadata(spec.dir.join(proto::LOG_OLD_NAME))
                    .unwrap()
                    .len(),
                proto::LOG_ROTATE_BYTES + 1
            );
        }

        #[test]
        fn start_writes_the_plist_of_the_spec() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-plist");
            let fake = FakeLaunchctl::new();
            let spec = spec(&t);
            starter(&t, &fake).start(&spec).unwrap();
            let log = spec.dir.join(proto::LOG_NAME);
            let want = plist("l", &spec.program, &spec.args, &log).unwrap();
            let text = std::fs::read_to_string(plist_path(&t.0, "l")).unwrap();
            assert_eq!(text, want);
            assert!(text.contains("<string>/p/hxprobe</string>"), "{text}");
            assert!(text.contains("<string>--idle-secs</string>"), "{text}");
            assert!(text.contains(&format!("<string>{}</string>", log.display())));
            // A second start finds it current: only `kickstart`.
            starter(&t, &fake).start(&spec).unwrap();
            assert_eq!(
                verbs(&fake),
                ["bootout", "bootstrap", "kickstart", "kickstart"]
            );
        }

        #[test]
        fn start_removes_a_record_whose_pid_is_gone_before_kickstart() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-gone");
            let fake = FakeLaunchctl::new();
            let spec = spec(&t);
            put_record(&spec.dir, gone_pid(), service::EXIT_PERMISSION);
            let seen = record_seen_at_kickstart(&fake, &spec.dir);
            let mut s = starter(&t, &fake);
            s.start(&spec).unwrap();
            assert!(!seen.load(Ordering::SeqCst));
            assert!(!record(&spec.dir).exists());
            assert_eq!(s.outcome(), StartOutcome::Running);
        }

        #[test]
        fn start_keeps_a_fresh_record_of_a_live_pid() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-alive");
            let fake = FakeLaunchctl::new();
            let spec = spec(&t);
            // That process is still exiting: its record is the outcome of
            // this start too.
            put_record(&spec.dir, std::process::id(), service::EXIT_PERMISSION);
            let seen = record_seen_at_kickstart(&fake, &spec.dir);
            let mut s = starter(&t, &fake);
            s.start(&spec).unwrap();
            assert!(seen.load(Ordering::SeqCst));
            assert_eq!(s.outcome(), StartOutcome::Denied);
        }

        #[test]
        fn start_removes_an_old_record_of_a_live_pid() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-old");
            let fake = FakeLaunchctl::new();
            let spec = spec(&t);
            // The pid lives again in another process (pid reuse): no false
            // `Denied` from it.
            put_record(&spec.dir, std::process::id(), service::EXIT_PERMISSION);
            age(
                &record(&spec.dir),
                proto::START_TIMEOUT + Duration::from_secs(5),
            );
            let seen = record_seen_at_kickstart(&fake, &spec.dir);
            let mut s = starter(&t, &fake);
            s.start(&spec).unwrap();
            assert!(!seen.load(Ordering::SeqCst));
            assert!(!record(&spec.dir).exists());
            assert_eq!(s.outcome(), StartOutcome::Running);
        }

        #[test]
        fn start_removes_a_garbled_record() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-garbled");
            let fake = FakeLaunchctl::new();
            let spec = spec(&t);
            put_record(&spec.dir, 1, 1);
            std::fs::write(record(&spec.dir), "garbage\n").unwrap();
            let seen = record_seen_at_kickstart(&fake, &spec.dir);
            starter(&t, &fake).start(&spec).unwrap();
            assert!(!seen.load(Ordering::SeqCst));
            assert!(!record(&spec.dir).exists());
        }

        /// The outcome of a start whose `kickstart` leaves the record
        /// `<gone pid> status`, as a service that exited at once does.
        fn outcome_of_status(status: i32) -> StartOutcome {
            let t = StubDir::new(&format!("st-outcome-{status}"));
            let fake = FakeLaunchctl::new();
            let spec = spec(&t);
            let (dir, pid) = (spec.dir.clone(), gone_pid());
            fake.on(
                "kickstart",
                Box::new(move |_| {
                    service::write_exit_record(&dir, pid, status).unwrap();
                    None
                }),
            );
            let mut s = starter(&t, &fake);
            s.start(&spec).unwrap();
            s.outcome()
        }

        #[test]
        fn outcome_follows_the_exit_record() {
            let _p = crate::testutil::process_lock();
            assert_eq!(outcome_of_status(service::EXIT_BUSY), StartOutcome::Lost);
            assert_eq!(
                outcome_of_status(service::EXIT_PERMISSION),
                StartOutcome::Denied
            );
            assert_eq!(
                outcome_of_status(1),
                StartOutcome::Failed("exit status: 1".into())
            );
        }

        #[test]
        fn outcome_without_a_record_is_running_then_lost_after_the_silent_peer_delay() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-silent");
            let fake = FakeLaunchctl::new();
            // The start blocks longer than the delay (launchd's throttle):
            // the delay counts from its return.
            fake.on(
                "kickstart",
                Box::new(|_| {
                    thread::sleep(proto::SILENT_PEER + Duration::from_millis(200));
                    None
                }),
            );
            let mut s = starter(&t, &fake);
            s.start(&spec(&t)).unwrap();
            let returned = Instant::now();
            assert_eq!(s.outcome(), StartOutcome::Running);
            // The wait is `proto::SILENT_PEER`, the client's restart wait.
            thread::sleep(proto::SILENT_PEER - Duration::from_secs(1));
            assert_eq!(s.outcome(), StartOutcome::Running);
            while returned.elapsed() < proto::SILENT_PEER {
                thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(s.outcome(), StartOutcome::Lost);
        }

        #[test]
        fn busy_only_while_a_timed_out_kickstart_is_pending() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-busy");
            let fake = FakeLaunchctl::new();
            let mut s = starter(&t, &fake);
            assert!(!s.busy());
            s.start(&spec(&t)).unwrap();
            assert!(!s.busy());
            assert_eq!(s.throttle, Duration::from_secs(THROTTLE_SECS));
            s.throttle = Duration::from_millis(300);
            fake.answer("kickstart", vec![Ok(fake_timed_out())]);
            s.start(&spec(&t)).unwrap();
            let calls = fake.calls().len();
            assert!(s.busy());
            assert_eq!(s.outcome(), StartOutcome::Running);
            assert!(s.busy());
            thread::sleep(Duration::from_millis(350));
            assert!(!s.busy());
            // No `launchctl` call while it was pending, nor to tell.
            assert_eq!(fake.calls().len(), calls);
        }

        #[test]
        fn own_services_are_those_of_this_version_and_access_is_not_shared() {
            let t = StubDir::new("st-own");
            let mut s = starter(&t, &FakeLaunchctl::new());
            let st = |version: &str| proto::ServiceStatus {
                version: version.into(),
                pid: 4242,
                ..Default::default()
            };
            assert!(s.is_own(&st(proto::VERSION)));
            assert!(!s.is_own(&st("0.0.1")));
            assert!(!s.shares_access());
        }

        #[test]
        fn a_failed_start_is_the_text_of_the_failed_step() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-fail");
            let fake = FakeLaunchctl::new();
            fake.answer(
                "bootstrap",
                vec![Ok(fake_ran(1, "", "Bootstrap failed: 1"))],
            );
            let spec = spec(&t);
            let e = starter(&t, &fake).start(&spec).unwrap_err();
            assert!(
                e.starts_with(
                    "the refresh service could not be started: launchctl bootstrap failed (1): \
                     Bootstrap failed: 1."
                ),
                "{e}"
            );
            assert!(
                e.ends_with(&format!(
                    "Log: {}",
                    spec.dir.join(proto::LOG_NAME).display()
                )),
                "{e}"
            );
        }

        #[test]
        fn view_shows_the_agent_of_the_spec_and_nothing_of_print() {
            let _p = crate::testutil::process_lock();
            let t = StubDir::new("st-view");
            let fake = FakeLaunchctl::new();
            let spec = spec(&t);
            let out = super::sample_print("running", Some(4242), "(never exited)");
            fake.answer("print", vec![Ok(fake_ran(0, &out, super::SECRET))]);
            let mut s = starter(&t, &fake);
            let v = s.view(&spec).unwrap();
            assert_eq!((v.label.as_str(), v.plist), ("l", "missing"));
            s.start(&spec).unwrap();
            let v = s.view(&spec).unwrap();
            assert_eq!(
                v,
                proto::AgentView {
                    label: "l".into(),
                    plist: "current",
                    state: "running",
                    pid: Some(4242),
                    last_exit_code: None,
                }
            );
            assert!(!format!("{v:?}").contains(super::SECRET), "{v:?}");
        }
    }
}
