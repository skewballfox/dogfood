//! The binary: as git's merge driver, `install`, and `fix`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_cargo-lockmerge");

fn run(dir: &Path, program: &str, args: &[&str], env: &[(&str, &Path)]) -> (bool, String) {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .env("GIT_EDITOR", "true")
        .env("CARGO_NET_OFFLINE", "true")
        .envs(env.iter().copied())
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
    let (ok, out) = run(dir, "git", args, &[]);
    assert!(ok, "git {args:?}: {out}");
    out
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn krate(root: &Path, name: &str, deps: &[&str]) {
    let deps: String = deps.iter().fold(String::new(), |mut s, d| {
        let _ = writeln!(s, "{d} = {{ path = \"../{d}\" }}");
        s
    });
    write(
        &root.join(format!("crates/{name}/Cargo.toml")),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n{deps}"
        ),
    );
    write(&root.join(format!("crates/{name}/src/lib.rs")), "");
}

fn commit(root: &Path, message: &str) {
    let (ok, out) = run(root, "cargo", &["metadata", "--format-version", "1"], &[]);
    assert!(ok, "{out}");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", message]);
}

/// A workspace where `main` and `feature` each add a crate, so merging
/// them conflicts in `Cargo.lock` only. Returns the root, on `main`.
fn diverged(dir: &Path) -> PathBuf {
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    for (k, v) in [
        ("user.name", "Test"),
        ("user.email", "test@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&root, &["config", k, v]);
    }
    write(
        &root.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n",
    );
    krate(&root, "app", &["a"]);
    krate(&root, "a", &[]);
    commit(&root, "init");
    git(&root, &["switch", "-q", "-c", "feature"]);
    krate(&root, "c", &[]);
    krate(&root, "a", &["c"]);
    commit(&root, "a uses c");
    git(&root, &["switch", "-q", "main"]);
    krate(&root, "b", &[]);
    krate(&root, "app", &["a", "b"]);
    commit(&root, "app uses b");
    root
}

fn assert_locked(root: &Path) {
    let (ok, out) = run(
        root,
        "cargo",
        &["metadata", "--format-version", "1", "--locked"],
        &[],
    );
    assert!(ok, "the lock isn't up to date: {out}");
}

#[test]
fn the_driver_merges_during_git_merge() {
    let dir = tempfile::tempdir().unwrap();
    let root = diverged(&dir.path().canonicalize().unwrap());
    git(
        &root,
        &[
            "config",
            "merge.cargo-lock.driver",
            &format!("'{BIN}' driver %O %A %B %P"),
        ],
    );
    write(
        &root.join(".git/info/attributes"),
        "Cargo.lock merge=cargo-lock\n",
    );

    let (ok, out) = run(&root, "git", &["merge", "-q", "--no-edit", "feature"], &[]);
    assert!(ok, "the merge stopped: {out}");
    assert_locked(&root);
}

#[test]
fn a_declining_driver_leaves_markers() {
    let dir = tempfile::tempdir().unwrap();
    let root = diverged(&dir.path().canonicalize().unwrap());
    // Make the sides diverge on one package: both give `a` a different
    // version, which the driver won't pick between.
    git(&root, &["switch", "-q", "feature"]);
    let a = root.join("crates/a/Cargo.toml");
    let text = std::fs::read_to_string(&a).unwrap();
    std::fs::write(&a, text.replace("0.1.0", "0.2.0")).unwrap();
    commit(&root, "a 0.2");
    git(&root, &["switch", "-q", "main"]);
    let text = std::fs::read_to_string(&a).unwrap();
    std::fs::write(&a, text.replace("0.1.0", "0.3.0")).unwrap();
    commit(&root, "a 0.3");
    git(
        &root,
        &[
            "config",
            "merge.cargo-lock.driver",
            &format!("'{BIN}' driver %O %A %B %P"),
        ],
    );
    write(
        &root.join(".git/info/attributes"),
        "Cargo.lock merge=cargo-lock\n",
    );

    let (ok, out) = run(&root, "git", &["merge", "-q", "--no-edit", "feature"], &[]);
    assert!(!ok);
    assert!(out.contains("both sides changed"), "{out}");
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    assert!(lock.contains("<<<<<<< ours"), "{lock}");
}

#[test]
fn fix_finishes_a_stopped_merge_as_a_cargo_subcommand() {
    let dir = tempfile::tempdir().unwrap();
    let root = diverged(&dir.path().canonicalize().unwrap());
    let (ok, _) = run(&root, "git", &["merge", "-q", "--no-edit", "feature"], &[]);
    assert!(!ok, "expected a conflict");

    // As cargo runs it: the subcommand name comes first.
    let (ok, out) = run(&root, BIN, &["lockmerge", "fix", "--continue"], &[]);
    assert!(ok, "{out}");
    assert!(out.contains("resolved Cargo.lock"), "{out}");
    assert_eq!(git(&root, &["status", "--porcelain"]), "");
    // Git's prepared message, without its `# Conflicts:` comment.
    assert_eq!(
        git(&root, &["log", "-1", "--format=%B"]).trim(),
        "Merge branch 'feature'"
    );
    assert_eq!(
        git(&root, &["rev-list", "--count", "--merges", "HEAD"]).trim(),
        "1"
    );
    assert_locked(&root);
}

#[test]
fn install_writes_global_config_and_attributes() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let config = dir.join("gitconfig");
    let xdg = dir.join("xdg");
    let env: [(&str, &Path); 3] = [
        ("GIT_CONFIG_GLOBAL", &config),
        ("XDG_CONFIG_HOME", &xdg),
        ("HOME", &dir),
    ];
    for _ in 0..2 {
        let (ok, out) = run(&dir, BIN, &["install"], &env);
        assert!(ok, "{out}");
    }
    let (_, driver) = run(
        &dir,
        "git",
        &["config", "--global", "merge.cargo-lock.driver"],
        &env,
    );
    assert!(driver.contains("driver %O %A %B %P"), "{driver}");
    // Installed twice, listed once.
    let attributes = std::fs::read_to_string(xdg.join("git/attributes")).unwrap();
    assert_eq!(attributes, "Cargo.lock merge=cargo-lock\n");
}
