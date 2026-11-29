//! The gix (gitoxide) backend: reads, ancestry, fetch and ref updates.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gix::bstr::ByteSlice;
use gix::remote::Direction;

use super::{Backend, CommitInfo, CommitRecord, Identity, git_err};
use crate::error::{Error, Result};

pub(super) struct Gix {
    repo: gix::Repository,
    root: PathBuf,
}

impl Gix {
    pub(super) fn discover(path: &Path) -> Result<Self> {
        let repo = gix::discover(path).map_err(|e| Error::Git {
            backend: "gix",
            repo: path.to_owned(),
            message: e.to_string(),
        })?;
        let root = repo
            .workdir()
            .ok_or_else(|| Error::Usage(format!("{} is a bare repository", path.display())))?
            .to_owned();
        let root = root.canonicalize().map_err(|e| Error::io(&root, e))?;
        Ok(Self { repo, root })
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    fn oid(&self, sha: &str) -> Result<gix::ObjectId> {
        gix::ObjectId::from_hex(sha.as_bytes()).map_err(|e| git_err("gix", &self.root)(&e))
    }
}

impl Backend for Gix {
    fn name(&self) -> &'static str {
        "gix"
    }

    fn head_branch(&self) -> Result<Option<String>> {
        let name = self
            .repo
            .head_name()
            .map_err(|e| git_err("gix", &self.root)(&e))?;
        Ok(name.and_then(|n| {
            n.as_bstr()
                .strip_prefix(b"refs/heads/")
                .map(|s| s.to_str_lossy().into_owned())
        }))
    }

    fn rev_parse(&self, spec: &str) -> Result<Option<String>> {
        let spec = format!("{spec}^{{commit}}");
        Ok(self
            .repo
            .rev_parse_single(spec.as_str())
            .ok()
            .map(|id| id.detach().to_string()))
    }

    fn is_dirty(&self) -> Result<bool> {
        self.repo
            .is_dirty()
            .map_err(|e| git_err("gix", &self.root)(&e))
    }

    fn in_progress(&self) -> Result<Option<String>> {
        use gix::state::InProgress as P;
        Ok(self.repo.state().map(|s| {
            match s {
                P::Rebase | P::RebaseInteractive => "rebase",
                P::Merge => "merge",
                P::CherryPick | P::CherryPickSequence => "cherry-pick",
                P::Revert | P::RevertSequence => "revert",
                P::Bisect => "bisect",
                P::ApplyMailbox | P::ApplyMailboxRebase => "am",
            }
            .to_owned()
        }))
    }

    fn remotes(&self) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        for name in self.repo.remote_names() {
            let remote = self
                .repo
                .find_remote(name.as_bstr())
                .map_err(|e| git_err("gix", &self.root)(&e))?;
            if let Some(url) = remote.url(Direction::Fetch) {
                out.push((
                    name.to_str_lossy().into_owned(),
                    url.to_bstring().to_str_lossy().into_owned(),
                ));
            }
        }
        Ok(out)
    }

    fn branch_remote(&self, branch: &str, push: bool) -> Result<Option<String>> {
        let direction = if push {
            Direction::Push
        } else {
            Direction::Fetch
        };
        Ok(self
            .repo
            .branch_remote_name(branch, direction)
            .map(|n| n.as_bstr().to_str_lossy().into_owned()))
    }

    fn remote_head(&self, remote: &str) -> Result<Option<String>> {
        let name = format!("refs/remotes/{remote}/HEAD");
        let Some(r) = self
            .repo
            .try_find_reference(name.as_str())
            .map_err(|e| git_err("gix", &self.root)(&e))?
        else {
            return Ok(None);
        };
        let prefix = format!("refs/remotes/{remote}/");
        Ok(r.target().try_name().and_then(|n| {
            n.as_bstr()
                .strip_prefix(prefix.as_bytes())
                .map(|s| s.to_str_lossy().into_owned())
        }))
    }

    fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        let (a, b) = (self.oid(ancestor)?, self.oid(of)?);
        if a == b {
            return Ok(true);
        }
        let base = self
            .repo
            .merge_base(a, b)
            .map_err(|e| git_err("gix", &self.root)(&e))?;
        Ok(base.is_some_and(|base| base.detach() == a))
    }

    fn commits(&self, tip: &str, hide: &str) -> Result<Vec<CommitInfo>> {
        let err = git_err("gix", &self.root);
        let walk = self
            .repo
            .rev_walk([self.oid(tip)?])
            .with_hidden([self.oid(hide)?])
            .all()
            .map_err(|e| err(&e))?;
        let mut out = Vec::new();
        for info in walk {
            let info = info.map_err(|e| err(&e))?;
            let commit = info.object().map_err(|e| err(&e))?;
            let author = commit.author().map_err(|e| err(&e))?;
            out.push(CommitInfo {
                sha: info.id.to_string(),
                author_email: author.email.to_str_lossy().into_owned(),
            });
        }
        Ok(out)
    }

    fn commit_ids(&self, tip: &str, hide: &[String]) -> Result<Vec<String>> {
        let err = git_err("gix", &self.root);
        let hide = hide
            .iter()
            .map(|h| self.oid(h))
            .collect::<Result<Vec<_>>>()?;
        self.repo
            .rev_walk([self.oid(tip)?])
            .with_hidden(hide)
            .all()
            .map_err(|e| err(&e))?
            .map(|info| info.map(|i| i.id.to_string()).map_err(|e| err(&e)))
            .collect()
    }

    fn commit_record(&self, sha: &str) -> Result<CommitRecord> {
        let err = git_err("gix", &self.root);
        let commit = self.repo.find_commit(self.oid(sha)?).map_err(|e| err(&e))?;
        let c = commit.decode().map_err(|e| err(&e))?;
        let identity = |s: gix::actor::SignatureRef<'_>| -> Result<Identity> {
            let text = |b: &gix::bstr::BStr| {
                b.to_str()
                    .map(str::to_owned)
                    .map_err(|e| err(&format!("commit {sha}: {e}")))
            };
            let s = s.trim();
            Ok(Identity {
                name: text(s.name)?,
                email: text(s.email)?,
                date: s.time.trim().to_owned(),
            })
        };
        let (mut signed, mut other_headers) = (false, Vec::new());
        for (name, _) in &c.extra_headers {
            match name.as_bytes() {
                b"gpgsig" | b"gpgsig-sha256" => signed = true,
                other => other_headers.push(other.to_str_lossy().into_owned()),
            }
        }
        Ok(CommitRecord {
            tree: c.tree().to_string(),
            parents: c.parents().map(|p| p.to_string()).collect(),
            author: identity(c.author().map_err(|e| err(&e))?)?,
            committer: identity(c.committer().map_err(|e| err(&e))?)?,
            encoding: c.encoding.map(|e| e.to_str_lossy().into_owned()),
            message: c.message.to_vec(),
            signed,
            other_headers,
        })
    }

    fn user_email(&self) -> Result<Option<String>> {
        Ok(self
            .repo
            .committer()
            .and_then(std::result::Result::ok)
            .map(|s| s.email.to_str_lossy().into_owned()))
    }

    fn config_string(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .repo
            .config_snapshot()
            .string(key)
            .map(|v| v.to_str_lossy().into_owned()))
    }

    fn signs_commits(&self) -> Result<bool> {
        Ok(self
            .repo
            .config_snapshot()
            .boolean("commit.gpgsign")
            .unwrap_or(false))
    }

    fn fetch(&self, remote: &str) -> Result<()> {
        let err = git_err("gix", &self.root);
        let remote = self.repo.find_remote(remote).map_err(|e| err(&e))?;
        remote
            .connect(Direction::Fetch)
            .map_err(|e| err(&e))?
            .prepare_fetch(
                gix::progress::Discard,
                gix::remote::ref_map::Options::default(),
            )
            .map_err(|e| err(&e))?
            .receive(gix::progress::Discard, &AtomicBool::new(false))
            .map_err(|e| err(&e))?;
        Ok(())
    }

    fn set_ref(&self, name: &str, sha: &str) -> Result<()> {
        self.repo
            .reference(
                name,
                self.oid(sha)?,
                gix::refs::transaction::PreviousValue::Any,
                "dogfood: update",
            )
            .map_err(|e| git_err("gix", &self.root)(&e))?;
        Ok(())
    }
}
