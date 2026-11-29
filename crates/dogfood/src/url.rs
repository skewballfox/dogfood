//! Comparing git URLs that name the same repository.

use std::fmt;

/// A git URL reduced to a key that is equal for every spelling of the same
/// repository: `https://github.com/o/r`, `https://github.com/o/r.git`,
/// `git@github.com:o/r` and `ssh://git@github.com/o/r.git` all agree.
///
/// Cargo's `git+` prefix, `?rev=` query and `#sha` fragment (as found in
/// `cargo metadata` sources and `Cargo.lock`) are dropped.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoKey(String);

impl RepoKey {
    /// Normalize `url`.
    #[must_use]
    pub fn new(url: &str) -> Self {
        let mut s = url.trim();
        s = s.strip_prefix("git+").unwrap_or(s);
        if let Some(i) = s.find(['?', '#']) {
            s = &s[..i];
        }
        let s = s.trim_end_matches('/');
        let s = s.strip_suffix(".git").unwrap_or(s);
        if let Some(path) = s.strip_prefix("file://") {
            return Self(format!("file://{}", path.trim_end_matches('/')));
        }
        let rest = if let Some((_, rest)) = s.split_once("://") {
            // Drop any `user@` (and `:port` is rare enough to keep).
            rest.rsplit_once('@').map_or(rest, |(_, r)| r).to_owned()
        } else if let Some((user_host, path)) = s.split_once(':') {
            // scp-like `git@host:owner/repo`.
            let host = user_host.rsplit_once('@').map_or(user_host, |(_, h)| h);
            format!("{host}/{}", path.trim_start_matches('/'))
        } else {
            // A bare local path.
            return Self(format!("file://{s}"));
        };
        Self(rest.to_lowercase())
    }

    /// The normalized form.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RepoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Split a cargo package source (`git+URL?rev=X#sha`) into its URL and
/// locked commit, if it is a git source.
#[must_use]
pub fn split_git_source(source: &str) -> Option<(&str, Option<&str>)> {
    let rest = source.strip_prefix("git+")?;
    let (head, sha) = match rest.split_once('#') {
        Some((h, s)) => (h, Some(s)),
        None => (rest, None),
    };
    let url = head.split_once('?').map_or(head, |(u, _)| u);
    Some((url, sha))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_agree() {
        let want = RepoKey::new("https://github.com/skewballfox/burn");
        for s in [
            "https://github.com/skewballfox/burn.git",
            "https://github.com/SkewballFox/burn/",
            "git@github.com:skewballfox/burn.git",
            "ssh://git@github.com/skewballfox/burn",
            "git+https://github.com/skewballfox/burn?rev=70788a68#70788a6878d8197e",
        ] {
            assert_eq!(RepoKey::new(s), want, "{s}");
        }
        assert_ne!(RepoKey::new("https://github.com/tracel-ai/burn"), want);
    }

    #[test]
    fn local_paths_are_file_urls() {
        assert_eq!(
            RepoKey::new("/tmp/a/remote.git"),
            RepoKey::new("file:///tmp/a/remote")
        );
    }

    #[test]
    fn git_sources_split() {
        assert_eq!(
            split_git_source("git+https://github.com/o/r?rev=abc#abcdef"),
            Some(("https://github.com/o/r", Some("abcdef")))
        );
        assert_eq!(
            split_git_source("registry+https://github.com/rust-lang/crates.io-index"),
            None
        );
    }
}
