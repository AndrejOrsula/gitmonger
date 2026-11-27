# Changelog

User-visible changes follow [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## Versioning

Under [SemVer](https://semver.org/spec/v2.0.0.html), minor releases before 1.0.0 may break compatibility. Patches stay compatible. Breaking wire-format changes require a new format version.

## Unreleased

### Changed

- Native Git plans now default to brief, signed messages with operator sign-off.
  See [message defaults](docs/commands.md#generated-commit-messages).
- Builds require Rust 1.95.0 or later. Shell completions use
  `clap_complete` 4.6.12, manuals use `clap_mangen` 0.3.4, and TOML plans and
  configuration use `toml` 1.2.
- The `plan` walkthrough saves the source commit before preview; the [automation guide](docs/automation.md)
  explains import failures without a draft. Help and errors call test and build
  commands “checks”; the CLI leads with `plan`, `check`, `apply`, `verify` and
  `undo`.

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
