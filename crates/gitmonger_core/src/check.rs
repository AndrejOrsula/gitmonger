//! Validate plans against snapshots and report findings and path coverage.
//! Repository checks read hunk data without changing Git.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use serde::{Deserialize, Serialize};

use crate::model::{MessageStyle, Plan, Policy, Timestamps, Unit};
use gitmonger_vcs::Snapshot;

/// Finding severity.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// The plan cannot be applied safely.
    Error,
    /// Review this finding. Warnings still allow apply.
    Warn,
}

/// One validation finding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Finding {
    /// Stable finding code.
    pub code: String,
    /// Finding severity.
    pub severity: Severity,
    /// Path associated with the finding, when there is one.
    pub path: Option<String>,
    /// One-based plan unit associated with the finding, when there is one.
    pub unit: Option<usize>,
    /// Human-readable detail.
    pub message: String,
}

/// Plan coverage counts.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Summary {
    /// Number of units in the plan.
    pub units: usize,
    /// Number of distinct changed paths in the snapshot.
    pub paths: usize,
    /// Number of distinct changed paths assigned to at least one unit.
    pub assigned: usize,
}

/// Findings and coverage counts for a plan.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CheckReport {
    /// Findings in deterministic plan and path order.
    pub findings: Vec<Finding>,
    /// Coverage counts.
    pub summary: Summary,
}

impl CheckReport {
    /// Whether the report contains no error finding.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.findings
            .iter()
            .all(|finding| finding.severity != Severity::Error)
    }

    /// Map the report to the public command exit code.
    ///
    /// Repository state errors take precedence over plan errors.  Warnings do
    /// not change the successful exit code.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        report_exit_code(&self.findings)
    }
}

pub(crate) fn report_exit_code(findings: &[Finding]) -> u8 {
    if findings
        .iter()
        .any(|finding| finding.severity == Severity::Error && finding.code.starts_with("repo."))
    {
        5
    } else if findings
        .iter()
        .any(|finding| finding.severity == Severity::Error)
    {
        2
    } else {
        0
    }
}

/// Check a plan against a snapshot.
#[must_use]
pub fn check(plan: &Plan, snapshot: &Snapshot) -> CheckReport {
    check_impl(plan, snapshot, None)
}

/// Read hunk evidence and check a plan without changing the repository.
///
/// # Errors
///
/// Returns a repository error when the snapshot or eligible endpoint blobs
/// cannot be read. Invalid-plan findings are returned in the report.
pub fn check_repository(
    repository: &std::path::Path,
    plan: &Plan,
) -> Result<CheckReport, gitmonger_vcs::BackendError> {
    use gitmonger_vcs::{Storage, VcsBackend, Writer};

    let backend = Writer::open(repository, Storage::Memory)?;
    let snapshot = backend.inspect(&plan.meta.target, &plan.meta.base)?;
    let catalog = crate::hunks::Catalog::read_for_plan(&backend, &snapshot, plan)?;
    Ok(check_with_catalog(plan, &snapshot, &catalog))
}

/// Check a plan using its endpoint hunk catalog.
///
/// The caller must construct the catalog from the same resolved base and
/// target; no repository access or mutation occurs during this check.
#[must_use]
pub fn check_with_catalog(
    plan: &Plan,
    snapshot: &Snapshot,
    catalog: &crate::hunks::Catalog,
) -> CheckReport {
    check_impl(plan, snapshot, Some(catalog))
}

fn check_impl(
    plan: &Plan,
    snapshot: &Snapshot,
    catalog: Option<&crate::hunks::Catalog>,
) -> CheckReport {
    // Repository state comes first so an oversized plan in an unsuitable
    // repository still reports `repo.*` and exits 5.
    let mut findings = Vec::new();
    check_repository_state(snapshot, &mut findings);
    if let Some(report) = check_plan_resources(plan, snapshot) {
        findings.extend(report.findings);
        return CheckReport {
            findings,
            summary: report.summary,
        };
    }

    let effective = crate::range::effective_plan(plan, snapshot);
    let changed_paths = snapshot
        .changes
        .iter()
        .map(|entry| entry.path.clone())
        .collect::<BTreeSet<_>>();

    check_authorship(snapshot, plan, &mut findings);

    if plan.units.is_empty() {
        findings.push(finding(
            "plan.empty",
            Severity::Error,
            None,
            None,
            "plan contains no units",
        ));
    }
    check_timestamp_policy(
        plan.meta.timestamps,
        plan.meta.schedule.as_deref(),
        &mut findings,
    );
    let assignments = collect_assignments(plan, catalog, &mut findings);
    check_coverage(&changed_paths, &assignments, &mut findings);
    if let Some(catalog) = catalog {
        check_hunk_coverage(catalog, &assignments, &mut findings);
    }
    check_policy_consistency(&plan.policy, &mut findings);

    let effective_assignments = assignments.effective();
    check_renames(snapshot, &effective_assignments, &mut findings);
    check_couples(plan, &changed_paths, &effective_assignments, &mut findings);
    check_structural_replacements(snapshot, &effective_assignments, &mut findings);
    match effective {
        Ok(effective) => match crate::range::inherited_trailers_for_plan(snapshot, &plan.policy) {
            Ok(inherited) => check_messages(&effective, plan, &inherited, &mut findings),
            Err(message) => findings.push(finding(
                "repo.resources",
                Severity::Error,
                None,
                None,
                message,
            )),
        },
        Err(message) => findings.push(finding(
            "repo.resources",
            Severity::Error,
            None,
            None,
            message,
        )),
    }

    let assigned = assignments.assigned_count(&changed_paths);
    CheckReport {
        findings,
        summary: Summary {
            units: plan.units.len(),
            paths: changed_paths.len(),
            assigned,
        },
    }
}

fn check_plan_resources(plan: &Plan, snapshot: &Snapshot) -> Option<CheckReport> {
    let message = if plan.units.len() > crate::limits::MAX_SPLIT_COMMITS {
        format!(
            "plan contains {} split units; limit is {}",
            plan.units.len(),
            crate::limits::MAX_SPLIT_COMMITS
        )
    } else {
        crate::resource::plan_assignment_error(plan)?.to_owned()
    };
    let changed_paths = snapshot
        .changes
        .iter()
        .map(|entry| entry.path.as_str())
        .collect::<BTreeSet<_>>();
    Some(CheckReport {
        findings: vec![finding(
            "plan.resources",
            Severity::Error,
            None,
            None,
            message,
        )],
        summary: Summary {
            units: plan.units.len(),
            paths: changed_paths.len(),
            assigned: 0,
        },
    })
}

fn check_structural_replacements(
    snapshot: &Snapshot,
    assignments: &BTreeMap<String, Vec<usize>>,
    findings: &mut Vec<Finding>,
) {
    for paths in crate::structural::replacement_groups(snapshot) {
        let Some(anchor) = paths.first() else {
            continue;
        };
        let mut units = BTreeSet::new();
        for path in &paths {
            if let Some(owners) = assignments.get(*path) {
                units.extend(owners.iter().copied());
            }
        }
        if units.len() > 1 {
            findings.push(finding(
                "coverage.split_structure",
                Severity::Error,
                Some((*anchor).to_owned()),
                units.first().copied(),
                format!(
                    "structural replacement at {anchor} spans units {}",
                    format_units(&units)
                ),
            ));
        }
    }
}

fn check_authorship(snapshot: &Snapshot, plan: &Plan, findings: &mut Vec<Finding>) {
    if let Err(error) = crate::range::resolve_author(snapshot, &plan.policy) {
        findings.push(finding(
            error.code(),
            Severity::Error,
            None,
            None,
            error.message(),
        ));
    }
}

fn check_timestamp_policy(
    timestamps: Timestamps,
    schedule: Option<&str>,
    findings: &mut Vec<Finding>,
) {
    match (timestamps, schedule) {
        (Timestamps::Schedule, Some(path)) if !path.trim().is_empty() => {}
        (Timestamps::Schedule, _) => findings.push(finding(
            "plan.schedule",
            Severity::Error,
            None,
            None,
            "timestamps = schedule requires a non-empty schedule path",
        )),
        (Timestamps::Preserve | Timestamps::Now, Some(_)) => findings.push(finding(
            "plan.schedule",
            Severity::Error,
            None,
            None,
            "schedule path or contents supplied while timestamps are not set to schedule",
        )),
        (Timestamps::Preserve | Timestamps::Now, None) => {}
    }
}

#[derive(Debug, Default)]
struct Assignments {
    paths: BTreeMap<String, Vec<usize>>,
    hunks: BTreeMap<String, BTreeSet<usize>>,
    hunk_owners: BTreeMap<(String, usize), Vec<usize>>,
}

impl Assignments {
    fn effective(&self) -> BTreeMap<String, Vec<usize>> {
        let mut effective = self.paths.clone();
        for (path, units) in &self.hunks {
            let entry = effective.entry(path.clone()).or_default();
            entry.extend(units.iter().copied());
            entry.sort_unstable();
            entry.dedup();
        }
        effective
    }

    fn assigned_count(&self, changed_paths: &BTreeSet<String>) -> usize {
        let mut assigned = BTreeSet::new();
        assigned.extend(self.paths.keys().cloned());
        assigned.extend(self.hunks.keys().cloned());
        assigned.intersection(changed_paths).count()
    }
}

fn collect_assignments(
    plan: &Plan,
    catalog: Option<&crate::hunks::Catalog>,
    findings: &mut Vec<Finding>,
) -> Assignments {
    let mut assignments = Assignments::default();
    for (unit_offset, unit) in plan.units.iter().enumerate() {
        let unit_number = unit_offset + 1;
        if unit.paths.is_empty() && unit.hunks.is_empty() {
            findings.push(finding(
                "unit.empty",
                Severity::Error,
                None,
                Some(unit_number),
                "unit has no paths or hunks",
            ));
        }
        let mut unit_paths = BTreeSet::new();
        for path in &unit.paths {
            if !unit_paths.insert(path.clone()) {
                findings.push(finding(
                    "coverage.duplicate",
                    Severity::Error,
                    Some(path.clone()),
                    Some(unit_number),
                    format!("path {path} appears more than once in unit {unit_number}"),
                ));
            }
            assignments
                .paths
                .entry(path.clone())
                .or_default()
                .push(unit_number);
        }
        collect_hunks(unit, unit_number, catalog, &mut assignments, findings);
    }
    for (path, units) in &assignments.hunks {
        if let Some(path_units) = assignments.paths.get(path) {
            let unit = units
                .iter()
                .next()
                .copied()
                .or_else(|| path_units.first().copied());
            findings.push(finding(
                "coverage.duplicate",
                Severity::Error,
                Some(path.clone()),
                unit,
                format!("path {path} is named by both paths and hunks"),
            ));
        }
    }
    assignments
}

fn collect_hunks(
    unit: &Unit,
    unit_number: usize,
    catalog: Option<&crate::hunks::Catalog>,
    assignments: &mut Assignments,
    findings: &mut Vec<Finding>,
) {
    for hunk in &unit.hunks {
        assignments
            .hunks
            .entry(hunk.path.clone())
            .or_default()
            .insert(unit_number);
        let Some(catalog) = catalog else {
            findings.push(finding(
                "hunk.unsupported",
                Severity::Error,
                Some(hunk.path.clone()),
                Some(unit_number),
                "hunk validation requires an endpoint catalog",
            ));
            continue;
        };
        match catalog.resolve(hunk) {
            Ok(index) => assignments
                .hunk_owners
                .entry((hunk.path.clone(), index))
                .or_default()
                .push(unit_number),
            Err(error) => findings.push(finding(
                error.code(),
                Severity::Error,
                Some(hunk.path.clone()),
                Some(unit_number),
                error.to_string(),
            )),
        }
    }
}

fn check_hunk_coverage(
    catalog: &crate::hunks::Catalog,
    assignments: &Assignments,
    findings: &mut Vec<Finding>,
) {
    for path in assignments.hunks.keys() {
        let Some(file) = catalog.paths.get(path) else {
            continue;
        };
        for hunk in &file.info.hunks {
            let owners = assignments.hunk_owners.get(&(path.clone(), hunk.index));
            match owners.map(Vec::as_slice).unwrap_or_default() {
                [] => findings.push(finding(
                    "coverage.missing",
                    Severity::Error,
                    Some(path.clone()),
                    None,
                    format!("hunk {} of {path} appears in no unit", hunk.index),
                )),
                [_] => {}
                owners => findings.push(finding(
                    "coverage.duplicate",
                    Severity::Error,
                    Some(path.clone()),
                    owners.first().copied(),
                    format!("hunk {} of {path} is assigned more than once", hunk.index),
                )),
            }
        }
    }
}

fn check_coverage(
    changed_paths: &BTreeSet<String>,
    assignments: &Assignments,
    findings: &mut Vec<Finding>,
) {
    for (path, units) in &assignments.paths {
        if !changed_paths.contains(path) {
            let mut seen_units = BTreeSet::new();
            for unit in units {
                if seen_units.insert(*unit) {
                    findings.push(finding(
                        "coverage.unknown",
                        Severity::Error,
                        Some(path.clone()),
                        Some(*unit),
                        format!("path {path} is not changed by the target"),
                    ));
                }
            }
        }
        let distinct_units = units.iter().copied().collect::<BTreeSet<_>>();
        if distinct_units.len() > 1 {
            let listed = units
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            findings.push(finding(
                "coverage.duplicate",
                Severity::Error,
                Some(path.clone()),
                units.first().copied(),
                format!("path {path} is assigned to units {listed}"),
            ));
        }
    }
    for (path, units) in &assignments.hunks {
        if !changed_paths.contains(path) {
            for unit in units {
                findings.push(finding(
                    "coverage.unknown",
                    Severity::Error,
                    Some(path.clone()),
                    Some(*unit),
                    format!("path {path} is not changed by the target"),
                ));
            }
        }
    }
    for path in changed_paths {
        if !assignments.paths.contains_key(path) && !assignments.hunks.contains_key(path) {
            findings.push(finding(
                "coverage.missing",
                Severity::Error,
                Some(path.clone()),
                None,
                format!("path {path} is changed by the target but appears in no unit"),
            ));
        }
    }
}

fn check_repository_state(snapshot: &Snapshot, findings: &mut Vec<Finding>) {
    if snapshot.head.is_none() {
        findings.push(finding(
            "repo.unborn",
            Severity::Error,
            None,
            None,
            "current branch has no HEAD commit",
        ));
    }
    if snapshot.dirty {
        findings.push(finding(
            "repo.dirty",
            Severity::Error,
            None,
            None,
            "working copy is dirty",
        ));
    }
    if snapshot.branch.is_none() {
        findings.push(finding(
            "repo.detached",
            Severity::Error,
            None,
            None,
            "HEAD is detached",
        ));
    }
    if snapshot.parent_count == 0 {
        findings.push(finding(
            "repo.root",
            Severity::Error,
            None,
            None,
            "target is a root commit",
        ));
    } else if snapshot.parent_count > 1 {
        findings.push(finding(
            "repo.merge_target",
            Severity::Error,
            None,
            None,
            "target is a merge commit",
        ));
    }
    if snapshot.range.is_none()
        && snapshot.parent_count == 1
        && snapshot.target_parent.as_ref() != Some(&snapshot.base)
    {
        findings.push(finding(
            "repo.base_not_parent",
            Severity::Error,
            None,
            None,
            "single-commit replay requires the target's first parent as its base",
        ));
    }
    if let Some(head) = &snapshot.head
        && head != &snapshot.target
    {
        let valid_descendants = snapshot
            .descendants
            .as_ref()
            .is_some_and(|chain| !chain.is_empty() && chain.last() == Some(head));
        if !valid_descendants {
            findings.push(finding(
                "repo.target_not_head",
                Severity::Error,
                None,
                None,
                format!(
                    "target {} is not the current branch head {}; no validated linear descendant chain is available",
                    snapshot.target, head
                ),
            ));
        }
    }
}

fn check_policy_consistency(policy: &Policy, findings: &mut Vec<Finding>) {
    if policy.signoff
        && policy
            .deny_trailers
            .iter()
            .map(|trailer| trailer_name(trailer))
            .any(|trailer| trailer == "signed-off-by")
    {
        findings.push(finding(
            "policy.contradiction",
            Severity::Error,
            None,
            None,
            "policy.signoff adds Signed-off-by but deny_trailers forbids it",
        ));
    }
}

fn check_renames(
    snapshot: &Snapshot,
    assignments: &BTreeMap<String, Vec<usize>>,
    findings: &mut Vec<Finding>,
) {
    let mut renames = snapshot.renames.clone();
    renames.sort_unstable();
    for (old_path, new_path) in &renames {
        let Some(old_units) = assignments.get(old_path) else {
            continue;
        };
        let Some(new_units) = assignments.get(new_path) else {
            continue;
        };
        let old_set = old_units.iter().copied().collect::<BTreeSet<_>>();
        let new_set = new_units.iter().copied().collect::<BTreeSet<_>>();
        if old_set != new_set {
            findings.push(finding(
                "coverage.split_rename",
                Severity::Error,
                Some(new_path.clone()),
                new_units.first().copied(),
                format!(
                    "rename {old_path} -> {new_path} is split across units {} and {}",
                    format_units(&old_set),
                    format_units(&new_set)
                ),
            ));
        }
    }
}

fn check_couples(
    plan: &Plan,
    changed_paths: &BTreeSet<String>,
    assignments: &BTreeMap<String, Vec<usize>>,
    findings: &mut Vec<Finding>,
) {
    const BUILT_IN: &[&[&str]] = &[
        &["Cargo.toml", "Cargo.lock"],
        &[
            "package.json",
            "package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
        ],
        &["pyproject.toml", "uv.lock", "poetry.lock"],
    ];

    let mut emitted = BTreeSet::<(String, String)>::new();
    for group in BUILT_IN {
        let mut by_directory = BTreeMap::<String, Vec<String>>::new();
        for path in changed_paths {
            if group.iter().any(|member| coupled_member(path, member)) {
                by_directory
                    .entry(directory(path).to_owned())
                    .or_default()
                    .push(path.clone());
            }
        }
        for paths in by_directory.values() {
            emit_coupled_pairs(paths, assignments, findings, &mut emitted);
        }
    }
    for group in &plan.policy.couples {
        let paths = changed_paths
            .iter()
            .filter(|path| group.iter().any(|member| *path == member))
            .cloned()
            .collect::<Vec<_>>();
        emit_coupled_pairs(&paths, assignments, findings, &mut emitted);
    }
}

fn emit_coupled_pairs(
    paths: &[String],
    assignments: &BTreeMap<String, Vec<usize>>,
    findings: &mut Vec<Finding>,
    emitted: &mut BTreeSet<(String, String)>,
) {
    let mut paths = paths.to_vec();
    paths.sort_unstable();
    paths.dedup();
    for (left_index, left) in paths.iter().enumerate() {
        let Some(left_unit) = assignments
            .get(left)
            .and_then(|units| units.first().copied())
        else {
            continue;
        };
        for right in paths.iter().skip(left_index + 1) {
            let Some(right_unit) = assignments
                .get(right)
                .and_then(|units| units.first().copied())
            else {
                continue;
            };
            if left_unit != right_unit {
                let pair = (left.clone(), right.clone());
                if emitted.insert(pair) {
                    findings.push(finding(
                        "coverage.split_pair",
                        Severity::Warn,
                        Some(right.clone()),
                        Some(right_unit),
                        format!(
                            "coupled paths {left} and {right} are assigned to units {left_unit} and {right_unit}"
                        ),
                    ));
                }
            }
        }
    }
}

fn coupled_member(path: &str, member: &str) -> bool {
    if member.contains('/') {
        path == member
    } else {
        path.rsplit('/').next() == Some(member)
    }
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn check_messages(
    effective: &Plan,
    authored: &Plan,
    inherited: &[String],
    findings: &mut Vec<Finding>,
) {
    for (unit_offset, unit) in effective.units.iter().enumerate() {
        let inherited_for_unit = authored
            .units
            .get(unit_offset)
            .map(|original| {
                crate::range::missing_inherited_trailers(
                    original.body.as_deref().unwrap_or_default(),
                    inherited,
                )
            })
            .unwrap_or_default();
        check_unit_message(
            &effective.policy,
            unit,
            unit_offset + 1,
            &inherited_for_unit,
            findings,
        );
    }
}

fn check_unit_message(
    policy: &Policy,
    unit: &Unit,
    unit_number: usize,
    inherited_trailers: &[String],
    findings: &mut Vec<Finding>,
) {
    let message = unit.message.as_str();
    check_message_parts(
        policy,
        message,
        unit.body.as_deref(),
        unit_number,
        inherited_trailers,
        findings,
    );
}

fn check_message_parts(
    policy: &Policy,
    message: &str,
    configured_body: Option<&str>,
    unit_number: usize,
    inherited_trailers: &[String],
    findings: &mut Vec<Finding>,
) {
    let (subject, message_body) = split_subject_body(message);
    let subject = subject.trim_end_matches('\r');
    check_subject_message(policy, message, subject, unit_number, findings);
    let body = compose_message_body(message_body, configured_body);
    let trailer_block = final_trailer_block(&body);
    check_message_body(
        policy,
        &body,
        &trailer_block,
        unit_number,
        inherited_trailers,
        findings,
    );
    check_style(policy.style, subject, unit_number, findings);
    check_trailers(policy, &trailer_block, unit_number, findings);
}

fn check_subject_message(
    policy: &Policy,
    message: &str,
    subject: &str,
    unit_number: usize,
    findings: &mut Vec<Finding>,
) {
    let invalid = message.chars().any(|character| {
        character == '\n'
            || character == '\r'
            || (policy.subject_only && is_rendered_line_break_or_control(character))
    }) || (policy.subject_only && subject.trim().is_empty());
    if invalid {
        findings.push(finding(
            "message.multiline",
            Severity::Error,
            None,
            Some(unit_number),
            "unit message must contain one subject line",
        ));
    }
    check_subject_limit(policy, subject, unit_number, findings);
}

fn compose_message_body<'a>(
    message_body: &'a str,
    configured_body: Option<&'a str>,
) -> Cow<'a, str> {
    match (message_body.is_empty(), configured_body) {
        (true, Some(body)) => Cow::Borrowed(body),
        (true, None) => Cow::Borrowed(""),
        (false, None) => Cow::Borrowed(message_body),
        (false, Some(body)) => Cow::Owned(format!("{message_body}\n{body}")),
    }
}

fn check_message_body(
    policy: &Policy,
    body: &str,
    trailer_block: &[&str],
    unit_number: usize,
    inherited_trailers: &[String],
    findings: &mut Vec<Finding>,
) {
    if policy.subject_only {
        if !trailer_only_body(body, trailer_block) {
            findings.push(finding(
                "policy.subject_only",
                Severity::Error,
                None,
                Some(unit_number),
                "body must contain only standard Git trailers",
            ));
        }
        if has_duplicate_signoff(trailer_block) {
            findings.push(finding(
                "policy.subject_only",
                Severity::Error,
                None,
                Some(unit_number),
                "body contains repeated Signed-off-by trailers",
            ));
        }
    } else {
        check_body_wrap(
            policy.body_wrap,
            body,
            unit_number,
            inherited_trailers,
            findings,
        );
    }
}

/// Check a raw commit message against message-policy rules.
///
/// When `policy.subject_only` is enabled, the message must have one visible
/// subject line and no body prose. Any trailers must form a final block after
/// a blank line.
/// `required_signoff` requires exactly one matching, uncontinued operator
/// trailer; distinct other signatories may remain.
#[must_use]
pub fn check_commit_message(
    policy: &Policy,
    message: &str,
    unit_number: usize,
    required_signoff: Option<&str>,
) -> Vec<Finding> {
    let (subject, body) = split_subject_body(message);
    let mut findings = Vec::new();
    if policy.subject_only && !body.is_empty() && !body.starts_with('\n') {
        findings.push(finding(
            "message.multiline",
            Severity::Error,
            None,
            Some(unit_number),
            "commit body must follow a blank line after the subject",
        ));
    }
    let body = body.strip_prefix('\n').unwrap_or(body);
    check_message_parts(policy, subject, Some(body), unit_number, &[], &mut findings);
    findings.extend(raw_signoff_finding(message, required_signoff, unit_number));
    findings
}

pub(crate) fn check_commit_subject_and_signoff(
    policy: &Policy,
    message: &str,
    unit_number: usize,
    required_signoff: Option<&str>,
) -> Vec<Finding> {
    if policy.subject_only {
        return check_commit_message(policy, message, unit_number, required_signoff);
    }

    let (subject, _) = split_subject_body(message);
    let subject = subject.trim_end_matches('\r');
    let mut findings = Vec::new();
    check_subject_limit(policy, subject, unit_number, &mut findings);
    findings.extend(raw_signoff_finding(message, required_signoff, unit_number));
    findings
}

fn raw_signoff_finding(
    message: &str,
    required_signoff: Option<&str>,
    unit: usize,
) -> Option<Finding> {
    let expected = required_signoff?;
    let mut remaining = message;
    while let Some((line, rest)) = remaining.split_once('\n') {
        if line.trim_matches([' ', '\t', '\r']).is_empty() {
            return check_operator_signoff(rest, expected, unit);
        }
        remaining = rest;
    }
    check_operator_signoff("", expected, unit)
}

fn check_subject_limit(
    policy: &Policy,
    subject: &str,
    unit_number: usize,
    findings: &mut Vec<Finding>,
) {
    let length = subject.chars().count();
    if policy.subject_max > 0 && length > policy.subject_max {
        findings.push(finding(
            "message.subject_too_long",
            Severity::Error,
            None,
            Some(unit_number),
            format!(
                "subject is {length} Unicode scalar values; maximum is {}",
                policy.subject_max
            ),
        ));
    }
}

pub(crate) fn check_operator_signoff(
    body: &str,
    expected: &str,
    unit_number: usize,
) -> Option<Finding> {
    let block = final_trailer_block(body);
    let mut matching = 0;
    let mut continued = false;
    for (index, line) in block.iter().enumerate() {
        if line.split_once(':').is_some_and(|(key, value)| {
            key.eq_ignore_ascii_case("Signed-off-by") && value.trim() == expected
        }) {
            matching += 1;
            continued |= block
                .get(index + 1)
                .is_some_and(|next| is_trailer_continuation(next));
        }
    }
    (matching != 1 || continued).then(|| {
        finding(
            "policy.missing_trailer",
            Severity::Error,
            None,
            Some(unit_number),
            format!(
                "commit must have exactly one uncontinued Signed-off-by trailer for {expected}"
            ),
        )
    })
}

fn has_duplicate_signoff(block: &[&str]) -> bool {
    let mut found = BTreeSet::new();
    block.iter().any(|line| {
        line.split_once(':').is_some_and(|(key, value)| {
            key.eq_ignore_ascii_case("Signed-off-by") && !found.insert(value.trim())
        })
    })
}

fn is_rendered_line_break_or_control(character: char) -> bool {
    character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
}

fn trailer_only_body(body: &str, block: &[&str]) -> bool {
    if body.chars().any(|character| {
        character != '\n' && character != '\t' && is_rendered_line_break_or_control(character)
    }) {
        return false;
    }
    if body.chars().all(|character| character == '\n') {
        return true;
    }
    if block.is_empty() {
        return false;
    }
    body.trim_matches('\n').lines().eq(block.iter().copied())
}

fn check_body_wrap(
    body_wrap: usize,
    body: &str,
    unit_number: usize,
    inherited_trailers: &[String],
    findings: &mut Vec<Finding>,
) {
    if body_wrap == 0 {
        return;
    }
    for (line_number, line) in body.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        let length = line.chars().count();
        if length > body_wrap {
            let message = if inherited_trailers.iter().any(|trailer| trailer == line) {
                format!(
                    "inherited range trailer in unit {unit_number}, body line {} is {length} Unicode scalar values; set policy.body_wrap to at least {length} (currently {body_wrap})",
                    line_number + 1
                )
            } else {
                format!(
                    "body line {} is {length} Unicode scalar values; maximum is {body_wrap}",
                    line_number + 1
                )
            };
            findings.push(finding(
                "message.body_wrap",
                Severity::Error,
                None,
                Some(unit_number),
                message,
            ));
        }
    }
}

fn check_style(
    style: MessageStyle,
    subject: &str,
    unit_number: usize,
    findings: &mut Vec<Finding>,
) {
    match style {
        MessageStyle::Conventional if !is_conventional(subject) => findings.push(finding(
            "message.style",
            Severity::Error,
            None,
            Some(unit_number),
            "subject does not follow Conventional Commits grammar",
        )),
        MessageStyle::Imperative if !is_imperative(subject) => findings.push(finding(
            "message.style",
            Severity::Error,
            None,
            Some(unit_number),
            "subject does not satisfy the conservative imperative lexical rule",
        )),
        MessageStyle::None | MessageStyle::Conventional | MessageStyle::Imperative => {}
    }
}

fn check_trailers(
    policy: &Policy,
    block: &[&str],
    unit_number: usize,
    findings: &mut Vec<Finding>,
) {
    let trailer_names = block
        .iter()
        .filter_map(|line| trailer_key(line))
        .map(|trailer| trailer.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let required_names = policy
        .require_trailers
        .iter()
        .map(|required| trailer_name(required))
        .filter(|required| !required.is_empty())
        .collect::<BTreeSet<_>>();
    for required in required_names {
        if !trailer_names.contains(&required) {
            findings.push(finding(
                "policy.missing_trailer",
                Severity::Error,
                None,
                Some(unit_number),
                format!("required trailer {required} is missing"),
            ));
        }
    }
    for denied in &policy.deny_trailers {
        let denied = trailer_name(denied);
        if trailer_names.contains(&denied) {
            findings.push(finding(
                "policy.forbidden_trailer",
                Severity::Error,
                None,
                Some(unit_number),
                format!("forbidden trailer {denied} is present"),
            ));
        }
    }
}

fn finding(
    code: &str,
    severity: Severity,
    path: Option<String>,
    unit: Option<usize>,
    message: impl Into<String>,
) -> Finding {
    Finding {
        code: code.to_owned(),
        severity,
        path,
        unit,
        message: message.into(),
    }
}

fn format_units(units: &BTreeSet<usize>) -> String {
    units
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn split_subject_body(message: &str) -> (&str, &str) {
    if let Some((subject, body)) = message.split_once('\n') {
        (subject, body)
    } else if let Some((subject, body)) = message.split_once('\r') {
        (subject, body)
    } else {
        (message, "")
    }
}

fn trailer_name(value: &str) -> String {
    value
        .split_once(':')
        .map_or(value, |(name, _)| name)
        .trim()
        .to_ascii_lowercase()
}

fn trailer_key(line: &str) -> Option<String> {
    let (key, _) = line.split_once(':')?;
    if key.is_empty()
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    Some(key.to_ascii_lowercase())
}

#[cfg(test)]
fn parse_final_trailers(body: &str) -> Vec<String> {
    final_trailer_block(body)
        .iter()
        .filter_map(|line| trailer_key(line))
        .collect()
}

pub(crate) fn final_trailer_block(body: &str) -> Vec<&str> {
    let mut lines = body.lines().collect::<Vec<_>>();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return Vec::new();
    }

    // Start before the last trailer, skipping its continuation lines first.
    // Walking backwards then includes preceding trailers and their
    // continuations.  The first line must still be a trailer; an indented
    // paragraph at the end is not a trailer block.
    let mut end = lines.len();
    while end > 0
        && lines
            .get(end - 1)
            .is_some_and(|line| is_trailer_continuation(line))
    {
        end -= 1;
    }
    let Some(last_index) = end.checked_sub(1) else {
        return Vec::new();
    };
    let Some(last) = lines.get(last_index) else {
        return Vec::new();
    };
    if trailer_key(last).is_none() {
        return Vec::new();
    }
    let mut start = last_index;
    while start > 0 {
        let Some(previous) = lines.get(start - 1) else {
            return Vec::new();
        };
        if trailer_key(previous).is_some() || is_trailer_continuation(previous) {
            start -= 1;
        } else {
            break;
        }
    }
    if start > 0 && !lines.get(start - 1).is_some_and(|line| line.is_empty()) {
        return Vec::new();
    }
    if lines
        .get(start)
        .and_then(|line| trailer_key(line))
        .is_none()
    {
        return Vec::new();
    }
    let Some(block) = lines.get(start..) else {
        return Vec::new();
    };

    block.to_vec()
}

fn is_trailer_continuation(line: &str) -> bool {
    line.starts_with(' ') || line.starts_with('\t')
}

/// Return whether `subject` follows the Conventional Commits subject grammar.
///
/// This is intentionally the small grammar used by the planner's history
/// threshold: a case-insensitive type, an optional non-empty scope, an optional `!`,
/// a colon, and a non-empty description.  It does not attempt to validate a
/// repository's type vocabulary.
#[must_use]
pub fn is_conventional(subject: &str) -> bool {
    if subject.is_empty() || subject.contains(['\r', '\n']) {
        return false;
    }
    let Some((prefix, description)) = subject.split_once(": ") else {
        return false;
    };
    if description.is_empty() || description.contains(['\r', '\n']) {
        return false;
    }

    let prefix = prefix.strip_suffix('!').unwrap_or(prefix);
    let (kind, scope) = if let Some((kind, rest)) = prefix.split_once('(') {
        let Some(scope) = rest.strip_suffix(')') else {
            return false;
        };
        (kind, Some(scope))
    } else {
        (prefix, None)
    };
    let mut kind_bytes = kind.bytes();
    let Some(first) = kind_bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic()
        || !kind_bytes
            .all(|byte| byte.is_ascii_alphabetic() || byte.is_ascii_digit() || byte == b'-')
    {
        return false;
    }
    scope.is_none_or(|scope| {
        !scope.is_empty()
            && !scope
                .chars()
                .any(|character| matches!(character, '(' | ')' | '\r' | '\n'))
    })
}

/// Conservative lexical approximation used for explicit imperative style.
///
/// This is not semantic analysis of natural-language mood. The checker only
/// rejects a small list of unmistakable past, participle, and third-person
/// forms commonly used in commit subjects.  Unknown words are accepted, so a
/// plan is never presented as semantically understood when it was only checked
/// lexically.
fn is_imperative(subject: &str) -> bool {
    let description = if is_conventional(subject) {
        subject
            .split_once(": ")
            .map_or(subject, |(_, description)| description)
    } else {
        subject
    };
    let Some(first) = description.split_whitespace().next() else {
        return false;
    };
    let first = first.trim_matches(|character: char| !character.is_alphabetic());
    if first.is_empty() {
        return false;
    }
    let first = first.to_lowercase();
    !NON_IMPERATIVE.contains(&first.as_str())
}

const NON_IMPERATIVE: &[&str] = &[
    "added",
    "adding",
    "changed",
    "changing",
    "created",
    "creating",
    "deleted",
    "deleting",
    "fixed",
    "fixes",
    "fixing",
    "implemented",
    "implementing",
    "introduced",
    "introducing",
    "moved",
    "moving",
    "removed",
    "removing",
    "renamed",
    "renaming",
    "updated",
    "updating",
    "improved",
    "improving",
    "refactored",
    "refactoring",
    "reworked",
    "reworking",
    "uses",
    "using",
];

#[cfg(test)]
mod tests {
    use super::{Finding, Severity, check, is_conventional, parse_final_trailers};
    use crate::model::{Hunk, Meta, Plan, Policy, Unit};
    use crate::order::OrderReport;
    use gitmonger_vcs::{ChangedEntry, Snapshot, TreeEntry};

    fn finding(code: &str, severity: Severity) -> Finding {
        Finding {
            code: code.to_owned(),
            severity,
            path: None,
            unit: None,
            message: String::new(),
        }
    }

    fn report_exit_codes(findings: Vec<Finding>) -> [u8; 3] {
        let summary = crate::Summary {
            units: 0,
            paths: 0,
            assigned: 0,
        };
        [
            crate::CheckReport {
                findings: findings.clone(),
                summary: summary.clone(),
            }
            .exit_code(),
            OrderReport {
                findings: findings.clone(),
                summary: summary.clone(),
                edges: Vec::new(),
                cycles: Vec::new(),
                suggested_order: Vec::new(),
            }
            .exit_code(),
            crate::ExplainReport {
                findings,
                summary,
                units: Vec::new(),
            }
            .exit_code(),
        ]
    }

    #[test]
    fn report_exit_code_precedence_is_shared() {
        assert_eq!(
            report_exit_codes(vec![
                finding("plan.invalid", Severity::Error),
                finding("repo.dirty", Severity::Error),
            ]),
            [5, 5, 5]
        );
        assert_eq!(
            report_exit_codes(vec![finding("plan.invalid", Severity::Error)]),
            [2, 2, 2]
        );
        assert_eq!(
            report_exit_codes(vec![finding("coverage.split_pair", Severity::Warn)]),
            [0, 0, 0]
        );
    }

    fn snapshot(paths: &[&str]) -> Snapshot {
        Snapshot {
            descendants: None,
            range: None,
            head: Some("target".to_owned()),
            branch: Some("main".to_owned()),
            target: "target".to_owned(),
            base: "base".to_owned(),
            target_tree: "target-tree".to_owned(),
            base_tree: "base-tree".to_owned(),
            parent_count: 1,
            target_parent: Some("base".into()),
            dirty: false,
            changes: paths
                .iter()
                .map(|path| ChangedEntry {
                    path: (*path).to_owned(),
                    before: None,
                    after: Some(TreeEntry {
                        oid: "blob".to_owned(),
                        mode: 0o100_644,
                    }),
                })
                .collect(),
            renames: Vec::new(),
            subjects: Vec::new(),
        }
    }

    fn plan(units: Vec<Unit>) -> Plan {
        Plan {
            meta: Meta {
                target: "target".to_owned(),
                base: "base".to_owned(),
                timestamps: crate::model::Timestamps::Preserve,
                schedule: None,
            },
            policy: Policy::default(),
            units,
        }
    }

    fn unit(paths: &[&str]) -> Unit {
        Unit {
            message: "add files".to_owned(),
            body: None,
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
            hunks: Vec::new(),
        }
    }

    fn hunk_unit(path: &str) -> Unit {
        Unit {
            message: "add hunk".to_owned(),
            body: None,
            paths: Vec::new(),
            hunks: vec![Hunk {
                path: path.to_owned(),
                index: 1,
                fingerprint: "12345678".to_owned(),
                lines: None,
            }],
        }
    }

    #[test]
    fn conventional_grammar_accepts_common_forms() {
        assert!(is_conventional("Feat: add a thing"));
        assert!(is_conventional("FIX(Core)!: preserve bytes"));
        assert!(is_conventional("feat: add a thing"));
        assert!(is_conventional("fix(parser)!: handle EOF"));
        assert!(is_conventional("build(ci/cargo): pin toolchain"));
    }

    #[test]
    fn conventional_grammar_rejects_non_conventional_forms() {
        assert!(!is_conventional("Add a thing"));
        assert!(!is_conventional("feat: add\nmore"));
        assert!(!is_conventional("feat(): add a thing"));
    }

    #[test]
    fn trailers_require_the_final_git_block() {
        assert_eq!(
            parse_final_trailers("Body\n\nCo-Authored-By: A <a@example.com>\nSigned-off-by: A"),
            vec!["co-authored-by", "signed-off-by"]
        );
        assert_eq!(
            parse_final_trailers("Body\n\nCo-Authored-By: A\n continuation"),
            vec!["co-authored-by"]
        );
        assert_eq!(
            parse_final_trailers("Body\nCo-Authored-By: A"),
            [] as [String; 0]
        );
        assert_eq!(
            parse_final_trailers("A body line: with a colon"),
            [] as [String; 0]
        );
    }

    #[test]
    fn complete_coverage_is_ok() {
        let report = check(
            &plan(vec![unit(&["a"]), unit(&["b"])]),
            &snapshot(&["a", "b"]),
        );
        assert!(report.ok());
        assert_eq!(report.exit_code(), 0);
        assert_eq!(report.summary.units, 2);
        assert_eq!(report.summary.paths, 2);
        assert_eq!(report.summary.assigned, 2);
    }

    #[test]
    fn coverage_reports_missing_unknown_and_same_unit_duplicate() {
        let report = check(
            &plan(vec![unit(&["a", "a", "unknown"])]),
            &snapshot(&["a", "b"]),
        );
        let codes = report
            .findings
            .iter()
            .map(|finding| finding.code.as_str())
            .collect::<Vec<_>>();
        assert!(codes.contains(&"coverage.duplicate"));
        assert!(codes.contains(&"coverage.unknown"));
        assert!(codes.contains(&"coverage.missing"));
        assert_eq!(report.summary.assigned, 1);
        assert_eq!(report.exit_code(), 2);
    }

    #[test]
    fn repository_error_precedes_coupling_warning() {
        let mut state = snapshot(&["Cargo.toml", "Cargo.lock"]);
        state.dirty = true;
        let report = check(
            &plan(vec![unit(&["Cargo.toml"]), unit(&["Cargo.lock"])]),
            &state,
        );
        assert_eq!(report.exit_code(), 5);
        assert!(report.findings.iter().any(|finding| {
            finding.code == "repo.dirty" && finding.severity == Severity::Error
        }));
        assert!(report.findings.iter().any(|finding| {
            finding.code == "coverage.split_pair" && finding.severity == Severity::Warn
        }));
    }

    #[test]
    fn repository_error_precedes_plan_resource_error() {
        let mut state = snapshot(&["a"]);
        state.dirty = true;
        let units = (0..=crate::limits::MAX_SPLIT_COMMITS)
            .map(|_| unit(&["a"]))
            .collect();
        let report = check(&plan(units), &state);

        assert_eq!(report.exit_code(), 5);
        assert_eq!(
            report.findings.first().map(|finding| finding.code.as_str()),
            Some("repo.dirty")
        );
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "plan.resources")
        );
    }

    #[test]
    fn repository_state_and_rename_findings_are_reported() {
        let mut detached = snapshot(&["a"]);
        detached.branch = None;
        assert!(
            check(&plan(vec![unit(&["a"])]), &detached)
                .findings
                .iter()
                .any(|finding| finding.code == "repo.detached")
        );

        let mut merge = snapshot(&["a"]);
        merge.parent_count = 2;
        assert!(
            check(&plan(vec![unit(&["a"])]), &merge)
                .findings
                .iter()
                .any(|finding| finding.code == "repo.merge_target")
        );

        let mut below_head = snapshot(&["a"]);
        below_head.head = Some("other".to_owned());
        assert!(
            check(&plan(vec![unit(&["a"])]), &below_head)
                .findings
                .iter()
                .any(|finding| finding.code == "repo.target_not_head")
        );

        let mut renamed = snapshot(&["old", "new"]);
        renamed.renames.push(("old".to_owned(), "new".to_owned()));
        let report = check(&plan(vec![unit(&["old"]), unit(&["new"])]), &renamed);
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "coverage.split_rename")
        );
    }

    #[test]
    fn hunk_paths_count_as_reserved_coverage_without_hunk_duplicates() {
        let report = check(&plan(vec![hunk_unit("a")]), &snapshot(&["a"]));
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "hunk.unsupported")
        );
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| finding.code == "coverage.missing")
        );
        assert_eq!(report.summary.assigned, 1);

        let repeated = check(
            &plan(vec![hunk_unit("a"), hunk_unit("a")]),
            &snapshot(&["a"]),
        );
        assert!(
            !repeated
                .findings
                .iter()
                .any(|finding| finding.code == "coverage.duplicate")
        );

        let overlap = Unit {
            message: "add hunk".to_owned(),
            body: None,
            paths: vec!["a".to_owned()],
            hunks: vec![Hunk {
                path: "a".to_owned(),
                index: 1,
                fingerprint: "12345678".to_owned(),
                lines: None,
            }],
        };
        let overlap_report = check(&plan(vec![overlap]), &snapshot(&["a"]));
        assert!(
            overlap_report
                .findings
                .iter()
                .any(|finding| finding.code == "coverage.duplicate")
        );
    }

    #[test]
    fn explicit_couples_can_span_directories() {
        let mut input = plan(vec![unit(&["src/a.rs"]), unit(&["tests/a.rs"])]);
        input.policy.couples = vec![vec!["src/a.rs".to_owned(), "tests/a.rs".to_owned()]];
        let report = check(&input, &snapshot(&["src/a.rs", "tests/a.rs"]));
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "coverage.split_pair")
        );
    }

    #[test]
    fn built_in_couples_remain_directory_local() {
        let input = plan(vec![unit(&["one/Cargo.toml"]), unit(&["two/Cargo.lock"])]);
        let report = check(&input, &snapshot(&["one/Cargo.toml", "two/Cargo.lock"]));
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| finding.code == "coverage.split_pair")
        );
    }

    #[test]
    fn signoff_and_denied_trailer_is_a_policy_contradiction() {
        let mut input = plan(vec![unit(&["a"])]);
        input.policy.signoff = true;
        input.policy.deny_trailers = vec!["Signed-off-by".to_owned()];
        let report = check(&input, &snapshot(&["a"]));
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "policy.contradiction")
        );
    }

    #[test]
    fn strict_subject_only_rejects_body_prose_but_allows_trailers() {
        let mut input = plan(vec![unit(&["a"])]);
        input.policy.subject_only = true;
        input.units[0].body = Some("Explain the implementation.".to_owned());
        let report = check(&input, &snapshot(&["a"]));
        assert!(
            report.findings.iter().any(|finding| {
                finding.code == "policy.subject_only" && finding.unit == Some(1)
            })
        );

        let long_signoff = "Signed-off-by: Very Long Runner Identity With Additional Labels <this-address-is-intentionally-longer-than-eighty-characters@example.com>";
        assert!(long_signoff.chars().count() > 80);
        input.units[0].body = Some(
            concat!(
                "Co-Authored-By: A <a@example.com>\n",
                "Split-from: abc123\n",
                "Signed-off-by: Very Long Runner Identity With Additional Labels <this-address-is-intentionally-longer-than-eighty-characters@example.com>"
            )
            .to_owned(),
        );
        let report = check(&input, &snapshot(&["a"]));
        assert!(
            !report.findings.iter().any(|finding| {
                finding.code == "policy.subject_only" || finding.code == "message.body_wrap"
            }),
            "{:?}",
            report.findings
        );
    }

    #[test]
    fn strict_subject_only_rejects_embedded_line_separators_and_controls() {
        for message in [
            "subject\nextra",
            "subject\rextra",
            "subject\u{0085}extra",
            "subject\u{2028}extra",
            "subject\u{2029}extra",
            "subject\u{0001}extra",
        ] {
            let mut input = plan(vec![unit(&["a"])]);
            input.policy.subject_only = true;
            input.units[0].message = message.to_owned();
            let report = check(&input, &snapshot(&["a"]));
            assert!(
                report.findings.iter().any(|finding| {
                    finding.code == "message.multiline" && finding.unit == Some(1)
                }),
                "message {message:?}: {:?}",
                report.findings
            );
        }

        for subject in ["", "   ", "\t"] {
            let mut input = plan(vec![unit(&["a"])]);
            input.policy.subject_only = true;
            input.units[0].message = subject.to_owned();
            let report = check(&input, &snapshot(&["a"]));
            assert!(
                report.findings.iter().any(|finding| {
                    finding.code == "message.multiline" && finding.unit == Some(1)
                }),
                "subject {subject:?}: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn strict_raw_message_checks_separator_and_trailers_without_signoff() {
        let policy = Policy {
            subject_only: true,
            ..Policy::default()
        };
        for message in ["Subject", "Subject\n", "Subject\n\n"] {
            assert!(
                super::check_commit_message(&policy, message, 7, None).is_empty(),
                "message {message:?}"
            );
        }

        let malformed =
            super::check_commit_message(&policy, "Subject\nReviewed-by: Reviewer", 7, None);
        assert!(
            malformed
                .iter()
                .any(|finding| { finding.code == "message.multiline" && finding.unit == Some(7) })
        );

        let trailer_policy = Policy {
            subject_only: true,
            require_trailers: vec!["Reviewed-by".to_owned()],
            deny_trailers: vec!["Split-from".to_owned()],
            ..Policy::default()
        };
        let valid = concat!(
            "Subject\n\n",
            "Reviewed-by: Reviewer\n",
            "\tadditional context"
        );
        assert_eq!(
            super::check_commit_message(&trailer_policy, valid, 7, None),
            Vec::<Finding>::new()
        );

        let missing_required =
            super::check_commit_message(&trailer_policy, "Subject\n\nAcked-by: Reviewer", 7, None);
        assert!(missing_required.iter().any(|finding| {
            finding.code == "policy.missing_trailer"
                && finding.unit == Some(7)
                && finding.message == "required trailer reviewed-by is missing"
        }));

        let forbidden = super::check_commit_message(
            &trailer_policy,
            "Subject\n\nReviewed-by: Reviewer\nSplit-from: abc123",
            7,
            None,
        );
        assert!(forbidden.iter().any(|finding| {
            finding.code == "policy.forbidden_trailer"
                && finding.unit == Some(7)
                && finding.message == "forbidden trailer split-from is present"
        }));

        let empty_required = Policy {
            subject_only: true,
            require_trailers: vec![String::new()],
            ..Policy::default()
        };
        assert_eq!(
            super::check_commit_message(&empty_required, "Subject", 7, None),
            Vec::<Finding>::new()
        );

        let control = super::check_commit_message(
            &policy,
            "Subject\n\nReviewed-by: Review\u{2028}er",
            7,
            None,
        );
        assert!(
            control.iter().any(|finding| {
                finding.code == "policy.subject_only" && finding.unit == Some(7)
            })
        );
    }

    #[test]
    fn strict_signoff_requires_one_operator_trailer_and_preserves_other_signers() {
        let policy = Policy::brief_signed();
        let message = concat!(
            "Add behavior\n\n",
            "Co-Authored-By: Coauthor <coauthor@example.test>\n",
            "Signed-off-by: Other <other@example.test>\n",
            "Signed-off-by: Runner <runner@example.test>"
        );
        assert_eq!(
            super::check_commit_message(&policy, message, 1, Some("Runner <runner@example.test>")),
            Vec::<Finding>::new()
        );

        let duplicate = message.replace(
            "Signed-off-by: Runner <runner@example.test>",
            concat!(
                "Signed-off-by: Runner <runner@example.test>\n",
                "Signed-off-by: Runner <runner@example.test>"
            ),
        );
        assert!(
            super::check_commit_message(
                &policy,
                &duplicate,
                1,
                Some("Runner <runner@example.test>"),
            )
            .iter()
            .any(|finding| finding.code == "policy.subject_only")
        );

        assert!(
            super::check_commit_message(
                &policy,
                message,
                1,
                Some("Different <different@example.test>"),
            )
            .iter()
            .any(|finding| finding.code == "policy.missing_trailer")
        );

        for malformed in [
            "Add behavior\nSigned-off-by: Runner <runner@example.test>",
            "Add behavior\rSigned-off-by: Runner <runner@example.test>",
            "Add behavior\n\nSigned-off-by: Runner <runner@example.test>\n\tcontinued",
        ] {
            assert!(
                !super::check_commit_message(
                    &policy,
                    malformed,
                    1,
                    Some("Runner <runner@example.test>"),
                )
                .is_empty(),
                "message {malformed:?}"
            );
        }
    }

    #[test]
    fn non_strict_raw_signoff_requires_git_trailer_separator() {
        let policy = Policy {
            signoff: true,
            ..Policy::default()
        };
        let expected = "Runner <runner@example.test>";
        let malformed = format!("feat: change\nSigned-off-by: {expected}\n\n");
        assert!(
            super::check_commit_subject_and_signoff(&policy, &malformed, 1, Some(expected),)
                .iter()
                .any(|finding| finding.code == "policy.missing_trailer")
        );

        for separator in ["\n\n", "\r\n\r\n", "\n\r\n", "\r\n\n", "\n \n", "\n\t\n"] {
            let valid = format!("feat: change{separator}Signed-off-by: {expected}\n");
            assert!(
                super::check_commit_subject_and_signoff(&policy, &valid, 1, Some(expected))
                    .is_empty(),
                "{separator:?}"
            );
        }
    }

    #[test]
    fn legacy_policy_keeps_body_wrapping_behavior() {
        let mut input = plan(vec![unit(&["a"])]);
        input.policy.body_wrap = 8;
        input.units[0].body = Some("this prose is long".to_owned());
        let report = check(&input, &snapshot(&["a"]));
        assert!(
            report
                .findings
                .iter()
                .any(|finding| { finding.code == "message.body_wrap" })
        );
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| { finding.code == "policy.subject_only" })
        );
    }

    #[test]
    fn embedded_and_configured_bodies_are_checked_as_one_body() {
        let mut input = plan(vec![unit(&["a"])]);
        input.policy.body_wrap = 20;
        input.policy.require_trailers = vec!["Reviewed-by".to_owned()];
        input.units[0].message =
            "subject line\nembedded body fragment is definitely long".to_owned();
        input.units[0].body =
            Some("configured body fragment is also long\n\nReviewed-by: Reviewer".to_owned());

        let report = check(&input, &snapshot(&["a"]));
        assert!(
            report
                .findings
                .iter()
                .any(|finding| { finding.code == "message.multiline" && finding.unit == Some(1) })
        );
        assert!(report.findings.iter().any(|finding| {
            finding.code == "message.body_wrap" && finding.message.starts_with("body line 1 ")
        }));
        assert!(report.findings.iter().any(|finding| {
            finding.code == "message.body_wrap" && finding.message.starts_with("body line 2 ")
        }));
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| { finding.code == "policy.missing_trailer" })
        );
    }

    #[test]
    fn catalog_checks_each_spine_hunk_and_same_unit_duplicates() {
        use gitmonger_vcs::{Storage, VcsBackend, Writer};

        let fixture = gitmonger_fixtures::rust_crate_fixture().expect("fixture");
        let mut plan = crate::model::parse(fixture.reference_plan(), crate::PlanFormat::Toml)
            .expect("reference plan");
        let backend = Writer::open(fixture.fixture().repository().path(), Storage::Memory)
            .expect("memory backend");
        let snapshot = backend
            .inspect(&plan.meta.target, &plan.meta.base)
            .expect("snapshot");
        let catalog = crate::hunks::Catalog::read(&backend, &snapshot).expect("catalog");
        let spine = catalog.paths.get("src/lib.rs").expect("spine");
        assert_eq!(spine.info.hunks.len(), 4);
        for (unit, available) in plan.units.iter_mut().zip(&spine.info.hunks) {
            unit.paths.retain(|path| path != "src/lib.rs");
            unit.hunks.push(Hunk {
                path: "src/lib.rs".into(),
                index: available.index,
                fingerprint: available.fingerprint.clone(),
                lines: None,
            });
        }
        let report = super::check_with_catalog(&plan, &snapshot, &catalog);
        assert!(report.ok(), "{:?}", report.findings);

        let mut missing = plan.clone();
        missing.units.pop();
        assert!(
            super::check_with_catalog(&missing, &snapshot, &catalog)
                .findings
                .iter()
                .any(|finding| finding.code == "coverage.missing"
                    && finding.path.as_deref() == Some("src/lib.rs"))
        );
        let first = plan.units.first_mut().expect("unit");
        first.hunks.push(first.hunks.first().expect("hunk").clone());
        assert!(
            super::check_with_catalog(&plan, &snapshot, &catalog)
                .findings
                .iter()
                .any(|finding| finding.code == "coverage.duplicate" && finding.unit == Some(1))
        );
        first_hunk_is_stale(&mut plan, &snapshot, &catalog);
    }

    fn first_hunk_is_stale(plan: &mut Plan, snapshot: &Snapshot, catalog: &crate::hunks::Catalog) {
        plan.units
            .first_mut()
            .expect("unit")
            .hunks
            .first_mut()
            .expect("hunk")
            .fingerprint = "00000000".into();
        assert!(
            super::check_with_catalog(plan, snapshot, catalog)
                .findings
                .iter()
                .any(|finding| finding.code == "hunk.stale" && finding.unit == Some(1))
        );
    }
}
