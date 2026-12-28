//! Golden vectors produced by `shared/TailOpus.c` built with
//! `-ffp-contract=off` on Linux aarch64 (gcc and clang agree).
//!
//! The C encoder and this port both call the platform's `cosf`, `sinf`,
//! `atan2f` and `log2f`, so a libm that rounds differently could in principle
//! change a packet on another platform.

mod support {
    pub mod signals;
}

use goshview_opus::{Encoder, MAX_PACKET_LEN};
use support::signals::{HASH_SEED, Pcm, Scenario, hash_packet, scenarios};

/// Scenario name, total packet bytes and hash of all packets.
const EXPECTED: [(&str, usize, u64); 10] = [
    ("tones", 6440, 0xde17_8263_a379_da02),
    ("chord_float", 12840, 0xc81e_b2f5_2ab0_07a1),
    ("noise", 9640, 0xd881_da31_d4c8_d565),
    ("transients", 6440, 0x3a21_535b_0d00_64df),
    ("clipping_float", 7696, 0xffea_1cf6_cd65_8f28),
    ("silence", 1344, 0xe201_fef1_0f6b_1a09),
    ("stereo_image", 4840, 0x420e_6502_c3c7_bd56),
    ("lowest_rate", 1845, 0xcbbb_cba6_3f1e_e833),
    ("odd_rate", 4275, 0xe219_20b7_d1c9_1d9c),
    ("tiny_buffers", 2074, 0xb1c7_f646_8e45_21a4),
];

/// Scenario name, frame number and the whole packet, to give a readable diff
/// when a hash stops matching.
const PACKETS: [(&str, usize, &str); 6] = [
    (
        "tones",
        0,
        "fc7f52444f3f1674aefb834777b1500b22c97cf7b1490a03e8db59082447845678864c9dbd02c38e\
         ad51f14f2586aa6e6e1cc971707484909f0e93bf970b3f098c86dc37f6376be8576a507ff235b4ec\
         a7473ee7ff1283a6b383e59c6bae2827af917558b5c44222a745520a56b87b2be26ed829dedccf93\
         b67542c34f5888194348002420101fd589e7d06b20e7ac239dcc76d711c4a1bcc4c4d44f213006c9\
         f6",
    ),
    (
        "tones",
        1,
        "fc1eacfae81a2d8f3fae49f5972a7773a1db6b313c89d169f9f569d817225427d132bb2d049fd31f\
         5f2145aaf14f879414f67f599b49e8cc980288f01661c8f4b93f655a976c240bdbcb464f67fd9e29\
         2011a45826332d2ea8ec1799052d8c80fac0f6a94f4a430ade6c73d08d90f5cc5007625d2c2e7f59\
         31daac6e2c818cbfd9138dab4cc8e2ee94a431595cdd558fa56dc362b79f62bab9a99d90bb23246f\
         0b",
    ),
    (
        "lowest_rate",
        6,
        "fc76a867ad359c72b923c5b35b18d7bb3b061e494c71f624934f68b1d453a5e35558a32e97d42723\
         cf",
    ),
    (
        "lowest_rate",
        7,
        "fc72c6a54a3805d652fe9a82a869834f88b6c38d4f61c5f76428075ada0663fd84cf8171f0c150a0\
         c1",
    ),
    ("silence", 0, "fcfffe"),
    (
        "silence",
        5,
        "fc692426f91adf9850a2ba23ca4a5f996c53cd344e76bd3ac076e4cd3e587223da643fcaf0590a15\
         e590d8c9628be6b4ea7189332db2a683dd4895de86b0538b80c490920e1d4ca32a35f0f160d1fd38\
         c9",
    ),
];

fn encode(scenario: &Scenario) -> Vec<Vec<u8>> {
    let mut encoder = Encoder::new(scenario.bitrate);
    scenario
        .frames
        .iter()
        .map(|frame| {
            let mut out = [0u8; MAX_PACKET_LEN];
            let out = &mut out[..frame.max_len.min(MAX_PACKET_LEN)];
            let len = match &frame.pcm {
                Pcm::I16(pcm) => encoder.encode_i16(pcm, out),
                Pcm::F32(pcm) => encoder.encode_f32(pcm, out),
            };
            out[..len.unwrap()].to_vec()
        })
        .collect()
}

#[test]
fn literal_packets_match_c() {
    let scenarios = scenarios();
    for (name, number, expected) in PACKETS {
        let scenario = scenarios.iter().find(|s| s.name == name).unwrap();
        let packet = &encode(scenario)[number];
        let hex: String = packet.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, expected, "{name} frame {number}");
    }
}

#[test]
fn streams_match_c() {
    let scenarios = scenarios();
    assert_eq!(scenarios.len(), EXPECTED.len());
    for (scenario, (name, bytes, hash)) in scenarios.iter().zip(EXPECTED) {
        assert_eq!(scenario.name, name);
        let packets = encode(scenario);
        let total: usize = packets.iter().map(Vec::len).sum();
        let actual = packets
            .iter()
            .fold(HASH_SEED, |hash, p| hash_packet(hash, p));
        assert_eq!((total, actual), (bytes, hash), "{name}");
    }
}
