//! The binary, run as `git softrebase`.

use std::path::Path;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_git-softrebase");

fn run(dir: &Path, args: &[&str]) -> (bool, String) {
    // On PATH, so git finds it as a subcommand.
    let mut path = vec![Path::new(BIN).parent().unwrap().to_owned()];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("GIT_EDITOR", "true")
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
    let (ok, out) = run(dir, args);
    assert!(ok, "git {args:?}: {out}");
    out.trim_end().to_owned()
}

fn commit(dir: &Path, text: &str, message: &str) {
    std::fs::write(dir.join("a"), text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

/// On `feat`, whose two commits both conflict with `main`.
fn diverged() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    for (k, v) in [
        ("user.name", "Test"),
        ("user.email", "test@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(root, &["config", k, v]);
    }
    commit(root, "base\n", "base");
    git(root, &["switch", "-q", "-c", "feat"]);
    commit(root, "feat 1\n", "one");
    commit(root, "feat 2\n", "two");
    git(root, &["switch", "-q", "main"]);
    commit(root, "main\n", "main");
    git(root, &["switch", "-q", "feat"]);
    dir
}

fn subjects(root: &Path) -> String {
    git(root, &["log", "--reverse", "--format=%s", "main..HEAD"])
}

#[test]
fn stops_once_then_continues() {
    let dir = diverged();
    let root = dir.path();
    let (ok, out) = run(root, &["softrebase", "main"]);
    assert!(!ok && out.contains("--continue"), "{out}");
    let (ok, out) = run(root, &["softrebase", "--continue"]);
    assert!(!ok && out.contains("conflicts:"), "{out}");

    std::fs::write(root.join("a"), "both\n").unwrap();
    git(root, &["add", "a"]);
    let out = git(root, &["softrebase", "--continue"]);
    assert!(
        out.contains("2 commit(s)") && out.contains("may not build"),
        "{out}"
    );
    assert_eq!(subjects(root), "one\ntwo");
    assert_eq!(std::fs::read_to_string(root.join("a")).unwrap(), "both\n");

    assert!(git(root, &["softrebase", "main"]).contains("already up to date"));
}

#[test]
fn a_merge_committed_by_hand_is_replayed() {
    let dir = diverged();
    let root = dir.path();
    run(root, &["softrebase", "main"]);
    std::fs::write(root.join("a"), "both\n").unwrap();
    git(root, &["commit", "-qam", "merged"]);
    let (ok, out) = run(root, &["softrebase", "--continue"]);
    assert!(!ok && out.contains("git softrebase HEAD^2"), "{out}");
    git(root, &["softrebase", "HEAD^2"]);
    assert_eq!(subjects(root), "one\ntwo");
}

#[test]
fn squash_continues_with_its_message() {
    let dir = diverged();
    let root = dir.path();
    let (ok, out) = run(root, &["softrebase", "--squash", "main"]);
    assert!(!ok && out.contains("--continue --squash"), "{out}");
    std::fs::write(root.join("a"), "both\n").unwrap();
    git(root, &["add", "a"]);
    git(
        root,
        &["softrebase", "--continue", "--squash", "-m", "feature"],
    );
    assert_eq!(subjects(root), "feature");
    assert_eq!(
        git(root, &["rev-parse", "HEAD^"]),
        git(root, &["rev-parse", "main"])
    );
}

#[test]
fn a_branch_without_commits_fast_forwards() {
    let dir = diverged();
    let root = dir.path();
    git(root, &["switch", "-q", "-c", "behind", "main~1"]);
    assert!(git(root, &["softrebase", "main"]).contains("fast-forwarded"));
    assert_eq!(
        git(root, &["rev-parse", "HEAD"]),
        git(root, &["rev-parse", "main"])
    );
}
