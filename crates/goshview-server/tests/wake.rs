//! Wake-on-LAN: remembering what hosts are woken by, waking them from here or
//! through a host on their network, and who may ask.

mod common;

use std::fs;
use std::net::Ipv4Addr;

use common::*;
use goshview_server::Settings;
use serde_json::{Value, json};

const MAC: &str = "aa:bb:cc:dd:ee:ff";
const PROBE: &str = "https://lap.tail1234.ts.net:7443/api/device";

fn device(card: (&str, &str, &str)) -> Value {
    let (mac, ip, subnet) = card;
    json!({"service": "tailremote", "name": "Lap", "deviceType": "laptop",
           "lan": [{"mac": mac, "ip": ip, "broadcast": "", "subnet": subnet}]})
}

/// What a host remembers of one it saw, as TailRemote writes it.
fn remember(setup: &Setup, name: &str, ip: &str, subnet: &str) {
    let cache = json!([{"id": format!("n-{name}"), "dns": format!("{name}.tail1234.ts.net"),
        "name": name, "deviceType": "desktop", "updatedAt": 1,
        "lan": [{"mac": MAC, "ip": ip, "subnet": subnet}]}]);
    fs::write(setup.dir.0.join("peer-wol-cache.json"), cache.to_string()).unwrap();
}

/// Where the magic packets for [`MAC`] went.
fn woken(host: &Host) -> Vec<Vec<Ipv4Addr>> {
    let sent = host.lan.sent.lock().unwrap();
    for (packet, _) in sent.iter() {
        assert_eq!(packet.len(), 102);
        assert_eq!(packet[6..12], [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
    }
    sent.iter().map(|(_, to)| to.clone()).collect()
}

const OURS: [Ipv4Addr; 2] = [Ipv4Addr::new(192, 168, 1, 255), Ipv4Addr::BROADCAST];

#[test]
fn notes_the_cards_of_the_hosts_it_finds() {
    let host = setup().start();
    host.peers.answer(
        PROBE,
        200,
        device(("AA-BB-CC-DD-EE-FF", "192.168.1.9", "192.168.1.0/24")),
    );
    let list = host.local("GET", "/api/peers?refresh=1").send().json();
    assert_eq!(list[0]["canWake"], true, "{list}");
    let cache = fs::read_to_string(host.dir.0.join("peer-wol-cache.json")).unwrap();
    assert!(
        cache.contains(MAC) && cache.contains("lap.tail1234"),
        "{cache}"
    );

    // It tells its own, though not to the direct network.
    let ours = host.tailnet("GET", "/api/device").send().json();
    assert_eq!(ours["lan"][0]["mac"], "02:00:00:00:00:01");
    assert_eq!(
        host.local("GET", "/api/status").send().json()["lan"][0]["subnet"],
        "192.168.1.0/24"
    );
}

#[test]
fn wakes_a_sleeping_neighbour() {
    let setup = setup();
    remember(&setup, "den", "192.168.1.9", "192.168.1.0/24");
    let host = setup.start();

    let status = host.local("GET", "/api/status").send().json();
    let row = &status["wakeablePeers"][0];
    assert_eq!(
        (&row["name"], &row["mac"]),
        (&json!("den"), &json!(MAC)),
        "{status}"
    );
    assert_eq!(row["broadcast"], "192.168.1.255");

    let reply = host
        .local("POST", "/api/wake")
        .json(json!({"peer": "den"}))
        .send();
    assert_eq!(
        reply.json(),
        json!({"ok": true, "mac": MAC, "via": "desk", "relayed": false})
    );
    assert_eq!(woken(&host), [OURS.to_vec()]);
    host.local("POST", "/api/wake")
        .json(json!({"peer": "nobody"}))
        .send()
        .assert(404, "No cached MAC address found for 'nobody'.");
}

#[test]
fn asks_a_host_on_that_network() {
    let setup = setup();
    remember(&setup, "far", "10.1.2.3", "10.1.2.0/24");
    let host = setup.start();
    let alone = host
        .local("POST", "/api/wake")
        .json(json!({"peer": "far"}))
        .send();
    assert_eq!(alone.status, 409, "{}", alone.text());
    assert!(alone.text().contains("Not on 10.1.2.0/24"));

    host.peers.answer(
        PROBE,
        200,
        device(("02:00:00:00:00:02", "10.1.2.50", "10.1.2.0/24")),
    );
    host.peers.answer(
        "https://lap.tail1234.ts.net:7443/api/wake",
        200,
        json!({"ok": true, "mac": MAC, "via": "Lap", "relayed": false}),
    );
    let reply = host
        .local("POST", "/api/wake")
        .json(json!({"peer": "far"}))
        .send();
    assert_eq!(
        reply.json(),
        json!({"ok": true, "mac": MAC, "via": "Lap", "relayed": true})
    );
    assert!(woken(&host).is_empty());
    let requests = host.peers.requests.lock().unwrap();
    let relay = requests.iter().find(|request| request.post).unwrap();
    // What the other host, of either kind, needs to take it.
    assert_eq!(
        relay.origin.as_deref(),
        Some("https://lap.tail1234.ts.net:7443")
    );
    let body: Value = serde_json::from_slice(&relay.body).unwrap();
    assert_eq!(body, json!({"mac": MAC}));
}

#[test]
fn others_may_only_name_a_card() {
    let setup = setup().direct();
    remember(&setup, "den", "192.168.1.9", "192.168.1.0/24");
    Settings::new(&setup.dir.0)
        .set_password("correct horse")
        .unwrap();
    let host = setup.start();

    // Another host relaying has no password to give, so none is asked, but for
    // this alone.
    let wake = |body: Value| host.tailnet("POST", "/api/wake").json(body).send();
    let reply = wake(json!({ "mac": MAC }));
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(woken(&host), [OURS.to_vec()]);
    wake(json!({"peer": "den"})).assert(400, "Invalid MAC address. Expected XX:XX:XX:XX:XX:XX.");
    let elsewhere = wake(json!({"mac": MAC, "broadcast": "8.8.8.8"}));
    assert_eq!(elsewhere.status, 400, "{}", elsewhere.text());
    assert_eq!(woken(&host).len(), 1);
    assert_eq!(host.tailnet("GET", "/api/status").send().status, 401);

    // Not for the direct network, which has to give the password to hear so.
    let refused = host
        .direct("POST", "/api/wake")
        .json(json!({ "mac": MAC }))
        .send();
    refused.assert(401, "This host needs a password.");
}
