//! Running cargo: metadata, and checks with temporary path patches.
//!
//! Cargo is run as a program. The `cargo` crate is heavy and its API is not
//! stable, and `cargo metadata` and `--message-format=json` are the
//! supported machine interfaces.

use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use cargo_metadata::{Message, Metadata, MetadataCommand, diagnostic::DiagnosticLevel};

use std::collections::BTreeMap;

use crate::config::{CargoConfig, ProjectConfig, WorkspaceConfig};
use crate::error::{Error, Result};

/// Replace `package` from the git `source` with the crate at `path`, for one
/// cargo invocation only (`--config 'patch."<source>".<package>.path=...'`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PathPatch {
    /// The source key as cargo spells it: a git URL, or `crates-io`.
    pub source: String,
    /// The package.
    pub package: String,
    /// The package's directory in the parent's local clone.
    pub path: PathBuf,
}

impl PathPatch {
    fn config_arg(&self) -> String {
        format!(
            "patch.{}.{}.path={}",
            quote(&self.source),
            quote(&self.package),
            quote(&self.path.to_string_lossy())
        )
    }
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A cargo workspace of a project: where cargo runs, and whose settings
/// apply.
#[derive(Clone, Copy, Debug)]
pub struct At<'a> {
    /// The project's work tree.
    pub project: &'a Path,
    /// The workspace's directory, relative to the work tree; empty for the
    /// root workspace.
    pub workspace: &'a Path,
}

impl<'a> At<'a> {
    /// The root workspace of the project at `project`.
    #[must_use]
    pub fn root(project: &'a Path) -> Self {
        Self {
            project,
            workspace: Path::new(""),
        }
    }

    /// The workspace's directory.
    #[must_use]
    pub fn dir(&self) -> PathBuf {
        self.project.join(self.workspace)
    }

    fn is_root(&self) -> bool {
        self.workspace.as_os_str().is_empty()
    }
}

/// The outcome of a check.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// Whether cargo succeeded.
    pub success: bool,
    /// Rendered compiler errors.
    pub errors: Vec<String>,
    /// Cargo's own output (resolution failures land here, not in `errors`).
    pub stderr: String,
}

impl CheckReport {
    /// The most useful explanation of a failure: compiler errors if there
    /// are any, else the tail of cargo's output.
    #[must_use]
    pub fn diagnostics(&self) -> String {
        if self.errors.is_empty() {
            let lines: Vec<&str> = self.stderr.lines().collect();
            lines[lines.len().saturating_sub(40)..].join("\n")
        } else {
            self.errors.join("\n")
        }
    }
}

/// Runs cargo as configured.
#[derive(Clone, Debug)]
pub struct Cargo {
    config: CargoConfig,
    projects: BTreeMap<String, ProjectConfig>,
}

impl Cargo {
    /// A runner for `config`, with per-project overrides keyed by the
    /// project's directory name.
    #[must_use]
    pub fn new(config: CargoConfig, projects: BTreeMap<String, ProjectConfig>) -> Self {
        Self { config, projects }
    }

    fn project(&self, root: &Path) -> Option<&ProjectConfig> {
        let name = root.file_name()?.to_str()?;
        self.projects.get(name)
    }

    /// The settings for the workspace at `workspace` (relative to its work
    /// tree) of the project at `root`, if any are configured.
    #[must_use]
    pub fn workspace_config(&self, root: &Path, workspace: &Path) -> Option<&WorkspaceConfig> {
        self.project(root)?.workspaces.get(workspace)
    }

    fn env(&self, root: &Path) -> BTreeMap<&String, &String> {
        let mut env: BTreeMap<_, _> = self.config.env.iter().collect();
        if let Some(p) = self.project(root) {
            env.extend(&p.env);
        }
        env
    }

    /// How lockmerge should run cargo for the project at `root`.
    pub(crate) fn lockmerge(&self, root: &Path) -> lockmerge::Cargo {
        lockmerge::Cargo {
            program: self.config.program.clone(),
            env: self
                .env(root)
                .into_iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }

    /// `cargo metadata` for the workspace `at`, with dependencies resolved
    /// (so git dependencies show their sources). `Cargo.lock` is left as it
    /// was.
    ///
    /// # Errors
    /// Cargo fails, for instance because a git dependency cannot be fetched.
    pub fn metadata(&self, at: At<'_>) -> Result<Metadata> {
        let dir = at.dir();
        let mut cmd = MetadataCommand::new();
        cmd.cargo_path(&self.config.program)
            .current_dir(&dir)
            .manifest_path(dir.join("Cargo.toml"));
        for (k, v) in self.env(at.project) {
            cmd.env(k, v);
        }
        let guard = LockGuard::new(&dir)?;
        let metadata = cmd.exec().map_err(|source| Error::Metadata {
            path: dir.clone(),
            source,
        });
        guard.restore()?;
        metadata
    }

    /// Check the workspace `at` builds, with `patches` applied: with its own
    /// `check-args`, else (the root workspace) the project's, else
    /// `cargo.check-args`.
    ///
    /// When `keep_lock` is false, `Cargo.lock` is restored afterwards, so a
    /// patched check leaves no trace in the tree. A lock file that did not
    /// exist before is never kept.
    ///
    /// # Errors
    /// Cargo cannot be started, or the lock file cannot be restored.
    pub fn check(&self, at: At<'_>, patches: &[PathPatch], keep_lock: bool) -> Result<CheckReport> {
        let dir = at.dir();
        let guard = LockGuard::new(&dir)?;
        let guard = (!keep_lock || guard.original.is_none()).then_some(guard);
        let mut cmd = Command::new(&self.config.program);
        let args = self
            .workspace_config(at.project, at.workspace)
            .and_then(|w| w.check_args.as_ref())
            .or_else(|| {
                at.is_root()
                    .then(|| self.project(at.project)?.check_args.as_ref())
                    .flatten()
            })
            .unwrap_or(&self.config.check_args);
        cmd.current_dir(&dir)
            .args(args)
            .arg("--message-format=json-diagnostic-rendered-ansi")
            .envs(self.env(at.project))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for p in patches {
            cmd.arg("--config").arg(p.config_arg());
        }
        tracing::debug!(?cmd, "checking");
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::io(&self.config.program, e))?;
        let stderr = child.stderr.take().map(|mut s| {
            std::thread::spawn(move || {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut s, &mut buf).ok();
                buf
            })
        });
        let mut errors = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            for message in Message::parse_stream(BufReader::new(stdout)) {
                let Ok(Message::CompilerMessage(m)) = message else {
                    continue;
                };
                if matches!(
                    m.message.level,
                    DiagnosticLevel::Error | DiagnosticLevel::Ice
                ) {
                    errors.push(m.message.rendered.unwrap_or(m.message.message));
                }
            }
        }
        let status = child
            .wait()
            .map_err(|e| Error::io(&self.config.program, e))?;
        let stderr = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
        if let Some(guard) = guard {
            guard.restore()?;
        }
        Ok(CheckReport {
            success: status.success(),
            errors,
            stderr,
        })
    }
}

/// Puts `Cargo.lock` back the way it was.
struct LockGuard {
    path: PathBuf,
    original: Option<Vec<u8>>,
}

impl LockGuard {
    fn new(root: &Path) -> Result<Self> {
        let path = root.join("Cargo.lock");
        let original = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::io(&path, e)),
        };
        Ok(Self { path, original })
    }

    fn restore(self) -> Result<()> {
        match &self.original {
            Some(bytes) => std::fs::write(&self.path, bytes).map_err(|e| Error::io(&self.path, e)),
            None => match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::io(&self.path, e)),
                _ => Ok(()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_args_are_quoted() {
        let p = PathPatch {
            source: "https://github.com/tracel-ai/cubecl".into(),
            package: "cubecl-core".into(),
            path: "/w/cubecl/crates/cubecl-core".into(),
        };
        assert_eq!(
            p.config_arg(),
            r#"patch."https://github.com/tracel-ai/cubecl"."cubecl-core".path="/w/cubecl/crates/cubecl-core""#
        );
    }
}
