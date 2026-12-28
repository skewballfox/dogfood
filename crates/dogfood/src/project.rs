//! A project: one git work tree, holding a cargo workspace at its root and
//! perhaps others below it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use cargo_metadata::Metadata;

use crate::cargo::{At, Cargo};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::git::Repo;
use crate::manifest::{GitEntry, Manifest};
use crate::session::{Event, Observer, Quiet};
use crate::url::{RepoKey, split_git_source};

/// A workspace member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    /// Its name.
    pub name: String,
    /// The directory holding its `Cargo.toml`.
    pub dir: PathBuf,
}

/// A package the project resolves from a git repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitDep {
    /// The package.
    pub package: String,
    /// The repository URL as cargo records it.
    pub url: String,
    /// The locked commit.
    pub sha: Option<String>,
}

/// Where a project's main branch lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MainBranch {
    /// The remote it is fetched from, if any.
    pub remote: Option<String>,
    /// The branch's short name.
    pub branch: String,
}

impl MainBranch {
    /// The ref to integrate from: `refs/remotes/<remote>/<branch>`, or the
    /// local branch when there is no remote.
    #[must_use]
    pub fn refname(&self) -> String {
        match &self.remote {
            Some(r) => format!("refs/remotes/{r}/{}", self.branch),
            None => format!("refs/heads/{}", self.branch),
        }
    }
}

/// Another cargo workspace in a project's work tree: a `Cargo.toml` below
/// the root with a `[workspace]` table of its own, as a validation or
/// examples workspace beside a library's. Cargo builds it on its own, with
/// its own `Cargo.lock` and `[patch]` entries, even where it depends on the
/// root workspace's crates by path.
#[derive(Clone, Debug)]
pub struct Workspace {
    /// Its directory, relative to the work tree.
    pub rel: PathBuf,
    /// Packages it resolves from git repositories, its path dependencies'
    /// included.
    pub git_deps: Vec<GitDep>,
    /// Every manifest of its members (its root first); only its root's
    /// when it doesn't resolve.
    pub manifests: Vec<PathBuf>,
    /// Why `cargo metadata` couldn't resolve it, if it couldn't. Loading
    /// the project goes on (so `status` still works); an update stops at it.
    pub unresolved: Option<String>,
}

impl Workspace {
    /// The git `[patch]` entries in its root manifest.
    ///
    /// # Errors
    /// The manifest cannot be read.
    pub fn patch_entries(&self) -> Result<Vec<GitEntry>> {
        patch_entries(&self.manifests[0])
    }

    /// Where cargo runs for it, in the project at `root`.
    #[must_use]
    pub fn at<'a>(&'a self, root: &'a Path) -> At<'a> {
        At {
            project: root,
            workspace: &self.rel,
        }
    }
}

/// A project dogfood manages.
#[derive(Debug)]
pub struct Project {
    /// A short name (the work tree's directory name).
    pub name: String,
    /// The work tree's root.
    pub root: PathBuf,
    /// Its repository.
    pub repo: Repo,
    /// Workspace members.
    pub packages: Vec<Package>,
    /// Packages resolved from git repositories.
    pub git_deps: Vec<GitDep>,
    /// Every manifest in the workspace (root first).
    pub manifests: Vec<PathBuf>,
    /// Names of packages resolved from a registry (crates.io).
    pub registry_deps: BTreeSet<String>,
    /// The work tree's other cargo workspaces, but those configured to be
    /// skipped.
    pub workspaces: Vec<Workspace>,
}

/// What `cargo metadata` says of a workspace.
struct Resolved {
    packages: Vec<Package>,
    git_deps: Vec<GitDep>,
    manifests: Vec<PathBuf>,
    registry_deps: BTreeSet<String>,
}

fn resolve(metadata: &Metadata, dir: &Path) -> Resolved {
    let members: BTreeSet<_> = metadata.workspace_members.iter().collect();
    let packages = metadata
        .workspace_packages()
        .iter()
        .map(|p| Package {
            name: p.name.to_string(),
            dir: p
                .manifest_path
                .parent()
                .map_or_default(|d| d.as_std_path().to_owned()),
        })
        .collect::<Vec<_>>();
    let git_deps = metadata
        .packages
        .iter()
        .filter(|p| !members.contains(&p.id))
        .filter_map(|p| {
            let (url, sha) = split_git_source(&p.source.as_ref()?.repr)?;
            Some(GitDep {
                package: p.name.to_string(),
                url: url.to_owned(),
                sha: sha.map(str::to_owned),
            })
        })
        .collect();
    let registry_deps = metadata
        .packages
        .iter()
        .filter(|p| {
            p.source
                .as_ref()
                .is_some_and(|s| s.repr.starts_with("registry+"))
        })
        .map(|p| p.name.to_string())
        .collect();
    let mut manifests = vec![dir.join("Cargo.toml")];
    for p in &packages {
        let m = p.dir.join("Cargo.toml");
        if !manifests.contains(&m) {
            manifests.push(m);
        }
    }
    Resolved {
        packages,
        git_deps,
        manifests,
        registry_deps,
    }
}

fn patch_entries(manifest: &Path) -> Result<Vec<GitEntry>> {
    Ok(Manifest::read(manifest)?
        .git_entries()
        .into_iter()
        .filter(|e| e.patched_source().is_some())
        .collect())
}

/// The directories of the other cargo workspaces in the work tree at `root`,
/// relative to it: every tracked `Cargo.toml` below it with a `[workspace]`
/// table, but those configured to be skipped, in path order.
fn other_workspaces(repo: &Repo, root: &Path, cargo: &Cargo) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for file in repo.tracked_files()? {
        if file.file_name().is_none_or(|n| n != "Cargo.toml") {
            continue;
        }
        let Some(rel) = file.parent().filter(|d| !d.as_os_str().is_empty()) else {
            continue;
        };
        let manifest = root.join(&file);
        let text = std::fs::read_to_string(&manifest).map_err(|e| Error::io(&manifest, e))?;
        // A manifest that doesn't parse is cargo's to report, if it's built.
        let is_root =
            toml::from_str::<toml::Table>(&text).is_ok_and(|t| t.contains_key("workspace"));
        if is_root && cargo.workspace_config(root, rel).is_none_or(|w| !w.skip) {
            found.push(rel.to_owned());
        }
    }
    found.sort();
    Ok(found)
}

fn load_workspace(at: At<'_>, metadata: Result<Metadata>) -> Workspace {
    let rel = at.workspace.to_owned();
    match metadata {
        Ok(metadata) => {
            let resolved = resolve(&metadata, &at.dir());
            Workspace {
                rel,
                git_deps: resolved.git_deps,
                manifests: resolved.manifests,
                unresolved: None,
            }
        }
        Err(e) => Workspace {
            rel,
            git_deps: Vec::new(),
            manifests: vec![at.dir().join("Cargo.toml")],
            unresolved: Some(e.to_string()),
        },
    }
}

impl Project {
    /// Load the project whose work tree contains `path`.
    ///
    /// # Errors
    /// It is not a git work tree with a cargo workspace at its root.
    pub fn load(path: &Path, cargo: &Cargo) -> Result<Self> {
        Ok(Self::load_all(&[path.to_owned()], cargo, &mut Quiet)?.remove(0))
    }

    /// [`load`](Self::load) the project at each of `paths`, in that order.
    /// Cargo resolves their workspaces several at a time.
    pub(crate) fn load_all(
        paths: &[PathBuf],
        cargo: &Cargo,
        observer: &mut dyn Observer,
    ) -> Result<Vec<Self>> {
        let mut opened = Vec::new();
        for path in paths {
            let repo = Repo::open(path)?;
            let root = repo.root().to_owned();
            if !root.join("Cargo.toml").is_file() {
                return Err(Error::Usage(format!(
                    "{} has no Cargo.toml at its root",
                    root.display()
                )));
            }
            let name = root.file_name().map_or_else(
                || root.to_string_lossy().into_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            observer.on(Event::Loading {
                project: name.clone(),
            });
            let others = other_workspaces(&repo, &root, cargo)?;
            opened.push((name, root, repo, others));
        }
        // Each project's root workspace, followed by its others.
        let workspaces: Vec<At<'_>> = opened
            .iter()
            .flat_map(|(_, root, _, others)| {
                std::iter::once(At::root(root)).chain(others.iter().map(|rel| At {
                    project: root,
                    workspace: rel,
                }))
            })
            .collect();
        let mut metadata = cargo.metadata_all(&workspaces).into_iter();
        let mut resolved = Vec::new();
        for (_, root, _, others) in &opened {
            let own = metadata.next().expect("one result per workspace")?;
            let others: Vec<_> = others
                .iter()
                .zip(metadata.by_ref())
                .map(|(rel, m)| {
                    let at = At {
                        project: root,
                        workspace: rel,
                    };
                    load_workspace(at, m)
                })
                .collect();
            resolved.push((resolve(&own, root), others));
        }
        Ok(opened
            .into_iter()
            .zip(resolved)
            .map(|((name, root, repo, _), (own, workspaces))| Self {
                name,
                root,
                repo,
                packages: own.packages,
                git_deps: own.git_deps,
                manifests: own.manifests,
                registry_deps: own.registry_deps,
                workspaces,
            })
            .collect())
    }

    /// Every spelling under which this project's repository is known: the
    /// URLs of all its remotes.
    ///
    /// # Errors
    /// The git config cannot be read.
    pub fn keys(&self) -> Result<BTreeSet<RepoKey>> {
        Ok(self
            .repo
            .remotes()?
            .iter()
            .map(|(_, u)| RepoKey::new(u))
            .collect())
    }

    /// The git `[patch]` entries in the root manifest.
    ///
    /// # Errors
    /// The manifest cannot be read.
    pub fn patch_entries(&self) -> Result<Vec<GitEntry>> {
        patch_entries(&self.manifests[0])
    }

    /// The project's main branch.
    ///
    /// # Errors
    /// The repository cannot be read, or no main branch can be found.
    pub fn main_branch(&self, config: &Config) -> Result<MainBranch> {
        main_branch(&self.repo, config)
    }

    /// The remote `branch` is published to.
    ///
    /// In order: the remote whose URL children pin (`pinned`), since that is
    /// where the commit must exist for their pins to resolve; then
    /// `branch.<branch>.pushRemote`, `branch.<branch>.remote`, and the
    /// configured fork remote. The remote main lives on is never chosen
    /// (`remote.pushDefault` often names it), unless it is the only remote.
    ///
    /// # Errors
    /// The git config cannot be read, or no remote qualifies.
    pub fn push_remote(
        &self,
        branch: &str,
        config: &Config,
        pinned: &BTreeSet<RepoKey>,
    ) -> Result<String> {
        let remotes = self.repo.remotes()?;
        if let [(only, _)] = remotes.as_slice() {
            return Ok(only.clone());
        }
        let main = self.main_branch(config).ok().and_then(|m| m.remote);
        let usable =
            |name: &str| Some(name) != main.as_deref() && remotes.iter().any(|(n, _)| n == name);
        if let Some((name, _)) = remotes
            .iter()
            .find(|(n, u)| usable(n) && pinned.contains(&RepoKey::new(u)))
        {
            return Ok(name.clone());
        }
        let candidates = [
            self.repo
                .config_string(&format!("branch.{branch}.pushRemote"))?,
            self.repo
                .config_string(&format!("branch.{branch}.remote"))?,
            Some(config.fork_remote.clone()),
        ];
        candidates
            .into_iter()
            .flatten()
            .find(|n| usable(n))
            .ok_or_else(|| {
                Error::Usage(format!(
                    "can't tell where to push {}'s `{branch}` (every candidate is the main remote); \
                     set `git config branch.{branch}.pushRemote <fork>`",
                    self.name
                ))
            })
    }
}

/// Find `repo`'s main branch: the first of `config.main_remotes` that exists,
/// and that remote's HEAD (else `main`, else `master`).
///
/// # Errors
/// The repository cannot be read, or no main branch can be found.
pub fn main_branch(repo: &Repo, config: &Config) -> Result<MainBranch> {
    let remotes = repo.remotes()?;
    let remote = config
        .main_remotes
        .iter()
        .find(|m| remotes.iter().any(|(n, _)| n == *m))
        .cloned();
    if let Some(r) = &remote
        && let Some(branch) = repo.remote_head(r)?
    {
        return Ok(MainBranch { remote, branch });
    }
    for branch in ["main", "master"] {
        let candidate = MainBranch {
            remote: remote.clone(),
            branch: branch.into(),
        };
        if repo.rev_parse(&candidate.refname())?.is_some() {
            return Ok(candidate);
        }
    }
    Err(Error::Usage(format!(
        "can't find the main branch of {} (set `{}/HEAD` with `git remote set-head`)",
        repo.root().display(),
        remote.as_deref().unwrap_or("<remote>")
    )))
}
