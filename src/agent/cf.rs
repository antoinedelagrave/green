//! Conversion of Core Foundation property lists into JSON, for sharingd's transfer events.
//!
//! Adapted from zemse/macos-airdrop (MIT, LICENSES/macos-airdrop-MIT.txt).

use core_foundation::array::CFArray;
use core_foundation::base::{CFCopyDescription, CFRange, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::error::CFError;
use core_foundation::number::CFNumber;
use core_foundation::number::CFNumberIsFloatType;
use core_foundation::string::{CFString, CFStringGetCharacters};
use core_foundation::url::CFURL;
use serde_json::{Map, Value};

/// Converts a borrowed CF object. Types without a JSON equivalent become their description.
pub fn to_json(r: CFTypeRef) -> Value {
    if r.is_null() {
        return Value::Null;
    }
    let t = unsafe { CFType::wrap_under_get_rule(r) };
    convert(&t)
}

/// The string as UTF-16, decoded lossily. Not `to_string()`: core-foundation asserts that
/// every character converts to UTF-8, and a lone UTF-16 surrogate (a receiver can put one in
/// its name) does not; the panic would abort the sender inside sharingd's callback.
fn text(s: &CFString) -> String {
    let len = s.char_len();
    let mut utf16 = vec![0; len as usize];
    unsafe {
        CFStringGetCharacters(
            s.as_concrete_TypeRef(),
            CFRange::init(0, len),
            utf16.as_mut_ptr(),
        );
    }
    String::from_utf16_lossy(&utf16)
}

/// What CF says an object is, for types JSON has no equivalent for. Not `{:?}`, which
/// converts the description with `to_string()` (see `text`).
fn describe(t: &CFType) -> String {
    let d = unsafe { CFCopyDescription(t.as_CFTypeRef()) };
    if d.is_null() {
        return String::new();
    }
    text(&unsafe { CFString::wrap_under_create_rule(d) })
}

fn convert(t: &CFType) -> Value {
    if let Some(s) = t.downcast::<CFString>() {
        Value::String(text(&s))
    } else if let Some(b) = t.downcast::<CFBoolean>() {
        Value::Bool(b.into())
    } else if let Some(n) = t.downcast::<CFNumber>() {
        if unsafe { CFNumberIsFloatType(n.as_concrete_TypeRef()) } != 0 {
            n.to_f64().map_or(Value::Null, Value::from)
        } else {
            n.to_i64().map_or(Value::Null, Value::from)
        }
    } else if let Some(a) = t.downcast::<CFArray>() {
        Value::Array(a.iter().map(|v| to_json(*v)).collect())
    } else if let Some(d) = t.downcast::<CFDictionary>() {
        let (keys, values) = d.get_keys_and_values();
        let map: Map<String, Value> = keys
            .into_iter()
            .zip(values)
            .map(|(k, v)| {
                let k = unsafe { CFType::wrap_under_get_rule(k) };
                let key = match k.downcast::<CFString>() {
                    Some(s) => text(&s),
                    None => describe(&k),
                };
                (key, to_json(v))
            })
            .collect();
        Value::Object(map)
    } else if let Some(u) = t.downcast::<CFURL>() {
        Value::String(text(&u.get_string()))
    } else if let Some(e) = t.downcast::<CFError>() {
        serde_json::json!({
            "domain": text(&e.domain()),
            "code": e.code(),
            "description": text(&e.description()),
        })
    } else {
        Value::String(describe(t))
    }
}

#[cfg(test)]
mod tests {
    use core_foundation::base::kCFAllocatorDefault;
    use core_foundation::string::CFStringCreateWithCharacters;
    use serde_json::json;

    use super::*;

    #[test]
    fn a_lone_surrogate_in_a_name_cannot_crash_the_sender() {
        // "Mum", half a UTF-16 surrogate pair, "!": valid for CF, not convertible to UTF-8.
        let units = [0x4d, 0x75, 0x6d, 0xd800, 0x21];
        let name = unsafe {
            CFString::wrap_under_create_rule(CFStringCreateWithCharacters(
                kCFAllocatorDefault,
                units.as_ptr(),
                units.len() as _,
            ))
        };
        let event =
            CFDictionary::from_CFType_pairs(&[(CFString::new("ReceiverComputerName"), name)]);
        assert_eq!(
            to_json(event.as_CFTypeRef()),
            json!({"ReceiverComputerName": "Mum\u{fffd}!"})
        );
    }
}
