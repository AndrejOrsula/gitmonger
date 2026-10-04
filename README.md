# gitmonger

Split one commit into many. The final tree is byte-identical to the original or
the branch does not move, and every intermediate commit can be gated on a build
command. Everything is a dry run unless `--apply` is given.

## Install

Rust 1.92.0 or newer, and Git:

```console
cargo install --locked --path crates/gitmonger_cli
```

## Quick start

On a clean working copy, with the commit to split at the branch head. Keep the
plan outside the working copy; a new file inside it makes the copy dirty.

```console
gitmonger plan --strategy dir > ../split.toml        # propose units; edit freely
gitmonger check ../split.toml                         # coverage, messages, policy
gitmonger apply ../split.toml --gate-from cargo-check # preview, gate every step
gitmonger apply ../split.toml --gate-from cargo-check --apply
gitmonger undo --apply                                # restore the original commit
```

`--strategy dep` orders units by the dependency graph; `--gate "<cmd>"` runs any
direct command (split into argv, never a shell). `gitmonger --help` lists every
command; `--format json` emits one machine-readable envelope.

## Documentation

## License

MIT or Apache-2.0, at your option.
