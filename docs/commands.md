# User guide and command reference

Each unit in a plan becomes one commit.

## Preview your first split

From the repository root, use one Bash session.

1. Save the branch and source commit.

   ```console
   git status --short --branch
   split_branch=$(git branch --show-current)
   split_target=$(git rev-parse --verify 'HEAD^{commit}')
   git rev-list --parents -n 1 "$split_target"
   ```

   Stop if there are changes, no current branch or anything besides two commit IDs.

2. Create a plan outside the repository; Bash refuses to overwrite it.

   ```console
   (set -o noclobber; gitmonger plan "$split_target" --strategy dep > ../split.toml)
   ```

   Exit 0 means the draft is ready. On exit 2, fix the reported problems. Stop on other errors.

3. Edit `../split.toml`. Group related changes and review each commit message.
   Review [message defaults](#generated-commit-messages).

4. Check the plan.

   ```console
   gitmonger check ../split.toml
   ```

   On success, explain warnings with `gitmonger --explain <code>`.

5. Preview the split.

   ```console
   gitmonger apply ../split.toml
   ```

   Confirm `applied=false` and matching `split_tree`, `tree` and `original_tree`.
   It writes nothing and skips checks and signing. Stop if commits look wrong.

## Apply the reviewed split

Apply rewrites branch history. Keep Bash open.

1. Choose a trusted test or build command from the README or CI. Checks run
   directly, without a shell. Configure signing if needed. Python imports use a
   separate interpreter; see [Python imports](#python-imports).

2. Confirm status shows only the branch line.

   ```console
   git status --short --branch
   ```

3. Replace the Cargo command with your test command. The saved branch-name and
   HEAD checks must pass before applying the plan.

   ```console
   test "$(git branch --show-current)" = "$split_branch" &&
     test "$(git rev-parse --verify HEAD)" = "$split_target" &&
     gitmonger apply ../split.toml --gate "cargo test --workspace --all-targets --locked" --no-gate-cache --apply
   ```

   A failed check on the base or target exits 5. A failed check on a split commit exits 3.

4. Confirm `apply: ok`, `applied=true`, matching `split_tree`, `tree` and
   `original_tree`, requested check results and `check restored=true`. On failure,
   follow [If a command fails](#if-a-command-fails).

5. Compare with the saved source.

   ```console
   gitmonger verify "$split_target^..HEAD" --against "$split_target"
   ```

   Confirm `verify: ok` and `matches=true`. No signer needed. Use
   `--require-good-signature` for status `G`, or `--allow-unsigned` for unsigned
   history with a warning.

### If a command fails

Keep backup and run refs. Inspect `git status --short`, `git log -1 --oneline`
and `gitmonger backups`. Follow [Safety](#3--safety). Do not retry blindly,
reset or clean.

### Undo a completed split

Undo is optional. Preview with `gitmonger undo`, inspect the selected backup,
then run `gitmonger undo --apply` only when you intend to restore it.

<a name="1--commands"></a>

## 1 — Commands

| Command | Purpose |
| --- | --- |
| `plan [<commit>]` or `plan <base>..<head>` | Draft a commit or range plan; default `HEAD`. |
| `check <plan>` / `explain <plan>` / `order <plan>` | Validate, explain or order dependencies. |
| `hunks <commit-or-range>` | List hunk indices, fingerprints, headers and symbols. |
| `apply <plan>` | Preview; `--apply` publishes after checks. |
| `verify <base>..<head> --against <commit>` | Check trees, coverage, signatures and saved-plan changes. |
| `undo` | Preview restoration of the newest completed run. |
| `backups [--prune] [--keep N]` | List refs; `--prune --apply` prunes. |
| `unlock` | Inspect the lock; `--apply` removes a proven stale lock. |
| `import-todo <todo> --range <base>..<head>` | Convert a rebase todo to a range plan. |
| `import-hc <rewrite> --evidence <log>` | Convert one hc rewrite and matching log to a checked plan. |
| `forge <base>..<head> --base <branch>` | Print review and push commands for inspection. |
| `resolve-jj <change>` / `plan-jj <change>` / `export-jj <plan>` | Resolve jj IDs, draft directory plans or print a checked script. |
| `completions <shell>` / `man` | Generate shell completions or the manual. |

`forge` defaults to GitHub, `origin` and prefix `gitmonger`; set with
`--provider`, `--remote` and `--branch-prefix`. It prints commands, never pushes.
`--independent` cherry-picks each unit with `-S -s` onto the authored base.
Check conflicts.

### Generated commit messages

New Git plans use one subject of at most 50 Unicode scalar values, followed
only by Git trailers. Apply signs with your configured GPG or SSH key and adds
`Signed-off-by` with your Git identity. Preview is unsigned.

In `[policy]`, set `subject_max` to change the limit or `subject_only = false`
to allow prose. `sign` and `signoff` control the signature and trailer
independently. For unsigned Jujutsu export, set both to `false`.

Complete v1 plans and saved audits keep their original policy. Below-HEAD
replay preserves descendant messages and identities. Include any descendant
that needs a new subject or sign-off in the rewrite.

### Planning and assignment

Plans are limited to 8,388,608 bytes (8 MiB).

Supports TOML 1.1 and JSON. Malformed input is a usage error; missing, unknown
or wrongly typed fields fail `plan.schema`. Exit 2 may return a draft to repair.

Plans cover the net diff between endpoint trees. Multi-author ranges need
`[policy] author = "head"`, `"base"` or an identity. Timestamps use source dates,
creation time or a complete author-written schedule; dates are never invented.
Schedules over 16,777,216 bytes fail with `plan.schedule` before parsing. A
target below branch tip allows only a bounded linear suffix. Descendants keep trees,
messages, identities and dates; parents and signatures change.

Published targets warn by default. Apply requires `--published` if the target
appears on multiple remote refs or a non-upstream remote branch; the flag does
not skip the check.

Assign each hunk once. V1 accepts the one-based index and eight lowercase hex
digits from `hunks`, or a positive inclusive new-side line range:

```toml
{ path = "src/lib.rs", index = 2, fingerprint = "deadbeef" }
{ path = "src/lib.rs", lines = "12-14" }
```

JSON uses the same fields:

```json
{"path":"src/lib.rs","index":2,"fingerprint":"deadbeef"}
{"path":"src/lib.rs","lines":"12-14"}
```

Hunk assignment supports unchanged-mode regular text files only. Use whole paths
for additions, deletions, mode changes, binaries, symlinks and gitlinks. See
[plan schema](../schemas/plan.v1.json).

<a name="python-source-probes"></a>

### Python imports

Gitmonger tries `PYTHON`, `python3`, then `python` until it finds an interpreter.
Set `PYTHON` when starting Gitmonger. The import check uses its own interpreter
and only confirms a module loads. Set `PYTHONDONTWRITEBYTECODE=1` to avoid writing `.pyc` files.

<a name="rust-source-probes"></a>

### Rust checks

Direct Cargo `check`, `test` and `build` commands share and then remove a private
session build directory. Cargo config and inherited target settings are overridden;
builds may start cold. Commands using `--target-dir` or `--config` run unchanged
and Gitmonger may be unable to tell whether changed code was checked
(`gate.unprobed`). Cargo metadata, Python imports and TypeScript checks use
`--gate-timeout` (default ten seconds). Timeout makes coverage uncertain but does
not fail the command.

<a name="gates-and-signatures"></a>

### Checks and signatures

`--gate [<cmd>]` selects a saved or explicit check; `--gate-from cargo-check|cargo-test|pytest|npm-build` selects a preset. `--keep-going`,
`--no-gate-cache` and `--gate-timeout <SECONDS>` adjust checks. Commands run as
argv from repository root, without a shell or wrapper; baselines run first.
`cargo-check` covers default targets and members; use
`cargo check --workspace --all-targets --locked` for full coverage. Verify with a
check needs a clean worktree, passing audit and explicit command. Bare
`verify --gate` is invalid. Preview runs no checks; see [Safety](#3--safety).

`--require-good-signature` on `apply --apply` requires configured signing and
status `G`, but does not enable signing. Verify needs no signer.
`--trailer split-from` records the source; `--format json` selects JSON and
`--explain <code>` explains a finding. Completion, manual and explanation need
no repository.

<a name="integration-limits"></a>

### Import limits

`import-hc` reads hc v0.12.2 rewrite/log JSON plus matching
`hc log <parent>..<commit> --json`. Read-only; hc indices start at zero,
Gitmonger indices at one. Inputs over 8 MiB, multiple rewrites and standalone
working-copy plans are unsupported. See the [pinned
fixture](../crates/gitmonger_plan/tests/fixtures/hc_v0_12_2/README.md).

`import-todo` requires every source commit once, even `drop`. It accepts `pick`,
`reword`, `squash`, `fixup` and one-letter forms; merges, control flow and fixup
flags fail. Each changed path goes to its last todo entry, so rebase's patch
sequence is not reproduced.

`churn` groups paths using blame and past changes. Select
Jujutsu with `--jj-command`. `export-jj` supports one Git `HEAD` target,
whole-path units, messages and bodies. It rejects ranges, hunks, author policy,
schedules and checks. Its script checks target and clean state, then runs
`verify`; jj owns metadata.

<a name="2--findings"></a>

## 2 — Findings

`check` reports errors and warnings; warnings alone exit 0. Use finding codes to
choose fixes; see [exit codes](automation.md#2--exit-codes).

| Finding | Action |
| --- | --- |
| `coverage.missing`, `coverage.duplicate`, `coverage.unknown` | Fix gaps, overlaps or paths outside the diff. |
| `hunk.unsupported`, `hunk.stale` | Refresh `hunks` or assign whole paths. |
| `unit.empty`, `order.forward_reference` | Fix the unit or dependency order. |
| `coverage.split_rename`, `coverage.split_structure` | Keep rename pairs or replacements together. |
| `message.body_wrap`, `message.multiline`, `message.style`, `message.subject_too_long` | Fix message formatting or style. |
| `policy.contradiction`, `policy.forbidden_trailer`, `policy.missing_trailer` | Fix signing or trailer policy conflicts. |
| `repo.dirty`, `repo.detached`, `repo.merge_target`, `repo.base_not_parent` | Restore a clean branch and valid base. |
| `repo.target_not_head`, `repo.descendants`, `repo.range_multi_author` | Resolve the unsupported suffix or multi-author range. |
| `repo.provenance`, `repo.branch_moved`, `repo.undo_stale`, `repo.head_changed` | Stop; inspect refs and saved records. |
| `gate.base_failed`, `gate.target_failed` | Exit 5 identifies a failed baseline; check it first. |
| `gate.failed`, `gate.dirtied_working_copy` | Check command failed or changed tracked files. |
| `gate.vacuous` | Check passed, but the changed file is absent from the complete source list. |
| `gate.unprobed` | Gitmonger could not tell whether the command checked this file. |
| `gate.untracked_output`, `gate.orphaned_output`, `gate.timeout`, `gate.cache_read`, `gate.cache_write` | Review output, processes or cache. |
| `gate.interrupted` | After recovery, exit is 128 plus the signal number. |
| `verify.tree_mismatch`, `verify.reparent` | Tree or descendant check failed (exit 4). |
| `verify.signature` | Review signature status and strict/unsigned options. |

For other findings, run `gitmonger --explain <code>`. See the [finding
catalog](../crates/gitmonger_cli/src/findings.rs). Use stable `code` values;
messages change, and `path` and `unit` are optional.

## 3 — Safety

`apply`, `undo` and `backups --prune` preview by default; previews write no state
and run no check or signer. Apply needs a clean branch and publishes only after
plan checks, selected checks, verification and checkout restoration. Apply, undo,
pruning and verify with a check share a lock and adjacent guard across worktrees.

Undo needs a clean working copy, completed run, matching backup and source
record, and branch still at that run. Inspect the preview. Pruning requires
`--prune --apply`; it keeps newest `--keep` slots and newest slots with both ref
kinds per branch (default three). Readable refs with mismatched trees count, but
undo skips them. Review the `undo` choice and prune preview. `--keep 0` selects
all eligible refs.

Checks inherit the launcher's environment and tools. They run serially in the
working copy after base and target baselines, and may change tracked files.
Gitmonger reports and restores these where safe; it lists and keeps untracked and
ignored output. Never clean files to pass. `--gate-timeout` kills a timed-out
command; without it, checks can run indefinitely. Processes holding output get
two seconds after exit. Git calls have output bounds but no timeout; a waiting
signer may outlive Gitmonger.

On Unix, the first signal during checks or planning kills that process group.
Gitmonger stops despite `--keep-going`, restores checkout and releases the lock.
A second signal or one outside those phases may leave recovery state. Signals do
not stop Git calls.

The per-host cache fingerprints selected compiler, Cargo, Rust and C variables
and Cargo config files. `rustc -vV` runs once per session (10-second limit,
4 KiB per output stream). Use `--no-gate-cache` for inputs or tools outside
the fingerprint. If Gitmonger cannot check host or build settings, caching
stops for the session. A
nonzero check result skips saving that run only. A present config file that is
unreadable, over 1 MiB or unparsable disables caching. If the combined size of
selected variable names and values exceeds 1 MiB, caching is disabled too. Notes:
`refs/notes/gitmonger/gate`.

At most 4,096 administrative refs per prefix are read, including symbolic refs.
At 4,096 refs for any prefix, apply refuses new slots; prune first. Pruning
above it fails with `repo.resources`. List refs with
`git for-each-ref refs/gitmonger/`; delete only confirmed stale refs with
`git update-ref -d <ref> <expected-oid>`.

`gitmonger unlock` inspects an interrupted operation. `--apply` removes an
unchanged lock after its owner exits. If unknown, confirm no Gitmonger process
uses the repository on any host or worktree before manual removal.

If check cleanup leaves a tracked edit, recovery stops with `repo.dirty`; `HEAD`
may remain detached at the check commit. Inspect `git status --short`, `git diff`
and `git diff --cached`. Preserve edits before returning to the branch.

A revision can request at most 1,000,000 ancestry steps across `~N` and `^N`
suffixes. Commit objects, including signatures, are limited to 16,777,216 bytes;
larger ones fail before a ref names them. Git subprocess output is capped at
64 MiB stdout and 1 MiB stderr. Each checkout or restoration scan of the working
copy or target tree collects at most 100,000 path records across Git outputs and
retains at most 100,000 dirty paths.

## 4 — Stored state

- Applied plans: `refs/gitmonger/plans/<target-sha>`; `verify` reads the newest record.
- Check notes: `refs/notes/gitmonger/gate`. Inspect with `git notes --ref gitmonger/gate show <tree>`. Old notes are ignored; checks rerun.
- `gitmonger backups` lists recovery refs. Keep them after write or restore failures.
- During writes, `gitmonger-gate.lock` is in the common Git directory. Inspect with `gitmonger unlock`; its adjacent `.guard` coordinates locking. Keep it while Gitmonger may use the repository.

## 5 — Output

Check failures show stage, stdout and stderr. `--format json` sends results to
stdout and diagnostics to stderr. See [JSON fields and draft rules](automation.md#1--json-output).
Exit status is authoritative; help and version stay plain text.

`GITMONGER_LOG` takes the first nonblank value, then `RUST_LOG`; absent or
invalid values use `warn`. Levels are `off`, `error`, `warn`, `info`, `debug`,
`trace`. `info` shows apply phases; `debug` adds subprocess details. Nonempty
`NO_COLOR` disables color.
