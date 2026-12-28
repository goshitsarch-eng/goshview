//! Viewer side: reading the host's answer.

use std::net::SocketAddr;

use super::scan::{self, Candidates, MAX_LINE, Scanner, clip, extmap, fmtp, rtpmap, strtoul, text};
use super::{
    DEFAULT_MAX_MESSAGE_SIZE, DEFAULT_SCTP_PORT, Direction, Feedback, MAX_ICE_CREDENTIAL_LEN,
    MAX_MEDIA_SECTIONS, MAX_MESSAGE_SIZE, PLAYOUT_DELAY_URI, SdpError, Setup, TWCC_URI,
};
use crate::VideoCodec;

/// Format tokens kept from one `m=` line.
const MAX_FORMATS: usize = 64;
const MAX_MID: usize = 31;
const MAX_FINGERPRINT: usize = 127;
const MAX_FMTP: usize = 127;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerVideo {
    pub mid: String,
    pub codec: VideoCodec,
    pub pt: u8,
    /// Retransmission payload type, if the host retransmits.
    pub rtx_pt: Option<u8>,
    pub ssrc: Option<u32>,
    pub rtx_ssrc: Option<u32>,
    /// The `a=fmtp` parameters of `pt`.
    pub fmtp: String,
    pub feedback: Feedback,
    pub playout_delay_ext_id: Option<u8>,
    pub twcc_ext_id: Option<u8>,
    /// The host's direction: inactive if the offer did not ask to receive.
    pub direction: Direction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerAudio {
    pub mid: String,
    /// Opus payload type.
    pub pt: u8,
    pub ssrc: Option<u32>,
    pub fmtp: String,
    pub stereo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerDataChannel {
    pub mid: String,
    pub sctp_port: u16,
    /// Largest message to send to the host, between 1 and
    /// [`MAX_MESSAGE_SIZE`].
    pub max_message_size: u32,
}

/// What the viewer needs from the host's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub ice_ufrag: String,
    pub ice_pwd: String,
    /// `AA:BB:...`, upper-case.
    pub fingerprint: String,
    /// The host's DTLS role: [`Setup::Active`] or [`Setup::Passive`].
    pub setup: Setup,
    pub candidates: Vec<SocketAddr>,
    pub video: AnswerVideo,
    /// Present only if the host accepted audio and will send it.
    pub audio: Option<AnswerAudio>,
    /// Present only if the host accepted the data channel.
    pub data_channel: Option<AnswerDataChannel>,
}

/// Attributes that may sit at session level or in an `m=` section.
#[derive(Default)]
struct Transport<'a> {
    ufrag: Option<&'a [u8]>,
    pwd: Option<&'a [u8]>,
    fingerprint: Option<&'a [u8]>,
    setup: Option<&'a [u8]>,
    direction: Option<Direction>,
}

impl<'a> Transport<'a> {
    fn line(&mut self, line: &'a [u8]) {
        if let Some(value) = line.strip_prefix(b"a=ice-ufrag:") {
            self.ufrag = Some(value);
        } else if let Some(value) = line.strip_prefix(b"a=ice-pwd:") {
            self.pwd = Some(value);
        } else if let Some(value) = line
            .strip_prefix(b"a=fingerprint:sha-256 ")
            .or_else(|| line.strip_prefix(b"a=fingerprint:SHA-256 "))
        {
            self.fingerprint = Some(value);
        } else if let Some(value) = line.strip_prefix(b"a=setup:") {
            self.setup = Some(value);
        } else if let Some(direction) = Direction::from_line(line) {
            self.direction = Some(direction);
        }
    }
}

#[derive(Clone, Default)]
struct PayloadType<'a> {
    rtpmap: Option<&'a [u8]>,
    fmtp: &'a [u8],
    feedback: Feedback,
}

impl PayloadType<'_> {
    fn is(&self, codec: &[u8]) -> bool {
        self.rtpmap
            .is_some_and(|name| name.eq_ignore_ascii_case(codec))
    }
}

struct Section<'a> {
    kind: &'a [u8],
    port: u16,
    proto: &'a [u8],
    formats: Vec<&'a [u8]>,
    transport: Transport<'a>,
    mid: &'a [u8],
    payload_types: Vec<PayloadType<'a>>,
    wildcard_feedback: Feedback,
    playout_delay_ext_id: Option<u8>,
    twcc_ext_id: Option<u8>,
    first_ssrc: Option<u32>,
    /// Media and retransmission SSRCs of `a=ssrc-group:FID`.
    fid: Option<(u32, u32)>,
    sctp_port: Option<u16>,
    max_message_size: Option<u32>,
}

impl<'a> Section<'a> {
    /// Reads the text after `m=`.
    fn new(value: &'a [u8]) -> Option<Self> {
        let mut words = value
            .split(|&b| b == b' ' || b == b'\t')
            .filter(|word| !word.is_empty());
        let kind = words.next()?;
        let port = u16::try_from(number(words.next()?)?).ok()?;
        let proto = words.next()?;
        let formats: Vec<_> = words.take(MAX_FORMATS).collect();
        if formats.is_empty() {
            return None;
        }
        Some(Self {
            kind,
            port,
            proto,
            formats,
            transport: Transport::default(),
            mid: b"",
            payload_types: vec![PayloadType::default(); 128],
            wildcard_feedback: Feedback::default(),
            playout_delay_ext_id: None,
            twcc_ext_id: None,
            first_ssrc: None,
            fid: None,
            sctp_port: None,
            max_message_size: None,
        })
    }

    fn line(&mut self, line: &'a [u8]) {
        if let Some(value) = line.strip_prefix(b"a=mid:") {
            self.mid = clip(value, MAX_MID);
        } else if let Some(value) = line.strip_prefix(b"a=rtpmap:") {
            if let Some((pt, codec)) = rtpmap(value) {
                // The first mapping wins. The C can repeat a type as its own
                // RTX type when an offer declares it as both.
                self.payload_types[usize::from(pt)]
                    .rtpmap
                    .get_or_insert(codec);
            }
        } else if let Some(value) = line.strip_prefix(b"a=fmtp:") {
            if let Some((pt, params)) = fmtp(value) {
                self.payload_types[usize::from(pt)].fmtp = clip(params, MAX_FMTP);
            }
        } else if let Some(value) = line.strip_prefix(b"a=rtcp-fb:") {
            self.rtcp_fb(value);
        } else if let Some(value) = line.strip_prefix(b"a=extmap:") {
            match extmap(value) {
                Some((id, uri)) if uri == PLAYOUT_DELAY_URI.as_bytes() => {
                    self.playout_delay_ext_id = Some(id);
                }
                Some((id, uri)) if uri == TWCC_URI.as_bytes() => self.twcc_ext_id = Some(id),
                _ => {}
            }
        } else if let Some(value) = line.strip_prefix(b"a=ssrc-group:FID ") {
            let mut ssrcs = value.split(|&b| b == b' ').map(number);
            if let (Some(Some(media)), Some(Some(rtx))) = (ssrcs.next(), ssrcs.next()) {
                self.fid = Some((media, rtx));
            }
        } else if let Some(value) = line.strip_prefix(b"a=ssrc:") {
            let ssrc = value.split(|&b| b == b' ').next().and_then(number);
            self.first_ssrc = self.first_ssrc.or(ssrc);
        } else if let Some(value) = line.strip_prefix(b"a=sctp-port:") {
            self.sctp_port = number(value)
                .and_then(|port| u16::try_from(port).ok())
                .filter(|&port| port != 0);
        } else if let Some(value) = line.strip_prefix(b"a=max-message-size:") {
            let (size, used) = strtoul(value, 10);
            if used != 0 && used == value.len() {
                // 0 means unlimited.
                self.max_message_size = Some(match u32::try_from(size) {
                    Ok(size @ 1..=MAX_MESSAGE_SIZE) => size,
                    _ => MAX_MESSAGE_SIZE,
                });
            }
        } else {
            self.transport.line(line);
        }
    }

    fn rtcp_fb(&mut self, value: &[u8]) {
        let Some(space) = value.iter().position(|&b| b == b' ') else {
            return;
        };
        let feedback = &value[space + 1..];
        if &value[..space] == b"*" {
            self.wildcard_feedback.add(feedback);
        } else if let Some(pt) = Scanner::new(value).payload_type() {
            self.payload_types[usize::from(pt)].feedback.add(feedback);
        }
    }

    /// The payload types of the `m=` line, in its order.
    fn formats(&self) -> impl Iterator<Item = (u8, &PayloadType<'a>)> {
        self.formats
            .iter()
            .filter_map(|&word| number(word))
            .filter_map(|pt| u8::try_from(pt).ok().filter(|&pt| pt <= 127))
            .map(|pt| (pt, &self.payload_types[usize::from(pt)]))
    }
}

/// A plain unsigned decimal number.
fn number(word: &[u8]) -> Option<u32> {
    if !word.first()?.is_ascii_digit() {
        return None;
    }
    std::str::from_utf8(word).ok()?.parse().ok()
}

/// The retransmission type among the section's formats whose `apt` is `pt`.
fn rtx_for(section: &Section<'_>, pt: u8) -> Option<u8> {
    section
        .formats()
        .find(|(_, entry)| {
            entry.is(b"rtx/90000")
                && entry.fmtp.split(|&b| b == b';').any(|param| {
                    scan::trim_start_blank(param)
                        .strip_prefix(b"apt=")
                        .and_then(number)
                        == Some(u32::from(pt))
                })
        })
        .map(|(rtx, _)| rtx)
}

fn video(section: &Section<'_>, session: &Transport<'_>) -> Result<AnswerVideo, SdpError> {
    let (pt, codec, entry) = section
        .formats()
        .find_map(|(pt, entry)| {
            if entry.is(b"H264/90000") {
                Some((pt, VideoCodec::H264, entry))
            } else if entry.is(b"H265/90000") || entry.is(b"HEVC/90000") {
                Some((pt, VideoCodec::H265, entry))
            } else {
                None
            }
        })
        .ok_or(SdpError::NoSupportedCodec)?;
    let rtx_pt = rtx_for(section, pt);
    let (ssrc, rtx_ssrc) = match section.fid {
        Some((media, rtx)) => (Some(media), rtx_pt.map(|_| rtx)),
        None => (section.first_ssrc, None),
    };
    Ok(AnswerVideo {
        mid: text(section.mid),
        codec,
        pt,
        rtx_pt,
        ssrc,
        rtx_ssrc,
        fmtp: text(entry.fmtp),
        feedback: entry.feedback.union(section.wildcard_feedback),
        playout_delay_ext_id: section.playout_delay_ext_id,
        twcc_ext_id: section.twcc_ext_id,
        direction: section
            .transport
            .direction
            .or(session.direction)
            .unwrap_or_default(),
    })
}

fn audio(section: &Section<'_>, session: &Transport<'_>) -> Option<AnswerAudio> {
    let direction = section.transport.direction.or(session.direction);
    if !direction.unwrap_or_default().sends() {
        return None;
    }
    let (pt, entry) = section
        .formats()
        .find(|(_, entry)| entry.is(b"opus/48000/2"))?;
    Some(AnswerAudio {
        mid: text(section.mid),
        pt,
        ssrc: section.first_ssrc,
        fmtp: text(entry.fmtp),
        stereo: scan::wants_stereo(entry.fmtp),
    })
}

fn ice_credential(value: Option<&[u8]>) -> Result<String, SdpError> {
    let value = value.ok_or(SdpError::MissingIceCredentials)?;
    if value.is_empty() || value.len() > MAX_ICE_CREDENTIAL_LEN {
        return Err(SdpError::IceCredentialLength);
    }
    Ok(text(value))
}

impl Answer {
    /// Parses an answer to an offer written by [`create_offer`](super::create_offer).
    pub fn parse(sdp: &str) -> Result<Self, SdpError> {
        let mut session = Transport::default();
        let mut sections: Vec<Section<'_>> = Vec::new();
        let mut candidates = Candidates::default();
        let mut in_media = false;
        // None before the first section and inside one that is not kept.
        let mut current: Option<usize> = None;

        for raw in scan::lines(sdp.as_bytes()) {
            if scan::has_control_char(raw) {
                return Err(SdpError::ControlCharacter);
            }
            let line = clip(scan::trim_end_blank(raw), MAX_LINE);
            if let Some(value) = line.strip_prefix(b"m=") {
                in_media = true;
                current = None;
                if sections.len() < MAX_MEDIA_SECTIONS
                    && let Some(section) = Section::new(value)
                {
                    current = Some(sections.len());
                    sections.push(section);
                }
            } else if let Some(value) = line.strip_prefix(b"a=candidate:") {
                candidates.add(value);
            } else if let Some(i) = current {
                sections[i].line(line);
            } else if !in_media {
                session.line(line);
            }
        }

        // Port 0 rejects a section.
        let accepted =
            |kind: &'static [u8]| sections.iter().find(move |s| s.kind == kind && s.port != 0);
        let video_section = accepted(b"video").ok_or(SdpError::MissingVideo)?;

        let own = &video_section.transport;
        let ice_ufrag = ice_credential(own.ufrag.or(session.ufrag))?;
        let ice_pwd = ice_credential(own.pwd.or(session.pwd))?;
        let fingerprint = own
            .fingerprint
            .or(session.fingerprint)
            .ok_or(SdpError::MissingFingerprint)?;
        let setup = match own.setup.or(session.setup) {
            Some(value) if value.eq_ignore_ascii_case(b"active") => Setup::Active,
            Some(value) if value.eq_ignore_ascii_case(b"passive") => Setup::Passive,
            _ => return Err(SdpError::MissingSetup),
        };

        let data_channel = accepted(b"application")
            .filter(|s| {
                s.proto.eq_ignore_ascii_case(b"UDP/DTLS/SCTP")
                    && s.formats[0].eq_ignore_ascii_case(b"webrtc-datachannel")
            })
            .map(|s| AnswerDataChannel {
                mid: text(s.mid),
                sctp_port: s.sctp_port.unwrap_or(DEFAULT_SCTP_PORT),
                max_message_size: s.max_message_size.unwrap_or(DEFAULT_MAX_MESSAGE_SIZE),
            });

        Ok(Self {
            ice_ufrag,
            ice_pwd,
            fingerprint: text(&clip(fingerprint, MAX_FINGERPRINT).to_ascii_uppercase()),
            setup,
            video: video(video_section, &session)?,
            audio: accepted(b"audio").and_then(|s| audio(s, &session)),
            data_channel,
            candidates: candidates.into_addrs(),
        })
    }
}
