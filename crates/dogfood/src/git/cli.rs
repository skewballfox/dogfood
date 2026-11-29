//! The git CLI backend: push, signing, and the last resort.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use super::{Backend, CommitRecord, Integration};
use crate::error::{Error, Result};

pub(super) struct Cli {
    root: PathBuf,
}

impl Cli {
    pub(super) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.root).args(args);
        // Never stop to ask for an editor or a password.
        cmd.env("GIT_EDITOR", "true")
            .env("GIT_TERMINAL_PROMPT", "0");
        cmd
    }

    /// Run git; `Ok(stdout)` on success, `Err((stdout, stderr))` on failure.
    fn try_run(&self, args: &[&str]) -> Result<std::result::Result<String, String>> {
        let out = self
            .command(args)
            .output()
            .map_err(|e| Error::io("git", e))?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if out.status.success() {
            Ok(Ok(stdout))
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr);
            Ok(Err(format!("{stdout}\n{stderr}").trim().to_owned()))
        }
    }

    /// Like [`Self::run`], with `input` on stdin and `env` set.
    fn run_with_input(&self, args: &[&str], env: &[(&str, &str)], input: &[u8]) -> Result<String> {
        let command = || format!("git {}", args.join(" "));
        let mut child = self
            .command(args)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::io("git", e))?;
        child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(input)
            .map_err(|e| Error::io(command(), e))?;
        let out = child
            .wait_with_output()
            .map_err(|e| Error::io(command(), e))?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if out.status.success() {
            Ok(stdout)
        } else {
            Err(Error::Command {
                command: command(),
                dir: self.root.clone(),
                stderr: format!("{stdout}\n{}", String::from_utf8_lossy(&out.stderr))
                    .trim()
                    .to_owned(),
            })
        }
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        self.try_run(args)?.map_err(|stderr| Error::Command {
            command: format!("git {}", args.join(" ")),
            dir: self.root.clone(),
            stderr,
        })
    }

    fn after_conflict(&self, op: &str, failure: String) -> Result<Integration> {
        let files = self.conflicted()?;
        if files.is_empty() {
            Err(Error::Command {
                command: format!("git {op}"),
                dir: self.root.clone(),
                stderr: failure,
            })
        } else {
            Ok(Integration::Conflict { files })
        }
    }
}

/// History is made unsigned and signed afterwards, as a whole (see
/// [signing](super#signing)).
const UNSIGNED: [&str; 2] = ["-c", "commit.gpgsign=false"];

impl Backend for Cli {
    fn name(&self) -> &'static str {
        "git"
    }

    fn rev_parse(&self, spec: &str) -> Result<Option<String>> {
        Ok(self
            .try_run(&["rev-parse", "--verify", "-q", &format!("{spec}^{{commit}}")])?
            .ok())
    }

    fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        Ok(self
            .try_run(&["merge-base", "--is-ancestor", ancestor, of])?
            .is_ok())
    }

    fn conflicted(&self) -> Result<Vec<PathBuf>> {
        let out = self.run(&["diff", "--name-only", "--diff-filter=U"])?;
        Ok(out
            .lines()
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect())
    }

    fn tracked_files(&self) -> Result<Vec<PathBuf>> {
        let out = self.run(&["ls-files", "-z"])?;
        Ok(out
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .collect())
    }

    fn fetch(&self, remote: &str) -> Result<()> {
        self.run(&["fetch", "--quiet", remote]).map(drop)
    }

    fn switch_new(&self, branch: &str, at: &str) -> Result<()> {
        self.run(&["switch", "--quiet", "-c", branch, at]).map(drop)
    }

    fn rebase(&self, onto: &str) -> Result<Integration> {
        match self.try_run(&[UNSIGNED[0], UNSIGNED[1], "rebase", "--quiet", onto])? {
            Ok(_) => Ok(Integration::Applied),
            Err(failure) => self.after_conflict("rebase", failure),
        }
    }

    fn merge(&self, onto: &str, message: &str) -> Result<Integration> {
        match self.try_run(&[
            UNSIGNED[0],
            UNSIGNED[1],
            "merge",
            "--quiet",
            "--no-edit",
            "-m",
            message,
            onto,
        ])? {
            Ok(_) => Ok(Integration::Applied),
            Err(failure) => self.after_conflict("merge", failure),
        }
    }

    fn commit_all(&self, message: &str) -> Result<String> {
        self.run(&[
            UNSIGNED[0],
            UNSIGNED[1],
            "commit",
            "--quiet",
            "-a",
            "-m",
            message,
        ])?;
        self.run(&["rev-parse", "HEAD"])
    }

    fn commit_tree_signed(&self, commit: &CommitRecord, parents: &[String]) -> Result<String> {
        let encoding = commit
            .encoding
            .as_ref()
            .map(|e| format!("i18n.commitEncoding={e}"));
        let mut args = Vec::new();
        if let Some(encoding) = &encoding {
            args.extend(["-c", encoding.as_str()]);
        }
        args.extend(["commit-tree", "-S", commit.tree.as_str()]);
        for p in parents {
            args.extend(["-p", p.as_str()]);
        }
        // `@` marks the date as git's raw form, which it then takes as is.
        let (author_date, committer_date) = (
            format!("@{}", commit.author.date),
            format!("@{}", commit.committer.date),
        );
        let env = [
            ("GIT_AUTHOR_NAME", commit.author.name.as_str()),
            ("GIT_AUTHOR_EMAIL", commit.author.email.as_str()),
            ("GIT_AUTHOR_DATE", author_date.as_str()),
            ("GIT_COMMITTER_NAME", commit.committer.name.as_str()),
            ("GIT_COMMITTER_EMAIL", commit.committer.email.as_str()),
            ("GIT_COMMITTER_DATE", committer_date.as_str()),
        ];
        // With no `-m`, `commit-tree` takes the message from stdin verbatim.
        self.run_with_input(&args, &env, &commit.message)
    }

    fn push(
        &self,
        remote: &str,
        branch: &str,
        lease: Option<&str>,
        set_upstream: bool,
    ) -> Result<()> {
        let lease = lease.map(|sha| format!("--force-with-lease=refs/heads/{branch}:{sha}"));
        let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
        let mut args = vec!["push", "--quiet"];
        if set_upstream {
            args.push("--set-upstream");
        }
        if let Some(lease) = &lease {
            args.push(lease);
        }
        args.extend([remote, refspec.as_str()]);
        self.run(&args).map(drop)
    }

    fn abort(&self) -> Result<()> {
        let git_dir = PathBuf::from(self.run(&["rev-parse", "--absolute-git-dir"])?);
        let op = if git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists() {
            "rebase"
        } else if git_dir.join("MERGE_HEAD").exists() {
            "merge"
        } else if git_dir.join("CHERRY_PICK_HEAD").exists() {
            "cherry-pick"
        } else if git_dir.join("REVERT_HEAD").exists() {
            "revert"
        } else {
            return Ok(());
        };
        self.run(&[op, "--abort"]).map(drop)
    }

    fn reset_hard(&self, branch: &str, sha: &str) -> Result<()> {
        self.run(&["checkout", "--quiet", "--force", "-B", branch, sha])
            .map(drop)
    }
}
