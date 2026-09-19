//! The verified replay entry point. Persistent writes are coordinated here.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use gitmonger_vcs::write::{
    BackendError, CommitSpec, HunkEdit, RefEdit, SignMode, Signature, Storage, VcsBackend, Writer,
};
use serde::Serialize;

use crate::metadata::{CommitTimes, PreparedDates, Timestamp};
use crate::{CheckReport, Finding, Plan, Severity, Summary, check_with_catalog, model};

/// Optional provenance trailer generated during replay.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ApplyTrailer {
    /// Record the resolved original target in a `Split-from` trailer.
    SplitFrom,
}

/// Options supplied by the caller, separate from the authored plan.
#[derive(Debug, Clone, Default)]
pub struct ApplyOptions {
    /// Explicit gate request. Preview validates argv but never executes it.
    pub gate: Option<crate::GateOptions>,
    /// Persist the verified series. The default is a memory-only preview.
    pub write: bool,
    /// Acknowledge the documented shared-publication warning.
    pub published: bool,
    /// Require Git to classify every requested signature as good.
    pub require_good_signature: bool,
    /// Append a `Split-from` trailer with the resolved target.
    pub trailer: Option<ApplyTrailer>,
    /// Directory containing the plan, for relative schedule paths.
    /// If absent, relative schedule paths resolve from the repository path.
    pub plan_directory: Option<PathBuf>,
}

/// A commit built during replay or hashed during a preview.
#[derive(Debug, Clone, Serialize)]
pub struct AppliedCommit {
    /// One-based unit position.
    pub unit: usize,
    /// Commit object identity; unsigned during preview.
    pub oid: String,
    /// Tree identity.
    pub tree: String,
    /// Complete resulting commit message.
    pub message: String,
    /// Git's signature status, when signing was requested and executed.
    pub signature: Option<char>,
}

/// A verified series and its publication result.
#[derive(Debug, Serialize)]
pub struct ApplyReport {
    /// Gate execution and restoration evidence, when requested while writing.
    pub gate: Option<crate::gate::session::GateReport>,
    /// Findings from checking, publication policy and signature verification.
    pub findings: Vec<Finding>,
    /// Plan coverage counts.
    pub summary: Summary,
    /// Whether the current branch was moved.
    pub applied: bool,
    /// Whether commit identities are unsigned preview identities.
    pub unsigned_preview: bool,
    /// Original target commit.
    pub source: String,
    /// Resolved base commit.
    pub base: String,
    /// Last commit of the verified series.
    pub head: String,
    /// Verified final tree.
    pub tree: String,
    /// Ordered series.
    pub commits: Vec<AppliedCommit>,
    /// Backup slot, when persistent replay succeeded.
    pub backup_ref: Option<String>,
    /// Run slot, when persistent replay succeeded.
    pub run_ref: Option<String>,
    /// Published provenance reference.
    pub plan_ref: Option<String>,
}

/// Failure of validation, replay, verification or publication.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ApplyError {
    /// Partial gate evidence, including output and restoration on failure.
    pub gate: Option<Box<crate::gate::session::GateReport>>,
    code: String,
    status: u8,
    message: String,
    #[source]
    source: Option<Box<BackendError>>,
    /// Detailed findings, including invalid-plan path and unit information.
    pub findings: Vec<Finding>,
    /// A retained run reference, when a failed build produced commits.
    pub run_ref: Option<String>,
}

impl ApplyError {
    /// Stable finding code for the primary failure.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Process exit classification.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.status
    }

    fn new(code: &str, status: u8, message: impl Into<String>) -> Self {
        Self {
            gate: None,
            code: code.into(),
            status,
            message: message.into(),
            source: None,
            findings: Vec::new(),
            run_ref: None,
        }
    }

    fn backend(error: BackendError) -> Self {
        let status = if error.code() == "replay.path_conflict" {
            2
        } else {
            5
        };
        Self {
            gate: None,
            code: error.code().into(),
            status,
            message: error.to_string(),
            source: Some(Box::new(error)),
            findings: Vec::new(),
            run_ref: None,
        }
    }

    fn invalid(report: CheckReport) -> Self {
        Self {
            gate: None,
            code: "plan.invalid".into(),
            status: report.exit_code(),
            message: "plan failed validation".into(),
            source: None,
            findings: report.findings,
            run_ref: None,
        }
    }
}

/// Replay a plan and verify its final tree before publishing any branch change.
///
/// The default hashes an unsigned series in memory. Persistent replay is
/// explicitly requested through [`ApplyOptions::write`].
///
/// # Errors
///
/// Returns findings for invalid plans and repository state, timestamp failures,
/// signing errors, tree mismatch, or failed reference publication/cleanup.
pub fn apply(
    repository: &Path,
    plan: &Plan,
    options: &ApplyOptions,
) -> Result<ApplyReport, ApplyError> {
    let storage = if options.write {
        Storage::Persistent
    } else {
        Storage::Memory
    };
    let mut backend = Writer::open(repository, storage).map_err(ApplyError::backend)?;
    apply_backend(
        &mut backend,
        repository,
        plan,
        options,
        &mut clock,
        |_, _| {},
    )
}

fn clock() -> Result<Timestamp, String> {
    gitmonger_vcs::date::now()
        .map(|(seconds, offset)| Timestamp { seconds, offset })
        .map_err(|error| error.to_string())
}

struct Prepared {
    plan: Plan,
    checked: CheckReport,
    snapshot: gitmonger_vcs::Snapshot,
    source: gitmonger_vcs::write::CommitRecord,
    runner: Signature,
    dates: PreparedDates,
    sign: SignMode,
    catalog: crate::hunks::Catalog,
}

fn prepare<B: VcsBackend>(
    backend: &B,
    repository: &Path,
    plan: &Plan,
    options: &ApplyOptions,
) -> Result<Prepared, ApplyError> {
    if let Some(gate) = &options.gate {
        crate::gate::process::validate_argv(&gate.argv)
            .map_err(|error| ApplyError::new("usage", 1, error.to_string()))?;
    }
    model::to_toml(plan).map_err(|error| ApplyError::new("plan.schema", 2, error.to_string()))?;
    let snapshot = backend
        .inspect(&plan.meta.target, &plan.meta.base)
        .map_err(ApplyError::backend)?;
    let source = backend
        .read_commit(&snapshot.target)
        .map_err(ApplyError::backend)?;
    let runner = if options.write || plan.policy.signoff {
        backend.runner().map_err(ApplyError::backend)?
    } else {
        source.committer.clone()
    };
    let mut effective = plan.clone();
    effective.meta.target.clone_from(&snapshot.target);
    effective.meta.base.clone_from(&snapshot.base);
    for unit in &mut effective.units {
        if effective.policy.signoff {
            append_trailer(
                &mut unit.body,
                "Signed-off-by",
                &format!("{} <{}>", runner.name, runner.email),
            );
        }
        if options.trailer == Some(ApplyTrailer::SplitFrom) {
            append_trailer(&mut unit.body, "Split-from", &snapshot.target);
        }
    }
    let catalog = crate::hunks::Catalog::read(backend, &snapshot).map_err(ApplyError::backend)?;
    let mut checked = check_with_catalog(&effective, &snapshot, &catalog);
    if effective.policy.author.is_some() {
        checked.findings.push(finding(
            "plan.unsupported_policy",
            Severity::Error,
            None,
            "author overrides are reserved for range input",
        ));
    }
    if !checked.ok() {
        return Err(ApplyError::invalid(checked));
    }
    check_publication(backend, &snapshot, options, &mut checked)?;
    let signed = effective.policy.sign.map_or_else(
        || backend.signing_default().map_err(ApplyError::backend),
        Ok,
    )?;
    if options.require_good_signature && !signed {
        return Err(ApplyError::new(
            "policy.contradiction",
            2,
            "requiring a good signature conflicts with disabled signing",
        ));
    }
    let sign = if !signed || !options.write {
        SignMode::Off
    } else {
        match effective.policy.signer {
            model::Signer::Gix => SignMode::Native,
            model::Signer::Git => SignMode::GitBinary,
        }
    };
    let dates = prepare_dates(&effective, repository, options)?;
    Ok(Prepared {
        plan: effective,
        checked,
        snapshot,
        source,
        runner,
        dates,
        sign,
        catalog,
    })
}

fn check_publication<B: VcsBackend>(
    backend: &B,
    snapshot: &gitmonger_vcs::Snapshot,
    options: &ApplyOptions,
    checked: &mut CheckReport,
) -> Result<(), ApplyError> {
    let publication = backend
        .published(
            &snapshot.target,
            snapshot.branch.as_deref().unwrap_or_default(),
        )
        .map_err(ApplyError::backend)?;
    if !publication.remote_refs.is_empty() {
        let shared = publication.remote_refs.len() > 1
            || publication
                .remote_refs
                .iter()
                .any(|name| Some(name) != publication.upstream.as_ref());
        checked.findings.push(finding(
            "repo.target_published",
            if shared && !options.published {
                Severity::Error
            } else {
                Severity::Warn
            },
            None,
            format!(
                "target is reachable from {}; shared publication requires --published",
                publication.remote_refs.join(", ")
            ),
        ));
    }
    if !checked.ok() {
        return Err(ApplyError::invalid(checked.clone()));
    }
    Ok(())
}

fn prepare_dates(
    effective: &Plan,
    repository: &Path,
    options: &ApplyOptions,
) -> Result<PreparedDates, ApplyError> {
    let schedule = if effective.meta.timestamps == model::Timestamps::Schedule {
        let path = effective.meta.schedule.as_deref().ok_or_else(|| {
            ApplyError::new(
                "plan.schedule",
                2,
                "schedule policy requires a schedule path",
            )
        })?;
        let path = options
            .plan_directory
            .as_deref()
            .unwrap_or(repository)
            .join(path);
        Some(std::fs::read_to_string(&path).map_err(|error| {
            ApplyError::new(
                "plan.schedule",
                2,
                format!("cannot read schedule {}: {error}", path.display()),
            )
        })?)
    } else {
        None
    };
    let dates = PreparedDates::prepare(
        &effective.meta,
        effective.units.len(),
        schedule.as_deref(),
        |text| {
            gitmonger_vcs::date::parse_rfc3339(text)
                .map(|(seconds, offset)| Timestamp { seconds, offset })
                .map_err(|error| error.to_string())
        },
    )
    .map_err(|error| ApplyError::new(error.code(), 2, error.to_string()))?;
    Ok(dates)
}

fn append_trailer(body: &mut Option<String>, name: &str, value: &str) {
    let body = body.get_or_insert_with(String::new);
    let block = crate::check::final_trailer_block(body);
    let has_trailers = !block.is_empty();
    if block.iter().any(|line| {
        line.split_once(':').is_some_and(|(key, existing)| {
            key.eq_ignore_ascii_case(name) && existing.trim() == value
        })
    }) {
        return;
    }
    if !body.is_empty() {
        if has_trailers {
            let end = body.trim_end_matches(['\r', '\n']).len();
            body.truncate(end);
        }
        if !body.ends_with('\n') {
            body.push('\n');
        }
        if !has_trailers {
            body.push('\n');
        }
    }
    body.push_str(name);
    body.push_str(": ");
    body.push_str(value);
}

fn message(subject: &str, body: Option<&str>) -> String {
    let mut message = subject.to_owned();
    if let Some(body) = body {
        message.push_str("\n\n");
        message.push_str(body);
    }
    if !message.ends_with('\n') {
        message.push('\n');
    }
    message
}

fn finding(
    code: &str,
    severity: Severity,
    unit: Option<usize>,
    message: impl Into<String>,
) -> Finding {
    Finding {
        code: code.into(),
        severity,
        path: None,
        unit,
        message: message.into(),
    }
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

fn with_time(identity: &Signature, time: Timestamp) -> Signature {
    Signature {
        name: identity.name.clone(),
        email: identity.email.clone(),
        seconds: time.seconds,
        offset: time.offset,
    }
}

fn apply_backend<B: VcsBackend>(
    backend: &mut B,
    repository: &Path,
    plan: &Plan,
    options: &ApplyOptions,
    clock: &mut impl FnMut() -> Result<Timestamp, String>,
    mut before_commit: impl FnMut(usize, &mut CommitSpec),
) -> Result<ApplyReport, ApplyError> {
    let mut prepared = prepare(backend, repository, plan, options)?;
    let _gate_lock = if options.write && options.gate.is_some() {
        Some(backend.acquire_gate_lock().map_err(ApplyError::backend)?)
    } else {
        None
    };
    let branch = prepared
        .snapshot
        .branch
        .as_deref()
        .ok_or_else(|| ApplyError::new("repo.detached", 5, "HEAD is detached"))?
        .to_owned();
    let slots = if options.write {
        let now = clock().map_err(|error| ApplyError::new("plan.timestamp", 2, error))?;
        Some(reserve_slot(
            backend,
            &branch,
            &prepared.snapshot.target,
            &prepared.runner,
            now.seconds,
        )?)
    } else {
        None
    };
    let result = (|| {
        let series = build_series(
            backend,
            &mut prepared,
            options,
            slots.as_ref().map(|pair| pair.1.as_str()),
            clock,
            &mut before_commit,
        )?;
        let gate = run_gate(backend, &mut prepared, &series, options)?;
        let allowed_untracked = gate
            .as_ref()
            .map_or(&[][..], |report| report.untracked.as_slice());
        let plan_ref = if options.write {
            match publish_series(backend, &prepared, &branch, &series.head, allowed_untracked) {
                Ok(reference) => Some(reference),
                Err(mut error) => {
                    error.gate = gate.map(Box::new);
                    return Err(error);
                }
            }
        } else {
            None
        };
        Ok((series, plan_ref, gate))
    })();
    match result {
        Ok((series, plan_ref, gate)) => Ok(ApplyReport {
            gate,
            findings: prepared.checked.findings,
            summary: prepared.checked.summary,
            applied: options.write,
            unsigned_preview: !options.write,
            source: prepared.snapshot.target,
            base: prepared.snapshot.base,
            head: series.head,
            tree: series.tree,
            commits: series.commits,
            backup_ref: slots.as_ref().map(|pair| pair.0.clone()),
            run_ref: slots.as_ref().map(|pair| pair.1.clone()),
            plan_ref,
        }),
        Err(mut error) => {
            if let Some((backup, run)) = slots {
                cleanup_failed_run(backend, &prepared, backup, run, &mut error);
            }
            Err(error)
        }
    }
}

struct Series {
    commits: Vec<AppliedCommit>,
    head: String,
    tree: String,
}

fn run_gate<B: VcsBackend>(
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
    let mut commits = Vec::new();
    let count = series
        .commits
        .len()
        .checked_add(2)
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

fn build_series<B: VcsBackend>(
    backend: &mut B,
    prepared: &mut Prepared,
    options: &ApplyOptions,
    run_ref: Option<&str>,
    clock: &mut impl FnMut() -> Result<Timestamp, String>,
    before_commit: &mut impl FnMut(usize, &mut CommitSpec),
) -> Result<Series, ApplyError> {
    let mut commits = Vec::new();
    commits
        .try_reserve(prepared.plan.units.len())
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    let mut parent = prepared.snapshot.base.clone();
    let mut tree = prepared.snapshot.base_tree.clone();
    let mut selected = BTreeMap::new();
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
            author: with_time(&prepared.source.author, times.author),
            committer: with_time(&prepared.source.committer, times.committer),
            message: message(&unit.message, unit.body.as_deref()),
            extra_headers: prepared.source.extra_headers.clone(),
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
            number,
            &oid,
            &mut prepared.checked.findings,
        )?;
        parent.clone_from(&oid);
        commits.push(AppliedCommit {
            unit: number,
            oid,
            tree: spec.tree,
            message: spec.message,
            signature,
        });
    }
    let actual = backend.tree_of(&parent).map_err(ApplyError::backend)?;
    if actual != prepared.snapshot.target_tree {
        return Err(ApplyError::new(
            "verify.tree_mismatch",
            4,
            format!(
                "final tree {actual} differs from target tree {}",
                prepared.snapshot.target_tree
            ),
        ));
    }
    Ok(Series {
        commits,
        head: parent,
        tree: actual,
    })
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
    unit: usize,
    oid: &str,
    findings: &mut Vec<Finding>,
) -> Result<Option<char>, ApplyError> {
    if matches!(sign, SignMode::Off) {
        return Ok(None);
    }
    let status = backend.signature_state(oid).map_err(ApplyError::backend)?;
    match crate::signature::classify_signature(status, strict) {
        crate::signature::SignatureDisposition::Good => {}
        crate::signature::SignatureDisposition::Warning => findings.push(finding(
            "repo.signature_untrusted",
            Severity::Warn,
            Some(unit),
            format!("Git signature status is {status}"),
        )),
        crate::signature::SignatureDisposition::Error => {
            return Err(ApplyError::new(
                "repo.signature_invalid",
                5,
                format!("unit {unit} has Git signature status {status}"),
            ));
        }
    }
    Ok(Some(status))
}

fn publish_series<B: VcsBackend>(
    backend: &mut B,
    prepared: &Prepared,
    branch: &str,
    head: &str,
    allowed_untracked: &[PathBuf],
) -> Result<String, ApplyError> {
    assert_current(
        backend,
        branch,
        &prepared.snapshot.target,
        allowed_untracked,
    )?;
    let name = format!("refs/gitmonger/plans/{}", prepared.snapshot.target);
    let previous = backend.ref_value(&name).map_err(ApplyError::backend)?;
    let text = model::to_toml(&prepared.plan)
        .map_err(|error| ApplyError::new("plan.schema", 2, error.to_string()))?;
    let provenance = backend
        .store_plan(
            previous.as_deref().unwrap_or(&prepared.snapshot.target),
            &text,
            &prepared.runner,
        )
        .map_err(ApplyError::backend)?;
    publish(
        backend,
        Publication {
            branch,
            source: &prepared.snapshot.target,
            head,
            plan_ref: &name,
            previous,
            provenance: &provenance,
            allowed_untracked,
        },
        &prepared.runner,
    )?;
    Ok(name)
}

fn cleanup_failed_run<B: VcsBackend>(
    backend: &mut B,
    prepared: &Prepared,
    backup: String,
    run: String,
    error: &mut ApplyError,
) {
    match backend.ref_value(&run) {
        Ok(Some(_)) => error.run_ref = Some(run),
        Ok(None) => {}
        Err(failure) => {
            let _ = write!(error.message, "; cannot inspect run ref: {failure}");
        }
    }
    if let Err(failure) = backend.edit_refs(
        &[RefEdit {
            name: backup,
            expected: Some(prepared.snapshot.target.clone()),
            new: None,
        }],
        &prepared.runner,
    ) {
        let _ = write!(error.message, "; backup cleanup failed: {failure}");
    }
}

fn assert_current<B: VcsBackend>(
    backend: &B,
    branch: &str,
    source: &str,
    allowed_untracked: &[PathBuf],
) -> Result<(), ApplyError> {
    let state = backend.state().map_err(ApplyError::backend)?;
    if state.branch.as_deref() != Some(branch) || state.head.as_deref() != Some(source) {
        return Err(ApplyError::new(
            "repo.branch_moved",
            5,
            "branch or HEAD changed during replay",
        ));
    }
    if state.dirty {
        if !allowed_untracked.is_empty() {
            let dirty = backend
                .dirtied_against(source)
                .map_err(ApplyError::backend)?;
            if dirty.tracked.is_empty()
                && dirty
                    .untracked
                    .iter()
                    .all(|path| allowed_untracked.contains(path))
            {
                return Ok(());
            }
        }
        return Err(ApplyError::new(
            "repo.dirty",
            5,
            "working copy changed during replay",
        ));
    }
    Ok(())
}

fn reserve_slot<B: VcsBackend>(
    backend: &mut B,
    branch: &str,
    source: &str,
    runner: &Signature,
    now: i64,
) -> Result<(String, String), ApplyError> {
    let branch = branch
        .strip_prefix("refs/heads/")
        .ok_or_else(|| ApplyError::new("repo.detached", 5, "HEAD does not name a local branch"))?;
    let backup_prefix = format!("refs/gitmonger/backup/{branch}/");
    let run_prefix = format!("refs/gitmonger/run/{branch}/");
    let mut slot = u64::try_from(now)
        .map_err(|_| ApplyError::new("repo.clock", 5, "clock predates the Unix epoch"))?;
    for prefix in [&backup_prefix, &run_prefix] {
        for reference in backend.refs(prefix).map_err(ApplyError::backend)? {
            if let Some(existing) = reference
                .name
                .strip_prefix(prefix)
                .and_then(|tail| tail.parse::<u64>().ok())
            {
                slot = slot.max(existing.checked_add(1).ok_or_else(|| {
                    ApplyError::new("repo.refs", 5, "run slot namespace exhausted")
                })?);
            }
        }
    }
    for _ in 0..32 {
        let backup = format!("{backup_prefix}{slot}");
        let run = format!("{run_prefix}{slot}");
        if backend
            .ref_value(&run)
            .map_err(ApplyError::backend)?
            .is_none()
        {
            match backend.edit_refs(
                &[RefEdit {
                    name: backup.clone(),
                    expected: None,
                    new: Some(source.into()),
                }],
                runner,
            ) {
                Ok(()) => return Ok((backup, run)),
                Err(error) => handle_reservation_failure(backend, &backup, source, runner, error)?,
            }
        }
        slot = slot
            .checked_add(1)
            .ok_or_else(|| ApplyError::new("repo.refs", 5, "run slot namespace exhausted"))?;
    }
    Err(ApplyError::new(
        "repo.refs",
        5,
        "concurrent runs prevented reserving a slot",
    ))
}

fn handle_reservation_failure<B: VcsBackend>(
    backend: &mut B,
    backup: &str,
    source: &str,
    runner: &Signature,
    failure: BackendError,
) -> Result<(), ApplyError> {
    let was_commit_failure = failure.code() == "repo.ref_commit";
    let mut error = ApplyError::backend(failure);
    let current = match backend.ref_value(backup) {
        Ok(current) => current,
        Err(inspect) => {
            let _ = write!(
                error.message,
                "; cannot inspect reserved backup {backup}: {inspect}"
            );
            return Err(error);
        }
    };
    if error.code() == "repo.ref_prepare" && current.is_some() {
        return Ok(());
    }
    if was_commit_failure && current.as_deref() == Some(source) {
        if let Err(cleanup) = backend.edit_refs(
            &[RefEdit {
                name: backup.into(),
                expected: Some(source.into()),
                new: None,
            }],
            runner,
        ) {
            let _ = write!(
                error.message,
                "; cannot remove reserved backup {backup}: {cleanup}"
            );
        }
    } else if was_commit_failure && current.is_some() {
        let _ = write!(
            error.message,
            "; reserved backup {backup} changed concurrently; left untouched"
        );
    }
    Err(error)
}

struct Publication<'a> {
    allowed_untracked: &'a [PathBuf],
    branch: &'a str,
    source: &'a str,
    head: &'a str,
    plan_ref: &'a str,
    previous: Option<String>,
    provenance: &'a str,
}

fn publish<B: VcsBackend>(
    backend: &mut B,
    publication: Publication<'_>,
    runner: &Signature,
) -> Result<(), ApplyError> {
    let Publication {
        allowed_untracked,
        branch,
        source,
        head,
        plan_ref,
        previous,
        provenance,
    } = publication;
    let edits = [
        RefEdit {
            name: plan_ref.into(),
            expected: previous.clone(),
            new: Some(provenance.into()),
        },
        RefEdit {
            name: branch.into(),
            expected: Some(source.into()),
            new: Some(head.into()),
        },
    ];
    let result = backend
        .edit_refs(&edits, runner)
        .map_err(ApplyError::backend)
        .and_then(|()| assert_current(backend, branch, head, allowed_untracked));
    if let Err(mut error) = result {
        for (name, written, old) in [
            (branch, head, Some(source.to_owned())),
            (plan_ref, provenance, previous),
        ] {
            match backend.ref_value(name) {
                Ok(Some(current)) if current == written => {
                    if let Err(cleanup) = backend.edit_refs(
                        &[RefEdit {
                            name: name.into(),
                            expected: Some(written.into()),
                            new: old,
                        }],
                        runner,
                    ) {
                        let _ = write!(error.message, "; cannot restore {name}: {cleanup}");
                    }
                }
                Ok(_) => {}
                Err(inspect) => {
                    let _ = write!(error.message, "; cannot inspect {name}: {inspect}");
                }
            }
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod publication_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use gitmonger_fixtures::blob_fixture;

    #[test]
    fn repeated_clock_reserves_distinct_slots_and_provenance_chains() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let source = repository.head_oid().expect("head");
        let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
        let options = ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        };
        let mut fixed = || {
            Ok(Timestamp {
                seconds: 1_800_000_000,
                offset: 0,
            })
        };
        let first = apply_backend(
            &mut backend,
            repository.path(),
            &plan,
            &options,
            &mut fixed,
            |_, _| {},
        )
        .expect("first replay");
        let plan_ref = first.plan_ref.as_deref().expect("plan ref");
        let first_provenance = backend
            .ref_value(plan_ref)
            .expect("plan ref value")
            .expect("plan oid");
        let branch = backend.state().expect("state").branch.expect("branch");
        let runner = backend.runner().expect("runner");
        backend
            .edit_refs(
                &[RefEdit {
                    name: branch,
                    expected: Some(first.head.clone()),
                    new: Some(source),
                }],
                &runner,
            )
            .expect("restore original fixture head");
        let second = apply_backend(
            &mut backend,
            repository.path(),
            &plan,
            &options,
            &mut fixed,
            |_, _| {},
        )
        .expect("second replay");
        assert_eq!(
            first.head, second.head,
            "unsigned preserve is deterministic"
        );
        assert_ne!(first.backup_ref, second.backup_ref);
        assert_ne!(first.run_ref, second.run_ref);
        let second_provenance = backend.read_commit(plan_ref).expect("second provenance");
        assert_eq!(second_provenance.parents, vec![first_provenance]);
        assert_eq!(
            backend
                .refs("refs/gitmonger/backup/")
                .expect("backups")
                .len(),
            2
        );
    }

    #[test]
    fn concurrent_branch_change_prevents_publication_without_overwriting_it() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
        let source = backend.read_commit("HEAD").expect("source");
        let concurrent = backend
            .commit(&CommitSpec {
                tree: source.tree.clone(),
                parents: vec![source.oid.clone()],
                author: source.author,
                committer: source.committer,
                message: "Concurrent fixture commit\n".into(),
                extra_headers: Vec::new(),
                sign: SignMode::Off,
            })
            .expect("concurrent object");
        let branch = backend.state().expect("state").branch.expect("branch");
        let index = std::fs::read(repository.path().join(".git/index")).expect("index");
        let count = plan.units.len();
        let error = apply_backend(
            &mut backend,
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
            &mut || {
                Ok(Timestamp {
                    seconds: 1_800_000_000,
                    offset: 0,
                })
            },
            |number, _| {
                if number == count {
                    repository
                        .git(&["update-ref", &branch, &concurrent, &source.oid])
                        .expect("concurrent fixture move");
                }
            },
        )
        .expect_err("concurrent movement refused");
        assert_eq!(error.code(), "repo.branch_moved");
        assert_eq!(repository.head_oid().expect("head"), concurrent);
        assert_eq!(
            std::fs::read(repository.path().join(".git/index")).expect("index"),
            index
        );
        assert!(
            backend
                .refs("refs/gitmonger/plans/")
                .expect("plans")
                .is_empty()
        );
        assert!(
            backend
                .refs("refs/gitmonger/backup/")
                .expect("backups")
                .is_empty()
        );
        assert!(error.run_ref.is_some());
    }

    #[test]
    fn generated_trailers_form_one_block_and_are_idempotent() {
        let mut body = Some("Reason.\n\nReviewed-by: Reviewer\n\n".to_owned());
        append_trailer(&mut body, "Signed-off-by", "Runner <runner@example.test>");
        append_trailer(&mut body, "Split-from", "target");
        let once = body.clone();
        append_trailer(&mut body, "Signed-off-by", "Runner <runner@example.test>");
        assert_eq!(body, once);
        assert_eq!(
            crate::check::final_trailer_block(body.as_deref().expect("body")).len(),
            3
        );
    }

    #[test]
    fn corrupt_final_tree_leaves_only_run_ref_and_never_moves_branch() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let original = repository.head_oid().expect("head");
        let index = std::fs::read(repository.path().join(".git/index")).expect("index");
        let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
        let base_tree = backend.tree_of(&plan.meta.base).expect("base tree");
        let count = plan.units.len();
        let options = ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        };
        let error = apply_backend(
            &mut backend,
            repository.path(),
            &plan,
            &options,
            &mut || {
                Ok(Timestamp {
                    seconds: 1_800_000_000,
                    offset: 0,
                })
            },
            |unit, spec| {
                if unit == count {
                    spec.tree.clone_from(&base_tree);
                }
            },
        )
        .expect_err("mandatory comparison rejects corruption");
        assert_eq!(error.exit_code(), 4);
        assert_eq!(repository.head_oid().expect("head after failure"), original);
        assert_eq!(
            std::fs::read(repository.path().join(".git/index")).expect("index after failure"),
            index
        );
        assert!(
            backend
                .refs("refs/gitmonger/backup/")
                .expect("backups")
                .is_empty()
        );
        assert!(
            backend
                .refs("refs/gitmonger/plans/")
                .expect("plans")
                .is_empty()
        );
        assert_eq!(backend.refs("refs/gitmonger/run/").expect("runs").len(), 1);
        assert!(error.run_ref.is_some());
        assert!(
            repository
                .git(&["status", "--porcelain"])
                .expect("status")
                .is_empty()
        );
    }
}
