//! The git2 (libgit2) backend: branches, merges, rebases and commits, all
//! unsigned (see [signing](super#signing)).

use std::path::PathBuf;

use git2::{BranchType, ErrorCode, Repository, build::CheckoutBuilder};

use super::{Backend, CommitInfo, Integration, git_err};
use crate::error::{Error, Result};

pub(super) struct Git2 {
    root: PathBuf,
}

impl Git2 {
    pub(super) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn open(&self) -> Result<Repository> {
        Repository::open(&self.root).map_err(|e| git_err("git2", &self.root)(&e))
    }

    fn err(&self) -> impl Fn(git2::Error) -> Error + '_ {
        move |e| git_err("git2", &self.root)(&e)
    }
}

impl Backend for Git2 {
    fn name(&self) -> &'static str {
        "git2"
    }

    fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        let repo = self.open()?;
        let (a, b) = (
            git2::Oid::from_str(ancestor).map_err(self.err())?,
            git2::Oid::from_str(of).map_err(self.err())?,
        );
        Ok(a == b || repo.graph_descendant_of(b, a).map_err(self.err())?)
    }

    fn commits(&self, tip: &str, hide: &str) -> Result<Vec<CommitInfo>> {
        let repo = self.open()?;
        let mut walk = repo.revwalk().map_err(self.err())?;
        walk.push(git2::Oid::from_str(tip).map_err(self.err())?)
            .map_err(self.err())?;
        walk.hide(git2::Oid::from_str(hide).map_err(self.err())?)
            .map_err(self.err())?;
        walk.map(|oid| {
            let oid = oid.map_err(self.err())?;
            let commit = repo.find_commit(oid).map_err(self.err())?;
            Ok(CommitInfo {
                sha: oid.to_string(),
                author_email: commit.author().email().unwrap_or_default().to_owned(),
            })
        })
        .collect()
    }

    fn conflicted(&self) -> Result<Vec<PathBuf>> {
        let repo = self.open()?;
        let index = repo.index().map_err(self.err())?;
        let mut files = Vec::new();
        for c in index.conflicts().map_err(self.err())? {
            let c = c.map_err(self.err())?;
            if let Some(entry) = c.our.or(c.their).or(c.ancestor) {
                files.push(PathBuf::from(
                    String::from_utf8_lossy(&entry.path).into_owned(),
                ));
            }
        }
        files.sort();
        files.dedup();
        Ok(files)
    }

    fn switch_new(&self, branch: &str, at: &str) -> Result<()> {
        let repo = self.open()?;
        let commit = repo
            .find_commit(git2::Oid::from_str(at).map_err(self.err())?)
            .map_err(self.err())?;
        repo.branch(branch, &commit, false).map_err(self.err())?;
        repo.checkout_tree(commit.as_object(), Some(CheckoutBuilder::new().safe()))
            .map_err(self.err())?;
        repo.set_head(&format!("refs/heads/{branch}"))
            .map_err(self.err())
    }

    fn rebase(&self, onto: &str) -> Result<Integration> {
        let repo = self.open()?;
        let upstream = repo
            .find_annotated_commit(git2::Oid::from_str(onto).map_err(self.err())?)
            .map_err(self.err())?;
        let sig = repo.signature().map_err(self.err())?;
        let mut rebase = repo
            .rebase(None, Some(&upstream), None, None)
            .map_err(self.err())?;
        while let Some(op) = rebase.next() {
            op.map_err(self.err())?;
            if repo.index().map_err(self.err())?.has_conflicts() {
                // libgit2's rebase state is not one `git rebase --continue`
                // understands; let the CLI redo it and leave git's own state.
                rebase.abort().map_err(self.err())?;
                return Err(Error::Unsupported {
                    op: "rebase with conflicts",
                    repo: self.root.clone(),
                });
            }
            match rebase.commit(None, &sig, None) {
                Ok(_) => {}
                // The change is already upstream: drop the empty commit.
                Err(e) if e.code() == ErrorCode::Applied => {}
                Err(e) => return Err(self.err()(e)),
            }
        }
        rebase.finish(Some(&sig)).map_err(self.err())?;
        Ok(Integration::Applied)
    }

    fn merge(&self, onto: &str, message: &str) -> Result<Integration> {
        let repo = self.open()?;
        let theirs = repo
            .find_annotated_commit(git2::Oid::from_str(onto).map_err(self.err())?)
            .map_err(self.err())?;
        let (analysis, _) = repo.merge_analysis(&[&theirs]).map_err(self.err())?;
        if analysis.is_up_to_date() {
            return Ok(Integration::UpToDate);
        }
        let head = repo.head().map_err(self.err())?;
        if analysis.is_fast_forward() {
            let name = head.name().unwrap_or("HEAD").to_owned();
            let target = repo.find_object(theirs.id(), None).map_err(self.err())?;
            repo.checkout_tree(&target, Some(CheckoutBuilder::new().safe()))
                .map_err(self.err())?;
            repo.reference(&name, theirs.id(), true, "dogfood: fast-forward")
                .map_err(self.err())?;
            return Ok(Integration::Applied);
        }
        repo.merge(&[&theirs], None, Some(CheckoutBuilder::new().safe()))
            .map_err(self.err())?;
        let mut index = repo.index().map_err(self.err())?;
        if index.has_conflicts() {
            // MERGE_HEAD and friends are git-compatible: `git commit`
            // finishes, with our message rather than libgit2's.
            let msg = repo.path().join("MERGE_MSG");
            std::fs::write(&msg, format!("{message}\n")).map_err(|e| Error::io(&msg, e))?;
            return Ok(Integration::Conflict {
                files: self.conflicted()?,
            });
        }
        let tree = repo
            .find_tree(index.write_tree().map_err(self.err())?)
            .map_err(self.err())?;
        let sig = repo.signature().map_err(self.err())?;
        let ours = head.peel_to_commit().map_err(self.err())?;
        let theirs = repo.find_commit(theirs.id()).map_err(self.err())?;
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &[&ours, &theirs])
            .map_err(self.err())?;
        repo.cleanup_state().map_err(self.err())?;
        Ok(Integration::Applied)
    }

    fn commit_all(&self, message: &str) -> Result<String> {
        let repo = self.open()?;
        let mut index = repo.index().map_err(self.err())?;
        // Like `git commit -a`: tracked files only.
        index.update_all(["*"], None).map_err(self.err())?;
        index.write().map_err(self.err())?;
        let tree = repo
            .find_tree(index.write_tree().map_err(self.err())?)
            .map_err(self.err())?;
        let sig = repo.signature().map_err(self.err())?;
        let parent = repo
            .head()
            .and_then(|h| h.peel_to_commit())
            .map_err(self.err())?;
        let oid = repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &[&parent])
            .map_err(self.err())?;
        Ok(oid.to_string())
    }

    fn abort(&self) -> Result<()> {
        let repo = self.open()?;
        if repo.state() != git2::RepositoryState::Merge {
            return Err(Error::Unsupported {
                op: "abort",
                repo: self.root.clone(),
            });
        }
        let head = repo
            .head()
            .and_then(|h| h.peel_to_commit())
            .map_err(self.err())?;
        repo.reset(head.as_object(), git2::ResetType::Hard, None)
            .map_err(self.err())?;
        repo.cleanup_state().map_err(self.err())
    }

    fn reset_hard(&self, branch: &str, sha: &str) -> Result<()> {
        let repo = self.open()?;
        if repo.state() != git2::RepositoryState::Clean {
            return Err(Error::Unsupported {
                op: "reset",
                repo: self.root.clone(),
            });
        }
        let commit = repo
            .find_commit(git2::Oid::from_str(sha).map_err(self.err())?)
            .map_err(self.err())?;
        match repo.find_branch(branch, BranchType::Local) {
            Ok(mut b) => {
                b.get_mut()
                    .set_target(commit.id(), "dogfood: abort")
                    .map_err(self.err())?;
            }
            Err(_) => {
                repo.branch(branch, &commit, true).map_err(self.err())?;
            }
        }
        repo.set_head(&format!("refs/heads/{branch}"))
            .map_err(self.err())?;
        repo.reset(commit.as_object(), git2::ResetType::Hard, None)
            .map_err(self.err())
    }
}
