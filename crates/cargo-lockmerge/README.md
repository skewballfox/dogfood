# cargo-lockmerge

Resolves `Cargo.lock` merge conflicts. The lock is generated from your
manifests, so its conflicts rarely need a person.

## Install

```sh
cargo install --git https://github.com/skewballfox/dogfood cargo-lockmerge
```

## Use

Let git merge lock files itself, through a merge driver:

```sh
cargo lockmerge install            # for every repository
cargo lockmerge install --local    # or just this one
```

Or resolve them when git has stopped on conflicts:

```sh
cargo lockmerge fix                # resolve and stage the locks
cargo lockmerge fix --continue     # then continue the rebase, merge or cherry-pick
```

`--local` also takes precedence over a repository's own `.gitattributes`.

## How it works

It merges the lock package by package. When both sides changed the same package
differently:

- **The merge driver** declines and git leaves its usual markers, since the
  merged manifests aren't written yet and cargo can't help. Run `fix`.
- **`fix`** keeps your side of that package and has cargo relock against the
  merged manifests. If cargo refuses, it relocks your side's whole lock instead.

`fix` leaves a lock alone while its workspace still has a conflicted
`Cargo.toml`. Resolve that first, then run it again.

It uses your git config, so commits are signed if `commit.gpgsign` is set.

The merge itself is in the [`lockmerge`](../lockmerge) library.
