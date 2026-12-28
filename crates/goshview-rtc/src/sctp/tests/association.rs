//! Port of `tailrtc/tests/test_sctp.c`.

use super::support::*;
use crate::sctp::*;
use crate::wire::{crc32c, rd_be16, rd_be32};

#[test]
fn crc32c_check_values() {
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c(b""), 0);
}

#[test]
fn malformed_packets() {
    let mut server = Ep::new(false);
    let now = 1000;
    assert_eq!(server.feed(&[], now), Err(PacketError::TooShort));
    assert_eq!(server.feed(&[0; 8], now), Err(PacketError::TooShort));

    let mut bad_crc = [0u8; 32];
    bad_crc[12] = 1;
    bad_crc[15] = 20;
    assert_eq!(server.feed(&bad_crc, now), Err(PacketError::BadChecksum));

    // Chunk length below the header size, then beyond the packet.
    for length_bytes in [[0, 2], [1, 0]] {
        let mut pkt = [0u8; 16];
        pkt[12] = 1;
        pkt[14..16].copy_from_slice(&length_bytes);
        reseal(&mut pkt);
        assert_eq!(server.feed(&pkt, now), Err(PacketError::BadChunkLength));
    }
}

#[test]
fn handshake_channel_and_large_messages() {
    let mut client = Ep::new(true);
    let mut server = Ep::new(false);
    let mut now = 1000;

    client.start(now);
    pump(&mut client, &mut server, &mut now, 10);
    assert!(client.sctp.is_established());
    assert!(server.sctp.is_established());
    assert_eq!((client.established, server.established), (1, 1));

    let open = dcep_open(0, "input");
    client.send_message(0, PPID_DCEP, &open, now).unwrap();
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(server.opens, [(0, "input".to_owned())]);
    assert!(server.sctp.is_dc_open());
    assert!(client.sctp.is_dc_open());

    let c2s = b"{\"type\":\"mouse-move\",\"x\":100}";
    client.send_text(c2s, now).unwrap();
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(server.msgs.len(), 1);
    assert_eq!(server.last(), c2s);

    let s2c = b"{\"type\":\"cursor\",\"shape\":\"pointer\"}";
    server.send_text(s2c, now).unwrap();
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(client.msgs.len(), 1);
    assert_eq!(client.last(), s2c);

    server.send_text(b"", now).unwrap();
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(client.msgs.len(), 2);
    assert!(client.last().is_empty());

    // 80 KiB fragmented message followed by an ordering sentinel.
    let big: Vec<u8> = (0..81_920u32).map(|i| b'A' + (i % 26) as u8).collect();
    server.send_text(&big, now).unwrap();
    server.send_text(b"ORDER_SENTINEL", now).unwrap();
    pump(&mut client, &mut server, &mut now, 40);
    assert_eq!(client.payloads()[2..], [&big[..], b"ORDER_SENTINEL"]);

    // The same with every 7th server packet lost.
    client.msgs.clear();
    server.wire.drop_every_n = 7;
    server.send_text(&big, now).unwrap();
    server.send_text(b"ORDER_SENTINEL", now).unwrap();
    pump(&mut client, &mut server, &mut now, 200);
    assert!(server.wire.dropped >= 5);
    assert_eq!(client.payloads(), [&big[..], b"ORDER_SENTINEL"]);

    let oversized = vec![b'A'; MAX_MESSAGE_SIZE + 1];
    assert_eq!(server.send_text(&oversized, now), Err(SendError::TooLarge));
}

#[test]
fn cookie_echo_adversarial() {
    let mut server = Ep::new(false);
    let t0 = 100_000;
    let hs = synthetic_peer(&mut server, 0x1234_5678, 1000, t0, false);
    assert!(!server.sctp.is_established());

    let good = chunk(10, 0, &hs.cookie);
    let rejected = |server: &mut Ep, vtag: u32, chunk: &[u8], now: u64| {
        let pkt = build_raw(vtag, chunk);
        assert_eq!(server.feed(&pkt, now), Err(PacketError::Rejected));
        assert!(!server.sctp.is_established());
    };

    // 1. Wrong verification tag.
    rejected(&mut server, hs.server_vtag ^ 1, &good, t0 + 10);
    // 2. Tampered cookie body (peer_rwnd). 3. Tampered MAC.
    for (offset, bit) in [(20, 0x01), (40, 0x80)] {
        let mut bad = good.clone();
        bad[4 + offset] ^= bit;
        rejected(&mut server, hs.server_vtag, &bad, t0 + 10);
    }
    // 4. Expired, and from before it was issued.
    rejected(&mut server, hs.server_vtag, &good, t0 + 60_001);
    rejected(&mut server, hs.server_vtag, &good, t0 - 1);
    // 5. Valid within the window.
    assert_eq!(server.feed(&hs.cookie_echo(), t0 + 59_999), Ok(()));
    assert!(server.sctp.is_established());
    // 6. After SHUTDOWN the same cookie must not reopen the association.
    let shutdown = build_raw(hs.server_vtag, &chunk(7, 0, &[0; 4]));
    assert_eq!(server.feed(&shutdown, t0 + 59_999), Ok(()));
    assert!(!server.sctp.is_established());
    assert_eq!(server.closed, 1);
    rejected(&mut server, hs.server_vtag, &good, t0 + 59_999);
}

#[test]
fn fragment_mismatch_heartbeat_and_tsn_wrap() {
    let mut server = Ep::new(false);
    let now = 5000;
    let vtag = synthetic_peer(&mut server, 0xCAFE_BABE, 0xFFFF_FFFE, now, true).server_vtag;

    // 1. TSN wraparound with out-of-order arrival.
    for k in [1u16, 3, 4, 0, 2] {
        let tsn = 0xFFFF_FFFEu32.wrapping_add(u32::from(k));
        let msg = format!("M{k}");
        let pkt = build_data(vtag, tsn, 0, k, 51, 3, msg.as_bytes());
        assert_eq!(server.feed(&pkt, now), Ok(()));
    }
    assert_eq!(server.payloads(), [b"M0", b"M1", b"M2", b"M3", b"M4"]);
    let dup = build_data(vtag, 0xFFFF_FFFE, 0, 0, 51, 3, b"DUP");
    assert_eq!(server.feed(&dup, now), Ok(()));
    assert_eq!(server.msgs.len(), 5);

    // 2. Continuation fragments with the wrong stream id or sequence number.
    let mut tsn = 3;
    let mut frag = |server: &mut Ep, sid, ssn, flags, data: &[u8]| {
        let pkt = build_data(vtag, tsn, sid, ssn, 51, flags, data);
        tsn += 1;
        assert_eq!(server.feed(&pkt, now), Ok(()));
    };
    frag(&mut server, 0, 10, 2, b"AAA");
    frag(&mut server, 1, 10, 1, b"BBB");
    assert_eq!(server.msgs.len(), 5);
    frag(&mut server, 0, 10, 1, b"CCC");
    assert_eq!(server.msgs.len(), 5);
    frag(&mut server, 0, 11, 2, b"DDD");
    frag(&mut server, 0, 12, 1, b"EEE");
    assert_eq!(server.msgs.len(), 5);
    frag(&mut server, 0, 13, 2, b"HELLO_");
    frag(&mut server, 0, 13, 1, b"WORLD");
    assert_eq!(server.msgs.len(), 6);
    assert_eq!(server.last(), b"HELLO_WORLD");

    // 3. SACK claiming five gap blocks that are not there.
    let mut bad_sack = build_sack(vtag, 0, 262_144, &[]);
    bad_sack[12 + 13] = 5;
    reseal(&mut bad_sack);
    assert_eq!(server.feed(&bad_sack, now), Ok(()));

    // 4. Path MTU probes are dropped, ordinary HEARTBEATs answered.
    server.discard();
    for (total, byte) in [(1188, 0x41), (1384, 0x42)] {
        let probe = build_raw(vtag, &chunk(4, 0, &vec![byte; total - 4]));
        assert_eq!(probe.len(), 12 + total);
        assert_eq!(server.feed(&probe, now), Ok(()));
        assert!(server.wire.queue.is_empty());
    }
    let heartbeat = build_raw(vtag, &chunk(4, 0, &[0x55; 12]));
    assert_eq!(server.feed(&heartbeat, now), Ok(()));
    assert_eq!(server.wire.queue.len(), 1);
    assert_eq!(server.wire.queue[0][12], 5);
    assert_eq!(server.wire.queue[0][16..], [0x55; 12]);
}

/// The C test had `send_cb` report WANT_WRITE. Here a blocked transport means
/// the caller does not poll.
#[test]
fn blocked_transport_keeps_data_for_later() {
    let mut now = 2000;
    let (mut client, mut server) = connected(&mut now);
    client
        .send_message(0, PPID_DCEP, &dcep_open(0, "input"), now)
        .unwrap();
    pump(&mut client, &mut server, &mut now, 10);
    assert!(server.sctp.is_dc_open());
    server.discard();

    let payload = "WANT_WRITE_RETRY_PAYLOAD";
    server.sctp.send_text(payload).unwrap();
    for _ in 0..3 {
        server.sctp.tick(now);
    }
    assert_eq!(server.sctp.buffered_amount(0), payload.len());
    // No retransmission timer runs for data that has not been sent.
    assert_eq!(server.sctp.next_timeout_ms(now), None);

    let pkt = server.sctp.poll_transmit(now).expect("the queued chunk");
    assert_eq!(server.sctp.poll_transmit(now), None);
    assert_eq!(server.sctp.buffered_amount(0), 0);
    assert_eq!(server.sctp.next_timeout_ms(now), Some(200));
    assert_eq!(client.feed(&pkt, now), Ok(()));
    assert_eq!(client.payloads(), [payload.as_bytes()]);
}

#[test]
fn withdrawn_sack_gap_ack() {
    let mut server = Ep::new(false);
    let now = 10_000;
    let vtag = synthetic_peer(&mut server, 0x1122_3344, 100, now, true).server_vtag;

    server.send_message(0, 51, &[b'X'; 2560], now).unwrap();
    let tsns: Vec<u32> = server
        .wire
        .queue
        .iter()
        .map(|p| rd_be32(&p[16..]))
        .collect();
    assert_eq!(tsns.len(), 3);
    assert_eq!(tsns[1..], [tsns[0] + 1, tsns[0] + 2]);
    server.discard();

    let gap = build_sack(vtag, tsns[0], 262_144, &[(2, 2)]);
    assert_eq!(server.feed(&gap, now + 10), Ok(()));
    let reneged = build_sack(vtag, tsns[0], 262_144, &[]);
    assert_eq!(server.feed(&reneged, now + 20), Ok(()));

    server.discard();
    server.tick(now + 250);
    let resent: Vec<u32> = server
        .wire
        .queue
        .iter()
        .map(|p| rd_be32(&p[16..]))
        .collect();
    assert_eq!(resent, tsns[1..]);
}

#[test]
fn zero_window_probe() {
    let mut server = Ep::new(false);
    let now = 20_000;
    let vtag = synthetic_peer(&mut server, 0x5566_7788, 200, now, true).server_vtag;

    server.send_message(0, 51, b"probe-setup\0", now).unwrap();
    assert_eq!(server.wire.queue.len(), 1);
    let tsn = rd_be32(&server.wire.queue[0][16..]);
    server.discard();
    assert_eq!(
        server.feed(&build_sack(vtag, tsn, 0, &[]), now + 10),
        Ok(())
    );

    // Five chunks against a closed window: one probe only.
    server.send_message(0, 51, &[b'Z'; 5000], now + 20).unwrap();
    assert_eq!(server.wire.queue.len(), 1);
    server.tick(now + 50);
    assert_eq!(server.wire.queue.len(), 1);

    let probe = rd_be32(&server.wire.queue[0][16..]);
    server.discard();
    let reopened = build_sack(vtag, probe, 65_536, &[]);
    assert_eq!(server.feed(&reopened, now + 60), Ok(()));
    assert_eq!(server.wire.queue.len(), 4);
}

/// In C the session layer enforced `a=max-message-size`; here the association
/// does, from its configuration.
#[test]
fn peer_max_message_size() {
    let mut sctp = Association::new(Config {
        max_send_size: 1024,
        ..Config::default()
    });
    assert_eq!(sctp.send_binary(&[b'A'; 1025]), Err(SendError::TooLarge));
    assert_eq!(sctp.send_binary(&[b'A'; 1024]), Err(SendError::NotOpen));
}

#[test]
fn interactive_streams_are_acked_at_once() {
    let mut server = Ep::new(false);
    let mut now = 1000;
    let mut tsn = 100;
    let vtag = synthetic_peer(&mut server, 1234, tsn, now, true).server_vtag;

    for (sid, label) in ["input", "mouse", "bulk"].into_iter().enumerate() {
        let sid = sid as u16;
        let pkt = build_data(vtag, tsn, sid, 0, 50, 3, &dcep_open(0, label));
        tsn += 1;
        assert_eq!(server.feed(&pkt, now), Ok(()));
        server.tick(now + 25);
        server.discard();
        now += 30;
        for seq in 1..=3 {
            let movement = [1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            let pkt = build_data(vtag, tsn, sid, seq, 53, 3, &movement);
            tsn += 1;
            let before = server.msgs.len();
            assert_eq!(server.feed(&pkt, now + 30), Ok(()));
            assert_eq!(server.msgs.len(), before + 1);
            assert_eq!(server.last(), movement);
            if sid < 2 {
                assert_eq!(server.wire.queue.len(), 1);
                let sack = &server.wire.queue[0];
                assert_eq!(sack[12], 3);
                assert_eq!(rd_be32(&sack[16..]), tsn - 1);
                server.discard();
                server.tick(now + 31);
                assert!(server.wire.queue.is_empty());
            } else {
                assert!(server.wire.queue.is_empty());
                assert_eq!(server.sctp.next_timeout_ms(now + 35), Some(15));
                server.tick(now + 50);
                assert_eq!(server.wire.queue.len(), 1);
                server.discard();
                break;
            }
            now += 2;
        }
    }

    // Two bundled chunks produce one SACK.
    let mut both = data_chunk(tsn, 0, 4, 53, 3, &[0; 10]);
    both.extend(data_chunk(tsn + 1, 0, 5, 53, 3, &[0; 10]));
    tsn += 2;
    server.discard();
    assert_eq!(server.feed(&build_raw(vtag, &both), now + 60), Ok(()));
    assert_eq!(server.wire.queue.len(), 1);
    assert_eq!(rd_be32(&server.wire.queue[0][16..]), tsn - 1);
    server.discard();

    // First fragment waits, the second makes two unacked, the last one ends.
    let body = [0x42; 1024];
    for (flags, at, acked) in [(2u8, 70, false), (0, 71, true), (1, 72, true)] {
        let pkt = build_data(vtag, tsn, 0, 6, 53, flags, &body);
        tsn += 1;
        assert_eq!(server.feed(&pkt, now + at), Ok(()));
        assert_eq!(server.wire.queue.len(), usize::from(acked));
        if flags == 1 {
            assert_eq!(rd_be32(&server.wire.queue[0][16..]), tsn - 1);
        }
        server.discard();
    }

    let pkt = build_data(vtag, tsn, 4, 0, 53, 3, &[5, 0, 0, 1, b'k']);
    tsn += 1;
    assert_eq!(server.feed(&pkt, now + 75), Ok(()));
    assert_eq!(server.wire.queue.len(), 1);
    assert_eq!(rd_be32(&server.wire.queue[0][16..]), tsn - 1);
    assert_eq!(rd_be16(&server.wire.queue[0][24..]), 0);
}
