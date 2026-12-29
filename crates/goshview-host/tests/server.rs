//! A viewer against the whole host: the signaling server, the backend and the
//! media pipeline over loopback, with a stand-in desktop and Tailscale.

mod common;

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;

use common::{Viewer, WAIT, World, media};
use goshview_host::backend::{Desktop, HostBackend};
use goshview_host::pipeline::Media;
use goshview_proto::api;
use goshview_proto::input::HostMessage;
use goshview_rtc::session::driver::Socket;
use goshview_rtc::session::{ViewerConfig, ViewerEvent, ViewerSession};
use goshview_server::tailscale::Status;
use goshview_server::{
    PeerRequest, PeerResponse, PeerTransport, Server, ServerConfig, Services, Settings, Tailscale,
};
use serde_json::{Value, json};

struct FakeDesktop(World);

impl Desktop for FakeDesktop {
    fn status(&self) -> api::DesktopStatus {
        api::DesktopStatus {
            accessibility: true,
            codecs: vec!["H264".into()],
            ..Default::default()
        }
    }

    fn displays(&self) -> Vec<api::Display> {
        ["FAKE-1", "FAKE-2"]
            .into_iter()
            .map(|id| {
                api::Display::from_pixels(id, id, 1920, 1080, 1.0, 60, id == "FAKE-1", false, false)
            })
            .collect()
    }

    fn media(&self, _display_id: &str) -> Media {
        media(&self.0)
    }
}

/// A tailnet on which this host's address is loopback.
struct LoopbackTailnet;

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

struct Host {
    server: Server,
    world: World,
    settings: Scratch,
}

impl Host {
    fn start(name: &str) -> Self {
        let settings = Scratch(
            std::env::temp_dir().join(format!("goshview-host-test-{}-{name}", std::process::id())),
        );
        std::fs::create_dir(&settings.0).unwrap();
        let world = World::default();
        let backend = Arc::new(HostBackend::new(FakeDesktop(world.clone()), true));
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
    fn request(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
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
    fn view(&self, client: &str) -> (String, Viewer) {
        let socket = Socket::bind().unwrap();
        let candidate = SocketAddr::from((Ipv4Addr::LOCALHOST, socket.port().unwrap()));
        let (mut session, offer) =
            ViewerSession::new(&ViewerConfig::default(), &[candidate]).unwrap();
        let (status, reply) = self.request(
            "POST",
            "/api/offer",
            Some(json!({
                "sdp": offer,
                "displayID": "FAKE-1",
                "fps": 60,
                "clientId": client,
                "showCursor": true,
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

#[test]
fn a_viewer_connects_through_the_signaling_server() {
    let host = Host::start("connect");
    let (id, viewer) = host.view("first");
    viewer.video(true);
    viewer.key("KeyA");

    let path = |action: &str| format!("/api/sessions/{id}{action}");
    let (status, stats) = host.request("GET", &path("/stats"), None);
    assert_eq!(status, 200, "{stats}");
    assert_eq!(stats["encoderImplementation"], "fake");
    assert_eq!(
        (&stats["frameWidth"], &stats["frameHeight"]),
        (&json!(1920), &json!(1080))
    );
    assert!(stats["framesEncoded"].as_u64() >= Some(1), "{stats}");

    let update = json!({"fps": 30, "updateMaxSize": true, "maxWidth": 640, "maxHeight": 640});
    let (status, reply) = host.request("POST", &path("/stream"), Some(update));
    assert_eq!(status, 200, "{reply}");
    viewer.world.wait_for("max fps 30");
    viewer.world.wait_for("encoder 640x360");

    let switch = json!({"displayId": "FAKE-2"});
    let (status, reply) = host.request("POST", &path("/display"), Some(switch));
    assert_eq!(status, 200, "{reply}");
    viewer.world.wait_for("capture FAKE-2");

    // A second viewer takes over, and the first is told why it was cut off.
    let (_, second) = host.view("second");
    viewer.message(&HostMessage::SessionReplaced);
    viewer.wait_for_disconnect();
    second.video(true);
    let (status, _) = host.request("GET", &path("/stats"), None);
    assert_eq!(status, 404);

    drop(host);
    second.wait("disconnect", |event| {
        matches!(event, ViewerEvent::Disconnected).then_some(())
    });
}
