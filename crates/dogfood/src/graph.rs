//! Finding the chain of projects a leaf builds on.
//!
//! Starting from the leaf, every git dependency is matched to a local clone:
//! first through links recorded in the [`Registry`], then by scanning the
//! configured search roots for a clone that has a remote with that URL, is
//! on a feature branch, and contains the locked commit. Each parent found is
//! explored the same way. Git dependencies with no such clone are left alone.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use petgraph::graph::DiGraph;

use crate::cargo::Cargo;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::git::Repo;
use crate::project::{Project, main_branch};
use crate::registry::Registry;
use crate::session::{Observer, Quiet};
use crate::url::RepoKey;

/// A git dependency that is not part of the chain, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    /// The project that depends on it.
    pub child: String,
    /// The dependency's repository.
    pub url: String,
    /// Why no local clone was used.
    pub reason: String,
}

/// Projects ordered parents first, with the edges between them.
#[derive(Debug)]
pub struct Chain {
    /// Every project; parents always come before their children.
    pub projects: Vec<Project>,
    /// `parents[i]` holds the indices of project `i`'s direct parents.
    pub parents: Vec<Vec<usize>>,
    /// Git dependencies that were not matched to a local clone.
    pub skipped: Vec<Skipped>,
}

impl Chain {
    /// Discover the chain that `leaf` builds on.
    ///
    /// # Errors
    /// A project cannot be loaded, a dependency matches several clones, or
    /// the projects depend on each other in a cycle.
    pub fn discover(
        leaf: &Path,
        config: &Config,
        registry: &Registry,
        cargo: &Cargo,
    ) -> Result<Self> {
        Self::discover_with(leaf, config, registry, cargo, &mut Quiet)
    }

    /// [`discover`](Self::discover), reporting each project as it is loaded.
    pub(crate) fn discover_with(
        leaf: &Path,
        config: &Config,
        registry: &Registry,
        cargo: &Cargo,
        observer: &mut dyn Observer,
    ) -> Result<Self> {
        let mut finder = Finder {
            config,
            registry,
            clones: None,
        };
        let mut projects = Project::load_all(&[leaf.to_owned()], cargo, observer)?;
        let mut edges: BTreeSet<(usize, usize)> = BTreeSet::new();
        let mut skipped = Vec::new();
        let mut by_root: HashMap<PathBuf, usize> = HashMap::from([(projects[0].root.clone(), 0)]);
        // Generation by generation, so that the parents found in each are
        // loaded together.
        let mut children = 0..1;
        while !children.is_empty() {
            let mut found = Vec::new();
            for i in children {
                for (key, dep) in group_deps(&projects[i]) {
                    match finder.find(&projects[i], &key, &dep.shas)? {
                        Ok(root) => {
                            let parent = *by_root.entry(root).or_insert_with_key(|root| {
                                found.push(root.clone());
                                projects.len() + found.len() - 1
                            });
                            if parent != i {
                                edges.insert((parent, i));
                            }
                        }
                        Err(reason) => skipped.push(Skipped {
                            child: projects[i].name.clone(),
                            url: dep.url,
                            reason,
                        }),
                    }
                }
            }
            children = projects.len()..projects.len() + found.len();
            projects.extend(Project::load_all(&found, cargo, observer)?);
        }
        Self::order(projects, &edges, skipped)
    }

    /// Rebuild a chain from known roots and edges (as stored in a journal).
    ///
    /// # Errors
    /// A project cannot be loaded.
    pub fn from_parts(roots: &[PathBuf], parents: Vec<Vec<usize>>, cargo: &Cargo) -> Result<Self> {
        Self::from_parts_with(roots, parents, cargo, &mut Quiet)
    }

    /// [`from_parts`](Self::from_parts), reporting each project as it is
    /// loaded.
    pub(crate) fn from_parts_with(
        roots: &[PathBuf],
        parents: Vec<Vec<usize>>,
        cargo: &Cargo,
        observer: &mut dyn Observer,
    ) -> Result<Self> {
        Ok(Self {
            projects: Project::load_all(roots, cargo, observer)?,
            parents,
            skipped: Vec::new(),
        })
    }

    fn order(
        projects: Vec<Project>,
        edges: &BTreeSet<(usize, usize)>,
        skipped: Vec<Skipped>,
    ) -> Result<Self> {
        let mut graph = DiGraph::<usize, ()>::new();
        let nodes: Vec<_> = (0..projects.len()).map(|i| graph.add_node(i)).collect();
        for &(p, c) in edges {
            graph.add_edge(nodes[p], nodes[c], ());
        }
        let sorted = petgraph::algo::toposort(&graph, None).map_err(|cycle| {
            Error::Graph(format!(
                "projects depend on each other in a cycle through {}",
                projects[graph[cycle.node_id()]].name
            ))
        })?;
        let order: Vec<usize> = sorted.into_iter().map(|n| graph[n]).collect();
        let mut position = vec![0; projects.len()];
        for (new, &old) in order.iter().enumerate() {
            position[old] = new;
        }
        let mut parents = vec![Vec::new(); projects.len()];
        for &(p, c) in edges {
            parents[position[c]].push(position[p]);
        }
        for ps in &mut parents {
            ps.sort_unstable();
        }
        let mut slots: Vec<Option<Project>> = projects.into_iter().map(Some).collect();
        let projects = order
            .iter()
            .map(|&old| slots[old].take().expect("each index once"))
            .collect();
        Ok(Self {
            projects,
            parents,
            skipped,
        })
    }

    /// The leaf (the project the chain was discovered from) is always last.
    #[must_use]
    pub fn leaf(&self) -> usize {
        self.projects.len() - 1
    }

    /// Every ancestor of `i`, parents first.
    #[must_use]
    pub fn ancestors(&self, i: usize) -> Vec<usize> {
        let mut seen = BTreeSet::new();
        let mut stack = self.parents[i].clone();
        while let Some(p) = stack.pop() {
            if seen.insert(p) {
                stack.extend(&self.parents[p]);
            }
        }
        seen.into_iter().collect()
    }

    /// The URLs, among project `i`'s remotes, that the projects building on
    /// it name it by (in git dependencies or `[patch]` entries).
    ///
    /// # Errors
    /// A git config or manifest cannot be read.
    pub fn pinned_keys(&self, i: usize) -> Result<BTreeSet<RepoKey>> {
        let keys = self.projects[i].keys()?;
        let mut pinned = BTreeSet::new();
        for (j, child) in self.projects.iter().enumerate() {
            if !self.ancestors(j).contains(&i) {
                continue;
            }
            let urls = child
                .git_deps
                .iter()
                .map(|d| d.url.clone())
                .chain(child.patch_entries()?.into_iter().map(|e| e.url));
            pinned.extend(urls.map(|u| RepoKey::new(&u)).filter(|k| keys.contains(k)));
        }
        Ok(pinned)
    }

    /// The index of the project named `name`.
    #[must_use]
    pub fn position(&self, name: &str) -> Option<usize> {
        self.projects.iter().position(|p| p.name == name)
    }
}

struct DepGroup {
    url: String,
    shas: BTreeSet<String>,
}

fn group_deps(project: &Project) -> BTreeMap<RepoKey, DepGroup> {
    let mut groups: BTreeMap<RepoKey, DepGroup> = BTreeMap::new();
    for dep in &project.git_deps {
        let g = groups
            .entry(RepoKey::new(&dep.url))
            .or_insert_with(|| DepGroup {
                url: dep.url.clone(),
                shas: BTreeSet::new(),
            });
        g.shas.extend(dep.sha.clone());
    }
    groups
}

struct Finder<'a> {
    config: &'a Config,
    registry: &'a Registry,
    /// Lazily scanned `(root, remote keys)` of every clone under the search roots.
    clones: Option<Vec<(PathBuf, BTreeSet<RepoKey>)>>,
}

impl Finder<'_> {
    /// The local clone `child` should build `key` from, or why there is none.
    fn find(
        &mut self,
        child: &Project,
        key: &RepoKey,
        shas: &BTreeSet<String>,
    ) -> Result<Result<PathBuf, String>> {
        for link in self.registry.parents_of(&child.root) {
            if let Ok(repo) = Repo::open(&link.parent)
                && repo.remotes()?.iter().any(|(_, u)| RepoKey::new(u) == *key)
            {
                return Ok(Ok(repo.root().to_owned()));
            }
        }
        let clones = self
            .clones
            .get_or_insert_with(|| scan(&self.config.search_roots));
        let mut matching = Vec::new();
        let mut reasons = Vec::new();
        for (root, keys) in clones.iter() {
            if !keys.contains(key) || *root == child.root {
                continue;
            }
            match working_on(root, shas, self.config) {
                Ok(()) => matching.push(root.clone()),
                Err(why) => reasons.push(format!("{}: {why}", root.display())),
            }
        }
        match matching.len() {
            1 => Ok(Ok(matching.remove(0))),
            0 if reasons.is_empty() => Ok(Err("no local clone".into())),
            0 => Ok(Err(reasons.join("; "))),
            _ => Err(Error::Graph(format!(
                "{} could build {key} from any of {}; pick one with `dgfd link -p <path>` in {}",
                child.name,
                matching
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                child.root.display()
            ))),
        }
    }
}

/// Whether the clone at `root` is working on a branch that contains one of
/// the locked commits.
fn working_on(
    root: &Path,
    shas: &BTreeSet<String>,
    config: &Config,
) -> std::result::Result<(), String> {
    let repo = Repo::open(root).map_err(|e| e.to_string())?;
    let branch = repo
        .head_branch()
        .map_err(|e| e.to_string())?
        .ok_or("HEAD is detached")?;
    if main_branch(&repo, config).is_ok_and(|m| m.branch == branch) {
        return Err(format!("on its main branch `{branch}`"));
    }
    let head = repo.resolve("HEAD").map_err(|e| e.to_string())?;
    if shas
        .iter()
        .any(|sha| repo.is_ancestor(sha, &head).unwrap_or(false))
    {
        Ok(())
    } else {
        Err(format!(
            "branch `{branch}` doesn't contain the locked commit"
        ))
    }
}

fn scan(roots: &[PathBuf]) -> Vec<(PathBuf, BTreeSet<RepoKey>)> {
    let mut out = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.join(".git").exists() || !path.join("Cargo.toml").is_file() {
                continue;
            }
            let Ok(repo) = Repo::open(&path) else {
                continue;
            };
            let keys = repo
                .remotes()
                .unwrap_or_default()
                .iter()
                .map(|(_, u)| RepoKey::new(u))
                .collect();
            out.push((repo.root().to_owned(), keys));
        }
    }
    out.sort();
    out
}
