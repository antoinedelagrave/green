//! Application state and key handling. Owned by the main thread; worker threads only send
//! `Msg`s, so nothing here needs a lock except the child process handles.

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;

use crate::archive;
use crate::backend::{Backend, Msg, Outcome, Progress};
use crate::browser::Browser;
use crate::input::{is_url, resolve, split_words};
use crate::nearby::{self, Device};
use crate::peer::{self, Peer};

/// Said in the middle of the receivers box, until the list reaches it.
pub const START_HINT: &str =
    "receivers must be awake, nearby, and set to Everyone (or have you as a contact)";
/// How long the transfer window stays up once the batch is over, to show how it ended.
pub const HOLD: Duration = Duration::from_secs(2);
/// How long a status message stays at least; a long one stays its reading time.
const BRIEF: Duration = Duration::from_secs(2);
const READ_CHARS_PER_SEC: u64 = 15;
pub const CODE_HINT: &str =
    "macOS may ask for an AirDrop code: type the one shown on their device (3 wrong codes fail it)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    Filter,
    /// The zip's name, asked when zipping is turned on.
    Zip,
    /// A name to remember for the highlighted receiver.
    Label,
    /// A URL to queue, typed or pasted.
    Url,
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

/// A receiver chosen with space, as it was then.
pub struct Mark {
    pub label: String,
    /// Marked under its own or a remembered name, not a placeholder such as "(asking...)":
    /// the mark holds only while its ID shows that name. IDs are broadcast, so another
    /// device can come back under the ID of one that left.
    named: bool,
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
    /// Why the Bluetooth scan sees nothing, as the last snapshot said.
    pub ble_error: Option<String>,
    /// By receiver ID; see `is_marked`.
    pub marked: HashMap<String, Mark>,
    pub view: View,
    /// Lines the details pane is scrolled down by (`J`/`K`).
    pub details_scroll: u16,
    /// Strongest signal first.
    pub nearby: Vec<Device>,
    /// Index into `visible_nearby()`.
    pub nearby_state: ListState,
    pub label_buf: String,
    pub url_buf: String,
    /// The receiver a label is being typed for.
    label_for: Option<String>,
    /// `X` was pressed once; the next `X` clears the payload.
    clear_armed: bool,
    /// enter was pressed with these marked receivers out of reach (their IDs, sorted); the
    /// next enter sends to the others.
    skip_armed: Option<Vec<String>>,
    pub filter: String,
    pub prompt: Option<Prompt>,
    pub browser: Option<Browser>,
    browse_dir: PathBuf,
    /// The browser lists newest first, else by name (`t`); kept until green quits like its
    /// folder.
    browse_newest: bool,
    /// Absolute paths or URLs, in the order added.
    pub items: Vec<String>,
    pub status: String,
    /// The status line reports a problem rather than a hint.
    pub status_warn: bool,
    /// When a brief message leaves the status line.
    status_until: Option<Instant>,
    pub transfers: Vec<Transfer>,
    /// Zip the payload's files and folders into `<name>.zip` before sending (`z`).
    pub zip_name: Option<String>,
    pub zip_buf: String,
    /// The current batch's zip job.
    pub pack: Option<Pack>,
    /// The transfer window's title, set when a batch starts.
    pub batch: String,
    /// The batch's receivers, known before its zip is done: the window is sized for them once.
    pub receivers: Vec<String>,
    /// When the last batch ended: its window stays up for `HOLD` after.
    pub ended: Option<Instant>,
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
            ble_error: None,
            marked: HashMap::new(),
            view: View::Receivers,
            details_scroll: 0,
            nearby: Vec::new(),
            nearby_state: ListState::default(),
            label_buf: String::new(),
            url_buf: String::new(),
            label_for: None,
            clear_armed: false,
            skip_armed: None,
            filter: String::new(),
            prompt: None,
            browser: None,
            browse_dir,
            browse_newest: true,
            items: Vec::new(),
            status: String::new(),
            status_warn: false,
            status_until: None,
            transfers: Vec::new(),
            zip_name: None,
            zip_buf: String::new(),
            pack: None,
            batch: String::new(),
            receivers: Vec::new(),
            ended: None,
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

    /// Status messages answer a key or an event, and leave once read.
    fn note(&mut self, text: impl Into<String>) {
        self.say(text.into(), false);
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.say(text.into(), true);
    }

    fn say(&mut self, text: String, warn: bool) {
        // Whatever replaces "press X again" takes the question off the screen.
        self.clear_armed = false;
        self.skip_armed = None;
        let read = Duration::from_secs(text.chars().count() as u64) / READ_CHARS_PER_SEC as u32;
        self.status_until = Some(Instant::now() + read.max(BRIEF));
        (self.status, self.status_warn) = (text, warn);
    }

    /// A note that stays until the next message: for the whole time it applies.
    fn pin(&mut self, text: impl Into<String>) {
        self.note(text);
        self.status_until = None;
    }

    /// What the status line shows now: empty once a brief message has had its time.
    pub fn shown_status(&self) -> &str {
        match self.status_until {
            Some(t) if Instant::now() >= t => "",
            _ => &self.status,
        }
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

    /// The transfer window is up: the batch runs, or ended less than `HOLD` ago.
    pub fn sending(&self) -> bool {
        self.busy() || self.ended.is_some_and(|t| t.elapsed() < HOLD)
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
            archive::discard(&dir);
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

    /// Marked, and still showing the name it was marked under (a placeholder follows its ID).
    pub fn is_marked(&self, p: &Peer) -> bool {
        self.marked
            .get(&p.id)
            .is_some_and(|m| !m.named || m.label == p.label)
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
        // The loop reads a key, then the news: after a quit, a zip's arrival must not start the
        // sends. Drop stops what runs.
        if self.quit {
            return;
        }
        let was_busy = self.busy();
        self.handle(m);
        if was_busy && !self.busy() {
            self.batch_over();
        }
    }

    /// Starts the window's hold and leaves each receiver's outcome in the status line, which
    /// outlives the window. A batch without sends (the zip failed) already said why.
    fn batch_over(&mut self) {
        self.ended = Some(Instant::now());
        if self.transfers.is_empty() {
            return;
        }
        // What went wrong first: a long verdict loses its end.
        let (sent, other): (Vec<&Transfer>, Vec<&Transfer>) = self
            .transfers
            .iter()
            .partition(|t| t.outcome == Some(Outcome::Sent));
        let verdict = other
            .iter()
            .chain(&sent)
            .map(|t| format!("{}: {}", t.name, t.state))
            .collect::<Vec<_>>()
            .join("; ");
        match other.is_empty() {
            true => self.note(verdict),
            false => {
                let total = self.transfers.len();
                self.warn(format!("{} of {total} sent: {verdict}", sent.len()))
            }
        }
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::Scan(Ok(scan)) => {
                let keep = self.selected_id();
                self.peers = peer::peers(&scan);
                self.reselect(keep);
                let keep = self.selected_device_id();
                self.nearby = nearby::devices(&scan);
                self.reselect_nearby(keep);
                self.ble_error = scan["ble_error"].as_str().map(str::to_owned);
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
                // Taken by a cancel: nothing goes out, even if the zip was complete.
                let Some(pending) = self.pending.take() else {
                    self.warn("canceled while zipping; nothing was sent");
                    return self.cleanup();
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

    /// Sends the items to every marked receiver in parallel. Each receiver answers its own
    /// prompt, so one slow person blocks no one else.
    /// With zipping on, the files and folders are zipped first and the sends start once the
    /// zip is complete.
    fn start_send(&mut self, skip_armed: Option<Vec<String>>) {
        // Transfer indices stay valid because the list is only replaced once the whole batch
        // is over.
        if self.busy() {
            self.warn("transfers still running (c cancels them)");
            return;
        }
        if self.items.is_empty() {
            self.warn("nothing to send: press f, or drop files on the window");
            return;
        }
        let targets: Vec<(String, String)> = self
            .peers
            .iter()
            .filter(|p| self.is_marked(p))
            .map(|p| (p.id.clone(), p.label.clone()))
            .collect();
        // Only marked receivers: the highlight moves under you when the list changes.
        if self.marked.is_empty() {
            return self.warn("no receiver marked (space marks one)");
        }
        let mut gone: Vec<(&String, &String)> = self
            .marked
            .iter()
            .filter(|(id, _)| !targets.iter().any(|(t, _)| t == *id))
            .map(|(id, m)| (id, &m.label))
            .collect();
        gone.sort_by(|a, b| a.1.cmp(b.1).then(a.0.cmp(b.0)));
        let names = gone
            .iter()
            .map(|(_, l)| l.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if targets.is_empty() {
            return self.warn(format!("the marked receivers are gone: {names}"));
        }
        // Someone chosen is not here (left, or now under another name): ask before sending
        // to the others alone, and ask again if who is missing changed meanwhile.
        let mut gone_ids: Vec<String> = gone.iter().map(|(id, _)| (*id).clone()).collect();
        gone_ids.sort();
        if !gone_ids.is_empty()
            && (skip_armed.as_ref() != Some(&gone_ids) || self.shown_status().is_empty())
        {
            let others = match targets.as_slice() {
                [(_, name)] => name.clone(),
                all => format!("the {} others", all.len()),
            };
            self.warn(format!(
                "not in reach (gone, or renamed): {names}; press enter again to send to \
                 {others} only"
            ));
            self.skip_armed = Some(gone_ids);
            return;
        }
        let what = match (
            &self.zip_name,
            self.paths().is_empty(),
            self.items.as_slice(),
        ) {
            (Some(name), false, all) if all.len() > self.paths().len() => {
                format!("{name}.zip and {} URL(s)", all.len() - self.paths().len())
            }
            (Some(name), false, _) => format!("{name}.zip"),
            (_, _, [one]) if one.starts_with('/') => {
                one.rsplit('/').next().unwrap_or(one).to_owned()
            }
            (_, _, [url]) => url.clone(),
            (_, _, all) => format!("{} items", all.len()),
        };
        let who = match targets.as_slice() {
            [(_, name)] => name.clone(),
            all => format!("{} receivers", all.len()),
        };
        self.batch = format!(" Sending {what} to {who} ");
        self.receivers = targets.iter().map(|(_, name)| name.clone()).collect();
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
        // macOS may ask for the code at any time while the sends run.
        self.pin(CODE_HINT);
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
        for t in self.transfers.iter().filter(|t| t.running()) {
            self.backend.stop(&t.child);
        }
        if let Some(p) = self.pack.as_ref().filter(|p| p.running()) {
            p.job.cancel();
            // The zip may already be done, its news on the way: it must not start the sends.
            self.pending = None;
        }
    }

    fn buf(&mut self, p: Prompt) -> &mut String {
        match p {
            Prompt::Filter => &mut self.filter,
            Prompt::Zip => &mut self.zip_buf,
            Prompt::Label => &mut self.label_buf,
            Prompt::Url => &mut self.url_buf,
        }
    }

    /// `X` twice: empties the queue and turns zipping off.
    fn clear_payload(&mut self, armed: bool) {
        if self.items.is_empty() && self.zip_name.is_none() {
            return self.note("nothing to clear");
        }
        // Armed only while its question is on screen: replaced or faded, X asks again.
        if !armed || self.shown_status().is_empty() {
            self.warn(format!(
                "press X again to clear the {} queued item(s) and start over",
                self.items.len()
            ));
            self.clear_armed = true;
            return;
        }
        self.items.clear();
        self.zip_name = None;
        self.note("payload cleared: pick new files with f, or drop them here");
    }

    /// `n` on a receiver that withholds its name: ask for one to remember.
    fn start_label(&mut self) {
        let Some(p) = self.selected() else {
            return self.warn("no receiver selected");
        };
        if p.own_name {
            return self.warn(format!("{} reports its own name", p.label));
        }
        let current = if p.remembered {
            p.label.clone()
        } else {
            String::new()
        };
        self.label_for = Some(p.id.clone());
        self.label_buf = current;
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
                    (p.label, p.remembered) = (name.clone(), true);
                }
                // A mark follows the name given to its receiver.
                if let Some(m) = self.marked.get_mut(&id) {
                    (m.label, m.named) = (name.clone(), true);
                }
                self.note(format!("{name} is remembered for this receiver"));
            }
            Err(e) => self.warn(format!("could not remember the name: {e}")),
        }
    }

    /// A bad URL keeps the prompt open, with the reason in the status line.
    fn finish_url(&mut self) {
        let url = self.url_buf.trim().to_owned();
        if url.is_empty() {
            return self.warn("type a URL, like https://example.com");
        }
        if !is_url(&url) || url.contains(char::is_whitespace) {
            return self.warn(format!(
                "{url}: not a URL, it needs a scheme (https://...) and no spaces"
            ));
        }
        self.prompt = None;
        self.url_buf.clear();
        self.add_items([url]);
    }

    pub fn key(&mut self, k: KeyEvent) {
        let armed = std::mem::take(&mut self.clear_armed);
        let skip_armed = std::mem::take(&mut self.skip_armed);
        // Any key closes an ended batch's window early.
        let held = !self.busy() && self.ended.take().is_some_and(|t| t.elapsed() < HOLD);
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
        } else if self.busy() {
            // The transfer window is modal: the screen behind is dimmed, and a send in
            // flight must not see its queue change under it.
            match k.code {
                KeyCode::Char('c') => self.cancel(),
                KeyCode::Char('q') => self.quit = true,
                _ => {}
            }
        } else if held && k.code != KeyCode::Char('q') {
            // The window looks like a dialog: the key that closes it does nothing else, or an
            // enter meant as "ok" sends the whole batch again.
        } else if self.prompt.is_none() && k.code == KeyCode::Char('X') {
            self.clear_payload(armed);
        } else if self.browser.is_some() {
            self.browser_key(k);
        } else if let Some(p) = self.prompt {
            self.prompt_key(p, k);
        } else {
            self.main_key(k, skip_armed);
        }
    }

    fn main_key(&mut self, k: KeyEvent, skip_armed: Option<Vec<String>>) {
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
            KeyCode::Down | KeyCode::Char('j') => {
                self.peer_state.select_next();
                self.details_scroll = 0;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.peer_state.select_previous();
                self.details_scroll = 0;
            }
            // Bounded when drawn, where the wrapped rows are known.
            KeyCode::Char('J') => self.details_scroll = self.details_scroll.saturating_add(1),
            KeyCode::Char('K') => self.details_scroll = self.details_scroll.saturating_sub(1),
            KeyCode::Char(' ') => {
                if let Some(p) = self.selected() {
                    let (id, marked) = (p.id.clone(), self.is_marked(p));
                    let mark = Mark {
                        label: p.label.clone(),
                        named: p.own_name || p.remembered,
                    };
                    match marked {
                        true => self.marked.remove(&id),
                        false => self.marked.insert(id, mark),
                    };
                }
            }
            KeyCode::Char('/') => self.prompt = Some(Prompt::Filter),
            KeyCode::Char('f') => {
                self.browser = Some(Browser::open(self.browse_dir.clone(), self.browse_newest))
            }
            KeyCode::Char('u') => self.prompt = Some(Prompt::Url),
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
            KeyCode::Enter => self.start_send(skip_armed),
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
                Prompt::Filter => self.prompt = None,
                // A bad name keeps the prompt open, with the reason in the status line.
                Prompt::Zip => match archive::check_name(&self.zip_buf) {
                    Ok(name) => {
                        self.prompt = None;
                        self.zip_buf.clear();
                        // URLs never go in a zip: with only them, nothing is zipped yet.
                        self.note(match self.paths().is_empty() {
                            true => format!("files and folders you add will go as {name}.zip"),
                            false => format!("the payload will be zipped as {name}.zip"),
                        });
                        self.zip_name = Some(name);
                    }
                    Err(e) => self.warn(e),
                },
                Prompt::Label => self.finish_label(),
                Prompt::Url => self.finish_url(),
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
            KeyCode::Char('t') => b.toggle_newest(),
            KeyCode::Char('~') => {
                b.cd(env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from))
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('f') => {
                (self.browse_dir, self.browse_newest) = (b.dir.clone(), b.newest);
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
        // Like the keys, a drop waits for the transfer window: queued unseen behind it, and
        // its errors would replace the AirDrop code hint.
        if self.busy() {
            return;
        }
        match self.prompt {
            Some(p) => self.buf(p).push_str(text),
            None => self.add_items(split_words(text)),
        }
    }
}

/// Quitting, a panic unwinding through `main`, or a test ending mid-batch: stop the child
/// processes, wait out their grace (no thread outlives this to kill a stuck one), and delete
/// the zip either way.
impl Drop for App {
    fn drop(&mut self) {
        self.cancel();
        self.backend
            .wait_all(self.transfers.iter().map(|t| &t.child));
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
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::testutil::{fake_backend, recv, written};

    /// A send that waits until told to stop, as the real one does.
    const SEND_UNTIL_STOPPED: &str = r#"echo '{"event":"connecting"}' >&2
read _
echo '{"outcome":"stopped","stage":"connecting","items":[]}'"#;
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
            .map(|(id, name)| json!({"id": id, "name": name, "mode": "everyone", "replied": true}))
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
        let ids = |app: &App| {
            let mut ids: Vec<String> = app.marked.keys().cloned().collect();
            ids.sort();
            ids
        };
        assert_eq!(ids(&app), ["a", "b"]);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(ids(&app), ["a"]);
    }

    #[test]
    fn pasted_paths_and_urls_resolve_and_bad_words_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        let file = tmp.path().join("a b.txt");
        fs::write(&file, "x").unwrap();
        app.paste(&format!("'{}' https://example.com nope", file.display()));
        let canon = fs::canonicalize(&file).unwrap().display().to_string();
        assert_eq!(app.items, [canon, "https://example.com".into()]);
        assert_eq!(
            (app.status.as_str(), app.status_warn),
            ("nope: no such file", true)
        );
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
        // Newest first: .., fake-backend (written last), docs/.
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        // On report.pdf, the newest.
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
        assert_eq!(app.status, "no receiver marked (space marks one)");
        assert!(app.transfers.is_empty());
        assert!(!tmp.path().join("args").exists());
    }

    #[test]
    fn send_goes_only_to_marked_receivers() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice"), ("b", "Bob")]));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.status, "no receiver marked (space marks one)");
        press(&mut app, KeyCode::Char(' '));
        // Bob leaves and the cursor falls on Alice: she was never marked.
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.status, "the marked receivers are gone: Bob");
        assert!(app.transfers.is_empty());
        app.on_msg(scan(&[("a", "Alice"), ("b", "Bob")]));
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.status.as_str(), app.status_warn), (CODE_HINT, false));
        assert!(
            app.status_until.is_none(),
            "the code hint stays while the sends run"
        );
        finish(&mut app, &rx, 1);
        assert_eq!(app.transfers[0].name, "Bob");
        assert_eq!(app.transfers[0].state, "sent 1 item(s)");
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert_eq!(args, "--send b https://example.com\n");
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
            .map(|l| l.split(' ').nth(1).unwrap().to_owned())
            .collect();
        ids.sort();
        assert_eq!(ids, ["a", "c"]);
    }

    #[test]
    fn a_marked_receiver_out_of_reach_is_named_and_skipped_only_on_a_second_enter() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice"), ("b", "Bob")]));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char(' '));
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Enter);
        assert!(app.transfers.is_empty(), "sent without Bob, unasked");
        assert!(
            app.status.contains("Bob") && app.status_warn,
            "{}",
            app.status
        );
        // Any other key takes the question back.
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Enter);
        assert!(app.transfers.is_empty());
        press(&mut app, KeyCode::Enter);
        let names: Vec<_> = app.transfers.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Alice"]);
        finish(&mut app, &rx, 1);
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert_eq!(args, "--send a https://example.com\n");
    }

    #[test]
    fn a_second_enter_asks_again_when_someone_else_left_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice"), ("b", "Bob"), ("c", "Carol")]));
        app.add_items(["https://example.com".to_owned()]);
        for _ in 0..3 {
            press(&mut app, KeyCode::Char(' '));
            press(&mut app, KeyCode::Char('j'));
        }
        app.on_msg(scan(&[("a", "Alice"), ("c", "Carol")]));
        press(&mut app, KeyCode::Enter);
        // The question named Bob; Carol leaves before the answer.
        app.peers.retain(|p| p.id != "c");
        press(&mut app, KeyCode::Enter);
        assert!(app.transfers.is_empty(), "Carol skipped without a word");
        assert!(app.status.contains("Bob, Carol"), "{}", app.status);
    }

    #[test]
    fn a_mark_stays_with_the_name_it_was_made_on() {
        // IDs are broadcast: another device can come back under the ID of one that left.
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice"), ("b", "Mum's iPhone")]));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char(' '));
        app.on_msg(scan(&[("a", "Alice")]));
        app.on_msg(scan(&[("a", "Alice"), ("b", "Mallory")]));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert!(
            app.transfers.is_empty(),
            "the mark on Mum's iPhone went to Mallory"
        );
        assert!(app.status.contains("Mum's iPhone"), "{}", app.status);
        // Mum's iPhone back under its name: the mark holds again.
        app.on_msg(scan(&[("a", "Alice"), ("b", "Mum's iPhone")]));
        assert!(app.is_marked(&app.peers[1]));
    }

    #[test]
    fn quitting_as_the_zip_lands_sends_nothing() {
        // One turn of the loop reads a key, then the messages: q, then the zip's news.
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Char(' '));
        app.add_items([docs(tmp.path())]);
        zip_as(&mut app, "Docs");
        press(&mut app, KeyCode::Enter);
        let packed = recv(&rx);
        assert!(matches!(packed, Msg::Packed { result: Ok(_) }));
        press(&mut app, KeyCode::Char('q'));
        app.on_msg(packed);
        assert!(app.transfers.is_empty(), "a send started after the quit");
        assert!(!tmp.path().join("args").exists());
    }

    #[test]
    fn second_send_waits_and_cancel_ends_the_first() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_UNTIL_STOPPED);
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Char(' '));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Enter);
        app.on_msg(recv(&rx));
        assert_eq!(app.transfers[0].state, "connecting...");
        press(&mut app, KeyCode::Enter);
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
        let mut app = App::new(Backend::new("/nonexistent/green"), tx, tmp.path().into());
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Char(' '));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Enter);
        assert!(app.transfers.is_empty());
        assert!(app.status.contains("cannot run /nonexistent/green"));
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
cp "$3" "$(dirname "$0")/got.zip"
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
        press(&mut app, KeyCode::Char(' '));
        app.add_items([docs.clone()]);
        press(&mut app, KeyCode::Enter);
        assert!(app.pack.is_none());
        finish(&mut app, &rx, 1);
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert!(
            args.trim_end().ends_with(&format!("--send a {docs}")),
            "{args}"
        );
    }

    #[test]
    fn the_payload_goes_as_one_zip_then_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_KEEP);
        let docs = docs(tmp.path());
        let note = file(&tmp.path().join("elsewhere"), "note.txt", "hi");
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Char(' '));
        app.add_items([docs.clone(), "https://example.com".into(), note]);
        zip_as(&mut app, "Trip.zip");
        press(&mut app, KeyCode::Enter);
        assert!(app.transfers.is_empty() && app.busy());
        assert_eq!(app.batch, " Sending Trip.zip and 1 URL(s) to Alice ");

        finish(&mut app, &rx, 1);
        let pack = app.pack.as_ref().unwrap();
        assert_eq!(pack.name, "Trip.zip");
        assert!(matches!(pack.result, Some(Ok(size)) if size > 0));
        assert_eq!(app.transfers[0].outcome, Some(Outcome::Sent));

        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        let sent: Vec<&str> = args.split_whitespace().skip(1).collect();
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
        press(&mut app, KeyCode::Char(' '));
        app.add_items(["https://example.com".to_owned()]);
        zip_as(&mut app, "Trip");
        // A zip holds files and folders: none queued, none promised.
        assert!(
            !app.status.contains("payload will be zipped"),
            "{}",
            app.status
        );
        press(&mut app, KeyCode::Enter);
        assert!(app.pack.is_none());
        finish(&mut app, &rx, 1);
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert!(
            args.trim_end().ends_with("--send a https://example.com"),
            "{args}"
        );
    }

    #[test]
    fn same_named_items_are_refused_before_anything_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Char(' '));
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
        press(&mut app, KeyCode::Char(' '));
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
        press(&mut app, KeyCode::Char(' '));
        app.add_items([docs(tmp.path())]);
        zip_as(&mut app, "Trip");
        press(&mut app, KeyCode::Enter);
        // A second send while zipping changes nothing.
        press(&mut app, KeyCode::Enter);
        assert!(app.status.starts_with("zipping 1 item(s) into Trip.zip"));
        assert!(app.busy() && app.transfers.is_empty());
        press(&mut app, KeyCode::Char('c'));
        app.on_msg(recv(&rx));
        assert_eq!(app.status, "canceled while zipping; nothing was sent");
        assert!(app.transfers.is_empty() && !app.busy() && app.scratch.is_none());
        assert!(!tmp.path().join("args").exists());
    }

    #[test]
    fn a_cancel_as_the_zip_completes_still_sends_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Char(' '));
        app.add_items([docs(tmp.path())]);
        zip_as(&mut app, "Trip");
        press(&mut app, KeyCode::Enter);
        // The zip is done and on its way to the UI, but c comes first.
        let packed = recv(&rx);
        assert!(
            matches!(packed, Msg::Packed { result: Ok(_) }),
            "{packed:?}"
        );
        press(&mut app, KeyCode::Char('c'));
        app.on_msg(packed);
        assert_eq!(app.status, "canceled while zipping; nothing was sent");
        assert!(app.transfers.is_empty() && !app.busy() && app.scratch.is_none());
        assert!(!tmp.path().join("args").exists());
    }

    #[test]
    fn quitting_leaves_no_send_running() {
        let tmp = tempfile::tempdir().unwrap();
        // Deaf to its stdin closing, as a send stuck in private code would be.
        let bin = fake_backend(
            tmp.path(),
            r#"echo $$ > "$(dirname "$0")/pid"; exec sleep 30"#,
        );
        let (tx, _rx) = mpsc::channel();
        let backend = Backend::new(bin).with_grace(Duration::from_millis(200));
        let mut app = App::new(backend, tx, fs::canonicalize(tmp.path()).unwrap());
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Char(' '));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Enter);
        let pid = written(&tmp.path().join("pid"));
        drop(app);
        let alive = std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .status()
            .unwrap();
        assert!(!alive.success(), "send {} outlived the TUI", pid.trim());
    }

    #[test]
    fn dropping_the_app_deletes_the_zip() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), SEND_OK);
        app.set_tools(slow_tools(tmp.path(), "exec sleep 30"));
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Char(' '));
        app.add_items([docs(tmp.path())]);
        zip_as(&mut app, "Trip");
        press(&mut app, KeyCode::Enter);
        let scratch = app.scratch.clone().unwrap();
        assert!(scratch.is_dir());
        drop(app);
        assert!(!scratch.exists());
    }

    #[test]
    fn u_queues_a_typed_url_and_refuses_what_is_not_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        press(&mut app, KeyCode::Char('u'));
        type_str(&mut app, "example.com");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.prompt, Some(Prompt::Url), "kept open to fix it");
        assert!(app.status_warn && app.status.contains("not a URL"));
        assert!(app.items.is_empty());
        app.url_buf = "https://example.com/a b".into();
        press(&mut app, KeyCode::Enter);
        assert!(
            app.items.is_empty(),
            "spaces split a paste; typed, they are a mistake"
        );
        app.url_buf.clear();
        // Pasted into the prompt, as a copied link would be.
        app.paste("https://example.com/x_y");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.prompt, None);
        assert_eq!(app.items, ["https://example.com/x_y"]);
        assert!(app.url_buf.is_empty());
    }

    #[test]
    fn x_twice_clears_the_payload_and_zipping() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_OK);
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Char(' '));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Enter);
        finish(&mut app, &rx, 1);
        // Closes the batch's window.
        press(&mut app, KeyCode::Esc);
        app.add_items([docs(tmp.path())]);
        zip_as(&mut app, "Trip");

        press(&mut app, KeyCode::Char('X'));
        assert_eq!(app.items.len(), 2, "one X only asks");
        assert!(app.status_warn && app.status.starts_with("press X again"));
        press(&mut app, KeyCode::Char('X'));
        assert!(app.items.is_empty() && app.zip_name.is_none());
        assert!(app.status.starts_with("payload cleared"));
        press(&mut app, KeyCode::Char('X'));
        assert_eq!(app.shown_status(), "nothing to clear");
        // Every message goes on its own: a couple of seconds, a long one its reading time.
        let left = |app: &App| app.status_until.unwrap() - Instant::now();
        assert!(left(&app) <= BRIEF && left(&app) > BRIEF - Duration::from_millis(500));
        app.status_until = Some(Instant::now());
        assert_eq!(app.shown_status(), "");
        app.add_items(["https://example.com".to_owned()]);
        app.marked.clear();
        press(&mut app, KeyCode::Enter);
        assert!(app.status.starts_with("no receiver marked"));
        assert!(
            left(&app) > BRIEF,
            "{:?} to read {:?}",
            left(&app),
            app.status
        );
        // A clear asked so long ago that the question is gone asks again.
        press(&mut app, KeyCode::Char('X'));
        app.status_until = Some(Instant::now());
        press(&mut app, KeyCode::Char('X'));
        assert_eq!(app.items.len(), 1);
        assert!(app.shown_status().starts_with("press X again"));
    }

    #[test]
    fn another_key_or_message_between_the_two_x_disarms_the_clear() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _rx) = app(tmp.path(), "");
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Char('X'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('X'));
        assert_eq!(app.items.len(), 1);
        assert!(app.status.starts_with("press X again"));
        // A message took the question's place: the second X no longer answers it.
        app.on_msg(Msg::Scan(Ok(
            json!({"peers": [], "store_error": "disk full"}),
        )));
        press(&mut app, KeyCode::Char('X'));
        assert_eq!(app.items.len(), 1);
        assert!(app.status.starts_with("press X again"));
    }

    #[test]
    fn a_running_batch_takes_only_c_and_q() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = app(tmp.path(), SEND_UNTIL_STOPPED);
        app.on_msg(scan(&[("a", "Alice")]));
        press(&mut app, KeyCode::Char(' '));
        app.add_items(["https://example.com".to_owned()]);
        press(&mut app, KeyCode::Enter);
        for c in "XXjfzn/ ".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.items.len(), 1);
        assert!(app.browser.is_none() && app.prompt.is_none() && app.zip_name.is_none());
        assert!(app.marked.contains_key("a"));
        assert_eq!(app.transfers.len(), 1);
        assert!(app.busy() && app.sending());
        // A drop waits too.
        app.paste("https://example.org");
        assert_eq!(app.items.len(), 1);
        assert_eq!(app.status, CODE_HINT);
        press(&mut app, KeyCode::Char('c'));
        finish(&mut app, &rx, 1);
        // Over: its window holds to show the outcome, and any key closes it early, only
        // that: an enter meant as "ok" must not send it all again.
        assert!(!app.busy() && app.sending());
        press(&mut app, KeyCode::Enter);
        assert!(!app.sending() && !app.busy());
        assert!(app.transfers.len() == 1 && app.transfers[0].outcome.is_some());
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
            {"id": "a", "name": "Alice", "mode": "everyone", "replied": true},
            {"id": "h", "mode": "contacts_only", "replied": true}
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
        assert_eq!(selected_name(&app), Some("Mum's iPhone"));
        assert!(app.selected().unwrap().remembered);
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
            "peers": [{"id": "a", "name": "Alice", "replied": true}],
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
