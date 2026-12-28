//! Wire bytes produced by the C implementation (TailRTC `sctp.c` and
//! `sctp_data.c`) when given the same secrets, inputs and times.
//!
//! Short packets are given whole. Longer ones are "length:first 28 bytes",
//! which still pins the payload through the checksum in bytes 8..12.

use super::support::{build_raw, chunk, dcep_open};
use crate::sctp::*;

fn describe(pkt: &[u8]) -> String {
    let shown = if pkt.len() > 100 { 28 } else { pkt.len() };
    let hex: String = pkt[..shown].iter().map(|b| format!("{b:02x}")).collect();
    if pkt.len() > 100 {
        format!("{}:{hex}", pkt.len())
    } else {
        hex
    }
}

/// Checks what `ep` has to send against the C's packets and returns them in the
/// C's order. The C sends a DCEP ACK before the SACK for the same packet and
/// this port after it, so order within one step is not compared.
fn expect(ep: &mut Association, now: u64, golden: &[&str]) -> Vec<Vec<u8>> {
    let mut sent: Vec<Vec<u8>> = std::iter::from_fn(|| ep.poll_transmit(now)).collect();
    let mut got: Vec<String> = sent.iter().map(|p| describe(p)).collect();
    let mut want: Vec<&str> = golden.to_vec();
    got.sort();
    want.sort_unstable();
    assert_eq!(got, want, "at {now} ms");
    sent.sort_by_key(|p| golden.iter().position(|g| *g == describe(p)));
    sent
}

fn feed(ep: &mut Association, pkt: &[u8], now: u64, golden: &[&str]) -> Vec<Vec<u8>> {
    ep.feed_packet(pkt, now).expect("accepted");
    expect(ep, now, golden)
}

#[test]
fn packets_match_the_c_implementation() {
    let client = Config {
        is_client: true,
        ..Config::default()
    };
    let mut c = Association::with_secrets(client, 0x1122_3344, 0xFFFF_FFFE, [0x42; 32]);
    let secret = std::array::from_fn(|i| i as u8);
    let mut s = Association::with_secrets(Config::default(), 0x5566_7788, 0x0102_0304, secret);

    c.start(1000);
    let init = expect(
        &mut c,
        1000,
        &["1388138800000000650ef4f901000018112233440000200000400040fffffffec0000004"],
    );
    let init_ack = feed(
        &mut s,
        &init[0],
        1001,
        &[
            "13881388112233446c5eda100200004c556677880000200000400040010203040007003454524331\
             556677881122334401020304fffffffe0000200000000000000003e9da7db58d8c55431993064e1e\
             c1e84c32c0000004",
        ],
    );
    let echo = feed(
        &mut c,
        &init_ack[0],
        1002,
        &[
            "13881388556677880bb289100a00003454524331556677881122334401020304fffffffe00002000\
             00000000000003e9da7db58d8c55431993064e1ec1e84c32",
        ],
    );
    let cookie_ack = feed(
        &mut s,
        &echo[0],
        1003,
        &["138813881122334477cda9450b000004"],
    );
    feed(&mut c, &cookie_ack[0], 1004, &[]);

    c.send_message(0, PPID_DCEP, &dcep_open(0, "input"))
        .unwrap();
    let open = expect(
        &mut c,
        1010,
        &[
            "1388138855667788c629421800030021fffffffe0000000000000032030000000000000000050000\
             696e707574000000",
        ],
    );
    let ack = feed(
        &mut s,
        &open[0],
        1011,
        &[
            "1388138811223344cdacff000003001101020304000000000000003202000000",
            "138813881122334487e183f503000010fffffffe0000200000000000",
        ],
    );
    feed(
        &mut c,
        &ack[0],
        1012,
        &["1388138855667788a4a8b4cd03000010010203040000200000000000"],
    );
    feed(&mut c, &ack[1], 1012, &[]);
    c.tick(1013);
    expect(&mut c, 1013, &[]);

    s.send_text("hello").unwrap();
    s.tick(1020);
    let hello = expect(
        &mut s,
        1020,
        &["138813881122334408773faf0003001501020305000000010000003368656c6c6f000000"],
    );
    feed(
        &mut c,
        &hello[0],
        1021,
        &["1388138855667788ec7e8a3903000010010203050000200000000000"],
    );
    s.send_binary(&[]).unwrap();
    s.tick(1030);
    let empty = expect(
        &mut s,
        1030,
        &["1388138811223344829ef9be0003001101020306000000020000003900000000"],
    );
    feed(
        &mut c,
        &empty[0],
        1031,
        &["1388138855667788c572252003000010010203060000200000000000"],
    );

    // Three fragments, the first TSNs of which straddle the 32-bit wrap.
    let big: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
    let fragments = [
        "1052:13881388556677880c23ea9500020410ffffffff0000000100000035",
        "1052:1388138855667788203a019800000410000000000000000100000035",
        "480:1388138855667788f596c6ba000101d4000000010000000100000035",
    ];
    c.send_binary(&big).unwrap();
    c.tick(1040);
    let frags = expect(&mut c, 1040, &fragments);
    feed(&mut s, &frags[0], 1041, &[]);
    s.tick(1061);
    expect(
        &mut s,
        1061,
        &["1388138811223344cf37bd0103000010ffffffff0000200000000000"],
    );
    feed(
        &mut s,
        &frags[2],
        1062,
        &["1388138811223344332ba41203000014ffffffff00001e3c0001000000020002"],
    );
    feed(
        &mut s,
        &frags[0],
        1063,
        &["1388138811223344f9d7440303000018ffffffff00001e3c0001000100020002ffffffff"],
    );
    c.tick(1300);
    expect(&mut c, 1300, &fragments);
    feed(&mut s, &frags[1], 1301, &[]);
    let mut messages = Vec::new();
    while let Some(event) = s.poll_event() {
        if let Event::Message { data, .. } = event {
            messages.push(data);
        }
    }
    assert_eq!(messages, [big]);

    let heartbeat = build_raw(0x5566_7788, &chunk(4, 0, &[0, 1, 0, 9, 1, 2, 3, 4, 5]));
    assert_eq!(
        describe(&heartbeat),
        "1388138855667788bc6f73420400000d000100090102030405000000"
    );
    feed(
        &mut s,
        &heartbeat,
        1302,
        &["1388138811223344e5c24e340500000d000100090102030405000000"],
    );
    let forward = build_raw(0x5566_7788, &chunk(192, 0, &5u32.to_be_bytes()));
    assert_eq!(
        describe(&forward),
        "1388138855667788f5db068cc000000800000005"
    );
    feed(
        &mut s,
        &forward,
        1303,
        &["13881388112233441669d3ff03000010000000050000200000000000"],
    );
    let shutdown = build_raw(0x5566_7788, &chunk(7, 0, &[0; 4]));
    assert_eq!(
        describe(&shutdown),
        "1388138855667788bb97af6d0700000800000000"
    );
    let down = feed(
        &mut s,
        &shutdown,
        1304,
        &["13881388112233444e448b2708000004"],
    );
    feed(
        &mut c,
        &down[0],
        1305,
        &["1388138855667788d41b6b680e000004"],
    );
    assert!(!s.is_established());
    assert!(!c.is_established());
}
