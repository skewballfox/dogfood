# dogfood

`dgfd` keeps chained cross-repo Rust work in step. You change project A, B
builds on your fork of A, and C builds on B. When any of them moves, `dgfd`
finds the chain and brings it up to date, parents first:

- rebases or merges each branch onto its project's main branch
- checks each project against your local clones of its parents
- once everything builds, repins the git dependencies, commits and pushes

If something conflicts or doesn't build, it stops there and tells you which
project to fix. Nothing is pushed until the whole chain checks, and `dgfd abort`
puts every local branch back where it was.

## Install

```sh
cargo install --git https://github.com/skewballfox/dogfood dgfd
```

You need git and a C compiler.

## Quick start

`dgfd` looks for your clones in `~/Workspace`
([configurable](docs/configuration.md)).

```sh
# In B: branch, point its dependency on A at your fork's feat-a, check, commit
dgfd start -p a -b feat-a

# From the last project in the chain
dgfd status              # the chain, and what an update would do
dgfd update --no-push    # integrate and check everything, then pause
dgfd update --continue   # repin, commit and push
```

If an update stops, fix the project it names, then run `dgfd update --continue`
to carry on or `dgfd abort` to undo it. Both work from any project in the chain.
`dgfd help <command>` lists every option.

## Documentation

- [Updating a chain](docs/updating.md): what `update` does, conflicts, pausing,
  squashing, signing
- [How projects are found and pinned](docs/chains.md): clones, forks, `[patch]`
  entries, repositories with several workspaces
- [Configuration](docs/configuration.md): the config file, and where state lives
- [Development](docs/development.md): the crates, tests, and publishing

## Related tools

Two parts of `dgfd` also work on their own, in any repository:

- [`cargo lockmerge`](crates/cargo-lockmerge/README.md) resolves `Cargo.lock`
  merge conflicts.
- [`git softrebase`](crates/git-softrebase/README.md) rebases a branch while
  resolving its conflicts only once.

## License

MIT or Apache-2.0, at your option.
