# gitmonger

Split a commit into focused, reviewable commits. Each new commit is checked and signed, and your branch moves only when the final tree matches the original.

![Three looping examples: one commit split into focused commits, a messy branch cleaned up, and a failing check that leaves the branch unchanged](docs/overview.svg)

## Install

Requires Rust 1.95+, Git and a C compiler.

```sh
cargo install --locked --path crates/gitmonger_cli
```

## Usage

```sh
gitmonger plan HEAD > ../split.toml   # draft a plan, then edit units and messages
gitmonger check ../split.toml         # validate the plan
gitmonger apply ../split.toml         # preview the new commits
gitmonger apply ../split.toml --gate "cargo test" --apply
gitmonger undo --apply                # restore the original commit
```

The [command guide](docs/commands.md) covers ranges, JSON output and recovery.
