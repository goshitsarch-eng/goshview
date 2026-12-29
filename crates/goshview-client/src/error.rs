use std::fmt;

use goshview_rtc::session::SessionError;

#[derive(Debug)]
pub enum Error {
    /// The text does not name a host.
    Address(String),
    /// No answer came.
    Unreachable(String),
    /// The host said no.
    Refused {
        status: u16,
        message: String,
        /// One of [`goshview_proto::api::error_code`].
        code: Option<String>,
        /// The direct network token is needed, or the one given is wrong.
        auth_required: bool,
    },
    /// The answer made no sense.
    Protocol(String),
    Session(SessionError),
    Network(std::io::Error),
}

impl Error {
    pub fn needs_token(&self) -> bool {
        matches!(
            self,
            Self::Refused {
                auth_required: true,
                ..
            }
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Address(text) => write!(f, "“{text}” is not a host address"),
            Self::Unreachable(why) => write!(f, "the host did not answer: {why}"),
            Self::Refused { message, .. } => f.write_str(message),
            Self::Protocol(why) => write!(f, "the host's answer made no sense: {why}"),
            Self::Session(why) => write!(f, "the connection could not be set up: {why}"),
            Self::Network(why) => write!(f, "network error: {why}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<SessionError> for Error {
    fn from(error: SessionError) -> Self {
        Self::Session(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Network(error)
    }
}
