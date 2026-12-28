//! End to end: three crates A <- B <- C, each a git repo with a bare
//! `file://` remote, linked by git dependencies pinned by `rev`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use dogfood::journal::{StopReason, UpdateOptions};
use dogfood::{Config, Dogfood, Outcome, Paths, Quiet, ResumeOptions, StartRequest};

struct Fixture {
    _dir: tempfile::TempDir,
    remotes: PathBuf,
    work: PathBuf,
    dogfood: Dogfood,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_EDITOR", "true")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn commit_all(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (remotes, work) = (root.join("remotes"), root.join("work"));
        let mut config = Config {
            search_roots: vec![work.clone()],
            ..Config::default()
        };
        config.cargo.env = BTreeMap::from([
            (
                "CARGO_HOME".into(),
                root.join("cargo-home").display().to_string(),
            ),
            (
                "CARGO_TARGET_DIR".into(),
                root.join("target").display().to_string(),
            ),
            ("CARGO_NET_GIT_FETCH_WITH_CLI".into(), "true".into()),
        ]);
        let paths = Paths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
        };
        let dogfood = Dogfood::new(config, paths).unwrap();
        Self {
            _dir: dir,
            remotes,
            work,
            dogfood,
        }
    }

    fn url(&self, name: &str) -> String {
        format!(
            "file://{}",
            self.remotes.join(format!("{name}.git")).display()
        )
    }

    fn repo(&self, name: &str) -> PathBuf {
        self.work.join(name)
    }

    /// A new project with a bare remote, its main branch pushed.
    fn project(&self, name: &str, deps: &str, lib: &str) -> PathBuf {
        let bare = self.remotes.join(format!("{name}.git"));
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        let dir = self.repo(name);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        for (k, v) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(&dir, &["config", k, v]);
        }
        git(&dir, &["remote", "add", "origin", &self.url(name)]);
        write(&dir.join(".gitignore"), "/target\n");
        self.manifest(name, deps);
        write(&dir.join("src/lib.rs"), lib);
        commit_all(&dir, "initial");
        git(&dir, &["push", "-q", "-u", "origin", "main"]);
        dir
    }

    fn manifest(&self, name: &str, deps: &str) {
        write(
            &self.repo(name).join("Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n{deps}"
            ),
        );
    }

    fn dep(&self, name: &str, rev: &str) -> String {
        format!(
            "{name} = {{ git = \"{}\", rev = \"{rev}\" }}\n",
            self.url(name)
        )
    }

    /// Commit `files` to `name`'s main branch on its remote, from a scratch
    /// clone (as if someone else landed it upstream).
    fn land_upstream(&self, name: &str, files: &[(&str, &str)]) -> String {
        let scratch = self.work.parent().unwrap().join(format!("scratch-{name}"));
        if scratch.exists() {
            std::fs::remove_dir_all(&scratch).unwrap();
        }
        let out = Command::new("git")
            .args(["clone", "-q", &self.url(name)])
            .arg(&scratch)
            .output()
            .unwrap();
        assert!(out.status.success());
        for (k, v) in [
            ("user.name", "Upstream"),
            ("user.email", "upstream@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(&scratch, &["config", k, v]);
        }
        for (path, text) in files {
            write(&scratch.join(path), text);
        }
        let sha = commit_all(&scratch, "upstream change");
        git(&scratch, &["push", "-q", "origin", "main"]);
        sha
    }

    /// A <- B <- C, with B and C started against their parent's feature branch.
    fn chain() -> Self {
        let f = Self::new();
        let a = f.project("a", "", "mod value;\npub use value::*;\n");
        write(&a.join("src/value.rs"), "pub fn value() -> u32 { 1 }\n");
        commit_all(&a, "value");
        git(&a, &["push", "-q", "origin", "main"]);
        git(&a, &["switch", "-q", "-c", "feat-a"]);
        write(
            &a.join("src/lib.rs"),
            "mod value;\npub use value::*;\nmod extra;\npub use extra::extra;\n",
        );
        write(&a.join("src/extra.rs"), "pub fn extra() -> u32 { 40 }\n");
        commit_all(&a, "add extra");
        git(&a, &["push", "-q", "-u", "origin", "feat-a"]);
        let a_main = git(&a, &["rev-parse", "main"]);

        let mut f = f;
        let b = f.project(
            "b",
            &f.dep("a", &a_main),
            "pub fn value() -> u32 { a::value() + 1 }\n",
        );
        f.start(&b, "a", "feat-a");
        write(
            &b.join("src/lib.rs"),
            "pub fn value() -> u32 { a::value() + a::extra() }\n",
        );
        commit_all(&b, "use extra");
        git(&b, &["push", "-q", "-u", "origin", "dgfd/feat-a"]);
        let b_main = git(&b, &["rev-parse", "main"]);

        let c = f.project(
            "c",
            &f.dep("b", &b_main),
            "pub fn value() -> u32 { b::value() * 2 }\n",
        );
        f.start(&c, "b", "dgfd/feat-a");
        git(&c, &["push", "-q", "-u", "origin", "dgfd/feat-a"]);
        f
    }

    fn start(&mut self, child: &Path, parent: &str, branch: &str) {
        let report = self
            .dogfood
            .start(&StartRequest {
                child: child.to_owned(),
                parent: parent.into(),
                parent_branch: branch.into(),
                branch: None,
                commit: true,
                check: true,
            })
            .unwrap();
        let check = report.check.unwrap();
        assert!(check.success, "{}", check.diagnostics());
        assert!(report.committed.is_some());
        // Lock the new pin in.
        let out = Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(child)
            .envs(&self.dogfood.config.cargo.env)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        commit_all(child, "lock");
    }

    fn head(&self, name: &str) -> String {
        git(&self.repo(name), &["rev-parse", "HEAD"])
    }

    fn remote_branch(&self, name: &str, branch: &str) -> String {
        git(
            &self.remotes.join(format!("{name}.git")),
            &["rev-parse", branch],
        )
    }

    fn update(&self) -> Outcome {
        self.dogfood
            .update(&self.repo("c"), UpdateOptions::default(), &mut Quiet)
            .unwrap()
    }
}

#[test]
fn start_points_children_at_parent_forks() {
    let f = Fixture::chain();
    let b_manifest = std::fs::read_to_string(f.repo("b").join("Cargo.toml")).unwrap();
    assert!(
        b_manifest.contains(&git(&f.repo("a"), &["rev-parse", "feat-a"])),
        "{b_manifest}"
    );
    assert_eq!(
        git(&f.repo("c"), &["branch", "--show-current"]),
        "dgfd/feat-a"
    );
    let chain = f.dogfood.discover(&f.repo("c")).unwrap();
    let names: Vec<_> = chain.projects.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c"]);
}

#[test]
fn update_rebases_repins_and_pushes_parents_first() {
    let f = Fixture::chain();
    let upstream = f.land_upstream("a", &[("README", "upstream docs\n")]);

    let Outcome::Finished { published } = f.update() else {
        panic!("update stopped")
    };
    let published: BTreeMap<_, _> = published.into_iter().collect();

    let a = f.repo("a");
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&a)
            .args(["merge-base", "--is-ancestor", &upstream, "HEAD"])
            .status()
            .unwrap()
            .success()
    );
    // Rebased, not merged: history stays linear.
    assert_eq!(
        git(&a, &["rev-list", "--merges", "--count", "main..HEAD"]),
        "0"
    );
    assert_eq!(f.remote_branch("a", "feat-a"), published["a"]);

    let b_manifest = std::fs::read_to_string(f.repo("b").join("Cargo.toml")).unwrap();
    assert!(b_manifest.contains(&published["a"]), "{b_manifest}");
    assert!(
        std::fs::read_to_string(f.repo("b").join("Cargo.lock"))
            .unwrap()
            .contains(&published["a"])
    );
    assert_eq!(
        git(&f.repo("b"), &["log", "-1", "--format=%s"]),
        "chore(deps): bump a"
    );
    assert_eq!(f.remote_branch("b", "dgfd/feat-a"), published["b"]);

    let c_manifest = std::fs::read_to_string(f.repo("c").join("Cargo.toml")).unwrap();
    assert!(c_manifest.contains(&published["b"]), "{c_manifest}");
    assert_eq!(f.remote_branch("c", "dgfd/feat-a"), published["c"]);
    assert!(f.dogfood.journal(&f.repo("c")).unwrap().is_none());
}

#[test]
fn pin_only_repins_without_integrating() {
    let f = Fixture::chain();
    let upstream = f.land_upstream("a", &[("README", "upstream docs\n")]);
    let a = f.repo("a");
    // Known locally, so "A doesn't contain it" below is about ancestry.
    git(&a, &["fetch", "-q", "origin"]);
    write(&a.join("src/extra.rs"), "pub fn extra() -> u32 { 41 }\n");
    let a_head = commit_all(&a, "tune extra");

    let options = UpdateOptions {
        integrate: false,
        ..UpdateOptions::default()
    };
    let Outcome::Finished { published } =
        f.dogfood.update(&f.repo("c"), options, &mut Quiet).unwrap()
    else {
        panic!("update stopped")
    };
    let published: BTreeMap<_, _> = published.into_iter().collect();

    // A stays where it was: not rebased onto, nor merged with, upstream.
    assert_eq!(published["a"], a_head);
    assert!(
        !Command::new("git")
            .arg("-C")
            .arg(&a)
            .args(["merge-base", "--is-ancestor", &upstream, "HEAD"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(f.remote_branch("a", "feat-a"), a_head);

    let b_manifest = std::fs::read_to_string(f.repo("b").join("Cargo.toml")).unwrap();
    assert!(b_manifest.contains(&a_head), "{b_manifest}");
    assert_eq!(f.remote_branch("b", "dgfd/feat-a"), published["b"]);
    let c_manifest = std::fs::read_to_string(f.repo("c").join("Cargo.toml")).unwrap();
    assert!(c_manifest.contains(&published["b"]), "{c_manifest}");
    assert!(f.dogfood.journal(&f.repo("c")).unwrap().is_none());
}

#[test]
fn a_breaking_parent_stops_at_the_child_and_continue_finishes() {
    let f = Fixture::chain();
    f.land_upstream("a", &[("src/value.rs", "pub fn value2() -> u32 { 1 }\n")]);

    let Outcome::Stopped { project, reason } = f.update() else {
        panic!("expected a stop")
    };
    assert_eq!(project, "b");
    let StopReason::CheckFailed { diagnostics } = reason else {
        panic!("{reason:?}")
    };
    assert!(diagnostics.contains("value"), "{diagnostics}");
    // Nothing was pushed or pinned yet.
    assert_eq!(
        f.remote_branch("a", "feat-a"),
        git(&f.repo("a"), &["rev-parse", "origin/feat-a"])
    );

    // Fix B (uncommitted), then continue.
    write(
        &f.repo("b").join("src/lib.rs"),
        "pub fn value() -> u32 { a::value2() + a::extra() }\n",
    );
    let outcome = f.dogfood.resume(&f.repo("c"), &mut Quiet).unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
    let b_files = git(&f.repo("b"), &["show", "--name-only", "--format=", "HEAD"]);
    assert!(
        b_files.contains("src/lib.rs") && b_files.contains("Cargo.toml"),
        "{b_files}"
    );
}

#[test]
fn abort_restores_every_project() {
    let f = Fixture::chain();
    let before: Vec<_> = ["a", "b", "c"].iter().map(|n| f.head(n)).collect();
    f.land_upstream(
        "a",
        &[(
            "src/lib.rs",
            "mod value;\npub use value::value as value2;\n",
        )],
    );
    let Outcome::Stopped { project, reason } = f.update() else {
        panic!("expected a stop")
    };
    assert_eq!(project, "a");
    assert!(matches!(reason, StopReason::Conflict { .. }), "{reason:?}");
    assert!(
        git(&f.repo("a"), &["status", "--porcelain"])
            .lines()
            .any(|l| l.starts_with("UU"))
    );

    let report = f.dogfood.abort(&f.repo("c"), false).unwrap();
    assert_eq!(report.reset, ["a"]);
    assert_eq!(
        report.already_pushed.len(),
        0,
        "{:?}",
        report.already_pushed
    );
    let after: Vec<_> = ["a", "b", "c"].iter().map(|n| f.head(n)).collect();
    assert_eq!(before, after);
    assert_eq!(git(&f.repo("a"), &["status", "--porcelain"]), "");
    assert!(f.dogfood.journal(&f.repo("c")).unwrap().is_none());
}

/// A stand-in for gpg: `sign` "signs" anything, otherwise it fails as a
/// locked key would.
fn fake_gpg(dir: &Path, sign: bool) -> PathBuf {
    let path = dir.join(if sign { "fake-gpg" } else { "locked-gpg" });
    let script = if sign {
        "#!/bin/sh\ncat >/dev/null\necho '[GNUPG:] SIG_CREATED D 1 8 00 1 X' >&2\nprintf -- '-----BEGIN PGP SIGNATURE-----\\n\\nfake\\n-----END PGP SIGNATURE-----\\n'\n"
    } else {
        "#!/bin/sh\ncat >/dev/null\necho 'gpg: signing failed: Timeout' >&2\nexit 2\n"
    };
    write(&path, script);
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

fn use_gpg(repo: &Path, gpg: &Path) {
    git(repo, &["config", "commit.gpgsign", "true"]);
    git(repo, &["config", "gpg.program", &gpg.display().to_string()]);
}

fn is_signed(repo: &Path, rev: &str) -> bool {
    git(repo, &["cat-file", "commit", rev])
        .lines()
        .any(|l| l.starts_with("gpgsig"))
}

/// A raw commit without its signature header.
fn without_signature(raw: &str) -> String {
    let mut out = Vec::new();
    let mut in_sig = false;
    for line in raw.lines() {
        if line.starts_with("gpgsig") {
            in_sig = true;
        } else if !(in_sig && line.starts_with(' ')) {
            in_sig = false;
            out.push(line);
        }
    }
    out.join("\n")
}

#[test]
fn published_history_is_signed_once_everything_checks() {
    let f = Fixture::chain();
    let gpg = fake_gpg(f.work.parent().unwrap(), true);
    let before: Vec<_> = ["a", "b", "c"].iter().map(|n| f.head(n)).collect();
    for name in ["a", "b", "c"] {
        use_gpg(&f.repo(name), &gpg);
    }
    f.land_upstream("a", &[("README", "upstream docs\n")]);
    let Outcome::Finished { published } = f.update() else {
        panic!("update stopped")
    };
    for (i, name) in ["a", "b", "c"].into_iter().enumerate() {
        let repo = f.repo(name);
        assert_eq!(f.head(name), published[i].1, "{name}");
        // Every commit the update made (A's rebased ones, the bumps) is
        // signed, and what was pushed is the signed history.
        let new = git(
            &repo,
            &["rev-list", "HEAD", "--not", &before[i], "origin/main"],
        );
        assert!(!new.is_empty(), "{name} made no commits");
        for sha in new.lines() {
            assert!(is_signed(&repo, sha), "{name}: {sha}");
        }
        let branch = git(&repo, &["branch", "--show-current"]);
        assert_eq!(f.remote_branch(name, &branch), published[i].1, "{name}");
        assert_eq!(git(&repo, &["status", "--porcelain"]), "", "{name}");
    }
    // Children pin the signed commits.
    let b_manifest = std::fs::read_to_string(f.repo("b").join("Cargo.toml")).unwrap();
    assert!(b_manifest.contains(&published[0].1), "{b_manifest}");
    let c_manifest = std::fs::read_to_string(f.repo("c").join("Cargo.toml")).unwrap();
    assert!(c_manifest.contains(&published[1].1), "{c_manifest}");
}

#[test]
fn signing_keeps_everything_but_the_signature() {
    let f = Fixture::new();
    let a = f.project("a", "", "pub fn value() -> u32 { 1 }\n");
    git(&a, &["switch", "-q", "-c", "feat"]);
    write(&a.join("src/extra.rs"), "pub fn extra() {}\n");
    let pushed = commit_all(&a, "extra");
    git(&a, &["switch", "-q", "main"]);
    write(&a.join("README"), "docs\n");
    let main = commit_all(&a, "docs");
    git(&a, &["switch", "-q", "feat"]);
    // Dates off UTC, so a dropped offset would show.
    let out = Command::new("git")
        .arg("-C")
        .arg(&a)
        .args([
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "merge main\n\nwith a body",
            "main",
        ])
        .env("GIT_AUTHOR_DATE", "1700000000 +0530")
        .env("GIT_COMMITTER_DATE", "1700000100 -0800")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let unsigned = git(&a, &["cat-file", "commit", "HEAD"]);
    assert!(unsigned.contains("1700000000 +0530"), "{unsigned}");
    assert!(unsigned.contains("1700000100 -0800"), "{unsigned}");

    use_gpg(&a, &fake_gpg(f.work.parent().unwrap(), true));
    let repo = dogfood::git::Repo::open(&a).unwrap();
    assert!(repo.signs_commits());
    // As on the merge path: the old head and main are not to be rewritten.
    let hide = [pushed.clone(), main.clone()];
    assert_eq!(repo.sign_new_commits(&hide).unwrap(), 1);

    assert!(is_signed(&a, "HEAD"));
    let signed = git(&a, &["cat-file", "commit", "HEAD"]);
    assert_eq!(without_signature(&signed), unsigned);
    assert_eq!(
        git(&a, &["rev-parse", "HEAD^1", "HEAD^2"]),
        format!("{pushed}\n{main}")
    );
    assert_eq!(git(&a, &["branch", "--show-current"]), "feat");
    assert_eq!(git(&a, &["status", "--porcelain"]), "");
    // Signed history with unchanged parents is left alone.
    assert_eq!(repo.sign_new_commits(&hide).unwrap(), 0);
}

#[test]
fn start_accepts_a_child_already_pinned_at_the_parent_branch() {
    let mut f = Fixture::new();
    let a = f.project("a", "", "pub fn value() -> u32 { 1 }\n");
    // A feature branch with nothing on it yet: still at the pinned commit.
    git(&a, &["switch", "-q", "-c", "feat-a"]);
    git(&a, &["push", "-q", "-u", "origin", "feat-a"]);
    let a_main = git(&a, &["rev-parse", "main"]);
    let b = f.project(
        "b",
        &f.dep("a", &a_main),
        "pub fn value() -> u32 { a::value() }\n",
    );
    let before = git(&b, &["rev-parse", "HEAD"]);
    let report = f
        .dogfood
        .start(&StartRequest {
            child: b.clone(),
            parent: "a".into(),
            parent_branch: "feat-a".into(),
            branch: None,
            commit: true,
            check: true,
        })
        .unwrap();
    assert_eq!(report.repinned, 0);
    assert_eq!(report.patched, Vec::<String>::new());
    assert!(report.check.unwrap().success);
    // Nothing changed, so nothing was committed; the branch and link exist.
    assert_eq!(report.committed, None);
    assert_eq!(git(&b, &["branch", "--show-current"]), "dgfd/feat-a");
    assert_eq!(git(&b, &["rev-parse", "HEAD"]), before);
    let status = f.dogfood.status(&b, dogfood::Strategy::Auto).unwrap();
    let names: Vec<_> = status.projects.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
}

#[test]
fn start_signs_its_commit() {
    let mut f = Fixture::new();
    let a = f.project("a", "", "pub fn value() -> u32 { 1 }\n");
    let a_main = git(&a, &["rev-parse", "main"]);
    git(&a, &["switch", "-q", "-c", "feat-a"]);
    write(&a.join("src/extra.rs"), "pub fn extra() {}\n");
    commit_all(&a, "extra");
    git(&a, &["push", "-q", "-u", "origin", "feat-a"]);
    let b = f.project(
        "b",
        &f.dep("a", &a_main),
        "pub fn value() -> u32 { a::value() }\n",
    );
    use_gpg(&b, &fake_gpg(f.work.parent().unwrap(), true));
    f.start(&b, "a", "feat-a");
    // HEAD is the fixture's lockfile commit; the one before is start's.
    assert_eq!(
        git(&b, &["log", "-1", "--format=%s", "HEAD~1"]),
        "chore(deps): build against a@feat-a"
    );
    assert!(is_signed(&b, "HEAD~1"));
}

#[test]
fn a_locked_key_stops_publishing_and_continue_signs() {
    let f = Fixture::chain();
    let dir = f.work.parent().unwrap();
    let a = f.repo("a");
    use_gpg(&a, &fake_gpg(dir, false));
    let pushed = f.remote_branch("a", "feat-a");
    f.land_upstream("a", &[("README", "upstream docs\n")]);

    let Outcome::Stopped { project, reason } = f.update() else {
        panic!("expected a stop")
    };
    assert_eq!(project, "a");
    let StopReason::SigningFailed { message } = reason else {
        panic!("{reason:?}")
    };
    assert!(message.contains("Timeout"), "{message}");
    // Nothing was pushed, and the unsigned history is still in place.
    assert_eq!(f.remote_branch("a", "feat-a"), pushed);
    assert!(!is_signed(&a, "HEAD"));

    use_gpg(&a, &fake_gpg(dir, true));
    let outcome = f.dogfood.resume(&f.repo("c"), &mut Quiet).unwrap();
    let Outcome::Finished { published } = outcome else {
        panic!("{outcome:?}")
    };
    assert!(is_signed(&a, "HEAD"));
    assert_eq!(f.remote_branch("a", "feat-a"), published[0].1);
}

#[test]
fn a_branch_with_someone_elses_commits_is_merged() {
    let f = Fixture::chain();
    // A collaborator pushes to feat-a, and we pull it.
    let scratch = f.work.parent().unwrap().join("collab");
    let out = Command::new("git")
        .args(["clone", "-q", "-b", "feat-a", &f.url("a")])
        .arg(&scratch)
        .output()
        .unwrap();
    assert!(out.status.success());
    for (k, v) in [
        ("user.name", "Collab"),
        ("user.email", "collab@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&scratch, &["config", k, v]);
    }
    write(&scratch.join("NOTES"), "collab\n");
    commit_all(&scratch, "collab note");
    git(&scratch, &["push", "-q", "origin", "feat-a"]);
    git(&f.repo("a"), &["pull", "-q", "--ff-only"]);
    f.land_upstream("a", &[("README", "upstream docs\n")]);
    // `status` doesn't fetch.
    git(&f.repo("a"), &["fetch", "-q"]);

    let status = f
        .dogfood
        .status(&f.repo("c"), dogfood::Strategy::Auto)
        .unwrap();
    let (strategy, reason) = status.projects[0].plan.clone().unwrap();
    assert_eq!(strategy, dogfood::Strategy::Merge, "{reason}");

    let Outcome::Finished { published } = f.update() else {
        panic!("update stopped")
    };
    let a = f.repo("a");
    assert_eq!(
        git(&a, &["rev-list", "--merges", "--count", "HEAD~1..HEAD"]),
        "1"
    );
    // A merge needs no force: the remote branch is an ancestor.
    assert_eq!(f.remote_branch("a", "feat-a"), published[0].1);
}

#[test]
fn pushes_never_target_the_main_remote() {
    // Like a cubecl clone: `origin` is upstream and `remote.pushDefault`
    // names it, while the feature branch tracks the fork.
    let f = Fixture::new();
    let a = f.project("a", "", "pub fn value() -> u32 { 1 }\n");
    let fork = f.remotes.join("a-fork.git");
    std::fs::create_dir_all(&fork).unwrap();
    git(&fork, &["init", "-q", "--bare"]);
    git(
        &a,
        &[
            "remote",
            "add",
            "my_fork",
            &format!("file://{}", fork.display()),
        ],
    );
    git(&a, &["config", "remote.pushDefault", "origin"]);
    git(&a, &["switch", "-q", "-c", "feat"]);
    // gix snapshots config when a repository is opened: reload after changes.
    let load = || dogfood::project::Project::load(&a, f.dogfood.cargo()).unwrap();
    let none = std::collections::BTreeSet::new();
    let config = &f.dogfood.config;
    // Nothing configured for the branch: the fork remote default (`origin`)
    // is the main remote, so there is no safe choice.
    assert!(load().push_remote("feat", config, &none).is_err());
    git(&a, &["config", "branch.feat.remote", "my_fork"]);
    assert_eq!(
        load().push_remote("feat", config, &none).unwrap(),
        "my_fork"
    );
    // What children pin wins over branch config.
    git(&a, &["config", "branch.feat.remote", "origin"]);
    let pinned = std::collections::BTreeSet::from([dogfood::url::RepoKey::new(&format!(
        "file://{}",
        fork.display()
    ))]);
    assert_eq!(
        load().push_remote("feat", config, &pinned).unwrap(),
        "my_fork"
    );
}

#[test]
fn upstream_and_fork_remotes_like_burn_and_cubecl() {
    let mut f = Fixture::new();
    // A is like cubecl: `origin` is upstream (main lives there, and
    // `remote.pushDefault` names it); the feature branch lives on `my_fork`.
    let a = f.project("a", "", "mod value;\npub use value::*;\n");
    write(&a.join("src/value.rs"), "pub fn value() -> u32 { 1 }\n");
    commit_all(&a, "value");
    git(&a, &["push", "-q", "origin", "main"]);
    let fork = f.remotes.join("a-fork.git");
    std::fs::create_dir_all(&fork).unwrap();
    // A real fork has a default branch; cargo fetches need a HEAD.
    git(&fork, &["init", "-q", "--bare", "-b", "feat-a"]);
    let fork_url = format!("file://{}", fork.display());
    git(&a, &["remote", "add", "my_fork", &fork_url]);
    git(&a, &["config", "remote.pushDefault", "origin"]);
    git(&a, &["switch", "-q", "-c", "feat-a"]);
    write(
        &a.join("src/lib.rs"),
        "mod value;\npub use value::*;\nmod extra;\npub use extra::extra;\n",
    );
    write(&a.join("src/extra.rs"), "pub fn extra() -> u32 { 40 }\n");
    commit_all(&a, "add extra");
    git(&a, &["push", "-q", "-u", "my_fork", "feat-a"]);
    let a_main = git(&a, &["rev-parse", "main"]);

    // B is like burn: it depends on upstream A, and `start` patches upstream
    // to the fork rather than rewriting the dependency.
    let b = f.project(
        "b",
        &f.dep("a", &a_main),
        "pub fn value() -> u32 { a::value() + 1 }\n",
    );
    f.start(&b, "a", "feat-a");
    let manifest = std::fs::read_to_string(b.join("Cargo.toml")).unwrap();
    assert!(
        manifest.contains(&format!("[patch.\"{}\"]", f.url("a"))),
        "{manifest}"
    );
    assert!(
        manifest.contains(&format!("rev = \"{a_main}\"")),
        "upstream pin kept: {manifest}"
    );
    write(
        &b.join("src/lib.rs"),
        "pub fn value() -> u32 { a::value() + a::extra() }\n",
    );
    commit_all(&b, "use extra");
    git(&b, &["push", "-q", "-u", "origin", "dgfd/feat-a"]);

    // Upstream breaks A's API. If the temporary path patch did not override
    // the manifest's `[patch]`, B would build against the pushed fork and
    // pass; it must fail against A's rebased local clone.
    f.land_upstream("a", &[("src/value.rs", "pub fn value2() -> u32 { 1 }\n")]);
    let Outcome::Stopped { project, reason } = f
        .dogfood
        .update(&b, UpdateOptions::default(), &mut Quiet)
        .unwrap()
    else {
        panic!("expected a stop")
    };
    assert_eq!(project, "b");
    assert!(
        matches!(reason, StopReason::CheckFailed { .. }),
        "{reason:?}"
    );

    // Fix B and continue, from A's directory: the journal is found anyway.
    write(
        &b.join("src/lib.rs"),
        "pub fn value() -> u32 { a::value2() + a::extra() }\n",
    );
    let Outcome::Finished { published } = f.dogfood.resume(&a, &mut Quiet).unwrap() else {
        panic!("continue stopped")
    };
    // A went to the fork only.
    assert_eq!(git(&fork, &["rev-parse", "feat-a"]), published[0].1);
    let on_upstream = Command::new("git")
        .arg("-C")
        .arg(f.remotes.join("a.git"))
        .args(["rev-parse", "--verify", "-q", "feat-a"])
        .output()
        .unwrap();
    assert!(!on_upstream.status.success(), "feat-a was pushed upstream");
    // B's patch moved to A's new commit; its upstream pin did not.
    let manifest = std::fs::read_to_string(b.join("Cargo.toml")).unwrap();
    assert!(
        manifest.contains(&format!(
            "git = \"{fork_url}\", rev = \"{}\"",
            published[0].1
        )),
        "{manifest}"
    );
    assert!(
        manifest.contains(&format!("rev = \"{a_main}\"")),
        "{manifest}"
    );
}

/// Land a change on `name`'s main that adds a path dependency at the top
/// of its manifest and commits a lock for it. A branch that also added a
/// lock then conflicts in `Cargo.lock` (both added it) and nowhere else.
fn land_lock_change(f: &Fixture, name: &str) {
    let scratch = f
        .work
        .parent()
        .unwrap()
        .join(format!("scratch-{name}-lock"));
    let out = Command::new("git")
        .args(["clone", "-q", &f.url(name)])
        .arg(&scratch)
        .output()
        .unwrap();
    assert!(out.status.success());
    for (k, v) in [
        ("user.name", "Upstream"),
        ("user.email", "upstream@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&scratch, &["config", k, v]);
    }
    let manifest = std::fs::read_to_string(scratch.join("Cargo.toml")).unwrap();
    write(
        &scratch.join("Cargo.toml"),
        &format!("[dev-dependencies]\nhelper = {{ path = \"helper\" }}\n\n{manifest}"),
    );
    write(
        &scratch.join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(&scratch.join("helper/src/lib.rs"), "");
    f.generate_lockfile(&scratch);
    commit_all(&scratch, "add a helper");
    git(&scratch, &["push", "-q", "origin", "main"]);
}

impl Fixture {
    fn generate_lockfile(&self, dir: &Path) {
        let out = Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(dir)
            .envs(&self.dogfood.config.cargo.env)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn resolved_lock_of(events: &[dogfood::Event], name: &str) -> bool {
    events.iter().any(|e| {
        matches!(
            e,
            dogfood::Event::LockfileResolved { project, path }
                if project == name && path == Path::new("Cargo.lock")
        )
    })
}

#[test]
fn lock_conflicts_are_resolved_while_rebasing() {
    let f = Fixture::chain();
    land_lock_change(&f, "b");

    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .update(&f.repo("c"), UpdateOptions::default(), &mut |e| {
            events.push(e);
        })
        .unwrap();
    let Outcome::Finished { published } = outcome else {
        panic!("update stopped: {outcome:?}")
    };
    assert!(resolved_lock_of(&events, "b"), "{events:?}");
    let b = f.repo("b");
    assert_eq!(
        git(&b, &["rev-list", "--merges", "--count", "main..HEAD"]),
        "0"
    );
    let lock = std::fs::read_to_string(b.join("Cargo.lock")).unwrap();
    assert!(!lock.contains("<<<<<<<"), "{lock}");
    assert!(lock.contains("name = \"helper\""), "{lock}");
    let published: BTreeMap<_, _> = published.into_iter().collect();
    assert!(lock.contains(&published["a"]), "{lock}");
    assert_eq!(git(&b, &["status", "--porcelain"]), "");
}

#[test]
fn lock_conflicts_stop_the_update_when_resolving_is_off() {
    let mut f = Fixture::chain();
    f.dogfood.config.resolve_lockfiles = false;
    land_lock_change(&f, "b");

    let Outcome::Stopped { project, reason } = f.update() else {
        panic!("update finished")
    };
    assert_eq!(project, "b");
    assert_eq!(
        reason,
        StopReason::Conflict {
            files: vec![PathBuf::from("Cargo.lock")]
        }
    );
}

#[test]
fn continue_resolves_lock_conflicts_left_from_before() {
    let mut f = Fixture::chain();
    f.dogfood.config.resolve_lockfiles = false;
    land_lock_change(&f, "b");
    assert!(matches!(f.update(), Outcome::Stopped { .. }));

    f.dogfood.config.resolve_lockfiles = true;
    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .resume(&f.repo("c"), &mut |e| events.push(e))
        .unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
    assert!(resolved_lock_of(&events, "b"), "{events:?}");
    let lock = std::fs::read_to_string(f.repo("b").join("Cargo.lock")).unwrap();
    assert!(lock.contains("name = \"helper\""), "{lock}");
}

#[test]
fn lock_conflicts_are_resolved_while_merging() {
    let f = Fixture::chain();
    // A collaborator adds a lock on feat-a, so `a` is merged, not rebased.
    let scratch = f.work.parent().unwrap().join("collab");
    let out = Command::new("git")
        .args(["clone", "-q", "-b", "feat-a", &f.url("a")])
        .arg(&scratch)
        .output()
        .unwrap();
    assert!(out.status.success());
    for (k, v) in [
        ("user.name", "Collab"),
        ("user.email", "collab@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&scratch, &["config", k, v]);
    }
    f.generate_lockfile(&scratch);
    commit_all(&scratch, "collab lock");
    git(&scratch, &["push", "-q", "origin", "feat-a"]);
    git(&f.repo("a"), &["pull", "-q", "--ff-only"]);
    land_lock_change(&f, "a");

    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .update(&f.repo("c"), UpdateOptions::default(), &mut |e| {
            events.push(e);
        })
        .unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
    assert!(resolved_lock_of(&events, "a"), "{events:?}");
    let a = f.repo("a");
    let merge = git(&a, &["log", "-1", "--merges", "--format=%B", "feat-a"]);
    assert!(
        merge.starts_with("Merge ") && merge.contains("into feat-a"),
        "{merge}"
    );
    assert!(!merge.contains('#'), "{merge}");
    let lock = std::fs::read_to_string(a.join("Cargo.lock")).unwrap();
    assert!(lock.contains("name = \"helper\""), "{lock}");
}

/// Stop `a`'s rebase on a conflict in `src/lib.rs`, resolve and stage it,
/// and continue: the update finishes the rebase itself.
fn continue_finishes_a_rebase_left_on_a_code_conflict(resolve_lockfiles: bool) {
    let mut f = Fixture::chain();
    f.dogfood.config.resolve_lockfiles = resolve_lockfiles;
    f.dogfood.config.soft_rebase = false;
    let upstream = f.land_upstream(
        "a",
        &[(
            "src/lib.rs",
            "mod value;\npub use value::value as value2;\n",
        )],
    );
    let Outcome::Stopped { project, reason } = f.update() else {
        panic!("expected a stop")
    };
    assert_eq!(project, "a");
    assert_eq!(
        reason,
        StopReason::Conflict {
            files: vec![PathBuf::from("src/lib.rs")]
        }
    );

    let a = f.repo("a");
    write(
        &a.join("src/lib.rs"),
        "mod value;\npub use value::*;\npub use value::value as value2;\n\
         mod extra;\npub use extra::extra;\n",
    );
    git(&a, &["add", "src/lib.rs"]);
    let outcome = f.dogfood.resume(&f.repo("c"), &mut Quiet).unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
    assert_eq!(git(&a, &["status", "--porcelain"]), "");
    assert_eq!(git(&a, &["branch", "--show-current"]), "feat-a");
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&a)
            .args(["merge-base", "--is-ancestor", &upstream, "HEAD"])
            .status()
            .unwrap()
            .success()
    );
    assert!(f.dogfood.journal(&f.repo("c")).unwrap().is_none());
}

#[test]
fn continue_finishes_a_rebase_stopped_on_a_code_conflict() {
    continue_finishes_a_rebase_left_on_a_code_conflict(true);
}

#[test]
fn continue_finishes_a_rebase_stopped_on_a_code_conflict_when_resolving_is_off() {
    continue_finishes_a_rebase_left_on_a_code_conflict(false);
}

#[test]
fn continue_without_pushing_pauses_before_publishing() {
    let f = Fixture::chain();
    f.land_upstream("a", &[("src/value.rs", "pub fn value2() -> u32 { 1 }\n")]);
    assert!(matches!(f.update(), Outcome::Stopped { .. }));
    write(
        &f.repo("b").join("src/lib.rs"),
        "pub fn value() -> u32 { a::value2() + a::extra() }\n",
    );
    let pushed = f.remote_branch("a", "feat-a");
    let b_manifest = std::fs::read_to_string(f.repo("b").join("Cargo.toml")).unwrap();
    let no_push = ResumeOptions { push: false };

    // Twice: a pause continued without pushing pauses again.
    for _ in 0..2 {
        let outcome = f
            .dogfood
            .resume_with(&f.repo("c"), no_push, &mut Quiet)
            .unwrap();
        let Outcome::Stopped { reason, .. } = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(reason, StopReason::Paused);
        // Nothing pushed, and so nothing repinned.
        assert_eq!(f.remote_branch("a", "feat-a"), pushed);
        assert_eq!(
            std::fs::read_to_string(f.repo("b").join("Cargo.toml")).unwrap(),
            b_manifest
        );
        assert!(f.dogfood.journal(&f.repo("c")).unwrap().is_some());
    }

    let outcome = f.dogfood.resume(&f.repo("c"), &mut Quiet).unwrap();
    let Outcome::Finished { published } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(f.remote_branch("a", "feat-a"), published[0].1);
}

#[test]
fn continue_without_pushing_is_refused_once_a_project_is_pushed() {
    let f = Fixture::chain();
    let dir = f.work.parent().unwrap();
    let b = f.repo("b");
    use_gpg(&b, &fake_gpg(dir, false));
    f.land_upstream("a", &[("README", "upstream docs\n")]);

    let Outcome::Stopped { project, reason } = f.update() else {
        panic!("expected a stop")
    };
    assert_eq!(project, "b");
    assert!(
        matches!(reason, StopReason::SigningFailed { .. }),
        "{reason:?}"
    );

    let err = f
        .dogfood
        .resume_with(&f.repo("c"), ResumeOptions { push: false }, &mut Quiet)
        .unwrap_err()
        .to_string();
    assert!(err.contains("(a pushed)"), "{err}");

    use_gpg(&b, &fake_gpg(dir, true));
    let outcome = f.dogfood.resume(&f.repo("c"), &mut Quiet).unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
}

/// `a`'s branch reformats `src/value.rs` (and changes `src/extra.rs`),
/// while upstream changes `src/value.rs` for real: the rebase conflicts in
/// `src/value.rs`. Returns upstream's `src/value.rs`.
fn reformat_against_a_real_change(f: &Fixture) -> &'static str {
    let a = f.repo("a");
    write(
        &a.join("src/value.rs"),
        "pub fn value() -> u32 {\n    1\n}\n",
    );
    write(&a.join("src/extra.rs"), "pub fn extra() -> u32 { 41 }\n");
    commit_all(&a, "reformat value, tune extra");
    git(&a, &["push", "-q", "origin", "feat-a"]);
    let upstream = "pub fn value() -> u32 { 2 - 1 }\n";
    f.land_upstream("a", &[("src/value.rs", upstream)]);
    upstream
}

#[test]
fn a_side_that_only_reformatted_gives_way() {
    let f = Fixture::chain();
    let upstream = reformat_against_a_real_change(&f);

    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .update(&f.repo("c"), UpdateOptions::default(), &mut |e| {
            events.push(e);
        })
        .unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
    assert!(
        events.iter().any(|e| matches!(
            e,
            dogfood::Event::FormattingResolved { project, path, took }
                if project == "a"
                    && path == Path::new("src/value.rs")
                    && *took == dogfood::fmtmerge::Side::Ours
        )),
        "{events:?}"
    );
    let a = f.repo("a");
    assert_eq!(
        std::fs::read_to_string(a.join("src/value.rs")).unwrap(),
        upstream
    );
    assert_eq!(
        std::fs::read_to_string(a.join("src/extra.rs")).unwrap(),
        "pub fn extra() -> u32 { 41 }\n"
    );
    assert_eq!(git(&a, &["status", "--porcelain"]), "");
}

#[test]
fn a_reformatting_conflict_stops_the_update_when_resolving_is_off() {
    let mut f = Fixture::chain();
    f.dogfood.config.resolve_formatting = false;
    reformat_against_a_real_change(&f);

    let Outcome::Stopped { project, reason } = f.update() else {
        panic!("update finished")
    };
    assert_eq!(project, "a");
    assert_eq!(
        reason,
        StopReason::Conflict {
            files: vec![PathBuf::from("src/value.rs")]
        }
    );
}

impl Fixture {
    /// Rebuild the session with an edited config (the cargo runner takes
    /// its settings when the session is made).
    fn reconfigure(&mut self, edit: impl FnOnce(&mut Config)) {
        let mut config = self.dogfood.config.clone();
        edit(&mut config);
        self.dogfood = Dogfood::new(config, self.dogfood.paths.clone()).unwrap();
    }
}

/// Give `c` two more cargo workspaces: `extra`, which builds on `c` by path
/// (as a validation workspace builds on its library's), and `tools`, which
/// depends on nothing in the chain. Each has a lock of its own.
fn add_other_workspaces(f: &Fixture) {
    let c = f.repo("c");
    write(
        &c.join("extra/Cargo.toml"),
        "[workspace]\n\n[package]\nname = \"c-extra\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\nc = { path = \"..\" }\n",
    );
    write(
        &c.join("extra/src/lib.rs"),
        "pub fn value() -> u32 { c::value() + 1 }\n",
    );
    write(
        &c.join("tools/Cargo.toml"),
        "[workspace]\n\n[package]\nname = \"c-tools\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(&c.join("tools/src/lib.rs"), "");
    f.generate_lockfile(&c.join("extra"));
    f.generate_lockfile(&c.join("tools"));
    commit_all(&c, "other workspaces");
    git(&c, &["push", "-q", "origin", "dgfd/feat-a"]);
}

fn checked_workspaces(events: &[dogfood::Event]) -> Vec<PathBuf> {
    events
        .iter()
        .filter_map(|e| match e {
            dogfood::Event::Checking {
                workspace: Some(w), ..
            } => Some(w.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn other_workspaces_are_checked_and_relocked() {
    let f = Fixture::chain();
    add_other_workspaces(&f);
    f.land_upstream("a", &[("README", "upstream docs\n")]);

    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .update(&f.repo("c"), UpdateOptions::default(), &mut |e| {
            events.push(e);
        })
        .unwrap();
    let Outcome::Finished { published } = outcome else {
        panic!("update stopped: {outcome:?}")
    };
    let published: BTreeMap<_, _> = published.into_iter().collect();
    // Against the local clones, then unpatched; `tools` reaches nothing in
    // the chain.
    assert_eq!(
        checked_workspaces(&events),
        [PathBuf::from("extra"), PathBuf::from("extra")],
        "{events:?}"
    );

    let c = f.repo("c");
    let lock = std::fs::read_to_string(c.join("extra/Cargo.lock")).unwrap();
    assert!(lock.contains(&published["a"]), "{lock}");
    assert!(lock.contains(&published["b"]), "{lock}");
    let files = git(&c, &["show", "--name-only", "--format=", "HEAD"]);
    assert!(files.contains("extra/Cargo.lock"), "{files}");
    assert!(!files.contains("tools/"), "{files}");
    assert_eq!(git(&c, &["status", "--porcelain"]), "");
}

#[test]
fn skipped_workspaces_are_left_alone() {
    let mut f = Fixture::chain();
    add_other_workspaces(&f);
    f.reconfigure(|config| {
        config
            .projects
            .entry("c".into())
            .or_default()
            .workspaces
            .insert(
                PathBuf::from("extra"),
                dogfood::config::WorkspaceConfig {
                    skip: true,
                    ..Default::default()
                },
            );
    });
    f.land_upstream("a", &[("README", "upstream docs\n")]);
    let before = std::fs::read_to_string(f.repo("c").join("extra/Cargo.lock")).unwrap();

    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .update(&f.repo("c"), UpdateOptions::default(), &mut |e| {
            events.push(e);
        })
        .unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
    assert!(checked_workspaces(&events).is_empty(), "{events:?}");
    assert_eq!(
        std::fs::read_to_string(f.repo("c").join("extra/Cargo.lock")).unwrap(),
        before
    );
}

#[test]
fn a_workspace_that_doesnt_resolve_stops_the_update_until_skipped() {
    let mut f = Fixture::chain();
    let c = f.repo("c");
    write(
        &c.join("broken/Cargo.toml"),
        "[workspace]\n\n[package]\nname = \"c-broken\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\nnowhere = { path = \"nowhere\" }\n",
    );
    write(&c.join("broken/src/lib.rs"), "");
    commit_all(&c, "a broken workspace");
    git(&c, &["push", "-q", "origin", "dgfd/feat-a"]);
    f.land_upstream("a", &[("README", "upstream docs\n")]);

    // Loading the project still works.
    assert!(f.dogfood.status(&c, dogfood::Strategy::Auto).is_ok());

    let Outcome::Stopped { project, reason } = f.update() else {
        panic!("update finished")
    };
    assert_eq!(project, "c");
    let StopReason::CheckFailed { diagnostics } = reason else {
        panic!("{reason:?}")
    };
    assert!(
        diagnostics.contains("the workspace broken doesn't resolve")
            && diagnostics.contains("[projects.c.workspaces.\"broken\"]"),
        "{diagnostics}"
    );

    f.reconfigure(|config| {
        config
            .projects
            .entry("c".into())
            .or_default()
            .workspaces
            .insert(
                PathBuf::from("broken"),
                dogfood::config::WorkspaceConfig {
                    skip: true,
                    ..Default::default()
                },
            );
    });
    let outcome = f.dogfood.resume(&c, &mut Quiet).unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
}

/// Replace `from` with `to` in the file at `path`, which must contain it.
fn edit(path: &Path, from: &str, to: &str) {
    let text = std::fs::read_to_string(path).unwrap();
    assert!(
        text.contains(from),
        "{} lacks {from:?}:\n{text}",
        path.display()
    );
    write(path, &text.replacen(from, to, 1));
}

/// On `a`'s feature branch, bump `a` to 0.2.0 and add `bumped()`, which
/// only the new version has.
fn bump_a(f: &Fixture) {
    let a = f.repo("a");
    edit(
        &a.join("Cargo.toml"),
        "version = \"0.1.0\"",
        "version = \"0.2.0\"",
    );
    write(
        &a.join("src/extra.rs"),
        "pub fn extra() -> u32 { 40 }\npub fn bumped() -> u32 { 2 }\n",
    );
    edit(
        &a.join("src/lib.rs"),
        "pub use extra::extra;",
        "pub use extra::{bumped, extra};",
    );
    commit_all(&a, "release 0.2.0");
}

#[test]
fn a_parent_version_bump_is_checked_against_the_local_parent() {
    let f = Fixture::chain();
    bump_a(&f);
    // B (and through it C) uses what only the new A has. Their locks still
    // pin A 0.1.0 from git, so the path patch to A 0.2.0 goes unused unless
    // the lock is relocked first, and the check builds the old A.
    let b = f.repo("b");
    write(
        &b.join("src/lib.rs"),
        "pub fn value() -> u32 { a::value() + a::extra() + a::bumped() }\n",
    );
    commit_all(&b, "use bumped");

    let outcome = f.update();
    let Outcome::Finished { published } = outcome else {
        panic!("{outcome:?}")
    };
    let a_rev = &published[0].1;
    for name in ["b", "c"] {
        let lock = std::fs::read_to_string(f.repo(name).join("Cargo.lock")).unwrap();
        assert!(
            lock.contains("name = \"a\"\nversion = \"0.2.0\"") && lock.contains(a_rev.as_str()),
            "{name}: {lock}"
        );
        assert_eq!(git(&f.repo(name), &["status", "--porcelain"]), "");
    }
}

#[test]
fn a_patch_that_cant_apply_stops_the_update_naming_both_versions() {
    let f = Fixture::chain();
    // B can only take A 0.1.x; A's branch moves to 0.2.0.
    let b = f.repo("b");
    edit(
        &b.join("Cargo.toml"),
        "a = { git",
        "a = { version = \"0.1\", git",
    );
    commit_all(&b, "require a 0.1");
    bump_a(&f);
    let pushed = f.remote_branch("a", "feat-a");

    let Outcome::Stopped { project, reason } = f.update() else {
        panic!("update finished")
    };
    assert_eq!(project, "b");
    let StopReason::Failed { message } = reason else {
        panic!("expected a failure, not a build failure: {reason:?}")
    };
    assert!(
        message.contains("`a`") && message.contains("0.1.0") && message.contains("0.2.0"),
        "{message}"
    );
    // Stopped while checking: nothing was published.
    assert_eq!(f.remote_branch("a", "feat-a"), pushed);
    assert_eq!(git(&b, &["status", "--porcelain"]), "");
}

impl Fixture {
    /// Resolve crates.io from a local directory instead (offline), holding
    /// what [`vendor`](Self::vendor) puts there.
    fn use_vendored(&self) {
        let root = self.work.parent().unwrap();
        write(
            &root.join("cargo-home/config.toml"),
            &format!(
                "[source.crates-io]\nreplace-with = \"stand-in\"\n\n\
                 [source.stand-in]\ndirectory = \"{}\"\n",
                root.join("vendor").display()
            ),
        );
    }

    /// Publish `name` `version` to the stand-in for crates.io.
    fn vendor(&self, name: &str, version: &str) {
        let dir = self
            .work
            .parent()
            .unwrap()
            .join(format!("vendor/{name}-{version}"));
        write(
            &dir.join("Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2024\"\n"),
        );
        write(&dir.join("src/lib.rs"), "");
        write(
            &dir.join(".cargo-checksum.json"),
            "{\"files\":{},\"package\":null}",
        );
    }
}

#[test]
fn a_shared_dependency_the_lock_holds_too_old_is_updated() {
    let f = Fixture::chain();
    f.use_vendored();
    f.vendor("shared", "1.0.0");
    // C locks `shared` 1.0.0 for itself.
    let c = f.repo("c");
    edit(
        &c.join("Cargo.toml"),
        "[dependencies]\n",
        "[dependencies]\nshared = \"1\"\n",
    );
    f.generate_lockfile(&c);
    commit_all(&c, "use shared");
    // A's branch now needs a newer `shared` than C's lock holds.
    f.vendor("shared", "1.1.0");
    let a = f.repo("a");
    edit(
        &a.join("Cargo.toml"),
        "[dependencies]\n",
        "[dependencies]\nshared = \"1.1\"\n",
    );
    commit_all(&a, "need shared 1.1");

    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .update(&c, UpdateOptions::default(), &mut |e| events.push(e))
        .unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
    let lock = std::fs::read_to_string(c.join("Cargo.lock")).unwrap();
    assert!(
        lock.contains("name = \"shared\"\nversion = \"1.1.0\""),
        "{lock}"
    );
    assert!(!lock.contains("version = \"1.0.0\""), "{lock}");
    let files = git(&c, &["show", "--name-only", "--format=", "HEAD"]);
    assert!(files.contains("Cargo.lock"), "{files}");
    // The update to the committed lock was reported.
    assert!(
        events.iter().any(|e| matches!(
            e,
            dogfood::Event::LockUpdated { project, workspace: None, packages, kept: true }
                if project == "c" && packages == &["shared@1.0.0".to_owned()]
        )),
        "{events:?}"
    );
}

/// Give `a`'s branch two more commits that each change `value`, which
/// upstream changes too: a rebase would stop at both.
fn conflict_twice(f: &Fixture) -> PathBuf {
    let a = f.repo("a");
    for (n, message) in [(10, "ten"), (20, "twenty")] {
        write(
            &a.join("src/value.rs"),
            &format!("pub fn value() -> u32 {{ {n} }}\n"),
        );
        commit_all(&a, message);
    }
    git(&a, &["push", "-q", "origin", "feat-a"]);
    f.land_upstream(
        "a",
        &[("src/value.rs", "pub fn value() -> u32 { 1 + 1 }\n")],
    );
    a
}

fn resolve_value(a: &Path) {
    write(
        &a.join("src/value.rs"),
        "pub fn value() -> u32 { 20 + 1 }\n",
    );
    git(a, &["add", "src/value.rs"]);
}

fn subjects(repo: &Path) -> String {
    git(repo, &["log", "--reverse", "--format=%s", "main..HEAD"])
}

#[test]
fn a_rebase_that_conflicts_becomes_one_merge_then_replays() {
    let f = Fixture::chain();
    let a = conflict_twice(&f);
    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .update(&f.repo("c"), UpdateOptions::default(), &mut |e| {
            events.push(e);
        })
        .unwrap();
    assert_eq!(
        outcome,
        Outcome::Stopped {
            project: "a".into(),
            reason: StopReason::Conflict {
                files: vec![PathBuf::from("src/value.rs")]
            }
        }
    );
    assert!(a.join(".git/MERGE_HEAD").exists());

    resolve_value(&a);
    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .resume(&f.repo("c"), &mut |e| events.push(e))
        .unwrap();
    let Outcome::Finished { published } = outcome else {
        panic!("stopped again: {outcome:?}")
    };
    // One stop, and every commit is still there, with its own changes.
    assert_eq!(subjects(&a), "add extra\nten\ntwenty");
    assert_eq!(
        git(&a, &["show", "HEAD~1:src/value.rs"]),
        "pub fn value() -> u32 { 10 }"
    );
    assert_eq!(
        git(&a, &["show", "HEAD:src/value.rs"]),
        "pub fn value() -> u32 { 20 + 1 }"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            dogfood::Event::Rebuilt { project, squashed: false, result }
                if project == "a" && result.commits.len() == 3
        )),
        "{events:?}"
    );
    // It had been pushed, so this took a force push.
    assert_eq!(f.remote_branch("a", "feat-a"), published[0].1);
    assert_eq!(git(&a, &["status", "--porcelain"]), "");
}

#[test]
fn a_soft_merge_committed_by_hand_is_replayed() {
    let f = Fixture::chain();
    let a = conflict_twice(&f);
    assert!(matches!(f.update(), Outcome::Stopped { .. }));
    resolve_value(&a);
    git(&a, &["commit", "-q", "--no-edit"]);
    let outcome = f.dogfood.resume(&f.repo("c"), &mut Quiet).unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
    assert_eq!(subjects(&a), "add extra\nten\ntwenty");
}

#[test]
fn aborting_a_soft_rebase_restores_the_branch() {
    let f = Fixture::chain();
    let a = conflict_twice(&f);
    let before = f.head("a");
    assert!(matches!(f.update(), Outcome::Stopped { .. }));
    f.dogfood.abort(&f.repo("c"), false).unwrap();
    assert_eq!(f.head("a"), before);
    assert_eq!(git(&a, &["status", "--porcelain"]), "");
}

#[test]
fn squash_makes_one_projects_branch_a_single_commit() {
    let f = Fixture::chain();
    let a = conflict_twice(&f);
    let b_commits = subjects(&f.repo("b"));
    let options = UpdateOptions {
        squash: vec!["a".into()],
        ..UpdateOptions::default()
    };
    let outcome = f.dogfood.update(&f.repo("c"), options, &mut Quiet).unwrap();
    assert!(matches!(outcome, Outcome::Stopped { .. }), "{outcome:?}");
    resolve_value(&a);
    let outcome = f.dogfood.resume(&f.repo("c"), &mut Quiet).unwrap();
    let Outcome::Finished { published } = outcome else {
        panic!("stopped again: {outcome:?}")
    };
    assert_eq!(subjects(&a), "add extra");
    assert_eq!(
        git(&a, &["log", "-1", "--format=%B"]),
        "add extra\n\nten\n\ntwenty"
    );
    assert_eq!(f.remote_branch("a", "feat-a"), published[0].1);
    assert!(subjects(&f.repo("b")).starts_with(&b_commits));
}

#[test]
fn squash_works_on_a_branch_that_is_up_to_date() {
    let f = Fixture::chain();
    let b = f.repo("b");
    assert!(subjects(&b).lines().count() > 1);
    let options = UpdateOptions {
        squash: vec!["b".into()],
        push: false,
        ..UpdateOptions::default()
    };
    let outcome = f.dogfood.update(&f.repo("c"), options, &mut Quiet).unwrap();
    assert!(
        matches!(
            outcome,
            Outcome::Stopped {
                reason: StopReason::Paused,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(subjects(&b).lines().count(), 1);
}

#[test]
fn squash_refuses_unknown_projects_and_shared_branches() {
    let f = Fixture::chain();
    let squash = |name: &str| UpdateOptions {
        squash: vec![name.into()],
        ..UpdateOptions::default()
    };
    let e = f
        .dogfood
        .update(&f.repo("c"), squash("nope"), &mut Quiet)
        .unwrap_err();
    assert!(e.to_string().contains("a, b, c"), "{e}");
    assert!(f.dogfood.journal(&f.repo("c")).unwrap().is_none());

    // Someone else's commit, pushed.
    let a = f.repo("a");
    write(&a.join("NOTES"), "theirs\n");
    git(&a, &["add", "-A"]);
    git(
        &a,
        &["commit", "-q", "--author=X <x@example.com>", "-m", "theirs"],
    );
    git(&a, &["push", "-q", "origin", "feat-a"]);
    let before = f.head("a");
    let outcome = f
        .dogfood
        .update(&f.repo("c"), squash("a"), &mut Quiet)
        .unwrap();
    assert!(
        matches!(
            &outcome,
            Outcome::Stopped { reason: StopReason::Failed { message }, .. }
                if message.contains("someone else")
        ),
        "{outcome:?}"
    );
    assert_eq!(f.head("a"), before);
}

#[test]
fn a_branch_without_commits_leaves_mains_merges_alone() {
    let f = Fixture::chain();
    let a = f.repo("a");
    git(&a, &["switch", "-q", "main"]);
    git(&a, &["switch", "-q", "-c", "side"]);
    commit_all_new(&a, "SIDE");
    git(&a, &["switch", "-q", "main"]);
    git(&a, &["merge", "-q", "--no-ff", "--no-edit", "side"]);
    git(&a, &["push", "-q", "origin", "main"]);
    let main = f.head("a");
    git(&a, &["switch", "-q", "-c", "fresh", "main~1"]);
    let options = UpdateOptions {
        strategy: dogfood::Strategy::Soft,
        push: false,
        ..UpdateOptions::default()
    };
    f.dogfood.update(&a, options, &mut Quiet).unwrap();
    assert_eq!(f.head("a"), main);
}

fn commit_all_new(dir: &Path, file: &str) {
    write(&dir.join(file), "x\n");
    commit_all(dir, file);
}

#[test]
fn a_soft_merge_with_commits_on_top_is_kept_and_reported() {
    let f = Fixture::chain();
    let a = conflict_twice(&f);
    assert!(matches!(f.update(), Outcome::Stopped { .. }));
    resolve_value(&a);
    git(&a, &["commit", "-q", "--no-edit"]);
    commit_all_new(&a, "FIX");
    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .resume(&f.repo("c"), &mut |e| events.push(e))
        .unwrap();
    assert!(matches!(outcome, Outcome::Finished { .. }), "{outcome:?}");
    let kept = |e: &dogfood::Event| matches!(e, dogfood::Event::MergeKept { project, .. } if project == "a");
    assert!(events.iter().any(kept), "{events:?}");
    assert_eq!(
        git(&a, &["rev-list", "--merges", "--count", "main..HEAD"]),
        "1"
    );
}

/// A stand-in for cargo that, for `check`, writes a line and then waits for
/// `seen` to exist before it finishes; anything else goes to cargo.
fn cargo_waiting_for(dir: &Path, seen: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let program = dir.join("waiting-cargo");
    write(
        &program,
        &format!(
            "#!/bin/sh\n[ \"$1\" = check ] || exec cargo \"$@\"\necho first >&2\n\
             for _ in $(seq 100); do [ -e '{}' ] && exit 0; sleep 0.1; done\n\
             echo 'nobody saw the first line' >&2\nexit 1\n",
            seen.display()
        ),
    );
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    program
}

#[test]
fn progress_is_reported_as_it_happens() {
    use dogfood::Event;
    let mut f = Fixture::chain();
    let dir = tempfile::tempdir().unwrap();
    let seen = dir.path().join("seen");
    let program = cargo_waiting_for(dir.path(), &seen);
    f.reconfigure(|config| config.cargo.program = program.to_str().unwrap().into());

    let options = UpdateOptions {
        push: false,
        ..UpdateOptions::default()
    };
    let mut events = Vec::new();
    let outcome = f
        .dogfood
        .update(&f.repo("c"), options, &mut |e| {
            // Lets the check finish: it fails unless this line arrives while
            // it is still running.
            if matches!(&e, Event::CargoOutput { line, .. } if line == "first") {
                write(&seen, "");
            }
            events.push(e);
        })
        .unwrap();
    assert!(
        matches!(
            outcome,
            Outcome::Stopped {
                reason: StopReason::Paused,
                ..
            }
        ),
        "{outcome:?}"
    );
    // The leaf is announced before anything else, then the parents found in
    // it (`a` too: `c` resolves it through `b`), before the chain is known.
    let loading: Vec<_> = events
        .iter()
        .take_while(|e| !matches!(e, Event::Discovered { .. }))
        .collect();
    let load = |p: &str| Event::Loading { project: p.into() };
    assert_eq!(loading, [&load("c"), &load("a"), &load("b")]);
}
