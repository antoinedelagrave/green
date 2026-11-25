//! airdrop-tui: a terminal UI for AirDrop on macOS.
//!
//! The private AirDrop work runs in child processes of this same binary: discovery as
//! `airdrop-tui --agent`, which streams snapshots of the room, and each transfer as
//! `airdrop-tui --send` (see `agent`, `backend`). The main thread owns the `App` and loops
//! draw, input, drain; the agent's reader and one reader per transfer run on their own
//! threads and report through a channel.
//!
//! - `agent`: discovery (Bonjour, `/Discover`, Bluetooth) behind `--agent`, sending behind
//!   `--send`
//! - `backend`: the process contracts with them
//! - `archive`: zipping folders before they are sent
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

use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use std::{env, fs, io, panic};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind,
};
use ratatui::crossterm::execute;

use app::App;
use backend::{Backend, Msg};

/// Input wait per frame: bounds key latency and how often transfer timers redraw.
const FRAME: Duration = Duration::from_millis(100);

fn main() -> io::Result<()> {
    // Files can hardly be called that, so these never shadow an item to send.
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--agent") => agent::run(),
        Some("--send") => agent::send::run(&args[2..]),
        _ => {}
    }
    let (tx, rx) = mpsc::channel();
    let backend = Backend::from_env();
    let start = env::current_dir()
        .and_then(fs::canonicalize)
        .unwrap_or_else(|_| "/".into());
    let mut app = App::new(backend.clone(), tx.clone(), start);
    app.add_items(args.into_iter().skip(1));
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
        .and_then(|()| run(&mut terminal, &mut app, &rx));
    let _ = execute!(io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    // Dropping `app` stops the transfers and deletes the zips.
    res
}

fn run(terminal: &mut DefaultTerminal, app: &mut App, rx: &Receiver<Msg>) -> io::Result<()> {
    while !app.quit {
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
