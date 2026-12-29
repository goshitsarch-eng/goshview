//! Request and response bodies of the HTTP signaling API.
//!
//! The names on the wire are TailRemote's, so either side also works with it.
//! Every type both serializes and deserializes: the host writes what the viewer
//! reads and the other way round. Unknown fields are ignored, and fields a peer
//! may leave out have defaults.
//!
//! | Method and path | Request | Response |
//! | :--- | :--- | :--- |
//! | `POST /api/auth` | [`AuthRequest`] | [`Empty`] and the [`AUTH_COOKIE`] |
//! | `POST /api/password` | [`PasswordRequest`] | [`Empty`] and the [`PASSWORD_COOKIE`] (goshview hosts only) |
//! | `POST /api/wake` | [`WakeRequest`] | [`WakeResponse`] |
//! | `POST /api/unlock` | [`UnlockRequest`] | [`Empty`] |
//! | `GET /api/device` | | [`Device`] |
//! | `GET /api/status` | | [`Status`] |
//! | `GET /api/peers` | | `Vec<`[`Peer`]`>` |
//! | `POST /api/direct` | [`DirectRequest`] | [`DirectStatus`] |
//! | `GET`, `POST /api/control-state` | | [`ControlState`] |
//! | `POST /api/offer` | [`OfferRequest`] | [`OfferResponse`] |
//! | `DELETE /api/sessions/{id}` | | [`Empty`] |
//! | `GET /api/sessions/{id}/stats` | | [`SessionStats`] |
//! | `POST /api/sessions/{id}/audio` | [`AudioRequest`] | [`AudioResponse`] |
//! | `POST /api/sessions/{id}/stream` | [`StreamRequest`] | [`StreamResponse`] |
//! | `POST /api/sessions/{id}/display` | [`DisplaySwitchRequest`] | [`Empty`] |
//! | `GET /api/displays` | | [`DisplayList`] |
//! | `POST /api/displays`, `/api/displays/virtual` | [`VirtualDisplayRequest`] | [`Display`] |
//! | `DELETE /api/displays/{id}` | | [`Empty`] |
//! | `GET /api/displays/{id}/modes` | | `Vec<`[`DisplayMode`]`>` |
//! | `POST /api/displays/{id}/mode` | [`VirtualDisplayRequest`] | [`Display`] |
//! | `GET /api/drop-target?x=&y=&display=` | | [`DropTarget`] |
//! | `POST /api/drop-target` | [`DropTargetRequest`] | [`DropTarget`] |
//! | `GET /api/clipboard` | | [`ClipboardText`] |
//! | `POST /api/clipboard` | [`ClipboardRequest`] | [`ClipboardResponse`] |
//! | `POST /api/files/upload` | the file, with [`upload_header`]s | [`UploadResult`] |
//! | `GET /api/files/download?token=` | | the file |
//!
//! A failed request answers with [`ErrorBody`].

use serde::{Deserialize, Serialize};

use crate::input::ClipboardFile;

/// What a host answers in [`Device::service`].
pub const SERVICE_NAME: &str = "tailremote";
/// The loopback port of a host.
pub const DEFAULT_PORT: u16 = 7442;
/// The port `tailscale serve` offers a host on.
pub const DEFAULT_HTTPS_PORT: u16 = 7443;
/// The port of the direct network listener.
pub const DEFAULT_DIRECT_PORT: u16 = 7444;
/// Carries the key that programs on the host read from its `local.key` file.
pub const LOCAL_KEY_HEADER: &str = "X-TailRemote-Local";
/// The cookie that authenticates requests on the direct network listener.
pub const AUTH_COOKIE: &str = "tr_auth";
/// Proves that a host's password was given. A goshview addition, which
/// TailRemote has no part of.
pub const PASSWORD_COOKIE: &str = "goshview_password";
/// `0` on a [`Peer`] list that is still being collected, `1` when complete.
pub const DISCOVERY_COMPLETE_HEADER: &str = "X-Discovery-Complete";

/// Headers of `POST /api/files/upload`.
pub mod upload_header {
    /// The file name, percent encoded.
    pub const FILENAME: &str = "X-Filename";
    /// The path inside an uploaded folder.
    pub const RELATIVE_PATH: &str = "X-Relative-Path";
    /// Groups the files of one clipboard transfer.
    pub const TRANSFER_ID: &str = "X-Transfer-Id";
    /// `directory` to create a folder.
    pub const ENTRY_TYPE: &str = "X-Entry-Type";
    /// `downloads` (the default), `desktop`, `clipboard` or `folder`.
    pub const DESTINATION: &str = "X-Destination";
    /// The folder, for `X-Destination: folder`.
    pub const DESTINATION_PATH: &str = "X-Destination-Path";
}

/// Values of [`ErrorBody::code`].
pub mod error_code {
    /// The host's screen is locked.
    pub const SESSION_LOCKED: &str = "session-locked";
    /// The host is viewing the desktop that sent the offer.
    pub const REVERSE_CONTROL: &str = "reverse-control";
    /// The unlock request carried no usable password.
    pub const UNLOCK_PASSWORD: &str = "unlock-password";
    /// The host cannot unlock its screen for a viewer.
    pub const UNLOCK_UNAVAILABLE: &str = "unlock-unavailable";
    /// Too many wrong passwords.
    pub const UNLOCK_LIMITED: &str = "unlock-limited";
    /// The password was wrong.
    pub const UNLOCK_INCORRECT: &str = "unlock-incorrect";
    /// The password was right but the screen stayed locked.
    pub const UNLOCK_FAILED: &str = "unlock-failed";
    /// The host has a password: send it to `POST /api/password` first.
    pub const PASSWORD_REQUIRED: &str = "password-required";
    /// That is not the host's password.
    pub const PASSWORD_INCORRECT: &str = "password-incorrect";
    /// Too many wrong passwords.
    pub const PASSWORD_LIMITED: &str = "password-limited";
}

/// Text a host sends on the `input` data channel before it closes a session.
pub mod close_notice {
    /// Another viewer took over.
    pub const SESSION_REPLACED: &str = "session-replaced";
    /// The two desktops swapped who views whom.
    pub const DIRECTION_SWITCHED: &str = "direction-switched";
    /// The host's screen was locked.
    pub const SESSION_LOCKED: &str = "session-locked";
}

/// The body of every failed request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorBody {
    pub error: String,
    /// One of [`error_code`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// The direct network token has to be entered.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auth_required: bool,
}

/// `{}`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthRequest {
    /// The direct network token. Case, spaces and dashes do not matter.
    pub token: String,
}

/// The password a goshview host asks for, not to be mistaken for the screen
/// password of [`UnlockRequest`].
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordRequest {
    pub password: String,
}

impl std::fmt::Debug for PasswordRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PasswordRequest { .. }")
    }
}

/// The body must hold `password` and nothing else.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlockRequest {
    pub password: String,
}

impl std::fmt::Debug for UnlockRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("UnlockRequest { .. }")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferRequest {
    pub sdp: String,
    #[serde(rename = "displayID", alias = "displayId")]
    pub display_id: String,
    /// 30, 60, 90 or 120.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    /// Clamped to 1 to 50.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "whole"
    )]
    pub max_bitrate_mbps: Option<f64>,
    #[serde(default)]
    pub hdr: bool,
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub show_cursor: bool,
    /// Take over from a host that is viewing this desktop.
    #[serde(default)]
    pub switch_direction: bool,
    /// Identifies the viewer. A new viewer replaces the sessions of others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// `H264`, `H265` or `auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    /// Used when `codec` is absent or `auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hevc_level: Option<u32>,
    /// Largest picture to capture. Both or neither, 320 to 16384.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferResponse {
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub sdp: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioRequest {
    pub sdp: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioResponse {
    pub sdp: String,
}

/// Changes a running stream. Only what is present changes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    /// Apply `max_bitrate_mbps`; absent means the default limit.
    #[serde(default)]
    pub update_bitrate: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "whole"
    )]
    pub max_bitrate_mbps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_cursor: Option<bool>,
    /// Apply `max_width` and `max_height`; both 0 removes the limit.
    #[serde(default)]
    pub update_max_size: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamResponse {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub max_size_applied: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplaySwitchRequest {
    #[serde(alias = "displayID")]
    pub display_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(default)]
    pub update_bitrate: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "whole"
    )]
    pub max_bitrate_mbps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_cursor: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlState {
    /// The caller has, or is setting up, a session on this host.
    #[serde(default)]
    pub viewing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionStats {
    pub encoder_implementation: String,
    pub power_efficient_encoder: bool,
    pub frames_encoded: u64,
    pub frame_width: u32,
    pub frame_height: u32,
    pub target_bitrate: u64,
    pub max_bitrate: u64,
    pub capture_fps: u32,
    /// Seconds.
    pub total_encode_time: f64,
    pub hdr: bool,
    /// Empty when nothing is wrong.
    pub error: String,
    /// `direct`, `peer-relay` or `relay:<region>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_path: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    /// [`SERVICE_NAME`]
    pub service: String,
    /// Stays the same across restarts. Absent in direct network mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default)]
    pub name: String,
    /// `desktop` or `laptop`.
    #[serde(default)]
    pub device_type: String,
    #[serde(default)]
    pub language: String,
    /// The caller has a session on this host.
    #[serde(default)]
    pub viewing: bool,
    /// The host's network cards, by which it can be woken. Told over the
    /// tailnet only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan: Vec<LanInterface>,
}

/// A network card on a local network.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LanInterface {
    /// `aa:bb:cc:dd:ee:ff`.
    pub mac: String,
    pub ip: String,
    pub broadcast: String,
    /// As `192.168.1.0/24`.
    pub subnet: String,
}

/// A host seen before which is offline and can be woken from this network.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WakeablePeer {
    pub id: String,
    pub name: String,
    pub mac: String,
    pub broadcast: String,
    pub subnet: String,
    pub device_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
}

/// `POST /api/wake`. `peer` is for programs on the host only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WakeRequest {
    /// A name, node ID or MAC address of a host seen before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    /// Where to send, if not to every local network.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broadcast: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WakeResponse {
    pub ok: bool,
    pub mac: String,
    /// The computer that sent the packet.
    pub via: String,
    /// It was not this one.
    pub relayed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Display {
    pub id: String,
    pub name: String,
    /// Logical size.
    pub width: u32,
    pub height: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    #[serde(deserialize_with = "rounded")]
    pub refresh_rate: u32,
    pub primary: bool,
    pub is_virtual: bool,
    pub hdr: bool,
    /// An empty list on physical displays, absent on virtual ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modes: Option<Vec<DisplayMode>>,
}

impl Display {
    /// Fills in the logical size, refresh rate and mode list the way the host
    /// reports them, from a display's pixel size and scale.
    #[allow(clippy::too_many_arguments)]
    pub fn from_pixels(
        id: &str,
        name: &str,
        pixel_width: u32,
        pixel_height: u32,
        scale: f32,
        refresh_rate: u32,
        primary: bool,
        is_virtual: bool,
        hdr: bool,
    ) -> Self {
        let scale = if scale > 0.1 { scale } else { 1.0 };
        let logical = |pixels: u32| match (pixels as f32 / scale).round() as u32 {
            0 => pixels,
            logical => logical,
        };
        Self {
            id: id.to_owned(),
            name: if name.is_empty() { id } else { name }.to_owned(),
            width: logical(pixel_width),
            height: logical(pixel_height),
            pixel_width,
            pixel_height,
            refresh_rate: if refresh_rate > 0 { refresh_rate } else { 60 },
            primary,
            is_virtual,
            hdr,
            modes: (!is_virtual).then(Vec::new),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    #[serde(deserialize_with = "rounded")]
    pub refresh_rate: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayList {
    pub displays: Vec<Display>,
}

/// Creates a virtual display or changes its mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualDisplayRequest {
    /// Logical size, 640x480 to 8192x8192 (4096x4096 with `hiDPI`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, rename = "hiDPI")]
    pub hi_dpi: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_rate: Option<u32>,
}

/// The Windows host refuses a bitrate written with a decimal point.
fn whole<S: serde::Serializer>(value: &Option<f64>, to: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(mbps) => to.serialize_some(&(mbps.round() as i64)),
        None => to.serialize_none(),
    }
}

/// A rate that may have a fraction, as whole hertz.
fn rounded<'de, D: serde::Deserializer<'de>>(from: D) -> Result<u32, D::Error> {
    // `as` saturates, and takes NaN for zero.
    f64::deserialize(from).map(|hz| hz.round() as u32)
}

/// The parts of [`Status`] that only the host's desktop knows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DesktopStatus {
    /// There is no desktop to capture.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub desktop_session_unavailable: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub running_as_root: bool,
    /// Input can be injected.
    pub accessibility: bool,
    pub stylus: bool,
    /// What the host can encode: `H265`, `H264`.
    pub codecs: Vec<String>,
    pub launch_at_login: bool,
    pub display_modes: bool,
    pub virtual_displays: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omarchy: Option<Theme>,
}

/// An Omarchy desktop theme.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Theme {
    pub theme: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Status {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub name: String,
    /// `linux`, `macos` or `windows`.
    pub platform: String,
    pub device_type: String,
    pub language: String,
    /// Where viewers reach the host.
    pub url: String,
    /// The host has a display to share.
    pub screen_recording: bool,
    #[serde(flatten)]
    pub desktop: DesktopStatus,
    /// The request came from the host itself, which does not take its own offers.
    pub same_device: bool,
    /// [`crate::desktop::session`] of the host, or empty. Only goshview sends
    /// it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub desktop_session: String,
    /// The request came from a program on the host.
    pub local_settings: bool,
    pub displays: Vec<Display>,
    /// Number of sessions.
    pub connections: u32,
    /// Why Tailscale access does not work, or empty.
    pub network_error: String,
    pub remote_unlock: bool,
    pub can_unlock: bool,
    pub session_locked: bool,
    pub virtual_display_driver_installed: bool,
    pub sessions: Vec<SessionSummary>,
    /// One of [`error_code`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_session_error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_session_error: Option<String>,
    /// Only for programs on the host: it holds the access token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direct: Option<DirectStatus>,
    /// The host's network cards, not told over the direct network.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lan: Vec<LanInterface>,
    /// Sleeping hosts that could be woken from here.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub wakeable_peers: Vec<WakeablePeer>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionSummary {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,
    /// What the tailnet calls the viewer. Only goshview sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    /// The session came in over the direct network.
    pub direct: bool,
    /// `connected` or `connecting`.
    pub connection_state: String,
    /// `connected` or `checking`.
    pub ice_state: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frames_encoded: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder: Option<String>,
    /// `dmabuf` or `shm`.
    pub capture: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_path: Option<String>,
}

/// The direct network listener. Hosts on macOS and Windows describe it to
/// viewers too, without the token.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectStatus {
    pub enabled: bool,
    pub port: u16,
    pub token: String,
    /// Viewers on the local network need no token.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub open: bool,
    /// Why the listener is not running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl std::fmt::Debug for DirectStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DirectStatus")
            .field("enabled", &self.enabled)
            .field("port", &self.port)
            .field("open", &self.open)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

/// Changes the direct network listener. Only programs on the host may.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// 1024 to 65535, other than the host's other ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Replace the token, which signs out every direct network viewer.
    #[serde(default, alias = "rotate")]
    pub rotate_token: bool,
    /// Let viewers on the local network in without the token, or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<bool>,
}

/// A host found on the tailnet.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Peer {
    /// The Tailscale node ID.
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub name: String,
    pub dns: String,
    pub os: String,
    pub url: String,
    pub device_type: String,
    pub available: bool,
    pub can_wake: bool,
    /// The host has a session with the peer asking for it.
    pub viewing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardText {
    #[serde(default)]
    pub text: String,
    /// The files on the clipboard, each to fetch from `/api/files/download`
    /// with its token. Only goshview hosts say: the original ones announce
    /// files in the session instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<ClipboardFile>,
}

/// Writes the host's clipboard: `html` (with `text` for programs that want
/// plain text), else `text`, else `files` uploaded with
/// `X-Destination: clipboard`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The `path`s of [`UploadResult`]s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
    /// Also paste or drop the files at `x`, `y`.
    #[serde(default)]
    pub paste: bool,
    /// Fractions of the display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    /// From [`DropTarget::window_id`], to follow a window that moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    #[serde(default)]
    pub interacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel_x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel_y: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub win_w: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub win_h: Option<i32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pasted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_to_downloads: Option<bool>,
    /// The macOS host is still at it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DropTargetRequest {
    /// Fractions of the display.
    pub x: f64,
    pub y: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

/// Where files dropped at a point would go.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DropTarget {
    /// `downloads`, `folder` or `app`, and from Windows and macOS `desktop`.
    pub kind: String,
    pub label: String,
    pub paste_shortcut: String,
    /// The folder, to upload to with `X-Destination: folder`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_window: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_x: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_y: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub win_w: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub win_h: Option<i32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadResult {
    pub name: String,
    /// What to list in [`ClipboardRequest::files`].
    pub path: String,
    pub destination: String,
    pub size: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    /// Writes `value`, checks the wire form, and reads it back.
    fn wire<T>(value: T, expected: Value)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let written = serde_json::to_value(&value).unwrap();
        assert_eq!(written, expected);
        assert_eq!(serde_json::from_value::<T>(written).unwrap(), value);
    }

    #[test]
    fn names_on_the_wire() {
        wire(
            ErrorBody {
                error: "no".to_owned(),
                ..Default::default()
            },
            json!({"error": "no"}),
        );
        wire(
            ErrorBody {
                error: "no".to_owned(),
                code: Some(error_code::SESSION_LOCKED.to_owned()),
                auth_required: true,
            },
            json!({"error": "no", "code": "session-locked", "authRequired": true}),
        );
        wire(
            OfferResponse {
                session_id: "a".to_owned(),
                sdp: "v=0".to_owned(),
            },
            json!({"sessionID": "a", "sdp": "v=0"}),
        );
        wire(
            VirtualDisplayRequest {
                width: Some(800),
                hi_dpi: true,
                ..Default::default()
            },
            json!({"width": 800, "hiDPI": true}),
        );
        wire(Empty {}, json!({}));
    }

    #[test]
    fn requests_accept_what_other_clients_send() {
        let offer: OfferRequest =
            serde_json::from_value(json!({"sdp": "v=0", "displayId": "1", "later": 1})).unwrap();
        assert_eq!(offer.display_id, "1");
        wire(
            offer,
            json!({"sdp": "v=0", "displayID": "1", "hdr": false, "audio": false,
                   "showCursor": false, "switchDirection": false}),
        );
        let switch: DisplaySwitchRequest =
            serde_json::from_value(json!({"displayID": "1"})).unwrap();
        assert_eq!(switch.display_id, "1");
        let direct: DirectRequest = serde_json::from_value(json!({"rotate": true})).unwrap();
        assert!(direct.rotate_token);
    }

    #[test]
    fn a_status_is_one_flat_object() {
        let status = Status {
            name: "desk".to_owned(),
            desktop: DesktopStatus {
                accessibility: true,
                codecs: vec!["H264".to_owned()],
                ..Default::default()
            },
            displays: vec![Display::from_pixels(
                "DP-1", "", 3840, 2160, 1.5, 0, true, false, false,
            )],
            ..Default::default()
        };
        let written = serde_json::to_value(&status).unwrap();
        assert_eq!(written["accessibility"], true);
        assert!(written.get("desktop").is_none() && written.get("direct").is_none());
        assert_eq!(written["displays"][0]["width"], 2560);
        assert_eq!(written["displays"][0]["refreshRate"], 60);
        assert_eq!(serde_json::from_value::<Status>(written).unwrap(), status);
        // A host that says less is still understood.
        assert_eq!(
            serde_json::from_value::<Status>(json!({})).unwrap(),
            Status::default()
        );
    }

    #[test]
    fn secrets_are_not_printed() {
        let unlock = UnlockRequest {
            password: "hunter2".to_owned(),
        };
        let direct = DirectStatus {
            token: "AB01CD".to_owned(),
            ..Default::default()
        };
        let printed = format!("{unlock:?} {direct:?}");
        assert!(!printed.contains("hunter2") && !printed.contains("AB01CD"));
    }
}
