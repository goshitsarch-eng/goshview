//! Host side: writing the answer (port of `sdp_answer.c`).
//!
//! The output is compared byte for byte with the C's, so the order and spelling
//! of lines here is fixed.

use std::fmt::Write;
use std::net::IpAddr;

use super::{DEFAULT_SCTP_PORT, MAX_MESSAGE_SIZE, Offer, PLAYOUT_DELAY_URI, SdpError, TWCC_URI};
use crate::VideoCodec;

const DEFAULT_OPUS_FMTP: &str = "minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1";

/// The local half of the negotiation.
#[derive(Debug, Clone, Copy)]
pub struct AnswerParams<'a> {
    pub offer: &'a Offer,
    pub ice_ufrag: &'a str,
    pub ice_pwd: &'a str,
    /// SHA-256 certificate fingerprint, `AA:BB:...`.
    pub fingerprint: &'a str,
    /// Answer `a=setup:passive` rather than `active`.
    pub dtls_server: bool,
    pub video_ssrc: u32,
    /// 0 to answer without retransmission.
    pub rtx_ssrc: u32,
    /// 0 to answer without audio.
    pub audio_ssrc: u32,
    /// Send audio if the offer allows it.
    pub accept_audio: bool,
    /// Accept the data channel if the offer has one.
    pub accept_data_channel: bool,
    /// The `o=` line version; values below 2 are raised to 2.
    pub session_version: u32,
    /// Local UDP port; 0 advertises the discard port 9.
    pub port: u16,
    /// Addresses to offer as host candidates, preferred first.
    pub host_ips: &'a [IpAddr],
}

/// The `c=` and `a=` lines shared by every accepted section.
struct Transport<'a> {
    params: &'a AnswerParams<'a>,
    primary_ip: IpAddr,
    addr_type: &'static str,
    port: u16,
    candidates_written: bool,
}

impl Transport<'_> {
    fn write(&self, out: &mut String, mid: &str, rtcp: bool) {
        let (ip, addr_type, p) = (self.primary_ip, self.addr_type, self.params);
        push(out, format_args!("c=IN {addr_type} {ip}\r\n"));
        if rtcp {
            push(
                out,
                format_args!("a=rtcp:{} IN {addr_type} {ip}\r\n", self.port),
            );
        }
        let setup = if p.dtls_server { "passive" } else { "active" };
        push(
            out,
            format_args!(
                "a=ice-ufrag:{}\r\n\
                 a=ice-pwd:{}\r\n\
                 a=ice-options:trickle\r\n\
                 a=fingerprint:sha-256 {}\r\n\
                 a=setup:{setup}\r\n\
                 a=mid:{mid}\r\n",
                p.ice_ufrag, p.ice_pwd, p.fingerprint
            ),
        );
    }

    /// The candidates go in the first accepted section only.
    fn end_section(&mut self, out: &mut String) {
        if !self.candidates_written {
            self.candidates_written = true;
            for (i, ip) in self.params.host_ips.iter().enumerate() {
                let priority = 2_122_260_223u32.wrapping_sub((i as u32).wrapping_mul(256));
                push(
                    out,
                    format_args!(
                        "a=candidate:{} 1 udp {priority} {ip} {} typ host generation 0\r\n",
                        i + 1,
                        self.port
                    ),
                );
            }
        }
        out.push_str("a=end-of-candidates\r\n");
    }
}

fn push(out: &mut String, args: std::fmt::Arguments<'_>) {
    out.write_fmt(args)
        .expect("writing to a String cannot fail");
}

/// Writes the answer to `params.offer`, keeping its section order and
/// rejecting the sections that are not used.
pub fn generate_answer(params: &AnswerParams<'_>) -> Result<String, SdpError> {
    let offer = params.offer;
    let &primary_ip = params.host_ips.first().ok_or(SdpError::NoHostAddress)?;
    let mut transport = Transport {
        params,
        primary_ip,
        addr_type: if primary_ip.is_ipv6() { "IP6" } else { "IP4" },
        port: if params.port == 0 { 9 } else { params.port },
        candidates_written: false,
    };
    let port = transport.port;

    let video = &offer.video;
    // An audio section the viewer will not receive on is kept as inactive
    // rather than rejected.
    let audio = offer.audio.as_ref().and_then(|audio| {
        let section = offer.sections.get(audio.section)?;
        let inactive = !section.direction.receives();
        let accepted = params.accept_audio && params.audio_ssrc != 0 && offer.audio_send_enabled();
        let mid = match audio.mid.as_str() {
            "" => &section.mid,
            _ => &audio.mid,
        };
        (accepted || inactive).then_some((audio, mid.as_str(), accepted))
    });
    let app = offer
        .data_channel
        .as_ref()
        .filter(|_| params.accept_data_channel);

    // The BUNDLE group keeps the offer's tag order (RFC 8843 section 7.3.1),
    // with accepted mids the offer did not list appended.
    let mut accepted: Vec<&str> = (0..offer.sections.len())
        .filter_map(|i| {
            if i == video.section {
                Some(video.mid.as_str())
            } else if let Some((a, mid, _)) = audio
                && i == a.section
            {
                Some(mid)
            } else {
                app.filter(|d| i == d.section).map(|d| d.mid.as_str())
            }
        })
        .filter(|mid| !mid.is_empty())
        .collect();
    let mut bundle: Vec<&str> = Vec::new();
    for listed in &offer.bundle_mids {
        if let Some(i) = accepted.iter().position(|mid| mid == listed) {
            bundle.push(accepted.remove(i));
        }
    }
    bundle.append(&mut accepted);

    let mut out = String::with_capacity(4096);
    let version = params.session_version.max(2);
    let group = if bundle.is_empty() {
        video.mid.clone()
    } else {
        bundle.join(" ")
    };
    push(
        &mut out,
        format_args!(
            "v=0\r\n\
             o=- 4219847261 {version} IN IP4 127.0.0.1\r\n\
             s=-\r\n\
             t=0 0\r\n\
             a=group:BUNDLE {group}\r\n\
             a=extmap-allow-mixed\r\n\
             a=msid-semantic: WMS desktop-video\r\n"
        ),
    );

    for (i, section) in offer.sections.iter().enumerate() {
        if i == video.section {
            write_video(&mut out, &transport, section.direction.receives());
            transport.end_section(&mut out);
        } else if let Some((audio, mid, true)) = audio
            && i == audio.section
        {
            let pt = audio.opus_pt.unwrap_or(0);
            let fmtp = opus_fmtp(&audio.fmtp);
            let ssrc = params.audio_ssrc;
            push(
                &mut out,
                format_args!("m=audio {port} UDP/TLS/RTP/SAVPF {pt}\r\n"),
            );
            transport.write(&mut out, mid, true);
            push(
                &mut out,
                format_args!(
                    "a=sendonly\r\n\
                     a=msid:desktop-video system-audio\r\n\
                     a=rtcp-mux\r\n\
                     a=rtpmap:{pt} opus/48000/2\r\n\
                     a=fmtp:{pt} {fmtp}\r\n\
                     a=ssrc:{ssrc} cname:tailrtc\r\n\
                     a=ssrc:{ssrc} msid:desktop-video system-audio\r\n"
                ),
            );
            transport.end_section(&mut out);
        } else if let Some((audio, mid, false)) = audio
            && i == audio.section
        {
            let format = match audio.opus_pt {
                Some(pt) => pt.to_string(),
                None => section.first_format.clone(),
            };
            push(
                &mut out,
                format_args!("m=audio {port} {} {format}\r\n", section.proto),
            );
            transport.write(&mut out, mid, true);
            out.push_str("a=inactive\r\na=rtcp-mux\r\n");
            if let Some(pt) = audio.opus_pt {
                push(&mut out, format_args!("a=rtpmap:{pt} opus/48000/2\r\n"));
            }
            transport.end_section(&mut out);
        } else if let Some(app) = app
            && i == app.section
        {
            let sctp_port = match app.sctp_port {
                0 => DEFAULT_SCTP_PORT,
                port => port,
            };
            push(
                &mut out,
                format_args!("m=application {port} UDP/DTLS/SCTP webrtc-datachannel\r\n"),
            );
            transport.write(&mut out, &app.mid, false);
            push(
                &mut out,
                format_args!(
                    "a=sctp-port:{sctp_port}\r\n\
                     a=max-message-size:{MAX_MESSAGE_SIZE}\r\n"
                ),
            );
            transport.end_section(&mut out);
        } else {
            let mid = match section.mid.as_str() {
                "" => i.to_string(),
                mid => mid.to_owned(),
            };
            push(
                &mut out,
                format_args!(
                    "m={} 0 {} {}\r\n\
                     c=IN IP4 0.0.0.0\r\n\
                     a=mid:{mid}\r\n\
                     a=inactive\r\n",
                    section.kind, section.proto, section.first_format
                ),
            );
        }
    }
    Ok(out)
}

fn write_video(out: &mut String, transport: &Transport<'_>, send: bool) {
    let params = transport.params;
    let video = &params.offer.video;
    let (port, pt, ssrc) = (transport.port, video.pt, params.video_ssrc);
    let rtx = video.rtx_pt.filter(|&rtx| rtx > 0 && params.rtx_ssrc != 0);

    match rtx {
        Some(rtx) => push(
            out,
            format_args!("m=video {port} UDP/TLS/RTP/SAVPF {pt} {rtx}\r\n"),
        ),
        None => push(
            out,
            format_args!("m=video {port} UDP/TLS/RTP/SAVPF {pt}\r\n"),
        ),
    }
    transport.write(out, &video.mid, true);

    let direction = if send { "sendonly" } else { "inactive" };
    let codec = match video.codec {
        VideoCodec::H264 => "H264/90000",
        VideoCodec::H265 => "H265/90000",
    };
    push(
        out,
        format_args!(
            "a={direction}\r\n\
             a=msid:desktop-video screen\r\n\
             a=rtcp-mux\r\n\
             a=rtcp-rsize\r\n\
             a=rtpmap:{pt} {codec}\r\n"
        ),
    );
    let feedback = video.feedback;
    for (wanted, name) in [
        (feedback.ccm_fir, "ccm fir"),
        (feedback.nack_pli, "nack pli"),
        // NACK is only honoured by retransmitting.
        (feedback.nack && rtx.is_some(), "nack"),
        (feedback.transport_cc, "transport-cc"),
    ] {
        if wanted {
            push(out, format_args!("a=rtcp-fb:{pt} {name}\r\n"));
        }
    }

    match video.codec {
        VideoCodec::H264 => push(
            out,
            format_args!(
                "a=fmtp:{pt} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={}\r\n",
                video.h264_profile_level_id
            ),
        ),
        VideoCodec::H265 => {
            let fmtp = h265_fmtp(&video.fmtp);
            if !fmtp.is_empty() {
                push(out, format_args!("a=fmtp:{pt} {fmtp}\r\n"));
            }
        }
    }

    match rtx {
        Some(rtx) => {
            let rtx_ssrc = params.rtx_ssrc;
            push(
                out,
                format_args!(
                    "a=rtpmap:{rtx} rtx/90000\r\n\
                     a=fmtp:{rtx} apt={pt}\r\n\
                     a=ssrc-group:FID {ssrc} {rtx_ssrc}\r\n\
                     a=ssrc:{ssrc} cname:tailrtc\r\n\
                     a=ssrc:{ssrc} msid:desktop-video screen\r\n\
                     a=ssrc:{rtx_ssrc} cname:tailrtc\r\n\
                     a=ssrc:{rtx_ssrc} msid:desktop-video screen\r\n"
                ),
            );
        }
        None => push(
            out,
            format_args!(
                "a=ssrc:{ssrc} cname:tailrtc\r\n\
                 a=ssrc:{ssrc} msid:desktop-video screen\r\n"
            ),
        ),
    }

    for (id, uri) in [
        (video.playout_delay_ext_id, PLAYOUT_DELAY_URI),
        (video.twcc_ext_id, TWCC_URI),
    ] {
        if let Some(id @ 1..=14) = id {
            push(out, format_args!("a=extmap:{id} {uri}\r\n"));
        }
    }
}

/// The non-empty parameters of an fmtp value, without surrounding blanks.
fn fmtp_tokens(fmtp: &str) -> impl Iterator<Item = &str> {
    fmtp.split(';')
        .map(|token| token.trim_matches([' ', '\t']))
        .filter(|token| !token.is_empty())
}

fn has_key(token: &str, key: &str) -> bool {
    token
        .as_bytes()
        .get(..key.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(key.as_bytes()))
}

/// The offered H.265 parameters with decoding order numbers turned off, since
/// the packetizer does not send them (RFC 7798 section 4.4).
fn h265_fmtp(offered: &str) -> String {
    fmtp_tokens(offered)
        .map(|token| {
            if has_key(token, "sprop-max-don-diff=") {
                "sprop-max-don-diff=0"
            } else {
                token
            }
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// The offered Opus parameters, asking for stereo unless the viewer refused it.
fn opus_fmtp(offered: &str) -> String {
    let mut stereo = false;
    let mut sprop_stereo = false;
    let mut tokens: Vec<&str> = Vec::new();
    for token in fmtp_tokens(offered) {
        if has_key(token, "sprop-stereo=") {
            if !std::mem::replace(&mut sprop_stereo, true) {
                tokens.push("sprop-stereo=1");
            }
        } else if has_key(token, "stereo=") {
            if !std::mem::replace(&mut stereo, true) {
                tokens.push(token);
            }
        } else {
            tokens.push(token);
        }
    }
    if tokens.is_empty() {
        return DEFAULT_OPUS_FMTP.to_owned();
    }
    if !stereo {
        tokens.push("stereo=1");
    }
    if !sprop_stereo {
        tokens.push("sprop-stereo=1");
    }
    tokens.join(";")
}
