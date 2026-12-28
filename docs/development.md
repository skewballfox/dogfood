# Development

## Crates

| Crate             | What it is                                                     |
|-------------------|----------------------------------------------------------------|
| `dogfood`         | The library. All of `dgfd`'s logic lives here.                 |
| `dgfd`            | Its binary: environment, flags and output.                     |
| `lockmerge`       | Three-way merges of `Cargo.lock`, and resolving a stopped merge. |
| `cargo-lockmerge` | Its binary, `cargo lockmerge`.                                 |
| `softrebase`      | Replaying or squashing a merged branch's commits.              |
| `git-softrebase`  | Its binary, `git softrebase`.                                  |
| `fmtmerge`        | Tells whether one side of a merge only changed formatting.     |

Design notes are in each crate's and module's docs:
`cargo doc --workspace --no-deps --open`. Good places to start are
`dogfood::update` (the two phases) and `dogfood::git` (how gix, git2 and the git
CLI are layered, and how signing works).

## Tests

```sh
cargo test --workspace               # end to end, on throwaway repositories
cargo test --workspace -- --ignored  # also fetches over HTTPS; needs the network
cargo clippy --workspace --all-targets -- -W clippy::pedantic
```

## Publish order

1. `lockmerge`, `fmtmerge`, `softrebase`
2. `dogfood`
3. `cargo-lockmerge`, `git-softrebase`, `dgfd`
