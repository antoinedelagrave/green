//! Zipping the payload before it is sent, with macOS tools only.
//!
//! `ditto` (what Finder's "Compress" runs) archives a single source, so the picked files and
//! folders are first gathered in a staging folder named after the zip, with `cp -c`: on the
//! same APFS volume that makes clones (instant, no extra space), from another volume real
//! copies. `ditto -c -k --keepParent` then zips that folder, so the receiver unzips one
//! folder `Name/` holding the items. `--sequesterRsrc` puts resource forks and extended
//! attributes in `__MACOSX`, as Finder does.

use std::fs::DirBuilder;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::{env, fs, io, process};

use crate::backend::Msg;

/// The tools used, replaceable in tests.
#[derive(Clone, Debug)]
pub struct Tools {
    pub cp: String,
    pub ditto: String,
}

impl Default for Tools {
    fn default() -> Self {
        Tools {
            cp: "/bin/cp".into(),
            ditto: "/usr/bin/ditto".into(),
        }
    }
}

/// A fresh, empty scratch folder for one batch, only ours to read. Never one that exists: a
/// name taken (an old run's leftover, or planted, even as a symlink) moves on to the next.
pub fn scratch_dir() -> io::Result<PathBuf> {
    static BATCH: AtomicUsize = AtomicUsize::new(0);
    loop {
        let n = BATCH.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("green-{}-{n}", process::id()));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return fs::canonicalize(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 1000 => {}
            Err(e) => return Err(e),
        }
    }
}

/// Deletes `dir` without waiting for the disk, which takes seconds for a staged copy of a big
/// folder (9 s for 60k files): it is renamed out of the way at once, then `rm -rf` erases it
/// in its own process group, so neither green's exit nor a ^C or a hangup cuts it short.
pub fn discard(dir: &Path) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    // Not `green-`: what is left under that name is a leak.
    let trash = env::temp_dir().join(format!(".green-trash-{}-{n}", process::id()));
    if fs::rename(dir, &trash).is_err() {
        // Another volume, or a name taken: the slow way.
        let _ = fs::remove_dir_all(dir);
        return;
    }
    let rm = crate::backend::spawn(
        Command::new("/bin/rm")
            .arg("-rf")
            .arg(&trash)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0),
    );
    match rm {
        // Reaped here; once green is gone, by launchd.
        Ok(mut child) => drop(thread::spawn(move || child.wait())),
        Err(_) => {
            let _ = fs::remove_dir_all(&trash);
        }
    }
}

/// A zip name as typed, without `.zip`, or why it cannot be used.
pub fn check_name(typed: &str) -> Result<String, String> {
    let name = typed.trim();
    let name = name.strip_suffix(".zip").unwrap_or(name).trim();
    if name.is_empty() {
        return Err("the zip needs a name".into());
    }
    // `/` separates folders, and Finder shows `:` as `/`.
    if name.contains(['/', ':', '\0']) {
        return Err(format!("{name:?}: a file name cannot contain / or :"));
    }
    if name.starts_with('.') {
        return Err(format!("{name:?}: a name starting with . would be hidden"));
    }
    // 255 bytes per name on APFS, `.zip` included.
    if name.len() > 251 {
        return Err("that name is too long".into());
    }
    Ok(name.to_owned())
}

/// The name a lone item gives its zip (`Trip` for `Trip/` or `Trip.pdf`); `Archive`, as
/// Finder names it, for several.
pub fn default_name(paths: &[&Path]) -> String {
    match paths {
        [one] => one
            .file_stem()
            .map_or("Archive".into(), |s| s.to_string_lossy().into_owned()),
        _ => "Archive".into(),
    }
}

/// A file name two items share, ignoring case as Macs do; they would overwrite each other in
/// the zip, or on the receiver's disk. Names that differ only in their accents' encoding are
/// caught by `zip`, on the disk.
pub fn clash(paths: &[&Path]) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    paths
        .iter()
        .filter_map(|p| p.file_name())
        .find(|n| !seen.insert(n.to_string_lossy().to_lowercase()))
        .map(|n| n.to_string_lossy().into_owned())
}

/// A running zip job; `cancel` stops it at whichever step it is.
pub struct Job {
    current: Arc<Mutex<Option<Child>>>,
    canceled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Job {
    /// Blocks until the worker is gone. Its folder must not be deleted before: the worker
    /// creates and removes files in it, and a concurrent delete can leave it behind.
    pub fn wait(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    pub fn cancel(&self) {
        // Under the lock, so the worker cannot start a step after this.
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        self.canceled.store(true, Ordering::Relaxed);
        if let Some(child) = current.as_mut() {
            let _ = child.kill();
        }
    }
}

/// Starts zipping `items` into `scratch/<name>.zip` on its own thread and returns the job
/// and the zip's path. Reports one `Packed` with the zip's size, or why it failed
/// ("canceled" when stopped).
pub fn zip(
    tools: &Tools,
    items: &[&Path],
    name: &str,
    scratch: &Path,
    tx: Sender<Msg>,
) -> (Job, PathBuf) {
    let stage_root = scratch.join("stage");
    let stage = stage_root.join(name);
    let dest = scratch.join(format!("{name}.zip"));
    // Each copy with the name it takes in the stage, which must still be free.
    let mut steps: Vec<(Option<PathBuf>, Command)> = items
        .iter()
        .map(|item| {
            let mut cp = Command::new(&tools.cp);
            cp.args(["-c", "-R", "-p"]).arg(item).arg(&stage);
            (item.file_name().map(|n| stage.join(n)), cp)
        })
        .collect();
    let mut ditto = Command::new(&tools.ditto);
    ditto
        .args(["-c", "-k", "--sequesterRsrc", "--keepParent"])
        .arg(&stage)
        .arg(&dest);
    steps.push((None, ditto));

    let current = Arc::new(Mutex::new(None));
    let canceled = Arc::new(AtomicBool::new(false));
    let mut job = Job {
        current: Arc::clone(&current),
        canceled: Arc::clone(&canceled),
        worker: None,
    };
    let zip_path = dest.clone();
    job.worker = Some(thread::spawn(move || {
        // `create_dir`, not `create_dir_all`: if the batch was cleaned up before this thread
        // started, recreating its folder would leak it.
        let result = fs::create_dir(&stage_root)
            .and_then(|()| fs::create_dir(&stage))
            .map_err(|e| format!("cannot create {}: {e}", stage.display()))
            .and_then(|()| run(steps, &current, &canceled))
            .and_then(|()| {
                fs::metadata(&zip_path)
                    .map(|m| m.len())
                    .map_err(|e| format!("zip missing: {e}"))
            });
        // The staged copies are not needed once the zip exists, or failed to.
        discard(&stage_root);
        let _ = tx.send(Msg::Packed { result });
    }));
    (job, dest)
}

/// Runs the steps in order; the first failure, or a cancel, skips the rest. A step whose
/// name is already taken fails: the disk, not `clash`, knows which names it takes for one
/// (case, and accents encoded two ways: `é` or `e` + `´`), and a copy there would replace
/// a file or merge into a folder.
fn run(
    steps: Vec<(Option<PathBuf>, Command)>,
    current: &Mutex<Option<Child>>,
    canceled: &AtomicBool,
) -> Result<(), String> {
    for (into, mut cmd) in steps {
        let program = cmd.get_program().to_string_lossy().into_owned();
        if let Some(into) = into.filter(|p| p.symlink_metadata().is_ok()) {
            let name = into.file_name().unwrap_or_default().to_string_lossy();
            return Err(format!(
                "two items would be named {name} in the zip (this Mac reads names that differ \
                 only in case or accents as one)"
            ));
        }
        let err = {
            let mut slot = current.lock().unwrap_or_else(PoisonError::into_inner);
            if canceled.load(Ordering::Relaxed) {
                return Err("canceled".into());
            }
            let mut child = crate::backend::spawn(
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped()),
            )
            .map_err(|e| format!("cannot run {program}: {e}"))?;
            let err = child.stderr.take();
            *slot = Some(child);
            err
        };
        let mut why = String::new();
        if let Some(mut err) = err {
            let _ = err.read_to_string(&mut why);
        }
        // stderr is closed: the step has exited or is exiting, so this wait is short.
        let status = {
            let mut slot = current.lock().unwrap_or_else(PoisonError::into_inner);
            let status = slot.as_mut().map(Child::wait);
            *slot = None;
            status
        };
        match status {
            Some(Ok(s)) if s.success() => {}
            Some(Ok(s)) if s.code().is_none() => return Err("canceled".into()),
            Some(Ok(s)) => {
                return Err(match why.trim() {
                    "" => format!("{program} exited with {}", s.code().unwrap_or(-1)),
                    w => w.to_owned(),
                });
            }
            Some(Err(e)) => return Err(e.to_string()),
            None => return Err("canceled".into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::testutil::{fake_backend, recv};

    #[test]
    fn checks_names() {
        assert_eq!(check_name(" Trip "), Ok("Trip".into()));
        assert_eq!(check_name("Trip.zip"), Ok("Trip".into()));
        assert_eq!(check_name("Été 2026"), Ok("Été 2026".into()));
        for bad in ["", "  ", ".zip", "a/b", "a:b", ".hidden", &"x".repeat(252)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_the_zip_after_a_lone_item() {
        assert_eq!(default_name(&[Path::new("/a/Trip")]), "Trip");
        assert_eq!(default_name(&[Path::new("/a/report.pdf")]), "report");
        let two = [Path::new("/a/x"), Path::new("/b/y")];
        assert_eq!(default_name(&two), "Archive");
        assert_eq!(default_name(&[]), "Archive");
    }

    #[test]
    fn finds_items_that_would_overwrite_each_other() {
        let same = [
            Path::new("/a/notes.txt"),
            Path::new("/b/x"),
            Path::new("/c/notes.txt"),
        ];
        assert_eq!(clash(&same), Some("notes.txt".into()));
        assert_eq!(clash(&[Path::new("/a/x"), Path::new("/a/y")]), None);
        // The receiver's Mac, like this one, ignores case: one would replace the other.
        let case = [Path::new("/x/Notes.txt"), Path::new("/y/notes.txt")];
        assert!(clash(&case).is_some());
    }

    #[test]
    fn names_the_disk_takes_for_one_never_lose_a_file() {
        // `café` typed two ways (NFC, NFD) and folders differing in case: APFS sees one
        // name each, so a copy would replace or merge into the other. Refused, not zipped.
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for (dir, name) in [("x", "caf\u{e9}.txt"), ("y", "cafe\u{301}.txt")] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join(name), dir).unwrap();
        }
        let (a, b) = (root.join("x/caf\u{e9}.txt"), root.join("y/cafe\u{301}.txt"));
        let scratch = root.join("scratch");
        fs::create_dir(&scratch).unwrap();
        let (tx, rx) = mpsc::channel();
        zip(&Tools::default(), &[&a, &b], "Trip", &scratch, tx);
        let msg = recv(&rx);
        assert!(
            matches!(&msg, Msg::Packed { result: Err(w) } if w.contains("would be named")),
            "{msg:?}"
        );
        assert!(!scratch.join("stage").exists());
    }

    #[test]
    fn scratch_dirs_are_fresh_private_and_distinct() {
        use std::os::unix::fs::PermissionsExt;
        let a = scratch_dir().unwrap();
        let b = scratch_dir().unwrap();
        assert_ne!(a, b);
        assert!(a.is_dir() && fs::read_dir(&a).unwrap().next().is_none());
        let mode = fs::metadata(&a).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{mode:o}");
        fs::remove_dir_all(a).unwrap();
        fs::remove_dir_all(b).unwrap();
    }

    #[test]
    fn zips_files_and_folders_from_anywhere_into_one_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let photos = tmp.path().join("a/Photos");
        fs::create_dir_all(photos.join("raw")).unwrap();
        fs::write(photos.join("raw/dog.dng"), "woof").unwrap();
        let note = tmp.path().join("b/note.txt");
        fs::create_dir_all(note.parent().unwrap()).unwrap();
        fs::write(&note, "hi").unwrap();
        let scratch = tmp.path().join("scratch");
        fs::create_dir(&scratch).unwrap();

        let (tx, rx) = mpsc::channel();
        let items = [photos.as_path(), note.as_path()];
        let (_job, dest) = zip(&Tools::default(), &items, "Trip", &scratch, tx);
        let Msg::Packed { result: Ok(size) } = recv(&rx) else {
            panic!("zip failed")
        };
        assert_eq!(dest, scratch.join("Trip.zip"));
        assert_eq!(size, fs::metadata(&dest).unwrap().len());
        assert!(!scratch.join("stage").exists(), "staged copies left behind");

        let back = tmp.path().join("back");
        let unzip = Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(&dest)
            .arg(&back)
            .status();
        assert!(unzip.unwrap().success());
        let read = |p: &str| fs::read_to_string(back.join(p)).unwrap();
        assert_eq!(read("Trip/Photos/raw/dog.dng"), "woof");
        assert_eq!(read("Trip/note.txt"), "hi");
    }

    #[test]
    fn reports_why_it_failed_and_cleans_the_stage() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing.txt");
        let (tx, rx) = mpsc::channel();
        zip(&Tools::default(), &[&missing], "X", tmp.path(), tx);
        let Msg::Packed { result: Err(why) } = recv(&rx) else {
            panic!("zipping a missing file succeeded")
        };
        assert!(why.contains("missing.txt"), "{why}");
        assert!(!tmp.path().join("stage").exists());
        assert!(!tmp.path().join("X.zip").exists());
    }

    #[test]
    fn cancel_stops_the_running_step_and_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let slow = Tools {
            cp: fake_backend(tmp.path(), "exec sleep 30"),
            ditto: "/nonexistent/ditto".into(),
        };
        let (tx, rx) = mpsc::channel();
        let (job, _) = zip(&slow, &[tmp.path()], "X", tmp.path(), tx);
        // Let the copy start, then stop it.
        while job.current.lock().unwrap().is_none() {
            thread::yield_now();
        }
        job.cancel();
        assert!(matches!(recv(&rx), Msg::Packed { result: Err(w) } if w == "canceled"));
    }

    #[test]
    fn a_cancel_answers_at_once_however_big_the_stage() {
        // A staged copy of a repo with its target/ (60k files) took 9 s to delete, and the
        // cancel waited for it: the window looked frozen, and a quit hung on it.
        let tmp = tempfile::tempdir().unwrap();
        let ready = tmp.path().join("ready");
        let fill = format!(
            r#"for a; do d="$a"; done
cd "$d" || exit 1
i=0; while [ $i -lt 20000 ]; do : > f$i; i=$((i+1)); done
: > "{}"
exec sleep 30"#,
            ready.display()
        );
        let slow = Tools {
            cp: fake_backend(tmp.path(), &fill),
            ditto: "/nonexistent/ditto".into(),
        };
        let scratch = tmp.path().join("scratch");
        fs::create_dir(&scratch).unwrap();
        let (tx, rx) = mpsc::channel();
        let (job, _) = zip(&slow, &[tmp.path()], "X", &scratch, tx);
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "the fake never filled the stage");
            thread::sleep(Duration::from_millis(20));
        }
        let asked = Instant::now();
        job.cancel();
        assert!(matches!(recv(&rx), Msg::Packed { result: Err(w) } if w == "canceled"));
        assert!(
            asked.elapsed() < Duration::from_millis(500),
            "{:?}",
            asked.elapsed()
        );
        assert!(!scratch.join("stage").exists());
    }

    #[test]
    fn missing_tool_is_an_error_not_a_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let none = Tools {
            cp: "/nonexistent/cp".into(),
            ditto: "/nonexistent/ditto".into(),
        };
        let (tx, rx) = mpsc::channel();
        zip(&none, &[tmp.path()], "X", tmp.path(), tx);
        let msg = recv(&rx);
        assert!(
            matches!(&msg, Msg::Packed { result: Err(w) } if w.contains("cannot run")),
            "{msg:?}"
        );
    }
}
