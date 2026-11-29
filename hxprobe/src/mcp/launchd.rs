//! The per-user LaunchAgent that runs `hxprobe service` on macOS.
//!
//! A job started by launchd is its own responsible process, so the Full
//! Disk Access grant of the program applies whatever app runs the MCP
//! server. The agent is an on-demand job (no `RunAtLoad`, no `KeepAlive`)
//! that the client starts with `launchctl kickstart`. The plist is written
//! and compared as text; nothing parses a plist.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
