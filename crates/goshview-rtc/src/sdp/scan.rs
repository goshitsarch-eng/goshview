//! Byte-level line and token handling.
//!
//! The C parser is built on `sscanf`, `strtoul` and fixed-size buffers, and
//! which offers it accepts depends on their corner cases. These helpers
//! reproduce them as glibc behaves on LP64.

use std::net::SocketAddr;

use super::MAX_CANDIDATES;

/// Bytes of a line that are interpreted (the C line buffer less its NUL).
pub const MAX_LINE: usize = 1023;

/// Splits into lines, dropping the LF and a CR right before it.
///
/// A CR that ends the input without an LF is kept, so that
/// [`has_control_char`] sees it.
pub fn lines(sdp: &[u8]) -> impl Iterator<Item = &[u8]> {
    sdp.split_inclusive(|&b| b == b'\n')
        .map(|line| match line.strip_suffix(b"\n") {
            Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
            None => line,
        })
}

pub fn has_control_char(line: &[u8]) -> bool {
    line.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7F)
}

fn is_blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// C `isspace` in the "C" locale.
fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t'..=b'\r')
}

pub fn trim_start_blank(mut s: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = s
        && is_blank(*first)
    {
        s = rest;
    }
    s
}

pub fn trim_end_blank(mut s: &[u8]) -> &[u8] {
    while let [rest @ .., last] = s
        && is_blank(*last)
    {
        s = rest;
    }
    s
}

pub fn trim_end_space(mut s: &[u8]) -> &[u8] {
    while let [rest @ .., last] = s
        && is_space(*last)
    {
        s = rest;
    }
    s
}

/// The first `max` bytes, as a C buffer of `max + 1` would keep them.
pub fn clip(s: &[u8], max: usize) -> &[u8] {
    &s[..s.len().min(max)]
}

/// Converts bytes cut out of UTF-8 text, dropping a character that the cut
/// left incomplete at the end.
pub fn text(s: &[u8]) -> String {
    match std::str::from_utf8(s) {
        Ok(valid) => valid.to_owned(),
        Err(e) if e.error_len().is_none() => {
            String::from_utf8_lossy(&s[..e.valid_up_to()]).into_owned()
        }
        Err(_) => String::from_utf8_lossy(s).into_owned(),
    }
}

/// C `strtoul` for bases 10 and 16. Returns the value and the number of bytes
/// consumed, which is 0 when there are no digits.
pub fn strtoul(s: &[u8], base: u32) -> (u64, usize) {
    let mut at = s.iter().take_while(|&&b| is_space(b)).count();
    let negative = s.get(at) == Some(&b'-');
    if matches!(s.get(at), Some(b'+' | b'-')) {
        at += 1;
    }
    let digit = |at: usize| s.get(at).and_then(|&b| char::from(b).to_digit(base));
    if base == 16 && s.get(at) == Some(&b'0') && matches!(s.get(at + 1), Some(b'x' | b'X')) {
        // With no hex digit after it, only the "0" is a number.
        if digit(at + 2).is_none() {
            return (0, at + 1);
        }
        at += 2;
    }
    let start = at;
    let mut value = Some(0u64);
    while let Some(d) = digit(at) {
        value = value
            .and_then(|v| v.checked_mul(u64::from(base)))
            .and_then(|v| v.checked_add(u64::from(d)));
        at += 1;
    }
    if at == start {
        return (0, 0);
    }
    let value = match value {
        Some(v) if negative => v.wrapping_neg(),
        Some(v) => v,
        None => u64::MAX,
    };
    (value, at)
}

/// The `sscanf` conversions the parser uses, consumed left to right.
pub struct Scanner<'a> {
    rest: &'a [u8],
}

impl<'a> Scanner<'a> {
    pub fn new(input: &'a [u8]) -> Self {
        Self { rest: input }
    }

    fn skip_space(&mut self) {
        let n = self.rest.iter().take_while(|&&b| is_space(b)).count();
        self.rest = &self.rest[n..];
    }

    /// `%Ns`: up to `max` non-space bytes. A longer word continues in the next
    /// conversion.
    pub fn word(&mut self, max: usize) -> Option<&'a [u8]> {
        self.skip_space();
        let n = self
            .rest
            .iter()
            .take(max)
            .take_while(|&&b| !is_space(b))
            .count();
        let (word, rest) = self.rest.split_at(n);
        self.rest = rest;
        (!word.is_empty()).then_some(word)
    }

    /// `%u`: accepts a sign and wraps to 32 bits.
    pub fn uint(&mut self) -> Option<u32> {
        self.skip_space();
        let (value, used) = strtoul(self.rest, 10);
        if used == 0 {
            return None;
        }
        self.rest = &self.rest[used..];
        Some(value as u32)
    }

    /// `%u` limited to payload types.
    pub fn payload_type(&mut self) -> Option<u8> {
        self.uint().filter(|&pt| pt <= 127).map(|pt| pt as u8)
    }
}

/// Splits the value of `a=rtpmap:` into payload type and `codec/clock`.
pub fn rtpmap(value: &[u8]) -> Option<(u8, &[u8])> {
    let mut s = Scanner::new(value);
    let pt = s.payload_type()?;
    Some((pt, s.word(63)?))
}

/// Splits the value of `a=fmtp:` into payload type and parameters, at the
/// first space.
pub fn fmtp(value: &[u8]) -> Option<(u8, &[u8])> {
    let space = value.iter().position(|&b| b == b' ')?;
    let pt = Scanner::new(value).payload_type()?;
    Some((pt, &value[space + 1..]))
}

/// Splits the value of `a=extmap:` into a one-byte-header extension id and
/// URI. The id may carry a direction, as in `7/sendonly`.
pub fn extmap(value: &[u8]) -> Option<(u8, &[u8])> {
    let mut s = Scanner::new(value);
    let id = s.word(31)?;
    let uri = s.word(127)?;
    let (number, used) = strtoul(id, 10);
    let ends_well = used != 0 && matches!(id.get(used), None | Some(b'/'));
    (ends_well && (1..=14).contains(&number)).then_some((number as u8, uri))
}

/// Whether Opus parameters include `stereo=1` or `sprop-stereo=1`.
pub fn wants_stereo(fmtp: &[u8]) -> bool {
    fmtp.split(|&b| b == b';').any(|token| {
        let token = trim_end_blank(trim_start_blank(token));
        token.eq_ignore_ascii_case(b"stereo=1") || token.eq_ignore_ascii_case(b"sprop-stereo=1")
    })
}

/// Collects usable remote candidates, as the C does: component 1, UDP, a
/// literal address, no repeats of the same text and port, at most
/// [`MAX_CANDIDATES`].
#[derive(Default)]
pub struct Candidates<'a> {
    seen: Vec<(&'a [u8], u16)>,
    addrs: Vec<SocketAddr>,
}

impl<'a> Candidates<'a> {
    /// Takes the text after `a=candidate:`.
    pub fn add(&mut self, value: &'a [u8]) {
        if self.addrs.len() < MAX_CANDIDATES {
            self.try_add(value);
        }
    }

    fn try_add(&mut self, value: &'a [u8]) -> Option<()> {
        let mut s = Scanner::new(value);
        let _foundation = s.word(63)?;
        let component = s.uint()?;
        let transport = s.word(15)?;
        let _priority = s.uint()?;
        let ip = s.word(63)?;
        let port = s.uint()?;
        let _typ = s.word(15)?;
        let _kind = s.word(31)?;
        if component != 1 || !transport.eq_ignore_ascii_case(b"udp") {
            return None;
        }
        let port = u16::try_from(port).ok().filter(|&p| p != 0)?;
        let addr = std::str::from_utf8(ip).ok()?.parse().ok()?;
        if !self.seen.contains(&(ip, port)) {
            self.seen.push((ip, port));
            self.addrs.push(SocketAddr::new(addr, port));
        }
        Some(())
    }

    pub fn into_addrs(self) -> Vec<SocketAddr> {
        self.addrs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strtoul_matches_glibc() {
        assert_eq!(strtoul(b"42x", 10), (42, 2));
        assert_eq!(strtoul(b" +7", 10), (7, 3));
        assert_eq!(strtoul(b"-1", 10), (u64::MAX, 2));
        assert_eq!(strtoul(b"-18446744073709551615", 10), (1, 21));
        assert_eq!(strtoul(b"99999999999999999999", 10), (u64::MAX, 20));
        assert_eq!(strtoul(b"-99999999999999999999", 10), (u64::MAX, 21));
        assert_eq!(strtoul(b"", 10), (0, 0));
        assert_eq!(strtoul(b"-x", 10), (0, 0));
        assert_eq!(strtoul(b"1f", 16), (31, 2));
        assert_eq!(strtoul(b"0x", 16), (0, 1));
        assert_eq!(strtoul(b"0x1f", 16), (31, 4));
    }

    #[test]
    fn scanner_matches_sscanf() {
        // %u wraps to 32 bits.
        assert_eq!(Scanner::new(b"4294967400").uint(), Some(104));
        assert_eq!(Scanner::new(b"-4294967295").uint(), Some(1));
        // A word longer than its width spills into the next conversion.
        let mut s = Scanner::new(b"abcdef 9");
        assert_eq!(s.word(4), Some(&b"abcd"[..]));
        assert_eq!(s.word(4), Some(&b"ef"[..]));
        assert_eq!(s.uint(), Some(9));
        assert_eq!(s.word(4), None);
    }

    #[test]
    fn lines_keep_a_cr_with_no_lf() {
        let got: Vec<&[u8]> = lines(b"a\r\n\nb\r\r\nc\r").collect();
        assert_eq!(got, [&b"a"[..], b"", b"b\r", b"c\r"]);
        assert_eq!(lines(b"").count(), 0);
    }

    #[test]
    fn text_drops_a_split_character() {
        assert_eq!(text(clip("ab\u{e9}".as_bytes(), 3)), "ab");
    }
}
