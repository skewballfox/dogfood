# dogfood (`dgfd`)

Keep chained cross-repo Rust work in step. You change A; B builds on A's
fork branch; C builds on B's. `dgfd` finds that chain and updates it
parents first.

```sh
# in B: branch, repin A's deps to A's fork at feat-a, check, commit
dgfd start -p a -b feat-a            # branch name defaults to dgfd/feat-a
dgfd start -p a -b feat-a my-branch

dgfd status                          # the chain, ahead/behind, what update would do
dgfd update                          # integrate, check, then repin + commit + push
dgfd update --no-push                # stop once everything checks
dgfd update --squash a               # make a's branch one commit (its commits are save points)
dgfd update --pin-only               # leave branches as they are: check, repin, commit, push
dgfd update --continue               # after fixing the project it said to "start at"
dgfd update --continue --no-push     # ... but pause again before publishing
dgfd abort                           # reset every project to where it was
dgfd link -p ../a                    # pick a clone when several match
```

## What `update` does

1. **Integrate** (parents first): fetch; rebase the feature branch onto
   its main branch when that is safe (never pushed, or pushed only to your
   fork with only your commits), otherwise merge; then `cargo check` it
   with every ancestor patched to its local clone through
   `--config 'patch."<url>".<crate>.path=...'`. No file is touched by the
   patches, and `Cargo.lock` is restored after the check. If the rebase
   or merge stops on conflicts in `Cargo.lock`, they are resolved with
   [lockmerge](#lockmerge) and the rebase or merge carries on; it only
   stops for conflicts in other files (set `resolve-lockfiles = false` to
   always stop). A conflicted file that one side only reformatted (layout,
   comment wrapping) takes the other side whole, as [fmtmerge](#layout)
   decides from a tree-sitter parse of the three versions; set
   `resolve-formatting = false` to stop for those too. If a rebase still
   has conflicts, it starts over with [softrebase](#softrebase): one merge,
   so you resolve them once, whose commits are then replayed onto main.
   `--soft` always does that instead of rebasing, `--rebase` never does,
   and neither does `soft-rebase = false`.
2. **Publish** (parents first, only once every project checks): repin
   each child's git dependencies and `[patch]` entries on its ancestors to
   the commits they were pushed at, check it builds that way, commit
   `chore(deps): bump …` (with any fixes you made while stopped), and push.
   A rebased branch that had already been pushed is pushed with
   `--force-with-lease`.

`--squash <project>` (repeatable) makes that project's branch a single
commit on main. It's refused for a branch `update` would merge rather than
rebase, such as one with someone else's commits.

With `--pin-only`, step 1 skips the fetch and the rebase or merge: each
branch stays where it is and is only checked. Use it to move pins after a
parent's new commits, without pulling in main.

A failure stops the update with diagnostics and `start at <project>`. You
can run `dgfd update --continue` and `dgfd abort` from any project in the
chain. After a conflict, resolve the files and `git add` them; `--continue`
finishes the rebase or merge itself, settling `Cargo.lock` wherever a
later pick conflicts in it. Finishing it yourself works too.

`--no-push` stops before publishing, so nothing is repinned until it's
pushed: every child keeps resolving against what its parents last pushed.
`--continue --no-push` pauses there again. It's refused once a project has
been pushed, since the rest must then be repinned onto it; plain
`--continue` finishes publishing.

### Other workspaces

A repository can hold more than one cargo workspace: any `Cargo.toml`
below the root with a `[workspace]` table of its own is one (a validation
or examples workspace beside a library's, typically left out of the root's
with `exclude`). Cargo builds each on its own, with its own `Cargo.lock`
and `[patch]` entries, even where it depends on the root's crates by path.

`dgfd` finds every tracked one. One whose resolved dependencies reach a
parent is checked against the local clones while integrating, has its
manifests repinned while publishing, and is checked again unpatched there,
which relocks it; its lock goes into the project's commit. One that reaches
no parent is left alone. One `cargo metadata` can't resolve stops the
update at its project, since it may reach a parent; fix it, or set `skip`
for it.

Pins move only on the URL a parent is **published to** (its fork).
Upstream pins that a `[patch]` overrides, like burn's `tracel-ai/cubecl`
revs, are left alone. Only the patch moves. `start` uses the same form: if
the child gets the parent from upstream, it adds `[patch."<upstream>"]`
entries that point at the fork. It doesn't rewrite the dependency.

The publish remote is the remote whose URL the children pin. Failing that,
it's `branch.<b>.pushRemote`, then `branch.<b>.remote`, then `fork-remote`.
It is never the remote main lives on (`remote.pushDefault` often names
that), unless the repo has only one remote.

## Files (XDG)

- `$XDG_CONFIG_HOME/dogfood/config.toml`: configuration (all optional):
  ```toml
  search-roots = ["/home/me/Workspace"]   # default: ~/Workspace
  main-remotes = ["upstream", "origin"]  # where main lives, in order
  fork-remote = "origin"                 # fallback push remote
  branch-prefix = "dgfd/"
  strategy = "auto"                      # or "rebase" / "merge" / "soft"
  resolve-lockfiles = true               # settle Cargo.lock conflicts while integrating
  resolve-formatting = true              # settle conflicts one side only reformatted
  soft-rebase = true                     # rebase conflicts: merge once, then replay the commits
  [cargo]
  check-args = ["check", "--all-targets"]

  # Per project (keyed by directory name): replace check-args, add env.
  [projects.bunsen]
  check-args = ["check", "--all-targets", "--workspace", "--exclude", "bunsen-tool"]
  env = { PKG_CONFIG_PATH = "/path/to/stand-in" }

  # A project's other workspaces, by directory (see "Other workspaces").
  [projects.bunsen.workspaces."validation"]
  check-args = ["check", "--workspace"]  # replaces cargo.check-args for it
  [projects.bunsen.workspaces."crates/dev/burn_bug_repro/exit_race"]
  skip = true                            # never load, check, repin or relock it
  ```
- `$XDG_STATE_HOME/dogfood/registry.toml`: links between projects
  (written by `start` and `link`).
- `$XDG_STATE_HOME/dogfood/updates/*.json`: the journal of an update in
  progress.

## lockmerge

`Cargo.lock` conflicts are almost never real: the lock is generated from
the manifests. `cargo-lockmerge` resolves them in any repository, not just
in a dgfd chain.

```sh
cargo install cargo-lockmerge
cargo lockmerge install            # git merge driver for every repository
cargo lockmerge install --local    # ... or just this one (beats a repo's .gitattributes)
cargo lockmerge fix                # git stopped on conflicts: resolve the locks
cargo lockmerge fix --continue     # ... then continue the rebase/merge/cherry-pick
```

It does a three-way merge package by package. Registry and git packages
are keyed by name, version and source. Workspace members are keyed by
name, so a release that bumps every member's version still merges with a
branch that changed their dependencies. When both sides changed the same
package differently:

- **As the merge driver**, git hasn't written the merged manifests yet, so
  cargo can't help. The driver declines, and git leaves its usual markers.
- **`fix`** runs once git has stopped and the manifests are merged. Where
  both sides changed a package, it keeps "ours" and lets `cargo metadata`
  relock against the manifests. If cargo refuses that, `fix` relocks
  "ours" as it was. It never touches a lock whose workspace still has a
  conflicted `Cargo.toml`.

`fix` uses `$CARGO` (set when cargo runs it) or `cargo`, and the git
config you already have, so commits are signed when `commit.gpgsign` is
set. dgfd uses the same library in-process, but leaves the commits
unsigned until it publishes (see below).

## softrebase

A rebase can stop on the same file at every commit that touches it. A merge
stops once, but leaves a merge commit. `git softrebase` merges once, then
replays the branch's commits onto main, in any repository (git 2.45+).

```sh
cargo install git-softrebase
git softrebase main                # merge; if clean, replay the commits
git softrebase --continue          # ... after resolving conflicts and `git add`
git softrebase --squash main       # one commit instead (-m to name it)
git softrebase HEAD^2              # replay a merge of main you've already made
```

The branch ends at exactly the merged tree, so the work tree doesn't change
and what you tested still holds. Each commit keeps its message, author and
its own changes. Where a commit conflicts with main:

- If it's the same conflict you resolved in the merge, it takes your
  resolution.
- If a later commit changes the file again, your resolution only says how
  the file ends up. The commit uses its own lines where the two conflict and
  main's everywhere else, and the last commit to touch the file brings in
  the resolution. Such a commit may not build alone; they're listed.

Edits you made in the merge beyond its conflicts become a last commit,
"Adapt to merged changes". Commits main already has are left out. Earlier
merges of main into the branch are dissolved the same way; if it merged
anything else, the merge commit is kept (`--squash` still works).

Like `git rebase`, it rewrites the branch, so a pushed one needs a force
push. It prints the command that undoes it. Use `git softrebase -h` for
help: git looks for a man page with `--help`.

## Layout

- `crates/dogfood`: the library. All logic lives here (`Dogfood::start`,
  `update`, `resume`, `abort`, `status`).
- `crates/dgfd`: the binary. It handles the environment, flags and output.
- `crates/lockmerge`: the lock-file library: parse and write `Cargo.lock`
  exactly as cargo does, the three-way merge, and resolving a stopped
  rebase or merge (git CLI, `cargo metadata`). No clap, no gix.
- `crates/cargo-lockmerge`: its binary (`cargo lockmerge`).
- `crates/fmtmerge`: whether a side of a three-way merge changed a file
  only in formatting: each version as tree-sitter tokens, code exact,
  comments by their words. Languages are features (`lang-rust` by
  default), each a grammar crate from crates.io, so no submodules; they
  need a C compiler. No git.

- `crates/softrebase`: replaying a merged branch's commits, or squashing
  them (git CLI only).
- `crates/git-softrebase`: its binary (`git softrebase`).

Publish order: `lockmerge`, `fmtmerge` and `softrebase`, `dogfood`, then
`cargo-lockmerge`, `git-softrebase` and `dgfd`.

`cargo test` runs the end-to-end suite on throwaway repos.
`cargo test -- --ignored` also checks that gix can fetch over HTTPS without
the git CLI (this needs the network).

Git goes through gix first, then git2, then the git CLI, per operation (see
`crates/dogfood/src/git/mod.rs`). Push always uses the CLI.

History is always made unsigned. With `commit.gpgsign` set, a project's
new commits are signed in the publish phase, after its unpatched check and
just before its push: each one is re-created with `git commit-tree -S`, so
your `gpg.format`, `user.signingkey` and `gpg.program` apply, and only the
signature (and so the commit id) changes. Nothing is signed until every
project has passed its check against local clones, and nothing is signed
for an update you abort. Signing happens before children are repinned, so
they pin the signed commits; it never rewrites commits that were already
pushed. Projects are signed one at a time, parents first, so a long child
check can outlast your gpg-agent's cache. If signing fails (a locked key,
say), the update stops with the commits made but unsigned; unlock the key
and `dgfd update --continue`.
