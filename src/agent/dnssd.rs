//! Bonjour: browse `_airdrop._tcp` (AWDL included), resolve each receiver on each interface it
//! is seen on, look up its addresses there. Every step is a callback on the main dispatch
//! queue that starts the next one and returns; nothing here waits. The callbacks only turn C
//! into calls on the room, which decides (and is tested); each new address starts a
//! `/Discover` probe at once.
//!
//! The callbacks run for hours: a receiver, an interface or an address that goes away is
//! removed when Bonjour says so, and its lookups are stopped. Adapted from
//! zemse/macos-airdrop's discovery.rs (MIT, LICENSES/macos-airdrop-MIT.txt), which browses
//! for a fixed time instead.

use std::collections::BTreeMap;
use std::ffi::{CStr, c_char, c_void};

use super::room::room;
use super::sharing::main_queue;

type DNSServiceRef = *mut c_void;

type BrowseReply = extern "C" fn(
    DNSServiceRef,
    u32,
    u32,
    i32,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut c_void,
);
type ResolveReply = extern "C" fn(
    DNSServiceRef,
    u32,
    u32,
    i32,
    *const c_char,
    *const c_char,
    u16,
    u16,
    *const u8,
    *mut c_void,
);
type AddrInfoReply =
    extern "C" fn(DNSServiceRef, u32, u32, i32, *const c_char, *const u8, u32, *mut c_void);

unsafe extern "C" {
    fn DNSServiceBrowse(
        sd: *mut DNSServiceRef,
        flags: u32,
        iface: u32,
        regtype: *const c_char,
        domain: *const c_char,
        cb: BrowseReply,
        ctx: *mut c_void,
    ) -> i32;
    fn DNSServiceResolve(
        sd: *mut DNSServiceRef,
        flags: u32,
        iface: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        cb: ResolveReply,
        ctx: *mut c_void,
    ) -> i32;
    fn DNSServiceGetAddrInfo(
        sd: *mut DNSServiceRef,
        flags: u32,
        iface: u32,
        protocol: u32,
        hostname: *const c_char,
        cb: AddrInfoReply,
        ctx: *mut c_void,
    ) -> i32;
    fn DNSServiceSetDispatchQueue(sd: DNSServiceRef, queue: *const c_void) -> i32;
    fn DNSServiceRefDeallocate(sd: DNSServiceRef);
    fn if_indextoname(index: u32, name: *mut c_char) -> *mut c_char;
    fn if_nametoindex(name: *const c_char) -> u32;
    fn getifaddrs(out: *mut *mut IfAddrs) -> i32;
    fn freeifaddrs(list: *mut IfAddrs);
}

/// `struct ifaddrs` from `<ifaddrs.h>`.
#[repr(C)]
struct IfAddrs {
    next: *mut IfAddrs,
    name: *const c_char,
    flags: u32,
    addr: *const u8,
    netmask: *const u8,
    dstaddr: *const u8,
    data: *mut c_void,
}

const FLAG_ADD: u32 = 0x2;
const FLAG_INCLUDE_AWDL: u32 = 0x10_0000;
const SERVICE_TYPE: &CStr = c"_airdrop._tcp";

/// A running Bonjour lookup, stopped when dropped. Only ever dropped on the main queue, as
/// `DNSServiceRefDeallocate` requires for a lookup scheduled there.
#[derive(Debug)]
pub struct DnsRef(DNSServiceRef);

// Moved between threads only inside the room's lock; deallocated on the main queue.
unsafe impl Send for DnsRef {}

impl Drop for DnsRef {
    fn drop(&mut self) {
        unsafe { DNSServiceRefDeallocate(self.0) };
    }
}

/// Starts a lookup on the main queue: `start` fills in the ref.
fn schedule(start: impl FnOnce(*mut DNSServiceRef) -> i32) -> Option<DnsRef> {
    let mut sd: DNSServiceRef = std::ptr::null_mut();
    if start(&mut sd) != 0 {
        return None;
    }
    unsafe { DNSServiceSetDispatchQueue(sd, main_queue()) };
    Some(DnsRef(sd))
}

/// Starts browsing for good. Receivers arrive in the room from then on.
pub fn browse() -> Result<(), String> {
    let browse = schedule(|sd| unsafe {
        DNSServiceBrowse(
            sd,
            FLAG_INCLUDE_AWDL,
            0,
            SERVICE_TYPE.as_ptr(),
            std::ptr::null(),
            on_browse,
            std::ptr::null_mut(),
        )
    })
    .ok_or("cannot start the Bonjour browse")?;
    std::mem::forget(browse);
    Ok(())
}

fn interface_name(index: u32) -> String {
    let mut buf = [0 as c_char; 17];
    let p = unsafe { if_indextoname(index, buf.as_mut_ptr()) };
    if p.is_null() {
        index.to_string()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

fn text(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// Splits a DNS TXT record (length-prefixed `key=value` strings).
fn parse_txt(mut raw: &[u8]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    while let Some((&len, rest)) = raw.split_first() {
        let len = (len as usize).min(rest.len());
        let (entry, rest) = rest.split_at(len);
        raw = rest;
        let entry = String::from_utf8_lossy(entry);
        match entry.split_once('=') {
            Some((k, v)) => out.insert(k.to_owned(), v.to_owned()),
            None if !entry.is_empty() => out.insert(entry.into_owned(), String::new()),
            None => None,
        };
    }
    out
}

extern "C" fn on_browse(
    _sd: DNSServiceRef,
    flags: u32,
    iface: u32,
    err: i32,
    name: *const c_char,
    regtype: *const c_char,
    domain: *const c_char,
    _ctx: *mut c_void,
) {
    if err != 0 {
        // The browse is dead (mDNSResponder restarted, say): let the TUI start a new agent.
        super::fail(&format!(
            "Bonjour browse failed (DNSServiceErrorType {err})"
        ));
    }
    let id = text(name);
    let mut r = room();
    if flags & FLAG_ADD == 0 {
        r.interface_removed(&id, iface);
        return;
    }
    if !r.interface_added(&id, iface, &interface_name(iface)) {
        return;
    }
    let resolve = schedule(|sd| unsafe {
        DNSServiceResolve(
            sd,
            FLAG_INCLUDE_AWDL,
            iface,
            name,
            regtype,
            domain,
            on_resolve,
            std::ptr::null_mut(),
        )
    });
    if let Some(sd) = resolve {
        r.set_resolve(&id, iface, sd);
    }
}

extern "C" fn on_resolve(
    _sd: DNSServiceRef,
    _flags: u32,
    iface: u32,
    err: i32,
    fullname: *const c_char,
    host: *const c_char,
    port: u16,
    txt_len: u16,
    txt: *const u8,
    _ctx: *mut c_void,
) {
    if err != 0 {
        return;
    }
    let fullname = text(fullname);
    let Some((id, _)) = fullname.split_once("._airdrop._tcp") else {
        return;
    };
    let raw = if txt.is_null() {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(txt, txt_len as usize) }
    };
    let hostname = text(host).trim_end_matches('.').to_owned();
    let mut r = room();
    if !r.resolved(id, iface, &hostname, u16::from_be(port), parse_txt(raw)) {
        return;
    }
    let lookup = schedule(|sd| unsafe {
        DNSServiceGetAddrInfo(
            sd,
            FLAG_INCLUDE_AWDL,
            iface,
            0,
            host,
            on_addr,
            std::ptr::null_mut(),
        )
    });
    if let Some(sd) = lookup {
        r.set_lookup(id, iface, sd);
    }
}

/// Formats a `sockaddr_in`/`sockaddr_in6`.
fn sockaddr_text(sa: *const u8, iface: u32) -> Option<String> {
    const AF_INET: u8 = 2;
    const AF_INET6: u8 = 30;
    let family = unsafe { *sa.add(1) };
    match family {
        AF_INET => {
            let b: [u8; 4] = unsafe { *(sa.add(4) as *const [u8; 4]) };
            Some(std::net::Ipv4Addr::from(b).to_string())
        }
        AF_INET6 => {
            let mut b: [u8; 16] = unsafe { *(sa.add(8) as *const [u8; 16]) };
            if b[0] == 0xfe && b[1] & 0xc0 == 0x80 {
                // The kernel embeds the scope in bytes 2-3 of link-local addresses.
                b[2] = 0;
                b[3] = 0;
            }
            let ip = std::net::Ipv6Addr::from(b);
            Some(if ip.is_unicast_link_local() {
                format!("{ip}%{}", interface_name(iface))
            } else {
                ip.to_string()
            })
        }
        _ => None,
    }
}

extern "C" fn on_addr(
    _sd: DNSServiceRef,
    flags: u32,
    iface: u32,
    err: i32,
    host: *const c_char,
    addr: *const u8,
    _ttl: u32,
    _ctx: *mut c_void,
) {
    if err != 0 || addr.is_null() {
        return;
    }
    let Some(addr) = sockaddr_text(addr, iface) else {
        return;
    };
    let host = text(host);
    let added = flags & FLAG_ADD != 0;
    let probes = room().address(iface, host.trim_end_matches('.'), &addr, added);
    super::spawn_probes(probes);
}

/// This Mac's own interface addresses, formatted like a peer's, to leave itself out.
pub fn local_addresses() -> Vec<String> {
    let mut list: *mut IfAddrs = std::ptr::null_mut();
    if unsafe { getifaddrs(&mut list) } != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = list;
    while let Some(ifa) = unsafe { cur.as_ref() } {
        if !ifa.addr.is_null() {
            let index = unsafe { if_nametoindex(ifa.name) };
            out.extend(sockaddr_text(ifa.addr, index));
        }
        cur = ifa.next;
    }
    unsafe { freeifaddrs(list) };
    out
}

#[cfg(test)]
mod tests {
    use super::parse_txt;

    #[test]
    fn txt_record() {
        let t = parse_txt(b"\x0cflags=111611\x04bare\x00");
        assert_eq!(t["flags"], "111611");
        assert_eq!(t["bare"], "");
        assert_eq!(t.len(), 2);
    }

    #[test]
    fn truncated_txt_record() {
        let t = parse_txt(b"\x10ab=c");
        assert_eq!(t["ab"], "c");
    }
}
