# User guide and command reference

Each plan unit becomes one commit. Preview before writing history.

## Preview your first split

Run these steps from the repository root in one Bash session.

1. Confirm a clean branch, then save its name and source commit.

   ```console
   git status --short --branch
   split_branch=$(git branch --show-current)
   split_target=$(git rev-parse --verify 'HEAD^{commit}')
   git rev-list --parents -n 1 "$split_target"
   ```

   Status must show a branch name and no file changes. Stop on detached HEAD
   or if `rev-list` prints anything other than two commit IDs.

2. Create the plan outside the repository. It refuses to overwrite an existing file.

   ```console
   (set -o noclobber; gitmonger plan "$split_target" --strategy dep > ../split.toml)
   ```

   Exit 0 writes a draft. Exit 2 means it needs repair. Inspect findings.
   Stop on other errors.

3. Edit `../split.toml`. Review messages and assignments. Combine or move
   files until each unit makes sense as a commit.

4. Validate the plan and review warnings.

   ```console
   gitmonger check ../split.toml
   ```

   Continue only when the check succeeds. Use `gitmonger --explain <code>` for
   finding details.

5. Preview the split.

   ```console
   gitmonger apply ../split.toml
   ```

   Require `applied=false` and matching `split_tree`, `tree` and
   `original_tree`. Preview changes no repository state and runs no gate or
   signer. Stop if the proposed commits look wrong.

## Apply the reviewed split

Applying changes branch history. Keep the same Bash session through verify.

1. Choose a project test or build command from its README or CI. Use only
   trusted gate commands: gitmonger runs gate arguments directly, without a
   shell. Configure signing first if the plan requires it. Python import probes
   use a separate interpreter, as described in
   [Python source probes](#python-source-probes).

2. Check that only the branch line appears in the status output.

   ```console
   git status --short --branch
   ```

3. Run your test on the reviewed split. Both comparisons must succeed before
   gitmonger moves the branch. Replace the example gate with your test command.

   ```console
   test "$(git branch --show-current)" = "$split_branch" &&
     test "$(git rev-parse --verify HEAD)" = "$split_target" &&
     gitmonger apply ../split.toml --gate "cargo test --workspace --all-targets --locked" --no-gate-cache --apply
   ```

   A saved gate is inert until selected. A failed baseline exits 5. A failed
   split gate exits 3.

4. Require `apply: ok`, `applied=true`, matching `tree`, `split_tree` and
   `original_tree`, successful requested gate results and `gate restored=true`.
   On failure, stop and follow [If a command fails](#if-a-command-fails).

5. Verify against the saved source.

   ```console
   gitmonger verify "$split_target^..HEAD" --against "$split_target"
   ```

   Require `verify: ok` and `matches=true`. Verification uses no signer.
   Add `--require-good-signature` to require status `G`. Use `--allow-unsigned`
   only to audit unsigned history with a warning.

### If a command fails

Stop before the next step. Preserve backup and run refs. Inspect
`git status --short`, `git log -1 --oneline` and `gitmonger backups`. Follow
[Safety](#3--safety). Do not retry blindly, reset or clean.

### Undo a completed split

Undo is optional. Preview with `gitmonger undo`, inspect the selected backup,
then run `gitmonger undo --apply` only when you intend to restore it.

<a name="1--commands"></a>

## 1 — Commands

| Command | Purpose |
| --- | --- |
| `plan [<commit>]` or `plan <base>..<head>` | Draft a plan for a commit or endpoint range. Defaults to `HEAD`. |
| `check <plan>` / `explain <plan>` / `order <plan>` | Validate, explain or check dependency order. |
| `hunks <commit-or-range>` | List hunk indices, fingerprints, headers and symbols. |
| `apply <plan>` | Preview. `--apply` publishes after checks. |
| `verify <base>..<head> --against <commit>` | Audit trees, coverage, signatures and saved-plan drift. |
| `undo` | Preview restoration of the newest completed run. |
| `backups [--prune] [--keep N]` | List refs or preview pruning. `--prune --apply` deletes. |
| `unlock` | Inspect the operation lock. `--apply` removes a provably stale lock. |
| `import-todo <todo> --range <base>..<head>` | Convert a rebase todo to an endpoint plan. |
| `import-hc <rewrite> --evidence <log>` | Convert one hc rewrite and matching log to a checked plan. |
| `forge <base>..<head> --base <branch>` | Print review and push commands for inspection. |
| `resolve-jj <change>` / `plan-jj <change>` / `export-jj <plan>` | Resolve jj IDs, draft directory plans or print a checked script. |
| `completions <shell>` / `man` | Generate shell completion text or the manual. |

`forge` defaults to GitHub, remote `origin` and branch prefix `gitmonger`.
`--provider`, `--remote` and `--branch-prefix` change them. It prints commands
but never pushes. `--independent` emits separate cherry-picks onto the authored
base. Review them because dependent units may conflict.

### Planning and assignment

Plan files are limited to 8,388,608 bytes (8 MiB).

Strategies are `dir`, `dep` and `churn`.

Plans are limited to 8 MiB. TOML 1.1 and JSON are supported. Malformed input is
a usage error. Missing, unknown or wrongly typed fields fail `plan.schema`.
A `plan` draft may exit 2 with repairable findings.

Plans cover the net endpoint-tree diff. Multi-author ranges need
`[policy] author = "head"`, `"base"` or an identity. Timestamps preserve source
dates, use creation time or read a complete author-written schedule. Dates are
never invented. Schedule files are limited to 16,777,216 bytes; larger files
fail with `plan.schedule` before parsing. A target below branch tip permits
only a bounded linear suffix. Descendants retain trees, messages, identities
and dates, while parents and signatures change.

Published targets warn by default. If a target appears on multiple remote refs
or a remote branch other than the current upstream, apply requires
`--published`. The flag does not skip the check.

Assign each hunk exactly once. V1 accepts one-based canonical hunk index plus
the eight lowercase hex digits from `hunks`, or a positive inclusive new-side
line range. Here are TOML examples.

```toml
{ path = "src/lib.rs", index = 2, fingerprint = "deadbeef" }
{ path = "src/lib.rs", lines = "12-14" }
```

JSON uses the same fields.

```json
{"path":"src/lib.rs","index":2,"fingerprint":"deadbeef"}
{"path":"src/lib.rs","lines":"12-14"}
```

Only unchanged-mode regular text files support hunk assignment. Use whole paths
for additions, deletions, mode changes, binaries, symlinks and gitlinks. See the
[plan schema](../schemas/plan.v1.json).

### Python source probes

Probes run separately from gates. Gitmonger tries `PYTHON`, `python3`, then
`python`, falling back only when an executable is missing. Set `PYTHON` in
gitmonger's environment. Gate interpreter settings do not select the probe.
Success proves import only, not tests or coverage. Set
`PYTHONDONTWRITEBYTECODE=1` when launching gitmonger to prevent bytecode.

### Rust source probes

Eligible direct Cargo `check`, `test` and `build` gates share a private
per-session build directory, then remove it. Cargo config and inherited target
directory settings are overridden, so builds may be cold. A gate using
`--target-dir` or `--config` runs unchanged and has incomplete reachability
evidence (`gate.unprobed`). Auxiliary Cargo metadata, Python import and
TypeScript probes use `--gate-timeout`, or ten seconds by default. A timed-out
probe makes reachability incomplete, not the authored gate failed.

### Gates and signatures

`--gate [<cmd>]` selects the saved gate or an explicit command.
`--gate-from cargo-check|cargo-test|pytest|npm-build` selects a preset.
`--keep-going`, `--no-gate-cache` and `--gate-timeout <SECONDS>` change gate
behavior. Commands run as argv from repository root, with no shell or wrapper.
Baselines run first. `cargo-check` covers default targets and members. Use
`cargo check --workspace --all-targets --locked` for full coverage.
Gated verify requires a clean worktree, passing audit and explicit gate. Bare
`verify --gate` is invalid. Preview runs no gates. Cache limits are in
[Safety](#3--safety). Bypass caching when tools or environment are not keyed.

`--require-good-signature` on `apply --apply` requires configured signing and
status `G`. It does not enable signing. Verify reads signatures without a
signer. `--trailer split-from` adds provenance. `--format json` selects JSON.
`--explain <code>` explains a finding. Completion, manual and explanation
commands need no repository.

### Integration limits

`import-hc` accepts hc v0.12.2 rewrite/log JSON with matching evidence from
`hc log <parent>..<commit> --json`. It is read-only. Indices are zero-based in
hc and one-based in gitmonger. Inputs are limited to 8 MiB; multiple rewrites
and standalone working-copy plans are unsupported. See the [pinned
fixture](../crates/gitmonger_plan/tests/fixtures/hc_v0_12_2/README.md).

`import-todo` requires every source commit once, including `drop`. It accepts
`pick`, `reword`, `squash`, `fixup` and one-letter forms. It rejects merge or
control flow and fixup flags. Net endpoint coverage assigns each changed path
to its last todo entry. It does not reproduce rebase's patch sequence.

`churn` uses blame and co-change history as grouping hints, not build evidence.
Use `--jj-command` to select the Jujutsu executable.
`export-jj` supports one target at Git `HEAD`, whole-path units, messages and
bodies. It rejects ranges, hunks, signing or author policy, schedules and
gates. Its script checks target and clean state, then runs `verify`. jj owns
metadata and unsigned output fails the final signature audit.

<a name="2--findings"></a>

## 2 — Findings

`check` reports errors and warnings. Warnings alone exit 0. Use a finding code
to choose a fix, and the [exit codes](automation.md#2--exit-codes) to handle a failed command.

| Finding | Action |
| --- | --- |
| `coverage.missing`, `coverage.duplicate`, `coverage.unknown` | Fix assignment gaps, overlaps or paths outside the endpoint diff. |
| `hunk.unsupported`, `hunk.stale` | Refresh `hunks` or assign the whole path. |
| `unit.empty`, `order.forward_reference` | Revise the unit or dependency order. |
| `coverage.split_rename`, `coverage.split_structure` | Keep the rename pair or replacement together. |
| `message.body_wrap`, `message.multiline`, `message.style`, `message.subject_too_long` | Resolve message formatting or style issues. |
| `policy.contradiction`, `policy.forbidden_trailer`, `policy.missing_trailer` | Resolve signing or trailer policy conflicts. |
| `repo.dirty`, `repo.detached`, `repo.merge_target`, `repo.base_not_parent` | Restore clean branch and base preconditions. |
| `repo.target_not_head`, `repo.descendants`, `repo.range_multi_author` | Resolve unsupported suffix or range authorship. |
| `repo.provenance`, `repo.branch_moved`, `repo.undo_stale`, `repo.head_changed` | Stop and inspect refs and stored evidence. |
| `gate.base_failed`, `gate.target_failed` | Baseline failed; exit 5, no unit blamed. |
| `gate.failed`, `gate.vacuous`, `gate.dirtied_working_copy` | Gate failed, lacks reachability evidence or changed tracked files. |
| `gate.unprobed`, `gate.untracked_output`, `gate.orphaned_output`, `gate.timeout`, `gate.cache_read`, `gate.cache_write` | Review missing evidence, retained output, leftover processes or cache. |
| `gate.interrupted` | Signal stopped the operation after recovery; exit 128 plus signal. |
| `verify.tree_mismatch`, `verify.reparent` | Tree or descendant audit failed; exit 4. |
| `verify.signature` | Review signature status and strict/unsigned options. |

For other findings, run `gitmonger --explain <code>`. See the [finding
catalog](../crates/gitmonger_cli/src/findings.rs). Automation should branch on
stable `code`, not message or optional `path` and `unit`.

## 3 — Safety

`apply`, `undo` and `backups --prune` preview by default. Preview writes no
repository state and runs no gate or signer. Apply requires a clean working
copy on a branch. It publishes only after plan checks, selected gates,
verification and checkout restoration. Apply, undo, pruning and gated verify
share a lock and adjacent guard across linked worktrees.

Undo requires a clean working copy, completed run with matching backup and
provenance, and a branch still at that run. Inspect its preview first. Pruning
deletes only with `--prune --apply`. It keeps the newest `--keep` slots and
the newest `--keep` slots with both ref kinds per branch. Default is three.
Readable backup/run refs with mismatched trees can consume this retention even
though undo skips them. Review `undo` selection and the prune preview before
deleting. `--keep 0` selects every eligible ref.

Gates inherit the launcher's environment and host tools. They run serially in
the working copy after base and target baselines. A gate may change tracked
files. Gitmonger reports changes and restores them where safe. Untracked and
ignored output is listed and kept. Never clean away files to make a gate pass.
`--gate-timeout` kills a
timed-out gate. Without it, gates can run indefinitely. When a gate exits,
processes that still hold its output get two seconds to finish. Git calls have
output bounds but no timeout. A waiting signer may outlive gitmonger.

A second signal, or one outside those phases, may leave recovery state. Git calls
are not stopped by an interrupt.

Gate cache is host-scoped and fingerprints selected compiler, Cargo, Rust and
C tool variables plus Cargo config files. The `rustc -vV` probe runs once per
session with a 10-second limit and 4 KiB output captures. Cache fingerprints
do not cover every environment input or tool binary. Use `--no-gate-cache` when
an unkeyed input may affect results. A failed, timed-out or incomplete compiler
probe disables caching. If a configuration file exists but cannot be read,
exceeds 1 MiB or cannot be parsed, gitmonger skips
the cache. Caching also stops if the names and values of those variables
together exceed 1 MiB, then skips cache writes. Cache notes are stored at
`refs/notes/gitmonger/gate`.

Administrative refs are read at most 4,096 per prefix, symbolic refs included.
Apply refuses to add a slot once any of them already holds 4,096 refs,
so prune before reaching the cap. Above it, pruning fails with `repo.resources`.
List refs with `git for-each-ref refs/gitmonger/`. Delete only a confirmed
stale ref with `git update-ref -d <ref> <expected-oid>`.

Run `gitmonger unlock` to inspect an interrupted operation. `--apply` removes
an unchanged lock whose owner has exited. If the owner is unknown, confirm
that no gitmonger process uses the repository on any host or worktree before
manually removing the reported lock.

A revision may request at most 1,000,000 ancestry steps, summed across its `~N`
and `^N` suffixes. Each created commit object, signature included, is limited
to 16,777,216 bytes; a larger object fails before any ref names it. Git
subprocesses use output bounds. Their stdout is capped at 64 MiB and stderr at
1 MiB. Each checkout or restoration scan of the working copy or a target tree
collects at most 100,000 path records in total across its Git outputs and
retains at most 100,000 dirty paths.

## 4 — Stored state

- Applied plans are stored at `refs/gitmonger/plans/<target-sha>`. `verify`
  reads the newest record when present.
- Gate notes use `refs/notes/gitmonger/gate`. Inspect with
  `git notes --ref gitmonger/gate show <tree>`. Older note versions miss and
  rerun gates.
- `gitmonger backups` lists recovery refs. Preserve them after write or
  restoration failures.
- `gitmonger-gate.lock` is in the common Git directory during writes. Inspect
  leftovers with `gitmonger unlock`. Its adjacent `.guard` coordinates locking.
  Keep the guard while gitmonger may use the repository.

## 5 — Output

On gate failure, human output shows the failed stage and its stdout and stderr.
`--format json` sends the result to stdout and diagnostics to stderr. See the
[JSON fields and draft rules](automation.md#1--the-json-envelope).
Exit status is authoritative. Help and version stay plain text.

`GITMONGER_LOG` overrides `RUST_LOG`. Unset or empty means `warn`. Levels are
`off`, `error`, `warn`, `info`, `debug` and `trace`. `info` shows apply phases,
while `debug` adds subprocess details. `NO_COLOR` disables terminal color.
