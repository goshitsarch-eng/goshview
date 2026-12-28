//! Port of `tailrtc/tests/sctp/partial_reliability.c`.

use super::support::*;
use crate::sctp::*;
use crate::wire::{rd_be16, rd_be32};

fn has_param(mut params: &[u8], want_kind: u16, want_len: usize) -> bool {
    while params.len() >= 4 {
        let len = usize::from(rd_be16(&params[2..]));
        if len < 4 || len > params.len() {
            break;
        }
        if rd_be16(params) == want_kind && len == want_len {
            return true;
        }
        params = &params[len.next_multiple_of(4).min(params.len())..];
    }
    false
}

fn forward_tsn(vtag: u32, new_cum: u32, streams: &[(u16, u16)]) -> Vec<u8> {
    let mut body = new_cum.to_be_bytes().to_vec();
    for &(sid, ssn) in streams {
        body.extend_from_slice(&sid.to_be_bytes());
        body.extend_from_slice(&ssn.to_be_bytes());
    }
    build_raw(vtag, &chunk(192, 0, &body))
}

#[test]
fn forward_tsn_supported_is_advertised() {
    let mut client = Ep::new(true);
    let mut server = Ep::new(false);
    let mut now = 30_000;

    client.start(now);
    assert_eq!(client.wire.queue.len(), 1);
    let init = client.wire.queue.pop_front().expect("INIT");
    assert_eq!(init[12], 1);
    let len = usize::from(rd_be16(&init[14..]));
    assert!(len >= 24);
    assert!(has_param(&init[32..12 + len], 0xC000, 4));

    server.feed(&init, now).unwrap();
    assert_eq!(server.wire.queue.len(), 1);
    let ack = &server.wire.queue[0];
    assert_eq!(ack[12], 2);
    let len = usize::from(rd_be16(&ack[14..]));
    assert!(len >= 24 + 48 + 4);
    assert!(has_param(&ack[32..12 + len], 0xC000, 4));

    pump(&mut client, &mut server, &mut now, 10);
    assert!(client.sctp.is_established());
    assert!(server.sctp.is_established());
}

#[test]
fn server_messages_stay_on_input_channel() {
    let mut now = 30_000;
    let open_input = dcep_open(0, "input");
    let open_mouse = dcep_open(0x81, "mouse");

    let (mut client, mut server) = connected(&mut now);
    client.send_message(0, 50, &open_input, now).unwrap();
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(server.opens.len(), 1);
    client.send_message(2, 50, &open_mouse, now).unwrap();
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(server.opens.len(), 2);
    server.discard();
    server.send_text(b"cursor", now).unwrap();
    server.tick(now);
    assert_eq!(server.wire.queue.len(), 1);
    assert_eq!(server.wire.queue[0][12], 0);
    assert_eq!(rd_be16(&server.wire.queue[0][20..]), 0);

    // "mouse" opening first must not become the outbound channel.
    let (mut client, mut server) = connected(&mut now);
    client.send_message(2, 50, &open_mouse, now).unwrap();
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(server.opens.len(), 1);
    assert!(!server.sctp.is_dc_open());
    assert_eq!(server.send_text(b"early", now), Err(SendError::NotOpen));
    client.send_message(0, 50, &open_input, now).unwrap();
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(server.opens.len(), 2);
    assert!(server.sctp.is_dc_open());
    server.discard();
    server.send_text(b"cursor2", now).unwrap();
    server.tick(now);
    assert_eq!(server.wire.queue.len(), 1);
    assert_eq!(rd_be16(&server.wire.queue[0][20..]), 0);
}

#[test]
fn unordered_fast_path_and_forward_tsn() {
    let now = 30_000;
    let base = 500u32;
    let mut s = Ep::new(false);
    let vtag = synthetic_peer(&mut s, 0xABCD_1234, base, now, true).server_vtag;
    let feed = |s: &mut Ep, pkt: &[u8]| assert_eq!(s.feed(pkt, now), Ok(()));

    // TSN 500 is lost. An unordered message across the gap arrives at once.
    let move1 = build_data(vtag, base + 1, 2, 0, 51, 7, b"MOVE_1");
    feed(&mut s, &move1);
    assert_eq!(s.msgs.len(), 1);
    assert_eq!(s.last(), b"MOVE_1");
    feed(&mut s, &move1);
    assert_eq!(s.msgs.len(), 1);

    // So does the next ordered message of an unaffected stream.
    feed(&mut s, &build_data(vtag, base + 2, 0, 0, 51, 3, b"CLICK_0"));
    assert_eq!(s.msgs.len(), 2);
    assert_eq!(s.last(), b"CLICK_0");

    // SSN 2 while SSN 1 is missing has to wait.
    feed(&mut s, &build_data(vtag, base + 4, 0, 2, 51, 3, b"CLICK_2"));
    assert_eq!(s.msgs.len(), 2);

    // The late TSN 500 must not redeliver 501 or 502.
    feed(&mut s, &build_data(vtag, base, 2, 0, 51, 7, b"MOVE_0"));
    assert_eq!(s.msgs.len(), 3);
    assert_eq!(s.last(), b"MOVE_0");

    // Abandon TSN 503 (SSN 1): SSN 2 is released.
    s.discard();
    feed(&mut s, &forward_tsn(vtag, base + 3, &[(0, 1)]));
    assert_eq!(s.msgs.len(), 4);
    assert_eq!(s.last(), b"CLICK_2");
    assert_eq!(s.wire.queue.len(), 1);
    assert_eq!(s.wire.queue[0][12], 3);
    assert_eq!(rd_be32(&s.wire.queue[0][16..]), base + 4);

    // Sequence number 3 is now expected, across the missing TSN 505.
    feed(&mut s, &build_data(vtag, base + 6, 0, 3, 51, 3, b"CLICK_3"));
    assert_eq!(s.msgs.len(), 5);
    assert_eq!(s.last(), b"CLICK_3");

    s.discard();
    feed(&mut s, &forward_tsn(vtag, base + 5, &[]));
    assert_eq!(s.msgs.len(), 5);
    assert_eq!(s.wire.queue.len(), 1);
    assert_eq!(rd_be32(&s.wire.queue[0][16..]), base + 6);
}

fn peer(vtag_seed: u32, now: u64) -> (Ep, u32) {
    let mut s = Ep::new(false);
    let vtag = synthetic_peer(&mut s, vtag_seed, 500, now, true).server_vtag;
    (s, vtag)
}

#[test]
fn forward_tsn_past_buffered_fragments() {
    let now = 40_000;
    let (mut s, vtag) = peer(0x1357_2468, now);
    for (tsn, flags, part) in [(511, 2, "PART1_"), (512, 0, "PART2_"), (513, 1, "PART3")] {
        let pkt = build_data(vtag, tsn, 0, 0, 51, flags, part.as_bytes());
        s.feed(&pkt, now).unwrap();
    }
    assert!(s.msgs.is_empty());
    s.discard();
    s.feed(&forward_tsn(vtag, 650, &[]), now).unwrap();
    assert_eq!(s.payloads(), [b"PART1_PART2_PART3"]);
    assert_eq!(s.wire.queue.len(), 1);
    assert_eq!(rd_be32(&s.wire.queue[0][16..]), 650);
}

#[test]
fn abandoned_fragmented_message_is_discarded() {
    let now = 40_000;
    let (mut s, vtag) = peer(0x2468_1357, now);
    s.feed(&build_data(vtag, 501, 0, 0, 51, 2, b"BEGIN"), now)
        .unwrap();
    s.feed(&build_data(vtag, 503, 0, 0, 51, 1, b"END"), now)
        .unwrap();
    assert!(s.msgs.is_empty());
    s.feed(&forward_tsn(vtag, 503, &[(0, 0)]), now).unwrap();
    assert!(s.msgs.is_empty());
    s.feed(&build_data(vtag, 504, 0, 1, 51, 3, b"AFTER"), now)
        .unwrap();
    assert_eq!(s.payloads(), [b"AFTER"]);
}

#[test]
fn reordered_stream_across_missing_unordered() {
    let now = 40_000;
    let (mut s, vtag) = peer(0x9988_7766, now);
    s.feed(&build_data(vtag, 502, 0, 1, 51, 3, b"SSN_1"), now)
        .unwrap();
    assert!(s.msgs.is_empty());
    s.feed(&build_data(vtag, 501, 0, 0, 51, 3, b"SSN_0"), now)
        .unwrap();
    assert_eq!(s.payloads(), [b"SSN_0", b"SSN_1"]);
    s.feed(&build_data(vtag, 500, 2, 0, 51, 7, b"MOUSE_0"), now)
        .unwrap();
    assert_eq!(s.payloads()[2..], [b"MOUSE_0"]);
}

#[test]
fn contiguous_arrival_releases_buffered_successor() {
    let now = 40_000;
    let (mut s, vtag) = peer(0x7766_5544, now);
    s.feed(&build_data(vtag, 502, 0, 1, 51, 3, b"SSN_1"), now)
        .unwrap();
    assert!(s.msgs.is_empty());
    s.feed(&build_data(vtag, 500, 0, 0, 51, 3, b"SSN_0"), now)
        .unwrap();
    assert_eq!(s.payloads(), [b"SSN_0", b"SSN_1"]);
    s.feed(&build_data(vtag, 501, 2, 0, 51, 7, b"MOUSE_1"), now)
        .unwrap();
    assert_eq!(s.payloads()[2..], [b"MOUSE_1"]);
}
