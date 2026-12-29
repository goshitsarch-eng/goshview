//! What the signaling server asks of this host: sessions, and through a
//! [`Desktop`] the parts that differ between systems.

use std::io::Read;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard};
use std::time::Instant;

use goshview_proto::api;
use goshview_proto::input::{ClipboardFile, HostMessage};
use goshview_rtc::VideoCodec;
use goshview_rtc::sdp::CodecPreference;
use goshview_rtc::session::driver::Socket;
use goshview_rtc::session::{HostConfig, HostSession};
use goshview_server::backend::{
    ClipboardWrite, Codec, DisplaySwitch, Download, Negotiated, Offer, SessionInfo, SessionState,
    StreamUpdate, Upload, VirtualDisplaySize,
};
use goshview_server::{Backend, CloseReason, Error, ServerHandle, Session};

use crate::files::Files;
use crate::fit::{EncoderSizes, h264_limits, hevc_limits};
use crate::pipeline::{Media, MediaSession, SessionNotice, StreamChange, StreamSettings};

const MIN_BITRATE_BPS: u32 = 300_000;
const MTU: u16 = 1200;

/// The system being shared.
pub trait Desktop: Send + Sync + 'static {
    fn status(&self) -> api::DesktopStatus;

    /// The displays that can be captured.
    fn displays(&self) -> Vec<api::Display>;

    /// Capture, encoding, sound and input for a session starting on
    /// `display_id`.
    fn media(&self, display_id: &str) -> Media;

    /// The pictures this host's encoder takes for `codec`, if it has bounds
    /// of its own. Sessions keep within them.
    fn encoder_sizes(&self, codec: VideoCodec) -> Option<EncoderSizes> {
        let _ = codec;
        None
    }

    /// Whether an encoder for `codec` would start just now. A GPU runs only
    /// so many at once, and nothing but the GPU encodes H.265: a session
    /// that agreed on it with none to be had would show no picture at all.
    fn encoder_free(&self, codec: VideoCodec) -> bool {
        let _ = codec;
        true
    }

    fn create_virtual_display(&self, size: VirtualDisplaySize) -> Result<api::Display, Error> {
        let _ = size;
        Err(Error::not_supported())
    }

    fn remove_virtual_display(&self, id: &str) -> Result<(), Error> {
        let _ = id;
        Err(Error::not_found("Virtual display not found."))
    }

    fn clipboard_text(&self) -> Result<String, Error> {
        Err(Error::not_supported())
    }

    /// The files on the clipboard, when files are what it holds.
    fn clipboard_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    fn set_clipboard(&self, write: ClipboardWrite) -> Result<api::ClipboardResponse, Error> {
        let _ = write;
        Err(Error::not_supported())
    }
}

pub struct HostBackend<D> {
    desktop: D,
    /// Where viewers' files go, and which are offered to them.
    files: Files,
    /// Send media to any address, not only to Tailscale's.
    allow_local: bool,
    /// Set once the server is running.
    server: Arc<OnceLock<ServerHandle>>,
}

impl<D: Desktop> HostBackend<D> {
    pub fn new(desktop: D, allow_local: bool) -> Self {
        Self {
            desktop,
            files: Files::for_user(),
            allow_local,
            server: Arc::default(),
        }
    }

    /// Keeps viewers' files somewhere other than the user's own folders.
    pub fn with_files(mut self, files: Files) -> Self {
        self.files = files;
        self
    }

    /// Lets sessions report back to the server, so that it can slow file
    /// transfers when the network is congested.
    pub fn attach(&self, server: ServerHandle) {
        let _ = self.server.set(server);
    }

    fn prepare(&self, offer: &Offer) -> Result<(String, Prepared), Error> {
        let status = self.desktop.status();
        let can_encode = |name: &str| status.codecs.iter().any(|c| c == name);
        let socket = Socket::bind().map_err(no_port)?;
        let port = socket.port().map_err(no_port)?;
        let config = HostConfig {
            max_bitrate_bps: offer.max_bitrate_bps,
            min_bitrate_bps: MIN_BITRATE_BPS,
            mtu: MTU,
            tailscale_only: !offer.direct && !self.allow_local,
            preferred_codec: preference(offer.codec, can_encode("H265"), || {
                self.desktop.encoder_free(VideoCodec::H265)
            }),
        };
        let (session, answer) = HostSession::new(
            &config,
            &offer.sdp,
            port,
            &offer.host_addresses,
            Instant::now(),
        )
        .map_err(|error| Error::negotiation(error.to_string()))?;

        let negotiated = session.stats();
        let limits = match negotiated.codec {
            VideoCodec::H264 if can_encode("H264") => {
                h264_limits(&negotiated.h264_profile_level_id)
            }
            VideoCodec::H265 if can_encode("H265") => {
                hevc_limits(&negotiated.fmtp, offer.hevc_level.unwrap_or(0))
            }
            _ => return Err(Error::negotiation("no codec both sides support")),
        };
        // The encoder may take less than the viewer's decoder does.
        let limits = match self.desktop.encoder_sizes(negotiated.codec) {
            Some(sizes) => limits.within(&sizes),
            None => limits,
        };
        let settings = StreamSettings {
            display_id: offer.display.id.clone(),
            fps: offer.fps,
            max_bitrate_bps: offer.max_bitrate_bps,
            initial_bitrate_bps: offer.initial_bitrate_bps,
            limits,
            client_max: offer.max_size.unwrap_or_default(),
            show_cursor: offer.show_cursor,
            h264_profile: h264_profile(&negotiated.h264_profile_level_id),
            audio: offer.audio,
        };
        Ok((
            answer,
            Prepared {
                session,
                socket,
                settings,
                media: self.desktop.media(&offer.display.id),
            },
        ))
    }
}

/// What to settle on with a viewer that would like `wanted`. H.265 only if
/// this host encodes it at all and has an encoder to spare for it now, which
/// is found out last: it means starting one.
fn preference(wanted: Codec, encodes_h265: bool, free: impl FnOnce() -> bool) -> CodecPreference {
    match wanted {
        Codec::H265 if encodes_h265 && free() => CodecPreference::H265,
        _ => CodecPreference::H264,
    }
}

fn no_port(error: std::io::Error) -> Error {
    Error::internal("Could not open a port for media.").with_detail(error.to_string())
}

/// `profile_idc` and the constraint byte of a `profile-level-id`, or High.
fn h264_profile(profile_level_id: &str) -> (u8, u8) {
    let byte = |at: usize| {
        profile_level_id
            .get(at..at + 2)
            .and_then(|hex| u8::from_str_radix(hex, 16).ok())
    };
    match (byte(0), byte(2)) {
        (Some(idc), Some(iop)) => (idc, iop),
        _ => (100, 0),
    }
}

impl<D: Desktop> Backend for HostBackend<D> {
    fn desktop_status(&self) -> api::DesktopStatus {
        self.desktop.status()
    }

    fn displays(&self) -> Vec<api::Display> {
        self.desktop.displays()
    }

    fn negotiate(&self, offer: Offer) -> Result<Negotiated, Error> {
        let (answer_sdp, prepared) = self.prepare(&offer)?;
        Ok(Negotiated {
            answer_sdp,
            session: Box::new(ViewerHandle {
                max_bitrate_bps: AtomicU32::new(prepared.settings.max_bitrate_bps),
                fps: AtomicU32::new(prepared.settings.fps),
                prepared: Mutex::new(Some(prepared)),
                live: RwLock::default(),
                host_addresses: offer.host_addresses,
                state: Arc::new(Mutex::new(SessionState::Connecting)),
                server: Arc::clone(&self.server),
            }),
        })
    }

    fn create_virtual_display(&self, size: VirtualDisplaySize) -> Result<api::Display, Error> {
        self.desktop.create_virtual_display(size)
    }

    fn remove_virtual_display(&self, id: &str) -> Result<(), Error> {
        self.desktop.remove_virtual_display(id)
    }

    fn clipboard_text(&self) -> Result<String, Error> {
        self.desktop.clipboard_text()
    }

    fn clipboard_files(&self) -> Vec<ClipboardFile> {
        let paths = self.desktop.clipboard_paths();
        self.files.offer(&paths, goshview_server::token::download)
    }

    fn set_clipboard(&self, write: ClipboardWrite) -> Result<api::ClipboardResponse, Error> {
        self.desktop.set_clipboard(write)
    }

    /// Wherever on the screen files are dropped, they go to Downloads.
    fn drop_target(
        &self,
        _x: f64,
        _y: f64,
        _display: Option<&str>,
    ) -> Result<api::DropTarget, Error> {
        Ok(api::DropTarget {
            kind: "downloads".to_owned(),
            label: "Downloads".to_owned(),
            paste_shortcut: "Ctrl+V".to_owned(),
            ..api::DropTarget::default()
        })
    }

    fn upload(&self, upload: Upload, body: &mut dyn Read) -> Result<api::UploadResult, Error> {
        self.files.store(&upload, body)
    }

    fn download(&self, token: &str) -> Result<Download, Error> {
        self.files.open(token)
    }
}

/// A negotiated session that the server has not started yet.
struct Prepared {
    session: HostSession,
    socket: Socket,
    settings: StreamSettings,
    media: Media,
}

/// The server's handle on one viewer.
struct ViewerHandle {
    prepared: Mutex<Option<Prepared>>,
    /// Written only to start and to close.
    live: RwLock<Option<MediaSession>>,
    /// The ICE candidates of every answer to this viewer.
    host_addresses: Vec<IpAddr>,
    state: Arc<Mutex<SessionState>>,
    server: Arc<OnceLock<ServerHandle>>,
    max_bitrate_bps: AtomicU32,
    fps: AtomicU32,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ViewerHandle {
    fn live(&self) -> RwLockReadGuard<'_, Option<MediaSession>> {
        self.live.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember(&self, fps: Option<u32>, max_bitrate_bps: Option<u32>) {
        if let Some(fps) = fps {
            self.fps.store(fps, Ordering::Release);
        }
        if let Some(bps) = max_bitrate_bps {
            self.max_bitrate_bps.store(bps, Ordering::Release);
        }
    }
}

impl Session for ViewerHandle {
    fn start(&self) -> Result<(), Error> {
        let Some(prepared) = lock(&self.prepared).take() else {
            return Err(Error::session_closed());
        };
        let state = Arc::clone(&self.state);
        let server = Arc::clone(&self.server);
        let notify = move |notice| {
            let next = match notice {
                SessionNotice::Connected => SessionState::Connected,
                SessionNotice::Disconnected => SessionState::Disconnected,
                SessionNotice::Failed(error) => SessionState::Failed { error },
                SessionNotice::Congested => {
                    if let Some(server) = server.get() {
                        server.note_congestion();
                    }
                    return;
                }
            };
            let mut state = lock(&state);
            // A failure is not undone by what follows it.
            if !matches!(*state, SessionState::Failed { .. }) {
                *state = next;
            }
        };
        let media = MediaSession::start(
            prepared.session,
            prepared.socket,
            prepared.settings,
            prepared.media,
            notify,
        )
        .map_err(|error| Error::internal("Media startup failed").with_detail(error.to_string()))?;
        *self.live.write().unwrap_or_else(PoisonError::into_inner) = Some(media);
        Ok(())
    }

    fn state(&self) -> SessionState {
        lock(&self.state).clone()
    }

    fn info(&self) -> SessionInfo {
        let Some(status) = self.live().as_ref().map(MediaSession::video_status) else {
            return SessionInfo::default();
        };
        SessionInfo {
            width: status.width,
            height: status.height,
            fps: self.fps.load(Ordering::Acquire),
            frames_encoded: status.frames_encoded,
            encoder: (!status.backend.is_empty()).then(|| status.backend.to_owned()),
            dmabuf: false,
        }
    }

    fn stats(&self) -> api::SessionStats {
        let Some(status) = self.live().as_ref().map(MediaSession::video_status) else {
            return api::SessionStats::default();
        };
        api::SessionStats {
            encoder_implementation: status.backend.to_owned(),
            power_efficient_encoder: false,
            frames_encoded: status.frames_encoded,
            frame_width: status.width,
            frame_height: status.height,
            target_bitrate: status.bitrate_bps.into(),
            max_bitrate: self.max_bitrate_bps.load(Ordering::Acquire).into(),
            capture_fps: self.fps.load(Ordering::Acquire),
            total_encode_time: status.encode_time.as_secs_f64(),
            hdr: false,
            error: status.error.unwrap_or_default(),
            network_path: None,
        }
    }

    fn add_audio(&self, sdp: &str) -> Result<String, Error> {
        let live = self.live();
        let media = live.as_ref().ok_or_else(Error::session_closed)?;
        media
            .add_audio(sdp, &self.host_addresses)
            .map_err(|detail| Error::bad_request("Audio renegotiation failed").with_detail(detail))
    }

    fn update_stream(&self, update: StreamUpdate) -> Result<(), Error> {
        let live = self.live();
        let media = live.as_ref().ok_or_else(Error::session_closed)?;
        self.remember(update.fps, update.max_bitrate_bps);
        media.change(StreamChange {
            fps: update.fps,
            max_bitrate_bps: update.max_bitrate_bps,
            show_cursor: update.show_cursor,
            client_max: update.max_size,
        });
        Ok(())
    }

    fn switch_display(&self, switch: DisplaySwitch) -> Result<(), Error> {
        let live = self.live();
        let media = live.as_ref().ok_or_else(Error::session_closed)?;
        media
            .switch_display(&switch.display.id)
            .map_err(|detail| Error::internal("Could not switch displays.").with_detail(detail))?;
        self.remember(switch.fps, switch.max_bitrate_bps);
        media.change(StreamChange {
            fps: switch.fps,
            max_bitrate_bps: switch.max_bitrate_bps,
            show_cursor: switch.show_cursor,
            client_max: None,
        });
        Ok(())
    }

    fn close(&self, reason: CloseReason) {
        lock(&self.prepared).take();
        let media = self
            .live
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(media) = media else {
            return;
        };
        let notice = match reason {
            CloseReason::Replaced => Some(HostMessage::SessionReplaced),
            CloseReason::DirectionSwitched => Some(HostMessage::DirectionSwitched),
            CloseReason::Locked => Some(HostMessage::SessionLocked),
            _ => None,
        };
        if let Some(notice) = notice {
            media.send_message(&notice);
        }
        drop(media);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h265_is_agreed_only_with_an_encoder_to_spare() {
        let h265 = |encodes, free| preference(Codec::H265, encodes, || free);
        assert_eq!(h265(true, true), CodecPreference::H265);
        // Both of the GPU's encoders busy with other viewers.
        assert_eq!(h265(true, false), CodecPreference::H264);
        assert_eq!(h265(false, true), CodecPreference::H264);
        // Nothing is started to find out what was not asked for, or what
        // this host never encodes.
        let never = || -> bool { panic!("an encoder was started") };
        assert_eq!(preference(Codec::H264, true, never), CodecPreference::H264);
        assert_eq!(preference(Codec::H265, false, never), CodecPreference::H264);
    }
}
