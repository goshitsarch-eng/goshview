//! What the host and the viewer say to each other: the HTTP signaling API and
//! the data channel messages.
//!
//! The formats are TailRemote's, so that either side also works with it.
#![forbid(unsafe_code)]

pub mod api;
pub mod desktop;
pub mod input;
pub mod keys;
