//! One viewer's media: capture, encode and send, and inject what comes back.
//! A port of the parts of TailRemote's `tr_host_media.c` that run per frame.
//!
//! [`MediaSession`] owns a negotiated [`HostSession`] and four kinds of
//! thread: the session driver's, one that captures and encodes, one that does
//! the same for sound, and one that injects input, so that neither a slow
//! encoder nor a slow compositor delays the network.

use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use goshview_input::Dispatcher;
use goshview_media::{
    BoxError, Codec, EncodedFrame, EncoderConfig, Frame, InputSink, ScreenCapture, VideoEncoder,
};
use goshview_proto::input::{CURSOR_SHAPES, HostMessage, INPUT_CHANNEL, ViewerMessage};
use goshview_rtc::VideoCodec;
use goshview_rtc::rtp::{NalFormat, VideoFrame};
use goshview_rtc::session::driver::{Driver, Socket};
use goshview_rtc::session::{HostEvent, HostSession, HostStats, SessionError, media_time_ns};

use crate::audio::AudioSender;
pub use crate::audio::MakeAudio;
use crate::fit::{CaptureLimits, fit_size};

const MIN_BITRATE_BPS: u32 = 300_000;
const FRAME_WAIT: Duration = Duration::from_millis(50);
const INPUT_IDLE: Duration = Duration::from_millis(100);
/// Consecutive encode failures after which the session is given up.
const MAX_ENCODE_FAILURES: u32 = 30;

/// An input device the pipeline can drive.
pub trait Injector: InputSink {
    /// Called now and then while no input arrives.
    fn idle(&mut self) {}
    /// Positions now refer to another display.
    fn set_display(&mut self, _display_id: &str) {}
}

/// Builds something on the thread that will use it.
pub type Make<T> = Box<dyn FnOnce() -> Result<T, BoxError> + Send>;
pub type MakeEncoder =
    Box<dyn FnMut(&EncoderConfig) -> Result<Box<dyn VideoEncoder>, BoxError> + Send>;
pub type MakeCapture =
    Box<dyn FnMut(&CaptureRequest) -> Result<Box<dyn ScreenCapture>, BoxError> + Send>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    pub display_id: String,
    pub fps: u32,
    pub show_cursor: bool,
}

/// Changes to a running stream. `None` leaves a setting alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamChange {
    pub fps: Option<u32>,
    pub max_bitrate_bps: Option<u32>,
    pub show_cursor: Option<bool>,
    /// The largest picture the viewer wants, `(0, 0)` for no bound.
    pub client_max: Option<(u32, u32)>,
}

/// Where a session's pictures and sound come from and its input goes.
pub struct Media {
    pub capture: MakeCapture,
    pub encoder: MakeEncoder,
    /// `None` if this host has no sound to send.
    pub audio: Option<MakeAudio>,
    /// `None` for a view-only session.
    pub input: Option<Make<Box<dyn Injector>>>,
}

#[derive(Debug, Clone)]
pub struct StreamSettings {
    /// The display the viewer asked for. The session ends if capture moves to
    /// another. Empty to accept whatever capture chooses.
    pub display_id: String,
    pub fps: u32,
    pub max_bitrate_bps: u32,
    /// Where the bitrate starts until congestion control has measured the path.
    pub initial_bitrate_bps: u32,
    pub limits: CaptureLimits,
    /// Largest picture the viewer wants; 0 for no bound.
    pub client_max: (u32, u32),
    /// Whether capture draws the pointer into the frames.
    pub show_cursor: bool,
    /// The negotiated `profile_idc` and constraint byte.
    pub h264_profile: (u8, u8),
    /// Whether to send sound from the start, if the offer allows it.
    pub audio: bool,
}

/// What a session tells its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionNotice {
    Connected,
    /// The viewer left or stopped answering. The session should be dropped.
    Disconnected,
    /// Congestion control lowered the bitrate by 5% or more.
    Congested,
    /// Capture or encoding cannot continue. The session should be dropped.
    Failed(String),
}

type Notify = Arc<dyn Fn(SessionNotice) + Send + Sync>;

/// What the video thread is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoStatus {
    pub width: u32,
    pub height: u32,
    pub frames_encoded: u64,
    pub backend: &'static str,
    /// Time spent in the encoder since the session started.
    pub encode_time: Duration,
    /// The bitrate the encoder is set to.
    pub bitrate_bps: u32,
    /// The latest capture or encode problem.
    pub error: Option<String>,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    connected: AtomicBool,
    keyframe_wanted: AtomicBool,
    settle_wanted: AtomicBool,
    /// The input channel opened, so the viewer can be told about the pointer.
    channel_opened: AtomicBool,
    /// 0 until congestion control has an opinion.
    target_bitrate_bps: AtomicU32,
    status: Mutex<VideoStatus>,
}

impl Shared {
    fn request_keyframe(&self) {
        self.keyframe_wanted.store(true, Ordering::Release);
        self.settle_wanted.store(true, Ordering::Release);
    }

    fn status(&self) -> MutexGuard<'_, VideoStatus> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

enum InputCommand {
    Apply(ViewerMessage),
    ReleaseAll,
    SetDisplay(String),
}

enum VideoCommand {
    Change(StreamChange),
    SwitchDisplay {
        display_id: String,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
}

/// How long a display switch may take to start capturing.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(10);

pub struct MediaSession {
    driver: Arc<Driver<HostSession>>,
    shared: Arc<Shared>,
    input: Option<mpsc::Sender<InputCommand>>,
    video: mpsc::Sender<VideoCommand>,
    threads: Vec<JoinHandle<()>>,
    audio: Option<AudioSender>,
}

impl MediaSession {
    /// Starts serving `session` on `socket`. `notify` is called from the
    /// session's threads, so it must not drop the `MediaSession` itself.
    pub fn start(
        session: HostSession,
        socket: Socket,
        settings: StreamSettings,
        media: Media,
        notify: impl Fn(SessionNotice) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let notify: Notify = Arc::new(notify);
        let shared = Arc::new(Shared::default());
        let mut threads = Vec::new();

        let input = match media.input {
            Some(make) => {
                let (commands, inbox) = mpsc::channel();
                threads.push(
                    thread::Builder::new()
                        .name("input".into())
                        .spawn(move || inject(make, inbox))?,
                );
                Some(commands)
            }
            None => None,
        };

        shared
            .target_bitrate_bps
            .store(settings.initial_bitrate_bps, Ordering::Release);
        let codec = match session.codec() {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::H265 => Codec::H265,
        };
        let events = EventHandler {
            shared: Arc::clone(&shared),
            input: input.clone(),
            notify: Arc::clone(&notify),
        };
        let send_audio = settings.audio && session.stats().audio_pt.is_some();
        let driver = Arc::new(Driver::spawn(session, socket, move |event| {
            events.handle(event);
        })?);

        let (commands, inbox) = mpsc::channel();
        let video = Video {
            driver: Arc::clone(&driver),
            shared: Arc::clone(&shared),
            settings,
            codec,
            cursor_shape: None,
            commands: inbox,
            input: input.clone(),
        };
        threads.push(thread::Builder::new().name("video".into()).spawn(move || {
            if let Err(error) = video.run(media.capture, media.encoder)
                && !video_stopped(&error)
            {
                notify(SessionNotice::Failed(error));
            }
        })?);

        let session = Self {
            driver,
            shared,
            input,
            video: commands,
            threads,
            audio: media.audio.map(AudioSender::new),
        };
        if send_audio && let Some(audio) = &session.audio {
            audio.start(&session.driver)?;
        }
        Ok(session)
    }

    /// Answers a new offer from the viewer, normally one that adds audio,
    /// without disturbing the picture. Sound is sent from then on if the offer
    /// asks for it, and stops if it does not.
    pub fn add_audio(&self, offer_sdp: &str, host_ips: &[IpAddr]) -> Result<String, String> {
        let (offer, ips) = (offer_sdp.to_owned(), host_ips.to_vec());
        let (answer, wanted) = self
            .driver
            .query(move |session| {
                let answer = session.renegotiate(&offer, &ips)?;
                Ok((answer, session.stats().audio_pt.is_some()))
            })
            .ok_or("The session has stopped")?
            .map_err(|error: SessionError| error.to_string())?;
        if let Some(audio) = &self.audio {
            if wanted {
                audio
                    .start(&self.driver)
                    .map_err(|error| format!("Audio did not start: {error}"))?;
            } else {
                audio.stop();
            }
        }
        Ok(answer)
    }

    /// Changes the running stream.
    pub fn change(&self, change: StreamChange) {
        if let Some(max) = change.max_bitrate_bps {
            self.driver
                .send(move |session, now, _| session.set_bitrate_limits(0, max, now));
        }
        let _ = self.video.send(VideoCommand::Change(change));
    }

    /// Shows another display. On failure the session stays on the current one.
    pub fn switch_display(&self, display_id: &str) -> Result<(), String> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.video
            .send(VideoCommand::SwitchDisplay {
                display_id: display_id.to_owned(),
                reply,
            })
            .map_err(|_| "Video has stopped".to_owned())?;
        answer
            .recv_timeout(SWITCH_TIMEOUT)
            .unwrap_or_else(|_| Err("Screen capture did not start".into()))
    }

    pub fn video_status(&self) -> VideoStatus {
        self.shared.status().clone()
    }

    pub fn network_stats(&self) -> Option<HostStats> {
        self.driver.query(|session| session.stats())
    }

    /// Sends a notification to the viewer. It is dropped if the data channel is
    /// not open.
    pub fn send_message(&self, message: &HostMessage) {
        send_message(&self.driver, message);
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        // Its thread holds the driver, which must be the only holder to stop.
        self.audio = None;
        if let Some(input) = self.input.take() {
            let _ = input.send(InputCommand::ReleaseAll);
        }
        // The input thread ends once the driver, which holds the other sender,
        // has been dropped with the last reference below.
        let mut threads = std::mem::take(&mut self.threads);
        if let Some(video) = threads.pop() {
            let _ = video.join();
        }
        if let Some(driver) = Arc::get_mut(&mut self.driver) {
            driver.stop();
        }
        for thread in threads {
            let _ = thread.join();
        }
    }
}

/// An empty error means the thread was asked to stop.
fn video_stopped(error: &str) -> bool {
    error.is_empty()
}

fn send_message(driver: &Driver<HostSession>, message: &HostMessage) {
    let Some(payload) = message.encode() else {
        return;
    };
    driver.send(move |session, _, _| {
        let _ = session.send_data(payload.binary, &payload.data);
    });
}

/// Runs on the session thread.
struct EventHandler {
    shared: Arc<Shared>,
    input: Option<mpsc::Sender<InputCommand>>,
    notify: Notify,
}

impl EventHandler {
    fn handle(&self, event: HostEvent) {
        match event {
            HostEvent::Connected => {
                self.shared.connected.store(true, Ordering::Release);
                self.shared.request_keyframe();
                (self.notify)(SessionNotice::Connected);
            }
            HostEvent::Disconnected => {
                self.shared.connected.store(false, Ordering::Release);
                self.command(InputCommand::ReleaseAll);
                (self.notify)(SessionNotice::Disconnected);
            }
            HostEvent::KeyframeNeeded => self.shared.request_keyframe(),
            HostEvent::TargetBitrate(bps) => {
                let before = self.shared.target_bitrate_bps.swap(bps, Ordering::AcqRel);
                if bps < before - before / 20 {
                    (self.notify)(SessionNotice::Congested);
                }
            }
            HostEvent::DataChannelOpen(label) => {
                if label == INPUT_CHANNEL {
                    self.shared.channel_opened.store(true, Ordering::Release);
                    self.shared.settle_wanted.store(true, Ordering::Release);
                }
            }
            HostEvent::Message { data, .. } => match ViewerMessage::decode(&data) {
                Some(ViewerMessage::RequestKeyframe) => self.shared.request_keyframe(),
                Some(ViewerMessage::VideoReady | ViewerMessage::SecureAttention) | None => {}
                Some(message) => self.command(InputCommand::Apply(message)),
            },
        }
    }

    fn command(&self, command: InputCommand) {
        if let Some(input) = &self.input {
            let _ = input.send(command);
        }
    }
}

fn inject(make: Make<Box<dyn Injector>>, inbox: mpsc::Receiver<InputCommand>) {
    let mut sink = match make() {
        Ok(sink) => sink,
        Err(error) => {
            eprintln!("goshview-host: input is unavailable: {error}");
            return;
        }
    };
    let mut dispatcher = Dispatcher::default();
    loop {
        match inbox.recv_timeout(INPUT_IDLE) {
            Ok(InputCommand::Apply(message)) => {
                dispatcher.apply(&message, &mut *sink);
            }
            Ok(InputCommand::ReleaseAll) => dispatcher.release_all(&mut *sink),
            Ok(InputCommand::SetDisplay(id)) => {
                dispatcher.release_all(&mut *sink);
                sink.set_display(&id);
            }
            Err(RecvTimeoutError::Timeout) => sink.idle(),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    dispatcher.release_all(&mut *sink);
}

/// The capture and encode thread's state.
struct Video {
    driver: Arc<Driver<HostSession>>,
    shared: Arc<Shared>,
    settings: StreamSettings,
    codec: Codec,
    cursor_shape: Option<u8>,
    commands: mpsc::Receiver<VideoCommand>,
    input: Option<mpsc::Sender<InputCommand>>,
}

struct Encoding {
    encoder: Box<dyn VideoEncoder>,
    /// What the encoder was made with, or last set to.
    config: EncoderConfig,
}

/// An encoded frame copied out of the encoder.
struct Picture {
    data: Vec<u8>,
    keyframe: bool,
    rtp_timestamp: u32,
}

impl Video {
    fn request(&self) -> CaptureRequest {
        CaptureRequest {
            display_id: self.settings.display_id.clone(),
            fps: self.settings.fps,
            show_cursor: self.settings.show_cursor,
        }
    }

    fn announce_cursor_mode(&mut self) {
        send_message(
            &self.driver,
            &HostMessage::CursorEmbedded {
                embedded: self.settings.show_cursor,
            },
        );
        self.cursor_shape = None;
    }

    fn apply(
        &mut self,
        command: VideoCommand,
        capture: &mut Box<dyn ScreenCapture>,
        make_capture: &mut MakeCapture,
    ) {
        match command {
            VideoCommand::Change(change) => {
                if let Some(fps) = change.fps {
                    self.settings.fps = fps;
                    capture.set_max_fps(fps);
                }
                if let Some(max) = change.max_bitrate_bps {
                    self.settings.max_bitrate_bps = max;
                }
                if let Some(show) = change.show_cursor {
                    self.settings.show_cursor = show;
                    capture.set_show_cursor(show);
                    self.announce_cursor_mode();
                }
                if let Some(max) = change.client_max {
                    self.settings.client_max = max;
                }
                // A still screen must be encoded again to show the change.
                self.shared.settle_wanted.store(true, Ordering::Release);
            }
            VideoCommand::SwitchDisplay { display_id, reply } => {
                let request = CaptureRequest {
                    display_id: display_id.clone(),
                    ..self.request()
                };
                let result = match make_capture(&request) {
                    Ok(next) => {
                        *capture = next;
                        self.settings.display_id = display_id.clone();
                        if let Some(input) = &self.input {
                            let _ = input.send(InputCommand::SetDisplay(display_id));
                        }
                        self.shared.request_keyframe();
                        Ok(())
                    }
                    Err(error) => Err(format!("Screen capture failed to start: {error}")),
                };
                let _ = reply.send(result);
            }
        }
    }

    /// Returns when told to stop, or with the reason it cannot go on.
    fn run(
        mut self,
        mut make_capture: MakeCapture,
        mut make_encoder: MakeEncoder,
    ) -> Result<(), String> {
        let mut capture = make_capture(&self.request())
            .map_err(|error| format!("Screen capture failed to start: {error}"))?;
        let mut encoding = None;
        let mut failures = 0;
        while !self.shared.stop.load(Ordering::Acquire) {
            while let Ok(command) = self.commands.try_recv() {
                self.apply(command, &mut capture, &mut make_capture);
            }
            if self.shared.channel_opened.swap(false, Ordering::AcqRel) {
                self.announce_cursor_mode();
            }
            if self.shared.settle_wanted.swap(false, Ordering::AcqRel) {
                capture.request_settle();
            }
            let outcome = match capture.next_frame(FRAME_WAIT) {
                Ok(Some(frame)) => self.encode(&frame, &mut encoding, &mut make_encoder),
                Ok(None) => continue,
                Err(error) => return Err(format!("Screen capture stopped: {error}")),
            };
            // Capture falls back to another display when one disappears, and
            // the viewer must not be shown a screen it did not ask for.
            let wanted = &self.settings.display_id;
            if !wanted.is_empty() && capture.display_id() != *wanted {
                return Err("The shared display is no longer available".into());
            }
            match outcome {
                Ok(picture) => {
                    failures = 0;
                    if let Some(picture) = picture {
                        self.send(picture);
                    }
                }
                Err(error) => {
                    failures += 1;
                    self.shared.status().error = Some(error.to_string());
                    // Start again from a clean encoder.
                    encoding = None;
                    if failures >= MAX_ENCODE_FAILURES {
                        return Err(format!("Video encoding failed: {error}"));
                    }
                }
            }
        }
        Err(String::new())
    }

    fn bitrate(&self) -> u32 {
        let cap = self.settings.max_bitrate_bps.max(MIN_BITRATE_BPS);
        match self.shared.target_bitrate_bps.load(Ordering::Acquire) {
            0 => cap,
            target => target.clamp(MIN_BITRATE_BPS, cap),
        }
    }

    fn encode(
        &mut self,
        frame: &Frame<'_>,
        encoding: &mut Option<Encoding>,
        make_encoder: &mut MakeEncoder,
    ) -> Result<Option<Picture>, BoxError> {
        self.announce_cursor(frame.cursor_shape);
        if frame.width == 0 || frame.height == 0 {
            return Ok(None);
        }
        let settings = &self.settings;
        let (width, height) = fit_size(
            frame.width,
            frame.height,
            settings.fps,
            &settings.limits,
            settings.client_max,
        );
        let wanted = EncoderConfig {
            codec: self.codec,
            width,
            height,
            fps: settings.fps,
            bitrate_bps: self.bitrate(),
            h264_profile_idc: settings.h264_profile.0,
            h264_profile_iop: settings.h264_profile.1,
            hdr: false,
        };
        // Keep the encoder across bitrate changes and modest frame-rate steps
        // (within a 2x factor, matching the viewer's `Pace`) so adaptive
        // pacing does not tear down the encoder and force keyframe bursts.
        let reusable = encoding.take().filter(|current| {
            let fps_compatible = wanted.fps.saturating_mul(2) >= current.config.fps
                && wanted.fps <= current.config.fps.saturating_mul(2);
            fps_compatible
                && current.config
                    == EncoderConfig {
                        bitrate_bps: current.config.bitrate_bps,
                        fps: current.config.fps,
                        ..wanted
                    }
        });
        let current = match reusable {
            Some(mut current) => {
                if current.config.bitrate_bps != wanted.bitrate_bps {
                    current.encoder.set_bitrate(wanted.bitrate_bps)?;
                    current.config.bitrate_bps = wanted.bitrate_bps;
                }
                encoding.insert(current)
            }
            None => {
                let encoder = make_encoder(&wanted)?;
                self.shared.keyframe_wanted.store(true, Ordering::Release);
                encoding.insert(Encoding {
                    encoder,
                    config: wanted,
                })
            }
        };
        let encoder = &mut current.encoder;
        let started = Instant::now();
        {
            let mut status = self.shared.status();
            (status.width, status.height) = (width, height);
            status.backend = encoder.backend_name();
            status.bitrate_bps = wanted.bitrate_bps;
        }
        if !self.shared.connected.load(Ordering::Acquire) {
            return Ok(None);
        }
        let force = self.shared.keyframe_wanted.swap(false, Ordering::AcqRel);
        let encoded = match encoder.encode(frame, force) {
            Ok(encoded) => encoded,
            Err(error) => {
                if force {
                    self.shared.keyframe_wanted.store(true, Ordering::Release);
                }
                return Err(error);
            }
        };
        self.shared.status().encode_time += started.elapsed();
        let Some(EncodedFrame { data, keyframe }) = encoded else {
            return Ok(None);
        };
        Ok(Some(Picture {
            data: data.to_vec(),
            keyframe,
            rtp_timestamp: (u128::from(media_time_ns(frame.captured)) * 9 / 100_000) as u32,
        }))
    }

    fn announce_cursor(&mut self, shape: Option<u8>) {
        let Some(shape) = shape.filter(|s| self.cursor_shape != Some(*s)) else {
            return;
        };
        if let Some(name) = CURSOR_SHAPES.get(usize::from(shape)) {
            self.cursor_shape = Some(shape);
            send_message(
                &self.driver,
                &HostMessage::CursorShape {
                    cursor: (*name).to_owned(),
                },
            );
        }
    }

    fn send(&self, picture: Picture) {
        let codec = match self.codec {
            Codec::H264 => VideoCodec::H264,
            Codec::H265 => VideoCodec::H265,
        };
        let shared = Arc::clone(&self.shared);
        self.driver.send(move |session, now, _| {
            let frame = VideoFrame {
                codec,
                data: &picture.data,
                format: NalFormat::AnnexB,
                rtp_timestamp: picture.rtp_timestamp,
                keyframe: picture.keyframe,
                ..VideoFrame::default()
            };
            // A full queue makes the session ask for a keyframe by itself.
            if session
                .send_video(&frame, now)
                .is_ok_and(|packets| packets > 0)
            {
                shared.status().frames_encoded += 1;
            }
        });
    }
}
