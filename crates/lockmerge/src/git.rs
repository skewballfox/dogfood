//! The git plumbing conflict resolution needs, through the git CLI.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::error::{Error, Result};

/// A git operation that can stop on conflicts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    /// `git rebase` (or `git pull --rebase`).
    Rebase,
    /// `git merge` (or `git pull`).
    Merge,
    /// `git cherry-pick`.
    CherryPick,
    /// `git revert`.
    Revert,
}

impl Operation {
    /// The git command's name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Rebase => "rebase",
            Self::Merge => "merge",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
        }
    }
}

/// One side of a conflicted path, as git keeps it in the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The common ancestor (stage 1).
    Base,
    /// The checked-out side (stage 2). In a rebase, this is the branch
    /// being rebased onto.
    Ours,
    /// The side coming in (stage 3). In a rebase, this is the commit being
    /// replayed.
    Theirs,
}

/// Where an operation stood after [`Git::continue_operation`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Continued {
    /// The operation is complete.
    Finished,
    /// It stopped again, on conflicts in these files.
    Conflicts(Vec<PathBuf>),
    /// It stopped for another reason (an `edit` or `break` in an
    /// interactive rebase).
    Paused,
    /// The commit being replayed changes nothing once resolved; it wasn't
    /// continued. `git rebase --skip` (or `cherry-pick --skip`) drops it.
    Empty,
}

/// A work tree, driven through the git CLI.
#[derive(Clone, Debug)]
pub struct Git {
    root: PathBuf,
    config: Vec<String>,
}

impl Git {
    /// The work tree containing `path`.
    ///
    /// # Errors
    /// `path` isn't in a git work tree, or git can't be started.
    pub fn open(path: &Path) -> Result<Self> {
        let probe = Self {
            root: path.to_owned(),
            config: Vec::new(),
        };
        let root = probe.run(["rev-parse", "--show-toplevel"])?;
        Ok(Self {
            root: PathBuf::from(root.trim_end_matches('\n')),
            config: Vec::new(),
        })
    }

    /// Pass `-c key=value` to every git command that makes commits (to
    /// leave them unsigned, say).
    #[must_use]
    pub fn with_config(mut self, key: &str, value: &str) -> Self {
        self.config.push(format!("{key}={value}"));
        self
    }

    /// The top of the work tree. Paths this type returns are relative to it.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.root);
        cmd
    }

    fn output<I, S>(mut cmd: Command, args: I) -> Result<(String, Output)>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<_> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let shown = format!(
            "git {}",
            args.iter()
                .map(|a| a.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ")
        );
        let out = cmd.args(&args).output().map_err(|e| Error::io("git", e))?;
        Ok((shown, out))
    }

    fn run<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (shown, out) = Self::output(self.command(), args)?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(self.failed(shown, &out))
        }
    }

    fn failed(&self, command: String, out: &Output) -> Error {
        Error::Command {
            command,
            dir: self.root.clone(),
            stderr: format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout).trim(),
                String::from_utf8_lossy(&out.stderr).trim()
            )
            .trim()
            .to_owned(),
        }
    }

    /// Paths with unresolved conflicts.
    ///
    /// # Errors
    /// Git fails.
    pub fn conflicted(&self) -> Result<Vec<PathBuf>> {
        let out = self.run([
            "diff",
            "--name-only",
            "--no-relative",
            "-z",
            "--diff-filter=U",
        ])?;
        let mut paths: Vec<PathBuf> = out
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .collect();
        paths.dedup();
        Ok(paths)
    }

    /// The content of `path` at `stage`, or `None` if that side doesn't
    /// have it (added on one side only, or deleted).
    ///
    /// # Errors
    /// Git fails for another reason.
    pub fn stage(&self, path: &Path, stage: Stage) -> Result<Option<String>> {
        let n = match stage {
            Stage::Base => 1,
            Stage::Ours => 2,
            Stage::Theirs => 3,
        };
        // `<mode> <object> <stage>\t<path>`, one entry per stage present.
        let entries = self.run([
            OsStr::new("ls-files"),
            OsStr::new("--unmerged"),
            OsStr::new("-z"),
            OsStr::new("--"),
            path.as_os_str(),
        ])?;
        let object = entries.split('\0').find_map(|entry| {
            let (meta, _) = entry.split_once('\t')?;
            let mut fields = meta.split(' ');
            let (_, object, s) = (fields.next()?, fields.next()?, fields.next()?);
            (s == n.to_string()).then(|| object.to_owned())
        });
        object
            .map(|o| self.run(["cat-file", "blob", &o]))
            .transpose()
    }

    /// Mark `path` resolved.
    ///
    /// # Errors
    /// Git fails.
    pub fn add(&self, path: &Path) -> Result<()> {
        self.run([OsStr::new("add"), OsStr::new("--"), path.as_os_str()])
            .map(drop)
    }

    /// Resolve `path` as `stage` has it, byte for byte, and mark it
    /// resolved.
    ///
    /// # Errors
    /// Git fails (for instance, `stage` doesn't have the path).
    pub fn take(&self, path: &Path, stage: Stage) -> Result<()> {
        let stage = match stage {
            Stage::Base => "--stage=1",
            Stage::Ours => "--stage=2",
            Stage::Theirs => "--stage=3",
        };
        self.run([
            OsStr::new("checkout-index"),
            OsStr::new("--force"),
            OsStr::new(stage),
            OsStr::new("--"),
            path.as_os_str(),
        ])?;
        self.add(path)
    }

    /// Put the conflict markers back in `path` (after a failed attempt).
    ///
    /// # Errors
    /// Git fails.
    pub fn remerge(&self, path: &Path) -> Result<()> {
        self.run([
            OsStr::new("checkout"),
            OsStr::new("-m"),
            OsStr::new("--"),
            path.as_os_str(),
        ])
        .map(drop)
    }

    /// The operation in progress, if any.
    ///
    /// # Errors
    /// Git fails.
    pub fn operation(&self) -> Result<Option<Operation>> {
        let exists = |name: &str| -> Result<bool> {
            let path = self.run(["rev-parse", "--path-format=absolute", "--git-path", name])?;
            Ok(Path::new(path.trim_end_matches('\n')).exists())
        };
        Ok(
            if exists("rebase-merge")? || exists("rebase-apply/rebasing")? {
                Some(Operation::Rebase)
            } else if exists("MERGE_HEAD")? {
                Some(Operation::Merge)
            } else if exists("CHERRY_PICK_HEAD")? {
                Some(Operation::CherryPick)
            } else if exists("REVERT_HEAD")? {
                Some(Operation::Revert)
            } else {
                None
            },
        )
    }

    /// Carry on with `operation` once nothing is left conflicted, without
    /// opening an editor (messages are kept as git prepared them).
    ///
    /// # Errors
    /// Git fails for a reason other than stopping again (the resolution
    /// left a commit empty, say).
    pub fn continue_operation(&self, operation: Operation) -> Result<Continued> {
        if matches!(operation, Operation::Rebase | Operation::CherryPick) {
            let (_, out) = Self::output(self.command(), ["diff", "--cached", "--quiet", "HEAD"])?;
            if out.status.success() {
                return Ok(Continued::Empty);
            }
        }
        let mut cmd = self.command();
        cmd.env("GIT_EDITOR", "true");
        for c in &self.config {
            cmd.arg("-c").arg(c);
        }
        let args: &[&str] = match operation {
            // `--no-edit` alone keeps git's `# Conflicts:` comment.
            Operation::Merge => &["commit", "--no-edit", "--cleanup=strip"],
            other => &[other.name(), "--continue"],
        };
        let (shown, out) = Self::output(cmd, args)?;
        let conflicts = self.conflicted()?;
        if !conflicts.is_empty() {
            return Ok(Continued::Conflicts(conflicts));
        }
        if !out.status.success() {
            return Err(self.failed(shown, &out));
        }
        Ok(if self.operation()?.is_some() {
            Continued::Paused
        } else {
            Continued::Finished
        })
    }
}
