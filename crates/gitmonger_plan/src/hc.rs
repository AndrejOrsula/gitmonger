//! Read-only import of one hc rewrite entry with matching hc log evidence.
//!
//! hc addresses its Git-diff hunks with zero-based indices and short hashes.
//! This module proves each such address against the local endpoint catalogue
//! before emitting gitmonger's one-based hunk references.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use gitmonger_core::hunks::Catalog;
use gitmonger_core::limits::{MAX_PLAN_ASSIGNMENTS, MAX_PLAN_PATH_BYTES, MAX_SPLIT_COMMITS};
use gitmonger_core::{CheckReport, Hunk, Plan, Unit};
use gitmonger_vcs::hunks::HunkRecord;
use gitmonger_vcs::{BackendError, Snapshot, Storage, Writer};
use serde::Deserialize;
use thiserror::Error;

use crate::limits::MAX_HC_INPUT_BYTES;

type HunkAssignments = BTreeMap<String, Vec<UnitHunks>>;
type UnitAssignments = BTreeMap<String, BTreeMap<usize, Option<Vec<usize>>>>;

struct UnitHunks {
    unit_index: usize,
    indices: Vec<usize>,
}

struct HunkAddress {
    local_index: usize,
    fingerprint: String,
}

/// A checked plan and the authoritative report produced for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HcPlan {
    /// The editable plan projected from hc's rewrite JSON.
    pub plan: Plan,
    /// Coverage, policy and repository-state findings for [`Self::plan`].
    pub report: CheckReport,
}

/// An invalid hc input or a read-only repository failure.
#[derive(Debug, Error)]
#[error("{message}")]
pub struct HcError {
    code: String,
    status: u8,
    message: String,
}

impl HcError {
    fn new(code: impl Into<String>, status: u8, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            status,
            message: message.into(),
        }
    }

    /// Return the stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Return the CLI exit classification for this error.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.status
    }
}

impl From<BackendError> for HcError {
    fn from(error: BackendError) -> Self {
        let code = error.code();
        let status = if code == "usage" {
            1
        } else if code.starts_with("repo.") {
            5
        } else {
            2
        };
        Self::new(code, status, error.to_string())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RewriteDocument {
    rewrites: Vec<Rewrite>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rewrite {
    commit: String,
    commits: Vec<RewriteCommit>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RewriteCommit {
    message: String,
    files: Vec<RewriteFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RewriteFile {
    path: String,
    #[serde(default)]
    hunks: Option<Vec<usize>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceDocument {
    commits: Vec<EvidenceCommit>,
    summary: EvidenceSummary,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceSummary {
    commits: usize,
    hunks: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceCommit {
    sha: String,
    subject: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    merge: Option<bool>,
    files: Vec<EvidenceFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceFile {
    path: String,
    hunks: Vec<EvidenceHunk>,
    #[serde(default)]
    hunk_count: Option<usize>,
    #[serde(default)]
    sections: Option<Vec<String>>,
    #[serde(default)]
    is_new: Option<bool>,
    #[serde(default)]
    is_deleted: Option<bool>,
    #[serde(default)]
    is_renamed: Option<bool>,
    #[serde(default)]
    old_path: Option<String>,
    #[serde(default)]
    is_binary: Option<bool>,
    #[serde(default)]
    is_intent_to_add: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceHunk {
    index: usize,
    header: String,
    added: usize,
    deleted: usize,
    fingerprint: Option<String>,
    content: Option<String>,
    #[serde(default)]
    section: Option<String>,
    #[serde(default)]
    content_truncated: Option<bool>,
    #[serde(default)]
    content_omitted_lines: Option<usize>,
}

/// Import a single hc rewrite and its matching `hc log --json` evidence.
///
/// The importer resolves both source identifiers locally, derives the source
/// parent, and validates every hunk address against a bounded local catalogue.
/// hc JSON is never treated as file content and the importer never executes hc.
///
/// # Errors
///
/// Returns [`HcError`] for malformed, unsupported, oversized or ambiguous
/// input, and for repository read failures. A valid projection still returns
/// an [`HcPlan`] when its final repository check contains plan findings.
pub fn import_hc(
    repository: &Path,
    rewrite_json: &str,
    evidence_json: &str,
) -> Result<HcPlan, HcError> {
    let (rewrite, evidence) = parse_documents(rewrite_json, evidence_json)?;
    let (rewrite, evidence_commit) = single_source(&rewrite, &evidence)?;
    let backend = Writer::open(repository, Storage::Memory)?;
    let snapshot = source_snapshot(&backend, &rewrite.commit, evidence_commit)?;

    let (plan, catalog) = addressed_plan(&backend, &snapshot, rewrite, evidence_commit)?;

    // The snapshot and catalogue were produced by core from local endpoints;
    // reuse them for core's final check instead of reading both a second time.
    let report = gitmonger_core::check_with_catalog(&plan, &snapshot, &catalog);
    Ok(HcPlan { plan, report })
}

/// Project the rewrite onto the snapshot and prove its hunk addresses.
fn addressed_plan(
    backend: &Writer,
    snapshot: &Snapshot,
    rewrite: &Rewrite,
    evidence_commit: &EvidenceCommit,
) -> Result<(Plan, Catalog), HcError> {
    let evidence_files = validate_evidence_paths(&evidence_commit.files, snapshot)?;
    let (units, hunk_paths) = build_units(&rewrite.commits, snapshot)?;
    validate_hunk_evidence(&hunk_paths, &evidence_files)?;

    let mut plan = crate::directory(snapshot)
        .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
    plan.units = units;
    let provisional = provisional_hunk_plan(&plan, &hunk_paths)?;
    let catalog = Catalog::read_for_plan(backend, snapshot, &provisional)?;
    apply_hunk_addresses(&mut plan, &hunk_paths, &evidence_files, &catalog)?;
    Ok((plan, catalog))
}

/// Parse both bounded documents and require one rewrite of one commit.
fn parse_documents(
    rewrite_json: &str,
    evidence_json: &str,
) -> Result<(RewriteDocument, EvidenceDocument), HcError> {
    check_input_bound(rewrite_json, "rewrite")?;
    check_input_bound(evidence_json, "evidence")?;
    let rewrite: RewriteDocument = parse_json(rewrite_json, "rewrite", "hc.rewrite_schema")?;
    let evidence: EvidenceDocument = parse_json(evidence_json, "evidence", "hc.evidence_schema")?;
    if rewrite.rewrites.len() != 1 {
        return Err(unsupported(
            "rewrite input must contain exactly one rewrite",
        ));
    }
    if evidence.commits.len() != 1 || evidence.summary.commits != 1 {
        return Err(unsupported(
            "evidence must contain exactly one source commit",
        ));
    }
    Ok((rewrite, evidence))
}

/// Select the one rewrite and its evidence commit, validating their addresses.
fn single_source<'a>(
    rewrite: &'a RewriteDocument,
    evidence: &'a EvidenceDocument,
) -> Result<(&'a Rewrite, &'a EvidenceCommit), HcError> {
    let rewrite = rewrite
        .rewrites
        .first()
        .ok_or_else(|| unsupported("rewrite input has no rewrite"))?;
    validate_hex_id(&rewrite.commit, "rewrite commit")?;
    let evidence_commit = evidence
        .commits
        .first()
        .ok_or_else(|| unsupported("evidence has no commit"))?;
    validate_hex_id(&evidence_commit.sha, "evidence commit")?;
    let _source_description = (
        evidence_commit.subject.as_str(),
        evidence_commit.message.as_deref(),
    );
    validate_evidence_summary(evidence)?;
    Ok((rewrite, evidence_commit))
}

/// Read the single-parent snapshot both documents must describe.
fn source_snapshot(
    backend: &Writer,
    rewrite_commit: &str,
    evidence_commit: &EvidenceCommit,
) -> Result<Snapshot, HcError> {
    use gitmonger_vcs::VcsBackend;

    let (target, base) = source_endpoints(backend, rewrite_commit, evidence_commit)?;
    let snapshot = backend.inspect(&target, &base)?;
    if snapshot.target != target || snapshot.base.as_str() != base || snapshot.parent_count != 1 {
        return Err(unsupported(
            "source endpoint did not resolve to the derived single-parent snapshot",
        ));
    }
    Ok(snapshot)
}

/// Resolve both documents to one non-merge commit and its only parent.
fn source_endpoints(
    backend: &Writer,
    rewrite_commit: &str,
    evidence_commit: &EvidenceCommit,
) -> Result<(String, String), HcError> {
    let rewrite_source = backend.read_commit_prefix(rewrite_commit)?;
    let evidence_source = backend.read_commit_prefix(&evidence_commit.sha)?;
    if rewrite_source.oid != evidence_source.oid {
        return Err(unsupported(
            "rewrite and evidence identifiers resolve to different commits",
        ));
    }
    if rewrite_source.parents.len() != 1 {
        return Err(unsupported(
            "hc import requires a source commit with exactly one parent",
        ));
    }
    if evidence_commit.merge == Some(true) {
        return Err(unsupported(
            "hc evidence marks the source commit as a merge",
        ));
    }
    let base = rewrite_source
        .parents
        .into_iter()
        .next()
        .ok_or_else(|| unsupported("source commit has no parent"))?;
    Ok((rewrite_source.oid, base))
}

fn check_input_bound(input: &str, label: &str) -> Result<(), HcError> {
    if input.len() > MAX_HC_INPUT_BYTES {
        return Err(HcError::new(
            "hc.input_limit",
            2,
            format!("hc {label} JSON exceeds the {MAX_HC_INPUT_BYTES}-byte limit"),
        ));
    }
    Ok(())
}

fn parse_json<T: for<'de> Deserialize<'de>>(
    input: &str,
    label: &str,
    code: &'static str,
) -> Result<T, HcError> {
    serde_json::from_str(input)
        .map_err(|error| HcError::new(code, 2, format!("invalid hc {label} JSON: {error}")))
}

fn unsupported(message: impl Into<String>) -> HcError {
    HcError::new("hc.unsupported", 2, message)
}

fn split_hc_message(message: &str) -> Result<(String, Option<String>), HcError> {
    let Some((subject, remainder)) = message.split_once('\n') else {
        return Ok((try_clone_string(message)?, None));
    };
    let subject = subject.strip_suffix('\r').unwrap_or(subject);
    let body = remainder
        .strip_prefix("\r\n")
        .or_else(|| remainder.strip_prefix('\n'))
        .unwrap_or(remainder);
    let subject = try_clone_string(subject)?;
    let body = if body.is_empty() {
        None
    } else {
        Some(try_clone_string(body)?)
    };
    Ok((subject, body))
}

fn validate_hex_id(value: &str, label: &str) -> Result<(), HcError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(unsupported(format!(
            "{label} must contain hexadecimal digits only"
        )));
    }
    Ok(())
}

fn validate_evidence_summary(evidence: &EvidenceDocument) -> Result<(), HcError> {
    let mut total = 0usize;
    let files = evidence.commits.iter().flat_map(|commit| &commit.files);
    for file in files {
        let count = file.hunk_count.unwrap_or(file.hunks.len());
        if !file.hunks.is_empty() && count != file.hunks.len() {
            return Err(unsupported(format!(
                "hc evidence hunk count does not match listed hunks for `{}`",
                file.path
            )));
        }
        total = total.checked_add(count).ok_or_else(|| {
            HcError::new("hc.resources", 2, "hc evidence hunk count overflowed usize")
        })?;
    }
    if total != evidence.summary.hunks {
        return Err(unsupported(
            "hc evidence summary hunk count does not match its files",
        ));
    }
    Ok(())
}

fn validate_evidence_paths<'a>(
    files: &'a [EvidenceFile],
    snapshot: &Snapshot,
) -> Result<BTreeMap<&'a str, &'a EvidenceFile>, HcError> {
    if files.len() != snapshot.changes.len() {
        return Err(unsupported(
            "hc evidence must list every changed endpoint path exactly once",
        ));
    }
    let mut paths = BTreeMap::new();
    for file in files {
        let _ignored_hc_metadata = (
            file.sections.as_ref(),
            file.is_new,
            file.is_deleted,
            file.is_renamed,
            file.old_path.as_deref(),
            file.is_binary,
            file.is_intent_to_add,
        );
        if paths.insert(file.path.as_str(), file).is_some() {
            return Err(unsupported(format!(
                "hc evidence lists `{}` more than once",
                file.path
            )));
        }
    }
    for change in &snapshot.changes {
        if !paths.contains_key(change.path.as_str()) {
            return Err(unsupported(format!(
                "hc evidence is missing changed path `{}`",
                change.path
            )));
        }
    }
    let changed: BTreeSet<&str> = snapshot
        .changes
        .iter()
        .map(|change| change.path.as_str())
        .collect();
    if paths.keys().any(|path| !changed.contains(path)) {
        return Err(unsupported("hc evidence contains an unknown changed path"));
    }
    Ok(paths)
}

fn build_units(
    commits: &[RewriteCommit],
    snapshot: &Snapshot,
) -> Result<(Vec<Unit>, HunkAssignments), HcError> {
    if commits.len() > MAX_SPLIT_COMMITS {
        return Err(HcError::new(
            "hc.resources",
            2,
            format!("hc rewrite exceeds {MAX_SPLIT_COMMITS} units"),
        ));
    }
    let mut units = Vec::new();
    units
        .try_reserve(commits.len())
        .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
    let mut budgets = AssignmentBudget::default();
    let mut paths_by_unit = UnitAssignments::new();
    for commit in commits {
        let unit_index = units.len();
        units.push(build_unit(
            commit,
            unit_index,
            &mut budgets,
            &mut paths_by_unit,
        )?);
    }
    let hunk_paths = checked_hunk_paths(paths_by_unit, snapshot)?;
    Ok((units, hunk_paths))
}

fn build_unit(
    commit: &RewriteCommit,
    unit_index: usize,
    budgets: &mut AssignmentBudget,
    paths_by_unit: &mut UnitAssignments,
) -> Result<Unit, HcError> {
    let mut paths = Vec::new();
    let mut hunks = Vec::new();
    paths
        .try_reserve(commit.files.len())
        .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
    for file in &commit.files {
        let indices = file.hunks.as_ref().filter(|indices| !indices.is_empty());
        let count = indices.map_or(1, Vec::len);
        account_assignment_budget(budgets, file.path.len(), count)?;
        let path_key = try_clone_string(&file.path)?;
        let by_unit = paths_by_unit.entry(path_key).or_default();
        if by_unit.contains_key(&unit_index) {
            return Err(unsupported(format!(
                "path `{}` is assigned more than once in one unit",
                file.path
            )));
        }
        if let Some(indices) = indices {
            hunks
                .try_reserve(indices.len())
                .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
            let mut seen = BTreeSet::new();
            let mut source_indices = Vec::new();
            source_indices
                .try_reserve(indices.len())
                .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
            for &index in indices {
                if !seen.insert(index) {
                    return Err(unsupported(format!(
                        "hc hunk index {index} for `{}` is assigned more than once",
                        file.path
                    )));
                }
                source_indices.push(index);
                hunks.push(Hunk {
                    path: try_clone_string(&file.path)?,
                    index: 0,
                    fingerprint: String::new(),
                    lines: Some(index.to_string()),
                });
            }
            by_unit.insert(unit_index, Some(source_indices));
        } else {
            paths.push(try_clone_string(&file.path)?);
            by_unit.insert(unit_index, None);
        }
    }
    let (message, body) = split_hc_message(&commit.message)?;
    if message.is_empty() {
        return Err(unsupported(
            "hc rewrite commit message must have a nonempty subject",
        ));
    }
    Ok(Unit {
        message,
        body,
        paths,
        hunks,
    })
}

fn account_assignment_budget(
    budgets: &mut AssignmentBudget,
    path_len: usize,
    count: usize,
) -> Result<(), HcError> {
    let path_bytes = path_len.checked_mul(count).ok_or_else(|| {
        HcError::new(
            "hc.resources",
            2,
            "hc assignment path bytes overflowed usize",
        )
    })?;
    budgets.assignment_count = budgets
        .assignment_count
        .checked_add(count)
        .ok_or_else(|| HcError::new("hc.resources", 2, "hc assignment count overflowed usize"))?;
    budgets.path_bytes = budgets
        .path_bytes
        .checked_add(path_bytes)
        .ok_or_else(|| HcError::new("hc.resources", 2, "hc path byte count overflowed usize"))?;
    if budgets.assignment_count > MAX_PLAN_ASSIGNMENTS || budgets.path_bytes > MAX_PLAN_PATH_BYTES {
        return Err(HcError::new(
            "hc.resources",
            2,
            "hc rewrite exceeds existing plan assignment bounds",
        ));
    }
    Ok(())
}

#[derive(Default)]
struct AssignmentBudget {
    assignment_count: usize,
    path_bytes: usize,
}

fn checked_hunk_paths(
    paths_by_unit: UnitAssignments,
    snapshot: &Snapshot,
) -> Result<HunkAssignments, HcError> {
    let mut hunk_paths = HunkAssignments::new();
    let changed: BTreeSet<&str> = snapshot
        .changes
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    for (path, unit_assignments) in paths_by_unit {
        if !changed.contains(path.as_str()) {
            return Err(unsupported(format!(
                "hc rewrite assigns unknown path `{path}`"
            )));
        }
        let whole = unit_assignments
            .values()
            .filter(|indices| indices.is_none())
            .count();
        if whole > 0 && (whole != 1 || unit_assignments.len() != 1) {
            return Err(unsupported(format!(
                "whole-path assignment for `{path}` is duplicated or overlaps hunk assignments"
            )));
        }
        let mut seen_indices = BTreeSet::new();
        let mut hunks = Vec::new();
        for (unit, indices) in unit_assignments {
            if let Some(indices) = indices {
                for &index in &indices {
                    if !seen_indices.insert(index) {
                        return Err(unsupported(format!(
                            "hc hunk index {index} for `{path}` is assigned more than once"
                        )));
                    }
                }
                hunks
                    .try_reserve(1)
                    .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
                hunks.push(UnitHunks {
                    unit_index: unit,
                    indices,
                });
            }
        }
        if !hunks.is_empty() {
            hunk_paths.insert(path, hunks);
        }
    }
    Ok(hunk_paths)
}

fn validate_hunk_evidence(
    hunk_paths: &HunkAssignments,
    evidence: &BTreeMap<&str, &EvidenceFile>,
) -> Result<(), HcError> {
    for (path, assignments) in hunk_paths {
        let file = evidence
            .get(path.as_str())
            .copied()
            .ok_or_else(|| unsupported(format!("hc evidence is missing `{path}`")))?;
        if file.is_new == Some(true)
            || file.is_deleted == Some(true)
            || file.is_renamed == Some(true)
            || file.is_binary == Some(true)
            || file.is_intent_to_add == Some(true)
            || file.old_path.is_some()
        {
            return Err(unsupported(format!(
                "structural or binary path `{path}` must be assigned whole"
            )));
        }
        if file.hunks.len() != file.hunk_count.unwrap_or(file.hunks.len()) {
            return Err(unsupported(format!(
                "hc evidence for hunk-assigned path `{path}` is files-only or incomplete"
            )));
        }
        let mut assigned = BTreeSet::new();
        for assignment in assignments {
            for &index in &assignment.indices {
                if !assigned.insert(index) {
                    return Err(unsupported(format!(
                        "hc hunk {index} for `{path}` is assigned more than once"
                    )));
                }
            }
        }
        for (position, hunk) in file.hunks.iter().enumerate() {
            let _section = hunk.section.as_deref();
            if hunk.index != position {
                return Err(unsupported(format!(
                    "hc hunk indices for `{path}` are not unique sequential zero-based values"
                )));
            }
            let _ = parse_hunk_header(&hunk.header)?;
            if hunk.content_truncated == Some(true)
                || hunk.content_omitted_lines.is_some_and(|count| count != 0)
            {
                return Err(unsupported(format!(
                    "hc hunk content for `{path}` is truncated"
                )));
            }
            if hunk.fingerprint.is_none() || hunk.content.is_none() {
                return Err(unsupported(format!(
                    "hc hunk evidence for `{path}` lacks content or fingerprint"
                )));
            }
        }
        for &index in &assigned {
            if index >= file.hunks.len() {
                return Err(unsupported(format!(
                    "hc hunk index {index} for `{path}` is outside the evidence"
                )));
            }
        }
    }
    Ok(())
}

fn provisional_hunk_plan(plan: &Plan, hunk_paths: &HunkAssignments) -> Result<Plan, HcError> {
    let mut hunks = Vec::new();
    hunks
        .try_reserve(hunk_paths.len())
        .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
    for path in hunk_paths.keys() {
        hunks.push(Hunk {
            path: try_clone_string(path)?,
            index: 1,
            fingerprint: "00000000".to_owned(),
            lines: None,
        });
    }
    let mut units = Vec::new();
    units
        .try_reserve(1)
        .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
    units.push(Unit {
        message: String::new(),
        body: None,
        paths: Vec::new(),
        hunks,
    });
    Ok(Plan {
        meta: plan.meta.clone(),
        policy: plan.policy.clone(),
        units,
    })
}

fn apply_hunk_addresses(
    plan: &mut Plan,
    hunk_paths: &HunkAssignments,
    evidence: &BTreeMap<&str, &EvidenceFile>,
    catalog: &Catalog,
) -> Result<(), HcError> {
    for unit in &mut plan.units {
        unit.hunks.clear();
    }
    for (path, assignments) in hunk_paths {
        let file = evidence
            .get(path.as_str())
            .copied()
            .ok_or_else(|| unsupported(format!("hc evidence is missing `{path}`")))?;
        let catalog_file = catalog
            .paths
            .get(path)
            .ok_or_else(|| unsupported(format!("local hunk catalogue is missing `{path}`")))?;
        let text = catalog_file.text.as_ref().ok_or_else(|| {
            unsupported(format!(
                "local hunk catalogue cannot represent hc-assigned path `{path}`"
            ))
        })?;
        if text.records.len() != file.hunks.len() {
            return Err(unsupported(format!(
                "hc and local hunk partitions differ for `{path}`"
            )));
        }
        let mut mapped = Vec::new();
        mapped
            .try_reserve(file.hunks.len())
            .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
        let records = text.records.iter().zip(&file.hunks).enumerate();
        for (position, (record, hc)) in records {
            let expected_index = position;
            if hc.index != expected_index {
                return Err(unsupported(format!(
                    "hc hunk indices for `{path}` are not sequential"
                )));
            }
            validate_hunk_match(path, record, hc)?;
            mapped.push(HunkAddress {
                local_index: record.index,
                fingerprint: try_clone_string(&record.fingerprint)?,
            });
        }
        for assignment in assignments {
            let unit = plan
                .units
                .get_mut(assignment.unit_index)
                .ok_or_else(|| unsupported("hc unit mapping is outside the projected plan"))?;
            for &hc_index in &assignment.indices {
                let address = mapped.get(hc_index).ok_or_else(|| {
                    unsupported(format!("hc hunk index {hc_index} for `{path}` is missing"))
                })?;
                unit.hunks.push(Hunk {
                    path: try_clone_string(path)?,
                    index: address.local_index,
                    fingerprint: try_clone_string(&address.fingerprint)?,
                    lines: None,
                });
            }
        }
    }
    Ok(())
}

fn validate_hunk_match(path: &str, record: &HunkRecord, hc: &EvidenceHunk) -> Result<(), HcError> {
    let (before_start, before_count, after_start, after_count) = parse_hunk_header(&hc.header)?;
    let old_count = record
        .before_end
        .checked_sub(record.before_start)
        .ok_or_else(|| unsupported(format!("local hunk span is invalid for `{path}`")))?;
    let new_count = record
        .after_end
        .checked_sub(record.after_start)
        .ok_or_else(|| unsupported(format!("local hunk span is invalid for `{path}`")))?;
    let expected_before_start = if old_count == 0 {
        record.before_start
    } else {
        record
            .before_start
            .checked_add(1)
            .ok_or_else(|| unsupported(format!("local hunk line number overflowed for `{path}`")))?
    };
    let expected_after_start = if new_count == 0 {
        record.after_start
    } else {
        record
            .after_start
            .checked_add(1)
            .ok_or_else(|| unsupported(format!("local hunk line number overflowed for `{path}`")))?
    };
    if (before_start, before_count, after_start, after_count)
        != (
            expected_before_start,
            old_count,
            expected_after_start,
            new_count,
        )
        || hc.deleted != old_count
        || hc.added != new_count
    {
        return Err(unsupported(format!(
            "hc and local hunk spans differ for `{path}`"
        )));
    }
    let expected_content = rendered_hc_content(&record.body, path)?;
    if hc.content.as_deref() != Some(expected_content.as_str()) {
        return Err(unsupported(format!(
            "hc and local changed content differ for `{path}`"
        )));
    }
    let expected_fingerprint = hc_fingerprint(&record.body, path)?;
    let fingerprint = hc
        .fingerprint
        .as_deref()
        .ok_or_else(|| unsupported(format!("hc fingerprint is missing for `{path}`")))?;
    if fingerprint.len() != 12
        || !fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        || fingerprint != expected_fingerprint
    {
        return Err(unsupported(format!(
            "hc fingerprint does not match local content for `{path}`"
        )));
    }
    Ok(())
}

fn parse_hunk_header(header: &str) -> Result<(usize, usize, usize, usize), HcError> {
    let rest = header
        .strip_prefix("@@ -")
        .ok_or_else(|| unsupported("hc hunk header is malformed"))?;
    let (before, rest) = rest
        .split_once(" +")
        .ok_or_else(|| unsupported("hc hunk header is malformed"))?;
    let (after, suffix) = rest
        .split_once(" @@")
        .ok_or_else(|| unsupported("hc hunk header is malformed"))?;
    if !suffix.is_empty() && !suffix.starts_with(' ') {
        return Err(unsupported("hc hunk header is malformed"));
    }
    let (before_start, before_count) = parse_range(before)?;
    let (after_start, after_count) = parse_range(after)?;
    Ok((before_start, before_count, after_start, after_count))
}

fn parse_range(value: &str) -> Result<(usize, usize), HcError> {
    let mut parts = value.split(',');
    let start = parts
        .next()
        .and_then(|part| part.parse::<usize>().ok())
        .ok_or_else(|| unsupported("hc hunk header has an invalid line number"))?;
    let count = match parts.next() {
        Some(part) => part
            .parse::<usize>()
            .map_err(|_| unsupported("hc hunk header has an invalid span count"))?,
        None => 1,
    };
    if parts.next().is_some() {
        return Err(unsupported("hc hunk header has an invalid range"));
    }
    Ok((start, count))
}

fn rendered_hc_content(body: &[u8], path: &str) -> Result<String, HcError> {
    let mut rendered = Vec::new();
    let mut first = true;
    let mut pending_line = false;
    for line in body.split_inclusive(|byte| *byte == b'\n') {
        if line == b"\\ No newline at end of file\n" {
            continue;
        }
        let (prefix, content) = line
            .split_first()
            .ok_or_else(|| unsupported(format!("empty local hunk line for `{path}`")))?;
        if *prefix != b'-' && *prefix != b'+' {
            return Err(unsupported(format!("invalid local hunk body for `{path}`")));
        }
        if !first {
            rendered
                .try_reserve(1)
                .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
            rendered.push(b'\n');
        }
        first = false;
        rendered
            .try_reserve(1)
            .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
        rendered.push(*prefix);
        let content = content.strip_suffix(b"\n").unwrap_or(content);
        rendered
            .try_reserve(content.len())
            .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
        rendered.extend_from_slice(content);
        pending_line = true;
    }
    if !pending_line {
        return Err(unsupported(format!("empty local hunk body for `{path}`")));
    }
    String::from_utf8(rendered)
        .map_err(|_| unsupported(format!("local hunk content for `{path}` is not UTF-8")))
}

fn hc_fingerprint(body: &[u8], path: &str) -> Result<String, HcError> {
    const EOF_MARKER: &[u8] = b"\\ No newline at end of file\n";
    let mut digest_input = Vec::new();
    let capacity = body
        .len()
        .checked_mul(2)
        .and_then(|length| length.checked_add(2))
        .ok_or_else(|| HcError::new("hc.resources", 2, "hc fingerprint input length overflowed"))?;
    digest_input
        .try_reserve_exact(capacity)
        .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
    append_hc_fingerprint_side(body, b'-', &mut digest_input, EOF_MARKER, path)?;
    digest_input.extend_from_slice(b"||");
    append_hc_fingerprint_side(body, b'+', &mut digest_input, EOF_MARKER, path)?;
    let digest = gitmonger_vcs::hash::sha256([digest_input.as_slice()])?;
    digest
        .get(..12)
        .map(str::to_owned)
        .ok_or_else(|| HcError::new("hc.hash", 2, "SHA-256 digest was unexpectedly short"))
}

fn append_hc_fingerprint_side(
    body: &[u8],
    wanted: u8,
    output: &mut Vec<u8>,
    eof_marker: &[u8],
    path: &str,
) -> Result<(), HcError> {
    let mut lines = body.split_inclusive(|byte| *byte == b'\n').peekable();
    while let Some(line) = lines.next() {
        if line == eof_marker {
            continue;
        }
        let (prefix, content) = line
            .split_first()
            .ok_or_else(|| unsupported(format!("empty local hunk line for `{path}`")))?;
        if *prefix != b'-' && *prefix != b'+' {
            return Err(unsupported(format!("invalid local hunk body for `{path}`")));
        }
        let no_newline = lines.peek().is_some_and(|next| *next == eof_marker);
        if no_newline {
            let _marker = lines.next();
        }
        if *prefix == wanted {
            output.push(*prefix);
            let content = if no_newline {
                content.strip_suffix(b"\n").unwrap_or(content)
            } else {
                content
            };
            output.extend_from_slice(content);
            output.push(b'\n');
        }
    }
    Ok(())
}

fn try_clone_string(value: &str) -> Result<String, HcError> {
    let mut clone = String::new();
    clone
        .try_reserve_exact(value.len())
        .map_err(|error| HcError::new("hc.resources", 2, error.to_string()))?;
    clone.push_str(value);
    Ok(clone)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanded_hunk_paths_stop_at_the_existing_assignment_byte_budget() {
        let file = RewriteFile {
            path: "x".repeat(128 * 1024),
            hunks: Some((0..513).collect()),
        };
        let commit = RewriteCommit {
            message: "update".to_owned(),
            files: vec![file],
        };
        let mut budgets = AssignmentBudget::default();
        let mut by_unit = UnitAssignments::new();

        let error = build_unit(&commit, 0, &mut budgets, &mut by_unit)
            .expect_err("expanded path bytes exceed 64 MiB");

        assert_eq!(error.code(), "hc.resources");
        assert!(
            by_unit.is_empty(),
            "reject before cloning the path into the map"
        );
    }

    #[test]
    fn assignment_count_stops_at_the_existing_assignment_limit() {
        let mut budgets = AssignmentBudget {
            assignment_count: MAX_PLAN_ASSIGNMENTS,
            path_bytes: 0,
        };

        let error = account_assignment_budget(&mut budgets, 0, 1)
            .expect_err("assignment count exceeds existing plan limit");

        assert_eq!(error.code(), "hc.resources");
        assert_eq!(budgets.assignment_count, MAX_PLAN_ASSIGNMENTS + 1);
        assert_eq!(budgets.path_bytes, 0);
    }

    #[test]
    fn multiline_hc_message_preserves_subject_and_body() {
        assert_eq!(
            split_hc_message("feat: add import\n\nKeep the hc message body.\n")
                .expect("split message"),
            (
                "feat: add import".to_owned(),
                Some("Keep the hc message body.\n".to_owned())
            )
        );
    }

    #[test]
    fn hc_message_split_accepts_lf_crlf_and_mixed_separators() {
        for (message, expected_subject, expected_body) in [
            ("subject\r\n\r\nbody", "subject", "body"),
            ("subject\n\r\nbody", "subject", "body"),
            ("subject\n\nbody\n\n", "subject", "body\n\n"),
            ("subject\r\n\nbody\n\n", "subject", "body\n\n"),
        ] {
            assert_eq!(
                split_hc_message(message).expect("split message"),
                (expected_subject.to_owned(), Some(expected_body.to_owned())),
                "message {message:?}"
            );
        }
    }

    #[test]
    fn hc_fingerprint_matches_captured_lf_and_eof_contract() {
        assert_eq!(
            hc_fingerprint(
                b"-ordinary line 02 unchanged\n+ordinary line 02 changed near top\n",
                "ordinary.txt"
            )
            .expect("hc fingerprint"),
            "4fc3d74065fb"
        );
    }
}
