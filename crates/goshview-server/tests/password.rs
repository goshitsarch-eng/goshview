//! A host that asks viewers for a password, on top of the tailnet or the direct
//! network token.

mod common;

use std::fs;

use common::*;
use goshview_proto::api;
use goshview_server::backend::CloseReason;
use goshview_server::{Server, Services, Settings};
use serde_json::json;

const PASSWORD: &str = "correct horse";
const REQUIRED: &str = "This host needs a password.";
const WRONG: &str = "Wrong password.";
const LIMITED: &str = "Too many wrong passwords. Try again in a minute.";
const OTHER_VIEWER: &str = "100.64.0.99";

fn protected(setup: Setup) -> Host {
    Settings::new(&setup.dir.0).set_password(PASSWORD).unwrap();
    setup.start()
}

fn give(call: Call, password: &str) -> Reply {
    call.json(json!({ "password": password })).send()
}

/// The `name=value` a right password is answered with.
fn cookie(reply: &Reply) -> String {
    assert_eq!(reply.status, 200, "{}", reply.text());
    let cookie = reply.header("Set-Cookie").expect("no cookie");
    assert!(
        cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"),
        "{cookie}"
    );
    let pair = cookie.split(';').next().unwrap();
    assert!(pair.starts_with(&format!("{}=", api::PASSWORD_COOKIE)));
    pair.to_owned()
}

fn sign_in(host: &Host) -> String {
    cookie(&give(host.tailnet("POST", "/api/password"), PASSWORD))
}

fn status(host: &Host, cookie: &str) -> u16 {
    host.tailnet("GET", "/api/status")
        .header("Cookie", cookie)
        .send()
        .status
}

/// [`status`] while the password is changing: the host disconnects everyone
/// then, so a request under way may get no reply.
fn status_now(host: &Host, cookie: &str) -> Option<u16> {
    let request = host.tailnet("GET", "/api/status").header("Cookie", cookie);
    request.try_send().map(|reply| reply.status)
}

#[test]
fn tailnet_viewers_give_the_password() {
    let host = protected(setup());

    let refused = host.tailnet("GET", "/api/status").send();
    refused.assert(401, REQUIRED);
    assert_eq!(refused.json()["code"], api::error_code::PASSWORD_REQUIRED);
    // Not the direct network's token, which `authRequired` asks for.
    assert!(refused.json().get("authRequired").is_none());

    // Everything but the probe that finds hosts.
    for (method, path) in [
        ("POST", "/api/offer"),
        ("GET", "/api/displays"),
        ("GET", "/api/clipboard"),
        ("POST", "/api/clipboard"),
        ("GET", "/api/peers"),
        ("POST", "/api/unlock"),
        ("GET", "/api/files/download"),
        ("DELETE", "/api/sessions/any"),
        ("GET", "/api/nothing"),
    ] {
        host.tailnet(method, path).send().assert(401, REQUIRED);
    }
    assert_eq!(host.tailnet("GET", "/api/device").send().status, 200);
    assert!(host.backend.offers.lock().unwrap().is_empty());

    let wrong = give(host.tailnet("POST", "/api/password"), "Correct horse");
    wrong.assert(401, WRONG);
    assert_eq!(wrong.json()["code"], api::error_code::PASSWORD_INCORRECT);
    assert!(wrong.header("Set-Cookie").is_none());

    let cookie = sign_in(&host);
    assert_eq!(status(&host, &cookie), 200);
    let offered = host
        .tailnet("POST", "/api/offer")
        .header("Cookie", &cookie)
        .json(offer())
        .send();
    assert_eq!(offered.status, 200, "{}", offered.text());
    assert_eq!(
        status(&host, &format!("{}=guess", api::PASSWORD_COOKIE)),
        401
    );

    // Programs on the host have the local key, and need no more.
    assert_eq!(host.local("GET", "/api/status").send().status, 200);
}

#[test]
fn guessing_is_limited() {
    let host = protected(setup());
    for _ in 0..4 {
        give(host.tailnet("POST", "/api/password"), "guess").assert(401, WRONG);
    }
    let fifth = give(host.tailnet("POST", "/api/password"), "guess");
    fifth.assert(429, LIMITED);
    assert!(fifth.header("Retry-After").is_some());
    // The right one is not looked at until the minute is over.
    give(host.tailnet("POST", "/api/password"), PASSWORD).assert(429, LIMITED);
    // Another viewer is not held back.
    cookie(&give(
        host.tailnet_from(OTHER_VIEWER, "POST", "/api/password"),
        PASSWORD,
    ));
}

#[test]
fn direct_viewers_give_the_token_and_the_password() {
    let host = protected(setup().direct());

    // Without the token, the password is not even looked at.
    let refused = give(host.stranger("POST", "/api/password"), PASSWORD);
    assert_eq!(refused.status, 401);
    assert_eq!(refused.json()["authRequired"], true);
    host.direct("GET", "/api/status")
        .send()
        .assert(401, REQUIRED);

    let cookie = cookie(&give(host.direct("POST", "/api/password"), PASSWORD));
    let both = format!("{}={}; {cookie}", api::AUTH_COOKIE, host.token());
    let reply = host
        .direct("GET", "/api/status")
        .replace("Cookie", &both)
        .send();
    assert_eq!(reply.status, 200, "{}", reply.text());
    // The password alone is no token.
    let reply = host
        .stranger("GET", "/api/status")
        .header("Cookie", &cookie)
        .send();
    assert_eq!(reply.json()["authRequired"], true);
}

#[test]
fn takes_up_a_password_set_while_running() {
    let host = setup().start();
    let settings = Settings::new(&host.dir.0);
    assert!(!host.server().has_password());
    // Signing in where there is nothing to sign in to is no error.
    let needless = give(host.tailnet("POST", "/api/password"), "anything");
    assert_eq!(needless.status, 200);
    assert!(needless.header("Set-Cookie").is_none());
    host.view();

    settings.set_password(PASSWORD).unwrap();
    eventually("the password to be asked for", || {
        status_now(&host, "") == Some(401)
    });
    // Whoever was watching had not given it.
    let session = host.backend.session(0);
    eventually("the session to be closed", || {
        session.closed.lock().unwrap().first() == Some(&CloseReason::Revoked)
    });

    let cookie = sign_in(&host);
    assert_eq!(status(&host, &cookie), 200);
    settings.set_password("battery staple").unwrap();
    eventually("the old cookie to lapse", || {
        status_now(&host, &cookie) == Some(401)
    });
    give(host.tailnet("POST", "/api/password"), PASSWORD).assert(401, WRONG);

    // A file that cannot be read is not taken for no password.
    fs::write(host.dir.0.join("password"), "not a hash").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert_eq!(status(&host, ""), 401);

    settings.clear_password().unwrap();
    eventually("the password to be dropped", || {
        status_now(&host, "") == Some(200)
    });
    settings.clear_password().unwrap();
}

#[test]
fn does_not_start_on_a_password_it_cannot_read() {
    let setup = setup();
    let settings = Settings::new(&setup.dir.0);
    settings.set_password(PASSWORD).unwrap();
    let kept = fs::read_to_string(setup.dir.0.join("password")).unwrap();
    assert!(kept.starts_with("$argon2id$") && !kept.contains(PASSWORD));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(setup.dir.0.join("password"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    for damaged in ["", "hunter2"] {
        fs::write(setup.dir.0.join("password"), damaged).unwrap();
        let services = Services {
            tailscale: setup.tailscale.clone(),
            peers: setup.peers.clone(),
            lan: setup.lan.clone(),
        };
        let started = Server::start_with(setup.config.clone(), setup.backend.clone(), services);
        assert!(started.is_err(), "{damaged:?}");
    }
}
