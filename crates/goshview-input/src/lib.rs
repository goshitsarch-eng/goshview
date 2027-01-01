//! Input injection and clipboard for the goshview host.
//!
//! [`Dispatcher`] applies a viewer's messages to any [`InputSink`]. On Linux,
//! `WaylandInput` is that sink on a wlroots compositor, and `Clipboard` reads
//! and writes the clipboard there.
//!
//! Both connect to `$WAYLAND_DISPLAY`. Tests that use them are ignored by
//! default and run inside `tools/headless.sh`, so that they cannot type into
//! the desktop of whoever runs them.
#![deny(unsafe_code)]

mod dispatch;

#[cfg(target_os = "linux")]
mod clipboard;
#[cfg(target_os = "linux")]
mod connection;
#[cfg(target_os = "linux")]
mod error;
#[cfg(target_os = "linux")]
mod keyboard;
#[cfg(target_os = "linux")]
pub mod keycodes;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "windows")]
pub mod windows;

pub use dispatch::Dispatcher;

#[cfg(not(target_os = "linux"))]
pub const MAX_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;

#[cfg(target_os = "linux")]
pub use clipboard::{Clipboard, Contents, MAX_CLIPBOARD_BYTES};
#[cfg(target_os = "linux")]
pub use error::Error;
#[cfg(target_os = "linux")]
pub use keyboard::find_key;
#[cfg(target_os = "linux")]
pub use wayland::WaylandInput;

// A host injects and reads the clipboard from whichever thread has the message.
#[cfg(target_os = "linux")]
const _: () = {
    const fn send<T: Send>() {}
    const fn sync<T: Sync>() {}
    send::<WaylandInput>();
    send::<Clipboard>();
    sync::<Clipboard>();
};
