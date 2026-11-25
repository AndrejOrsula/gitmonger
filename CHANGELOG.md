# Changelog

This file records the user-visible changes to gitmonger, newest first, in the
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) format. Add an entry
under [Unreleased](#unreleased) with each change that a user or integrator
could notice.

## Unreleased

### Added

- `gitmonger import-hc <rewrite> --evidence <log>` converts one hc v0.12.2
  rewrite and its matching `hc log --json` evidence into a checked plan, and
  plans may assign hunks of eligible unchanged-mode regular text files by
  index or line range.
- `gitmonger unlock` reports the operation lock's owner; with `--apply` it
  removes the lock only when that owner has provably exited. The lock now
  covers linked worktrees through their shared Git directory.
- `--gate-timeout <SECONDS>` limits each gate invocation and reports a timeout
  as `gate.timeout`.
- `verify --allow-unsigned` audits unsigned history, warning on each unsigned
  commit; it conflicts with `--require-good-signature`.
- Diagnostics go to stderr under `GITMONGER_LOG` or `RUST_LOG`, with warnings
  by default and apply timings at `info`; stdout is unchanged.
- `--explain` describes emitted finding codes.
- The README gains install and quick-start instructions.

### Changed

- Building gitmonger now requires Rust 1.95.0 or newer.
- Shell completions use `clap_complete` 4.6.12, manual pages use
  `clap_mangen` 0.3.4 and TOML plans and configuration use `toml` 1.2.
- **Breaking (library):** `directory` now returns `Result<Plan, DirectoryError>`,
  and `Directory` uses that error, refusing a caller-built snapshot beyond the plan
  bounds of 1,000,000 paths or 64 MiB of path text instead of copying it.
- `line_edits` and `line_edits_with_budget` refuse a side above 32 MiB, and
  `Writer::restore_tracked` refuses more than 100,000 paths or 16 MiB of path
  text, before any work. Both report resource errors.
- A revision that requests more than 1,000,000 ancestry steps, or searches commit
  messages with `:/text` or `^{/text}`, now fails with `repo.resources` before
  resolution walks history.
- A failed `undo --apply` now reports the branch it found (its object ID, a
  missing ref or an inspection failure), what happened to the working tree and
  the safe next step; codes and exit statuses are unchanged.
- `Plan` and `BackupRef` rustdoc now cover commit ranges and reparent refs; the
  `plan.v1` schema changes only in its top-level description.
- Additional Rust error and result types and pure helpers carry `#[must_use]`,
  so discarding their values may now produce compiler warnings.
- Gate-cache notes are scoped to the Rust host, toolchain, build flags and
  Cargo configuration files, so a mismatch becomes a cache miss and the gate
  reruns.
- Gate-cache notes are version five: the host fingerprint also records the
  `commit-hash:` line of `rustc -vV`, so two builds of one compiler release no
  longer share notes, and digests `CARGO`, `RUSTUP_TOOLCHAIN`, `LD_PRELOAD`
  and the C toolchain variables the `cc` crate reads (`CC`, `CFLAGS`, `CXX`,
  `CXXFLAGS`, `AR` and `ARFLAGS`, with their `_<target>`, `HOST_` and
  `TARGET_` forms). Earlier notes are misses.
- `check` reports repository state before plan resource-limit findings.
- Planning, `explain`, `import-todo`, backup pruning and tree-edit validation
  use indexed lookups instead of repeated linear scans.

### Fixed

- TypeScript extraction no longer records `` require(`./x/${y}`) `` or
  `` import(`./a/${name}`) `` as an import of the literal template text; a
  template with a substitution now gives the "requires a string literal"
  diagnostic in the call form as it did in the tagged form.
- `verify` reports "reparent output has no split-prefix head" once instead of
  twice when the output is shorter than the split prefix.
- Ordering no longer refuses a dependency graph that holds exactly the edge
  limit when a further dependency repeats an existing edge.
- The churn refusal for a co-change pair with more commits than the history
  bound now names that bound and the pair, not the observation limit.
- Todo import no longer leaves a leading line break in the body of a commit
  message whose lines end in CRLF.
- Churn statistics no longer count the co-change observation that hit the
  distinct-pair limit and was not retained.
- Gated `verify` now fails when the reparent receipt lookup fails, instead of
  labelling descendant commits as unit stages.
- The gate fingerprint no longer blocks on a FIFO at a Cargo configuration
  path (`.cargo/config.toml` or `.cargo/config`): the file type is checked
  before the file is opened, and anything but a regular file is skipped.
  `docs/commands.md` now states that Git subprocesses are bounded in output
  but have no deadline.
- `backups --prune` now keeps the newest `--keep` completed backup/run pairs
  per branch as well as the newest `--keep` slots. Run-only slots left by
  failed applies could push the only completed pair out of retention, after
  which `undo` reported `repo.undo_no_completed_backup`.
- Undo recovery that leaves a concurrently moved branch alone now reports
  that the working tree was not moved back from the backup tree, instead of
  claiming the working tree was untouched.
- `cargo dev absorb-smoke` runs git-absorb and Git under a deadline and output
  cap, so a hanging or flooding executable fails instead of blocking.
- Interrupt handling no longer reads a poisoned section counter. An unknown
  count defers immediate exit so cleanup can finish.
- Operation-lock acquisition, release and stale removal now share persistent
  coordination, preventing a stale unlock from removing a replacement owner's
  lock. Unreadable process identity and mismatched PID namespaces remain unknown.
  Rejected initial plans no longer leave a coordination file behind, and
  inherited file handles no longer delay coordination-lock release.
- Gate-cache fingerprints resolve Cargo's configured compiler and relative
  Cargo home. Command-line Cargo configuration disables caching when its
  effective configuration cannot be fingerprinted, as does Cargo's `-C`
  working-directory override.
- Auxiliary Cargo, Python and TypeScript probes have finite deadlines and
  report incomplete reachability evidence on timeout. Interrupted gated
  verification returns the signal exit status after restoration.
- Repeated-text proofs charge retained edit scripts to the same storage budget
  as their audit state. Apply checks a plan-size lower bound before canonical
  provenance serialization, and indexed hunk lookup avoids repeated scans.
- Ordering checks bound tree decoding and reject excessive unit counts before
  analysis. Rust dependencies follow binary and custom Cargo roots; Go
  dependencies stay within their nearest module.
- Rust raw identifiers resolve consistently and conditional path attributes
  retain unsupported-mapping diagnostics. TypeScript accepts leading zeroes
  in braced Unicode escapes and distinguishes locally bound `require` calls,
  including bindings scoped to class static blocks.
- Churn planning rejects duplicate commit evidence and keeps component order
  stable when equivalent evidence records are permuted.
- Schema generation exclusively owns its temporary files, preserves existing
  file modes and leaves unrelated staging-name collisions untouched.
- Fixture tool discovery honors empty Unix `PATH` components as the current
  directory.
- Verification accepts valid canonical hunk subsets across repeated lines and
  bounds intermediate-blob checks by the combined endpoint sizes.
- A failed apply or undo publication preserves external branch selections,
  and malformed or exhausted replay provenance is rejected before
  publication.
- `verify.descendant_mismatch` reports a rewritten descendant that does not
  preserve its source tree, identities, message or headers, and states that
  the branch was not moved.
- `check` flags file and directory replacements split across plan units, and
  range message-wrap checks include inherited co-author trailers.
- Inspection snapshots stay on one `HEAD` state and fail if `HEAD` moves while
  revisions resolve.
- TypeScript string line continuations decode and open escapes are rejected;
  Python import aliases are followed to dynamic importers; Python relative
  imports keep their dependency-root boundary and absolute C and C++ includes
  are ignored.
- Signature checks parse exactly one status for the audited commit, with
  replacement objects and signature display output disabled.
- The `--format` pre-scan no longer takes an option as its value.
- Resource bounds now cover snapshot tree comparison, created commit objects,
  checkout-scan path records (100,000 per scan), administrative ref
  inventories (4,096 per prefix, symbolic refs included), gate-cache notes
  before decompression and repeated-text verification storage.
- Repeated-text verification looks up earlier hunks in an index of base line
  positions instead of comparing each hunk with every earlier one, so a series
  of many disjoint hunks no longer takes time quadratic in their number. The
  index counts against the same repeated-text storage bound.
- Python import probes put the repository's `src` directory, when present,
  on the import path after the repository root, so `src`-layout packages that
  import themselves by absolute name are no longer reported unresolved.
- Gate-cache notes are keyed by every `CARGO_*`, `RUSTC*` and `RUSTDOC*`
  environment variable and `RUSTFLAGS`, among them `CARGO_PROFILE_*`,
  `CARGO_TARGET_<triple>_*`, `RUSTDOCFLAGS`, `CARGO_HOME` and `RUSTC`, so
  changing one reruns the gate instead of reusing a stale pass. A Cargo
  configuration file with an `include` key or that cannot be parsed, or more
  than 1 MiB of those variables, disables the cache for the session with a
  `gate.cache_read` warning; notes recorded under the earlier fingerprint
  become misses.
- The publication check no longer walks each remote ref's whole history in
  turn. It walks from the remote refs and the target's parents together,
  newest commit first, and stops once every remote commit is expanded or is
  an ancestor of the target, usually near the target's merge bases. It reads
  at most 65,536 refs under `refs/remotes/` and 1,000,000 commits; beyond
  either it fails with `repo.resources` rather than report the target
  unpublished.
- A gate-notes root tree over 1 MiB is refused from its header before it is
  loaded: the cache read or write is skipped with a `gate.cache_read` or
  `gate.cache_write` warning and the notes ref is left unchanged.
- `gitmonger_vcs::Writer` tree builds check every tree they load, at the root
  and along each looked-up path, against 16 MiB from its header, and refuse
  more than 1,000,000 paths or 64 MiB of path text, the bounds core's plans
  already had.
- The writer matches `gpgsig` and `gpgsig-sha256` headers ignoring ASCII case,
  as core does, so a mixed-case source signature is dropped and replaced
  instead of kept beside the new one.
- A replay tree build checks the trees it writes, the root and each directory
  that holds a changed path, against the 16 MiB per-tree read limit and the
  256 MiB and 1,000,000-entry totals, and fails with `repo.resources` instead
  of returning a tree that gitmonger's own reads would refuse.
- Storing a plan resolves its parent and checks the plan commit's size before
  it writes the plan blob and tree, so a refused plan leaves no unreachable
  objects.
- Gate-notes fanout subtrees are checked like the notes root: a notes tree
  over 1 MiB, or more than 64 MiB of notes trees loaded by one cache read or
  write, is refused from its header with a `gate.cache_read` or
  `gate.cache_write` warning, and the gates run. A refused write leaves the
  notes ref and the object store unchanged.
- An operation lock that cannot be removed when its operation ends is
  reported as a warning naming its path instead of being left silently;
  `gitmonger unlock --apply` removes it once the operation has exited.

### Security

- `gix` 0.91 uses `faster-hex` 2.0 and removes `heapless` 0.8.0 from the
  dependency graph, clearing RUSTSEC-2026-0574 through RUSTSEC-2026-0582.
- `faster-hex` moves to 0.10.1, clearing the unsound AVX2 read advisory
  RUSTSEC-2026-0306.
- `rustix` moves to 1.1.6, clearing the unsound extended-attribute advisory
  RUSTSEC-2026-0486; no gitmonger crate calls the affected functions.

## 0.1.0 - 2026-09-20

First version. Output is human-readable or one
`gitmonger.result.v1` JSON envelope per command.
