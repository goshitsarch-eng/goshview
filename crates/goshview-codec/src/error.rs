use std::error::Error;
use std::fmt;

use crate::Backend;
use crate::convert::FrameError;

/// Why an encoder could not be made or could not do what was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    /// No software backend can do what the configuration asks.
    Unsupported(&'static str),
    /// A backend's library is missing or refused to start.
    Start(&'static str),
    /// Every backend that was tried failed, each with its reason.
    NoBackend(Vec<(Backend, Box<EncodeError>)>),
    /// The frame could not be read.
    Frame(FrameError),
    /// The codec library returned `code`.
    Library { operation: &'static str, code: i32 },
    /// What a hardware encoder made cannot be sent.
    Output(&'static str),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(why) | Self::Start(why) | Self::Output(why) => f.write_str(why),
            Self::NoBackend(tried) => {
                f.write_str("no video encoder could be started")?;
                for (backend, why) in tried {
                    write!(f, "; {}: {why}", backend.name())?;
                }
                Ok(())
            }
            Self::Frame(why) => why.fmt(f),
            Self::Library { operation, code } => {
                write!(f, "the codec library failed to {operation} (code {code})")
            }
        }
    }
}

impl Error for EncodeError {}
