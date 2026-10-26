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
        "A backup/run slot does not prove a completed replay.",
        "Inspect the slot findings and use only a complete paired slot for undo.",
    ),
    entry(
        "admin.invalid_ref_target",
        "An administrative ref points at an invalid or missing target.",
        "Inspect the ref target before pruning or selecting it for undo.",
    ),
    entry(
        "admin.malformed_ref",
        "An administrative ref does not have the canonical branch and slot shape.",
        "Inspect the ref and repair or remove it through an explicit administrative action.",
    ),
    entry(
        "admin.orphan_ref",
        "A recognized backup or run slot lacks its matching counterpart.",
        "Inspect the refs and do not use the orphan as an undo target.",
    ),
    entry(
        "churn.blame_history_limit",
        "Base-side blame was omitted because bounded first-parent history did not reach a root.",
        "Use the remaining co-change evidence and review blame grouping manually.",
    ),
    entry(
        "churn.blame_origin_outside_history",
        "A base-side line origin falls outside the bounded history inspected for churn.",
        "Review the path manually or provide a history that contains its origin.",
    ),
    entry(
        "churn.blame_source",
        "A historical commit, tree, or blob needed for base-side blame could not be read.",
        "Inspect repository history and review the affected blame grouping manually.",
    ),
    entry(
        "churn.blame_source_limit",
        "Base-side blame was omitted because historical source blobs exceeded a bound.",
        "Use the remaining co-change evidence and review blame grouping manually.",
    ),
    entry(
        "churn.blame_unavailable",
        "Blame evidence was unavailable for a path.",
        "Review that path manually; the remaining bounded churn evidence is still reported.",
    ),
    entry(
        "churn.cochange_limit",
        "Historical co-change evidence exceeded its configured bound.",
        "Use the bounded evidence reported or review the affected paths manually.",
    ),
    entry(
        "churn.coverage",
        "Churn evidence does not match the endpoint path inventory.",
        "Recompute churn evidence from the same base and target snapshot.",
    ),
    entry(
        "churn.history",
        "A historical commit or parent could not be read for churn analysis.",
        "Inspect repository history and retry, or review the resulting grouping manually.",
    ),
    entry(
        "churn.history_cycle",
        "History traversal encountered a cycle or repeated commit.",
        "Inspect the repository history and retry with a valid linear ancestry.",
    ),
    entry(
        "churn.history_diff",
        "A historical parent-to-commit diff could not be read.",
        "Inspect the affected history and review the churn grouping manually.",
    ),
    entry(
        "churn.history_limit",
        "The bounded first-parent history limit was reached.",
        "Review older co-change evidence manually; the planner does not inspect beyond the bound.",
    ),
    entry(
        "churn.history_merge_stop",
        "Churn history traversal stopped at a merge commit.",
        "Review merge-related coupling manually; churn follows first-parent history.",
    ),
    entry(
        "churn.history_root_stop",
        "Churn history traversal reached a root commit.",
        "Review paths whose history ends at the root when more evidence is needed.",
    ),
    entry(
        "churn.object",
        "A resolved churn object id could not be parsed.",
        "Verify the repository object and retry the read-only churn analysis.",
    ),
    entry(
        "churn.paths_limit",
        "The bounded churn path or history-path limit was exceeded.",
        "Reduce the analyzed range or review the affected paths manually.",
    ),
    entry(
        "churn.resources",
        "A bounded churn allocation or counter could not be completed.",
        "Reduce the analyzed input or review the reported evidence manually.",
    ),
    entry(
        "churn.snapshot",
        "Churn evidence does not match the planner snapshot.",
        "Recompute evidence from the same immutable endpoint analysis.",
    ),
    entry(
        "churn.source",
        "Base-side source evidence could not be read for churn analysis.",
        "Inspect the affected source path and review its grouping manually.",
    ),
    entry(
        "coverage.duplicate",
        "A changed path or hunk is assigned to more than one unit.",
        "Assign each changed path or hunk to exactly one unit.",
    ),
    entry(
        "coverage.missing",
        "A target-changed path or hunk is assigned to no unit.",
        "Add the missing path or hunk to one unit.",
    ),
    entry(
        "coverage.split_pair",
        "A coupled path pair is assigned to different units.",
        "Review the split and keep coupled files together when they must change together.",
    ),
    entry(
        "coverage.split_rename",
        "The old and new sides of a rename are assigned to different units.",
        "Place both rename paths in one unit.",
    ),
    entry(
        "coverage.split_structure",
        "A file or directory replacement is split across units, possibly with its rename pairs.",
        "Keep the replacing leaf, affected directory leaves, and their associated rename pairs in one unit.",
    ),
    entry(
        "coverage.unknown",
        "A unit names a path or hunk absent from the target changes.",
        "Remove the unknown assignment or correct the plan target.",
    ),
    entry(
        "forge.base_mismatch",
        "The authored base branch does not resolve to the selected range base.",
        "Choose a base branch at the selected range base or change the range deliberately.",
    ),
    entry(
        "forge.invalid_branch",
        "A forge branch or prefix is not a safe Git refname.",
        "Use a valid branch name or branch prefix and retry formatting.",
    ),
    entry(
        "forge.invalid_message",
        "A source commit message contains a byte that the shell rendering cannot carry.",
        "Inspect the source message and choose a representable range or output path.",
    ),
    entry(
        "forge.invalid_remote",
        "The forge remote is empty, unsafe, or would be parsed as an option.",
        "Use a non-empty remote name that is safe as a command argument.",
    ),
    entry(
        "forge.resources",
        "Forge command formatting exceeded a bounded resource.",
        "Reduce the source range or review the commands manually.",
    ),
    entry(
        "gate.base_failed",
        "The gate failed on the original target's parent.",
        "Fix the baseline before changing the plan; no unit is blamed.",
    ),
    entry(
        "gate.cache_read",
        "The gate cache could not be read, or the host could not be fingerprinted and the cache was disabled for the session.",
        "Inspect the cache error; execution evidence remains authoritative and can be rerun without the cache. A missing fingerprint means `rustc -vV` did not report its release, commit hash and host.",
    ),
    entry(
        "gate.cache_write",
        "The gate result could not be written to the cache.",
        "Inspect cache permissions or storage; rerun when cache evidence is needed.",
    ),
    entry(
        "gate.capture",
        "A gate output stream could not be captured.",
        "Inspect the process and output environment, then rerun the gate.",
    ),
    entry(
        "gate.descendant_failed",
        "The requested gate failed on a rewritten descendant commit.",
        "Read the descendant gate output and repair that commit or its gate before retrying.",
    ),
    entry(
        "gate.dirtied_working_copy",
        "The gate modified tracked files after the commit was checked out.",
        "Inspect the listed paths and fix or isolate the gate before retrying.",
    ),
    entry(
        "gate.failed",
        "A gate failed for an intermediate unit.",
        "Read the gate output and repair the unit or its prerequisites.",
    ),
    entry(
        "gate.interrupted",
        "An interrupt stopped the gate's process group, or arrived before the gate ran; the series stopped and the original checkout was restored.",
        "Rerun the command when ready; check gate.restored before doing anything else.",
    ),
    entry(
        "gate.kill",
        "The gate process could not be stopped.",
        "Inspect the process state and rerun after the failed process has exited.",
    ),
    entry(
        "gate.orphaned_output",
        "A process the gate started kept the gate's output open after the gate exited; gitmonger killed the gate's process group after a short grace.",
        "Make the gate wait for or stop the processes it starts, such as watchers and servers.",
    ),
    entry(
        "gate.repair_hint",
        "The failed unit may need an earlier dependency or a merged unit.",
        "Review dependency order and consider merging the indicated units before retrying.",
    ),
    entry(
        "gate.spawn",
        "The gate executable could not be started.",
        "Verify the executable and its direct argv, then rerun the gate.",
    ),
    entry(
        "gate.target_failed",
        "The gate failed on the original target commit.",
        "Fix the target baseline before changing the plan; no unit is blamed.",
    ),
    entry(
        "gate.timeout",
        "A gate was still running when --gate-timeout elapsed; gitmonger killed its process group and failed the stage.",
        "Raise --gate-timeout or find what keeps the gate from finishing, then rerun.",
    ),
    entry(
        "gate.unprobed",
        "No reachability probe was available for the detected language.",
        "Treat the gate result as a stated gap and review the language coverage manually.",
    ),
    entry(
        "gate.untracked_output",
        "The gate left untracked output in the working copy.",
        "Inspect and remove or preserve the output explicitly before retrying.",
    ),
    entry(
        "gate.vacuous",
        "The gate passed without compiling the unit's probed-language sources.",
        "Choose a gate that reaches the changed sources or review the probe evidence.",
    ),
    entry(
        "gate.wait",
        "The gate process status could not be collected.",
        "Inspect the process environment and rerun the gate.",
    ),
    entry(
        "hc.evidence_schema",
        "The hc log evidence is malformed or uses an unsupported JSON shape.",
        "Provide complete `hc log --json` evidence matching the rewrite source commit.",
    ),
    entry(
        "hc.hash",
        "A local fingerprint could not be represented during hc import.",
        "Retry with a supported source catalog and report a reproducible importer failure.",
    ),
    entry(
        "hc.input",
        "An hc rewrite or log evidence file could not be read.",
        "Check both input paths and permissions, then retry with the matching files.",
    ),
    entry(
        "hc.input_limit",
        "An hc JSON input exceeds its per-file byte limit.",
        "Reduce each input file to at most 8 MiB and retry.",
    ),
    entry(
        "hc.input_utf8",
        "An hc JSON input is not valid UTF-8 text.",
        "Save both hc JSON inputs as UTF-8 and retry.",
    ),
    entry(
        "hc.resources",
        "hc import exceeded a bounded input or mapping resource.",
        "Reduce the repository comparison or input size within the documented bounds.",
    ),
    entry(
        "hc.rewrite_schema",
        "The hc rewrite input is malformed or uses an unsupported JSON shape.",
        "Provide a supported `hc rewrite` JSON document with one source rewrite.",
    ),
    entry(
        "hc.unsupported",
        "The hc rewrite or evidence cannot be mapped unambiguously to local endpoint changes.",
        "Refresh matching `hc log --json` evidence and keep assignments within supported paths and hunks.",
    ),
    entry(
        "hunk.resources",
        "A bounded hunk catalog allocation or count could not be completed.",
        "Reduce the endpoint source size or review the hunk input manually.",
    ),
    entry(
        "hunk.stale",
        "A hunk fingerprint does not match the hunk at its recorded index.",
        "Regenerate hunk evidence from the current target and update the plan.",
    ),
    entry(
        "hunk.unsupported",
        "Hunks require unchanged-mode regular text paths; additions, deletions, mode changes, binary files, symlinks, and gitlinks are unsupported.",
        "Assign unsupported changes as whole paths, or refresh the hunk evidence if its address no longer resolves.",
    ),
    entry(
        "jj.divergent_change",
        "Jujutsu resolved a change ID different from the requested prefix.",
        "Inspect the Jujutsu resolution and retry with an unambiguous change ID.",
    ),
    entry(
        "jj.invalid_change_id",
        "The supplied Jujutsu change ID is not a strict lowercase prefix.",
        "Use a non-empty lowercase hexadecimal change ID prefix.",
    ),
    entry(
        "jj.invalid_data",
        "A plan path or message cannot be represented by the generated Jujutsu script.",
        "Remove unsupported bytes or fields and retry script generation.",
    ),
    entry(
        "jj.invalid_executable",
        "The configured Jujutsu executable cannot be represented safely.",
        "Provide an executable path without unsupported bytes or shell metacharacters.",
    ),
    entry(
        "jj.process",
        "The directly invoked Jujutsu process failed or returned malformed output.",
        "Inspect the Jujutsu executable and bounded output, then retry.",
    ),
    entry(
        "jj.resources",
        "Jujutsu script generation exceeded a bounded resource.",
        "Reduce the plan or its text within the documented script limits.",
    ),
    entry(
        "jj.unsupported",
        "The selected plan or repository state has no faithful Jujutsu script representation.",
        "Use a supported whole-path plan and repository state, or apply through Gitmonger.",
    ),
    entry(
        "message.body_wrap",
        "A message body line, including an inherited range trailer, exceeds the configured wrap width.",
        "Wrap authored body lines or set `policy.body_wrap` to the reported inherited-trailer width.",
    ),
    entry(
        "message.multiline",
        "A subject contains a newline.",
        "Keep the subject on one line and move detail into the body.",
    ),
    entry(
        "message.style",
        "A subject does not match the style requested by the plan.",
        "Rewrite the subject to satisfy the declared style or set the policy deliberately.",
    ),
    entry(
        "message.subject_too_long",
        "A subject exceeds the configured maximum length.",
        "Shorten the subject or adjust the declared subject limit deliberately.",
    ),
    entry(
        "order.cycle",
        "The dependency graph contains a strongly connected unit component.",
        "Review the component and merge or otherwise resolve the cycle.",
    ),
    entry(
        "order.extraction",
        "Dependency extraction could not complete for a source path.",
        "Review the parser detail and order the affected units manually.",
    ),
    entry(
        "order.forward_reference",
        "A unit uses a module introduced by a later unit.",
        "Move the introducing unit earlier or merge the dependent units.",
    ),
    entry(
        "order.internal",
        "Dependency ordering reached a state its own invariants rule out.",
        "Report the failure with its detail and order the affected units manually.",
    ),
    entry(
        "order.resources",
        "A bounded dependency-ordering allocation or count was exceeded.",
        "Reduce the analyzed input or order the affected units manually.",
    ),
    entry(
        "order.unresolved",
        "A dependency reference could not be resolved unambiguously.",
        "Review the reference and order the affected units manually.",
    ),
    entry(
        "plan.author",
        "The range author policy is invalid or cannot be resolved.",
        "Use `head`, `base`, or a valid `Name <email>` identity.",
    ),
    entry(
        "plan.empty",
        "The plan contains no units.",
        "Add at least one unit covering the target changes.",
    ),
    entry(
        "plan.invalid",
        "The plan was rejected as invalid.",
        "Read the accompanying findings and correct the plan before applying it.",
    ),
    entry(
        "plan.resources",
        "A bounded plan allocation or count was exceeded.",
        "Reduce the plan input within the documented limits.",
    ),
    entry(
        "plan.schedule",
        "The authored schedule is missing, unreadable, or malformed.",
        "Fix or remove the schedule file and validate the plan again.",
    ),
    entry(
        "plan.schema",
        "The input is parseable but does not satisfy the plan schema.",
        "Correct the schema violations and validate the plan again.",
    ),
    entry(
        "plan.timestamp",
        "A requested replay timestamp cannot be represented.",
        "Use whole-second timestamps within the supported date range.",
    ),
    entry(
        "plan.unsupported_policy",
        "A range-only policy override was supplied for a single-commit input.",
        "Use the policy only with a range or remove the override.",
    ),
    entry(
        "policy.contradiction",
        "The selected policy options contradict one another.",
        "Remove the conflicting option or make the policy explicit.",
    ),
    entry(
        "policy.forbidden_trailer",
        "A commit message contains a trailer denied by the plan policy.",
        "Remove the denied trailer or change the policy deliberately.",
    ),
    entry(
        "policy.missing_trailer",
        "A required commit-message trailer is missing.",
        "Add the required trailer to the unit message.",
    ),
    entry(
        "replay.path_conflict",
        "Replay would overwrite an unassigned file or directory entry.",
        "Assign the conflicting path consistently or resolve the file/directory transition.",
    ),
    entry(
        "repo.ambiguous_object",
        "A hexadecimal source commit prefix matches multiple local objects.",
        "Use a longer full or unique commit object ID and retry the import.",
    ),
    entry(
        "repo.base_not_parent",
        "A single-commit plan base is not the target's first parent.",
        "Use the target's first parent as the base or use an explicit range.",
    ),
    entry(
        "repo.branch",
        "The current branch name is invalid for the requested administrative operation.",
        "Use a valid attached branch and retry.",
    ),
    entry(
        "repo.branch_moved",
        "The expected branch or HEAD changed during a guarded operation.",
        "Inspect the new state and retry only after confirming the intended branch.",
    ),
    entry(
        "repo.checkout",
        "The requested tracked checkout or restoration failed.",
        "Inspect the checkout detail and restore or clean the working copy deliberately.",
    ),
    entry(
        "repo.clock",
        "The system clock cannot represent the requested commit timestamp.",
        "Use a representable schedule or correct the clock input.",
    ),
    entry(
        "repo.descendants",
        "Validated descendant evidence is inconsistent with the source commits or original branch head.",
        "Inspect branch history and retry with a bounded linear descendant suffix.",
    ),
    entry(
        "repo.detached",
        "HEAD is detached where an attached branch is required.",
        "Check out the intended local branch and retry.",
    ),
    entry(
        "repo.diff",
        "The repository diff or endpoint comparison could not be read.",
        "Inspect repository state and retry the read-only comparison.",
    ),
    entry(
        "repo.dirty",
        "The working copy has changes where a clean state is required.",
        "Inspect and commit, stash, or otherwise resolve the changes before retrying.",
    ),
    entry(
        "repo.gate_lock",
        "Another operation holds the repository operation lock, or the lock cannot be taken, read or removed.",
        "Wait for the other operation to finish; run `gitmonger unlock` to inspect a lock left by a killed process.",
    ),
    entry(
        "repo.hash",
        "A repository object hash could not be computed.",
        "Inspect the repository object and retry the operation.",
    ),
    entry(
        "repo.head",
        "HEAD or its referenced commit could not be resolved.",
        "Inspect HEAD and the current branch, then retry with a valid revision.",
    ),
    entry(
        "repo.head_changed",
        "HEAD changed during a guarded checkout or gate operation.",
        "Inspect the new HEAD and retry only after confirming the intended state.",
    ),
    entry(
        "repo.head_restore",
        "The original HEAD could not be restored after a guarded operation.",
        "Inspect HEAD and working-copy status before taking a manual recovery action.",
    ),
    entry(
        "repo.hooks",
        "Repository hook metadata could not be read or represented.",
        "Inspect the hook configuration and retry with representable paths.",
    ),
    entry(
        "repo.identity",
        "The author or committer identity required for a commit is unavailable.",
        "Configure a valid Git identity and retry.",
    ),
    entry(
        "repo.invalid_input",
        "A repository writer input is invalid.",
        "Read the detail and provide a valid repository object or reference.",
    ),
    entry(
        "repo.invalid_object",
        "A required repository object is invalid or cannot be decoded.",
        "Verify repository integrity and retry with a valid object.",
    ),
    entry(
        "repo.invalid_path",
        "A repository path cannot be represented or resolved for the operation.",
        "Correct the path or review the endpoint tree before retrying.",
    ),
    entry(
        "repo.invalid_range",
        "The supplied range is empty, malformed, or has an invalid base.",
        "Use a non-empty `base..head` range with a valid linear ancestry.",
    ),
    entry(
        "repo.invalid_revision",
        "A requested revision could not be resolved.",
        "Use an existing commit or range revision.",
    ),
    entry(
        "repo.merge_target",
        "The target is a merge commit where a single-parent replay is required.",
        "Choose a supported single-parent target or use a supported range.",
    ),
    entry(
        "repo.no_repository",
        "No usable Git repository was found at the requested path.",
        "Run from a repository or provide the correct repository path.",
    ),
    entry(
        "repo.no_worktree",
        "The operation requires a working copy but none is available.",
        "Use a non-bare checkout with a working tree.",
    ),
    entry(
        "repo.non_linear_range",
        "The requested range is not a single-parent linear history.",
        "Select a linear range or resolve the merge history before retrying.",
    ),
    entry(
        "repo.non_utf8_path",
        "A Git path cannot be represented by the CLI's UTF-8 path model.",
        "Rename or otherwise handle the non-UTF-8 path outside this string interface.",
    ),
    entry(
        "repo.non_utf8_subject",
        "A commit subject cannot be represented by the CLI's UTF-8 string model.",
        "Inspect the commit and use an input whose subject is representable.",
    ),
    entry(
        "repo.notes",
        "The gate-cache notes ref could not be read or written.",
        "Inspect notes-ref permissions and retry; uncached execution remains authoritative.",
    ),
    entry(
        "repo.object_prefix",
        "A hexadecimal source commit prefix is too short or does not identify a local commit.",
        "Use a longer commit object ID that uniquely resolves in the repository.",
    ),
    entry(
        "repo.path_conflict",
        "Checkout or restoration would encounter a tracked path conflict.",
        "Inspect the conflicting paths and resolve the file/directory transition deliberately.",
    ),
    entry(
        "repo.process",
        "A repository helper process failed.",
        "Inspect the process detail and retry with the repository tools available.",
    ),
    entry(
        "repo.provenance",
        "Stored replay provenance is malformed or does not match its claimed source.",
        "Inspect the provenance chain and use a complete, source-matching replay slot.",
    ),
    entry(
        "repo.range_multi_author",
        "A range has multiple authors without an explicit author policy.",
        "Set the range author policy to `head`, `base`, or a valid identity.",
    ),
    entry(
        "repo.range_unsupported",
        "The requested range is outside the supported replay input shape.",
        "Use a supported single commit or linear base..head range.",
    ),
    entry(
        "repo.ref_commit",
        "A reference transaction could not be committed.",
        "Inspect the reference state and retry after confirming expected values.",
    ),
    entry(
        "repo.ref_edit",
        "A requested reference edit is invalid or failed.",
        "Inspect the ref name and expected value before retrying.",
    ),
    entry(
        "repo.ref_prepare",
        "A reference transaction could not be prepared.",
        "Inspect concurrent ref changes and retry with the current expected value.",
    ),
    entry(
        "repo.refs",
        "A required repository ref could not be read or allocated.",
        "Inspect the relevant refs and retry after resolving the reported conflict.",
    ),
    entry(
        "repo.resources",
        "A bounded repository allocation or operation limit was exceeded.",
        "Reduce the repository input or retry within the documented bounds.",
    ),
    entry(
        "repo.rev_walk",
        "Repository history traversal could not complete.",
        "Inspect the history and retry with a valid bounded range.",
    ),
    entry(
        "repo.root",
        "The repository target has no supported replay parent.",
        "Choose a non-root target or use a supported range.",
    ),
    entry(
        "repo.root_target",
        "The requested target is a root commit without a supported base.",
        "Choose a target with a supported parent.",
    ),
    entry(
        "repo.signature_invalid",
        "A created signature is invalid under the selected signing policy.",
        "Fix signing configuration or select a valid signing identity before applying.",
    ),
    entry(
        "repo.signature_untrusted",
        "A created signature has uncertain trust under the selected policy.",
        "Inspect the signature status and trust configuration before accepting it.",
    ),
    entry(
        "repo.signing",
        "The selected signing backend could not produce a required signature.",
        "Configure the signing identity or backend and retry; do not accept unsigned output when signing is required.",
    ),
    entry(
        "repo.state",
        "The repository is not in a state accepted by the requested operation.",
        "Read the detailed repository finding and correct that state before retrying.",
    ),
    entry(
        "repo.status",
        "Repository status could not be read.",
        "Inspect repository availability and working-copy state, then retry.",
    ),
    entry(
        "repo.target_not_head",
        "The non-head target has no supported bounded single-parent suffix to the current branch head.",
        "Keep the target at branch head or provide a validated linear descendant suffix.",
    ),
    entry(
        "repo.target_published",
        "The target or an included source commit is reachable from a remote ref.",
        "Review publication policy and pass the explicit override only when intended.",
    ),
    entry(
        "repo.tree",
        "A repository tree could not be read, decoded, or written.",
        "Inspect repository object integrity and retry.",
    ),
    entry(
        "repo.unborn",
        "The current branch has no commit yet.",
        "Use a repository with an existing commit for this operation.",
    ),
    entry(
        "repo.undo_no_completed_backup",
        "No backup/run pair with matching completed provenance is available for undo.",
        "Inspect administrative refs and choose a completed slot before retrying.",
    ),
    entry(
        "repo.undo_postcondition",
        "Undo did not establish the expected branch and working-copy state.",
        "Inspect branch, HEAD, and working-copy state before manual recovery.",
    ),
    entry(
        "repo.undo_stale",
        "The current branch does not point to the run selected for undo.",
        "Inspect the branch movement and retry only with the current intended run.",
    ),
    entry(
        "repo.unsupported",
        "The repository backend cannot perform the requested operation.",
        "Use a supported repository state or operation and inspect the detail.",
    ),
    entry(
        "repo.untracked_clobber",
        "Checkout or restoration would overwrite preserved untracked output.",
        "Move or remove the untracked output explicitly before retrying.",
    ),
    entry(
        "repo.upstream",
        "The configured branch upstream could not be read or used.",
        "Inspect the branch upstream configuration and retry with an explicit target.",
    ),
    entry(
        "repo.write",
        "A repository object or commit could not be written.",
        "Inspect repository permissions and the reported object detail before retrying.",
    ),
    entry(
        "todo.ambiguous_commit",
        "A todo commit abbreviation matches more than one commit in the selected range.",
        "Use a longer unambiguous commit id.",
    ),
    entry(
        "todo.commit_missing",
        "A todo command has no commit object id.",
        "Add the source commit id to the todo entry.",
    ),
    entry(
        "todo.duplicate_commit",
        "A todo commit appears more than once.",
        "Keep exactly one todo entry for each source commit.",
    ),
    entry(
        "todo.fixup_flag",
        "A fixup todo command was given an option where a commit id is required.",
        "Provide the fixup commit id without an option.",
    ),
    entry(
        "todo.input",
        "The interactive-rebase todo file could not be read.",
        "Check the todo path and permissions, then retry.",
    ),
    entry(
        "todo.input_limit",
        "The todo input exceeds its byte limit.",
        "Reduce the todo input within the documented limit.",
    ),
    entry(
        "todo.input_utf8",
        "The interactive-rebase todo file is not valid UTF-8 text.",
        "Save the todo file as UTF-8 and retry.",
    ),
    entry(
        "todo.lines_limit",
        "The todo input exceeds its line limit.",
        "Reduce the todo input within the documented limit.",
    ),
    entry(
        "todo.mapping",
        "Todo entries could not be mapped consistently to source changes.",
        "Regenerate the todo list and import it against the same source range.",
    ),
    entry(
        "todo.message",
        "A retained source commit has no subject.",
        "Provide a source commit with a non-empty subject or drop it explicitly.",
    ),
    entry(
        "todo.missing_commit",
        "The todo list does not contain every source commit exactly once.",
        "Add each missing source commit exactly once or use an explicit drop entry.",
    ),
    entry(
        "todo.no_previous",
        "Squash or fixup has no previous retained todo entry.",
        "Place squash or fixup after a retained pick or reword entry.",
    ),
    entry(
        "todo.option",
        "A todo command received an option where a commit id is required.",
        "Remove the option and provide the source commit id.",
    ),
    entry(
        "todo.range_required",
        "Todo import requires an explicit non-empty linear base..head range.",
        "Provide a supported base..head range.",
    ),
    entry(
        "todo.resources",
        "Todo import exceeded a bounded allocation.",
        "Reduce the todo or source range within the documented limits.",
    ),
    entry(
        "todo.syntax",
        "A todo line is malformed.",
        "Correct the reported line using a supported todo command and commit id.",
    ),
    entry(
        "todo.unknown_command",
        "A todo line uses an unknown command.",
        "Use a supported pick, reword, squash, fixup, or drop command.",
    ),
    entry(
        "todo.unknown_commit",
        "A todo commit is absent from the selected source range.",
        "Use a commit id from the selected range.",
    ),
    entry(
        "todo.unsupported_command",
        "A recognized todo command is outside the import contract.",
        "Use pick, reword, squash, fixup, or drop.",
    ),
    entry(
        "unit.empty",
        "A plan unit has no paths and no hunks.",
        "Assign changed paths or hunks to the unit, or remove it.",
    ),
    entry(
        "usage",
        "Command-line arguments or input syntax were rejected.",
        "Read the usage detail and correct the arguments.",
    ),
    entry(
        "verify.descendant_mismatch",
        "A rewritten descendant does not preserve its source tree, identities, message or headers.",
        "Inspect the rewritten descendant against its source commit; the branch was not moved.",
    ),
    entry(
        "verify.failed",
        "Verification did not establish the requested history invariant.",
        "Read the verification findings and correct the range or target.",
    ),
    entry(
        "verify.plan_drift",
        "The verified range differs from its recorded plan or provenance chain.",
        "Inspect the range and plan metadata before accepting the result.",
    ),
    entry(
        "verify.reparent",
        "The rewritten descendant suffix or captured reparent plan does not match its source evidence.",
        "Inspect the rewritten suffix and reparent receipt before accepting the verification result.",
    ),
    entry(
        "verify.signature",
        "A verified commit violates the selected signature policy.",
        "Inspect the signature status and recreate or verify the range with the required policy.",
    ),
    entry(
        "verify.tree_mismatch",
        "The verified final tree differs from the independent target tree.",
        "Inspect changed paths and stop before publishing the range.",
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
