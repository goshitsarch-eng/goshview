//! Port of `tailrtc/tests/sctp/liveness.c`.

use super::support::*;
use crate::sctp::*;
use crate::wire::{rd_be16, rd_be32};

#[test]
fn input_loss_reorder_soak() {
    let mut server = Ep::new(false);
    let mut now = 10_000u64;
    let mut tsn = 0xffff_ff00u32;
    let vtag = synthetic_peer(&mut server, 0x10_8108, tsn, now, true).server_vtag;
    let input = [5u8, 0, 0, 1, b'A'];
    let mouse = [1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut ssn = 0u16;
    let mut seen = 0;
    for _ in 0..100_000 {
        // A missing unordered TSN, two reordered reliable keys, then a move.
        let pkt = build_data(
            vtag,
            tsn.wrapping_add(2),
            0,
            ssn.wrapping_add(1),
            53,
            3,
            &input,
        );
        assert_eq!(server.feed(&pkt, now), Ok(()));
        assert_eq!(server.msgs.len(), 0);
        let pkt = build_data(vtag, tsn.wrapping_add(1), 0, ssn, 53, 3, &input);
        assert_eq!(server.feed(&pkt, now), Ok(()));
        assert_eq!(server.msgs.len(), 2);
        let pkt = build_data(vtag, tsn.wrapping_add(3), 2, 0, 53, 7, &mouse);
        assert_eq!(server.feed(&pkt, now), Ok(()));
        assert_eq!(server.msgs.len(), 3);
        // The sender abandons the lost packet with FORWARD-TSN.
        let forward = build_raw(vtag, &chunk(192, 0, &tsn.to_be_bytes()));
        assert_eq!(server.feed(&forward, now), Ok(()));
        assert_eq!(server.msgs.len(), 3);
        let sack = server.wire.queue.back().expect("SACK");
        assert_eq!(rd_be32(&sack[16..]), tsn.wrapping_add(3));
        server.discard();
        server.tick(now);
        seen += server.msgs.len();
        server.msgs.clear();
        now += 25;
        tsn = tsn.wrapping_add(4);
        ssn = ssn.wrapping_add(2);
    }
    assert!(server.sctp.is_established());
    assert_eq!(seen, 300_000);
}

#[test]
fn bidirectional_loss_recovery_after_outage() {
    let mut now = 10_000;
    let (mut a, mut b) = connected(&mut now);
    a.wire.drop_every_n = 3;
    b.wire.drop_every_n = 4;
    let mut message = [0u8; 1024];
    message[0] = 5;
    for _ in 0..300 {
        a.send_message(0, 53, &message, now).unwrap();
    }
    // Nothing gets through for five seconds.
    for _ in 0..50 {
        a.discard();
        b.discard();
        now += 100;
        a.tick(now);
        b.tick(now);
    }
    a.discard();
    b.discard();
    pump(&mut a, &mut b, &mut now, 10_000);
    assert_eq!(b.msgs.len(), 300);
    assert!(a.wire.dropped > 0);
    assert!(b.wire.dropped > 0);
    assert!(a.sctp.is_established());
    assert!(b.sctp.is_established());
}

#[test]
fn abort_verification_tag() {
    let now = 20_000;
    let abort = |vtag: u32, flags: u8| build_raw(vtag, &chunk(6, flags, &[]));
    let peer_vtag = 0x55AA_1234;

    // 1. ESTABLISHED: invalid combinations are ignored.
    let mut server = Ep::new(false);
    let vtag = synthetic_peer(&mut server, peer_vtag, 100, now, true).server_vtag;
    assert_ne!(vtag, peer_vtag);
    for (tag, flags) in [
        (0, 0),
        (vtag ^ 1, 0),
        (peer_vtag, 0),
        (0, 1),
        (peer_vtag ^ 1, 1),
        (vtag, 1),
    ] {
        assert_eq!(
            server.feed(&abort(tag, flags), now),
            Err(PacketError::Rejected)
        );
    }
    assert!(server.sctp.is_established());
    let ping = build_data(vtag, 100, 0, 0, 53, 3, b"ping");
    assert_eq!(server.feed(&ping, now), Ok(()));
    assert_eq!(server.msgs.len(), 1);

    // A valid one with reserved flag bits set closes and drops the SACK timer.
    server.discard();
    assert_eq!(server.feed(&abort(vtag, 0xFE), now), Ok(()));
    assert!(!server.sctp.is_established());
    assert!(!server.sctp.is_dc_open());
    assert_eq!(server.closed, 1);
    server.tick(now + 5000);
    assert!(server.wire.queue.is_empty());
    // CLOSED: both forms are rejected although the tags are remembered.
    assert_eq!(
        server.feed(&abort(vtag, 0), now),
        Err(PacketError::Rejected)
    );
    assert_eq!(
        server.feed(&abort(peer_vtag, 1), now),
        Err(PacketError::Rejected)
    );

    // 2. The T bit form with an error cause.
    let mut server = Ep::new(false);
    synthetic_peer(&mut server, peer_vtag, 200, now, true);
    let with_cause = build_raw(peer_vtag, &chunk(6, 1, &[0, 12, 0, 4]));
    assert_eq!(server.feed(&with_cause, now), Ok(()));
    assert!(!server.sctp.is_established());
    server.tick(now + 5000);
    assert!(server.wire.queue.is_empty());

    // 3. COOKIE_WAIT: the peer tag is unknown, so only our own counts.
    let mut client = Ep::new(true);
    client.start(now);
    assert_eq!(client.wire.queue.len(), 1);
    let client_vtag = rd_be32(&client.wire.queue[0][16..]);
    assert_ne!(client_vtag, 0);
    client.discard();
    for (tag, flags) in [(0, 1), (client_vtag, 1), (client_vtag ^ 1, 0)] {
        assert_eq!(
            client.feed(&abort(tag, flags), now),
            Err(PacketError::Rejected)
        );
    }
    assert_eq!(client.feed(&abort(client_vtag, 0), now), Ok(()));
    client.tick(now + 5000);
    assert!(client.wire.queue.is_empty());

    // 4. COOKIE_ECHOED: the T bit form with the peer tag.
    let mut client = Ep::new(true);
    let mut server = Ep::new(false);
    client.start(now);
    let init = client.wire.queue.pop_front().expect("INIT");
    let client_vtag = rd_be32(&init[16..]);
    assert_eq!(server.feed(&init, now), Ok(()));
    let ack = server.wire.queue.pop_front().expect("INIT-ACK");
    let vtag = rd_be32(&ack[16..]);
    assert_eq!(client.feed(&ack, now), Ok(()));
    client.discard(); // the COOKIE-ECHO is lost
    assert_eq!(
        client.feed(&abort(vtag, 0), now),
        Err(PacketError::Rejected)
    );
    assert_eq!(
        client.feed(&abort(client_vtag, 1), now),
        Err(PacketError::Rejected)
    );
    assert_eq!(client.feed(&abort(vtag, 1), now), Ok(()));
    client.tick(now + 5000);
    assert!(client.wire.queue.is_empty());

    // 5. LISTEN: ABORTs are discarded and a valid cookie still works.
    let mut server = Ep::new(false);
    let hs = synthetic_peer(&mut server, peer_vtag, 300, now, false);
    for (tag, flags) in [(0, 1), (hs.server_vtag, 0), (peer_vtag, 1)] {
        assert_eq!(
            server.feed(&abort(tag, flags), now),
            Err(PacketError::Rejected)
        );
    }
    assert_eq!(server.feed(&hs.cookie_echo(), now + 5), Ok(()));
    assert!(server.sctp.is_established());
}

#[test]
fn input_burst_across_loss() {
    let mut server = Ep::new(false);
    let base = 0xffff_ff00u32;
    let hs = synthetic_peer(&mut server, 0x1240, base, 1000, false);
    // The advertised credit is taken from the INIT-ACK.
    let mut probe = Ep::new(false);
    let init = build_raw(
        0,
        &chunk(1, 0, &[0, 0, 0, 1, 0, 4, 0, 0, 0, 64, 0, 64, 0, 0, 0, 1]),
    );
    probe.feed(&init, 1000).unwrap();
    let credit = rd_be32(&probe.wire.queue[0][20..]);
    assert!(credit >= 4096);
    assert_eq!(server.feed(&hs.cookie_echo(), 1005), Ok(()));
    server.discard();

    let mouse = [1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut pen = [0u8; 24];
    pen[0] = 9;
    let mut pens = 0u32;
    let vtag = hs.server_vtag;
    // Lose SSN 0, then send 500 mouse and 120 ordered pen events.
    for i in 1..=620u32 {
        let ordered = i * 120 / 620 != pens;
        if ordered {
            pens += 1;
            pen[1..3].copy_from_slice(&(pens as u16).to_be_bytes());
        }
        let tsn = base.wrapping_add(i);
        let pkt = if ordered {
            build_data(vtag, tsn, 0, pens as u16, 53, 3, &pen)
        } else {
            build_data(vtag, tsn, 2, 0, 53, 7, &mouse)
        };
        assert_eq!(server.feed(&pkt, u64::from(1010 + i * 500 / 620)), Ok(()));
        assert_eq!(server.msgs.len(), (i - pens) as usize);
        assert_eq!(server.wire.queue.len(), 1);
        let ack = server.wire.queue.pop_front().expect("SACK");
        assert_eq!((ack.len(), ack[12]), (32, 3));
        assert_eq!(rd_be32(&ack[16..]), base.wrapping_sub(1));
        assert_eq!(rd_be16(&ack[24..]), 1);
        assert_eq!(
            (rd_be16(&ack[28..]), u32::from(rd_be16(&ack[30..]))),
            (2, i + 1)
        );
        assert_eq!(rd_be32(&ack[20..]), credit - pens * pen.len() as u32);
    }
    assert_eq!(pens, 120);
    pen[1..3].fill(0);
    let first = build_data(vtag, base, 0, 0, 53, 3, &pen);
    assert_eq!(server.feed(&first, 1511), Ok(()));
    assert_eq!(server.msgs.len(), 621);
    assert_eq!(rd_be16(&server.last()[1..]), 120);
    let ack = server.wire.queue.pop_front().expect("SACK");
    assert_eq!(ack.len(), 28);
    assert_eq!(rd_be32(&ack[16..]), base.wrapping_add(620));
    assert_eq!(rd_be32(&ack[20..]), credit);
    assert_eq!(rd_be16(&ack[24..]), 0);
}

#[test]
fn receive_credit_and_gap_limit() {
    let mut server = Ep::new(false);
    let vtag = synthetic_peer(&mut server, 0x812, 1, 1000, true).server_vtag;
    let credit = 8192u32;
    let payload = [1u8];
    // Fill the window with one-byte ordered messages behind SSN 0.
    for i in 1..=credit {
        let pkt = build_data(vtag, i + 1, 0, i as u16, 53, 3, &payload);
        assert_eq!(server.feed(&pkt, u64::from(1010 + i)), Ok(()));
        assert_eq!(server.wire.queue.len(), 1);
        let ack = server.wire.queue.pop_front().expect("SACK");
        assert_eq!(ack.len(), 32);
        assert_eq!(rd_be32(&ack[20..]), credit - i);
        assert_eq!(
            (rd_be16(&ack[28..]), u32::from(rd_be16(&ack[30..]))),
            (2, i + 1)
        );
    }
    assert!(server.msgs.is_empty());
    let first = build_data(vtag, 1, 0, 0, 53, 3, &payload);
    assert_eq!(server.feed(&first, u64::from(1011 + credit)), Ok(()));
    assert_eq!(server.msgs.len(), credit as usize + 1);
    let ack = server.wire.queue.pop_front().expect("SACK");
    assert_eq!(ack.len(), 28);
    assert_eq!(rd_be32(&ack[20..]), credit);

    // Only the lowest gap blocks that fit are reported, with a duplicate.
    let mut pkt = Vec::new();
    for i in 1..=320u32 {
        pkt = build_data(vtag, credit + 1 + 2 * i, 2, 0, 53, 7, &payload);
        assert_eq!(server.feed(&pkt, u64::from(1012 + credit + i)), Ok(()));
        server.discard();
    }
    assert_eq!(server.feed(&pkt, u64::from(1333 + credit)), Ok(()));
    assert_eq!(server.msgs.len(), credit as usize + 321);
    let ack = server.wire.queue.pop_front().expect("SACK");
    let gaps = rd_be16(&ack[24..]);
    assert!(gaps > 32 && ack.len() == 32 + 4 * usize::from(gaps) && ack.len() <= 1200);
    assert_eq!(rd_be16(&ack[26..]), 1);
    assert_eq!(rd_be32(&ack[ack.len() - 4..]), credit + 641);
    for i in 0..gaps {
        let at = 28 + 4 * usize::from(i);
        assert_eq!(rd_be16(&ack[at..]), 2 * (i + 1));
        assert_eq!(rd_be16(&ack[at + 2..]), 2 * (i + 1));
    }
}
