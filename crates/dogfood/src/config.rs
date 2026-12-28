//! Configuration and where dogfood keeps its files.
//!
//! The library never reads the environment itself: the binary resolves
//! [`Paths`] (following the XDG base directory spec) and loads [`Config`],
//! then hands both in.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// How a feature branch is brought up to date with its project's main branch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// Rebase when it is safe (the branch was never pushed, or was pushed
    /// only to your fork and holds no one else's commits); merge otherwise.
    #[default]
    Auto,
    /// Always rebase (pushed branches are then force-pushed with a lease).
    Rebase,
    /// Always merge.
    Merge,
    /// As [`Auto`](Self::Auto), but where that would rebase, merge once and
    /// then replay the branch's commits onto main, to end at exactly the
    /// merged tree (see [`softrebase`]).
    Soft,
}

/// User configuration, read from `$XDG_CONFIG_HOME/dogfood/config.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    /// Directories whose immediate children are scanned for local clones of
    /// git dependencies. Defaults to `~/Workspace` (set by the binary).
    pub search_roots: Vec<PathBuf>,
    /// Remotes that hold a project's main branch, in order of preference.
    pub main_remotes: Vec<String>,
    /// The remote feature branches are pushed to when the branch has no
    /// push remote configured.
    pub fork_remote: String,
    /// Prefix for branches `start` creates when no name is given.
    pub branch_prefix: String,
    /// Default integration strategy.
    pub strategy: Strategy,
    /// How projects are built.
    pub cargo: CargoConfig,
    /// Resolve conflicts in `Cargo.lock` files while integrating (merge the
    /// packages, relock against the merged manifests, carry on); stop only
    /// for what's left.
    pub resolve_lockfiles: bool,
    /// Resolve a conflicted file whole when one side changed it only in
    /// formatting (layout, comment wrapping) and the other for real: it
    /// takes the other side. Only for conflicts git has just stopped on, in
    /// languages [`fmtmerge`] knows.
    pub resolve_formatting: bool,
    /// Under [`Strategy::Auto`], when a rebase stops on conflicts nothing
    /// above settles, start over as [`Strategy::Soft`] does, so they are
    /// resolved once rather than at every commit that hits them.
    pub soft_rebase: bool,
    /// Per-project overrides, keyed by project name (its directory name).
    pub projects: BTreeMap<String, ProjectConfig>,
}

/// Settings for one project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ProjectConfig {
    /// Replaces `cargo.check-args` for this project.
    pub check_args: Option<Vec<String>>,
    /// Added to `cargo.env` for this project.
    pub env: BTreeMap<String, String>,
    /// Settings for the project's other cargo workspaces (each a
    /// `Cargo.toml` with a `[workspace]` table of its own, below the root),
    /// keyed by directory relative to the work tree: `"validation"`.
    pub workspaces: BTreeMap<PathBuf, WorkspaceConfig>,
}

/// Settings for one of a project's other cargo workspaces.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct WorkspaceConfig {
    /// Leave it alone: never load, check, repin or relock it.
    pub skip: bool,
    /// Replaces `cargo.check-args` for it. The project's own `check-args`
    /// are its root workspace's, and don't apply.
    pub check_args: Option<Vec<String>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            search_roots: Vec::new(),
            main_remotes: vec!["upstream".into(), "origin".into()],
            fork_remote: "origin".into(),
            branch_prefix: "dgfd/".into(),
            strategy: Strategy::Auto,
            cargo: CargoConfig::default(),
            resolve_lockfiles: true,
            resolve_formatting: true,
            soft_rebase: true,
            projects: BTreeMap::new(),
        }
    }
}

/// How cargo is run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct CargoConfig {
    /// The cargo program.
    pub program: PathBuf,
    /// Arguments that check a project builds (`--message-format=json` and the
    /// temporary patches are added).
    pub check_args: Vec<String>,
    /// Extra environment for every cargo invocation.
    pub env: BTreeMap<String, String>,
}

impl Default for CargoConfig {
    fn default() -> Self {
        Self {
            program: "cargo".into(),
            check_args: vec!["check".into(), "--all-targets".into()],
            env: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Load the config at `path`, or the defaults if there is no file.
    ///
    /// # Errors
    /// The file exists but cannot be read or parsed.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| Error::Parse {
                path: path.to_owned(),
                message: e.to_string(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Error::io(path, e)),
        }
    }
}

/// Where dogfood reads configuration and keeps state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// `$XDG_CONFIG_HOME/dogfood`.
    pub config_dir: PathBuf,
    /// `$XDG_STATE_HOME/dogfood`: the project registry and update journals.
    pub state_dir: PathBuf,
}

impl Paths {
    /// Resolve the directories from environment variables, as the XDG base
    /// directory spec describes: `$XDG_CONFIG_HOME` (default `~/.config`) and
    /// `$XDG_STATE_HOME` (default `~/.local/state`). Relative values are
    /// ignored, as the spec requires.
    ///
    /// # Errors
    /// Neither the XDG variable nor `$HOME` is set.
    pub fn from_env(var: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let absolute = |name: &str| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
        let home = || {
            absolute("HOME")
                .ok_or_else(|| Error::Usage("neither XDG directories nor $HOME are set".into()))
        };
        let config = match absolute("XDG_CONFIG_HOME") {
            Some(p) => p,
            None => home()?.join(".config"),
        };
        let state = match absolute("XDG_STATE_HOME") {
            Some(p) => p,
            None => home()?.join(".local/state"),
        };
        Ok(Self {
            config_dir: config.join("dogfood"),
            state_dir: state.join("dogfood"),
        })
    }

    /// The config file.
    #[must_use]
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// The registry of projects and the links between them.
    #[must_use]
    pub fn registry_file(&self) -> PathBuf {
        self.state_dir.join("registry.toml")
    }

    /// The journal of an update run from `leaf`.
    #[must_use]
    pub fn journal_file(&self, leaf: &Path) -> PathBuf {
        let slug: String = leaf
            .to_string_lossy()
            .trim_start_matches('/')
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '%'
                }
            })
            .collect();
        self.state_dir.join("updates").join(format!("{slug}.json"))
    }
}

/// Write `contents` to `path` atomically (write a sibling, then rename).
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, contents).map_err(|e| Error::io(&tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| Error::io(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_defaults_and_overrides() {
        let p = Paths::from_env(|k| (k == "HOME").then(|| "/home/u".into())).unwrap();
        assert_eq!(
            p.config_file(),
            Path::new("/home/u/.config/dogfood/config.toml")
        );
        assert_eq!(p.state_dir, Path::new("/home/u/.local/state/dogfood"));

        let p = Paths::from_env(|k| match k {
            "XDG_STATE_HOME" => Some("/s".into()),
            "XDG_CONFIG_HOME" => Some("relative/ignored".into()),
            "HOME" => Some("/h".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(p.state_dir, Path::new("/s/dogfood"));
        assert_eq!(p.config_dir, Path::new("/h/.config/dogfood"));
    }

    #[test]
    fn config_parses_partial_files() {
        let c: Config =
            toml::from_str("strategy = \"merge\"\n[cargo]\ncheck-args = [\"check\"]\n").unwrap();
        assert_eq!(c.strategy, Strategy::Merge);
        assert_eq!(c.cargo.check_args, ["check"]);
        assert_eq!(c.fork_remote, "origin");
    }
}
