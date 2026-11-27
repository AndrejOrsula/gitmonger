# gitmonger

Split a commit or range into reviewable commits. Gitmonger checks the final
tree before updating your branch. New Git plans default to [signed commits with a brief one-line subject and your sign-off](docs/commands.md#generated-commit-messages).

## Install

Install from the source root with Rust 1.95+, Git and a C compiler.

```console
cargo install --locked --path crates/gitmonger_cli
```

Tested on x86_64 and aarch64 Linux. Add Cargo's `bin` to `PATH` if needed.

## Split one commit

1. [Preview the split](docs/commands.md#preview-your-first-split) on a clean branch.
2. [Apply it with your tests](docs/commands.md#apply-the-reviewed-split).

## Documentation

- [Commands](docs/commands.md#1--commands) and [findings](docs/commands.md#2--findings)
- [Automation and JSON](docs/automation.md#1--json-output)
- [Changelog](CHANGELOG.md)

## License

MIT or Apache-2.0.
