//! A host's HTTP API.

use std::io::Read;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use goshview_proto::api;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use ureq::http::Response;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body, SendBody};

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

/// Where on the host a file sent to it is put.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Destination {
    #[default]
    Downloads,
    Desktop,
}

/// One file or folder on its way to a host.
#[derive(Debug, Clone, Copy)]
pub struct Sending<'a> {
    /// Its own name, without the folders it is in.
    pub name: &'a str,
    /// Its place inside the folder being sent, that folder's name first, with
    /// `/` between the parts. `None` for a file sent by itself.
    pub relative: Option<&'a str>,
    /// The same for everything sent together: letters, digits, `-` and `_`,
    /// 48 at most.
    pub transfer: &'a str,
    pub destination: Destination,
}

/// A file a host is sending.
pub struct Incoming {
    /// The bytes to come, if the host said.
    pub size: Option<u64>,
    pub reader: Box<dyn Read + Send>,
}

/// The cookie Windows and macOS hosts give for the direct network token.
const DIRECT_COOKIE: &str = "tr_direct";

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
        let cookie = self.exchange("/api/auth", &request, &[api::AUTH_COOKIE, DIRECT_COOKIE])?;
        self.cookies().token = Some(cookie);
        Ok(())
    }

    fn sign_in_password(&self, password: &str) -> Result<(), Error> {
        let request = api::PasswordRequest {
            password: password.to_owned(),
        };
        let cookie = self.exchange("/api/password", &request, &[api::PASSWORD_COOKIE])?;
        self.cookies().password = Some(cookie);
        Ok(())
    }

    /// Posts a secret and returns the `name=value` of the cookie given for it,
    /// which has one of `names`.
    fn exchange(&self, path: &str, body: &impl Serialize, names: &[&str]) -> Result<String, Error> {
        let response = self.send(Method::Post, path, Some(to_json(body)?))?;
        let ours = |pair: &&str| {
            pair.split_once('=')
                .is_some_and(|(name, value)| names.contains(&name) && !value.is_empty())
        };
        let cookie = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|value| value.split(';').next())
            .map(str::trim)
            .find(ours)
            .map(str::to_owned);
        let _: api::Empty = read(response)?;
        cookie.ok_or_else(|| Error::Protocol("no sign-in cookie".into()))
    }

    fn cookies(&self) -> MutexGuard<'_, Cookies> {
        self.cookies.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The headers that say who we are: the cookies, and for a request that
    /// changes something the `Origin`. Windows and macOS hosts change nothing
    /// for a request without an Origin naming them, which a browser adds by
    /// itself.
    fn headers(&self, changes: bool) -> Vec<(&'static str, String)> {
        let cookie = {
            let cookies = self.cookies();
            [&cookies.token, &cookies.password]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        };
        (!cookie.is_empty())
            .then_some(("Cookie", cookie))
            .into_iter()
            .chain(changes.then(|| ("Origin", self.address.web_origin())))
            .collect()
    }

    fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Response<Body>, Error> {
        let url = format!("{}{path}", self.address.origin());
        let headers = self.headers(!matches!(method, Method::Get));
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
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
        Ok(self.clipboard_contents()?.text)
    }

    /// The host's clipboard: its text, and from a goshview host the files on
    /// it, to [`download`](Self::download).
    pub fn clipboard_contents(&self) -> Result<api::ClipboardText, Error> {
        self.get("/api/clipboard")
    }

    pub fn set_clipboard(&self, text: &str) -> Result<(), Error> {
        let request = api::ClipboardRequest {
            text: Some(text.to_owned()),
            ..Default::default()
        };
        let _: api::ClipboardResponse = self.post("/api/clipboard", &request)?;
        Ok(())
    }

    /// Sends a file of `size` bytes, read from `body`. It takes as long as it
    /// takes: to give up, have `body` fail.
    pub fn upload(
        &self,
        file: &Sending<'_>,
        size: u64,
        body: &mut dyn Read,
    ) -> Result<api::UploadResult, Error> {
        let request = self.upload_request(file);
        // With the length given, the body goes as it is, not in chunks.
        let request = request.header("Content-Length", size.to_string());
        let sent = request.send(SendBody::from_reader(&mut body.take(size)));
        read(sent.map_err(|error| Error::Unreachable(error.to_string()))?)
    }

    /// Makes a folder that would otherwise not arrive, having no files in it.
    pub fn make_folder(&self, folder: &Sending<'_>) -> Result<api::UploadResult, Error> {
        let request = self.upload_request(folder);
        let request = request.header(api::upload_header::ENTRY_TYPE, "directory");
        let sent = request.send(&[][..]);
        read(sent.map_err(|error| Error::Unreachable(error.to_string()))?)
    }

    fn upload_request(
        &self,
        file: &Sending<'_>,
    ) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
        use api::upload_header as header;

        let url = format!("{}/api/files/upload", self.address.origin());
        let destination = match file.destination {
            Destination::Downloads => "downloads",
            Destination::Desktop => "desktop",
        };
        let mut request = self
            .agent
            .post(&url)
            .header("Content-Type", "application/octet-stream")
            .header(header::FILENAME, encode_component(file.name))
            .header(header::TRANSFER_ID, file.transfer)
            .header(header::DESTINATION, destination);
        if let Some(relative) = file.relative {
            request = request.header(header::RELATIVE_PATH, encode_component(relative));
        }
        for (name, value) in self.headers(true) {
            request = request.header(name, value);
        }
        // A large file takes longer than any one answer may.
        request.config().timeout_global(None).build()
    }

    /// Starts fetching a file the host offered. `token` came with the offer.
    pub fn download(&self, token: &str) -> Result<Incoming, Error> {
        let url = format!(
            "{}/api/files/download?token={}",
            self.address.origin(),
            encode_component(token)
        );
        let mut request = self.agent.get(&url);
        for (name, value) in self.headers(false) {
            request = request.header(name, value);
        }
        let request = request.config().timeout_global(None).build();
        let response = request
            .call()
            .map_err(|error| Error::Unreachable(error.to_string()))?;
        if !response.status().is_success() {
            return read::<api::Empty>(response).and(Err(Error::Protocol("no file".into())));
        }
        let size = response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok()?.parse().ok());
        let (_, body) = response.into_parts();
        Ok(Incoming {
            size,
            reader: Box::new(body.into_reader()),
        })
    }
}

/// Writes text the way a browser's `encodeURIComponent` does, which is how
/// hosts expect names in headers.
fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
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

    #[test]
    fn a_file_is_sent_the_way_the_original_viewer_sends_one() {
        let (port, requests) = recorder();
        let host = Host::new(Address::parse(&format!("http://127.0.0.1:{port}")).unwrap());
        let file = Sending {
            name: "résumé (1).txt",
            relative: Some("My Folder/résumé (1).txt"),
            transfer: "tr-1-2",
            destination: Destination::Desktop,
        };
        // More is on offer than the size says: only the size is sent.
        let mut body = &b"hello, host and more"[..];
        // The stand-in answers `{}`, which is no account of an upload.
        assert!(matches!(
            host.upload(&file, 11, &mut body),
            Err(Error::Protocol(_))
        ));
        let (head, body) = requests.recv().unwrap();
        assert!(head.starts_with("post /api/files/upload "), "{head}");
        assert_eq!(body, "hello, host");
        for line in [
            "content-length: 11\r\n".to_owned(),
            "x-filename: r%c3%a9sum%c3%a9%20(1).txt\r\n".to_owned(),
            "x-relative-path: my%20folder%2fr%c3%a9sum%c3%a9%20(1).txt\r\n".to_owned(),
            "x-transfer-id: tr-1-2\r\n".to_owned(),
            "x-destination: desktop\r\n".to_owned(),
            format!("origin: http://127.0.0.1:{port}\r\n"),
        ] {
            assert!(head.contains(&line), "{line:?} not in {head}");
        }
        assert!(!head.contains("transfer-encoding"), "{head}");
        assert!(!head.contains("x-entry-type"), "{head}");

        let folder = Sending {
            name: "empty",
            relative: Some("My Folder/empty"),
            destination: Destination::Downloads,
            ..file
        };
        assert!(host.make_folder(&folder).is_err());
        let (head, body) = requests.recv().unwrap();
        assert!(head.contains("x-entry-type: directory\r\n"), "{head}");
        assert!(head.contains("x-destination: downloads\r\n"), "{head}");
        assert!(body.is_empty());
    }

    #[test]
    fn names_are_written_as_a_browser_writes_them() {
        assert_eq!(encode_component("a b/c?d&e=f"), "a%20b%2Fc%3Fd%26e%3Df");
        assert_eq!(encode_component("-_.!~*'()Az09"), "-_.!~*'()Az09");
        assert_eq!(encode_component("é\u{1f600}"), "%C3%A9%F0%9F%98%80");
    }

    /// Windows and macOS hosts name their cookie differently from Linux ones.
    #[test]
    fn the_token_cookie_of_every_host_is_kept() {
        for cookie in ["tr_auth", "tr_direct"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            thread::spawn(move || {
                for stream in listener.incoming().flatten() {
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
                    // Signed in, the file; signing in, the cookie.
                    let answer = if head.contains(&format!("cookie: {cookie}=secret")) {
                        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfile"
                            .to_owned()
                    } else if head.starts_with("post /api/auth ") {
                        format!(
                            "HTTP/1.1 200 OK\r\nSet-Cookie: other=1; Path=/\r\n\
                             Set-Cookie: {cookie}=secret; HttpOnly; Path=/\r\n\
                             Content-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                        )
                    } else {
                        let refusal = r#"{"error":"No.","authRequired":true}"#;
                        format!(
                            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n{refusal}",
                            refusal.len()
                        )
                    };
                    let _ = reader.get_mut().write_all(answer.as_bytes());
                }
            });
            let host = Host::new(Address::parse(&format!("http://127.0.0.1:{port}")).unwrap());
            let refused = host.download("a b").err().expect("not signed in");
            assert!(refused.needs_token(), "{refused}");
            host.sign_in("token").unwrap();
            let mut incoming = host.download("a b").unwrap();
            assert_eq!(incoming.size, Some(4));
            let mut file = String::new();
            incoming.reader.read_to_string(&mut file).unwrap();
            assert_eq!(file, "file");
        }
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
