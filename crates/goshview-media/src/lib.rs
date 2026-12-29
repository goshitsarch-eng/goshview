//! What screen capture, video encoders and input injection agree on.
#![forbid(unsafe_code)]

use std::error::Error;
#[cfg(target_os = "linux")]
use std::os::fd::BorrowedFd;
use std::time::{Duration, Instant};

pub type BoxError = Box<dyn Error + Send + Sync>;

/// A monitor or virtual output.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Display {
    /// What the signaling API calls `displayID`.
    pub id: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    /// Size in pixels of the current mode.
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub scale: f32,
    pub primary: bool,
    /// A virtual output with no monitor behind it.
    pub headless: bool,
}

/// Packed pixel layouts, named as in DRM: the letters run from the most
/// significant bits of a little-endian word, so `Xrgb8888` is B, G, R, X in
/// memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    Xrgb8888,
    Argb8888,
    Xbgr8888,
    Abgr8888,
    Bgrx8888,
    Bgra8888,
    Rgbx8888,
    Rgba8888,
    Xbgr2101010,
    Abgr2101010,
}

/// One plane of a DMA-BUF.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
pub struct Plane<'a> {
    pub fd: BorrowedFd<'a>,
    pub offset: u32,
    pub stride: u32,
}

/// Where a frame's pixels are.
#[derive(Debug, Clone, Copy)]
pub enum Pixels<'a> {
    /// In memory, `stride` bytes from one row to the next.
    Memory {
        data: &'a [u8],
        stride: u32,
        format: PixelFormat,
    },
    /// On the GPU. `fourcc` and `modifier` are DRM's.
    #[cfg(target_os = "linux")]
    DmaBuf {
        fourcc: u32,
        modifier: u64,
        planes: &'a [Plane<'a>],
        /// Stays the same while the same buffer is reused, so importers can
        /// cache it.
        buffer_id: u64,
    },
}

/// One captured screen image.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels<'a>,
    pub captured: Instant,
    /// The rows run bottom to top.
    pub y_invert: bool,
    /// A repeat of a screen that stopped changing, sent to sharpen it.
    pub settle: bool,
    /// The host pointer's shape, when capture reports it.
    pub cursor_shape: Option<u8>,
}

/// A running capture of one display.
pub trait ScreenCapture {
    /// Waits up to `timeout` for the next frame. `Ok(None)` means none arrived,
    /// for example because nothing on screen changed. The frame is valid until
    /// the next call.
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame<'_>>, BoxError>;
    /// Delivers at most this many frames a second.
    fn set_max_fps(&mut self, fps: u32);
    /// Whether the pointer is drawn into the frames.
    fn set_show_cursor(&mut self, show: bool);
    /// Delivers a frame soon even if the screen has not changed, for example to
    /// answer a keyframe request.
    fn request_settle(&mut self);
    /// The display being captured. It can differ from the one asked for, if
    /// that one has gone away.
    fn display_id(&self) -> String;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Codec {
    #[default]
    H264,
    H265,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub codec: Codec,
    /// Size of the encoded picture. Frames of another size are scaled to it.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    /// 66 Baseline, 77 Main, 100 High.
    pub h264_profile_idc: u8,
    /// The second byte of `profile-level-id`; 0x40 is `constraint_set1_flag`.
    pub h264_profile_iop: u8,
    pub hdr: bool,
}

/// One encoded access unit.
#[derive(Debug, Clone, Copy)]
pub struct EncodedFrame<'a> {
    /// Annex B. Keyframes carry their parameter sets.
    pub data: &'a [u8],
    pub keyframe: bool,
}

pub trait VideoEncoder {
    /// Encodes one frame. `Ok(None)` means the encoder chose to emit nothing.
    fn encode(
        &mut self,
        frame: &Frame<'_>,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame<'_>>, BoxError>;
    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), BoxError>;
    fn codec(&self) -> Codec;
    /// A short tag for diagnostics, such as `sw_openh264`.
    fn backend_name(&self) -> &'static str;
}

/// Keyboard modifiers held during an event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

/// Pinch gesture progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GesturePhase {
    Begin,
    Change,
    End,
}

/// Where a viewer's input goes. Positions run from 0 to 1 across the captured
/// display. Injection is best effort: failures are not reported per event.
pub trait InputSink {
    fn pointer_move(&mut self, x: f64, y: f64);
    fn pointer_button(&mut self, button: u32, down: bool);
    fn scroll(&mut self, dx: f64, dy: f64);
    /// `code` is a W3C `KeyboardEvent.code`, such as `KeyA` or `ShiftLeft`.
    fn key(&mut self, code: &str, down: bool, modifiers: Modifiers);
    /// Types text regardless of the keyboard layout.
    fn text(&mut self, text: &str);
    fn magnify(&mut self, _phase: GesturePhase, _position: Option<(f64, f64)>, _amount: f64) {}
    /// Lifts every key and button still held.
    fn release_all(&mut self);
}
