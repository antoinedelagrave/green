//! Test helpers: a scripted stand-in for the `airdrop` binary.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use crate::backend::Msg;

/// Writes an executable `sh` script to `dir` and returns its path, for `Backend::new`.
pub fn fake_backend(dir: &Path, body: &str) -> String {
    let path = dir.join("fake-airdrop");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

/// Next message, failing the test instead of hanging when none comes.
pub fn recv(rx: &Receiver<Msg>) -> Msg {
    rx.recv_timeout(Duration::from_secs(10))
        .expect("no message from worker within 10 s")
}
