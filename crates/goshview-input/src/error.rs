use std::fmt;

/// Why input or the clipboard cannot be used.
#[derive(Debug)]
pub enum Error {
    /// There is no compositor to connect to.
    Connect(wayland_client::ConnectError),
    /// The compositor lacks this.
    Unsupported(&'static str),
    /// The connection broke, or the compositor refused a request.
    Wayland(String),
    /// The compositor, or a client being pasted from, did not answer in time.
    Timeout,
    /// More than [`crate::MAX_CLIPBOARD_BYTES`].
    TooLarge,
    /// The built-in keymap did not compile.
    Keymap,
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(error) => write!(f, "cannot connect to the compositor: {error}"),
            Self::Unsupported(what) => write!(f, "the compositor has no {what}"),
            Self::Wayland(error) => write!(f, "Wayland: {error}"),
            Self::Timeout => f.write_str("timed out"),
            Self::TooLarge => f.write_str("too much clipboard data"),
            Self::Keymap => f.write_str("cannot compile the keymap"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Connect(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
