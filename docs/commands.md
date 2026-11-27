# User guide and command reference

Each plan unit becomes one commit.

## Preview your first split

1. In Bash, record your branch and source commit from the repository root.

   ```sh
   git status --short --branch
   split_branch=$(git branch --show-current)
   split_target=$(git rev-parse --verify 'HEAD^{commit}')
   git rev-list --parents -n 1 "$split_target"
   ```

   Stop unless the branch is clean and the last line shows exactly two IDs (commit and parent). Do not use detached `HEAD`.

2. Save the draft outside the repository. Bash protects an existing `../split.toml`.

   ```sh
   (set -o noclobber; gitmonger plan "$split_target" --strategy dep > ../split.toml)
   ```

   Edit the units and messages. On exit 2, repair the draft if present. Stop on other errors.

3. Check the draft and preview the split.

   ```sh
   gitmonger check ../split.toml && gitmonger apply ../split.toml
   ```

   Review warnings and commits. Confirm `applied=false` and that `split_tree`, `tree` and `original_tree` match.

## Apply the reviewed split

In the same Bash session, confirm `git status --short --branch` shows only the branch line. Choose a trusted project check for the command below. Apply uses your [signing settings](#generated-commit-messages).

```sh
test "$(git branch --show-current)" = "$split_branch" &&
  test "$(git rev-parse --verify HEAD)" = "$split_target" &&
  gitmonger apply ../split.toml --gate "cargo test --workspace --all-targets --locked" --no-gate-cache --apply
```

Confirm `apply: ok`, `applied=true`, matching trees, the requested check results and `check restored=true`. [Stop on failure](#if-a-command-fails). Verify the result against the saved source.

```sh
gitmonger verify "$split_target^..HEAD" --against "$split_target"
```

Confirm `verify: ok` and `matches=true`.

### If a command fails

Keep backup and run refs. Inspect `git status --short`, `git log -1 --oneline` and `gitmonger backups`. Preserve local edits before retrying. See [recovery steps](#3--safety).

### Undo a completed split

`gitmonger undo` previews the newest completed run. Inspect the backup and [undo preconditions](#3--safety) before running `gitmonger undo --apply`.

## JSON output

`--format json` writes one `gitmonger.result.v1` object to stdout. Diagnostics go to stderr. Help and version use plain text. Capture stdout, stderr and exit status separately. Reject malformed envelopes and any `ok` value inconsistent with the exit status.

Read `schema`, `command`, `ok`, `findings` and `summary` from every result. Identify problems by [finding code](#2--findings). Success is exit 0 with `ok: true`, including for `check` and `explain`.

| Command | Result fields |
| --- | --- |
| `plan`, `plan-jj`, `import-todo`, `import-hc` | A `plan` on success. Exit 2 has `ok: false` and may include a repairable draft. |
| `apply` preview | `applied: false`, `unsigned_preview: true`, `gate: null`. |
| `apply --apply` | `applied: true`, `unsigned_preview: false`. Inspect tree and check results. |
| `verify` | `matches: true`. |
| `undo --apply` | `applied: true` and the intended commit in `to`. |

JSON and TOML plans use the same fields. See the [plan schema](../schemas/plan.v1.json).

## Exit codes

| Exit | Meaning |
| --- | --- |
| 0 | Success, possibly with warnings |
| 1 | Usage error or unreadable input |
| 2 | Invalid plan or malformed/unsupported input |
| 3 | Requested check failed, e.g. on a split commit |
| 4 | Tree, signature or descendant verification failed |
| 5 | Unsuitable repository state, including failed base or target checks |
| 129, 130, 143 | Interrupted by SIGHUP, SIGINT or SIGTERM |

## Developer tools

- `cargo dev links --check` checks local links and anchors in up to 256
  files per run (including targets read for anchors), 1 MiB per file and 8 levels
  under `docs/`.

## 1 — Commands

| Command | Purpose |
| --- | --- |
| `plan [<commit>]` or `plan <base>..<head>` | Draft a plan for the given range or commit (default `HEAD`). |
| `check <plan>` / `explain <plan>` / `order <plan>` | Validate, explain or order dependencies. |
| `hunks <commit-or-range>` | List hunk indices, fingerprints, headers and symbols. |
| `apply <plan>` | Preview a split. Add `--apply` to update the branch. |
| `verify <base>..<head> --against <commit>` | Check trees, coverage, signatures and saved-plan changes. |
| `undo` | [Preview or restore a backup](#undo-a-completed-split). |
| `backups [--prune] [--keep N]` | List or [prune recovery refs](#3--safety). |
| `unlock` | Inspect or [remove a stale lock](#3--safety). |
| `import-todo <todo> --range <base>..<head>` | Convert a rebase todo. |
| `import-hc <rewrite> --evidence <log>` | Convert an hc rewrite and log. |
| `forge <base>..<head> --base <branch>` | Print review and push commands. |
| `resolve-jj <change>` / `plan-jj <change>` / `export-jj <plan>` | Resolve jj IDs, draft directory plans or print a checked script. |
| `completions <shell>` / `man` | Generate completions or a manual without a repository. |

`forge` prints commands for you to run. It defaults to GitHub (`--provider`), `origin` (`--remote`) and `gitmonger` (`--branch-prefix`). With `--independent`, the printed commands cherry-pick each unit with `-S -s` onto the authored base. Check for conflicts.

### Generated commit messages

New Git plans use a brief one-line subject of at most 50 Unicode scalar values, then only Git trailers. Apply signs with your configured GPG or SSH key and adds `Signed-off-by` with your Git identity.

Set `[policy]` `subject_max` to change the limit or `subject_only = false` to allow prose. Set both `sign` and `signoff` to `false` for unsigned Jujutsu export.

Complete v1 plans and saved audits keep their policy. Include descendants in the rewrite if they need new subjects or sign-offs.

### Planning and assignment

Choose `dir`, `dep`, `churn` (blame and past changes).

Use TOML 1.1 or JSON. Plans are limited to 8,388,608 bytes (8 MiB). Malformed input is a usage error. Missing, unknown or wrongly typed fields fail `plan.schema`.

Plans cover the net diff between endpoint trees. Multi-author ranges need `[policy] author = "head"`, `"base"` or an identity. Dates come from source commits, plan creation or a complete author-written schedule. Schedules over 16,777,216 bytes fail with `plan.schedule` before parsing. A target below the branch tip needs a bounded linear suffix. Replay keeps descendant trees, messages, identities and dates but changes parents and signatures.

Published targets warn. Apply requires `--published` for targets on multiple remote refs or a non-upstream remote branch. The flag does not skip the check.

Assign each hunk once. Use the one-based index and eight lowercase hex digits from `hunks`, or a positive inclusive range of lines in the new file.

```toml
{ path = "src/lib.rs", index = 2, fingerprint = "deadbeef" }
{ path = "src/lib.rs", lines = "12-14" }
```

Only unchanged-mode regular text files support hunk assignment. Use whole paths for additions, deletions, mode changes, binaries, symlinks and gitlinks.

<a name="python-source-probes"></a>

### Python imports

The import check only tests whether a module loads. It uses its own interpreter, trying `PYTHON`, `python3`, then `python`. Set `PYTHON` at launch. `PYTHONDONTWRITEBYTECODE=1` prevents `.pyc` files.

<a name="rust-source-probes"></a>

### Rust checks

Direct Cargo `check`, `test` and `build` commands share a private build directory removed after the session. These builds may start cold because Gitmonger overrides Cargo target settings. With `--target-dir` or `--config`, commands run unchanged and coverage may be unclear (`gate.unprobed`). Cargo metadata, Python imports and TypeScript checks use `--gate-timeout` (default ten seconds for these probes). A probe timeout leaves coverage uncertain but does not fail the command.

<a name="gates-and-signatures"></a>

### Checks and signatures

`--gate [<cmd>]` selects a saved or explicit check. Select a preset with `--gate-from cargo-check|cargo-test|pytest|npm-build`. Adjust it with `--keep-going`, `--no-gate-cache` or `--gate-timeout <SECONDS>`. `cargo-check` covers default targets and members. Use `cargo check --workspace --all-targets --locked` for full coverage.

Verify with a check needs a clean worktree, a passing audit and an explicit check command. Verify needs no signer. `--require-good-signature` requires status `G`. Enable signing before using it with `apply --apply`. `verify --allow-unsigned` warns for unsigned commits and conflicts with strict mode. `--trailer split-from` records the source.

<a name="integration-limits"></a>

### Import limits

`import-hc` reads hc v0.12.2 rewrite JSON and matching `hc log <parent>..<commit> --json`. It is read-only. hc counts indices from zero and Gitmonger from one. Inputs over 8 MiB, multiple rewrites and standalone working-copy plans are unsupported.

`import-todo` needs each source commit once, even with `drop`. It accepts `pick`, `reword`, `squash`, `fixup` and one-letter forms, not merges, control flow or fixup flags. Gitmonger assigns each path to its last todo entry.

Select Jujutsu with `--jj-command`. `export-jj` accepts one Git `HEAD` target, whole-path units, messages and bodies. It rejects ranges, hunks, author policy, schedules and checks. The script checks the target and clean state, then runs `verify`. Jujutsu sets commit metadata.

## 2 — Findings

Run `gitmonger --explain <code>` for any finding, even outside a repository.
Programs can rely on finding codes. Message text may change. `path` and `unit` may be null or absent.

| Finding | What to check |
| --- | --- |
| `hunk.unsupported`, `hunk.stale` | Refresh `hunks` or use whole paths. |
| `coverage.split_rename`, `coverage.split_structure` | Keep rename pairs or replacements together. |
| `repo.provenance`, `repo.branch_moved`, `repo.undo_stale`, `repo.head_changed` | Stop and inspect refs and records. |
| `gate.base_failed`, `gate.target_failed` | Check the failed baseline first. |
| `gate.vacuous` | The check passed, but the complete source list omits the changed file. |
| `gate.unprobed` | Coverage is unknown. |
| `gate.interrupted` | After recovery, exit is 128 plus the signal number. |

## 3 — Safety

`apply`, `undo` and `backups --prune` preview without writes, checks or signing.
Apply requires a clean branch. It updates the branch only after plan validation,
selected checks, verification (including an exact final tree match) and checkout
restoration. Apply, undo, pruning and verify with a check share a lock and guard
across worktrees.

Undo needs a clean worktree, a completed run with matching backup and source
records, and the branch still at that run. Review the undo and prune previews.
`backups --prune --apply` keeps the newest `--keep` slots, paired slots and
undoable backup/run pairs per branch (default three), then deletes eligible refs.
A mismatched pair may count as a slot, but it cannot displace the newest undoable
pairs. Compare previews before deleting refs. `--keep 0` selects all eligible refs.

Checks run serially from the repository root without a shell or wrapper, using
your environment and tools. Base and target checks run first. Gitmonger reports
tracked edits and restores them where safe. It lists and keeps untracked and
ignored output. Do not clean files to pass a check.

Set `--gate-timeout` to stop a check that runs too long.
Processes holding output get two seconds after exit. Git calls have no
timeout. A waiting signer may outlive Gitmonger. On Unix, the first signal during
checks or planning kills that process group. Gitmonger stops despite
`--keep-going`, restores checkout and releases the lock. A second signal or one
outside those phases may leave recovery state. Signals do not stop Git calls.

If cleanup leaves tracked edits, recovery stops with `repo.dirty` and `HEAD`
may stay detached at the check commit. Inspect `git status --short`, `git diff`
and `git diff --cached`. Preserve edits before returning to the branch.

`gitmonger unlock --apply` removes an unchanged lock after its owner exits.
If the owner is unknown, remove the lock manually only after confirming no
Gitmonger process uses the repository on any host or worktree.

The check cache tracks selected compiler, Cargo, Rust and C variables and Cargo
config. It runs `rustc -vV` once per session (10-second limit, 4 KiB per output stream).
Use `--no-gate-cache` for other inputs. Unchecked host or build settings disable
caching for the session. A present config file that is unreadable, over 1 MiB or
unparsable also disables caching. If the combined size of selected variable names
and values exceeds 1 MiB, caching is disabled too. Failed checks are never cached.

At most 4,096 administrative refs per prefix are read, including symbolic refs.
At 4,096 refs for any prefix, apply refuses new slots; prune eligible refs
first. Above the cap, pruning fails with `repo.resources`. List refs with
`git for-each-ref refs/gitmonger/`. Delete
only confirmed stale refs with `git update-ref -d <ref> <expected-oid>`.

A revision can request at most 1,000,000 ancestry steps across `~N` and `^N` suffixes.
Commit objects, including signatures, are limited to 16,777,216 bytes;
larger objects fail before a ref names them. Git subprocess output is capped at
64 MiB stdout and 1 MiB stderr. Each checkout or restoration scan of the working
copy or target tree collects at most 100,000 path records across Git outputs and
retains at most 100,000 dirty paths.

## 4 — Stored state

- `verify` reads the newest plan at `refs/gitmonger/plans/<target-sha>`.
- Read check notes with `git notes --ref gitmonger/gate show <tree>`. Older notes trigger a fresh check.
- `gitmonger-gate.lock` and its adjacent `.guard` are in the common Git directory. Keep the guard while Gitmonger may use the repository.

## 5 — Output

Check failures show stage, stdout and stderr. For machine-readable results, see [JSON output](#json-output).

Logging uses the first nonblank value of `GITMONGER_LOG`, then `RUST_LOG`, with `warn` as the fallback. Choose `off`, `error`, `warn`, `info` (apply phases), `debug` (subprocess details) or `trace`. Nonempty `NO_COLOR` disables color.
