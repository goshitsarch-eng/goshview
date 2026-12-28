use std::net::SocketAddr;

use super::golden;
use super::*;
use crate::crypto::{hmac_sha1, hmac_sha256};
use crate::wire::{crc32, rd_be16, rd_be32, wr_be16};

const LOCAL_UFRAG: &str = "locufrag";
const LOCAL_PWD: &str = "localpassword123456789012";
const PEER_UFRAG: &str = "peerufrg";
const REMOTE_PWD: &str = "remotepassword1234567890";
const TX_ID: TransactionId = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
const EXPECTED_TX_ID: TransactionId = [11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22];
const WRONG_PWD: &str = "wrongpassword12345678901";

const LOCAL: Credentials<'static> = Credentials {
    local_ufrag: LOCAL_UFRAG,
    local_pwd: LOCAL_PWD,
    remote_ufrag: PEER_UFRAG,
    remote_pwd: REMOTE_PWD,
};
const PEER: Credentials<'static> = Credentials {
    local_ufrag: PEER_UFRAG,
    local_pwd: REMOTE_PWD,
    remote_ufrag: LOCAL_UFRAG,
    remote_pwd: LOCAL_PWD,
};

/// Credentials of the golden vectors' two agents.
const HOST: Credentials<'static> = Credentials {
    local_ufrag: "hostufrg",
    local_pwd: "hostpassword123456789012",
    remote_ufrag: "viewufrag",
    remote_pwd: "viewpassword12345678901234",
};
const VIEWER: Credentials<'static> = Credentials {
    local_ufrag: HOST.remote_ufrag,
    local_pwd: HOST.remote_pwd,
    remote_ufrag: HOST.local_ufrag,
    remote_pwd: HOST.local_pwd,
};
const GOLDEN_TX_ID: TransactionId = [
    0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab,
];

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn addr(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

fn from() -> SocketAddr {
    addr("127.0.0.1:51234")
}

fn expected() -> [Transaction; 1] {
    [Transaction {
        id: EXPECTED_TX_ID,
        dest: from(),
    }]
}

fn check(packet: &[u8], source: SocketAddr) -> Result<StunEvent, StunError> {
    handle_packet(packet, source, &LOCAL, &expected())
}

fn response_of(event: Result<StunEvent, StunError>) -> (bool, Vec<u8>) {
    match event {
        Ok(StunEvent::BindingRequest {
            use_candidate,
            response,
        }) => (use_candidate, response),
        other => panic!("expected an accepted request, got {other:?}"),
    }
}

/// The check the peer sends us, as TailRTC builds it.
fn peer_request() -> Vec<u8> {
    build_binding_request(&PEER, IceRole::Controlled, 0x0102_0304_0506_0708, &TX_ID).unwrap()
}

// Message assembly independent of the code under test.

fn header(message_type: u16, id: &TransactionId) -> Vec<u8> {
    let mut m = message_type.to_be_bytes().to_vec();
    m.extend_from_slice(&[0, 0, 0x21, 0x12, 0xA4, 0x42]);
    m.extend_from_slice(id);
    m
}

fn set_length(m: &mut [u8], length: usize) {
    wr_be16(&mut m[2..], length as u16);
}

fn append(m: &mut Vec<u8>, kind: u16, value: &[u8]) {
    m.extend_from_slice(&kind.to_be_bytes());
    m.extend_from_slice(&(value.len() as u16).to_be_bytes());
    m.extend_from_slice(value);
    m.resize(m.len().next_multiple_of(4), 0);
    let length = m.len() - 20;
    set_length(m, length);
}

fn append_mi_sha1(m: &mut Vec<u8>, pwd: &str) {
    let length = m.len() - 20 + 24;
    set_length(m, length);
    let mac = hmac_sha1(pwd.as_bytes(), m);
    append(m, 0x0008, &mac);
}

fn append_mi_sha256(m: &mut Vec<u8>, pwd: &str) {
    let length = m.len() - 20 + 36;
    set_length(m, length);
    let mac = hmac_sha256(pwd.as_bytes(), m);
    append(m, 0x001C, &mac);
}

fn append_fingerprint(m: &mut Vec<u8>) {
    let length = m.len() - 20 + 8;
    set_length(m, length);
    let fp = crc32(m) ^ 0x5354_554E;
    append(m, 0x8028, &fp.to_be_bytes());
}

/// Rewrites a trailing FINGERPRINT after the message was tampered with.
fn refingerprint(m: &mut Vec<u8>) {
    m.truncate(m.len() - 8);
    append_fingerprint(m);
}

fn binding_response(id: &TransactionId, pwd: &str, mi: bool, mi256: bool) -> Vec<u8> {
    let mut m = header(0x0101, id);
    if mi {
        append_mi_sha1(&mut m, pwd);
    }
    if mi256 {
        append_mi_sha256(&mut m, pwd);
    }
    append_fingerprint(&mut m);
    m
}

fn error_response(id: &TransactionId, pwd: &str, code: u16, mi: bool) -> Vec<u8> {
    let mut m = header(0x0111, id);
    append(
        &mut m,
        0x0009,
        &[0, 0, (code / 100) as u8, (code % 100) as u8],
    );
    if mi {
        append_mi_sha1(&mut m, pwd);
    }
    append_fingerprint(&mut m);
    m
}

fn sha256_only_request() -> Vec<u8> {
    let mut m = header(0x0001, &TX_ID);
    append(&mut m, 0x0006, b"locufrag:peerufrg");
    append_mi_sha256(&mut m, LOCAL_PWD);
    append_fingerprint(&mut m);
    m
}

#[test]
fn demux_follows_rfc_7983_and_5761() {
    let cases: [(&[u8], PacketKind); 14] = [
        (&[0x00, 0x01, 0x00, 0x00], PacketKind::Stun),
        (&[0x16, 0xFE, 0xFD, 0x00], PacketKind::Dtls),
        (&[0x80, 0x60, 0x00, 0x01], PacketKind::Rtp),
        // M=0, PT=72 is RTP: the second byte is not masked.
        (&[0x80, 0x48, 0x00, 0x01], PacketKind::Rtp),
        (&[0x80, 0xC8, 0x00, 0x06], PacketKind::Rtcp),
        (&[0x80, 0xC0], PacketKind::Rtcp),
        (&[0x80, 0xDF], PacketKind::Rtcp),
        (&[0x80, 0xE8], PacketKind::Rtp),
        (&[3, 0], PacketKind::Stun),
        (&[4, 0], PacketKind::Unknown),
        (&[64, 0], PacketKind::Unknown),
        (&[192, 200], PacketKind::Unknown),
        (&[0], PacketKind::Unknown),
        (&[], PacketKind::Unknown),
    ];
    for (packet, kind) in cases {
        assert_eq!(demux(packet), kind, "{packet:02x?}");
    }
}

#[test]
fn accepts_peer_check_and_reflects_its_address() {
    let request = peer_request();
    assert_eq!(demux(&request), PacketKind::Stun);
    let (use_candidate, response) = response_of(check(&request, from()));
    assert!(!use_candidate);
    assert_eq!(response.len(), 64);
    assert_eq!(rd_be16(&response), 0x0101);
    assert_eq!(response[8..20], TX_ID);
    assert_eq!(rd_be16(&response[26..]) ^ 0x2112, 51234);
    assert_eq!(rd_be32(&response[28..]) ^ 0x2112_A442, 0x7F00_0001);
    assert_eq!(
        rd_be32(&response[60..]),
        crc32(&response[..56]) ^ 0x5354_554E
    );
}

#[test]
fn rejects_bad_lengths() {
    let request = peer_request();
    assert_eq!(check(&request[..19], from()), Err(StunError::Malformed));
    let mut short = request[..24].to_vec();
    set_length(&mut short, 100);
    assert_eq!(check(&short, from()), Err(StunError::Malformed));
    set_length(&mut short, 2);
    assert_eq!(check(&short, from()), Err(StunError::Malformed));
    let mut no_cookie = request.clone();
    no_cookie[4] ^= 1;
    assert_eq!(check(&no_cookie, from()), Err(StunError::Malformed));
    // An attribute that overruns the declared length.
    let mut overrun = request.clone();
    wr_be16(&mut overrun[22..], 2000);
    assert_eq!(check(&overrun, from()), Err(StunError::Malformed));
}

#[test]
fn ignores_bytes_past_the_declared_length() {
    let mut request = peer_request();
    request.extend_from_slice(&[0xFF; 7]);
    assert_eq!(response_of(check(&request, from())).1.len(), 64);
}

#[test]
fn rejects_unauthenticated_requests() {
    let bare = header(0x0001, &TX_ID);
    assert_eq!(check(&bare, from()), Err(StunError::Unauthenticated));

    let mut no_mi = header(0x0001, &TX_ID);
    append(&mut no_mi, 0x0006, b"locufrag:peerufrg");
    assert_eq!(check(&no_mi, from()), Err(StunError::Unauthenticated));

    let mut short_mi = no_mi.clone();
    append(&mut short_mi, 0x0008, &[0; 16]);
    assert_eq!(check(&short_mi, from()), Err(StunError::Unauthenticated));

    let mut no_username = header(0x0001, &TX_ID);
    append_mi_sha1(&mut no_username, LOCAL_PWD);
    assert_eq!(check(&no_username, from()), Err(StunError::Unauthenticated));
}

#[test]
fn rejects_wrong_username() {
    let other = Credentials {
        local_ufrag: "wrongufr",
        ..PEER
    };
    let request = build_binding_request(&other, IceRole::Controlled, 1, &TX_ID).unwrap();
    assert_eq!(check(&request, from()), Err(StunError::WrongUsername));
}

#[test]
fn ignores_use_candidate_after_integrity() {
    let mut request = peer_request();
    request.truncate(request.len() - 8);
    append(&mut request, 0x0025, &[]);
    let (use_candidate, response) = response_of(check(&request, from()));
    assert!(!use_candidate);
    assert_eq!(response.len(), 64);
}

#[test]
fn rejects_tampered_integrity_and_fingerprint() {
    let request = peer_request();
    let mut bad = request.clone();
    *bad.last_mut().unwrap() ^= 1;
    assert_eq!(check(&bad, from()), Err(StunError::BadFingerprint));

    let mut bad = request.clone();
    let mac_byte = bad.len() - 12;
    bad[mac_byte] ^= 0xFF;
    assert_eq!(check(&bad, from()), Err(StunError::Unauthenticated));

    let mut after = request.clone();
    append(&mut after, 0x0025, &[]);
    assert_eq!(check(&after, from()), Err(StunError::BadFingerprint));
}

#[test]
fn rejects_repeated_or_misordered_integrity() {
    let mut base = header(0x0001, &TX_ID);
    append(&mut base, 0x0006, b"locufrag:peerufrg");

    let mut twice = base.clone();
    append_mi_sha1(&mut twice, LOCAL_PWD);
    append_mi_sha1(&mut twice, LOCAL_PWD);
    assert_eq!(check(&twice, from()), Err(StunError::Unauthenticated));

    let mut sha1_last = base.clone();
    append_mi_sha256(&mut sha1_last, LOCAL_PWD);
    append_mi_sha1(&mut sha1_last, LOCAL_PWD);
    assert_eq!(check(&sha1_last, from()), Err(StunError::Unauthenticated));
}

#[test]
fn refuses_integrity_beyond_1500_bytes() {
    let request = |padding: usize| {
        let mut m = header(0x0001, &TX_ID);
        append(&mut m, 0x0006, b"locufrag:peerufrg");
        append(&mut m, 0x8022, &vec![0; padding]);
        append_mi_sha1(&mut m, LOCAL_PWD);
        m
    };
    // 20 header + 24 USERNAME + 4 + 1452 puts MESSAGE-INTEGRITY at offset 1500.
    assert!(check(&request(1452), from()).is_ok());
    assert_eq!(
        check(&request(1456), from()),
        Err(StunError::Unauthenticated)
    );
}

#[test]
fn accepts_only_authentic_responses() {
    let good = binding_response(&EXPECTED_TX_ID, REMOTE_PWD, true, false);
    assert_eq!(
        check(&good, from()),
        Ok(StunEvent::BindingSuccess { transaction: 0 })
    );
    assert_eq!(
        check(&good, addr("127.0.0.1:59999")),
        Err(StunError::UnknownTransaction)
    );
    let wrong_tx = binding_response(&[99; 12], REMOTE_PWD, true, false);
    assert_eq!(check(&wrong_tx, from()), Err(StunError::UnknownTransaction));
    let no_mi = binding_response(&EXPECTED_TX_ID, REMOTE_PWD, false, false);
    assert_eq!(check(&no_mi, from()), Err(StunError::BadFingerprint));
    let wrong_pwd = binding_response(&EXPECTED_TX_ID, WRONG_PWD, true, false);
    assert_eq!(check(&wrong_pwd, from()), Err(StunError::Unauthenticated));
    assert_eq!(
        handle_packet(&good, from(), &LOCAL, []),
        Err(StunError::UnknownTransaction)
    );
}

#[test]
fn reports_the_position_of_the_transaction_and_skips_spent_ones() {
    let pending = [
        Transaction {
            id: [0; 12],
            dest: from(),
        },
        expected()[0],
    ];
    let good = binding_response(&EXPECTED_TX_ID, REMOTE_PWD, true, false);
    assert_eq!(
        handle_packet(&good, from(), &LOCAL, &pending),
        Ok(StunEvent::BindingSuccess { transaction: 1 })
    );
    let zero = binding_response(&[0; 12], REMOTE_PWD, true, false);
    assert_eq!(
        handle_packet(&zero, from(), &LOCAL, &pending),
        Err(StunError::UnknownTransaction)
    );
}

#[test]
fn handles_sha256_integrity() {
    let mut without_fp = peer_request();
    without_fp.truncate(without_fp.len() - 8);
    let mut dual = without_fp.clone();
    append_mi_sha256(&mut dual, LOCAL_PWD);
    append_fingerprint(&mut dual);
    let (use_candidate, response) = response_of(check(&dual, from()));
    assert!(!use_candidate);
    assert_eq!(response.len(), 76);

    // A bad SHA-256 is fatal even next to a good SHA-1 and FINGERPRINT.
    let mut bad = dual.clone();
    bad[without_fp.len() + 4] ^= 0x80;
    refingerprint(&mut bad);
    assert_eq!(check(&bad, from()), Err(StunError::Unauthenticated));

    *dual.last_mut().unwrap() ^= 1;
    assert_eq!(check(&dual, from()), Err(StunError::BadFingerprint));
}

#[test]
fn answers_a_sha256_only_request_with_sha256() {
    let request = sha256_only_request();
    let (_, response) = response_of(check(&request, from()));
    assert_eq!(response.len(), 76);
    let sent = [Transaction {
        id: TX_ID,
        dest: from(),
    }];
    assert_eq!(
        handle_packet(&response, from(), &PEER, &sent),
        Ok(StunEvent::BindingSuccess { transaction: 0 })
    );

    let mut bad = request;
    let mac_byte = bad.len() - 12;
    bad[mac_byte] ^= 1;
    refingerprint(&mut bad);
    assert_eq!(check(&bad, from()), Err(StunError::Unauthenticated));
}

#[test]
fn verifies_sha256_on_responses() {
    let mut response = binding_response(&EXPECTED_TX_ID, REMOTE_PWD, true, true);
    assert_eq!(
        check(&response, from()),
        Ok(StunEvent::BindingSuccess { transaction: 0 })
    );
    let mac_byte = response.len() - 12;
    response[mac_byte] ^= 0x40;
    refingerprint(&mut response);
    assert_eq!(check(&response, from()), Err(StunError::Unauthenticated));
}

#[test]
fn accepts_only_authentic_error_responses() {
    let good = error_response(&EXPECTED_TX_ID, REMOTE_PWD, 403, true);
    assert_eq!(
        check(&good, from()),
        Ok(StunEvent::BindingError {
            transaction: 0,
            code: 403
        })
    );
    assert_eq!(
        check(&good, addr("127.0.0.1:59999")),
        Err(StunError::UnknownTransaction)
    );
    let no_mi = error_response(&EXPECTED_TX_ID, REMOTE_PWD, 403, false);
    assert_eq!(check(&no_mi, from()), Err(StunError::BadFingerprint));
    let wrong_pwd = error_response(&EXPECTED_TX_ID, WRONG_PWD, 403, true);
    assert_eq!(check(&wrong_pwd, from()), Err(StunError::Unauthenticated));
}

#[test]
fn takes_the_error_code_only_from_the_authenticated_part() {
    let mut late = header(0x0111, &EXPECTED_TX_ID);
    append_mi_sha1(&mut late, REMOTE_PWD);
    append(&mut late, 0x0009, &[0, 0, 4, 3]);
    assert_eq!(check(&late, from()), Err(StunError::Malformed));

    for value in [
        &[0, 0, 4][..],
        &[0, 0, 2, 0],
        &[0, 0, 7, 0],
        &[0, 0, 4, 100],
    ] {
        let mut m = header(0x0111, &EXPECTED_TX_ID);
        append(&mut m, 0x0009, value);
        append_mi_sha1(&mut m, REMOTE_PWD);
        assert_eq!(check(&m, from()), Err(StunError::Malformed), "{value:?}");
    }
}

#[test]
fn ignores_other_message_types() {
    let indication = header(0x0011, &TX_ID);
    assert_eq!(check(&indication, from()), Ok(StunEvent::Ignored));
}

#[test]
fn handles_256_character_credentials() {
    let [lu, ru, lp, rp] = ["L", "R", "P", "Q"].map(|c| c.repeat(256));
    let peer = Credentials {
        local_ufrag: &ru,
        local_pwd: &rp,
        remote_ufrag: &lu,
        remote_pwd: &lp,
    };
    let local = Credentials {
        local_ufrag: &lu,
        local_pwd: &lp,
        remote_ufrag: &ru,
        remote_pwd: &rp,
    };
    let request =
        build_binding_request(&peer, IceRole::Controlled, 0x1122_3344_5566_7788, &TX_ID).unwrap();
    assert!(request.len() > 512);
    let (_, response) = response_of(handle_packet(&request, from(), &local, []));
    assert_eq!(response.len(), 64);
}

#[test]
fn limits_the_username_to_519_bytes() {
    let longest = "u".repeat(259);
    let creds = |local_ufrag| Credentials {
        local_ufrag,
        remote_ufrag: &longest,
        ..LOCAL
    };
    assert!(build_binding_request(&creds(&longest), IceRole::Controlled, 0, &TX_ID).is_ok());
    let longer = "u".repeat(260);
    assert_eq!(
        build_binding_request(&creds(&longer), IceRole::Controlled, 0, &TX_ID),
        Err(StunError::BadCredentials)
    );
    assert_eq!(
        handle_packet(&peer_request(), from(), &creds(&longer), []),
        Err(StunError::BadCredentials)
    );
}

#[test]
fn refuses_empty_credentials() {
    let request = peer_request();
    for creds in [
        Credentials {
            local_ufrag: "",
            ..LOCAL
        },
        Credentials {
            local_pwd: "",
            ..LOCAL
        },
        Credentials {
            remote_ufrag: "",
            ..LOCAL
        },
    ] {
        assert_eq!(
            handle_packet(&request, from(), &creds, []),
            Err(StunError::BadCredentials)
        );
    }
    let no_remote_pwd = Credentials {
        remote_pwd: "",
        ..LOCAL
    };
    let response = binding_response(&EXPECTED_TX_ID, "", true, false);
    assert_eq!(
        handle_packet(&response, from(), &no_remote_pwd, &expected()),
        Err(StunError::UnknownTransaction)
    );
    assert_eq!(
        build_binding_response(&TX_ID, from(), "", Integrity::Sha1),
        Err(StunError::BadCredentials)
    );
}

#[test]
fn reflects_ipv6_addresses() {
    let v6 = addr("[fd7a:115c:a1e0::1234:5678]:54321");
    let (_, response) = response_of(check(&peer_request(), v6));
    assert_eq!(response.len(), 76);
    assert_eq!(response[20..26], [0x00, 0x20, 0x00, 20, 0x00, 0x02]);
    assert_eq!(rd_be16(&response[26..]) ^ 0x2112, 54321);
    let mut mask = vec![0x21, 0x12, 0xA4, 0x42];
    mask.extend_from_slice(&TX_ID);
    let decoded: Vec<u8> = response[28..44]
        .iter()
        .zip(&mask)
        .map(|(x, m)| x ^ m)
        .collect();
    let SocketAddr::V6(v6_addr) = v6 else {
        unreachable!()
    };
    assert_eq!(decoded, v6_addr.ip().octets());
    assert_eq!(
        rd_be32(&response[72..]),
        crc32(&response[..68]) ^ 0x5354_554E
    );

    let sha256 = build_binding_response(&TX_ID, v6, LOCAL_PWD, Integrity::Sha256).unwrap();
    assert_eq!(sha256.len(), 88);
    let sent = [Transaction {
        id: TX_ID,
        dest: v6,
    }];
    assert_eq!(
        handle_packet(&sha256, v6, &PEER, &sent),
        Ok(StunEvent::BindingSuccess { transaction: 0 })
    );
}

#[test]
fn treats_ipv4_mapped_addresses_as_ipv4() {
    let mapped = addr("[::ffff:100.64.1.2]:41234");
    let response = build_binding_response(&TX_ID, mapped, LOCAL_PWD, Integrity::Sha1).unwrap();
    assert_eq!(response.len(), 64);
    assert_eq!(response[20..26], [0x00, 0x20, 0x00, 8, 0x00, 0x01]);
    assert_eq!(rd_be16(&response[26..]) ^ 0x2112, 41234);
    assert_eq!(rd_be32(&response[28..]) ^ 0x2112_A442, 0x6440_0102);

    assert!(same_endpoint(addr("100.64.1.2:41234"), mapped));
    assert!(same_endpoint(mapped, addr("100.64.1.2:41234")));
    assert!(!same_endpoint(addr("100.64.1.2:41235"), mapped));
    assert!(!same_endpoint(
        addr("100.64.1.2:41234"),
        addr("[fd7a:115c:a1e0::1234:5678]:41234")
    ));
    // The deprecated IPv4-compatible form is not mapped.
    assert!(!same_endpoint(
        addr("100.64.1.2:41234"),
        addr("[::100.64.1.2]:41234")
    ));
}

#[test]
fn compares_ipv6_scope_but_not_flow_label() {
    use std::net::{Ipv6Addr, SocketAddrV6};
    let ip = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
    let v6 = |flow, scope| SocketAddr::V6(SocketAddrV6::new(ip, 9, flow, scope));
    assert!(same_endpoint(v6(1, 3), v6(2, 3)));
    assert!(!same_endpoint(v6(0, 3), v6(0, 4)));
}

#[test]
fn recognises_tailscale_ranges() {
    for inside in [
        "100.64.0.0:1",
        "100.127.255.255:1",
        "[::ffff:100.100.0.1]:1",
        "[fd7a:115c:a1e0::1]:1",
        "[fd7a:115c:a1e0:ffff:ffff:ffff:ffff:ffff]:1",
    ] {
        assert!(is_tailscale(addr(inside)), "{inside}");
    }
    for outside in [
        "100.63.255.255:1",
        "100.128.0.0:1",
        "192.168.1.1:1",
        "[::ffff:192.168.1.1]:1",
        "[::100.64.0.1]:1",
        "[fd7a:115c:a1e1::1]:1",
        "[::1]:1",
    ] {
        assert!(!is_tailscale(addr(outside)), "{outside}");
    }
}

#[test]
fn transaction_ids_are_random() {
    let first = new_transaction_id();
    assert_ne!(first, [0; 12]);
    assert_ne!(first, new_transaction_id());
}

#[test]
fn controlled_requests_match_c() {
    for &(remote_ufrag, local_ufrag, remote_pwd, tie_breaker, expected) in
        golden::CONTROLLED_REQUESTS
    {
        let creds = Credentials {
            local_ufrag,
            local_pwd: "unused",
            remote_ufrag,
            remote_pwd,
        };
        let built =
            build_binding_request(&creds, IceRole::Controlled, tie_breaker, &GOLDEN_TX_ID).unwrap();
        assert_eq!(built, hex(expected), "{remote_ufrag}:{local_ufrag}");
    }
}

#[test]
fn responses_match_c() {
    for &(mapped, sha256, expected) in golden::RESPONSES {
        let integrity = if sha256 {
            Integrity::Sha256
        } else {
            Integrity::Sha1
        };
        let built =
            build_binding_response(&GOLDEN_TX_ID, addr(mapped), HOST.local_pwd, integrity).unwrap();
        assert_eq!(built, hex(expected), "{mapped} sha256={sha256}");
    }
}

#[test]
fn controlling_requests_are_what_the_c_host_accepts() {
    let source = addr("100.101.102.103:40000");
    for &(use_candidate, request, response) in golden::CONTROLLING {
        let built = build_binding_request(
            &VIEWER,
            IceRole::Controlling { use_candidate },
            0x1122_3344_5566_7788,
            &GOLDEN_TX_ID,
        )
        .unwrap();
        assert_eq!(built, hex(request));

        // Our host answers it byte for byte as the C host did.
        assert_eq!(
            handle_packet(&built, source, &HOST, []),
            Ok(StunEvent::BindingRequest {
                use_candidate,
                response: hex(response),
            })
        );
        let sent = [Transaction {
            id: GOLDEN_TX_ID,
            dest: source,
        }];
        assert_eq!(
            handle_packet(&hex(response), source, &VIEWER, &sent),
            Ok(StunEvent::BindingSuccess { transaction: 0 })
        );
    }
}

#[test]
fn reads_the_c_checked_error_response() {
    // As the host receives it when the viewer revokes consent.
    let source = addr("100.101.102.103:40000");
    let sent = [Transaction {
        id: GOLDEN_TX_ID,
        dest: source,
    }];
    assert_eq!(
        handle_packet(&hex(golden::ERROR_403), source, &HOST, &sent),
        Ok(StunEvent::BindingError {
            transaction: 0,
            code: 403
        })
    );
}
