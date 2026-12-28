//! Host side: parsing the viewer's offer (port of `sdp.c`).

use std::net::SocketAddr;

use super::scan::{self, Candidates, MAX_LINE, Scanner, clip, fmtp, rtpmap, text};
use super::{
    DEFAULT_MAX_MESSAGE_SIZE, DEFAULT_SCTP_PORT, Direction, Feedback, MAX_ICE_CREDENTIAL_LEN,
    MAX_MEDIA_SECTIONS, MAX_MESSAGE_SIZE, PLAYOUT_DELAY_URI, SdpError, Setup, TWCC_URI,
};
use crate::VideoCodec;

/// Buffer sizes of the C parser, less the NUL. Longer values are cut.
const MAX_KIND: usize = 15;
const MAX_TOKEN: usize = 31;
const MAX_MID: usize = 31;
const MAX_FINGERPRINT: usize = 127;
const MAX_FMTP: usize = 127;
const MAX_PROFILE_LEVEL_ID: usize = 15;

/// Which codec the host wants from those the viewer offers. An offer lacking it
/// still negotiates the other one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CodecPreference {
    #[default]
    H264,
    H265,
    /// H.265, choosing the Main10 profile when it is offered.
    H265Main10,
}

impl CodecPreference {
    /// Reads a setting such as `"H265-MAIN10"`, `"HEVC"` or `"H264"`. Anything
    /// unknown means H.264.
    pub fn from_name(name: &str) -> Self {
        let is = |other: &str| name.eq_ignore_ascii_case(other);
        if is("H265-MAIN10") || is("HEVC-MAIN10") {
            Self::H265Main10
        } else if is("H265") || is("HEVC") {
            Self::H265
        } else {
            Self::H264
        }
    }
}

/// One `m=` section of an offer, as needed to answer it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSection {
    /// `video`, `audio`, `application`, ...
    pub kind: String,
    pub proto: String,
    /// First format token, echoed when the section is rejected.
    pub first_format: String,
    pub mid: String,
    /// 0 when rejected or bundle-only.
    pub port: u16,
    pub bundle_only: bool,
    pub direction: Direction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferVideo {
    /// Index into [`Offer::sections`].
    pub section: usize,
    pub mid: String,
    pub codec: VideoCodec,
    pub pt: u8,
    /// Retransmission payload type paired with `pt`.
    pub rtx_pt: Option<u8>,
    /// Lower-case hex; `42e01f` when H.264 is offered without one, empty for
    /// H.265.
    pub h264_profile_level_id: String,
    /// 0 for H.265.
    pub h264_packetization_mode: u8,
    /// 0 when not stated, and for H.264.
    pub h265_profile_id: u8,
    /// The `a=fmtp` parameters of `pt` as offered.
    pub fmtp: String,
    pub rtcp_mux: bool,
    pub feedback: Feedback,
    pub playout_delay_ext_id: Option<u8>,
    pub twcc_ext_id: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferAudio {
    /// Index into [`Offer::sections`].
    pub section: usize,
    pub mid: String,
    /// Payload type of `opus/48000/2`, if offered.
    pub opus_pt: Option<u8>,
    pub fmtp: String,
    pub stereo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferDataChannel {
    /// Index into [`Offer::sections`].
    pub section: usize,
    pub mid: String,
    pub sctp_port: u16,
    /// Between 1 and [`MAX_MESSAGE_SIZE`].
    pub max_message_size: u32,
}

/// A parsed and accepted offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub ice_ufrag: String,
    pub ice_pwd: String,
    /// `AA:BB:...`, upper-case.
    pub fingerprint: String,
    pub setup: Setup,
    pub video: OfferVideo,
    pub audio: Option<OfferAudio>,
    pub data_channel: Option<OfferDataChannel>,
    pub sections: Vec<MediaSection>,
    pub bundle_mids: Vec<String>,
    pub candidates: Vec<SocketAddr>,
}

/// What the offer says about one video payload type.
#[derive(Clone, Default)]
struct PayloadType {
    h264: bool,
    h265: bool,
    rtx: bool,
    rtx_apt: Option<u8>,
    packetization_mode: u8,
    h265_profile_id: u8,
    h265_level_id: u8,
    h265_max_recv_level_id: u8,
    profile_level_id: Vec<u8>,
    fmtp: Vec<u8>,
    feedback: Feedback,
}

impl Offer {
    /// Parses an offer and picks the codec and payload types to answer with.
    ///
    /// As in the C, the input ends at the first NUL.
    pub fn parse(sdp: &str, preference: CodecPreference) -> Result<Self, SdpError> {
        let sdp = sdp.as_bytes();
        let sdp = sdp.split(|&b| b == 0).next().unwrap_or(sdp);

        let (sections, bundle_mids) = parse_sections(sdp)?;

        // The first active section of each kind (RFC 8843 section 7.2: port 0
        // is active only if bundle-only and in the BUNDLE group).
        let mut video = None;
        let mut audio = None;
        let mut app = None;
        for (i, s) in sections.iter().enumerate() {
            let bundled = !s.mid.is_empty() && bundle_mids.contains(&s.mid);
            if s.port == 0 && !(s.bundle_only && bundled) {
                continue;
            }
            match s.kind.as_str() {
                "video" => video = video.or(Some(i)),
                "audio" => audio = audio.or(Some(i)),
                "application"
                    if s.proto.eq_ignore_ascii_case("UDP/DTLS/SCTP")
                        && s.first_format.eq_ignore_ascii_case("webrtc-datachannel") =>
                {
                    app = app.or(Some(i));
                }
                _ => {}
            }
        }

        let attrs = Attributes::parse(sdp, sections.len(), video, audio, app)?;

        let Some(video_section) = video else {
            return Err(SdpError::MissingVideo);
        };
        if attrs.ufrag.is_empty() || attrs.pwd.is_empty() {
            return Err(SdpError::MissingIceCredentials);
        }
        if attrs.fingerprint.is_empty() {
            return Err(SdpError::MissingFingerprint);
        }

        let mid_or = |section: usize, fallback: &str| match sections[section].mid.as_str() {
            "" => fallback.to_owned(),
            mid => mid.to_owned(),
        };

        let video = select_video(
            &attrs,
            preference,
            video_section,
            mid_or(video_section, "0"),
        )?;

        let audio = audio.map(|section| {
            let fmtp = attrs
                .opus_pt
                .and_then(|pt| attrs.audio_fmtp[usize::from(pt)])
                .unwrap_or_default();
            OfferAudio {
                section,
                mid: mid_or(section, "1"),
                // Payload type 0 means "none" to the sender.
                opus_pt: attrs.opus_pt.filter(|&pt| pt != 0),
                fmtp: text(fmtp),
                stereo: scan::wants_stereo(fmtp),
            }
        });

        let data_channel = app.map(|section| OfferDataChannel {
            section,
            mid: mid_or(section, "2"),
            sctp_port: attrs.sctp_port,
            max_message_size: attrs.max_message_size,
        });

        Ok(Self {
            ice_ufrag: text(attrs.ufrag),
            ice_pwd: text(attrs.pwd),
            fingerprint: text(&attrs.fingerprint),
            setup: attrs.setup,
            video,
            audio,
            data_channel,
            sections,
            bundle_mids,
            candidates: attrs.candidates.into_addrs(),
        })
    }

    /// Whether the viewer is willing to receive the video.
    pub fn video_send_enabled(&self) -> bool {
        self.sections
            .get(self.video.section)
            .is_some_and(|s| s.direction.receives())
    }

    /// Whether the viewer offers Opus and is willing to receive it.
    pub fn audio_send_enabled(&self) -> bool {
        self.audio.as_ref().is_some_and(|audio| {
            audio.opus_pt.is_some()
                && self
                    .sections
                    .get(audio.section)
                    .is_some_and(|s| s.direction.receives())
        })
    }
}

fn parse_media_line(value: &[u8], direction: Direction) -> Option<MediaSection> {
    let mut s = Scanner::new(value);
    let kind = s.word(MAX_KIND)?;
    let port = s.uint()?;
    let proto = s.word(MAX_TOKEN)?;
    let first_format = s.word(MAX_TOKEN)?;
    Some(MediaSection {
        kind: text(kind),
        proto: text(proto),
        first_format: text(first_format),
        mid: String::new(),
        port: u16::try_from(port).unwrap_or(u16::MAX),
        bundle_only: false,
        direction,
    })
}

/// First pass: the BUNDLE group and the shape of each `m=` section. Also where
/// control characters are rejected.
fn parse_sections(sdp: &[u8]) -> Result<(Vec<MediaSection>, Vec<String>), SdpError> {
    let mut sections: Vec<MediaSection> = Vec::new();
    let mut bundle_mids = Vec::new();
    let mut session_direction = Direction::SendRecv;
    // None before the first section and inside one that is not kept.
    let mut current: Option<usize> = None;

    for raw in scan::lines(sdp) {
        if scan::has_control_char(raw) {
            return Err(SdpError::ControlCharacter);
        }
        let line = clip(scan::trim_end_blank(raw), MAX_LINE);

        if let Some(value) = line.strip_prefix(b"m=") {
            current = None;
            if sections.len() < MAX_MEDIA_SECTIONS
                && let Some(section) = parse_media_line(value, session_direction)
            {
                current = Some(sections.len());
                sections.push(section);
            }
        } else if let Some(i) = current {
            let section = &mut sections[i];
            if let Some(mid) = line.strip_prefix(b"a=mid:") {
                section.mid = text(clip(mid, MAX_MID));
            } else if line == b"a=bundle-only" {
                section.bundle_only = true;
            } else if let Some(direction) = Direction::from_line(line) {
                section.direction = direction;
            }
        } else if let Some(group) = line.strip_prefix(b"a=group:BUNDLE ") {
            let room = MAX_MEDIA_SECTIONS - bundle_mids.len();
            bundle_mids.extend(
                group
                    .split(|&b| b == b' ' || b == b'\t')
                    .filter(|mid| !mid.is_empty())
                    .take(room)
                    .map(|mid| text(clip(mid, MAX_MID))),
            );
        } else if let Some(direction) = Direction::from_line(line) {
            session_direction = direction;
        }
    }
    Ok((sections, bundle_mids))
}

/// Second pass: transport parameters and the attributes of the chosen sections.
struct Attributes<'a> {
    ufrag: &'a [u8],
    pwd: &'a [u8],
    fingerprint: Vec<u8>,
    setup: Setup,
    candidates: Candidates<'a>,
    payload_types: Vec<PayloadType>,
    wildcard_feedback: Feedback,
    rtcp_mux: bool,
    playout_delay_ext_id: Option<u8>,
    twcc_ext_id: Option<u8>,
    opus_pt: Option<u8>,
    audio_fmtp: [Option<&'a [u8]>; 128],
    sctp_port: u16,
    max_message_size: u32,
}

impl<'a> Attributes<'a> {
    fn parse(
        sdp: &'a [u8],
        section_count: usize,
        video: Option<usize>,
        audio: Option<usize>,
        app: Option<usize>,
    ) -> Result<Self, SdpError> {
        let mut a = Self {
            ufrag: b"",
            pwd: b"",
            fingerprint: Vec::new(),
            setup: Setup::ActPass,
            candidates: Candidates::default(),
            payload_types: vec![PayloadType::default(); 128],
            wildcard_feedback: Feedback::default(),
            rtcp_mux: false,
            playout_delay_ext_id: None,
            twcc_ext_id: None,
            opus_pt: None,
            audio_fmtp: [None; 128],
            sctp_port: DEFAULT_SCTP_PORT,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        };
        let mut next_section = 0;
        let mut current: Option<usize> = None;

        for raw in scan::lines(sdp) {
            let trimmed = scan::trim_end_blank(raw);
            let line = clip(trimmed, MAX_LINE);
            let in_video = current.is_some() && current == video;

            if let Some(value) = line.strip_prefix(b"m=") {
                current = None;
                if next_section < section_count
                    && parse_media_line(value, Direction::SendRecv).is_some()
                {
                    current = Some(next_section);
                    next_section += 1;
                }
            } else if line.starts_with(b"a=ice-ufrag:") {
                if a.ufrag.is_empty() || in_video {
                    a.ufrag = ice_credential(&trimmed[b"a=ice-ufrag:".len()..])?;
                }
            } else if line.starts_with(b"a=ice-pwd:") {
                if a.pwd.is_empty() || in_video {
                    a.pwd = ice_credential(&trimmed[b"a=ice-pwd:".len()..])?;
                }
            } else if let Some(value) = line
                .strip_prefix(b"a=fingerprint:sha-256 ")
                .or_else(|| line.strip_prefix(b"a=fingerprint:SHA-256 "))
            {
                if a.fingerprint.is_empty() || in_video {
                    a.fingerprint = clip(value, MAX_FINGERPRINT).to_ascii_uppercase();
                }
            } else if let Some(value) = line.strip_prefix(b"a=setup:") {
                if current.is_none() || in_video {
                    a.setup = if value.eq_ignore_ascii_case(b"active") {
                        Setup::Active
                    } else if value.eq_ignore_ascii_case(b"passive") {
                        Setup::Passive
                    } else {
                        Setup::ActPass
                    };
                }
            } else if let Some(value) = line.strip_prefix(b"a=candidate:") {
                a.candidates.add(value);
            } else if current.is_none() {
                // Nothing else is read outside the chosen sections.
            } else if current == audio {
                a.audio_line(line);
            } else if current == app {
                a.application_line(line);
            } else if in_video {
                a.video_line(line);
            }
        }
        Ok(a)
    }

    fn audio_line(&mut self, line: &'a [u8]) {
        if let Some(value) = line.strip_prefix(b"a=rtpmap:") {
            if let Some((pt, codec)) = rtpmap(value)
                && codec.eq_ignore_ascii_case(b"opus/48000/2")
            {
                self.opus_pt = self.opus_pt.or(Some(pt));
            }
        } else if let Some(value) = line.strip_prefix(b"a=fmtp:")
            && let Some((pt, params)) = fmtp(value)
        {
            self.audio_fmtp[usize::from(pt)] = Some(clip(params, MAX_FMTP));
        }
    }

    fn application_line(&mut self, line: &[u8]) {
        if let Some(value) = line.strip_prefix(b"a=sctp-port:") {
            if let Some(port) = Scanner::new(value).uint()
                && let Ok(port) = u16::try_from(port)
                && port != 0
            {
                self.sctp_port = port;
            }
        } else if let Some(value) = line.strip_prefix(b"a=max-message-size:") {
            let (size, used) = scan::strtoul(value, 10);
            if used != 0 && used == value.len() {
                // 0 means unlimited.
                self.max_message_size = match u32::try_from(size) {
                    Ok(size @ 1..=MAX_MESSAGE_SIZE) => size,
                    _ => MAX_MESSAGE_SIZE,
                };
            }
        }
    }

    fn video_line(&mut self, line: &[u8]) {
        if line == b"a=rtcp-mux" {
            self.rtcp_mux = true;
        } else if let Some(value) = line.strip_prefix(b"a=extmap:") {
            self.extmap(value);
        } else if let Some(value) = line.strip_prefix(b"a=rtpmap:") {
            let Some((pt, codec)) = rtpmap(value) else {
                return;
            };
            let entry = &mut self.payload_types[usize::from(pt)];
            if codec.eq_ignore_ascii_case(b"H264/90000") {
                entry.h264 = true;
            } else if codec.eq_ignore_ascii_case(b"H265/90000")
                || codec.eq_ignore_ascii_case(b"HEVC/90000")
            {
                entry.h265 = true;
            } else if codec.eq_ignore_ascii_case(b"rtx/90000") {
                entry.rtx = true;
            }
        } else if let Some(value) = line.strip_prefix(b"a=fmtp:") {
            if let Some((pt, params)) = fmtp(value) {
                parse_video_fmtp(params, &mut self.payload_types[usize::from(pt)]);
            }
        } else if let Some(value) = line.strip_prefix(b"a=rtcp-fb:")
            && let Some(space) = value.iter().position(|&b| b == b' ')
        {
            let feedback = &value[space + 1..];
            if &value[..space] == b"*" {
                self.wildcard_feedback.add(feedback);
            } else if let Some(pt) = Scanner::new(value).payload_type() {
                self.payload_types[usize::from(pt)].feedback.add(feedback);
            }
        }
    }

    fn extmap(&mut self, value: &[u8]) {
        let Some((id, uri)) = scan::extmap(value) else {
            return;
        };
        if uri == PLAYOUT_DELAY_URI.as_bytes() {
            self.playout_delay_ext_id = Some(id);
        } else if uri == TWCC_URI.as_bytes() {
            self.twcc_ext_id = Some(id);
        }
    }
}

fn ice_credential(value: &[u8]) -> Result<&[u8], SdpError> {
    if value.is_empty() || value.len() > MAX_ICE_CREDENTIAL_LEN {
        return Err(SdpError::IceCredentialLength);
    }
    Ok(value)
}

/// The value of a `key=value` parameter, if it is `key` and has a value.
fn param<'a>(token: &'a [u8], key: &str) -> Option<&'a [u8]> {
    let (head, value) = token.split_at_checked(key.len())?;
    (!value.is_empty() && head.eq_ignore_ascii_case(key.as_bytes())).then_some(value)
}

/// A decimal number in `0..=max`, optionally surrounded by blanks.
fn bounded_int(value: &[u8], max: u8) -> Option<u8> {
    let value = scan::trim_end_blank(scan::trim_start_blank(value));
    if value.len() >= 32 || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let (number, used) = scan::strtoul(value, 10);
    (used != 0 && number <= u64::from(max)).then_some(number as u8)
}

/// A level number in `1..=255`; unlike [`bounded_int`], leading blanks are not
/// allowed.
fn level(value: &[u8]) -> Option<u8> {
    let value = scan::trim_end_space(value);
    if !value.first()?.is_ascii_digit() || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let (number, _) = scan::strtoul(value, 10);
    u8::try_from(number).ok().filter(|&n| n != 0)
}

fn parse_video_fmtp(params: &[u8], entry: &mut PayloadType) {
    entry.fmtp = clip(params, MAX_FMTP).to_vec();
    for token in params.split(|&b| b == b';') {
        let Some(start) = token.iter().position(|&b| b != b' ') else {
            continue;
        };
        let token = &token[start..];
        if let Some(value) = param(token, "packetization-mode=") {
            if let Some(mode) = bounded_int(value, 2) {
                entry.packetization_mode = mode;
            }
        } else if let Some(value) = param(token, "profile-level-id=") {
            let value = scan::trim_end_space(value);
            entry.profile_level_id = clip(value, MAX_PROFILE_LEVEL_ID).to_ascii_lowercase();
        } else if let Some(value) = param(token, "apt=") {
            if let Some(apt) = bounded_int(value, 127) {
                entry.rtx_apt = Some(apt);
            }
        } else if let Some(value) = param(token, "profile-id=") {
            if let Some(id) = bounded_int(value, 31) {
                entry.h265_profile_id = id;
            }
        } else if let Some(value) = param(token, "level-id=") {
            if let Some(level) = level(value) {
                entry.h265_level_id = level;
            }
        } else if let Some(value) = param(token, "max-recv-level-id=")
            && let Some(level) = level(value)
        {
            entry.h265_max_recv_level_id = level;
        }
    }
}

/// Packetization mode 1 first, then High over Main over Constrained Baseline,
/// then the higher level.
fn h264_score(entry: &PayloadType) -> u32 {
    let id = entry.profile_level_id.as_slice();
    let mut score = if entry.packetization_mode == 1 {
        1000
    } else {
        0
    };
    score += match id.get(..4) {
        Some(b"6400" | b"640c") => 500,
        Some(b"4d00" | b"4d40") => 300,
        Some(b"42e0") => 200,
        _ if !id.is_empty() => 100,
        _ => 0,
    };
    if id.len() == 6 {
        score += (scan::strtoul(&id[4..], 16).0 & 0xFF) as u32;
    }
    score
}

fn h265_score(entry: &PayloadType, main10: bool) -> u32 {
    let profile = match (main10, entry.h265_profile_id) {
        (true, 2) | (false, 1) => 500,
        (true, 1) | (false, 0) => 200,
        (true, 0) => 100,
        _ => 0,
    };
    let level = match entry.h265_max_recv_level_id {
        0 => entry.h265_level_id,
        level => level,
    };
    100 + profile + u32::from(level)
}

/// The highest scoring payload type, the lowest one on a tie.
fn best(
    payload_types: &[PayloadType],
    score: impl Fn(&PayloadType) -> Option<u32>,
) -> Option<usize> {
    let mut best: Option<(usize, u32)> = None;
    for (pt, entry) in payload_types.iter().enumerate() {
        if let Some(score) = score(entry)
            && best.is_none_or(|(_, top)| score > top)
        {
            best = Some((pt, score));
        }
    }
    best.map(|(pt, _)| pt)
}

fn select_video(
    attrs: &Attributes<'_>,
    preference: CodecPreference,
    section: usize,
    mid: String,
) -> Result<OfferVideo, SdpError> {
    let table = &attrs.payload_types;
    let h264 = best(table, |e| {
        (e.h264 && e.packetization_mode == 1).then(|| h264_score(e))
    });
    let main10 = preference == CodecPreference::H265Main10;
    let h265 = best(table, |e| e.h265.then(|| h265_score(e, main10)));

    let (pt, codec) = match (h264, h265) {
        (_, Some(pt)) if preference != CodecPreference::H264 => (pt, VideoCodec::H265),
        (Some(pt), _) => (pt, VideoCodec::H264),
        (None, Some(pt)) => (pt, VideoCodec::H265),
        (None, None) => return Err(SdpError::NoSupportedCodec),
    };
    let entry = &table[pt];

    let mut video = OfferVideo {
        section,
        mid,
        codec,
        pt: pt as u8,
        rtx_pt: table
            .iter()
            .position(|e| e.rtx && e.rtx_apt == Some(pt as u8))
            .filter(|&rtx| rtx != 0)
            .map(|rtx| rtx as u8),
        h264_profile_level_id: String::new(),
        h264_packetization_mode: 0,
        h265_profile_id: 0,
        fmtp: text(&entry.fmtp),
        rtcp_mux: attrs.rtcp_mux,
        feedback: entry.feedback.union(attrs.wildcard_feedback),
        playout_delay_ext_id: attrs.playout_delay_ext_id,
        twcc_ext_id: attrs.twcc_ext_id,
    };
    match codec {
        VideoCodec::H264 => {
            video.h264_packetization_mode = entry.packetization_mode;
            video.h264_profile_level_id = match text(&entry.profile_level_id) {
                id if id.is_empty() => "42e01f".to_owned(),
                id => id,
            };
        }
        VideoCodec::H265 => video.h265_profile_id = entry.h265_profile_id,
    }
    Ok(video)
}
