//! Resolving lock conflicts in real repositories: a workspace of path
//! crates (`crates/*`), so cargo needs no network.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use lockmerge::resolve::How;
use lockmerge::{Cargo, Git, Outcome};

fn run(dir: &Path, program: &str, args: &[&str]) -> (bool, String) {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .env("GIT_EDITOR", "true")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let (ok, out) = run(dir, "git", args);
    assert!(ok, "git {args:?}: {out}");
    out
}

/// `git`, allowed to fail (a merge stopping on conflicts).
fn git_may_fail(dir: &Path, args: &[&str]) {
    run(dir, "git", args);
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Repo {
    /// A workspace with crates `app` (depending on `a`) and `a`, locked
    /// and committed on `main`.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n",
        );
        let repo = Self { _dir: dir, root };
        repo.krate("app", &["a"]);
        repo.krate("a", &[]);
        repo.commit("init");
        repo
    }

    /// Write crate `name` depending on `deps` (all path crates).
    fn krate(&self, name: &str, deps: &[&str]) {
        let deps: String = deps.iter().fold(String::new(), |mut s, d| {
            let _ = writeln!(s, "{d} = {{ path = \"../{d}\" }}");
            s
        });
        write(
            &self.root.join(format!("crates/{name}/Cargo.toml")),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n{deps}"
            ),
        );
        write(&self.root.join(format!("crates/{name}/src/lib.rs")), "");
    }

    /// Relock, then commit everything.
    fn commit(&self, message: &str) {
        let (ok, out) = run(&self.root, "cargo", &["metadata", "--format-version", "1"]);
        assert!(ok, "{out}");
        git(&self.root, &["add", "-A"]);
        git(&self.root, &["commit", "-q", "-m", message]);
    }

    fn lock(&self) -> String {
        std::fs::read_to_string(self.root.join("Cargo.lock")).unwrap()
    }

    fn git(&self) -> Git {
        Git::open(&self.root).unwrap()
    }

    /// The lock agrees with the manifests: cargo wouldn't change it.
    fn assert_locked(&self) {
        let (ok, out) = run(
            &self.root,
            "cargo",
            &["metadata", "--format-version", "1", "--locked"],
        );
        assert!(ok, "the lock isn't up to date: {out}\n{}", self.lock());
    }
}

fn cargo() -> Cargo {
    let mut cargo = Cargo::default();
    cargo.env.insert("CARGO_NET_OFFLINE".into(), "true".into());
    cargo
}

#[test]
fn a_merge_conflicting_only_in_the_lock_is_finished() {
    let r = Repo::new();
    git(&r.root, &["switch", "-q", "-c", "feature"]);
    r.krate("c", &[]);
    r.krate("a", &["c"]);
    r.commit("a uses c");
    git(&r.root, &["switch", "-q", "main"]);
    r.krate("b", &[]);
    r.krate("app", &["a", "b"]);
    r.commit("app uses b");

    git_may_fail(&r.root, &["merge", "-q", "--no-edit", "feature"]);
    let git = r.git();
    assert_eq!(git.conflicted().unwrap(), [PathBuf::from("Cargo.lock")]);

    let mut resolved = Vec::new();
    let outcome =
        lockmerge::resolve_and_continue(&git, &cargo(), &mut |x| resolved.push(x.clone())).unwrap();
    assert_eq!(outcome, Outcome::Finished);
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].how, How::Merged);
    assert!(git.operation().unwrap().is_none());
    r.assert_locked();
    let lock = r.lock();
    for name in ["\"a\"", "\"b\"", "\"c\""] {
        assert!(lock.contains(&format!("name = {name}")), "{lock}");
    }
}

#[test]
fn a_rebase_is_carried_through_every_lock_conflict() {
    let r = Repo::new();
    git(&r.root, &["switch", "-q", "-c", "feature"]);
    r.krate("c", &[]);
    r.krate("a", &["c"]);
    r.commit("a uses c");
    r.krate("d", &[]);
    r.krate("a", &["c", "d"]);
    r.commit("a uses d");
    git(&r.root, &["switch", "-q", "main"]);
    r.krate("b", &[]);
    r.krate("app", &["a", "b"]);
    r.commit("app uses b");
    git(&r.root, &["switch", "-q", "feature"]);

    git_may_fail(&r.root, &["rebase", "-q", "main"]);
    let git = r.git();
    assert!(!git.conflicted().unwrap().is_empty(), "expected a conflict");
    let outcome = lockmerge::resolve_and_continue(&git, &cargo(), &mut |_| {}).unwrap();
    assert_eq!(outcome, Outcome::Finished);
    assert!(git.operation().unwrap().is_none());
    assert_eq!(
        git_log(&r.root),
        ["a uses d", "a uses c", "app uses b", "init"]
    );
    let bodies = self::git(&r.root, &["log", "--format=%B"]);
    assert!(!bodies.contains('#'), "{bodies}");
    r.assert_locked();
}

fn git_log(root: &Path) -> Vec<String> {
    git(root, &["log", "--format=%s"])
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_conflicted_manifest_leaves_the_lock_alone() {
    let r = Repo::new();
    git(&r.root, &["switch", "-q", "-c", "feature"]);
    r.krate("c", &[]);
    r.krate("app", &["a", "c"]);
    r.commit("app uses c");
    git(&r.root, &["switch", "-q", "main"]);
    r.krate("b", &[]);
    r.krate("app", &["a", "b"]);
    r.commit("app uses b");

    git_may_fail(&r.root, &["merge", "-q", "--no-edit", "feature"]);
    let git = r.git();
    let outcome = lockmerge::resolve_and_continue(&git, &cargo(), &mut |_| {}).unwrap();
    let Outcome::Conflicts { files, unresolved } = outcome else {
        panic!("expected conflicts, got {outcome:?}");
    };
    assert!(files.contains(&PathBuf::from("Cargo.lock")), "{files:?}");
    assert!(
        files.contains(&PathBuf::from("crates/app/Cargo.toml")),
        "{files:?}"
    );
    assert_eq!(unresolved.len(), 1);
    assert!(unresolved[0].reason.contains("crates/app/Cargo.toml"));
    // Still git's conflict, markers and all.
    assert!(r.lock().contains("<<<<<<<"));
}

#[test]
fn a_replay_left_empty_is_reported_not_skipped() {
    let r = Repo::new();
    git(&r.root, &["switch", "-q", "-c", "feature"]);
    // A commit that only touches the lock: a stale edit cargo will undo.
    let stale = r.lock().replace("dependencies = [\n \"a\",\n]\n", "");
    assert_ne!(stale, r.lock());
    write(&r.root.join("Cargo.lock"), &stale);
    git(&r.root, &["commit", "-q", "-am", "stale lock"]);
    git(&r.root, &["switch", "-q", "main"]);
    r.krate("b", &[]);
    r.krate("app", &["a", "b"]);
    r.commit("app uses b");
    git(&r.root, &["switch", "-q", "feature"]);

    git_may_fail(&r.root, &["rebase", "-q", "main"]);
    let git = r.git();
    assert_eq!(git.conflicted().unwrap(), [PathBuf::from("Cargo.lock")]);
    let outcome = lockmerge::resolve_and_continue(&git, &cargo(), &mut |_| {}).unwrap();
    assert_eq!(outcome, Outcome::Empty);
    assert_eq!(
        git.operation().unwrap(),
        Some(lockmerge::git::Operation::Rebase)
    );
}
