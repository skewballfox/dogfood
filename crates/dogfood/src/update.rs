//! `update`, `update --continue`, `abort` and `status`.
//!
//! An update runs in two phases, each parents first:
//!
//! 1. **Integrate.** Fetch, bring each feature branch up to date with its
//!    project's main branch (rebasing when that is safe, merging
//!    otherwise; a rebase that conflicts starts over as one merge, whose
//!    commits are then replayed), then `cargo check` it with its ancestors patched to their
//!    local clones. Nothing is pinned or pushed yet.
//! 2. **Publish.** Once every project checks: for each project, repin its
//!    dependencies on ancestors to the commits they were pushed at, check it
//!    builds that way (no patches), commit, sign the branch's new commits
//!    (with `commit.gpgsign`), and push. Signing changes commit ids, so it
//!    happens here, before any child pins them, and all at once, after
//!    every check has passed.
//!
//! With [`UpdateOptions::integrate`] off (`--pin-only`), phase 1 only checks:
//! branches stay where they are, and the update just moves the pins.
//!
//! Any failure stops the update at that project, keeping the journal, so it
//! can be continued once fixed, or aborted.

use std::path::{Path, PathBuf};

use crate::cargo::{At, Cargo, PathPatch};
use crate::config::Strategy;
use crate::error::{Error, Result};
use crate::git::{Integration, Repo};
use crate::graph::{Chain, Skipped};
use crate::journal::{Entry, Journal, Phase, Stop, StopReason, UpdateOptions};
use crate::manifest::{GitEntry, Manifest, Repin};
use crate::project::{GitDep, MainBranch, Project, Workspace};
use crate::session::{Dogfood, Event, Observer};
use crate::url::RepoKey;

/// How an update ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Every project was integrated, checked, pinned and pushed.
    Finished {
        /// `(project, commit)` for every project, parents first.
        published: Vec<(String, String)>,
    },
    /// The update stopped; fix `project` and continue, or abort.
    Stopped {
        /// The project to start at.
        project: String,
        /// Why.
        reason: StopReason,
    },
}

/// How [`Dogfood::resume_with`] carries on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResumeOptions {
    /// Whether to go on to publish (repin, commit, sign and push) once
    /// everything checks. Off, the update pauses before publishing again,
    /// as `--no-push` does: nothing is repinned, so no child is pinned to a
    /// commit that isn't pushed. It can't be turned off once a project has
    /// been pushed.
    pub push: bool,
}

impl Default for ResumeOptions {
    fn default() -> Self {
        Self { push: true }
    }
}

/// What `abort` did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AbortReport {
    /// Projects reset to where they were before the update.
    pub reset: Vec<String>,
    /// `(project, remote, branch)` already pushed: abort can't undo these.
    pub already_pushed: Vec<(String, String, String)>,
}

/// How one project stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectStatus {
    /// Its name.
    pub name: String,
    /// Its work tree.
    pub root: PathBuf,
    /// The checked-out branch.
    pub branch: Option<String>,
    /// Its parents' names.
    pub parents: Vec<String>,
    /// The ref it is integrated from.
    pub main_ref: Option<String>,
    /// The remote its branch is published to.
    pub push_remote: Option<String>,
    /// Commits on the branch that main doesn't have.
    pub ahead: usize,
    /// Commits on main that the branch doesn't have.
    pub behind: usize,
    /// Whether tracked files have changes.
    pub dirty: bool,
    /// What an update would do, and why.
    pub plan: Option<(Strategy, String)>,
}

/// The chain's state, and any update in progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// Every project, parents first.
    pub projects: Vec<ProjectStatus>,
    /// Git dependencies that aren't part of the chain.
    pub skipped: Vec<Skipped>,
    /// The update in progress, if any.
    pub journal: Option<Journal>,
}

impl Dogfood {
    fn journal_path(&self, leaf: &Path) -> Result<(PathBuf, PathBuf)> {
        let leaf = Self::project_root(leaf)?;
        let path = self.paths.journal_file(&leaf);
        Ok((leaf, path))
    }

    /// The journal of the update `project` takes part in: the one run from
    /// it, or else any in-progress update that includes it (so `--continue`
    /// and `abort` work from the project an update says to start at).
    ///
    /// # Errors
    /// `project` is not in a work tree, or a journal cannot be read.
    pub fn find_journal(&self, project: &Path) -> Result<Option<(PathBuf, Journal)>> {
        let (root, own) = self.journal_path(project)?;
        if let Some(j) = Journal::load(&own)? {
            return Ok(Some((own, j)));
        }
        let dir = self.paths.state_dir.join("updates");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Ok(None);
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "json")
                && let Some(j) = Journal::load(&path)?
                && j.projects.iter().any(|e| e.root == root)
            {
                found.push((path, j));
            }
        }
        match found.len() {
            0 | 1 => Ok(found.pop()),
            _ => Err(Error::Usage(format!(
                "{} is part of several updates in progress; run from the leaf: {}",
                root.display(),
                found
                    .iter()
                    .map(|(_, j)| j.leaf.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// Start updating the chain `leaf` builds on.
    ///
    /// # Errors
    /// An update is already in progress, the chain cannot be resolved, or a
    /// project is not ready (dirty, detached, mid-operation). Failures in
    /// later steps are reported as [`Outcome::Stopped`] instead.
    pub fn update(
        &self,
        leaf: &Path,
        options: UpdateOptions,
        observer: &mut dyn Observer,
    ) -> Result<Outcome> {
        let (leaf, path) = self.journal_path(leaf)?;
        if let Some((_, j)) = self.find_journal(&leaf)? {
            return Err(Error::Usage(format!(
                "an update of {} is already in progress{}; run `dgfd update --continue` or `dgfd abort`",
                j.leaf.display(),
                j.stopped_at()
                    .map_or_default(|p| format!(" (stopped at {p})"))
            )));
        }
        let mut chain =
            Chain::discover_with(&leaf, &self.config, &self.registry, &self.cargo, observer)?;
        observer.on(Event::Discovered {
            projects: chain.projects.iter().map(|p| p.name.clone()).collect(),
        });
        check_squash(&options, &chain)?;
        let mut projects = Vec::new();
        for (i, p) in chain.projects.iter().enumerate() {
            let branch = ready(p)?;
            let main = p.main_branch(&self.config)?;
            projects.push(Entry {
                name: p.name.clone(),
                root: p.root.clone(),
                push_remote: p.push_remote(&branch, &self.config, &chain.pinned_keys(i)?)?,
                branch,
                parents: chain.parents[i].clone(),
                original_head: p.repo.resolve("HEAD")?,
                main_ref: main.refname(),
                remote_before: None,
                strategy: None,
                squash: options.squash.contains(&p.name),
                integrated: false,
                checked: false,
                published: None,
            });
        }
        let mut journal = Journal {
            leaf,
            phase: Phase::Integrate,
            options,
            projects,
            stopped: None,
        };
        journal.save(&path)?;
        self.run(&mut chain, &mut journal, &path, observer)
    }

    /// Continue the update stopped in `leaf`'s chain, publishing once
    /// everything checks: [`resume_with`](Self::resume_with) with the
    /// default [`ResumeOptions`].
    ///
    /// # Errors
    /// As [`resume_with`](Self::resume_with).
    pub fn resume(&self, leaf: &Path, observer: &mut dyn Observer) -> Result<Outcome> {
        self.resume_with(leaf, ResumeOptions::default(), observer)
    }

    /// Continue the update stopped in `leaf`'s chain. A rebase or merge the
    /// update stopped in is carried on first, once its conflicts are
    /// resolved and staged.
    ///
    /// # Errors
    /// There is no update in progress, its projects cannot be loaded, or
    /// `options` turns pushing off once a project has been pushed.
    pub fn resume_with(
        &self,
        leaf: &Path,
        options: ResumeOptions,
        observer: &mut dyn Observer,
    ) -> Result<Outcome> {
        let (path, mut journal) = self.find_journal(leaf)?.ok_or_else(|| {
            Error::Usage(format!(
                "no update involving {} is in progress",
                leaf.display()
            ))
        })?;
        if options.push {
            if matches!(
                journal.stopped,
                Some(Stop {
                    reason: StopReason::Paused,
                    ..
                })
            ) {
                journal.options.push = true;
            }
        } else {
            let pushed: Vec<&str> = journal
                .projects
                .iter()
                .filter(|e| e.published.is_some())
                .map(|e| e.name.as_str())
                .collect();
            if !pushed.is_empty() {
                return Err(Error::Usage(format!(
                    "publishing has begun ({} pushed); continue without --no-push \
                     to repin the rest onto what was pushed",
                    pushed.join(", ")
                )));
            }
            journal.options.push = false;
        }
        journal.stopped = None;
        // Carry on any integration left stopped. A conflicted lock stops
        // cargo from loading its project, so this comes before loading.
        for (i, e) in journal.projects.iter().enumerate() {
            if e.strategy.is_none() || e.integrated {
                continue;
            }
            let in_progress = Repo::open(&e.root)?.in_progress()?;
            if !matches!(in_progress.as_deref(), Some("rebase" | "merge")) {
                continue;
            }
            let step = finish_integration(&e.root, &e.name, self.settle(), false, observer);
            if let Some(stop) = stop_of(step, i) {
                return Self::stopped(&mut journal, &path, stop);
            }
        }
        let roots: Vec<_> = journal.projects.iter().map(|e| e.root.clone()).collect();
        let parents = journal.projects.iter().map(|e| e.parents.clone()).collect();
        let mut chain = Chain::from_parts_with(&roots, parents, &self.cargo, observer)?;
        self.run(&mut chain, &mut journal, &path, observer)
    }

    /// The update in progress in `leaf`'s chain, if any.
    ///
    /// # Errors
    /// The journal cannot be read.
    pub fn journal(&self, leaf: &Path) -> Result<Option<Journal>> {
        Ok(self.find_journal(leaf)?.map(|(_, j)| j))
    }

    fn run(
        &self,
        chain: &mut Chain,
        journal: &mut Journal,
        path: &Path,
        observer: &mut dyn Observer,
    ) -> Result<Outcome> {
        let n = journal.projects.len();
        if journal.phase == Phase::Integrate {
            for i in 0..n {
                let step = self.integrate(chain, journal, path, i, observer);
                if let Some(stop) = stop_of(step, i) {
                    return Self::stopped(journal, path, stop);
                }
            }
            journal.phase = Phase::Publish;
            journal.save(path)?;
        }
        // Here too when the phase was already Publish: a pause continued
        // with pushing still off pauses again.
        if !journal.options.push {
            return Self::stopped(
                journal,
                path,
                Stop {
                    project: n - 1,
                    reason: StopReason::Paused,
                },
            );
        }
        for i in 0..n {
            let step = self.publish(chain, journal, path, i, observer);
            if let Some(stop) = stop_of(step, i) {
                return Self::stopped(journal, path, stop);
            }
        }
        Journal::remove(path)?;
        Ok(Outcome::Finished {
            published: journal
                .projects
                .iter()
                .map(|e| (e.name.clone(), e.published.clone().unwrap_or_default()))
                .collect(),
        })
    }

    fn stopped(journal: &mut Journal, path: &Path, stop: Stop) -> Result<Outcome> {
        let outcome = Outcome::Stopped {
            project: journal.projects[stop.project].name.clone(),
            reason: stop.reason.clone(),
        };
        journal.stopped = Some(stop);
        journal.save(path)?;
        Ok(outcome)
    }

    /// Phase 1 for project `i`.
    fn integrate(
        &self,
        chain: &mut Chain,
        journal: &mut Journal,
        path: &Path,
        i: usize,
        observer: &mut dyn Observer,
    ) -> Result<Option<StopReason>> {
        let project = &chain.projects[i];
        let entry = &journal.projects[i];
        if entry.integrated && entry.checked {
            return Ok(None);
        }
        let repo = &project.repo;
        if let Some(operation) = repo.in_progress()? {
            // Stopped mid-integration before: carry the operation on,
            // settling any lock files it stops on.
            let ours = entry.strategy.is_some()
                && !entry.integrated
                && matches!(operation.as_str(), "rebase" | "merge");
            if !ours {
                return Err(Error::InProgress {
                    project: entry.name.clone(),
                    operation,
                });
            }
            if let Some(stop) =
                finish_integration(&project.root, &project.name, self.settle(), false, observer)?
            {
                return Ok(Some(stop));
            }
        }
        if repo.head_branch()?.as_deref() != Some(entry.branch.as_str()) {
            return Err(Error::Usage(format!(
                "{} is no longer on `{}`",
                entry.name, entry.branch
            )));
        }
        if !entry.integrated && journal.options.integrate {
            let main = project.main_branch(&self.config)?;
            if let Some(stop) =
                bring_up_to_date(project, &main, journal, path, i, self.settle(), observer)?
            {
                return Ok(Some(stop));
            }
            rebuild(project, &journal.projects[i], observer)?;
            fast_forward_local_main(repo, &main)?;
        }
        let entry = &mut journal.projects[i];
        entry.integrated = true;
        journal.save(path)?;

        // Reload: integrating may have changed the dependencies.
        let root = chain.projects[i].root.clone();
        chain.projects[i] = Project::load_all(&[root], &self.cargo, observer)?.remove(0);
        let patches = path_patches(chain, i)?;
        let project = &chain.projects[i];
        if let Some(stop) = self.check(project, None, &patches, false, observer)? {
            return Ok(Some(stop));
        }
        // The project's other workspaces that reach an ancestor: cargo
        // builds each on its own, so each needs the patches of its own.
        for w in &project.workspaces {
            if let Some(why) = &w.unresolved {
                // It may reach an ancestor or not; cargo can't say.
                return Ok(Some(StopReason::CheckFailed {
                    diagnostics: format!(
                        "the workspace {rel} doesn't resolve; fix it, or leave it out with\n\n    \
                         [projects.{name}.workspaces.\"{rel}\"]\n    skip = true\n\n{why}",
                        rel = w.rel.display(),
                        name = project.name,
                    ),
                }));
            }
            let patches = workspace_patches(chain, i, w)?;
            if patches.is_empty() {
                continue;
            }
            if let Some(stop) = self.check(project, Some(w), &patches, false, observer)? {
                return Ok(Some(stop));
            }
        }
        journal.projects[i].checked = true;
        journal.save(path)?;
        Ok(None)
    }

    /// Check `project`'s root workspace, or `workspace`, with `patches`;
    /// the stop, if it doesn't build.
    fn check(
        &self,
        project: &Project,
        workspace: Option<&Workspace>,
        patches: &[PathPatch],
        keep_lock: bool,
        observer: &mut dyn Observer,
    ) -> Result<Option<StopReason>> {
        let rel = workspace.map(|w| w.rel.clone());
        observer.on(Event::Checking {
            project: project.name.clone(),
            workspace: rel.clone(),
            patched: patches.len(),
        });
        let at = workspace.map_or_else(|| At::root(&project.root), |w| w.at(&project.root));
        let report = self.cargo.check_with(at, patches, keep_lock, &mut |line| {
            observer.on(Event::CargoOutput {
                project: project.name.clone(),
                workspace: rel.clone(),
                line: line.to_owned(),
            });
        })?;
        if !report.updated.is_empty() {
            observer.on(Event::LockUpdated {
                project: project.name.clone(),
                workspace: rel.clone(),
                packages: report.updated.clone(),
                kept: keep_lock && patches.is_empty(),
            });
        }
        if !report.success {
            let diagnostics = match &rel {
                Some(rel) => format!(
                    "in the workspace {}:\n{}",
                    rel.display(),
                    report.diagnostics()
                ),
                None => report.diagnostics(),
            };
            return Ok(Some(StopReason::CheckFailed { diagnostics }));
        }
        observer.on(Event::Checked {
            project: project.name.clone(),
            workspace: rel,
        });
        Ok(None)
    }

    /// Phase 2 for project `i`.
    fn publish(
        &self,
        chain: &mut Chain,
        journal: &mut Journal,
        path: &Path,
        i: usize,
        observer: &mut dyn Observer,
    ) -> Result<Option<StopReason>> {
        if journal.projects[i].published.is_some() {
            return Ok(None);
        }
        let project = &chain.projects[i];
        let repo = &project.repo;
        if let Some(operation) = repo.in_progress()? {
            return Err(Error::InProgress {
                project: project.name.clone(),
                operation,
            });
        }
        let repinned = repin_to_published(chain, journal, i)?;
        if !repinned.is_empty() {
            observer.on(Event::Repinned {
                project: project.name.clone(),
                parents: repinned.clone(),
            });
        }
        if repo.is_dirty()? {
            // Unpatched, keeping the lock: each check relocks its workspace
            // onto the new pins, and the commit takes the locks with it.
            if let Some(stop) = self.check(project, None, &[], true, observer)? {
                return Ok(Some(stop));
            }
            for w in &project.workspaces {
                if w.unresolved.is_some() || workspace_patches(chain, i, w)?.is_empty() {
                    continue;
                }
                if let Some(stop) = self.check(project, Some(w), &[], true, observer)? {
                    return Ok(Some(stop));
                }
            }
            let message = if repinned.is_empty() {
                "chore: adapt to updated dependencies".to_owned()
            } else {
                format!("chore(deps): bump {}", repinned.join(", "))
            };
            let sha = repo.commit_all(&message)?;
            observer.on(Event::Committed {
                project: project.name.clone(),
                sha,
                message,
            });
        }
        let entry = &journal.projects[i];
        let hide = [entry.original_head.clone(), repo.resolve(&entry.main_ref)?];
        match repo.sign_new_commits(&hide) {
            Ok(0) => {}
            Ok(commits) => observer.on(Event::Signed {
                project: entry.name.clone(),
                commits,
            }),
            Err(e) => {
                return Ok(Some(StopReason::SigningFailed {
                    message: e.to_string(),
                }));
            }
        }
        let head = repo.resolve("HEAD")?;
        let remote_ref = format!("refs/remotes/{}/{}", entry.push_remote, entry.branch);
        if repo.rev_parse(&remote_ref)?.as_deref() == Some(head.as_str()) {
            observer.on(Event::AlreadyPushed {
                project: entry.name.clone(),
            });
        } else {
            let lease = entry
                .rewrote_pushed_history()
                .then(|| entry.remote_before.clone())
                .flatten();
            let set_upstream = repo.branch_remote(&entry.branch, false)?.is_none();
            repo.push(
                &entry.push_remote,
                &entry.branch,
                lease.as_deref(),
                set_upstream,
            )?;
            observer.on(Event::Pushed {
                project: entry.name.clone(),
                remote: entry.push_remote.clone(),
                branch: entry.branch.clone(),
                forced: lease.is_some(),
            });
        }
        journal.projects[i].published = Some(head);
        journal.save(path)?;
        Ok(None)
    }

    /// Abandon the update in progress: abort any operation left in progress
    /// and reset every branch to where it was before the update began.
    ///
    /// # Errors
    /// There is no update in progress, or (without `force`) a project has
    /// uncommitted changes that the reset would discard.
    pub fn abort(&self, leaf: &Path, force: bool) -> Result<AbortReport> {
        let (path, journal) = self.find_journal(leaf)?.ok_or_else(|| {
            Error::Usage(format!(
                "no update involving {} is in progress",
                leaf.display()
            ))
        })?;
        let repos = journal
            .projects
            .iter()
            .map(|e| Repo::open(&e.root))
            .collect::<Result<Vec<_>>>()?;
        if !force {
            let mut dirty = Vec::new();
            for (e, repo) in journal.projects.iter().zip(&repos) {
                if repo.in_progress()?.is_none() && repo.is_dirty()? {
                    dirty.push(e.name.as_str());
                }
            }
            if !dirty.is_empty() {
                return Err(Error::Usage(format!(
                    "abort would discard uncommitted changes in {}; commit or stash them, or pass --force",
                    dirty.join(", ")
                )));
            }
        }
        let mut report = AbortReport::default();
        for (e, repo) in journal.projects.iter().zip(&repos) {
            let mid_operation = repo.in_progress()?.is_some();
            if mid_operation {
                repo.abort()?;
            }
            let moved = repo.head_branch()?.as_deref() != Some(e.branch.as_str())
                || repo.resolve("HEAD")? != e.original_head;
            if mid_operation || moved || repo.is_dirty()? {
                repo.reset_hard(&e.branch, &e.original_head)?;
                report.reset.push(e.name.clone());
            }
            if e.published.is_some()
                && repo
                    .rev_parse(&format!("refs/remotes/{}/{}", e.push_remote, e.branch))?
                    .as_deref()
                    != e.remote_before.as_deref()
            {
                report.already_pushed.push((
                    e.name.clone(),
                    e.push_remote.clone(),
                    e.branch.clone(),
                ));
            }
        }
        Journal::remove(&path)?;
        Ok(report)
    }

    /// The chain `leaf` builds on, how each project stands, and what an
    /// update would do. Nothing is fetched or changed.
    ///
    /// # Errors
    /// The chain cannot be resolved.
    pub fn status(&self, leaf: &Path, strategy: Strategy) -> Result<Status> {
        let journal = self.journal(leaf)?;
        // Mid-update, rebased parents may no longer contain the locked
        // commits that discovery looks for: use the journal's chain.
        let chain = match &journal {
            Some(j) => {
                let roots: Vec<_> = j.projects.iter().map(|e| e.root.clone()).collect();
                let parents = j.projects.iter().map(|e| e.parents.clone()).collect();
                Chain::from_parts(&roots, parents, &self.cargo)?
            }
            None => self.discover(leaf)?,
        };
        let mut projects = Vec::new();
        for (i, p) in chain.projects.iter().enumerate() {
            let repo = &p.repo;
            let branch = repo.head_branch()?;
            let main = p.main_branch(&self.config).ok();
            let main_sha = main
                .as_ref()
                .and_then(|m| repo.rev_parse(&m.refname()).ok().flatten());
            let head = repo.rev_parse("HEAD")?;
            let (mut ahead, mut behind, mut plan) = (0, 0, None);
            let push_remote = match &branch {
                Some(b) => p.push_remote(b, &self.config, &chain.pinned_keys(i)?).ok(),
                None => None,
            };
            if let (Some(main), Some(main_sha), Some(head), Some(branch)) =
                (&main, &main_sha, &head, &branch)
            {
                ahead = repo.commits(head, main_sha)?.len();
                behind = repo.commits(main_sha, head)?.len();
                if behind > 0 {
                    let push_remote =
                        p.push_remote(branch, &self.config, &chain.pinned_keys(i)?)?;
                    let d = decide(repo, branch, &push_remote, main, main_sha, head, strategy)?;
                    plan = Some((d.strategy, d.reason));
                }
            }
            projects.push(ProjectStatus {
                name: p.name.clone(),
                root: p.root.clone(),
                branch,
                parents: chain.parents[i]
                    .iter()
                    .map(|&j| chain.projects[j].name.clone())
                    .collect(),
                main_ref: main.map(|m| m.refname()),
                push_remote,
                ahead,
                behind,
                dirty: repo.is_dirty()?,
                plan,
            });
        }
        Ok(Status {
            projects,
            skipped: chain.skipped,
            journal,
        })
    }
}

/// Phase 1's first half: fetch, then rebase or merge onto main.
fn bring_up_to_date(
    project: &Project,
    main: &MainBranch,
    journal: &mut Journal,
    path: &Path,
    i: usize,
    settle: Settle<'_>,
    observer: &mut dyn Observer,
) -> Result<Option<StopReason>> {
    let repo = &project.repo;
    let entry = &mut journal.projects[i];
    if let Some(strategy) = entry.strategy {
        // A conflict stopped us here before; the user has since finished
        // (or abandoned) the operation.
        let main_sha = repo.resolve(&entry.main_ref)?;
        return if repo.is_ancestor(&main_sha, &repo.resolve("HEAD")?)? {
            Ok(None)
        } else {
            Err(Error::Usage(format!(
                "{}: the {} onto {} didn't finish; complete it, or `dgfd abort`",
                entry.name,
                strategy_name(strategy),
                entry.main_ref
            )))
        };
    }
    fetch(repo, main, entry, observer)?;
    let main_sha = repo.resolve(&entry.main_ref)?;
    let head = repo.resolve("HEAD")?;
    let up_to_date = repo.is_ancestor(&main_sha, &head)?;
    if up_to_date && !entry.squash {
        observer.on(Event::UpToDate {
            project: entry.name.clone(),
        });
        return Ok(None);
    }
    if repo.is_dirty()? {
        return Err(Error::Dirty {
            project: entry.name.clone(),
        });
    }
    let decision = decide(
        repo,
        &entry.branch,
        &entry.push_remote,
        main,
        &main_sha,
        &head,
        if entry.squash {
            Strategy::Soft
        } else {
            journal.options.strategy
        },
    )?;
    if entry.squash && decision.strategy != Strategy::Soft {
        return Err(Error::Usage(format!(
            "{}: not squashing `{}`: {}",
            entry.name, entry.branch, decision.reason
        )));
    }
    entry.strategy = Some(decision.strategy);
    entry.remote_before = decision.remote_sha;
    let main_ref = entry.main_ref.clone();
    let message = format!("Merge {main_ref} into {}", entry.branch);
    journal.save(path)?;
    if up_to_date {
        // Only to be squashed.
        return Ok(None);
    }
    let integrating = |strategy, reason| Event::Integrating {
        project: project.name.clone(),
        strategy,
        onto: main_ref.clone(),
        reason,
    };
    observer.on(integrating(decision.strategy, decision.reason));
    let result = match decision.strategy {
        Strategy::Merge => repo.merge(&main_sha, &message)?,
        Strategy::Soft => merge_once(&project.root, &main_sha, &message)?,
        Strategy::Rebase | Strategy::Auto => repo.rebase(&main_sha)?,
    };
    if !matches!(result, Integration::Conflict { .. }) {
        return Ok(None);
    }
    let stop = finish_integration(&project.root, &project.name, settle, true, observer)?;
    let Some(StopReason::Conflict { files }) = &stop else {
        return Ok(stop);
    };
    if decision.strategy != Strategy::Rebase
        || journal.options.strategy != Strategy::Auto
        || !settle.by_merging
    {
        return Ok(stop);
    }
    // Start over with one merge, so each conflict is met only once. The
    // journal goes first: from here on, a merge is what's expected.
    let files: Vec<_> = files.iter().map(|f| f.display().to_string()).collect();
    journal.projects[i].strategy = Some(Strategy::Soft);
    journal.save(path)?;
    repo.abort()?;
    observer.on(integrating(
        Strategy::Soft,
        format!("rebasing conflicts in {}", files.join(", ")),
    ));
    match merge_once(&project.root, &main_sha, &message)? {
        Integration::Conflict { .. } => {
            finish_integration(&project.root, &project.name, settle, true, observer)
        }
        Integration::Applied | Integration::UpToDate => Ok(None),
    }
}

/// Fetch the remotes main lives on and the branch is pushed to.
fn fetch(repo: &Repo, main: &MainBranch, entry: &Entry, observer: &mut dyn Observer) -> Result<()> {
    let mut fetched = Vec::new();
    for remote in main.remote.iter().chain([&entry.push_remote]) {
        if fetched.contains(remote) || repo.remote_url(remote)?.is_none() {
            continue;
        }
        observer.on(Event::Fetching {
            project: entry.name.clone(),
            remote: remote.clone(),
        });
        repo.fetch(remote)?;
        fetched.push(remote.clone());
    }
    Ok(())
}

/// The merge a [`Strategy::Soft`] integration starts with. It goes through
/// the git CLI, as replaying does, so that both merge files the same way.
fn merge_once(root: &Path, main_sha: &str, message: &str) -> Result<Integration> {
    let git = softrebase::Git::open(root)?.signing(false);
    Ok(match git.merge(main_sha, Some(message))? {
        softrebase::Merge::UpToDate => Integration::UpToDate,
        softrebase::Merge::FastForwarded | softrebase::Merge::Merged => Integration::Applied,
        softrebase::Merge::Conflicts(files) => Integration::Conflict { files },
    })
}

/// Finish a [`Strategy::Soft`] integration once main is merged: replay the
/// branch's commits, or squash them. Does nothing if that is already done.
/// The merge stays if the user has committed more on top of it.
fn rebuild(project: &Project, entry: &Entry, observer: &mut dyn Observer) -> Result<()> {
    if entry.strategy != Some(Strategy::Soft) {
        return Ok(());
    }
    let git = softrebase::Git::open(&project.root)?.signing(false);
    let result = if entry.squash {
        softrebase::squash(&git, &entry.main_ref, None)
    } else {
        let ours = matches!(
            git.parents("HEAD")?.as_slice(),
            [first, _] if *first == entry.original_head
        );
        // A branch with no commits was fast-forwarded: any merge at HEAD is
        // main's own.
        let repo = &project.repo;
        let (head, main) = (repo.resolve("HEAD")?, repo.resolve(&entry.main_ref)?);
        if repo.is_ancestor(&head, &main)? {
            return Ok(());
        }
        if !ours {
            // Replayed commits are new, so only a merge still has the old.
            if repo.is_ancestor(&entry.original_head, &head)?
                && !repo.is_ancestor(&entry.original_head, &main)?
            {
                observer.on(Event::MergeKept {
                    project: entry.name.clone(),
                    reason: "there are commits on top of it".into(),
                });
            }
            return Ok(());
        }
        softrebase::replay(&git)
    };
    match result {
        Ok(result) => observer.on(Event::Rebuilt {
            project: entry.name.clone(),
            squashed: entry.squash,
            result,
        }),
        Err(softrebase::Error::Unsupported(reason)) if !entry.squash => {
            observer.on(Event::MergeKept {
                project: entry.name.clone(),
                reason,
            });
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// Check the projects to squash are in the chain, and will be integrated.
fn check_squash(options: &UpdateOptions, chain: &Chain) -> Result<()> {
    if !options.integrate && !options.squash.is_empty() {
        return Err(Error::Usage(
            "squashing changes branches, which a pin-only update leaves alone".into(),
        ));
    }
    for name in &options.squash {
        if !chain.projects.iter().any(|p| p.name == *name) {
            return Err(Error::Usage(format!(
                "no project `{name}` to squash in the chain ({})",
                chain
                    .projects
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    Ok(())
}

/// What is done about conflicts before stopping for them.
#[derive(Clone, Copy)]
struct Settle<'a> {
    /// Conflicted lock files, relocked with this cargo.
    lockfiles: Option<&'a Cargo>,
    /// Conflicted files one side only reformatted.
    formatting: bool,
    /// What's left of a rebase's conflicts, by merging once instead.
    by_merging: bool,
}

impl Dogfood {
    fn settle(&self) -> Settle<'_> {
        Settle {
            lockfiles: self.config.resolve_lockfiles.then_some(&self.cargo),
            formatting: self.config.resolve_formatting,
            by_merging: self.config.soft_rebase,
        }
    }
}

/// Carry on the rebase or merge the project at `root` stopped in, for as
/// long as `settle` resolves every conflict it stops on; stop for the rest.
///
/// `fresh` says git has just stopped, so the conflicted files are as git
/// left them. Formatting is only settled then: it replaces a file whole,
/// and conflicts left from before may hold a person's edits. Lock files
/// are regenerated either way.
fn finish_integration(
    root: &Path,
    name: &str,
    settle: Settle<'_>,
    mut fresh: bool,
    observer: &mut dyn Observer,
) -> Result<Option<StopReason>> {
    use lockmerge::git::Continued;
    // History is made unsigned and signed once it's final.
    let git = lockmerge::Git::open(root)?.with_config("commit.gpgsign", "false");
    loop {
        if let Some(cargo) = settle.lockfiles {
            for r in lockmerge::resolve(&git, &cargo.lockmerge(root))?.resolved {
                observer.on(Event::LockfileResolved {
                    project: name.to_owned(),
                    path: r.path,
                });
            }
        }
        let mut conflicted = git.conflicted()?;
        if fresh && settle.formatting && !conflicted.is_empty() {
            for path in &conflicted {
                if let Some(took) = settle_formatting(&git, path)? {
                    observer.on(Event::FormattingResolved {
                        project: name.to_owned(),
                        path: path.clone(),
                        took,
                    });
                }
            }
            conflicted = git.conflicted()?;
        }
        if !conflicted.is_empty() {
            return Ok(Some(StopReason::Conflict { files: conflicted }));
        }
        let Some(operation) = git.operation()? else {
            return Ok(None);
        };
        match git.continue_operation(operation)? {
            Continued::Finished => return Ok(None),
            Continued::Paused => {
                return Ok(Some(StopReason::Failed {
                    message: "the rebase paused; finish it, then continue".into(),
                }));
            }
            Continued::Empty => {
                return Ok(Some(StopReason::Failed {
                    message: "the commit being replayed changes nothing once resolved; \
                              drop it with `git rebase --skip`, then continue"
                        .into(),
                }));
            }
            Continued::Conflicts(_) => fresh = true,
        }
    }
}

/// Resolve `path` whole if one side only reformatted it: it takes the other
/// side, as that side has it. Returns the side taken.
fn settle_formatting(git: &lockmerge::Git, path: &Path) -> Result<Option<fmtmerge::Side>> {
    use lockmerge::git::Stage;
    if fmtmerge::Language::for_path(path).is_none() {
        return Ok(None);
    }
    let (Some(base), Some(ours), Some(theirs)) = (
        git.stage(path, Stage::Base)?,
        git.stage(path, Stage::Ours)?,
        git.stage(path, Stage::Theirs)?,
    ) else {
        // Added or deleted on a side.
        return Ok(None);
    };
    // The stages are read lossily: a file that isn't UTF-8 isn't compared.
    if [&base, &ours, &theirs]
        .iter()
        .any(|t| t.contains('\u{FFFD}'))
    {
        return Ok(None);
    }
    let Some(took) = fmtmerge::resolve(path, &base, &ours, &theirs)? else {
        return Ok(None);
    };
    git.take(
        path,
        match took {
            fmtmerge::Side::Ours => Stage::Ours,
            fmtmerge::Side::Theirs => Stage::Theirs,
        },
    )?;
    Ok(Some(took))
}

/// Repin project `i`'s entries on each ancestor's fork to the commit it
/// was published at; returns the ancestors whose pins moved.
fn repin_to_published(chain: &Chain, journal: &Journal, i: usize) -> Result<Vec<String>> {
    let project = &chain.projects[i];
    let mut repinned = Vec::new();
    for a in chain.ancestors(i) {
        let rev = journal.projects[a].published.clone().ok_or_else(|| {
            Error::Usage(format!(
                "{} hasn't been published",
                journal.projects[a].name
            ))
        })?;
        // Only entries naming the fork the ancestor was pushed to: an
        // entry on upstream (overridden by a `[patch]`) keeps its rev,
        // which the fork's commit wouldn't satisfy anyway.
        let remote = &journal.projects[a].push_remote;
        let fork = chain.projects[a]
            .repo
            .remote_url(remote)?
            .map(|u| RepoKey::new(&u))
            .ok_or_else(|| {
                Error::Usage(format!(
                    "{} has no remote `{remote}`",
                    journal.projects[a].name
                ))
            })?;
        let pin = Repin {
            matches: &|k: &RepoKey| *k == fork,
            url: None,
            rev: &rev,
        };
        let mut changed = false;
        let manifests = project
            .manifests
            .iter()
            .chain(project.workspaces.iter().flat_map(|w| &w.manifests));
        for manifest in manifests {
            let mut m = Manifest::read(manifest)?;
            if m.repin(&pin) > 0 {
                m.write(manifest)?;
                changed = true;
            }
        }
        if changed {
            repinned.push(chain.projects[a].name.clone());
        }
    }
    Ok(repinned)
}

/// Turn a step's result into a stop, if it was one.
fn stop_of(step: Result<Option<StopReason>>, project: usize) -> Option<Stop> {
    match step {
        Ok(None) => None,
        Ok(Some(reason)) => Some(Stop { project, reason }),
        Err(e) => Some(Stop {
            project,
            reason: StopReason::Failed {
                message: e.to_string(),
            },
        }),
    }
}

/// Check `project` can take part in an update; returns its branch.
pub(crate) fn ready(project: &Project) -> Result<String> {
    if let Some(operation) = project.repo.in_progress()? {
        return Err(Error::InProgress {
            project: project.name.clone(),
            operation,
        });
    }
    if project.repo.is_dirty()? {
        return Err(Error::Dirty {
            project: project.name.clone(),
        });
    }
    project.repo.head_branch()?.ok_or_else(|| {
        Error::Usage(format!(
            "{} has a detached HEAD; check out its branch",
            project.name
        ))
    })
}

fn strategy_name(s: Strategy) -> &'static str {
    match s {
        Strategy::Merge | Strategy::Soft => "merge",
        Strategy::Rebase | Strategy::Auto => "rebase",
    }
}

struct Decision {
    strategy: Strategy,
    reason: String,
    /// The pushed branch's commit, if it has been pushed.
    remote_sha: Option<String>,
}

/// Choose how to bring `branch` up to date with `main_sha`.
///
/// Under [`Strategy::Auto`], rebase only if the branch was never pushed, or
/// was pushed only to a fork (not the remote main lives on), the pushed
/// commits are all in the local branch, and all of them are yours.
fn decide(
    repo: &Repo,
    branch: &str,
    push_remote: &str,
    main: &MainBranch,
    main_sha: &str,
    head: &str,
    strategy: Strategy,
) -> Result<Decision> {
    let remote_sha = repo.rev_parse(&format!("refs/remotes/{push_remote}/{branch}"))?;
    let (strategy, reason) = match strategy {
        Strategy::Rebase => (Strategy::Rebase, "rebase requested".to_owned()),
        Strategy::Merge => (Strategy::Merge, "merge requested".to_owned()),
        Strategy::Auto | Strategy::Soft => {
            let (safe, reason) = auto(
                repo,
                branch,
                push_remote,
                main,
                main_sha,
                head,
                remote_sha.as_deref(),
            )?;
            // Replaying rewrites history just as rebasing does.
            if strategy == Strategy::Soft && safe == Strategy::Rebase {
                (Strategy::Soft, reason)
            } else {
                (safe, reason)
            }
        }
    };
    Ok(Decision {
        strategy,
        reason,
        remote_sha,
    })
}

fn auto(
    repo: &Repo,
    branch: &str,
    push_remote: &str,
    main: &MainBranch,
    main_sha: &str,
    head: &str,
    remote_sha: Option<&str>,
) -> Result<(Strategy, String)> {
    if branch == main.branch {
        return Ok((Strategy::Merge, "it is the main branch".into()));
    }
    let Some(remote_sha) = remote_sha else {
        return Ok((Strategy::Rebase, "never pushed".into()));
    };
    if main.remote.as_deref() == Some(push_remote) && repo.remotes()?.len() > 1 {
        return Ok((
            Strategy::Merge,
            format!("pushed to {push_remote}, where main lives"),
        ));
    }
    if !repo.is_ancestor(remote_sha, head)? {
        return Ok((
            Strategy::Merge,
            format!("{push_remote}/{branch} has commits this branch lacks"),
        ));
    }
    let me = repo.user_email()?.unwrap_or_default();
    let others = repo
        .commits(remote_sha, main_sha)?
        .into_iter()
        .filter(|c| !c.author_email.eq_ignore_ascii_case(&me))
        .count();
    if others > 0 {
        return Ok((
            Strategy::Merge,
            format!("{others} pushed commit(s) by someone else"),
        ));
    }
    Ok((
        Strategy::Rebase,
        format!("pushed only to {push_remote}, and only your commits"),
    ))
}

fn fast_forward_local_main(repo: &Repo, main: &MainBranch) -> Result<()> {
    if main.remote.is_none() || repo.head_branch()?.as_deref() == Some(main.branch.as_str()) {
        return Ok(());
    }
    let local = format!("refs/heads/{}", main.branch);
    if let (Some(old), Some(new)) = (repo.rev_parse(&local)?, repo.rev_parse(&main.refname())?)
        && old != new
        && repo.is_ancestor(&old, &new)?
    {
        repo.set_ref(&local, &new)?;
    }
    Ok(())
}

/// The temporary patches that build project `i` against its ancestors'
/// local clones: every source URL (and `[patch]` source) that names an
/// ancestor's repository, replaced with that ancestor's workspace members.
///
/// # Errors
/// A git config or manifest cannot be read.
pub fn path_patches(chain: &Chain, i: usize) -> Result<Vec<PathPatch>> {
    let project = &chain.projects[i];
    patches_for(chain, i, &project.git_deps, &project.patch_entries()?)
}

/// [`path_patches`] for `workspace`, one of project `i`'s other workspaces;
/// none when it reaches no ancestor.
///
/// # Errors
/// A git config or manifest cannot be read.
pub fn workspace_patches(chain: &Chain, i: usize, workspace: &Workspace) -> Result<Vec<PathPatch>> {
    patches_for(chain, i, &workspace.git_deps, &workspace.patch_entries()?)
}

fn patches_for(
    chain: &Chain,
    i: usize,
    git_deps: &[GitDep],
    patch_entries: &[GitEntry],
) -> Result<Vec<PathPatch>> {
    // One spelling per repository: cargo treats spellings alike.
    let mut sources: Vec<(RepoKey, String)> = Vec::new();
    for dep in git_deps {
        let key = RepoKey::new(&dep.url);
        if !sources.iter().any(|(k, _)| *k == key) {
            sources.push((key, dep.url.clone()));
        }
    }
    let mut out = std::collections::BTreeSet::new();
    for a in chain.ancestors(i) {
        let ancestor = &chain.projects[a];
        let keys = ancestor.keys()?;
        let add_all = |out: &mut std::collections::BTreeSet<PathPatch>, source: &str| {
            for pkg in &ancestor.packages {
                out.insert(PathPatch {
                    source: source.to_owned(),
                    package: pkg.name.clone(),
                    path: pkg.dir.clone(),
                });
            }
        };
        for (key, url) in &sources {
            if keys.contains(key) {
                add_all(&mut out, url);
            }
        }
        // `[patch."<upstream>"] x = { git = <ancestor's fork> }`: the patch
        // in config overrides the one in the manifest.
        for entry in patch_entries {
            let Some(source) = entry.patched_source() else {
                continue;
            };
            if !keys.contains(&RepoKey::new(&entry.url)) {
                continue;
            }
            if source == "crates-io" {
                if let Some(pkg) = ancestor.packages.iter().find(|p| p.name == entry.package) {
                    out.insert(PathPatch {
                        source: source.to_owned(),
                        package: pkg.name.clone(),
                        path: pkg.dir.clone(),
                    });
                }
            } else {
                add_all(&mut out, source);
            }
        }
    }
    Ok(out.into_iter().collect())
}
