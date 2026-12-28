//! Errors raised by the library.

use std::path::{Path, PathBuf};

/// Everything that can go wrong while driving a chain of projects.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A git operation failed in the named backend.
    #[error("git ({backend}) in {repo}: {message}")]
    Git {
        backend: &'static str,
        repo: PathBuf,
        message: String,
    },
    /// No backend implements the operation (or none could perform it here).
    #[error("no git backend can {op} in {repo}")]
    Unsupported { op: &'static str, repo: PathBuf },
    /// An external program exited unsuccessfully.
    #[error("`{command}` failed in {dir}:\n{stderr}")]
    Command {
        command: String,
        dir: PathBuf,
        stderr: String,
    },
    /// Reading or writing a file failed.
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// `cargo metadata` failed.
    #[error("cargo metadata in {path}: {source}")]
    Metadata {
        path: PathBuf,
        #[source]
        source: cargo_metadata::Error,
    },
    /// A manifest or state file could not be understood.
    #[error("{path}: {message}")]
    Parse { path: PathBuf, message: String },
    /// The chain of projects could not be worked out.
    #[error("{0}")]
    Graph(String),
    /// A project has uncommitted changes where a clean tree is needed.
    #[error("{project} has uncommitted changes; commit or stash them first")]
    Dirty { project: String },
    /// A git operation was left in progress in a project.
    #[error(
        "{project} has a {operation} in progress; finish it (or `git {operation} --abort`) first"
    )]
    InProgress { project: String, operation: String },
    /// Resolving lock-file conflicts failed.
    #[error(transparent)]
    Lockfile(#[from] lockmerge::Error),
    /// Comparing a conflicted file's sides failed.
    #[error(transparent)]
    Formatting(#[from] fmtmerge::Error),
    /// Rebuilding a merged branch failed.
    #[error(transparent)]
    SoftRebase(#[from] softrebase::Error),
    /// The request does not make sense in the current state.
    #[error("{0}")]
    Usage(String),
    /// A check's path patches went unused: cargo still resolves the
    /// packages from git, so it would check against those instead.
    #[error("{}", unused_patches(.dir, .patches))]
    UnusedPatch {
        /// The workspace.
        dir: PathBuf,
        /// The patches, with the versions involved.
        patches: Vec<crate::cargo::UnusedPatch>,
    },
}

fn unused_patches(dir: &Path, patches: &[crate::cargo::UnusedPatch]) -> String {
    let list: Vec<String> = patches
        .iter()
        .map(|p| {
            format!(
                "  `{}`: {} in the local clone, but {} locked from git",
                p.package, p.patched, p.locked
            )
        })
        .collect();
    format!(
        "in {}, cargo didn't use the local clone of:\n{}\n\
         it would check against the git copies instead, even after relocking them; \
         a version requirement on them likely excludes the local version",
        dir.display(),
        list.join("\n")
    )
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
