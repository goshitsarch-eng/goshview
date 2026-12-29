//! Screen capture for the goshview host.
//!
//! On Linux, [`Compositor`] lists displays and manages headless outputs on
//! sway and Hyprland, and [`wlr::WlrCapture`] captures one output through
//! `wlr-screencopy`, delivering frames through
//! [`ScreenCapture`](goshview_media::ScreenCapture).
//!
//! Capture through xdg-desktop-portal and PipeWire, for desktops without
//! `wlr-screencopy`, is not written yet. It belongs in a `portal` module next
//! to [`wlr`], started from the same [`CaptureOptions`].

// Declared for every platform; only Linux has capture so far.
#[cfg(not(target_os = "linux"))]
use goshview_media as _;

#[cfg(target_os = "linux")]
mod compositor;
#[cfg(target_os = "linux")]
mod error;
#[cfg(target_os = "linux")]
mod outputs;
#[cfg(target_os = "linux")]
pub mod wlr;

#[cfg(target_os = "linux")]
pub use compositor::{Compositor, CompositorKind, HYPRLAND_HEADLESS_NAME, HeadlessOutput};
#[cfg(target_os = "linux")]
pub use error::Error;

/// What to capture, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureOptions {
    /// The display's id; empty for the primary one.
    pub display_id: String,
    /// The most frames to deliver in a second. Zero means 60.
    pub max_fps: u32,
    /// Whether the pointer is drawn into the frames.
    pub show_cursor: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            display_id: String::new(),
            max_fps: 60,
            show_cursor: false,
        }
    }
}
