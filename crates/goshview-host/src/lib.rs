//! The goshview host: shares this computer's screen with a viewer.
#![forbid(unsafe_code)]

pub mod backend;
pub mod fit;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod pipeline;
