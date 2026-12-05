//! The selected row's color, derived from the terminal's background as lazygit does on light
//! themes (its PR #6065; on dark ones it keeps plain blue): the background with a quarter of
//! a strong blue mixed in. Used here in every theme: it keeps the same distance from the
//! background, light or dark, and takes on its tint. None of
//! the 16 colors can: themes make them readable as text on the background, so text on top
//! of one is hard to read (index 8 is a dark bar under dark text in a light theme).
//!
//! The terminal is asked once, at startup: OSC 11 (`ESC ] 11 ; ? ESC \`), which most
//! terminals answer with `ESC ] 11 ; rgb:RRRR/GGGG/BBBB`. One that does not know it says
//! nothing, so DA1 (`ESC [ c`), which nearly every terminal answers, is asked right after:
//! answers come in order, so reading stops at DA1's, and only a terminal not answering DA1
//! costs the whole `WAIT`.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

// ponytail: an answer later than this reaches the event loop as keys (crossterm reads
// `ESC ]` as Alt+], then `/` opens the filter); read on past WAIT once `ESC ]` has
// arrived, or drop Alt+] to Alt+\ in `run`, if it bites (ssh).
const WAIT: Duration = Duration::from_millis(200);
/// lazygit's.
const BLUE: (u8, u8, u8) = (0x00, 0x64, 0xff);

/// The selected row's background, or `None` under `NO_COLOR` (reverse video then), or when
/// the terminal shows no 24-bit color or did not tell its background. Call in raw mode (or the answer is echoed and held for a
/// newline), before anything reads input.
pub fn selection() -> Option<(u8, u8, u8)> {
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let depth = std::env::var("COLORTERM").unwrap_or_default();
    if !matches!(depth.as_str(), "truecolor" | "24bit") {
        return None;
    }
    background().map(tint)
}

fn background() -> Option<(u8, u8, u8)> {
    let mut tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    tty.write_all(b"\x1b]11;?\x1b\\\x1b[c").ok()?;
    let deadline = Instant::now() + WAIT;
    let mut got = Vec::new();
    let mut buf = [0u8; 256];
    // Bounded: a terminal that streams is not answering.
    while !answered(&got) && got.len() < 4096 {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut fd = [filedescriptor::pollfd {
            fd: tty.as_raw_fd(),
            events: filedescriptor::POLLIN,
            revents: 0,
        }];
        // Read only what is there: a read with nothing to read blocks, and a terminal that
        // answers neither question would hold green before its first frame. Not libc's poll:
        // on macOS it answers POLLNVAL for a terminal; filedescriptor's uses select(2) there.
        let ready = filedescriptor::poll(&mut fd, Some(left)).unwrap_or(0) > 0;
        if left.is_zero() || !ready || fd[0].revents & filedescriptor::POLLIN == 0 {
            break;
        }
        match tty.read(&mut buf) {
            Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    parse(&got)
}

/// DA1's answer, `ESC [ ? ... c`, has arrived.
fn answered(got: &[u8]) -> bool {
    got.windows(3)
        .position(|w| w == b"\x1b[?")
        .is_some_and(|i| got[i..].contains(&b'c'))
}

/// The color in an OSC 11 answer: `rgb:` and three hex fields of 1 to 4 digits each, scaled
/// to 8 bits. Anything else (`rgba:`, a cut answer) is `None`.
fn parse(got: &[u8]) -> Option<(u8, u8, u8)> {
    const KEY: &str = "]11;rgb:";
    let s = String::from_utf8_lossy(got);
    let body: String = s[s.find(KEY)? + KEY.len()..]
        .chars()
        .take_while(|c| c.is_ascii_hexdigit() || *c == '/')
        .collect();
    let mut fields = body.split('/').map(|h| {
        if h.is_empty() || h.len() > 4 {
            return None;
        }
        let v = u32::from_str_radix(h, 16).ok()?;
        let max = (1u32 << (4 * h.len())) - 1;
        u8::try_from((v * 255 + max / 2) / max).ok()
    });
    let rgb = (fields.next()??, fields.next()??, fields.next()??);
    fields.next().is_none().then_some(rgb)
}

/// The background with a quarter of `BLUE` mixed in.
fn tint(bg: (u8, u8, u8)) -> (u8, u8, u8) {
    let mix = |b: u8, c: u8| ((3 * u16::from(b) + u16::from(c) + 2) / 4) as u8;
    (mix(bg.0, BLUE.0), mix(bg.1, BLUE.1), mix(bg.2, BLUE.2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_background_in_every_form_terminals_answer() {
        let da1 = "\x1b[?62;22c";
        for (answer, rgb) in [
            ("\x1b]11;rgb:ffff/fcfc/f0f0\x1b\\", (255, 252, 240)),
            ("\x1b]11;rgb:ffff/fcfc/f0f0\x07", (255, 252, 240)),
            ("\x1b]11;rgb:15/14/1b\x1b\\", (0x15, 0x14, 0x1b)),
            ("\x1b]11;rgb:f/8/0\x07", (255, 136, 0)),
        ] {
            let got = format!("{answer}{da1}");
            assert!(answered(got.as_bytes()));
            assert_eq!(parse(got.as_bytes()), Some(rgb), "{answer:?}");
        }
        for bad in [
            da1,
            "\x1b]11;rgba:ffff/ffff/ffff/ffff\x07",
            "\x1b]11;rgb:ffff/ffff\x07",
            "\x1b]11;rgb:fffff/0/0\x07",
            "\x1b]11;rgb:ffff/ffff/ffff/ffff\x07",
        ] {
            assert_eq!(parse(bad.as_bytes()), None, "{bad:?}");
        }
        assert!(!answered(b"\x1b]11;rgb:cccc/cccc/cccc"));
    }

    #[test]
    fn the_tint_is_lazygits() {
        // lazygit's documented value on white.
        assert_eq!(tint((255, 255, 255)), (0xbf, 0xd8, 0xff));
    }
}
