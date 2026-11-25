//! One transfer: `airdrop-tui --send ID ITEM...`, a child process of the TUI per receiver.
//!
//! It opens an `SFOperation` for receiver `ID` (a Bonjour instance name from discovery) with
//! the items, then runs the main run loop, where sharingd's events arrive. Each event goes to
//! stderr as one JSON line `{"event", "code", "data"}`; the end goes to stdout as one report
//! `{"outcome", "stage", "items", "receiver_name", "error"}`. `outcome` is `finished`,
//! `canceled` (by the receiver or sharingd), `stopped` (by us), `failed` or `timed_out`.
//!
//! Stopping: the TUI closes this process's stdin. The sender then cancels the operation, so
//! sharingd withdraws the prompt on the receiver's side, and waits up to `CANCEL_WAIT` for
//! sharingd to confirm. So a TUI that ends, however it ends, ends its transfers too.
//!
//! Why a process per send: the framework delivers events on the main run loop, and a crash
//! in private API code then ends one transfer, not discovery or the other transfers.
//!
//! Adapted from zemse/macos-airdrop's send.rs (MIT, LICENSES/macos-airdrop-MIT.txt).

use std::ffi::c_void;
use std::io::BufRead;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use core_foundation::array::CFArray;
use core_foundation::base::{CFIndex, TCFType};
use core_foundation::dictionary::CFDictionaryRef;
use core_foundation::runloop::{CFRunLoopRunInMode, kCFRunLoopDefaultMode};
use core_foundation::string::CFString;
use core_foundation::url::{CFURL, CFURLCreateWithString};
use serde_json::{Value, json};

use super::{cf, sharing};
use sharing::event;

/// sharingd's default is 150 s. An AirDrop code (macOS 26.2+, receiver without us in its
/// contacts) adds a human relay of six digits, so this side never cuts it off first;
/// sharingd keeps its own limits and fails the transfer after 3 wrong codes.
const TIMEOUT: Duration = Duration::from_secs(300);
/// How long a cancel may take to be confirmed before the report goes out anyway.
const CANCEL_WAIT: Duration = Duration::from_secs(2);
/// The longest the run loop runs before the stop request is looked at again.
const SLICE: f64 = 0.1;

/// Something to send: a local file or folder, or a URL.
#[derive(Debug, Clone, PartialEq)]
enum Item {
    Path(PathBuf),
    Url(String),
}

impl Item {
    /// An existing path, or a URL with a scheme; anything else is refused, so a typo never
    /// goes out as a link.
    fn parse(s: &str) -> Result<Item, String> {
        if let Ok(path) = std::fs::canonicalize(s) {
            return Ok(Item::Path(path));
        }
        let has_scheme = s.split_once(':').is_some_and(|(scheme, rest)| {
            !rest.is_empty()
                && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        });
        match has_scheme {
            true => Ok(Item::Url(s.to_owned())),
            false => Err(format!("{s:?} is neither an existing file nor a URL")),
        }
    }

    fn to_cf_url(&self) -> Result<CFURL, String> {
        match self {
            Item::Path(p) => CFURL::from_path(p, p.is_dir())
                .ok_or_else(|| format!("cannot make a file URL for {}", p.display())),
            Item::Url(u) => {
                let s = CFString::new(u);
                let r = unsafe {
                    CFURLCreateWithString(
                        std::ptr::null(),
                        s.as_concrete_TypeRef(),
                        std::ptr::null(),
                    )
                };
                match r.is_null() {
                    true => Err(format!("invalid URL {u:?}")),
                    false => Ok(unsafe { CFURL::wrap_under_create_rule(r) }),
                }
            }
        }
    }
}

/// What the transfer has come to, from sharingd's events and our own requests.
#[derive(Debug, Default)]
struct Progress {
    /// The last non-final event: how far it got.
    stage: Option<&'static str>,
    receiver_name: Option<String>,
    /// We asked to stop, or ran out of time.
    stopped: bool,
    timed_out: bool,
    /// The report, once the transfer is over.
    outcome: Option<&'static str>,
    error: Option<Value>,
}

impl Progress {
    /// Takes in one event; true once the transfer is over.
    fn event(&mut self, code: isize, data: &Value) -> bool {
        if let Some(name) = data.get("ReceiverComputerName").and_then(Value::as_str) {
            self.receiver_name = Some(name.to_owned());
        }
        self.outcome = match code {
            event::FINISHED => Some("finished"),
            // sharingd confirms our own cancel with the same event a decline gets.
            event::CANCELED if self.timed_out => Some("timed_out"),
            event::CANCELED if self.stopped => Some("stopped"),
            event::CANCELED => Some("canceled"),
            event::ERROR => {
                self.error = Some(data.clone());
                Some("failed")
            }
            other => {
                self.stage = Some(event::name(other));
                None
            }
        };
        self.outcome.is_some()
    }

    /// The report for `items`; a cancel sharingd never confirmed still counts.
    fn report(&self, items: &[String]) -> Value {
        let outcome = self.outcome.unwrap_or(match self.timed_out {
            true => "timed_out",
            false => "stopped",
        });
        json!({
            "outcome": outcome,
            "stage": self.stage,
            "items": items,
            "receiver_name": self.receiver_name,
            "error": self.error,
        })
    }
}

/// Set when stdin closes: the TUI wants this transfer stopped, or is gone.
static STOP: AtomicBool = AtomicBool::new(false);

thread_local! {
    static EVENTS: std::cell::RefCell<Vec<(isize, Value)>> = const { std::cell::RefCell::new(Vec::new()) };
}

extern "C" fn on_event(
    _op: sharing::SFOperationRef,
    code: CFIndex,
    data: CFDictionaryRef,
    _info: *mut c_void,
) {
    let data = cf::to_json(data as _);
    EVENTS.with_borrow_mut(|q| q.push((code, data)));
}

/// `airdrop-tui --send ID ITEM...`: sends, prints the report, exits.
pub fn run(args: &[String]) -> ! {
    let (code, report) = match send(args) {
        Ok(report) => (0, report),
        Err(e) => {
            eprintln!("{e}");
            (2, Value::Null)
        }
    };
    if !report.is_null() {
        println!("{report}");
    }
    std::process::exit(code);
}

fn send(args: &[String]) -> Result<Value, String> {
    let [id, items @ ..] = args else {
        return Err("usage: airdrop-tui --send ID ITEM...".into());
    };
    if id.is_empty() || id.contains('.') || id.starts_with('-') {
        return Err(format!("{id:?} is not a receiver ID"));
    }
    if items.is_empty() {
        return Err("nothing to send".into());
    }
    let parsed = items
        .iter()
        .map(|s| Item::parse(s))
        .collect::<Result<Vec<_>, _>>()?;
    let urls = parsed
        .iter()
        .map(Item::to_cf_url)
        .collect::<Result<Vec<_>, _>>()?;
    let names: Vec<String> = parsed
        .iter()
        .map(|i| match i {
            Item::Path(p) => p.display().to_string(),
            Item::Url(u) => u.clone(),
        })
        .collect();

    std::thread::spawn(|| {
        for _ in std::io::stdin().lock().lines().map_while(Result::ok) {}
        STOP.store(true, Ordering::Relaxed);
    });
    sharing::wake_airdrop()?;
    let op = sharing::start_send(id, &CFArray::from_CFTypes(&urls), on_event)?;

    let mut p = Progress::default();
    let deadline = Instant::now() + TIMEOUT;
    let mut give_up: Option<Instant> = None;
    loop {
        let now = Instant::now();
        if give_up.is_none() && (STOP.load(Ordering::Relaxed) || now >= deadline) {
            (p.stopped, p.timed_out) = (true, now >= deadline);
            sharing::cancel_send(op);
            give_up = Some(now + CANCEL_WAIT);
        }
        if give_up.is_some_and(|t| now >= t) {
            break;
        }
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, SLICE, 0) };
        for (code, data) in EVENTS.with_borrow_mut(std::mem::take) {
            eprintln!(
                "{}",
                json!({"event": event::name(code), "code": code, "data": data})
            );
            if p.event(code, &data) {
                return Ok(p.report(&names));
            }
        }
    }
    Ok(p.report(&names))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_are_files_or_urls() {
        assert!(matches!(
            Item::parse("https://example.com"),
            Ok(Item::Url(_))
        ));
        assert!(matches!(Item::parse("mailto:a@b.c"), Ok(Item::Url(_))));
        assert!(matches!(Item::parse("Cargo.toml"), Ok(Item::Path(_))));
        for bad in ["no-such-file.txt", "1:2", ":x", "http:"] {
            assert!(Item::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_transfer_goes_from_stage_to_stage_to_its_end() {
        let mut p = Progress::default();
        assert!(!p.event(11, &json!({})));
        assert!(!p.event(3, &json!({"ReceiverComputerName": "iPad Pro"})));
        assert!(!p.event(7, &json!({"BytesCopied": 5})));
        assert!(p.event(event::FINISHED, &json!({})));
        let r = p.report(&["/a".into()]);
        assert_eq!(
            r,
            json!({"outcome": "finished", "stage": "progress", "items": ["/a"],
                   "receiver_name": "iPad Pro", "error": null})
        );
    }

    #[test]
    fn who_canceled_is_told_apart() {
        let ended = |stopped, timed_out| {
            let mut p = Progress {
                stopped,
                timed_out,
                ..Progress::default()
            };
            p.event(3, &json!({}));
            p.event(event::CANCELED, &json!({}));
            p.report(&[])["outcome"].clone()
        };
        assert_eq!(ended(false, false), "canceled", "the receiver declined");
        assert_eq!(ended(true, false), "stopped", "we stopped it");
        assert_eq!(ended(true, true), "timed_out");
        // sharingd never confirmed our cancel: it still counts as ours.
        let p = Progress {
            stopped: true,
            ..Progress::default()
        };
        assert_eq!(p.report(&[])["outcome"], "stopped");
    }

    #[test]
    fn an_error_keeps_its_payload_and_the_stage() {
        let mut p = Progress::default();
        p.event(11, &json!({}));
        assert!(p.event(
            event::ERROR,
            &json!({"Error": {"description": "Pin Pairing failed"}})
        ));
        let r = p.report(&[]);
        assert_eq!(
            (r["outcome"].as_str(), r["stage"].as_str()),
            (Some("failed"), Some("connecting"))
        );
        assert_eq!(r["error"]["Error"]["description"], "Pin Pairing failed");
    }

    #[test]
    fn bad_arguments_are_refused_before_anything_starts() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(send(&args(&[])).unwrap_err().starts_with("usage"));
        assert_eq!(send(&args(&["abc"])).unwrap_err(), "nothing to send");
        assert!(
            send(&args(&["a.b", "https://x.y"]))
                .unwrap_err()
                .contains("not a receiver ID")
        );
        assert!(
            send(&args(&["--x", "https://x.y"]))
                .unwrap_err()
                .contains("not a receiver ID")
        );
        assert!(
            send(&args(&["abc", "typo"]))
                .unwrap_err()
                .contains("neither")
        );
    }
}
