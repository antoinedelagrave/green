//! Remembers receivers' names in `~/.airdrop/known.json`, so a receiver that later switches to
//! Contacts Only (and withholds its name) can still be recognised.
//!
//! A receiver's host changed on every AirDrop mode switch in testing, and its Bonjour ID on every
//! switch to Everyone, but its link-local AWDL address stayed the same for hours, across mode
//! switches. Records are
//! matched on any of the three, and learn the new ones each time they match.
//!
//! Same file and format as zemse/macos-airdrop's `airdrop`, so names learned by either carry
//! over. Adapted from it (MIT, LICENSES/macos-airdrop-MIT.txt).
//!
//! The agent runs for hours while other processes (a second airdrop-tui, `airdrop name`) may
//! write the file too, so a change is never a blind overwrite: `update` locks the file, reads
//! it fresh, applies the change, and replaces it atomically through a private temporary file.
//! The store keeps at most `MAX_DEVICES` records, the most recently seen.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::room::Peer;

/// How many of each identifier a record keeps, most recent first.
const KEEP: usize = 8;
/// Records kept; the least recently seen go first. A busy café adds a few dozen a day.
pub const MAX_DEVICES: usize = 500;
const LOCK_EX: i32 = 2;

unsafe extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub devices: Vec<Device>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Bonjour IDs, most recent first.
    #[serde(default)]
    pub ids: Vec<String>,
    #[serde(default)]
    pub hosts: Vec<String>,
    /// Link-local IPv6 addresses, without their `%interface` scope.
    #[serde(default)]
    pub addresses: Vec<String>,
    /// When the name was last reported by the receiver or set by hand (Unix seconds).
    pub named_at: u64,
    /// When the receiver was last seen (Unix seconds).
    pub seen_at: u64,
}

/// A remembered name for a receiver that did not report one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Known {
    pub name: String,
    pub model: Option<String>,
    /// The identifier that matched: `id`, `host` or `address`.
    pub matched_by: &'static str,
    /// When the name was learned (Unix seconds).
    pub named_at: u64,
}

/// The identifiers a receiver was seen with.
#[derive(Debug, Clone, Default)]
pub struct Sighting {
    pub id: String,
    pub host: Option<String>,
    pub addresses: Vec<String>,
}

impl Sighting {
    pub fn of(p: &Peer) -> Self {
        Sighting {
            id: p.id.clone(),
            host: p.network.host.clone(),
            addresses: p
                .network
                .addresses
                .iter()
                .filter(|a| a.to_ascii_lowercase().starts_with("fe80:"))
                .map(|a| a.split('%').next().unwrap_or(a).to_owned())
                .collect(),
        }
    }
}

/// Moves `value` to the front of `list`, keeping at most `KEEP`.
fn push_front(list: &mut Vec<String>, value: &str) {
    list.retain(|v| v != value);
    list.insert(0, value.to_owned());
    list.truncate(KEEP);
}

impl Store {
    /// The record `s` matches, and on which identifier.
    fn find(&self, s: &Sighting) -> Option<(usize, &'static str)> {
        let by = |f: &dyn Fn(&Device) -> bool| self.devices.iter().position(f);
        by(&|d| d.ids.contains(&s.id))
            .map(|i| (i, "id"))
            .or_else(|| {
                let h = s.host.as_ref()?;
                by(&|d| d.hosts.contains(h)).map(|i| (i, "host"))
            })
            .or_else(|| {
                by(&|d| s.addresses.iter().any(|a| d.addresses.contains(a))).map(|i| (i, "address"))
            })
    }

    /// Adds `s`'s identifiers to record `i`, taking them away from any other record.
    fn learn(&mut self, i: usize, s: &Sighting, now: u64) {
        for (j, d) in self.devices.iter_mut().enumerate() {
            if j == i {
                push_front(&mut d.ids, &s.id);
                if let Some(h) = &s.host {
                    push_front(&mut d.hosts, h);
                }
                for a in s.addresses.iter().rev() {
                    push_front(&mut d.addresses, a);
                }
                d.seen_at = now;
            } else {
                d.ids.retain(|v| *v != s.id);
                d.hosts.retain(|v| Some(v) != s.host.as_ref());
                d.addresses.retain(|v| !s.addresses.contains(v));
            }
        }
    }

    /// Records that the receiver seen as `s` is called `name`. `by_name`: with no identifier
    /// matching, reuse a record of the same name. Right for a label typed by hand (the same
    /// person, renamed); wrong for names receivers report, where two strangers' phones are
    /// both called "iPhone".
    pub fn named(
        &mut self,
        s: &Sighting,
        name: &str,
        model: Option<&str>,
        now: u64,
        by_name: bool,
    ) {
        let i = match self
            .find(s)
            .map(|(i, _)| i)
            .or_else(|| by_name.then(|| self.devices.iter().position(|d| d.name == name))?)
        {
            Some(i) => i,
            None => {
                self.devices.push(Device {
                    name: String::new(),
                    model: None,
                    ids: Vec::new(),
                    hosts: Vec::new(),
                    addresses: Vec::new(),
                    named_at: now,
                    seen_at: now,
                });
                self.devices.len() - 1
            }
        };
        let d = &mut self.devices[i];
        d.name = name.to_owned();
        if let Some(m) = model {
            d.model = Some(m.to_owned());
        }
        d.named_at = now;
        self.learn(i, s, now);
    }

    /// The remembered name for the receiver seen as `s`, if any.
    pub fn recognise(&mut self, s: &Sighting, now: u64) -> Option<Known> {
        let (i, matched_by) = self.find(s)?;
        self.learn(i, s, now);
        let d = &self.devices[i];
        Some(Known {
            name: d.name.clone(),
            model: d.model.clone(),
            matched_by,
            named_at: d.named_at,
        })
    }

    pub fn path() -> Result<PathBuf, String> {
        let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
        Ok(PathBuf::from(home).join(".airdrop").join("known.json"))
    }

    /// The same records apart from when they were seen or named: nothing worth writing.
    pub fn same_but_times(&self, other: &Store) -> bool {
        let timeless = |s: &Store| -> Vec<Device> {
            s.devices
                .iter()
                .map(|d| Device {
                    named_at: 0,
                    seen_at: 0,
                    ..d.clone()
                })
                .collect()
        };
        timeless(self) == timeless(other)
    }

    /// Drops the least recently seen records beyond `max`, keeping the others' order.
    fn cap(&mut self, max: usize) {
        if self.devices.len() <= max {
            return;
        }
        let mut order: Vec<usize> = (0..self.devices.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(self.devices[i].seen_at));
        let keep: std::collections::HashSet<usize> = order[..max].iter().copied().collect();
        let mut i = 0;
        self.devices.retain(|_| {
            i += 1;
            keep.contains(&(i - 1))
        });
    }

    /// Applies `change` to the file's current contents and writes the result, under an
    /// exclusive lock on `<path>.lock` held by every airdrop-tui. Returns the new store.
    pub fn update(path: &Path, change: impl FnOnce(&mut Store)) -> Result<Store, String> {
        let err = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
        if let Some(dir) = path.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(err)?;
        }
        let lock = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path.with_extension("lock"))
            .map_err(err)?;
        // Released when `lock` is closed, also if this panics.
        if unsafe { flock(lock.as_raw_fd(), LOCK_EX) } != 0 {
            return Err(err(std::io::Error::last_os_error()));
        }
        let mut store = Store::load(path)?;
        change(&mut store);
        store.cap(MAX_DEVICES);
        store.save(path)?;
        drop(lock);
        Ok(store)
    }

    /// Reads the store; a missing file is an empty store.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("cannot parse {}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    /// Writes the store, replacing the file atomically: through a temporary file of its own
    /// (`create_new` fails on anything already there, symlinks included), readable only by
    /// the user, since it lists who was nearby.
    fn save(&self, path: &Path) -> Result<(), String> {
        static N: AtomicUsize = AtomicUsize::new(0);
        let err = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
        let n = N.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("json.{}.{n}.tmp", std::process::id()));
        let body = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f: File| f.write_all(&body).and_then(|()| f.sync_all()))
            .and_then(|()| std::fs::rename(&tmp, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written.map_err(err)
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(id: &str, host: &str, address: &str) -> Sighting {
        Sighting {
            id: id.into(),
            host: Some(host.into()),
            addresses: vec![address.into()],
        }
    }

    #[test]
    fn recognised_after_mode_switch_by_address() {
        let mut s = Store::default();
        s.named(
            &seen("5de4dfbf8871", "319ff622", "fe80::8c73"),
            "k’s iPhone",
            None,
            1,
            true,
        );
        // Contacts Only: new ID and host, same AWDL address.
        let k = s
            .recognise(&seen("6c59f07c44ae", "e1941e4a", "fe80::8c73"), 2)
            .unwrap();
        assert_eq!(
            (k.name.as_str(), k.matched_by, k.named_at),
            ("k’s iPhone", "address", 1)
        );
        // The new ID was learned, so it matches even after the address rotates.
        let k = s
            .recognise(&seen("6c59f07c44ae", "x", "fe80::1"), 3)
            .unwrap();
        assert_eq!(k.matched_by, "id");
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.devices[0].seen_at, 3);
    }

    #[test]
    fn unknown_stays_unknown() {
        let mut s = Store::default();
        s.named(
            &seen("a", "h1", "fe80::1"),
            "Mac",
            Some("MacBook Air"),
            1,
            true,
        );
        assert_eq!(s.recognise(&seen("b", "h2", "fe80::2"), 2), None);
    }

    #[test]
    fn rename_and_identifier_moves() {
        let mut s = Store::default();
        s.named(&seen("a", "h1", "fe80::1"), "Old", None, 1, true);
        s.named(&seen("b", "h1", "fe80::2"), "New", None, 2, true);
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.devices[0].name, "New");
        s.named(&seen("c", "h3", "fe80::3"), "Other", None, 3, true);
        assert_eq!(s.devices.len(), 2);
        // An address now seen on the other device leaves the first record.
        s.named(&seen("c", "h3", "fe80::1"), "Other", None, 4, true);
        assert_eq!(s.devices.len(), 2);
        assert!(!s.devices[0].addresses.contains(&"fe80::1".to_owned()));
        assert_eq!(s.devices[1].addresses, ["fe80::1", "fe80::3"]);
    }

    #[test]
    fn keeps_recent_identifiers() {
        let mut s = Store::default();
        for i in 0..20 {
            s.named(
                &seen(&format!("id{i}"), "h", "fe80::1"),
                "Mac",
                None,
                i,
                true,
            );
        }
        assert_eq!(s.devices[0].ids.len(), KEEP);
        assert_eq!(s.devices[0].ids[0], "id19");
    }

    #[test]
    fn strangers_reporting_the_same_name_stay_apart() {
        let mut s = Store::default();
        s.named(&seen("a", "h1", "fe80::1"), "iPhone", None, 1, false);
        s.named(&seen("b", "h2", "fe80::2"), "iPhone", None, 2, false);
        assert_eq!(s.devices.len(), 2);
        // A label typed by hand does reuse the record of that name.
        s.named(&seen("c", "h3", "fe80::3"), "iPhone", None, 3, true);
        assert_eq!(s.devices.len(), 2);
    }

    #[test]
    fn the_store_keeps_the_most_recently_seen() {
        let mut s = Store::default();
        for (i, t) in [5, 1, 9, 3].into_iter().enumerate() {
            s.named(
                &seen(&format!("id{i}"), &format!("h{i}"), "fe80::9"),
                &format!("d{i}"),
                None,
                t,
                false,
            );
            s.devices.last_mut().unwrap().addresses.clear();
        }
        s.cap(2);
        let names: Vec<_> = s.devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["d0", "d2"]);
    }

    #[test]
    fn updates_merge_with_what_others_wrote_and_keep_the_file_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("airdrop").join("known.json");
        Store::update(&path, |s| {
            s.named(&seen("a", "h1", "fe80::1"), "Mum", None, 1, true)
        })
        .unwrap();
        // Another process adds a record meanwhile; ours must not erase it.
        Store::update(&path, |s| {
            s.named(&seen("b", "h2", "fe80::2"), "Dad", None, 2, true)
        })
        .unwrap();
        let names: Vec<_> = Store::load(&path)
            .unwrap()
            .devices
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(names, ["Mum", "Dad"]);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
        let leftovers = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 2, "known.json and its lock, no temporary files");
    }

    #[test]
    fn an_unreadable_store_is_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("known.json");
        std::fs::write(&path, "{\"devices\": [{\"name\": \"Mum\", TRUNCATED").unwrap();
        let e = Store::update(&path, |s| {
            s.named(&seen("a", "h", "fe80::1"), "Bob", None, 1, false)
        });
        assert!(e.unwrap_err().starts_with("cannot parse"));
        assert!(std::fs::read_to_string(&path).unwrap().contains("Mum"));
    }
}
