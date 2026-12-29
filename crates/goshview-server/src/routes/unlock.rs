//! `POST /api/unlock`: the user's password, handled with care.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use goshview_proto::api::error_code;
use zeroize::Zeroizing;

use crate::backend::{Error, UnlockError};
use crate::http::{Request, Response};
use crate::lock;
use crate::server::App;

const LARGEST_BODY: usize = 8192;
const LONGEST_PASSWORD: usize = 512;
const MOST_FAILURES: u32 = 5;
const WINDOW: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Attempts {
    failures: u32,
    since: Option<Instant>,
    busy: bool,
}

/// Lets one password be checked at a time, and five wrong ones a minute.
#[derive(Default)]
pub(crate) struct Unlocking(Mutex<Attempts>);

struct Turn<'a>(&'a Unlocking);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        lock(&self.0.0).busy = false;
    }
}

impl Unlocking {
    fn turn(&self, now: Instant) -> Option<Turn<'_>> {
        let mut attempts = lock(&self.0);
        if attempts
            .since
            .is_none_or(|since| now.saturating_duration_since(since) >= WINDOW)
        {
            attempts.since = Some(now);
            attempts.failures = 0;
        }
        if attempts.failures >= MOST_FAILURES || attempts.busy {
            return None;
        }
        attempts.busy = true;
        Some(Turn(self))
    }
}

pub(super) fn unlock(app: &App, request: &mut Request<'_>) -> Response {
    match attempt(app, request) {
        Ok(()) => Response::done(),
        Err(error) => error.into(),
    }
}

fn attempt(app: &App, request: &mut Request<'_>) -> Result<(), Error> {
    let password = request
        .body
        .read_all(LARGEST_BODY)
        .ok()
        .and_then(|body| password_of(&body))
        .ok_or_else(|| {
            Error::bad_request("Enter your password.").with_code(error_code::UNLOCK_PASSWORD)
        })?;
    let unavailable = || {
        Error::conflict("Unlock this desktop on the host.")
            .with_code(error_code::UNLOCK_UNAVAILABLE)
    };
    if !app.backend.can_unlock() {
        return Err(unavailable());
    }
    let turn = app.unlock.turn(Instant::now()).ok_or_else(|| {
        Error::new(429, "Too many attempts. Try again in a minute.")
            .with_code(error_code::UNLOCK_LIMITED)
    })?;
    let result = app.backend.unlock(&password);
    match result {
        Ok(()) | Err(UnlockError::Failed) => lock(&app.unlock.0).failures = 0,
        Err(UnlockError::Incorrect) => lock(&app.unlock.0).failures += 1,
        Err(UnlockError::Unavailable) => {}
    }
    drop(turn);
    result.map_err(|error| match error {
        UnlockError::Unavailable => unavailable(),
        UnlockError::Incorrect => Error::new(401, "Incorrect password. Try again.")
            .with_code(error_code::UNLOCK_INCORRECT),
        UnlockError::Failed => {
            Error::new(503, "Could not unlock. Try again.").with_code(error_code::UNLOCK_FAILED)
        }
    })
}

/// The password of exactly `{"password": "..."}`: no other key, valid UTF-8,
/// not empty, no NUL, at most 512 bytes. Parsed by hand so that no copy of it
/// is left in memory.
fn password_of(body: &[u8]) -> Option<Zeroizing<String>> {
    let mut rest = body;
    expect(&mut rest, b'{')?;
    if *string(&mut rest, 8)? != "password" {
        return None;
    }
    expect(&mut rest, b':')?;
    let password = string(&mut rest, LONGEST_PASSWORD)?;
    expect(&mut rest, b'}')?;
    skip_space(&mut rest);
    (rest.is_empty() && !password.is_empty()).then_some(password)
}

fn skip_space(rest: &mut &[u8]) {
    while let [b' ' | b'\t' | b'\r' | b'\n', after @ ..] = *rest {
        *rest = after;
    }
}

fn expect(rest: &mut &[u8], byte: u8) -> Option<()> {
    skip_space(rest);
    let (&first, after) = rest.split_first()?;
    *rest = after;
    (first == byte).then_some(())
}

fn hex4(rest: &mut &[u8]) -> Option<u32> {
    let (digits, after) = rest.split_at_checked(4)?;
    *rest = after;
    digits.iter().try_fold(0, |value, &b| {
        Some(value << 4 | char::from(b).to_digit(16)?)
    })
}

/// A JSON string of at most `longest` bytes without NUL.
fn string(rest: &mut &[u8], longest: usize) -> Option<Zeroizing<String>> {
    expect(rest, b'"')?;
    // Big enough from the start: growing would leave copies behind.
    let mut out = Zeroizing::new(String::with_capacity(longest + 4));
    let next = |rest: &mut &[u8]| {
        let (&byte, after) = rest.split_first()?;
        *rest = after;
        Some(byte)
    };
    loop {
        let byte = next(rest)?;
        let c = match byte {
            b'"' => return Some(out),
            0..0x20 => return None,
            b'\\' => match next(rest)? {
                escape @ (b'"' | b'\\' | b'/') => char::from(escape),
                b'b' => '\u{8}',
                b'f' => '\u{c}',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    let mut code = hex4(rest)?;
                    if (0xd800..0xdc00).contains(&code) {
                        if next(rest)? != b'\\' || next(rest)? != b'u' {
                            return None;
                        }
                        let low = hex4(rest).filter(|low| (0xdc00..0xe000).contains(low))?;
                        code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    }
                    // Refuses a lone low surrogate.
                    char::from_u32(code)?
                }
                _ => return None,
            },
            0x20..0x80 => char::from(byte),
            _ => {
                // A UTF-8 sequence, which `from_utf8` checks.
                let length = match byte {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => return None,
                };
                let mut sequence = Zeroizing::new([byte, 0, 0, 0]);
                for slot in &mut sequence[1..length] {
                    *slot = next(rest)?;
                }
                std::str::from_utf8(&sequence[..length])
                    .ok()?
                    .chars()
                    .next()?
            }
        };
        if c == '\0' || out.len() + c.len_utf8() > longest {
            return None;
        }
        out.push(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: &str) -> Option<String> {
        password_of(body.as_bytes()).map(|password| password.to_string())
    }

    #[test]
    fn accepts_only_the_one_field() {
        assert_eq!(parse(r#"{"password":"s3cret"}"#).as_deref(), Some("s3cret"));
        assert_eq!(
            parse(" { \"pass\\u0077ord\" : \"a\\\"\\\\\\/\\n\\u00e9\\ud83d\\ude00é😀\" } \n")
                .as_deref(),
            Some("a\"\\/\né😀é😀")
        );
        for body in [
            "",
            "{}",
            r#"{"password":""}"#,
            r#"{"password":1}"#,
            r#"{"Password":"a"}"#,
            r#"{"password":"a","user":"b"}"#,
            r#"{"password":"a","password":"b"}"#,
            r#"{"password":"a"}x"#,
            r#"{"password":"a""#,
            r#"["a"]"#,
            r#"{"password":"a\u0000b"}"#,
            r#"{"password":"\ud800"}"#,
            r#"{"password":"\udc00"}"#,
            r#"{"password":"\ud800A"}"#,
            r#"{"password":"\x41"}"#,
            "{\"password\":\"a\nb\"}",
            "{\"password\":\"a\0b\"}",
        ] {
            assert_eq!(parse(body), None, "{body:?}");
        }
        for bytes in [
            &b"\xff"[..],
            b"\xc0\xaf",
            b"\xed\xa0\x80",
            b"\xe2\x82",
            b"\x80",
        ] {
            let body = [br#"{"password":""#, bytes, br#""}"#].concat();
            assert!(password_of(&body).is_none(), "{bytes:?}");
        }
    }

    #[test]
    fn bounds_the_length() {
        let longest = "a".repeat(LONGEST_PASSWORD);
        assert_eq!(
            parse(&format!(r#"{{"password":"{longest}"}}"#)),
            Some(longest.clone())
        );
        assert_eq!(parse(&format!(r#"{{"password":"{longest}a"}}"#)), None);
        let wide = "é".repeat(LONGEST_PASSWORD / 2 + 1);
        assert_eq!(parse(&format!(r#"{{"password":"{wide}"}}"#)), None);
    }

    #[test]
    fn five_failures_a_minute_and_one_at_a_time() {
        let unlocking = Unlocking::default();
        let now = Instant::now();
        let turn = unlocking.turn(now).unwrap();
        assert!(unlocking.turn(now).is_none());
        drop(turn);
        lock(&unlocking.0).failures = MOST_FAILURES;
        assert!(unlocking.turn(now + Duration::from_secs(59)).is_none());
        assert!(unlocking.turn(now + WINDOW).is_some());
    }
}
