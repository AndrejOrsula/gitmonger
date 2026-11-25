# User guide and command reference

Each **plan** unit becomes one commit.

## Preview your first split

From the repository root, preview one non-merge `HEAD` commit.

1. Confirm a clean working copy, attached branch and one parent:

   ```console
   git status --short
   git branch --show-current
   git rev-list --parents -n 1 HEAD
   ```

   Expect no status output, a branch name and exactly two IDs. Stop otherwise.

2. Create a plan outside the repository at a fresh path. This Bash command
   refuses to overwrite an existing file:

   ```console
   (set -o noclobber; gitmonger plan --strategy dep > ../split.toml)
   ```

   Exit 0 writes an editable TOML draft. On exit 2, inspect findings and repair
   the draft; stop on other errors.

3. Edit `../split.toml`: review messages and assignments, then move files or
   combine units until each commit makes sense alone.

4. Check the plan and review warnings:

   ```console
   gitmonger check ../split.toml
   ```

   Continue only on `check: ok`. Use `gitmonger explain ../split.toml` or
   `gitmonger --explain <finding-code>` to inspect details.

5. Preview the plan:

   ```console
   gitmonger apply ../split.toml
   ```

   Expect `applied=false`, `unsigned_preview=true`, and matching `split_tree`,
   `tree` and `original_tree`. Preview is read-only and runs no gate or signer.
   Stop if the proposed commits look wrong.

## Apply the reviewed split

Applying changes branch history. Use a Bash-compatible shell, keep it open
through verification, and confirm the plan still names the previewed source.

1. Choose the project test or build command from its README or CI. A gate runs
   on the base, target and proposed commits. Signing follows the plan and Git
   configuration; configure it before apply if needed. For Python, the separate
   [source probe](#python-source-probes) uses its own interpreter.

2. Confirm the reviewed source remains clean and at `HEAD`; save its target and
   parent IDs:

   ```console
   git status --short
   git branch --show-current
   git rev-list --parents -n 1 HEAD
   split_target=$(git rev-parse --verify 'HEAD^{commit}')
   split_base=$(git rev-parse --verify "$split_target^")
   ```

   Require no status output, a branch name, exactly two IDs, and a target
   matching the preview’s `source`. Stop if any check differs.

3. Run the gate and explicitly apply. Replace the example with your project’s
   command:

   ```console
   gitmonger apply ../split.toml --gate "cargo test --workspace --all-targets --locked" --no-gate-cache --apply
   ```

   Preview never runs a gate. Apply runs one only when selected by `--gate` or
   another gate option. A failed baseline exits 5; a failed split-unit gate
   exits 3.

4. Require `apply: ok`, `applied=true`, matching `tree`, `split_tree` and
   `original_tree`, successful requested gate results, and `gate restored=true`.
   On failure, stop and follow [If a command fails](#if-a-command-fails).

5. Verify signed history against the saved source IDs:

   ```console
   gitmonger verify "$split_base..HEAD" --against "$split_target"
   ```

   Require `verify: ok` and `matches=true`. Verification checks existing
   signatures without a signer; add `--require-good-signature` for status `G`.
   Unsigned history is rejected by default: use `--allow-unsigned` to audit it
   with unsigned commits warned. With signing disabled, apply’s final tree proof
   remains the applicable evidence.

### If a command fails

Stop before the next step. If state was not restored, preserve backup and run
refs. Inspect `git status --short`, `git log -1 --oneline` and `gitmonger backups`; follow [Safety](#3--safety). Do not retry blindly, reset or clean.

### Undo a completed split

Undo is separate and optional. Preview with `gitmonger undo`, inspect the
selected backup, and run `gitmonger undo --apply` only when you intend to
restore it.

<a name="1--commands"></a>

## 1 — Commands

### Plan and review

| Command | Purpose |
| --- | --- |
| `plan [<commit>]` or `plan <base>..<head>` | Draft a plan for a commit or endpoint range; defaults to branch `HEAD`. |
| `check <plan>` / `explain <plan>` / `order <plan>` | Validate, render, or report dependency-order violations without editing the plan. Format follows `.toml` or `.json`. |
| `hunks <commit-or-range>` | Show hunk indices, fingerprints, headers and enclosing symbols for hunk assignments. |

### Apply and recovery

| Command | Purpose |
| --- | --- |
| `apply <plan>` | Preview the split; `--apply` publishes it after verification. |
| `verify <base>..<head> --against <commit>` | Audit a series' tree, changed-path coverage, signatures and saved-plan drift; an explicit gate is optional. `--allow-unsigned` warns on unsigned commits. |
| `undo` | Preview restoration of the newest completed run. |
| `backups [--prune] [--keep N]` | List recovery refs or preview pruning; `--prune --apply` deletes. Default retention is three slots and three completed pairs per branch. |
| `unlock` | Inspect the operation lock; `--apply` removes it only when its owner has provably exited. |

### Optional integrations

| Command | Purpose |
| --- | --- |
| `import-todo <todo> --range <base>..<head>` | Convert a bounded rebase todo to an editable endpoint plan. |
| `import-hc <rewrite> --evidence <log>` | Convert one hc rewrite and its matching log to a checked plan. |
| `forge <base>..<head> --base <branch>` | Print branch, push and review-request commands for the caller to inspect and run. `--provider github\|gitlab` (default `github`) selects the review syntax, `--remote` (default `origin`) the push remote and `--branch-prefix` (default `gitmonger`) the generated branch names. |
| `resolve-jj <change>`, `plan-jj <change>`, `export-jj <plan>` | Resolve jj IDs, draft directory plans, or print a checked whole-path script. `--jj-command <path>` (default `jj`) names the executable, which runs directly. |

### Utilities

| Command | Purpose |
| --- | --- |
| `completions <shell>`, `man` | Generate shell completion text or the root manual. |

### Planning and assignment

Plan files are limited to 8,388,608 bytes (8 MiB). Larger files fail with
`plan.resources` before parsing. TOML uses 1.1,
including multiline inline tables, trailing commas, `\e` and `\xHH`; malformed
TOML/JSON is a usage error, while missing, unknown or wrongly typed fields fail
`plan.schema`. A `plan` draft may exit 2 with repairable findings.

V1 hunks use exactly one of these strict forms:

- Indexed: `{ path = "src/lib.rs", index = 2, fingerprint = "deadbeef" }` (TOML)
  or `{"path":"src/lib.rs","index":2,"fingerprint":"deadbeef"}` (JSON). The
  one-based index addresses that path's canonical zero-context hunks;
  fingerprint is the eight lowercase hex digits from `gitmonger hunks`.
- Line range: `{ path = "src/lib.rs", lines = "12-14" }` (TOML) or
  `{"path":"src/lib.rs","lines":"12-14"}` (JSON). This is a positive inclusive
  new-side range resolved to an index at check time.

Mixed, incomplete, unknown or invalid hunk fields fail. Hunk assignment supports
only unchanged-mode regular text files; additions, deletions, mode changes,
binaries, symlinks and gitlinks need whole-path assignment. Assign every hunk
exactly once. See the [plan schema](../schemas/plan.v1.json).

Plans cover the net endpoint-tree diff, not the union of range commits.
Multi-author ranges require `[policy] author = "head"`, `"base"` or an identity.
`timestamps` may preserve source dates, use creation time or read a complete
author-written schedule; dates are never invented. Schedule files are limited to
16,777,216 bytes; larger files fail with `plan.schedule` before parsing.

Published targets warn by default. If a target is reachable from multiple remote
refs or a remote branch other than the current upstream, apply requires
`--published`; the flag does not skip the check. The check reads at most 65,536
refs under `refs/remotes/` (including symbolic refs), then walks from their tips
and the target's parents, newest first, until each reachable commit is expanded
or is an ancestor of the target. Long-diverged branches extend the walk. Shallow
commits have no parents, as in Git. More refs or over 1,000,000 walked commits
fail `repo.resources`, exit 5, rather than claim unpublished. Old, far-behind or
unrelated refs such as `gh-pages` can exhaust the walk. List candidates oldest
first with `git for-each-ref --sort=committerdate refs/remotes/`. Remove only
refs known not to contain the target with `git branch -r -d <remote>/<branch>`;
deletion removes publication evidence, and fetch restores the ref unless its
refspec is narrowed.

Range plans retain inherited `Co-authored-by` trailers; they count toward
`policy.body_wrap` (default 80). Check/explain may find an overlong inherited
line absent from the draft; review it and raise `body_wrap` if needed.

A target below branch tip is allowed only with a bounded linear suffix.
Descendants keep trees, messages, identities and dates, while parents and
signatures change. Merges, unrelated targets and exhausted bounds fail.

### Python source probes

Probes use a separate process. Gitmonger tries `PYTHON`, then `python3`, then
`python`; it falls back only when an executable is missing, not after an import
failure. The gate interpreter does not choose the probe; set `PYTHON` in
gitmonger's environment. Each file is imported by path with repository root,
existing `src`, then its own directory prepended to import paths. Success proves
import only, not tests or coverage. Set `PYTHONDONTWRITEBYTECODE=1` when
launching gitmonger to prevent bytecode; gate `-B` does not affect the probe.

### Rust source probes

Eligible direct Cargo `check`, `test` and `build` gates share a private
per-session build directory via `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR` and
`CARGO_BUILD_BUILD_DIR`; sequential stages reuse it, then remove it. Cargo
config and inherited directory settings are overridden, so builds may be cold.
Removal failure logs the path; delete it manually. If gate argv includes
`--target-dir` or `--config`, it runs unchanged and reachability evidence is
incomplete (`gate.unprobed`).

### Gates and signatures

`--gate [<cmd>]`, `--gate-from cargo-check|cargo-test|pytest|npm-build`,
`--keep-going`, `--no-gate-cache` and `--gate-timeout <SECONDS>` select gate
behavior. Commands split into argv and run directly from repository root,
without shell or wrapper. Bare `--gate` selects `[policy] gate`; an explicit
command/preset overrides it. Saved gates are inert until selected. Preview runs
no gates. Gated verify requires a clean worktree, passing audit and explicit
command/preset; it reads but never writes cache notes. Bare `verify --gate` is
invalid. Baselines run first; failure exits 5 without blaming a unit.
`cargo-check` covers default targets/members; use `cargo check --workspace --all-targets --locked` for full coverage. Cache limits are in
[Safety](#3--safety); bypass cache when unkeyed tools or environment change.

`--require-good-signature` on `apply --apply` requires configured signing and
status `G`; it does not enable signing. Verify checks existing signatures
without a signer and requires `G` with that flag. `--trailer split-from` opts
into provenance. `--format json` selects the envelope; `--explain <code>`
explains a finding. Completion, manual and explanation commands need no
repository. absorb-smoke uses a disposable fixture and does not prove signed-history
acceptance.

### Integration limits

`import-hc` accepts hc v0.12.2 rewrite/log JSON with complete matching evidence
from `hc log <parent>..<commit> --json`. It is read-only; empty hunk selections
mean whole-path assignment. hc indices are zero-based; gitmonger indices are
one-based. Inputs are limited to 8 MiB; multiple rewrites and standalone working-copy
plans are unsupported; see the [pinned
fixture](../crates/gitmonger_plan/tests/fixtures/hc_v0_12_2/README.md).

- `import-todo` requires each source commit once, including `drop`. It accepts
  `pick`, `reword`, `squash`, `fixup` and one-letter forms; rejects other
  commands, merge/control flow and fixup flags. Net endpoint coverage assigns
  each changed path to its last todo entry. It does not reproduce rebase's patch
  sequence.
- `churn` uses bounded base blame and co-change history as grouping hints, not
  build evidence.
- `forge --independent` prints separate cherry-picks onto the authored base,
  which must match the range base; dependent units may conflict. Review commands
  before running.
- `export-jj` supports one target at Git `HEAD`, whole-path units, messages and
  bodies. It rejects ranges, hunks, explicit signing/author policy, schedules
  and gates. The script checks target and clean worktree, then runs `verify`; it
  has no rollback or per-step gate. jj owns metadata; unsigned output fails
  final signature audit.

`cargo dev absorb-smoke [EXECUTABLE]` checks the absorb integration in a disposable repository.

<a name="2--findings"></a>

## 2 — Findings

`check` is read-only and required before apply. Errors fail; warnings alone exit
0\.

| Exit | Meaning |
| --- | --- |
| `0` | Success |
| `1` | Usage error or unreadable/malformed plan |
| `2` | Parseable plan failed schema/checks |
| `3` | Split-unit gate failed |
| `4` | Tree, signature or descendant verification failed |
| `5` | Repository unsuitable, including base/target gate failure |
| `129`, `130`, `143` | `SIGHUP`, `SIGINT`, `SIGTERM` (128 plus signal) |

Common findings:

| Code | Meaning and action |
| --- | --- |
| `coverage.missing`, `coverage.duplicate`, `coverage.unknown` | Assignment gap, overlap or path outside endpoint diff; fix path/hunk coverage. |
| `hunk.unsupported`, `hunk.stale` | Hunk unsupported or fingerprint changed; refresh `hunks` or assign whole path. |
| `unit.empty` | No effective paths/hunks; revise or remove unit. |
| `order.forward_reference` | Dependency order fails; reorder or combine units. |
| `coverage.split_rename`, `coverage.split_structure` | Rename pair or replacement leaves split; keep together. |
| `order.cycle`, `order.unresolved`, `coverage.split_pair`, `repo.target_published` | Warnings; review order/pair or published-target rule above. |
| `message.*`, `policy.*` | Message, trailer or signing policy conflict; edit message/policy. |
| `repo.dirty`, `repo.detached`, `repo.merge_target`, `repo.base_not_parent` | Clean branch/base precondition fails; restore the expected state. |
| `repo.target_not_head`, `repo.descendants`, `repo.range_multi_author` | Resolve unsupported suffix or range authorship. |
| `repo.provenance`, `repo.branch_moved`, `repo.undo_stale`, `repo.head_changed` | Stored evidence or ref changed; stop and inspect state. |
| `gate.base_failed`, `gate.target_failed` | Baseline failed; exit 5, no unit blamed. |
| `gate.failed`, `gate.vacuous`, `gate.dirtied_working_copy` | Unit gate failed, reachability absent or tracked files changed; exit 3. |
| `gate.unprobed`, `gate.untracked_output`, `gate.orphaned_output`, `gate.timeout`, `gate.cache_read`, `gate.cache_write` | Warnings: review missing evidence; untracked output is listed and kept; inspect leftover processes, timeout or cache status. |
| `gate.interrupted` | Signal stopped the gate after restoration; exit 128 plus signal. |
| `verify.tree_mismatch`, `verify.reparent` | Tree or descendant audit failed; exit 4. |
| `verify.signature` | `N` fails unless `--allow-unsigned` (then warns); `B`/unknown fail; `E/U/X/Y/R` warn normally, fail strict. `--allow-unsigned` conflicts with `--require-good-signature`. |
| `todo.*`, `hc.*`, `churn.*`, `jj.*`, `forge.*`, `admin.*` | Command-specific; run `gitmonger --explain <code>`. |

The [finding catalog](../crates/gitmonger_cli/src/findings.rs) lists all codes.
Automation should branch on stable `code`, not message or optional
`path`/`unit`.

## 3 — Safety

`apply`, `undo` and `backups --prune` preview unless given `--apply`. Apply
requires a clean working copy on a branch; it reserves a backup, advances a run
ref as commits are created, then publishes only after plan validation, requested
gates, final-tree proof and restoration. Each created commit object, signature
included, is limited to 16,777,216 bytes; a larger one fails with
`repo.resources` before any ref names it. Gitmonger checks unsigned and
gix-signed commits before writing. A rejected Git-signed object remains
unreachable until Git garbage-collects it.
Previews change no repository state and run no gate or signer. Apply, undo,
pruning and gated verify share a lock in the common Git directory, including
across linked worktrees.

A revision may request at most 1,000,000 ancestry steps, summed across its `~N`
and `^N` suffixes, and may not search commit messages with `:/text` or
`^{/text}`, because resolution walks history before any other limit applies. These fail with `repo.resources`, exit 5;
use an object ID or ref.

Git subprocesses use `LC_ALL=C`, `LANGUAGE=C`, no terminal prompt and no
repository redirects such as `GIT_DIR` or `GIT_INDEX_FILE`. Their stdout is
capped at 64 MiB and stderr at 1 MiB. Each checkout or restoration scan of the working copy or a target tree
collects at most 100,000 path records in total across its Git outputs and
retains at most 100,000 dirty paths. Exceeding the cap reports `repo.resources`.
Gitmonger and Git read system, global, repository and `GIT_CONFIG_COUNT` settings;
`GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM` and
`GIT_CONFIG_PARAMETERS` are ignored so signing and verification use matching
configuration.

Gates run serially in the working copy after base and target baselines, each in
its own Unix process group. When a gate exits, processes that still hold its
output get two seconds to finish (`gate.orphaned_output`), then the group is
killed.
Tracked changes are reported and restored with original `HEAD` where safe.
Untracked and ignored output is listed, never removed or snapshotted; changes to
pre-existing such files are not restored. `--gate-timeout` kills a timed-out
group; that stage fails with its normal exit code and `gate.timeout`. Without
the option a gate may run indefinitely.

Auxiliary Cargo metadata, Python import and TypeScript probes use
`--gate-timeout`, or ten seconds by default. A Unix timeout kills the probe
group and marks reachability incomplete (`gate.unprobed`), without turning a
successful authored gate into `gate.failed`.

Gate-cache notes are host-scoped. Their fingerprint includes `rustc -vV`'s
`release:`, `commit-hash:` and `host:` plus the sorted names and values of
`RUSTFLAGS`, `CARGO`, `RUSTUP_TOOLCHAIN`, `LD_PRELOAD`; all `CARGO_*`, `RUSTC*`
and `RUSTDOC*`; and the `cc` crate's `CC`, `CFLAGS`, `CXX`, `CXXFLAGS`, `AR`,
`ARFLAGS` variants (target/host prefixes and underscore suffixes). It excludes
similarly named variables such as `CCACHE_DIR`. It also includes paths and
contents of `.cargo/config.toml` and `.cargo/config` from the repository root
through its ancestors, then `CARGO_HOME` (default `~/.cargo`); relative
`CARGO_HOME` resolves from the repository root. Same-fingerprint notes are
required; older formats or different fingerprints miss and rerun gates. The
compiler is `RUSTC`, `CARGO_BUILD_RUSTC`, effective `[build].rustc`, then
`rustc`; selection follows Cargo precedence (`config` before `config.toml` in a
directory, nearest directory first, Cargo home last). It runs once per session
from the root with a 10-second limit and 4 KiB output captures. Missing Rust records
`absent`; a build without Git commit records `unknown`.

A failed, timed-out or incomplete compiler probe disables caching with
`gate.cache_read`. The same applies if the names and values of those variables
together exceed 1 MiB, or if a compiler path cannot be resolved (including
relative `[build].rustc` with directory components). If a configuration file
exists but cannot be read, exceeds 1 MiB or cannot be parsed, gitmonger also
skips the cache. Top-level `include`, or `--config` or `-C` before `--` on a
direct Cargo command, disables caching because those inputs are outside the
fingerprint.

**Host environment.** Gates inherit the launcher environment and host tools.
Global Cargo flags, wrappers, C toolchain variables, `LD_PRELOAD` and locale can
change results. The fingerprint covers only variables listed above and
identifies tools by their variable values, not binaries. Cargo/rustup set
`CARGO`, `CARGO_HOME` and `RUSTUP_TOOLCHAIN`; `cargo run` adds
`CARGO_MANIFEST_DIR` and `CARGO_PKG_*`, so launch paths may use different notes.
For CI differences, unset `LD_PRELOAD`; bypass cache for other unkeyed inputs.

On shared hosts, set `CARGO_BUILD_JOBS` and `RUST_TEST_THREADS` when launching
gitmonger; gates inherit them. `CARGO_BUILD_JOBS` is fingerprinted, so a
different value misses cache.

Even a signal during the last gate prevents publication. A second
signal, or a first outside those phases, exits immediately and may leave
recovery state. Git calls have output bounds but no timeout, and interrupts do
not stop them: a waiting signer such as `git commit-tree -S` may outlive
gitmonger. End a lingering process by PID, then inspect recovery state.

`gate.restored == true` means only that the gate checkout was restored;
successful `undo --apply` reports `applied == true`. Undo requires a clean
working copy, a completed run with matching backup and provenance, and a branch
still naming that run. Inspect its preview before applying. `backups --prune`
previews and `--prune --apply` deletes. Per branch it retains the newest
`--keep` slots and completed backup/run pairs; failed run-only slots cannot
displace the newest undoable pair. `backups --apply` alone is invalid; `--keep 0` selects all matching slots.

Administrative refs are read at most 4,096 per prefix, symbolic refs included.
`undo` and `backups` read backup, run and reparent prefixes; `apply --apply`
reads the same prefixes and refuses to add a slot once any of them already holds
4,096 refs, keeping the inventory readable; `verify` reads reparent receipts.
Exceeding the cap fails with `repo.resources`, exit 5, before refs change. Prune
beforehand; if already over cap, pruning cannot run: list `refs/gitmonger/` and
delete stale refs with `git update-ref -d <ref>`.

After apply, verify or undo fails to restore state, or reports `gate.restored == false`, keep backup/run refs and stop. Inspect branch, `HEAD`, worktree and
`gitmonger backups`; do not blindly retry, reset or clean. A forced exit during
a gate can require manual recovery. `forge` prints commands but never pushes.

A killed operation can leave `repo.gate_lock`. `unlock` reports its recorded
PID, process start time, boot ID, host and PID namespace as `running`, `exited`
or `unknown`. `unlock --apply` removes it only when the owner is provably
`exited` and the lock is unchanged; otherwise it exits 5 and keeps it. Unknown
includes another host/namespace, unavailable process info, or an older lock
without identity. Delete an unknown lock manually only after confirming no
gitmonger process uses the repository from any worktree or host; preview prints
the lock path.

## 4 — Stored state

- **Plans:** Applied plans live at `refs/gitmonger/plans/<target-sha>`; `verify`
  reads the newest record when present.

- **Gate cache:** Notes live at `refs/notes/gitmonger/gate`; inspect one with
  `git notes --ref gitmonger/gate show <tree>`. Use `--no-gate-cache` to bypass
  them. Version-five notes are keyed by tree, gate argv and the host fingerprint
  in [Safety](#3--safety); older versions miss. Other tools, environment,
  metadata and refs are outside the key. Notes are not read or extended past a
  notes tree, root or fanout subtree over 1 MiB, or when a read/write would load
  more than 64 MiB of notes trees. The command reports `gate.cache_read` or
  `gate.cache_write`, leaves the notes ref and object store unchanged, and runs
  the gate. Git and gitmonger keep trees small by moving notes into fanout
  subtrees.

- **Recovery:** `gitmonger backups` lists backup and run refs. Preserve them
  after write or restoration failures.

- **Operation lock:** `gitmonger-gate.lock` in the common Git directory exists
  only during a write operation; inspect leftovers with `gitmonger unlock`. The
  adjacent `gitmonger-gate.lock.guard` coordinates lock operations and remains
  afterward. Never delete or replace the guard while a gitmonger process may use
  the repository; that can break mutual exclusion.

## 5 — Output

Human output shows units/summary and the first failing unit with a reproduction
command. `--format json` emits a versioned envelope to stdout; diagnostics go to
stderr. Fields are `schema`, `command`, `ok`, `findings` and `summary`; draft
commands also include `plan`. Exit status is authoritative; help/version stay
plain text.

`GITMONGER_LOG` overrides `RUST_LOG`; unset/empty means `warn`. Filters are
comma-separated levels or `target=level` (`off`, `error`, `warn`, `info`,
`debug`, `trace`); targets match prefixes. Without a bare level, unnamed targets
are silent. Span filters are unsupported. Invalid filters fall back to `warn`
without reading `RUST_LOG` and warn once. `info` shows apply phases/durations;
`debug` adds subprocess supervision. Logs have no timestamps and use color only
on terminal stderr when `NO_COLOR` is unset/empty.
