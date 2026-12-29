//! A host's HTTP API.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use goshview_proto::api;
use serde::Serialize;
use serde::de::DeserializeOwned;
use ureq::http::Response;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body};

use crate::{Address, Error};

const TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// The longest answer read.
const LARGEST_ANSWER: u64 = 4 << 20;

/// One host, and the sign-in that admits us to it. Every method blocks.
pub struct Host {
    address: Address,
    agent: Agent,
    /// The `Cookie` header of the direct network.
    cookie: Mutex<Option<String>>,
}

enum Method {
    Get,
    Post,
    Delete,
}

impl Host {
    pub fn new(address: Address) -> Self {
        let tls = TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        let agent: Agent = Agent::config_builder()
            .tls_config(tls)
            // A redirect could carry the token or clipboard somewhere else.
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(false)
            .timeout_global(Some(TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .build()
            .into();
        Self {
            address,
            agent,
            cookie: Mutex::default(),
        }
    }

    pub fn address(&self) -> &Address {
        &self.address
    }

    /// Signs in with the token the address carried, if any, and fetches the
    /// host's status.
    pub fn connect(&self) -> Result<api::Status, Error> {
        if let Some(token) = &self.address.token {
            self.sign_in(token)?;
        }
        self.status()
    }

    /// Exchanges a direct network token for the cookie that later requests
    /// carry.
    pub fn sign_in(&self, token: &str) -> Result<(), Error> {
        let request = api::AuthRequest {
            token: token.to_owned(),
        };
        let response = self.send(Method::Post, "/api/auth", Some(to_json(&request)?))?;
        let prefix = format!("{}=", api::AUTH_COOKIE);
        let cookie = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|value| value.split(';').next())
            .find(|pair| pair.strip_prefix(&prefix).is_some_and(|v| !v.is_empty()))
            .map(str::to_owned);
        let _: api::Empty = read(response)?;
        let cookie = cookie.ok_or_else(|| Error::Protocol("no sign-in cookie".into()))?;
        *self.cookie.lock().unwrap_or_else(PoisonError::into_inner) = Some(cookie);
        Ok(())
    }

    fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Response<Body>, Error> {
        let url = format!("{}{path}", self.address.origin());
        let cookie = self
            .cookie
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let headers = cookie
            .iter()
            .map(|c| ("Cookie", c.as_str()))
            .collect::<Vec<_>>();
        let result = match method {
            Method::Get => headers
                .iter()
                .fold(self.agent.get(&url), |r, (n, v)| r.header(*n, *v))
                .call(),
            Method::Delete => headers
                .iter()
                .fold(self.agent.delete(&url), |r, (n, v)| r.header(*n, *v))
                .call(),
            Method::Post => headers
                .iter()
                .fold(self.agent.post(&url), |r, (n, v)| r.header(*n, *v))
                .header("Content-Type", "application/json")
                .send(body.unwrap_or_default()),
        };
        result.map_err(|error| Error::Unreachable(error.to_string()))
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        read(self.send(Method::Get, path, None)?)
    }

    fn post<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T, Error> {
        read(self.send(Method::Post, path, Some(to_json(body)?))?)
    }

    fn delete(&self, path: &str) -> Result<(), Error> {
        let _: api::Empty = read(self.send(Method::Delete, path, None)?)?;
        Ok(())
    }

    pub fn status(&self) -> Result<api::Status, Error> {
        self.get("/api/status")
    }

    pub fn displays(&self) -> Result<Vec<api::Display>, Error> {
        Ok(self.get::<api::DisplayList>("/api/displays")?.displays)
    }

    pub fn create_display(
        &self,
        request: &api::VirtualDisplayRequest,
    ) -> Result<api::Display, Error> {
        self.post("/api/displays", request)
    }

    pub fn remove_display(&self, id: &str) -> Result<(), Error> {
        self.delete(&format!("/api/displays/{}", segment(id)?))
    }

    pub fn offer(&self, request: &api::OfferRequest) -> Result<api::OfferResponse, Error> {
        self.post("/api/offer", request)
    }

    pub fn end_session(&self, session: &str) -> Result<(), Error> {
        self.delete(&format!("/api/sessions/{}", segment(session)?))
    }

    pub fn session_stats(&self, session: &str) -> Result<api::SessionStats, Error> {
        self.get(&format!("/api/sessions/{}/stats", segment(session)?))
    }

    pub fn change_stream(
        &self,
        session: &str,
        request: &api::StreamRequest,
    ) -> Result<api::StreamResponse, Error> {
        let path = format!("/api/sessions/{}/stream", segment(session)?);
        self.post(&path, request)
    }

    /// Adds sound to a session. Returns the host's answer to `offer`.
    pub fn add_audio(&self, session: &str, offer: &str) -> Result<String, Error> {
        let path = format!("/api/sessions/{}/audio", segment(session)?);
        let request = api::AudioRequest {
            sdp: offer.to_owned(),
        };
        let response: api::AudioResponse = self.post(&path, &request)?;
        Ok(response.sdp)
    }

    pub fn switch_display(
        &self,
        session: &str,
        request: &api::DisplaySwitchRequest,
    ) -> Result<(), Error> {
        let path = format!("/api/sessions/{}/display", segment(session)?);
        let _: api::Empty = self.post(&path, request)?;
        Ok(())
    }

    pub fn clipboard(&self) -> Result<String, Error> {
        Ok(self.get::<api::ClipboardText>("/api/clipboard")?.text)
    }

    pub fn set_clipboard(&self, text: &str) -> Result<(), Error> {
        let request = api::ClipboardRequest {
            text: Some(text.to_owned()),
            ..Default::default()
        };
        let _: api::ClipboardResponse = self.post("/api/clipboard", &request)?;
        Ok(())
    }
}

/// An id to put in a path. Ids come from the host, but one holding `/` or `?`
/// would ask for something else.
fn segment(id: &str) -> Result<&str, Error> {
    let plain = !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b));
    plain
        .then_some(id)
        .ok_or_else(|| Error::Protocol(format!("unusable id {id:?}")))
}

fn to_json(body: &impl Serialize) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(body).map_err(|error| Error::Protocol(error.to_string()))
}

fn read<T: DeserializeOwned>(mut response: Response<Body>) -> Result<T, Error> {
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(LARGEST_ANSWER)
        .read_to_vec()
        .map_err(|error| Error::Unreachable(error.to_string()))?;
    if (200..300).contains(&status) {
        return serde_json::from_slice(&body).map_err(|error| Error::Protocol(error.to_string()));
    }
    let refusal: Option<api::ErrorBody> = serde_json::from_slice(&body).ok();
    Err(match refusal {
        Some(body) => Error::Refused {
            status,
            message: body.error,
            code: body.code,
            auth_required: body.auth_required,
        },
        None => Error::Refused {
            status,
            message: format!("The host answered {status}"),
            code: None,
            auth_required: false,
        },
    })
}
