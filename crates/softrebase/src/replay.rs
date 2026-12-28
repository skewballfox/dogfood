//! Replaying a merged branch's commits onto the side it merged.

use std::path::PathBuf;

use crate::error::{Error, Result};
use crate::git::{Git, Meta, text};
use crate::tree::display;
use crate::{Commit, Rebuilt};

/// A commit to be made.
struct Step {
    meta: Meta,
    tree: String,
    /// It changed nothing to begin with, so it is kept though empty.
    empty: bool,
    interim: Vec<PathBuf>,
}

/// With HEAD a finished merge of main into a branch (the branch its first
/// parent), replace it with the branch's commits, in a line on main. See
/// the [crate docs](crate) for what each commit holds.
///
/// Authors, their dates and messages are kept. The tree at HEAD, the index
/// and the work tree stay exactly as they are.
///
/// # Errors
/// [`Error::Unsupported`] if the history can't be replayed, or git fails.
/// Either way the merge is still in place.
pub fn replay(git: &Git) -> Result<Rebuilt> {
    git.require_version()?;
    let was = git.resolve("HEAD")?;
    let parents = git.parents(&was)?;
    let [tip, onto] = parents.as_slice() else {
        return Err(Error::Usage("HEAD isn't a merge of two commits".into()));
    };

    let mut head = onto.clone();
    let mut tree = git.tree_of(onto)?;
    let (mut commits, mut dropped) = (Vec::new(), Vec::new());
    for step in steps(git, &was, tip, onto)? {
        let subject = step.meta.subject();
        if step.tree == tree && !step.empty {
            dropped.push(subject);
            continue;
        }
        head = git.commit(&step.tree, &head, &step.meta)?;
        tree = step.tree;
        commits.push(Commit {
            id: head.clone(),
            subject,
            interim: step.interim,
        });
    }
    git.move_head(&head, &was, "softrebase: replay the merged commits")?;
    Ok(Rebuilt {
        was,
        head,
        onto: onto.clone(),
        commits,
        dropped,
    })
}

/// The commits of `merge` (of `onto` into `tip`), moved onto `onto`.
fn steps(git: &Git, merge: &str, tip: &str, onto: &str) -> Result<Vec<Step>> {
    let list = git.line(&[
        "rev-list",
        "--reverse",
        "--first-parent",
        "--parents",
        tip,
        &format!("^{onto}"),
    ])?;
    let mut steps = Vec::new();
    // The commit of main that `steps` start from.
    let mut base: Option<String> = None;
    for line in list.lines() {
        let mut ids = line.split(' ');
        let id = ids.next().unwrap_or_default();
        let parents: Vec<&str> = ids.collect();
        let Some(&first) = parents.first() else {
            return Err(Error::Unsupported(
                "the branch shares no history with what was merged".into(),
            ));
        };
        let from = base.get_or_insert_with(|| first.to_owned()).clone();
        match parents.as_slice() {
            [parent] => {
                let tree = git.tree_of(id)?;
                steps.push(Step {
                    meta: git.meta(id)?,
                    empty: tree == git.tree_of(parent)?,
                    tree,
                    interim: Vec::new(),
                });
            }
            // An earlier merge of main: dissolve it as well.
            [_, main] if git.is_ancestor(main, onto)? && git.is_ancestor(&from, main)? => {
                steps = move_onto(git, steps, &from, main, id)?;
                base = Some((*main).to_owned());
            }
            _ => {
                return Err(Error::Unsupported(format!(
                    "the branch merged something other than main ({} \"{}\"), \
                     which can't be replayed in a line",
                    id.get(..10).unwrap_or(id),
                    git.meta(id)?.subject()
                )));
            }
        }
    }
    match base {
        Some(base) => move_onto(git, steps, &base, onto, merge),
        None => Ok(steps),
    }
}

/// Move `steps`, which start from `base`, onto `onto`, to end at the tree
/// of `merge`, the commit that merged the two.
fn move_onto(
    git: &Git,
    mut steps: Vec<Step>,
    base: &str,
    onto: &str,
    merge: &str,
) -> Result<Vec<Step>> {
    let resolved = git.tree_of(merge)?;
    let mut end = git.tree_of(onto)?;
    if let Some(last) = steps.last() {
        let files = git.files(&resolved)?;
        let whole = git.merge_trees(base, onto, &last.tree)?;
        for step in &mut steps {
            let merged = git.merge_trees(base, onto, &step.tree)?;
            let mut changes = Vec::new();
            for (path, stages) in &merged.conflicts {
                let entry = if whole.conflicts.get(path) == Some(stages) {
                    files.get(path).cloned()
                } else {
                    refuse_made_up(path, onto, &step.tree)?;
                    let shown = display(path);
                    if !step.interim.contains(&shown) {
                        step.interim.push(shown);
                    }
                    git.prefer_theirs(stages)?
                };
                changes.push((path.clone(), entry));
            }
            step.tree = git.edit_tree(&merged.id, &changes)?;
            end.clone_from(&step.tree);
        }
    }
    if end != resolved {
        let mut meta = git.meta(merge)?;
        meta.message = format!(
            "Adapt to merged changes\n\nEdits made beyond resolving conflicts in:\n{}\n",
            meta.subject()
        )
        .into_bytes();
        meta.encoding = None;
        steps.push(Step {
            meta,
            tree: resolved,
            empty: false,
            interim: Vec::new(),
        });
    }
    Ok(steps)
}

/// Where a file and a directory collide, git moves the file to a made-up
/// name (`path~<side>`), which mustn't end up in a commit.
fn refuse_made_up(path: &[u8], ours: &str, theirs: &str) -> Result<()> {
    let shown = text(path);
    for side in [ours, theirs] {
        if let Some((real, _)) = shown.split_once(&format!("~{side}")) {
            return Err(Error::Unsupported(format!(
                "a file and a directory collide at {real} partway through the branch"
            )));
        }
    }
    Ok(())
}
