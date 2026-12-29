//! What the window asks of this computer and the network. Everything here
//! blocks, so it is only called off the interface's thread. Tests answer in
//! its place.

use std::thread;
use std::time::Duration;

use goshview_client::discover::{self, Machines, Unavailable};
use goshview_proto::api;
use goshview_server::local::{Local, Trouble};
use goshview_server::service::Service;
use goshview_server::settings::default_dir;
use goshview_server::{Settings, direct_urls};

use crate::connect::{self, Connected, Dial, Failure};

pub const LOGS: &str = "journalctl --user -u goshview-host";

/// What was found out about this computer's host.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub host: Result<api::Status, Trouble>,
    /// The background service is active.
    pub service: bool,
    pub at_login: bool,
    pub password: Result<bool, String>,
    /// Where viewers on the local network would go.
    pub direct_urls: Vec<String>,
}

pub trait System: Send + Sync + 'static {
    /// Who on the tailnet shares their screen.
    fn machines(&self) -> Result<Machines, Unavailable>;
    /// The other computers this computer's host knows, asleep ones too.
    fn around(&self) -> Vec<api::Peer>;
    fn snapshot(&self) -> Snapshot;
    fn start_sharing(&self) -> Result<(), String>;
    fn stop_sharing(&self) -> Result<(), String>;
    fn set_at_login(&self, on: bool) -> Result<(), String>;
    fn set_direct(&self, request: api::DirectRequest) -> Result<(), String>;
    fn set_password(&self, password: &str) -> Result<(), String>;
    fn clear_password(&self) -> Result<(), String>;
    /// The password saved to type on the computer at `origin`.
    fn login(&self, origin: &str) -> Result<Option<String>, String>;
    fn keep_login(&self, origin: &str, password: &str) -> Result<(), String>;
    fn forget_login(&self, origin: &str) -> Result<(), String>;
    /// Wakes a sleeping computer, and says which way the packet went.
    fn wake(&self, id: &str) -> Result<String, String>;
    fn dial(&self, request: Dial) -> Result<Box<Connected>, Failure>;
    /// Whether the window system can be asked for physical keys.
    fn raw_keys(&self) -> bool;
}

/// The real computer.
pub struct Real;

fn settings() -> Settings {
    Settings::new(default_dir())
}

fn local() -> Local {
    Local::new(settings())
}

/// Where the keyring keeps the password for the computer at `origin`: the
/// Secret Service on Linux, the Keychain on macOS, the Credential Manager on
/// Windows.
fn keyring_entry(origin: &str) -> Result<keyring::v1::Entry, String> {
    keyring::v1::Entry::new("goshview", origin).map_err(keyring_error)
}

/// A refusal of the keyring, in words for its owner.
fn keyring_error(error: keyring::v1::Error) -> String {
    match error {
        // The library looks once, when first asked.
        keyring::v1::Error::NoDefaultStore => {
            "no keyring is running. Start one, then reopen goshview.".into()
        }
        error => error.to_string(),
    }
}

impl System for Real {
    fn machines(&self) -> Result<Machines, Unavailable> {
        discover::machines()
    }

    fn around(&self) -> Vec<api::Peer> {
        goshview_server::look_around(&settings())
    }

    fn snapshot(&self) -> Snapshot {
        let service = Service::system();
        let host = local().status();
        let direct_urls = host
            .as_ref()
            .ok()
            .and_then(|status| status.direct.as_ref())
            .filter(|direct| direct.enabled)
            .map(|direct| direct_urls(direct.port, (!direct.open).then_some(&direct.token)))
            .unwrap_or_default();
        Snapshot {
            host,
            service: service.is_running(),
            at_login: service.starts_at_login(),
            password: settings()
                .password_hash()
                .map(|hash| hash.is_some())
                .map_err(|error| error.to_string()),
            direct_urls,
        }
    }

    fn start_sharing(&self) -> Result<(), String> {
        Service::system()
            .start()
            .map_err(|error| error.to_string())?;
        let local = local();
        for _ in 0..40 {
            thread::sleep(Duration::from_millis(250));
            if local.status().is_ok() {
                return Ok(());
            }
        }
        Err(format!("The host did not start. See: {LOGS}"))
    }

    fn stop_sharing(&self) -> Result<(), String> {
        Service::system()
            .stop()
            .map_err(|error| error.to_string())?;
        thread::sleep(Duration::from_millis(500));
        Ok(())
    }

    fn set_at_login(&self, on: bool) -> Result<(), String> {
        Service::system()
            .set_starts_at_login(on)
            .map_err(|error| error.to_string())
    }

    fn set_direct(&self, request: api::DirectRequest) -> Result<(), String> {
        local()
            .set_direct(request)
            .map(drop)
            .map_err(|why| why.to_string())
    }

    fn set_password(&self, password: &str) -> Result<(), String> {
        settings()
            .set_password(password)
            .map_err(|error| error.to_string())
    }

    fn clear_password(&self) -> Result<(), String> {
        settings()
            .clear_password()
            .map_err(|error| error.to_string())
    }

    fn login(&self, origin: &str) -> Result<Option<String>, String> {
        match keyring_entry(origin)?.get_password() {
            Ok(password) => Ok(Some(password)),
            Err(keyring::v1::Error::NoEntry) => Ok(None),
            Err(error) => Err(keyring_error(error)),
        }
    }

    fn keep_login(&self, origin: &str, password: &str) -> Result<(), String> {
        keyring_entry(origin)?
            .set_password(password)
            .map_err(keyring_error)
    }

    fn forget_login(&self, origin: &str) -> Result<(), String> {
        match keyring_entry(origin)?.delete_credential() {
            Ok(()) | Err(keyring::v1::Error::NoEntry) => Ok(()),
            Err(error) => Err(keyring_error(error)),
        }
    }

    fn wake(&self, id: &str) -> Result<String, String> {
        local()
            .wake(id, None)
            .map(|sent| sent.via)
            .map_err(|why| why.to_string())
    }

    fn dial(&self, request: Dial) -> Result<Box<Connected>, Failure> {
        connect::dial(request)
    }

    fn raw_keys(&self) -> bool {
        true
    }
}
