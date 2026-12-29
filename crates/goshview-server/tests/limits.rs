//! Request size, framing, concurrency and time limits.

mod common;

use std::io::Write;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use common::*;
use serde_json::json;

/// Sends bytes as they are and returns the reply, if any.
fn raw(port: u16, bytes: &[u8]) -> Option<Reply> {
    let mut stream = connect(None, port).unwrap();
    // A refused request may be cut off before it is all sent.
    let _ = stream.write_all(bytes);
    read_reply(&mut stream)
}

#[test]
fn request_heads_are_bounded() {
    let host = setup().start();
    let status = |bytes: &[u8]| raw(host.port(), bytes).map(|reply| reply.status);
    let line = |extra: &str| format!("GET / HTTP/1.1\r\n{extra}\r\n");
    assert_eq!(status(line("Host: h\r\n").as_bytes()), Some(403));
    assert_eq!(
        status(line(&"A: 1\r\n".repeat(65)).as_bytes()),
        Some(431),
        "too many headers"
    );
    assert_eq!(
        status(line(&format!("A: {}\r\n", "x".repeat(5000))).as_bytes()),
        Some(431),
        "a long line"
    );
    let endless = format!("GET / HTTP/1.1\r\n{}", "x".repeat(70_000));
    assert_eq!(status(endless.as_bytes()), Some(431), "a head without end");
    for bad in [
        "GET / HTTP/1.1\nHost: h\n\n",
        "get / HTTP/1.1\r\n\r\n",
        "GET / HTTP/3.0\r\n\r\n",
        "GET /%00 HTTP/1.1\r\n\r\n",
        "\x16\x03\x01\x02\x00\x01\x00\x01\r\n\r\n",
    ] {
        assert_eq!(status(bad.as_bytes()), Some(400), "{bad:?}");
    }
    assert_eq!(
        status(format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(2100)).as_bytes()),
        Some(400)
    );
}

#[test]
fn ambiguous_framing_is_refused() {
    let host = setup().start();
    for headers in [
        "Content-Length: 2\r\nContent-Length: 3\r\n",
        "Content-Length: 2\r\nTransfer-Encoding: chunked\r\n",
        "Transfer-Encoding: gzip\r\n",
        "Content-Length: 0x2\r\n",
    ] {
        let request = format!("POST / HTTP/1.1\r\nHost: h\r\n{headers}\r\n");
        raw(host.port(), request.as_bytes())
            .unwrap()
            .assert(400, "Bad request");
    }
}

#[test]
fn bodies_are_bounded() {
    let host = setup().direct().start();
    let post = || host.tailnet("POST", "/api/offer");
    let too_large = "Payload too large";

    // Refused on the declared length, without reading.
    let start = Instant::now();
    let head = format!("{}Content-Length: 4194305\r\n\r\n", post().head());
    raw(host.port(), head.as_bytes())
        .unwrap()
        .assert(413, too_large);
    assert!(start.elapsed() < Duration::from_secs(5));

    let chunked = || format!("{}Transfer-Encoding: chunked\r\n\r\n", post().head());
    let mut request = chunked().into_bytes();
    for _ in 0..5 {
        request.extend_from_slice(b"100000\r\n");
        request.resize(request.len() + 0x10_0000, b' ');
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"0\r\n\r\n");
    raw(host.port(), &request).unwrap().assert(413, too_large);

    for body in [
        "zz\r\n",
        "0x2\r\n{}\r\n0\r\n\r\n",
        "2\r\n{}extra\r\n0\r\n\r\n",
        "-1\r\n",
        &format!("2;{}\r\n{{}}\r\n0\r\n\r\n", "x".repeat(200)),
        &format!("0\r\n{}\r\n", "T: 1\r\n".repeat(2000)),
    ] {
        let request = chunked() + body;
        raw(host.port(), request.as_bytes())
            .unwrap()
            .assert(400, "Invalid request body");
    }
    // Well formed chunks work, extensions and trailers included.
    let body = offer().to_string();
    let request = chunked() + &format!("{:x};a=b\r\n{body}\r\n0\r\nTrailer: 1\r\n\r\n", body.len());
    assert_eq!(raw(host.port(), request.as_bytes()).unwrap().status, 200);

    // Strangers get to send far less.
    host.stranger("POST", "/api/auth")
        .body(vec![b' '; 4097])
        .send()
        .assert(413, too_large);
    host.tailnet("POST", "/api/unlock")
        .body(format!(r#"{{"password":"a"{}}}"#, " ".repeat(8192)))
        .send()
        .assert(400, "Enter your password.");
    assert!(host.backend.calls.lock().unwrap().is_empty());
}

#[test]
fn refusals_do_not_wait_for_the_body() {
    let host = setup().direct().start();
    for (port, call) in [
        (
            host.port(),
            Call::new(host.port(), "POST", "/api/offer").header("Host", "h"),
        ),
        (
            host.port(),
            host.tailnet("POST", "/api/offer")
                .header("Origin", "http://evil"),
        ),
        (host.direct_port(), host.stranger("POST", "/api/offer")),
        (
            host.direct_port(),
            host.stranger("POST", "/api/files/upload"),
        ),
    ] {
        let head = format!("{}Content-Length: 4000000\r\n\r\n", call.head());
        let start = Instant::now();
        let reply = raw(port, head.as_bytes()).unwrap();
        assert!(matches!(reply.status, 401 | 403), "{}", reply.status);
        assert_eq!(reply.header("Connection"), Some("close"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}

#[test]
fn a_slow_request_is_dropped() {
    let mut setup = setup();
    setup.config.limits.head = Duration::from_millis(500);
    setup.config.limits.body = Duration::from_millis(500);
    let host = setup.start();

    // One byte at a time keeps each read alive but not the whole head.
    let mut stream = connect(None, host.port()).unwrap();
    let start = Instant::now();
    stream.write_all(b"GET /").unwrap();
    while start.elapsed() < Duration::from_secs(5) && stream.write_all(b"a").is_ok() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(start.elapsed() < Duration::from_secs(3));

    let call = host.tailnet("POST", "/api/offer");
    let mut stream = connect(None, host.port()).unwrap();
    write!(stream, "{}Content-Length: 1000\r\n\r\n", call.head()).unwrap();
    let start = Instant::now();
    let mut writer = stream.try_clone().unwrap();
    let trickle = std::thread::spawn(move || {
        while start.elapsed() < Duration::from_secs(5) && writer.write_all(b" ").is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    read_reply(&mut stream)
        .unwrap()
        .assert(400, "Invalid request body");
    assert!(start.elapsed() < Duration::from_secs(3));
    drop(stream);
    trickle.join().unwrap();
}

#[test]
fn idle_connections_are_closed() {
    let mut setup = setup();
    setup.config.limits.idle = Duration::from_millis(300);
    setup.config.limits.keep_alive = Duration::from_millis(100);
    setup.config.limits.read = Duration::from_millis(300);
    let host = setup.start();
    let patience = Duration::from_secs(3);

    let mut silent = connect(None, host.port()).unwrap();
    assert!(closes(&mut silent, patience));

    let mut stalled = connect(None, host.port()).unwrap();
    stalled.write_all(b"GET / HT").unwrap();
    assert!(closes(&mut stalled, patience));

    let mut kept = connect(None, host.port()).unwrap();
    let call = host.tailnet("GET", "/api/device");
    write!(kept, "{}\r\n", call.head()).unwrap();
    assert_eq!(read_reply(&mut kept).unwrap().status, 200);
    assert!(closes(&mut kept, patience));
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
        .from(Ipv4Addr::new(127, 0, 0, 2))
        .send();
    assert_eq!(other.status, 200);
    drop(held);
}

#[test]
fn connections_are_reused_until_an_error() {
    let host = setup().start();
    let get = |method: &str, path: &str| format!("{}\r\n", host.tailnet(method, path).head());

    let mut stream = connect(None, host.port()).unwrap();
    for _ in 0..3 {
        stream
            .write_all(get("GET", "/api/device").as_bytes())
            .unwrap();
        let reply = read_reply(&mut stream).unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header("Connection"), Some("keep-alive"));
    }

    // Two requests at once are both answered.
    let both = get("GET", "/api/device") + &get("GET", "/api/device");
    stream.write_all(both.as_bytes()).unwrap();
    assert_eq!(read_reply(&mut stream).unwrap().status, 200);
    assert_eq!(read_reply(&mut stream).unwrap().status, 200);

    // After an error, what follows is not looked at.
    let both = get("GET", "/nothing") + &get("GET", "/api/device");
    stream.write_all(both.as_bytes()).unwrap();
    let reply = read_reply(&mut stream).unwrap();
    assert_eq!(reply.status, 404);
    assert_eq!(reply.header("Connection"), Some("close"));
    assert!(read_reply(&mut stream).is_none());

    // HEAD gets no body, so the next reply starts where it should.
    let mut stream = connect(None, host.port()).unwrap();
    stream
        .write_all(get("HEAD", "/nothing").as_bytes())
        .unwrap();
    let mut rest = Vec::new();
    std::io::Read::read_to_end(&mut stream, &mut rest).unwrap();
    assert!(
        rest.ends_with(b"\r\n\r\n"),
        "{}",
        String::from_utf8_lossy(&rest)
    );
}

#[test]
fn a_waiting_client_is_told_to_continue_only_if_admitted() {
    let host = setup().direct().start();
    let body = json!({"x": 0.5, "y": 0.5}).to_string();
    let head = |call: Call| {
        format!(
            "{}Expect: 100-continue\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            call.head(),
            body.len()
        )
    };
    let mut stream = connect(None, host.port()).unwrap();
    let request = head(host.tailnet("POST", "/api/drop-target"));
    stream.write_all(request.as_bytes()).unwrap();
    assert_eq!(read_reply(&mut stream).unwrap().status, 100);
    stream.write_all(body.as_bytes()).unwrap();
    assert_eq!(read_reply(&mut stream).unwrap().status, 200);

    let request = head(host.stranger("POST", "/api/drop-target"));
    assert_eq!(
        raw(host.direct_port(), request.as_bytes()).unwrap().status,
        401
    );
}

#[test]
fn stopping_does_not_wait_for_half_requests() {
    let host = setup().direct().start();
    let mut head = connect(None, host.port()).unwrap();
    head.write_all(b"GET / HTTP/1.1\r\n").unwrap();
    let mut body = connect(None, host.port()).unwrap();
    let call = host.tailnet("POST", "/api/offer");
    write!(body, "{}Content-Length: 100\r\n\r\n{{", call.head()).unwrap();
    let mut pipelined = connect(None, host.port()).unwrap();
    let get = format!("{}\r\nGET /api", host.tailnet("GET", "/api/device").head());
    pipelined.write_all(get.as_bytes()).unwrap();
    assert_eq!(read_reply(&mut pipelined).unwrap().status, 200);

    let (port, direct) = (host.port(), host.direct_port());
    let Host { server, .. } = host;
    let start = Instant::now();
    server.unwrap().stop();
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    for stream in [&mut head, &mut body, &mut pipelined] {
        assert!(closes(stream, Duration::from_secs(3)));
    }
    assert!(connect(None, port).is_err());
    assert!(connect(None, direct).is_err());
}
