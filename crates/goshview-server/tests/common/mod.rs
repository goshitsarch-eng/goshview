//! A server on loopback with a fake backend, Tailscale and peers, and a raw
//! HTTP client. Nothing here touches the desktop, the real Tailscale or any
//! address but loopback.

#![allow(dead_code)] // Each test binary uses its own part.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use goshview_proto::api;
use goshview_server::backend::{
    Activity, ClipboardWrite, DisplaySwitch, Download, Negotiated, Offer, SessionInfo,
    SessionState, StreamUpdate, UnlockError, Upload, VirtualDisplaySize,
};
use goshview_server::tailscale::{Node, Status};
use goshview_server::{
    Backend, CloseReason, Error, Lan, PeerRequest, PeerResponse, PeerTransport, Server,
    ServerConfig, Services, Session, Settings, Tailscale,
};
use serde_json::{Value, json};

pub const TAILNET_HOST: &str = "desk.tail1234.ts.net:7443";
pub const TAILNET_ORIGIN: &str = "https://desk.tail1234.ts.net:7443";
/// The peer "lap" of the fake tailnet.
pub const VIEWER: &str = "100.64.0.2";
pub const PASSWORD: &str = "correct horse";
pub const DOWNLOAD_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let dir = std::env::temp_dir().join(format!(
            "goshview-server-test-{}-{}-{nanos}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct SessionLog {
    pub state: Mutex<SessionState>,
    pub calls: Mutex<Vec<String>>,
    pub closed: Mutex<Vec<CloseReason>>,
    pub started: AtomicBool,
}

struct FakeSession {
    log: Arc<SessionLog>,
    fail_start: bool,
}

impl Session for FakeSession {
    fn start(&self) -> Result<(), Error> {
        if self.fail_start {
            return Err(Error::internal("Media startup thread creation failed"));
        }
        self.log.started.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn state(&self) -> SessionState {
        self.log.state.lock().unwrap().clone()
    }

    fn info(&self) -> SessionInfo {
        SessionInfo {
            width: 1920,
            height: 1080,
            fps: 60,
            frames_encoded: 7,
            encoder: Some("vaapi_h264".to_owned()),
            dmabuf: true,
        }
    }

    fn stats(&self) -> api::SessionStats {
        api::SessionStats {
            encoder_implementation: "vaapi_h264".to_owned(),
            frames_encoded: 7,
            ..Default::default()
        }
    }

    fn add_audio(&self, sdp: &str) -> Result<String, Error> {
        self.log.calls.lock().unwrap().push(format!("audio {sdp}"));
        Ok("audio answer".to_owned())
    }

    fn update_stream(&self, update: StreamUpdate) -> Result<(), Error> {
        self.log.calls.lock().unwrap().push(format!("{update:?}"));
        match update.fps {
            Some(30) => Err(Error::codec_changed()),
            _ => Ok(()),
        }
    }

    fn switch_display(&self, switch: DisplaySwitch) -> Result<(), Error> {
        self.log
            .calls
            .lock()
            .unwrap()
            .push(format!("display {}", switch.display.id));
        Ok(())
    }

    fn close(&self, reason: CloseReason) {
        self.log.closed.lock().unwrap().push(reason);
    }
}

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub struct FakeBackend {
    pub offers: Mutex<Vec<Offer>>,
    pub sessions: Mutex<Vec<Arc<SessionLog>>>,
    pub locked: AtomicBool,
    pub fail_negotiation: AtomicBool,
    pub fail_start: AtomicBool,
    /// Runs once, in the middle of the next negotiation.
    pub during_negotiate: Mutex<Option<Hook>>,
    /// Desktop calls other than sessions, as text.
    pub calls: Mutex<Vec<String>>,
    pub uploads: Mutex<Vec<(Upload, Vec<u8>)>>,
    pub activity: Mutex<Activity>,
}

impl FakeBackend {
    pub fn session(&self, index: usize) -> Arc<SessionLog> {
        self.sessions.lock().unwrap()[index].clone()
    }

    fn call(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

impl Backend for FakeBackend {
    fn desktop_status(&self) -> api::DesktopStatus {
        api::DesktopStatus {
            accessibility: true,
            codecs: vec!["H265".to_owned(), "H264".to_owned()],
            virtual_displays: true,
            display_modes: true,
            ..Default::default()
        }
    }

    fn displays(&self) -> Vec<api::Display> {
        vec![
            api::Display::from_pixels("DP-1", "Main", 3840, 2160, 2.0, 60, true, false, false),
            api::Display::from_pixels("virtual", "", 1920, 1080, 1.0, 0, false, true, false),
        ]
    }

    fn negotiate(&self, offer: Offer) -> Result<Negotiated, Error> {
        self.offers.lock().unwrap().push(offer);
        let hook = self.during_negotiate.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        if self.fail_negotiation.load(Ordering::SeqCst) {
            return Err(Error::negotiation("no common codec (-3)"));
        }
        let log = Arc::new(SessionLog {
            state: Mutex::new(SessionState::Connecting),
            calls: Mutex::default(),
            closed: Mutex::default(),
            started: AtomicBool::new(false),
        });
        self.sessions.lock().unwrap().push(log.clone());
        Ok(Negotiated {
            answer_sdp: "v=0 answer".to_owned(),
            session: Box::new(FakeSession {
                log,
                fail_start: self.fail_start.load(Ordering::SeqCst),
            }),
        })
    }

    fn session_locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    fn can_unlock(&self) -> bool {
        true
    }

    fn unlock(&self, password: &str) -> Result<(), UnlockError> {
        self.call("unlock".to_owned());
        if password == PASSWORD {
            self.locked.store(false, Ordering::SeqCst);
            Ok(())
        } else {
            Err(UnlockError::Incorrect)
        }
    }

    fn create_virtual_display(&self, size: VirtualDisplaySize) -> Result<api::Display, Error> {
        self.call(format!("create {size:?}"));
        Ok(api::Display::from_pixels(
            "virtual",
            "",
            size.width,
            size.height,
            size.scale as f32,
            size.refresh_rate,
            false,
            true,
            false,
        ))
    }

    fn remove_virtual_display(&self, id: &str) -> Result<(), Error> {
        self.call(format!("remove {id}"));
        Ok(())
    }

    fn clipboard_text(&self) -> Result<String, Error> {
        Ok("copied".to_owned())
    }

    fn set_clipboard(&self, write: ClipboardWrite) -> Result<api::ClipboardResponse, Error> {
        self.call(format!("{write:?}"));
        Ok(api::ClipboardResponse::default())
    }

    fn drop_target(&self, x: f64, y: f64, display: Option<&str>) -> Result<api::DropTarget, Error> {
        self.call(format!("drop {x} {y} {display:?}"));
        Ok(api::DropTarget {
            kind: "downloads".to_owned(),
            label: "Downloads".to_owned(),
            paste_shortcut: "Ctrl+V".to_owned(),
            ..Default::default()
        })
    }

    fn upload(&self, upload: Upload, body: &mut dyn Read) -> Result<api::UploadResult, Error> {
        self.call("upload started".into());
        let mut data = Vec::new();
        body.read_to_end(&mut data).map_err(|error| {
            self.call(format!("upload cut off: {}", upload.filename));
            Error::internal(format!("File upload failed: {error}"))
        })?;
        let result = api::UploadResult {
            name: upload.filename.clone(),
            path: upload.filename.clone(),
            destination: upload.destination.to_owned(),
            size: data.len() as u64,
        };
        self.uploads.lock().unwrap().push((upload, data));
        Ok(result)
    }

    fn download(&self, token: &str) -> Result<Download, Error> {
        if token != DOWNLOAD_TOKEN {
            return Err(Error::not_found("File is no longer available."));
        }
        let data = vec![7_u8; 3 * 1024 * 1024];
        Ok(Download {
            name: "big \"file\".bin".to_owned(),
            size: data.len() as u64,
            reader: Box::new(std::io::Cursor::new(data)),
        })
    }

    fn activity(&self, activity: Activity) {
        // Also runs while a failed test drops the server.
        *self
            .activity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = activity;
    }
}

pub struct FakeTailscale {
    pub status: Mutex<Status>,
    /// Whether loopback connections are the daemon's.
    pub trusted: AtomicBool,
    /// Ask the system instead, as the real one does.
    pub ask_the_kernel: AtomicBool,
    pub serve_error: Mutex<Option<String>>,
    pub calls: Mutex<Vec<String>>,
}

pub fn node(id: &str, name: &str, os: &str, address: &str, online: bool) -> Node {
    Node {
        id: id.to_owned(),
        hostname: name.to_owned(),
        dns_name: format!("{name}.tail1234.ts.net"),
        os: os.to_owned(),
        ipv4: Some(address.parse().unwrap()),
        relay: "fra".to_owned(),
        online,
        ..Node::default()
    }
}

impl Default for FakeTailscale {
    fn default() -> Self {
        Self {
            status: Mutex::new(Status {
                installed: true,
                running: true,
                error: String::new(),
                hostname: "desk".to_owned(),
                dns_name: "desk.tail1234.ts.net".to_owned(),
                ipv4: Some(Ipv4Addr::new(100, 64, 0, 1)),
                ipv6: Some("fd7a:115c:a1e0::1".parse().unwrap()),
                peers: vec![node("n-lap", "lap", "linux", VIEWER, true)],
            }),
            trusted: AtomicBool::new(true),
            ask_the_kernel: AtomicBool::new(false),
            serve_error: Mutex::default(),
            calls: Mutex::default(),
        }
    }
}

impl Tailscale for FakeTailscale {
    fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    fn serve(&self, local_port: u16, https_port: u16) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("serve {local_port} {https_port}"));
        match self.serve_error.lock().unwrap().clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn serve_off(&self, https_port: u16) {
        self.calls.lock().unwrap().push(format!("off {https_port}"));
    }

    fn is_serve_connection(&self, client: SocketAddr, server_port: u16) -> bool {
        if self.ask_the_kernel.load(Ordering::SeqCst) {
            return goshview_server::tailscale::Cli::system()
                .is_serve_connection(client, server_port);
        }
        self.trusted.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
pub struct FakePeers {
    /// By URL.
    pub answers: Mutex<HashMap<String, (u16, Value)>>,
    pub requests: Mutex<Vec<PeerRequest>>,
    pub delay: Mutex<Duration>,
}

impl FakePeers {
    pub fn answer(&self, url: &str, status: u16, body: Value) {
        self.answers
            .lock()
            .unwrap()
            .insert(url.to_owned(), (status, body));
    }
}

impl PeerTransport for FakePeers {
    fn request(&self, request: &PeerRequest) -> Option<PeerResponse> {
        self.requests.lock().unwrap().push(request.clone());
        thread::sleep(*self.delay.lock().unwrap());
        let (status, body) = self.answers.lock().unwrap().get(&request.url)?.clone();
        Some(PeerResponse {
            status,
            body: body.to_string().into_bytes(),
        })
    }
}

/// One local network, 192.168.1.0/24, and what was broadcast on it.
pub struct FakeLan {
    pub interfaces: Mutex<Vec<api::LanInterface>>,
    pub sent: Mutex<Vec<(Vec<u8>, Vec<Ipv4Addr>)>>,
}

pub fn card(mac: &str, ip: &str) -> api::LanInterface {
    let network = ip.rsplit_once('.').unwrap().0;
    api::LanInterface {
        mac: mac.to_owned(),
        ip: ip.to_owned(),
        broadcast: format!("{network}.255"),
        subnet: format!("{network}.0/24"),
    }
}

impl Default for FakeLan {
    fn default() -> Self {
        Self {
            interfaces: Mutex::new(vec![card("02:00:00:00:00:01", "192.168.1.5")]),
            sent: Mutex::default(),
        }
    }
}

impl Lan for FakeLan {
    fn interfaces(&self) -> Vec<api::LanInterface> {
        self.interfaces.lock().unwrap().clone()
    }

    fn broadcast(&self, packet: &[u8], to: &[Ipv4Addr]) -> std::io::Result<()> {
        self.sent
            .lock()
            .unwrap()
            .push((packet.to_vec(), to.to_vec()));
        Ok(())
    }
}

pub struct Setup {
    pub config: ServerConfig,
    pub tailscale: Arc<FakeTailscale>,
    pub backend: Arc<FakeBackend>,
    pub peers: Arc<FakePeers>,
    pub lan: Arc<FakeLan>,
    pub dir: Scratch,
}

pub fn setup() -> Setup {
    let dir = Scratch::new();
    Setup {
        config: ServerConfig {
            port: 0,
            settings_dir: dir.0.clone(),
            hostname: Some("desk".to_owned()),
            device_type: Some("desktop".to_owned()),
            direct_bind: Ipv4Addr::LOCALHOST,
            direct_default_port: 0,
            ..ServerConfig::default()
        },
        tailscale: Arc::default(),
        backend: Arc::default(),
        peers: Arc::default(),
        lan: Arc::default(),
        dir,
    }
}

impl Setup {
    /// Turns the direct network listener on, with a known token.
    pub fn direct(mut self) -> Self {
        Settings::new(&self.dir.0)
            .save_direct(true, 0, "AB01CD", false)
            .unwrap();
        self.config.direct_token = Some("AB01CD".to_owned());
        self
    }

    pub fn start(self) -> Host {
        let services = Services {
            tailscale: self.tailscale.clone(),
            peers: self.peers.clone(),
            lan: self.lan.clone(),
        };
        let server =
            Server::start_with(self.config.clone(), self.backend.clone(), services).unwrap();
        Host {
            server: Some(server),
            config: self.config,
            tailscale: self.tailscale,
            backend: self.backend,
            peers: self.peers,
            lan: self.lan,
            dir: self.dir,
        }
    }
}

pub struct Host {
    pub server: Option<Server>,
    pub config: ServerConfig,
    pub tailscale: Arc<FakeTailscale>,
    pub backend: Arc<FakeBackend>,
    pub peers: Arc<FakePeers>,
    pub lan: Arc<FakeLan>,
    pub dir: Scratch,
}

impl Host {
    pub fn server(&self) -> &Server {
        self.server.as_ref().unwrap()
    }

    pub fn port(&self) -> u16 {
        self.server().port()
    }

    pub fn direct_port(&self) -> u16 {
        self.server().handle().direct().unwrap().port
    }

    pub fn token(&self) -> String {
        self.server().handle().direct().unwrap().token
    }

    pub fn local_key(&self) -> String {
        Settings::new(&self.dir.0).local_key().unwrap()
    }

    /// As a program on the host.
    pub fn local(&self, method: &str, path: &str) -> Call {
        Call::new(self.port(), method, path)
            .header("Host", &format!("127.0.0.1:{}", self.port()))
            .header(api::LOCAL_KEY_HEADER, &self.local_key())
    }

    /// As `tailscale serve` forwards a viewer at `address`.
    pub fn tailnet_from(&self, address: &str, method: &str, path: &str) -> Call {
        Call::new(self.port(), method, path)
            .header("Host", TAILNET_HOST)
            .header("X-Forwarded-For", address)
    }

    pub fn tailnet(&self, method: &str, path: &str) -> Call {
        self.tailnet_from(VIEWER, method, path)
    }

    /// As a stranger on the direct network.
    pub fn stranger(&self, method: &str, path: &str) -> Call {
        let port = match self.config.direct_mode {
            true => self.port(),
            false => self.direct_port(),
        };
        Call::new(port, method, path).header("Host", &format!("192.168.1.5:{port}"))
    }

    /// As a viewer on the direct network that has the token.
    pub fn direct(&self, method: &str, path: &str) -> Call {
        let cookie = format!("{}={}", api::AUTH_COOKIE, self.token());
        self.stranger(method, path).header("Cookie", &cookie)
    }

    /// Offers a session as the tailnet viewer and returns its id.
    pub fn view(&self) -> String {
        let reply = self.tailnet("POST", "/api/offer").json(offer()).send();
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["sessionID"].as_str().unwrap().to_owned()
    }
}

pub fn offer() -> Value {
    json!({"sdp": "v=0 offer", "displayID": "DP-1"})
}

pub struct Call {
    pub port: u16,
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// The loopback address to connect from, to be another client.
    source: Option<Ipv4Addr>,
}

impl Call {
    pub fn new(port: u16, method: &str, path: &str) -> Self {
        Self {
            port,
            method: method.to_owned(),
            path: path.to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
            source: None,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    pub fn without(mut self, name: &str) -> Self {
        self.headers.retain(|(header, _)| header != name);
        self
    }

    pub fn replace(self, name: &str, value: &str) -> Self {
        self.without(name).header(name, value)
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    pub fn json(self, body: Value) -> Self {
        self.body(body.to_string())
    }

    pub fn from(mut self, source: Ipv4Addr) -> Self {
        self.source = Some(source);
        self
    }

    pub fn head(&self) -> String {
        let mut head = format!("{} {} HTTP/1.1\r\n", self.method, self.path);
        for (name, value) in &self.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head
    }

    fn bytes(&self) -> Vec<u8> {
        let mut head = self.head();
        if !self.body.is_empty() || matches!(self.method.as_str(), "POST" | "DELETE") {
            head.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        head.push_str("Connection: close\r\n\r\n");
        [head.as_bytes(), &self.body].concat()
    }

    pub fn connect(&self) -> std::io::Result<TcpStream> {
        connect(self.source, self.port)
    }

    pub fn try_send(&self) -> Option<Reply> {
        self.send_over(self.connect().ok()?)
    }

    pub fn send_over(&self, mut stream: TcpStream) -> Option<Reply> {
        // The server may answer and close before it has all of a refused body.
        let _ = stream.write_all(&self.bytes());
        read_reply(&mut stream)
    }

    pub fn send(&self) -> Reply {
        self.try_send().expect("no reply")
    }
}

pub fn connect(source: Option<Ipv4Addr>, port: u16) -> std::io::Result<TcpStream> {
    let to = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let stream = match source {
        None => TcpStream::connect(to)?,
        Some(source) => {
            let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
            socket.bind(&SocketAddr::from((IpAddr::V4(source), 0)).into())?;
            socket.connect(&to.into())?;
            socket.into()
        }
    };
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    Ok(stream)
}

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.text()))
    }

    /// The status and the error message.
    pub fn refusal(&self) -> (u16, String) {
        let message = self.json()["error"].as_str().unwrap_or_default().to_owned();
        (self.status, message)
    }

    pub fn assert(&self, status: u16, error: &str) {
        assert_eq!(self.refusal(), (status, error.to_owned()));
    }
}

/// Reads one response, or nothing if the connection just closes.
pub fn read_reply(stream: &mut TcpStream) -> Option<Reply> {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    let head = String::from_utf8(head).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    let mut reply = Reply {
        status,
        headers,
        body: Vec::new(),
    };
    let length: usize = reply
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    reply.body = vec![0; length];
    if stream.read_exact(&mut reply.body).is_err() {
        reply.body.clear();
    }
    Some(reply)
}

/// Whether the server closes the connection within `patience`.
pub fn closes(stream: &mut TcpStream, patience: Duration) -> bool {
    let until = Instant::now() + patience;
    let mut rest = [0; 4096];
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        stream.set_read_timeout(Some(left)).unwrap();
        match stream.read(&mut rest) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(error) => {
                return !matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                );
            }
        }
    }
}

/// Waits for something that happens on another thread.
pub fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "never happened: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}
