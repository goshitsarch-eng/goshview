//! The goshview host: shares this computer's screen with a viewer.
#![forbid(unsafe_code)]

mod audio;
pub mod backend;
pub mod files;
pub mod fit;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod pipeline;
#[cfg(target_os = "windows")]
pub mod windows;
