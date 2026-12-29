//! Displays, clipboard, files, unlocking, peers and Tailscale's side.

mod common;

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use goshview_proto::api;
use goshview_server::backend::{Negotiated, Offer, SessionState};
use goshview_server::{Backend, Error, Server, Services};
use serde_json::{Value, json};

#[test]
fn displays() {
    let host = setup().start();
    let list = host.tailnet("GET", "/api/displays").send();
    let list: api::DisplayList = serde_json::from_slice(&list.body).unwrap();
    let main = &list.displays[0];
    assert_eq!(
        (main.width, main.height, main.pixel_width),
        (1920, 1080, 3840)
    );
    assert_eq!(main.modes, Some(Vec::new()));
    assert_eq!(list.displays[1].name, "virtual");
    assert_eq!(list.displays[1].modes, None);

    for path in ["/api/displays", "/api/displays/virtual"] {
        let reply = host
            .tailnet("POST", path)
            .json(json!({"width": 1280, "height": 800, "hiDPI": true}))
            .send();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.json()["pixelWidth"], 2560);
        assert_eq!(reply.json()["width"], 1280);
    }
    host.tailnet("POST", "/api/displays")
        .json(json!({"width": 10}))
        .send()
        .assert(400, "Invalid display dimensions");

    host.tailnet("DELETE", "/api/displays/DP-1")
        .send()
        .assert(404, "Virtual display not found.");
    host.tailnet("DELETE", "/api/displays/virtual/x")
        .send()
        .assert(404, "Virtual display not found.");
    assert_eq!(
        host.tailnet("DELETE", "/api/displays/virtual")
            .send()
            .status,
        200
    );
    assert_eq!(
        host.tailnet("GET", "/api/displays/virtual/modes")
            .send()
            .json(),
        json!([])
    );
    host.tailnet("POST", "/api/displays/DP-1/mode")
        .send()
        .assert(
            422,
            "Display mode changes are only supported on virtual displays.",
        );
    host.tailnet("POST", "/api/displays/virtual/mode")
        .send()
        .assert(
            422,
            "Display mode changes are not supported on this desktop.",
        );
    let calls = host.backend.calls.lock().unwrap();
    assert_eq!(calls.last().unwrap(), "remove virtual");
    assert_eq!(calls.len(), 3);
}

#[test]
fn clipboard_and_drop_target() {
    let host = setup().start();
    assert_eq!(
        host.tailnet("GET", "/api/clipboard").send().json(),
        json!({"text": "copied"})
    );
    let write = |body: Value| host.tailnet("POST", "/api/clipboard").json(body).send();
    for body in [
        json!({"html": "<b>x</b>", "text": "x"}),
        json!({"text": "t", "files": ["a"]}),
        json!({"files": ["a", "", 3, "b"]}),
        json!({"files": ["a"], "paste": true, "x": 0.25, "y": 0.5, "display": "DP-1",
               "windowId": "w", "relX": 4, "winW": 800}),
        json!({"files": ["a"], "paste": true}),
    ] {
        assert_eq!(write(body).json(), json!({}));
    }
    write(json!([])).assert(400, "Invalid JSON body");
    write(json!({"html": 1})).assert(400, "Expected clipboard text, html, or files");
    write(json!({"files": []})).assert(400, "No valid files found.");

    let target = host
        .tailnet("GET", "/api/drop-target?x=0.5&y=0.25&display=DP-1")
        .send();
    assert_eq!(target.json()["kind"], "downloads");
    assert_eq!(target.json()["pasteShortcut"], "Ctrl+V");
    let posted = host
        .tailnet("POST", "/api/drop-target")
        .json(json!({"x": 1, "y": 0}))
        .send();
    assert_eq!(posted.status, 200);
    for path in [
        "/api/drop-target?x=1",
        "/api/drop-target?x=inf&y=0",
        "/api/drop-target",
    ] {
        host.tailnet("GET", path)
            .send()
            .assert(400, "Supply finite x and y coordinates.");
    }

    assert_eq!(
        host.backend.calls.lock().unwrap().as_slice(),
        [
            r#"Html { html: "<b>x</b>", text: "x" }"#,
            r#"Text("t")"#,
            r#"Files { paths: ["a", "b"], paste: None }"#,
            "Files { paths: [\"a\"], paste: Some(PasteAt { x: 0.25, y: 0.5, \
             display: Some(\"DP-1\"), window: Some(TrackedWindow { id: \"w\", rel_x: 4, \
             rel_y: -1, width: 800, height: 0 }), interacted: false }) }",
            r#"Files { paths: ["a"], paste: None }"#,
            r#"drop 0.5 0.25 Some("DP-1")"#,
            "drop 1 0 None",
        ]
    );
}

#[test]
fn uploads_stream_to_the_backend() {
    let mut setup = setup();
    // Uploads are not bound by the body limit or its overall deadline.
    setup.config.limits.body = Duration::from_millis(200);
    let host = setup.start();
    let data = vec![3_u8; 6 * 1024 * 1024];
    let reply = host
        .tailnet("POST", "/api/files/upload")
        .header("X-Filename", "na%C3%AFve%20..%2F.txt")
        .header("X-Destination", "Desktop")
        .header("X-Transfer-Id", "t1")
        .body(data.clone())
        .send();
    assert_eq!(reply.status, 200, "{}", reply.text());
    let result: api::UploadResult = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(result.size, data.len() as u64);
    assert_eq!(result.name, "naïve ../.txt");
    assert_eq!(result.destination, "desktop");
    assert_eq!(host.backend.uploads.lock().unwrap()[0].1, data);

    // Slower than the body deadline, in chunks.
    let call = host.tailnet("POST", "/api/files/upload");
    let mut stream = call.connect().unwrap();
    write!(stream, "{}Transfer-Encoding: chunked\r\n\r\n", call.head()).unwrap();
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(100));
        stream.write_all(b"2\r\nab\r\n").unwrap();
    }
    stream.write_all(b"0\r\n\r\n").unwrap();
    let reply = read_reply(&mut stream).unwrap();
    assert_eq!(reply.json()["size"], 10);
    assert_eq!(reply.json()["name"], "file");
    assert_eq!(reply.json()["destination"], "downloads");

    for header in ["X-Filename", "X-Relative-Path", "X-Destination-Path"] {
        for value in ["a%00b", "a%0Ab", "%ff"] {
            host.tailnet("POST", "/api/files/upload")
                .header(header, value)
                .send()
                .assert(400, "Invalid upload header");
        }
    }
    assert_eq!(host.backend.uploads.lock().unwrap().len(), 2);

    // Cut off half way: the backend is told.
    let mut stream = call.connect().unwrap();
    write!(stream, "{}Content-Length: 100\r\n\r\nhalf", call.head()).unwrap();
    drop(stream);
    eventually("the upload fails", || {
        host.backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "upload cut off: file")
    });
}

#[test]
fn downloads() {
    let host = setup().start();
    let get = |token: &str| {
        host.tailnet("GET", &format!("/api/files/download?token={token}"))
            .send()
    };
    let file = get(DOWNLOAD_TOKEN);
    assert_eq!(file.status, 200);
    assert_eq!(file.body, vec![7_u8; 3 * 1024 * 1024]);
    assert_eq!(
        file.header("Content-Type"),
        Some("application/octet-stream")
    );
    assert_eq!(file.header("X-Frame-Options"), Some("DENY"));
    assert_eq!(
        file.header("Content-Disposition"),
        Some("attachment; filename=\"big _file_.bin\"; filename*=UTF-8''big%20%22file%22.bin")
    );
    let gone = "File is no longer available.";
    for token in [
        "",
        "abc",
        &DOWNLOAD_TOKEN.to_uppercase(),
        &DOWNLOAD_TOKEN.replace('0', "g"),
        &DOWNLOAD_TOKEN.replace('0', "1"),
    ] {
        get(token).assert(404, gone);
    }
}

#[test]
fn unlocking() {
    let host = setup().start();
    let unlock = |body: &str| host.tailnet("POST", "/api/unlock").body(body).send();
    let code = |reply: &Reply| reply.json()["code"].as_str().unwrap().to_owned();

    for body in ["", "{}", r#"{"password":""}"#, r#"{"password":"a","x":1}"#] {
        let reply = unlock(body);
        reply.assert(400, "Enter your password.");
        assert_eq!(code(&reply), "unlock-password");
    }
    let good = json!({"password": PASSWORD}).to_string();
    host.backend.locked.store(true, Ordering::SeqCst);
    let reply = unlock(&good);
    assert_eq!((reply.status, reply.json()), (200, json!({})));
    assert_eq!(reply.header("Cache-Control"), Some("no-store"));
    assert!(!host.backend.locked.load(Ordering::SeqCst));

    for _ in 0..5 {
        let reply = unlock(r#"{"password":"guess"}"#);
        reply.assert(401, "Incorrect password. Try again.");
        assert_eq!(code(&reply), "unlock-incorrect");
    }
    // Even the right one now.
    let reply = unlock(&good);
    reply.assert(429, "Too many attempts. Try again in a minute.");
    assert_eq!(code(&reply), "unlock-limited");
    assert_eq!(host.backend.calls.lock().unwrap().len(), 6);
}

/// A host with only what it needs to be viewed.
struct Bare;

impl Backend for Bare {
    fn desktop_status(&self) -> api::DesktopStatus {
        api::DesktopStatus::default()
    }

    fn displays(&self) -> Vec<api::Display> {
        Vec::new()
    }

    fn negotiate(&self, _: Offer) -> Result<Negotiated, Error> {
        Err(Error::negotiation("never"))
    }
}

#[test]
fn what_a_backend_lacks_is_said_so() {
    let fixture = setup();
    let services = Services {
        tailscale: fixture.tailscale.clone(),
        peers: fixture.peers.clone(),
        lan: fixture.lan.clone(),
    };
    let server = Server::start_with(fixture.config.clone(), Arc::new(Bare), services).unwrap();
    let call = |method: &str, path: &str| {
        Call::new(server.port(), method, path)
            .header("Host", TAILNET_HOST)
            .header("X-Forwarded-For", VIEWER)
    };
    let unsupported = "Not supported by this host.";
    call("GET", "/api/clipboard")
        .send()
        .assert(501, unsupported);
    call("POST", "/api/clipboard")
        .json(json!({"text": "x"}))
        .send()
        .assert(501, unsupported);
    call("GET", "/api/drop-target?x=0&y=0")
        .send()
        .assert(501, unsupported);
    call("POST", "/api/files/upload")
        .send()
        .assert(501, unsupported);
    call("POST", "/api/displays")
        .send()
        .assert(501, unsupported);
    call(
        "GET",
        &format!("/api/files/download?token={DOWNLOAD_TOKEN}"),
    )
    .send()
    .assert(404, "File is no longer available.");
    call("POST", "/api/unlock")
        .json(json!({"password": "x"}))
        .send()
        .assert(409, "Unlock this desktop on the host.");
    let status = call("GET", "/api/status").send().json();
    assert_eq!(status["screenRecording"], false);
    assert_eq!(status["canUnlock"], false);
}

fn peers(host: &Host, query: &str) -> (Vec<api::Peer>, bool) {
    let reply = host.tailnet("GET", &format!("/api/peers{query}")).send();
    assert_eq!(reply.status, 200);
    let complete = reply.header(api::DISCOVERY_COMPLETE_HEADER).unwrap() == "1";
    (serde_json::from_slice(&reply.body).unwrap(), complete)
}

#[test]
fn peers_are_the_hosts_that_answer() {
    let host = setup().start();
    let device = |name: &str| format!("https://{name}.tail1234.ts.net:7443/api/device");
    {
        let mut status = host.tailscale.status.lock().unwrap();
        status.peers = vec![
            node("n1", "zed", "linux", "100.64.0.3", true),
            node("n2", "amy", "windows", "100.64.0.4", true),
            node("n3", "phone", "iOS", "100.64.0.5", true),
            node("n4", "off", "linux", "100.64.0.6", false),
            node("n5", "other", "linux", "100.64.0.7", true),
            node("n6", "silent", "macOS", "100.64.0.8", true),
            node("n7", "exit", "linux", "100.64.0.10", true),
        ];
        status.peers[6].mullvad_exit_node = true;
    }
    // The server holds the status it saw at the start until it looks again.
    let host = {
        let Host {
            server,
            config,
            tailscale,
            backend,
            peers,
            lan,
            dir,
        } = host;
        drop(server);
        Setup {
            config,
            tailscale,
            backend,
            peers,
            lan,
            dir,
        }
        .start()
    };
    for name in ["zed", "amy", "phone", "off", "exit"] {
        host.peers.answer(
            &device(name),
            200,
            json!({"service": "tailremote", "name": name.to_uppercase(), "deviceType": "laptop",
                   "deviceId": "0123456789abcdef", "viewing": name == "amy"}),
        );
    }
    host.peers
        .answer(&device("other"), 200, json!({"service": "printer"}));

    let (list, complete) = peers(&host, "");
    assert!(complete);
    let names: Vec<&str> = list.iter().map(|peer| peer.name.as_str()).collect();
    assert_eq!(names, ["AMY", "ZED"]);
    let amy = &list[0];
    assert_eq!(amy.url, "https://amy.tail1234.ts.net:7443");
    assert_eq!(amy.device_id.as_deref(), Some("0123456789abcdef"));
    assert_eq!((amy.device_type.as_str(), amy.viewing), ("laptop", true));
    assert_eq!(amy.network_path.as_deref(), Some("relay:fra"));
    assert!(amy.available && amy.latency_ms.is_some());
    let asked: Vec<String> = host
        .peers
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.url.clone())
        .collect();
    assert_eq!(asked.len(), 4, "{asked:?}");

    // Kept for a few seconds, unless asked to refresh.
    peers(&host, "");
    assert_eq!(host.peers.requests.lock().unwrap().len(), 4);
    peers(&host, "?refresh=1");
    eventually("a second sweep", || {
        host.peers.requests.lock().unwrap().len() == 8
    });
}

#[test]
fn a_slow_sweep_does_not_hold_the_request() {
    let host = setup().start();
    *host.peers.delay.lock().unwrap() = Duration::from_secs(3);
    let start = std::time::Instant::now();
    assert_eq!(peers(&host, ""), (Vec::new(), false));
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    // Nor stopping.
    let Host { server, .. } = host;
    let start = std::time::Instant::now();
    server.unwrap().stop();
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn without_tailscale_there_are_no_peers() {
    let setup = setup();
    setup.tailscale.status.lock().unwrap().running = false;
    let host = setup.start();
    // Tailnet requests are still checked against the name; local ones work.
    let reply = host.local("GET", "/api/peers").send();
    assert_eq!(reply.json(), json!([]));
    assert_eq!(reply.header(api::DISCOVERY_COMPLETE_HEADER), Some("1"));
    assert!(host.peers.requests.lock().unwrap().is_empty());
    assert!(host.server().url().starts_with("http://127.0.0.1:"));
    assert!(host.tailscale.calls.lock().unwrap().is_empty());
}

#[test]
fn a_failed_serve_is_reported_and_tried_again() {
    let setup = setup();
    *setup.tailscale.serve_error.lock().unwrap() =
        Some("Serve is not enabled.\nVisit\u{1b}[2J here".to_owned());
    let host = setup.start();
    let local = format!("http://127.0.0.1:{}", host.port());
    let status = host.local("GET", "/api/status").send().json();
    assert_eq!(
        status["networkError"],
        "Serve is not enabled. Visit[2J here"
    );
    assert_eq!(status["url"], local);

    *host.tailscale.serve_error.lock().unwrap() = None;
    eventually("serving after all", || {
        host.server().url() == TAILNET_ORIGIN
    });
    assert_eq!(host.server().handle().network_error(), "");
    assert_eq!(host.tailscale.calls.lock().unwrap().len(), 2);
}

#[test]
fn it_can_leave_serving_to_others() {
    let mut setup = setup();
    setup.config.no_serve = true;
    let host = setup.start();
    assert_eq!(host.server().url(), TAILNET_ORIGIN);
    assert_eq!(host.tailnet("GET", "/api/device").send().status, 200);
    let Host {
        server, tailscale, ..
    } = host;
    server.unwrap().stop();
    assert!(tailscale.calls.lock().unwrap().is_empty());
}

#[test]
fn a_tailnet_without_names_admits_nobody_from_it() {
    let setup = setup();
    setup.tailscale.status.lock().unwrap().dns_name = String::new();
    let host = setup.start();
    host.tailnet("GET", "/api/device")
        .send()
        .assert(403, "Unknown host.");
    let status = host.local("GET", "/api/status").send().json();
    assert_eq!(status["networkError"], "Tailscale MagicDNS URL unavailable");
}

#[test]
fn transfers_make_room_while_video_is_congested() {
    let host = setup().start();
    let download = || {
        let start = std::time::Instant::now();
        let path = format!("/api/files/download?token={DOWNLOAD_TOKEN}");
        let file = host.tailnet("GET", &path).send();
        assert_eq!(file.body.len(), 3 * 1024 * 1024);
        start.elapsed()
    };
    let upload = || {
        let start = std::time::Instant::now();
        let reply = host
            .tailnet("POST", "/api/files/upload")
            .body(vec![1; 3 * 1024 * 1024])
            .send();
        assert_eq!(reply.json()["size"], 3 * 1024 * 1024);
        start.elapsed()
    };
    // 3 MiB at 2 MiB/s is one and a half seconds.
    let slow = Duration::from_millis(1200);

    // With nothing to make room for, the limit does not last.
    host.server().handle().note_congestion();
    std::thread::sleep(Duration::from_millis(1300));
    assert!(download() < slow);

    host.view();
    *host.backend.session(0).state.lock().unwrap() = SessionState::Connected;
    assert!(download() < slow);
    host.server().handle().note_congestion();
    let taken = download();
    assert!(taken >= slow, "{taken:?}");
    host.server().handle().note_congestion();
    let taken = upload();
    assert!(taken >= slow, "{taken:?}");
}
