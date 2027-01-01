//! Offers and the sessions they become: who may, how many, in whose place, and
//! when they end.

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use goshview_proto::api;
use goshview_server::backend::{Codec, SessionState};
use goshview_server::{CloseReason, Error, PeerRequest};
use serde_json::{Value, json};

const OTHER: &str = "100.64.0.9";
const LOCKED: &str = "The host is locked. Unlock it on the host, then reconnect.";
const REVERSE: &str = "The other desktop is controlling this one.";
const PROBE: &str = "https://lap.tail1234.ts.net:7443/api/control-state";

fn offer_with(extra: Value) -> Value {
    let mut body = offer();
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

fn closed(host: &Host, session: usize) -> Vec<CloseReason> {
    host.backend.session(session).closed.lock().unwrap().clone()
}

fn set_state(host: &Host, session: usize, state: SessionState) {
    *host.backend.session(session).state.lock().unwrap() = state;
}

#[test]
fn an_offer_becomes_a_started_session() {
    let host = setup().start();
    let reply = host
        .tailnet("POST", "/api/offer")
        .json(offer_with(json!({
            "fps": 120, "maxBitrateMbps": 30, "audio": true, "codec": "H265",
            "maxWidth": 1920, "maxHeight": 1080, "clientId": "laptop-1",
        })))
        .send();
    assert_eq!(reply.status, 200, "{}", reply.text());
    let answer: api::OfferResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(answer.sdp, "v=0 answer");
    assert_eq!(answer.session_id.len(), 32);
    let offers = host.backend.offers.lock().unwrap();
    let offer = &offers[0];
    assert_eq!(offer.session_id, answer.session_id);
    assert_eq!(offer.sdp, "v=0 offer");
    assert_eq!(offer.display.id, "DP-1");
    assert_eq!((offer.fps, offer.codec), (120, Codec::H265));
    assert_eq!(offer.max_bitrate_bps, 30_000_000);
    assert_eq!(offer.initial_bitrate_bps, 12_000_000);
    assert!(offer.audio && !offer.hdr && !offer.show_cursor);
    assert_eq!(offer.max_size, Some((1920, 1080)));
    let addresses: Vec<String> = offer.host_addresses.iter().map(|a| a.to_string()).collect();
    assert_eq!(addresses, ["100.64.0.1", "fd7a:115c:a1e0::1"]);
    assert!(host.backend.session(0).started.load(Ordering::SeqCst));

    let status = host.tailnet("GET", "/api/status").send();
    let status: api::Status = serde_json::from_slice(&status.body).unwrap();
    assert_eq!(status.connections, 1);
    let session = &status.sessions[0];
    assert_eq!(session.id, answer.session_id);
    assert_eq!(session.client_ip.as_deref(), Some(VIEWER));
    assert_eq!(session.connection_state, "connecting");
    assert_eq!(session.ice_state, "checking");
    assert_eq!(session.capture, "dmabuf");
    assert_eq!(session.network_path.as_deref(), Some("relay:fra"));
    assert_eq!(
        host.tailnet("GET", "/api/device").send().json()["viewing"],
        true
    );
    eventually("the backend hears of it", || {
        let activity = *host.backend.activity.lock().unwrap();
        (activity.sessions, activity.pending_offers) == (1, 0)
    });
}

#[test]
fn offers_that_are_refused_leave_nothing_behind() {
    let host = setup().start();
    for (body, status, message) in [
        (json!("nonsense"), 400, "Invalid JSON body"),
        (json!([1]), 400, "Invalid JSON body"),
        (json!({"sdp": "v=0"}), 400, "Missing sdp or displayID"),
        (
            offer_with(json!({"fps": 45})),
            400,
            "Unsupported frame rate",
        ),
        (
            offer_with(json!({"maxBitrateMbps": "fast"})),
            400,
            "Invalid maxBitrateMbps",
        ),
        (
            offer_with(json!({"displayID": "HDMI-9"})),
            404,
            "Display unavailable",
        ),
    ] {
        host.tailnet("POST", "/api/offer")
            .json(body)
            .send()
            .assert(status, message);
    }
    assert!(host.backend.offers.lock().unwrap().is_empty());
    eventually("the backend hears nothing is pending", || {
        host.backend.activity.lock().unwrap().pending_offers == 0
    });
}

#[test]
fn the_host_takes_no_offer_from_itself_unless_told() {
    let host = setup().start();
    host.local("POST", "/api/offer")
        .json(offer())
        .send()
        .assert(403, "Open TailRemote from another tailnet device");

    let mut setup = setup();
    setup.config.allow_local_offer = true;
    let host = setup.start();
    let reply = host.local("POST", "/api/offer").json(offer()).send();
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        host.local("GET", "/api/status").send().json()["sameDevice"],
        false
    );
}

#[test]
fn a_session_answers_only_its_viewer() {
    let host = setup().start();
    let id = host.view();
    let path = |action: &str| format!("/api/sessions/{id}{action}");
    for (method, action) in [("GET", "/stats"), ("DELETE", ""), ("POST", "/audio")] {
        host.tailnet_from(OTHER, method, &path(action))
            .send()
            .assert(404, "Session closed");
        host.local(method, &path(action))
            .send()
            .assert(404, "Session closed");
    }
    host.tailnet("GET", "/api/sessions/0123/stats")
        .send()
        .assert(404, "Session closed");
    assert!(closed(&host, 0).is_empty());

    let stats = host.tailnet("GET", &path("/stats")).send().json();
    assert_eq!(stats["encoderImplementation"], "vaapi_h264");
    assert_eq!(stats["framesEncoded"], 7);
    assert_eq!(stats["networkPath"], "relay:fra");

    let post = |action: &str, body: Value| host.tailnet("POST", &path(action)).json(body).send();
    post("/audio", json!({})).assert(400, "Missing sdp");
    assert_eq!(
        post("/audio", json!({"sdp": "v=0"})).json(),
        json!({"sdp": "audio answer"})
    );

    post("/stream", json!(1)).assert(400, "Invalid JSON body");
    let resized = post(
        "/stream",
        json!({"fps": 90, "updateBitrate": true, "showCursor": true,
               "updateMaxSize": true, "maxWidth": 0, "maxHeight": 0}),
    );
    assert_eq!(resized.json(), json!({"maxSizeApplied": true}));
    assert_eq!(
        post("/stream", json!({"fps": 7, "maxBitrateMbps": 3})).json(),
        json!({})
    );
    post("/stream", json!({"fps": 30})).assert(409, "Video codec changed");
    for size in [(0, 600), (319, 600), (600, 20000)] {
        post(
            "/stream",
            json!({"updateMaxSize": true, "maxWidth": size.0, "maxHeight": size.1}),
        )
        .assert(400, "Invalid capture size");
    }

    post("/display", json!({})).assert(400, "Missing displayId");
    post("/display", json!({"displayId": "HDMI-9"})).assert(404, "Display not found");
    assert_eq!(
        post("/display", json!({"displayID": "virtual"})).status,
        200
    );
    post("/nothing", json!({})).assert(404, "Not found");

    let calls = host.backend.session(0).calls.lock().unwrap().clone();
    assert_eq!(calls[0], "audio v=0");
    assert_eq!(
        calls[1],
        "StreamUpdate { fps: Some(90), max_bitrate_bps: Some(50000000), \
         show_cursor: Some(true), max_size: Some((0, 0)) }"
    );
    assert_eq!(
        calls[2],
        "StreamUpdate { fps: None, max_bitrate_bps: None, show_cursor: None, max_size: None }"
    );
    assert_eq!(calls.last().unwrap(), "display virtual");

    assert_eq!(host.tailnet("DELETE", &path("")).send().status, 200);
    assert_eq!(closed(&host, 0), [CloseReason::Ended]);
    host.tailnet("DELETE", &path(""))
        .send()
        .assert(404, "Session closed");
}

#[test]
fn a_new_viewer_takes_the_place_of_others() {
    let host = setup().start();
    let as_client = |address: &str, client: &str| {
        host.tailnet_from(address, "POST", "/api/offer")
            .json(offer_with(json!({"clientId": client})))
            .send()
    };
    assert_eq!(as_client(VIEWER, "a").status, 200);
    assert_eq!(as_client(VIEWER, "a").status, 200);
    assert_eq!(host.server().handle().session_count(), 2);
    assert!(closed(&host, 0).is_empty());

    assert_eq!(as_client(OTHER, "b").status, 200);
    assert_eq!(closed(&host, 0), [CloseReason::Replaced]);
    assert_eq!(closed(&host, 1), [CloseReason::Replaced]);
    assert!(closed(&host, 2).is_empty());
    assert_eq!(host.server().handle().session_count(), 1);
    assert_eq!(CloseReason::Replaced.notice(), Some("session-replaced"));
}

#[test]
fn an_offer_overtaken_by_another_viewer_is_dropped() {
    let host = setup().start();
    let port = host.port();
    let backend = host.backend.clone();
    // While the first offer negotiates, a second viewer gets in.
    *host.backend.during_negotiate.lock().unwrap() = Some(Box::new(move || {
        let reply = Call::new(port, "POST", "/api/offer")
            .header("Host", TAILNET_HOST)
            .header("X-Forwarded-For", OTHER)
            .json(offer_with(json!({"clientId": "b"})))
            .send();
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(backend.sessions.lock().unwrap().len(), 1);
    }));
    host.tailnet("POST", "/api/offer")
        .json(offer_with(json!({"clientId": "a"})))
        .send()
        .assert(404, "Session closed");
    assert_eq!(closed(&host, 1), [CloseReason::Rejected]);
    assert!(closed(&host, 0).is_empty());
}

#[test]
fn there_are_eight_places() {
    let host = setup().start();
    for _ in 0..8 {
        host.view();
    }
    host.tailnet("POST", "/api/offer")
        .json(offer())
        .send()
        .assert(429, "Host session limit reached");
    assert_eq!(host.backend.offers.lock().unwrap().len(), 8);
    // A viewer that replaces the others is not held back.
    let reply = host
        .tailnet("POST", "/api/offer")
        .json(offer_with(json!({"clientId": "a"})))
        .send();
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(host.server().handle().session_count(), 1);
}

#[test]
fn a_locked_screen_takes_no_viewers() {
    let host = setup().start();
    host.backend.locked.store(true, Ordering::SeqCst);
    let reply = host.tailnet("POST", "/api/offer").json(offer()).send();
    reply.assert(409, LOCKED);
    assert_eq!(reply.json()["code"], "session-locked");
    let status = host.tailnet("GET", "/api/status").send().json();
    assert_eq!(status["sessionLocked"], true);
    assert_eq!(status["lastSessionErrorCode"], "session-locked");
    assert_eq!(status["lastSessionError"], LOCKED);
}

#[test]
fn locking_closes_sessions_and_offers_on_the_way() {
    let host = setup().start();
    host.view();
    host.server().handle().close_sessions(CloseReason::Locked);
    assert_eq!(closed(&host, 0), [CloseReason::Locked]);
    assert_eq!(CloseReason::Locked.notice(), Some("session-locked"));

    // The screen locks while an offer negotiates, whether or not the backend
    // has said so yet when the server asks.
    let handle = host.server().handle();
    *host.backend.during_negotiate.lock().unwrap() = Some(Box::new(move || {
        handle.close_sessions(CloseReason::Locked);
    }));
    host.tailnet("POST", "/api/offer")
        .json(offer())
        .send()
        .assert(409, LOCKED);
    assert_eq!(closed(&host, 1), [CloseReason::Rejected]);

    let backend = host.backend.clone();
    *host.backend.during_negotiate.lock().unwrap() = Some(Box::new(move || {
        backend.locked.store(true, Ordering::SeqCst);
    }));
    host.tailnet("POST", "/api/offer")
        .json(offer())
        .send()
        .assert(409, LOCKED);
    assert_eq!(closed(&host, 2), [CloseReason::Rejected]);
    assert_eq!(host.server().handle().session_count(), 0);
}

#[test]
fn failures_to_negotiate_or_start_are_reported() {
    let host = setup().start();
    host.backend.fail_negotiation.store(true, Ordering::SeqCst);
    host.tailnet("POST", "/api/offer")
        .json(offer())
        .send()
        .assert(400, "SDP offer negotiation failed");
    let status = host.tailnet("GET", "/api/status").send().json();
    assert_eq!(status["lastSessionError"], "no common codec (-3)");
    assert!(status.get("lastSessionErrorCode").is_none());

    host.backend.fail_negotiation.store(false, Ordering::SeqCst);
    host.backend.fail_start.store(true, Ordering::SeqCst);
    host.tailnet("POST", "/api/offer")
        .json(offer())
        .send()
        .assert(500, "Media startup thread creation failed");
    assert_eq!(closed(&host, 0), [CloseReason::Expired]);
    assert_eq!(host.server().handle().session_count(), 0);
}

#[test]
fn sessions_that_do_not_connect_or_stay_connected_expire() {
    let mut setup = setup();
    setup.config.limits.session_connect = Duration::from_millis(400);
    setup.config.limits.session_disconnect = Duration::from_millis(400);
    let host = setup.start();
    let count = || host.tailnet("GET", "/api/status").send().json()["connections"].clone();

    // Never connects.
    host.view();
    assert_eq!(count(), 1);
    // The server looks by itself; nobody has to ask.
    eventually("it expires", || !closed(&host, 0).is_empty());
    assert_eq!(closed(&host, 0), [CloseReason::Expired]);

    // Connected for as long as it likes, then lost.
    host.view();
    set_state(&host, 1, SessionState::Connected);
    assert_eq!(count(), 1);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(count(), 1);
    set_state(&host, 1, SessionState::Disconnected);
    assert_eq!(count(), 1);
    // It comes back and is lost again: the time starts over.
    set_state(&host, 1, SessionState::Connected);
    std::thread::sleep(Duration::from_millis(600));
    set_state(&host, 1, SessionState::Disconnected);
    assert_eq!(count(), 1);
    eventually("it expires", || count() == 0);

    host.view();
    set_state(
        &host,
        2,
        SessionState::Failed {
            error: "Wayland capture stopped".to_owned(),
        },
    );
    assert_eq!(count(), 0);
    let status = host.tailnet("GET", "/api/status").send().json();
    assert_eq!(status["lastSessionError"], "Wayland capture stopped");
    assert_eq!(closed(&host, 2), [CloseReason::Expired]);
}

#[test]
fn the_direction_can_be_switched() {
    let host = setup().start();
    let state = |address: &str| {
        host.tailnet_from(address, "GET", "/api/control-state")
            .send()
            .json()
    };
    assert_eq!(state(VIEWER), json!({"viewing": false}));
    host.view();
    assert_eq!(state(VIEWER), json!({"viewing": true}));
    assert_eq!(state(OTHER), json!({"viewing": false}));
    host.tailnet_from(OTHER, "POST", "/api/control-state")
        .send();
    assert!(closed(&host, 0).is_empty());
    let reply = host.tailnet("POST", "/api/control-state").send();
    assert_eq!(reply.json(), json!({"viewing": false}));
    assert_eq!(closed(&host, 0), [CloseReason::DirectionSwitched]);

    // An offer on its way is dropped too.
    let port = host.port();
    *host.backend.during_negotiate.lock().unwrap() = Some(Box::new(move || {
        let call = |method| {
            Call::new(port, method, "/api/control-state")
                .header("Host", TAILNET_HOST)
                .header("X-Forwarded-For", VIEWER)
                .send()
                .json()
        };
        assert_eq!(call("GET"), json!({"viewing": true}));
        assert_eq!(call("POST"), json!({"viewing": false}));
    }));
    let reply = host.tailnet("POST", "/api/offer").json(offer()).send();
    reply.assert(409, REVERSE);
    assert_eq!(reply.json()["code"], "reverse-control");
    assert_eq!(closed(&host, 1), [CloseReason::Rejected]);
}

#[test]
fn a_desktop_that_is_being_viewed_is_not_viewed_back() {
    let host = setup().start();
    let ask = |body: Value| host.tailnet("POST", "/api/offer").json(body).send();

    host.peers.answer(PROBE, 200, json!({"viewing": true}));
    let reply = ask(offer());
    reply.assert(409, REVERSE);
    assert_eq!(reply.json()["code"], "reverse-control");
    assert!(host.backend.offers.lock().unwrap().is_empty());
    assert_eq!(
        host.peers.requests.lock().unwrap().as_slice(),
        [PeerRequest {
            url: PROBE.to_owned(),
            post: false,
            origin: None,
            body: Vec::new(),
            timeout: Duration::from_millis(3000),
            connect_timeout: Duration::from_millis(2000),
        }]
    );

    // Switching tells the other side to stop instead.
    assert_eq!(
        ask(offer_with(json!({"switchDirection": true}))).status,
        200
    );
    let last = host.peers.requests.lock().unwrap().last().unwrap().clone();
    assert!(last.post);
    assert_eq!(
        last.origin.as_deref(),
        Some("https://lap.tail1234.ts.net:7443")
    );

    // Not viewing, or no answer: nothing in the way.
    host.peers.answer(PROBE, 200, json!({"viewing": false}));
    assert_eq!(ask(offer()).status, 200);
    host.peers.answer(PROBE, 403, json!({"viewing": true}));
    assert_eq!(ask(offer()).status, 200);

    // Unknown addresses and this host's own are not asked.
    let asked = host.peers.requests.lock().unwrap().len();
    for address in [OTHER, "100.64.0.1"] {
        let reply = host
            .tailnet_from(address, "POST", "/api/offer")
            .json(offer())
            .send();
        assert_eq!(reply.status, 200);
    }
    assert_eq!(host.peers.requests.lock().unwrap().len(), asked);
}

#[test]
fn stopping_closes_sessions_and_stops_serving() {
    let host = setup().start();
    host.view();
    let handle = host.server().handle();
    let Host {
        server,
        backend,
        tailscale,
        ..
    } = host;
    server.unwrap().stop();
    assert_eq!(
        *backend.session(0).closed.lock().unwrap(),
        [CloseReason::Shutdown]
    );
    assert_eq!(tailscale.calls.lock().unwrap().last().unwrap(), "off 7443");
    // The handle outlives the server and does nothing.
    handle.close_sessions(CloseReason::Locked);
    assert_eq!(handle.url(), None);
    assert!(handle.direct().is_none());
    assert_eq!(handle.session_count(), 0);
    assert!(handle.network_error().is_empty());
    let refused: Error = handle
        .set_direct(api::DirectRequest::default())
        .unwrap_err();
    assert_eq!(refused.status, 503);
}
