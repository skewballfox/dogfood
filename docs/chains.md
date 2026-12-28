# How projects are found and pinned

## Finding parents

Starting from the project you run it in, `dgfd` matches each git dependency to a
local clone, then does the same for each parent it finds. A clone is used if you
linked it, or if it is in a search root and all of these hold:

- one of its remotes has the dependency's URL
- it is on a feature branch, not its main branch
- that branch contains the locked commit

Other git dependencies are left alone. `dgfd -v status` shows why each was
skipped. If several clones match, pick one:

```sh
dgfd link -p ../a
dgfd unlink -p ../a
```

`dgfd start` records the link for you.

## Starting a branch

```sh
dgfd start -p a -b feat-a              # creates dgfd/feat-a
dgfd start -p a -b feat-a my-branch    # or name it
```

This points the child's dependencies on A at your fork's `feat-a`. If the child
gets A from upstream or crates.io, `start` adds `[patch]` entries that point at
the fork and leaves the dependency itself unchanged.

## Which pins move

An update moves only the pins that name the URL a parent is published to (your
fork). An upstream pin that a `[patch]` overrides stays as it is; only the patch
moves.

## Which remote is pushed to

The first of these that applies:

1. the remote whose URL the children pin
2. `branch.<name>.pushRemote`
3. `branch.<name>.remote`
4. `fork-remote` from the [configuration](configuration.md)

The remote that main lives on is never used, unless it is the only one.

## Repositories with several workspaces

A repository can hold cargo workspaces besides the one at its root, such as a
validation or examples workspace. Any tracked `Cargo.toml` below the root with
its own `[workspace]` table counts. Cargo builds each separately, with its own
`Cargo.lock` and `[patch]` entries.

`dgfd` checks, repins and relocks each one that depends on a parent, and leaves
the others alone. If cargo can't resolve one, the update stops there, since it
might depend on a parent. Fix it, or
[skip it](configuration.md#other-workspaces).
