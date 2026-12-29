//! The receiving peer. TailRemote left this side to the browser.
//!
//! [`ViewerSession::new`] produces an offer. Pass the host's answer to
//! [`handle_answer`](ViewerSession::handle_answer), then feed in datagrams,
//! call [`pump`](ViewerSession::pump) and drain
//! [`poll_event`](ViewerSession::poll_event). A session offered without audio
//! can add it later with [`offer_audio`](ViewerSession::offer_audio).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Instant;

use super::clock::{instant_at, now_us};
use super::data::{DataChannel, DataEvent, Delivery, peer_limit};
use super::link::{Agent, Link, LinkEvent, Media, random_u32};
use super::{SessionError, Wire};
use crate::VideoCodec;
use crate::bwe::TwccFeedbackGenerator;
use crate::dtls::{Identity, Role};
use crate::rtp::rtcp::{self, ReportBlock, build_nack, build_pli, build_receiver_report};
use crate::rtp::{
    AccessUnit, JitterBuffer, JitterConfig, ReceptionStats, RtpPacket, VideoReceiver,
    VideoReceiverConfig,
};
use crate::sdp::{Answer, OfferCodec, OfferParams, Setup, create_offer};

/// The labels of the data channels, as the web viewer named them.
pub const INPUT_CHANNEL: &str = "input";
pub const MOUSE_CHANNEL: &str = "mouse";

const REPORT_INTERVAL_US: u64 = 250_000;
const IDLE_WAIT_US: u64 = 10_000;
const RTCP_BUF: usize = 1500;

#[derive(Debug, Clone)]
pub struct ViewerConfig {
    /// Codecs this machine can decode, most preferred first.
    pub codecs: Vec<OfferCodec>,
    /// Whether to ask for audio.
    pub audio: bool,
    pub tailscale_only: bool,
}

impl Default for ViewerConfig {
    fn default() -> Self {
        Self {
            codecs: vec![OfferCodec::H264_HIGH],
            audio: true,
            tailscale_only: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerEvent {
    Connected,
    Disconnected,
    /// A complete Annex B access unit, ready to decode.
    Video(AccessUnit),
    Audio {
        opus: Vec<u8>,
        rtp_timestamp: u32,
        /// Packets before this one never arrived; the decoder should conceal.
        after_loss: bool,
    },
    DataChannelOpen(String),
    Message {
        binary: bool,
        data: Vec<u8>,
    },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ViewerStats {
    pub connected: bool,
    pub codec: VideoCodec,
    pub rtt_ms: f64,
    pub video_packets: u64,
    pub video_bytes: u64,
    pub video_frames: u64,
    pub retransmissions: u64,
    pub nacked: u64,
    pub keyframe_requests: u64,
    pub audio_packets: u64,
}

struct AudioStream {
    pt: u8,
    ssrc: Option<u32>,
    jitter: JitterBuffer,
    reception: ReceptionStats,
    next_seq: Option<u16>,
}

struct VideoStream {
    codec: VideoCodec,
    pt: u8,
    rtx_pt: Option<u8>,
    twcc_ext_id: Option<u8>,
    receiver: VideoReceiver,
}

pub struct ViewerSession {
    link: Link,
    /// The SSRC our RTCP is sent from.
    ssrc: u32,
    audio_wanted: bool,
    /// What a later offer is written from.
    codecs: Vec<OfferCodec>,
    candidates: Vec<SocketAddr>,
    session_version: u32,
    /// A later offer is waiting for its answer.
    reoffered: bool,
    video: Option<VideoStream>,
    audio: Option<AudioStream>,
    twcc: TwccFeedbackGenerator,
    data: Option<DataChannel>,
    mouse_stream: Option<u16>,
    rtt_ms: f64,
    last_report_us: u64,
    events: VecDeque<ViewerEvent>,
}

/// The stream an answer says audio will arrive on, if any.
fn audio_stream(answer: &Answer) -> Option<AudioStream> {
    answer.audio.as_ref().map(|audio| AudioStream {
        pt: audio.pt,
        ssrc: audio.ssrc,
        jitter: JitterBuffer::new(JitterConfig::audio()),
        reception: ReceptionStats::new(48_000),
        next_seq: None,
    })
}

impl ViewerSession {
    /// Creates the offer to send to the host. `candidates` are the local
    /// addresses, with the session's UDP port, that the host may reach.
    pub fn new(
        config: &ViewerConfig,
        candidates: &[SocketAddr],
    ) -> Result<(Self, String), SessionError> {
        let identity = Identity::generate()?;
        let link = Link::new(Agent::Controlling, identity, config.tailscale_only);
        let ssrc = random_u32().max(1);
        let session = Self {
            link,
            ssrc,
            audio_wanted: config.audio,
            codecs: config.codecs.clone(),
            candidates: candidates.to_vec(),
            session_version: 2,
            reoffered: false,
            video: None,
            audio: None,
            twcc: TwccFeedbackGenerator::new(ssrc, 0),
            data: None,
            mouse_stream: None,
            rtt_ms: 0.0,
            last_report_us: 0,
            events: VecDeque::new(),
        };
        let offer = session.offer()?;
        Ok((session, offer))
    }

    fn offer(&self) -> Result<String, SessionError> {
        Ok(create_offer(&OfferParams {
            ice_ufrag: &self.link.local_ufrag,
            ice_pwd: &self.link.local_pwd,
            fingerprint: self.link.fingerprint(),
            candidates: &self.candidates,
            video_codecs: &self.codecs,
            audio: self.audio_wanted,
            session_version: self.session_version,
        })?)
    }

    /// Writes a new offer that asks for audio, for a session set up without it.
    /// Send it to the host and pass the answer to
    /// [`handle_answer`](Self::handle_answer). Video and the data channels
    /// carry on meanwhile. The first answer must have been applied.
    pub fn offer_audio(&mut self) -> Result<String, SessionError> {
        if self.video.is_none() {
            return Err(SessionError::NotConnected);
        }
        self.audio_wanted = true;
        self.session_version += 1;
        let offer = self.offer()?;
        self.reoffered = true;
        Ok(offer)
    }

    /// Takes up the audio of the answer to a later offer.
    fn handle_reanswer(&mut self, answer_sdp: &str) -> Result<(), SessionError> {
        if !self.reoffered {
            return Err(SessionError::AlreadyNegotiated);
        }
        let answer = Answer::parse(answer_sdp)?;
        self.reoffered = false;
        if self.audio.is_none() {
            self.audio = audio_stream(&answer);
        }
        Ok(())
    }

    /// Applies the host's answer, and on the first one starts connecting.
    pub fn handle_answer(&mut self, answer_sdp: &str) -> Result<(), SessionError> {
        if self.video.is_some() {
            return self.handle_reanswer(answer_sdp);
        }
        let answer = Answer::parse(answer_sdp)?;
        // We offer actpass: a passive host leaves the client role to us.
        let dtls_role = if answer.setup == Setup::Active {
            Role::Server
        } else {
            Role::Client
        };
        self.link.set_remote(
            &answer.ice_ufrag,
            &answer.ice_pwd,
            &answer.fingerprint,
            &answer.candidates,
            dtls_role,
        );

        let video = &answer.video;
        let mut config = VideoReceiverConfig::new(video.codec, video.pt);
        config.ssrc = video.ssrc;
        config.rtx_payload_type = video.rtx_pt;
        config.rtx_ssrc = video.rtx_ssrc;
        config.playout_delay_ext_id = video.playout_delay_ext_id;
        self.twcc.set_media_ssrc(video.ssrc.unwrap_or(0));
        self.video = Some(VideoStream {
            codec: video.codec,
            pt: video.pt,
            rtx_pt: video.rtx_pt,
            twcc_ext_id: video.twcc_ext_id,
            receiver: VideoReceiver::new(config),
        });
        self.audio = audio_stream(&answer).filter(|_| self.audio_wanted);
        self.data = answer.data_channel.as_ref().map(|dc| {
            DataChannel::new(
                dtls_role == Role::Client,
                dc.sctp_port,
                peer_limit(dc.max_message_size),
            )
        });
        Ok(())
    }

    pub fn is_connected(&self) -> bool {
        self.link.is_connected()
    }

    pub fn stats(&self) -> ViewerStats {
        let mut stats = ViewerStats {
            connected: self.link.is_connected(),
            rtt_ms: self.rtt_ms,
            ..ViewerStats::default()
        };
        if let Some(video) = &self.video {
            let received = video.receiver.stats();
            stats.codec = video.codec;
            stats.video_packets = received.packets;
            stats.video_bytes = received.payload_bytes;
            stats.video_frames = received.frames;
            stats.retransmissions = received.retransmissions;
            stats.nacked = received.nacked;
            stats.keyframe_requests = received.keyframe_requests;
        }
        if let Some(audio) = &self.audio {
            stats.audio_packets = audio.reception.packets_received();
        }
        stats
    }

    pub fn poll_event(&mut self) -> Option<ViewerEvent> {
        self.events.pop_front()
    }

    /// Asks the host for a fresh keyframe, for example after a decoder error.
    pub fn request_keyframe(&mut self) {
        if let Some(video) = &mut self.video {
            video.receiver.request_keyframe();
        }
    }

    /// Queues a reliable, ordered data channel message.
    pub fn send_data(&mut self, binary: bool, data: &[u8]) -> Result<(), SessionError> {
        let Some(channel) = &mut self.data else {
            return Err(SessionError::NoDataChannel);
        };
        if !self.link.is_connected() {
            return Err(SessionError::NotConnected);
        }
        channel.send(binary, data)
    }

    /// Queues pointer motion: sent once, in no particular order.
    /// [`SessionError::Backlogged`] means the previous move has not left yet, so
    /// combine this one with the next.
    pub fn send_mouse(&mut self, data: &[u8]) -> Result<(), SessionError> {
        if !self.link.is_connected() {
            return Err(SessionError::NotConnected);
        }
        match (&mut self.data, self.mouse_stream) {
            (Some(channel), Some(stream)) => channel.send_latest(stream, data),
            _ => Err(SessionError::NoDataChannel),
        }
    }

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
        match self.link.handle_datagram(now, from, datagram, wire) {
            Some(Media::Rtp(packet)) => self.handle_rtp(packet, now_us(now)),
            Some(Media::Rtcp(packet)) => self.handle_rtcp(packet, now_us(now)),
            None => {}
        }
        self.handle_link_events(now, wire);
    }

    /// Does everything that is due and returns when to call again at the
    /// latest.
    pub fn pump(&mut self, now: Instant, wire: &mut dyn Wire) -> Instant {
        self.link.handle_timeout(now, wire);
        self.handle_link_events(now, wire);
        if self.link.is_connected()
            && let Some(channel) = &mut self.data
        {
            channel.handle_timeout(now);
        }
        self.pump_data(now, wire);
        self.send_feedback(now, wire);
        self.drain_media();

        let now_us = now_us(now);
        let mut at = instant_at(now_us + IDLE_WAIT_US);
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
                        channel.open(INPUT_CHANNEL, Delivery::Reliable);
                        self.mouse_stream = channel.open(MOUSE_CHANNEL, Delivery::Latest);
                    }
                    // The host may have sent its only keyframe before we could
                    // decrypt it.
                    self.request_keyframe();
                    self.events.push_back(ViewerEvent::Connected);
                }
                LinkEvent::Disconnected => self.events.push_back(ViewerEvent::Disconnected),
                LinkEvent::Data(data) => {
                    if let Some(channel) = &mut self.data {
                        channel.handle_packet(now, &data);
                    }
                }
                LinkEvent::Rtt(rtt_ms) => {
                    self.rtt_ms = rtt_ms;
                    if rtt_ms > 0.0
                        && let Some(video) = &mut self.video
                    {
                        video.receiver.set_rtt_us((rtt_ms * 1000.0) as u64);
                    }
                }
            }
        }
        self.pump_data(now, wire);
    }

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
                DataEvent::Open(label) => ViewerEvent::DataChannelOpen(label),
                DataEvent::Message { binary, data } => ViewerEvent::Message { binary, data },
            });
        }
    }

    fn handle_rtp(&mut self, packet: &[u8], now_us: u64) {
        let Some(packet) = RtpPacket::parse(packet) else {
            return;
        };
        if let Some(video) = &mut self.video {
            // Every video packet, repeats included, counts toward congestion
            // feedback.
            let is_video =
                packet.payload_type == video.pt || Some(packet.payload_type) == video.rtx_pt;
            if is_video {
                if let Some(id) = video.twcc_ext_id
                    && let Some(seq) = packet.transport_sequence_number(id)
                {
                    self.twcc.on_packet_received(seq, now_us as i64);
                }
                video.receiver.handle_rtp(&packet, now_us);
                return;
            }
        }
        if let Some(audio) = &mut self.audio
            && packet.payload_type == audio.pt
            && audio.ssrc.is_none_or(|ssrc| ssrc == packet.ssrc)
        {
            audio.ssrc = Some(packet.ssrc);
            audio
                .reception
                .on_packet(packet.seq, packet.timestamp, now_us);
            audio.jitter.insert(
                packet.seq,
                packet.timestamp,
                packet.marker,
                packet.payload,
                false,
                now_us,
            );
        }
    }

    fn handle_rtcp(&mut self, packet: &[u8], now_us: u64) {
        for report in rtcp::sender_reports(packet) {
            if let Some(video) = &mut self.video
                && video.receiver.ssrc() == Some(report.ssrc)
            {
                video.receiver.handle_sender_report(&report, now_us);
            } else if let Some(audio) = &mut self.audio
                && audio.ssrc == Some(report.ssrc)
            {
                audio.reception.on_sender_report(&report, now_us);
            }
        }
    }

    /// Moves reassembled frames and in-order audio to the event queue.
    fn drain_media(&mut self) {
        if let Some(video) = &mut self.video {
            while let Some(frame) = video.receiver.next_frame() {
                self.events.push_back(ViewerEvent::Video(frame));
            }
        }
        if let Some(audio) = &mut self.audio {
            while let Some(packet) = audio.jitter.pop() {
                let after_loss = audio.next_seq.is_some_and(|next| next != packet.seq);
                audio.next_seq = Some(packet.seq.wrapping_add(1));
                self.events.push_back(ViewerEvent::Audio {
                    opus: packet.payload.to_vec(),
                    rtp_timestamp: packet.timestamp,
                    after_loss,
                });
            }
        }
    }

    /// Sends loss reports, retransmission and keyframe requests and congestion
    /// feedback.
    fn send_feedback(&mut self, now: Instant, wire: &mut dyn Wire) {
        let now_us = now_us(now);
        // Runs before the connectivity guard so gaps age out even when offline.
        let feedback = self.video.as_mut().map(|v| v.receiver.poll(now_us));
        if let Some(audio) = &mut self.audio {
            // The host keeps no audio history, so audio is never NACKed.
            audio.jitter.poll(now_us);
        }
        let Some(peer) = self.link.peer() else {
            return;
        };
        let (nacks, keyframe) = feedback
            .map(|f| (f.nacks, f.request_keyframe))
            .unwrap_or_default();
        let report_due = now_us.saturating_sub(self.last_report_us) >= REPORT_INTERVAL_US;

        if report_due || !nacks.is_empty() || keyframe {
            let mut blocks: Vec<ReportBlock> = Vec::new();
            if report_due {
                self.last_report_us = now_us;
                if let Some(video) = &mut self.video {
                    blocks.extend(video.receiver.report_block(now_us));
                }
                if let Some(audio) = &mut self.audio
                    && let Some(ssrc) = audio.ssrc
                {
                    blocks.extend(audio.reception.report_block(ssrc, now_us));
                }
            }
            // A compound RTCP packet starts with a report, even an empty one.
            let mut buf = [0u8; RTCP_BUF];
            let mut len = build_receiver_report(self.ssrc, &blocks, &mut buf).unwrap_or(0);
            if let Some(media_ssrc) = self.video.as_ref().and_then(|v| v.receiver.ssrc()) {
                if !nacks.is_empty() {
                    len += build_nack(self.ssrc, media_ssrc, &nacks, &mut buf[len..]).unwrap_or(0);
                }
                if keyframe {
                    len += build_pli(self.ssrc, media_ssrc, &mut buf[len..]).unwrap_or(0);
                }
            }
            if let Some(len) = self.link.protect_rtcp(&mut buf, len) {
                let _ = wire.send(peer, &buf[..len]);
            }
        }

        // The host reads one congestion report per packet.
        for message in self.twcc.poll(now_us as i64) {
            let mut buf = [0u8; RTCP_BUF];
            let len = message.len();
            if len > buf.len() {
                continue;
            }
            buf[..len].copy_from_slice(&message);
            if let Some(len) = self.link.protect_rtcp(&mut buf, len) {
                let _ = wire.send(peer, &buf[..len]);
            }
        }
    }
}
