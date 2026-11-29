//! lockmerge: resolve `Cargo.lock` merge conflicts.
//!
//! A lock file is generated from the manifests, so a conflict in it rarely
//! needs a person. There are two ways in:
//!
//! - As a **git merge driver** ([`driver`]): git hands over the three
//!   sides while it merges, and a [package-level merge](merge::merge)
//!   settles the lock unless both sides changed the same package
//!   differently. Git hasn't written the merged manifests yet at that
//!   point, so cargo isn't run; your next build tidies anything left over.
//! - **After git has stopped** on conflicts ([`resolve`],
//!   [`resolve_and_continue`]): the manifests are merged by then, so the
//!   merged lock is relocked with cargo against them, staged, and the
//!   rebase, merge or cherry-pick carries on.

pub mod cargo;
pub mod error;
pub mod git;
pub mod lockfile;
pub mod merge;
pub mod resolve;

pub use cargo::Cargo;
pub use error::{Error, Result};
pub use git::Git;
pub use lockfile::Lockfile;
pub use merge::{Merged, merge};
pub use resolve::{Outcome, Resolution, Resolved, Unresolved, resolve, resolve_and_continue};

/// The merge-driver step: merge three lock files' texts (`base` is empty
/// when the sides have no common ancestor). Returns the merged text, or
/// what both sides changed differently, when a person (or [`resolve`],
/// with cargo) has to decide.
///
/// # Errors
/// A side isn't a lock file this crate can read.
pub fn driver(base: &str, ours: &str, theirs: &str) -> Result<Result<String, Vec<String>>> {
    let merged = merge(
        &Lockfile::parse(base, "base")?,
        &Lockfile::parse(ours, "ours")?,
        &Lockfile::parse(theirs, "theirs")?,
    );
    Ok(if merged.is_clean() {
        Ok(merged.lockfile.to_text())
    } else {
        Err(merged.conflicts)
    })
}
