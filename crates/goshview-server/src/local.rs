//! What a program on this computer asks of the host running on it: the settings
//! window and the command line. It proves itself with the key in the settings
//! directory, which only this user can read.

use std::fmt;
use std::time::Duration;

use goshview_proto::api;
use serde::de::DeserializeOwned;

use crate::settings::Settings;
use crate::wake_from_here;

const TIMEOUT: Duration = Duration::from_secs(5);
/// Waking through another host takes a while.
const WAKE_TIMEOUT: Duration = Duration::from_secs(20);
const LARGEST_ANSWER: u64 = 4 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trouble {
    /// No host answers.
    NotRunning,
    /// One runs in direct mode, which takes no orders from programs.
    DirectMode,
    /// Something that does not know our key has the port, such as TailRemote's
    /// host, so ours cannot be running.
    OtherHost(u16),
    Failed(String),
}

impl fmt::Display for Trouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("the host is not running"),
            Self::DirectMode => f.write_str("the host runs in direct mode (--direct)"),
            Self::OtherHost(port) => write!(
                f,
                "another host, perhaps TailRemote's, is using port {port}"
            ),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

impl Trouble {
    /// No host of ours is there to ask.
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::NotRunning | Self::OtherHost(_))
    }
}

impl std::error::Error for Trouble {}

pub struct Local {
    settings: Settings,
}

impl Local {
    pub fn new(settings: Settings) -> Self {
        Self { settings }
    }

    pub fn status(&self) -> Result<api::Status, Trouble> {
        self.send("GET", "/api/status", None, TIMEOUT)
    }

    pub fn set_direct(&self, request: api::DirectRequest) -> Result<api::DirectStatus, Trouble> {
        self.send("POST", "/api/direct", Some(to_json(&request)?), TIMEOUT)
    }

    /// Wakes a computer that was seen before, by way of the host here if it
    /// can be asked, else from this program.
    pub fn wake(&self, query: &str, broadcast: Option<&str>) -> Result<api::WakeResponse, Trouble> {
        let request = api::WakeRequest {
            peer: Some(query.to_owned()),
            mac: None,
            broadcast: broadcast.map(str::to_owned),
        };
        match self.send("POST", "/api/wake", Some(to_json(&request)?), WAKE_TIMEOUT) {
            Err(trouble) if trouble.is_absent() || trouble == Trouble::DirectMode => {
                wake_from_here(&self.settings, query, broadcast)
                    .map_err(|error| Trouble::Failed(error.message))
            }
            answer => answer,
        }
    }

    fn send<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<T, Trouble> {
        let port = self.settings.local_port().unwrap_or(api::DEFAULT_PORT);
        let url = format!("http://127.0.0.1:{port}{path}");
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(timeout))
            .build()
            .into();
        // Without it the host takes us for a stranger and says why.
        let key = self.settings.local_key().unwrap_or_default();
        let result = match method {
            "GET" => agent.get(&url).header(api::LOCAL_KEY_HEADER, &key).call(),
            _ => agent
                .post(&url)
                .header(api::LOCAL_KEY_HEADER, &key)
                .header("Content-Type", "application/json")
                .send(body.unwrap_or_default()),
        };
        let mut response = result.map_err(|error| match error {
            ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
                Trouble::NotRunning
            }
            error => Trouble::Failed(format!("the host did not answer: {error}")),
        })?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .with_config()
            .limit(LARGEST_ANSWER)
            .read_to_vec()
            .map_err(|error| Trouble::Failed(error.to_string()))?;
        let unreadable =
            |error: serde_json::Error| Trouble::Failed(format!("unreadable answer: {error}"));
        if status == 200 {
            return serde_json::from_slice(&body).map_err(unreadable);
        }
        let refusal: api::ErrorBody = serde_json::from_slice(&body).unwrap_or_default();
        Err(match refusal.auth_required {
            true => Trouble::DirectMode,
            // What a host says to whoever it does not know.
            false if status == 403 && refusal.error == "Private connection required." => {
                Trouble::OtherHost(port)
            }
            false if refusal.error.is_empty() => {
                Trouble::Failed(format!("the host answered {status}"))
            }
            false => Trouble::Failed(refusal.error),
        })
    }
}

fn to_json(body: &impl serde::Serialize) -> Result<Vec<u8>, Trouble> {
    serde_json::to_vec(body).map_err(|error| Trouble::Failed(error.to_string()))
}
