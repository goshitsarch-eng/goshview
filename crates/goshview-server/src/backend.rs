//! What the server needs from the host: everything that touches media or the
//! desktop.
//!
//! The server owns HTTP, access checks, the session table and its limits. It
//! calls a [`Backend`] to turn an accepted offer into a [`Session`], and for
//! the desktop parts of the API.
//!
//! # Threads
//!
//! Every method is called from the server's own threads, one per connection,
//! so implementations must be [`Send`] and [`Sync`] and may block for as long
//! as one request reasonably takes. The server holds none of its tables locked
//! while it calls in. Calls which change one session ([`Session::start`],
//! [`add_audio`](Session::add_audio),
//! [`update_stream`](Session::update_stream),
//! [`switch_display`](Session::switch_display) and
//! [`close`](Session::close)) never overlap for that session.
//!
//! [`Session::state`], [`Session::info`], [`Session::stats`] and
//! [`Backend::displays`] may be called at any time, alongside the calls above
//! and even after `close`, and should return quickly.
//!
//! A backend may call [`ServerHandle`](crate::ServerHandle) from its own
//! threads, for instance to close sessions when the screen locks. It must not
//! do so from inside a method of this module, nor while holding a lock that
//! [`Session::close`], [`Session::state`] or [`Backend::activity`] takes: the
//! handle may call them on the same thread before it returns.
//! [`ServerHandle::note_congestion`](crate::ServerHandle::note_congestion) is
//! the exception, and may be called from anywhere.
//!
//! # Untrusted input
//!
//! Requests reach these methods only after the access checks passed, but their
//! contents come from the network. The server validates numbers and ranges;
//! **file names, paths, tokens and SDP are passed on as received** and the
//! implementation must treat them as hostile.

use std::io::Read;
use std::net::IpAddr;

use goshview_proto::api;
use goshview_proto::input::ClipboardFile;

/// A request the backend could not carry out, as the caller sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// HTTP status, 400 to 599.
    pub status: u16,
    /// Shown to the caller.
    pub message: String,
    /// One of [`api::error_code`].
    pub code: Option<&'static str>,
    /// Never sent to the caller. From [`Backend::negotiate`] it becomes the
    /// status's `lastSessionError`.
    pub detail: Option<String>,
}

impl Error {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
            detail: None,
        }
    }

    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = Some(code);
        self
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// 501, what the default methods answer.
    pub fn not_supported() -> Self {
        Self::new(501, "Not supported by this host.")
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(403, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(409, message)
    }

    pub fn unprocessable(message: impl Into<String>) -> Self {
        Self::new(422, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(500, message)
    }

    /// The session no longer exists.
    pub fn session_closed() -> Self {
        Self::not_found("Session closed")
    }

    /// A change that needs another video codec than the session negotiated.
    pub fn codec_changed() -> Self {
        Self::conflict("Video codec changed")
    }

    /// The offer could not be answered.
    pub fn negotiation(detail: impl Into<String>) -> Self {
        Self::bad_request("SDP offer negotiation failed").with_detail(detail)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} ({})", self.message, self.status)?;
        match &self.detail {
            Some(detail) => write!(formatter, ": {detail}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for Error {}

/// The video codec the server picked for an offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

/// An offer that passed the server's checks.
#[derive(Clone, Debug)]
pub struct Offer {
    /// The id the session will have, 32 hex characters.
    pub session_id: String,
    pub sdp: String,
    /// The display to capture, as [`Backend::displays`] reported it.
    pub display: api::Display,
    /// 30, 60, 90 or 120.
    pub fps: u32,
    /// 1,000,000 to 50,000,000 bits per second.
    pub max_bitrate_bps: u32,
    /// Where to start the bitrate: the maximum, but at most 12,000,000.
    pub initial_bitrate_bps: u32,
    pub show_cursor: bool,
    pub audio: bool,
    pub hdr: bool,
    /// The codec the viewer would like, among those
    /// [`Backend::desktop_status`] lists. Fall back to H.264 if the offer's
    /// SDP does not allow it.
    pub codec: Codec,
    /// The highest HEVC level the viewer decodes.
    pub hevc_level: Option<u32>,
    /// The largest picture to capture: width and height, 320 to 16384.
    pub max_size: Option<(u32, u32)>,
    /// The addresses to offer as ICE host candidates: the Tailscale addresses
    /// for a viewer on the tailnet, else the local network's.
    pub host_addresses: Vec<IpAddr>,
    /// Admitted by the direct network listener rather than over Tailscale.
    pub direct: bool,
}

/// The answer to an [`Offer`].
pub struct Negotiated {
    pub answer_sdp: String,
    /// Not started yet: see [`Session::start`].
    pub session: Box<dyn Session>,
}

/// Where a session's connection stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionState {
    /// Still setting up. A session that never connects is closed 30 seconds
    /// after its offer.
    Connecting,
    Connected,
    /// The connection was lost. The server closes the session if it is still
    /// lost 5 seconds later.
    Disconnected,
    /// Capture or startup failed. The server closes the session and reports
    /// `error` in the status.
    Failed {
        error: String,
    },
}

/// What the status shows about a session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionInfo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frames_encoded: u64,
    /// The encoder in use.
    pub encoder: Option<String>,
    /// Frames are shared with the encoder without copying (`dmabuf`, not
    /// `shm`).
    pub dmabuf: bool,
}

/// Changes to a running stream. `None` leaves a setting alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamUpdate {
    /// 30, 60, 90 or 120.
    pub fps: Option<u32>,
    pub max_bitrate_bps: Option<u32>,
    pub show_cursor: Option<bool>,
    /// The largest picture to capture, `(0, 0)` for no limit.
    pub max_size: Option<(u32, u32)>,
}

/// Capture another display.
#[derive(Clone, Debug)]
pub struct DisplaySwitch {
    pub display: api::Display,
    pub fps: Option<u32>,
    pub max_bitrate_bps: Option<u32>,
    pub show_cursor: Option<bool>,
}

/// Why a session is closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    /// Another viewer took over.
    Replaced,
    /// The two desktops swapped who views whom.
    DirectionSwitched,
    /// The screen was locked.
    Locked,
    /// The viewer closed it.
    Ended,
    /// It did not connect, lost its connection or failed.
    Expired,
    /// The direct network access that admitted it was withdrawn.
    Revoked,
    /// The server is stopping.
    Shutdown,
    /// The offer was refused after [`Backend::negotiate`] answered it. The
    /// session was never started.
    Rejected,
}

impl CloseReason {
    /// The text to send the viewer on the `input` data channel before
    /// closing, if it should learn why.
    pub fn notice(self) -> Option<&'static str> {
        match self {
            Self::Replaced => Some(api::close_notice::SESSION_REPLACED),
            Self::DirectionSwitched => Some(api::close_notice::DIRECTION_SWITCHED),
            Self::Locked => Some(api::close_notice::SESSION_LOCKED),
            Self::Ended | Self::Expired | Self::Revoked | Self::Shutdown | Self::Rejected => None,
        }
    }
}

/// One viewer's media connection.
pub trait Session: Send + Sync {
    /// Starts capturing and sending. Called once, when the server has admitted
    /// the session; an error fails the offer and closes it.
    fn start(&self) -> Result<(), Error> {
        Ok(())
    }

    /// The server asks about once a second.
    fn state(&self) -> SessionState;

    fn info(&self) -> SessionInfo {
        SessionInfo::default()
    }

    /// For `GET /api/sessions/{id}/stats`. The server fills in `network_path`.
    fn stats(&self) -> api::SessionStats {
        api::SessionStats::default()
    }

    /// Renegotiates to add audio and returns the answer. Waits for startup to
    /// finish if it has to.
    fn add_audio(&self, sdp: &str) -> Result<String, Error> {
        let _ = sdp;
        Err(Error::not_supported())
    }

    /// Return [`Error::codec_changed`] if the change needs another codec.
    fn update_stream(&self, update: StreamUpdate) -> Result<(), Error> {
        let _ = update;
        Err(Error::not_supported())
    }

    /// Return [`Error::codec_changed`] if the display needs another codec.
    fn switch_display(&self, switch: DisplaySwitch) -> Result<(), Error> {
        let _ = switch;
        Err(Error::not_supported())
    }

    /// Sends [`CloseReason::notice`], stops capturing and releases everything.
    /// Called exactly once, and must have finished tearing down on return.
    fn close(&self, reason: CloseReason);
}

/// Why the screen did not unlock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnlockError {
    /// This host cannot unlock for a viewer.
    Unavailable,
    /// Wrong password. Five of these in a minute stop further attempts.
    Incorrect,
    /// The password was right but the screen stayed locked.
    Failed,
}

/// The size of a virtual display, already validated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualDisplaySize {
    /// Pixels, even, 640x480 to 8192x8192.
    pub width: u32,
    pub height: u32,
    /// 1, or 2 for a HiDPI display.
    pub scale: u32,
    /// 24 to 120.
    pub refresh_rate: u32,
}

/// What to put on the host's clipboard.
#[derive(Clone, Debug, PartialEq)]
pub enum ClipboardWrite {
    /// HTML, with `text` for programs that want plain text.
    Html {
        html: String,
        text: String,
    },
    Text(String),
    /// Uploaded files, named by the `path` of their [`api::UploadResult`].
    /// **The paths come from the network**: only accept files this host
    /// received, and answer 400 "No valid files found." otherwise.
    Files {
        paths: Vec<String>,
        /// Paste or drop them there, not only put them on the clipboard.
        paste: Option<PasteAt>,
    },
}

/// Where to paste uploaded files.
#[derive(Clone, Debug, PartialEq)]
pub struct PasteAt {
    /// Finite, meant as fractions of the display.
    pub x: f64,
    pub y: f64,
    pub display: Option<String>,
    /// The window [`Backend::drop_target`] reported, which may have moved.
    pub window: Option<TrackedWindow>,
    /// The viewer did something on the host since it asked for the target.
    pub interacted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackedWindow {
    pub id: String,
    /// -1 if unknown.
    pub rel_x: i32,
    pub rel_y: i32,
    /// 0 if unknown.
    pub width: i32,
    pub height: i32,
}

/// One file of `POST /api/files/upload`. The strings are percent decoded and
/// free of control characters, and otherwise **exactly what the caller sent**:
/// they may contain `..`, absolute paths and anything else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upload {
    pub filename: String,
    pub relative_path: Option<String>,
    pub transfer_id: Option<String>,
    /// `downloads`, `desktop`, `clipboard` or `folder`.
    pub destination: &'static str,
    /// For `folder`: only accept a path [`Backend::drop_target`] reported.
    pub destination_path: Option<String>,
    pub directory: bool,
}

/// A file to send for `GET /api/files/download`.
pub struct Download {
    pub name: String,
    /// The number of bytes `reader` yields.
    pub size: u64,
    pub reader: Box<dyn Read + Send>,
}

/// How busy the server is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Activity {
    pub sessions: usize,
    /// Offers being negotiated.
    pub pending_offers: usize,
    /// At least one session is connected: keep the system awake.
    pub connected: bool,
}

/// The desktop and media side of a host.
///
/// [`desktop_status`](Self::desktop_status), [`displays`](Self::displays) and
/// [`negotiate`](Self::negotiate) are all a host needs to be viewable. Every
/// other method has a default that reports the feature as missing.
pub trait Backend: Send + Sync {
    fn desktop_status(&self) -> api::DesktopStatus;

    /// The displays that can be captured. [`api::Display::from_pixels`] fills
    /// one in.
    fn displays(&self) -> Vec<api::Display>;

    /// Answers an offer. The server may still refuse the session, and then
    /// closes it with [`CloseReason::Rejected`] without starting it.
    fn negotiate(&self, offer: Offer) -> Result<Negotiated, Error>;

    /// While true the server takes no offers. Also call
    /// [`ServerHandle::close_sessions`](crate::ServerHandle::close_sessions)
    /// when the screen locks.
    fn session_locked(&self) -> bool {
        false
    }

    /// Whether [`unlock`](Self::unlock) can work.
    fn can_unlock(&self) -> bool {
        false
    }

    /// Verifies the user's password and unlocks the screen. The server allows
    /// one attempt at a time.
    fn unlock(&self, password: &str) -> Result<(), UnlockError> {
        let _ = password;
        Err(UnlockError::Unavailable)
    }

    fn create_virtual_display(&self, size: VirtualDisplaySize) -> Result<api::Display, Error> {
        let _ = size;
        Err(Error::not_supported())
    }

    fn remove_virtual_display(&self, id: &str) -> Result<(), Error> {
        let _ = id;
        Err(Error::not_found("Virtual display not found."))
    }

    fn display_modes(&self, id: &str) -> Vec<api::DisplayMode> {
        let _ = id;
        Vec::new()
    }

    /// `id` is a virtual display that [`displays`](Self::displays) reported.
    fn set_display_mode(&self, id: &str, size: VirtualDisplaySize) -> Result<api::Display, Error> {
        let _ = (id, size);
        Err(Error::unprocessable(
            "Display mode changes are not supported on this desktop.",
        ))
    }

    fn clipboard_text(&self) -> Result<String, Error> {
        Err(Error::not_supported())
    }

    /// The files on the clipboard, offered for [`download`](Self::download).
    /// Asked for with the clipboard's text, and empty when it holds none.
    fn clipboard_files(&self) -> Vec<ClipboardFile> {
        Vec::new()
    }

    fn set_clipboard(&self, write: ClipboardWrite) -> Result<api::ClipboardResponse, Error> {
        let _ = write;
        Err(Error::not_supported())
    }

    /// Where files dropped at a point of a display would go. `x` and `y` are
    /// finite. A `folder` it reports may later be uploaded into.
    fn drop_target(&self, x: f64, y: f64, display: Option<&str>) -> Result<api::DropTarget, Error> {
        let _ = (x, y, display);
        Err(Error::not_supported())
    }

    /// Stores one file. Read `body` to its end, at whatever rate does not
    /// disturb the video. A read fails if the upload is cut off: remove what
    /// was written and return an error.
    fn upload(&self, upload: Upload, body: &mut dyn Read) -> Result<api::UploadResult, Error> {
        let _ = (upload, body);
        Err(Error::not_supported())
    }

    /// The file behind a download token of 64 lowercase hex characters.
    fn download(&self, token: &str) -> Result<Download, Error> {
        let _ = token;
        Err(Error::not_found("File is no longer available."))
    }

    /// Called about once a second and whenever sessions come or go, for sleep
    /// inhibitors and for removing an unused virtual display. Calls never
    /// overlap and the last one is current.
    fn activity(&self, activity: Activity) {
        let _ = activity;
    }
}
