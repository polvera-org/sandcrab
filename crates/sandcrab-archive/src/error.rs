//! The error type of this crate (no `thiserror`: the crate stays a leaf).

use std::{fmt, io};

/// Why an archive, a tree or a pattern was refused.
#[derive(Debug)]
pub enum Error {
    /// The archive breaks a format or limit rule; nothing of it may be used.
    Rejected(String),
    /// An entry would be written outside the target directory.
    PathEscape(String),
    /// The unpack target is not an existing, empty directory.
    InvalidTarget(String),
    /// An ignore pattern is not usable.
    InvalidPattern(String),
    /// A tree is over a limit before anything was sent.
    LimitExceeded(String),
    Io(io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(m) => write!(f, "archive rejected: {m}"),
            Self::PathEscape(m) => write!(f, "archive rejected: entry {m}"),
            Self::InvalidTarget(m) | Self::LimitExceeded(m) => f.write_str(m),
            Self::InvalidPattern(m) => write!(f, "invalid ignore pattern: {m}"),
            Self::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
