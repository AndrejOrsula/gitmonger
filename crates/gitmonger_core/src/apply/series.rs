//! Building and gating the split series and the rewritten descendants.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::prepare::Prepared;
use super::{AppliedCommit, AppliedDescendant, ApplyError, ApplyOptions};
use crate::metadata::{CommitTimes, Timestamp};
use crate::{Finding, Severity, model};
use gitmonger_vcs::write::{CommitSpec, HunkEdit, RefEdit, SignMode, Signature, VcsBackend};

pub(super) struct Series {
    pub(super) commits: Vec<AppliedCommit>,
    pub(super) descendants: Vec<AppliedDescendant>,
    pub(super) retained_commit_bytes: usize,
    pub(super) split_head: String,
    pub(super) split_tree: String,
    pub(super) head: String,
    pub(super) tree: String,
}

pub(super) fn run_gate<B: VcsBackend>(
    backend: &mut B,
    prepared: &mut Prepared,
    series: &Series,
    options: &ApplyOptions,
) -> Result<Option<crate::gate::session::GateReport>, ApplyError> {
    use crate::GateStage;
    use crate::gate::session::GateCommit;

    let Some(options) = options.gate.as_ref().filter(|_| options.write) else {
        return Ok(None);
    };
    let _gate = tracing::info_span!("gate").entered();
    let mut commits = Vec::new();
    let count = series
        .commits
        .len()
        .checked_add(series.descendants.len())
        .and_then(|count| count.checked_add(2))
        .ok_or_else(|| ApplyError::new("repo.resources", 5, "gate series too large"))?;
    commits
        .try_reserve_exact(count)
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    commits.push(GateCommit {
        stage: GateStage::Base,
        oid: prepared.snapshot.base.clone(),
        tree: prepared.snapshot.base_tree.clone(),
        paths: Vec::new(),
    });
    commits.push(GateCommit {
        stage: GateStage::Target,
        oid: prepared.snapshot.target.clone(),
        tree: prepared.snapshot.target_tree.clone(),
        paths: Vec::new(),
    });
    for (commit, unit) in series.commits.iter().zip(&prepared.plan.units) {
        let paths: BTreeSet<_> = unit
            .paths
            .iter()
            .chain(unit.hunks.iter().map(|hunk| &hunk.path))
            .filter(|path| {
                prepared.catalog.paths.get(*path).is_some_and(|file| {
                    file.after
                        .as_ref()
                        .is_some_and(|entry| matches!(entry.mode, 0o100_644 | 0o100_755))
                })
            })
            .cloned()
            .collect();
        commits.push(GateCommit {
            stage: GateStage::Unit { unit: commit.unit },
            oid: commit.oid.clone(),
            tree: commit.tree.clone(),
            paths: paths.into_iter().collect(),
        });
    }
    for (index, (commit, source)) in series
        .descendants
        .iter()
        .zip(&prepared.descendants)
        .enumerate()
    {
        let descendant = index
            .checked_add(1)
            .ok_or_else(|| ApplyError::new("repo.resources", 5, "descendant index overflow"))?;
        let paths = descendant_gate_paths(backend, source)?;
        commits.push(GateCommit {
            stage: GateStage::Descendant { descendant },
            oid: commit.oid.clone(),
            tree: commit.tree.clone(),
            paths,
        });
    }
    let report = crate::gate::session::execute(backend, &commits, options, Some(&prepared.runner));
    if report.exit_code() != 0 {
        let first = report
            .findings
            .iter()
            .find(|finding| finding.severity == Severity::Error);
        let mut error = ApplyError::new(
            first.map_or("gate.failed", |finding| finding.code.as_str()),
            report.exit_code(),
            first.map_or("gate execution failed", |finding| finding.message.as_str()),
        );
        error.findings.clone_from(&report.findings);
        error.gate = Some(Box::new(report));
        return Err(error);
    }
    prepared
        .checked
        .findings
        .extend(report.findings.iter().cloned());
    Ok(Some(report))
}

fn descendant_gate_paths<B: VcsBackend>(
    backend: &B,
    source: &gitmonger_vcs::write::CommitRecord,
) -> Result<Vec<String>, ApplyError> {
    let parent = source.parents.first().ok_or_else(|| {
        ApplyError::new(
            "repo.descendants",
            5,
            format!("descendant {} has no parent", source.oid),
        )
    })?;
    let snapshot = backend
        .inspect(&source.oid, parent)
        .map_err(ApplyError::backend)?;
    let mut paths = Vec::new();
    paths
        .try_reserve(snapshot.changes.len())
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    for change in snapshot.changes {
        if change
            .after
            .as_ref()
            .is_some_and(|entry| matches!(entry.mode, 0o100_644 | 0o100_755))
        {
            paths.push(change.path);
        }
    }
    Ok(paths)
}

fn account_created_commit<B: VcsBackend>(
    backend: &B,
    oid: &str,
    retained_commit_bytes: &mut usize,
) -> Result<(), ApplyError> {
    let record = backend.read_commit(oid).map_err(ApplyError::backend)?;
    let bytes = crate::resource::record_bytes(&record)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    crate::resource::add_retained(retained_commit_bytes, bytes)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))
}

pub(super) fn retained_output_bytes(
    prepared: &Prepared,
    series: &Series,
) -> Result<usize, ApplyError> {
    let mut retained = 0usize;
    let base_bytes = crate::resource::record_bytes(&prepared.base)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    crate::resource::add_retained(&mut retained, base_bytes)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    crate::resource::add_retained(&mut retained, series.retained_commit_bytes)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    Ok(retained)
}

pub(super) fn ensure_verifier_budget(
    prepared: &Prepared,
    series: &Series,
) -> Result<(), ApplyError> {
    let retained = retained_output_bytes(prepared, series)?;
    let output_oids = series_oids(series)?;
    let mut transient = if output_oids.contains(prepared.source.oid.as_str()) {
        0
    } else {
        crate::resource::record_bytes(&prepared.source)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?
    };
    if !output_oids.contains(prepared.original.oid.as_str()) {
        let original_bytes = crate::resource::record_bytes(&prepared.original)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
        transient = transient.max(original_bytes);
    }
    for record in &prepared.descendants {
        if !output_oids.contains(record.oid.as_str()) {
            let bytes = crate::resource::record_bytes(record)
                .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
            transient = transient.max(bytes);
        }
    }
    crate::resource::ensure_retained(retained, transient)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    Ok(())
}

fn series_oids(series: &Series) -> Result<HashSet<&str>, ApplyError> {
    let capacity = series
        .commits
        .len()
        .checked_add(series.descendants.len())
        .ok_or_else(|| ApplyError::new("repo.resources", 5, "output OID count overflow"))?;
    let mut oids = HashSet::new();
    oids.try_reserve(capacity)
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    oids.extend(series.commits.iter().map(|commit| commit.oid.as_str()));
    oids.extend(series.descendants.iter().map(|commit| commit.oid.as_str()));
    Ok(oids)
}

fn build_split_prefix<B: VcsBackend>(
    backend: &mut B,
    prepared: &mut Prepared,
    options: &ApplyOptions,
    run_ref: Option<&str>,
    clock: &mut impl FnMut() -> Result<Timestamp, String>,
    before_commit: &mut impl FnMut(usize, &mut CommitSpec),
) -> Result<(Vec<AppliedCommit>, String, usize), ApplyError> {
    let mut commits = Vec::new();
    commits
        .try_reserve(prepared.plan.units.len())
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    let mut parent = prepared.snapshot.base.clone();
    let mut tree = prepared.snapshot.base_tree.clone();
    let mut selected = BTreeMap::new();
    let mut retained_commit_bytes = 0usize;
    for (index, unit) in prepared.plan.units.iter().enumerate() {
        let number = index
            .checked_add(1)
            .ok_or_else(|| ApplyError::new("plan.invalid", 2, "too many units"))?;
        let times = prepared
            .dates
            .next(source_times(&prepared.source), &mut *clock)
            .map_err(|error| ApplyError::new(error.code(), 2, error.to_string()))?;
        let hunks = hunk_edits(&prepared.catalog, unit, &mut selected)?;
        tree = backend
            .build_tree_with_hunks(&tree, &prepared.snapshot.target_tree, &unit.paths, &hunks)
            .map_err(ApplyError::backend)?;
        let mut spec = CommitSpec {
            tree: tree.clone(),
            parents: vec![parent.clone()],
            author: with_time(&prepared.author, times.author)?,
            committer: with_time(&prepared.source.committer, times.committer)?,
            message: super::prepare::message(&unit.message, unit.body.as_deref())?,
            extra_headers: copy_headers(
                &prepared.source.extra_headers,
                true, // include signatures
            )?,
            sign: prepared.sign,
        };
        before_commit(number, &mut spec);
        let oid = backend.commit(&spec).map_err(ApplyError::backend)?;
        if let Some(run) = run_ref {
            backend
                .edit_refs(
                    &[RefEdit {
                        name: run.into(),
                        expected: commits
                            .last()
                            .map(|commit: &AppliedCommit| commit.oid.clone()),
                        new: Some(oid.clone()),
                    }],
                    &prepared.runner,
                )
                .map_err(ApplyError::backend)?;
        }
        let signature = verify_created_signature(
            backend,
            prepared.sign,
            options.require_good_signature,
            Some(number),
            "unit",
            &oid,
            &mut prepared.checked.findings,
        )?;
        account_created_commit(backend, &oid, &mut retained_commit_bytes)?;
        parent.clone_from(&oid);
        commits.push(AppliedCommit {
            unit: number,
            oid,
            tree: spec.tree,
            message: spec.message,
            signature,
        });
    }
    Ok((commits, parent, retained_commit_bytes))
}

pub(super) fn build_series<B: VcsBackend>(
    backend: &mut B,
    prepared: &mut Prepared,
    options: &ApplyOptions,
    run_ref: Option<&str>,
    clock: &mut impl FnMut() -> Result<Timestamp, String>,
    before_commit: &mut impl FnMut(usize, &mut CommitSpec),
) -> Result<Series, ApplyError> {
    let _build = tracing::info_span!("build").entered();
    let (commits, parent, mut retained_commit_bytes) =
        build_split_prefix(backend, prepared, options, run_ref, clock, before_commit)?;
    let split_tree = backend.tree_of(&parent).map_err(ApplyError::backend)?;
    if split_tree != prepared.snapshot.target_tree {
        return Err(ApplyError::new(
            "verify.tree_mismatch",
            4,
            format!(
                "split prefix tree {split_tree} differs from target tree {}",
                prepared.snapshot.target_tree,
            ),
        ));
    }
    let (parent, descendants) = build_descendants(
        backend,
        prepared,
        options,
        run_ref,
        parent,
        &mut retained_commit_bytes,
        before_commit,
    )?;
    let actual = backend.tree_of(&parent).map_err(ApplyError::backend)?;
    if actual != prepared.original.tree {
        return Err(ApplyError::new(
            "verify.tree_mismatch",
            4,
            format!(
                "final tree {actual} differs from original HEAD tree {}",
                prepared.original.tree
            ),
        ));
    }
    let split_head = commits.last().map_or_else(
        || prepared.snapshot.base.clone(),
        |commit| commit.oid.clone(),
    );
    Ok(Series {
        commits,
        head: parent,
        tree: actual,
        descendants,
        retained_commit_bytes,
        split_head,
        split_tree,
    })
}

fn build_descendants<B: VcsBackend>(
    backend: &mut B,
    prepared: &mut Prepared,
    options: &ApplyOptions,
    run_ref: Option<&str>,
    mut parent: String,
    retained_commit_bytes: &mut usize,
    before_commit: &mut impl FnMut(usize, &mut CommitSpec),
) -> Result<(String, Vec<AppliedDescendant>), ApplyError> {
    let mut descendants = Vec::new();
    descendants
        .try_reserve(prepared.descendants.len())
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    for (index, source) in prepared.descendants.iter().enumerate() {
        let descendant = index
            .checked_add(1)
            .ok_or_else(|| ApplyError::new("repo.resources", 5, "descendant index overflow"))?;
        let mut spec = CommitSpec {
            tree: source.tree.clone(),
            parents: vec![parent.clone()],
            author: crate::resource::copy_signature(&source.author)
                .map_err(|message| ApplyError::new("repo.resources", 5, message))?,
            committer: crate::resource::copy_signature(&source.committer)
                .map_err(|message| ApplyError::new("repo.resources", 5, message))?,
            message: crate::resource::copy_text(&source.message)
                .map_err(|message| ApplyError::new("repo.resources", 5, message))?,
            extra_headers: copy_headers(
                &source.extra_headers,
                false, // exclude signatures
            )?,
            sign: prepared.sign,
        };
        let callback_number = prepared
            .plan
            .units
            .len()
            .checked_add(descendant)
            .ok_or_else(|| ApplyError::new("repo.resources", 5, "commit index overflow"))?;
        before_commit(callback_number, &mut spec);
        let oid = backend.commit(&spec).map_err(ApplyError::backend)?;
        verify_descendant_record(backend, source, &spec, &oid)?;
        if let Some(run) = run_ref {
            backend
                .edit_refs(
                    &[RefEdit {
                        name: run.into(),
                        expected: Some(parent.clone()),
                        new: Some(oid.clone()),
                    }],
                    &prepared.runner,
                )
                .map_err(ApplyError::backend)?;
        }
        let signature = verify_created_signature(
            backend,
            prepared.sign,
            options.require_good_signature,
            None,
            &format!("descendant {descendant}"),
            &oid,
            &mut prepared.checked.findings,
        )?;
        account_created_commit(backend, &oid, retained_commit_bytes)?;
        parent.clone_from(&oid);
        descendants.push(AppliedDescendant {
            source_oid: source.oid.clone(),
            oid,
            tree: spec.tree,
            message: spec.message,
            signature,
        });
    }
    Ok((parent, descendants))
}

fn verify_descendant_record<B: VcsBackend>(
    backend: &B,
    source: &gitmonger_vcs::write::CommitRecord,
    spec: &CommitSpec,
    oid: &str,
) -> Result<(), ApplyError> {
    let actual = backend.read_commit(oid).map_err(ApplyError::backend)?;
    let headers_match = crate::commit_headers::same_non_signature_headers(
        &actual.extra_headers,
        &source.extra_headers,
    );
    if actual.tree != source.tree
        || actual.parents != spec.parents
        || actual.author != source.author
        || actual.committer != source.committer
        || actual.message != source.message
        || !headers_match
    {
        return Err(ApplyError::new(
            "verify.descendant_mismatch",
            4,
            format!(
                "rewritten descendant {oid} does not preserve source {} metadata",
                source.oid
            ),
        ));
    }
    Ok(())
}

fn copy_headers(
    headers: &[(String, Vec<u8>)],
    include_signatures: bool,
) -> Result<Vec<(String, Vec<u8>)>, ApplyError> {
    let mut copied = Vec::new();
    copied
        .try_reserve_exact(headers.len())
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    for (name, value) in headers {
        if !include_signatures && crate::commit_headers::is_signature_header(name) {
            continue;
        }
        let name = crate::resource::copy_text(name)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(value.len())
            .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
        bytes.extend_from_slice(value);
        copied.push((name, bytes));
    }
    Ok(copied)
}

pub(crate) fn hunk_edits(
    catalog: &crate::hunks::Catalog,
    unit: &model::Unit,
    selected: &mut BTreeMap<String, BTreeSet<usize>>,
) -> Result<Vec<HunkEdit>, ApplyError> {
    let mut touched = BTreeSet::new();
    for reference in &unit.hunks {
        let index = catalog
            .resolve(reference)
            .map_err(|error| ApplyError::new(error.code(), 2, error.to_string()))?;
        selected
            .entry(reference.path.clone())
            .or_default()
            .insert(index);
        touched.insert(reference.path.as_str());
    }
    let mut edits = Vec::new();
    edits
        .try_reserve(touched.len())
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    for path in touched {
        let file = catalog.paths.get(path).ok_or_else(|| {
            ApplyError::new("hunk.stale", 2, format!("missing catalog path {path}"))
        })?;
        let selections = selected.get(path).ok_or_else(|| {
            ApplyError::new(
                "hunk.stale",
                2,
                format!("missing hunk selection for {path}"),
            )
        })?;
        let text = file.text.as_ref().ok_or_else(|| {
            ApplyError::new("hunk.unsupported", 2, format!("no text hunks for {path}"))
        })?;
        let entry = file
            .after
            .as_ref()
            .or(file.before.as_ref())
            .ok_or_else(|| {
                ApplyError::new(
                    "hunk.unsupported",
                    2,
                    format!("no endpoint entry for {path}"),
                )
            })?;
        let bytes = if file.after.is_none() && selections.len() == file.info.hunks.len() {
            None
        } else {
            Some(
                text.reconstruct(selections)
                    .map_err(|error| ApplyError::new("repo.diff", 5, error.to_string()))?,
            )
        };
        edits.push(HunkEdit {
            path: path.to_owned(),
            mode: entry.mode,
            bytes,
        });
    }
    Ok(edits)
}

fn verify_created_signature<B: VcsBackend>(
    backend: &B,
    sign: SignMode,
    strict: bool,
    unit: Option<usize>,
    kind: &str,
    oid: &str,
    findings: &mut Vec<Finding>,
) -> Result<Option<char>, ApplyError> {
    if matches!(sign, SignMode::Off) {
        return Ok(None);
    }
    let status = backend.signature_state(oid).map_err(ApplyError::backend)?;
    match crate::signature::classify_signature(status, strict) {
        crate::signature::SignatureDisposition::Good => {}
        crate::signature::SignatureDisposition::Warning => findings.push(super::prepare::finding(
            "repo.signature_untrusted",
            Severity::Warn,
            unit,
            format!("{kind} signature status is {status}"),
        )),
        crate::signature::SignatureDisposition::Error => {
            return Err(ApplyError::new(
                "repo.signature_invalid",
                5,
                format!("{kind} {oid} has Git signature status {status}"),
            ));
        }
    }
    Ok(Some(status))
}

fn source_times(source: &gitmonger_vcs::write::CommitRecord) -> CommitTimes {
    CommitTimes {
        author: Timestamp {
            seconds: source.author.seconds,
            offset: source.author.offset,
        },
        committer: Timestamp {
            seconds: source.committer.seconds,
            offset: source.committer.offset,
        },
    }
}

fn with_time(identity: &Signature, time: Timestamp) -> Result<Signature, ApplyError> {
    let mut copied = crate::resource::copy_signature(identity)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    copied.seconds = time.seconds;
    copied.offset = time.offset;
    Ok(copied)
}
