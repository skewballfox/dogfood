# Configuration

`dgfd` reads `$XDG_CONFIG_HOME/dogfood/config.toml` (usually
`~/.config/dogfood/config.toml`). Everything is optional. `dgfd paths` prints the
locations in use.

```toml
search-roots = ["/home/me/Workspace"]  # where your clones are; default ~/Workspace
main-remotes = ["upstream", "origin"]  # where main lives, in order of preference
fork-remote = "origin"                 # fallback remote to push to
branch-prefix = "dgfd/"                # for branches `start` names
strategy = "auto"                      # or "rebase", "merge", "soft"
resolve-lockfiles = true               # settle Cargo.lock conflicts
resolve-formatting = true              # settle conflicts one side only reformatted
soft-rebase = true                     # retry a conflicting rebase as a soft one

[cargo]
check-args = ["check", "--all-targets"]
```

See [Updating a chain](updating.md) for what the strategies and the conflict
settings do.

## Per project

Projects are keyed by directory name. `check-args` replaces the one above, and
`env` is added to cargo's environment.

```toml
[projects.bunsen]
check-args = ["check", "--all-targets", "--workspace", "--exclude", "bunsen-tool"]
env = { PKG_CONFIG_PATH = "/path/to/stand-in" }
```

## Other workspaces

A project's [other workspaces](chains.md#repositories-with-several-workspaces)
are keyed by directory. They use `cargo.check-args`, not the project's, unless
they set their own.

```toml
[projects.bunsen.workspaces."validation"]
check-args = ["check", "--workspace"]

[projects.bunsen.workspaces."crates/dev/repro"]
skip = true  # never load, check, repin or relock it
```

## State

`dgfd` keeps its state in `$XDG_STATE_HOME/dogfood` (usually
`~/.local/state/dogfood`):

- `registry.toml`: links between projects, written by `start` and `link`
- `updates/*.json`: the journal of each update in progress
