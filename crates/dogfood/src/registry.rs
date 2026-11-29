//! Local state that points projects at each other.
//!
//! `start` and `link` record that a child project builds against a parent's
//! local clone. Discovery consults these links before scanning search roots,
//! which settles ambiguity when several clones of one repository exist.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::write_atomic;
use crate::error::{Error, Result};

/// One child → parent link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// The child project's root.
    pub child: PathBuf,
    /// The parent project's root (its local clone).
    pub parent: PathBuf,
    /// The parent branch the child was started against, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// Every recorded link, kept in `$XDG_STATE_HOME/dogfood/registry.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    #[serde(default, rename = "link")]
    links: Vec<Link>,
}

impl Registry {
    /// Load the registry, or an empty one if there is none yet.
    ///
    /// # Errors
    /// The file exists but cannot be read or parsed.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| Error::Parse {
                path: path.to_owned(),
                message: e.to_string(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    /// Save the registry atomically.
    ///
    /// # Errors
    /// The file cannot be written.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).map_err(|e| Error::Parse {
            path: path.to_owned(),
            message: e.to_string(),
        })?;
        write_atomic(path, text.as_bytes())
    }

    /// Record `link`, replacing an earlier link between the same projects.
    pub fn add(&mut self, link: Link) {
        self.links
            .retain(|l| !(l.child == link.child && l.parent == link.parent));
        self.links.push(link);
    }

    /// Remove the links from `child` to `parent`; returns whether any existed.
    pub fn remove(&mut self, child: &Path, parent: &Path) -> bool {
        let before = self.links.len();
        self.links
            .retain(|l| !(l.child == child && l.parent == parent));
        before != self.links.len()
    }

    /// The parents recorded for `child`.
    pub fn parents_of<'a>(&'a self, child: &'a Path) -> impl Iterator<Item = &'a Link> + 'a {
        self.links.iter().filter(move |l| l.child == child)
    }

    /// Every link.
    #[must_use]
    pub fn links(&self) -> &[Link] {
        &self.links
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.toml");
        let mut r = Registry::load(&path).unwrap();
        r.add(Link {
            child: "/c".into(),
            parent: "/b".into(),
            branch: None,
        });
        r.add(Link {
            child: "/c".into(),
            parent: "/b".into(),
            branch: Some("feat".into()),
        });
        r.save(&path).unwrap();
        let r = Registry::load(&path).unwrap();
        assert_eq!(r.links().len(), 1);
        assert_eq!(
            r.parents_of(Path::new("/c"))
                .next()
                .unwrap()
                .branch
                .as_deref(),
            Some("feat")
        );
    }
}
