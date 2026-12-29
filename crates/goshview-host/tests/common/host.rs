//! The whole host on loopback, and the requests a viewer makes of it.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;

use goshview_host::backend::{Desktop, HostBackend};
use goshview_proto::api;
use goshview_rtc::session::driver::Socket;
use goshview_rtc::session::{ViewerConfig, ViewerSession};
use goshview_server::tailscale::Status;
use goshview_server::{
    PeerRequest, PeerResponse, PeerTransport, Server, ServerConfig, Services, Settings, Tailscale,
};
use serde_json::{Value, json};

use super::{Viewer, WAIT, World};

/// A tailnet on which this host's address is loopback.
pub struct LoopbackTailnet;

impl Tailscale for LoopbackTailnet {
    fn status(&self) -> Status {
        Status {
            installed: true,
            running: true,
            hostname: "desk".into(),
            dns_name: "desk.tail1234.ts.net".into(),
            ipv4: Some(Ipv4Addr::LOCALHOST),
            ..Default::default()
        }
    }
    fn serve(&self, _local_port: u16, _https_port: u16) -> Result<(), String> {
        Ok(())
    }
    fn serve_off(&self, _https_port: u16) {}
    fn is_serve_connection(&self, _client: SocketAddr, _server_port: u16) -> bool {
        false
    }
}

struct NoPeers;

impl PeerTransport for NoPeers {
    fn request(&self, _request: &PeerRequest) -> Option<PeerResponse> {
        None
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Host {
    pub server: Server,
    pub world: World,
    settings: Scratch,
}

impl Host {
    pub fn start<D: Desktop>(name: &str, world: World, desktop: D) -> Self {
        let settings = Scratch(
            std::env::temp_dir().join(format!("goshview-host-test-{}-{name}", std::process::id())),
        );
        std::fs::create_dir(&settings.0).unwrap();
        let backend = Arc::new(HostBackend::new(desktop, true));
        let config = ServerConfig {
            port: 0,
            allow_local_offer: true,
            settings_dir: settings.0.clone(),
            hostname: Some("desk".into()),
            ..ServerConfig::default()
        };
        let services = Services {
            tailscale: Arc::new(LoopbackTailnet),
            peers: Arc::new(NoPeers),
            lan: Arc::new(goshview_server::SystemLan),
        };
        let server = Server::start_with(config, backend.clone(), services).unwrap();
        backend.attach(server.handle());
        Self {
            server,
            world,
            settings,
        }
    }

    /// A request from a program on the host.
    pub fn request(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let port = self.server.port();
        let key = Settings::new(&self.settings.0).local_key().unwrap();
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{}: {key}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            api::LOCAL_KEY_HEADER,
            body.len()
        );
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.write_all((head + &body).as_bytes()).unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        let status = reply[9..12].parse().unwrap();
        let (_, body) = reply.split_once("\r\n\r\n").unwrap();
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    /// Offers a session and connects to the answer.
    pub fn view(&self, client: &str, display: &str) -> (String, Viewer) {
        self.view_with(client, display, &ViewerConfig::default(), false)
    }

    /// Like [`view`](Self::view), saying whether to send sound.
    pub fn view_with(
        &self,
        client: &str,
        display: &str,
        config: &ViewerConfig,
        audio: bool,
    ) -> (String, Viewer) {
        let socket = Socket::bind().unwrap();
        let candidate = SocketAddr::from((Ipv4Addr::LOCALHOST, socket.port().unwrap()));
        let (mut session, offer) = ViewerSession::new(config, &[candidate]).unwrap();
        let (status, reply) = self.request(
            "POST",
            "/api/offer",
            Some(json!({
                "sdp": offer,
                "displayID": display,
                "fps": 60,
                "clientId": client,
                "showCursor": true,
                "audio": audio,
            })),
        );
        assert_eq!(status, 200, "{reply}");
        session
            .handle_answer(reply["sdp"].as_str().unwrap())
            .unwrap();
        let id = reply["sessionID"].as_str().unwrap().to_owned();
        (id, Viewer::start(self.world.clone(), session, socket))
    }
}
