# Changelog

Follow [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Record
user-visible changes under [Unreleased](#unreleased), newest first.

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

- `gix` 0.91 uses `faster-hex` 2.0 and removes `heapless` 0.8.0, clearing
  RUSTSEC-2026-0574 through RUSTSEC-2026-0582.

## 0.2.0 - 2026-11-22

### Added

- `gitmonger import-hc <rewrite> --evidence <log>` turns one hc v0.12.2
  rewrite and matching `hc log --json` output into a validated plan. Eligible
  regular text files with unchanged modes accept hunk assignments by index or
  line range.
- `gitmonger unlock` identifies the lock owner; `--apply` removes it after the
  owner exits. Linked worktrees share the lock through their Git directory.
- `--gate-timeout <SECONDS>` limits each configured check and reports
  `gate.timeout`. `verify --allow-unsigned` warns for each unsigned commit and
  conflicts with `--require-good-signature`.
- `GITMONGER_LOG` or `RUST_LOG` sends diagnostics to stderr (warnings by
  default). Apply timings log at `info`; stdout is unchanged.
- `--explain` describes emitted finding codes.
- The README adds installation and quick start.

### Changed

- **Breaking (library):** `directory` returns `Result<Plan, DirectoryError>`.
  `Directory` rejects caller-built snapshots over 1,000,000 paths or 64 MiB
  of path text rather than copying them.
- `line_edits` and `line_edits_with_budget` reject either side over 32 MiB;
  `Writer::restore_tracked` rejects over 100,000 paths or 16 MiB of path text
  before work. Both return resource errors.
- Histories over 1,000,000 ancestry steps and searches using `:/text` or
  `^{/text}` fail with `repo.resources` before traversal.
- Failed `undo --apply` reports branch state (object ID, missing ref or
  inspection failure), working-tree result and next step; exit codes stay
  unchanged.
- `Plan`/`BackupRef` rustdoc covers commit ranges and reparent refs;
  `plan.v1` changes only its top-level description.
- More Rust errors, results and helper types warn when unused via `#[must_use]`.
- Fingerprints for cached checks cover host, toolchain, build flags and Cargo
  config. Version five adds `rustc -vV`'s `commit-hash:` and
  hashes `CARGO`, `RUSTUP_TOOLCHAIN`, `LD_PRELOAD`, plus `cc`'s `CC`, `CFLAGS`,
  `CXX`, `CXXFLAGS`, `AR` and `ARFLAGS` in base, `_<target>`, `HOST_` and
  `TARGET_` forms. Older fingerprints omit them.
- The first SIGINT, SIGTERM or SIGHUP stops the child, restores checkout and
  blocks publication.

### Fixed

- When interrupted checks restore checkout, Gitmonger preserves tracked edits
  made meanwhile, including staged changes, and reports `repo.dirty` if they
  block restoration. Undo leaves moved branches alone and reports failed
  backup-tree restoration.
- Python analysis finds package attributes from static type aliases and
  parenthesized assignments, resolves dynamic-import aliases, and probes the
  repository root then `src`. Relative imports keep their boundary; Rust raw
  identifiers resolve consistently. Unsupported conditional mappings remain
  diagnosed. Dependencies follow binary/custom Cargo roots; Go stays within
  its nearest module. Absolute C/C++ includes remain ignored.
- TypeScript rejects substituted templates in dynamic `require` or `import`
  (including tagged forms) with “requires a string literal.” It decodes line
  continuations, rejects open escapes, accepts leading zeroes in braced
  Unicode escapes, and keeps local `require` bindings separate from imports,
  including class static blocks. A bare TS/TSX arrow parameter named
  `require` shadows imports in that arrow.
- Short output makes `verify` report “reparent output has no split-prefix
  head” once. It reports replay-record lookup errors and never labels
  descendants as unit stages. `verify.descendant_mismatch` reports
  rewritten descendants that change source trees, identities, messages or
  headers, and confirms the branch did not move.
- Ordering accepts graphs at the edge limit when later dependencies repeat an
  edge. Churn refusals name the history bound and affected pair; statistics
  exclude observations over the distinct-pair limit. Planning rejects duplicate
  commit evidence and keeps component order stable when evidence is permuted.
- Todo import preserves CRLF messages without a leading body line break.
  Range-wrap checks include inherited co-author trailers; `check` detects
  file/directory replacements split across units. `--format` no
  longer consumes an option as its value.
- Check fingerprints read only regular Cargo config files, avoiding FIFO hangs,
  and resolve Cargo's compiler and relative Cargo home. Gitmonger disables
  caching if CLI config or Cargo `-C` is unknown. Fingerprints cover `CARGO_*`,
  `RUSTC*`, `RUSTDOC*`, `RUSTFLAGS`, profile, target, docs, home and compiler
  settings. Included or invalid config, or over 1 MiB of variables, disables
  caching with `gate.cache_read`. Changed inputs rerun checks; old fingerprints
  no longer match.
- Cache headers are checked before loading. Root trees over 1 MiB or fanout
  trees over 1 MiB or 64 MiB total are refused with `gate.cache_read` or
  `gate.cache_write`; checks still run and refused writes leave refs/objects
  unchanged.
- Git subprocesses have an output cap but no deadline. Cargo, Python and
  TypeScript probes have finite deadlines and mark analysis incomplete on
  timeout. Interrupted verification returns its signal status after checkout
  restoration. `cargo dev absorb-smoke` limits Git and git-absorb runtime/output.
- Planning charges retained repeated-text edit scripts to the proof-storage
  bound, checks the plan-size lower bound before provenance serialization and
  indexes hunk lookups. Omission counts stay accurate when content shrinks or
  an empty endpoint fits the budget. Verification accepts canonical
  hunk subsets across repeated lines, charges its index to the same bound and
  limits blob checks by combined endpoint sizes.
- Ordering caps tree decoding, rejects excess units before analysis and fails
  if `HEAD` moves during snapshot resolution. Limits cover snapshot
  comparisons, created commits, 100,000 checkout-scan records, 4,096
  administrative refs per prefix (including symbolic refs), cached check
  records before decompression and repeated-text storage.
- Publication checks remote refs and target parents newest first, stopping
  when every commit reachable from a remote tip is checked or already known to
  be an ancestor of the target. It reads at most 65,536 `refs/remotes/` refs and
  1,000,000 commits; exceeding either limit returns `repo.resources` and
  leaves publication status unknown.
- `gitmonger_vcs::Writer` checks loaded tree headers against 16 MiB and caps
  trees at 1,000,000 paths or 64 MiB of path text. Replay trees cap at 16 MiB;
  root plus changed-path directories cap at 256 MiB or 1,000,000 entries. Plan
  storage checks parent/commit sizes before writing, leaving no unreachable
  objects on refusal.
- Signature checks parse one audited-commit status with replacement objects
  and signature display disabled. The writer matches `gpgsig` and
  `gpgsig-sha256` case-insensitively and drops source signatures before
  replacing them.
- Failed apply or undo preserves external branch selections. Both refuse to
  publish if saved replay data is malformed or missing entries for any commit.
- Schema generation owns temporary files, preserves existing modes and
  leaves unrelated staging-name collisions untouched.
- Fixture discovery treats empty Unix `PATH` components as the current directory.
- Persistent coordination protects replacement locks from stale unlocks.
  Unreadable process identity or mismatched PID namespaces leave the owner
  unknown; rejected plans leave no file. Inherited handles do not delay release.
  Failed removal names its path. `gitmonger unlock --apply` removes operation
  locks after the process exits.
- Per branch, pruning keeps the newest `--keep` slots and as many newest
  backup/run pairs. A newer imported pair with mismatched trees can displace
  the last undoable pair; a lone failed-apply run ref cannot displace an older
  pair, avoiding `repo.undo_no_completed_backup`.

### Security

- `faster-hex` moves to 0.10.1, clearing unsound AVX2 read advisory
  RUSTSEC-2026-0306.
- `rustix` moves to 1.1.6, clearing unsound extended-attribute advisory
  RUSTSEC-2026-0486. Gitmonger does not call the affected functions.

## 0.1.0 - 2026-09-20

Version 0.1.0 added `plan` strategies `dir`, `dep` and `churn`, plus
`import-todo`. `check`, `explain`, `order` and `hunks` review plans. `apply`
previews or applies splits with tree verification, checks, signing and provenance
trailers; `--apply` writes commits. `verify` checks the series; `undo` restores
backups; `backups` lists or prunes them. `forge` prints review commands.
`resolve-jj`, `plan-jj` and `export-jj` bridge Jujutsu. `--explain` describes
findings. The CLI renders completions and a manual page; commands emit
human-readable output or one `gitmonger.result.v1` JSON envelope.
