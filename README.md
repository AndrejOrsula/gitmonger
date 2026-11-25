# gitmonger

Split one committed change into reviewable commits. Edit the plan, preview
the split, then apply it. Gitmonger checks the final tree before moving
your branch.

## Install

Install from the source directory with Rust 1.95 or newer, Git and a C compiler.

```console
cargo install --locked --path crates/gitmonger_cli
```

Tested on x86_64 and aarch64 Linux. Add Cargo's `bin` directory to your
`PATH` if needed.

## Split one commit

On a clean branch with a single-parent `HEAD`, [preview your first
split](docs/commands.md#preview-your-first-split). When the plan looks
right, [apply it with your tests](docs/commands.md#apply-the-reviewed-split).

## Documentation

- [Commands](docs/commands.md#1--commands) and [findings](docs/commands.md#2--findings)
- [Automation and JSON](docs/automation.md#1--json-output)
- [Changelog](CHANGELOG.md)

## License

MIT or Apache-2.0, at your option.
