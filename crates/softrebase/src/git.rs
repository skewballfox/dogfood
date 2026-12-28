//! The git commands rebuilding a branch needs.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::error::{Error, Result};

/// The oldest git whose `merge-tree` merges plain trees.
const MINIMUM: (u32, u32) = (2, 45);

/// How a merge ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Merge {
    /// The branch already contained the other side.
    UpToDate,
    /// The branch had no commits of its own, and moved to the other side.
    FastForwarded,
    /// HEAD is the merge commit.
    Merged,
    /// Stopped on conflicts in these files, with the merge in progress.
    Conflicts(Vec<PathBuf>),
}

/// A work tree, driven through the git CLI.
#[derive(Clone, Debug)]
pub struct Git {
    root: PathBuf,
    sign: bool,
}

/// What a new commit takes from an existing one.
#[derive(Clone, Debug)]
pub(crate) struct Meta {
    pub(crate) name: String,
    pub(crate) email: String,
    /// Git's raw form: seconds since the epoch and an offset.
    pub(crate) date: String,
    pub(crate) encoding: Option<String>,
    /// The message, byte for byte.
    pub(crate) message: Vec<u8>,
}

impl Meta {
    pub(crate) fn subject(&self) -> String {
        String::from_utf8_lossy(&self.message)
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or_default()
            .to_owned()
    }
}

/// Git's output as text, without the final newline.
pub(crate) fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_end_matches('\n')
        .to_owned()
}

impl Git {
    /// The work tree containing `path`, signing commits as
    /// `commit.gpgsign` says.
    ///
    /// # Errors
    /// `path` isn't in a git work tree, or git can't be started.
    pub fn open(path: &Path) -> Result<Self> {
        let mut git = Self {
            root: path.to_owned(),
            sign: false,
        };
        git.root = PathBuf::from(git.line(&["rev-parse", "--show-toplevel"])?);
        let sign = Command::new("git")
            .arg("-C")
            .arg(&git.root)
            .args(["config", "--type=bool", "commit.gpgsign"])
            .output()
            .map_err(Error::io("starting git"))?;
        git.sign = sign.status.success() && text(&sign.stdout) == "true";
        Ok(git)
    }

    /// Sign the commits made, or don't, whatever git's config says.
    #[must_use]
    pub fn signing(mut self, sign: bool) -> Self {
        self.sign = sign;
        self
    }

    /// The top of the work tree. Paths this crate returns are relative to it.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.root)
            .args(["-c", &format!("commit.gpgsign={}", self.sign)])
            .args(args)
            .env("GIT_EDITOR", "true");
        cmd
    }

    pub(crate) fn output(&self, args: &[&str]) -> Result<Output> {
        self.command(args)
            .output()
            .map_err(Error::io("starting git"))
    }

    pub(crate) fn failed(&self, args: &[&str], out: &Output) -> Error {
        Error::Command {
            command: format!("git {}", args.join(" ")),
            dir: self.root.clone(),
            stderr: format!("{}\n{}", text(&out.stdout), text(&out.stderr))
                .trim()
                .to_owned(),
        }
    }

    pub(crate) fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.output(args)?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(self.failed(args, &out))
        }
    }

    pub(crate) fn line(&self, args: &[&str]) -> Result<String> {
        Ok(text(&self.run(args)?))
    }

    /// Run git with `env` set and `input` on stdin.
    pub(crate) fn feed(&self, args: &[&str], env: &[(&str, &str)], input: &[u8]) -> Result<String> {
        let mut child = self
            .command(args)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(Error::io("starting git"))?;
        let written = child
            .stdin
            .take()
            .map_or(Ok(()), |mut s| s.write_all(input));
        let out = child
            .wait_with_output()
            .map_err(Error::io("waiting for git"))?;
        // A failed git explains a broken pipe better than the pipe does.
        if !out.status.success() {
            return Err(self.failed(args, &out));
        }
        written.map_err(Error::io("writing to git"))?;
        Ok(text(&out.stdout))
    }

    /// The commit `spec` names.
    ///
    /// # Errors
    /// There is no such commit.
    pub fn resolve(&self, spec: &str) -> Result<String> {
        let out = self.output(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{spec}^{{commit}}"),
        ])?;
        if out.status.success() {
            Ok(text(&out.stdout))
        } else {
            Err(Error::Usage(format!("`{spec}` isn't a commit")))
        }
    }

    /// The parents of the commit `spec` names.
    ///
    /// # Errors
    /// There is no such commit.
    pub fn parents(&self, spec: &str) -> Result<Vec<String>> {
        let id = self.resolve(spec)?;
        let line = self.line(&["rev-list", "--parents", "-1", &id])?;
        Ok(line.split(' ').skip(1).map(str::to_owned).collect())
    }

    pub(crate) fn tree_of(&self, commit: &str) -> Result<String> {
        self.line(&["rev-parse", "--verify", &format!("{commit}^{{tree}}")])
    }

    pub(crate) fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        let args = ["merge-base", "--is-ancestor", ancestor, of];
        let out = self.output(&args)?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(self.failed(&args, &out)),
        }
    }

    /// Whether a merge is in progress.
    ///
    /// # Errors
    /// Git fails.
    pub fn merging(&self) -> Result<bool> {
        let path = self.line(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "MERGE_HEAD",
        ])?;
        Ok(Path::new(&path).exists())
    }

    /// Paths with unresolved conflicts.
    ///
    /// # Errors
    /// Git fails.
    pub fn conflicted(&self) -> Result<Vec<PathBuf>> {
        let out = self.run(&[
            "diff",
            "--name-only",
            "--no-relative",
            "-z",
            "--diff-filter=U",
        ])?;
        let mut paths: Vec<PathBuf> = String::from_utf8_lossy(&out)
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .collect();
        paths.dedup();
        Ok(paths)
    }

    /// Merge `onto` into the checked-out branch, with `message` or git's own.
    ///
    /// # Errors
    /// The merge couldn't start, or failed for a reason other than conflicts.
    pub fn merge(&self, onto: &str, message: Option<&str>) -> Result<Merge> {
        let target = self.resolve(onto)?;
        let head = self.resolve("HEAD")?;
        if self.is_ancestor(&target, &head)? {
            return Ok(Merge::UpToDate);
        }
        let mut args = vec!["merge", "--quiet", "--ff", "--no-edit"];
        if let Some(message) = message {
            args.extend(["-m", message]);
        }
        args.push(onto);
        let out = self.output(&args)?;
        if out.status.success() {
            return Ok(if self.resolve("HEAD")? == target {
                Merge::FastForwarded
            } else {
                Merge::Merged
            });
        }
        let conflicts = self.conflicted()?;
        if conflicts.is_empty() {
            Err(self.failed(&args, &out))
        } else {
            Ok(Merge::Conflicts(conflicts))
        }
    }

    /// Commit the merge in progress, once its conflicts are resolved and
    /// staged.
    ///
    /// # Errors
    /// No merge is in progress, or it can't be committed.
    pub fn finish_merge(&self) -> Result<Merge> {
        if !self.merging()? {
            return Err(Error::Usage("no merge is in progress".into()));
        }
        let conflicts = self.conflicted()?;
        if !conflicts.is_empty() {
            return Ok(Merge::Conflicts(conflicts));
        }
        // `--no-edit` alone keeps git's `# Conflicts:` comment.
        self.run(&["commit", "--quiet", "--no-edit", "--cleanup=strip"])?;
        Ok(Merge::Merged)
    }

    pub(crate) fn require_version(&self) -> Result<()> {
        // `git version 2.45.1.windows.1`
        let version = self.line(&["version"])?;
        let mut numbers = version
            .split(' ')
            .nth(2)
            .unwrap_or_default()
            .split('.')
            .map_while(|n| n.parse::<u32>().ok());
        let found = (
            numbers.next().unwrap_or_default(),
            numbers.next().unwrap_or_default(),
        );
        if found < MINIMUM {
            return Err(Error::Unsupported(format!(
                "replaying commits needs git {}.{} or later (this is {version})",
                MINIMUM.0, MINIMUM.1
            )));
        }
        Ok(())
    }

    pub(crate) fn meta(&self, commit: &str) -> Result<Meta> {
        const WHAT: &str = "git cat-file commit";
        let raw = self.run(&["cat-file", "commit", commit])?;
        let split = raw
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or(Error::Output(WHAT))?;
        let (headers, message) = (&raw[..split], &raw[split + 2..]);
        let header = |name: &str| {
            headers
                .split(|b| *b == b'\n')
                .find_map(|l| l.strip_prefix(name.as_bytes())?.strip_prefix(b" "))
        };
        let author = header("author").ok_or(Error::Output(WHAT))?;
        let author = std::str::from_utf8(author).map_err(|_| {
            Error::Unsupported(format!("the author of commit {commit} isn't in UTF-8"))
        })?;
        // `Name <email> 1700000000 +0100`
        let (name, rest) = author.split_once('<').ok_or(Error::Output(WHAT))?;
        let (email, date) = rest.rsplit_once("> ").ok_or(Error::Output(WHAT))?;
        Ok(Meta {
            name: name.trim_end().to_owned(),
            email: email.to_owned(),
            date: date.to_owned(),
            encoding: header("encoding").map(text),
            message: message.to_owned(),
        })
    }

    /// Make a commit of `tree` on `parent`, with `meta`'s author and
    /// message, committed by the user now.
    pub(crate) fn commit(&self, tree: &str, parent: &str, meta: &Meta) -> Result<String> {
        let encoding = format!(
            "i18n.commitEncoding={}",
            meta.encoding.as_deref().unwrap_or("UTF-8")
        );
        let mut args = vec!["-c", &encoding, "commit-tree", tree, "-p", parent];
        if self.sign {
            args.push("-S");
        }
        // `@` marks the date as git's raw form.
        let date = format!("@{}", meta.date);
        let env = [
            ("GIT_AUTHOR_NAME", meta.name.as_str()),
            ("GIT_AUTHOR_EMAIL", meta.email.as_str()),
            ("GIT_AUTHOR_DATE", date.as_str()),
        ];
        // With no `-m`, the message is taken from stdin verbatim.
        self.feed(&args, &env, &meta.message)
    }

    /// Move HEAD (and the branch it is on) from `old` to `new`, whose trees
    /// are the same, so the index and work tree already match.
    pub(crate) fn move_head(&self, new: &str, old: &str, why: &str) -> Result<()> {
        if self.tree_of(new)? != self.tree_of(old)? {
            return Err(Error::Unsupported(
                "the rebuilt branch differs from the original; this is a bug in softrebase".into(),
            ));
        }
        self.run(&["update-ref", "-m", why, "HEAD", new, old])
            .map(drop)
    }
}
