//! Resolve conflicted `Cargo.lock` files in a work tree stopped mid-merge,
//! and carry the operation on.
//!
//! Once git has stopped, every manifest that merged cleanly is in the work
//! tree, so the lock can be checked against them: the package-level merge
//! of the three sides is written, then cargo relocks it. If cargo refuses
//! that, "ours" relocked is tried instead. A lock whose workspace still has
//! a conflicted `Cargo.toml` is left alone: there is nothing to resolve it
//! against yet.

use std::path::{Path, PathBuf};

use crate::cargo::Cargo;
use crate::error::{Error, Result};
use crate::git::{Continued, Git, Stage};
use crate::lockfile::Lockfile;
use crate::merge::merge;

/// How a lock file was resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum How {
    /// The three-way merge was clean; cargo relocked it.
    Merged,
    /// Both sides changed some packages differently: those took "ours",
    /// and cargo relocked the result.
    TieBroken { conflicts: Vec<String> },
    /// The merge couldn't be used; "ours", relocked, was.
    Ours { why: String },
}

/// A lock file that was resolved and staged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    /// Relative to the top of the work tree.
    pub path: PathBuf,
    /// How.
    pub how: How,
}

/// A lock file that was left conflicted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unresolved {
    /// Relative to the top of the work tree.
    pub path: PathBuf,
    /// Why.
    pub reason: String,
}

/// The result of [`resolve`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolution {
    /// Lock files resolved and staged.
    pub resolved: Vec<Resolved>,
    /// Lock files left conflicted.
    pub unresolved: Vec<Unresolved>,
    /// Every path still conflicted afterwards, lock files or not.
    pub remaining: Vec<PathBuf>,
}

/// Where [`resolve_and_continue`] stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The operation in progress ran to completion.
    Finished,
    /// Nothing was in progress (conflicts from `git stash pop`, say); the
    /// lock files are resolved and staged.
    Resolved,
    /// The operation stopped for something other than a conflict (an
    /// `edit` in an interactive rebase).
    Paused,
    /// The commit being replayed changes nothing once its lock files are
    /// resolved (another side already made the change). It's left for a
    /// person to skip: dropping a commit isn't this crate's call.
    Empty,
    /// Conflicts remain that need a person.
    Conflicts {
        /// Every conflicted path.
        files: Vec<PathBuf>,
        /// The lock files among them, and why each was left.
        unresolved: Vec<Unresolved>,
    },
}

/// Whether `path` is a lock file this crate resolves.
#[must_use]
pub fn is_lockfile(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "Cargo.lock")
}

/// Resolve and stage every conflicted `Cargo.lock` that can be.
///
/// # Errors
/// Git fails, or a file can't be written.
pub fn resolve(git: &Git, cargo: &Cargo) -> Result<Resolution> {
    let conflicted = git.conflicted()?;
    let mut resolution = Resolution::default();
    for path in conflicted.iter().filter(|p| is_lockfile(p)) {
        match resolve_one(git, cargo, path, &conflicted)? {
            Ok(how) => resolution.resolved.push(Resolved {
                path: path.clone(),
                how,
            }),
            Err(reason) => resolution.unresolved.push(Unresolved {
                path: path.clone(),
                reason,
            }),
        }
    }
    resolution.remaining = git.conflicted()?;
    Ok(resolution)
}

/// [`resolve`], then continue the operation in progress, repeating for
/// as long as it stops on conflicts only in lock files. `on_resolved` hears
/// about each lock file as it is resolved.
///
/// # Errors
/// Git fails, including when continuing fails for a reason other than a
/// conflict.
pub fn resolve_and_continue(
    git: &Git,
    cargo: &Cargo,
    on_resolved: &mut dyn FnMut(&Resolved),
) -> Result<Outcome> {
    loop {
        let resolution = resolve(git, cargo)?;
        resolution.resolved.iter().for_each(&mut *on_resolved);
        if !resolution.remaining.is_empty() {
            return Ok(Outcome::Conflicts {
                files: resolution.remaining,
                unresolved: resolution.unresolved,
            });
        }
        let Some(operation) = git.operation()? else {
            return Ok(Outcome::Resolved);
        };
        match git.continue_operation(operation)? {
            Continued::Finished => return Ok(Outcome::Finished),
            Continued::Paused => return Ok(Outcome::Paused),
            Continued::Empty => return Ok(Outcome::Empty),
            Continued::Conflicts(files) if !files.iter().any(|f| is_lockfile(f)) => {
                return Ok(Outcome::Conflicts {
                    files,
                    unresolved: Vec::new(),
                });
            }
            Continued::Conflicts(_) => {}
        }
    }
}

/// `Ok(Ok(how))` when resolved, `Ok(Err(reason))` when left conflicted.
fn resolve_one(
    git: &Git,
    cargo: &Cargo,
    path: &Path,
    conflicted: &[PathBuf],
) -> Result<std::result::Result<How, String>> {
    let dir = path.parent().unwrap_or(Path::new(""));
    let workspace = git.root().join(dir);
    if !workspace.join("Cargo.toml").is_file() {
        return Ok(Err("there is no Cargo.toml next to it".into()));
    }
    let manifests: Vec<String> = conflicted
        .iter()
        .filter(|p| p.starts_with(dir) && p.file_name().is_some_and(|n| n == "Cargo.toml"))
        .map(|p| p.display().to_string())
        .collect();
    if !manifests.is_empty() {
        return Ok(Err(format!(
            "manifests conflict too; resolve {} first",
            manifests.join(", ")
        )));
    }
    let (Some(ours), Some(theirs)) = (
        git.stage(path, Stage::Ours)?,
        git.stage(path, Stage::Theirs)?,
    ) else {
        return Ok(Err("it was deleted on one side".into()));
    };
    let base = git.stage(path, Stage::Base)?.unwrap_or_default();

    // First choice: the merge (or "ours", if a side couldn't be read).
    let (first, how) = match (
        Lockfile::parse(&base, "base"),
        Lockfile::parse(&ours, "ours"),
        Lockfile::parse(&theirs, "theirs"),
    ) {
        (Ok(b), Ok(o), Ok(t)) => {
            let merged = merge(&b, &o, &t);
            let how = if merged.is_clean() {
                How::Merged
            } else {
                How::TieBroken {
                    conflicts: merged.conflicts.clone(),
                }
            };
            (merged.lockfile.to_text(), how)
        }
        (b, o, t) => {
            let why = [b.err(), o.err(), t.err()]
                .into_iter()
                .flatten()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("; ");
            (ours.clone(), How::Ours { why })
        }
    };

    let file = git.root().join(path);
    let relocked = |text: &str| -> Result<std::result::Result<(), String>> {
        std::fs::write(&file, text).map_err(|e| Error::io(&file, e))?;
        Ok(cargo.relock(&workspace).map_err(|e| e.to_string()))
    };
    let tried_ours = matches!(how, How::Ours { .. });
    let failure = match relocked(&first)? {
        Ok(()) => {
            git.add(path)?;
            return Ok(Ok(how));
        }
        Err(failure) => failure,
    };
    if !tried_ours && relocked(&ours)?.is_ok() {
        git.add(path)?;
        return Ok(Ok(How::Ours {
            why: format!("cargo refused the merge: {failure}"),
        }));
    }
    git.remerge(path)?;
    Ok(Err(format!("cargo couldn't relock it: {failure}")))
}
