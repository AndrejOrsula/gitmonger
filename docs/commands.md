# User guide and command reference

Use the first sections to preview and apply by hand. A **plan** is an editable
recipe; each **unit** becomes one commit. Later sections are the reference.

## Preview your first split

Use this for one non-merge commit at `HEAD` (the commit your branch points to).
Start at the target repository root.

1. Check that the working copy is clean, you are on a branch, and `HEAD` is
   the commit to split:

   ```console
   git status --short
   git branch --show-current
   git rev-list --parents -n 1 HEAD
   ```

   Expect no output, a branch name, and two IDs, respectively. Stop if not.
   The last command shows the target and its parent; merges show multiple
   parents.

2. Create a plan at a fresh path outside this repository:

   `>` replaces an existing file. Choose a new path if `../split.toml` exists.

   ```console
   gitmonger plan --strategy dep > ../split.toml
   ```

   This writes an editable TOML draft. Inspect findings and correct the draft
   if planning exits with code 2.

3. Open `../split.toml`. Review the commit messages and file assignments.
   Move files or combine units so each proposed commit makes sense alone.

4. Check and explain the edited plan:

   ```console
   gitmonger check ../split.toml
   gitmonger explain ../split.toml
   ```

   A successful check prints `check: ok`. Fix errors and review warnings;
   stop on errors.

5. Preview the edited plan:

   ```console
   gitmonger apply ../split.toml
   ```

   Preview lists proposed commits; expect `applied=false` and
   `unsigned_preview=true`. For this HEAD-only path, `split_tree`, `tree`, and
   `original_tree` should match. Preview creates no commits, runs no gate or
   signer. Stop if the proposed commits look wrong.

## Apply the reviewed split

This section also works when linked from the README. Examples use
`../split.toml`; replace that path throughout if you chose another name. Use a
Bash-compatible shell, keep it open through verification, and confirm the plan
still names the source shown by your preview.

1. Choose the project’s test or build command from its README or CI. A
   **gate** checks the base, target and proposed commits. Signing follows the
   plan and Git configuration; configure signing before apply if you want
   signed commits. `--require-good-signature` on `apply --apply` requires
   signing already enabled and status `G`; it does not enable signing.

2. Confirm the source is still the reviewed, clean `HEAD`, then save its IDs:

   ```console
   git status --short
   git branch --show-current
   git rev-list --parents -n 1 HEAD
   ```

   Stop unless the working copy is clean, you are on a branch, and two IDs
   appear. The first printed ID must match the preview’s `source`; stop if it
   differs. Then save the original target and parent for verification:

   ```console
   split_target=$(git rev-parse --verify 'HEAD^{commit}')
   split_base=$(git rev-parse --verify "$split_target^")
   ```

3. Applying changes branch history. Check the plan and preview first. Replace
   the example gate with your project command:

   For Python gates, set `PYTHONDONTWRITEBYTECODE=1` when launching gitmonger;
   `python3 -B` on the gate alone does not affect the probe.

   ```console
   gitmonger apply ../split.toml --gate "cargo test --workspace --all-targets --locked" --no-gate-cache --apply
   ```

   The gate runs directly from the repository root. A failed baseline exits 5;
   a failed split-unit gate exits 3. Python source probes are separate from the
   authored gate; see [Python source probes](#python-source-probes).

4. Read the report. Success says `apply: ok` and `applied=true`; check that `tree`,
   `split_tree`, and `original_tree` match. Gate runs should show
   `result success=true` and `gate restored=true`. On failure, do not verify;
   correct the finding. If state was not restored, follow
   [If a command fails](#if-a-command-fails).

5. If signing is enabled, audit the applied history against the original IDs:

   ```console
   gitmonger verify "$split_base..HEAD" --against "$split_target"
   ```

   Require `verify: ok` and `matches=true`. Add `--require-good-signature` to
   require status `G`; verification audits existing signatures and needs no
   signer.
   With signing disabled, verify rejects the unsigned history; apply’s final
   tree proof is the applicable evidence. Use `verify --allow-unsigned` to audit
   unsigned history; unsigned commits are reported as warnings and every other
   signature status keeps its usual classification.

### If a command fails

If apply or verify reports failure, stop before the next step. Keep backup and
run refs if apply says state was not restored. Inspect `git status --short`,
`git log -1 --oneline`, and `gitmonger backups`; follow [Safety](#3--safety)
before recovery. Do not retry blindly or remove files.

### Undo a completed split

Undo is optional. Preview the selected recovery with `gitmonger undo` and
inspect its report. Run `gitmonger undo --apply` only when you intend to
restore that backup.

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
`plan.resources` before parsing. TOML plans follow TOML 1.1, so inline tables
may span lines and end with a trailing comma, and strings accept `\e` and `\xHH`
escapes. Malformed TOML or JSON is a usage error; a well-formed plan with a
missing, unknown or wrongly typed field fails with `plan.schema`. A `plan` draft
can exit 2 while still containing a repairable plan; review its findings and fix
the draft before checking it.

Version-one plans accept two untagged hunk forms. The indexed form is
`{ path = "src/lib.rs", index = 2, fingerprint = "deadbeef" }` in TOML or
`{"path":"src/lib.rs","index":2,"fingerprint":"deadbeef"}` in JSON.
Its index is one-based within that path's canonical zero-context hunks, and
its fingerprint is the eight-character lowercase hexadecimal value emitted by
`gitmonger hunks`; use that command to obtain indexed addresses. The reserved
line-range form is `{ path = "src/lib.rs", lines = "12-14" }` in TOML or
`{"path":"src/lib.rs","lines":"12-14"}` in JSON. It names a positive
inclusive new-side line range and is resolved to an index while checking.
Each object must use exactly one form; mixed, incomplete, unknown, or invalid
fields are rejected. These forms retain the v1 schema's `anyOf` shape and
strict object fields.

Only unchanged-mode regular
text files support hunk assignment; additions, deletions, mode changes,
binary files, symlinks and gitlinks require whole-path assignment. Every hunk
of a hunk-assigned path must be assigned exactly once. See the generated
[plan schema](../schemas/plan.v1.json)
for exact fields.

Plans assign the net diff between endpoint trees, not the union of changes in
each range commit. A multi-author range requires `[policy] author = "head"`,
`"base"` or an explicit identity. `timestamps` may preserve source dates, use
creation time, or read a complete author-written schedule; gitmonger does not
invent timestamps. Schedule files are limited to 16,777,216 bytes; larger
files fail with `plan.schedule` before their contents are parsed. Published
targets warn by default. If a target is reachable
from multiple remote refs or a remote branch other than the current upstream,
applying requires `--published`. The publication check reads at most 65,536
refs under `refs/remotes/`, symbolic refs included. It walks history from
those refs and from the target's parents together, newest commit first, and
stops once every commit the refs reach is expanded or is an ancestor of the
target, so it usually ends near the target's merge bases; a remote branch that
diverged long ago extends it back to the divergence. Like Git, it treats
shallow commits as having no parents. More refs, or more than 1,000,000
commits in the walk, fail with `repo.resources`, exit 5, rather than report
the target unpublished; `--published` does not skip the check. The walk
grows with remote-tracking refs whose history lies far from the target: a
branch that diverged long ago, a tip far behind it, or an unrelated history
such as `gh-pages`. `git for-each-ref --sort=committerdate refs/remotes/`
lists candidates oldest first. To recover, delete such refs locally with
`git branch -r -d <remote>/<branch>`, but only refs known not to contain the
target, since a deleted ref no longer counts as publication; then rerun. A
later fetch restores them unless the remote's fetch refspec is narrowed
first.

Range plans preserve inherited `Co-authored-by` trailers, and those lines count
toward `policy.body_wrap` (default 80). `check` or `explain` may report an
overlong inherited line that was not visible in the draft. Review the source
trailer, then explicitly raise `body_wrap` to accommodate it when needed.

A target below branch tip is accepted only with a bounded linear suffix.
Descendants retain trees, messages, identities and dates while parents and
signatures change. Merges, unrelated targets and exhausted bounds are refused.

### Python source probes

Python source import probes run in a separate process from the authored gate.
Gitmonger tries the executable named by `PYTHON` first when set, then `python3`,
then `python`. It moves to the next candidate only if the executable cannot be
found; an import failure from a started interpreter is reported without trying
another. The Python interpreter in the gate command or its virtual environment
does not select this probe interpreter. Set `PYTHON` to the desired executable
in the environment that launches gitmonger when the probe needs that
environment. Each probe imports its file by path with the repository root,
then the repository's `src` directory when it exists, then the file's own
directory at the front of the interpreter's import path, so flat, package and
`src`-layout imports resolve. Successful imports show that the probed files
import under that interpreter; they do not run project tests or establish test
coverage. Set `PYTHONDONTWRITEBYTECODE=1` when launching gitmonger to keep
probes from writing bytecode into the source tree; `-B` on the gate command
does not affect them.

### Rust source probes

For eligible direct Cargo `check`, `test` and `build` gates, Gitmonger points
`CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR` at one
private per-session build directory. Sequential gate stages reuse it, then
Gitmonger removes it when the session ends. Cargo config and inherited
directory choices are overridden for these gates, so expect cold builds and
the added build time. If the directory cannot be removed, Gitmonger logs a
warning with its path on stderr; delete it by hand. If the authored argv
includes `--target-dir` or `--config`, Gitmonger runs it unchanged and Rust
source-reachability evidence is incomplete (`gate.unprobed`).

### Gates and signatures

Gate options include `--gate [<cmd>]`, `--gate-from cargo-check|cargo-test|pytest|npm-build`, `--keep-going`,
`--no-gate-cache` and `--gate-timeout <SECONDS>`. Command strings are split into argv and executed directly,
without a shell or wrapper, from the repository root. Bare `--gate` selects
`[policy] gate`; an explicit command or preset overrides it. A saved gate is
inert unless selected by an apply flag. Apply previews run no gate. Gated
verification requires a clean working copy, a passing audit, and an explicit
command or preset; it reads cache notes but never writes them. Bare
`verify --gate` is a usage error. Base and target baselines run first; a failure
exits 5 without blaming a split unit. `cargo-check` covers Cargo's
default targets and members; use `cargo check --workspace --all-targets --locked` when that coverage is needed. Cache notes are host-scoped (see
[Safety](#3--safety)), but other external tools and most environment are
outside the cache key, so use `--no-gate-cache` when those inputs change.

`--require-good-signature` on `apply --apply` requires signing to be enabled and
accepts only signature status `G`; the flag does not enable signing. On verify,
it audits existing signatures without a signer and requires status `G`.
`--trailer split-from` opts into the provenance trailer. `--format json`
selects the result envelope; `--explain <code>` explains a finding. Completion,
manual and finding-explanation commands need no repository. last uses a disposable fixture and does not establish signed-history
acceptance.

### Integration limits

For `import-hc`, use hc v0.12.2 rewrite and log JSON; obtain evidence with
`hc log <parent>..<commit> --json`. Import is read-only and requires complete
matching log evidence. Missing or empty hunk selections in the rewrite assign
the whole path. Source indices are zero-based; gitmonger addresses are one-based.
Inputs are limited to 8 MiB; multiple rewrites and standalone working-copy
plans are unsupported. A version-pinned [hc fixture](../crates/gitmonger_plan/tests/fixtures/hc_v0_12_2/README.md)
shows the supported shape.

The optional import and interoperability commands have narrow scope:

- `import-todo` requires every source commit once, including `drop`; it accepts
  `pick`, `reword`, `squash`, `fixup` and their one-letter forms. It rejects
  commands, merge/control flow and fixup flags. Coverage follows the net
  endpoint diff; the last todo entry touching each changed path owns it. This
  conversion does not reproduce rebase's patch sequence.
- `churn` uses bounded base-side blame and co-change history as grouping hints,
  not build evidence.
- `forge --independent` prints a separate cherry-pick for each unit onto the
  authored base, which must match the range base. Dependent units can conflict;
  review the generated commands before running them.
- `export-jj` supports one target at Git `HEAD`, whole-path units, messages and
  bodies. It rejects ranges, hunks, explicit signing/author policy, schedules
  and gates. Its script checks the target and clean working copy, then runs
  `verify`; review it before running. It has no rollback or per-step gate. jj
  owns metadata, and unsigned output fails the final signature audit.

`cargo dev absorb-smoke [EXECUTABLE]` checks the absorb integration in a disposable repository.

<a name="2--findings"></a>

## 2 — Findings

`check` is read-only and required before `apply`. Findings are errors unless
marked as warnings; warnings alone exit 0. Exit codes classify the CLI:

| Exit | Meaning |
| --- | --- |
| `0` | Success |
| `1` | Usage or unreadable/malformed plan |
| `2` | Parseable plan failed schema or plan checks |
| `3` | Gate failed on a split unit |
| `4` | Verification failed: tree, signature or descendant audit |
| `5` | Repository state unsuitable, including base or target gate failure |
| `129`, `130`, `143` | Interrupted by `SIGHUP`, `SIGINT` or `SIGTERM` (128 plus the signal) |

Common findings:

| Code | Meaning and action |
| --- | --- |
| `coverage.missing`, `coverage.duplicate`, `coverage.unknown` | Assignment gap, overlap or path outside the endpoint diff; correct path and hunk coverage. |
| `hunk.unsupported`, `hunk.stale` | Hunk cannot be addressed or its fingerprint changed; refresh `hunks` output or assign the whole path. |
| `unit.empty` | Unit has no effective paths or hunks; revise or remove it. |
| `order.forward_reference` | Dependency order fails; reorder or combine dependent units. |
| `coverage.split_rename`, `coverage.split_structure` | A rename pair, or a file or directory replacement with its affected leaves, is split across units; keep them in one unit. |
| `order.cycle`, `order.unresolved`, `coverage.split_pair`, `repo.target_published` | Warnings requiring review; published targets require `--published` in the cases described above. |
| `message.*`, `policy.*` | Commit message or trailer/signing policy conflict; edit message or plan policy. |
| `repo.dirty`, `repo.detached`, `repo.merge_target`, `repo.base_not_parent` | Repository precondition or base is unsuitable; restore the expected clean branch state. |
| `repo.target_not_head`, `repo.descendants`, `repo.range_multi_author` | Unsupported suffix or unresolved range authorship; resolve before replay. |
| `repo.provenance`, `repo.branch_moved`, `repo.undo_stale`, `repo.head_changed` | Ref or stored evidence changed; stop and inspect state. |
| `gate.base_failed`, `gate.target_failed` | Baseline failed; exit 5, no unit is blamed. |
| `gate.failed`, `gate.vacuous`, `gate.dirtied_working_copy` | Unit gate failed, source reachability was absent, or tracked files changed; exit 3. |
| `gate.unprobed`, `gate.untracked_output`, `gate.orphaned_output`, `gate.timeout`, `gate.cache_read`, `gate.cache_write` | Warnings; review missing evidence, output, leftover processes, the timeout or cache status. Untracked output is listed and kept. |
| `gate.interrupted` | A signal stopped the gate after restoration; exit 128 plus the signal. |
| `verify.tree_mismatch`, `verify.reparent` | Audited history failed its tree or descendant check; exit 4. |
| `verify.signature` | `N` fails by default and warns with `--allow-unsigned`; `B` and unknown statuses fail; `E/U/X/Y/R` warn by default and fail in strict mode. `--allow-unsigned` conflicts with `--require-good-signature`. |
| `todo.*`, `hc.*`, `churn.*`, `jj.*`, `forge.*`, `admin.*` | Command-specific finding; run `gitmonger --explain <code>`. |

The [finding catalog](../crates/gitmonger_cli/src/findings.rs) lists every
current code. Automation should branch on stable `code`, not human-readable
messages or optional `path` and `unit` fields.

## 3 — Safety

Persistent `apply`, `undo` and pruning preview unless `--apply` is supplied.
Apply requires a clean working copy on a branch. It reserves a backup before
building and advances a run ref as commits are created. Publication follows
plan validation, requested gates, final-tree proof and successful restoration.
Each created commit object, signature included, is limited to 16,777,216 bytes;
a larger one fails with `repo.resources` before any ref names it. Unsigned and
gix-signed commits are checked before they are written. Git's signer writes the
object itself, so a rejected Git-signed commit stays in the object database,
unreachable, until garbage collection.
Previews write no objects, refs, index or files and run no gate or signer.
Apply, undo, pruning and gated verify share one operation lock in the
repository's common Git directory, so linked worktrees exclude each other;
previews do not take it.

A revision may request at most 1,000,000 ancestry steps, summed across its `~N`
and `^N` suffixes, and may not search commit messages with `:/text` or
`^{/text}`, because resolving either walks history before any other limit
applies. Both fail with `repo.resources`, exit 5; name the commit by object ID
or ref instead.

Git subprocesses run with untranslated messages (`LC_ALL=C`, `LANGUAGE=C`), no
terminal prompt and no repository redirects such as `GIT_DIR` or
`GIT_INDEX_FILE`, in their own process group like gates. Their stdout is capped
at 64 MiB and stderr at 1 MiB. Each checkout or restoration scan of the
working copy or a target tree collects at most 100,000 path records in total
across its Git outputs and retains at most 100,000 dirty paths. Exceeding a cap
reports `repo.resources`. Gitmonger and its Git subprocesses read the same
configuration: system, global (`~/.gitconfig` or XDG), repository and
`GIT_CONFIG_COUNT` entries. `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`,
`GIT_CONFIG_NOSYSTEM` and `GIT_CONFIG_PARAMETERS` (`git -c`) are ignored, so the
signing default, the signer and verification agree.

Gates run serially in the working copy after baselines. Each gate runs in its
own process group on Unix. When the gate exits, processes that still hold its
output get two seconds to finish (`gate.orphaned_output` if they do not), and
then the whole group is killed, so watchers and servers a gate leaves in its
group do not outlive it. Tracked changes are
reported and restored, together with the original HEAD where safe. Untracked
and ignored output is listed but never removed or snapshotted; gate changes to
pre-existing untracked or ignored files are not restored. `--gate-timeout`
bounds each gate invocation: a gate still running when it elapses has its
process group killed, and its stage fails with the stage's usual failure code
and exit status plus a `gate.timeout` warning. Without it a gate may run
indefinitely.

Auxiliary Cargo metadata, Python import and TypeScript source probes also run
with a deadline for each subprocess: the configured `--gate-timeout`, or ten
seconds when no timeout is configured. A probe timeout stops its process group
on Unix and marks reachability evidence incomplete (`gate.unprobed`); it does not turn
a successful authored gate into `gate.failed`.

Gate notes are host-scoped. Each note records the `release:`, `commit-hash:`
and `host:` lines of `rustc -vV` and a SHA-256 digest of the sorted names and
values of three groups of variables in gitmonger's environment: `RUSTFLAGS`,
`CARGO`, `RUSTUP_TOOLCHAIN` and `LD_PRELOAD`; every variable whose name starts
with `CARGO_`, `RUSTC` or `RUSTDOC`, such as `CARGO_PROFILE_*`,
`CARGO_TARGET_<triple>_*`, `CARGO_HOME`, `RUSTC_WRAPPER` and `RUSTDOCFLAGS`;
and the C toolchain variables the `cc` crate reads for build scripts. These
are `CC`, `CFLAGS`, `CXX`, `CXXFLAGS`, `AR` and `ARFLAGS`, each also
followed by `_` and any suffix, such as `CFLAGS_x86_64-unknown-linux-gnu`,
or preceded by `HOST_` or `TARGET_`, such as `TARGET_CXX`; names that
merely start with the same letters, such as `CCACHE_DIR`, are not included.
The digest also covers the path and contents of candidate Cargo
configuration files found from the repository root:
`.cargo/config.toml` and `.cargo/config` in that directory and each ancestor,
then in `CARGO_HOME` (default `~/.cargo`). A relative `CARGO_HOME` is resolved
from the repository directory where the gate runs. A note is honoured only under the
same fingerprint; notes from another fingerprint and notes of an earlier
format version, which do not cover `CARGO`, `RUSTUP_TOOLCHAIN` or
`LD_PRELOAD`, are cache misses, so those gates rerun. The compiler is
`RUSTC`, else `CARGO_BUILD_RUSTC`, else the effective `[build].rustc` setting,
else `rustc`. For compiler selection, `.cargo/config` takes precedence over
`.cargo/config.toml` in the same directory, nearer configurations override
ancestor configurations, and Cargo home is consulted last. The compiler runs once per gated session from the
repository root, with a 10-second limit and 4 KiB output captures. A compiler
built without its Git commit prints `commit-hash: unknown`, which is recorded
as is. A compiler that is not installed records `absent` for all three lines,
so hosts without Rust keep the cache for other gates. If the compiler fails,
times out or does not print each line once, if the names and values of those
variables together exceed 1 MiB, or if a configuration file exists but
cannot be read, exceeds 1 MiB or cannot be parsed, or has a top-level
`include` key, the session reads and writes no notes and reports a
`gate.cache_read` warning; the gates still run. Files that a configuration
includes are not part of the fingerprint, so any `include` key turns the cache
off rather than risk a stale pass.
Caching is also disabled when a configured compiler path cannot be resolved
accurately, including relative `[build].rustc` paths with directory components,
or when a direct Cargo command supplies `--config` or `-C` before its `--`
separator. Command-line configuration files and working-directory overrides
are not included in the host fingerprint.

**Host environment.** Gate subprocesses inherit gitmonger's environment and
the host's tool configuration. Flags from a global `~/.cargo/config.toml`, such
as `-Ctarget-cpu=native` or a `mold` linker, `RUSTC_WRAPPER` (for example
`sccache`), C toolchain variables such as `CC` and `CFLAGS`, `LD_PRELOAD` and
locale variables such as `LANG` and `LC_ALL` all reach gate subprocesses and
can change their results. Only the variables listed above are part of the
fingerprint: locale variables and others such as `CCACHE_DIR`, `LDFLAGS` and
`RANLIB` are not, and a C compiler or preloaded library is identified only by
the variable values that name it, not by its version or contents. Cargo sets
`CARGO`, and the rustup proxies set `CARGO_HOME` and `RUSTUP_TOOLCHAIN`, for
the processes they start; `cargo run` also sets `CARGO_MANIFEST_DIR` and
`CARGO_PKG_*`. Gitmonger launched through them therefore does not share notes
with gitmonger launched directly.
When the host differs from CI, launch gitmonger without `LD_PRELOAD`, and
bypass the cache when inputs outside the fingerprint, such as locale
variables, may also differ:

```console
env -u LD_PRELOAD gitmonger apply ../split.toml --gate "cargo test --workspace --all-targets --locked" --no-gate-cache --apply
```

On shared hosts, bound gate parallelism by setting `CARGO_BUILD_JOBS` and
`RUST_TEST_THREADS` when launching gitmonger, for example
`CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4`; gates inherit both. `CARGO_BUILD_JOBS`
is part of the fingerprint, so notes recorded with another value are misses.

On Unix, `SIGINT`, `SIGTERM` and `SIGHUP` are managed. A signal during the last gate still
fails the session, so the series is not published. A second signal, or a first one outside
those phases, exits at once like the default action and can leave the
recovery state described below.

Git subprocesses are bounded in output, not in time. Gitmonger sets no
deadline on a Git call, because a signer prompt or a large repository can
take a legitimate human-scale time, so a call that waits, such as
`git commit-tree -S` on a signer that prompts, waits until it finishes. Each
Git call runs in its own process group and an interrupt does not stop it: the
signal ends gitmonger as described above, and a Git process that is still
waiting can outlive it. End such a process by its process id, then inspect
the recovery state.

`gate.restored == true` means the gate checkout
was restored; it does not mean undo ran or was applied. Successful
`undo --apply` instead reports `applied == true` in its undo result.

Undo requires a clean working copy, a completed run with matching backup and
provenance, and a branch still naming that run. Inspect its preview before
`undo --apply`. `backups --prune` previews; `backups --prune --apply` deletes
selected refs. Per branch, pruning keeps the newest `--keep` slots and also the
newest `--keep` completed backup/run pairs, so run-only slots left by failed
applies cannot push the pair that `undo` restores out of retention.
`backups --apply` alone is a usage error; `--keep 0` selects all matching
slots.

Administrative refs are read at most 4,096 per prefix, symbolic refs
included. `undo` and `backups` read `refs/gitmonger/backup/`,
`refs/gitmonger/run/` and `refs/gitmonger/reparents/`; `apply --apply` reads
the same prefixes and refuses to add a slot once any of them already holds
4,096 refs, so those inventories stay readable; `verify` reads
`refs/gitmonger/reparents/` when it looks for a reparent receipt. A prefix holding more refs fails with
`repo.resources`, exit 5, naming the prefix and limit, before the command
changes any ref. Prune stale slots with `backups --prune --apply` before a
prefix reaches the cap. Beyond it `backups --prune` cannot run: list the refs
with `git for-each-ref refs/gitmonger/` and delete stale slots with
`git update-ref -d <ref>`.

If apply, verify or undo fails to restore state, or reports
`gate.restored == false`, keep backup and run refs and stop. Inspect branch,
HEAD, working-copy state and `gitmonger backups`. Do not retry blindly, reset
or clean. A forced exit during a gate, such as a second interrupt, can leave
the checkout needing manual recovery.
The tool never pushes; `forge` only prints commands for the caller.

A killed operation can leave its lock behind; later writes then fail with
`repo.gate_lock`. The lock records the owner's PID, process start time, boot ID,
host and PID namespace. `gitmonger unlock` reports the owner as `running`, `exited` or
`unknown`; `unlock --apply` removes the lock only when the owner is `exited`
and the lock is unchanged since inspection, and otherwise exits 5 and keeps it.
An owner is `unknown` when its identity cannot be checked, including when it
ran on another host or in another PID namespace, when process information is
unavailable or unreadable, or when an older lock lacks the required identity.
Delete an `unknown` lock by hand
only after confirming that no gitmonger process uses the repository from any
worktree or host; the preview prints its path.

## 4 — Stored state

- **Plans:** applied plans live at `refs/gitmonger/plans/<target-sha>`;
  `verify` reads the newest record when present.
- **Gate cache:** notes live at `refs/notes/gitmonger/gate`. Inspect a tree's
  note with `git notes --ref gitmonger/gate show <tree>`. Use
  `--no-gate-cache` to bypass reads and writes. Version-five notes are keyed
  by tree, gate argv and the host fingerprint described in
  [Safety](#3--safety); notes of earlier versions are misses. Other tools and
  environment, metadata and refs are outside the cache key. Notes are
  neither read nor extended past a notes tree, the root or a fanout subtree,
  over 1 MiB, or once one read or write would load more than 64 MiB of notes
  trees: reads report `gate.cache_read` and writes `gate.cache_write`
  warnings, the notes ref and object store stay unchanged, and the gates
  run. Git and gitmonger keep each tree small by moving notes into fanout
  subtrees.
- **Recovery:** `gitmonger backups` lists backup and run refs. Preserve them
  after write or restoration failures.
- **Operation lock:** `gitmonger-gate.lock` in the common Git directory exists
  only while a write operation runs; inspect a leftover one with
  `gitmonger unlock`. The adjacent `gitmonger-gate.lock.guard` coordinates
  acquisition, release and stale removal and remains after the operation.
  Never delete or replace the guard while any gitmonger process may use the
  repository; doing so can break mutual exclusion.

## 5 — Output

Human output is the default. It shows units and a summary, then identifies the
first failing unit and reproduction command on failure. `--format json` writes
one versioned result envelope to stdout and diagnostics to stderr. The envelope
contains `schema`, `command`, `ok`, `findings` and `summary`; `plan`,
`import-todo`, `import-hc` and `plan-jj` also contain a `plan` payload when
they produce a draft. Exit status remains authoritative. Clap help and
version output stay plain text even with `--format json`.

Diagnostic logs go to stderr only, so they never change stdout or the JSON
envelope. `GITMONGER_LOG` sets the log filter and overrides `RUST_LOG`; when
both are unset or empty, Gitmonger logs warnings only (`warn`). A filter is a
comma-separated list of `level` and `target=level` directives, such as `info`
or `warn,gitmonger_core=debug`; levels are `off`, `error`, `warn`, `info`,
`debug` and `trace`, and a target matches by prefix. Without a bare level,
targets that no directive names are silent. Span filters, written
`target[span]=level` in some Rust tools, are not recognised. An invalid value
never stops a command: the filter falls back to `warn`, without reading
`RUST_LOG`, and one warning names the ignored variable. `info` shows the apply
phases `prepare`, `build`, `gate`, `publish` and `cleanup`, with their
durations when each closes; `debug` adds subprocess supervision. Log lines
carry no timestamps and use colour only when stderr is a terminal and
`NO_COLOR` is unset or empty.
