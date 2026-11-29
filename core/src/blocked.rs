//! What the macOS sandbox blocked in restricted tabs. Every deny rule of a tab's profile
//! carries the tab's tag (see `sandbox::profile`), which the kernel prints as the last line
//! of its log message; `log stream` hands those messages over as they happen.
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader};
use std::process::{Command, Stdio};

/// Different things reported per tab; what is blocked after that is not.
const MAX_PER_TAB: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct Blocked {
    /// The program, such as "node"; it names itself, so it is a label only.
    pub process: String,
    /// Seatbelt's name, such as "file-write-create" or "network-outbound".
    pub operation: String,
    pub target: String,
}

/// The tag for a tab, unique among running tines.
pub fn tag(pty_id: u32) -> String {
    format!("tine:{}-{pty_id}", std::process::id())
}

/// One `log stream --style ndjson` line: the tab it is about, and what was blocked.
fn parse(line: &str) -> Option<(u32, Blocked)> {
    let json: serde_json::Value = serde_json::from_str(line).ok()?;
    // Only the last line is the kernel's: a path can hold line breaks and a fake tag.
    let (message, tag) = json["eventMessage"].as_str()?.rsplit_once('\n')?;
    let pty_id = tag
        .strip_prefix(&format!("tine:{}-", std::process::id()))?
        .parse()
        .ok()?;
    // "Sandbox: cat(86038) deny(1) file-read-data /some/path"; also "2 duplicate reports for
    // Sandbox: ...", which repeats an earlier one.
    let (process, rest) = message.strip_prefix("Sandbox: ")?.split_once(" deny(")?;
    let (operation, target) = rest
        .split_once(") ")?
        .1
        .split_once(' ')
        .unwrap_or((rest.split_once(") ")?.1, ""));
    let clean = |s: &str| s.replace(char::is_control, "?");
    Some((
        pty_id,
        Blocked {
            process: clean(process.rsplit_once('(').map_or(process, |(name, _)| name)),
            operation: clean(operation),
            target: clean(target),
        },
    ))
}

/// Calls `on_blocked` once for each different thing blocked in a tab of this process, for as
/// long as this process lives. Does nothing where there is no `log` (Linux).
pub fn watch(mut on_blocked: impl FnMut(u32, Blocked) + Send + 'static) -> io::Result<()> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let predicate = format!(
        "sender == \"Sandbox\" AND eventMessage CONTAINS \"tine:{}-\"",
        std::process::id()
    );
    // `log stream` would outlive a crashed tine. The shell holds a pipe from tine and stops
    // it when that closes, however tine ends.
    let mut child = Command::new("/bin/sh")
        .args(["-c", "\"$@\" & exec >/dev/null; cat; kill $!", "sh"])
        .args(["/usr/bin/log", "stream", "--style", "ndjson", "--predicate"])
        .arg(predicate)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let out = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    std::thread::spawn(move || {
        let mut seen: HashMap<u32, HashSet<Blocked>> = HashMap::new();
        for line in BufReader::new(out).split(b'\n').map_while(Result::ok) {
            let Some((id, b)) = parse(&String::from_utf8_lossy(&line)) else {
                continue;
            };
            let tab = seen.entry(id).or_default();
            if tab.len() < MAX_PER_TAB && tab.insert(b.clone()) {
                on_blocked(id, b);
            }
        }
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(message: &str) -> String {
        serde_json::json!({ "eventMessage": message }).to_string()
    }

    #[test]
    fn reads_the_kernels_message_and_not_a_tag_in_a_path() {
        let (mine, other) = (tag(7), tag(8));
        let (id, b) = parse(&line(&format!(
            "Sandbox: my (odd) tool(12) deny(1) file-write-create /a/we ird\n{mine}"
        )))
        .unwrap();
        assert_eq!(id, 7);
        assert_eq!(b.process, "my (odd) tool");
        assert_eq!(b.operation, "file-write-create");
        assert_eq!(b.target, "/a/we ird");
        // A file named with another tab's tag is still reported for the tab that made it.
        let (id, b) = parse(&line(&format!(
            "Sandbox: sh(1) deny(1) file-write-create /a\n{other}\n{mine}"
        )))
        .unwrap();
        assert_eq!((id, b.target), (7, format!("/a?{other}")));
        let (_, b) = parse(&line(&format!(
            "Sandbox: x(1) deny(1) appleevent-send\n{mine}"
        )))
        .unwrap();
        assert_eq!(
            (b.operation.as_str(), b.target.as_str()),
            ("appleevent-send", "")
        );
        for skip in [
            format!("2 duplicate reports for Sandbox: sh(1) deny(1) x /a\n{mine}"),
            "Sandbox: sh(1) deny(1) file-read-data /a\ntine:1-7".into(),
            "Sandbox: sh(1) deny(1) file-read-data /a".into(),
        ] {
            assert_eq!(parse(&line(&skip)), None, "{skip}");
        }
        assert_eq!(parse("Filtering the log data using ..."), None);
    }
}
