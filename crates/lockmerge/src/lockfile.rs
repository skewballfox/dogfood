//! `Cargo.lock` as data: read it, and write it back the way cargo does.
//!
//! Formats 2 to 4 are understood (those that list checksums inline and
//! name dependencies by the shortest unambiguous form). Format 1, with its
//! `[metadata]` table, is refused, as is any field this module doesn't
//! know: a lock file it can't reproduce exactly is one it shouldn't merge.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::Deserialize;

use crate::error::{Error, Result};

/// A package in the lock: its name, version and source (`None` for a path
/// dependency or a workspace member).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PackageId {
    /// The package name.
    pub name: String,
    /// The exact version.
    pub version: String,
    /// The source, as cargo spells it (`registry+https://...`,
    /// `git+https://...?rev=...#<commit>`).
    pub source: Option<String>,
}

impl PackageId {
    /// The full `name version (source)` form cargo uses in `replace`.
    fn full(&self) -> String {
        match &self.source {
            Some(source) => format!("{} {} ({source})", self.name, self.version),
            None => format!("{} {}", self.name, self.version),
        }
    }
}

impl std::fmt::Display for PackageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.full())
    }
}

/// Cargo's order: by name, then by version as semver, then by source.
impl Ord for PackageId {
    fn cmp(&self, other: &Self) -> Ordering {
        let version = match (
            semver::Version::parse(&self.version),
            semver::Version::parse(&other.version),
        ) {
            (Ok(a), Ok(b)) => a.cmp(&b),
            _ => Ordering::Equal,
        };
        self.name
            .cmp(&other.name)
            .then(version)
            .then_with(|| self.version.cmp(&other.version))
            .then_with(|| self.source.cmp(&other.source))
    }
}

impl PartialOrd for PackageId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// What the lock records about one package, besides its id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Package {
    /// The registry checksum.
    pub checksum: Option<String>,
    /// The packages it depends on.
    pub dependencies: BTreeSet<PackageId>,
    /// The package a `[replace]` entry substitutes for it.
    pub replace: Option<PackageId>,
}

/// A parsed `Cargo.lock`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lockfile {
    /// The `version = N` header; absent in format 2.
    pub version: Option<u32>,
    /// Every locked package.
    pub packages: BTreeMap<PackageId, Package>,
    /// `[[patch.unused]]`: patches that matched nothing.
    pub unused_patches: BTreeSet<PackageId>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLock {
    version: Option<u32>,
    #[serde(default)]
    package: Vec<RawPackage>,
    #[serde(default)]
    patch: RawPatch,
    metadata: Option<toml::Table>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPatch {
    #[serde(default)]
    unused: Vec<RawPackage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPackage {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
    replace: Option<String>,
}

impl RawPackage {
    fn id(&self) -> PackageId {
        PackageId {
            name: self.name.clone(),
            version: self.version.clone(),
            source: self.source.clone(),
        }
    }
}

impl Lockfile {
    /// Parse a lock file. `what` names it in errors.
    ///
    /// # Errors
    /// The text isn't TOML, is format 1, has fields this module doesn't
    /// know, lists a package twice, or names a dependency that doesn't
    /// match exactly one listed package.
    pub fn parse(text: &str, what: &str) -> Result<Self> {
        let err = |message: String| Error::Parse {
            what: what.to_owned(),
            message,
        };
        let raw: RawLock = toml::from_str(text).map_err(|e| err(e.to_string()))?;
        if raw.metadata.is_some() {
            return Err(err(
                "lock file format 1 (with `[metadata]`) isn't supported".into(),
            ));
        }
        let ids: Vec<PackageId> = raw.package.iter().map(RawPackage::id).collect();
        let mut packages = BTreeMap::new();
        for (raw, id) in raw.package.iter().zip(&ids) {
            let dependencies = raw
                .dependencies
                .iter()
                .map(|d| resolve(d, &ids).map_err(&err))
                .collect::<Result<_>>()?;
            let replace = raw
                .replace
                .as_deref()
                .map(|r| parse_reference(r).map_err(&err))
                .transpose()?
                .map(|(name, version, source)| PackageId {
                    name: name.to_owned(),
                    version: version.unwrap_or_default().to_owned(),
                    source: source.map(str::to_owned),
                });
            let package = Package {
                checksum: raw.checksum.clone(),
                dependencies,
                replace,
            };
            if packages.insert(id.clone(), package).is_some() {
                return Err(err(format!("`{id}` is listed twice")));
            }
        }
        Ok(Self {
            version: raw.version,
            packages,
            unused_patches: raw.patch.unused.iter().map(RawPackage::id).collect(),
        })
    }

    /// The lock file as cargo writes it.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = String::from(
            "# This file is automatically @generated by Cargo.\n\
             # It is not intended for manual editing.\n",
        );
        if let Some(version) = self.version {
            let _ = writeln!(out, "version = {version}");
        }
        for (id, package) in &self.packages {
            out.push_str("\n[[package]]\n");
            write_id(&mut out, id);
            if let Some(checksum) = &package.checksum {
                let _ = writeln!(out, "checksum = {}", quoted(checksum));
            }
            if !package.dependencies.is_empty() {
                // Cargo sorts these as strings (name, then version text),
                // not as semver.
                let mut deps: Vec<_> = package
                    .dependencies
                    .iter()
                    .map(|d| self.reference(d))
                    .collect();
                deps.sort();
                out.push_str("dependencies = [\n");
                for (name, version, source) in deps {
                    let mut s = name.to_owned();
                    if let Some(version) = version {
                        s = format!("{s} {version}");
                    }
                    if let Some(source) = source {
                        s = format!("{s} ({source})");
                    }
                    let _ = writeln!(out, " {},", quoted(&s));
                }
                out.push_str("]\n");
            }
            if let Some(replace) = &package.replace {
                let _ = writeln!(out, "replace = {}", quoted(&replace.full()));
            }
        }
        for id in &self.unused_patches {
            out.push_str("\n[[patch.unused]]\n");
            write_id(&mut out, id);
        }
        out
    }

    /// The shortest form naming `id` unambiguously among this lock's
    /// packages: `name`, `name version`, or `name version (source)`.
    fn reference<'a>(&self, id: &'a PackageId) -> (&'a str, Option<&'a str>, Option<&'a str>) {
        let same_name = self.packages.keys().filter(|p| p.name == id.name);
        if same_name.clone().count() <= 1 {
            return (&id.name, None, None);
        }
        if same_name.filter(|p| p.version == id.version).count() <= 1 {
            return (&id.name, Some(&id.version), None);
        }
        (&id.name, Some(&id.version), id.source.as_deref())
    }
}

fn write_id(out: &mut String, id: &PackageId) {
    let _ = writeln!(out, "name = {}", quoted(&id.name));
    let _ = writeln!(out, "version = {}", quoted(&id.version));
    if let Some(source) = &id.source {
        let _ = writeln!(out, "source = {}", quoted(source));
    }
}

/// A TOML basic string.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Split `name [version [(source)]]`.
fn parse_reference(s: &str) -> std::result::Result<(&str, Option<&str>, Option<&str>), String> {
    let mut parts = s.splitn(3, ' ');
    let name = parts.next().filter(|n| !n.is_empty());
    let version = parts.next();
    let source = match parts.next() {
        Some(rest) => Some(
            rest.strip_prefix('(')
                .and_then(|r| r.strip_suffix(')'))
                .ok_or_else(|| format!("can't read the dependency `{s}`"))?,
        ),
        None => None,
    };
    let name = name.ok_or_else(|| format!("can't read the dependency `{s}`"))?;
    Ok((name, version, source))
}

/// The one package among `ids` that the reference `s` names.
fn resolve(s: &str, ids: &[PackageId]) -> std::result::Result<PackageId, String> {
    let (name, version, source) = parse_reference(s)?;
    let mut matches = ids.iter().filter(|id| {
        id.name == name
            && version.is_none_or(|v| id.version == v)
            && source.is_none_or(|s| id.source.as_deref() == Some(s))
    });
    match (matches.next(), matches.next()) {
        (Some(id), None) => Ok(id.clone()),
        (None, _) => Err(format!("the dependency `{s}` isn't listed")),
        (Some(_), Some(_)) => Err(format!("the dependency `{s}` is ambiguous")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "foo 0.10.0",
 "foo 0.9.0",
 "serde",
]

[[package]]
name = "foo"
version = "0.9.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "aa"

[[package]]
name = "foo"
version = "0.10.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "bb"

[[package]]
name = "serde"
version = "1.0.0"
source = "git+https://example.com/serde?rev=abc#abcdef"

[[patch.unused]]
name = "bar"
version = "1.0.0"
"#;

    #[test]
    fn round_trips_cargo_output() {
        let lock = Lockfile::parse(LOCK, "test").unwrap();
        assert_eq!(lock.to_text(), LOCK);
    }

    #[test]
    fn versions_sort_as_semver() {
        let lock = Lockfile::parse(LOCK, "test").unwrap();
        let foo: Vec<_> = lock
            .packages
            .keys()
            .filter(|p| p.name == "foo")
            .map(|p| p.version.as_str())
            .collect();
        assert_eq!(foo, ["0.9.0", "0.10.0"]);
    }

    #[test]
    fn refuses_format_1_and_unknown_fields() {
        assert!(Lockfile::parse("[metadata]\n", "v1").is_err());
        assert!(
            Lockfile::parse(
                "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nfoo = 1\n",
                "unknown"
            )
            .is_err()
        );
    }

    #[test]
    fn refuses_ambiguous_and_missing_dependencies() {
        let ambiguous = LOCK.replace(" \"foo 0.10.0\",\n \"foo 0.9.0\",\n", " \"foo\",\n");
        assert!(Lockfile::parse(&ambiguous, "ambiguous").is_err());
        let missing = LOCK.replace(" \"serde\",\n", " \"serde\",\n \"nope\",\n");
        assert!(Lockfile::parse(&missing, "missing").is_err());
    }

    #[test]
    fn reads_replace_in_full_form() {
        let text = "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"registry+x\"\nreplace = \"a 1.0.0 (git+y#z)\"\n";
        let lock = Lockfile::parse(text, "replace").unwrap();
        let replace = lock
            .packages
            .values()
            .next()
            .unwrap()
            .replace
            .clone()
            .unwrap();
        assert_eq!(replace.source.as_deref(), Some("git+y#z"));
        assert!(
            lock.to_text()
                .ends_with("replace = \"a 1.0.0 (git+y#z)\"\n")
        );
    }
}
