//! Behaviour the C never needed: opening channels, running as either end,
//! sending unordered and unreliable messages, and staying within bounds when
//! driven through queues instead of callbacks.

use std::collections::{BTreeMap, HashSet};

use super::support::*;
use crate::sctp::*;
use crate::wire::{rd_be16, rd_be32};

/// xorshift64*, so that every run sees the same network.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// One direction of a network that loses, duplicates and reorders.
#[derive(Default)]
struct Link {
    in_flight: BTreeMap<(u64, u64), Vec<u8>>,
    order: u64,
    loss: u64,
    duplicate: u64,
    jitter_ms: u64,
}

impl Link {
    fn accept(&mut self, from: &mut Ep, now: u64, rng: &mut Rng) {
        while let Some(pkt) = from.wire.queue.pop_front() {
            if rng.chance(self.loss) {
                continue;
            }
            let copies = if rng.chance(self.duplicate) { 2 } else { 1 };
            for _ in 0..copies {
                let at = now + 2 + rng.below(self.jitter_ms + 1);
                self.order += 1;
                self.in_flight.insert((at, self.order), pkt.clone());
            }
        }
    }

    fn deliver(&mut self, to: &mut Ep, now: u64) {
        while let Some(entry) = self.in_flight.first_entry() {
            if entry.key().0 > now {
                break;
            }
            let pkt = entry.remove();
            to.feed(&pkt, now).expect("valid packet");
        }
    }
}

struct Network {
    client: Ep,
    server: Ep,
    up: Link,
    down: Link,
    rng: Rng,
    now: u64,
}

impl Network {
    fn new(seed: u64, loss: u64, duplicate: u64, jitter_ms: u64) -> Self {
        let link = || Link {
            loss,
            duplicate,
            jitter_ms,
            ..Link::default()
        };
        let mut net = Self {
            client: Ep::new(true),
            server: Ep::new(false),
            up: link(),
            down: link(),
            rng: Rng(seed),
            now: 1000,
        };
        net.client.start(net.now);
        net
    }

    fn step(&mut self) {
        self.up.accept(&mut self.client, self.now, &mut self.rng);
        self.down.accept(&mut self.server, self.now, &mut self.rng);
        self.now += 1;
        self.up.deliver(&mut self.server, self.now);
        self.down.deliver(&mut self.client, self.now);
        for ep in [&mut self.client, &mut self.server] {
            if ep.sctp.next_timeout_ms(self.now) == Some(0) {
                ep.tick(self.now);
            }
        }
    }

    fn run_until(&mut self, what: &str, mut done: impl FnMut(&Self) -> bool) {
        for _ in 0..3_000_000 {
            if done(self) {
                return;
            }
            self.step();
        }
        panic!("timed out waiting for {what} at {} ms", self.now);
    }
}

fn message(rng: &mut Rng, stream_id: u16) -> Msg {
    let len = match rng.below(20) {
        0 => 0,
        1 => MAX_MESSAGE_SIZE,
        2 | 3 => 1024 * (1 + rng.below(40) as usize) + rng.below(3) as usize - 1,
        _ => 1 + rng.below(200) as usize,
    };
    let salt = rng.next();
    Msg {
        stream_id,
        binary: rng.chance(50),
        data: (0..len)
            .map(|i| (salt.wrapping_add(i as u64 * 31) >> 3) as u8)
            .collect(),
    }
}

#[test]
fn client_opens_channels_before_connecting() {
    let mut now = 1000;
    let mut client = Ep::new(true);
    let mut server = Ep::new(false);
    let input = client.open("input", ChannelOptions::RELIABLE, now);
    let mouse = client.open("mouse", ChannelOptions::UNRELIABLE, now);
    assert_eq!((input, mouse), (0, 2));
    assert_eq!(client.send(input, b"x", true, now), Err(SendError::NotOpen));

    client.start(now);
    pump(&mut client, &mut server, &mut now, 10);
    let both = [(0, "input".to_owned()), (2, "mouse".to_owned())];
    assert_eq!(server.opens, both);
    assert_eq!(client.opens, both);
    for ep in [&client, &server] {
        assert!(ep.sctp.is_dc_open());
        assert_eq!(ep.sctp.primary_stream(), Some(0));
    }
}

#[test]
fn server_channels_use_odd_stream_ids() {
    let mut now = 1000;
    let (mut client, mut server) = connected(&mut now);
    assert!(!client.sctp.is_dc_open());
    assert_eq!(server.send_text(b"x", now), Err(SendError::NotOpen));
    let sid = server.open("files", ChannelOptions::RELIABLE, now);
    assert_eq!(sid, 1);
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(client.opens, [(1, "files".to_owned())]);
    assert_eq!(server.opens, client.opens);
    client.send(sid, b"from client", false, now).unwrap();
    server.send(sid, b"from server", true, now).unwrap();
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(server.payloads(), [b"from client"]);
    assert_eq!(client.payloads(), [b"from server"]);
}

#[test]
fn dcep_open_on_the_wire() {
    let mut now = 1000;
    let (mut client, _server) = connected(&mut now);
    client.open("input", ChannelOptions::RELIABLE, now);
    client.open("mouse", ChannelOptions::UNRELIABLE, now);
    let expected: [(u16, &[u8]); 2] = [
        (0, b"\x03\x00\x01\x00\0\0\0\0\x00\x05\0\0input"),
        (2, b"\x03\x81\x01\x00\0\0\0\0\x00\x05\0\0mouse"),
    ];
    for (pkt, (sid, body)) in client.wire.queue.iter().zip(expected) {
        assert_eq!(pkt[12..14], [0, 3], "an ordered, unfragmented DATA chunk");
        assert_eq!(usize::from(rd_be16(&pkt[14..])), 16 + body.len());
        assert_eq!(rd_be16(&pkt[20..]), sid);
        assert_eq!(rd_be32(&pkt[24..]), PPID_DCEP);
        assert_eq!(&pkt[28..28 + body.len()], body);
    }
    assert_eq!(client.wire.queue.len(), 2);
}

#[test]
fn unordered_channel_stays_ordered_until_acknowledged() {
    let mut now = 1000;
    let (mut client, mut server) = connected(&mut now);
    let mouse = client.open("mouse", ChannelOptions::UNRELIABLE, now);
    client.send(mouse, b"early", true, now).unwrap();
    assert_eq!(client.wire.queue[1][13], 3);
    pump(&mut client, &mut server, &mut now, 10);
    client.send(mouse, b"later", true, now).unwrap();
    assert_eq!(client.wire.queue[0][13], 7);
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(server.payloads(), [&b"early"[..], b"later"]);
}

#[test]
fn channel_limits_and_errors() {
    let mut now = 1000;
    let (mut client, mut server) = connected(&mut now);
    let long = "x".repeat(128);
    assert_eq!(
        client.sctp.open_channel(&long, ChannelOptions::RELIABLE),
        Err(SendError::TooLarge)
    );
    for i in 0..32 {
        assert_eq!(client.open("c", ChannelOptions::RELIABLE, now), 2 * i);
    }
    assert_eq!(
        client.sctp.open_channel("c", ChannelOptions::RELIABLE),
        Err(SendError::Full)
    );
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(server.opens.len(), 32);
    assert_eq!(client.opens.len(), 32);
    assert_eq!(client.send(1, b"x", true, now), Err(SendError::NotOpen));

    let abort = build_raw(client.sctp.local_vtag, &chunk(6, 0, &[]));
    client.feed(&abort, now).unwrap();
    assert_eq!(client.closed, 1);
    assert_eq!(client.send(0, b"x", true, now), Err(SendError::NotOpen));
    assert_eq!(client.send_text(b"x", now), Err(SendError::NotOpen));
    assert_eq!(
        client.sctp.open_channel("c", ChannelOptions::RELIABLE),
        Err(SendError::NotOpen)
    );
    client.start(now);
    assert!(client.wire.queue.is_empty());
    assert_eq!(client.sctp.next_timeout_ms(now), None);
}

#[test]
fn text_binary_empty_and_largest_messages_both_ways() {
    let mut now = 1000;
    let (mut client, mut server) = connected(&mut now);
    let sid = client.open("input", ChannelOptions::RELIABLE, now);
    pump(&mut client, &mut server, &mut now, 10);

    let big: Vec<u8> = (0..MAX_MESSAGE_SIZE).map(|i| (i % 251) as u8).collect();
    let sent: [(&[u8], bool); 6] = [
        (b"text", false),
        (b"binary", true),
        (b"", false),
        (b"", true),
        (&big, true),
        (b"after", false),
    ];
    for (data, binary) in sent {
        client.send(sid, data, binary, now).unwrap();
        server.send(sid, data, binary, now).unwrap();
    }
    pump(&mut client, &mut server, &mut now, 400);
    for ep in [&client, &server] {
        let got: Vec<(&[u8], bool)> = ep.msgs.iter().map(|m| (&m.data[..], m.binary)).collect();
        assert_eq!(got, sent);
    }
    let too_big = vec![0; MAX_MESSAGE_SIZE + 1];
    assert_eq!(
        client.send(sid, &too_big, true, now),
        Err(SendError::TooLarge)
    );
}

#[test]
fn reliable_delivery_under_loss_reordering_and_duplication() {
    for (seed, loss, duplicate, jitter) in [
        (1, 0, 0, 0),
        (2, 2, 2, 5),
        (3, 10, 10, 30),
        (4, 20, 5, 15),
        (5, 0, 50, 60),
        (6, 30, 20, 40),
    ] {
        let mut net = Network::new(seed, loss, duplicate, jitter);
        let sid = net.client.open("input", ChannelOptions::RELIABLE, net.now);
        net.run_until("the channel", |n| {
            n.client.sctp.is_dc_open() && n.server.sctp.is_dc_open()
        });

        let mut rng = Rng(seed * 7919);
        let up: Vec<Msg> = (0..60).map(|_| message(&mut rng, sid)).collect();
        let down: Vec<Msg> = (0..60).map(|_| message(&mut rng, sid)).collect();
        let (mut i, mut j) = (0, 0);
        while i < up.len() || j < down.len() {
            if let Some(m) = up.get(i) {
                match net.client.send(sid, &m.data, m.binary, net.now) {
                    Ok(()) => i += 1,
                    Err(e) => assert_eq!(e, SendError::Full),
                }
            }
            if let Some(m) = down.get(j) {
                match net.server.send(sid, &m.data, m.binary, net.now) {
                    Ok(()) => j += 1,
                    Err(e) => assert_eq!(e, SendError::Full),
                }
            }
            net.step();
        }
        net.run_until("every message", |n| {
            n.server.msgs.len() >= up.len() && n.client.msgs.len() >= down.len()
        });
        // Let stray duplicates and retransmissions arrive.
        for _ in 0..5000 {
            net.step();
        }
        assert!(net.server.msgs == up, "seed {seed}: client to server");
        assert!(net.client.msgs == down, "seed {seed}: server to client");
        assert_eq!(net.server.opens.len(), 1, "seed {seed}");
    }
}

/// The DATA chunk of a packet this implementation sent, as (tsn, sid, ppid).
fn sent_data(pkt: &[u8]) -> Option<(u32, u16, u32)> {
    (pkt[12] == 0).then(|| {
        (
            rd_be32(&pkt[16..]),
            rd_be16(&pkt[20..]),
            rd_be32(&pkt[24..]),
        )
    })
}

#[test]
fn mouse_moves_are_never_retransmitted() {
    for (seed, loss, duplicate, jitter) in [(11, 5, 2, 3), (12, 25, 10, 25), (13, 40, 0, 10)] {
        let mut net = Network::new(seed, loss, duplicate, jitter);
        let input = net.client.open("input", ChannelOptions::RELIABLE, net.now);
        let mouse = net
            .client
            .open("mouse", ChannelOptions::UNRELIABLE, net.now);
        net.run_until("both channels", |n| n.client.opens.len() == 2);

        let mut transmitted = HashSet::new();
        let keys = 200u32;
        let mut keys_queued = 0;
        let mut moves = 0u32;
        for i in 0..2000u32 {
            // Like the web viewer, send a move only when nothing is backed up.
            if net.client.sctp.buffered_amount(mouse) == 0
                && net.client.sctp.buffered_amount(input) == 0
            {
                match net.client.send(mouse, &i.to_be_bytes(), true, net.now) {
                    Ok(()) => moves += 1,
                    Err(e) => assert_eq!(e, SendError::Full),
                }
            }
            // Keys must not be lost, so one that does not fit is retried.
            while keys_queued < (i / 10 + 1).min(keys) {
                let key = keys_queued.to_string().into_bytes();
                match net.client.send(input, &key, false, net.now) {
                    Ok(()) => keys_queued += 1,
                    Err(e) => {
                        assert_eq!(e, SendError::Full);
                        break;
                    }
                }
            }
            // Watch what the client puts on the wire before the link takes it.
            for _ in 0..3 {
                for pkt in &net.client.wire.queue {
                    if let Some((tsn, sid, ppid)) = sent_data(pkt)
                        && sid == mouse
                        && ppid != PPID_DCEP
                    {
                        assert!(transmitted.insert(tsn), "seed {seed}: TSN sent twice");
                    }
                }
                net.step();
            }
        }
        while keys_queued < keys {
            let key = keys_queued.to_string().into_bytes();
            if net.client.send(input, &key, false, net.now).is_ok() {
                keys_queued += 1;
            }
            net.step();
        }
        assert!(moves > 500, "seed {seed}: only {moves} moves sent");
        net.run_until("the window to empty", |n| {
            n.client.sctp.next_timeout_ms(n.now).is_none()
        });
        for _ in 0..500 {
            net.step();
        }

        let got_keys: Vec<Vec<u8>> = net
            .server
            .msgs
            .iter()
            .filter(|m| m.stream_id == input)
            .map(|m| m.data.clone())
            .collect();
        let want: Vec<Vec<u8>> = (0..keys).map(|k| k.to_string().into_bytes()).collect();
        assert_eq!(got_keys, want, "seed {seed}");

        let got_moves: Vec<u32> = net
            .server
            .msgs
            .iter()
            .filter(|m| m.stream_id == mouse)
            .map(|m| rd_be32(&m.data))
            .collect();
        let unique: HashSet<u32> = got_moves.iter().copied().collect();
        assert_eq!(
            unique.len(),
            got_moves.len(),
            "seed {seed}: duplicated move"
        );
        // Roughly the share the link let through; far from all or nothing.
        assert!(got_moves.len() < moves as usize, "seed {seed}");
        assert!(
            got_moves.len() > (moves as usize) * (90 - loss as usize) / 100,
            "seed {seed}: only {} of {moves} moves",
            got_moves.len()
        );
        println!("seed {seed}: {} of {moves} moves arrived", got_moves.len());
        assert_eq!(net.client.sctp.buffered_amount(mouse), 0);
    }
}

/// Connected pair with one channel of the given kind, both queues empty.
fn channel(options: ChannelOptions) -> (Ep, Ep, u16, u64) {
    let mut now = 1000;
    let (mut client, mut server) = connected(&mut now);
    let sid = client.open("data", options, now);
    pump(&mut client, &mut server, &mut now, 10);
    assert_eq!(client.opens.len(), 1);
    (client, server, sid, now)
}

fn deliver(from: &mut Ep, to: &mut Ep, now: u64) {
    while let Some(pkt) = from.wire.queue.pop_front() {
        to.feed(&pkt, now).unwrap();
    }
}

#[test]
fn lost_unreliable_message_is_forwarded_past_on_timeout() {
    let (mut client, mut server, sid, now) = channel(ChannelOptions::UNRELIABLE);
    client.send(sid, b"lost", true, now).unwrap();
    client.discard();
    client.tick(now + 200);
    assert_eq!(client.wire.queue.len(), 1);
    let fwd = client.wire.queue[0].clone();
    assert_eq!(
        fwd[12..16],
        [192, 0, 0, 8],
        "no stream pairs when unordered"
    );

    // Losing the FORWARD-TSN too only delays it.
    client.discard();
    client.tick(now + 600);
    assert_eq!(client.wire.queue, [fwd]);
    deliver(&mut client, &mut server, now + 600);
    deliver(&mut server, &mut client, now + 600);
    assert!(client.wire.queue.is_empty());
    assert_eq!(client.sctp.next_timeout_ms(now + 600), None);

    client.send(sid, b"next", true, now + 700).unwrap();
    deliver(&mut client, &mut server, now + 700);
    assert_eq!(server.payloads(), [b"next"]);
}

#[test]
fn three_gap_reports_abandon_without_waiting() {
    let (mut client, mut server, sid, now) = channel(ChannelOptions::UNRELIABLE);
    client.send(sid, b"lost", true, now).unwrap();
    client.discard();
    for i in 0..3u8 {
        client.send(sid, &[i], true, now).unwrap();
        deliver(&mut client, &mut server, now);
        deliver(&mut server, &mut client, now);
    }
    // The third report produced a FORWARD-TSN and no retransmission.
    assert_eq!(client.wire.queue.len(), 1);
    assert_eq!(client.wire.queue[0][12], 192);
    deliver(&mut client, &mut server, now);
    deliver(&mut server, &mut client, now);
    assert_eq!(client.sctp.next_timeout_ms(now), None);
    assert_eq!(server.payloads(), [[0], [1], [2]]);
}

#[test]
fn ordered_unreliable_channel_skips_stream_sequence_numbers() {
    let options = ChannelOptions {
        ordered: true,
        max_retransmits: Some(0),
    };
    let (mut client, mut server, sid, now) = channel(options);
    client.send(sid, b"one", true, now).unwrap();
    deliver(&mut client, &mut server, now);
    deliver(&mut server, &mut client, now);
    client.send(sid, b"lost", true, now).unwrap();
    client.discard();
    client.send(sid, b"three", true, now).unwrap();
    deliver(&mut client, &mut server, now);
    deliver(&mut server, &mut client, now);
    assert_eq!(server.payloads(), [b"one"]);

    client.tick(now + 200);
    let fwd = &client.wire.queue[0];
    assert_eq!(fwd[12..16], [192, 0, 0, 12]);
    assert_eq!(rd_be16(&fwd[20..]), sid);
    // SSN 0 carried the OPEN, "one" was 1, "lost" was 2.
    assert_eq!(rd_be16(&fwd[22..]), 2);
    deliver(&mut client, &mut server, now + 200);
    assert_eq!(server.payloads(), [&b"one"[..], b"three"]);
}

#[test]
fn fragmented_unreliable_message_is_abandoned_whole() {
    // More than the peer's 8 KiB window, so some fragments are never sent.
    for len in [5000, 40_000] {
        let (mut client, mut server, sid, mut now) = channel(ChannelOptions::UNRELIABLE);
        client.send(sid, &vec![7; len], true, now).unwrap();
        let first = client.wire.queue.len();
        assert!(first >= 5);
        client.wire.queue.remove(1);
        client.send(sid, b"after", true, now).unwrap();
        pump(&mut client, &mut server, &mut now, 100);
        assert_eq!(server.payloads(), [b"after"], "{len}");
        assert_eq!(client.sctp.next_timeout_ms(now), None);
        assert_eq!(client.sctp.buffered_amount(sid), 0);
    }
}

#[test]
fn retransmission_limit_is_honoured() {
    let options = ChannelOptions {
        ordered: false,
        max_retransmits: Some(2),
    };
    let (mut client, mut server, sid, mut now) = channel(options);
    client.send(sid, b"doomed", true, now).unwrap();
    let mut transmissions = 0;
    for _ in 0..20 {
        transmissions += client
            .wire
            .queue
            .iter()
            .filter(|p| sent_data(p).is_some())
            .count();
        let forwarded = client.wire.queue.iter().any(|p| p[12] == 192);
        client.discard();
        if forwarded {
            break;
        }
        now += 1000;
        client.tick(now);
    }
    assert_eq!(transmissions, 3);
    client.tick(now + 1000);
    deliver(&mut client, &mut server, now + 1000);
    assert!(server.msgs.is_empty());
}

#[test]
fn each_handshake_packet_can_be_lost() {
    for lost in 0..4 {
        let mut client = Ep::new(true);
        let mut server = Ep::new(false);
        let mut now = 1000;
        client.open("input", ChannelOptions::RELIABLE, now);
        client.start(now);
        let mut seen = 0;
        let mut relay = |from: &mut Ep, to: &mut Ep, now: u64| {
            while let Some(pkt) = from.wire.queue.pop_front() {
                if seen != lost {
                    to.feed(&pkt, now).unwrap();
                }
                seen += 1;
            }
        };
        for _ in 0..200 {
            relay(&mut client, &mut server, now);
            relay(&mut server, &mut client, now);
            now += 25;
            client.tick(now);
            server.tick(now);
        }
        assert!(client.sctp.is_dc_open(), "packet {lost}");
        assert!(server.sctp.is_dc_open(), "packet {lost}");
        assert_eq!((client.established, server.established), (1, 1));
    }
}

#[test]
fn simultaneous_open() {
    let mut a = Ep::new(true);
    let mut b = Ep::new(true);
    let mut now = 1000;
    a.start(now);
    b.start(now);
    pump(&mut a, &mut b, &mut now, 20);
    assert!(a.sctp.is_established() && b.sctp.is_established());
    a.send_message(0, PPID_BINARY, b"a", now).unwrap();
    b.send_message(0, PPID_BINARY, b"b", now).unwrap();
    pump(&mut a, &mut b, &mut now, 10);
    assert_eq!(a.payloads(), [b"b"]);
    assert_eq!(b.payloads(), [b"a"]);
}

#[test]
fn ack_waits_for_room_in_a_full_window() {
    let mut now = 1000;
    let (mut client, mut server) = connected(&mut now);
    // Two of these fill the server's 512 chunk window.
    server
        .send_message(10, PPID_BINARY, &vec![1; MAX_MESSAGE_SIZE], now)
        .unwrap();
    server
        .send_message(10, PPID_BINARY, &vec![2; MAX_MESSAGE_SIZE], now)
        .unwrap();
    client.open("input", ChannelOptions::RELIABLE, now);
    let open = client.wire.queue.pop_front().unwrap();
    server.feed(&open, now).unwrap();
    assert_eq!(server.opens.len(), 1);
    pump(&mut client, &mut server, &mut now, 300);
    assert_eq!(client.opens.len(), 1);
    assert_eq!(client.msgs.len(), 2);
}

#[test]
fn send_queue_is_bounded() {
    let mut now = 1000;
    let (mut client, mut server) = connected(&mut now);
    let sid = client.open("input", ChannelOptions::RELIABLE, now);
    pump(&mut client, &mut server, &mut now, 10);

    let big = vec![3; MAX_MESSAGE_SIZE];
    let mut accepted = 0;
    while client.send(sid, &big, true, now).is_ok() {
        accepted += 1;
    }
    // Two in the window and two waiting.
    assert_eq!(accepted, 4);
    assert_eq!(client.send(sid, &big, true, now), Err(SendError::Full));
    let mut small = 0;
    while client.send(sid, b"s", true, now).is_ok() {
        small += 1;
    }
    assert_eq!(small, 0, "the byte limit is reached");
    assert!(client.sctp.buffered_amount(sid) > 3 * MAX_MESSAGE_SIZE);
    pump(&mut client, &mut server, &mut now, 2000);
    assert_eq!(server.msgs.len(), 4);
    assert_eq!(client.sctp.buffered_amount(sid), 0);
}

#[test]
fn unread_events_apply_backpressure() {
    let mut now = 1000;
    let (mut client, mut server) = connected(&mut now);
    let sid = client.open("input", ChannelOptions::RELIABLE, now);
    pump(&mut client, &mut server, &mut now, 10);
    let total = 3000u32;
    for i in 0..total {
        // The server is fed directly, so nothing drains its events.
        let _ = client.send(sid, &i.to_be_bytes(), true, now);
        while let Some(pkt) = client.wire.queue.pop_front() {
            server.sctp.feed_packet(&pkt, now).unwrap();
        }
        while let Some(pkt) = server.sctp.poll_transmit(now) {
            client.feed(&pkt, now).unwrap();
        }
    }
    assert!(server.sctp.events.len() <= 1024);
    // Once read again, the peer's retransmissions bring the rest.
    server.flush(now);
    pump(&mut client, &mut server, &mut now, 3000);
    assert!(server.msgs.len() > 1024);
    let got: Vec<u32> = server.msgs.iter().map(|m| rd_be32(&m.data)).collect();
    assert!(got.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn unsent_packets_are_bounded() {
    let mut server = Ep::new(false);
    let vtag = synthetic_peer(&mut server, 9, 1, 1000, true).server_vtag;
    let heartbeats: Vec<u8> = chunk(4, 0, &[]).repeat(300);
    let pkt = build_raw(vtag, &heartbeats);
    for _ in 0..100 {
        server.sctp.feed_packet(&pkt, 1000).unwrap();
    }
    assert_eq!(server.sctp.out.len(), 512);
}

/// Random chunks and damaged copies of real packets must neither panic nor
/// make either end grow without bound.
#[test]
fn hostile_input() {
    let mut rng = Rng(0x0bad_5eed);
    for round in 0..300 {
        let mut now = 1000;
        let (mut client, mut server) = connected(&mut now);
        let sid = client.open("input", ChannelOptions::RELIABLE, now);
        client.open("mouse", ChannelOptions::UNRELIABLE, now);
        pump(&mut client, &mut server, &mut now, 10);
        let mut seen: Vec<Vec<u8>> = Vec::new();

        for _ in 0..400 {
            let at_server = rng.chance(60);
            let (from, to) = if at_server {
                (&mut client, &mut server)
            } else {
                (&mut server, &mut client)
            };
            if rng.chance(20) {
                let len = rng.below(5000) as usize;
                let _ = from.send(sid, &vec![5; len], true, now);
            }
            if seen.len() < 64 {
                seen.extend(from.wire.queue.iter().cloned());
            }
            if let Some(pkt) = from.wire.queue.pop_front()
                && rng.chance(70)
            {
                let _ = to.feed(&pkt, now);
            }

            let mut pkt = if !seen.is_empty() && rng.chance(60) {
                let mut pkt = seen[rng.below(seen.len() as u64) as usize].clone();
                for _ in 0..1 + rng.below(4) {
                    let at = 12 + rng.below((pkt.len() - 12) as u64) as usize;
                    pkt[at] = rng.next() as u8;
                }
                pkt.truncate(16 + rng.below((pkt.len() - 15) as u64) as usize);
                pkt
            } else {
                let kinds = [0, 0, 0, 1, 2, 3, 3, 4, 7, 8, 10, 11, 192, 192, 250];
                let mut chunks = Vec::new();
                for _ in 0..1 + rng.below(4) {
                    let kind = kinds[rng.below(kinds.len() as u64) as usize];
                    let mut body: Vec<u8> = (0..rng.below(64)).map(|_| rng.next() as u8).collect();
                    // Aim some TSNs near the window to reach the buffering code.
                    if body.len() >= 12 && rng.chance(80) {
                        let near = if at_server {
                            to.sctp.rx.cum_tsn
                        } else {
                            from.sctp.rx.cum_tsn
                        };
                        let tsn = near.wrapping_add(rng.below(70_000) as u32);
                        body[..4].copy_from_slice(&tsn.to_be_bytes());
                        if kind == 0 {
                            body[4..6].copy_from_slice(&(rng.below(70) as u16).to_be_bytes());
                            body[6..8].copy_from_slice(&(rng.below(3) as u16).to_be_bytes());
                            body[8..12].copy_from_slice(&(50 + rng.below(8) as u32).to_be_bytes());
                        }
                    }
                    chunks.extend(chunk(kind, rng.next() as u8 & 7, &body));
                }
                build_raw(to.sctp.local_vtag, &chunks)
            };
            reseal(&mut pkt);
            let _ = to.feed(&pkt, now);
            now += rng.below(30);
            to.tick(now);

            for ep in [&mut client, &mut server] {
                assert!(ep.sctp.out.len() <= 512, "round {round}");
                ep.msgs.clear();
                ep.opens.clear();
            }
        }
    }
}
