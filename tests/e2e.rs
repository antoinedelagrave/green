//! End to end: the real binary in a pseudo-terminal, against a scripted backend. Covers what
//! the unit tests cannot: terminal setup, crossterm's key and bracketed-paste decoding, the
//! event loop, and restoring the terminal on quit.

use std::fs;
use std::num::NonZeroU16;
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

const ROWS: u16 = 30;
const COLS: u16 = 110;
/// Only bounds a failing test; macOS checks new fake scripts on first run, slow under load.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Stands in for this binary's other roles, the agent (`--agent`) and sends, so the tests never touch
/// AirDrop. The agent prints one snapshot and lives until the TUI closes its stdin; no
/// `exec`, so the shell keeps stdout open (a closed stdout means a dead agent). A send
/// reports success, or, while a file `hold` sits beside the script, waits to be stopped.
const FAKE_BACKEND: &str = r#"#!/bin/sh
if [ "$1" = --agent ]; then
  echo '{"peers":[{"id":"aaaa00000001","name":"Fake iPhone","mode":"everyone","replied":true}]}'
  cat > /dev/null
  exit 0
fi
echo "$@" > "$(dirname "$0")/args"
echo '{"code":11,"data":{},"event":"connecting"}' >&2
if [ -e "$(dirname "$0")/hold" ]; then read _; exit 0; fi
echo '{"outcome":"finished","items":["a","b"],"stage":"progress"}'
"#;

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).expect("terminal size is not zero")
}

/// Reads and writes go through the master's own fd, so `close_window` can close every
/// master fd: portable-pty's reader clone would keep the terminal alive, and its writer types
/// a newline and ^D into it when dropped.
struct Tui {
    screen: Arc<Mutex<vt100::Parser>>,
    master: Option<Box<dyn MasterPty + Send>>,
    fd: RawFd,
    closed: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}

impl Tui {
    fn start(dir: &Path, args: &[&str]) -> Tui {
        Tui::start_under(dir, &[], args)
    }

    /// Runs green as the last argument of `wrapper`, which execs it.
    fn start_under(dir: &Path, wrapper: &[&str], args: &[&str]) -> Tui {
        let backend = dir.join("fake-backend");
        fs::write(&backend, FAKE_BACKEND).unwrap();
        fs::set_permissions(&backend, fs::Permissions::from_mode(0o755)).unwrap();

        let size = PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = native_pty_system().openpty(size).unwrap();
        let green = env!("CARGO_BIN_EXE_green");
        let mut cmd = CommandBuilder::new(wrapper.first().copied().unwrap_or(green));
        if !wrapper.is_empty() {
            cmd.args(&wrapper[1..]);
            cmd.arg(green);
        }
        cmd.args(args);
        cmd.cwd(dir);
        cmd.env("GREEN_AGENT", &backend);
        // Zips go here, where a test can see what is left.
        cmd.env("TMPDIR", dir);
        // vt100 answers no query: every start takes palette's no-answer path, wherever run.
        cmd.env("COLORTERM", "truecolor");
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);

        let screen = Arc::new(Mutex::new(vt100::Parser::new(
            nonzero(ROWS),
            nonzero(COLS),
            0,
        )));
        let fd = pair.master.as_raw_fd().expect("a unix pty has an fd");
        let closed = Arc::new(AtomicBool::new(false));
        let (sink, stop) = (Arc::clone(&screen), Arc::clone(&closed));
        let reader = thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while !stop.load(Ordering::Relaxed) {
                let mut p = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // Short waits, so `close_window` never waits on a read.
                if unsafe { libc::poll(&mut p, 1, 50) } <= 0 {
                    continue;
                }
                let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    return;
                }
                sink.lock().unwrap().process(&buf[..n as usize]);
            }
        });
        Tui {
            screen,
            master: Some(pair.master),
            fd,
            closed,
            reader: Some(reader),
            child,
        }
    }

    fn send(&mut self, bytes: &str) {
        let n = unsafe { libc::write(self.fd, bytes.as_ptr().cast(), bytes.len()) };
        assert_eq!(n, bytes.len() as isize, "short write to the terminal");
    }

    /// What closing the terminal window does: every master fd closed, nothing typed.
    fn close_window(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            reader.join().unwrap();
        }
        self.master = None;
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

impl Drop for Tui {
    fn drop(&mut self) {
        // The reader polls `fd`: stop it before the master, and the fd, go.
        self.closed.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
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
    assert!(tui.contents().contains("Items to send (1)"));

    tui.send(" ");
    tui.wait_for("1 marked");

    // A file dropped on the window arrives as a bracketed paste of a shell-escaped path.
    let dropped = dir
        .join("My Photo.heic")
        .display()
        .to_string()
        .replace(' ', "\\ ");
    tui.send(&format!("\x1b[200~{dropped}\x1b[201~"));
    tui.wait_for("Items to send (2)");

    tui.send("\r");
    tui.wait_for("sent 2 item(s)");
    let args = fs::read_to_string(dir.join("args")).unwrap();
    let expected = format!(
        "--send aaaa00000001 {} {}",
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
    // Newest first, .., fake-backend, docs/: down to docs, open it, pick the newest file.
    tui.send("j\r ");
    tui.wait_for("[x] report.pdf");
    tui.send("\x1b");
    tui.wait_for("Items to send (1)");
    tui.send("\x03");
    assert!(tui.wait_exit(), "ctrl-c must quit cleanly");
}

#[test]
fn a_hangup_still_stops_the_sends_and_deletes_the_zip() {
    // Closing the window sends SIGHUP (a logout, SIGTERM). Killed by it, green would leave the
    // zip, a copy of the files, in $TMPDIR, and the terminal raw.
    let tmp = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(tmp.path()).unwrap();
    fs::write(dir.join("note.txt"), "hi").unwrap();
    fs::write(dir.join("hold"), "").unwrap();
    let zips = || {
        fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("green-"))
            .count()
    };

    let mut tui = Tui::start(&dir, &["note.txt"]);
    tui.wait_for("> [ ] Fake iPhone");
    tui.send(" ");
    tui.wait_for("1 marked");
    tui.send("z");
    tui.wait_for("zip name");
    tui.send("\r");
    tui.wait_for("zipped as note.zip");
    tui.send("\r");
    tui.wait_for("connecting...");
    assert_eq!(zips(), 1, "the batch's zip folder");

    let pid = tui.child.process_id().unwrap().to_string();
    let hup = std::process::Command::new("kill")
        .args(["-HUP", &pid])
        .status();
    assert!(hup.unwrap().success());
    assert!(tui.wait_exit(), "a hangup must end green cleanly");
    assert_eq!(zips(), 0, "zip left behind");
    assert!(
        !tui.screen.lock().unwrap().screen().alternate_screen(),
        "terminal not restored"
    );
}

/// Exits within `within`, or fails with how much CPU it was burning.
fn assert_exits(tui: &mut Tui, within: Duration, why: &str) {
    let deadline = Instant::now() + within;
    while tui.child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let pid = tui.child.process_id().unwrap().to_string();
            let cpu = std::process::Command::new("ps")
                .args(["-o", "pcpu=", "-p", &pid])
                .output()
                .unwrap();
            let _ = tui.child.kill();
            panic!(
                "{why}: still running at {}% CPU",
                String::from_utf8_lossy(&cpu.stdout).trim()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn closing_the_window_ends_green_and_cleans_up() {
    // A closed window takes the terminal away. green must end and clean up, not linger: an
    // input reader that loops on the dead terminal spins at 100% CPU forever. The kernel
    // sends SIGHUP; the second run blocks it, so the dead terminal alone must be noticed.
    // The screen is still when the window closes: a redraw would fail on the dead terminal
    // and end green by another way. Within 5 s: discovery's stall check redraws at 10 s.
    let block_hangup: &[&str] = &[
        "perl",
        "-MPOSIX",
        "-e",
        "sigprocmask(SIG_BLOCK, POSIX::SigSet->new(SIGHUP)) or die; exec @ARGV or die",
    ];
    for (wrapper, how) in [(&[][..], "with SIGHUP"), (block_hangup, "without SIGHUP")] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap();
        fs::write(dir.join("note.txt"), "hi").unwrap();
        let mut tui = Tui::start_under(&dir, wrapper, &["note.txt"]);
        tui.wait_for("> [ ] Fake iPhone");
        tui.send(" ");
        tui.wait_for("1 marked");
        tui.send("z");
        tui.wait_for("zip name");
        tui.send("\r");
        tui.wait_for("zipped as note.zip");

        tui.close_window();
        assert_exits(&mut tui, Duration::from_secs(5), how);
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("green-"))
            .collect();
        assert!(left.is_empty(), "{how}: zip left behind");
    }
}

#[test]
fn help_version_and_unknown_options_answer_without_a_terminal() {
    let run = |arg: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_green"))
            .arg(arg)
            .output()
            .unwrap()
    };
    let version = run("--version");
    assert!(version.status.success());
    let expected = format!("green {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8_lossy(&version.stdout), expected);
    let help = run("-h");
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: green [FILE|URL]..."));
    let unknown = run("--nope");
    assert_eq!(unknown.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown option --nope"));
}

#[test]
fn a_late_background_answer_is_not_typed_into_the_tui() {
    // Over ssh, or on a loaded machine, the terminal answers palette's OSC 11 and DA1 after
    // its wait: those bytes reach the event loop as keys (`/` opens the filter).
    let tmp = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(tmp.path()).unwrap();
    let mut tui = Tui::start(&dir, &[]);
    tui.wait_for("Fake iPhone");
    // Ended by ST, as most terminals do, then by BEL, as some do.
    tui.send("\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[?62;22c");
    tui.send("\x1b]11;rgb:0000/0000/0000\x07");
    thread::sleep(Duration::from_millis(1500));
    let screen = tui.contents();
    assert!(
        !screen.contains("filter:"),
        "late answer opened the filter:\n{screen}"
    );
    assert!(
        screen.contains("Fake iPhone"),
        "late answer hid the receivers:\n{screen}"
    );
    // Keys after it work again.
    tui.send("/");
    tui.wait_for("filter:");
    tui.send("\x03");
    assert!(tui.wait_exit());
}
