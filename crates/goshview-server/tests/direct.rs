//! The direct network listener: the token, the cookie, guessing, and turning
//! it on, off and elsewhere. Everything binds loopback here.

mod common;

use std::net::{Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use common::*;
use goshview_proto::api;
use goshview_server::backend::SessionState;
use goshview_server::{CloseReason, Settings};
use serde_json::json;

const AUTH_REQUIRED: &str = "Authentication required.";
const WRONG: &str = "Invalid access token.";
const LIMITED: &str = "Too many failed attempts. Try again in a minute.";
const CLEARED: &str = "tr_auth=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0";

fn sign_in(host: &Host, token: &str) -> Reply {
    host.stranger("POST", "/api/auth")
        .json(json!({"token": token}))
        .send()
}

/// A port to start a listener on. It comes from below the range the system hands
/// out by itself, so that no socket of a test running alongside takes it first.
fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let base = 20000 + (std::process::id() % 99) as u16 * 100;
    loop {
        let port = base + NEXT.fetch_add(1, Ordering::Relaxed);
        if TcpListener::bind(("0.0.0.0", port)).is_ok() {
            return port;
        }
    }
}

#[test]
fn nothing_answers_without_the_token() {
    let host = setup().direct().start();
    for (method, path) in [
        ("GET", "/api/status"),
        ("GET", "/api/device"),
        ("GET", "/api/clipboard"),
        ("POST", "/api/offer"),
        ("POST", "/api/unlock"),
        ("POST", "/api/direct"),
        ("POST", "/api/files/upload"),
        ("GET", "/api/files/download?token=x"),
        ("GET", "/api%2Fstatus"),
    ] {
        let reply = host.stranger(method, path).send();
        reply.assert(401, AUTH_REQUIRED);
        assert_eq!(reply.json()["authRequired"], true);
        assert_eq!(reply.header("Set-Cookie"), None);
    }
    // The local key opens nothing here, and neither does pretending to forward.
    host.stranger("GET", "/api/status")
        .replace("Host", &format!("127.0.0.1:{}", host.direct_port()))
        .header(api::LOCAL_KEY_HEADER, &host.local_key())
        .header("X-Forwarded-For", VIEWER)
        .send()
        .assert(401, AUTH_REQUIRED);
    assert!(host.backend.calls.lock().unwrap().is_empty());
    assert!(host.backend.offers.lock().unwrap().is_empty());
}

#[test]
fn a_typed_token_becomes_a_cookie() {
    let host = setup().direct().start();
    let reply = sign_in(&host, "AB01CE");
    reply.assert(401, WRONG);
    assert_eq!(reply.header("Set-Cookie"), None);
    for typed in ["AB01CD", "ab01cd", " ab-oL cd "] {
        let reply = sign_in(&host, typed);
        assert_eq!(reply.status, 200, "{typed}");
        assert_eq!(
            reply.header("Set-Cookie"),
            Some("tr_auth=AB01CD; HttpOnly; SameSite=Strict; Path=/; Max-Age=31536000")
        );
    }
    let status = host
        .stranger("GET", "/api/status")
        .header("Cookie", "other=1; tr_auth=AB01CD")
        .send();
    assert_eq!(status.status, 200);
    assert_eq!(status.json()["localSettings"], false);
    assert!(status.json().get("direct").is_none());
    // The cookie is matched exactly.
    for cookie in [
        "tr_auth=ab01cd",
        "tr_auth=AB01CD0",
        "tr_auth=",
        "TR_AUTH=AB01CD",
    ] {
        let reply = host
            .stranger("GET", "/api/status")
            .header("Cookie", cookie)
            .send();
        reply.assert(401, AUTH_REQUIRED);
    }
    for body in ["", "{}", "[]", r#"{"token":1}"#, r#"{"token":""}"#] {
        host.stranger("POST", "/api/auth")
            .from(Ipv4Addr::new(127, 0, 0, 9))
            .body(body)
            .send();
    }
}

#[test]
fn a_stale_cookie_is_taken_back() {
    let host = setup().direct().start();
    let reply = host
        .stranger("GET", "/api/status")
        .header("Cookie", "tr_auth=OLD000")
        .send();
    reply.assert(401, AUTH_REQUIRED);
    assert_eq!(reply.header("Set-Cookie"), Some(CLEARED));
}

#[test]
fn five_wrong_tokens_shut_an_address_out_for_a_minute() {
    let host = setup().direct().start();
    for _ in 0..5 {
        sign_in(&host, "ZZZZZZ").assert(401, WRONG);
    }
    for reply in [
        sign_in(&host, "ZZZZZZ"),
        sign_in(&host, "AB01CD"),
        host.direct("GET", "/api/status").send(),
    ] {
        reply.assert(429, LIMITED);
        assert_eq!(reply.json()["authRequired"], true);
        let wait: u64 = reply.header("Retry-After").unwrap().parse().unwrap();
        assert!((1..=60).contains(&wait));
    }
    // Others are not affected, and neither is the tailnet.
    let other = Ipv4Addr::new(127, 0, 0, 2);
    assert_eq!(
        host.stranger("POST", "/api/auth")
            .from(other)
            .json(json!({"token": "AB01CD"}))
            .send()
            .status,
        200
    );
    assert_eq!(host.tailnet("GET", "/api/status").send().status, 200);
}

#[test]
fn cookie_guesses_count_too() {
    let host = setup().direct().start();
    let guess = || {
        host.stranger("GET", "/anything")
            .header("Cookie", "tr_auth=ZZZZZZ")
            .send()
    };
    for _ in 0..4 {
        guess().assert(404, "Not found");
    }
    let fifth = guess();
    fifth.assert(429, LIMITED);
    assert_eq!(fifth.header("Set-Cookie"), Some(CLEARED));
    host.direct("GET", "/api/status")
        .send()
        .assert(429, LIMITED);
}

#[test]
fn guesses_at_once_are_not_five_each() {
    let host = setup().direct().start();
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let guesses: Vec<_> = (0..16)
            .map(|_| scope.spawn(|| sign_in(&host, "ZZZZZZ").status))
            .collect();
        guesses.into_iter().map(|g| g.join().unwrap()).collect()
    });
    assert_eq!(
        statuses.iter().filter(|&&s| s == 401).count(),
        5,
        "{statuses:?}"
    );
    assert_eq!(statuses.iter().filter(|&&s| s == 429).count(), 11);
}

#[test]
fn a_hundred_failures_from_anywhere_stop_strangers() {
    let host = setup().direct().start();
    let known = Ipv4Addr::new(127, 0, 1, 1);
    let from = |address, token: &str| {
        host.stranger("POST", "/api/auth")
            .from(address)
            .json(json!({"token": token}))
            .send()
            .status
    };
    assert_eq!(from(known, "AB01CD"), 200);
    for i in 0..100 {
        let address = Ipv4Addr::new(127, 0, 2, 1 + (i / 4));
        assert_eq!(from(address, "ZZZZZZ"), 401, "{i}");
    }
    assert_eq!(from(Ipv4Addr::new(127, 0, 3, 1), "AB01CD"), 429);
    assert_eq!(from(known, "AB01CD"), 200);
}

#[test]
fn programs_on_the_host_manage_it_and_strangers_on_the_tailnet_do_not() {
    let host = setup().direct().start();
    host.tailnet("POST", "/api/direct")
        .json(json!({"enabled": false}))
        .send()
        .assert(403, "Local access required.");
    let reply = host.local("POST", "/api/direct").body("nonsense").send();
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"enabled": true, "port": host.direct_port(), "token": "AB01CD"})
    );
}

#[test]
fn bad_ports_are_refused() {
    let host = setup().direct().start();
    let bad = "Port must be between 1024 and 65535 (excluding 7443 and 17581).";
    for port in [
        json!(80),
        json!(7443),
        json!(17581),
        json!(65536),
        json!(host.port()),
        json!(1024.5),
        json!("8000"),
        json!(null),
        json!(-1),
    ] {
        host.local("POST", "/api/direct")
            .json(json!({"port": port}))
            .send()
            .assert(400, bad);
    }
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let message = format!("Failed to bind Direct Network port {port}.");
    host.local("POST", "/api/direct")
        .json(json!({"port": port, "rotateToken": true}))
        .send()
        .assert(500, &message);
    // Nothing changed.
    assert_eq!(host.token(), "AB01CD");
    assert_eq!(host.direct("GET", "/api/status").send().status, 200);
    let status = host.local("GET", "/api/status").send().json();
    assert_eq!(status["direct"]["error"], message);
}

/// Two viewers, one over each network, both connected.
fn both_view(host: &Host) -> (String, String) {
    let tailnet = host.view();
    let reply = host.direct("POST", "/api/offer").json(offer()).send();
    assert_eq!(reply.status, 200, "{}", reply.text());
    let direct = reply.json()["sessionID"].as_str().unwrap().to_owned();
    for index in 0..2 {
        *host.backend.session(index).state.lock().unwrap() = SessionState::Connected;
    }
    (tailnet, direct)
}

#[test]
fn a_new_token_ends_direct_access() {
    let host = setup().direct().start();
    both_view(&host);
    let old_cookie = format!("tr_auth={}", host.token());
    // The viewer on the direct network may rotate it too.
    let reply = host
        .direct("POST", "/api/direct")
        .json(json!({"rotate": true}))
        .send();
    assert_eq!(reply.status, 200, "{}", reply.text());
    let token = reply.json()["token"].as_str().unwrap().to_owned();
    assert_ne!(token, "AB01CD");
    assert_eq!(token.len(), 6);
    assert!(host.backend.session(0).closed.lock().unwrap().is_empty());
    assert_eq!(
        *host.backend.session(1).closed.lock().unwrap(),
        [CloseReason::Revoked]
    );
    host.stranger("GET", "/api/status")
        .header("Cookie", &old_cookie)
        .send()
        .assert(401, AUTH_REQUIRED);
    assert_eq!(sign_in(&host, &token).status, 200);
    assert_eq!(
        Settings::new(&host.dir.0).direct().token,
        Some(token.clone())
    );
}

#[test]
fn rotating_cuts_off_direct_uploads() {
    use std::io::Write;

    let host = setup().direct().start();
    let upload = host.direct("POST", "/api/files/upload");
    let mut stream = upload.connect().unwrap();
    write!(stream, "{}Content-Length: 1000\r\n\r\nhalf", upload.head()).unwrap();
    eventually("the upload starts", || {
        host.backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call == "upload started")
    });
    host.local("POST", "/api/direct")
        .json(json!({"rotate": true}))
        .send();
    assert!(closes(&mut stream, Duration::from_secs(5)));
    eventually("the backend sees it fail", || {
        host.backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("upload cut off"))
    });
}

#[test]
fn turning_it_off_and_on_and_moving_it() {
    let host = setup().direct().start();
    both_view(&host);
    let first = host.direct_port();
    let change = |body| {
        let reply = host.local("POST", "/api/direct").json(body).send();
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    };

    let off = change(json!({"enabled": false}));
    assert_eq!(off["enabled"], false);
    assert!(connect(None, first).is_err(), "still listening");
    assert_eq!(
        *host.backend.session(1).closed.lock().unwrap(),
        [CloseReason::Revoked]
    );
    assert_eq!(Settings::new(&host.dir.0).direct().enabled, Some(false));

    let port = free_port();
    let on = change(json!({"enabled": true, "port": port}));
    assert_eq!(
        on,
        json!({"enabled": true, "port": port, "token": "AB01CD"})
    );
    assert_eq!(host.direct("GET", "/api/status").send().status, 200);
    let saved = Settings::new(&host.dir.0).direct();
    assert_eq!((saved.enabled, saved.port), (Some(true), Some(port)));

    // Moving it from the connection that is on it still gets an answer.
    let next = free_port();
    let reply = host
        .direct("POST", "/api/direct")
        .json(json!({"port": next}))
        .send();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["port"], next);
    assert!(connect(None, port).is_err());
    assert_eq!(host.direct("GET", "/api/status").send().status, 200);
}

#[test]
fn access_withdrawn_during_an_offer_refuses_it() {
    let host = setup().direct().start();
    let handle = host.server().handle();
    *host.backend.during_negotiate.lock().unwrap() = Some(Box::new(move || {
        handle
            .set_direct(api::DirectRequest {
                rotate_token: true,
                ..Default::default()
            })
            .unwrap();
    }));
    // The offer's own connection is cut with the others.
    let reply = host.direct("POST", "/api/offer").json(offer()).try_send();
    assert!(reply.is_none(), "{reply:?}");
    eventually("the offer is refused", || {
        !host.backend.sessions.lock().unwrap().is_empty()
            && !host.backend.session(0).closed.lock().unwrap().is_empty()
    });
    let session = host.backend.session(0);
    assert_eq!(*session.closed.lock().unwrap(), [CloseReason::Rejected]);
    assert!(!session.started.load(Ordering::SeqCst));
    assert_eq!(host.server().handle().session_count(), 0);
}

#[test]
fn peers_are_for_the_tailnet_only() {
    let host = setup().direct().start();
    host.direct("GET", "/api/peers")
        .send()
        .assert(403, "Tailnet access required.");
    assert!(host.peers.requests.lock().unwrap().is_empty());
}

#[test]
fn on_by_default_only_without_tailscale_and_the_token_lasts() {
    let with_tailscale = setup().start();
    assert!(!with_tailscale.server().handle().direct().unwrap().enabled);
    assert_eq!(Settings::new(&with_tailscale.dir.0).direct().token, None);

    let mut without = setup();
    let dir = without.dir.0.clone();
    {
        let mut status = without.tailscale.status.lock().unwrap();
        *status = Default::default();
        status.error = "tailscale CLI not found".to_owned();
    }
    without.config.direct_default_port = free_port();
    let tailscale = without.tailscale.clone();
    let config = without.config.clone();
    let first = without.start();
    let token = first.token();
    let status = first.server().handle().direct().unwrap();
    assert!(status.enabled);
    assert_eq!(status.port, config.direct_default_port);
    assert_eq!(Settings::new(&dir).direct().token, Some(token.clone()));
    assert!(first.server().url().starts_with("http://127.0.0.1:"));

    let Host {
        server, dir: kept, ..
    } = first;
    drop(server);
    let mut again = setup();
    again.config = config;
    again.tailscale = tailscale;
    let second = again.start();
    assert_eq!(second.token(), token);
    drop(second);
    drop(kept);
}

#[test]
fn a_saved_choice_without_a_token_gets_one_that_lasts() {
    let setup = setup();
    let port = free_port();
    let seed = json!({"directNetwork": {"enabled": true, "port": port}, "shareTab": "direct"});
    let settings = Settings::new(&setup.dir.0);
    // Creates the directory and file as the server would.
    settings.save_share_tab_is_direct(true).unwrap();
    std::fs::write(setup.dir.0.join("settings.json"), seed.to_string()).unwrap();
    let host = setup.start();
    assert_eq!(host.direct_port(), port);
    let saved = Settings::new(&host.dir.0);
    assert_eq!(saved.direct().token, Some(host.token()));
    assert_eq!(saved.direct().port, Some(port));
    assert!(saved.share_tab_is_direct());
}

#[test]
fn direct_mode_is_the_listener_itself() {
    let mut setup = setup();
    setup.config.direct_mode = true;
    let host = setup.start();
    let token = host.token();
    assert_eq!(token.len(), 6);
    assert!(host.server().url().starts_with("http://127.0.0.1:"));
    assert!(host.server().url().ends_with(&format!("/t/{token}")));
    assert_eq!(host.direct_port(), host.port());
    host.stranger("GET", "/api/device")
        .send()
        .assert(401, AUTH_REQUIRED);
    // Loopback gets no special treatment.
    host.stranger("GET", "/api/device")
        .replace("Host", &format!("127.0.0.1:{}", host.port()))
        .header("X-Forwarded-For", VIEWER)
        .send()
        .assert(401, AUTH_REQUIRED);
    let device = host.direct("GET", "/api/device").send().json();
    assert!(device.get("deviceId").is_none());
    let status = host.direct("GET", "/api/status").send().json();
    assert!(status.get("deviceId").is_none() && status.get("direct").is_none());

    // Nothing is written, and Tailscale is left alone.
    assert_eq!(std::fs::read_dir(&host.dir.0).unwrap().count(), 0);
    assert!(host.tailscale.calls.lock().unwrap().is_empty());

    let reply = host
        .direct("POST", "/api/direct")
        .json(json!({"enabled": false, "rotate": true}))
        .send();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["enabled"], true, "it cannot turn itself off");
    let next = reply.json()["token"].as_str().unwrap().to_owned();
    assert_ne!(next, token);
    assert_eq!(sign_in(&host, &next).status, 200);
    assert_eq!(std::fs::read_dir(&host.dir.0).unwrap().count(), 0);
}

#[test]
fn an_unusable_configured_token_is_an_error() {
    let mut setup = setup();
    setup.config.direct_token = Some("a;b".to_owned());
    let services = goshview_server::Services {
        tailscale: setup.tailscale.clone(),
        peers: setup.peers.clone(),
        lan: setup.lan.clone(),
    };
    let result =
        goshview_server::Server::start_with(setup.config.clone(), setup.backend.clone(), services);
    assert_eq!(
        result.err().unwrap().kind(),
        std::io::ErrorKind::InvalidInput
    );
}

#[test]
fn the_local_key_lives_as_long_as_the_server() {
    let host = setup().start();
    let settings = Settings::new(&host.dir.0);
    let key = settings.local_key().unwrap();
    assert_eq!(key.len(), 64);
    let Host { server, dir, .. } = host;
    server.unwrap().stop();
    assert_eq!(Settings::new(&dir.0).local_key(), None);
}

/// A host opened to its local network, which asks no token of those on it.
fn opened(setup: Setup) -> Setup {
    let setup = setup.direct();
    Settings::new(&setup.dir.0)
        .save_direct(true, 0, "AB01CD", true)
        .unwrap();
    setup
}

#[test]
fn an_open_host_lets_the_local_network_view_and_nothing_more() {
    let host = opened(setup()).start();
    let status = host.stranger("GET", "/api/status").send();
    assert_eq!(status.status, 200, "{}", status.text());
    // Not the token, which would outlast the openness.
    assert!(!status.text().contains("AB01CD"), "{}", status.text());
    let offered = host.stranger("POST", "/api/offer").json(offer()).send();
    assert_eq!(offered.status, 200, "{}", offered.text());
    // Changing the sharing and typing at the lock screen are more than that,
    // whatever cookie comes with them.
    for (path, body) in [
        ("/api/direct", json!({"rotate": true})),
        ("/api/direct", json!({"open": false})),
        ("/api/unlock", json!({"password": "x"})),
    ] {
        for call in [host.stranger("POST", path), host.direct("POST", path)] {
            assert_eq!(call.json(body.clone()).send().status, 403, "{path}");
        }
    }
    assert_eq!(host.token(), "AB01CD");
}

#[test]
fn an_open_host_is_still_shut_to_web_pages() {
    let host = opened(setup()).start();
    // A name that a page elsewhere has pointed at this address.
    host.stranger("GET", "/api/status")
        .replace("Host", "evil.example:7444")
        .send()
        .assert(401, AUTH_REQUIRED);
    // A page of another origin, posting to the address itself.
    let posted = host
        .stranger("POST", "/api/offer")
        .header("Origin", "http://evil.example")
        .json(offer())
        .send();
    assert_eq!(posted.status, 403);
    assert!(host.backend.offers.lock().unwrap().is_empty());
}

#[test]
fn an_open_host_still_asks_for_its_password() {
    let setup = opened(setup());
    Settings::new(&setup.dir.0).set_password(PASSWORD).unwrap();
    let host = setup.start();
    let refused = host.stranger("GET", "/api/status").send();
    assert_eq!(refused.status, 401);
    assert_eq!(refused.json()["code"], api::error_code::PASSWORD_REQUIRED);
    let offered = host.stranger("POST", "/api/offer").json(offer()).send();
    assert_eq!(offered.status, 401);
    assert!(host.backend.offers.lock().unwrap().is_empty());
}

#[test]
fn only_the_host_itself_opens_and_closing_drops_who_came_in() {
    let host = setup().direct().start();
    // Not even a viewer with the token may open it to everyone.
    host.direct("POST", "/api/direct")
        .json(json!({"open": true}))
        .send()
        .assert(403, "Local access required.");
    host.stranger("GET", "/api/status")
        .send()
        .assert(401, AUTH_REQUIRED);

    let open = |open| {
        host.server()
            .handle()
            .set_direct(api::DirectRequest {
                open: Some(open),
                ..Default::default()
            })
            .unwrap()
    };
    assert!(open(true).open);
    assert_eq!(Settings::new(&host.dir.0).direct().open, Some(true));
    let offered = host.stranger("POST", "/api/offer").json(offer()).send();
    assert_eq!(offered.status, 200, "{}", offered.text());

    assert!(!open(false).open);
    assert_eq!(Settings::new(&host.dir.0).direct().open, None);
    assert_eq!(
        *host.backend.session(0).closed.lock().unwrap(),
        [CloseReason::Revoked]
    );
    host.stranger("GET", "/api/status")
        .send()
        .assert(401, AUTH_REQUIRED);
}

#[test]
fn an_open_direct_mode_prints_an_address_without_a_token() {
    let mut setup = setup();
    setup.config.direct_mode = true;
    setup.config.direct_open = true;
    let host = setup.start();
    let url = host.server().url();
    assert_eq!(url, format!("http://127.0.0.1:{}", host.port()));
    let status = host.stranger("GET", "/api/status").send();
    assert_eq!(status.status, 200, "{}", status.text());
    assert!(!status.text().contains(&host.token()));
}
