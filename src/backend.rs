//! The process contracts with this binary's two other roles (normally this very binary;
//! `$GREEN_AGENT` in tests).
//!
//! The agent (`--agent`) runs as long as the TUI: every line it prints on stdout is a
//! snapshot of the room (`Room::snapshot`), or `{"error": ...}`;
//! it reads commands on stdin and exits when stdin closes. A send (`--send ID ITEM...`)
//! prints one JSON event per line on stderr and its report on stdout, and stops the transfer
//! when stdin closes. Each is its own process: the private Sharing.framework delivers its
//! callbacks on the main run loop, which the TUI's event loop also needs, and a crash in
//! private API code stays out of the terminal.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{env, thread};

use serde_json::{Value, json};

/// Wait before starting a new agent after one died; doubled, up to `MAX_RESTART`, while
/// agents die young (a permanent error should not mean a new process every 2 s).
const RESTART: Duration = Duration::from_secs(2);
const MAX_RESTART: Duration = Duration::from_secs(60);
/// An agent that lived this long died of something new: back to `RESTART`.
const YOUNG: Duration = Duration::from_secs(10);
/// The agent prints at least every second; this much silence means it is stuck.
const STALL: Duration = Duration::from_secs(10);
/// Allowed before the first line instead: macOS checks a new or updated binary on its first
/// launch, which took seconds on a loaded machine.
const STARTUP: Duration = Duration::from_secs(30);

/// Held around every child spawn. On macOS, std creates a pipe and marks it close-on-exec in
/// two steps, so a child spawned on another thread in between would inherit the other
/// child's pipe: then an agent may never see its stdin close, or a send never end.
static SPAWN: Mutex<()> = Mutex::new(());

/// Spawns `cmd` under `SPAWN`.
pub fn spawn(cmd: &mut Command) -> io::Result<Child> {
    let _one_at_a_time = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    cmd.spawn()
}

/// How long to wait before the next agent, after one that ran for `lived`.
fn next_restart(prev: Duration, lived: Duration) -> Duration {
    match lived < YOUNG {
        true => (prev * 2).clamp(RESTART, MAX_RESTART),
        false => RESTART,
    }
}
/// A send asked to stop withdraws the prompt and ends within about 2 s; one still running
/// after this is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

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

/// Messages in order, with each run of snapshots cut to its last: every snapshot is the
/// whole room, so a backlog (the UI busy, a stalled terminal) is worth only the newest.
pub fn latest_scans(msgs: impl IntoIterator<Item = Msg>) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    for m in msgs {
        if let (Msg::Scan(Ok(_)), Some(Msg::Scan(Ok(_)))) = (&m, out.last()) {
            out.pop();
        }
        out.push(m);
    }
    out
}

#[derive(Clone, Debug)]
pub struct Backend {
    /// What runs as `<exe> --agent` and `<exe> --send`.
    exe: String,
    /// The running agent's stdin, for commands.
    agent_in: Arc<Mutex<Option<ChildStdin>>>,
    /// `STALL`, shorter in tests.
    stall: Duration,
    /// `STOP_GRACE`, shorter in tests.
    grace: Duration,
}

impl Backend {
    pub fn new(exe: impl Into<String>) -> Self {
        Self {
            exe: exe.into(),
            agent_in: Arc::default(),
            stall: STALL,
            grace: STOP_GRACE,
        }
    }

    /// `$GREEN_AGENT`, else this very binary.
    pub fn from_env() -> Self {
        Self::new(
            env::var("GREEN_AGENT")
                .ok()
                .or_else(|| env::current_exe().ok().map(|p| p.display().to_string()))
                .unwrap_or_else(|| "green".into()),
        )
    }

    /// With a shorter `grace`, for tests of sends that ignore `stop`.
    #[cfg(test)]
    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// Stops a send started by `send`: closing its stdin makes it cancel the transfer, so the
    /// receiver's prompt is withdrawn, and report `stopped`. One still running after `grace`
    /// (stuck in private code) is killed.
    pub fn stop(&self, child: &Arc<Mutex<Child>>) {
        let stdin = child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stdin
            .take();
        let Some(stdin) = stdin else {
            return; // Asked already.
        };
        drop(stdin);
        let (child, deadline) = (Arc::clone(child), Instant::now() + self.grace);
        thread::spawn(move || end_by(&child, deadline));
    }

    /// For quitting, after `stop`: waits for the sends to end, killing those still running
    /// after the grace, as no thread of `stop`'s outlives the TUI to do it.
    pub fn wait_all<'a>(&self, children: impl IntoIterator<Item = &'a Arc<Mutex<Child>>>) {
        let deadline = Instant::now() + self.grace;
        for child in children {
            end_by(child, deadline);
        }
    }

    /// Asks the agent to remember `name` for receiver `id`, which withholds its own. The
    /// agent keeps it in ~/.airdrop/known.json and the next snapshot shows it.
    pub fn name(&self, id: &str, name: &str) -> Result<(), String> {
        let mut slot = self.agent_in.lock().unwrap_or_else(PoisonError::into_inner);
        let stdin = slot.as_mut().ok_or("discovery is not running")?;
        // One write of the whole line: the agent reads lines.
        let line = format!("{}\n", json!({"label": {"id": id, "name": name}}));
        stdin
            .write_all(line.as_bytes())
            .map_err(|e| format!("cannot reach discovery: {e}"))
    }

    /// Keeps an agent running on its own thread until the receiving end hangs up, sending a
    /// `Scan` per snapshot; when one dies or hangs, says why and starts another.
    pub fn spawn_agent(self, tx: Sender<Msg>) {
        thread::spawn(move || {
            let mut wait = Duration::ZERO;
            loop {
                let started = Instant::now();
                let Some(why) = self.run_agent(&tx) else {
                    return;
                };
                if tx.send(Msg::Scan(Err(why))).is_err() {
                    return;
                }
                wait = next_restart(wait, started.elapsed());
                thread::sleep(wait);
            }
        });
    }

    /// Runs one agent to its end and returns why it ended, or `None` once nobody listens.
    fn run_agent(&self, tx: &Sender<Msg>) -> Option<String> {
        let spawned = spawn(
            Command::new(&self.exe)
                .arg("--agent")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => return Some(format!("cannot start discovery ({}): {e}", self.exe)),
        };
        *self.agent_in.lock().unwrap_or_else(PoisonError::into_inner) = child.stdin.take();
        let err = child.stderr.take().expect("stderr is piped");
        // Drained on the side, so a chatty agent never blocks on a full pipe; only the last
        // line is kept, as the agent may run for days.
        let stderr = thread::spawn(move || {
            BufReader::new(err)
                .lines()
                .map_while(Result::ok)
                .filter(|l| !l.trim().is_empty())
                .last()
        });
        // Read on the side too, so silence can be timed.
        let out = child.stdout.take().expect("stdout is piped");
        let (lines_tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if lines_tx.send(line).is_err() {
                    return;
                }
            }
        });
        let mut why = None;
        let mut started = false;
        loop {
            let silence = if started { self.stall } else { STARTUP };
            let line = match lines.recv_timeout(silence) {
                Ok(line) => {
                    started = true;
                    line
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    why = Some("discovery stopped responding".to_owned());
                    let _ = child.kill();
                    break;
                }
            };
            let msg = match serde_json::from_str::<Value>(&line) {
                Ok(v) => match v["error"].as_str() {
                    // It exits right after; reported once, below.
                    Some(e) => {
                        why = Some(e.to_owned());
                        continue;
                    }
                    None => Msg::Scan(Ok(v)),
                },
                Err(e) => Msg::Scan(Err(format!("bad snapshot from discovery: {e}"))),
            };
            if tx.send(msg).is_err() {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
        *self.agent_in.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let status = child.wait();
        let last = stderr.join().ok().flatten();
        Some(why.unwrap_or_else(|| match last {
            Some(last) => format!("discovery stopped: {last}"),
            None => format!(
                "discovery stopped ({})",
                status.map_or("?".into(), |s| s.to_string())
            ),
        }))
    }

    /// Starts `<exe> --send` to receiver `id` as transfer `index`. Reports `Stage` messages
    /// while it runs, then exactly one `Done`. The handle is for `stop`.
    pub fn send(
        &self,
        index: usize,
        id: &str,
        items: &[String],
        tx: Sender<Msg>,
    ) -> Result<Arc<Mutex<Child>>, String> {
        // The sender takes no options: an ID or item starting with `-` is refused there.
        let mut child = spawn(
            Command::new(&self.exe)
                .arg("--send")
                .arg(id)
                .args(items)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .map_err(|e| format!("cannot run {}: {e}", self.exe))?;
        let out = child.stdout.take().expect("stdout is piped");
        let err = child.stderr.take().expect("stderr is piped");
        let child = Arc::new(Mutex::new(child));
        let handle = Arc::clone(&child);
        // Both pipes drain at once: the report can outgrow the pipe while stderr is open.
        let report = thread::spawn(move || {
            let mut report = String::new();
            let _ = BufReader::new(out).read_to_string(&mut report);
            report
        });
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
            let report = report.join().unwrap_or_default();
            // Locked only once both pipes are closed, so a kill from the UI never waits on it.
            let (status, asked) = {
                let mut c = child.lock().unwrap_or_else(PoisonError::into_inner);
                // Before `wait`, which closes stdin itself.
                let asked = c.stdin.is_none();
                (c.wait(), asked)
            };
            // Silent and not told to stop: it died (a crash in private code), not canceled.
            if last_text.is_empty() && !asked {
                last_text = match status {
                    Ok(s) => format!("ended without a report ({s})"),
                    Err(e) => format!("ended without a report ({e})"),
                };
            }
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

/// Returns once `child` has ended, killed if it still runs at `deadline`.
fn end_by(child: &Mutex<Child>, deadline: Instant) {
    loop {
        {
            let mut c = child.lock().unwrap_or_else(PoisonError::into_inner);
            match c.try_wait() {
                Ok(None) if Instant::now() < deadline => {}
                Ok(None) => {
                    let _ = c.kill();
                    let _ = c.wait();
                    return;
                }
                _ => return,
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// One stderr line of `green --send`: the event name and any byte progress, or `None` for a
/// plain error line.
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
        Some("stopped") => (Outcome::Canceled, "canceled".into()),
        Some("canceled") => (Outcome::Canceled, "declined or canceled by them".into()),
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
    use crate::testutil::{fake_backend, recv, written};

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
        let declined = (Outcome::Canceled, "declined or canceled by them".to_owned());
        assert_eq!(summary(&r("canceled"), ""), declined);
        let ours = (Outcome::Canceled, "canceled".to_owned());
        assert_eq!(summary(&r("stopped"), ""), ours);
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
    fn agent_streams_snapshots_and_is_restarted() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(
            tmp.path(),
            r#"[ "$1" = --agent ] || exit 9
echo '{"peers":[]}'
echo 'not json'
echo '{"error":"Bonjour browse failed"}'
exit 1"#,
        );
        let (tx, rx) = mpsc::channel();
        Backend::new(bin).spawn_agent(tx);
        assert!(matches!(recv(&rx), Msg::Scan(Ok(v)) if v["peers"] == json!([])));
        assert!(matches!(recv(&rx), Msg::Scan(Err(e)) if e.starts_with("bad snapshot")));
        assert!(matches!(recv(&rx), Msg::Scan(Err(e)) if e == "Bonjour browse failed"));
        // A new agent, after RESTART.
        assert!(matches!(recv(&rx), Msg::Scan(Ok(_))));
    }

    #[test]
    fn a_backlog_of_snapshots_is_worth_its_newest() {
        let scan = |n: u64| Msg::Scan(Ok(json!({"n": n})));
        let msgs = vec![
            scan(1),
            scan(2),
            Msg::Scan(Err("e".into())),
            scan(3),
            scan(4),
        ];
        let got: Vec<String> = latest_scans(msgs)
            .iter()
            .map(|m| format!("{m:?}"))
            .collect();
        assert_eq!(got.len(), 3);
        assert!(
            got[0].contains("Number(2)")
                && got[1].contains("\"e\"")
                && got[2].contains("Number(4)"),
            "{got:?}"
        );
    }

    #[test]
    fn a_silent_agent_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        // `exec`: sleep keeps stdout open and says nothing, like a hung agent. However slow the
        // fake is to start (seconds on a loaded Mac), the window only opens at its first line.
        let bin = fake_backend(tmp.path(), r#"echo '{"peers":[]}'; exec sleep 30"#);
        let mut b = Backend::new(bin);
        b.stall = Duration::from_millis(300);
        let (tx, rx) = mpsc::channel();
        b.spawn_agent(tx);
        let first = recv(&rx);
        assert!(matches!(first, Msg::Scan(Ok(_))), "{first:?}");
        let then = recv(&rx);
        assert!(
            matches!(&then, Msg::Scan(Err(e)) if e == "discovery stopped responding"),
            "{then:?}"
        );
    }

    #[test]
    fn agents_that_die_young_are_restarted_ever_more_slowly() {
        let young = Duration::from_secs(1);
        let waits: Vec<u64> =
            std::iter::successors(Some(Duration::ZERO), |w| Some(next_restart(*w, young)))
                .skip(1)
                .take(7)
                .map(|w| w.as_secs())
                .collect();
        assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(
            next_restart(MAX_RESTART, YOUNG),
            RESTART,
            "a long life resets it"
        );
    }

    #[test]
    fn a_dead_agent_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(tmp.path(), "echo 'thread main panicked' >&2; exit 101");
        let (tx, rx) = mpsc::channel();
        let backend = Backend::new(bin);
        backend.clone().spawn_agent(tx);
        assert!(
            matches!(recv(&rx), Msg::Scan(Err(e)) if e == "discovery stopped: thread main panicked")
        );
        // Its stdin went with it: a label says so rather than vanish into a dead pipe.
        assert_eq!(
            backend.name("a", "Mum").unwrap_err(),
            "discovery is not running"
        );
        let (tx, rx) = mpsc::channel();
        Backend::new("/nonexistent/agent").spawn_agent(tx);
        assert!(matches!(recv(&rx), Msg::Scan(Err(e)) if e.starts_with("cannot start discovery")));
    }

    #[test]
    fn a_missing_binary_is_an_error_not_a_panic() {
        let (tx, _rx) = mpsc::channel();
        let e = Backend::new("/nonexistent/green")
            .send(0, "id", &[], tx)
            .unwrap_err();
        assert!(e.starts_with("cannot run /nonexistent/green"), "{e}");
    }

    #[test]
    fn labels_go_to_the_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(
            tmp.path(),
            // No `exec`: the shell keeps stdout open, as a live agent does.
            r#"echo '{"peers":[]}'; cat > "$(dirname "$0")/commands""#,
        );
        let b = Backend::new(bin);
        assert_eq!(b.name("a", "Mum").unwrap_err(), "discovery is not running");
        let (tx, rx) = mpsc::channel();
        b.clone().spawn_agent(tx);
        assert!(matches!(recv(&rx), Msg::Scan(Ok(_))));
        b.name("abc123", "Mum's iPhone").unwrap();
        let got = written(&tmp.path().join("commands"));
        let cmd: Value = serde_json::from_str(got.trim()).unwrap();
        assert_eq!(
            cmd,
            json!({"label": {"id": "abc123", "name": "Mum's iPhone"}})
        );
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
        assert_eq!(args.trim(), "--send abc123 /tmp/a b https://example.com");
    }

    #[test]
    fn a_report_bigger_than_the_pipe_still_arrives() {
        // The sender holds stderr open while it prints its report: read one pipe to its end
        // before the other, and a report over the pipe buffer (64 KB) blocks both for good.
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(
            tmp.path(),
            r#"printf '{"outcome":"finished","items":["'
head -c 200000 /dev/zero | tr '\0' x
printf '"]}\n'"#,
        );
        let (tx, rx) = mpsc::channel();
        Backend::new(bin).send(0, "abc123", &[], tx).unwrap();
        assert_eq!(
            format!("{:?}", recv(&rx)),
            r#"Done { index: 0, outcome: Sent, summary: "sent 1 item(s)" }"#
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
    fn a_send_that_dies_silently_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(tmp.path(), "exit 3");
        let (tx, rx) = mpsc::channel();
        Backend::new(bin).send(0, "id", &[], tx).unwrap();
        let done = recv(&rx);
        assert!(
            matches!(&done, Msg::Done { outcome: Outcome::Failed, summary, .. } if summary == "ended without a report (exit status: 3)"),
            "{done:?}"
        );
    }

    #[test]
    fn a_stopped_send_cancels_and_reports_it() {
        let tmp = tempfile::tempdir().unwrap();
        // Like the real sender: stdin closing means stop.
        let bin = fake_backend(
            tmp.path(),
            r#"echo '{"event":"waiting_for_answer"}' >&2
read _
echo stdin-closed > "$(dirname "$0")/stopped"
echo '{"outcome":"stopped","stage":"waiting_for_answer","items":[]}'"#,
        );
        let (tx, rx) = mpsc::channel();
        let b = Backend::new(bin);
        let child = b.send(0, "id", &[], tx).unwrap();
        assert!(matches!(recv(&rx), Msg::Stage { .. }));
        let early = rx.recv_timeout(Duration::from_millis(500));
        assert!(early.is_err(), "it must wait to be told: {early:?}");
        b.stop(&child);
        b.stop(&child); // A second ask changes nothing.
        let done = recv(&rx);
        assert!(
            matches!(&done, Msg::Done { outcome: Outcome::Canceled, summary, .. } if summary == "canceled"),
            "{done:?}"
        );
        assert_eq!(written(&tmp.path().join("stopped")).trim(), "stdin-closed");
    }

    #[test]
    fn a_send_that_ignores_stop_is_killed_after_the_grace() {
        let tmp = tempfile::tempdir().unwrap();
        // `exec` so the kill reaches the process holding the pipes, as with the real sender.
        let bin = fake_backend(
            tmp.path(),
            r#"echo '{"event":"connecting"}' >&2; exec sleep 120"#,
        );
        let (tx, rx) = mpsc::channel();
        let mut b = Backend::new(bin);
        b.grace = Duration::from_millis(200);
        let child = b.send(0, "id", &[], tx).unwrap();
        assert!(matches!(recv(&rx), Msg::Stage { .. }));
        b.stop(&child);
        // Long before the sleep would end by itself.
        let done = rx.recv_timeout(Duration::from_secs(20)).expect("killed");
        assert!(matches!(
            done,
            Msg::Done { outcome: Outcome::Canceled, summary, .. } if summary == "canceled"
        ));
    }
}
