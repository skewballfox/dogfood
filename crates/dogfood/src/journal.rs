//! The journal of an update in progress.
//!
//! It lives at `$XDG_STATE_HOME/dogfood/updates/<leaf>.json` and is rewritten
//! atomically after every step, so `update --continue` and `abort` know
//! exactly where things stand.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{Strategy, write_atomic};
use crate::error::{Error, Result};

/// Where an update has got to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// Bringing branches up to date and checking them against local parents.
    Integrate,
    /// Repinning, committing and pushing, parents first.
    Publish,
}

/// Options an update was started with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateOptions {
    /// How branches are brought up to date.
    pub strategy: Strategy,
    /// Whether to go on to commit, repin and push once everything checks.
    pub push: bool,
    /// Whether to bring each branch up to date with its main branch first.
    /// Without it, the update only checks, repins, commits and pushes the
    /// chain as it stands.
    #[serde(default = "integrates")]
    pub integrate: bool,
    /// Projects (by name) whose branches become a single commit on main:
    /// their commits are only save points.
    #[serde(default)]
    pub squash: Vec<String>,
}

/// Journals written before [`UpdateOptions::integrate`] existed integrated.
fn integrates() -> bool {
    true
}

impl Default for UpdateOptions {
    fn default() -> Self {
        Self {
            strategy: Strategy::Auto,
            push: true,
            integrate: true,
            squash: Vec::new(),
        }
    }
}

/// One project's progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The project's name.
    pub name: String,
    /// Its work tree.
    pub root: PathBuf,
    /// The feature branch being updated.
    pub branch: String,
    /// Indices of its direct parents in the journal.
    pub parents: Vec<usize>,
    /// Where the branch pointed before the update began.
    pub original_head: String,
    /// The ref integrated from (`refs/remotes/upstream/main`).
    pub main_ref: String,
    /// The remote the branch is pushed to.
    pub push_remote: String,
    /// The remote branch's commit before the update, if it had been pushed.
    pub remote_before: Option<String>,
    /// How the branch is being brought up to date (`None` if it already was).
    pub strategy: Option<Strategy>,
    /// Whether the branch is to become a single commit.
    #[serde(default)]
    pub squash: bool,
    /// Whether the branch now contains its main branch.
    pub integrated: bool,
    /// Whether it has passed its check against its parents' local work.
    pub checked: bool,
    /// The commit pushed in the publish phase.
    pub published: Option<String>,
}

impl Entry {
    /// Whether publishing needs a force push (the branch was rebased or
    /// rebuilt after it had been pushed).
    #[must_use]
    pub fn rewrote_pushed_history(&self) -> bool {
        matches!(self.strategy, Some(Strategy::Rebase | Strategy::Soft))
            && self.remote_before.is_some()
    }
}

/// Why an update stopped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum StopReason {
    /// Integrating hit conflicts in these files.
    Conflict { files: Vec<PathBuf> },
    /// The project does not build against its updated parents.
    CheckFailed { diagnostics: String },
    /// Everything checks; `--no-push` asked to stop before publishing.
    Paused,
    /// The project's new commits are made but could not be signed (the key
    /// may be locked). Nothing was rewritten; continuing signs them.
    SigningFailed { message: String },
    /// A step failed outright.
    Failed { message: String },
}

/// Where an update stopped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stop {
    /// The project to start at (index into [`Journal::projects`]).
    pub project: usize,
    /// Why.
    pub reason: StopReason,
}

/// An update in progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    /// The project the update was run from.
    pub leaf: PathBuf,
    /// The current phase.
    pub phase: Phase,
    /// The options it was started with.
    pub options: UpdateOptions,
    /// Every project, parents first.
    pub projects: Vec<Entry>,
    /// Where it stopped, if it has.
    pub stopped: Option<Stop>,
}

impl Journal {
    /// Load the journal at `path`, if there is one.
    ///
    /// # Errors
    /// It exists but cannot be read or parsed.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| Error::Parse {
                    path: path.to_owned(),
                    message: e.to_string(),
                }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    /// Save atomically.
    ///
    /// # Errors
    /// It cannot be written.
    pub fn save(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| Error::Parse {
            path: path.to_owned(),
            message: e.to_string(),
        })?;
        write_atomic(path, &bytes)
    }

    /// Remove the journal at `path`.
    ///
    /// # Errors
    /// It exists but cannot be removed.
    pub fn remove(path: &Path) -> Result<()> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::io(path, e)),
            _ => Ok(()),
        }
    }

    /// The name of the project the update stopped at.
    #[must_use]
    pub fn stopped_at(&self) -> Option<&str> {
        self.stopped
            .as_ref()
            .map(|s| self.projects[s.project].name.as_str())
    }
}
