//! Git, through layered backends.
//!
//! Every operation is tried against **gix**, then **git2**, then the **git
//! CLI**, in that order. A backend that does not implement an operation (or
//! cannot perform it faithfully here) answers [`Error::Unsupported`] and the
//! next one is tried. Real failures stop the search, except for network
//! operations, where a failure in one backend (say, an auth method gix lacks)
//! falls through to the next.
//!
//! | operation                 | gix | git2          | git CLI |
//! |---------------------------|-----|---------------|---------|
//! | reads (refs, remotes, config, status, ancestry, history) | yes | some | some |
//! | fetch                     | yes | –             | yes     |
//! | move a ref                | yes | –             | –       |
//! | create and switch branch  | –   | yes           | yes     |
//! | rebase                    | –   | conflict-free | yes     |
//! | merge                     | –   | yes           | yes     |
//! | commit                    | –   | yes           | yes     |
//! | re-create a commit signed | –   | –             | yes     |
//! | push                      | –   | –             | yes     |
//! | abort, hard reset         | –   | merge / reset | yes     |
//! | list tracked files        | –   | –             | yes     |
//!
//! git2 declines a rebase that conflicts (after aborting it), so that
//! conflicts are always left in git's own rebase state, which
//! `git rebase --continue` understands.
//!
//! ## Signing
//!
//! Rebases, merges and commits are always made unsigned, whichever backend
//! makes them (the CLI is told `commit.gpgsign=false`). With
//! `commit.gpgsign` set, [`Repo::sign_new_commits`] then signs them in one
//! pass, once they are final: each is re-created with `git commit-tree -S`,
//! which keeps git's own handling of `gpg.format`, `user.signingkey` and
//! `gpg.program`. Only the signature changes (and with it the id).

mod cli;
mod git2;
mod gix;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// A commit as far as dogfood cares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    /// Full hex id.
    pub sha: String,
    /// The author's email.
    pub author_email: String,
}

/// Who made a commit, and when, as recorded in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) name: String,
    pub(crate) email: String,
    /// Git's raw form: seconds since the epoch and an offset (`1700000000 +0100`).
    pub(crate) date: String,
}

/// What it takes to re-create a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommitRecord {
    pub(crate) tree: String,
    pub(crate) parents: Vec<String>,
    pub(crate) author: Identity,
    pub(crate) committer: Identity,
    /// The `encoding` header, if any.
    pub(crate) encoding: Option<String>,
    /// The message, byte for byte.
    pub(crate) message: Vec<u8>,
    /// Whether it carries a signature (`gpgsig` or `gpgsig-sha256`).
    pub(crate) signed: bool,
    /// Other extra headers (`mergetag`, ...), which `commit-tree` can't keep.
    pub(crate) other_headers: Vec<String>,
}

/// The result of bringing a branch up to date.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Integration {
    /// Nothing to do.
    UpToDate,
    /// The branch now contains the target.
    Applied,
    /// Stopped on conflicts in these files; the operation is left in progress.
    Conflict { files: Vec<PathBuf> },
}

/// One way of talking to git. Methods default to "not supported".
trait Backend {
    fn name(&self) -> &'static str;

    fn head_branch(&self) -> Result<Option<String>> {
        Err(unsupported("read HEAD"))
    }
    fn rev_parse(&self, _spec: &str) -> Result<Option<String>> {
        Err(unsupported("resolve a revision"))
    }
    fn is_dirty(&self) -> Result<bool> {
        Err(unsupported("check for changes"))
    }
    fn in_progress(&self) -> Result<Option<String>> {
        Err(unsupported("read the repository state"))
    }
    fn remotes(&self) -> Result<Vec<(String, String)>> {
        Err(unsupported("list remotes"))
    }
    fn branch_remote(&self, _branch: &str, _push: bool) -> Result<Option<String>> {
        Err(unsupported("read a branch's remote"))
    }
    fn remote_head(&self, _remote: &str) -> Result<Option<String>> {
        Err(unsupported("read a remote's HEAD"))
    }
    fn is_ancestor(&self, _ancestor: &str, _of: &str) -> Result<bool> {
        Err(unsupported("compare ancestry"))
    }
    fn commits(&self, _tip: &str, _hide: &str) -> Result<Vec<CommitInfo>> {
        Err(unsupported("walk history"))
    }
    fn commit_ids(&self, _tip: &str, _hide: &[String]) -> Result<Vec<String>> {
        Err(unsupported("walk history"))
    }
    fn commit_record(&self, _sha: &str) -> Result<CommitRecord> {
        Err(unsupported("read a commit"))
    }
    fn user_email(&self) -> Result<Option<String>> {
        Err(unsupported("read the user's identity"))
    }
    fn config_string(&self, _key: &str) -> Result<Option<String>> {
        Err(unsupported("read config"))
    }
    fn signs_commits(&self) -> Result<bool> {
        Err(unsupported("read commit.gpgsign"))
    }
    fn conflicted(&self) -> Result<Vec<PathBuf>> {
        Err(unsupported("list conflicts"))
    }
    fn tracked_files(&self) -> Result<Vec<PathBuf>> {
        Err(unsupported("list tracked files"))
    }
    fn fetch(&self, _remote: &str) -> Result<()> {
        Err(unsupported("fetch"))
    }
    fn set_ref(&self, _name: &str, _sha: &str) -> Result<()> {
        Err(unsupported("move a ref"))
    }
    fn switch_new(&self, _branch: &str, _at: &str) -> Result<()> {
        Err(unsupported("create a branch"))
    }
    fn rebase(&self, _onto: &str) -> Result<Integration> {
        Err(unsupported("rebase"))
    }
    fn merge(&self, _onto: &str, _message: &str) -> Result<Integration> {
        Err(unsupported("merge"))
    }
    fn commit_all(&self, _message: &str) -> Result<String> {
        Err(unsupported("commit"))
    }
    fn commit_tree_signed(&self, _commit: &CommitRecord, _parents: &[String]) -> Result<String> {
        Err(unsupported("sign a commit"))
    }
    fn push(
        &self,
        _remote: &str,
        _branch: &str,
        _lease: Option<&str>,
        _set_upstream: bool,
    ) -> Result<()> {
        Err(unsupported("push"))
    }
    fn abort(&self) -> Result<()> {
        Err(unsupported("abort"))
    }
    fn reset_hard(&self, _branch: &str, _sha: &str) -> Result<()> {
        Err(unsupported("reset"))
    }
}

fn unsupported(op: &'static str) -> Error {
    Error::Unsupported {
        op,
        repo: PathBuf::new(),
    }
}

/// A git repository, driven through the layered backends.
pub struct Repo {
    root: PathBuf,
    signs: bool,
    backends: Vec<Box<dyn Backend>>,
}

impl std::fmt::Debug for Repo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repo")
            .field("root", &self.root)
            .field("signs", &self.signs)
            .finish_non_exhaustive()
    }
}

macro_rules! route {
    ($self:ident, $op:literal, $network:expr, |$b:ident| $call:expr) => {{
        let mut failure = None;
        for $b in &$self.backends {
            match $call {
                Err(Error::Unsupported { .. }) => {}
                Err(e) if $network => {
                    tracing::debug!(backend = $b.name(), op = $op, error = %e, "falling back");
                    failure = Some(e);
                }
                result => {
                    if $b.name() == "git" {
                        tracing::debug!(op = $op, repo = %$self.root.display(), "using the git CLI");
                    }
                    return result;
                }
            }
        }
        Err(failure.unwrap_or_else(|| Error::Unsupported { op: $op, repo: $self.root.clone() }))
    }};
}

impl Repo {
    /// Open the repository whose work tree contains `path`.
    ///
    /// # Errors
    /// `path` is not inside a git work tree.
    pub fn open(path: &Path) -> Result<Self> {
        let gix = gix::Gix::discover(path)?;
        let root = gix.root().to_owned();
        let signs = gix.signs_commits()?;
        Ok(Self {
            backends: vec![
                Box::new(gix),
                Box::new(git2::Git2::new(root.clone())),
                Box::new(cli::Cli::new(root.clone())),
            ],
            root,
            signs,
        })
    }

    /// The work tree's root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether commits here are to be signed (`commit.gpgsign`).
    #[must_use]
    pub fn signs_commits(&self) -> bool {
        self.signs
    }

    /// The checked-out branch's short name, or `None` when HEAD is detached.
    ///
    /// # Errors
    /// HEAD cannot be read.
    pub fn head_branch(&self) -> Result<Option<String>> {
        route!(self, "read HEAD", false, |b| b.head_branch())
    }

    /// The commit `spec` names, if it exists.
    ///
    /// # Errors
    /// The repository cannot be read.
    pub fn rev_parse(&self, spec: &str) -> Result<Option<String>> {
        route!(self, "resolve a revision", false, |b| b.rev_parse(spec))
    }

    /// The commit `spec` names.
    ///
    /// # Errors
    /// It does not exist.
    pub fn resolve(&self, spec: &str) -> Result<String> {
        self.rev_parse(spec)?.ok_or_else(|| Error::Git {
            backend: "gix",
            repo: self.root.clone(),
            message: format!("`{spec}` does not name a commit"),
        })
    }

    /// Whether tracked files differ from HEAD (untracked files don't count).
    ///
    /// # Errors
    /// Status cannot be computed.
    pub fn is_dirty(&self) -> Result<bool> {
        route!(self, "check for changes", false, |b| b.is_dirty())
    }

    /// The operation left in progress (`rebase`, `merge`, ...), if any.
    ///
    /// # Errors
    /// The repository cannot be read.
    pub fn in_progress(&self) -> Result<Option<String>> {
        route!(self, "read the repository state", false, |b| b
            .in_progress())
    }

    /// Every remote's name and fetch URL.
    ///
    /// # Errors
    /// The config cannot be read.
    pub fn remotes(&self) -> Result<Vec<(String, String)>> {
        route!(self, "list remotes", false, |b| b.remotes())
    }

    /// The URL of `remote`.
    ///
    /// # Errors
    /// The config cannot be read.
    pub fn remote_url(&self, remote: &str) -> Result<Option<String>> {
        Ok(self
            .remotes()?
            .into_iter()
            .find(|(n, _)| n == remote)
            .map(|(_, u)| u))
    }

    /// The remote `branch` pushes to (`push == true`) or pulls from.
    ///
    /// # Errors
    /// The config cannot be read.
    pub fn branch_remote(&self, branch: &str, push: bool) -> Result<Option<String>> {
        route!(self, "read a branch's remote", false, |b| b
            .branch_remote(branch, push))
    }

    /// The branch `refs/remotes/<remote>/HEAD` points at, if known.
    ///
    /// # Errors
    /// The refs cannot be read.
    pub fn remote_head(&self, remote: &str) -> Result<Option<String>> {
        route!(self, "read a remote's HEAD", false, |b| b
            .remote_head(remote))
    }

    /// Whether `ancestor` is reachable from `of` (or equal to it).
    ///
    /// # Errors
    /// Either commit is missing.
    pub fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        route!(self, "compare ancestry", false, |b| b
            .is_ancestor(ancestor, of))
    }

    /// Commits reachable from `tip` but not from `hide`.
    ///
    /// # Errors
    /// Either commit is missing.
    pub fn commits(&self, tip: &str, hide: &str) -> Result<Vec<CommitInfo>> {
        route!(self, "walk history", false, |b| b.commits(tip, hide))
    }

    /// `user.email`.
    ///
    /// # Errors
    /// The config cannot be read.
    pub fn user_email(&self) -> Result<Option<String>> {
        route!(self, "read the user's identity", false, |b| b.user_email())
    }

    /// A config value (`branch.main.pushRemote`).
    ///
    /// # Errors
    /// The config cannot be read.
    pub fn config_string(&self, key: &str) -> Result<Option<String>> {
        route!(self, "read config", false, |b| b.config_string(key))
    }

    /// Files with unresolved conflicts.
    ///
    /// # Errors
    /// The index cannot be read.
    pub fn conflicted(&self) -> Result<Vec<PathBuf>> {
        route!(self, "list conflicts", false, |b| b.conflicted())
    }

    /// Every file the index tracks, relative to the work tree.
    ///
    /// # Errors
    /// The index cannot be read.
    pub fn tracked_files(&self) -> Result<Vec<PathBuf>> {
        route!(self, "list tracked files", false, |b| b.tracked_files())
    }

    /// Fetch `remote`.
    ///
    /// # Errors
    /// Every backend failed to fetch.
    pub fn fetch(&self, remote: &str) -> Result<()> {
        route!(self, "fetch", true, |b| b.fetch(remote))
    }

    /// Point the ref `name` at `sha`.
    ///
    /// # Errors
    /// The ref cannot be written.
    pub fn set_ref(&self, name: &str, sha: &str) -> Result<()> {
        route!(self, "move a ref", false, |b| b.set_ref(name, sha))
    }

    /// Create `branch` at `at` and check it out.
    ///
    /// # Errors
    /// The branch exists or cannot be checked out.
    pub fn switch_new(&self, branch: &str, at: &str) -> Result<()> {
        route!(self, "create a branch", false, |b| b.switch_new(branch, at))
    }

    /// Rebase the checked-out branch onto `onto`.
    ///
    /// # Errors
    /// The rebase could not start or failed for a reason other than conflicts.
    pub fn rebase(&self, onto: &str) -> Result<Integration> {
        route!(self, "rebase", false, |b| b.rebase(onto))
    }

    /// Merge `onto` into the checked-out branch.
    ///
    /// # Errors
    /// The merge could not start or failed for a reason other than conflicts.
    pub fn merge(&self, onto: &str, message: &str) -> Result<Integration> {
        route!(self, "merge", false, |b| b.merge(onto, message))
    }

    /// Commit every change to tracked files; returns the new commit.
    ///
    /// # Errors
    /// The commit failed (for instance, signing failed).
    pub fn commit_all(&self, message: &str) -> Result<String> {
        route!(self, "commit", false, |b| b.commit_all(message))
    }

    /// Sign the commits on the checked-out branch that none of `hide` can
    /// reach, and move the branch to the result. Returns how many commits
    /// were re-created; does nothing unless `commit.gpgsign` is set.
    ///
    /// A commit is re-created when it is unsigned or a parent of it was;
    /// signed commits with unchanged parents are kept as they are, so this
    /// can be run again after a failure. Tree, parents, author, committer
    /// (with their dates) and message are kept; only the signature, and so
    /// the id, change. The work tree and index are untouched.
    ///
    /// # Errors
    /// HEAD is detached, a commit has a header that re-creating it would
    /// drop, or signing failed (for instance, the key is locked). The branch
    /// then still points where it did.
    pub fn sign_new_commits(&self, hide: &[String]) -> Result<usize> {
        if !self.signs {
            return Ok(0);
        }
        let Some(branch) = self.head_branch()? else {
            return Err(Error::Usage(format!(
                "{}: HEAD is detached, so there is no branch to sign",
                self.root.display()
            )));
        };
        let head = self.resolve("HEAD")?;
        let new: HashSet<String> = self.commit_ids(&head, hide)?.into_iter().collect();
        let mut done = HashMap::new();
        let signed_head = self.resign(&head, &new, &mut done)?;
        if signed_head != head {
            self.set_ref(&format!("refs/heads/{branch}"), &signed_head)?;
        }
        Ok(done.iter().filter(|(old, new)| old != new).count())
    }

    fn commit_ids(&self, tip: &str, hide: &[String]) -> Result<Vec<String>> {
        route!(self, "walk history", false, |b| b.commit_ids(tip, hide))
    }

    fn commit_record(&self, sha: &str) -> Result<CommitRecord> {
        route!(self, "read a commit", false, |b| b.commit_record(sha))
    }

    fn commit_tree_signed(&self, record: &CommitRecord, parents: &[String]) -> Result<String> {
        route!(self, "sign a commit", false, |b| b
            .commit_tree_signed(record, parents))
    }

    /// The signed counterpart of `sha`, re-creating it (and, first, its new
    /// parents) as needed.
    fn resign(
        &self,
        sha: &str,
        new: &HashSet<String>,
        done: &mut HashMap<String, String>,
    ) -> Result<String> {
        if !new.contains(sha) {
            return Ok(sha.to_owned());
        }
        if let Some(signed) = done.get(sha) {
            return Ok(signed.clone());
        }
        let record = self.commit_record(sha)?;
        let parents = record
            .parents
            .iter()
            .map(|p| self.resign(p, new, done))
            .collect::<Result<Vec<_>>>()?;
        let signed = if record.signed && parents == record.parents {
            sha.to_owned()
        } else if !record.other_headers.is_empty() {
            return Err(Error::Usage(format!(
                "{}: commit {sha} has headers ({}) that re-signing it would drop; sign it by hand",
                self.root.display(),
                record.other_headers.join(", ")
            )));
        } else {
            self.commit_tree_signed(&record, &parents)?
        };
        done.insert(sha.to_owned(), signed.clone());
        Ok(signed)
    }

    /// Push `branch` to `remote`. With `lease`, force the push only if the
    /// remote branch is still at that commit.
    ///
    /// # Errors
    /// The push was rejected or failed.
    pub fn push(
        &self,
        remote: &str,
        branch: &str,
        lease: Option<&str>,
        set_upstream: bool,
    ) -> Result<()> {
        route!(self, "push", true, |b| b.push(
            remote,
            branch,
            lease,
            set_upstream
        ))
    }

    /// Abort whatever operation is in progress.
    ///
    /// # Errors
    /// The abort failed.
    pub fn abort(&self) -> Result<()> {
        route!(self, "abort", false, |b| b.abort())
    }

    /// Check out `branch` pointing at `sha`, discarding changes.
    ///
    /// # Errors
    /// The reset failed.
    pub fn reset_hard(&self, branch: &str, sha: &str) -> Result<()> {
        route!(self, "reset", false, |b| b.reset_hard(branch, sha))
    }
}

pub(crate) fn git_err<'a>(
    backend: &'static str,
    repo: &'a Path,
) -> impl Fn(&dyn std::fmt::Display) -> Error + 'a {
    move |e| Error::Git {
        backend,
        repo: repo.to_owned(),
        message: e.to_string(),
    }
}
