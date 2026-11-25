//! End to end: the real binary in a pseudo-terminal, against a scripted backend. Covers what
//! the unit tests cannot: terminal setup, crossterm's key and bracketed-paste decoding, the
//! event loop, and restoring the terminal on quit.

use std::fs;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

const ROWS: u16 = 30;
const COLS: u16 = 110;
/// Only bounds a failing test; macOS checks new fake scripts on first run, slow under load.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Stands in for both `airdrop` (sends) and the agent (`--agent`), so the tests never touch
/// AirDrop. The agent prints one snapshot and lives until the TUI closes its stdin; no
/// `exec`, so the shell keeps stdout open (a closed stdout means a dead agent).
const FAKE_BACKEND: &str = r#"#!/bin/sh
if [ "$1" = --agent ]; then
  echo '{"peers":[{"id":"aaaa00000001","name":"Fake iPhone","mode":"everyone","raw":{"discover":{}}}]}'
  cat > /dev/null
  exit 0
fi
echo "$@" > "$(dirname "$0")/args"
echo '{"code":11,"data":{},"event":"connecting"}' >&2
echo '{"outcome":"finished","items":["a","b"],"stage":"progress"}'
"#;

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).expect("terminal size is not zero")
}

struct Tui {
    screen: Arc<Mutex<vt100::Parser>>,
    input: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}

impl Tui {
    fn start(dir: &Path, args: &[&str]) -> Tui {
        let backend = dir.join("fake-airdrop");
        fs::write(&backend, FAKE_BACKEND).unwrap();
        fs::set_permissions(&backend, fs::Permissions::from_mode(0o755)).unwrap();

        let size = PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = native_pty_system().openpty(size).unwrap();
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_airdrop-tui"));
        cmd.args(args);
        cmd.cwd(dir);
        cmd.env("AIRDROP_BIN", &backend);
        cmd.env("AIRDROP_TUI_AGENT", &backend);
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);

        let screen = Arc::new(Mutex::new(vt100::Parser::new(
            nonzero(ROWS),
            nonzero(COLS),
            0,
        )));
        let mut output = pair.master.try_clone_reader().unwrap();
        let sink = Arc::clone(&screen);
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n @ 1..) = output.read(&mut buf) {
                sink.lock().unwrap().process(&buf[..n]);
            }
        });
        Tui {
            screen,
            input: pair.master.take_writer().unwrap(),
            child,
        }
    }

    fn send(&mut self, bytes: &str) {
        self.input.write_all(bytes.as_bytes()).unwrap();
        self.input.flush().unwrap();
    }

    fn contents(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    fn wait_for(&self, text: &str) {
        let deadline = Instant::now() + TIMEOUT;
        while !self.contents().contains(text) {
            assert!(
                Instant::now() < deadline,
                "{text:?} not on screen:\n{}",
                self.contents()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_exit(&mut self) -> bool {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.success();
            }
            assert!(
                Instant::now() < deadline,
                "did not exit:\n{}",
                self.contents()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn scan_mark_paste_send_quit() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(tmp.path()).unwrap();
    fs::write(dir.join("note.txt"), "hi").unwrap();
    fs::write(dir.join("My Photo.heic"), "x").unwrap();

    let mut tui = Tui::start(&dir, &["note.txt"]);
    tui.wait_for("> [ ] Fake iPhone");
    assert!(tui.contents().contains("Items (1)"));

    tui.send(" ");
    tui.wait_for("1 marked");

    // A file dropped on the window arrives as a bracketed paste of a shell-escaped path.
    let dropped = dir
        .join("My Photo.heic")
        .display()
        .to_string()
        .replace(' ', "\\ ");
    tui.send(&format!("\x1b[200~{dropped}\x1b[201~"));
    tui.wait_for("Items (2)");

    tui.send("\r");
    tui.wait_for("sent 2 item(s)");
    let args = fs::read_to_string(dir.join("args")).unwrap();
    let expected = format!(
        "send --json --verbose --timeout 300 -- aaaa00000001 {} {}",
        dir.join("note.txt").display(),
        dir.join("My Photo.heic").display()
    );
    assert_eq!(args.trim(), expected);
    assert!(
        !tui.contents().contains("discovery stopped"),
        "the agent must outlive a send:\n{}",
        tui.contents()
    );

    tui.send("q");
    assert!(tui.wait_exit(), "non-zero exit");
    assert!(
        !tui.screen.lock().unwrap().screen().alternate_screen(),
        "terminal not restored"
    );
}

#[test]
fn file_browser_picks_a_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(tmp.path()).unwrap();
    fs::create_dir(dir.join("docs")).unwrap();
    fs::write(dir.join("docs/report.pdf"), "x").unwrap();

    let mut tui = Tui::start(&dir, &[]);
    tui.wait_for("Fake iPhone");
    tui.send("f");
    tui.wait_for("docs/");
    // .., docs/, fake-airdrop: down to docs, open it, down to the file, pick it.
    tui.send("j\rj ");
    tui.wait_for("[x] report.pdf");
    tui.send("\x1b");
    tui.wait_for("Items (1)");
    tui.send("\x03");
    assert!(tui.wait_exit(), "ctrl-c must quit cleanly");
}
