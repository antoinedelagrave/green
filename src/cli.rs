//! The headless commands, for scripts, pipelines and agents: `green list` prints who is
//! around, `green send --to ID ITEM...` sends and exits with how it went. They drive the
//! same agent and senders as the TUI (`backend`), with no screen.
//!
//! IDs are Bonjour instance names: unique in the room, but a receiver takes a new one on every
//! switch to Everyone (`agent::known`), so a script lists, then sends. An ID missing from the
//! room sends nothing to anyone, rather than part of a batch.
//!
//! Text printed for humans drops control characters: names come from nearby devices, and an
//! escape sequence in one would otherwise reach the terminal (the TUI is covered by ratatui,
//! which drops them when drawing). JSON keeps them, escaped.
//!
//! Stopping: when green ends, however it ends, its children see their stdin close; the agent
//! exits and a send cancels its transfer (`backend`).

use std::io::IsTerminal;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::app::CODE_HINT;
use crate::backend::{Backend, Msg, Outcome};
use crate::input::resolve;
use crate::peer::Peer;

/// How long `list` watches the room once discovery answers: Bonjour finds receivers within
/// about a second, and their `/Discover` reply takes up to 4 s.
const LIST_WAIT: Duration = Duration::from_secs(5);
/// How long `send` waits for its receivers to show up once discovery answers.
const SEND_WAIT: Duration = Duration::from_secs(15);
/// The longest wait for discovery's first answer: macOS checks a new or updated binary on its
/// first launch, which took seconds on a loaded machine.
const STARTUP: Duration = Duration::from_secs(30);
/// A sender gives up at 300 s and reports within 2 s more (`agent::send`); one silent past
/// this is stuck in private code, and is stopped.
const STUCK: Duration = Duration::from_secs(330);
/// The longest `--wait`: past about 9e18 s, adding it to an `Instant` panics.
const MAX_WAIT: Duration = Duration::from_secs(24 * 3600);

pub const LIST_HELP: &str = "\
Print the receivers around, after watching the room for a few seconds.

{h}Usage:{/} {l}green list{/} {p}[OPTIONS]{/}

{h}Options:{/}
  {l}--json{/}       {i}Print one JSON array: id, name, remembered_name, model, mode{/}
  {l}--wait{/} {p}SECS{/}  {i}How long to watch the room once discovery answers{/} {d}[default: 5]{/}
  {l}-h{/}, {l}--help{/}   {i}Print this help{/}

A receiver takes a new ID when it switches to Everyone: list again before sending.
A remembered name is a label you gave, matched by identifiers any nearby device can copy.
";

pub const SEND_HELP: &str = "\
Send files, folders and URLs to receivers by ID (from green list), one transfer each, and
exit once every receiver has answered.

{h}Usage:{/} {l}green send --to{/} {p}ID [--to ID]... [OPTIONS] [--] <FILE|URL>...{/}

{h}Options:{/}
  {l}--to{/} {p}ID{/}      {i}A receiver's ID, from green list; repeat for several{/}
  {l}--json{/}       {i}Print one JSON array at the end, if anything was sent: id, name, outcome, summary{/}
  {l}--wait{/} {p}SECS{/}  {i}How long to wait for the receivers once discovery answers{/} {d}[default: 15]{/}
  {l}-h{/}, {l}--help{/}   {i}Print this help{/}

{h}Exit status:{/}
  {l}0{/}  {i}Every receiver got everything{/}
  {l}1{/}  {i}A decline, failure or timeout; or an ID not in the room (then nothing is sent){/}
  {l}2{/}  {i}A usage error{/}
";

/// The marks in help texts, and what they become on a terminal.
const MARKS: [(&str, &str); 6] = [
    ("{h}", BOLD),       // section header
    ("{l}", LITERAL),    // what you type: commands, options
    ("{p}", "\x1b[32m"), // what you replace: placeholders
    ("{i}", "\x1b[3m"),  // descriptions
    ("{d}", DIM),        // asides
    ("{/}", RESET),
];
const BOLD: &str = "\x1b[1m";
const LITERAL: &str = "\x1b[1;32m";
const DIM: &str = "\x1b[2m";
const DIM_ITALIC: &str = "\x1b[2;3m";
const RESET: &str = "\x1b[0m";

/// A help text with its marks (`MARKS`) styled, or dropped when stdout is not a terminal or
/// NO_COLOR is set: scripts and agents that read the help get plain text.
pub fn render(text: &str) -> String {
    paint(text, color())
}

fn paint(text: &str, on: bool) -> String {
    MARKS.iter().fold(text.to_owned(), |s, (mark, code)| {
        s.replace(mark, if on { code } else { "" })
    })
}

fn color() -> bool {
    // Empty counts as unset (no-color.org), as in `palette`.
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

#[derive(Debug, PartialEq)]
struct Opts {
    help: bool,
    json: bool,
    wait: Duration,
    to: Vec<String>,
    words: Vec<String>,
}

/// `green list`; returns the exit status.
pub fn list(args: &[String]) -> i32 {
    let o = match parse(args, false, LIST_WAIT) {
        Ok(o) => o,
        Err(e) => return usage("list", &e),
    };
    if o.help {
        print!("{}", render(LIST_HELP));
        return 0;
    }
    let (tx, rx) = mpsc::channel();
    Backend::from_env().spawn_agent(tx);
    let scan = match watch(&rx, o.wait, |_| false) {
        Ok(scan) => scan,
        Err(e) => {
            eprintln!("green: {e}");
            return 1;
        }
    };
    let peers = scan["peers"].as_array().cloned().unwrap_or_default();
    if o.json {
        println!(
            "{}",
            json_text(&Value::Array(peers.iter().map(entry).collect()))
        );
    } else if peers.is_empty() {
        eprintln!("green: no receivers found in {:?}", o.wait);
    } else {
        print!("{}", table(&peers, color()));
    }
    0
}

/// One cell of `list`'s table: `text` in `style`, then `note` dimmed.
struct Cell {
    text: String,
    style: &'static str,
    note: &'static str,
}

impl Cell {
    fn new(text: String, style: &'static str) -> Cell {
        Cell {
            text,
            style,
            note: "",
        }
    }

    fn width(&self) -> usize {
        width(&self.text) + width(self.note)
    }
}

/// The receivers as a table. When styled (`color`), bat's look: a dim grid open at the
/// sides, bold headers, IDs styled as what you type. Elsewhere plain columns, for grep and awk.
fn table(peers: &[Value], on: bool) -> String {
    let header = ["ID", "NAME", "MODEL", "MODE"].map(|h| Cell::new(h.into(), BOLD));
    let rows: Vec<[Cell; 4]> = std::iter::once(header)
        .chain(peers.iter().map(row))
        .collect();
    let mut w = [0; 4];
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.width());
        }
    }
    let cell = |i: usize, c: &Cell| {
        let pad = " ".repeat(w[i] - c.width());
        match (on, c.style, c.note) {
            (false, ..) => format!("{}{}{pad}", c.text, c.note),
            (true, "", "") => format!("{}{pad}", c.text),
            (true, s, n) => format!("{s}{}{RESET}{DIM_ITALIC}{n}{RESET}{pad}", c.text),
        }
    };
    let line = |r: &[Cell; 4]| -> String {
        let cells = r.iter().enumerate().map(|(i, c)| cell(i, c));
        match on {
            true => cells
                .map(|c| format!(" {c} "))
                .collect::<Vec<_>>()
                .join(&*format!("{DIM}│{RESET}")),
            false => cells.collect::<Vec<_>>().join("  ").trim_end().to_owned(),
        }
    };
    let rule = |joint: &str| {
        let bars: Vec<String> = w.iter().map(|n| "─".repeat(n + 2)).collect();
        format!("{DIM}{}{RESET}\n", bars.join(joint))
    };
    let mut out = String::new();
    for (k, r) in rows.iter().enumerate() {
        match (on, k) {
            (true, 0) => out += &rule("┬"),
            (true, 1) => out += &rule("┼"),
            _ => {}
        }
        out += &line(r);
        out.push('\n');
    }
    if on {
        out += &rule("┴");
    }
    out
}

/// A receiver's row. Names it did not report are dimmed: placeholders, or the note on a
/// remembered label.
fn row(p: &Value) -> [Cell; 4] {
    let peer = Peer::from_json(p);
    let label = clean(&peer.label);
    let name = match (peer.own_name, peer.remembered) {
        (true, _) => Cell::new(label, ""),
        (_, true) => Cell {
            text: label,
            style: "",
            note: " (remembered, unverified)",
        },
        _ => Cell::new(label, DIM_ITALIC),
    };
    let or_dash = |s: String| match s.is_empty() {
        true => Cell::new("-".into(), DIM),
        false => Cell::new(s, ""),
    };
    [
        Cell::new(clean(&peer.id), LITERAL),
        name,
        or_dash(model(p).map(clean).unwrap_or_default()),
        or_dash(clean(&peer.mode.replace('_', " "))),
    ]
}

/// Columns a string takes in the terminal: wide characters count two.
fn width(s: &str) -> usize {
    ratatui::text::Span::raw(s).width()
}

/// `green send`; returns the exit status.
pub fn send(args: &[String]) -> i32 {
    let o = match parse(args, true, SEND_WAIT) {
        Ok(o) => o,
        Err(e) => return usage("send", &e),
    };
    if o.help {
        print!("{}", render(SEND_HELP));
        return 0;
    }
    if o.to.is_empty() {
        return usage("send", "no receiver: pass --to ID, from green list");
    }
    if o.words.is_empty() {
        return usage("send", "nothing to send");
    }
    let mut items = Vec::new();
    let mut bad = Vec::new();
    for w in &o.words {
        match resolve(w) {
            Ok(item) if !items.contains(&item) => items.push(item),
            Ok(_) => {}
            Err(e) => bad.push(e),
        }
    }
    if !bad.is_empty() {
        return usage("send", &bad.join("; "));
    }
    if let Some(bad) = o.to.iter().find(|id| !crate::agent::send::is_id(id)) {
        return usage(
            "send",
            &format!("{:?} is not a receiver ID, from green list", clean(bad)),
        );
    }
    let mut ids: Vec<String> = Vec::new();
    for id in o.to {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }

    let (tx, rx) = mpsc::channel();
    let backend = Backend::from_env();
    backend.clone().spawn_agent(tx.clone());
    let scan = match watch(&rx, o.wait, |s| missing(s, &ids).is_empty()) {
        Ok(scan) => scan,
        Err(e) => {
            eprintln!("green: {e}; nothing sent");
            return 1;
        }
    };
    let gone = missing(&scan, &ids);
    if !gone.is_empty() {
        eprintln!(
            "green: not in the room after {:?}: {} (a receiver takes a new ID when it \
             switches to Everyone; run green list); nothing sent",
            o.wait,
            clean(&gone.join(", "))
        );
        return 1;
    }
    let peers: Vec<&Value> = ids
        .iter()
        .map(|id| {
            scan["peers"]
                .as_array()
                .and_then(|a| a.iter().find(|p| p["id"] == id.as_str()))
                .unwrap_or(&Value::Null)
        })
        .collect();
    let labels: Vec<String> = peers
        .iter()
        .map(|p| clean(&Peer::from_json(p).label))
        .collect();

    // The agent keeps running meanwhile: it keeps sharingd's AirDrop discovery awake.
    eprintln!("{CODE_HINT}");
    let mut results: Vec<Option<(Outcome, String)>> = vec![None; ids.len()];
    let mut children = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        match backend.send(i, id, &items, tx.clone()) {
            Ok(child) => children.push(child),
            Err(e) => results[i] = Some((Outcome::Failed, e)),
        }
    }
    let mut stages = vec![String::new(); ids.len()];
    let deadline = Instant::now() + STUCK;
    while results.iter().any(Option::is_none) {
        // Only times out: `tx`, held here, keeps the channel open.
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(msg) = rx.recv_timeout(left) else {
            for c in &children {
                backend.stop(c);
            }
            backend.wait_all(&children);
            break;
        };
        match msg {
            Msg::Done {
                index,
                outcome,
                summary,
            } => results[index] = Some((outcome, summary)),
            Msg::Stage { index, stage, .. } if !o.json && stages[index] != stage => {
                eprintln!("{}: {}", labels[index], clean(&stage));
                stages[index] = stage;
            }
            _ => {}
        }
    }

    let results: Vec<(Outcome, String)> = results
        .into_iter()
        .map(|r| {
            r.unwrap_or_else(|| {
                (
                    Outcome::Failed,
                    format!("no answer from the sender in {STUCK:?}"),
                )
            })
        })
        .collect();
    if o.json {
        let doc: Vec<Value> = ids
            .iter()
            .zip(&peers)
            .zip(&results)
            .map(|((id, p), (outcome, summary))| {
                json!({
                    "id": id,
                    "name": name(p),
                    "outcome": outcome_str(*outcome),
                    "summary": summary,
                })
            })
            .collect();
        println!("{}", json_text(&Value::Array(doc)));
    } else {
        for ((id, label), (_, summary)) in ids.iter().zip(&labels).zip(&results) {
            println!("{}  {label}: {}", clean(id), clean(summary));
        }
    }
    match results.iter().all(|(o, _)| *o == Outcome::Sent) {
        true => 0,
        false => 1,
    }
}

/// The room once `done` holds for a snapshot, else the last snapshot `wait` after the first.
/// Discovery errors are kept, not fatal: the agent restarts and may recover; the last one is
/// reported only when no snapshot came within `STARTUP`.
fn watch(
    rx: &Receiver<Msg>,
    wait: Duration,
    done: impl Fn(&Value) -> bool,
) -> Result<Value, String> {
    let mut deadline = Instant::now() + STARTUP;
    let mut last: Option<Value> = None;
    let mut error: Option<String> = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(Msg::Scan(Ok(scan))) => {
                if done(&scan) {
                    return Ok(scan);
                }
                if last.is_none() {
                    deadline = Instant::now() + wait;
                }
                last = Some(scan);
            }
            // Printed as is: the agent's last words may quote what a nearby device sent.
            Ok(Msg::Scan(Err(e))) => error = Some(clean(&e)),
            Ok(_) => {}
            Err(_) => {
                return last.ok_or_else(|| {
                    error.unwrap_or_else(|| format!("discovery did not answer in {STARTUP:?}"))
                });
            }
        }
    }
}

/// `args` after the command; `--to` only for `send`, which also takes the items.
fn parse(args: &[String], send: bool, wait: Duration) -> Result<Opts, String> {
    let mut o = Opts {
        help: false,
        json: false,
        wait,
        to: Vec::new(),
        words: Vec::new(),
    };
    let mut it = args.iter();
    let mut options = true;
    while let Some(a) = it.next() {
        match a.as_str() {
            "--" if options => options = false,
            // Here, not in a scan of all args: `--to --help` names a receiver.
            "-h" | "--help" if options => o.help = true,
            "--json" if options => o.json = true,
            "--wait" if options => {
                let v = it.next().ok_or("--wait needs a number of seconds")?;
                o.wait = v
                    .parse::<f64>()
                    .ok()
                    .and_then(|s| Duration::try_from_secs_f64(s).ok())
                    .filter(|d| *d <= MAX_WAIT)
                    .ok_or_else(|| {
                        format!("--wait: {v:?} is not a number of seconds up to a day")
                    })?;
            }
            "--to" if options && send => {
                let id = it
                    .next()
                    .ok_or("--to needs a receiver ID, from green list")?;
                o.to.push(id.clone());
            }
            s if options && s.starts_with('-') => return Err(format!("unknown option {s}")),
            _ if send => o.words.push(a.clone()),
            s => return Err(format!("unexpected argument {s}")),
        }
    }
    Ok(o)
}

fn usage(cmd: &str, e: &str) -> i32 {
    eprintln!("green {cmd}: {e}\nTry green {cmd} --help");
    2
}

/// The IDs in `ids` that `scan` does not list.
fn missing(scan: &Value, ids: &[String]) -> Vec<String> {
    let here: Vec<&str> = scan["peers"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| p["id"].as_str()).collect())
        .unwrap_or_default();
    ids.iter()
        .filter(|id| !here.contains(&id.as_str()))
        .cloned()
        .collect()
}

/// One receiver in `list --json`. `name` is what it reported (Everyone mode);
/// `remembered_name` a label matched by identifiers anyone nearby can copy.
fn entry(p: &Value) -> Value {
    json!({
        "id": p["id"],
        "name": p["name"],
        "remembered_name": p["known"]["name"],
        "model": model(p),
        "mode": p["mode"],
    })
}

/// Its reported name, else the one remembered for it.
fn name(p: &Value) -> Option<&str> {
    p["name"].as_str().or(p["known"]["name"].as_str())
}

fn model(p: &Value) -> Option<&str> {
    p["model"].as_str().or(p["known"]["model"].as_str())
}

fn outcome_str(o: Outcome) -> &'static str {
    match o {
        Outcome::Sent => "sent",
        Outcome::Canceled => "canceled",
        Outcome::Failed => "failed",
    }
}

/// JSON for stdout. serde_json escapes only U+0000 to U+001F; DEL and the C1 controls
/// (U+009B is CSI) would reach the terminal raw.
fn json_text(v: &Value) -> String {
    v.to_string()
        .chars()
        .map(|c| match c.is_control() {
            true => format!("\\u{:04x}", u32::from(c)),
            false => c.to_string(),
        })
        .collect()
}

fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn options_end_at_double_dash_so_any_file_name_can_be_sent() {
        let o = parse(&args(&["--to", "a", "--", "--json", "-x"]), true, SEND_WAIT).unwrap();
        assert!(!o.json);
        assert_eq!(o.words, ["--json", "-x"]);
        let o = parse(&args(&["--to", "a", "--", "--help"]), true, SEND_WAIT).unwrap();
        assert!(!o.help);
    }

    #[test]
    fn an_id_named_like_help_is_not_answered_with_help() {
        let o = parse(&args(&["--to", "--help", "x"]), true, SEND_WAIT).unwrap();
        assert!(!o.help);
        assert_eq!(o.to, ["--help"]);
    }

    #[test]
    fn a_discovery_error_cannot_drive_the_terminal() {
        // Printed as is on stderr: the agent's last words may quote what a device sent.
        let (tx, rx) = mpsc::channel();
        tx.send(Msg::Scan(Err("name \x1b]0;pwned\x07 here".into())))
            .unwrap();
        drop(tx);
        let e = watch(&rx, Duration::from_secs(1), |_| false).unwrap_err();
        assert!(!e.contains(char::is_control), "{e:?}");
    }

    #[test]
    fn json_output_escapes_every_control_character() {
        let name = "x\u{9b}2J\u{7f}\u{1b}";
        let s = json_text(&json!([name]));
        assert!(!s.contains(char::is_control), "{s:?}");
        let back: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(back[0], name);
    }

    #[test]
    fn bad_waits_are_refused_not_panics() {
        for w in ["-1", "nan", "inf", "1e19", "1e30", "soon"] {
            assert!(
                parse(&args(&["--wait", w]), false, LIST_WAIT).is_err(),
                "{w}"
            );
        }
        let o = parse(&args(&["--wait", "1.5"]), false, LIST_WAIT).unwrap();
        assert_eq!(o.wait, Duration::from_millis(1500));
    }

    #[test]
    fn every_mark_in_the_helps_is_known() {
        for help in [crate::HELP, LIST_HELP, SEND_HELP] {
            let plain = paint(help, false);
            assert!(!plain.contains(['{', '\x1b']), "{plain}");
        }
    }

    #[test]
    fn the_table_lines_up_and_carries_no_escape_but_its_own() {
        let peers: Vec<Value> = serde_json::from_str(
            r#"[
              {"id":"aaaa00000001","name":"漢字 iPad","model":"iPad14,1","mode":"everyone"},
              {"id":"bbbb00000002","name":"Evil\u001b]0;pwned\u0007","mode":"everyone"},
              {"id":"cccc00000003","known":{"name":"Mum"},"mode":"contacts_only","replied":true},
              {"id":"dddd00000004"}
            ]"#,
        )
        .unwrap();
        let mut shown = table(&peers, true);
        for code in [LITERAL, BOLD, DIM_ITALIC, DIM, RESET] {
            shown = shown.replace(code, "");
        }
        assert!(!shown.contains(['\x1b', '\x07']), "{shown:?}");
        let widths: Vec<usize> = shown.lines().map(width).collect();
        assert!(widths.iter().all(|w| *w == widths[0]), "{shown}");
        assert!(shown.contains("Mum (remembered, unverified)"), "{shown}");
    }
}
