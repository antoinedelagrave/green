//! green: a terminal UI for AirDrop on macOS.
//!
//! The private AirDrop work runs in child processes of this same binary: discovery as
//! `green --agent`, which streams snapshots of the room, and each transfer as
//! `green --send` (see `agent`, `backend`). The main thread owns the `App` and loops
//! draw, input, drain; the agent's reader and one reader per transfer run on their own
//! threads and report through a channel.
//!
//! - `agent`: discovery (Bonjour, `/Discover`, Bluetooth) behind `--agent`, sending behind
//!   `--send`
//! - `backend`: the process contracts with them
//! - `archive`: zipping the payload (`z`) before it is sent
//! - `peer`: receivers from a scan, their details and the filter match
//! - `nearby`: Apple devices heard over Bluetooth, and what they broadcast
//! - `browser`: the file picker
//! - `input`: paths, URLs and dropped files into items
//! - `app`: state and key handling
//! - `ui`: drawing

mod agent;
mod app;
mod archive;
mod backend;
mod browser;
mod input;
mod nearby;
mod peer;
#[cfg(test)]
mod testutil;
mod ui;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use std::{env, fs, io, mem, panic};

use ratatui::DefaultTerminal;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};

use app::App;
use backend::{Backend, Msg};

/// Input wait per frame: bounds key latency and how often transfer timers redraw.
const FRAME: Duration = Duration::from_millis(100);

const HELP: &str = "\
A propagator for files. Terminal UI for AirDrop on macOS to see who is around, send
files, folders and URLs to one or several receivers, without the AirDrop sheet.

Usage: green [FILE|URL]...

Opens the interface, with the given files, folders and URLs queued to send.
Each box lists its keys in its bottom border.

Options:
  -h, --help     Print this help
  -V, --version  Print the version

Files:
  ~/.airdrop/known.json  Names remembered for receivers; delete it, with green
                         closed, to forget them
";

fn main() -> io::Result<()> {
    // Only the first argument is checked: a file named `--agent` is not worth supporting.
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--agent") => agent::run(),
        Some("--send") => agent::send::run(&args[2..]),
        Some("-h" | "--help") => {
            print!("green {}\n{HELP}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("-V" | "--version") => {
            println!("green {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        // A file whose name starts with `-` can still be passed as `./-name`.
        Some(flag) if flag.starts_with('-') => {
            eprintln!("green: unknown option {flag}\nTry green --help");
            std::process::exit(2);
        }
        _ => {}
    }
    let (tx, rx) = mpsc::channel();
    let backend = Backend::from_env();
    let start = env::current_dir()
        .and_then(fs::canonicalize)
        .unwrap_or_else(|_| "/".into());
    let mut app = App::new(backend.clone(), tx.clone(), start);
    app.add_items(args.into_iter().skip(1));
    // Closing the window (SIGHUP) or a logout (SIGTERM) would kill green on the spot, and
    // `App`'s drop with it: transfers left running, zips left in $TMPDIR. A flag ends the loop
    // instead. A handler, not SIG_IGN: an ignored signal stays ignored in the children.
    // SIGINT too: once the terminal is restored, while the drop still stops the sends, ^C is
    // a signal again, and killed there green leaves the zip behind.
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [SIGHUP, SIGINT, SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&stop))?;
    }
    backend.spawn_agent(tx);

    let mut terminal = ratatui::init();
    // ratatui's hook restores the screen on panic; also stop bracketed paste, or the shell
    // is left receiving wrapped pastes.
    let ratatui_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        ratatui_hook(info);
    }));
    let res = execute!(io::stdout(), EnableBracketedPaste)
        .and_then(|()| run(&mut terminal, &mut app, &rx, &stop));
    // Errors ignored: after a hangup the terminal is gone, and ratatui's `restore` and
    // Terminal's drop print theirs with `eprintln!`, which panics there before `app` drops.
    let _ = execute!(io::stdout(), DisableBracketedPaste, Show);
    let _ = ratatui::try_restore();
    mem::forget(terminal);
    // Dropping `app` stops the transfers and deletes the zips.
    drop(app);
    res
}

fn run(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    rx: &Receiver<Msg>,
    stop: &AtomicBool,
) -> io::Result<()> {
    while !app.quit && !stop.load(Ordering::Relaxed) {
        terminal.draw(|f| ui::draw(f, app))?;
        if event::poll(FRAME)? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => app.key(k),
                Event::Paste(text) => app.paste(&text),
                _ => {}
            }
        }
        for m in backend::latest_scans(rx.try_iter()) {
            app.on_msg(m);
        }
    }
    Ok(())
}
