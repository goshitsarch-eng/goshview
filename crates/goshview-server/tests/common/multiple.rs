//! Run identical requests with native source addresses where supported and
//! with test-only peer identities on every platform.

use std::net::Ipv4Addr;
use std::time::Duration;

use super::common::*;
use serde_json::json;

const WRONG: &str = "Invalid access token.";
const LIMITED: &str = "Too many failed attempts. Try again in a minute.";

fn sign_in(host: &Host, token: &str) -> Reply {
    host.stranger("POST", "/api/auth")
        .json(json!({"token": token}))
        .send()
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
            .json(json!({"token": "AB01CD"}))
            .send_from(other)
            .status,
        200
    );
    assert_eq!(host.tailnet("GET", "/api/status").send().status, 200);
}

#[test]
fn a_hundred_failures_from_anywhere_stop_strangers() {
    let host = setup().direct().start();
    let known = Ipv4Addr::new(127, 0, 1, 1);
    let from = |address, token: &str| {
        host.stranger("POST", "/api/auth")
            .json(json!({"token": token}))
            .send_from(address)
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
fn connections_are_limited_per_listener_and_per_direct_address() {
    let mut setup = setup().direct();
    setup.config.limits.max_connections = 3;
    setup.config.limits.max_connections_per_address = 2;
    let host = setup.start();

    let held: Vec<_> = (0..3)
        .map(|_| connect(None, host.port()).unwrap())
        .collect();
    // The fourth is turned away at once.
    let mut fourth = connect(None, host.port()).unwrap();
    assert!(closes(&mut fourth, Duration::from_secs(3)));
    drop(held);
    eventually("there is room again", || {
        host.tailnet("GET", "/api/device")
            .try_send()
            .is_some_and(|reply| reply.status == 200)
    });

    // The direct listener has its own count, and one per address.
    let held: Vec<_> = (0..2)
        .map(|_| connect(None, host.direct_port()).unwrap())
        .collect();
    let mut third = connect(None, host.direct_port()).unwrap();
    assert!(closes(&mut third, Duration::from_secs(3)));
    let other = host
        .direct("GET", "/api/device")
        .send_from(Ipv4Addr::new(127, 0, 0, 2));
    assert_eq!(other.status, 200);
    drop(held);
}
