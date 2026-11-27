//! Stable explanations for machine-readable findings and errors.

use serde::Serialize;

/// Human guidance for one stable finding or error code.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct CodeExplanation {
    /// Stable machine-readable code.
    pub code: &'static str,
    /// What the code reports.
    pub meaning: &'static str,
    /// A bounded next step for the caller.
    pub remedy: &'static str,
}

const fn entry(code: &'static str, meaning: &'static str, remedy: &'static str) -> CodeExplanation {
    CodeExplanation {
        code,
        meaning,
        remedy,
    }
}

const CATALOG: &[CodeExplanation] = &[
    entry(
        "admin.incomplete_slot",
        "This slot does not show that replay finished.",
        "Read the slot findings. Undo requires a complete backup/run pair.",
    ),
    entry(
        "admin.invalid_ref_target",
        "An administrative ref points to an invalid or missing target.",
        "Check the target before pruning or using this ref for undo.",
    ),
    entry(
        "admin.malformed_ref",
        "An administrative ref has an invalid branch or slot name.",
        "Check the ref and target before repairing or removing it.",
    ),
    entry(
        "admin.orphan_ref",
        "A backup or run slot is missing its matching slot.",
        "Check the refs. Undo requires both a backup and run slot.",
    ),
    entry(
        "churn.blame_history_limit",
        "Base-side blame reached its history limit before a root commit.",
        "Review the grouping with the co-change data still available.",
    ),
    entry(
        "churn.blame_origin_outside_history",
        "A base-side line origin falls outside the blame history limit.",
        "Review the path or include its origin in the history.",
    ),
    entry(
        "churn.blame_source",
        "A commit, tree, or blob needed for base-side blame could not be read.",
        "Check the history and review the affected grouping.",
    ),
    entry(
        "churn.blame_source_limit",
        "Base-side blame reached its source-blob limit.",
        "Review the grouping with the co-change data still available.",
    ),
    entry(
        "churn.blame_unavailable",
        "Blame data is unavailable for a path.",
        "Review that path manually; other churn data is still reported.",
    ),
    entry(
        "churn.cochange_limit",
        "Historical co-change data reached its configured limit.",
        "Use the report data or review the affected paths manually.",
    ),
    entry(
        "churn.coverage",
        "Churn data does not match the base and target paths.",
        "Recompute churn data from the same base and target.",
    ),
    entry(
        "churn.history",
        "A commit or parent needed for churn analysis could not be read.",
        "Check the history and retry, or review the grouping.",
    ),
    entry(
        "churn.history_cycle",
        "History traversal found a cycle or repeated commit.",
        "Check the history and retry with a linear range.",
    ),
    entry(
        "churn.history_diff",
        "A historical parent-to-commit diff could not be read.",
        "Check the affected history and review the grouping.",
    ),
    entry(
        "churn.history_limit",
        "The first-parent history limit was reached.",
        "Review older co-change data manually.",
    ),
    entry(
        "churn.history_merge_stop",
        "Churn analysis stopped at a merge commit.",
        "Review merge-related coupling; churn follows first-parent history.",
    ),
    entry(
        "churn.history_root_stop",
        "Churn analysis reached a root commit.",
        "Review paths ending at the root if you need more data.",
    ),
    entry(
        "churn.object",
        "A churn object ID could not be parsed.",
        "Check the repository object and retry churn analysis.",
    ),
    entry(
        "churn.paths_limit",
        "The churn path or history-path limit was reached.",
        "Analyze a shorter range or review the affected paths.",
    ),
    entry(
        "churn.resources",
        "Churn analysis could not stay within its resource limits.",
        "Analyze less data or review the reported results manually.",
    ),
    entry(
        "churn.snapshot",
        "Churn data does not match the planner snapshot.",
        "Recompute churn data from the same base and target.",
    ),
    entry(
        "churn.source",
        "Base-side source data could not be read for churn analysis.",
        "Check the source path and review its grouping.",
    ),
    entry(
        "coverage.duplicate",
        "A changed path or hunk is assigned to multiple units.",
        "Assign each changed path or hunk to one unit.",
    ),
    entry(
        "coverage.missing",
        "A changed target path or hunk has no unit.",
        "Assign the missing path or hunk to one unit.",
    ),
    entry(
        "coverage.split_pair",
        "Coupled paths are assigned to different units.",
        "Keep the coupled files in one unit.",
    ),
    entry(
        "coverage.split_rename",
        "A rename's old and new paths are assigned to different units.",
        "Put both rename paths in one unit.",
    ),
    entry(
        "coverage.split_structure",
        "A file or directory replacement spans units and may split rename pairs.",
        "Keep the replacing leaf, affected directory leaves and rename pairs in one unit.",
    ),
    entry(
        "coverage.unknown",
        "A unit names a path or hunk absent from the target changes.",
        "Remove the unknown assignment or correct the plan target.",
    ),
    entry(
        "forge.base_mismatch",
        "The named base branch does not point to the selected range base.",
        "Choose a branch at the range base or change the range.",
    ),
    entry(
        "forge.invalid_branch",
        "A forge branch or prefix is not a valid Git refname.",
        "Use a valid branch name or prefix.",
    ),
    entry(
        "forge.invalid_message",
        "A source message cannot be used in the requested forge commands.",
        "Remove NUL bytes. For independent cherry-picks, use brief messages or stack the original commits.",
    ),
    entry(
        "forge.invalid_remote",
        "The forge remote is empty, unsafe, or looks like an option.",
        "Use a non-empty remote name safe to pass as an argument.",
    ),
    entry(
        "forge.resources",
        "Forge command output exceeded its size limit.",
        "Shorten the source range or review the commands manually.",
    ),
    entry(
        "gate.base_failed",
        "The check command failed on the target's parent commit.",
        "Fix the parent commit first; no unit is blamed.",
    ),
    entry(
        "gate.cache_read",
        "The check-result cache was unavailable, or Gitmonger could not identify the host and toolchain.",
        "Read the cache detail. If host details are missing, run `rustc -vV`; checks still run without saved results.",
    ),
    entry(
        "gate.cache_write",
        "Gitmonger could not save the check result in the cache.",
        "Check cache access or storage; the check result still applies.",
    ),
    entry(
        "gate.capture",
        "Gitmonger could not capture the check command's output.",
        "Check the process and output settings, then rerun.",
    ),
    entry(
        "gate.descendant_failed",
        "The check command failed on a rewritten descendant commit.",
        "Read its output and fix the commit or command before retrying.",
    ),
    entry(
        "gate.dirtied_working_copy",
        "Tracked files changed after Gitmonger checked out the commit.",
        "Review the listed paths and preserve or remove the changes before retrying.",
    ),
    entry(
        "gate.failed",
        "The check command or Gitmonger's source-file check failed for an intermediate unit.",
        "Read the failure detail and fix the command, file, or prerequisite.",
    ),
    entry(
        "gate.interrupted",
        "An interrupt stopped the check process or arrived before it started. The series stopped and the checkout was restored.",
        "Check `gate.restored` before acting. Rerun when ready.",
    ),
    entry(
        "gate.kill",
        "Gitmonger could not stop the check process.",
        "Check the process and retry after it exits.",
    ),
    entry(
        "gate.orphaned_output",
        "A child process kept check output open after the command exited; Gitmonger stopped the process group after a grace period.",
        "Make the command wait for or stop its child processes before it exits.",
    ),
    entry(
        "gate.repair_hint",
        "The unit may need an earlier dependency or may need merging with another unit.",
        "Check unit order and consider merging the indicated units.",
    ),
    entry(
        "gate.spawn",
        "Gitmonger could not start the check command.",
        "Check the executable and its arguments, then rerun.",
    ),
    entry(
        "gate.target_failed",
        "The check command failed on the original target commit.",
        "Fix the target commit first; no unit is blamed.",
    ),
    entry(
        "gate.timeout",
        "The check was still running when `--gate-timeout` expired; Gitmonger stopped its process group and stopped the series.",
        "Increase `--gate-timeout` or find why the command does not finish, then rerun.",
    ),
    entry(
        "gate.unprobed",
        "Gitmonger could not tell whether the command checked this file.",
        "Check the build inputs or imports for this file.",
    ),
    entry(
        "gate.untracked_output",
        "The check left untracked files in the working copy.",
        "Review the files and move or remove them before retrying.",
    ),
    entry(
        "gate.vacuous",
        "The command passed, but this changed file was missing from the source list.",
        "Check the build or import settings, then rerun with this file included.",
    ),
    entry(
        "gate.wait",
        "Gitmonger could not collect the check process status.",
        "Check the process environment and rerun the command.",
    ),
    entry(
        "hc.evidence_schema",
        "The `hc log --json` output is malformed or has an unsupported shape.",
        "Provide complete `hc log --json` output for the rewrite's source commit.",
    ),
    entry(
        "hc.hash",
        "hc import could not encode a local hunk address.",
        "Retry with a supported source catalog; report the failure if it repeats.",
    ),
    entry(
        "hc.input",
        "Gitmonger could not read an hc rewrite or log file.",
        "Check both paths and permissions, then retry with matching files.",
    ),
    entry(
        "hc.input_limit",
        "An hc JSON file exceeds the per-file byte limit.",
        "Reduce each file to at most 8 MiB.",
    ),
    entry(
        "hc.input_utf8",
        "An hc JSON file is not valid UTF-8.",
        "Save both JSON files as UTF-8.",
    ),
    entry(
        "hc.resources",
        "hc import exceeded its input or mapping limits.",
        "Reduce the repository comparison or input size.",
    ),
    entry(
        "hc.rewrite_schema",
        "The hc rewrite JSON is malformed or has an unsupported shape.",
        "Provide a supported `hc rewrite` document with one source rewrite.",
    ),
    entry(
        "hc.unsupported",
        "The hc rewrite or log data cannot be matched clearly to local changes.",
        "Refresh `hc log --json` for the same source commit and use supported paths and hunks.",
    ),
    entry(
        "hunk.resources",
        "The hunk list exceeded its memory or count limit.",
        "Reduce the source size or review the hunk input manually.",
    ),
    entry(
        "hunk.stale",
        "The hunk fingerprint no longer matches the hunk at its saved index.",
        "Regenerate hunk data from the current target and update the plan.",
    ),
    entry(
        "hunk.unsupported",
        "Hunks work only for regular text files whose mode is unchanged; additions, deletions, mode changes, binary files, symlinks, and gitlinks are unsupported.",
        "Assign these changes by whole path. Refresh hunk data if its address no longer matches.",
    ),
    entry(
        "jj.divergent_change",
        "Jujutsu resolved a different change ID than the requested prefix.",
        "Check the resolution and use a longer, unique change ID.",
    ),
    entry(
        "jj.invalid_change_id",
        "The Jujutsu change ID is not a lowercase hexadecimal prefix.",
        "Use a non-empty lowercase hexadecimal prefix.",
    ),
    entry(
        "jj.invalid_data",
        "A plan path or message cannot be written to the generated Jujutsu script.",
        "Remove unsupported bytes or fields, then regenerate the script.",
    ),
    entry(
        "jj.invalid_executable",
        "The Jujutsu executable path cannot be written safely.",
        "Use a path without unsupported bytes or shell metacharacters.",
    ),
    entry(
        "jj.process",
        "The Jujutsu command failed or returned malformed output.",
        "Check the executable and its output, then retry.",
    ),
    entry(
        "jj.resources",
        "Jujutsu script output exceeded its size limit.",
        "Shorten the plan or its text.",
    ),
    entry(
        "jj.unsupported",
        "The plan or repository state cannot be represented faithfully in a Jujutsu script.",
        "Use a supported whole-path plan and repository state, or apply with Gitmonger.",
    ),
    entry(
        "message.body_wrap",
        "A body line, including an inherited range trailer, exceeds the wrap width.",
        "Wrap authored lines or set `policy.body_wrap` to the inherited trailer width.",
    ),
    entry(
        "message.multiline",
        "A subject contains a newline.",
        "Keep the subject on one line; put details in the body.",
    ),
    entry(
        "message.style",
        "A subject does not match the plan's requested style.",
        "Rewrite the subject to match the style or change the policy.",
    ),
    entry(
        "message.subject_too_long",
        "A subject exceeds the configured maximum length.",
        "Shorten the subject or change the limit.",
    ),
    entry(
        "order.cycle",
        "The dependency graph contains a cycle between units.",
        "Review the units in the cycle and merge or reorder them.",
    ),
    entry(
        "order.extraction",
        "Gitmonger could not extract dependencies from a source path.",
        "Check the parser detail and order the affected units manually.",
    ),
    entry(
        "order.forward_reference",
        "A unit uses a module introduced by a later unit.",
        "Move the introducing unit earlier or merge the units.",
    ),
    entry(
        "order.internal",
        "Dependency ordering reached an impossible state.",
        "Report the detail and order the affected units manually.",
    ),
    entry(
        "order.resources",
        "Dependency ordering exceeded its memory or count limit.",
        "Analyze less input or order the affected units manually.",
    ),
    entry(
        "order.unresolved",
        "A dependency reference matches no single target.",
        "Check the reference and order the affected units manually.",
    ),
    entry(
        "plan.author",
        "The range author policy is invalid or unresolved.",
        "Use `head`, `base`, or a valid `Name <email>`.",
    ),
    entry(
        "plan.empty",
        "The plan has no units.",
        "Add a unit for the target changes.",
    ),
    entry(
        "plan.invalid",
        "The plan is invalid.",
        "Read the findings and fix the plan before applying.",
    ),
    entry(
        "plan.resources",
        "The plan exceeded its memory or count limit.",
        "Reduce the plan to fit the documented limits.",
    ),
    entry(
        "plan.schedule",
        "The authored schedule is missing, unreadable, or malformed.",
        "Fix or remove the schedule file, then validate the plan.",
    ),
    entry(
        "plan.schema",
        "The input parses but its fields do not match the required plan format.",
        "Fix the format errors, then validate the plan.",
    ),
    entry(
        "plan.timestamp",
        "A replay timestamp cannot be represented.",
        "Use a whole-second timestamp in the supported date range.",
    ),
    entry(
        "plan.unsupported_policy",
        "A range-only policy was supplied for a single-commit input.",
        "Use the policy with a range or remove it.",
    ),
    entry(
        "policy.contradiction",
        "The selected policy options conflict.",
        "Remove one conflicting option or clarify the policy.",
    ),
    entry(
        "policy.forbidden_trailer",
        "A commit message has a trailer the plan forbids.",
        "Remove the trailer or change the policy.",
    ),
    entry(
        "policy.missing_trailer",
        "A commit message is missing a required trailer.",
        "Add the trailer to the unit message.",
    ),
    entry(
        "policy.subject_only",
        "A commit message has body text, but the plan requires a concise subject-only message.",
        "Remove the body text or set `policy.subject_only = false` when the detail is needed.",
    ),
    entry(
        "replay.path_conflict",
        "Replay would overwrite an unassigned file or directory.",
        "Assign the conflicting path or resolve the file/directory conflict.",
    ),
    entry(
        "repo.ambiguous_object",
        "A source commit prefix matches multiple local objects.",
        "Use a longer commit ID that identifies one object.",
    ),
    entry(
        "repo.base_not_parent",
        "A single-commit plan base is not the target's first parent.",
        "Use the target's first parent or provide a range.",
    ),
    entry(
        "repo.branch",
        "The current branch name is invalid for this administrative operation.",
        "Check out a valid branch and retry.",
    ),
    entry(
        "repo.branch_moved",
        "The branch or HEAD changed during the operation.",
        "Check the new state and confirm the intended branch before retrying.",
    ),
    entry(
        "repo.checkout",
        "Gitmonger could not check out or restore tracked files.",
        "Read the checkout detail, then restore or clean the working copy deliberately.",
    ),
    entry(
        "repo.clock",
        "The system clock cannot represent the requested commit time.",
        "Use a representable schedule or fix the clock input.",
    ),
    entry(
        "repo.descendants",
        "Descendant data conflicts with the source commits or original branch head.",
        "Check branch history and use a linear descendant range within the limit.",
    ),
    entry(
        "repo.detached",
        "HEAD is detached, but this operation needs a branch.",
        "Check out the intended local branch and retry.",
    ),
    entry(
        "repo.diff",
        "Gitmonger could not read the repository diff or compare the base and target.",
        "Check the repository state and retry the comparison.",
    ),
    entry(
        "repo.dirty",
        "The operation requires a clean working copy, but it has changes.",
        "Commit, stash, or otherwise resolve the changes before retrying.",
    ),
    entry(
        "repo.gate_lock",
        "Another operation holds the lock, or Gitmonger could not manage it.",
        "Wait for the operation. Use `gitmonger unlock` to inspect a lock left by a killed process.",
    ),
    entry(
        "repo.hash",
        "Gitmonger could not compute a repository object hash.",
        "Check the object and retry.",
    ),
    entry(
        "repo.head",
        "Gitmonger could not resolve HEAD or its commit.",
        "Check HEAD and the current branch, then use a valid revision.",
    ),
    entry(
        "repo.head_changed",
        "HEAD changed during checkout or a check.",
        "Check the new HEAD and confirm the intended state before retrying.",
    ),
    entry(
        "repo.head_restore",
        "Gitmonger could not restore the original HEAD.",
        "Check HEAD and working-copy status before recovery.",
    ),
    entry(
        "repo.hooks",
        "Gitmonger could not read or represent repository hook metadata.",
        "Check the hook configuration and paths.",
    ),
    entry(
        "repo.identity",
        "Git author or committer identity is missing.",
        "Configure a valid Git identity and retry.",
    ),
    entry(
        "repo.invalid_input",
        "A repository write input is invalid.",
        "Read the detail and provide a valid object or ref.",
    ),
    entry(
        "repo.invalid_object",
        "A required repository object is invalid or unreadable.",
        "Check repository integrity and retry with a valid object.",
    ),
    entry(
        "repo.invalid_path",
        "A repository path cannot be resolved for this operation.",
        "Fix the path or check the base and target trees.",
    ),
    entry(
        "repo.invalid_range",
        "The range is empty, malformed, or has an invalid base.",
        "Use a non-empty linear `base..head` range.",
    ),
    entry(
        "repo.invalid_revision",
        "Gitmonger could not resolve the requested revision.",
        "Use an existing commit or range.",
    ),
    entry(
        "repo.merge_target",
        "The target is a merge commit; replay requires one parent.",
        "Choose a single-parent target or a supported range.",
    ),
    entry(
        "repo.no_repository",
        "No usable Git repository exists at the requested path.",
        "Run inside a repository or give its correct path.",
    ),
    entry(
        "repo.no_worktree",
        "This operation needs a working copy, but none is available.",
        "Use a non-bare checkout with a working tree.",
    ),
    entry(
        "repo.non_linear_range",
        "The range is not a single-parent history.",
        "Choose a linear range or resolve the merge history.",
    ),
    entry(
        "repo.non_utf8_path",
        "The CLI cannot represent this Git path as UTF-8.",
        "Rename the path to use UTF-8 or handle it outside Gitmonger.",
    ),
    entry(
        "repo.non_utf8_subject",
        "The CLI cannot represent this commit subject as UTF-8.",
        "Change the subject or use an input the CLI can represent.",
    ),
    entry(
        "repo.notes",
        "Git notes used to save check results could not be read or written.",
        "Check Git notes permissions. Checks still run without saved results.",
    ),
    entry(
        "repo.object_prefix",
        "The source commit prefix is too short or matches no local commit.",
        "Use a longer prefix that identifies one local commit.",
    ),
    entry(
        "repo.path_conflict",
        "Checkout or restore would create a tracked file/directory conflict.",
        "Check the conflicting paths and resolve the transition deliberately.",
    ),
    entry(
        "repo.process",
        "A repository helper command failed.",
        "Read the process detail and check that the repository tools are available.",
    ),
    entry(
        "repo.provenance",
        "The replay commits do not form a single-parent chain back to the target.",
        "Use a supported linear range ending at the intended target.",
    ),
    entry(
        "repo.range_multi_author",
        "The range has multiple authors, but no author policy is set.",
        "Set the author policy to `head`, `base`, or a valid identity.",
    ),
    entry(
        "repo.range_unsupported",
        "The range shape is not supported for replay.",
        "Use one commit or a linear `base..head` range.",
    ),
    entry(
        "repo.ref_commit",
        "Gitmonger could not commit a ref transaction.",
        "Check the refs and expected values before retrying.",
    ),
    entry(
        "repo.ref_edit",
        "The requested ref edit is invalid or failed.",
        "Check the ref name and expected value.",
    ),
    entry(
        "repo.ref_prepare",
        "Gitmonger could not prepare a ref transaction.",
        "Check for concurrent ref changes and retry with the current value.",
    ),
    entry(
        "repo.refs",
        "A required repository ref could not be read or created.",
        "Check the relevant refs and resolve the reported conflict.",
    ),
    entry(
        "repo.resources",
        "A repository operation exceeded a memory, size, or count limit.",
        "Reduce the repository input to fit the documented limits.",
    ),
    entry(
        "repo.rev_walk",
        "Gitmonger could not finish walking repository history.",
        "Check the history and use a valid range within the limit.",
    ),
    entry(
        "repo.root",
        "The target has no supported replay parent.",
        "Choose a non-root target or use a supported range.",
    ),
    entry(
        "repo.root_target",
        "The target is a root commit with no supported base.",
        "Choose a target with a parent.",
    ),
    entry(
        "repo.signature_invalid",
        "A created signature is invalid under the signing policy.",
        "Fix signing configuration or choose a valid identity before applying.",
    ),
    entry(
        "repo.signature_untrusted",
        "The signing policy does not trust the created signature.",
        "Check the signature status and trust settings before accepting it.",
    ),
    entry(
        "repo.signing",
        "The signing backend could not create the required signature.",
        "Configure the signer and retry; do not apply unsigned output when signing is required.",
    ),
    entry(
        "repo.state",
        "The repository state does not allow this operation.",
        "Read the detailed finding and fix the reported state.",
    ),
    entry(
        "repo.status",
        "Gitmonger could not read repository status.",
        "Check repository access and working-copy state, then retry.",
    ),
    entry(
        "repo.target_not_head",
        "The target is not HEAD and has no supported linear path to branch HEAD.",
        "Use branch HEAD as the target or provide a supported linear descendant range.",
    ),
    entry(
        "repo.target_published",
        "The target or a source commit is reachable from a remote ref.",
        "Check publication policy; use the override only when intended.",
    ),
    entry(
        "repo.tree",
        "Gitmonger could not read, decode, or write a repository tree.",
        "Check repository object integrity and retry.",
    ),
    entry(
        "repo.unborn",
        "The current branch has no commits.",
        "Use a repository with an existing commit.",
    ),
    entry(
        "repo.undo_no_completed_backup",
        "No complete backup/run pair with matching replay records is available for undo.",
        "Check the administrative refs for a complete pair.",
    ),
    entry(
        "repo.undo_postcondition",
        "Undo did not restore the expected branch and working-copy state.",
        "Check the branch, HEAD, and working copy before manual recovery.",
    ),
    entry(
        "repo.undo_stale",
        "The current branch no longer points to the run selected for undo.",
        "Check where the branch moved. Retry only if this is the intended run.",
    ),
    entry(
        "repo.unsupported",
        "The repository backend cannot do this operation.",
        "Check the detail and use a supported repository state or operation.",
    ),
    entry(
        "repo.untracked_clobber",
        "Checkout or restore would overwrite untracked files Gitmonger preserved.",
        "Move or remove the untracked files before retrying.",
    ),
    entry(
        "repo.upstream",
        "Gitmonger could not read or use the configured branch upstream.",
        "Check the upstream setting or provide an explicit target.",
    ),
    entry(
        "repo.write",
        "Gitmonger could not write a repository object or commit.",
        "Check repository permissions and the reported object detail.",
    ),
    entry(
        "todo.ambiguous_commit",
        "A todo commit prefix matches multiple commits in the range.",
        "Use a longer commit ID.",
    ),
    entry(
        "todo.commit_missing",
        "A todo command has no commit ID.",
        "Add the source commit ID to the todo entry.",
    ),
    entry(
        "todo.duplicate_commit",
        "A todo commit appears more than once.",
        "Keep one todo entry per source commit.",
    ),
    entry(
        "todo.fixup_flag",
        "A fixup command has an option where its commit ID should be.",
        "Provide the fixup commit ID without an option.",
    ),
    entry(
        "todo.input",
        "Gitmonger could not read the interactive-rebase todo file.",
        "Check the todo path and permissions.",
    ),
    entry(
        "todo.input_limit",
        "The todo file exceeds its byte limit.",
        "Shorten the todo file to fit the limit.",
    ),
    entry(
        "todo.input_utf8",
        "The interactive-rebase todo file is not valid UTF-8.",
        "Save the todo file as UTF-8.",
    ),
    entry(
        "todo.lines_limit",
        "The todo file exceeds its line limit.",
        "Shorten the todo file to fit the limit.",
    ),
    entry(
        "todo.mapping",
        "Todo entries could not be matched consistently to source changes.",
        "Regenerate the todo list and import it against the same range.",
    ),
    entry(
        "todo.message",
        "A kept source commit has no subject.",
        "Give it a subject or explicitly drop the commit.",
    ),
    entry(
        "todo.missing_commit",
        "The todo list does not include every source commit exactly once.",
        "Add each missing commit once or explicitly drop it.",
    ),
    entry(
        "todo.no_previous",
        "Squash or fixup has no earlier kept todo entry.",
        "Put it after a kept pick or reword entry.",
    ),
    entry(
        "todo.option",
        "A todo command has an option where its commit ID should be.",
        "Remove the option and provide the source commit ID.",
    ),
    entry(
        "todo.range_required",
        "Todo import needs a non-empty linear `base..head` range.",
        "Provide a supported `base..head` range.",
    ),
    entry(
        "todo.resources",
        "Todo import exceeded its memory or count limit.",
        "Shorten the todo or source range to fit the limits.",
    ),
    entry(
        "todo.syntax",
        "A todo line is malformed.",
        "Fix the reported line using a supported command and commit ID.",
    ),
    entry(
        "todo.unknown_command",
        "A todo line uses an unknown command.",
        "Use `pick`, `reword`, `squash`, `fixup`, or `drop`.",
    ),
    entry(
        "todo.unknown_commit",
        "A todo commit is not in the selected range.",
        "Use a commit ID from the selected range.",
    ),
    entry(
        "todo.unsupported_command",
        "The todo command is recognized but unsupported for import.",
        "Use `pick`, `reword`, `squash`, `fixup`, or `drop`.",
    ),
    entry(
        "unit.empty",
        "A plan unit has no paths or hunks.",
        "Assign changed paths or hunks, or remove the unit.",
    ),
    entry(
        "usage",
        "The command arguments or input syntax are invalid.",
        "Read the usage detail and fix the arguments.",
    ),
    entry(
        "verify.descendant_mismatch",
        "A rewritten descendant differs from its source tree, identities, message, or headers.",
        "Compare it with the source commit. Gitmonger did not move the branch.",
    ),
    entry(
        "verify.failed",
        "Verification could not confirm that the range meets the requested checks.",
        "Review the findings and correct the reported issue.",
    ),
    entry(
        "verify.plan_drift",
        "The verified range differs from its saved plan or source records.",
        "Check the range and plan metadata before accepting the result.",
    ),
    entry(
        "verify.reparent",
        "The rewritten descendants or saved reparent plan conflict with the original commits.",
        "Check the descendant range and saved reparent plan.",
    ),
    entry(
        "verify.signature",
        "A commit violates the selected signature policy.",
        "Check the signature and recreate or verify the range with the required policy.",
    ),
    entry(
        "verify.tree_mismatch",
        "The final tree differs from the target tree.",
        "Check the changed paths before publishing the range.",
    ),
];

/// Return the bounded catalog used by [`explanation`].
#[must_use]
pub const fn catalog() -> &'static [CodeExplanation] {
    CATALOG
}

/// Return a copy of the explanation for a known code.
#[must_use]
pub fn explanation(code: &str) -> Option<CodeExplanation> {
    CATALOG.iter().find(|entry| entry.code == code).copied()
}

/// Return the bounded catalog of known finding and error explanations.
#[must_use]
pub const fn known_codes() -> &'static [CodeExplanation] {
    catalog()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    /// String literals outside this file that share a code namespace but are
    /// not emitted codes: file names, jj script field paths and codes that
    /// exist only in tests.
    const NOT_CODES: &[&str] = &[
        "churn.test",
        "gate.log",
        "plan.toml",
        "plan.yaml",
        "policy.author",
        "policy.gate",
        "policy.sign",
        "policy.signer",
        "policy.signoff",
        "repo.injected",
        "unit.body",
        "unit.hunks",
        "unit.message",
        "unit.path",
    ];

    fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries = std::fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_else(|error| panic!("list {}: {error}", dir.display()));
        entries.sort();
        for path in entries {
            if path.is_dir() {
                rust_sources(&path, out);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                out.push(path);
            }
        }
    }

    fn is_code_shaped(literal: &str, namespaces: &BTreeSet<&str>) -> bool {
        let Some((namespace, code)) = literal.split_once('.') else {
            return false;
        };
        namespaces.contains(namespace)
            && code.starts_with(|first: char| first.is_ascii_lowercase())
            && code
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
    }

    /// Every string literal in the workspace sources, except this catalog file,
    /// that is a bare catalog code or has the `"<namespace>.<code>"` shape of a
    /// namespace the catalog already uses.
    fn emitted_codes() -> BTreeSet<String> {
        let namespaces = super::catalog()
            .iter()
            .filter_map(|entry| entry.code.split_once('.').map(|(namespace, _)| namespace))
            .collect::<BTreeSet<_>>();
        let bare = super::catalog()
            .iter()
            .map(|entry| entry.code)
            .filter(|code| !code.contains('.'))
            .collect::<BTreeSet<_>>();
        let catalog_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/findings.rs");
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut crate_dirs = std::fs::read_dir(&crates)
            .expect("read the crates directory")
            .map(|entry| entry.map(|entry| entry.path().join("src")))
            .collect::<Result<Vec<_>, _>>()
            .expect("list the crates directory");
        crate_dirs.sort();
        let mut sources = Vec::new();
        for dir in crate_dirs.iter().filter(|dir| dir.is_dir()) {
            rust_sources(dir, &mut sources);
        }
        assert!(sources.len() > 50, "found only {} sources", sources.len());
        let mut codes = BTreeSet::new();
        let catalog_file = std::fs::canonicalize(catalog_file).expect("locate the catalog file");
        let mut skipped_catalog = false;
        for path in sources {
            if std::fs::canonicalize(&path).is_ok_and(|path| path == catalog_file) {
                skipped_catalog = true;
                continue;
            }
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            for literal in text.split('"').skip(1).step_by(2) {
                if bare.contains(literal) || is_code_shaped(literal, &namespaces) {
                    codes.insert(literal.to_owned());
                }
            }
        }
        assert!(
            skipped_catalog,
            "the catalog file was not among the sources"
        );
        codes
    }

    #[test]
    fn catalog_matches_the_codes_the_sources_emit() {
        let emitted = emitted_codes();
        let not_codes = NOT_CODES.iter().copied().collect::<BTreeSet<_>>();
        let uncataloged = emitted
            .iter()
            .filter(|code| super::explanation(code).is_none() && !not_codes.contains(code.as_str()))
            .collect::<Vec<_>>();
        assert!(
            uncataloged.is_empty(),
            "codes missing from the catalog: {uncataloged:?}"
        );
        let stale_allowances = not_codes
            .iter()
            .filter(|literal| !emitted.contains(**literal) || super::explanation(literal).is_some())
            .collect::<Vec<_>>();
        assert!(
            stale_allowances.is_empty(),
            "stale NOT_CODES entries: {stale_allowances:?}"
        );
        let unemitted = super::catalog()
            .iter()
            .filter(|entry| !emitted.contains(entry.code))
            .map(|entry| entry.code)
            .collect::<Vec<_>>();
        assert!(
            unemitted.is_empty(),
            "catalog codes no source emits: {unemitted:?}"
        );
    }

    #[test]
    fn catalog_is_bounded_sorted_unique_and_nonempty() {
        assert_ne!(super::catalog(), []);
        assert!(
            super::catalog()
                .windows(2)
                .all(|entries| entries[0].code < entries[1].code)
        );
        assert!(super::catalog().iter().all(|entry| !entry.code.is_empty()
            && !entry.meaning.is_empty()
            && !entry.remedy.is_empty()));
    }

    #[test]
    fn representative_codes_serialize_and_unknown_codes_are_rejected() {
        let entry = super::explanation("coverage.missing");
        assert!(entry.is_some(), "known code missing from catalog");
        let Some(entry) = entry else {
            return;
        };
        assert_eq!(entry.code, "coverage.missing");
        let serialized = serde_json::to_value(entry);
        assert!(serialized.is_ok());
        let Some(serialized) = serialized.ok() else {
            return;
        };
        assert_eq!(serialized["code"], "coverage.missing");
        assert!(serialized["meaning"].is_string());
        assert!(serialized["remedy"].is_string());
        assert!(super::explanation("coverage.not_a_real_code").is_none());
        assert!(super::explanation("repo.unknown").is_none());
    }

    #[test]
    fn structural_replacement_explains_required_grouping() {
        let entry = super::explanation("coverage.split_structure");
        assert!(entry.is_some(), "structural finding missing from catalog");
        let Some(entry) = entry else {
            return;
        };
        assert!(entry.meaning.contains("replacement"));
        assert!(entry.remedy.contains("rename pairs"));
        assert!(entry.remedy.contains("one unit"));
    }

    #[test]
    fn catalog_covers_each_major_surface() {
        for code in [
            "plan.schema",
            "repo.no_repository",
            "gate.failed",
            "hunk.stale",
            "order.forward_reference",
            "policy.subject_only",
            "forge.invalid_remote",
            "churn.blame_unavailable",
            "todo.unsupported_command",
            "todo.input_utf8",
            "hc.evidence_schema",
            "hc.hash",
            "hc.input",
            "hc.input_limit",
            "hc.input_utf8",
            "hc.resources",
            "hc.rewrite_schema",
            "hc.unsupported",
            "repo.ambiguous_object",
            "repo.object_prefix",
            "jj.invalid_change_id",
            "repo.descendants",
            "repo.provenance",
            "verify.descendant_mismatch",
            "verify.reparent",
            "verify.tree_mismatch",
        ] {
            assert!(super::explanation(code).is_some(), "missing {code}");
        }
    }
}
