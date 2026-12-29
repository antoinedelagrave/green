//! The headless commands, the real binary against a scripted backend: what scripts and
//! agents rely on. A send reaches only the receivers named, an ID missing from the room sends
//! nothing, every receiver's outcome is reported and decides the exit status, and names from
//! nearby devices cannot drive the terminal.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

/// Two receivers, the second named with an escape sequence (sets the window title) and a
/// bell. A send appends its arguments to `sends`, then succeeds, or is declined by the second.
/// The agent repeats its snapshot until green exits and the write fails (`sleep`: no spin).
/// `printf`, not `echo`: sh's echo would turn the backslashes into the bytes themselves.
const FAKE_BACKEND: &str = r#"#!/bin/sh
if [ "$1" = --agent ]; then
  while :; do
    printf '%s\n' '{"peers":[{"id":"aaaa00000001","name":"Fake iPhone","model":"iPhone16,2","mode":"everyone","replied":true},{"id":"bbbb00000002","name":"Evil\u001b]0;pwned\u0007 Mac","mode":"everyone","replied":true}]}' || exit 0
    sleep 1
  done
fi
echo "$@" >> "$(dirname "$0")/sends"
if [ "$2" = bbbb00000002 ]; then
  printf '%s\n' '{"outcome":"canceled","stage":"waiting_for_answer","items":[]}'
else
  printf '%s\n' '{"outcome":"finished","stage":"progress","items":["x"]}'
fi
"#;

fn green(dir: &Path, args: &[&str]) -> Output {
    let fake = dir.join("fake-backend");
    if !fake.exists() {
        fs::write(&fake, FAKE_BACKEND).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
    Command::new(env!("CARGO_BIN_EXE_green"))
        .args(args)
        .env("GREEN_AGENT", &fake)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn sends(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("sends"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn send_reaches_only_the_receiver_named() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("photo.jpg"), "x").unwrap();
    let out = green(tmp.path(), &["send", "--to", "aaaa00000001", "photo.jpg"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let photo = fs::canonicalize(tmp.path().join("photo.jpg")).unwrap();
    assert_eq!(
        sends(tmp.path()),
        [format!("--send aaaa00000001 {}", photo.display())]
    );
    assert!(text(&out.stdout).contains("Fake iPhone: sent 1 item(s)"));
}

#[test]
fn every_receiver_gets_its_outcome_and_one_decline_fails_the_run() {
    let tmp = tempfile::tempdir().unwrap();
    let out = green(
        tmp.path(),
        &[
            "send",
            "--json",
            "--to",
            "aaaa00000001",
            "--to",
            "bbbb00000002",
            "https://example.com",
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let got: Vec<(&str, &str)> = doc
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["id"].as_str().unwrap(), r["outcome"].as_str().unwrap()))
        .collect();
    assert_eq!(
        got,
        [("aaaa00000001", "sent"), ("bbbb00000002", "canceled")]
    );
}

#[test]
fn an_id_missing_from_the_room_sends_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("photo.jpg"), "x").unwrap();
    let out = green(
        tmp.path(),
        &[
            "send",
            "--wait",
            "1",
            "--to",
            "aaaa00000001",
            "--to",
            "gone00000000",
            "photo.jpg",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("gone00000000"));
    assert!(text(&out.stderr).contains("nothing sent"));
    assert_eq!(sends(tmp.path()), Vec::<String>::new());
}

#[test]
fn list_gives_the_ids_and_never_passes_escapes_to_the_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let out = green(tmp.path(), &["list", "--wait", "1"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let shown = text(&out.stdout);
    assert!(
        shown.contains("aaaa00000001") && shown.contains("Fake iPhone"),
        "{shown}"
    );
    assert!(shown.contains("bbbb00000002"), "{shown}");
    assert!(!shown.contains(['\x1b', '\x07']), "{shown:?}");

    let out = green(tmp.path(), &["list", "--json", "--wait", "1"]);
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = doc
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["aaaa00000001", "bbbb00000002"]);
}

#[test]
fn misuse_is_a_usage_error_and_sends_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [
        &["send", "https://example.com"][..],
        &["send", "--to", "aaaa00000001"],
        &["send", "--to", "aaaa00000001", "no-such-file"],
        // IDs the sender would refuse: said now, not after the whole wait.
        &["send", "--to", "", "https://example.com"],
        &["send", "--to", "-x", "https://example.com"],
        &["list", "--to", "aaaa00000001"],
        &["list", "--wait", "soon"],
    ] {
        let out = green(tmp.path(), args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
    assert_eq!(sends(tmp.path()), Vec::<String>::new());
}

#[test]
fn help_read_through_a_pipe_is_plain_text() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [&["--help"][..], &["list", "--help"], &["send", "--help"]] {
        let out = green(tmp.path(), args);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        let help = text(&out.stdout);
        assert!(help.contains("Usage:"), "{args:?}: {help}");
        assert!(!help.contains(['\x1b', '{']), "{args:?}: {help:?}");
    }
}
