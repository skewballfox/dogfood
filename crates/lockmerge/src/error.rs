//! Errors raised by the library.

use std::path::PathBuf;

/// Everything that can go wrong while merging lock files.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A lock file could not be understood.
    #[error("{what}: {message}")]
    Parse { what: String, message: String },
    /// An external program (git or cargo) exited unsuccessfully.
    #[error("`{command}` failed in {dir}:\n{stderr}")]
    Command {
        command: String,
        dir: PathBuf,
        stderr: String,
    },
    /// Reading or writing a file, or starting a program, failed.
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl Error {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// The library's result type.
pub type Result<T, E = Error> = std::result::Result<T, E>;
