use std::fmt;

/// Why the portal could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The session bus, or the portal on it, could not be reached.
    Bus(String),
    /// This desktop's portal cannot do what is needed.
    Unavailable(&'static str),
    /// The person at the computer said no, or closed the dialog.
    Denied(&'static str),
    /// The portal reported a failure at one step.
    Failed { step: &'static str, reason: String },
    /// The portal did not answer in time.
    TimedOut(&'static str),
    /// Nobody was waiting for the session any more.
    Cancelled,
    /// The video stream could not be set up, or broke.
    PipeWire(String),
    /// Nothing that is being shared has this display id.
    NotShared(String),
    /// Sharing was stopped from the desktop.
    Stopped,
    /// The displays could not be listed.
    Displays(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bus(e) => write!(f, "the desktop portal cannot be reached: {e}"),
            Self::Unavailable(what) => write!(f, "this desktop's portal has no {what}"),
            Self::Denied(step) => write!(f, "screen sharing was refused at the {step} step"),
            Self::Failed { step, reason } => write!(f, "the portal's {step} step failed: {reason}"),
            Self::TimedOut(step) => write!(f, "the portal's {step} step was not answered in time"),
            Self::Cancelled => f.write_str("screen sharing was no longer wanted"),
            Self::PipeWire(e) => write!(f, "the screen's video stream failed: {e}"),
            Self::NotShared(id) => write!(f, "the display {id} is not being shared"),
            Self::Stopped => f.write_str("screen sharing was stopped on the computer"),
            Self::Displays(e) => write!(f, "cannot list displays: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<zbus::Error> for Error {
    fn from(error: zbus::Error) -> Self {
        Self::Bus(error.to_string())
    }
}
