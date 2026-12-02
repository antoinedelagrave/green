//! Asks a receiver for its name with the AirDrop `POST /Discover` request, as `sharingd` does.
//!
//! Receivers answer over TLS on their Bonjour port. They present self-signed certificates, so the
//! server certificate is not verified; nothing sensitive is sent.
//!
//! Anything that advertises `_airdrop._tcp` gets asked, so the reply is hostile input: it is
//! read under one deadline for the whole exchange, at most `MAX_REPLY` bytes, lines of at
//! most `MAX_LINE`, nesting of at most `MAX_DEPTH`, decoding to at most `MAX_EVENTS` values
//! and `MAX_DECODED` bytes. A receiver that breaks a limit gets an error, never the agent's
//! memory, stack or time.
//!
//! Adapted from zemse/macos-airdrop (MIT, LICENSES/macos-airdrop-MIT.txt).

use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::{IpAddr, SocketAddr, SocketAddrV6, TcpStream};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use plist::stream::Event;
use serde_json::Value;
use socket2::{Domain, Socket, Type};

/// Lets a socket use peer-to-peer interfaces such as `awdl0` (private `SO_RECV_ANYIF`).
/// Without it, connections to AWDL addresses time out.
const SO_RECV_ANYIF: i32 = 0x1104;
const SOL_SOCKET: i32 = 0xffff;
/// A real reply is a few KB, media capabilities included.
const MAX_REPLY: usize = 64 * 1024;
const MAX_LINE: u64 = 8 * 1024;
const MAX_HEADERS: usize = 64;
/// Real replies nest 5 deep. Kept far below the TUI's JSON limit (128) and the stack.
pub const MAX_DEPTH: usize = 16;
/// A binary plist can point at one object from many places, so a reply under `MAX_REPLY` can
/// still decode to gigabytes. Real replies are a few dozen values.
const MAX_EVENTS: usize = 4096;
const MAX_DECODED: usize = 4 * MAX_REPLY;

unsafe extern "C" {
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const u8, len: u32) -> i32;
    fn if_nametoindex(name: *const std::ffi::c_char) -> u32;
}

/// A receiver's `/Discover` answer.
#[derive(Debug, Clone)]
pub struct Receiver {
    /// The whole reply as JSON. Data values that hold JSON (like
    /// `ReceiverMediaCapabilities`) are parsed; other data becomes `"<N bytes>"`.
    pub reply: Value,
    /// The address that answered.
    pub via: String,
    pub response_ms: u64,
}

/// Nesting depth of a JSON value, counted without recursion.
fn json_depth(v: &Value) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(v, 1)];
    while let Some((v, d)) = stack.pop() {
        deepest = deepest.max(d);
        match v {
            Value::Array(a) => stack.extend(a.iter().map(|x| (x, d + 1))),
            Value::Object(o) => stack.extend(o.values().map(|x| (x, d + 1))),
            _ => {}
        }
    }
    deepest
}

/// Converts a plist checked to nest at most `MAX_DEPTH`, so the recursion is bounded.
fn plist_to_json(v: &plist::Value) -> Value {
    use plist::Value as P;
    match v {
        P::String(s) => Value::from(s.as_str()),
        P::Boolean(b) => Value::from(*b),
        P::Integer(i) => i
            .as_signed()
            .map(Value::from)
            .or_else(|| i.as_unsigned().map(Value::from))
            .unwrap_or(Value::Null),
        P::Real(r) => Value::from(*r),
        P::Date(d) => Value::from(d.to_xml_format()),
        P::Array(a) => a.iter().map(plist_to_json).collect(),
        P::Dictionary(d) => d
            .iter()
            .map(|(k, v)| (k.clone(), plist_to_json(v)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        P::Data(bytes) => serde_json::from_slice(bytes)
            .ok()
            .filter(|j| json_depth(j) <= MAX_DEPTH)
            .unwrap_or_else(|| Value::from(format!("<{} bytes>", bytes.len()))),
        _ => Value::Null,
    }
}

/// The reply plist as JSON. Its nesting and size are checked on the event stream, which reads
/// without recursion, before the recursive parse could overflow the stack or the memory.
fn parse_reply(body: &[u8]) -> Result<Value, String> {
    let (mut depth, mut events, mut decoded) = (0usize, 0usize, 0usize);
    for event in plist::stream::Reader::new(Cursor::new(body)) {
        let event = event.map_err(|e| e.to_string())?;
        events += 1;
        decoded += match &event {
            Event::String(s) => s.len(),
            Event::Data(d) => d.len(),
            _ => 0,
        };
        if events > MAX_EVENTS || decoded > MAX_DECODED {
            return Err("reply expands past its limits".into());
        }
        match event {
            Event::StartArray(_) | Event::StartDictionary(_) => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(format!("reply nested deeper than {MAX_DEPTH}"));
                }
            }
            Event::EndCollection => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let reply: plist::Value = plist::from_bytes(body).map_err(|e| e.to_string())?;
    Ok(plist_to_json(&reply))
}

/// Parses `fe80::1%awdl0`, `fd00::1` or `192.168.0.2`.
fn socket_addr(address: &str, port: u16) -> Option<SocketAddr> {
    if let Some((ip, scope)) = address.split_once('%') {
        let ip = ip.parse().ok()?;
        let scope = std::ffi::CString::new(scope).ok()?;
        let index = unsafe { if_nametoindex(scope.as_ptr()) };
        return (index != 0).then(|| SocketAddrV6::new(ip, port, 0, index).into());
    }
    Some(SocketAddr::new(address.parse::<IpAddr>().ok()?, port))
}

/// A TCP stream that will not read past `deadline`: each read may only wait for what is left,
/// so a receiver trickling a byte at a time cannot hold the probe beyond it.
#[derive(Debug)]
struct Bounded {
    tcp: TcpStream,
    deadline: Instant,
}

impl Read for Bounded {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "reply took too long",
            ));
        }
        self.tcp.set_read_timeout(Some(left))?;
        self.tcp.read(buf)
    }
}

impl Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

fn connect(addr: &SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let socket = Socket::new(Domain::for_address(*addr), Type::STREAM, None)?;
    let on: i32 = 1;
    let rc = unsafe {
        setsockopt(
            socket.as_raw_fd(),
            SOL_SOCKET,
            SO_RECV_ANYIF,
            (&raw const on).cast(),
            4,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    socket.connect_timeout(&(*addr).into(), timeout)?;
    socket.set_write_timeout(Some(timeout))?;
    Ok(socket.into())
}

/// One line, `\n` included, of at most `MAX_LINE` bytes.
fn read_line(r: &mut impl BufRead, line: &mut String) -> Result<(), String> {
    line.clear();
    let n = r
        .by_ref()
        .take(MAX_LINE)
        .read_line(line)
        .map_err(|e| e.to_string())?;
    match n {
        0 => Err("closed the connection without replying".into()),
        _ if !line.ends_with('\n') => Err("reply line too long or cut off".into()),
        _ => Ok(()),
    }
}

/// Reads one HTTP/1.1 response and returns its status and body. Handles `Content-Length` and
/// chunked bodies, because receivers keep the connection alive after answering.
fn read_response(r: &mut impl BufRead) -> Result<(u16, Vec<u8>), String> {
    let mut line = String::new();
    let io = |e: io::Error| e.to_string();
    let too_big = || format!("reply larger than {MAX_REPLY} bytes");
    read_line(r, &mut line)?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad status line {line:?}"))?;
    let (mut length, mut chunked) = (None, false);
    for headers in 0.. {
        if headers > MAX_HEADERS {
            return Err("too many headers".into());
        }
        read_line(r, &mut line)?;
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                length = Some(v.parse::<usize>().map_err(|_| "bad Content-Length")?);
            } else if k.eq_ignore_ascii_case("transfer-encoding") {
                chunked = v.eq_ignore_ascii_case("chunked");
            }
        }
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            read_line(r, &mut line)?;
            let size = line.trim().split(';').next().unwrap_or_default();
            let size = usize::from_str_radix(size, 16).map_err(|_| "bad chunk size")?;
            if size == 0 {
                break;
            }
            if size > MAX_REPLY - body.len() {
                return Err(too_big());
            }
            let start = body.len();
            body.resize(start + size, 0);
            r.read_exact(&mut body[start..]).map_err(io)?;
            read_line(r, &mut line)?;
        }
    } else if let Some(n) = length {
        if n > MAX_REPLY {
            return Err(too_big());
        }
        body.resize(n, 0);
        r.read_exact(&mut body).map_err(io)?;
    }
    Ok((status, body))
}

/// Asks the receiver at `address` (resolved for `host`) who it is. Connecting and every read,
/// TLS included, share one deadline `timeout` from the start; the request is small enough
/// that writing it never waits on the receiver.
pub fn discover(
    address: &str,
    port: u16,
    host: &str,
    timeout: Duration,
) -> Result<Receiver, String> {
    let addr = socket_addr(address, port).ok_or_else(|| format!("bad address {address}"))?;
    let start = Instant::now();
    let tcp = connect(&addr, timeout).map_err(|e| format!("connect {addr}: {e}"))?;
    let bounded = Bounded {
        tcp,
        deadline: start + timeout,
    };
    let tls = native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true)
        .build()
        .map_err(|e| e.to_string())?;
    let mut stream = tls
        .connect(host, bounded)
        .map_err(|e| format!("TLS with {addr}: {e}"))?;

    let mut body = Vec::new();
    plist::to_writer_binary(&mut body, &plist::Dictionary::new()).map_err(|e| e.to_string())?;
    let head = format!(
        "POST /Discover HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/octet-stream\r\n\
         Connection: keep-alive\r\nAccept: */*\r\nUser-Agent: AirDrop/1.0\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(&body))
        .map_err(|e| e.to_string())?;

    let (status, body) = read_response(&mut BufReader::new(stream))?;
    if status != 200 {
        return Err(format!("/Discover returned HTTP {status}"));
    }
    Ok(Receiver {
        reply: parse_reply(&body)?,
        via: address.to_owned(),
        response_ms: start.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    #[test]
    fn chunked_response() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        let (status, body) = read_response(&mut &raw[..]).unwrap();
        assert_eq!((status, body.as_slice()), (200, &b"abcde"[..]));
    }

    #[test]
    fn content_length_response() {
        let raw = b"HTTP/1.1 404 Not Found\r\ncontent-length: 2\r\n\r\nhi";
        let (status, body) = read_response(&mut &raw[..]).unwrap();
        assert_eq!((status, body.as_slice()), (404, &b"hi"[..]));
    }

    #[test]
    fn oversized_replies_are_refused_before_allocating() {
        // Without the size checks, each of these aborts the agent or panics its probe thread.
        let huge = b"HTTP/1.1 200 OK\r\nContent-Length: 1125899906842624\r\n\r\n";
        let wraps =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\nfffffffffffffffe\r\n";
        let chunk = format!("8000\r\n{}\r\n", "x".repeat(0x8000));
        let many = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{}",
            chunk.repeat(3)
        );
        for raw in [&huge[..], &wraps[..], many.as_bytes()] {
            let e = read_response(&mut &raw[..]).unwrap_err();
            assert!(e.starts_with("reply larger than"), "{e}");
        }
    }

    #[test]
    fn endless_lines_and_headers_are_refused() {
        let long = format!("HTTP/1.1 200 OK\r\nX: {}", "a".repeat(100_000));
        let e = read_response(&mut long.as_bytes()).unwrap_err();
        assert_eq!(e, "reply line too long or cut off");
        let many = format!("HTTP/1.1 200 OK\r\n{}\r\n", "X: y\r\n".repeat(100));
        assert_eq!(
            read_response(&mut many.as_bytes()).unwrap_err(),
            "too many headers"
        );
    }

    /// A binary plist: an array of `n` references to one string of `len` bytes. It names each
    /// object once and may point at it from many places, so a small reply can decode big.
    fn shared(n: u16, len: u16) -> Vec<u8> {
        let mut body = b"bplist00".to_vec();
        body.extend([0xaf, 0x11]);
        body.extend(n.to_be_bytes());
        body.extend(std::iter::repeat_n(1u8, n.into()));
        let string_at = body.len() as u16;
        body.extend([0x5f, 0x11]);
        body.extend(len.to_be_bytes());
        body.extend(std::iter::repeat_n(b'x', len.into()));
        let table_at = body.len() as u64;
        body.extend([0, 8]);
        body.extend(string_at.to_be_bytes());
        // Trailer: offset size 2, reference size 1, 2 objects, top is 0, then the table.
        body.extend([0, 0, 0, 0, 0, 0, 2, 1]);
        body.extend(2u64.to_be_bytes());
        body.extend(0u64.to_be_bytes());
        body.extend(table_at.to_be_bytes());
        body
    }

    #[test]
    fn shared_references_cannot_blow_a_small_reply_up() {
        // Each budget alone: 5000 one-byte strings are too many values (no byte limit near),
        // 300 references to 1000 bytes too many bytes (1 KB that decodes to 300 KB).
        for (n, len) in [(5000, 1), (300, 1000)] {
            let e = parse_reply(&shared(n, len)).unwrap_err();
            assert_eq!(e, "reply expands past its limits", "{n} x {len}");
        }
    }

    #[test]
    fn deep_replies_are_refused_without_recursing() {
        // 20000 levels overflow the stack (a whole-process abort) in a recursive parse.
        let n = 20_000;
        let xml = format!(
            r#"<?xml version="1.0"?><plist version="1.0">{}{}</plist>"#,
            "<array>".repeat(n),
            "</array>".repeat(n)
        );
        let e = parse_reply(xml.as_bytes()).unwrap_err();
        assert_eq!(e, "reply nested deeper than 16");
        // JSON hidden in a data value is held to the same depth.
        let deep_json = format!("{}{}", "[".repeat(100), "]".repeat(100));
        let mut dict = plist::Dictionary::new();
        dict.insert("Caps".into(), plist::Value::Data(deep_json.into_bytes()));
        let mut body = Vec::new();
        plist::to_writer_binary(&mut body, &dict).unwrap();
        assert_eq!(parse_reply(&body).unwrap()["Caps"], "<200 bytes>");
    }

    #[test]
    fn a_trickling_receiver_runs_into_the_deadline() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            // A valid start, then one byte every 100 ms, forever.
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nX: ");
            while s.write_all(b"a").is_ok() {
                thread::sleep(Duration::from_millis(100));
            }
        });
        let start = Instant::now();
        let mut r = BufReader::new(Bounded {
            tcp: TcpStream::connect(addr).unwrap(),
            deadline: start + Duration::from_millis(500),
        });
        assert!(read_response(&mut r).is_err());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn addresses() {
        assert!(socket_addr("fe80::1%lo0", 1).is_some());
        assert!(socket_addr("fe80::1%nope0", 1).is_none());
        assert_eq!(
            socket_addr("192.168.0.2", 8770),
            Some("192.168.0.2:8770".parse().unwrap())
        );
    }
}
