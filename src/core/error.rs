//! One error type for `core`. Every variant names its cause.

use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum Error {
    /// A file system call failed on `path`.
    Io { op: &'static str, path: PathBuf, source: std::io::Error },
    /// A write was attempted while the process-wide shadow flag is set.
    Shadow { op: &'static str, path: PathBuf },
    /// Bad or unknown config key, or bad value; the text names the key.
    Config(String),
    /// A job record file or value that cannot be used.
    Record(String),
    /// A time, duration or size text that cannot be read.
    Parse(String),
    /// Anything else that makes a step impossible (names the cause).
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn io(op: &'static str, path: &Path, source: std::io::Error) -> Self {
        Error::Io { op, path: path.to_path_buf(), source }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { op, path, source } => write!(f, "cannot {op} {}: {source}", path.display()),
            Error::Shadow { op, path } => {
                write!(f, "shadow mode: refused to {op} {}", path.display())
            }
            Error::Config(m) => write!(f, "config: {m}"),
            Error::Record(m) | Error::Parse(m) | Error::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
