//! Network checks, run on demand: `cargo test -- --ignored`.

use std::process::Command;

#[test]
#[ignore = "needs network access"]
fn gix_fetches_over_https_without_the_git_cli() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    };
    git(&["init", "-q"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/octocat/Hello-World",
    ]);
    let repo = dogfood::git::Repo::open(dir.path()).unwrap();
    // With no `git` on PATH, only gix can have done the fetch.
    // SAFETY: this test runs alone (it is ignored by default and the only
    // test in this binary), so nothing else reads the environment meanwhile.
    unsafe { std::env::set_var("PATH", "") };
    repo.fetch("origin").unwrap();
    assert!(
        repo.rev_parse("refs/remotes/origin/master")
            .unwrap()
            .is_some()
    );
}
