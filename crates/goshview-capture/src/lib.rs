//! Screen capture for the goshview host.
//!
//! On Linux, [`Compositor`] lists displays and manages headless outputs on
//! sway and Hyprland, and [`wlr::WlrCapture`] captures one output through
//! `wlr-screencopy`, delivering frames through
//! [`ScreenCapture`](goshview_media::ScreenCapture).
//!
//! Desktops without `wlr-screencopy` (KDE Plasma, GNOME) are captured by the
//! `goshview-portal` crate, started from the same [`CaptureOptions`].
//! [`protocols`] says which of the two a Wayland session needs.

// Declared for every platform; other platforms do not have capture yet.
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
use goshview_media as _;

#[cfg(target_os = "linux")]
mod compositor;
#[cfg(target_os = "linux")]
mod error;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "linux")]
mod outputs;
pub mod pacing;
#[cfg(target_os = "linux")]
mod protocols;
#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(target_os = "linux")]
pub mod wlr;

#[cfg(target_os = "linux")]
pub use compositor::{Compositor, CompositorKind, HYPRLAND_HEADLESS_NAME, HeadlessOutput};
#[cfg(target_os = "linux")]
pub use error::Error;
#[cfg(target_os = "linux")]
pub use protocols::{Protocols, protocols};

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
