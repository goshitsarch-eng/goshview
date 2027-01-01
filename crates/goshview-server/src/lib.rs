//! The host's side of signaling: an HTTP server, who may use it, and the
//! sessions it admits.
//!
//! A port of TailRemote's host, which this stays compatible with on the wire;
//! the bodies are in [`goshview_proto::api`]. The server owns HTTP, the access
//! checks, the direct network token, `tailscale serve` and the settings.
//! Media and the desktop are behind the [`Backend`] trait.
//!
//! ```no_run
//! # fn run(backend: std::sync::Arc<dyn goshview_server::Backend>) -> std::io::Result<()> {
//! use goshview_server::{Server, ServerConfig};
//!
//! let server = Server::start(ServerConfig::default(), backend)?;
//! println!("Listening at {}", server.url());
//! # std::thread::park();
//! # Ok(())
//! # }
//! ```
//!
//! # Who may connect
//!
//! The main listener binds loopback only. It answers programs on the host that
//! know the key in `local.key`, and viewers on the tailnet whose requests
//! `tailscale serve` forwards. The optional direct network listener is plain
//! HTTP for the local network, protected by a token that has to be typed once.
//!
//! A password set with [`Settings::set_password`] is asked for on top of either,
//! of everyone but programs on the host.

#![forbid(unsafe_code)]

#[cfg(test)]
extern crate self as goshview_server;
#[cfg(test)]
mod test_clients;

mod access;
pub mod backend;
mod config;
mod http;
pub mod local;
mod pacer;
mod password;
mod peers;
mod proxy_peer;
mod ratelimit;
mod routes;
mod server;
pub mod service;
mod sessions;
pub mod settings;
pub mod tailscale;
pub mod token;
mod wol;

use std::sync::{Mutex, MutexGuard};

pub use backend::{Backend, CloseReason, Error, Session};
pub use config::{Limits, ServerConfig};
pub use peers::{Https, PeerRequest, PeerResponse, PeerTransport};
pub use server::{Server, ServerHandle, Services, direct_urls};
pub use settings::{DirectSettings, Settings};
pub use tailscale::Tailscale;
pub use wol::{Lan, SystemLan, look_around, wake_from_here};

/// Locks a mutex, carrying on if a thread panicked while holding it: nothing
/// here is left half changed.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
