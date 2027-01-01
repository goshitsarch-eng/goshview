//! What a host and a viewer need to know of the desktop they run on.
//!
//! One thing is whether both are looking at the same screen. A viewer that
//! viewed its own would send each key and pointer movement to the host, which
//! would deliver it to the viewer, which would send it again. The other is
//! where files that arrive are put.

use std::path::{Path, PathBuf};

/// Names the desktop session this process belongs to: the same for every process
/// in it, containers included, and different for any other. `None` where that
/// cannot be told.
#[cfg(target_os = "linux")]
pub fn session() -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    let boot = std::fs::read("/proc/sys/kernel/random/boot_id").ok()?;
    let runtime = std::fs::metadata(std::env::var_os("XDG_RUNTIME_DIR")?).ok()?;
    let parts = [
        &boot[..],
        &runtime.dev().to_le_bytes(),
        &runtime.ino().to_le_bytes(),
    ];
    // FNV-1a: host and viewer may be different builds, so the hash must be one
    // that stays the same. It only hides the boot id, which needs no more.
    let hash = parts
        .into_iter()
        .flatten()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    Some(format!("{hash:016x}"))
}

#[cfg(not(target_os = "linux"))]
pub fn session() -> Option<String> {
    None
}

/// A folder of whoever runs this, for files that arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserFolder {
    Downloads,
    Desktop,
}

/// Where that folder is: where the desktop says, or else under its usual
/// name in the home folder.
pub fn user_folder(which: UserFolder) -> PathBuf {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let home = absolute("HOME")
        .or_else(|| absolute("USERPROFILE"))
        .unwrap_or_default();
    let (key, usual) = match which {
        UserFolder::Downloads => ("XDG_DOWNLOAD_DIR", "Downloads"),
        UserFolder::Desktop => ("XDG_DESKTOP_DIR", "Desktop"),
    };
    let config = absolute("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
    absolute(key)
        .or_else(|| named_folder(&config.join("user-dirs.dirs"), &home, key))
        .unwrap_or_else(|| home.join(usual))
}

/// The folder a desktop's `user-dirs.dirs` gives the name `key`.
fn named_folder(file: &Path, home: &Path, key: &str) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    text.lines().find_map(|line| {
        let (name, value) = line.trim().split_once('=')?;
        let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
        let path = match value.strip_prefix("$HOME/") {
            Some(below) => home.join(below),
            None => PathBuf::from(value),
        };
        (name.trim() == key && path.is_absolute()).then_some(path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folders_a_desktop_names_are_read() {
        let folder = std::env::temp_dir().join(format!("goshview-dirs-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("user-dirs.dirs");
        let home = folder.join("home");
        let desk = folder.join("desk");
        std::fs::write(
            &file,
            format!(
                "# comment\nXDG_DOWNLOAD_DIR=\"$HOME/Téléchargements\"\n\
                 XDG_DESKTOP_DIR=\"{0}\"\nXDG_MUSIC_DIR=\"relative\"\nXDG_BAD={0}\n",
                desk.display()
            ),
        )
        .unwrap();
        let named = |key| named_folder(&file, &home, key);
        assert_eq!(
            named("XDG_DOWNLOAD_DIR"),
            Some(home.join("Téléchargements"))
        );
        assert_eq!(named("XDG_DESKTOP_DIR"), Some(desk));
        assert_eq!(named("XDG_MUSIC_DIR"), None);
        assert_eq!(named("XDG_BAD"), None);
        assert_eq!(
            named_folder(&folder.join("none"), &home, "XDG_DESKTOP_DIR"),
            None
        );
        std::fs::remove_dir_all(&folder).unwrap();
        // Whatever this computer says, it is somewhere definite.
        assert!(
            user_folder(UserFolder::Downloads).is_absolute() || std::env::var_os("HOME").is_none()
        );
    }
}
