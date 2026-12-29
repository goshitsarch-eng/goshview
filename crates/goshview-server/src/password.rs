//! The password a host may ask of viewers, on top of the tailnet or the direct
//! network token.
//!
//! Only an Argon2id hash of it is kept. A viewer that gives the right password
//! gets a cookie holding a random key, good until the host stops or the
//! password changes.

use std::io;

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};

use crate::token;

/// The most bytes a password may have, which is what the viewer can type.
const LONGEST: usize = 255;

/// The hash to keep for a new password.
pub(crate) fn hash(password: &str) -> io::Result<String> {
    if password.is_empty() || password.len() > LONGEST || password.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a password is 1 to 255 bytes long, without control characters",
        ));
    }
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|error| io::Error::other(error.to_string()))
}

/// Whether `text` is something [`verify`] can check a password against.
pub(crate) fn is_hash(text: &str) -> bool {
    PasswordHash::new(text)
        .is_ok_and(|hash| hash.algorithm.as_str().starts_with("argon2") && hash.hash.is_some())
}

/// A password in force.
#[derive(Clone)]
pub(crate) struct Guard {
    pub hash: String,
    /// What the cookie of someone who gave it holds.
    pub key: String,
}

impl Guard {
    pub fn new(hash: String) -> io::Result<Self> {
        Ok(Self {
            hash,
            key: token::random_hex::<32>()?,
        })
    }

    /// Slow on purpose, so that guessing is too.
    pub fn verify(&self, password: &str) -> bool {
        PasswordHash::new(&self.hash).is_ok_and(|hash| {
            Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_password_passes() {
        let guard = Guard::new(hash("correct horse").unwrap()).unwrap();
        assert!(is_hash(&guard.hash));
        assert!(!guard.hash.contains("correct horse"));
        assert!(guard.verify("correct horse"));
        for wrong in ["", "correct", "Correct horse", "correct horse "] {
            assert!(!guard.verify(wrong), "{wrong:?}");
        }
        // Salted: the same password is kept differently each time.
        assert_ne!(hash("correct horse").unwrap(), guard.hash);
    }

    #[test]
    fn what_cannot_be_typed_is_refused() {
        for bad in [String::new(), "a\nb".to_owned(), "x".repeat(LONGEST + 1)] {
            assert!(hash(&bad).is_err(), "{bad:?}");
        }
        for not_a_hash in ["", "hunter2", "$argon2id$v=19$m=19456,t=2,p=1"] {
            assert!(!is_hash(not_a_hash), "{not_a_hash:?}");
        }
    }
}
