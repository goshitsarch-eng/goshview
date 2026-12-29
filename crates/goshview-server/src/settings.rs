//! What the host keeps between runs: `settings.json`, `local.key` and, if one
//! is set, the hash of its `password` in the settings directory, private to the
//! user.
//!
//! Programs on the host, such as a command line tool, use [`Settings`] to read
//! the local key and the saved direct network settings.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::wol::{self, Remembered};
use crate::{password, token};

const FILE: &str = "settings.json";
const LOCAL_KEY: &str = "local.key";
const PASSWORD: &str = "password";
const LOCAL_PORT: &str = "local.port";
/// The network cards of hosts seen before, as TailRemote keeps them.
const WAKE_CACHE: &str = "peer-wol-cache.json";
const LARGEST_CACHE: u64 = 512 * 1024;
const LOCAL_KEY_DIGITS: usize = 64;
const LARGEST: u64 = 64 * 1024;

/// `$XDG_CONFIG_HOME/goshview`, else `~/.config/goshview`; on Windows,
/// `%APPDATA%\goshview`. A relative fallback if there is no home directory.
pub fn default_dir() -> PathBuf {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let base = if cfg!(windows) {
        set("APPDATA").map(PathBuf::from)
    } else {
        set("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| set("HOME").map(|home| Path::new(&home).join(".config")))
    };
    base.unwrap_or_else(|| PathBuf::from(".")).join("goshview")
}

/// Whether the direct network listener may use `port` on a host whose main
/// listener is on `host_port`.
pub fn valid_direct_port(port: u64, host_port: u16) -> Option<u16> {
    let port = u16::try_from(port).ok()?;
    (port >= 1024
        && port != goshview_proto::api::DEFAULT_HTTPS_PORT
        && port != 17581
        && (host_port == 0 || port != host_port))
        .then_some(port)
}

pub(crate) fn is_device_id(id: &str) -> bool {
    (16..64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A JSON number as a whole number, `1024.0` included.
pub(crate) fn whole(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.fract() == 0.0 && (0.0..=u64::from(u32::MAX) as f64).contains(n))
            .map(|n| n as u64)
    })
}

/// The saved direct network settings. `None` was never saved.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DirectSettings {
    pub enabled: Option<bool>,
    pub port: Option<u16>,
    pub token: Option<String>,
    pub open: Option<bool>,
}

impl std::fmt::Debug for DirectSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DirectSettings")
            .field("enabled", &self.enabled)
            .field("port", &self.port)
            .field("open", &self.open)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    dir: PathBuf,
}

impl Settings {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn direct(&self) -> DirectSettings {
        let root = self.read();
        let Some(direct) = root.get("directNetwork") else {
            return DirectSettings::default();
        };
        DirectSettings {
            enabled: direct.get("enabled").and_then(Value::as_bool),
            port: direct
                .get("port")
                .and_then(whole)
                .and_then(|port| valid_direct_port(port, 0)),
            token: direct
                .get("token")
                .and_then(Value::as_str)
                .filter(|token| token::is_usable(token))
                .map(str::to_owned),
            open: direct.get("open").and_then(Value::as_bool),
        }
    }

    pub fn save_direct(&self, enabled: bool, port: u16, token: &str, open: bool) -> io::Result<()> {
        self.update(|root| {
            let mut direct = json!({ "enabled": enabled, "port": port, "token": token });
            // Absent unless chosen, so that nothing is open by omission.
            if open {
                direct["open"] = true.into();
            }
            root.insert("directNetwork".to_owned(), direct);
        })
    }

    /// The hash of the password viewers must give, `None` if none is set.
    /// Unlike the other settings, one that is there but cannot be trusted is an
    /// error: taking it for no password would let everyone in.
    pub fn password_hash(&self) -> io::Result<Option<String>> {
        let path = self.dir.join(PASSWORD);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        check_dir(&self.dir, false)?;
        let file = open_owned(&path)?;
        make_private(&file)?;
        let mut text = String::new();
        file.take(1024).read_to_string(&mut text)?;
        let hash = text.trim_end();
        if !password::is_hash(hash) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a password hash",
            ));
        }
        Ok(Some(hash.to_owned()))
    }

    /// Has viewers give `password` from now on. A running host takes it up
    /// within a second.
    pub fn set_password(&self, password: &str) -> io::Result<()> {
        let hash = password::hash(password)?;
        let _lock = self.lock(PASSWORD)?;
        write_atomically(&self.dir.join(PASSWORD), format!("{hash}\n").as_bytes())
    }

    /// Stops asking viewers for a password.
    pub fn clear_password(&self) -> io::Result<()> {
        let _lock = self.lock(PASSWORD)?;
        match fs::remove_file(self.dir.join(PASSWORD)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// The hosts that could be woken, the latest seen first.
    pub(crate) fn remembered(&self) -> Vec<Remembered> {
        let read = || -> Option<Vec<Remembered>> {
            check_dir(&self.dir, false).ok()?;
            let file = open_owned(&self.dir.join(WAKE_CACHE)).ok()?;
            make_private(&file).ok()?;
            let mut text = Vec::new();
            file.take(LARGEST_CACHE).read_to_end(&mut text).ok()?;
            serde_json::from_slice(&text).ok()
        };
        read()
            .unwrap_or_default()
            .into_iter()
            .filter_map(Remembered::usable)
            .collect()
    }

    /// Notes what `seen` hosts have to be woken by.
    pub(crate) fn remember(&self, seen: Vec<Remembered>) -> io::Result<()> {
        if seen.is_empty() {
            return Ok(());
        }
        let _lock = self.lock(WAKE_CACHE)?;
        let mut hosts = self.remembered();
        for host in seen.into_iter().filter_map(Remembered::usable) {
            hosts.retain(|old| {
                !(old.id == host.id && !host.id.is_empty()
                    || old.dns == host.dns && !host.dns.is_empty())
            });
            hosts.insert(0, host);
        }
        hosts.truncate(wol::MOST_REMEMBERED);
        write_atomically(&self.dir.join(WAKE_CACHE), &serde_json::to_vec(&hosts)?)
    }

    /// Which way of sharing the user last looked at.
    pub fn share_tab_is_direct(&self) -> bool {
        self.read().get("shareTab").and_then(Value::as_str) == Some("direct")
    }

    pub fn save_share_tab_is_direct(&self, direct: bool) -> io::Result<()> {
        self.update(|root| {
            let tab = if direct { "direct" } else { "tailscale" };
            root.insert("shareTab".to_owned(), tab.into());
        })
    }

    /// The host's lasting identity, made on first use.
    pub fn device_id(&self) -> io::Result<String> {
        let new = token::random_hex::<16>()?;
        let mut id = String::new();
        self.update(|root| {
            match root.get("deviceId").and_then(Value::as_str) {
                Some(saved) if is_device_id(saved) => id = saved.to_owned(),
                _ => {
                    id = new;
                    root.insert("deviceId".to_owned(), id.clone().into());
                }
            };
        })?;
        Ok(id)
    }

    /// The key that lets a program on the host make local requests, if a server
    /// is running or did not stop cleanly.
    pub fn local_key(&self) -> Option<String> {
        check_dir(&self.dir, false).ok()?;
        let file = open_owned(&self.dir.join(LOCAL_KEY)).ok()?;
        let metadata = file.metadata().ok()?;
        if !is_private(&metadata) || !(1..=256).contains(&metadata.len()) {
            return None;
        }
        let mut text = String::new();
        file.take(257).read_to_string(&mut text).ok()?;
        let key = text.trim_end_matches(['\n', '\r', ' ', '\t']);
        is_local_key(key).then(|| key.to_owned())
    }

    /// The port a host last said it listens on.
    pub fn local_port(&self) -> Option<u16> {
        check_dir(&self.dir, false).ok()?;
        let file = open_owned(&self.dir.join(LOCAL_PORT)).ok()?;
        let mut text = String::new();
        file.take(16).read_to_string(&mut text).ok()?;
        text.trim().parse().ok().filter(|port| *port > 0)
    }

    pub(crate) fn write_local_port(&self, port: u16) -> io::Result<()> {
        let _lock = self.lock(LOCAL_PORT)?;
        write_atomically(&self.dir.join(LOCAL_PORT), format!("{port}\n").as_bytes())
    }

    pub(crate) fn write_local_key(&self, key: &str) -> io::Result<()> {
        if !is_local_key(key) {
            return Err(io::Error::other("not a local key"));
        }
        let _lock = self.lock(LOCAL_KEY)?;
        write_atomically(&self.dir.join(LOCAL_KEY), format!("{key}\n").as_bytes())
    }

    /// Removes the local key if it still is `expected`, so that a stopping
    /// server does not take another's key with it.
    pub(crate) fn remove_local_key(&self, expected: &str) {
        let Ok(_lock) = self.lock(LOCAL_KEY) else {
            return;
        };
        if self
            .local_key()
            .is_some_and(|key| token::secret_eq(&key, expected))
        {
            let _ = fs::remove_file(self.dir.join(LOCAL_KEY));
        }
    }

    /// The settings, empty if there are none that can be trusted.
    fn read(&self) -> Map<String, Value> {
        let read = || -> Option<Map<String, Value>> {
            check_dir(&self.dir, false).ok()?;
            let file = open_owned(&self.dir.join(FILE)).ok()?;
            make_private(&file).ok()?;
            let mut text = Vec::new();
            file.take(LARGEST).read_to_end(&mut text).ok()?;
            serde_json::from_slice(&text).ok()
        };
        read().unwrap_or_default()
    }

    /// Changes the settings, keeping what `change` leaves alone.
    fn update(&self, change: impl FnOnce(&mut Map<String, Value>)) -> io::Result<()> {
        let _lock = self.lock(FILE)?;
        let mut root = self.read();
        let before = root.clone();
        change(&mut root);
        if root.get("shareTab").and_then(Value::as_str).is_none() {
            root.insert("shareTab".to_owned(), "tailscale".into());
        }
        if root == before {
            return Ok(());
        }
        write_atomically(&self.dir.join(FILE), &serde_json::to_vec(&root)?)
    }

    /// Locks a file of the settings directory against other processes until
    /// the result is dropped.
    fn lock(&self, name: &str) -> io::Result<File> {
        check_dir(&self.dir, true)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        let file = private(&mut options).open(self.dir.join(format!("{name}.lock")))?;
        check_owned(&file)?;
        make_private(&file)?;
        file.lock()?;
        Ok(file)
    }
}

fn is_local_key(key: &str) -> bool {
    key.len() == LOCAL_KEY_DIGITS && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn write_atomically(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        token::random_hex::<8>()?
    ));
    let temporary = PathBuf::from(name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = private(&mut options).open(&temporary)?;
    let written = make_private(&file)
        .and_then(|()| file.write_all(contents))
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            drop(file);
            fs::rename(&temporary, path)
        });
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Opens a file of the user's own for reading, never through a symbolic link.
fn open_owned(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    let file = private(&mut options).open(path)?;
    check_owned(&file)?;
    Ok(file)
}

// Windows keeps the profile directory private with inherited access control
// lists, so there is nothing to set or check there.
#[cfg(not(unix))]
mod platform {
    use super::*;

    pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
        options
    }

    pub fn check_dir(dir: &Path, create: bool) -> io::Result<()> {
        if create {
            fs::create_dir_all(dir)?;
        }
        if !dir.is_dir() {
            return Err(io::Error::other("not a directory"));
        }
        Ok(())
    }

    pub fn check_owned(file: &File) -> io::Result<()> {
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(())
    }

    pub fn make_private(_: &File) -> io::Result<()> {
        Ok(())
    }

    pub fn is_private(_: &fs::Metadata) -> bool {
        true
    }
}

#[cfg(unix)]
mod platform {
    use std::fs::{DirBuilder, Permissions};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

    use rustix::fs::OFlags;

    use super::*;

    fn euid() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
        // NONBLOCK so that a pipe put in a file's place cannot hang the host.
        options
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
    }

    /// The directory must be the user's own, which is then closed to others,
    /// or a sticky directory of root's such as `/tmp`.
    pub fn check_dir(dir: &Path, create: bool) -> io::Result<()> {
        if create {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let metadata = fs::symlink_metadata(dir)?;
        if !metadata.is_dir() {
            return Err(io::Error::other("settings directory is not a directory"));
        }
        if metadata.uid() == euid() {
            if metadata.mode() & 0o777 != 0o700 {
                fs::set_permissions(dir, Permissions::from_mode(0o700))?;
            }
        } else if metadata.uid() != 0 || metadata.mode() & 0o1000 == 0 {
            return Err(io::Error::other("settings directory is someone else's"));
        }
        Ok(())
    }

    pub fn check_owned(file: &File) -> io::Result<()> {
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.uid() != euid() {
            return Err(io::Error::other("not a regular file of this user"));
        }
        Ok(())
    }

    pub fn make_private(file: &File) -> io::Result<()> {
        if file.metadata()?.mode() & 0o777 != 0o600 {
            file.set_permissions(Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    pub fn is_private(metadata: &fs::Metadata) -> bool {
        metadata.mode() & 0o077 == 0
    }
}

use platform::{check_dir, check_owned, is_private, make_private, private};

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    /// A directory of its own, removed when dropped.
    pub struct Scratch(pub PathBuf);

    impl Scratch {
        pub fn new() -> Self {
            let name = format!("goshview-settings-{}", token::random_hex::<8>().unwrap());
            let dir = std::env::temp_dir().join(name);
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn local_key_is_private_and_checked() {
        let scratch = Scratch::new();
        let settings = Settings::new(scratch.0.join("config/goshview"));
        assert_eq!(settings.local_key(), None);
        settings.write_local_key(KEY).unwrap();
        let file = scratch.0.join("config/goshview").join(LOCAL_KEY);
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
        assert_eq!(fs::read_to_string(&file).unwrap(), format!("{KEY}\n"));
        assert_eq!(settings.local_key().as_deref(), Some(KEY));

        // Readable by others: not to be trusted.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(settings.local_key(), None);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        for bad in [
            "",
            "abc",
            &KEY.to_uppercase(),
            &format!("{KEY}0"),
            &"x".repeat(300),
        ] {
            fs::write(&file, bad).unwrap();
            assert_eq!(settings.local_key(), None, "{bad:?}");
        }
        assert!(settings.write_local_key("abc").is_err());

        // A symbolic link is not followed, even to a good key.
        let elsewhere = scratch.0.join("elsewhere");
        fs::write(&elsewhere, KEY).unwrap();
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&file).unwrap();
        symlink(&elsewhere, &file).unwrap();
        assert_eq!(settings.local_key(), None);
    }

    #[test]
    fn only_the_matching_local_key_is_removed() {
        let scratch = Scratch::new();
        let settings = Settings::new(&scratch.0);
        settings.write_local_key(KEY).unwrap();
        settings.remove_local_key(&KEY.replace('0', "1"));
        assert_eq!(settings.local_key().as_deref(), Some(KEY));
        settings.remove_local_key(KEY);
        assert_eq!(settings.local_key(), None);
        assert!(!scratch.0.join(LOCAL_KEY).exists());
    }

    #[test]
    fn saving_keeps_other_settings() {
        let scratch = Scratch::new();
        let settings = Settings::new(&scratch.0);
        assert_eq!(settings.direct(), DirectSettings::default());
        fs::write(
            scratch.0.join(FILE),
            r#"{"other":[1,2],"shareTab":"direct"}"#,
        )
        .unwrap();
        let id = settings.device_id().unwrap();
        assert_eq!(id.len(), 32);
        settings.save_direct(true, 8000, "AB01CD", false).unwrap();
        assert_eq!(settings.device_id().unwrap(), id);
        assert!(settings.share_tab_is_direct());
        assert_eq!(
            settings.direct(),
            DirectSettings {
                enabled: Some(true),
                port: Some(8000),
                token: Some("AB01CD".to_owned()),
                open: None,
            }
        );
        settings.save_direct(true, 8000, "AB01CD", true).unwrap();
        assert_eq!(settings.direct().open, Some(true));
        settings.save_direct(true, 8000, "AB01CD", false).unwrap();
        assert_eq!(settings.direct().open, None);
        assert_eq!(settings.read().get("other"), Some(&json!([1, 2])));
        assert_eq!(mode(&scratch.0.join(FILE)), 0o600);
        settings.save_share_tab_is_direct(false).unwrap();
        assert!(!settings.share_tab_is_direct());
        assert_eq!(settings.direct().port, Some(8000));
        // No temporary files stay behind.
        assert!(fs::read_dir(&scratch.0).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
    }

    #[test]
    fn unusable_settings_are_ignored() {
        let scratch = Scratch::new();
        let settings = Settings::new(&scratch.0);
        let file = scratch.0.join(FILE);
        for text in ["", "[]", "{", "null"] {
            fs::write(&file, text).unwrap();
            assert_eq!(settings.direct(), DirectSettings::default(), "{text:?}");
        }
        fs::write(
            &file,
            r#"{"directNetwork":{"enabled":1,"port":7443,"token":"a;b"}}"#,
        )
        .unwrap();
        assert_eq!(settings.direct(), DirectSettings::default());
        fs::write(&file, r#"{"directNetwork":{"port":8000.0}}"#).unwrap();
        assert_eq!(settings.direct().port, Some(8000));
        fs::remove_file(&file).unwrap();
        let elsewhere = scratch.0.join("elsewhere");
        fs::write(&elsewhere, r#"{"directNetwork":{"enabled":true}}"#).unwrap();
        symlink(&elsewhere, &file).unwrap();
        assert_eq!(settings.direct(), DirectSettings::default());
    }

    #[test]
    fn a_symbolic_link_is_no_settings_directory() {
        let scratch = Scratch::new();
        let real = scratch.0.join("real");
        fs::create_dir(&real).unwrap();
        let link = scratch.0.join("link");
        symlink(&real, &link).unwrap();
        assert!(
            Settings::new(&link)
                .save_direct(true, 8000, "AB01CD", false)
                .is_err()
        );
        assert!(Settings::new(&link).write_local_key(KEY).is_err());
    }

    #[test]
    fn direct_ports() {
        for port in [0, 80, 1023, 7443, 17581, 65536, 7442] {
            assert_eq!(valid_direct_port(port, 7442), None, "{port}");
        }
        for port in [1024, 7444, 65535] {
            assert_eq!(valid_direct_port(port, 7442), Some(port as u16));
        }
    }
}
