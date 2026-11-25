# Changelog

This file records the user-visible changes to gitmonger, newest first, in the
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) format. Add user-visible changes under [Unreleased](#unreleased).

## Unreleased

### Changed

- The README links to one split walkthrough. CLI help, finding explanations
  and the guide use shorter instructions.

### Added

- `gitmonger import-hc <rewrite> --evidence <log>` turns one hc v0.12.2 rewrite and matching `hc log --json` evidence into a checked plan. Plans can assign hunks in eligible unchanged-mode regular text files by index or line range.
- `gitmonger unlock` reports the operation lock's owner; with `--apply` it
  removes the lock only when that owner has provably exited. The lock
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

- Building gitmonger requires Rust 1.95.0 or newer.
- Shell completions use `clap_complete` 4.6.12, manual pages use
  `clap_mangen` 0.3.4 and TOML plans and configuration use `toml` 1.2.
- **Breaking (library):** `directory` returns `Result<Plan, DirectoryError>`,
  and `Directory` uses that error, refusing a caller-built snapshot beyond the plan
  bounds of 1,000,000 paths or 64 MiB of path text rather than copying it.
- `line_edits` and `line_edits_with_budget` refuse a side above 32 MiB, and
  `Writer::restore_tracked` refuses more than 100,000 paths or 16 MiB of path
  text, before any work. Both report resource errors.
- A revision that requests more than 1,000,000 ancestry steps, or searches commit
  messages with `:/text` or `^{/text}`, fails with `repo.resources` before
  resolution walks history.
- Failed `undo --apply` reports the branch state (object ID, missing ref or inspection failure), working-tree outcome and safe next step; codes and exit statuses stay unchanged.
- `Plan` and `BackupRef` rustdoc cover commit ranges and reparent refs; the
  `plan.v1` schema changes only in its top-level description.
- Additional Rust error and result types and pure helpers carry `#[must_use]`,
  so discarding their values may produce compiler warnings.
- Gate-cache notes are scoped to the Rust host, toolchain, build flags and
  Cargo configuration files, so a mismatch becomes a cache miss and the gate
  reruns.
- Version-five gate-cache fingerprints add the `rustc -vV` `commit-hash:` line and digest `CARGO`, `RUSTUP_TOOLCHAIN`, `LD_PRELOAD`, plus `cc` variables `CC`, `CFLAGS`, `CXX`, `CXXFLAGS`, `AR` and `ARFLAGS` in base, `_<target>`, `HOST_` and `TARGET_` forms. Earlier notes miss.
- `check` reports repository state before plan resource-limit findings.
- Planning, `explain`, `import-todo`, backup pruning and tree-edit validation
  use indexed lookups rather than repeated linear scans.

### Fixed

- TypeScript extraction rejects substituted template strings in dynamic `require` and `import` with the “requires a string literal” diagnostic, matching tagged forms.
- `verify` reports "reparent output has no split-prefix head" once instead of
  twice when the output is shorter than the split prefix.
- Ordering no longer refuses a dependency graph that holds exactly the edge
  limit when a further dependency repeats an existing edge.
- The churn refusal for a co-change pair with more commits than the history
  bound names that bound and the pair, not the observation limit.
- Todo import no longer leaves a leading line break in the body of a commit
  message whose lines end in CRLF.
- Churn statistics no longer count the co-change observation that hit the
  distinct-pair limit and was not retained.
- Gated `verify` fails when the reparent receipt lookup fails, instead of
  labelling descendant commits as unit stages.
- Gate fingerprints open only regular Cargo config files, avoiding FIFO hangs. Git subprocesses are output-bounded but have no deadline. Fingerprints resolve Cargo’s configured compiler and relative Cargo home; unidentifiable effective CLI config and Cargo `-C` disable caching.
- `backups --prune` retains the newest `--keep` completed backup/run pairs per branch and newest slots, so failed-apply run-only slots cannot evict the last completed pair and cause `repo.undo_no_completed_backup`.
- Undo recovery that leaves a concurrently moved branch alone reports
  that the working tree was not moved back from the backup tree, instead of
  claiming the working tree was untouched.
- `cargo dev absorb-smoke` runs git-absorb and Git under a deadline and output
  cap, so a hanging or flooding executable fails rather than blocking.
- Interrupt handling no longer reads a poisoned section counter. An unknown
  count defers immediate exit so cleanup can finish.
- Persistent coordination covers lock acquisition, release and stale removal, preventing stale unlock from deleting a replacement owner’s lock. Unreadable process identity and mismatched PID namespaces remain unknown; rejected plans leave no coordination file, inherited handles do not delay release, and failed removal warns with its path.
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
- TypeScript line continuations decode and open escapes fail; Python aliases resolve dynamic importers, relative imports keep their dependency-root boundary, and absolute C/C++ includes are ignored.
- Signature checks parse exactly one status for the audited commit, with
  replacement objects and signature display output disabled.
- The `--format` pre-scan no longer takes an option as its value.
- Resource bounds cover snapshot comparisons, created commits, checkout-scan records (100,000 per scan), administrative refs (4,096 per prefix, including symbolic refs), gate-cache notes before decompression, and repeated-text storage.
- Repeated-text verification indexes base line positions to check earlier hunks without quadratic comparisons; the index counts against the same storage bound.
- Python import probes put the repository's `src` directory, when present,
  on the import path after the repository root, so `src`-layout packages that
  import themselves by absolute name are no longer reported unresolved.
- Gate-cache fingerprints include every `CARGO_*`, `RUSTC*` and `RUSTDOC*` variable plus `RUSTFLAGS`, including profile, target, docs, home and compiler settings. A change reruns the gate. Included or invalid Cargo config, or over 1 MiB of these variables, disables caching for the session with `gate.cache_read`; older fingerprints miss.
- Publication checking traverses remote refs and target parents together, newest first, stopping when each remote commit is expanded or is an ancestor. It reads at most 65,536 `refs/remotes/` refs and 1,000,000 commits; exceeding either returns `repo.resources` rather than claiming the target is unpublished.
- A gate-notes root tree over 1 MiB is refused from its header before it is
  loaded: the cache read or write is skipped with a `gate.cache_read` or
  `gate.cache_write` warning and the notes ref is left unchanged.
- `gitmonger_vcs::Writer` checks loaded trees (root and looked-up paths) against 16 MiB from their headers and caps them at 1,000,000 paths or 64 MiB path text.
- The writer matches `gpgsig` and `gpgsig-sha256` headers ignoring ASCII case,
  as core does, so a mixed-case source signature is dropped and replaced
  rather than kept beside the new one.
- Replay tree builds enforce 16 MiB per-tree reads and 256 MiB/1,000,000-entry totals on the root and changed-path directories; excess returns `repo.resources` instead of an unreadable tree.
- Storing a plan resolves its parent and checks the plan commit's size before
  it writes the plan blob and tree, so a refused plan leaves no unreachable
  objects.
- Gate-notes fanout trees over 1 MiB or over 64 MiB total per read/write are rejected from their headers with `gate.cache_read`/`gate.cache_write`; gates still run, and refused writes leave refs and objects unchanged.
- An operation lock that cannot be removed when its operation ends is
  reported as a warning naming its path rather than being left silently;
  `gitmonger unlock --apply` removes it once the operation has exited.

### Security

- `gix` 0.91 uses `faster-hex` 2.0 and removes `heapless` 0.8.0 from the
  dependency graph, clearing RUSTSEC-2026-0574 through RUSTSEC-2026-0582.
- `faster-hex` moves to 0.10.1, clearing the unsound AVX2 read advisory
  RUSTSEC-2026-0306.
- `rustix` moves to 1.1.6, clearing the unsound extended-attribute advisory
  RUSTSEC-2026-0486; gitmonger does not call the affected functions.

## 0.1.0 - 2026-09-20

First version. Output is human-readable or one
`gitmonger.result.v1` JSON envelope per command.
