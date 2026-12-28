//! Errors raised by the library.

use std::path::PathBuf;

/// Everything that can go wrong while rebuilding a branch.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The branch's history can't be rebuilt faithfully. Nothing was
    /// changed: a finished merge is still there.
    #[error("{0}")]
    Unsupported(String),
    /// The request doesn't make sense in the current state.
    #[error("{0}")]
    Usage(String),
    /// Git exited unsuccessfully.
    #[error("`{command}` failed in {dir}:\n{stderr}")]
    Command {
        command: String,
        dir: PathBuf,
        stderr: String,
    },
    /// Git answered in a form this crate doesn't understand.
    #[error("unexpected output from `{0}`")]
    Output(&'static str),
    /// Starting git, or using a temporary file, failed.
    #[error("{what}: {source}")]
    Io {
        what: &'static str,
        #[source]
        source: std::io::Error,
    },
}

impl Error {
    pub(crate) fn io(what: &'static str) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Io { what, source }
    }
}

/// The library's result type.
pub type Result<T, E = Error> = std::result::Result<T, E>;
