//! A host's HTTP API.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use goshview_proto::api;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use ureq::http::Response;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body};

use crate::{Address, Error};

const TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// The longest answer read.
const LARGEST_ANSWER: u64 = 4 << 20;

/// How hosts are spoken to.
pub(crate) fn agent(connect_timeout: Duration, timeout: Duration) -> Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    Agent::config_builder()
        .tls_config(tls)
        // A redirect could carry the token or clipboard somewhere else.
        .max_redirects(0)
        .proxy(None)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .timeout_connect(Some(connect_timeout))
        .build()
        .into()
}

/// One host, and the sign-in that admits us to it. Every method blocks.
pub struct Host {
    address: Address,
    agent: Agent,
    /// What the host has handed us to get in with, as `name=value`.
    cookies: Mutex<Cookies>,
}

#[derive(Default)]
struct Cookies {
    /// For the direct network token.
    token: Option<String>,
    /// For the password.
    password: Option<String>,
}

enum Method {
    Get,
    Post,
    Delete,
}

impl Host {
    pub fn new(address: Address) -> Self {
        Self {
            address,
            agent: agent(CONNECT_TIMEOUT, TIMEOUT),
            cookies: Mutex::default(),
        }
    }

    pub fn address(&self) -> &Address {
        &self.address
    }

    /// Signs in with the token the address carried, if any, and fetches the
    /// host's status.
    pub fn connect(&self) -> Result<api::Status, Error> {
        self.connect_with(None)
    }

    /// Like [`connect`](Self::connect). `password` is sent only if the host asks
    /// for one, which hosts other than goshview's never do.
    pub fn connect_with(&self, password: Option<&str>) -> Result<api::Status, Error> {
        if let Some(token) = &self.address.token {
            self.sign_in(token)?;
        }
        match (self.status(), password) {
            (Err(error), Some(password)) if error.needs_password() => {
                self.sign_in_password(password)?;
                self.status()
            }
            (result, _) => result,
        }
    }

    /// Whether the host asked for a password and took ours.
    pub fn used_password(&self) -> bool {
        self.cookies().password.is_some()
    }

    /// Exchanges a direct network token for the cookie that later requests
    /// carry.
    pub fn sign_in(&self, token: &str) -> Result<(), Error> {
        let request = api::AuthRequest {
            token: token.to_owned(),
        };
        let cookie = self.exchange("/api/auth", &request, api::AUTH_COOKIE)?;
        self.cookies().token = Some(cookie);
        Ok(())
    }

    fn sign_in_password(&self, password: &str) -> Result<(), Error> {
        let request = api::PasswordRequest {
            password: password.to_owned(),
        };
        let cookie = self.exchange("/api/password", &request, api::PASSWORD_COOKIE)?;
        self.cookies().password = Some(cookie);
        Ok(())
    }

    /// Posts a secret and returns the `name=value` of the cookie given for it.
    fn exchange(&self, path: &str, body: &impl Serialize, name: &str) -> Result<String, Error> {
        let response = self.send(Method::Post, path, Some(to_json(body)?))?;
        let prefix = format!("{name}=");
        let cookie = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|value| value.split(';').next())
            .find(|pair| pair.strip_prefix(&prefix).is_some_and(|v| !v.is_empty()))
            .map(str::to_owned);
        let _: api::Empty = read(response)?;
        cookie.ok_or_else(|| Error::Protocol("no sign-in cookie".into()))
    }

    fn cookies(&self) -> MutexGuard<'_, Cookies> {
        self.cookies.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Response<Body>, Error> {
        let url = format!("{}{path}", self.address.origin());
        let cookie = {
            let cookies = self.cookies();
            [&cookies.token, &cookies.password]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        };
        // Windows and macOS hosts change nothing for a request without an
        // Origin naming them, which a browser adds by itself.
        let origin = self.address.web_origin();
        let headers = (!cookie.is_empty())
            .then_some(("Cookie", cookie.as_str()))
            .into_iter()
            .chain((!matches!(method, Method::Get)).then_some(("Origin", origin.as_str())))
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

/// Reads a reply. The macOS host writes `null` for what it has nothing to say
/// about, which here is the same as leaving it out.
pub(crate) fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, Error> {
    fn drop_nulls(value: &mut Value) {
        match value {
            Value::Object(object) => {
                object.retain(|_, value| !value.is_null());
                object.values_mut().for_each(drop_nulls);
            }
            Value::Array(array) => array.iter_mut().for_each(drop_nulls),
            _ => {}
        }
    }
    let protocol = |error: serde_json::Error| Error::Protocol(error.to_string());
    let mut value: Value = serde_json::from_slice(body).map_err(protocol)?;
    drop_nulls(&mut value);
    serde_json::from_value(value).map_err(protocol)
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
        return decode(&body);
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

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    /// A host that records the head and body of each request.
    fn recorder() -> (u16, mpsc::Receiver<(String, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, requests) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let mut reader = BufReader::new(stream);
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    let line = line.to_ascii_lowercase();
                    if let Some(value) = line.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let _ = seen.send((head, String::from_utf8(body).unwrap()));
                let _ = reader.get_mut().write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
        });
        (port, requests)
    }

    /// The original hosts refuse changes from anything that does not look like
    /// their own page: the Origin must name the host exactly.
    #[test]
    fn changes_carry_the_origin_a_browser_would_send() {
        let (port, requests) = recorder();
        let host = Host::new(Address::parse(&format!("http://127.0.0.1:{port}")).unwrap());
        let origin = format!("origin: http://127.0.0.1:{port}\r\n");
        let named = format!("host: 127.0.0.1:{port}\r\n");

        host.end_session("abc").unwrap();
        let (head, _) = requests.recv().unwrap();
        assert!(head.starts_with("delete ") && head.contains(&origin) && head.contains(&named));

        host.set_clipboard("text").unwrap();
        let (head, _) = requests.recv().unwrap();
        assert!(
            head.starts_with("post ") && head.contains(&origin),
            "{head}"
        );

        // The reply here is not a status, but only the request matters.
        let _ = host.status();
        assert!(!requests.recv().unwrap().0.contains("origin:"));

        for (typed, origin) in [
            ("https://desk.t.ts.net", "https://desk.t.ts.net:7443"),
            ("https://desk.t.ts.net:443", "https://desk.t.ts.net"),
            ("http://[::1]:80", "http://[::1]"),
        ] {
            assert_eq!(Address::parse(typed).unwrap().web_origin(), origin);
        }
    }

    /// What the macOS and Windows hosts send a viewer: the direct network
    /// without its token, `null` text and rates with fractions.
    #[test]
    fn reads_what_the_original_hosts_send() {
        let body = br#"{"name":"desk","platform":"macos","url":null,"networkError":null,
            "displayError":null,"screenRecording":true,"sameDevice":false,
            "displays":[{"id":"1","name":"Built-in","width":1512,"height":982,
                "pixelWidth":3024,"pixelHeight":1964,"refreshRate":59.94,"hdr":false,
                "primary":true,"isVirtual":false,
                "modes":[{"id":3,"width":1512,"height":982,"pixelWidth":3024,
                    "pixelHeight":1964,"refreshRate":119.88}]}],
            "sessions":[{"id":"a","networkPath":null}],
            "direct":{"enabled":true,"listening":true,"port":7444,"addresses":[]},
            "lan":[],"update":{"state":"idle"}}"#;
        let status: api::Status = decode(body).unwrap();
        let display = &status.displays[0];
        assert_eq!((display.refresh_rate, display.width), (60, 1512));
        assert_eq!(display.modes.as_ref().unwrap()[0].refresh_rate, 120);
        assert_eq!(status.url, "");
        assert_eq!(status.direct.unwrap().token, "");
    }
}
