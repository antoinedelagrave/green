//! The process contract with the `airdrop` binary from zemse/macos-airdrop.
//!
//! `airdrop list --json` prints one JSON document on stdout. `airdrop send --json --verbose`
//! prints one JSON event per line on stderr, mixed with human-readable lines, and the final
//! report on stdout. Every call is its own process: the private Sharing.framework delivers its
//! callbacks on the main run loop, which the TUI's event loop also needs, and a crash in
//! private API code stays out of the terminal.

use std::io::{self, BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::{env, thread};

use serde_json::Value;

pub const INSTALL_HINT: &str =
    "cargo install --git https://github.com/zemse/macos-airdrop --rev 6f1a9db --locked";
const SCAN_SECS: &str = "4";
/// The backend's default is 150 s. An AirDrop code (macOS 26.2+, receiver without us in its
/// contacts) adds a human relay of six digits, so this side never cuts it off; sharingd keeps
/// its own limits and fails the transfer after 3 wrong codes.
pub const SEND_TIMEOUT_SECS: &str = "300";

/// Bytes sent and total bytes of a transfer.
pub type Progress = (u64, u64);

/// How a transfer ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    /// Declined by the receiver, or canceled here.
    Canceled,
    /// Error, timeout, or the backend refused the input.
    Failed,
}

/// What the worker threads report to the main thread.
#[derive(Debug)]
pub enum Msg {
    Scan(Result<Value, String>),
    Stage {
        index: usize,
        stage: String,
        progress: Option<Progress>,
    },
    Done {
        index: usize,
        outcome: Outcome,
        summary: String,
    },
    /// The payload's zip is ready (`archive`): its size, or why it failed.
    Packed {
        result: Result<u64, String>,
    },
}

#[derive(Clone, Debug)]
pub struct Backend {
    bin: String,
}

impl Backend {
    pub fn new(bin: impl Into<String>) -> Self {
        Self { bin: bin.into() }
    }

    /// `$AIRDROP_BIN`, else `airdrop` on PATH (other tools ship a binary of the same name).
    pub fn from_env() -> Self {
        Self::new(env::var("AIRDROP_BIN").unwrap_or_else(|_| "airdrop".into()))
    }

    fn spawn_error(&self, e: io::Error) -> String {
        format!("cannot run {}: {e} (install: {INSTALL_HINT})", self.bin)
    }

    /// One discovery pass: Bonjour browse for SCAN_SECS, then the backend asks each receiver
    /// about itself (up to 4 s more). `--debug` adds every Apple device heard over Bluetooth.
    pub fn scan(&self) -> Result<Value, String> {
        let out = Command::new(&self.bin)
            .args(["list", "--json", "--wait", SCAN_SECS, "--debug"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| self.spawn_error(e))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
        serde_json::from_slice(&out.stdout).map_err(|e| format!("bad list output: {e}"))
    }

    /// Remembers `name` for receiver `id` (`airdrop name`, stored in ~/.airdrop/known.json).
    /// The backend shows it, marked remembered, while the receiver withholds its own name; it
    /// matches the receiver again by its link-local address, which can rotate.
    pub fn name(&self, id: &str, name: &str) -> Result<(), String> {
        let out = Command::new(&self.bin)
            .args(["name", "--", id, name])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| self.spawn_error(e))?;
        match out.status.success() {
            true => Ok(()),
            false => Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
        }
    }

    /// Rescans back to back on its own thread until the receiving end hangs up. Idles while
    /// `paused` is set (transfers running: both open an SFBrowser in sharingd).
    pub fn spawn_scanner(self, tx: Sender<Msg>, paused: Arc<AtomicBool>) {
        thread::spawn(move || {
            loop {
                if paused.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
                let res = self.scan();
                let failed = res.is_err();
                if tx.send(Msg::Scan(res)).is_err() {
                    return;
                }
                if failed {
                    thread::sleep(Duration::from_secs(5));
                }
            }
        });
    }

    /// Starts `airdrop send` to receiver `id` as transfer `index`. Reports `Stage` messages
    /// while it runs, then exactly one `Done`. The handle lets the caller kill it.
    pub fn send(
        &self,
        index: usize,
        id: &str,
        items: &[String],
        tx: Sender<Msg>,
    ) -> Result<Arc<Mutex<Child>>, String> {
        // Items are absolute paths or scheme URLs and `--` ends options: nothing reads as a flag.
        let mut child = Command::new(&self.bin)
            .args([
                "send",
                "--json",
                "--verbose",
                "--timeout",
                SEND_TIMEOUT_SECS,
                "--",
                id,
            ])
            .args(items)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| self.spawn_error(e))?;
        let out = child.stdout.take().expect("stdout is piped");
        let err = child.stderr.take().expect("stderr is piped");
        let child = Arc::new(Mutex::new(child));
        let handle = Arc::clone(&child);
        thread::spawn(move || {
            let mut last_text = String::new();
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                match parse_event(&line) {
                    Some((stage, progress)) => {
                        let _ = tx.send(Msg::Stage {
                            index,
                            stage,
                            progress,
                        });
                    }
                    None => last_text = line,
                }
            }
            let mut report = String::new();
            let _ = BufReader::new(out).read_to_string(&mut report);
            // Locked only once both pipes are closed, so a kill from the UI never waits on it.
            let _ = child.lock().unwrap_or_else(PoisonError::into_inner).wait();
            let (outcome, summary) = summary(&report, &last_text);
            let _ = tx.send(Msg::Done {
                index,
                outcome,
                summary,
            });
        });
        Ok(handle)
    }
}

/// One stderr line of `send --verbose`: the event name and any byte progress, or `None` for
/// the human-readable lines mixed in.
pub fn parse_event(line: &str) -> Option<(String, Option<Progress>)> {
    let ev: Value = serde_json::from_str(line).ok()?;
    if !ev.is_object() {
        return None;
    }
    let d = &ev["data"];
    let progress = d["BytesCopied"]
        .as_u64()
        .zip(d["TotalBytes"].as_u64().filter(|&t| t > 0));
    // Codes the backend has no name for are kept, to learn what sharingd sends.
    let stage = match ev["event"].as_str() {
        Some("unknown") | None => format!("event {}", ev["code"]),
        Some(s) => s.to_owned(),
    };
    Some((stage, progress))
}

/// How a transfer ended and its final message, from the backend's JSON report, or from its
/// last human-readable line when it gave no report (bad input, killed).
pub fn summary(report: &str, last_text: &str) -> (Outcome, String) {
    let Ok(r) = serde_json::from_str::<Value>(report) else {
        return match last_text {
            "" => (Outcome::Canceled, "canceled".into()),
            t => (Outcome::Failed, t.into()),
        };
    };
    let stage = r["stage"].as_str().unwrap_or("start");
    let n = r["items"].as_array().map_or(0, Vec::len);
    match r["outcome"].as_str() {
        Some("finished") => (Outcome::Sent, format!("sent {n} item(s)")),
        Some("canceled") => (Outcome::Canceled, "declined or canceled".into()),
        Some("timed_out") => (
            Outcome::Failed,
            format!("timed out at {stage} (unreachable or nobody answered)"),
        ),
        _ => {
            let err = &r["error"];
            let why = err
                .as_object()
                .and_then(|m| m.values().find_map(|e| e["description"].as_str()))
                .map_or_else(|| err.to_string(), str::to_owned);
            (Outcome::Failed, format!("failed at {stage}: {why}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::mpsc;

    use super::*;
    use crate::testutil::{fake_backend, recv};

    #[test]
    fn parses_events() {
        let p = parse_event(
            r#"{"code":7,"data":{"BytesCopied":5,"TotalBytes":10},"event":"progress"}"#,
        );
        assert_eq!(p, Some(("progress".into(), Some((5, 10)))));
        assert_eq!(
            parse_event(r#"{"code":11,"data":{},"event":"connecting"}"#),
            Some(("connecting".into(), None))
        );
        // Zero total would divide by zero downstream.
        let zero = parse_event(r#"{"data":{"BytesCopied":0,"TotalBytes":0},"event":"progress"}"#);
        assert_eq!(zero, Some(("progress".into(), None)));
        assert_eq!(
            parse_event(r#"{"code":15,"data":{},"event":"unknown"}"#)
                .unwrap()
                .0,
            "event 15"
        );
    }

    #[test]
    fn ignores_human_lines() {
        assert_eq!(parse_event("connecting…"), None);
        assert_eq!(parse_event(" 30%  3.0 MB of 10.0 MB"), None);
        assert_eq!(parse_event("100"), None);
        assert_eq!(parse_event(""), None);
    }

    #[test]
    fn summarises_reports() {
        let r = |o: &str| format!(r#"{{"outcome":"{o}","stage":"connecting","items":["a","b"]}}"#);
        let sent = (Outcome::Sent, "sent 2 item(s)".to_owned());
        assert_eq!(summary(&r("finished"), ""), sent);
        let declined = (Outcome::Canceled, "declined or canceled".to_owned());
        assert_eq!(summary(&r("canceled"), ""), declined);
        let (outcome, text) = summary(&r("timed_out"), "");
        assert_eq!(outcome, Outcome::Failed);
        assert!(text.starts_with("timed out at connecting"));
        let failed = r#"{"outcome":"failed","stage":"waiting_for_answer","error":{"Error":{"description":"Pin Pairing failed"}}}"#;
        assert_eq!(
            summary(failed, "").1,
            "failed at waiting_for_answer: Pin Pairing failed"
        );
        let opaque = r#"{"outcome":"failed","stage":"started","error":{"code":5}}"#;
        assert_eq!(
            summary(opaque, ""),
            (
                Outcome::Failed,
                r#"failed at started: {"code":5}"#.to_owned()
            )
        );
    }

    #[test]
    fn summary_without_report_uses_last_line() {
        let refused = "error: \"x\" is neither a file nor a URL";
        assert_eq!(summary("", refused), (Outcome::Failed, refused.to_owned()));
        assert_eq!(summary("", ""), (Outcome::Canceled, "canceled".to_owned()));
    }

    #[test]
    fn scan_returns_backend_json() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(
            tmp.path(),
            r#"[ "$*" = "list --json --wait 4 --debug" ] && echo '{"peers":[]}'"#,
        );
        assert_eq!(
            Backend::new(bin).scan().unwrap(),
            serde_json::json!({"peers": []})
        );
    }

    #[test]
    fn scan_reports_backend_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(tmp.path(), "echo 'Bluetooth access denied' >&2; exit 1");
        assert_eq!(
            Backend::new(bin).scan().unwrap_err(),
            "Bluetooth access denied"
        );
    }

    #[test]
    fn names_a_receiver() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(tmp.path(), r#"echo "$@" > "$(dirname "$0")/args""#);
        Backend::new(bin).name("abc123", "Mum's iPhone").unwrap();
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert_eq!(args.trim(), "name -- abc123 Mum's iPhone");
    }

    #[test]
    fn naming_reports_backend_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(tmp.path(), "echo 'cannot write known.json' >&2; exit 1");
        let e = Backend::new(bin).name("a", "b").unwrap_err();
        assert_eq!(e, "cannot write known.json");
    }

    #[test]
    fn missing_binary_says_how_to_install() {
        let e = Backend::new("/nonexistent/airdrop").scan().unwrap_err();
        assert!(e.contains(INSTALL_HINT), "{e}");
    }

    #[test]
    fn send_streams_stages_then_one_done() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(
            tmp.path(),
            r#"echo "$@" > "$(dirname "$0")/args"
echo '{"code":11,"data":{},"event":"connecting"}' >&2
echo 'connecting…' >&2
echo '{"code":7,"data":{"BytesCopied":5,"TotalBytes":10},"event":"progress"}' >&2
echo '{"outcome":"finished","items":["a","b"],"stage":"progress"}'"#,
        );
        let (tx, rx) = mpsc::channel();
        let items = ["/tmp/a b".to_owned(), "https://example.com".to_owned()];
        Backend::new(bin).send(3, "abc123", &items, tx).unwrap();

        let got: Vec<String> = (0..3).map(|_| format!("{:?}", recv(&rx))).collect();
        assert_eq!(
            got,
            [
                r#"Stage { index: 3, stage: "connecting", progress: None }"#,
                r#"Stage { index: 3, stage: "progress", progress: Some((5, 10)) }"#,
                r#"Done { index: 3, outcome: Sent, summary: "sent 2 item(s)" }"#,
            ]
        );
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert_eq!(
            args.trim(),
            "send --json --verbose --timeout 300 -- abc123 /tmp/a b https://example.com"
        );
    }

    #[test]
    fn send_without_report_reports_backend_error() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(tmp.path(), "echo 'error: nothing to send' >&2; exit 1");
        let (tx, rx) = mpsc::channel();
        Backend::new(bin).send(0, "id", &[], tx).unwrap();
        assert!(
            matches!(recv(&rx), Msg::Done { outcome: Outcome::Failed, summary, .. } if summary == "error: nothing to send")
        );
    }

    #[test]
    fn killed_send_ends_with_done() {
        let tmp = tempfile::tempdir().unwrap();
        // `exec` so the kill reaches the process holding the pipes, as with the real backend.
        let bin = fake_backend(
            tmp.path(),
            r#"echo '{"event":"connecting"}' >&2; exec sleep 30"#,
        );
        let (tx, rx) = mpsc::channel();
        let child = Backend::new(bin).send(0, "id", &[], tx).unwrap();
        assert!(matches!(recv(&rx), Msg::Stage { .. }));
        child.lock().unwrap().kill().unwrap();
        assert!(matches!(
            recv(&rx),
            Msg::Done { outcome: Outcome::Canceled, summary, .. } if summary == "canceled"
        ));
    }
}
