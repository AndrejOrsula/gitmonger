# Changelog

This file lists user-visible changes, newest first, in the
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) format. Add changes
under [Unreleased](#unreleased).

## Unreleased

### Changed

- The split walkthrough saves the source commit before preview. The guide
  covers import errors that return no draft. CLI help and finding remedies
  use shorter descriptions.

### Added

- `gitmonger import-hc <rewrite> --evidence <log>` converts one hc v0.12.2
  rewrite and matching `hc log --json` evidence into a checked plan. Eligible
  unchanged-mode regular text files accept hunk assignments by index or line
  range.
- `gitmonger unlock` reports the operation lock owner. With `--apply`, it
  removes the lock only after proving the owner exited. Locks cover linked
  worktrees through their shared Git directory.
- `--gate-timeout <SECONDS>` limits each gate and reports `gate.timeout`. `verify --allow-unsigned` warns on each unsigned commit and
  conflicts with `--require-good-signature`.
- `GITMONGER_LOG` or `RUST_LOG` sends diagnostics to stderr. Warnings are
  the default, apply timings log at `info`, and stdout is unchanged.
- `--explain` describes emitted finding codes.
- The README adds install and quick-start instructions.

### Changed

- Building gitmonger requires Rust 1.95.0 or newer. Shell completions use
  `clap_complete` 4.6.12, manual pages use `clap_mangen` 0.3.4, and TOML
  plans and configuration use `toml` 1.2.
- **Breaking (library):** `directory` returns
  `Result<Plan, DirectoryError>`. `Directory` rejects caller-built snapshots
  over 1,000,000 paths or 64 MiB of path text instead of copying them.
- `line_edits` and `line_edits_with_budget` reject either side over 32 MiB.
  `Writer::restore_tracked` rejects over 100,000 paths or 16 MiB of path
  text before work. Both report resource errors.
- Revisions requesting over 1,000,000 ancestry steps, or searching messages
  with `:/text` or `^{/text}`, fail with `repo.resources` before walking
  history.
- Failed `undo --apply` reports branch state (object ID, missing ref or
  inspection failure), working-tree outcome and a safe next step. Codes and
  exit statuses are unchanged.
- `Plan` and `BackupRef` rustdoc cover commit ranges and reparent refs.
  `plan.v1` changes only its top-level description.
- Additional Rust error, result and pure-helper types carry `#[must_use]`,
  warning when callers discard their values.
- Gate-cache notes scope host, toolchain, build flags and Cargo config so
  mismatches rerun gates. Version-five fingerprints add
  `rustc -vV`'s `commit-hash:` and hash `CARGO`, `RUSTUP_TOOLCHAIN`,
  `LD_PRELOAD`, plus `cc` variables `CC`, `CFLAGS`, `CXX`, `CXXFLAGS`, `AR`
  and `ARFLAGS` in base, `_<target>`, `HOST_` and `TARGET_` forms. Older
  notes miss.
- The first SIGINT, SIGTERM or SIGHUP stops the child, restores checkout and
  blocks publication.

### Fixed

- Undo recovery leaves a concurrently moved branch alone and reports that
  the working tree was not moved back from the backup tree. Interrupt handling
  defers immediate exit when the section count is unknown so cleanup can
  finish instead of reading a poisoned counter.
- TypeScript extraction rejects substituted templates in dynamic `require`
  and `import` with “requires a string literal,” matching tagged forms.
  Line continuations decode, open escapes fail, braced Unicode escapes accept
  leading zeroes, and locally bound `require` calls are distinguished,
  including class static-block bindings.
- `verify` reports “reparent output has no split-prefix head” once when
  output is too short. Gated verification fails if receipt lookup fails
  instead of labelling descendants as unit stages.
- Ordering accepts graphs exactly at the edge limit when later dependencies
  repeat an edge. Churn refusals name the history bound and pair instead of
  the observation limit. Churn stats exclude observations rejected at the
  distinct-pair limit. Planning rejects duplicate commit evidence and keeps
  component order stable when equivalent evidence is permuted.
- Todo import no longer adds a leading body line break for CRLF commit
  messages. The `--format` pre-scan no longer consumes an option as its
  value.
- Gate fingerprints open only regular Cargo config files, avoiding FIFO
  hangs. They resolve Cargo's compiler and relative Cargo home. Unidentifiable
  CLI config or Cargo `-C` disables caching. Fingerprints include every
  `CARGO_*`, `RUSTC*` and `RUSTDOC*` variable plus `RUSTFLAGS`, including
  profile, target, docs, home and compiler settings. Included or invalid
  config, or over 1 MiB of these variables, disables caching with
  `gate.cache_read`. Changed inputs rerun gates and older fingerprints miss.
- Gate-notes root trees over 1 MiB are refused from headers before loading.
  Reads or writes are skipped with `gate.cache_read`/`gate.cache_write`
  warnings, and the notes ref stays unchanged. Fanout trees over 1 MiB or
  64 MiB total are rejected from headers with the same findings. Gates still
  run, and refused writes leave refs and objects unchanged.
- Git subprocesses are output-bounded but have no deadline. Cargo, Python and
  TypeScript probes have finite deadlines and report incomplete reachability
  on timeout. Interrupted gated verification returns the signal status after
  restoration. `cargo dev absorb-smoke` deadlines Git and git-absorb and caps
  output.
- Planning bounds repeated-text proof storage, checks plan-size lower bounds
  before provenance serialization, indexes hunk lookup and keeps omission
  counts accurate when content shrinks or an empty endpoint fits the budget. Verification accepts canonical hunk subsets across repeated
  lines, charges its index to the same storage bound and bounds intermediate
  blob checks by combined endpoint sizes.
- Ordering bounds tree decoding and rejects excessive units before analysis.
  Snapshots stay on one `HEAD` and fail if it moves during resolution. Resource limits cover snapshot comparisons, created commits,
  100,000 checkout-scan records, 4,096 administrative refs per prefix
  including symbolic refs, gate-cache notes before decompression and
  repeated-text storage.
- Publication checks remote refs and target parents newest first, stopping
  when remote commits are expanded or ancestors. It reads at most 65,536
  `refs/remotes/` refs and 1,000,000 commits. Exceeding either returns
  `repo.resources` instead of claiming unpublished status.
- `gitmonger_vcs::Writer` checks loaded trees from headers against 16 MiB
  and caps them at 1,000,000 paths or 64 MiB of path text. Replay tree builds
  cap each tree at 16 MiB and root plus changed-path directories at 256 MiB
  or 1,000,000 entries. Plan storage checks parent and commit size before
  writing, so refusal leaves no unreachable objects.
- Signature checks parse one status for the audited commit, with replacement
  objects and signature display disabled. The writer matches
  `gpgsig` and `gpgsig-sha256` case-insensitively, dropping source
  signatures before replacing them.
- Failed apply or undo publication preserves external branch selections.
  Malformed or exhausted replay provenance is rejected before publication. `verify.descendant_mismatch` reports changed source
  trees, identities, messages or headers and confirms the branch did not move.
- `check` detects file and directory replacements split across plan units,
  and range wrap checks include inherited co-author trailers.
  Inspection fails if `HEAD` moves during revision resolution.
- Schema generation owns temporary files, preserves existing modes and
  leaves unrelated staging-name collisions untouched.
- Fixture discovery treats empty Unix `PATH` components as the current directory.
- Python analysis recognizes package attributes from static type aliases and
  parenthesized assignments. Aliases resolve dynamic importers, `src`-layout
  probes search after the repository root, relative imports keep their
  dependency boundary and absolute C/C++ includes remain ignored. Rust raw
  identifiers resolve consistently, conditional paths retain unsupported
  mapping diagnostics, and dependencies follow binary and custom Cargo
  roots. Go dependencies stay within their nearest module. Language fixes
  cover.
- Persistent coordination covers lock acquisition, release and stale
  removal, preventing stale unlock from deleting replacement locks.
  Unreadable process identity and mismatched PID namespaces remain unknown.
  Rejected plans leave no coordination file, inherited handles do not delay
  release, and failed removal warns with its path. Unremovable operation
  locks warn with their path. `gitmonger unlock --apply` removes locks after
  operation exit.
- Backup pruning keeps the newest `--keep` completed backup/run pairs per
  branch and newest slots, preventing failed-apply run-only slots from
  evicting the last completed pair and causing
  `repo.undo_no_completed_backup`.

### Security

- `gix` 0.91 uses `faster-hex` 2.0 and removes `heapless` 0.8.0, clearing
  RUSTSEC-2026-0574 through RUSTSEC-2026-0582.
- `faster-hex` moves to 0.10.1, clearing the unsound AVX2 read advisory
  RUSTSEC-2026-0306.
- `rustix` moves to 1.1.6, clearing the unsound extended-attribute advisory
  RUSTSEC-2026-0486. Gitmonger does not call the affected functions.

## 0.1.0 - 2026-09-20

First version. Plans splits of one commit or range with `plan` strategies
`dir`, `dep` and `churn`, or `import-todo`. Reviews plans with
`check`, `explain`, `order` and `hunks`. Previews and applies with tree
verification, gates, signing and provenance trailers (`apply`, `--apply`).
Verifies series (`verify`), restores or prunes backups (`undo`, `backups`),
prints review-request commands (`forge`), bridges Jujutsu (`resolve-jj`,
`plan-jj`, `export-jj`), explains finding codes (`--explain`), and renders
completions and the manual page. Output is human-readable or one
`gitmonger.result.v1` JSON envelope per command.
