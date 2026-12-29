use std::fmt;

/// What can go wrong listing displays, managing outputs or starting capture.
#[derive(Debug)]
pub enum Error {
    /// `swaymsg` or `hyprctl` could not be run, failed or answered nonsense.
    Command(String),
    /// The Wayland connection failed.
    Wayland(String),
    /// The compositor cannot do what was asked.
    Unsupported(&'static str),
    /// There is no output to capture.
    NoOutput,
    /// The named display is not a headless output that may be removed.
    NotRemovable(String),
    /// The compositor did not apply a change in time.
    Timeout(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command(what) => write!(f, "compositor command failed: {what}"),
            Self::Wayland(what) => write!(f, "Wayland: {what}"),
            Self::Unsupported(what) => write!(f, "not supported: {what}"),
            Self::NoOutput => f.write_str("no display to capture"),
            Self::NotRemovable(name) => write!(f, "{name:?} is not a removable headless display"),
            Self::Timeout(what) => write!(f, "timed out waiting for {what}"),
        }
    }
}

impl std::error::Error for Error {}
