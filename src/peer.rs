//! Receivers from the agent's snapshot, and what the UI shows about them.
//!
//! The label rules are adapted from zemse/macos-airdrop's `print_peer` (MIT,
//! LICENSES/macos-airdrop-MIT.txt).

use serde_json::Value;

pub struct Peer {
    /// Bonjour service name; what `send` takes. Changes when the receiver toggles its mode.
    pub id: String,
    pub label: String,
    /// `label` is a name remembered for it: any nearby device can claim it, so it is shown
    /// apart from names a receiver reports.
    pub remembered: bool,
    /// `everyone`, `contacts_only`, or empty when the receiver did not answer.
    pub mode: String,
    /// Network interfaces it was seen on, e.g. `awdl0, en0`.
    pub interfaces: String,
    /// The receiver answered `/Discover`; rows that did not are drawn dimmed.
    pub replied: bool,
    /// It reported its own name (Everyone mode), so a label would never be shown.
    pub own_name: bool,
    /// Labelled fields for the detail pane, empty ones dropped.
    pub info: Vec<(&'static str, String)>,
}

/// Every receiver of one scan, in the backend's order.
pub fn peers(scan: &Value) -> Vec<Peer> {
    scan["peers"]
        .as_array()
        .map(|a| a.iter().map(Peer::from_json).collect())
        .unwrap_or_default()
}

impl Peer {
    pub fn from_json(p: &Value) -> Peer {
        let s = |v: &Value| v.as_str().map(str::to_owned);
        let replied = p["replied"] == true;
        let label = match (s(&p["name"]), s(&p["known"]["name"])) {
            (Some(n), _) => n,
            (None, Some(k)) => k,
            // Contacts Only receivers answer but withhold their name.
            (None, None) if replied => "(name hidden: Contacts Only)".into(),
            (None, None) if p["probing"] == true => "(asking...)".into(),
            _ => "(no reply)".into(),
        };
        Peer {
            id: s(&p["id"]).unwrap_or_default(),
            label,
            remembered: p["name"].is_null() && p["known"]["name"].is_string(),
            mode: s(&p["mode"]).unwrap_or_default(),
            interfaces: strs(&p["network"]["interfaces"]),
            replied,
            own_name: p["name"].is_string(),
            info: info(p),
        }
    }

    /// Case-insensitive substring match over the name and every detail field.
    pub fn matches(&self, query: &str) -> bool {
        let q = query.to_lowercase();
        std::iter::once(&self.label)
            .chain(self.info.iter().map(|(_, v)| v))
            .any(|s| s.to_lowercase().contains(&q))
    }
}

fn strs(v: &Value) -> String {
    crate::nearby::strings(v).join(", ")
}

fn info(p: &Value) -> Vec<(&'static str, String)> {
    let str_or_empty = |v: &Value| v.as_str().unwrap_or("").to_owned();
    let (net, media, known) = (&p["network"], &p["media"], &p["known"]);
    let mut out = vec![
        ("id", str_or_empty(&p["id"])),
        (
            "model",
            p["model"]
                .as_str()
                .or(known["model"].as_str())
                .unwrap_or("")
                .into(),
        ),
        ("mode", str_or_empty(&p["mode"])),
        (
            "airdrop",
            match p["airdropable"].as_bool() {
                Some(true) => "available".into(),
                Some(false) => "unavailable".into(),
                None => String::new(),
            },
        ),
        ("network", strs(&net["interfaces"])),
        (
            "address",
            net["responded_via"]
                .as_str()
                .or(net["addresses"][0].as_str())
                .unwrap_or("")
                .into(),
        ),
        (
            "host",
            match (net["host"].as_str(), net["port"].as_u64()) {
                (Some(h), Some(port)) => format!("{h}:{port}"),
                _ => String::new(),
            },
        ),
        (
            "response",
            net["response_ms"]
                .as_u64()
                .map(|ms| format!("{ms} ms"))
                .unwrap_or_default(),
        ),
        ("features", strs(&p["features"])),
        (
            "video",
            media["video_codecs"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|c| c["name"].as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default(),
        ),
        (
            "hdr",
            if media["hdr"].as_bool() == Some(true) {
                "yes".into()
            } else {
                String::new()
            },
        ),
        ("dolby", strs(&media["dolby_vision"])),
        ("images", strs(&media["image_formats"])),
        (
            "known",
            known["name"]
                .as_str()
                .map(|n| {
                    format!(
                        "{n}, matched by {} (unverified)",
                        known["matched_by"].as_str().unwrap_or("?")
                    )
                })
                .unwrap_or_default(),
        ),
        ("error", str_or_empty(&p["discover_error"])),
    ];
    out.retain(|(_, v)| !v.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rich() -> Value {
        json!({
            "id": "aaaa00000001", "name": "Fake iPhone", "model": "iPhone16,1",
            "mode": "everyone", "airdropable": true,
            "network": {"interfaces": ["awdl0", "en0"], "addresses": ["fe80::1%awdl0"],
                        "responded_via": "fe80::1%awdl0", "host": "x.local", "port": 8770,
                        "response_ms": 120},
            "features": ["url", "mixed_types"],
            "media": {"video_codecs": [{"name": "HEVC"}, {"name": "ProRes 422"}], "hdr": true,
                      "dolby_vision": ["05"], "image_formats": ["heic"]},
            "replied": true
        })
    }

    #[test]
    fn labels_cover_every_reply_state() {
        let label = |v: Value| Peer::from_json(&v).label;
        assert_eq!(label(rich()), "Fake iPhone");
        assert!(!Peer::from_json(&rich()).remembered);
        let old = Peer::from_json(&json!({"known": {"name": "Old iPad"}, "replied": false}));
        assert_eq!((old.label.as_str(), old.remembered), ("Old iPad", true));
        assert_eq!(
            label(json!({"replied": true})),
            "(name hidden: Contacts Only)"
        );
        assert_eq!(label(json!({"replied": false})), "(no reply)");
        assert_eq!(label(json!({"probing": true})), "(asking...)");
    }

    #[test]
    fn replied_follows_discover_answer() {
        assert!(Peer::from_json(&rich()).replied);
        assert!(!Peer::from_json(&json!({"replied": false})).replied);
    }

    #[test]
    fn row_fields_tolerate_missing_mode() {
        let p = Peer::from_json(&rich());
        assert_eq!(
            (p.mode.as_str(), p.interfaces.as_str()),
            ("everyone", "awdl0, en0")
        );
        let bare = Peer::from_json(&json!({"network": {"interfaces": ["awdl0"]}}));
        assert_eq!(
            (bare.mode.as_str(), bare.interfaces.as_str()),
            ("", "awdl0")
        );
    }

    #[test]
    fn info_formats_fields_and_drops_empty_ones() {
        let p = Peer::from_json(&rich());
        let get = |k| {
            p.info
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("host"), Some("x.local:8770"));
        assert_eq!(get("response"), Some("120 ms"));
        assert_eq!(get("video"), Some("HEVC, ProRes 422"));
        assert_eq!(get("hdr"), Some("yes"));
        assert_eq!(get("airdrop"), Some("available"));
        assert_eq!(get("known"), None);
        assert_eq!(get("error"), None);

        let bare = Peer::from_json(
            &json!({"id": "x", "known": {"name": "Pad", "matched_by": "address"},
                                           "discover_error": "connect timed out"}),
        );
        let keys: Vec<_> = bare.info.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["id", "known", "error"]);
        assert_eq!(bare.info[1].1, "Pad, matched by address (unverified)");
    }

    #[test]
    fn matches_any_field_ignoring_case() {
        let p = Peer::from_json(&rich());
        for q in ["fake", "IPHONE", "hevc", "en0", "8770", ""] {
            assert!(p.matches(q), "{q}");
        }
        assert!(!p.matches("macbook"));
    }

    #[test]
    fn peers_tolerates_missing_list() {
        assert_eq!(peers(&json!({"peers": [rich(), rich()]})).len(), 2);
        assert!(peers(&json!({})).is_empty());
    }
}
