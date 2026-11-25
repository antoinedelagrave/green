//! Apple devices heard over Bluetooth LE during a scan (`airdrop list --debug`), with what
//! their Continuity broadcasts say: kind, AirDrop on or off, locked, Wi-Fi, on a call,
//! AirPods battery... They cannot be matched to AirDrop receivers (separate radios, rotating
//! random identifiers) and never broadcast a name, so this is a view of the room, not a list
//! of targets. The decoding comes from reverse engineering and can be wrong on new systems;
//! the backend marks the parts it is unsure of as unverified.

use serde_json::Value;

/// Signal at or above this is about the reach of AirDrop (the backend's threshold).
pub const AIRDROP_RANGE_DBM: i64 = -65;

pub struct Device {
    /// CoreBluetooth's identifier for the advertiser: random, and it rotates.
    pub id: String,
    pub kind: String,
    pub rssi: i64,
    /// AirDrop receiving on or off, when the device says.
    pub airdrop: Option<bool>,
    pub messages: Vec<Message>,
}

/// One Continuity message, decoded.
pub struct Message {
    pub name: String,
    pub details: Vec<String>,
    pub unverified: Vec<String>,
}

/// Every Apple device of the scan (all of them with `--debug`, else only those with AirDrop
/// on), strongest signal first.
pub fn devices(scan: &Value) -> Vec<Device> {
    let list = match scan["ble"].as_array() {
        Some(all) => all,
        None => scan["hidden"].as_array().map_or(&[][..], Vec::as_slice),
    };
    let mut v: Vec<Device> = list.iter().map(Device::from_json).collect();
    v.sort_by_key(|d| -d.rssi);
    v
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

impl Device {
    pub fn from_json(d: &Value) -> Device {
        let messages = d["messages"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|m| Message {
                        name: m["name"].as_str().map_or_else(
                            || format!("type {:#04x}", m["type"].as_u64().unwrap_or(0)),
                            str::to_owned,
                        ),
                        details: strings(&m["details"]),
                        unverified: strings(&m["unverified"]),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Device {
            id: d["id"].as_str().unwrap_or("").into(),
            kind: d["kind"].as_str().unwrap_or("Apple device").into(),
            rssi: d["rssi"].as_i64().unwrap_or(-127),
            airdrop: d["airdrop"].as_bool(),
            messages,
        }
    }

    /// Signal bars, 1 to 4.
    pub fn bars(&self) -> usize {
        match self.rssi {
            -50.. => 4,
            -60..=-51 => 3,
            -70..=-61 => 2,
            _ => 1,
        }
    }

    /// A rough reading of the signal. Walls, bodies and pockets weaken it, so this is a hint,
    /// not a distance.
    pub fn range(&self) -> &'static str {
        match self.rssi {
            -50.. => "very close",
            AIRDROP_RANGE_DBM..=-51 => "within AirDrop range",
            _ => "probably out of AirDrop range",
        }
    }

    /// Case-insensitive substring match over the kind and everything decoded.
    pub fn matches(&self, query: &str) -> bool {
        let q = query.to_lowercase();
        let airdrop = match self.airdrop {
            Some(true) => "airdrop on",
            Some(false) => "airdrop off",
            None => "",
        };
        std::iter::once(self.kind.as_str())
            .chain([airdrop])
            .chain(self.messages.iter().flat_map(|m| {
                std::iter::once(m.name.as_str())
                    .chain(m.details.iter().map(String::as_str))
                    .chain(m.unverified.iter().map(String::as_str))
            }))
            .any(|s| s.to_lowercase().contains(&q))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn phone() -> Value {
        json!({"id": "8D5F", "kind": "iPhone, iPad, Mac or Watch", "rssi": -58, "airdrop": true,
        "messages": [
            {"name": "Handoff", "type": 12, "details": []},
            {"name": "nearby info", "type": 16, "details": ["AirDrop receiving on"],
             "unverified": ["locked", "Wi-Fi on"]},
            {"type": 22}
        ]})
    }

    #[test]
    fn reads_a_device() {
        let d = Device::from_json(&phone());
        assert_eq!(
            (d.id.as_str(), d.rssi, d.airdrop),
            ("8D5F", -58, Some(true))
        );
        assert_eq!(d.messages.len(), 3);
        assert_eq!(d.messages[1].unverified, ["locked", "Wi-Fi on"]);
        assert_eq!(d.messages[2].name, "type 0x16");
    }

    #[test]
    fn tolerates_missing_fields() {
        let d = Device::from_json(&json!({}));
        assert_eq!(
            (d.kind.as_str(), d.rssi, d.airdrop),
            ("Apple device", -127, None)
        );
        assert!(d.messages.is_empty());
    }

    #[test]
    fn prefers_every_device_and_sorts_by_signal() {
        let scan = json!({
            "hidden": [{"id": "h", "rssi": -40}],
            "ble": [{"id": "far", "rssi": -80}, {"id": "near", "rssi": -45}]
        });
        let ids: Vec<_> = devices(&scan).into_iter().map(|d| d.id).collect();
        assert_eq!(ids, ["near", "far"]);
        let only_hidden = json!({"hidden": [{"id": "h", "rssi": -40}]});
        assert_eq!(devices(&only_hidden)[0].id, "h");
        assert!(devices(&json!({})).is_empty());
    }

    #[test]
    fn grades_the_signal() {
        let at = |rssi| Device::from_json(&json!({"rssi": rssi}));
        let read: Vec<_> = [-39, -50, -51, -60, -65, -70, -82]
            .into_iter()
            .map(|r| (at(r).bars(), at(r).range()))
            .collect();
        assert_eq!(
            read,
            [
                (4, "very close"),
                (4, "very close"),
                (3, "within AirDrop range"),
                (3, "within AirDrop range"),
                (2, "within AirDrop range"),
                (2, "probably out of AirDrop range"),
                (1, "probably out of AirDrop range"),
            ]
        );
    }

    #[test]
    fn matches_kind_state_and_decoded_details() {
        let d = Device::from_json(&phone());
        for q in ["iphone", "AirDrop on", "locked", "wi-fi", "handoff", ""] {
            assert!(d.matches(q), "{q}");
        }
        assert!(!d.matches("airpods"));
    }
}
