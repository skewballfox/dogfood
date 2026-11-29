//! Reading and rewriting git pins in `Cargo.toml` files.
//!
//! Edits go through `toml_edit`, so comments, ordering and formatting survive.

use std::path::Path;

use toml_edit::{DocumentMut, InlineTable, Item, TableLike, Value};

use crate::error::{Error, Result};
use crate::url::RepoKey;

const DEP_KINDS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// A dependency (or `[patch]` entry) that names a git repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitEntry {
    /// Where it was found: `dependencies`, `workspace.dependencies`,
    /// `target.<cfg>.dev-dependencies`, `patch.<source>`, ...
    pub section: String,
    /// The package it resolves to (`package = ` if renamed, else its key).
    pub package: String,
    /// The `git` URL as written.
    pub url: String,
    /// The `rev`, if pinned by revision.
    pub rev: Option<String>,
    /// The `branch`, if pinned by branch.
    pub branch: Option<String>,
}

impl GitEntry {
    /// For a `[patch]` entry, the source it overrides.
    #[must_use]
    pub fn patched_source(&self) -> Option<&str> {
        self.section.strip_prefix("patch.")
    }
}

/// What to point matching git entries at.
pub struct Repin<'a> {
    /// Which repositories to repin.
    pub matches: &'a dyn Fn(&RepoKey) -> bool,
    /// A new `git` URL, or `None` to keep the URL as written.
    pub url: Option<&'a str>,
    /// The commit to pin (`branch` and `tag` are removed).
    pub rev: &'a str,
}

/// A parsed manifest.
#[derive(Clone, Debug)]
pub struct Manifest {
    doc: DocumentMut,
}

impl Manifest {
    /// Parse manifest text.
    ///
    /// # Errors
    /// The text is not valid TOML.
    pub fn parse(text: &str) -> Result<Self, toml_edit::TomlError> {
        text.parse().map(|doc| Self { doc })
    }

    /// Read the manifest at `path`.
    ///
    /// # Errors
    /// It cannot be read or parsed.
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
        Self::parse(&text).map_err(|e| Error::Parse {
            path: path.to_owned(),
            message: e.to_string(),
        })
    }

    /// Write the manifest to `path`.
    ///
    /// # Errors
    /// It cannot be written.
    pub fn write(&self, path: &Path) -> Result<()> {
        std::fs::write(path, self.doc.to_string()).map_err(|e| Error::io(path, e))
    }

    /// Every git dependency and git `[patch]` entry.
    #[must_use]
    pub fn git_entries(&self) -> Vec<GitEntry> {
        let mut out = Vec::new();
        // Visiting needs `&mut`; clone rather than duplicate the walker.
        let mut doc = self.doc.clone();
        for_each_dep(doc.as_table_mut(), &mut |section, key, dep| {
            let Some(url) = str_of(dep, "git") else {
                return;
            };
            out.push(GitEntry {
                section: section.to_owned(),
                package: str_of(dep, "package").unwrap_or(key).to_owned(),
                url: url.to_owned(),
                rev: str_of(dep, "rev").map(str::to_owned),
                branch: str_of(dep, "branch").map(str::to_owned),
            });
        });
        out
    }

    /// Point every git entry `pin.matches` at `pin.rev` (and `pin.url`).
    /// Returns how many entries changed.
    pub fn repin(&mut self, pin: &Repin<'_>) -> usize {
        let mut changed = 0;
        for_each_dep(self.doc.as_table_mut(), &mut |_, _, dep| {
            let Some(url) = str_of(dep, "git") else {
                return;
            };
            if !(pin.matches)(&RepoKey::new(url)) {
                return;
            }
            let before = (url.to_owned(), str_of(dep, "rev").map(str::to_owned));
            if let Some(new) = pin.url {
                set_str(dep, "git", new);
            }
            set_str(dep, "rev", pin.rev);
            let dropped = dep.remove("branch").is_some() | dep.remove("tag").is_some();
            let after = (
                str_of(dep, "git").unwrap_or_default().to_owned(),
                Some(pin.rev.to_owned()),
            );
            if dropped || before != after {
                changed += 1;
            }
        });
        changed
    }

    /// Add (or replace) `[patch.<source>] <package> = { git, rev }`.
    pub fn add_patch(&mut self, source: &str, package: &str, git: &str, rev: &str) {
        let root = self.doc.as_table_mut();
        let patch = root.entry("patch").or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            Item::Table(t)
        });
        let Some(patch) = patch.as_table_like_mut() else {
            return;
        };
        let section = patch
            .entry(source)
            .or_insert(Item::Table(toml_edit::Table::new()));
        let Some(section) = section.as_table_like_mut() else {
            return;
        };
        let mut entry = InlineTable::new();
        entry.insert("git", git.into());
        entry.insert("rev", rev.into());
        section.insert(package, Item::Value(Value::InlineTable(entry)));
    }
}

impl std::fmt::Display for Manifest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.doc.fmt(f)
    }
}

fn str_of<'a>(dep: &'a dyn TableLike, key: &str) -> Option<&'a str> {
    dep.get(key).and_then(Item::as_str)
}

fn set_str(dep: &mut dyn TableLike, key: &str, value: &str) {
    match dep.get_mut(key).and_then(Item::as_value_mut) {
        // Keep the existing decoration (spacing, comments) around the value.
        Some(v) => {
            let decor = v.decor().clone();
            *v = value.into();
            *v.decor_mut() = decor;
        }
        None => {
            dep.insert(key, toml_edit::value(value));
        }
    }
}

/// Call `f(section, key, dep)` for every dependency written as a table.
fn for_each_dep(root: &mut toml_edit::Table, f: &mut dyn FnMut(&str, &str, &mut dyn TableLike)) {
    fn deps(
        table: &mut dyn TableLike,
        section: &str,
        f: &mut dyn FnMut(&str, &str, &mut dyn TableLike),
    ) {
        for (key, item) in table.iter_mut() {
            if let Some(dep) = item.as_table_like_mut() {
                f(section, key.get(), dep);
            }
        }
    }
    for kind in DEP_KINDS {
        if let Some(t) = root.get_mut(kind).and_then(Item::as_table_like_mut) {
            deps(t, kind, f);
        }
    }
    if let Some(t) = root
        .get_mut("workspace")
        .and_then(Item::as_table_like_mut)
        .and_then(|ws| ws.get_mut("dependencies"))
        .and_then(Item::as_table_like_mut)
    {
        deps(t, "workspace.dependencies", f);
    }
    if let Some(targets) = root.get_mut("target").and_then(Item::as_table_like_mut) {
        for (cfg, target) in targets.iter_mut() {
            let cfg = cfg.get().to_owned();
            let Some(target) = target.as_table_like_mut() else {
                continue;
            };
            for kind in DEP_KINDS {
                if let Some(t) = target.get_mut(kind).and_then(Item::as_table_like_mut) {
                    deps(t, &format!("target.{cfg}.{kind}"), f);
                }
            }
        }
    }
    if let Some(patches) = root.get_mut("patch").and_then(Item::as_table_like_mut) {
        for (source, table) in patches.iter_mut() {
            let section = format!("patch.{}", source.get());
            if let Some(t) = table.as_table_like_mut() {
                deps(t, &section, f);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUNSENISH: &str = r#"[workspace.dependencies]
# A git rev, not a path, so this builds as a git dependency.
burn = { git = "https://github.com/skewballfox/burn", rev = "70788a68", default-features = false }
burn-backend = { git = "https://github.com/skewballfox/burn", branch = "noalloc-patches" }
serde = "1"

[target.'cfg(unix)'.dependencies]
nix = { git = "https://github.com/other/nix", rev = "aaaa" }

# As burn's own (a dependency's `[patch]` is ignored).
[patch."https://github.com/tracel-ai/cubecl"]
cubecl = { git = "https://github.com/skewballfox/cubecl", rev = "8bd0d16c" }
"#;

    #[test]
    fn finds_every_git_entry() {
        let m = Manifest::parse(BUNSENISH).unwrap();
        let entries = m.git_entries();
        let found: Vec<_> = entries
            .iter()
            .map(|e| (e.section.as_str(), e.package.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("workspace.dependencies", "burn"),
                ("workspace.dependencies", "burn-backend"),
                ("target.cfg(unix).dependencies", "nix"),
                ("patch.https://github.com/tracel-ai/cubecl", "cubecl"),
            ]
        );
        assert_eq!(
            entries[3].patched_source(),
            Some("https://github.com/tracel-ai/cubecl")
        );
    }

    #[test]
    fn repin_keeps_comments_and_drops_branches() {
        let mut m = Manifest::parse(BUNSENISH).unwrap();
        let burn = RepoKey::new("git@github.com:skewballfox/burn.git");
        let changed = m.repin(&Repin {
            matches: &|k| *k == burn,
            url: None,
            rev: "deadbeef",
        });
        assert_eq!(changed, 2);
        let text = m.to_string();
        assert!(text.contains("# A git rev, not a path"));
        assert!(text.contains("# As burn's own"));
        assert!(text.contains(r#"burn = { git = "https://github.com/skewballfox/burn", rev = "deadbeef", default-features = false }"#), "{text}");
        assert!(!text.contains("noalloc-patches"));
        assert!(text.contains(r#"rev = "8bd0d16c""#));
        // Repinning to the same rev is not a change.
        assert_eq!(
            m.repin(&Repin {
                matches: &|k| *k == burn,
                url: None,
                rev: "deadbeef"
            }),
            0
        );
    }

    #[test]
    fn adds_patches() {
        let mut m = Manifest::parse("[dependencies]\nfoo = \"1\"\n").unwrap();
        m.add_patch("crates-io", "foo", "https://example.com/me/foo", "abc");
        let e = &m.git_entries()[0];
        assert_eq!(
            (e.patched_source(), e.package.as_str(), e.rev.as_deref()),
            (Some("crates-io"), "foo", Some("abc"))
        );
    }
}
