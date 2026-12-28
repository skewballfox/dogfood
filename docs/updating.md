# Updating a chain

Run `dgfd update` from the last project in the chain (the leaf). It works in two
phases, each going through the projects parents first.

```sh
dgfd update                       # integrate, check, then repin, commit and push
dgfd update --dry-run             # show what would happen
dgfd update --no-push             # stop once everything checks
dgfd update --pin-only            # leave branches where they are; check, repin, push
dgfd update --squash a            # make a's branch a single commit
dgfd update --continue            # carry on after a stop or a pause
dgfd abort                        # reset every project to where it was
```

## Phase 1: integrate

For each project, `dgfd`:

1. Fetches.
2. Brings the feature branch up to date with main. It rebases when that is safe:
   the branch was never pushed, or was pushed only to your fork and holds only
   your commits. Otherwise it merges.
3. Runs `cargo check` with every ancestor patched to its local clone. The patches
   are passed on cargo's command line, so no manifest changes, and `Cargo.lock`
   is restored afterwards.

While cargo runs, its latest line of output is shown at the bottom of the
terminal (not when stderr is redirected, or with `-v`).

### Choosing rebase or merge

| Option     | Effect                                                            |
|------------|-------------------------------------------------------------------|
| (none)     | Rebase when safe, else merge. A conflicting rebase becomes a soft one. |
| `--soft`   | Where it would rebase, [softrebase](../crates/git-softrebase/README.md): merge once, then replay the commits. |
| `--rebase` | Always rebase.                                                    |
| `--merge`  | Always merge.                                                     |

`--squash <project>` (repeatable) makes that project's branch one commit on main,
for branches whose commits are only save points. It is refused for a branch that
would be merged, such as one with someone else's commits.

## Phase 2: publish

This starts only once every project checks. For each project, `dgfd`:

1. Repins its git dependencies and `[patch]` entries on its ancestors to the
   commits they were just pushed at.
2. Checks that it builds that way, without local patches.
3. Commits `chore(deps): bump …`, including any fixes you made while stopped.
4. Signs the new commits, if `commit.gpgsign` is set.
5. Pushes. A rebased branch that was already pushed uses `--force-with-lease`.

## When it stops

A failure prints diagnostics and `start at <project>`. Fix that project, then run
`dgfd update --continue`, or `dgfd abort` to give up. Both work from any project
in the chain. `abort` can't undo a push that already happened; it lists those.

**Conflicts.** Resolve the files and `git add` them. `--continue` finishes the
rebase or merge for you; finishing it yourself works too. Some conflicts are
settled without stopping:

- `Cargo.lock`, using [lockmerge](../crates/cargo-lockmerge/README.md).
- A file that one side only reformatted (layout, comment wrapping). It takes the
  other side whole.
- A rebase that still conflicts starts over as a soft rebase, so you resolve each
  conflict once instead of at every commit.

Each can be [turned off](configuration.md).

**Signing.** If signing fails, for instance because your key is locked, the
commits are already made. Unlock the key and continue.

## Pausing before publishing

`--no-push` stops after phase 1. Nothing is repinned yet, so every child still
resolves against what its parents last pushed. `--continue` then publishes, and
`--continue --no-push` pauses again. That is refused once a project has been
pushed, since the rest must then be repinned onto it.

## Signed commits

Commits are made unsigned and signed in phase 2, just before each push, so
nothing is signed for an update you abort. Your `gpg.format`, `user.signingkey`
and `gpg.program` apply. Only the signature, and so the commit id, changes, and
commits that were already pushed are never rewritten by signing.

Projects are signed one at a time, so a long check can outlast your gpg-agent's
cache.
