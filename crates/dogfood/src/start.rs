//! `start` and `link`: point a child project at a parent's local work.

use std::path::{Path, PathBuf};

use crate::cargo::{At, CheckReport, PathPatch};
use crate::error::{Error, Result};
use crate::git::Repo;
use crate::graph::Chain;
use crate::manifest::{Manifest, Repin};
use crate::project::Project;
use crate::registry::Link;
use crate::session::Dogfood;
use crate::update::{path_patches, ready};
use crate::url::RepoKey;

/// What `start` should do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartRequest {
    /// The child project (any path inside it).
    pub child: PathBuf,
    /// The parent: a path, or the name of a clone under a search root.
    pub parent: String,
    /// The parent's branch to build against.
    pub parent_branch: String,
    /// The child branch to create; defaults to the configured prefix plus
    /// the parent's branch name.
    pub branch: Option<String>,
    /// Commit the repinned manifests.
    pub commit: bool,
    /// Check the child builds against the parent's local clone.
    pub check: bool,
}

/// What `start` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartReport {
    /// The child branch created.
    pub branch: String,
    /// The parent's local clone.
    pub parent_root: PathBuf,
    /// The fork URL the child now builds from.
    pub url: String,
    /// The parent commit pinned.
    pub rev: String,
    /// Existing git entries repinned.
    pub repinned: usize,
    /// Packages newly patched to the fork (from upstream or crates.io).
    pub patched: Vec<String>,
    /// Whether the parent branch has been pushed at `rev` (if not, the pins
    /// only resolve once it is).
    pub parent_pushed: bool,
    /// The check against the parent's local clone, if one ran.
    pub check: Option<CheckReport>,
    /// The commit made, if any.
    pub committed: Option<String>,
}

impl Dogfood {
    /// Find a parent project from a path or a clone name.
    ///
    /// # Errors
    /// Nothing by that name is found.
    pub fn resolve_project(&self, spec: &str) -> Result<PathBuf> {
        let as_path = Path::new(spec);
        if as_path.exists() {
            return Self::project_root(as_path);
        }
        for root in &self.config.search_roots {
            let candidate = root.join(spec);
            if candidate.join(".git").exists() {
                return Self::project_root(&candidate);
            }
        }
        self.registry
            .links()
            .iter()
            .find(|l| l.parent.file_name().is_some_and(|n| n == spec))
            .map(|l| l.parent.clone())
            .ok_or_else(|| {
                Error::Usage(format!(
                    "no project `{spec}` (not a path, nor a clone in the search roots)"
                ))
            })
    }

    /// Start work in a child project against a parent's branch: create the
    /// child branch, repin the child's dependencies on the parent to the
    /// parent's fork at that branch's commit, record the link, and check it
    /// builds against the parent's local clone.
    ///
    /// # Errors
    /// The child is not clean, the parent or its branch cannot be found, or
    /// the child does not depend on the parent.
    pub fn start(&mut self, request: &StartRequest) -> Result<StartReport> {
        let child = Project::load(&request.child, &self.cargo)?;
        ready(&child)?;
        let parent_root = self.resolve_project(&request.parent)?;
        if parent_root == child.root {
            return Err(Error::Usage("a project can't be its own parent".into()));
        }
        let parent = Project::load(&parent_root, &self.cargo)?;
        let pb = &request.parent_branch;
        let rev = parent.repo.resolve(&format!("refs/heads/{pb}"))?;
        let fork = parent.push_remote(pb, &self.config, &std::collections::BTreeSet::new())?;
        let url = parent.repo.remote_url(&fork)?.ok_or_else(|| {
            Error::Usage(format!(
                "{} has no remote `{fork}` to build {pb} from",
                parent.name
            ))
        })?;
        let parent_pushed = parent
            .repo
            .rev_parse(&format!("refs/remotes/{fork}/{pb}"))?
            .as_deref()
            == Some(rev.as_str());
        let (edited, repinned, patched) = pin_child(&child, &parent, &url, &rev)?;

        let branch = request.branch.clone().unwrap_or_else(|| {
            let prefix = &self.config.branch_prefix;
            if pb.starts_with(prefix.as_str()) {
                pb.clone()
            } else {
                format!("{prefix}{pb}")
            }
        });
        if child
            .repo
            .rev_parse(&format!("refs/heads/{branch}"))?
            .is_some()
        {
            return Err(Error::Usage(format!(
                "{} already has a branch `{branch}`",
                child.name
            )));
        }
        let base = child.repo.resolve("HEAD")?;
        let child_name = child.name.clone();
        child.repo.switch_new(&branch, &base)?;
        for (path, m) in &edited {
            m.write(path)?;
        }

        self.registry.add(Link {
            child: child.root.clone(),
            parent: parent.root.clone(),
            branch: Some(pb.clone()),
        });
        self.save_registry()?;

        let check = if request.check {
            Some(self.check_child(parent, child, &url, &patched)?)
        } else {
            None
        };

        let repo = Repo::open(&request.child)?;
        // Nothing to commit when the child was already pinned at `rev`.
        let committed = if request.commit && repo.is_dirty()? {
            let parent_name = parent_root
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned());
            let sha = repo.commit_all(&format!("chore(deps): build against {parent_name}@{pb}"))?;
            repo.sign_new_commits(&[base]).map_err(|e| {
                Error::Usage(format!(
                    "committed {sha} in {child_name} but could not sign it: {e}\n\
                     unlock your signing key, then `git commit --amend --no-edit -S` there"
                ))
            })?;
            Some(repo.resolve("HEAD")?)
        } else {
            None
        };
        Ok(StartReport {
            branch,
            parent_root,
            url,
            rev,
            repinned,
            patched,
            parent_pushed,
            check,
            committed,
        })
    }

    /// Check `child` builds against `parent`'s local clone. The child as
    /// loaded still names the parent by its old URLs, which `path_patches`
    /// covers; this adds the source it names the parent by now.
    fn check_child(
        &self,
        parent: Project,
        child: Project,
        url: &str,
        patched: &[String],
    ) -> Result<CheckReport> {
        let mut local = std::collections::BTreeSet::new();
        let from_crates_io =
            |name: &str| patched.iter().any(|p| p == name) && child.registry_deps.contains(name);
        for pkg in &parent.packages {
            let source = if from_crates_io(&pkg.name) {
                "crates-io".to_owned()
            } else {
                url.to_owned()
            };
            local.insert(PathPatch {
                source,
                package: pkg.name.clone(),
                path: pkg.dir.clone(),
            });
        }
        let root = child.root.clone();
        let chain = Chain {
            projects: vec![parent, child],
            parents: vec![vec![], vec![0]],
            skipped: vec![],
        };
        local.extend(path_patches(&chain, 1)?);
        self.cargo.check(
            At::root(&root),
            &local.into_iter().collect::<Vec<_>>(),
            false,
        )
    }

    /// Record that `child` builds against the clone `parent` (a path or a
    /// clone name), without changing either. This settles which clone to
    /// use when several exist.
    ///
    /// # Errors
    /// Either project cannot be found.
    pub fn link(&mut self, child: &Path, parent: &str) -> Result<Link> {
        let child = Self::project_root(child)?;
        let parent = self.resolve_project(parent)?;
        let link = Link {
            child,
            parent,
            branch: None,
        };
        self.registry.add(link.clone());
        self.save_registry()?;
        Ok(link)
    }

    /// Forget the link from `child` to `parent`; returns whether it existed.
    ///
    /// # Errors
    /// Either project cannot be found, or the registry cannot be saved.
    pub fn unlink(&mut self, child: &Path, parent: &str) -> Result<bool> {
        let child = Self::project_root(child)?;
        let parent = self.resolve_project(parent)?;
        let removed = self.registry.remove(&child, &parent);
        self.save_registry()?;
        Ok(removed)
    }
}

/// Manifests edited in memory, how many git entries were repinned, and
/// the packages newly patched to the fork.
type ChildPins = (Vec<(PathBuf, Manifest)>, usize, Vec<String>);

/// The child's manifests, edited in memory to build against `parent`'s fork
/// `url` at `rev`:
///
/// - entries already on the fork URL (dependencies or `[patch]`) are repinned;
/// - packages the child resolves from another of the parent's URLs (upstream)
///   get `[patch."<upstream>"] pkg = { git = <fork>, rev }`, which also
///   reaches dependencies of the child that use upstream, and leaves the
///   upstream pins alone;
/// - failing both, packages from crates.io get a `[patch.crates-io]`.
fn pin_child(child: &Project, parent: &Project, url: &str, rev: &str) -> Result<ChildPins> {
    let keys = parent.keys()?;
    let fork = RepoKey::new(url);
    let pin = Repin {
        matches: &|k: &RepoKey| *k == fork,
        url: None,
        rev,
    };
    let mut edited = Vec::new();
    let mut repinned = 0;
    // Entries already on the fork: the child depends on the parent even when
    // they are already at `rev` and repinning changes nothing.
    let mut on_fork = false;
    for path in &child.manifests {
        let mut m = Manifest::read(path)?;
        on_fork |= m.git_entries().iter().any(|e| RepoKey::new(&e.url) == fork);
        let n = m.repin(&pin);
        if n > 0 {
            repinned += n;
            edited.push((path.clone(), m));
        }
    }
    let root_path = &child.manifests[0];
    let root_index = edited.iter().position(|(p, _)| p == root_path);
    let root_repinned = root_index.is_some();
    let mut root = match root_index {
        Some(i) => edited.remove(i).1,
        None => Manifest::read(root_path)?,
    };
    let mut patched = Vec::new();
    for dep in &child.git_deps {
        let key = RepoKey::new(&dep.url);
        if key != fork && keys.contains(&key) && !patched.contains(&dep.package) {
            root.add_patch(&dep.url, &dep.package, url, rev);
            patched.push(dep.package.clone());
        }
    }
    if !on_fork && patched.is_empty() {
        for pkg in &parent.packages {
            if child.registry_deps.contains(&pkg.name) {
                root.add_patch("crates-io", &pkg.name, url, rev);
                patched.push(pkg.name.clone());
            }
        }
    }
    if !on_fork && patched.is_empty() {
        return Err(Error::Usage(format!(
            "{} doesn't depend on {}",
            child.name, parent.name
        )));
    }
    if root_repinned || !patched.is_empty() {
        edited.insert(0, (root_path.clone(), root));
    }
    Ok((edited, repinned, patched))
}
