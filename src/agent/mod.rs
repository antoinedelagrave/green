//! The agent: `green --agent`, a child process of the TUI that watches the room for as
//! long as the TUI runs, and prints a snapshot of it (`Room::snapshot`) as one JSON line
//! whenever it changes.
//!
//! Why a process: the private framework and CoreBluetooth deliver callbacks on the main run
//! loop, which the TUI's event loop also needs, and a crash in private API code stays out of
//! the terminal (the TUI starts a new agent).
//!
//! Threads: the main thread runs the run loop, which serves Bonjour, Bluetooth and the tick;
//! each `/Discover` probe gets its own thread (they block on the network for up to
//! `PROBE_TIMEOUT`); one thread reads commands on stdin. They share the `room`. Only the
//! main thread prints, so lines never interleave.
//!
//! Lifecycle: stdin closing means the TUI is gone, and so does a failed write to stdout;
//! either ends the agent.
//!
//! Sending lives here too, as `send`: `green --send`, a process per transfer, built on
//! the same private framework bindings (`sharing`).

mod ble;
mod caps;
mod cf;
mod dnssd;
mod known;
mod probe;
mod room;
pub mod send;
mod sharing;

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::io::{BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use core_foundation::date::CFAbsoluteTimeGetCurrent;
use core_foundation::runloop::{
    CFRunLoop, CFRunLoopTimer, CFRunLoopTimerRef, kCFRunLoopDefaultMode,
};
use serde_json::{Value, json};

/// How often the main thread looks for news to print: the most a change waits. Low Power
/// Mode stretches every timer on the Mac, this one to about 100 ms.
const TICK_SECS: f64 = 0.05;
/// A snapshot at least this often, for Bluetooth samples ageing out; timed by the clock, as
/// ticks stretch.
const EVERY: Duration = Duration::from_secs(1);
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
/// `/Discover` requests out at once. More wait for a retry: a flood of fake receivers must
/// not become a flood of threads.
const MAX_PROBES: usize = 32;

static PROBES: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static BLE: RefCell<Option<ble::Scan>> = const { RefCell::new(None) };
    static LAST: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub fn run() -> ! {
    raise_file_limit();
    {
        let mut r = room::room();
        *r = room::Room::new(known::Store::path());
        r.set_local(dnssd::local_addresses());
    }
    sharing::wake_airdrop().unwrap_or_else(|e| fail(&e));
    dnssd::browse().unwrap_or_else(|e| fail(&e));
    BLE.set(ble::Scan::start().ok());
    thread::spawn(read_commands);
    let start = unsafe { CFAbsoluteTimeGetCurrent() } + TICK_SECS;
    let timer = CFRunLoopTimer::new(start, TICK_SECS, 0, 0, tick, std::ptr::null_mut());
    CFRunLoop::get_current().add_timer(&timer, unsafe { kCFRunLoopDefaultMode });
    loop {
        CFRunLoop::run_current();
    }
}

extern "C" fn tick(_timer: CFRunLoopTimerRef, _info: *mut c_void) {
    let now = Instant::now();
    let mut r = room::room();
    let retries = r.due(now);
    let due = LAST.get().is_none_or(|t| now - t >= EVERY);
    if r.dirty || due {
        LAST.set(Some(now));
        r.dirty = false;
        r.set_local(dnssd::local_addresses());
        let ble = BLE.with_borrow(|scan| match scan {
            Some(s) => s.snapshot(),
            None => Err("the Bluetooth scan did not start".into()),
        });
        let doc = r.snapshot(ble);
        drop(r);
        emit(&doc);
    } else {
        drop(r);
    }
    spawn_probes(retries);
}

fn emit(doc: &Value) {
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{doc}").and_then(|()| out.flush()).is_err() {
        // Nobody reads us any more.
        exit(0);
    }
}

/// Reports an error the agent cannot recover from, and exits.
fn fail(e: &str) -> ! {
    emit(&json!({ "error": e }));
    exit(1);
}

/// Exits once no other thread is inside the room, where known.json is saved, so the exit
/// never leaves a half-written temporary file there. Never call it holding the room.
fn exit(code: i32) -> ! {
    let _room = room::room();
    std::process::exit(code)
}

/// Bonjour holds a socket per lookup, two per receiver. Under macOS's default limit of 256
/// open files, about 120 fake receivers would leave none for real ones, which then never
/// show; raised, `room::MAX_PEERS` caps the list first, with the fakes in sight.
fn raise_file_limit() {
    const RLIMIT_NOFILE: i32 = 8;
    // `OPEN_MAX`: macOS refuses a higher soft limit, `RLIM_INFINITY` included.
    const OPEN_MAX: u64 = 10240;
    #[repr(C)]
    struct Rlimit {
        cur: u64,
        max: u64,
    }
    unsafe extern "C" {
        fn getrlimit(resource: i32, rlp: *mut Rlimit) -> i32;
        fn setrlimit(resource: i32, rlp: *const Rlimit) -> i32;
    }
    let mut l = Rlimit { cur: 0, max: 0 };
    if unsafe { getrlimit(RLIMIT_NOFILE, &mut l) } == 0 {
        l.cur = l.cur.max(l.max.min(OPEN_MAX));
        // Best effort: the old limit only matters under a flood.
        unsafe { setrlimit(RLIMIT_NOFILE, &l) };
    }
}

/// Frees a probe's place when its thread ends, however it ends.
struct Slot;

impl Drop for Slot {
    fn drop(&mut self) {
        PROBES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Starts each probe on its own thread, at most `MAX_PROBES` at once. Every probe reports
/// back, even when it could not start or its code panicked, or its receiver would show
/// "asking" forever. Call without holding the room.
fn spawn_probes(probes: Vec<room::Probe>) {
    for p in probes {
        let (id, generation) = (p.id.clone(), p.generation);
        if PROBES.fetch_add(1, Ordering::Relaxed) >= MAX_PROBES {
            PROBES.fetch_sub(1, Ordering::Relaxed);
            let busy = Err("too many receivers to ask at once".to_owned());
            room::room().probed(&id, generation, busy);
            continue;
        }
        let slot = Slot;
        let spawned = thread::Builder::new().name("probe".into()).spawn(move || {
            let _slot = slot;
            let asked = catch_unwind(AssertUnwindSafe(|| {
                probe::discover(&p.address, p.port, &p.host, PROBE_TIMEOUT)
            }));
            let result = asked.unwrap_or_else(|_| Err("the request crashed".into()));
            room::room().probed(&p.id, p.generation, result);
        });
        if let Err(e) = spawned {
            room::room().probed(&id, generation, Err(format!("cannot start a request: {e}")));
        }
    }
}

/// Commands from the TUI, one JSON object per line: `{"label": {"id": ..., "name": ...}}`.
fn read_commands() {
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        if let Some((id, name)) = parse_command(&line) {
            room::room().label(&id, &name);
        }
    }
    exit(0);
}

/// A label command's receiver ID and name; `None` for anything else.
fn parse_command(line: &str) -> Option<(String, String)> {
    let cmd: Value = serde_json::from_str(line).ok()?;
    let label = &cmd["label"];
    Some((
        label["id"].as_str()?.to_owned(),
        label["name"].as_str()?.to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::parse_command;

    #[test]
    fn reads_label_commands_and_ignores_the_rest() {
        let line = r#"{"label":{"id":"abc","name":"Mum's iPhone"}}"#;
        assert_eq!(
            parse_command(line),
            Some(("abc".into(), "Mum's iPhone".into()))
        );
        for other in [
            "",
            "label",
            r#"{"label":{"id":"abc"}}"#,
            r#"{"labelx":{"id":"a","name":"b"}}"#,
        ] {
            assert_eq!(parse_command(other), None, "{other}");
        }
    }
}
