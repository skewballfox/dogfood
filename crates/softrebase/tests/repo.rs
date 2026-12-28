//! Rebuilding branches in real repositories.

use std::path::PathBuf;
use std::process::Command;

use softrebase::{Error, Git, Merge, Rebuilt};

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

/// Twenty numbered lines, with `edits` made to some.
fn lines(edits: &[(usize, &str)]) -> String {
    (1..=20)
        .map(|n| {
            edits
                .iter()
                .find(|(at, _)| *at == n)
                .map_or_else(|| format!("{n}\n"), |(_, text)| format!("{text}\n"))
        })
        .collect()
}

impl Repo {
    /// A repository on branch `feat`, just made from `main`, holding `files`.
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = Self { _dir: dir, root };
        repo.git(&["init", "-q", "-b", "main"]);
        for (k, v) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            repo.git(&["config", k, v]);
        }
        repo.commit("base", files);
        repo.git(&["switch", "-q", "-c", "feat"]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
    }

    fn write(&self, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = self.root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    fn commit(&self, message: &str, files: &[(&str, &str)]) {
        self.write(files);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
    }

    /// Commit to main, and come back.
    fn land(&self, message: &str, files: &[(&str, &str)]) {
        self.git(&["switch", "-q", "main"]);
        self.commit(message, files);
        self.git(&["switch", "-q", "feat"]);
    }

    fn open(&self) -> Git {
        Git::open(&self.root).unwrap()
    }

    /// Merge main, resolving its conflicts as `resolution`.
    fn merge(&self, resolution: &[(&str, &str)]) {
        let git = self.open();
        if let Merge::Conflicts(_) = git.merge("main", None).unwrap() {
            self.write(resolution);
            self.git(&["add", "-A"]);
            assert_eq!(git.finish_merge().unwrap(), Merge::Merged);
        } else {
            assert!(resolution.is_empty(), "nothing conflicted");
        }
    }

    /// Replay, checking what always holds.
    fn replay(&self) -> Rebuilt {
        let tree = self.git(&["rev-parse", "HEAD^{tree}"]);
        let rebuilt = softrebase::replay(&self.open()).unwrap();
        assert_eq!(self.git(&["rev-parse", "HEAD^{tree}"]), tree);
        assert_eq!(self.git(&["rev-parse", "HEAD"]), rebuilt.head);
        assert_eq!(self.git(&["status", "--porcelain"]), "");
        assert_eq!(self.git(&["branch", "--show-current"]), "feat");
        assert_eq!(self.git(&["rev-list", "--merges", "main..HEAD"]), "");
        assert_eq!(self.git(&["merge-base", "main", "HEAD"]), rebuilt.onto);
        rebuilt
    }

    /// Each of the branch's commits, oldest first: `subject: files changed`.
    fn log(&self) -> Vec<String> {
        self.git(&["rev-list", "--reverse", "main..HEAD"])
            .lines()
            .map(|id| {
                let subject = self.git(&["log", "-1", "--format=%s", id]);
                let files =
                    self.git(&["diff", "--name-only", "--no-renames", &format!("{id}^"), id]);
                format!("{subject}: {}", files.replace('\n', " "))
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn show(&self, spec: &str) -> String {
        self.git(&["show", spec]) + "\n"
    }
}

#[test]
fn every_commit_keeps_its_own_changes() {
    let r = Repo::new(&[("a", &lines(&[])), ("b", &lines(&[])), ("c", &lines(&[]))]);
    r.commit("one", &[("a", &lines(&[(5, "a-feat")]))]);
    r.commit("two", &[("b", &lines(&[(5, "b-feat1")])), ("new", "x\n")]);
    r.commit("three", &[("c", &lines(&[(15, "c-feat")]))]);
    r.commit("four", &[("b", &lines(&[(5, "b-feat2")]))]);
    r.land(
        "main",
        &[
            ("a", &lines(&[(5, "a-main")])),
            ("b", &lines(&[(5, "b-main"), (18, "b-main-far")])),
        ],
    );
    let b = lines(&[(5, "b-both"), (18, "b-main-far")]);
    r.merge(&[("a", &lines(&[(5, "a-both")])), ("b", &b)]);

    let rebuilt = r.replay();
    assert_eq!(r.log(), ["one: a", "two: b new", "three: c", "four: b"]);
    // The only commit to touch `a` has its resolution.
    assert_eq!(r.show("HEAD~3:a"), lines(&[(5, "a-both")]));
    // `b` changes again later: its own line, and main's other change.
    let interim = lines(&[(5, "b-feat1"), (18, "b-main-far")]);
    assert_eq!(r.show("HEAD~2:b"), interim);
    assert_eq!(r.show("HEAD~1:b"), interim);
    assert_eq!(r.show("HEAD:b"), b);
    let listed: Vec<_> = rebuilt.commits.iter().map(|c| c.interim.len()).collect();
    assert_eq!(listed, [0, 1, 1, 0]);
    assert_eq!(rebuilt.dropped, Vec::<String>::new());
}

#[test]
fn authors_dates_and_messages_are_kept() {
    let r = Repo::new(&[("a", &lines(&[]))]);
    r.write(&[("a", &lines(&[(5, "feat")]))]);
    r.git(&[
        "commit",
        "-qa",
        "--author=Ann Example <ann@example.com>",
        "--date=2001-02-03T04:05:06+0700",
        "-m",
        "subject\n\nbody, with ünïcode\n\nTrailer: yes",
    ]);
    r.commit("empty on purpose", &[]);
    r.land("main", &[("a", &lines(&[(15, "main")]))]);
    let format = [
        "log",
        "--no-merges",
        "--format=%an|%ae|%ad|%B",
        "main..feat",
    ];
    let before = r.git(&format);
    r.merge(&[]);
    r.replay();
    assert_eq!(r.git(&format), before);
}

#[test]
fn a_file_renamed_on_main_takes_the_branchs_edits() {
    let r = Repo::new(&[("old", &lines(&[])), ("z", "z\n")]);
    r.commit("one", &[("old", &lines(&[(5, "feat1")]))]);
    r.commit("two", &[("z", "zz\n")]);
    r.commit("three", &[("old", &lines(&[(5, "feat2")]))]);
    r.git(&["switch", "-q", "main"]);
    r.git(&["mv", "old", "new"]);
    r.commit("rename", &[("new", &lines(&[(5, "main")]))]);
    r.git(&["switch", "-q", "feat"]);
    r.merge(&[("new", &lines(&[(5, "both")]))]);
    r.replay();
    assert_eq!(r.log(), ["one: new", "two: z", "three: new"]);
    assert_eq!(r.show("HEAD~2:new"), lines(&[(5, "feat1")]));
}

#[test]
fn a_file_deleted_on_main_and_edited_twice_here() {
    let r = Repo::new(&[("a", &lines(&[])), ("z", "z\n")]);
    r.commit("one", &[("a", &lines(&[(5, "feat1")]))]);
    r.commit("two", &[("a", &lines(&[(5, "feat2")]))]);
    r.git(&["switch", "-q", "main"]);
    r.git(&["rm", "-q", "a"]);
    r.commit("delete", &[]);
    r.git(&["switch", "-q", "feat"]);
    let git = r.open();
    assert!(matches!(
        git.merge("main", None).unwrap(),
        Merge::Conflicts(_)
    ));
    r.git(&["rm", "-q", "a"]);
    git.finish_merge().unwrap();
    r.replay();
    // The branch's edits come and go, as they did against main.
    assert_eq!(r.log(), ["one: a", "two: a"]);
}

#[test]
fn a_file_deleted_here_and_edited_on_main() {
    let r = Repo::new(&[("a", &lines(&[])), ("z", "z\n")]);
    r.git(&["rm", "-q", "a"]);
    r.commit("delete", &[]);
    r.commit("two", &[("z", "zz\n")]);
    r.land("main", &[("a", &lines(&[(5, "main")]))]);
    let git = r.open();
    git.merge("main", None).unwrap();
    r.git(&["rm", "-q", "a"]);
    git.finish_merge().unwrap();
    r.replay();
    assert_eq!(r.log(), ["delete: a", "two: z"]);
}

#[test]
fn both_sides_add_a_file() {
    let r = Repo::new(&[("z", "z\n")]);
    r.commit("one", &[("a", "feat1\n")]);
    r.commit("two", &[("a", "feat2\n")]);
    r.land("main", &[("a", "main\n")]);
    r.merge(&[("a", "both\n")]);
    r.replay();
    assert_eq!(r.log(), ["one: a", "two: a"]);
    assert_eq!(r.show("HEAD~1:a"), "feat1\n");
}

#[test]
fn binary_files_go_whole() {
    let r = Repo::new(&[("a", "\0base")]);
    r.commit("one", &[("a", "\0feat1")]);
    r.commit("two", &[("a", "\0feat2")]);
    r.land("main", &[("a", "\0main")]);
    r.merge(&[("a", "\0both")]);
    r.replay();
    assert_eq!(r.log(), ["one: a", "two: a"]);
    assert_eq!(r.show("HEAD~1:a"), "\0feat1\n");
}

#[test]
fn edits_beyond_the_conflicts_get_their_own_commit() {
    let r = Repo::new(&[("a", &lines(&[])), ("other", "1\n")]);
    r.commit("one", &[("a", &lines(&[(5, "feat")]))]);
    r.land("main", &[("a", &lines(&[(5, "main")]))]);
    r.merge(&[("a", &lines(&[(5, "both")])), ("other", "2\n")]);
    r.replay();
    assert_eq!(r.log(), ["one: a", "Adapt to merged changes: other"]);
}

#[test]
fn commits_main_already_has_are_dropped() {
    let r = Repo::new(&[("a", &lines(&[])), ("z", "z\n")]);
    let picked = lines(&[(5, "feat")]);
    r.commit("picked", &[("a", &picked)]);
    r.commit("two", &[("z", "zz\n")]);
    r.land("main", &[("a", &picked)]);
    r.merge(&[]);
    let rebuilt = r.replay();
    assert_eq!(rebuilt.dropped, ["picked"]);
    assert_eq!(r.log(), ["two: z"]);
}

#[test]
fn earlier_merges_of_main_are_dissolved() {
    let r = Repo::new(&[("a", &lines(&[])), ("b", &lines(&[])), ("other", "1\n")]);
    r.commit("one", &[("a", &lines(&[(5, "feat1")]))]);
    r.land("main 1", &[("a", &lines(&[(5, "main1")]))]);
    r.merge(&[("a", &lines(&[(5, "both1")])), ("other", "2\n")]);
    r.commit("two", &[("b", &lines(&[(5, "feat2")]))]);
    r.commit("three", &[("a", &lines(&[(5, "feat3")]))]);
    r.land(
        "main 2",
        &[
            ("a", &lines(&[(5, "main2")])),
            ("b", &lines(&[(5, "main2")])),
        ],
    );
    r.merge(&[
        ("a", &lines(&[(5, "both2")])),
        ("b", &lines(&[(5, "both2")])),
    ]);
    r.replay();
    assert_eq!(
        r.log(),
        [
            "one: a",
            "Adapt to merged changes: other",
            "two: b",
            "three: a"
        ]
    );
    // As resolved in the first merge, since the second conflicts again.
    assert_eq!(r.show("HEAD~3:a"), lines(&[(5, "both1")]));
}

#[test]
fn a_merge_of_another_branch_is_refused_and_kept() {
    let r = Repo::new(&[("a", &lines(&[])), ("z", "z\n")]);
    r.commit("one", &[("a", &lines(&[(5, "feat")]))]);
    r.git(&["switch", "-q", "-c", "side", "main"]);
    r.commit("side", &[("side", "s\n")]);
    r.git(&["switch", "-q", "feat"]);
    r.git(&["merge", "-q", "--no-edit", "side"]);
    r.land("main", &[("z", "zz\n")]);
    r.merge(&[]);
    let head = r.git(&["rev-parse", "HEAD"]);
    let e = softrebase::replay(&r.open()).unwrap_err();
    assert!(
        matches!(&e, Error::Unsupported(m) if m.contains("other than main")),
        "{e}"
    );
    assert_eq!(r.git(&["rev-parse", "HEAD"]), head);

    // Squashing doesn't mind.
    softrebase::squash(&r.open(), "main", None).unwrap();
    assert_eq!(r.git(&["rev-list", "--count", "main..HEAD"]), "1");
}

#[test]
fn a_file_colliding_with_a_directory_leaves_no_made_up_names() {
    let r = Repo::new(&[("z", "z\n")]);
    r.commit("one", &[("x", "file 1\n")]);
    r.commit("two", &[("x", "file 2\n")]);
    r.land("main", &[("x/inner", "dir\n")]);
    let git = r.open();
    assert!(matches!(
        git.merge("main", None).unwrap(),
        Merge::Conflicts(_)
    ));
    // Keep main's directory, and the file under a name of our own.
    for f in r.git(&["ls-files", "--unmerged"]).lines() {
        let path = f.split('\t').nth(1).unwrap();
        if r.root.join(path).exists() {
            r.git(&["rm", "-q", "--cached", path]);
            std::fs::remove_file(r.root.join(path)).unwrap();
        }
    }
    r.write(&[("y", "file 2\n")]);
    r.git(&["add", "-A"]);
    git.finish_merge().unwrap();
    let head = r.git(&["rev-parse", "HEAD"]);
    let e = softrebase::replay(&git).unwrap_err();
    assert!(
        matches!(&e, Error::Unsupported(m) if m.contains("collide at x ")),
        "{e}"
    );
    assert_eq!(r.git(&["rev-parse", "HEAD"]), head);
}

#[test]
fn uncommitted_work_is_untouched() {
    let r = Repo::new(&[("a", &lines(&[])), ("z", "z\n")]);
    r.commit("one", &[("a", &lines(&[(5, "feat")]))]);
    r.land("main", &[("a", &lines(&[(15, "main")]))]);
    r.merge(&[]);
    r.write(&[("z", "edited\n"), ("untracked", "u\n")]);
    let status = r.git(&["status", "--porcelain"]);
    softrebase::replay(&r.open()).unwrap();
    assert_eq!(r.git(&["status", "--porcelain"]), status);
    assert_eq!(r.git(&["log", "-1", "--format=%s"]), "one");
}

#[test]
fn squash_makes_one_commit_and_credits_everyone() {
    let r = Repo::new(&[("a", &lines(&[])), ("z", "z\n")]);
    r.commit("wip", &[("a", &lines(&[(5, "feat1")]))]);
    r.write(&[("a", &lines(&[(5, "feat2")]))]);
    r.git(&[
        "commit",
        "-qa",
        "--author=Ann <ann@example.com>",
        "-m",
        "wip 2",
    ]);
    r.land("main", &[("a", &lines(&[(5, "main")]))]);
    r.merge(&[("a", &lines(&[(5, "both")]))]);
    let tree = r.git(&["rev-parse", "HEAD^{tree}"]);

    softrebase::squash(&r.open(), "main", None).unwrap();
    assert_eq!(r.log(), ["wip: a"]);
    assert_eq!(r.git(&["rev-parse", "HEAD^{tree}"]), tree);
    assert_eq!(
        r.git(&["log", "-1", "--format=%an%n%B"]),
        "Test\nwip\n\nwip 2\n\nCo-authored-by: Ann <ann@example.com>"
    );

    // Again changes nothing, unless there is a message to give it.
    let head = r.git(&["rev-parse", "HEAD"]);
    assert_eq!(
        softrebase::squash(&r.open(), "main", None).unwrap().head,
        head
    );
    softrebase::squash(&r.open(), "main", Some("feature")).unwrap();
    assert_eq!(r.git(&["log", "-1", "--format=%B"]), "feature");
}

#[test]
fn squash_without_merging_stays_on_the_old_main() {
    let r = Repo::new(&[("a", &lines(&[]))]);
    r.commit("one", &[("a", &lines(&[(5, "x")]))]);
    r.commit("two", &[("a", &lines(&[(6, "y")]))]);
    r.land("main", &[("z", "z\n")]);
    let rebuilt = softrebase::squash(&r.open(), "main", Some("both")).unwrap();
    assert_eq!(rebuilt.onto, r.git(&["rev-parse", "main~1"]));
    assert_eq!(r.git(&["rev-list", "--count", "main..HEAD"]), "1");
    assert_eq!(r.git(&["status", "--porcelain"]), "");
}
