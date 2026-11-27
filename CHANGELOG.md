# Changelog

User-visible changes follow [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## Versioning

Under [SemVer](https://semver.org/spec/v2.0.0.html), minor releases before 1.0.0 may break compatibility. Patches stay compatible. Breaking wire-format changes require a new format version.

## Unreleased

## 0.3.0 - 2026-11-27

### Changed

- Published on crates.io. Install the CLI with `cargo install --locked gitmonger_cli`.
- **Breaking** — Line diffs use the `gix-imara-diff` release that `gix` 0.91 uses. Index selectors saved with 0.2.0 can fail with `hunk.stale`; list current hunks with `gitmonger hunks` and update them.
- Pruning keeps the newest undoable backup/run pairs per branch, even when a newer pair has mismatched trees.
- New Git plans default to brief, signed commits with `Signed-off-by`. See [message defaults](docs/commands.md#generated-commit-messages).
- Requires Rust 1.95.0+. Uses `clap_complete` 4.6.12, `clap_mangen` 0.3.4 and `toml` 1.2.
- The CLI puts common commands first and calls tests and builds “checks.” See the [automation guide](docs/automation.md).

### Security

- `gix` 0.91 uses `faster-hex` 2.0 and removes `heapless` 0.8.0, clearing RUSTSEC-2026-0574 through RUSTSEC-2026-0582.

## 0.2.0 - 2026-11-22

### Added

- `gitmonger import-hc <rewrite> --evidence <log>` converts one hc v0.12.2 rewrite and matching `hc log --json` to a validated plan, with hunk indices or line ranges for unchanged-mode text files.
- `gitmonger unlock` identifies the lock owner and can remove a confirmed stale lock. Linked worktrees share the lock.
- `--gate-timeout <SECONDS>` limits checks (`gate.timeout`). `verify --allow-unsigned` warns for unsigned commits and conflicts with `--require-good-signature`.
- `GITMONGER_LOG` and `RUST_LOG` send diagnostics to stderr. `--explain` covers every finding code.

### Changed

- **Breaking** — `directory` now returns `Result<Plan, DirectoryError>`. Directory and line-edit APIs return resource errors above their limits.
- Failed `undo --apply` reports branch state, working-tree result and recovery steps with the same exit codes.
- Pruning keeps the newest `--keep` slots and newest backup/run pairs per branch. Refs with mismatched trees count, but `undo` skips them.
- JSON docs cover imports and `plan-jj`. The plan v1 schema has clearer field descriptions.

### Fixed

- Interrupted checks preserve tracked edits and report `repo.dirty` if restoration is blocked. Undo leaves moved branches alone and reports backup-tree restore failures.
- Python handles static type and dynamic-import aliases without crossing relative-import boundaries. TypeScript respects lexical `require` scope in static blocks and arrow parameters.
- Todo import preserves CRLF messages. Hunk assignment handles repeated lines, and component order survives reordered evidence.
- Check caching rejects unsupported or unreadable inputs and reruns checks when fingerprints change.

### Security

- `faster-hex` 0.10.1 addresses RUSTSEC-2026-0306.
- `rustix` 1.1.6 addresses RUSTSEC-2026-0486.

## 0.1.0 - 2026-09-20

- Added `plan` (`dir`, `dep`, `churn`), `import-todo` and review commands `check`, `explain`, `order` and `hunks`.
- `apply` previews the split. Add `--apply` to write commits with tree verification, checks, signing and provenance trailers. `verify` checks the series. Use `undo` to restore backups and `backups` to list or prune them.
- `forge` prints review commands. `resolve-jj`, `plan-jj` and `export-jj` bridge Jujutsu.
- Added `--explain`, completions, a manual page and human-readable or single-envelope `gitmonger.result.v1` output.
