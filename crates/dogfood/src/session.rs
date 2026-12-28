//! The entry point: a [`Dogfood`] session bundles configuration, the paths
//! state lives under, and the project registry.

use std::path::{Path, PathBuf};

use crate::cargo::Cargo;
use crate::config::{Config, Paths};
use crate::error::Result;
use crate::git::Repo;
use crate::graph::Chain;
use crate::registry::Registry;

/// Progress reported while working.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Resolving a project's workspaces with cargo.
    Loading { project: String },
    /// The chain was resolved, parents first.
    Discovered { projects: Vec<String> },
    /// Fetching a remote.
    Fetching { project: String, remote: String },
    /// The branch already contains its main branch.
    UpToDate { project: String },
    /// Bringing the branch up to date.
    Integrating {
        project: String,
        strategy: crate::Strategy,
        onto: String,
        reason: String,
    },
    /// A conflicted lock file was resolved and staged.
    LockfileResolved { project: String, path: PathBuf },
    /// A conflicted file one side had only reformatted took the other side
    /// whole, and was staged.
    FormattingResolved {
        project: String,
        path: PathBuf,
        took: fmtmerge::Side,
    },
    /// The merged branch's commits were replayed onto main (or `squashed`
    /// into one), ending at the same tree.
    Rebuilt {
        project: String,
        squashed: bool,
        result: softrebase::Rebuilt,
    },
    /// The branch's commits couldn't be replayed, so it stays merged.
    MergeKept { project: String, reason: String },
    /// Checking the project builds (its root workspace, or `workspace`, one
    /// of its others); `patched` packages come from local clones.
    Checking {
        project: String,
        workspace: Option<PathBuf>,
        patched: usize,
    },
    /// Cargo wrote `line` to stderr while checking (or first relocking) the
    /// project's root workspace, or `workspace`. Sent as cargo runs.
    CargoOutput {
        project: String,
        workspace: Option<PathBuf>,
        line: String,
    },
    /// To resolve, packages (`name@version`) were updated in the lock of
    /// the project's root workspace, or of `workspace`: a newer requirement
    /// on each conflicted with its locked version. `kept` says whether the
    /// lock keeps the update (a check against local clones restores it).
    LockUpdated {
        project: String,
        workspace: Option<PathBuf>,
        packages: Vec<String>,
        kept: bool,
    },
    /// The check passed.
    Checked {
        project: String,
        workspace: Option<PathBuf>,
    },
    /// Pins to these parents were moved to their new commits.
    Repinned {
        project: String,
        parents: Vec<String>,
    },
    /// A commit was made.
    Committed {
        project: String,
        sha: String,
        message: String,
    },
    /// The branch's new commits were signed; `commits` were re-created.
    Signed { project: String, commits: usize },
    /// A branch was pushed.
    Pushed {
        project: String,
        remote: String,
        branch: String,
        forced: bool,
    },
    /// Nothing to push.
    AlreadyPushed { project: String },
}

/// Receives [`Event`]s.
pub trait Observer {
    /// Called for each event.
    fn on(&mut self, event: Event);
}

impl<F: FnMut(Event)> Observer for F {
    fn on(&mut self, event: Event) {
        self(event);
    }
}

/// Ignores every event.
pub struct Quiet;

impl Observer for Quiet {
    fn on(&mut self, _: Event) {}
}

/// A dogfood session.
#[derive(Debug)]
pub struct Dogfood {
    /// User configuration.
    pub config: Config,
    /// Where state lives.
    pub paths: Paths,
    /// Links between projects.
    pub registry: Registry,
    pub(crate) cargo: Cargo,
}

impl Dogfood {
    /// A session with `config`, keeping state under `paths`.
    ///
    /// # Errors
    /// The registry exists but cannot be read.
    pub fn new(config: Config, paths: Paths) -> Result<Self> {
        let registry = Registry::load(&paths.registry_file())?;
        let cargo = Cargo::new(config.cargo.clone(), config.projects.clone());
        Ok(Self {
            config,
            paths,
            registry,
            cargo,
        })
    }

    /// The cargo runner.
    #[must_use]
    pub fn cargo(&self) -> &Cargo {
        &self.cargo
    }

    /// The root of the project containing `path`.
    ///
    /// # Errors
    /// `path` is not in a git work tree.
    pub fn project_root(path: &Path) -> Result<PathBuf> {
        Ok(Repo::open(path)?.root().to_owned())
    }

    /// The chain `leaf` builds on.
    ///
    /// # Errors
    /// See [`Chain::discover`].
    pub fn discover(&self, leaf: &Path) -> Result<Chain> {
        Chain::discover(leaf, &self.config, &self.registry, &self.cargo)
    }

    pub(crate) fn save_registry(&self) -> Result<()> {
        self.registry.save(&self.paths.registry_file())
    }
}
