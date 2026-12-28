# git-softrebase

Rebases a branch while resolving its conflicts only once.

`git rebase` can stop on the same file at every commit that touches it. A merge
stops once, but leaves a merge commit. `git softrebase` merges once, then replays
your commits onto main so they end at exactly the merged result.

## Install

```sh
cargo install --git https://github.com/skewballfox/dogfood git-softrebase
```

Needs git 2.45 or later.

## Use

```sh
git softrebase main             # merge, then replay the commits
git softrebase --continue       # after resolving conflicts and `git add`
git softrebase --squash main    # make one commit instead (-m to name it)
git softrebase HEAD^2           # replay a merge of main you already made
```

Use `git softrebase -h` for help; git looks for a man page with `--help`.

Like `git rebase`, this rewrites the branch, so one you've pushed needs a force
push. It prints the command that undoes it.

## What to expect

- The branch ends at exactly the merged tree, so what you tested still holds.
- Each commit keeps its message, author and own changes. Commits main already has
  are left out.
- If several commits touch a conflicted file, your resolution lands in the last
  of them. The earlier ones may not build alone, and are listed.
- Edits you made in the merge beyond its conflicts become a last commit, "Adapt
  to merged changes".
- Earlier merges of main into the branch are dissolved. If the branch merged
  anything else, the merge commit is kept, though `--squash` still works.

The [`softrebase`](../softrebase) library's docs explain how each commit is
rebuilt.
