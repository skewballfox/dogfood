//! Merging trees without a work tree.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::error::{Error, Result};
use crate::git::{Git, text};

/// A path as git stores it: bytes, relative to the top.
pub(crate) type TreePath = Vec<u8>;

/// A file in a tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    mode: String,
    id: String,
}

impl Entry {
    fn is_file(&self) -> bool {
        self.mode.starts_with("100")
    }
}

/// The versions of a conflicted path: base, ours, theirs.
pub(crate) type Stages = [Option<Entry>; 3];

/// A path's new content, or its removal.
pub(crate) type Change = (TreePath, Option<Entry>);

/// A merge of two trees.
#[derive(Clone, Debug)]
pub(crate) struct MergedTree {
    /// The result, with conflict markers where it conflicted.
    pub(crate) id: String,
    pub(crate) conflicts: BTreeMap<TreePath, Stages>,
}

pub(crate) fn display(path: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(path).into_owned())
}

/// `<meta>\t<path>`, with `meta` split at spaces.
fn record(line: &[u8]) -> Option<([String; 3], TreePath)> {
    let tab = line.iter().position(|b| *b == b'\t')?;
    let meta: Vec<String> = text(&line[..tab]).split(' ').map(str::to_owned).collect();
    Some((meta.try_into().ok()?, line[tab + 1..].to_vec()))
}

impl Git {
    /// Every file in `tree`.
    pub(crate) fn files(&self, tree: &str) -> Result<BTreeMap<TreePath, Entry>> {
        let out = self.run(&["ls-tree", "-r", "-z", "--full-tree", tree])?;
        out.split(|b| *b == 0)
            .filter(|l| !l.is_empty())
            .map(|line| {
                let ([mode, _, id], path) = record(line)?;
                Some((path, Entry { mode, id }))
            })
            .collect::<Option<_>>()
            .ok_or(Error::Output("git ls-tree"))
    }

    /// Merge the trees `ours` and `theirs`, which diverged at `base`.
    pub(crate) fn merge_trees(&self, base: &str, ours: &str, theirs: &str) -> Result<MergedTree> {
        let bad = || Error::Output("git merge-tree");
        let base = format!("--merge-base={base}");
        let args = [
            "merge-tree",
            "--write-tree",
            "--no-messages",
            "-z",
            &base,
            ours,
            theirs,
        ];
        let out = self.output(&args)?;
        if !matches!(out.status.code(), Some(0 | 1)) {
            return Err(self.failed(&args, &out));
        }
        let mut lines = out.stdout.split(|b| *b == 0).filter(|l| !l.is_empty());
        let id = text(lines.next().ok_or_else(bad)?);
        let mut conflicts: BTreeMap<TreePath, Stages> = BTreeMap::new();
        for line in lines {
            let ([mode, id, stage], path) = record(line).ok_or_else(bad)?;
            let stage = match stage.as_str() {
                "1" => 0,
                "2" => 1,
                "3" => 2,
                _ => return Err(bad()),
            };
            conflicts.entry(path).or_default()[stage] = Some(Entry { mode, id });
        }
        Ok(MergedTree { id, conflicts })
    }

    /// Settle a conflicted path without its resolution: main's changes
    /// where they don't conflict, the commit's where they do.
    pub(crate) fn prefer_theirs(&self, stages: &Stages) -> Result<Option<Entry>> {
        let [Some(base), Some(ours), Some(theirs)] = stages else {
            // Added or deleted on a side: as the commit has it.
            return Ok(stages[2].clone());
        };
        if !(base.is_file() && ours.is_file() && theirs.is_file()) {
            return Ok(Some(theirs.clone()));
        }
        let out = self.output(&[
            "merge-file",
            "--object-id",
            "--theirs",
            "--quiet",
            &ours.id,
            &base.id,
            &theirs.id,
        ])?;
        if !out.status.success() {
            // Binary files can't be merged by line.
            return Ok(Some(theirs.clone()));
        }
        let mode = if theirs.mode == base.mode {
            &ours.mode
        } else {
            &theirs.mode
        };
        Ok(Some(Entry {
            mode: mode.clone(),
            id: text(&out.stdout),
        }))
    }

    /// `tree` with `changes` made; returns the new tree.
    pub(crate) fn edit_tree(&self, tree: &str, changes: &[Change]) -> Result<String> {
        if changes.is_empty() {
            return Ok(tree.to_owned());
        }
        let dir = tempfile::tempdir().map_err(Error::io("making a temporary directory"))?;
        let index = dir.path().join("index");
        let index = index.to_str().ok_or_else(|| {
            Error::Unsupported("the temporary directory's path isn't UTF-8".into())
        })?;
        let env = [("GIT_INDEX_FILE", index)];
        self.feed(&["read-tree", tree], &env, &[])?;
        // Removals first: one may be a file where another path needs a
        // directory.
        let mut input = Vec::new();
        let mut line = |meta: String, path: &[u8]| {
            input.extend_from_slice(meta.as_bytes());
            input.push(b'\t');
            input.extend_from_slice(path);
            input.push(0);
        };
        for (path, _) in changes {
            line(format!("0 {}", "0".repeat(tree.len())), path);
        }
        for (path, entry) in changes {
            if let Some(Entry { mode, id }) = entry {
                line(format!("{mode} {id}"), path);
            }
        }
        self.feed(&["update-index", "-z", "--index-info"], &env, &input)?;
        self.feed(&["write-tree"], &env, &[])
    }
}
