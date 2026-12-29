//! Restore tokens: what lets the portal share the screen again without asking.
//!
//! A token is as good as the person's consent, so it is kept readable by its
//! owner only, and a file someone else could have planted is not believed.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use rustix::fs::OFlags;

/// The token of a session that shares the screen and takes input.
pub(crate) const REMOTE_DESKTOP: &str = "portal_restore_token";
/// The token of a session that only shares the screen. The portal does not
/// accept one kind for the other.
pub(crate) const SCREEN_CAST: &str = "portal_screencast_restore_token";

const MAX_TOKEN: usize = 511;

/// Whether `token` looks like one a portal hands out.
pub(crate) fn valid(token: &str) -> bool {
    (1..=MAX_TOKEN).contains(&token.len()) && token.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// The stored token, if there is one that can be trusted.
pub(crate) fn load(dir: &Path, name: &str) -> Option<String> {
    let file = OpenOptions::new()
        .read(true)
        // A link could point anywhere; a pipe would block.
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(dir.join(name))
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.uid() != rustix::process::geteuid().as_raw() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_TOKEN as u64 + 16)
        .read_to_string(&mut text)
        .ok()?;
    let token = text.trim_end_matches(['\n', '\r', ' ']);
    valid(token).then(|| token.to_owned())
}

/// Stores `token`, replacing what was there all at once.
pub(crate) fn save(dir: &Path, name: &str, token: &str) -> std::io::Result<()> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    if !valid(token) {
        return Err(std::io::Error::other("not a restore token"));
    }
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let temporary = dir.join(format!(
        ".{name}.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(token.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temporary, dir.join(name)));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

pub(crate) fn remove(dir: &Path, name: &str) {
    let _ = fs::remove_file(dir.join(name));
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::*;

    /// A fresh directory inside the build's own temporary directory.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "goshview-portal-token-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn keeps_a_token_private_and_reads_it_back() {
        let dir = scratch("keep");
        assert_eq!(load(&dir, REMOTE_DESKTOP), None);
        save(&dir, REMOTE_DESKTOP, "abc-123").unwrap();
        assert_eq!(load(&dir, REMOTE_DESKTOP).as_deref(), Some("abc-123"));
        assert_eq!(load(&dir, SCREEN_CAST), None);
        let mode = fs::metadata(dir.join(REMOTE_DESKTOP))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        save(&dir, REMOTE_DESKTOP, "second").unwrap();
        assert_eq!(load(&dir, REMOTE_DESKTOP).as_deref(), Some("second"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        remove(&dir, REMOTE_DESKTOP);
        assert_eq!(load(&dir, REMOTE_DESKTOP), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_what_is_not_a_token() {
        assert!(valid("a") && valid(&"x".repeat(511)));
        for bad in ["", " ", "a b", "tab\there", "nön-ascii", &"x".repeat(512)] {
            assert!(!valid(bad), "{bad:?}");
        }
        let dir = scratch("bad");
        assert!(save(&dir, REMOTE_DESKTOP, "two words").is_err());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(REMOTE_DESKTOP), "x".repeat(4000)).unwrap();
        assert_eq!(load(&dir, REMOTE_DESKTOP), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn does_not_follow_a_link() {
        let dir = scratch("link");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("real"), "planted").unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join(REMOTE_DESKTOP)).unwrap();
        assert_eq!(load(&dir, REMOTE_DESKTOP), None);
        fs::remove_dir_all(&dir).unwrap();
    }
}
