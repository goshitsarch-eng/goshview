//! A canonical dump of what the parser and answer generator make of an offer.
//!
//! The `.golden` files in `testdata` hold the same text produced by the C
//! (TailRTC's `tailrtc_sdp_parse_offer_ex` and `tailrtc_sdp_generate_answer`),
//! so comparing the two checks accept/reject behaviour, every parsed field and
//! every byte of the answers.

use std::fmt::Write;
use std::net::IpAddr;

use super::*;

struct Params {
    dtls_server: bool,
    video_ssrc: u32,
    rtx_ssrc: u32,
    audio_ssrc: u32,
    accept_audio: bool,
    accept_data_channel: bool,
    session_version: u32,
    port: u16,
    host_ips: &'static [&'static str],
}

const PARAMS: [Params; 4] = [
    Params {
        dtls_server: true,
        video_ssrc: 0x1111_2222,
        rtx_ssrc: 0x3333_4444,
        audio_ssrc: 0x5555_6666,
        accept_audio: true,
        accept_data_channel: true,
        session_version: 0,
        port: 40123,
        host_ips: &["127.0.0.1"],
    },
    Params {
        dtls_server: false,
        video_ssrc: u32::MAX,
        rtx_ssrc: 0,
        audio_ssrc: 1,
        accept_audio: true,
        accept_data_channel: false,
        session_version: 7,
        port: 0,
        host_ips: &["fd7a:115c:a1e0::1", "100.64.0.1", "192.168.1.20"],
    },
    Params {
        dtls_server: true,
        video_ssrc: 1,
        rtx_ssrc: 2,
        audio_ssrc: 0,
        accept_audio: true,
        accept_data_channel: true,
        session_version: 2,
        port: 9,
        host_ips: &["192.168.1.2", "10.0.0.1"],
    },
    Params {
        dtls_server: true,
        video_ssrc: 7,
        rtx_ssrc: 8,
        audio_ssrc: 9,
        accept_audio: false,
        accept_data_channel: true,
        session_version: u32::MAX,
        port: 65535,
        host_ips: &["::1"],
    },
];

const PREFERENCES: [&str; 3] = ["H264", "H265", "H265-MAIN10"];

fn setup_name(setup: Setup) -> &'static str {
    match setup {
        Setup::ActPass => "actpass",
        Setup::Active => "active",
        Setup::Passive => "passive",
    }
}

fn direction_name(direction: Direction) -> &'static str {
    match direction {
        Direction::SendRecv => "sendrecv",
        Direction::RecvOnly => "recvonly",
        Direction::SendOnly => "sendonly",
        Direction::Inactive => "inactive",
    }
}

fn dump_one(sdp: &str, preference: &str) -> String {
    let Ok(o) = Offer::parse(sdp, CodecPreference::from_name(preference)) else {
        return "parse error\n".to_owned();
    };
    let mut f = String::new();
    let v = &o.video;
    let flag = u8::from;
    writeln!(
        f,
        "ufrag={}\npwd={}\nfingerprint={}\nsetup={}",
        o.ice_ufrag,
        o.ice_pwd,
        o.fingerprint,
        setup_name(o.setup)
    )
    .unwrap();
    writeln!(
        f,
        "video section={} mid={} codec={} pt={} rtx={} plid={} mode={} profile={} mux={} \
         fb={}{}{}{} playout={} twcc={}",
        v.section,
        v.mid,
        match v.codec {
            VideoCodec::H264 => "H264",
            VideoCodec::H265 => "H265",
        },
        v.pt,
        v.rtx_pt.unwrap_or(0),
        v.h264_profile_level_id,
        v.h264_packetization_mode,
        v.h265_profile_id,
        flag(v.rtcp_mux),
        flag(v.feedback.nack),
        flag(v.feedback.nack_pli),
        flag(v.feedback.ccm_fir),
        flag(v.feedback.transport_cc),
        v.playout_delay_ext_id.unwrap_or(0),
        v.twcc_ext_id.unwrap_or(0),
    )
    .unwrap();
    writeln!(f, "video fmtp={}", v.fmtp).unwrap();
    match &o.audio {
        None => writeln!(f, "audio none").unwrap(),
        Some(a) => writeln!(
            f,
            "audio section={} mid={} opus={} stereo={} send={}\naudio fmtp={}",
            a.section,
            a.mid,
            a.opus_pt.unwrap_or(0),
            flag(a.stereo),
            flag(o.audio_send_enabled()),
            a.fmtp
        )
        .unwrap(),
    }
    match &o.data_channel {
        None => writeln!(f, "data none").unwrap(),
        Some(d) => writeln!(
            f,
            "data section={} mid={} port={} max={}",
            d.section, d.mid, d.sctp_port, d.max_message_size
        )
        .unwrap(),
    }
    for s in &o.sections {
        writeln!(
            f,
            "section {}|{}|{}|{}|{}|{}|{}",
            s.kind,
            s.proto,
            s.first_format,
            s.mid,
            s.port,
            flag(s.bundle_only),
            direction_name(s.direction)
        )
        .unwrap();
    }
    for mid in &o.bundle_mids {
        writeln!(f, "bundle {mid}").unwrap();
    }
    for c in &o.candidates {
        f.push_str("candidate ");
        match c.ip() {
            IpAddr::V4(ip) => ip.octets().iter().for_each(|b| {
                write!(f, "{b:02x}").unwrap();
            }),
            IpAddr::V6(ip) => ip.octets().iter().for_each(|b| {
                write!(f, "{b:02x}").unwrap();
            }),
        }
        writeln!(f, " {}", c.port()).unwrap();
    }
    writeln!(f, "video send={}", flag(o.video_send_enabled())).unwrap();

    for (i, p) in PARAMS.iter().enumerate() {
        let host_ips: Vec<IpAddr> = p.host_ips.iter().map(|ip| ip.parse().unwrap()).collect();
        let answer = generate_answer(&AnswerParams {
            offer: &o,
            ice_ufrag: "locufrag",
            ice_pwd: "localpassword123456789012",
            fingerprint: "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:\
                          AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99",
            dtls_server: p.dtls_server,
            video_ssrc: p.video_ssrc,
            rtx_ssrc: p.rtx_ssrc,
            audio_ssrc: p.audio_ssrc,
            accept_audio: p.accept_audio,
            accept_data_channel: p.accept_data_channel,
            session_version: p.session_version,
            port: p.port,
            host_ips: &host_ips,
        });
        match answer {
            Ok(answer) => write!(f, "answer {i} {}\n{answer}", answer.len()).unwrap(),
            Err(_) => writeln!(f, "answer {i} error").unwrap(),
        }
    }
    f
}

/// The dump of `sdp` under each codec preference.
pub fn dump(sdp: &str) -> String {
    let parts = PREFERENCES.map(|preference| dump_one(sdp, preference));
    let mut out = String::new();
    for (i, (preference, part)) in PREFERENCES.iter().zip(&parts).enumerate() {
        writeln!(out, "== {preference}").unwrap();
        if i > 0 && *part == parts[0] {
            out.push_str("same as H264\n");
        } else {
            out.push_str(part);
        }
    }
    out
}
