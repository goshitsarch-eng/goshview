//! Viewer side: writing the offer of a receive-only peer.

use std::fmt::Write;
use std::net::SocketAddr;

use super::{
    DEFAULT_SCTP_PORT, MAX_CANDIDATES, MAX_ICE_CREDENTIAL_LEN, MAX_MESSAGE_SIZE, PLAYOUT_DELAY_URI,
    SdpError, TWCC_URI,
};

const FIRST_VIDEO_PT: u8 = 96;
/// Payload types 96 to 109, leaving 111 to Opus.
const MAX_VIDEO_CODECS: usize = 7;
const OPUS_PT: u8 = 111;
const TWCC_EXT_ID: u8 = 3;
const PLAYOUT_DELAY_EXT_ID: u8 = 5;
/// SHA-256 as 32 colon-separated hex pairs.
const FINGERPRINT_LEN: usize = 95;

/// A video format the viewer can decode. Each gets its own payload type and a
/// retransmission payload type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferCodec {
    /// Packetization mode 1. `profile_level_id` is the three bytes of RFC 6184.
    H264 { profile_level_id: [u8; 3] },
    /// `level_id` is thirty times the level number (156 is level 5.2).
    H265 { profile_id: u8, level_id: u8 },
}

impl OfferCodec {
    /// H.264 High, level 5.2.
    pub const H264_HIGH: Self = Self::H264 {
        profile_level_id: [0x64, 0x00, 0x34],
    };
    /// H.264 Constrained Baseline, level 5.2. Decoders need not hold pictures
    /// back to reorder them.
    pub const H264_BASELINE: Self = Self::H264 {
        profile_level_id: [0x42, 0xe0, 0x34],
    };
    /// H.265 Main, level 5.2.
    pub const H265_MAIN: Self = Self::H265 {
        profile_id: 1,
        level_id: 156,
    };
    /// H.265 Main10, level 5.2. Offer it only if HDR can be displayed.
    pub const H265_MAIN10: Self = Self::H265 {
        profile_id: 2,
        level_id: 156,
    };
}

/// What the viewer puts in its offer.
#[derive(Debug, Clone, Copy)]
pub struct OfferParams<'a> {
    /// 4 to 256 ICE characters (letters, digits, `+`, `/`).
    pub ice_ufrag: &'a str,
    /// 22 to 256 ICE characters.
    pub ice_pwd: &'a str,
    /// SHA-256 certificate fingerprint, `AA:BB:...`.
    pub fingerprint: &'a str,
    /// Host candidates, preferred first. Only [`MAX_CANDIDATES`] are written.
    pub candidates: &'a [SocketAddr],
    /// One to seven formats, preferred first.
    pub video_codecs: &'a [OfferCodec],
    /// Ask for audio. When false the audio section is still written, as
    /// inactive, so that a later offer can turn it on.
    pub audio: bool,
    /// The `o=` line version; raise it for each new offer in a session.
    pub session_version: u32,
}

fn ice_chars(value: &str, min: usize) -> bool {
    (min..=MAX_ICE_CREDENTIAL_LEN).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

fn is_fingerprint(value: &str) -> bool {
    value.len() == FINGERPRINT_LEN
        && value.bytes().enumerate().all(|(i, b)| {
            if i % 3 == 2 {
                b == b':'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn validate(params: &OfferParams<'_>) -> Result<(), SdpError> {
    let invalid = |name| Err(SdpError::InvalidParameter(name));
    if !ice_chars(params.ice_ufrag, 4) {
        return invalid("ice_ufrag");
    }
    if !ice_chars(params.ice_pwd, 22) {
        return invalid("ice_pwd");
    }
    if !is_fingerprint(params.fingerprint) {
        return invalid("fingerprint");
    }
    if !(1..=MAX_VIDEO_CODECS).contains(&params.video_codecs.len()) {
        return invalid("video_codecs");
    }
    Ok(())
}

fn push(out: &mut String, args: std::fmt::Arguments<'_>) {
    out.write_fmt(args)
        .expect("writing to a String cannot fail");
}

/// The `c=`, ICE, DTLS and `a=mid` lines of one bundled section.
fn transport(out: &mut String, params: &OfferParams<'_>, mid: u8) {
    push(
        out,
        format_args!(
            "c=IN IP4 0.0.0.0\r\n\
             a=ice-ufrag:{}\r\n\
             a=ice-pwd:{}\r\n\
             a=ice-options:trickle\r\n\
             a=fingerprint:sha-256 {}\r\n\
             a=setup:actpass\r\n\
             a=mid:{mid}\r\n",
            params.ice_ufrag, params.ice_pwd, params.fingerprint
        ),
    );
}

fn candidates(out: &mut String, addrs: &[SocketAddr]) {
    for (i, addr) in addrs.iter().take(MAX_CANDIDATES).enumerate() {
        let priority = 2_122_260_223 - i as u32 * 256;
        push(
            out,
            format_args!(
                "a=candidate:{} 1 udp {priority} {} {} typ host generation 0\r\n",
                i + 1,
                addr.ip(),
                addr.port()
            ),
        );
    }
    out.push_str("a=end-of-candidates\r\n");
}

/// Writes an offer to receive video, Opus stereo and a data channel, all
/// bundled on one transport.
pub fn create_offer(params: &OfferParams<'_>) -> Result<String, SdpError> {
    validate(params)?;
    let mut out = String::with_capacity(4096);
    push(
        &mut out,
        format_args!(
            "v=0\r\n\
             o=- 4219847262 {} IN IP4 127.0.0.1\r\n\
             s=-\r\n\
             t=0 0\r\n\
             a=group:BUNDLE 0 1 2\r\n\
             a=msid-semantic: WMS\r\n",
            params.session_version
        ),
    );

    // Each codec takes a pair: the media type, then its retransmission type.
    let video = (FIRST_VIDEO_PT..).step_by(2).zip(params.video_codecs);
    out.push_str("m=video 9 UDP/TLS/RTP/SAVPF");
    for (pt, _) in video.clone() {
        push(&mut out, format_args!(" {pt} {}", pt + 1));
    }
    out.push_str("\r\n");
    transport(&mut out, params, 0);
    candidates(&mut out, params.candidates);
    push(
        &mut out,
        format_args!(
            "a=extmap:{TWCC_EXT_ID} {TWCC_URI}\r\n\
             a=extmap:{PLAYOUT_DELAY_EXT_ID} {PLAYOUT_DELAY_URI}\r\n\
             a=recvonly\r\n\
             a=rtcp-mux\r\n\
             a=rtcp-rsize\r\n"
        ),
    );
    for (pt, codec) in video {
        let (name, fmtp) = match *codec {
            OfferCodec::H264 {
                profile_level_id: [a, b, c],
            } => (
                "H264/90000",
                format!(
                    "level-asymmetry-allowed=1;packetization-mode=1;\
                     profile-level-id={a:02x}{b:02x}{c:02x}"
                ),
            ),
            OfferCodec::H265 {
                profile_id,
                level_id,
            } => (
                "H265/90000",
                format!("level-id={level_id};profile-id={profile_id};tier-flag=0;tx-mode=SRST"),
            ),
        };
        let rtx = pt + 1;
        push(
            &mut out,
            format_args!(
                "a=rtpmap:{pt} {name}\r\n\
                 a=rtcp-fb:{pt} nack\r\n\
                 a=rtcp-fb:{pt} nack pli\r\n\
                 a=rtcp-fb:{pt} ccm fir\r\n\
                 a=rtcp-fb:{pt} transport-cc\r\n\
                 a=fmtp:{pt} {fmtp}\r\n\
                 a=rtpmap:{rtx} rtx/90000\r\n\
                 a=fmtp:{rtx} apt={pt}\r\n"
            ),
        );
    }

    push(
        &mut out,
        format_args!("m=audio 9 UDP/TLS/RTP/SAVPF {OPUS_PT}\r\n"),
    );
    transport(&mut out, params, 1);
    let direction = if params.audio { "recvonly" } else { "inactive" };
    push(
        &mut out,
        format_args!(
            "a={direction}\r\n\
             a=rtcp-mux\r\n\
             a=rtpmap:{OPUS_PT} opus/48000/2\r\n\
             a=fmtp:{OPUS_PT} minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1\r\n"
        ),
    );

    out.push_str("m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n");
    transport(&mut out, params, 2);
    push(
        &mut out,
        format_args!(
            "a=sctp-port:{DEFAULT_SCTP_PORT}\r\n\
             a=max-message-size:{MAX_MESSAGE_SIZE}\r\n"
        ),
    );
    Ok(out)
}
