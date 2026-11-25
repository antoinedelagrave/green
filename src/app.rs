//! Application state and key handling. Owned by the main thread; worker threads only send
//! `Msg`s, so nothing here needs a lock except the child process handles.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use std::{env, fs};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;

use crate::archive;
use crate::backend::{Backend, Msg, Outcome, Progress};
use crate::browser::Browser;
use crate::input::{resolve, split_words};
use crate::nearby::{self, Device};
use crate::peer::{self, Peer};

pub const START_HINT: &str =
    "receivers must be awake, nearby, and set to Everyone (or have you as a contact)";
pub const CODE_HINT: &str =
    "macOS may ask for an AirDrop code: type the one shown on their device (3 wrong codes fail it)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    Add,
    Filter,
    /// The zip's name, asked when zipping is turned on.
    Zip,
    /// A name to remember for the highlighted receiver.
    Label,
}

/// What the left pane lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Receivers,
    /// Apple devices heard over Bluetooth; nothing to send to.
    Nearby,
}

/// The stage of a running transfer, as the animation draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Connecting,
    Waiting,
    Sending,
}

pub struct Transfer {
    pub name: String,
    pub state: String,
    pub link: Link,
    pub progress: Option<Progress>,
    pub started: Instant,
    /// `None` while running.
    pub outcome: Option<Outcome>,
    child: Arc<Mutex<Child>>,
}

impl Transfer {
    pub fn running(&self) -> bool {
        self.outcome.is_none()
    }
}

/// The payload being zipped before a send.
pub struct Pack {
    /// The zip's file name, as the receiver will see it.
    pub name: String,
    pub started: Instant,
    /// `None` while running, then the zip's size or why it failed.
    pub result: Option<Result<u64, String>>,
    job: archive::Job,
}

impl Pack {
    pub fn running(&self) -> bool {
        self.result.is_none()
    }
}

/// A send waiting for its zip: the receivers chosen when it started, and the items to send
/// (the zip, then any URLs).
struct Pending {
    targets: Vec<(String, String)>,
    items: Vec<String>,
}

pub struct App {
    backend: Backend,
    tx: Sender<Msg>,
    pub peers: Vec<Peer>,
    /// Index into `visible()`, not into `peers`.
    pub peer_state: ListState,
    pub scanned: bool,
    /// Contacts Only receivers likely hiding, from the last good scan.
    pub scan_note: String,
    /// Why the last scan failed; cleared by the next good one.
    pub scan_error: Option<String>,
    /// Why discovery cannot save names, as the last snapshot said.
    store_error: Option<String>,
    /// Receiver IDs; an ID that changes between scans drops its mark.
    pub marked: HashSet<String>,
    pub view: View,
    /// Strongest signal first.
    pub nearby: Vec<Device>,
    /// Index into `visible_nearby()`.
    pub nearby_state: ListState,
    pub label_buf: String,
    /// The receiver a label is being typed for.
    label_for: Option<String>,
    /// `X` was pressed once; the next `X` clears the payload.
    clear_armed: bool,
    pub filter: String,
    pub add_buf: String,
    pub prompt: Option<Prompt>,
    pub browser: Option<Browser>,
    browse_dir: PathBuf,
    /// Absolute paths or URLs, in the order added.
    pub items: Vec<String>,
    pub status: String,
    /// The status line reports a problem rather than a hint.
    pub status_warn: bool,
    pub transfers: Vec<Transfer>,
    /// Zip the payload's files and folders into `<name>.zip` before sending (`z`).
    pub zip_name: Option<String>,
    pub zip_buf: String,
    /// The current batch's zip job.
    pub pack: Option<Pack>,
    pending: Option<Pending>,
    /// Where the current batch's zip lives; removed once the batch is over.
    scratch: Option<PathBuf>,
    tools: archive::Tools,
    pub quit: bool,
}

impl App {
    pub fn new(backend: Backend, tx: Sender<Msg>, browse_dir: PathBuf) -> App {
        App {
            backend,
            tx,
            peers: Vec::new(),
            peer_state: ListState::default(),
            scanned: false,
            scan_note: String::new(),
            scan_error: None,
            store_error: None,
            marked: HashSet::new(),
            view: View::Receivers,
            nearby: Vec::new(),
            nearby_state: ListState::default(),
            label_buf: String::new(),
            label_for: None,
            clear_armed: false,
            filter: String::new(),
            add_buf: String::new(),
            prompt: None,
            browser: None,
            browse_dir,
            items: Vec::new(),
            status: START_HINT.into(),
            status_warn: false,
            transfers: Vec::new(),
            zip_name: None,
            zip_buf: String::new(),
            pack: None,
            pending: None,
            scratch: None,
            tools: archive::Tools::default(),
            quit: false,
        }
    }

    /// Adds each word that resolves to a path or URL, once; reports the others.
    pub fn add_items(&mut self, words: impl IntoIterator<Item = String>) {
        let mut errors = Vec::new();
        for w in words {
            match resolve(&w) {
                Ok(item) if !self.items.contains(&item) => self.items.push(item),
                Ok(_) => {}
                Err(e) => errors.push(e),
            }
        }
        if !errors.is_empty() {
            self.warn(errors.join("; "));
        }
    }

    fn note(&mut self, text: impl Into<String>) {
        (self.status, self.status_warn) = (text.into(), false);
    }

    fn warn(&mut self, text: impl Into<String>) {
        (self.status, self.status_warn) = (text.into(), true);
    }

    /// Swaps the zip tools, for tests of slow or failing zipping.
    #[cfg(test)]
    pub fn set_tools(&mut self, tools: archive::Tools) {
        self.tools = tools;
    }

    /// A batch is still zipping or sending.
    pub fn busy(&self) -> bool {
        self.transfers.iter().any(Transfer::running)
            || self.pack.as_ref().is_some_and(Pack::running)
    }

    /// The queued files and folders, the part of the payload a zip can hold (URLs cannot).
    pub fn paths(&self) -> Vec<&Path> {
        self.items
            .iter()
            .filter(|i| i.starts_with('/'))
            .map(Path::new)
            .collect()
    }

    /// Deletes the current batch's zip. Called when the batch ends and on quit.
    pub fn cleanup(&mut self) {
        if let Some(dir) = self.scratch.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    pub fn visible(&self) -> Vec<&Peer> {
        self.peers
            .iter()
            .filter(|p| p.matches(&self.filter))
            .collect()
    }

    pub fn selected(&self) -> Option<&Peer> {
        self.peer_state
            .selected()
            .and_then(|i| self.visible().get(i).copied())
    }

    fn selected_id(&self) -> Option<String> {
        self.selected().map(|p| p.id.clone())
    }

    pub fn visible_nearby(&self) -> Vec<&Device> {
        self.nearby
            .iter()
            .filter(|d| d.matches(&self.filter))
            .collect()
    }

    pub fn selected_device(&self) -> Option<&Device> {
        self.nearby_state
            .selected()
            .and_then(|i| self.visible_nearby().get(i).copied())
    }

    fn reselect_nearby(&mut self, keep: Option<String>) {
        let v = self.visible_nearby();
        let idx = keep
            .and_then(|id| v.iter().position(|d| d.id == id))
            .or((!v.is_empty()).then_some(0));
        self.nearby_state.select(idx);
    }

    fn selected_device_id(&self) -> Option<String> {
        self.selected_device().map(|d| d.id.clone())
    }

    /// Re-selects receiver `keep` among the visible ones, or the first one, so the cursor
    /// does not jump when a rescan reorders the list or the filter changes.
    fn reselect(&mut self, keep: Option<String>) {
        let v = self.visible();
        let idx = keep
            .and_then(|id| v.iter().position(|p| p.id == id))
            .or((!v.is_empty()).then_some(0));
        self.peer_state.select(idx);
    }

    pub fn on_msg(&mut self, m: Msg) {
        match m {
            Msg::Scan(Ok(scan)) => {
                let keep = self.selected_id();
                self.peers = peer::peers(&scan);
                self.reselect(keep);
                let keep = self.selected_device_id();
                self.nearby = nearby::devices(&scan);
                self.reselect_nearby(keep);
                self.scanned = true;
                self.scan_error = None;
                self.scan_note = match scan["likely_hiding"].as_u64() {
                    Some(n) if n > 0 => format!(" {n} likely hiding (Contacts Only) "),
                    _ => String::new(),
                };
                // Said once per new problem: labels then live only until discovery restarts.
                let store_error = scan["store_error"].as_str().map(str::to_owned);
                if let Some(e) = store_error
                    .as_ref()
                    .filter(|e| Some(*e) != self.store_error.as_ref())
                {
                    self.warn(format!("names cannot be saved: {e}"));
                }
                self.store_error = store_error;
            }
            Msg::Scan(Err(e)) => self.scan_error = Some(e),
            Msg::Stage {
                index,
                stage,
                progress,
            } => {
                if let Some(t) = self.transfers.get_mut(index) {
                    t.progress = progress.or(t.progress);
                    (t.state, t.link) = match stage.as_str() {
                        "connecting" => ("connecting...".into(), Link::Connecting),
                        "waiting_for_answer" => {
                            ("waiting for them to accept...".into(), Link::Waiting)
                        }
                        "started" | "progress" => ("sending".into(), Link::Sending),
                        other => (other.into(), t.link),
                    };
                }
            }
            Msg::Done {
                index,
                outcome,
                summary,
            } => {
                if let Some(t) = self.transfers.get_mut(index) {
                    (t.state, t.progress, t.outcome) = (summary, None, Some(outcome));
                }
                if !self.busy() {
                    self.cleanup();
                }
            }
            Msg::Packed { result } => {
                let Some(pack) = self.pack.as_mut() else {
                    return;
                };
                pack.result = Some(result.clone());
                let name = pack.name.clone();
                let Some(pending) = self.pending.take() else {
                    return;
                };
                // Fail closed: without the whole zip, nobody gets anything.
                match result {
                    Ok(_) => self.launch(pending.targets, &pending.items),
                    Err(e) => {
                        self.warn(match e.as_str() {
                            "canceled" => "canceled while zipping; nothing was sent".into(),
                            _ => format!("could not zip {name} ({e}); nothing was sent"),
                        });
                        self.cleanup();
                    }
                }
            }
        }
    }

    /// Sends the items to every marked receiver in parallel, or to the highlighted one if none
    /// is marked. Each receiver answers its own prompt, so one slow person blocks no one else.
    /// With zipping on, the files and folders are zipped first and the sends start once the
    /// zip is complete.
    fn start_send(&mut self) {
        // Transfer indices stay valid because the list is only replaced once the whole batch
        // is over.
        if self.busy() {
            self.warn("transfers still running (c cancels them)");
            return;
        }
        if self.items.is_empty() {
            self.warn("nothing to send: press f or a, or drop files on the window");
            return;
        }
        let mut targets: Vec<(String, String)> = self
            .peers
            .iter()
            .filter(|p| self.marked.contains(&p.id))
            .map(|p| (p.id.clone(), p.label.clone()))
            .collect();
        if targets.is_empty() {
            targets.extend(self.selected().map(|p| (p.id.clone(), p.label.clone())));
        }
        if targets.is_empty() {
            self.warn("no receiver selected");
            return;
        }
        let paths = self.paths();
        let (Some(name), false) = (self.zip_name.clone(), paths.is_empty()) else {
            let items = self.items.clone();
            return self.start(targets, &items);
        };
        if let Some(dup) = archive::clash(&paths) {
            return self.warn(format!(
                "two items are named {dup} and would overwrite each other in the zip; \
                 remove one, or press z to send them as they are"
            ));
        }
        let scratch = match archive::scratch_dir() {
            Ok(dir) => dir,
            Err(e) => return self.warn(format!("cannot create a folder for the zip: {e}")),
        };
        let count = paths.len();
        let (job, zip) = archive::zip(&self.tools, &paths, &name, &scratch, self.tx.clone());
        // The zip, then the URLs, which a zip cannot hold.
        let mut items = vec![zip.display().to_string()];
        items.extend(self.items.iter().filter(|i| !i.starts_with('/')).cloned());
        self.transfers.clear();
        self.cleanup();
        self.scratch = Some(scratch);
        self.pack = Some(Pack {
            name: format!("{name}.zip"),
            started: Instant::now(),
            result: None,
            job,
        });
        self.pending = Some(Pending { targets, items });
        self.note(format!(
            "zipping {count} item(s) into {name}.zip before sending..."
        ));
    }

    /// A new batch without a zip.
    fn start(&mut self, targets: Vec<(String, String)>, items: &[String]) {
        self.transfers.clear();
        self.pack = None;
        self.cleanup();
        self.launch(targets, items);
    }

    /// Starts one send per receiver, in parallel.
    fn launch(&mut self, targets: Vec<(String, String)>, items: &[String]) {
        self.note(CODE_HINT);
        for (id, name) in targets {
            let index = self.transfers.len();
            match self.backend.send(index, &id, items, self.tx.clone()) {
                Ok(child) => self.transfers.push(Transfer {
                    name,
                    state: "starting...".into(),
                    link: Link::Connecting,
                    progress: None,
                    started: Instant::now(),
                    outcome: None,
                    child,
                }),
                Err(e) => self.warn(e),
            }
        }
    }

    pub fn cancel(&mut self) {
        // ponytail: SIGKILL; sharingd drops the operation when its client dies. A SIGINT
        // handler in the backend calling SFOperationCancel would withdraw prompts cleanly.
        for t in self.transfers.iter().filter(|t| t.running()) {
            let _ = t
                .child
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .kill();
        }
        if let Some(p) = self.pack.as_ref().filter(|p| p.running()) {
            p.job.cancel();
        }
    }

    fn buf(&mut self, p: Prompt) -> &mut String {
        match p {
            Prompt::Add => &mut self.add_buf,
            Prompt::Filter => &mut self.filter,
            Prompt::Zip => &mut self.zip_buf,
            Prompt::Label => &mut self.label_buf,
        }
    }

    /// `X` twice: empties the queue, turns zipping off, and drops finished transfer rows.
    fn clear_payload(&mut self, armed: bool) {
        let rows = !self.busy() && (!self.transfers.is_empty() || self.pack.is_some());
        if self.items.is_empty() && self.zip_name.is_none() && !rows {
            return self.note("nothing to clear");
        }
        if !armed {
            self.clear_armed = true;
            return self.warn(format!(
                "press X again to clear the {} queued item(s) and start over",
                self.items.len()
            ));
        }
        self.items.clear();
        self.zip_name = None;
        // Running transfers keep their rows (and c still cancels them); they no longer
        // depend on the queue.
        if !self.busy() {
            self.transfers.clear();
            self.pack = None;
        }
        self.note("payload cleared: pick new files with f or a, or drop them here");
    }

    /// `n` on a receiver that withholds its name: ask for one to remember.
    fn start_label(&mut self) {
        let Some(p) = self.selected() else {
            return self.warn("no receiver selected");
        };
        if p.own_name {
            return self.warn(format!("{} reports its own name", p.label));
        }
        let current = p.label.strip_suffix(" (remembered)").map(str::to_owned);
        self.label_for = Some(p.id.clone());
        self.label_buf = current.unwrap_or_default();
        self.prompt = Some(Prompt::Label);
    }

    fn finish_label(&mut self) {
        let name = self.label_buf.trim().to_owned();
        if name.is_empty() {
            return self.warn("a label needs some text");
        }
        let Some(id) = self.label_for.take() else {
            self.prompt = None;
            return;
        };
        self.prompt = None;
        self.label_buf.clear();
        match self.backend.name(&id, &name) {
            Ok(()) => {
                if let Some(p) = self.peers.iter_mut().find(|p| p.id == id) {
                    p.label = format!("{name} (remembered)");
                }
                self.note(format!("{name} is remembered for this receiver"));
            }
            Err(e) => self.warn(format!("could not remember the name: {e}")),
        }
    }

    pub fn key(&mut self, k: KeyEvent) {
        let armed = std::mem::take(&mut self.clear_armed);
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
        } else if self.prompt.is_none() && k.code == KeyCode::Char('X') {
            self.clear_payload(armed);
        } else if self.browser.is_some() {
            self.browser_key(k);
        } else if let Some(p) = self.prompt {
            self.prompt_key(p, k);
        } else {
            self.main_key(k);
        }
    }

    fn main_key(&mut self, k: KeyEvent) {
        if self.view == View::Nearby {
            match k.code {
                KeyCode::Down | KeyCode::Char('j') => return self.nearby_state.select_next(),
                KeyCode::Up | KeyCode::Char('k') => return self.nearby_state.select_previous(),
                KeyCode::Char(' ') | KeyCode::Char('n') | KeyCode::Enter => {
                    return self.warn(
                        "Bluetooth sightings cannot be sent to or named; tab back to Receivers",
                    );
                }
                _ => {}
            }
        }
        match k.code {
            KeyCode::Tab => {
                self.view = match self.view {
                    View::Receivers => View::Nearby,
                    View::Nearby => View::Receivers,
                };
            }
            KeyCode::Char('n') => self.start_label(),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Down | KeyCode::Char('j') => self.peer_state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => self.peer_state.select_previous(),
            KeyCode::Char(' ') => {
                if let Some(id) = self.selected_id() {
                    if !self.marked.remove(&id) {
                        self.marked.insert(id);
                    }
                }
            }
            KeyCode::Char('/') => self.prompt = Some(Prompt::Filter),
            KeyCode::Char('a') => self.prompt = Some(Prompt::Add),
            KeyCode::Char('f') => self.browser = Some(Browser::open(self.browse_dir.clone())),
            KeyCode::Char('x') => {
                self.items.pop();
            }
            KeyCode::Char('z') if self.zip_name.is_some() => {
                self.zip_name = None;
                self.note("items are sent as they are");
            }
            KeyCode::Char('z') => {
                self.zip_buf = archive::default_name(&self.paths());
                self.prompt = Some(Prompt::Zip);
            }
            KeyCode::Enter => self.start_send(),
            KeyCode::Char('c') => self.cancel(),
            KeyCode::Esc => {
                let (keep, keep_device) = (self.selected_id(), self.selected_device_id());
                self.filter.clear();
                self.reselect(keep);
                self.reselect_nearby(keep_device);
            }
            _ => {}
        }
    }

    fn prompt_key(&mut self, p: Prompt, k: KeyEvent) {
        let (keep, keep_device) = (self.selected_id(), self.selected_device_id());
        match k.code {
            KeyCode::Char(c) => self.buf(p).push(c),
            KeyCode::Backspace => {
                self.buf(p).pop();
            }
            KeyCode::Enter => match p {
                Prompt::Add => {
                    self.prompt = None;
                    let text = std::mem::take(&mut self.add_buf);
                    self.add_items(split_words(&text));
                }
                Prompt::Filter => self.prompt = None,
                // A bad name keeps the prompt open, with the reason in the status line.
                Prompt::Zip => match archive::check_name(&self.zip_buf) {
                    Ok(name) => {
                        self.prompt = None;
                        self.zip_buf.clear();
                        self.note(format!("the payload will be zipped as {name}.zip"));
                        self.zip_name = Some(name);
                    }
                    Err(e) => self.warn(e),
                },
                Prompt::Label => self.finish_label(),
            },
            KeyCode::Esc => {
                self.prompt = None;
                self.label_for = None;
                self.buf(p).clear();
            }
            _ => {}
        }
        if p == Prompt::Filter {
            self.reselect(keep);
            self.reselect_nearby(keep_device);
        }
    }

    fn browser_key(&mut self, k: KeyEvent) {
        let Some(b) = self.browser.as_mut() else {
            return;
        };
        let (path, canon, is_dir) = b
            .selected()
            .map_or((PathBuf::new(), String::new(), false), |e| {
                (e.path.clone(), e.canon.clone(), e.is_dir)
            });
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => b.state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => b.state.select_previous(),
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => b.up(),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') if is_dir => b.cd(path),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(' ') => {
                if !canon.is_empty() {
                    self.toggle(canon);
                }
            }
            KeyCode::Char('.') => b.toggle_hidden(),
            KeyCode::Char('~') => {
                b.cd(env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from))
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('f') => {
                self.browse_dir = b.dir.clone();
                self.browser = None;
            }
            _ => {}
        }
    }

    fn toggle(&mut self, item: String) {
        match self.items.iter().position(|i| *i == item) {
            Some(i) => {
                self.items.remove(i);
            }
            None => self.items.push(item),
        }
    }

    pub fn paste(&mut self, text: &str) {
        match self.prompt {
            Some(p) => self.buf(p).push_str(text),
            None => self.add_items(split_words(text)),
        }
    }
}

/// Quitting, a panic unwinding through `main`, or a test ending mid-batch: stop the child
/// processes and delete the zip either way.
impl Drop for App {
    fn drop(&mut self) {
        self.cancel();
        if let Some(pack) = self.pack.as_mut() {
            pack.job.wait();
        }
        self.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::mpsc::{self, Receiver};

    use serde_json::json;

    use super::*;
    use crate::testutil::{fake_backend, recv, written};

    /// Records each send's arguments to `args` and reports success.
    const SEND_OK: &str = r#"echo "$@" >> "$(dirname "$0")/args"
echo '{"event":"connecting"}' >&2
echo '{"outcome":"finished","items":["a"]}'"#;

    fn app(dir: &Path, script: &str) -> (App, Receiver<Msg>) {
        let (tx, rx) = mpsc::channel();
        let bin = fake_backend(dir, script);
        (
            App::new(Backend::new(bin), tx, fs::canonicalize(dir).unwrap()),
            rx,
        )
    }

    fn scan(peers: &[(&str, &str)]) -> Msg {
        let peers: Vec<_> = peers
            .iter()
            .map(|(id, name)| json!({"id": id, "name": name, "mode": "everyone", "raw": {"discover": {}}}))
            .collect();
        Msg::Scan(Ok(json!({"peers": peers})))
    }

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn type_str(app: &mut App, s: &str) {
        s.chars().for_each(|c| press(app, KeyCode::Char(c)));
    }

    fn selected_name(app: &App) -> Option<&str> {
        app.selected().map(|p| p.label.as_str())
    }

    /// Feeds worker messages to the app until `n` transfers have ended.
    fn finish(app: &mut App, rx: &Receiver<Msg>, n: usize) {
        let mut done = 0;
        while done < n {
            let m = recv(rx);
            done += matches!(m, Msg::Done { .. }) as usize;
            app.on_msg(m);
        }
    }

    #[test]
    fn selection_follows_the_receiver_across_rescans() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        app.on_msg(scan(&[("a", "Alice"), ("b", "Bob")]));
        assert_eq!(selected_name(&app), Some("Alice"));
        press(&mut app, KeyCode::Char('j'));
        app.on_msg(scan(&[("c", "Carol"), ("b", "Bob"), ("a", "Alice")]));
        assert_eq!(selected_name(&app), Some("Bob"));
        app.on_msg(scan(&[("c", "Carol")]));
        assert_eq!(selected_name(&app), Some("Carol"));
        app.on_msg(scan(&[]));
        assert_eq!(selected_name(&app), None);
    }

    #[test]
    fn scan_error_is_shown_and_keeps_the_list() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        app.on_msg(scan(&[("a", "Alice")]));
        app.on_msg(Msg::Scan(Err("no Bluetooth".into())));
        assert_eq!(app.peers.len(), 1);
        assert_eq!(app.scan_error.as_deref(), Some("no Bluetooth"));
        app.on_msg(scan(&[("a", "Alice")]));
        assert_eq!(app.scan_error, None);
    }

    #[test]
    fn filter_narrows_live_and_escape_clears_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        app.on_msg(scan(&[("a", "Alice's iPhone"), ("b", "Bob's MacBook")]));
        press(&mut app, KeyCode::Char('/'));
        type_str(&mut app, "MAC");
        assert_eq!(app.visible().len(), 1);
        assert_eq!(selected_name(&app), Some("Bob's MacBook"));
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.prompt, app.filter.as_str()), (None, "MAC"));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.visible().len(), 2);
        assert_eq!(selected_name(&app), Some("Bob's MacBook"));
    }

    #[test]
    fn escape_in_the_filter_prompt_discards_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        app.on_msg(scan(&[("a", "Alice"), ("b", "Bob")]));
        press(&mut app, KeyCode::Char('/'));
        type_str(&mut app, "bob");
        press(&mut app, KeyCode::Esc);
        assert_eq!((app.prompt, app.visible().len()), (None, 2));
    }

    #[test]
    fn space_toggles_marks() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        app.on_msg(scan(&[("a", "Alice"), ("b", "Bob")]));
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.marked, HashSet::from(["a".to_owned(), "b".to_owned()]));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.marked, HashSet::from(["a".to_owned()]));
    }

    #[test]
    fn add_prompt_resolves_and_reports() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        let file = tmp.path().join("a b.txt");
        fs::write(&file, "x").unwrap();
        press(&mut app, KeyCode::Char('a'));
        type_str(
            &mut app,
            &format!("'{}' https://example.com nope", file.display()),
        );
        press(&mut app, KeyCode::Enter);
        let canon = fs::canonicalize(&file).unwrap().display().to_string();
        assert_eq!(app.items, [canon, "https://example.com".into()]);
        assert_eq!(
            (app.status.as_str(), app.status_warn),
            ("nope: no such file", true)
        );
        assert!(app.prompt.is_none() && app.add_buf.is_empty());
    }

    #[test]
    fn paste_adds_dropped_files_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        let file = tmp.path().join("My File.pdf");
        fs::write(&file, "x").unwrap();
        let dropped = file.display().to_string().replace(' ', "\\ ");
        app.paste(&dropped);
        app.paste(&dropped);
        assert_eq!(app.items.len(), 1);
        press(&mut app, KeyCode::Char('x'));
        assert!(app.items.is_empty());
    }

    #[test]
    fn paste_into_a_prompt_goes_to_the_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        press(&mut app, KeyCode::Char('/'));
        app.paste("iphone");
        assert_eq!(app.filter, "iphone");
        assert!(app.items.is_empty());
    }

    #[test]
    fn browser_picks_files_and_remembers_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir(root.join("docs")).unwrap();
        fs::write(root.join("docs/report.pdf"), "x").unwrap();
        let (mut app, _rx) = app(tmp.path(), "");

        press(&mut app, KeyCode::Char('f'));
        // .., docs/, fake-airdrop
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char(' '));
        let report = root.join("docs/report.pdf").display().to_string();
        assert_eq!(app.items, std::slice::from_ref(&report));
        press(&mut app, KeyCode::Enter);
        assert!(app.items.is_empty(), "picking again unpicks");
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.items, [report], "the .. entry cannot be picked");

        press(&mut app, KeyCode::Esc);
        assert!(app.browser.is_none());
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.browser.as_ref().unwrap().dir, root.join("docs"));
    }

    #[test]
    fn ctrl_c_quits_from_anywhere() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        press(&mut app, KeyCode::Char('/'));
        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);
    }

    #[test]
    fn send_refuses_without_items_or_receiver() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Enter);
        assert!(app.status.starts_with("nothing to send"));
        app.add_items(["https://example.com".to_owned()]);
        app.on_msg(scan(&[]));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.status, "no receiver selected");
        assert!(app.transfers.is_empty());
        assert!(!tmp.path().join("args").exists());
    }

    #[test]
    fn send_goes_to_the_highlighted_receiver_when_none_is_marked() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice"), ("b", "Bob")]));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.status.as_str(), app.status_warn), (CODE_HINT, false));
        finish(&mut app, &rx, 1);
        assert_eq!(app.transfers[0].name, "Bob");
        assert_eq!(app.transfers[0].state, "sent 1 item(s)");
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert_eq!(
            args,
            "send --json --verbose --timeout 300 -- b https://example.com\n"
        );
    }

    #[test]
    fn send_goes_to_every_marked_receiver_in_parallel() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice"), ("b", "Bob"), ("c", "Carol")]));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Enter);
        let names: Vec<_> = app.transfers.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Alice", "Carol"]);
        finish(&mut app, &rx, 2);
        assert!(
            app.transfers
                .iter()
                .all(|t| t.outcome == Some(Outcome::Sent))
        );
        let mut ids: Vec<String> = fs::read_to_string(tmp.path().join("args"))
            .unwrap()
            .lines()
            .map(|l| l.split(' ').nth(6).unwrap().to_owned())
            .collect();
        ids.sort();
        assert_eq!(ids, ["a", "c"]);
    }

    #[test]
    fn second_send_waits_and_cancel_ends_the_first() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(
            tmp.path(),
            r#"echo '{"event":"connecting"}' >&2; exec sleep 30"#,
        );
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Enter);
        app.on_msg(recv(&rx));
        assert_eq!(app.transfers[0].state, "connecting...");
        press(&mut app, KeyCode::Enter);
        assert!(app.status.starts_with("transfers still running"));
        assert_eq!(app.transfers.len(), 1);
        press(&mut app, KeyCode::Char('c'));
        finish(&mut app, &rx, 1);
        assert_eq!(app.transfers[0].state, "canceled");
        assert_eq!(app.transfers[0].outcome, Some(Outcome::Canceled));
    }

    #[test]
    fn missing_backend_is_reported_not_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(Backend::new("/nonexistent/airdrop"), tx, tmp.path().into());
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Enter);
        assert!(app.transfers.is_empty());
        assert!(app.status.contains("cannot run /nonexistent/airdrop"));
    }

    #[test]
    fn stale_messages_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        app.on_msg(Msg::Stage {
            index: 7,
            stage: "progress".into(),
            progress: Some((1, 2)),
        });
        app.on_msg(Msg::Done {
            index: 7,
            outcome: Outcome::Failed,
            summary: "x".into(),
        });
        assert!(app.transfers.is_empty());
    }

    /// `Docs/` with one file; returns its canonical path.
    fn docs(dir: &Path) -> String {
        let docs = dir.join("Docs");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("a.txt"), "x").unwrap();
        fs::canonicalize(docs).unwrap().display().to_string()
    }

    /// A file `name` in `dir` holding `text`; returns its canonical path.
    fn file(dir: &Path, name: &str, text: &str) -> String {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        fs::canonicalize(path).unwrap().display().to_string()
    }

    /// Zip tools where `cp` runs `body`, in their own folder (the backend fake uses the name).
    fn slow_tools(dir: &Path, body: &str) -> archive::Tools {
        let bin = dir.join("tools");
        fs::create_dir_all(&bin).unwrap();
        archive::Tools {
            cp: fake_backend(&bin, body),
            ..archive::Tools::default()
        }
    }

    /// Turns zipping on under `name`, through the prompt.
    fn zip_as(app: &mut App, name: &str) {
        press(app, KeyCode::Char('z'));
        app.zip_buf = name.into();
        press(app, KeyCode::Enter);
        assert_eq!(app.prompt, None, "{}", app.status);
    }

    /// Like SEND_OK, and keeps a copy of the first item (the zip) as `got.zip`.
    const SEND_KEEP: &str = r#"echo "$@" >> "$(dirname "$0")/args"
cp "$8" "$(dirname "$0")/got.zip"
echo '{"outcome":"finished","items":["a"]}'"#;

    #[test]
    fn arrows_walk_the_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        docs(&root);
        let (mut app, _rx) = app(tmp.path(), "");
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.browser.as_ref().unwrap().dir, root.join("Docs"));
        press(&mut app, KeyCode::Left);
        let b = app.browser.as_ref().unwrap();
        assert_eq!(
            (b.dir.clone(), b.selected().unwrap().name.as_str()),
            (root, "Docs")
        );
    }

    #[test]
    fn z_asks_for_a_name_with_a_sensible_default() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        app.add_items([docs(tmp.path())]);
        press(&mut app, KeyCode::Char('z'));
        assert_eq!(
            (app.prompt, app.zip_buf.as_str()),
            (Some(Prompt::Zip), "Docs")
        );
        press(&mut app, KeyCode::Esc);
        assert_eq!((app.prompt, app.zip_name.as_deref()), (None, None));

        app.add_items([file(tmp.path(), "note.txt", "hi")]);
        press(&mut app, KeyCode::Char('z'));
        assert_eq!(app.zip_buf, "Archive");
        type_str(&mut app, " 2");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.zip_name.as_deref(), Some("Archive 2"));
        assert_eq!(app.status, "the payload will be zipped as Archive 2.zip");
        press(&mut app, KeyCode::Char('z'));
        assert_eq!(app.zip_name, None, "z again turns zipping off");
    }

    #[test]
    fn a_bad_zip_name_keeps_the_prompt_open() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        press(&mut app, KeyCode::Char('z'));
        app.zip_buf = "a/b".into();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.prompt, Some(Prompt::Zip));
        assert!(app.status_warn && app.status.contains("cannot contain /"));
        assert_eq!(app.zip_name, None);
    }

    #[test]
    fn items_go_as_they_are_when_zipping_is_off() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        let docs = docs(tmp.path());
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items([docs.clone()]);
        press(&mut app, KeyCode::Enter);
        assert!(app.pack.is_none());
        finish(&mut app, &rx, 1);
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert!(args.trim_end().ends_with(&format!("-- a {docs}")), "{args}");
    }

    #[test]
    fn the_payload_goes_as_one_zip_then_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_KEEP);
        let docs = docs(tmp.path());
        let note = file(&tmp.path().join("elsewhere"), "note.txt", "hi");
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items([docs.clone(), "https://example.com".into(), note]);
        zip_as(&mut app, "Trip.zip");
        press(&mut app, KeyCode::Enter);
        assert!(app.transfers.is_empty() && app.busy());

        finish(&mut app, &rx, 1);
        let pack = app.pack.as_ref().unwrap();
        assert_eq!(pack.name, "Trip.zip");
        assert!(matches!(pack.result, Some(Ok(size)) if size > 0));
        assert_eq!(app.transfers[0].outcome, Some(Outcome::Sent));

        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        let sent: Vec<&str> = args.split_whitespace().skip(6).collect();
        assert_eq!(sent.len(), 3, "the zip and the URL: {args}");
        assert!(sent[1].ends_with("/Trip.zip"), "{args}");
        assert_eq!(sent[2], "https://example.com");
        assert!(!Path::new(sent[1]).exists(), "zip left behind");
        assert!(app.scratch.is_none());
        assert_eq!(app.items[0], docs, "the queue keeps the original items");

        let back = tmp.path().join("back");
        let unzip = std::process::Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(tmp.path().join("got.zip"))
            .arg(&back)
            .status();
        assert!(unzip.unwrap().success());
        assert_eq!(
            fs::read_to_string(back.join("Trip/Docs/a.txt")).unwrap(),
            "x"
        );
        assert_eq!(
            fs::read_to_string(back.join("Trip/note.txt")).unwrap(),
            "hi"
        );
    }

    #[test]
    fn only_urls_need_no_zip() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items(["https://example.com".to_owned()]);
        zip_as(&mut app, "Trip");
        press(&mut app, KeyCode::Enter);
        assert!(app.pack.is_none());
        finish(&mut app, &rx, 1);
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert!(
            args.trim_end().ends_with("-- a https://example.com"),
            "{args}"
        );
    }

    #[test]
    fn same_named_items_are_refused_before_anything_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items([
            file(&tmp.path().join("x"), "notes.txt", "1"),
            file(&tmp.path().join("y"), "notes.txt", "2"),
        ]);
        zip_as(&mut app, "Trip");
        press(&mut app, KeyCode::Enter);
        assert!(app.status_warn && app.status.starts_with("two items are named notes.txt"));
        assert!(app.pack.is_none() && app.transfers.is_empty() && !app.busy());
        assert!(!tmp.path().join("args").exists());
    }

    #[test]
    fn failed_zip_sends_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.set_tools(slow_tools(
            tmp.path(),
            "echo 'No space left on device' >&2; exit 1",
        ));
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items([docs(tmp.path())]);
        zip_as(&mut app, "Trip");
        press(&mut app, KeyCode::Enter);
        app.on_msg(recv(&rx));
        assert_eq!(
            (app.status.as_str(), app.status_warn),
            (
                "could not zip Trip.zip (No space left on device); nothing was sent",
                true
            )
        );
        assert!(app.transfers.is_empty() && !app.busy() && app.scratch.is_none());
        assert!(!tmp.path().join("args").exists());
    }

    #[test]
    fn cancel_while_zipping_sends_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.set_tools(slow_tools(tmp.path(), "exec sleep 30"));
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items([docs(tmp.path())]);
        zip_as(&mut app, "Trip");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert!(app.status.starts_with("transfers still running"));
        press(&mut app, KeyCode::Char('c'));
        app.on_msg(recv(&rx));
        assert_eq!(app.status, "canceled while zipping; nothing was sent");
        assert!(app.transfers.is_empty() && !app.busy() && app.scratch.is_none());
        assert!(!tmp.path().join("args").exists());
    }

    #[test]
    fn dropping_the_app_deletes_the_zip() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), SEND_OK);
        app.set_tools(slow_tools(tmp.path(), "exec sleep 30"));
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items([docs(tmp.path())]);
        zip_as(&mut app, "Trip");
        press(&mut app, KeyCode::Enter);
        let scratch = app.scratch.clone().unwrap();
        assert!(scratch.is_dir());
        drop(app);
        assert!(!scratch.exists());
    }

    #[test]
    fn x_twice_clears_the_payload_and_zipping() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Enter);
        finish(&mut app, &rx, 1);
        app.add_items([docs(tmp.path())]);
        zip_as(&mut app, "Trip");

        press(&mut app, KeyCode::Char('X'));
        assert_eq!(app.items.len(), 2, "one X only asks");
        assert!(app.status_warn && app.status.starts_with("press X again"));
        press(&mut app, KeyCode::Char('X'));
        assert!(app.items.is_empty() && app.zip_name.is_none() && app.transfers.is_empty());
        assert!(app.status.starts_with("payload cleared"));
        press(&mut app, KeyCode::Char('X'));
        assert_eq!(app.status, "nothing to clear");
    }

    #[test]
    fn another_key_between_the_two_x_disarms_the_clear() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Char('X'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('X'));
        assert_eq!(app.items.len(), 1);
        assert!(app.status.starts_with("press X again"));
    }

    #[test]
    fn clearing_mid_send_keeps_the_running_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), "exec sleep 30");
        app.on_msg(scan(&[("a", "Alice")]));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('X'));
        press(&mut app, KeyCode::Char('X'));
        assert!(app.items.is_empty());
        assert_eq!(
            app.transfers.len(),
            1,
            "c must still reach the running send"
        );
        assert!(app.busy());
        press(&mut app, KeyCode::Char('c'));
        finish(&mut app, &rx, 1);
        assert!(!app.busy());
    }

    #[test]
    fn x_inside_a_prompt_is_text() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Char('/'));
        type_str(&mut app, "XX");
        assert_eq!((app.filter.as_str(), app.items.len()), ("XX", 1));
    }

    /// Like `scan`, with one Contacts Only receiver `h` that keeps its name to itself.
    fn scan_hidden() -> Msg {
        Msg::Scan(Ok(json!({"peers": [
            {"id": "a", "name": "Alice", "mode": "everyone", "raw": {"discover": {}}},
            {"id": "h", "mode": "contacts_only", "raw": {"discover": {}}}
        ]})))
    }

    #[test]
    fn n_remembers_a_name_for_a_hidden_receiver() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let bin = fake_backend(
            tmp.path(),
            // No `exec`: the shell keeps stdout open, as a live agent does.
            r#"echo '{"peers":[]}'; cat > "$(dirname "$0")/commands""#,
        );
        let backend = Backend::new(bin);
        backend.clone().spawn_agent(tx.clone());
        assert!(matches!(recv(&rx), Msg::Scan(Ok(_))), "the agent runs");
        let mut app = App::new(backend, tx, fs::canonicalize(tmp.path()).unwrap());
        app.on_msg(scan_hidden());
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            (app.prompt, app.label_buf.as_str()),
            (Some(Prompt::Label), "")
        );
        type_str(&mut app, "Mum's iPhone");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.prompt, None);
        assert_eq!(selected_name(&app), Some("Mum's iPhone (remembered)"));
        let cmd = written(&tmp.path().join("commands"));
        assert_eq!(cmd.trim(), r#"{"label":{"id":"h","name":"Mum's iPhone"}}"#);

        press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            app.label_buf, "Mum's iPhone",
            "renaming starts from the current label"
        );
    }

    #[test]
    fn n_refuses_receivers_that_name_themselves_and_empty_labels() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), r#"echo "$@" > "$(dirname "$0")/args""#);
        app.on_msg(scan_hidden());
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.prompt, None);
        assert_eq!(app.status, "Alice reports its own name");
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('n'));
        type_str(&mut app, "  ");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.prompt, Some(Prompt::Label));
        assert_eq!(app.status, "a label needs some text");
        press(&mut app, KeyCode::Esc);
        assert!(!tmp.path().join("args").exists());
    }

    #[test]
    fn a_failed_label_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        // Discovery is not running, so nobody can take the name.
        let (mut app, _rx) = app(tmp.path(), "exit 1");
        app.on_msg(scan_hidden());
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('n'));
        type_str(&mut app, "Bob");
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.status,
            "could not remember the name: discovery is not running"
        );
        assert_eq!(selected_name(&app), Some("(name hidden: Contacts Only)"));
    }

    #[test]
    fn a_store_that_cannot_be_saved_is_reported_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "exit 1");
        let snapshot = || {
            Msg::Scan(Ok(
                json!({"peers": [], "store_error": "cannot write known.json: read-only"}),
            ))
        };
        app.on_msg(snapshot());
        assert_eq!(
            (app.status.as_str(), app.status_warn),
            (
                "names cannot be saved: cannot write known.json: read-only",
                true
            )
        );
        app.note("later news");
        app.on_msg(snapshot());
        assert_eq!(app.status, "later news", "not repeated every second");
    }

    #[test]
    fn tab_shows_the_bluetooth_devices_which_cannot_be_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), SEND_OK);
        app.on_msg(Msg::Scan(Ok(json!({
            "peers": [{"id": "a", "name": "Alice", "raw": {"discover": {}}}],
            "ble": [
                {"id": "far", "kind": "AirPods", "rssi": -80},
                {"id": "near", "kind": "iPhone", "rssi": -45, "airdrop": true}
            ]
        }))));
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.view, View::Nearby);
        assert_eq!(app.selected_device().unwrap().id, "near");
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.selected_device().unwrap().id, "far");
        press(&mut app, KeyCode::Char('/'));
        type_str(&mut app, "iphone");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.selected_device().unwrap().id, "near");

        press(&mut app, KeyCode::Char(' '));
        assert!(app.marked.is_empty() && app.status.starts_with("Bluetooth sightings"));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Enter);
        assert!(app.transfers.is_empty(), "Enter sends nothing from Nearby");

        press(&mut app, KeyCode::Tab);
        assert_eq!(app.view, View::Receivers);
        press(&mut app, KeyCode::Esc);
        assert_eq!(selected_name(&app), Some("Alice"));
    }
}
