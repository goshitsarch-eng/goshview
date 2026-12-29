//! The direct network token and other secrets.

use std::io;

use subtle::ConstantTimeEq;

/// Crockford's base 32, which has no I, L, O or U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// The length of a generated token: 30 bits, typed by hand once.
const SHORT: usize = 6;
/// The longest token a configuration may set.
const LONGEST: usize = 63;

pub(crate) fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(bytes)
}

/// `N` random bytes as lowercase hex.
pub(crate) fn random_hex<const N: usize>() -> io::Result<String> {
    Ok(hex(&random_bytes::<N>()?))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| {
            [
                DIGITS[usize::from(byte >> 4)],
                DIGITS[usize::from(byte & 15)],
            ]
        })
        .map(char::from)
        .collect()
}

/// Whether two secrets are equal, in time that depends only on their lengths.
/// An empty secret matches nothing.
pub(crate) fn secret_eq(candidate: &str, expected: &str) -> bool {
    !expected.is_empty() && bool::from(candidate.as_bytes().ct_eq(expected.as_bytes()))
}

/// A name for a file on offer that nobody can guess: 64 hex digits.
pub fn download() -> io::Result<String> {
    random_hex::<32>()
}

/// A new direct network token.
pub fn generate() -> io::Result<String> {
    Ok(random_bytes::<SHORT>()?
        .iter()
        .map(|byte| char::from(ALPHABET[usize::from(byte & 31)]))
        .collect())
}

/// Whether `token` can be a token: it has to survive a cookie and a header.
pub fn is_usable(token: &str) -> bool {
    (1..=LONGEST).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !b";,\"\\".contains(&byte))
}

fn is_short(token: &str) -> bool {
    token.len() == SHORT && token.bytes().all(|byte| ALPHABET.contains(&byte))
}

/// Whether what a person typed is the token. For a generated token, case,
/// spaces and dashes do not matter, and O, I and L read as 0, 1 and 1.
pub fn matches(candidate: &str, expected: &str) -> bool {
    if !is_short(expected) {
        return secret_eq(candidate, expected);
    }
    let normal: String = candidate
        .chars()
        .filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n' | '-'))
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .take(LONGEST + 1)
        .collect();
    normal.len() <= LONGEST && secret_eq(&normal, expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_are_short_and_differ() {
        let first = generate().unwrap();
        let second = generate().unwrap();
        assert!(is_short(&first) && is_short(&second), "{first} {second}");
        assert!(is_usable(&first));
        // Two equal 30 bit tokens in a row would be a one in 10^9 accident.
        assert_ne!(first, second);
    }

    #[test]
    fn typed_tokens_are_forgiven() {
        assert!(matches("ab01cd", "AB01CD"));
        assert!(matches(" AB-O1 CD\n", "AB01CD"));
        assert!(matches("abOlcd", "AB01CD"));
        assert!(matches("abOicd", "AB01CD"));
        assert!(!matches("AB01CE", "AB01CD"));
        assert!(!matches("AB01C", "AB01CD"));
        assert!(!matches("", "AB01CD"));
        assert!(!matches(&"-".repeat(100), "AB01CD"));
        assert!(!matches(&format!("AB01CD{}", "0".repeat(100)), "AB01CD"));
    }

    #[test]
    fn configured_tokens_are_exact() {
        assert!(matches("correct-horse", "correct-horse"));
        assert!(!matches("CORRECT-HORSE", "correct-horse"));
        assert!(!matches("correcthorse", "correct-horse"));
        assert!(!matches("", ""));
    }

    #[test]
    fn unusable_tokens() {
        for token in [
            "",
            "a;b",
            "a b",
            "a\r\nSet-Cookie: x",
            "a,b",
            "é",
            &"a".repeat(64),
        ] {
            assert!(!is_usable(token), "{token:?}");
        }
    }

    #[test]
    fn hex_is_lowercase() {
        assert_eq!(hex(&[0, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(random_hex::<16>().unwrap().len(), 32);
    }
}
