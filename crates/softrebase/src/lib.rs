//! softrebase: rebase a branch by merging once.
//!
//! `git rebase` replays commits one at a time, so a file that several of
//! them touch can conflict again at each. A merge conflicts once, but
//! leaves a merge commit. This crate takes the merge's result and the
//! rebase's shape:
//!
//! 1. [Merge](Git::merge) main into the branch, resolving conflicts once.
//! 2. [Replay](replay()) the branch's commits onto main. Each commit's tree
//!    is main merged with the branch *as of that commit*, and the last one
//!    is the finished merge's tree.
//!
//! So the branch ends at exactly the tree that was merged (and tested):
//! the work tree and index don't change, only history does.
//!
//! ## Conflicts
//!
//! Every commit keeps its own changes; none move to another commit. Where
//! a commit conflicts with main:
//!
//! - if it is the same conflict the merge had (the same three versions of
//!   the file), it takes the merge's resolution;
//! - otherwise a later commit changes the file again, and the resolution
//!   only says how the file ends up. The commit then uses its own lines
//!   where the two conflict, and main's everywhere else. The last commit
//!   to touch the file brings in the resolution. Such files are listed as
//!   [`interim`](Commit::interim): that commit may not build on its own.
//!
//! Edits made in the merge beyond its conflicts become a commit of their
//! own at the end.
//!
//! Earlier merges of main into the branch are dissolved the same way.
//! Merges of anything else can't be put in a line without losing commits,
//! so they are [refused](Error::Unsupported), leaving the merge in place.
//!
//! ## Squashing
//!
//! When a branch's commits are only save points, [`squash`](squash())
//! makes it one commit on main (`git reset --soft`, then commit).

pub mod error;
pub mod git;
mod replay;
mod squash;
mod tree;

pub use error::{Error, Result};
pub use git::{Git, Merge};
pub use replay::replay;
pub use squash::squash;

use std::path::PathBuf;

/// What rebuilding a branch did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rebuilt {
    /// Where the branch was (`git reset --keep` to it undoes the rebuild).
    pub was: String,
    /// Where it is now.
    pub head: String,
    /// The commit of main it now sits on.
    pub onto: String,
    /// Its commits, oldest first.
    pub commits: Vec<Commit>,
    /// Subjects of commits left out because they change nothing on top of
    /// main (it already has them, say).
    pub dropped: Vec<String>,
}

/// A commit of a rebuilt branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    /// Its id.
    pub id: String,
    /// Its message's first line.
    pub subject: String,
    /// Files that conflict with main as of this commit and change again
    /// later, so they have the branch's lines of the time rather than the
    /// final resolution. This commit needn't have changed them itself.
    pub interim: Vec<PathBuf>,
}
