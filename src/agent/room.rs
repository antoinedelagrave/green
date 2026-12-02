//! What the agent knows about the room, and every decision that needs no radio: which
//! lookups to start and stop, which address to ask and when to ask again, what a receiver is
//! called, what a snapshot says. The Bonjour callbacks (dnssd.rs) only translate C into
//! calls here, so all of it is tested without a radio.
//!
//! Shared by the main queue (Bonjour callbacks, the tick), the probe threads and the command
//! reader, behind one lock, held briefly: the only slow thing under it is writing
//! known.json, which happens when a name or an identifier is new, not on every sighting.
//! Lookups (`DnsRef`) are only created and dropped by the methods the main queue calls
//! (`interface_*`, `set_*`, `resolved`), as dns_sd requires.
//!
//! The types and `answered` are adapted from zemse/macos-airdrop's discovery.rs (MIT,
//! LICENSES/macos-airdrop-MIT.txt).

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use super::ble::BleDevice;
use super::caps::{self, Media};
use super::dnssd::DnsRef;
use super::known::{self, Known, Sighting, Store};
use super::probe;
use crate::nearby::AIRDROP_RANGE_DBM;

/// Receivers tracked at once: more is a flood, not a room.
const MAX_PEERS: usize = 256;
/// Addresses kept per receiver and interface.
const MAX_ADDRESSES: usize = 8;
/// First wait before asking a silent receiver again; doubles up to `MAX_BACKOFF`.
const BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// A receiver's AirDrop setting, inferred from its `/Discover` reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Replied with its name.
    Everyone,
    /// Replied without a name; it only shows up for senders it has in its contacts.
    ContactsOnly,
}

/// A receiver advertising `_airdrop._tcp`, as the snapshot carries it.
#[derive(Debug, Default, Serialize)]
pub struct Peer {
    /// Bonjour instance name: what `send` takes.
    pub id: String,
    pub name: Option<String>,
    pub model: Option<String>,
    /// True in both modes and for strangers too: not a promise it accepts from you.
    pub airdropable: Option<bool>,
    /// `None` until it answers `/Discover`.
    pub mode: Option<Mode>,
    pub network: Network,
    /// Known TXT `flags` bits that are set.
    pub features: Vec<&'static str>,
    pub media: Option<Media>,
    /// Why `/Discover` failed, once every address asked has failed.
    pub discover_error: Option<String>,
    /// The name remembered for it, when it withholds its own.
    pub known: Option<Known>,
    /// It answered `/Discover`.
    pub replied: bool,
    /// A `/Discover` request is out.
    pub probing: bool,
    /// Interface index to what runs there.
    #[serde(skip)]
    links: BTreeMap<u32, Link>,
    /// Tells this peer from an earlier one with the same ID, for late probe results.
    #[serde(skip)]
    generation: u64,
    #[serde(skip)]
    inflight: usize,
    /// Addresses already asked; each is asked once, until a retry.
    #[serde(skip)]
    tried: Vec<String>,
    #[serde(skip)]
    retry_at: Option<Instant>,
    #[serde(skip)]
    backoff: Duration,
    /// It is this Mac.
    #[serde(skip)]
    local: bool,
}

/// One interface a receiver is advertised on, and the lookups running for it there.
#[derive(Debug, Default)]
struct Link {
    name: String,
    resolve: Option<DnsRef>,
    /// The host whose addresses are looked up here.
    lookup_host: Option<String>,
    lookup: Option<DnsRef>,
    addresses: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Network {
    /// Interfaces the service is seen on, e.g. `awdl0`, `en0`.
    pub interfaces: Vec<String>,
    /// Resolved addresses; IPv6 link-local ones carry their `%interface` scope.
    pub addresses: Vec<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    /// The address that answered `/Discover`.
    pub responded_via: Option<String>,
    pub response_ms: Option<u64>,
}

/// One `/Discover` request to make.
#[derive(Debug, PartialEq)]
pub struct Probe {
    pub id: String,
    pub generation: u64,
    pub host: String,
    pub port: u16,
    pub address: String,
}

/// Addresses a receiver can really have: link-local, or on a private network. Anything else
/// would let a fake service aim our requests at any host on the internet.
fn worth_asking(address: &str) -> bool {
    let ip = address.split('%').next().unwrap_or_default();
    match ip.parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => v6.is_unicast_link_local(),
        Ok(IpAddr::V4(v4)) => v4.is_private() || v4.is_link_local(),
        Err(_) => false,
    }
}

impl Peer {
    fn new(id: String, generation: u64) -> Peer {
        Peer {
            id,
            generation,
            ..Peer::default()
        }
    }

    /// Recomputes what the links add up to.
    fn sync(&mut self, local: &[String]) {
        self.network.interfaces = self.links.values().map(|l| l.name.clone()).collect();
        self.network.addresses = Vec::new();
        for a in self.links.values().flat_map(|l| &l.addresses) {
            if !self.network.addresses.contains(a) {
                self.network.addresses.push(a.clone());
            }
        }
        self.local = self.network.addresses.iter().any(|a| local.contains(a));
    }

    /// One request per address worth asking and not asked yet, until one answers. They all
    /// go out at once: the first answer wins, so a dead address never holds up a live one.
    /// Never this Mac.
    fn next_probes(&mut self) -> Vec<Probe> {
        let (Some(host), Some(port)) = (&self.network.host, self.network.port) else {
            return Vec::new();
        };
        if self.local || self.replied {
            return Vec::new();
        }
        let fresh: Vec<String> = self
            .network
            .addresses
            .iter()
            .filter(|a| !self.tried.contains(a) && worth_asking(a))
            .cloned()
            .collect();
        self.tried.extend(fresh.iter().cloned());
        self.inflight += fresh.len();
        self.probing = self.inflight > 0;
        fresh
            .into_iter()
            .map(|address| Probe {
                id: self.id.clone(),
                generation: self.generation,
                host: host.clone(),
                port,
                address,
            })
            .collect()
    }

    fn answered(&mut self, r: probe::Receiver) {
        let text = |k: &str| r.reply[k].as_str().map(str::to_owned);
        self.name = text("ReceiverComputerName");
        self.model = text("ReceiverModelName");
        self.airdropable = r.reply["IsAirDropable"].as_bool();
        self.mode = Some(match self.name {
            Some(_) => Mode::Everyone,
            None => Mode::ContactsOnly,
        });
        let caps = &r.reply["ReceiverMediaCapabilities"];
        self.media = caps.is_object().then(|| Media::parse(caps));
        self.network.responded_via = Some(r.via);
        self.network.response_ms = Some(r.response_ms);
        self.discover_error = None;
        self.replied = true;
    }
}

pub struct Room {
    pub peers: BTreeMap<String, Peer>,
    store: Store,
    /// Where names are saved; `None` keeps them in memory: in tests, or when the file could
    /// not be read, so it is never overwritten with less than it holds.
    store_path: Option<PathBuf>,
    store_error: Option<String>,
    /// This Mac's addresses.
    local: Vec<String>,
    generations: u64,
    /// Something changed since the last snapshot.
    pub dirty: bool,
}

static ROOM: Mutex<Room> = Mutex::new(Room {
    peers: BTreeMap::new(),
    store: Store {
        devices: Vec::new(),
    },
    store_path: None,
    store_error: None,
    local: Vec::new(),
    generations: 0,
    dirty: false,
});

/// The agent's room. A panic while it was held leaves plain data behind, so it stays usable.
pub fn room() -> MutexGuard<'static, Room> {
    ROOM.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Room {
    pub fn new(store_path: Option<PathBuf>) -> Room {
        let (store, store_path, store_error) = match store_path.as_deref().map(Store::load) {
            Some(Ok(s)) => (s, store_path, None),
            Some(Err(e)) => (
                Store::default(),
                None,
                Some(format!("{e}; names are not saved")),
            ),
            None => (Store::default(), None, None),
        };
        Room {
            peers: BTreeMap::new(),
            store,
            store_path,
            store_error,
            local: Vec::new(),
            generations: 0,
            dirty: false,
        }
    }

    /// This Mac's addresses, which change with its networks.
    pub fn set_local(&mut self, local: Vec<String>) {
        if local == self.local {
            return;
        }
        self.local = local;
        for p in self.peers.values_mut() {
            p.sync(&self.local);
        }
        self.dirty = true;
    }

    /// Bonjour saw receiver `id` on interface `iface`. True when a resolve should start there.
    pub fn interface_added(&mut self, id: &str, iface: u32, ifname: &str) -> bool {
        if !self.peers.contains_key(id) {
            if self.peers.len() >= MAX_PEERS {
                return false;
            }
            self.generations += 1;
            let p = Peer::new(id.to_owned(), self.generations);
            self.peers.insert(id.to_owned(), p);
        }
        let Some(p) = self.peers.get_mut(id) else {
            return false;
        };
        let link = p.links.entry(iface).or_insert_with(|| Link {
            name: ifname.to_owned(),
            ..Link::default()
        });
        let start = link.resolve.is_none();
        p.sync(&self.local);
        self.dirty = true;
        start
    }

    pub fn set_resolve(&mut self, id: &str, iface: u32, r: DnsRef) {
        if let Some(link) = self.peers.get_mut(id).and_then(|p| p.links.get_mut(&iface)) {
            link.resolve = Some(r);
        }
    }

    /// Bonjour lost receiver `id` on `iface`: its lookups and addresses there go, and the
    /// receiver with its last interface.
    pub fn interface_removed(&mut self, id: &str, iface: u32) {
        let Some(p) = self.peers.get_mut(id) else {
            return;
        };
        p.links.remove(&iface);
        if p.links.is_empty() {
            self.peers.remove(id);
        } else {
            p.sync(&self.local);
        }
        self.dirty = true;
    }

    /// Receiver `id` resolved on `iface`. True when its addresses should be looked up there:
    /// a new host, on `.local` (a fake service's SRV target can name any host).
    pub fn resolved(
        &mut self,
        id: &str,
        iface: u32,
        host: &str,
        port: u16,
        txt: BTreeMap<String, String>,
    ) -> bool {
        let Some(p) = self.peers.get_mut(id) else {
            return false;
        };
        p.network.host = Some(host.to_owned());
        p.network.port = Some(port);
        p.features = txt
            .get("flags")
            .and_then(|f| f.parse().ok())
            .map(caps::features)
            .unwrap_or_default();
        self.dirty = true;
        let Some(link) = p.links.get_mut(&iface) else {
            return false;
        };
        if link.lookup_host.as_deref() == Some(host) {
            return false;
        }
        link.lookup_host = Some(host.to_owned());
        link.lookup = None;
        link.addresses.clear();
        p.sync(&self.local);
        host.ends_with(".local")
    }

    pub fn set_lookup(&mut self, id: &str, iface: u32, r: DnsRef) {
        if let Some(link) = self.peers.get_mut(id).and_then(|p| p.links.get_mut(&iface)) {
            link.lookup = Some(r);
        }
    }

    /// Bonjour found (`added`) or dropped address `address` of `host` on `iface`. Returns the
    /// requests to make.
    pub fn address(&mut self, iface: u32, host: &str, address: &str, added: bool) -> Vec<Probe> {
        let ids: Vec<String> = self
            .peers
            .values()
            .filter(|p| {
                let link = p.links.get(&iface);
                link.and_then(|l| l.lookup_host.as_deref()) == Some(host)
            })
            .map(|p| p.id.clone())
            .collect();
        let mut probes = Vec::new();
        for id in ids {
            let Some(p) = self.peers.get_mut(&id) else {
                continue;
            };
            let Some(link) = p.links.get_mut(&iface) else {
                continue;
            };
            let known = link.addresses.iter().any(|a| a == address);
            match added {
                true if !known && link.addresses.len() < MAX_ADDRESSES => {
                    link.addresses.push(address.to_owned());
                }
                false => link.addresses.retain(|a| a != address),
                true => continue,
            }
            p.sync(&self.local);
            probes.extend(p.next_probes());
            // A remembered name shows before the receiver even answers.
            self.remember(&id);
            self.dirty = true;
        }
        probes
    }

    /// One probe's outcome. A failure shows once no other probe can still answer, and then
    /// the receiver is asked again after a backoff.
    pub fn probed(&mut self, id: &str, generation: u64, result: Result<probe::Receiver, String>) {
        let Some(p) = self
            .peers
            .get_mut(id)
            .filter(|p| p.generation == generation)
        else {
            return;
        };
        p.inflight = p.inflight.saturating_sub(1);
        p.probing = p.inflight > 0;
        match result {
            Ok(r) if !p.replied => {
                p.answered(r);
                (p.retry_at, p.backoff) = (None, Duration::ZERO);
            }
            Err(e) if !p.replied && !p.probing => {
                p.discover_error = Some(e);
                p.backoff = (p.backoff * 2).clamp(BACKOFF, MAX_BACKOFF);
                p.retry_at = Some(Instant::now() + p.backoff);
            }
            _ => {}
        }
        self.remember(id);
        self.dirty = true;
    }

    /// The requests due again at `now`: every address of receivers whose backoff is over.
    pub fn due(&mut self, now: Instant) -> Vec<Probe> {
        let mut probes = Vec::new();
        for p in self.peers.values_mut() {
            if p.retry_at.is_some_and(|t| t <= now) {
                p.retry_at = None;
                p.tried.clear();
                probes.extend(p.next_probes());
            }
        }
        probes
    }

    /// Saves `change` to known.json, merged with what is there now.
    fn persist(&mut self, change: impl FnOnce(&mut Store)) {
        let Some(path) = &self.store_path else {
            return;
        };
        match Store::update(path, change) {
            Ok(store) => (self.store, self.store_error) = (store, None),
            Err(e) => self.store_error = Some(e),
        }
    }

    /// Learns the name receiver `id` reports, or looks up the one it withholds. Not for this
    /// Mac: it is not a receiver to remember.
    pub fn remember(&mut self, id: &str) {
        let Some(p) = self.peers.get_mut(id).filter(|p| !p.local) else {
            return;
        };
        let before = self.store.clone();
        let (seen, now) = (Sighting::of(p), known::now());
        let name = p.name.clone();
        let model = p.model.clone();
        match &name {
            Some(n) => {
                // It says its name now: a remembered one would be stale.
                p.known = None;
                self.store.named(&seen, n, model.as_deref(), now, false);
            }
            None => p.known = self.store.recognise(&seen, now),
        }
        if self.store.same_but_times(&before) {
            return;
        }
        self.persist(|s| match &name {
            Some(n) => s.named(&seen, n, model.as_deref(), now, false),
            None => drop(s.recognise(&seen, now)),
        });
    }

    /// A label typed for receiver `id`, which withholds its name.
    pub fn label(&mut self, id: &str, name: &str) {
        let seen = self.peers.get(id).map_or_else(
            || Sighting {
                id: id.to_owned(),
                ..Default::default()
            },
            Sighting::of,
        );
        let now = known::now();
        self.store.named(&seen, name, None, now, true);
        self.persist(|s| s.named(&seen, name, None, now, true));
        self.remember(id);
        self.dirty = true;
    }

    /// What the TUI shows: receivers with an address that is not this Mac's, in the order they
    /// arrived (rows never move, newcomers go last), every Apple device Bluetooth hears, and
    /// how many of those close enough have AirDrop on but show no receiver.
    pub fn snapshot(&self, ble: Result<Vec<BleDevice>, String>) -> Value {
        let mut peers: Vec<&Peer> = self
            .peers
            .values()
            .filter(|p| !p.local && !p.network.addresses.is_empty())
            .collect();
        peers.sort_by_key(|p| p.generation);
        let (ble, ble_error) = match ble {
            Ok(devices) => (devices, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        let near = ble
            .iter()
            .filter(|d| d.airdrop == Some(true) && i64::from(d.rssi) >= AIRDROP_RANGE_DBM)
            .count();
        json!({
            "peers": peers,
            "likely_hiding": near.saturating_sub(peers.len()),
            "ble_error": ble_error,
            "ble": ble,
            "store_error": self.store_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AWDL: u32 = 9;
    const EN0: u32 = 4;

    /// Receiver `id` as Bonjour reports it on awdl0, with `addresses`; the requests it starts.
    fn arrive(room: &mut Room, id: &str, addresses: &[&str]) -> Vec<Probe> {
        assert!(room.interface_added(id, AWDL, "awdl0"));
        let host = format!("{id}.local");
        assert!(room.resolved(id, AWDL, &host, 8770, BTreeMap::new()));
        addresses
            .iter()
            .flat_map(|a| room.address(AWDL, &host, a, true))
            .collect()
    }

    fn reply(name: Option<&str>) -> probe::Receiver {
        probe::Receiver {
            reply: json!({"ReceiverComputerName": name, "IsAirDropable": true}),
            via: "fe80::1%awdl0".into(),
            response_ms: 80,
        }
    }

    fn asked(probes: &[Probe]) -> Vec<&str> {
        probes.iter().map(|p| p.address.as_str()).collect()
    }

    #[test]
    fn every_address_worth_asking_is_asked_once_and_at_once() {
        let mut room = Room::new(None);
        let probes = arrive(
            &mut room,
            "a",
            &[
                "192.168.0.9",
                "fe80::1%awdl0",
                "8.8.8.8",
                "2001:db8::1",
                "fe80::1%awdl0",
            ],
        );
        assert_eq!(asked(&probes), ["192.168.0.9", "fe80::1%awdl0"]);
        assert!(room.peers["a"].probing);
        assert_eq!(probes[0].generation, room.peers["a"].generation);
        assert!(
            room.address(AWDL, "a.local", "fe80::1%awdl0", true)
                .is_empty()
        );
    }

    #[test]
    fn the_first_answer_wins_and_late_failures_are_ignored() {
        let mut room = Room::new(None);
        let g = arrive(&mut room, "a", &["192.168.0.9", "fe80::1%awdl0"])[0].generation;
        room.probed("a", g, Ok(reply(Some("Alice's Mac"))));
        room.probed("a", g, Err("connect timed out".into()));
        let p = &room.peers["a"];
        assert_eq!(p.name.as_deref(), Some("Alice's Mac"));
        assert_eq!((p.mode, p.probing), (Some(Mode::Everyone), false));
        assert_eq!((p.discover_error.as_ref(), p.retry_at), (None, None));
        assert!(
            room.address(AWDL, "a.local", "fe80::9%awdl0", true)
                .is_empty()
        );
    }

    #[test]
    fn a_silent_receiver_is_asked_again_after_a_growing_backoff() {
        let mut room = Room::new(None);
        let g = arrive(&mut room, "a", &["192.168.0.9", "fe80::1%awdl0"])[0].generation;
        room.probed("a", g, Err("first".into()));
        assert_eq!(
            room.peers["a"].discover_error, None,
            "another probe is still out"
        );
        room.probed("a", g, Err("second".into()));
        assert_eq!(room.peers["a"].discover_error.as_deref(), Some("second"));
        let now = Instant::now();
        assert!(room.due(now).is_empty(), "not before the backoff");
        assert_eq!(room.due(now + BACKOFF).len(), 2);
        room.probed("a", g, Err("third".into()));
        room.probed("a", g, Err("fourth".into()));
        let wait = room.peers["a"].retry_at.unwrap() - Instant::now();
        assert!(wait > BACKOFF, "doubled: {wait:?}");
    }

    #[test]
    fn a_late_result_from_an_earlier_peer_with_the_same_id_is_ignored() {
        let mut room = Room::new(None);
        let old = arrive(&mut room, "a", &["fe80::1%awdl0"])[0].generation;
        room.interface_removed("a", AWDL);
        let new = arrive(&mut room, "a", &["fe80::2%awdl0"])[0].generation;
        assert_ne!(old, new);
        room.probed("a", old, Err("old probe".into()));
        let p = &room.peers["a"];
        assert_eq!((p.probing, p.discover_error.as_ref()), (true, None));
    }

    #[test]
    fn this_mac_is_neither_asked_nor_remembered_nor_shown() {
        let mut room = Room::new(None);
        room.set_local(vec!["fe80::aa%awdl0".into()]);
        assert!(arrive(&mut room, "me", &["fe80::aa%awdl0"]).is_empty());
        room.remember("me");
        assert!(room.store.devices.is_empty());
        assert!(
            room.snapshot(Ok(vec![]))["peers"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn one_lookup_per_interface_and_host() {
        let mut room = Room::new(None);
        assert!(room.interface_added("a", AWDL, "awdl0"));
        assert!(
            room.interface_added("a", EN0, "en0"),
            "a second interface gets its own"
        );
        // Each interface looks the host up once; a new host means a new lookup.
        assert!(room.resolved("a", AWDL, "h.local", 8770, BTreeMap::new()));
        assert!(room.resolved("a", EN0, "h.local", 8770, BTreeMap::new()));
        assert!(!room.resolved("a", AWDL, "h.local", 8770, BTreeMap::new()));
        room.address(AWDL, "h.local", "fe80::1%awdl0", true);
        assert!(room.resolved("a", AWDL, "h2.local", 8770, BTreeMap::new()));
        assert!(
            room.peers["a"].network.addresses.is_empty(),
            "the old host's addresses go"
        );
        // Hosts outside .local are never looked up.
        assert!(!room.resolved("a", AWDL, "evil.example.com", 8770, BTreeMap::new()));
    }

    #[test]
    fn addresses_and_interfaces_come_and_go() {
        let mut room = Room::new(None);
        arrive(&mut room, "a", &["fe80::1%awdl0", "fe80::2%awdl0"]);
        assert!(room.interface_added("a", EN0, "en0"));
        assert!(room.resolved("a", EN0, "a.local", 8770, BTreeMap::new()));
        room.address(EN0, "a.local", "192.168.0.9", true);
        room.address(AWDL, "a.local", "fe80::1%awdl0", false);
        // In interface order: en0 (4) before awdl0 (9).
        assert_eq!(
            room.peers["a"].network.addresses,
            ["192.168.0.9", "fe80::2%awdl0"]
        );
        room.interface_removed("a", AWDL);
        let net = &room.peers["a"].network;
        assert_eq!(
            (&net.interfaces[..], &net.addresses[..]),
            (&["en0".to_owned()][..], &["192.168.0.9".to_owned()][..])
        );
        room.interface_removed("a", EN0);
        assert!(room.peers.is_empty());
    }

    #[test]
    fn a_flood_is_capped() {
        let mut room = Room::new(None);
        for i in 0..MAX_PEERS + 10 {
            room.interface_added(&format!("p{i}"), AWDL, "awdl0");
        }
        assert_eq!(room.peers.len(), MAX_PEERS);
        let many: Vec<String> = (1..=20).map(|i| format!("fe80::{i}%awdl0")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        let probes = arrive(&mut Room::new(None), "a", &refs);
        assert_eq!(probes.len(), MAX_ADDRESSES);
    }

    #[test]
    fn names_are_learned_and_labels_recognised() {
        let mut room = Room::new(None);
        let g = arrive(&mut room, "a", &["fe80::1%awdl0"])[0].generation;
        room.probed("a", g, Ok(reply(Some("Alice's Mac"))));
        // Later the same device, switched to Contacts Only: new ID, same AWDL address. The
        // remembered name shows before it even answers.
        arrive(&mut room, "b", &["fe80::1%awdl0"]);
        let known = room.peers["b"].known.as_ref().map(|k| k.name.as_str());
        assert_eq!(known, Some("Alice's Mac"));
        arrive(&mut room, "c", &["fe80::7%awdl0"]);
        room.label("c", "Mum");
        assert_eq!(room.peers["c"].known.as_ref().unwrap().name, "Mum");
        assert!(room.dirty);
    }

    #[test]
    fn a_receiver_that_says_its_name_shows_no_stale_remembered_one() {
        let mut room = Room::new(None);
        arrive(&mut room, "a", &["fe80::1%awdl0"]);
        room.label("a", "Alice");
        assert!(room.peers["a"].known.is_some());
        let g = room.peers["a"].generation;
        room.probed("a", g, Ok(reply(Some("Alice's Mac"))));
        assert_eq!(room.peers["a"].known, None);
    }

    #[test]
    fn labels_are_saved_and_an_unreadable_file_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("known.json");
        let mut room = Room::new(Some(path.clone()));
        arrive(&mut room, "c", &["fe80::7%awdl0"]);
        room.label("c", "Mum");
        assert_eq!(Store::load(&path).unwrap().devices[0].name, "Mum");

        std::fs::write(&path, "{ not json").unwrap();
        let mut room = Room::new(Some(path.clone()));
        arrive(&mut room, "d", &["fe80::8%awdl0"]);
        room.label("d", "Dad");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
        let doc = room.snapshot(Ok(vec![]));
        assert!(
            doc["store_error"]
                .as_str()
                .unwrap()
                .ends_with("names are not saved")
        );
        assert_eq!(
            room.peers["d"].known.as_ref().unwrap().name,
            "Dad",
            "kept in memory"
        );
    }

    #[test]
    fn snapshot_counts_who_hides() {
        let mut room = Room::new(None);
        arrive(&mut room, "them", &["fe80::1%awdl0"]);
        room.interface_added("unresolved", AWDL, "awdl0");
        let device = |rssi, on| {
            let mut d = BleDevice::new(format!("{rssi}"));
            (d.rssi, d.airdrop) = (rssi, Some(on));
            d
        };
        // Two close with AirDrop on, one far, one off: one more than the receivers shown.
        let ble = vec![
            device(-40, true),
            device(-60, true),
            device(-80, true),
            device(-40, false),
        ];
        let doc = room.snapshot(Ok(ble));
        let ids: Vec<&str> = doc["peers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["them"]);
        assert_eq!(doc["peers"][0]["probing"], true);
        assert_eq!(doc["peers"][0]["network"]["interfaces"], json!(["awdl0"]));
        assert_eq!(doc["likely_hiding"], 1);
        let failed = room.snapshot(Err("Bluetooth is off".into()));
        assert_eq!(failed["ble_error"], "Bluetooth is off");
    }

    #[test]
    fn receivers_are_listed_in_order_of_arrival() {
        // Sorted by Bonjour ID, which is random, a newcomer would land anywhere and push the
        // rows below it under the cursor.
        let mut room = Room::new(None);
        for id in ["c", "a", "b"] {
            arrive(&mut room, id, &["fe80::1%awdl0"]);
        }
        let ids = |room: &Room| -> Vec<String> {
            room.snapshot(Ok(vec![]))["peers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["id"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(ids(&room), ["c", "a", "b"]);
        room.interface_removed("a", AWDL);
        arrive(&mut room, "a", &["fe80::1%awdl0"]);
        assert_eq!(ids(&room), ["c", "b", "a"], "back again is new again");
    }
}
