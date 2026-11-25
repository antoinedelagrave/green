//! Test helpers: a scripted stand-in for the `airdrop` binary and the agent.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use std::{fs, thread};

use crate::backend::Msg;

/// Writes an executable `sh` script to `dir` and returns its path, for `Backend::new`.
pub fn fake_backend(dir: &Path, body: &str) -> String {
    let path = dir.join("fake-airdrop");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

/// Next message, failing the test instead of hanging when none comes. Generous: macOS
/// checks every new fake script on its first run, which queues up to seconds under load.
pub fn recv(rx: &Receiver<Msg>) -> Msg {
    rx.recv_timeout(Duration::from_secs(30))
        .expect("no message from worker within 30 s")
}

/// The contents of `path` once a background process has written a whole line to it; what
/// is there after 5 s otherwise.
pub fn written(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let got = fs::read_to_string(path).unwrap_or_default();
        if got.ends_with('\n') || Instant::now() > deadline {
            return got;
        }
        thread::sleep(Duration::from_millis(20));
    }
}
