//! The sending peer. A port of TailRTC's `tailrtc.c`, `tailrtc_media.c` and
//! `tailrtc_send.c`.
//!
//! Queue media with [`send_video`](HostSession::send_video) and
//! [`send_audio`](HostSession::send_audio), feed in datagrams, and call
//! [`pump`](HostSession::pump) whenever either happened or its deadline passed.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::time::Instant;

use super::clock::{instant_at, now_ms, now_us, unix_us};
use super::data::{DataChannel, DataEvent, peer_limit};
use super::history::History;
use super::link::{Agent, Link, LinkEvent, Media, random_u32};
use super::pacer::{AUDIO_VIDEO_BURST_LIMIT, PacerParams, TokenBucket, path_state};
use super::{SessionError, Wire, WireError};
use crate::VideoCodec;
use crate::bwe::BandwidthEstimator;
use crate::dtls::{Identity, Role};
use crate::rtp::rtcp::{FirState, parse_compound};
use crate::rtp::{
    MAX_AUDIO_PAYLOAD, PacketSink, PacketSlab, PlayoutDelayPolicy, RtpSender, SLAB_MAX_PACKET,
    SLAB_SLOTS, VideoFrame, build_rtx_packet,
};
use crate::sdp::{AnswerParams, CodecPreference, Offer, Setup, generate_answer};

const AUDIO_QUEUE: usize = 64;
const DEFAULT_MTU: u16 = 1200;
const MAX_PAYLOAD: u16 = 1180;
const KEYFRAME_DEBOUNCE_MS: u64 = 300;
const SENDER_REPORT_INTERVAL_MS: u64 = 500;
/// Video waiting this long behind the pacer or a full socket is dropped.
const STALL_MS: u64 = 150;
const AUDIO_CLOCK_HZ: u32 = 48_000;
const VIDEO_CLOCK_HZ: u32 = 90_000;
/// Longest the caller may sleep between calls to `pump`.
const IDLE_WAIT_US: u64 = 15_000;

#[derive(Debug, Clone, Default)]
pub struct HostConfig {
    /// 0 for the default of 25 Mbit/s.
    pub max_bitrate_bps: u32,
    /// 0 for the default of 300 kbit/s.
    pub min_bitrate_bps: u32,
    /// 0 for the default of 1200.
    pub mtu: u16,
    /// Talk only to Tailscale addresses.
    pub tailscale_only: bool,
    pub preferred_codec: CodecPreference,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    Connected,
    Disconnected,
    KeyframeNeeded,
    /// The encoder should aim for this many bits per second.
    TargetBitrate(u32),
    DataChannelOpen(String),
    Message {
        binary: bool,
        data: Vec<u8>,
    },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostStats {
    pub connected: bool,
    pub ice_connected: bool,
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub frames_sent: u64,
    pub keyframes_sent: u64,
    pub pli_count: u64,
    pub fir_count: u64,
    pub nack_count: u64,
    pub retransmitted_packets_sent: u64,
    pub retransmitted_bytes_sent: u64,
    pub rtcp_sr_sent: u64,
    pub rtcp_rr_received: u64,
    pub slab_drops: u64,
    pub audio_packets_sent: u64,
    pub audio_bytes_sent: u64,
    pub rtt_ms: f64,
    pub target_bitrate_bps: u32,
    pub codec: VideoCodec,
    pub video_pt: u8,
    pub rtx_pt: Option<u8>,
    pub twcc_ext_id: Option<u8>,
    pub audio_pt: Option<u8>,
    pub audio_stereo: bool,
    pub data_channel_open: bool,
    pub h264_profile_level_id: String,
    pub fmtp: String,
    pub h265_profile_id: u8,
}

struct LocalIds {
    video_ssrc: u32,
    rtx_ssrc: u32,
    audio_ssrc: u32,
}

impl LocalIds {
    /// Three distinct, non-zero SSRCs.
    fn random() -> Self {
        let pick = |taken: &[u32]| loop {
            let ssrc = random_u32();
            if ssrc != 0 && !taken.contains(&ssrc) {
                return ssrc;
            }
        };
        let video_ssrc = pick(&[]);
        let rtx_ssrc = pick(&[video_ssrc]);
        let audio_ssrc = pick(&[video_ssrc, rtx_ssrc]);
        Self {
            video_ssrc,
            rtx_ssrc,
            audio_ssrc,
        }
    }
}

/// Writes a single packet into a caller's buffer, leaving room for SRTP.
struct OnePacket<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl PacketSink for OnePacket<'_> {
    fn write_packet(&mut self, len: usize, fill: impl FnOnce(&mut [u8])) -> bool {
        if len > SLAB_MAX_PACKET.min(self.buf.len()) {
            return false;
        }
        fill(&mut self.buf[..len]);
        self.len = len;
        true
    }
}

/// Why the video queue was not drained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backpressure {
    None,
    SocketFull,
    NoBuffers,
    Paced(u64),
}

pub struct HostSession {
    link: Link,
    ids: LocalIds,
    offer: Offer,
    session_version: u32,
    port: u16,

    video: RtpSender,
    audio: RtpSender,
    video_enabled: bool,
    audio_pt: Option<u8>,
    audio_stereo: bool,

    data: Option<DataChannel>,
    peer_max_message: usize,

    slab: PacketSlab,
    /// The front packet of the slab has been stamped and encrypted already.
    front_protected: bool,
    front_twcc: Option<u16>,
    audio_queue: VecDeque<(Vec<u8>, u32)>,
    history: History,
    bucket: TokenBucket,
    bwe: BandwidthEstimator,
    playout: PlayoutDelayPolicy,
    fir: FirState,
    rtx_seq: u16,
    twcc_seq: u16,
    /// Retransmissions still allowed for this batch of feedback while audio
    /// flows.
    rtx_allowance: u64,
    /// RTP timestamp of a frame that is partly on the wire.
    mid_frame: Option<u32>,
    socket_stalled_since_ms: u64,
    last_keyframe_request_ms: u64,
    keyframe_owed: bool,
    oversized_frame: bool,
    last_report_ms: u64,

    stats: HostStats,
    events: VecDeque<HostEvent>,
}

/// Whether `offer` and a later one describe the same video stream.
fn same_video_stream(old: &Offer, new: &Offer) -> bool {
    new.video.mid == old.video.mid
        && new.video.codec == old.video.codec
        && new.video.pt == old.video.pt
        && (old.video.rtx_pt.is_none() || new.video.rtx_pt == old.video.rtx_pt)
}

impl HostSession {
    /// Answers `offer_sdp`. `port` is the local UDP port and `host_ips` the
    /// addresses to advertise with it.
    pub fn new(
        config: &HostConfig,
        offer_sdp: &str,
        port: u16,
        host_ips: &[IpAddr],
        now: Instant,
    ) -> Result<(Self, String), SessionError> {
        let offer = Offer::parse(offer_sdp, config.preferred_codec)?;
        let identity = Identity::generate()?;
        let mut link = Link::new(Agent::Controlled, identity, config.tailscale_only);
        let dtls_role = if offer.setup == Setup::Passive {
            Role::Client
        } else {
            Role::Server
        };
        link.set_remote(
            &offer.ice_ufrag,
            &offer.ice_pwd,
            &offer.fingerprint,
            &offer.candidates,
            dtls_role,
        );

        let ids = LocalIds::random();
        let mtu = if config.mtu == 0 {
            DEFAULT_MTU
        } else {
            config.mtu
        };
        let max_payload = if mtu > 40 { mtu - 20 } else { MAX_PAYLOAD }.min(MAX_PAYLOAD);
        let mut video = RtpSender::new(ids.video_ssrc, offer.video.pt, max_payload);
        video.set_playout_delay_extension(offer.video.playout_delay_ext_id.unwrap_or(0));
        video.set_transport_cc_extension(offer.video.twcc_ext_id.unwrap_or(0));
        let opus_pt = offer.audio.as_ref().and_then(|a| a.opus_pt);
        let audio = RtpSender::new(
            ids.audio_ssrc,
            opus_pt.unwrap_or(0),
            MAX_AUDIO_PAYLOAD as u16,
        );

        let (data, peer_max_message) = match &offer.data_channel {
            Some(dc) => {
                let max = peer_limit(dc.max_message_size);
                let channel = DataChannel::new(dtls_role == Role::Client, dc.sctp_port, max);
                (Some(channel), max)
            }
            None => (None, 0),
        };

        let mut session = Self {
            video_enabled: offer.video_send_enabled(),
            audio_pt: offer.audio_send_enabled().then_some(opus_pt).flatten(),
            audio_stereo: offer.audio.as_ref().is_some_and(|a| a.stereo),
            link,
            ids,
            offer,
            session_version: 2,
            port,
            video,
            audio,
            data,
            peer_max_message,
            slab: PacketSlab::new(),
            front_protected: false,
            front_twcc: None,
            audio_queue: VecDeque::new(),
            history: History::new(),
            bucket: TokenBucket::default(),
            bwe: BandwidthEstimator::new(config.min_bitrate_bps, config.max_bitrate_bps),
            playout: PlayoutDelayPolicy::default(),
            fir: FirState::default(),
            rtx_seq: 1,
            twcc_seq: 1,
            rtx_allowance: 3,
            mid_frame: None,
            socket_stalled_since_ms: 0,
            last_keyframe_request_ms: 0,
            keyframe_owed: false,
            oversized_frame: false,
            last_report_ms: 0,
            stats: HostStats::default(),
            events: VecDeque::new(),
        };
        // Start the clock the RTP timestamps and sender reports share.
        session.set_media_clock(super::media_time_ns(now));
        let answer = session.answer(&session.offer, host_ips)?;
        session.record_negotiated();
        Ok((session, answer))
    }

    /// Answers an updated offer, for example one that turns audio on, without
    /// disturbing ICE, DTLS, SCTP or the video stream.
    pub fn renegotiate(
        &mut self,
        offer_sdp: &str,
        host_ips: &[IpAddr],
    ) -> Result<String, SessionError> {
        let preference = match (self.offer.video.codec, self.offer.video.h265_profile_id) {
            (VideoCodec::H265, 2) => CodecPreference::H265Main10,
            (VideoCodec::H265, _) => CodecPreference::H265,
            (VideoCodec::H264, _) => CodecPreference::H264,
        };
        let mut offer = Offer::parse(offer_sdp, preference)?;
        if !same_video_stream(&self.offer, &offer) {
            return Err(SessionError::VideoChanged);
        }
        // The live sender keeps its header extensions and feedback.
        offer.video.h264_profile_level_id = self.offer.video.h264_profile_level_id.clone();
        offer.video.fmtp = self.offer.video.fmtp.clone();
        offer.video.h265_profile_id = self.offer.video.h265_profile_id;
        offer.video.playout_delay_ext_id = self.offer.video.playout_delay_ext_id;
        offer.video.twcc_ext_id = self.offer.video.twcc_ext_id;
        offer.video.feedback = self.offer.video.feedback;

        self.session_version += 1;
        let answer = self.answer(&offer, host_ips)?;

        if let Some(dc) = &offer.data_channel {
            self.peer_max_message = peer_limit(dc.max_message_size);
        }
        self.video_enabled = offer.video_send_enabled();
        let opus_pt = offer.audio.as_ref().and_then(|a| a.opus_pt);
        self.audio_pt = offer.audio_send_enabled().then_some(opus_pt).flatten();
        self.audio_stereo =
            self.audio_pt.is_some() && offer.audio.as_ref().is_some_and(|a| a.stereo);
        Ok(answer)
    }

    fn answer(&self, offer: &Offer, host_ips: &[IpAddr]) -> Result<String, SessionError> {
        Ok(generate_answer(&AnswerParams {
            offer,
            ice_ufrag: &self.link.local_ufrag,
            ice_pwd: &self.link.local_pwd,
            fingerprint: self.link.fingerprint(),
            dtls_server: self.link.dtls_role() == Role::Server,
            video_ssrc: self.ids.video_ssrc,
            rtx_ssrc: self.ids.rtx_ssrc,
            audio_ssrc: self.ids.audio_ssrc,
            accept_audio: offer.audio_send_enabled(),
            accept_data_channel: offer.data_channel.is_some() && self.data.is_some(),
            session_version: self.session_version,
            port: self.port,
            host_ips,
        })?)
    }

    fn record_negotiated(&mut self) {
        let video = &self.offer.video;
        self.stats.codec = video.codec;
        self.stats.video_pt = video.pt;
        self.stats.rtx_pt = video.rtx_pt;
        self.stats.twcc_ext_id = video.twcc_ext_id;
        self.stats.h264_profile_level_id = video.h264_profile_level_id.clone();
        self.stats.fmtp = video.fmtp.clone();
        self.stats.h265_profile_id = video.h265_profile_id;
        self.stats.target_bitrate_bps = self.bwe.target_bps();
    }

    #[cfg(test)]
    pub(super) fn estimator(&self) -> &BandwidthEstimator {
        &self.bwe
    }

    pub fn codec(&self) -> VideoCodec {
        self.offer.video.codec
    }

    pub fn is_connected(&self) -> bool {
        self.link.is_connected()
    }

    pub fn stats(&self) -> HostStats {
        let mut stats = self.stats.clone();
        stats.connected = self.link.is_connected();
        stats.ice_connected = self.link.is_ice_connected();
        stats.slab_drops = self.slab.drops();
        stats.audio_pt = self.audio_pt;
        stats.audio_stereo = self.audio_stereo;
        stats.data_channel_open = self.data.as_ref().is_some_and(DataChannel::is_open);
        stats
    }

    pub fn poll_event(&mut self) -> Option<HostEvent> {
        self.events.pop_front()
    }

    /// Sets the time base for RTP timestamps: `host_time_ns` on the clock of
    /// [`media_time_ns`](super::media_time_ns) corresponds to the timestamps
    /// derived from it.
    pub fn set_media_clock(&mut self, host_time_ns: u64) {
        self.video.set_media_clock(host_time_ns, VIDEO_CLOCK_HZ);
        self.audio.set_media_clock(host_time_ns, AUDIO_CLOCK_HZ);
    }

    /// Changes the bitrate bounds. 0 leaves a bound as it was.
    pub fn set_bitrate_limits(&mut self, min_bps: u32, max_bps: u32, now: Instant) {
        let before = self.bwe.target_bps();
        self.bwe.set_limits(min_bps, max_bps);
        let after = self.bwe.target_bps();
        self.stats.target_bitrate_bps = after;
        if after != before {
            self.bwe.mark_notified(now_us(now) as i64);
            self.events.push_back(HostEvent::TargetBitrate(after));
        }
    }

    /// Queues one encoded frame. Returns the number of packets, or 0 if the
    /// viewer is not ready for video.
    pub fn send_video(
        &mut self,
        frame: &VideoFrame<'_>,
        now: Instant,
    ) -> Result<usize, SessionError> {
        if frame.data.is_empty() {
            return Err(SessionError::EmptyFrame);
        }
        if !self.link.is_connected() || !self.video_enabled {
            return Ok(0);
        }
        let needed = self.video.packet_count(frame) as usize;
        if needed > self.slab.free_slots() {
            self.slab.add_drops(1);
            if needed > SLAB_SLOTS {
                self.oversized_frame = true;
            }
            self.keyframe_owed = true;
            return Err(SessionError::Backlogged);
        }
        if frame.keyframe {
            self.keyframe_owed = false;
        }
        let header_len = self.video.header_len();
        let twcc_offset = self.video.transport_cc_offset();
        let now_ms = now_ms(now);
        let mut sink = self.slab.writer(header_len, twcc_offset, now_ms);
        match self.video.packetize(frame, now_ms, &mut sink) {
            Ok(packets) => {
                if packets > 0 {
                    self.stats.frames_sent += 1;
                    self.stats.keyframes_sent += u64::from(frame.keyframe);
                }
                Ok(packets)
            }
            Err(e) => {
                self.keyframe_owed = true;
                Err(e.into())
            }
        }
    }

    /// Queues one Opus packet. It skips the video pacer.
    pub fn send_audio(&mut self, opus: &[u8], rtp_timestamp: u32) -> Result<(), SessionError> {
        if opus.is_empty() || opus.len() > MAX_AUDIO_PAYLOAD {
            return Err(SessionError::EmptyFrame);
        }
        if !self.link.is_connected() || self.audio_pt.is_none() {
            return Ok(());
        }
        if self.audio_queue.len() >= AUDIO_QUEUE {
            return Err(SessionError::Backlogged);
        }
        self.audio_queue.push_back((opus.to_vec(), rtp_timestamp));
        Ok(())
    }

    /// Queues a reliable, ordered data channel message.
    pub fn send_data(&mut self, binary: bool, data: &[u8]) -> Result<(), SessionError> {
        let Some(channel) = &mut self.data else {
            return Err(SessionError::NoDataChannel);
        };
        if data.len() > self.peer_max_message {
            return Err(SessionError::MessageTooLarge);
        }
        if !self.link.is_connected() {
            return Err(SessionError::NotConnected);
        }
        channel.send(binary, data)
    }

    /// Says goodbye to the viewer.
    pub fn close(&mut self, now: Instant, wire: &mut dyn Wire) {
        self.link.close(now, wire);
    }

    pub fn handle_datagram(
        &mut self,
        now: Instant,
        from: SocketAddr,
        datagram: &mut [u8],
        wire: &mut dyn Wire,
    ) {
        self.rtx_allowance = 3;
        if let Some(Media::Rtcp(packet)) = self.link.handle_datagram(now, from, datagram, wire) {
            self.handle_rtcp(packet, now, wire);
        }
        self.handle_link_events(now, wire);
    }

    /// Does everything that is due and returns when to call again at the
    /// latest.
    pub fn pump(&mut self, now: Instant, wire: &mut dyn Wire) -> Instant {
        self.link.handle_timeout(now, wire);
        self.handle_link_events(now, wire);

        self.drain_audio(now, wire);
        if self.link.is_connected()
            && let Some(channel) = &mut self.data
        {
            channel.handle_timeout(now);
        }
        self.pump_data(now, wire);
        let backpressure = self.drain_video(now, wire);

        let now_ms = now_ms(now);
        if (self.last_report_ms == 0 || now_ms - self.last_report_ms >= SENDER_REPORT_INTERVAL_MS)
            && (self.send_reports(now, wire) || self.last_report_ms != 0)
        {
            self.last_report_ms = now_ms;
        }
        self.wake_at(now, backpressure)
    }

    fn wake_at(&self, now: Instant, backpressure: Backpressure) -> Instant {
        let now_us = now_us(now);
        let wait_us = match backpressure {
            Backpressure::Paced(wait) => wait.min(IDLE_WAIT_US),
            Backpressure::SocketFull | Backpressure::NoBuffers => 2000,
            Backpressure::None => IDLE_WAIT_US,
        };
        let mut at = instant_at(now_us + wait_us);
        if let Some(channel) = &self.data
            && self.link.is_connected()
            && let Some(timeout) = channel.next_timeout(now)
        {
            at = at.min(timeout.max(now));
        }
        at
    }

    fn handle_link_events(&mut self, now: Instant, wire: &mut dyn Wire) {
        while let Some(event) = self.link.poll_event() {
            match event {
                LinkEvent::Connected => {
                    if let Some(channel) = &mut self.data {
                        channel.start(now);
                    }
                    let rtt = self.stats.rtt_ms;
                    self.apply_initial_rtt(rtt);
                    self.events.push_back(HostEvent::Connected);
                }
                LinkEvent::Disconnected => {
                    self.events.push_back(HostEvent::Disconnected);
                }
                LinkEvent::Data(data) => {
                    if let Some(channel) = &mut self.data {
                        channel.handle_packet(now, &data);
                    }
                }
                LinkEvent::Rtt(rtt_ms) => {
                    if rtt_ms <= 0.0 {
                        self.stats.rtt_ms = 0.0;
                        continue;
                    }
                    if self.stats.rtt_ms <= 0.0 {
                        self.stats.rtt_ms = rtt_ms;
                    }
                    self.update_playout_delay(now, rtt_ms);
                    if self.link.is_connected() {
                        self.apply_initial_rtt(rtt_ms);
                    }
                }
            }
        }
        self.pump_data(now, wire);
    }

    /// Moves packets and events between SCTP and the rest of the session.
    fn pump_data(&mut self, now: Instant, wire: &mut dyn Wire) {
        let Some(channel) = &mut self.data else {
            return;
        };
        if !self.link.is_connected() {
            return;
        }
        while let Some(packet) = channel.poll_transmit(now) {
            self.link.send_data(now, &packet, wire);
        }
        while let Some(event) = channel.poll_event() {
            self.events.push_back(match event {
                DataEvent::Open(label) => HostEvent::DataChannelOpen(label),
                DataEvent::Message { binary, data } => HostEvent::Message { binary, data },
            });
        }
    }

    fn apply_initial_rtt(&mut self, rtt_ms: f64) {
        if let Some(bps) = self.bwe.on_initial_rtt(rtt_ms) {
            self.stats.target_bitrate_bps = self.bwe.target_bps();
            self.events.push_back(HostEvent::TargetBitrate(bps));
        }
    }

    fn update_playout_delay(&mut self, now: Instant, rtt_ms: f64) {
        let rtt = if rtt_ms > 0.0 {
            rtt_ms
        } else {
            self.stats.rtt_ms
        };
        self.playout.update(
            &mut self.video,
            &path_state(&self.bwe),
            self.audio_pt.is_some(),
            rtt,
            now_us(now),
        );
    }

    fn path_impaired(&self, now_us: u64) -> bool {
        self.playout
            .impaired_within(&path_state(&self.bwe), now_us, 3_000_000)
    }

    /// A short, healthy path, where bursts are safe.
    fn clean_lan(&self, now_us: u64) -> bool {
        let base_rtt = if self.bwe.min_rtt_ms() > 0.0 {
            self.bwe.min_rtt_ms()
        } else {
            self.stats.rtt_ms
        };
        base_rtt < 15.0 && !self.path_impaired(now_us)
    }

    fn pacer_params(&self, now_us: u64) -> PacerParams {
        PacerParams::new(
            &self.bwe,
            self.clean_lan(now_us),
            self.playout.last_audio_send_us != 0,
        )
    }

    /// Asks the encoder for a keyframe, at most once per debounce interval.
    fn request_keyframe(&mut self, now_ms: u64) -> bool {
        let due = self.last_keyframe_request_ms == 0
            || now_ms.saturating_sub(self.last_keyframe_request_ms) >= KEYFRAME_DEBOUNCE_MS;
        if due {
            self.last_keyframe_request_ms = now_ms.max(1);
            self.events.push_back(HostEvent::KeyframeNeeded);
        }
        due
    }

    fn handle_rtcp(&mut self, packet: &[u8], now: Instant, wire: &mut dyn Wire) {
        let events = parse_compound(packet, self.ids.video_ssrc, unix_us(now), &mut self.fir);
        let now_us = now_us(now);
        let mut update_delay = false;
        if events.got_rr {
            self.stats.rtcp_rr_received += 1;
            if let Some(rtt) = events.rtt_ms.filter(|r| *r > 0.0) {
                self.stats.rtt_ms = rtt;
                self.bwe.on_rtt(rtt, now_us as i64);
                update_delay = true;
            }
        }
        self.stats.pli_count += u64::from(events.got_pli);
        self.stats.fir_count += u64::from(events.got_fir);
        self.stats.nack_count += u64::from(events.got_nack);
        let refresh = events.got_pli || events.got_fir;
        if refresh || (events.got_nack && events.nack_seqs.len() >= 4) {
            self.playout.last_impairment_us = now_us;
            update_delay = true;
        }

        if !events.nack_seqs.is_empty() {
            self.drain_audio(now, wire);
            self.retransmit(&events.nack_seqs, now, wire);
        }

        if let Some(feedback) = events.transport_cc.filter(|f| f.len() >= 20)
            && let Ok(notify) = self.bwe.on_twcc_feedback(feedback, now_us as i64)
        {
            self.stats.target_bitrate_bps = self.bwe.target_bps();
            if path_state(&self.bwe).actively_impaired() {
                self.playout.last_impairment_us = now_us;
                update_delay = true;
            }
            if let Some(bps) = notify {
                self.events.push_back(HostEvent::TargetBitrate(bps));
            }
        }

        if update_delay {
            self.update_playout_delay(now, self.stats.rtt_ms);
        }
        if refresh {
            self.request_keyframe(now_ms(now));
        }
    }

    fn retransmit(&mut self, seqs: &[u16], now: Instant, wire: &mut dyn Wire) {
        let Some(rtx_pt) = self.offer.video.rtx_pt else {
            return;
        };
        let Some(peer) = self.link.peer() else {
            return;
        };
        let now_us = now_us(now);
        let now_ms = now_ms(now);
        let params = self.pacer_params(now_us);
        self.bucket.refill(&params, now_us);

        let congested = self.bwe.in_overuse() || self.bwe.qdelay_ms() >= 40.0;
        let rtt = if self.stats.rtt_ms > 0.0 {
            self.stats.rtt_ms
        } else {
            20.0
        };
        let cooldown_ms = ((0.65 * rtt) as u64).clamp(10, 60);
        let low_rtt = self.stats.rtt_ms > 0.0 && self.stats.rtt_ms < 15.0;
        let (mut burst, mut max_packets) = match (low_rtt, congested) {
            (true, true) => (16384.0, 16),
            (true, false) => (24576.0, 24),
            (false, true) => (24576.0, 24),
            (false, false) => (40960.0, 40),
        };
        let audio_flowing = self.playout.last_audio_send_us != 0;
        if audio_flowing {
            burst = 4096.0;
            if self.rtx_allowance == 0 {
                return;
            }
            max_packets = self.rtx_allowance;
        }
        let min_tokens = -burst;

        let mut buf = [0u8; crate::rtp::SLAB_SLOT_SIZE];
        let mut sent_packets = 0u64;
        let mut sent_bytes = 0u64;
        let mut missing = false;
        for &seq in seqs {
            if self.bucket.tokens <= min_tokens || sent_packets >= max_packets {
                break;
            }
            let Some(entry) = self.history.get(seq, now_ms) else {
                missing = true;
                continue;
            };
            if entry.last_rtx_ms > 0 && now_ms.saturating_sub(entry.last_rtx_ms) < cooldown_ms {
                continue;
            }
            let twcc = entry
                .twcc_offset
                .filter(|&o| o >= 16 && o + 2 <= entry.header_len)
                .map(|offset| (offset, self.twcc_seq));
            let Some(len) = build_rtx_packet(
                &entry.packet,
                entry.header_len,
                rtx_pt,
                self.ids.rtx_ssrc,
                self.rtx_seq,
                twcc,
                &mut buf[..SLAB_MAX_PACKET],
            ) else {
                continue;
            };
            let Some(len) = self.link.protect_rtp(&mut buf, len) else {
                continue;
            };
            self.rtx_seq = self.rtx_seq.wrapping_add(1);
            if wire.send(peer, &buf[..len]).is_ok() {
                if let Some((_, twcc_seq)) = twcc {
                    self.twcc_seq = twcc_seq.wrapping_add(1);
                    self.bwe.on_packet_sent(twcc_seq, now_us as i64, len as u16);
                }
                self.bucket.tokens = (self.bucket.tokens - len as f64).max(min_tokens);
                entry.last_rtx_ms = now_ms;
                sent_packets += 1;
                sent_bytes += len as u64;
            }
        }

        if sent_packets > 0 {
            if audio_flowing {
                self.rtx_allowance = self.rtx_allowance.saturating_sub(sent_packets);
            }
            self.stats.retransmitted_packets_sent += sent_packets;
            self.stats.retransmitted_bytes_sent += sent_bytes;
            self.stats.packets_sent += sent_packets;
            self.stats.bytes_sent += sent_bytes;
        }
        if missing {
            self.request_keyframe(now_ms);
        }
    }

    fn drain_audio(&mut self, now: Instant, wire: &mut dyn Wire) {
        if self.playout.last_audio_send_us > 0 {
            self.update_playout_delay(now, self.stats.rtt_ms);
        }
        if self.audio_queue.is_empty() {
            return;
        }
        let (Some(peer), Some(pt)) = (self.link.peer(), self.audio_pt) else {
            self.audio_queue.clear();
            return;
        };
        self.audio.set_payload_type(pt);
        let now_ms = now_ms(now);
        let mut sent = 0;
        while let Some((opus, timestamp)) = self.audio_queue.pop_front() {
            let mut buf = [0u8; crate::rtp::SLAB_SLOT_SIZE];
            let mut sink = OnePacket {
                buf: &mut buf,
                len: 0,
            };
            if self
                .audio
                .packetize_audio(&opus, timestamp, now_ms, &mut sink)
                .is_err()
            {
                continue;
            }
            let len = sink.len;
            if let Some(len) = self.link.protect_rtp(&mut buf, len)
                && wire.send(peer, &buf[..len]).is_ok()
            {
                sent += 1;
                self.stats.audio_packets_sent += 1;
                self.stats.audio_bytes_sent += len as u64;
            }
        }
        if sent > 0 {
            self.playout.last_audio_send_us = now_us(now);
            self.update_playout_delay(now, self.stats.rtt_ms);
        }
    }

    fn send_reports(&mut self, now: Instant, wire: &mut dyn Wire) -> bool {
        let Some(peer) = self.link.peer() else {
            return false;
        };
        let unix_us = unix_us(now);
        let now_ms = now_ms(now);
        let mut sent = false;
        for (sender, clock_rate) in [(&self.video, VIDEO_CLOCK_HZ), (&self.audio, AUDIO_CLOCK_HZ)] {
            if sender.packets_sent() == 0 {
                continue;
            }
            let mut buf = [0u8; 128];
            let Some(len) = sender.build_sender_report(clock_rate, unix_us, now_ms, &mut buf)
            else {
                continue;
            };
            if let Some(len) = self.link.protect_rtcp(&mut buf, len)
                && wire.send(peer, &buf[..len]).is_ok()
            {
                self.stats.rtcp_sr_sent += 1;
                sent = true;
            }
        }
        sent
    }

    /// Sends queued video at the paced rate.
    fn drain_video(&mut self, now: Instant, wire: &mut dyn Wire) -> Backpressure {
        let Some(peer) = self.link.peer() else {
            self.slab.clear();
            self.front_protected = false;
            self.mid_frame = None;
            self.keyframe_owed = false;
            self.oversized_frame = false;
            return Backpressure::None;
        };
        let now_us = now_us(now);
        let now_ms = now_ms(now);
        let params = self.pacer_params(now_us);
        self.bucket.refill(&params, now_us);
        let overuse = self.bwe.in_overuse();
        if path_state(&self.bwe).actively_impaired() {
            self.playout.last_impairment_us = now_us;
        }
        let clean_lan = self.clean_lan(now_us);
        let audio_flowing = self.playout.last_audio_send_us != 0;

        let mut backpressure = Backpressure::None;
        let mut request_keyframe = false;
        let mut sent_packets = 0u64;
        let mut sent_bytes = 0u64;

        while let Some(slot) = self.slab.front_mut() {
            let len = usize::from(slot.len);
            let timestamp =
                u32::from_be_bytes([slot.data[4], slot.data[5], slot.data[6], slot.data[7]]);
            if self.bucket.tokens < 0.0 {
                if self.mid_frame.is_some_and(|ts| len < 12 || ts != timestamp) {
                    self.mid_frame = None;
                }
                // Between frames, give up on a queue that has grown stale.
                let stale_ms = if overuse { 180 } else { 250 };
                if self.mid_frame.is_none() && now_ms.saturating_sub(slot.enqueue_ms) > stale_ms {
                    let dropped = self.slab.used() as u64;
                    self.slab.clear();
                    self.front_protected = false;
                    self.slab.add_drops(dropped);
                    self.bucket.tokens = if clean_lan {
                        params.max_burst_bytes
                    } else {
                        0.0
                    };
                    self.keyframe_owed = true;
                    break;
                }
                // On a clean LAN a started frame is finished regardless.
                if !clean_lan || audio_flowing || self.mid_frame.is_none() {
                    backpressure = Backpressure::Paced(self.bucket.wait_us(&params));
                    break;
                }
            }

            if !self.front_protected {
                if !(12..=SLAB_MAX_PACKET).contains(&len) {
                    self.mid_frame = None;
                    self.slab.add_drops(1);
                    self.slab.pop_front();
                    continue;
                }
                let header_len = usize::from(slot.header_len);
                let twcc_offset = slot.transport_cc_offset.map(usize::from);
                self.history
                    .record(&slot.data[..len], header_len, twcc_offset, now_ms);
                let twcc = twcc_offset.filter(|&o| o >= 16 && o + 2 <= len);
                let twcc_seq = self.twcc_seq;
                if let Some(offset) = twcc {
                    slot.data[offset..offset + 2].copy_from_slice(&twcc_seq.to_be_bytes());
                }
                let Some(protected) = self.link.protect_rtp(&mut slot.data, len) else {
                    self.mid_frame = None;
                    self.slab.add_drops(1);
                    self.slab.pop_front();
                    continue;
                };
                self.front_twcc = twcc.map(|_| twcc_seq);
                if twcc.is_some() {
                    self.twcc_seq = twcc_seq.wrapping_add(1);
                }
                slot.len = protected as u16;
                self.front_protected = true;
            }

            let len = usize::from(slot.len);
            if audio_flowing && sent_bytes as usize + len > AUDIO_VIDEO_BURST_LIMIT {
                backpressure = Backpressure::Paced(50);
                break;
            }
            match wire.send(peer, &slot.data[..len]) {
                Ok(()) => {}
                Err(error @ (WireError::WouldBlock | WireError::NoBuffers)) => {
                    if self.socket_stalled_since_ms == 0 {
                        self.socket_stalled_since_ms = now_ms;
                    }
                    if now_ms.saturating_sub(self.socket_stalled_since_ms) > STALL_MS {
                        loop {
                            self.slab.pop_front();
                            self.front_protected = false;
                            self.slab.add_drops(1);
                            let stale = self
                                .slab
                                .front_mut()
                                .is_some_and(|s| now_ms.saturating_sub(s.enqueue_ms) > STALL_MS);
                            if !stale {
                                break;
                            }
                        }
                        self.socket_stalled_since_ms = 0;
                        self.mid_frame = None;
                        request_keyframe = true;
                        continue;
                    }
                    backpressure = if error == WireError::NoBuffers {
                        Backpressure::NoBuffers
                    } else {
                        Backpressure::SocketFull
                    };
                    break;
                }
                Err(WireError::Failed) => {
                    self.mid_frame = None;
                    self.slab.add_drops(1);
                    self.front_protected = false;
                    self.slab.pop_front();
                    continue;
                }
            }
            self.socket_stalled_since_ms = 0;
            if let Some(twcc_seq) = self.front_twcc {
                self.bwe.on_packet_sent(twcc_seq, now_us as i64, len as u16);
            }
            // SRTP leaves the RTP header readable; the marker ends a frame.
            self.mid_frame = (slot.data[1] & 0x80 == 0).then_some(timestamp);
            self.bucket.tokens = (self.bucket.tokens - len as f64).max(-params.max_debt_bytes);
            self.front_protected = false;
            sent_packets += 1;
            sent_bytes += len as u64;
            self.slab.pop_front();
        }

        self.stats.packets_sent += sent_packets;
        self.stats.bytes_sent += sent_bytes;

        if std::mem::take(&mut self.oversized_frame)
            && let Some(bps) = self.bwe.step_down(now_us as i64)
        {
            self.stats.target_bitrate_bps = bps;
            self.events.push_back(HostEvent::TargetBitrate(bps));
        }

        let recovering =
            !request_keyframe && self.keyframe_owed && self.slab.used() <= SLAB_SLOTS / 2;
        if request_keyframe || recovering {
            // A debounced request stays owed.
            self.keyframe_owed = !self.request_keyframe(now_ms);
        }
        backpressure
    }
}
