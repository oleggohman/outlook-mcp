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

use crate::mcp::client;

/// Label of the agent for the default cache directory; the label of any
/// other directory is this, a dot and a hash of the directory.
pub const LABEL: &str = "io.github.oleggohman.hxprobe.service";

/// `ThrottleInterval` of the agent, in seconds. launchd spawns a job no
/// sooner than this after its previous spawn, and `kickstart` blocks for
/// that wait: 10 s by default (Task 1 spike: up to 10.02 s), about 1 s with
/// the key set to 1 (Task 1b spike: at most 1.03 s; 0 is raised to 1).
pub const THROTTLE_SECS: u64 = 1;

/// The label of the agent for `cache_dir`, an absolute path:
/// [`LABEL`] for `default_dir`, otherwise [`LABEL`], a dot and the FNV-1a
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
/// of file that a process it left behind would hold off.
const DRAIN: Duration = Duration::from_millis(100);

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
}
