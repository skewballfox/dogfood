//! A three-way merge of lock files, package by package.
//!
//! A package from a registry or git is keyed by its id (name, version,
//! source): several versions can be locked at once, and a version bump is
//! one id going and another coming. A package without a source (a
//! workspace member or path dependency) is keyed by name alone, since the
//! lock holds it once, so its version merges like any other field: a
//! release that bumps every member doesn't collide with a branch that
//! changes their dependencies.
//!
//! A key one side changed and the other didn't takes the changed side; a
//! package's dependencies merge as a set the same way. What both sides
//! changed differently is a conflict: it is settled in favour of "ours",
//! so the result is always a usable lock, and reported, so a caller that
//! can't relock (a git merge driver) can decline instead.

use std::collections::{BTreeMap, BTreeSet};

use crate::lockfile::{Lockfile, Package, PackageId};

/// The result of [`merge`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merged {
    /// The merged lock, with any conflicts settled in favour of "ours".
    pub lockfile: Lockfile,
    /// What both sides changed differently, one line each.
    pub conflicts: Vec<String>,
}

impl Merged {
    /// Whether the merge needed no tie-breaking.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
    }
}

/// What a package is merged by: its id, less the version for a package
/// without a source.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    name: String,
    version: Option<String>,
    source: Option<String>,
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)?;
        if let Some(v) = &self.version {
            write!(f, " {v}")?;
        }
        if let Some(s) = &self.source {
            write!(f, " ({s})")?;
        }
        Ok(())
    }
}

/// A package as merged: everything but its key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Entry {
    version: String,
    checksum: Option<String>,
    dependencies: BTreeSet<Key>,
    replace: Option<PackageId>,
}

/// Turns ids into keys. Path packages are keyed by name only where that
/// name is unambiguous: one path package of that name on every side.
struct Keys {
    by_name: BTreeSet<String>,
}

impl Keys {
    fn new(sides: [&Lockfile; 3]) -> Self {
        let mut once = BTreeSet::new();
        let mut more = BTreeSet::new();
        for side in sides {
            let mut seen = BTreeSet::new();
            for id in side.packages.keys().filter(|id| id.source.is_none()) {
                if !seen.insert(&id.name) {
                    more.insert(id.name.clone());
                }
            }
            once.extend(seen.into_iter().cloned());
        }
        Self {
            by_name: once.difference(&more).cloned().collect(),
        }
    }

    fn key(&self, id: &PackageId) -> Key {
        let by_name = id.source.is_none() && self.by_name.contains(&id.name);
        Key {
            name: id.name.clone(),
            version: (!by_name).then(|| id.version.clone()),
            source: id.source.clone(),
        }
    }

    fn entries(&self, lock: &Lockfile) -> BTreeMap<Key, Entry> {
        lock.packages
            .iter()
            .map(|(id, p)| {
                let entry = Entry {
                    version: id.version.clone(),
                    checksum: p.checksum.clone(),
                    dependencies: p.dependencies.iter().map(|d| self.key(d)).collect(),
                    replace: p.replace.clone(),
                };
                (self.key(id), entry)
            })
            .collect()
    }
}

/// Merge `ours` and `theirs`, both descended from `base` (use an empty
/// [`Lockfile`] when there is no common ancestor).
#[must_use]
pub fn merge(base: &Lockfile, ours: &Lockfile, theirs: &Lockfile) -> Merged {
    let mut conflicts = Vec::new();
    let version = pick(
        base.version.as_ref(),
        ours.version.as_ref(),
        theirs.version.as_ref(),
    )
    // Not worth a conflict: the newer format is the newer cargo's.
    .unwrap_or_else(|()| ours.version.max(theirs.version));

    let keys = Keys::new([base, ours, theirs]);
    let (b, o, t) = (keys.entries(base), keys.entries(ours), keys.entries(theirs));
    let all: BTreeSet<&Key> = b.keys().chain(o.keys()).chain(t.keys()).collect();
    let mut entries = BTreeMap::new();
    for key in all {
        let (be, oe, te) = (b.get(key), o.get(key), t.get(key));
        let merged = match pick(be, oe, te) {
            Ok(e) => e,
            Err(()) => {
                if let (Some(oe), Some(te)) = (oe, te) {
                    Some(merge_entry(key, be, oe, te, &mut conflicts))
                } else {
                    conflicts.push(format!(
                        "`{key}` was removed on one side and changed on the other"
                    ));
                    oe.cloned()
                }
            }
        };
        if let Some(e) = merged {
            entries.insert(key.clone(), e);
        }
    }

    // Back to ids. An edge to a package the merge didn't keep is dropped
    // (a conflict: the sides disagree about what the package needs).
    let id_of = |key: &Key, e: &Entry| PackageId {
        name: key.name.clone(),
        version: e.version.clone(),
        source: key.source.clone(),
    };
    let ids: BTreeMap<&Key, PackageId> = entries.iter().map(|(k, e)| (k, id_of(k, e))).collect();
    let mut packages = BTreeMap::new();
    for (key, e) in &entries {
        let dependencies: BTreeSet<PackageId> = e
            .dependencies
            .iter()
            .filter_map(|d| ids.get(d).cloned())
            .collect();
        if dependencies.len() != e.dependencies.len() {
            conflicts.push(format!(
                "`{key}` depends on packages that are no longer locked"
            ));
        }
        let package = Package {
            checksum: e.checksum.clone(),
            dependencies,
            replace: e.replace.clone(),
        };
        packages.insert(ids[key].clone(), package);
    }
    prune_orphans(&mut packages);

    let unused_patches = merge_set(
        &base.unused_patches,
        &ours.unused_patches,
        &theirs.unused_patches,
    );
    Merged {
        lockfile: Lockfile {
            version,
            packages,
            unused_patches,
        },
        conflicts,
    }
}

/// The three-way choice: the side that changed, or `Err` if both did.
fn pick<T: Eq + Clone>(
    base: Option<&T>,
    ours: Option<&T>,
    theirs: Option<&T>,
) -> Result<Option<T>, ()> {
    if ours == theirs || theirs == base {
        Ok(ours.cloned())
    } else if ours == base {
        Ok(theirs.cloned())
    } else {
        Err(())
    }
}

/// Both sides changed the package at `key` (and kept it): merge field by
/// field.
fn merge_entry(
    key: &Key,
    base: Option<&Entry>,
    ours: &Entry,
    theirs: &Entry,
    conflicts: &mut Vec<String>,
) -> Entry {
    let empty = Entry::default();
    let base = base.unwrap_or(&empty);
    let mut settle = |what: &str, [b, o, t]: [Option<&String>; 3]| {
        pick(b, o, t).unwrap_or_else(|()| {
            conflicts.push(format!("both sides changed the {what} of `{key}`"));
            o.cloned()
        })
    };
    let version = settle(
        "version",
        [
            Some(&base.version),
            Some(&ours.version),
            Some(&theirs.version),
        ],
    )
    .unwrap_or_default();
    let checksum = settle(
        "checksum",
        [
            base.checksum.as_ref(),
            ours.checksum.as_ref(),
            theirs.checksum.as_ref(),
        ],
    );
    let replace = pick(
        base.replace.as_ref(),
        ours.replace.as_ref(),
        theirs.replace.as_ref(),
    )
    .unwrap_or_else(|()| {
        conflicts.push(format!("both sides changed the replacement of `{key}`"));
        ours.replace.clone()
    });

    // Both sides moving one dependency to different versions (or sources)
    // would leave the package depending on both.
    let added_theirs: Vec<&Key> = theirs.dependencies.difference(&base.dependencies).collect();
    let diverged: Vec<&str> = ours
        .dependencies
        .difference(&base.dependencies)
        .filter(|o| added_theirs.iter().any(|t| t.name == o.name && *t != *o))
        .map(|o| o.name.as_str())
        .collect();
    let dependencies = if diverged.is_empty() {
        merge_set(&base.dependencies, &ours.dependencies, &theirs.dependencies)
    } else {
        conflicts.push(format!(
            "both sides moved `{}` to different versions for `{key}`",
            diverged.join("`, `")
        ));
        ours.dependencies.clone()
    };
    Entry {
        version,
        checksum,
        dependencies,
        replace,
    }
}

/// A three-way set merge: an element stays when every side that changed
/// its presence agrees.
fn merge_set<T: Ord + Clone>(
    base: &BTreeSet<T>,
    ours: &BTreeSet<T>,
    theirs: &BTreeSet<T>,
) -> BTreeSet<T> {
    ours.union(theirs)
        .chain(base)
        .filter(|x| {
            let (o, t) = (ours.contains(*x), theirs.contains(*x));
            if base.contains(*x) { o && t } else { o || t }
        })
        .cloned()
        .collect()
}

/// Remove packages from a source that nothing depends on any more, as
/// cargo would. Packages without a source (workspace members and path
/// dependencies) always stay: nothing in the lock tells them apart.
fn prune_orphans(packages: &mut BTreeMap<PackageId, Package>) {
    loop {
        let used: BTreeSet<&PackageId> = packages
            .values()
            .flat_map(|p| p.dependencies.iter().chain(&p.replace))
            .collect();
        let orphans: Vec<PackageId> = packages
            .keys()
            .filter(|id| id.source.is_some() && !used.contains(id))
            .cloned()
            .collect();
        if orphans.is_empty() {
            return;
        }
        for id in orphans {
            packages.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REG: &str = "registry+https://github.com/rust-lang/crates.io-index";

    /// A lock from `(name, version, from a registry, deps)`; deps are
    /// `name version`.
    fn lock(packages: &[(&str, &str, bool, &[&str])]) -> Lockfile {
        let ids: Vec<PackageId> = packages
            .iter()
            .map(|(n, v, reg, _)| PackageId {
                name: (*n).into(),
                version: (*v).into(),
                source: reg.then(|| REG.into()),
            })
            .collect();
        let find = |d: &str| {
            let (n, v) = d.split_once(' ').unwrap();
            ids.iter()
                .find(|i| i.name == n && i.version == v)
                .unwrap_or_else(|| panic!("{d} isn't in the lock"))
                .clone()
        };
        Lockfile {
            version: Some(4),
            packages: packages
                .iter()
                .zip(&ids)
                .map(|((_, _, reg, deps), id)| {
                    let package = Package {
                        checksum: reg.then(|| format!("sum-{id}")),
                        dependencies: deps.iter().map(|d| find(d)).collect(),
                        replace: None,
                    };
                    (id.clone(), package)
                })
                .collect(),
            unused_patches: BTreeSet::new(),
        }
    }

    #[test]
    fn independent_additions_both_land() {
        let base = lock(&[("app", "0.1.0", false, &[])]);
        let ours = lock(&[
            ("app", "0.1.0", false, &["a 1.0.0"]),
            ("a", "1.0.0", true, &[]),
        ]);
        let theirs = lock(&[
            ("app", "0.1.0", false, &["b 2.0.0"]),
            ("b", "2.0.0", true, &[]),
        ]);
        let m = merge(&base, &ours, &theirs);
        assert!(m.is_clean(), "{:?}", m.conflicts);
        let want = lock(&[
            ("app", "0.1.0", false, &["a 1.0.0", "b 2.0.0"]),
            ("a", "1.0.0", true, &[]),
            ("b", "2.0.0", true, &[]),
        ]);
        assert_eq!(m.lockfile, want);
    }

    #[test]
    fn a_bump_and_a_removal_elsewhere() {
        let base = lock(&[
            ("app", "0.1.0", false, &["a 1.0.0", "b 1.0.0"]),
            ("a", "1.0.0", true, &[]),
            ("b", "1.0.0", true, &[]),
        ]);
        let ours = lock(&[
            ("app", "0.1.0", false, &["a 1.1.0", "b 1.0.0"]),
            ("a", "1.1.0", true, &[]),
            ("b", "1.0.0", true, &[]),
        ]);
        let theirs = lock(&[
            ("app", "0.1.0", false, &["a 1.0.0"]),
            ("a", "1.0.0", true, &[]),
        ]);
        let m = merge(&base, &ours, &theirs);
        assert!(m.is_clean(), "{:?}", m.conflicts);
        let want = lock(&[
            ("app", "0.1.0", false, &["a 1.1.0"]),
            ("a", "1.1.0", true, &[]),
        ]);
        assert_eq!(m.lockfile, want);
    }

    #[test]
    fn a_release_bump_merges_with_dependency_changes() {
        // Main bumps every member's version; the branch adds a dependency.
        let base = lock(&[
            ("app", "0.45.0", false, &["core 0.45.0"]),
            ("core", "0.45.0", false, &[]),
        ]);
        let ours = lock(&[
            ("app", "0.46.0", false, &["core 0.46.0"]),
            ("core", "0.46.0", false, &[]),
        ]);
        let theirs = lock(&[
            ("app", "0.45.0", false, &["core 0.45.0"]),
            ("core", "0.45.0", false, &["x 1.0.0"]),
            ("x", "1.0.0", true, &[]),
        ]);
        let m = merge(&base, &ours, &theirs);
        assert!(m.is_clean(), "{:?}", m.conflicts);
        let want = lock(&[
            ("app", "0.46.0", false, &["core 0.46.0"]),
            ("core", "0.46.0", false, &["x 1.0.0"]),
            ("x", "1.0.0", true, &[]),
        ]);
        assert_eq!(m.lockfile, want);
    }

    #[test]
    fn diverging_bumps_conflict_and_keep_ours() {
        let base = lock(&[
            ("app", "0.1.0", false, &["a 1.0.0"]),
            ("a", "1.0.0", true, &[]),
        ]);
        let ours = lock(&[
            ("app", "0.1.0", false, &["a 1.1.0"]),
            ("a", "1.1.0", true, &[]),
        ]);
        let theirs = lock(&[
            ("app", "0.1.0", false, &["a 1.2.0"]),
            ("a", "1.2.0", true, &[]),
        ]);
        let m = merge(&base, &ours, &theirs);
        assert!(!m.is_clean());
        assert_eq!(m.lockfile, ours);
    }

    #[test]
    fn identical_changes_are_clean() {
        let base = lock(&[("app", "0.1.0", false, &[])]);
        let both = lock(&[
            ("app", "0.1.0", false, &["a 1.0.0"]),
            ("a", "1.0.0", true, &[]),
        ]);
        let m = merge(&base, &both, &both);
        assert!(m.is_clean());
        assert_eq!(m.lockfile, both);
    }

    #[test]
    fn a_new_second_version_is_written_qualified() {
        let base = lock(&[
            ("app", "0.1.0", false, &["a 1.0.0"]),
            ("a", "1.0.0", true, &[]),
        ]);
        let ours = base.clone();
        let theirs = lock(&[
            ("app", "0.1.0", false, &["a 1.0.0"]),
            ("tool", "0.1.0", false, &["a 2.0.0"]),
            ("a", "1.0.0", true, &[]),
            ("a", "2.0.0", true, &[]),
        ]);
        let m = merge(&base, &ours, &theirs);
        assert!(m.is_clean(), "{:?}", m.conflicts);
        let text = m.lockfile.to_text();
        assert!(text.contains(" \"a 1.0.0\",\n"), "{text}");
        assert!(text.contains(" \"a 2.0.0\",\n"), "{text}");
        assert_eq!(Lockfile::parse(&text, "merged").unwrap(), m.lockfile);
    }
}
