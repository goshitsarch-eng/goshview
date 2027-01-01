//! What the viewer remembers between runs: the hosts it has used and a name for
//! itself.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const REMEMBERED: usize = 8;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recent {
    pub address: String,
    /// The direct network token, if the host wanted one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Identifies this viewer to hosts, which drop other viewers' sessions when
    /// a new one arrives.
    pub client_id: String,
    pub recent: Vec<Recent>,
    /// The passwords of hosts that ask for one, by address. Kept apart from
    /// the recent hosts, which are forgotten when there are many.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub passwords: BTreeMap<String, String>,
    /// Addresses with a password saved to type there. The passwords themselves
    /// are in the system's keyring, not in this file.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub logins: BTreeSet<String>,
    /// The host's sound is not wanted.
    pub muted: bool,
}

/// Where the file is kept.
pub fn path() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let base = if cfg!(windows) {
        set("APPDATA").map(PathBuf::from)
    } else {
        set("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| set("HOME").map(|home| Path::new(&home).join(".config")))
    };
    Some(base?.join("goshview").join("viewer.json"))
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    // Without randomness the id is empty and hosts treat us as anonymous.
    if getrandom::fill(&mut bytes).is_err() {
        return String::new();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Config {
    /// An unreadable or damaged file is the same as none.
    pub fn load(path: Option<&Path>) -> Self {
        let mut config: Self = path
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if config.client_id.is_empty() {
            config.client_id = random_id();
        }
        config
    }

    /// Puts a host first in the list.
    pub fn remember(&mut self, recent: Recent) {
        self.recent.retain(|r| r.address != recent.address);
        self.recent.insert(0, recent);
        self.recent.truncate(REMEMBERED);
    }

    /// Writes the file so that only its owner can read it: it holds tokens and
    /// passwords.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let dir = path
            .parent()
            .ok_or_else(|| io::Error::other("no directory"))?;
        fs::create_dir_all(dir)?;
        let temporary = path.with_extension("new");
        // Left over from an interrupted save, with who knows what permissions.
        let _ = fs::remove_file(&temporary);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        let save = || {
            file.write_all(&serde_json::to_vec_pretty(self)?)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, path)
        };
        save().inspect_err(|_| {
            let _ = fs::remove_file(&temporary);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_file_from_before_passwords() {
        let old = r#"{"client_id":"abc","recent":[{"address":"desk","token":"AB12CD"}]}"#;
        let config: Config = serde_json::from_str(old).unwrap();
        assert_eq!(config.recent[0].token.as_deref(), Some("AB12CD"));
        assert!(config.passwords.is_empty());
        // And writes none where there is none.
        assert!(
            !serde_json::to_string(&config)
                .unwrap()
                .contains("passwords")
        );
    }

    #[test]
    fn remembers_hosts_privately() {
        let dir = std::env::temp_dir().join(format!("goshview-config-{}", std::process::id()));
        let file = dir.join("goshview").join("viewer.json");
        let mut config = Config::load(Some(&file));
        assert_eq!(config.client_id.len(), 32);
        for n in 0..10 {
            config.remember(Recent {
                address: format!("host{n}"),
                token: None,
            });
        }
        config.remember(Recent {
            address: "host5".into(),
            token: Some("AB12CD".into()),
        });
        config
            .passwords
            .insert("host0".into(), "correct horse".into());
        assert_eq!(config.recent.len(), REMEMBERED);
        assert_eq!(config.recent[0].address, "host5");
        config.save(&file).unwrap();
        config.save(&file).unwrap();
        assert_eq!(Config::load(Some(&file)), config);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
