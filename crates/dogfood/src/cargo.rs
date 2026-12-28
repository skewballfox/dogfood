//! Running cargo: metadata, and checks with temporary path patches.
//!
//! Cargo is run as a program. The `cargo` crate is heavy and its API is not
//! stable, and `cargo metadata` and `--message-format=json` are the
//! supported machine interfaces.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use cargo_metadata::{Message, Metadata, MetadataCommand, diagnostic::DiagnosticLevel};

use std::collections::{BTreeMap, BTreeSet};

use crate::config::{CargoConfig, ProjectConfig, WorkspaceConfig};
use crate::error::{Error, Result};
use crate::url::split_git_source;

/// How many packages a check updates, at most, to get past resolver
/// conflicts before it reports the conflict.
const RESOLVER_RETRIES: usize = 5;

/// A path patch cargo left unused: the package still resolves from git.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnusedPatch {
    /// The package.
    pub package: String,
    /// The version locked from git, which the build would use.
    pub locked: String,
    /// The version in the local clone, which it should have used.
    pub patched: String,
}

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
    /// Packages (`name@version`) updated in `Cargo.lock` because a newer
    /// requirement on them conflicted with the locked version.
    pub updated: Vec<String>,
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

    /// [`metadata`](Self::metadata) for each of `workspaces`, several at a
    /// time; the results are in the same order.
    pub(crate) fn metadata_all(&self, workspaces: &[At<'_>]) -> Vec<Result<Metadata>> {
        let threads = std::thread::available_parallelism()
            .map_or(1, std::num::NonZero::get)
            .min(workspaces.len());
        let next = AtomicUsize::new(0);
        let work = || {
            let mut done = Vec::new();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(at) = workspaces.get(i) else {
                    return done;
                };
                done.push((i, self.metadata(*at)));
            }
        };
        let mut results: Vec<_> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..threads).map(|_| s.spawn(work)).collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().expect("loading metadata doesn't panic"))
                .collect()
        });
        results.sort_by_key(|(i, _)| *i);
        results.into_iter().map(|(_, r)| r).collect()
    }

    /// Check the workspace `at` builds, with `patches` applied: with its own
    /// `check-args`, else (the root workspace) the project's, else
    /// `cargo.check-args`.
    ///
    /// With `patches`, the packages they replace are first relocked against
    /// them (`cargo update -p name@locked-version`): a lock still pinning an
    /// older version from git would leave a patch to a newer version unused,
    /// and the check would build the git copy. A patch cargo still leaves
    /// unused is an error, not a build failure.
    ///
    /// When resolving fails with `failed to select a version for <pkg>`
    /// (a newer requirement conflicts with the locked version), `<pkg>` is
    /// updated and the check tried again, a few times at most; see
    /// [`CheckReport::updated`].
    ///
    /// `Cargo.lock` is restored afterwards, so the check leaves no trace in
    /// the tree, unless `keep_lock` is set and there are no `patches`: a lock
    /// resolved against path patches is never kept. A lock file that did not
    /// exist before is never kept either.
    ///
    /// # Errors
    /// Cargo cannot be started, the lock file cannot be read or restored, or
    /// a patch replaces a package cargo still resolves from git
    /// ([`Error::UnusedPatch`]).
    pub fn check(&self, at: At<'_>, patches: &[PathPatch], keep_lock: bool) -> Result<CheckReport> {
        self.check_with(at, patches, keep_lock, &mut |_| {})
    }

    /// [`check`](Self::check), passing each line cargo writes to stderr to
    /// `on_line` as it is written.
    pub(crate) fn check_with(
        &self,
        at: At<'_>,
        patches: &[PathPatch],
        keep_lock: bool,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<CheckReport> {
        let dir = at.dir();
        let guard = LockGuard::new(&dir)?;
        let keep = keep_lock && patches.is_empty() && guard.original.is_some();
        let report = self.check_relocked(at, &dir, patches, on_line);
        let restored = if keep { Ok(()) } else { guard.restore() };
        let report = report?;
        restored?;
        Ok(report)
    }

    /// [`check`](Self::check), but for restoring the lock.
    fn check_relocked(
        &self,
        at: At<'_>,
        dir: &Path,
        patches: &[PathPatch],
        on_line: &mut dyn FnMut(&str),
    ) -> Result<CheckReport> {
        let replaced: BTreeSet<&str> = patches.iter().map(|p| p.package.as_str()).collect();
        let mut relock = !patches.is_empty();
        // Packages to update before the next try, and those tried.
        let mut conflicted: Vec<String> = Vec::new();
        let mut tried: Vec<String> = Vec::new();
        let mut updated: Vec<String> = Vec::new();
        loop {
            let mut specs: Vec<String> = if relock {
                locked_from_git(&read_lock(dir)?, &replaced)
                    .into_iter()
                    .map(|(name, version, source)| relock_spec(&name, &version, &source))
                    .collect()
            } else {
                Vec::new()
            };
            specs.extend(conflicted.iter().cloned());
            if !specs.is_empty() {
                let out = self.update(at, dir, patches, &specs, on_line)?;
                if !out.success {
                    if let Some(spec) = next_conflict(&out.stderr, &mut tried) {
                        conflicted.push(spec);
                        continue;
                    }
                    return Ok(CheckReport { updated, ..out });
                }
                updated.append(&mut conflicted);
                if !patches.is_empty() {
                    // Before building: a check on the git copy is wasted.
                    unused_patches(dir, &replaced, &out.stderr)?;
                }
            }
            relock = false;
            let report = self.run_check(at, dir, patches, on_line)?;
            if !patches.is_empty() {
                unused_patches(dir, &replaced, &report.stderr)?;
            }
            if !report.success
                && report.errors.is_empty()
                && let Some(spec) = next_conflict(&report.stderr, &mut tried)
            {
                conflicted.push(spec);
                continue;
            }
            return Ok(CheckReport { updated, ..report });
        }
    }

    /// `cargo update -p <spec>...` in the workspace `at`, with `patches`.
    fn update(
        &self,
        at: At<'_>,
        dir: &Path,
        patches: &[PathPatch],
        specs: &[String],
        on_line: &mut dyn FnMut(&str),
    ) -> Result<CheckReport> {
        let mut cmd = Command::new(&self.config.program);
        cmd.current_dir(dir)
            .arg("update")
            .envs(self.env(at.project))
            .stdin(Stdio::null());
        for p in patches {
            cmd.arg("--config").arg(p.config_arg());
        }
        for spec in specs {
            cmd.arg("-p").arg(spec);
        }
        tracing::debug!(?cmd, "relocking");
        self.run(cmd, on_line)
    }

    /// One `cargo check` (or the configured command) in the workspace `at`.
    fn run_check(
        &self,
        at: At<'_>,
        dir: &Path,
        patches: &[PathPatch],
        on_line: &mut dyn FnMut(&str),
    ) -> Result<CheckReport> {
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
        cmd.current_dir(dir)
            .args(args)
            .arg("--message-format=json-diagnostic-rendered-ansi")
            .envs(self.env(at.project));
        for p in patches {
            cmd.arg("--config").arg(p.config_arg());
        }
        tracing::debug!(?cmd, "checking");
        self.run(cmd, on_line)
    }

    /// Run `cmd`, passing on each line of its stderr as it is written, and
    /// collecting the compiler errors from its stdout.
    fn run(&self, mut cmd: Command, on_line: &mut dyn FnMut(&str)) -> Result<CheckReport> {
        let failed = |e| Error::io(&self.config.program, e);
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(failed)?;
        // Both pipes are drained at once, so cargo never blocks on either.
        let errors = child
            .stdout
            .take()
            .map(|out| std::thread::spawn(move || compiler_errors(out)));
        let mut stderr = String::new();
        if let Some(pipe) = child.stderr.take() {
            let mut pipe = BufReader::new(pipe);
            let mut line = Vec::new();
            while pipe.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                let text = String::from_utf8_lossy(&line);
                on_line(text.trim_end());
                stderr.push_str(&text);
                line.clear();
            }
        }
        let status = child.wait().map_err(failed)?;
        Ok(CheckReport {
            success: status.success(),
            errors: errors.and_then(|h| h.join().ok()).unwrap_or_default(),
            stderr,
            updated: Vec::new(),
        })
    }
}

/// The rendered errors among cargo's JSON messages.
fn compiler_errors(stdout: ChildStdout) -> Vec<String> {
    let mut errors = Vec::new();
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
    errors
}

/// A lock's packages: `(name, version, source)`; none if there is no lock.
fn read_lock(dir: &Path) -> Result<Vec<(String, String, Option<String>)>> {
    let path = dir.join("Cargo.lock");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io(&path, e)),
    };
    let lock: toml::Table = toml::from_str(&text).map_err(|e| Error::Parse {
        path: path.clone(),
        message: e.to_string(),
    })?;
    let field =
        |p: &toml::Table, k: &str| p.get(k).and_then(toml::Value::as_str).map(str::to_owned);
    Ok(lock
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table)
        .filter_map(|p| Some((field(p, "name")?, field(p, "version")?, field(p, "source"))))
        .collect())
}

/// `(name, version, source)` of each locked package named in `patched`
/// that is resolved from git: what the patches should replace. A patched package's
/// lock entry names the repository the manifest does, which may be a fork
/// (through a `[patch]` in the manifest) rather than the patched source, so
/// entries are matched by name.
fn locked_from_git(
    lock: &[(String, String, Option<String>)],
    patched: &BTreeSet<&str>,
) -> BTreeSet<(String, String, String)> {
    lock.iter()
        .filter_map(|(name, version, source)| {
            let source = source.as_deref()?;
            (patched.contains(name.as_str()) && split_git_source(source).is_some())
                .then(|| (name.clone(), version.clone(), source.to_owned()))
        })
        .collect()
}

/// A package ID spec for the locked package: qualified by its source (as
/// locked, but the `#sha`), as `name@version` alone is ambiguous when the
/// same version is locked from two repositories (a fork and upstream).
fn relock_spec(name: &str, version: &str, source: &str) -> String {
    let source = source.split_once('#').map_or(source, |(s, _)| s);
    format!("{source}#{name}@{version}")
}

/// Fail if cargo's `output` says a patch to a package was not used while
/// the lock still resolves that package from git.
fn unused_patches(dir: &Path, patched: &BTreeSet<&str>, output: &str) -> Result<()> {
    let warned = unused_patch_warnings(output);
    if warned.is_empty() {
        return Ok(());
    }
    let locked = locked_from_git(&read_lock(dir)?, patched);
    let mut unused: Vec<UnusedPatch> = Vec::new();
    for (package, patched) in warned {
        for (name, version, _) in &locked {
            let found = UnusedPatch {
                package: name.clone(),
                locked: version.clone(),
                patched: patched.clone(),
            };
            if *name == package && !unused.contains(&found) {
                unused.push(found);
            }
        }
    }
    if unused.is_empty() {
        // Patches to packages the workspace doesn't use.
        return Ok(());
    }
    Err(Error::UnusedPatch {
        dir: dir.to_owned(),
        patches: unused,
    })
}

/// `(package, version)` of each `patch `<package> v<version> (<path>)` was
/// not used in the crate graph` warning in cargo's `output`.
fn unused_patch_warnings(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter(|l| l.contains("was not used in the crate graph"))
        .filter_map(|l| {
            let lower = l.to_ascii_lowercase();
            let start = lower.find("patch `")? + "patch `".len();
            let (package, rest) = l[start..].split_once(" v")?;
            let version = rest.split([' ', '`']).next()?;
            Some((package.to_owned(), version.to_owned()))
        })
        .collect()
}

/// The package to update for the resolver conflict reported in cargo's
/// `output`, if it reports one not already in `tried` and the retries
/// aren't used up: `name@version` of the previously selected (locked)
/// version, or `name` when cargo doesn't say which. Adds it to `tried`.
fn next_conflict(output: &str, tried: &mut Vec<String>) -> Option<String> {
    let spec = resolver_conflict(output)?;
    if tried.len() >= RESOLVER_RETRIES || tried.contains(&spec) {
        return None;
    }
    tried.push(spec.clone());
    Some(spec)
}

fn resolver_conflict(output: &str) -> Option<String> {
    // Not `failed to select a version for the requirement`: that is a
    // requirement nothing satisfies, which updating can't fix.
    const MARK: &str = "failed to select a version for `";
    let start = output.find(MARK)? + MARK.len();
    let name = output[start..].split('`').next()?;
    let selected = format!("previously selected package `{name} v");
    let version = output.find(&selected).and_then(|i| {
        output[i + selected.len()..]
            .split(['`', ' '])
            .next()
            .filter(|v| !v.is_empty())
    });
    Some(match version {
        Some(v) => format!("{name}@{v}"),
        None => name.to_owned(),
    })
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

    #[test]
    fn finds_unused_patch_warnings() {
        let out = "warning: patch `burn v0.23.0-pre.3 (/w/burn/crates/burn)` was not used in the crate graph\n\
                   warning: Patch `burn-std v0.23.0-pre.3 (/w/burn/crates/burn-std)` was not used in the crate graph.\n\
                   help: Check that the patched package version and available features are compatible\n";
        assert_eq!(
            unused_patch_warnings(out),
            [
                ("burn".to_owned(), "0.23.0-pre.3".to_owned()),
                ("burn-std".to_owned(), "0.23.0-pre.3".to_owned()),
            ]
        );
    }

    const CONFLICT: &str = "error: failed to select a version for `serde_json`.\n    \
        ... required by package `burn v0.23.0-pre.3`\n\
        versions that meet the requirements `^1.0.157` are: 1.0.157\n\n\
        all possible versions conflict with previously selected packages\n\n  \
        previously selected package `serde_json v1.0.154`\n    \
        ... which satisfies dependency `serde_json = \"^1\"` (locked to 1.0.154) of package `bunsen v0.1.0`\n";

    #[test]
    fn a_resolver_conflict_names_the_locked_version() {
        assert_eq!(
            resolver_conflict(CONFLICT).as_deref(),
            Some("serde_json@1.0.154")
        );
        assert_eq!(
            resolver_conflict("error: failed to select a version for `x`.\n").as_deref(),
            Some("x")
        );
        // Nothing to update when no version satisfies the requirement.
        assert_eq!(
            resolver_conflict(
                "error: failed to select a version for the requirement `a = \"^0.1\"`\n"
            ),
            None
        );
    }

    #[test]
    fn resolver_retries_are_bounded() {
        let mut tried = Vec::new();
        assert!(next_conflict(CONFLICT, &mut tried).is_some());
        // The same conflict again: updating didn't help.
        assert!(next_conflict(CONFLICT, &mut tried).is_none());
        let mut tried: Vec<String> = (0..RESOLVER_RETRIES).map(|i| i.to_string()).collect();
        assert!(next_conflict(CONFLICT, &mut tried).is_none());
    }

    #[test]
    fn only_git_entries_of_patched_packages_are_relocked() {
        let entry =
            |n: &str, v: &str, s: Option<&str>| (n.to_owned(), v.to_owned(), s.map(str::to_owned));
        let lock = [
            entry(
                "burn",
                "0.23.0-pre.2",
                Some("git+https://github.com/me/burn?rev=ab#abcdef"),
            ),
            entry(
                "burn",
                "0.16.0",
                Some("registry+https://github.com/rust-lang/crates.io-index"),
            ),
            entry("burn-std", "0.23.0-pre.3", None),
            entry(
                "serde",
                "1.0.0",
                Some("git+https://github.com/me/serde#abcdef"),
            ),
        ];
        let patched = BTreeSet::from(["burn", "burn-std"]);
        assert_eq!(
            locked_from_git(&lock, &patched)
                .into_iter()
                .map(|(n, v, s)| relock_spec(&n, &v, &s))
                .collect::<Vec<_>>(),
            ["git+https://github.com/me/burn?rev=ab#burn@0.23.0-pre.2"]
        );
    }
}
