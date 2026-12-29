//! The viewer's connection to a host: finding it, talking to its HTTP API and
//! running the WebRTC session.
#![forbid(unsafe_code)]

mod address;
mod call;
pub mod discover;
mod error;
mod host;

pub use address::{Address, Route};
pub use call::{Call, CallOptions, candidates};
pub use error::Error;
pub use host::Host;
