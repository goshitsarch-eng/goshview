//! Screen capture and input through xdg-desktop-portal, for desktops that do
//! not implement the wlroots protocols: KDE Plasma and GNOME.
//!
//! A [`Portal`] holds the one sharing session. [`Portal::capture`] gives a
//! [`ScreenCapture`](goshview_media::ScreenCapture) fed by PipeWire, and
//! [`Portal::input`] an [`InputSink`](goshview_media::InputSink) that uses EIS
//! (libei) or the RemoteDesktop portal's `Notify` methods. The person at the
//! computer is asked once; a restore token keeps that answer.
//!
//! Only shared memory is asked of PipeWire: no DMA-BUF, no HDR.
//!
//! The library links `libpipewire-0.3`. Its tests must only talk to a private
//! bus and PipeWire: those that do are ignored unless run inside
//! `tools/headless.sh`.
#![cfg(target_os = "linux")]
#![deny(unsafe_code)]

mod bus;
mod capture;
mod cursor;
mod eis;
mod error;
mod gnome;
mod input;
mod keys;
mod portal;
#[allow(unsafe_code)]
mod pw;
mod session;
mod streams;
mod token;

pub use capture::PortalCapture;
pub use error::Error;
pub use input::PortalInput;
pub use portal::{Portal, PortalConfig};
