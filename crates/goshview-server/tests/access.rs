//! Who is let in on the loopback listener.

mod common;

use std::sync::atomic::Ordering;

use common::*;
use goshview_proto::api;

const PRIVATE: &str = "Private connection required.";
const UNKNOWN: &str = "Unknown host.";
const ORIGIN: &str = "Open this action from TailRemote.";

#[test]
fn a_program_on_the_host_needs_the_key_and_the_loopback_name() {
    let host = setup().start();
    let status = host.local("GET", "/api/status").send();
    assert_eq!(status.status, 200);
    let body = status.json();
    assert_eq!(body["localSettings"], true);
    assert_eq!(body["sameDevice"], true);
    assert!(body["direct"]["token"].is_string());
    assert_eq!(status.header("Cache-Control"), Some("no-store"));
    assert_eq!(status.header("X-Content-Type-Options"), Some("nosniff"));

    let base = || host.local("GET", "/api/status");
    let key = host.local_key();
    let wrong_key = key.replace(|c: char| c.is_ascii_digit(), "a");
    for call in [
        base().without(api::LOCAL_KEY_HEADER),
        base().replace(api::LOCAL_KEY_HEADER, &wrong_key),
        base().replace(api::LOCAL_KEY_HEADER, &key[..63]),
        base().replace(api::LOCAL_KEY_HEADER, ""),
        base().replace("Host", &format!("localhost:{}", host.port())),
        base().replace("Host", "127.0.0.1"),
    ] {
        call.send().assert(403, PRIVATE);
    }
    // Something forwarded is never local, key or not.
    base()
        .header("X-Forwarded-For", VIEWER)
        .send()
        .assert(403, UNKNOWN);
}

#[test]
fn a_tailnet_viewer_is_admitted() {
    let host = setup().start();
    let status = host.tailnet("GET", "/api/status").send();
    assert_eq!(status.status, 200);
    let body = status.json();
    assert_eq!(body["localSettings"], false);
    assert_eq!(body["sameDevice"], false);
    assert_eq!(body["url"], TAILNET_ORIGIN);
    assert_eq!(body["networkError"], "");
    assert!(body.get("direct").is_none(), "the token is not for them");
    let device = host.tailnet("GET", "/api/device").send().json();
    assert_eq!(device["service"], "tailremote");
    assert_eq!(device["name"], "desk");
    assert_eq!(device["deviceId"].as_str().unwrap().len(), 32);
    assert_eq!(device["viewing"], false);
    host.tailnet_from("fd7a:115c:a1e0::5", "GET", "/api/device")
        .send()
        .json();
    assert_eq!(
        host.tailscale.calls.lock().unwrap().as_slice(),
        [format!("serve {} 7443", host.port())]
    );
}

#[test]
fn forwarded_requests_must_come_from_the_daemon_with_a_tailnet_address() {
    let host = setup().start();
    let get = || host.tailnet("GET", "/api/device");

    get().without("X-Forwarded-For").send().assert(403, PRIVATE);
    for bad in ["", "unknown", "100.64.0.2:80", "100.64.0.2, "] {
        get()
            .replace("X-Forwarded-For", bad)
            .send()
            .assert(403, PRIVATE);
    }
    for outside in [
        "192.168.1.9",
        "8.8.8.8",
        "127.0.0.1",
        "100.128.0.1",
        "fd7a:115c:a1e1::1",
        "::ffff:100.64.0.2",
    ] {
        get()
            .replace("X-Forwarded-For", outside)
            .send()
            .assert(403, UNKNOWN);
    }
    // Only the last address is the proxy's word; a client can send the rest.
    for (forwarded, admitted) in [
        ("8.8.8.8, 100.64.0.2", true),
        ("100.64.0.2, 8.8.8.8", false),
    ] {
        let reply = get().replace("X-Forwarded-For", forwarded).send();
        assert_eq!(reply.status == 200, admitted, "{forwarded}");
    }
    get()
        .header("X-Forwarded-For", "8.8.8.8")
        .send()
        .assert(403, UNKNOWN);
    assert_eq!(
        get()
            .replace("X-Forwarded-For", "8.8.8.8")
            .header("X-Forwarded-For", VIEWER)
            .send()
            .status,
        200
    );

    for name in [
        "desk.tail1234.ts.net",
        "desk.tail1234.ts.net:443",
        "evil.example:7443",
        "desk.tail1234.ts.net.evil.example:7443",
    ] {
        get().replace("Host", name).send().assert(403, UNKNOWN);
    }

    host.tailscale.trusted.store(false, Ordering::SeqCst);
    get().send().assert(403, PRIVATE);
}

#[cfg(target_os = "linux")]
#[test]
fn the_kernel_says_our_connections_are_not_the_daemons() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let host = setup().start();
    host.tailscale.ask_the_kernel.store(true, Ordering::SeqCst);
    host.tailnet("GET", "/api/device")
        .send()
        .assert(403, PRIVATE);
}

#[test]
fn funnel_requests_are_refused_however_they_look() {
    let host = setup().direct().start();
    for call in [
        host.local("GET", "/api/status"),
        host.tailnet("GET", "/api/status"),
        host.direct("GET", "/api/status"),
        host.stranger("POST", "/api/auth"),
    ] {
        call.header("Tailscale-Funnel-Request", "?1")
            .send()
            .assert(403, "Private connection required.");
    }
}

#[test]
fn a_host_header_is_required_once() {
    let host = setup().direct().start();
    for port in [host.port(), host.direct_port()] {
        let call = Call::new(port, "GET", "/api/status");
        call.send().assert(403, "Host header required.");
        Call::new(port, "GET", "/api/status")
            .header("Host", "")
            .send()
            .assert(403, "Host header required.");
    }
    host.tailnet("GET", "/api/status")
        .header("Host", "evil.example")
        .send()
        .assert(400, "Bad request");
}

#[test]
fn other_origins_cannot_change_anything() {
    let host = setup().direct().start();
    let local_origin = format!("http://127.0.0.1:{}", host.port());
    let direct_origin = format!("http://192.168.1.5:{}", host.direct_port());
    type Make<'a> = Box<dyn Fn(&str) -> Call + 'a>;
    let kinds: [(Make, &str); 3] = [
        (
            Box::new(|method| host.local(method, "/api/control-state")),
            &local_origin,
        ),
        (
            Box::new(|method| host.tailnet(method, "/api/control-state")),
            TAILNET_ORIGIN,
        ),
        (
            Box::new(|method| host.direct(method, "/api/control-state")),
            &direct_origin,
        ),
    ];
    for (call, origin) in &kinds {
        for method in ["POST", "DELETE", "PUT", "PATCH"] {
            for bad in [
                "http://evil.example",
                "null",
                &format!("{origin}.evil.example"),
                &origin.replace("http", "ftp"),
            ] {
                call(method)
                    .header("Origin", bad)
                    .send()
                    .assert(403, ORIGIN);
            }
        }
        // A second Origin does not slip past.
        call("POST")
            .header("Origin", origin)
            .header("Origin", "http://evil.example")
            .send()
            .assert(403, ORIGIN);
        for allowed in [origin.to_string(), origin.to_uppercase(), String::new()] {
            assert_eq!(call("POST").header("Origin", &allowed).send().status, 200);
        }
        assert_eq!(call("POST").send().status, 200);
        // Reading is not changing.
        let read = call("GET").header("Origin", "http://evil.example").send();
        assert_eq!(read.status, 200);
    }
    // Unlocking and signing in are changes too.
    host.tailnet("POST", "/api/unlock")
        .header("Origin", "https://evil.example")
        .json(serde_json::json!({"password": PASSWORD}))
        .send()
        .assert(403, ORIGIN);
    host.stranger("POST", "/api/auth")
        .header("Origin", "http://evil.example")
        .json(serde_json::json!({"token": "AB01CD"}))
        .send()
        .assert(403, ORIGIN);
    assert!(host.backend.calls.lock().unwrap().is_empty());
}

#[test]
fn unknown_paths_are_not_found() {
    let host = setup().start();
    for (path, message) in [
        ("/api/nothing", "Endpoint not implemented"),
        ("/api/wake", "Endpoint not implemented"),
        ("/api/update/install", "Endpoint not implemented"),
        ("/api/auth", "Endpoint not implemented"),
        ("/", "Not found"),
        ("/T/AB01CD", "Not found"),
        ("/index.html", "Not found"),
    ] {
        host.tailnet("POST", path).send().assert(404, message);
    }
}
