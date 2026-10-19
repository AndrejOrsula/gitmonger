//! The verified replay entry point. Persistent writes are coordinated here.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};

use gitmonger_vcs::write::{
    BackendError, CommitSpec, HunkEdit, RefEdit, SignMode, Signature, Storage, VcsBackend, Writer,
};
use serde::Serialize;

use crate::metadata::{CommitTimes, PreparedDates, Timestamp};
use crate::{CheckReport, Finding, Plan, Severity, Summary, check_with_catalog, model};

const DESCENDANT_LIMIT: usize = 4096;
const DESCENDANT_MESSAGE_LIMIT: usize = 1024 * 1024;
const DESCENDANT_MESSAGE_TOTAL_LIMIT: usize = 64 * 1024 * 1024;
const DESCENDANT_IDENTITY_LIMIT: usize = 1024 * 1024;
const PROVENANCE_BLOB_LIMIT: usize = 64 * 1024 * 1024;
const SCHEDULE_FILE_LIMIT: usize = crate::resource::MAX_COMMIT_OBJECT_BYTES;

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

/// One source descendant recreated as a continuation of the split prefix.
#[derive(Debug, Clone, Serialize)]
pub struct AppliedDescendant {
    /// Original source descendant object id.
    pub source_oid: String,
    /// Recreated descendant object id.
    pub oid: String,
    /// Exact source tree identity retained by the rewritten commit.
    pub tree: String,
    /// Exact source commit message.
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
    /// Original branch head before replay.
    pub original_head: String,
    /// Original branch-head tree.
    pub original_tree: String,
    /// Resolved base commit.
    pub base: String,
    /// Last commit of the verified series.
    pub head: String,
    /// Verified final tree.
    pub tree: String,
    /// Last commit in the split prefix.
    pub split_head: String,
    /// Tree proven for the split prefix.
    pub split_tree: String,
    /// Ordered series.
    pub commits: Vec<AppliedCommit>,
    /// Recreated descendants, oldest first.
    pub descendants: Vec<AppliedDescendant>,
    /// Backup slot, when persistent replay succeeded.
    pub backup_ref: Option<String>,
    /// Run slot, when persistent replay succeeded.
    pub run_ref: Option<String>,
    /// Published provenance reference.
    pub plan_ref: Option<String>,
    /// Published reparent receipt reference, when descendants were rewritten.
    pub reparent_ref: Option<String>,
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
        let code = report
            .findings
            .iter()
            .find(|finding| {
                matches!(
                    finding.code.as_str(),
                    "repo.range_multi_author"
                        | "plan.author"
                        | "repo.target_not_head"
                        | "repo.descendants"
                )
            })
            .map_or("plan.invalid", |finding| finding.code.as_str());
        Self {
            gate: None,
            code: code.into(),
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
    // Each phase opens an `info` span inside this one for the binary's stderr
    // log: `prepare`, `build`, `gate`, `publish` and, after a failed
    // persistent run, `cleanup`.
    let _apply = tracing::info_span!("apply", write = options.write).entered();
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
    base: gitmonger_vcs::write::CommitRecord,
    source: gitmonger_vcs::write::CommitRecord,
    original: gitmonger_vcs::write::CommitRecord,
    descendants: Vec<gitmonger_vcs::write::CommitRecord>,
    author: Signature,
    runner: Signature,
    dates: PreparedDates,
    sign: SignMode,
    catalog: crate::hunks::Catalog,
}

fn check_split_count(count: usize) -> Result<(), ApplyError> {
    if count > crate::resource::MAX_SPLIT_COMMITS {
        return Err(ApplyError::new(
            "plan.resources",
            2,
            format!(
                "plan exceeds {} split units",
                crate::resource::MAX_SPLIT_COMMITS
            ),
        ));
    }
    Ok(())
}

fn prepare<B: VcsBackend>(
    backend: &B,
    repository: &Path,
    plan: &Plan,
    options: &ApplyOptions,
) -> Result<Prepared, ApplyError> {
    let _prepare = tracing::info_span!("prepare").entered();
    check_split_count(plan.units.len())?;
    if let Some(gate) = &options.gate {
        crate::gate::process::validate_argv(&gate.argv)
            .map_err(|error| ApplyError::new("usage", 1, error.to_string()))?;
    }
    let _ = canonical_plan_text(plan)?;
    let snapshot = backend
        .inspect(&plan.meta.target, &plan.meta.base)
        .map_err(ApplyError::backend)?;
    let source = backend
        .read_commit(&snapshot.target)
        .map_err(ApplyError::backend)?;
    let base = backend
        .read_commit(&snapshot.base)
        .map_err(ApplyError::backend)?;
    let original_oid = snapshot
        .head
        .clone()
        .ok_or_else(|| ApplyError::new("repo.unborn", 5, "current branch has no HEAD commit"))?;
    let original = backend
        .read_commit(&original_oid)
        .map_err(ApplyError::backend)?;
    for record in [&base, &source, &original] {
        crate::resource::record_bytes(record)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    }
    let runner = if options.write || plan.policy.signoff {
        backend.runner().map_err(ApplyError::backend)?
    } else {
        crate::resource::copy_signature(&source.committer)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?
    };
    let mut effective = crate::range::effective_plan(plan, &snapshot)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    effective.meta.target = snapshot.plan_target();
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
    let _ = canonical_plan_text(&effective)?;
    let catalog = crate::hunks::Catalog::read_for_plan(backend, &snapshot, &effective)
        .map_err(ApplyError::backend)?;
    let mut checked = check_with_catalog(&effective, &snapshot, &catalog);
    if !checked.ok() {
        return Err(ApplyError::invalid(checked));
    }
    let descendants = validate_descendants(backend, &snapshot, &original)?;
    let author = match crate::range::resolve_author(&snapshot, &effective.policy)
        .map_err(|error| ApplyError::new(error.code(), 2, error.message()))?
    {
        Some(author) => author,
        None => crate::resource::copy_signature(&source.author)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?,
    };
    check_publication(backend, &snapshot, options, &mut checked)?;
    let signed = effective.policy.sign.map_or_else(
        || backend.signing_default().map_err(ApplyError::backend),
        Ok,
    )?;
    if options.write && options.require_good_signature && !signed {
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
        base,
        source,
        original,
        descendants,
        author,
        runner,
        dates,
        sign,
        catalog,
    })
}

fn validate_descendants<B: VcsBackend>(
    backend: &B,
    snapshot: &gitmonger_vcs::Snapshot,
    original: &gitmonger_vcs::write::CommitRecord,
) -> Result<Vec<gitmonger_vcs::write::CommitRecord>, ApplyError> {
    if snapshot.target == original.oid {
        if snapshot
            .descendants
            .as_ref()
            .is_some_and(|chain| !chain.is_empty())
        {
            return Err(ApplyError::new(
                "repo.descendants",
                5,
                "HEAD equals target but descendant evidence is non-empty",
            ));
        }
        return Ok(Vec::new());
    }
    let Some(ids) = snapshot.descendants.as_ref() else {
        return Err(ApplyError::new(
            "repo.descendants",
            5,
            "target is below HEAD but no validated descendant chain is available",
        ));
    };
    if ids.is_empty() || ids.len() > DESCENDANT_LIMIT || ids.last() != Some(&original.oid) {
        return Err(ApplyError::new(
            "repo.descendants",
            5,
            "descendant evidence is empty, exceeds the safety bound, or does not end at HEAD",
        ));
    }
    let mut descendants = Vec::new();
    descendants
        .try_reserve_exact(ids.len())
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    let mut parent = snapshot.target.clone();
    let mut total_message_bytes = 0usize;
    let mut retained_metadata_bytes = 0usize;
    for oid in ids {
        let record = backend.read_commit(oid).map_err(ApplyError::backend)?;
        if record.parents.len() != 1 || record.parents.first() != Some(&parent) {
            return Err(ApplyError::new(
                "repo.descendants",
                5,
                format!("descendant {oid} is not a single-parent continuation of {parent}"),
            ));
        }
        if record.message.len() > DESCENDANT_MESSAGE_LIMIT {
            return Err(ApplyError::new(
                "repo.resources",
                5,
                format!("descendant {oid} message exceeds {DESCENDANT_MESSAGE_LIMIT} bytes"),
            ));
        }
        total_message_bytes = total_message_bytes
            .checked_add(record.message.len())
            .ok_or_else(|| {
                ApplyError::new("repo.resources", 5, "descendant message size overflow")
            })?;
        if total_message_bytes > DESCENDANT_MESSAGE_TOTAL_LIMIT {
            return Err(ApplyError::new(
                "repo.resources",
                5,
                format!("descendant messages exceed {DESCENDANT_MESSAGE_TOTAL_LIMIT} bytes"),
            ));
        }
        if record.author.name.len() > DESCENDANT_IDENTITY_LIMIT
            || record.author.email.len() > DESCENDANT_IDENTITY_LIMIT
            || record.committer.name.len() > DESCENDANT_IDENTITY_LIMIT
            || record.committer.email.len() > DESCENDANT_IDENTITY_LIMIT
        {
            return Err(ApplyError::new(
                "repo.resources",
                5,
                format!("descendant {oid} identity exceeds {DESCENDANT_IDENTITY_LIMIT} bytes"),
            ));
        }
        let record_bytes = crate::resource::record_bytes(&record)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
        crate::resource::add_retained(&mut retained_metadata_bytes, record_bytes)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
        parent.clone_from(oid);
        descendants.push(record);
    }
    Ok(descendants)
}

fn check_publication<B: VcsBackend>(
    backend: &B,
    snapshot: &gitmonger_vcs::Snapshot,
    options: &ApplyOptions,
    checked: &mut CheckReport,
) -> Result<(), ApplyError> {
    // Every later source commit in a linear range contains its oldest member.
    // The head alone would miss a published prefix below unpublished commits.
    let source = snapshot
        .range
        .as_ref()
        .and_then(|range| range.commits.first())
        .map_or(snapshot.target.as_str(), |commit| commit.oid.as_str());
    let publication = backend
        .published(source, snapshot.branch.as_deref().unwrap_or_default())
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
                "source commit {source} is reachable from {}; shared publication requires --published",
                publication.remote_refs.join(", ")
            ),
        ));
    }
    if !checked.ok() {
        return Err(ApplyError::invalid(checked.clone()));
    }
    Ok(())
}

fn canonical_plan_text(plan: &Plan) -> Result<String, ApplyError> {
    let text = model::to_toml(plan)
        .map_err(|error| ApplyError::new("plan.schema", 2, error.to_string()))?;
    if text.len() > PROVENANCE_BLOB_LIMIT {
        return Err(ApplyError::new(
            "repo.resources",
            5,
            format!(
                "canonical plan provenance has {} bytes; limit is {PROVENANCE_BLOB_LIMIT} bytes",
                text.len()
            ),
        ));
    }
    Ok(text)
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
        Some(read_schedule(&path).map_err(|message| ApplyError::new("plan.schedule", 2, message))?)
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

fn read_schedule(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("cannot read schedule {}: {error}", path.display()))?;
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];

    loop {
        let remaining = SCHEDULE_FILE_LIMIT + 1 - bytes.len();
        let read_len = remaining.min(chunk.len());
        let count = file
            .read(&mut chunk[..read_len])
            .map_err(|error| format!("cannot read schedule {}: {error}", path.display()))?;
        if count == 0 {
            break;
        }
        bytes.try_reserve(count).map_err(|error| {
            format!(
                "cannot read schedule {}: cannot allocate input: {error}",
                path.display()
            )
        })?;
        bytes.extend_from_slice(&chunk[..count]);
        if bytes.len() > SCHEDULE_FILE_LIMIT {
            return Err(format!(
                "schedule {} exceeds {SCHEDULE_FILE_LIMIT}-byte limit",
                path.display()
            ));
        }
    }

    String::from_utf8(bytes)
        .map_err(|error| format!("cannot read schedule {}: {error}", path.display()))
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

fn message(subject: &str, body: Option<&str>) -> Result<String, ApplyError> {
    let capacity = subject
        .len()
        .checked_add(body.map_or(0, str::len))
        .and_then(|bytes| bytes.checked_add(3))
        .ok_or_else(|| ApplyError::new("repo.resources", 5, "commit message size overflow"))?;
    let mut message = String::new();
    message
        .try_reserve_exact(capacity)
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    message.push_str(subject);
    if let Some(body) = body {
        message.push_str("\n\n");
        message.push_str(body);
    }
    if !message.ends_with('\n') {
        message.push('\n');
    }
    Ok(message)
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

fn with_time(identity: &Signature, time: Timestamp) -> Result<Signature, ApplyError> {
    let mut copied = crate::resource::copy_signature(identity)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    copied.seconds = time.seconds;
    copied.offset = time.offset;
    Ok(copied)
}

fn apply_backend<B: VcsBackend>(
    backend: &mut B,
    repository: &Path,
    plan: &Plan,
    options: &ApplyOptions,
    clock: &mut impl FnMut() -> Result<Timestamp, String>,
    mut before_commit: impl FnMut(usize, &mut CommitSpec),
) -> Result<ApplyReport, ApplyError> {
    // Persistent replay owns the repository operation lock for the complete
    // transaction, including inspection and slot reservation.  Previews are
    // memory-only and deliberately remain unlocked.
    let _operation_lock = if options.write {
        Some(
            backend
                .acquire_operation_lock()
                .map_err(ApplyError::backend)?,
        )
    } else {
        None
    };
    let mut prepared = prepare(backend, repository, plan, options)?;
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
            &prepared.original.oid,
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
        ensure_verifier_budget(&prepared, &series)?;
        let gate = run_gate(backend, &mut prepared, &series, options)?;
        let allowed_untracked = gate
            .as_ref()
            .map_or(&[][..], |report| report.untracked.as_slice());
        let plan_ref = if options.write {
            match publish_series(
                backend,
                &prepared,
                &series,
                &branch,
                slots.as_ref().map(|pair| pair.0.as_str()),
                slots.as_ref().map(|pair| pair.1.as_str()),
                allowed_untracked,
            ) {
                Ok(publication) => Some(publication),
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
        Ok((series, publication, gate)) => Ok(ApplyReport {
            gate,
            findings: prepared.checked.findings,
            summary: prepared.checked.summary,
            applied: options.write,
            unsigned_preview: !options.write,
            source: prepared.snapshot.target,
            original_head: prepared.original.oid,
            original_tree: prepared.original.tree,
            base: prepared.snapshot.base,
            head: series.head,
            tree: series.tree,
            split_head: series.split_head,
            split_tree: series.split_tree,
            commits: series.commits,
            descendants: series.descendants,
            backup_ref: slots.as_ref().map(|pair| pair.0.clone()),
            run_ref: slots.as_ref().map(|pair| pair.1.clone()),
            plan_ref: publication.as_ref().map(|value| value.plan_ref.clone()),
            reparent_ref: publication.and_then(|value| value.reparent_ref),
        }),
        Err(mut error) => {
            if let Some((backup, run)) = slots {
                cleanup_failed_run(
                    backend,
                    &branch,
                    &prepared.original.oid,
                    &prepared.runner,
                    backup,
                    run,
                    &mut error,
                );
            }
            Err(error)
        }
    }
}

struct Series {
    commits: Vec<AppliedCommit>,
    descendants: Vec<AppliedDescendant>,
    retained_commit_bytes: usize,
    split_head: String,
    split_tree: String,
    head: String,
    tree: String,
}

struct PublishedSeries {
    plan_ref: String,
    reparent_ref: Option<String>,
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

fn retained_output_bytes(prepared: &Prepared, series: &Series) -> Result<usize, ApplyError> {
    let mut retained = 0usize;
    let base_bytes = crate::resource::record_bytes(&prepared.base)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    crate::resource::add_retained(&mut retained, base_bytes)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    crate::resource::add_retained(&mut retained, series.retained_commit_bytes)
        .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    Ok(retained)
}

fn ensure_verifier_budget(prepared: &Prepared, series: &Series) -> Result<(), ApplyError> {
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
            message: message(&unit.message, unit.body.as_deref())?,
            extra_headers: copy_headers(&prepared.source.extra_headers, true)?,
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

fn build_series<B: VcsBackend>(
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
            extra_headers: copy_headers(&source.extra_headers, false)?,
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
    let headers_match = same_non_signature_headers(&actual.extra_headers, &source.extra_headers);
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
        if !include_signatures
            && (name.eq_ignore_ascii_case("gpgsig") || name.eq_ignore_ascii_case("gpgsig-sha256"))
        {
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

fn same_non_signature_headers(left: &[(String, Vec<u8>)], right: &[(String, Vec<u8>)]) -> bool {
    let left = left.iter().filter(|(name, _)| {
        !name.eq_ignore_ascii_case("gpgsig") && !name.eq_ignore_ascii_case("gpgsig-sha256")
    });
    let right = right.iter().filter(|(name, _)| {
        !name.eq_ignore_ascii_case("gpgsig") && !name.eq_ignore_ascii_case("gpgsig-sha256")
    });
    left.eq(right)
}

fn ensure_plan_budget<B: VcsBackend>(
    backend: &B,
    prepared: &Prepared,
    series: &Series,
    plan_oid: &str,
    target: &str,
) -> Result<(), ApplyError> {
    let retained = retained_output_bytes(prepared, series)?;
    let mut current_oid = plan_oid.to_owned();
    for _ in 0..crate::resource::MAX_PROVENANCE_COMMITS {
        let current = backend
            .read_commit(&current_oid)
            .map_err(ApplyError::backend)?;
        let bytes = crate::resource::record_bytes(&current)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
        crate::resource::ensure_retained(retained, bytes)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
        let [parent] = current.parents.as_slice() else {
            return Err(ApplyError::new(
                "repo.provenance",
                5,
                format!("provenance commit {} is not single-parent", current.oid),
            ));
        };
        if parent == target {
            return Ok(());
        }
        current_oid = crate::resource::copy_text(parent)
            .map_err(|message| ApplyError::new("repo.resources", 5, message))?;
    }
    Err(ApplyError::new(
        "repo.resources",
        5,
        format!(
            "provenance parent chain does not reach {target} within {} commits",
            crate::resource::MAX_PROVENANCE_COMMITS
        ),
    ))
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
        crate::signature::SignatureDisposition::Warning => findings.push(finding(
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

fn publish_series<B: VcsBackend>(
    backend: &mut B,
    prepared: &Prepared,
    series: &Series,
    branch: &str,
    backup_ref: Option<&str>,
    run_ref: Option<&str>,
    allowed_untracked: &[PathBuf],
) -> Result<PublishedSeries, ApplyError> {
    let _publish = tracing::info_span!("publish").entered();
    assert_current(backend, branch, &prepared.original.oid, allowed_untracked)?;
    let plan_name = format!("refs/gitmonger/plans/{}", prepared.snapshot.target);
    let previous = backend.ref_value(&plan_name).map_err(ApplyError::backend)?;
    let text = canonical_plan_text(&prepared.plan)?;
    let provenance = backend
        .store_plan(
            previous.as_deref().unwrap_or(&prepared.snapshot.target),
            &text,
            &prepared.runner,
        )
        .map_err(ApplyError::backend)?;
    ensure_plan_budget(
        backend,
        prepared,
        series,
        &provenance,
        &prepared.snapshot.target,
    )?;
    let (reparent_name, reparent_provenance) = if prepared.descendants.is_empty() {
        (None, None)
    } else {
        let run_ref = run_ref.ok_or_else(|| {
            ApplyError::new(
                "repo.refs",
                5,
                "reparented publication has no reserved run slot",
            )
        })?;
        let name = reparent_ref_name(run_ref)?;
        let receipt = backend
            .store_plan(&prepared.original.oid, &text, &prepared.runner)
            .map_err(ApplyError::backend)?;
        ensure_plan_budget(backend, prepared, series, &receipt, &prepared.original.oid)?;
        (Some(name), Some(receipt))
    };
    let publication = Publication {
        branch,
        source: &prepared.original.oid,
        head: &series.head,
        backup_ref,
        run_ref,
        plan_ref: &plan_name,
        previous,
        provenance: &provenance,
        reparent_ref: reparent_name.as_deref(),
        reparent_provenance: reparent_provenance.as_deref(),
        allowed_untracked,
    };
    publish(backend, &publication, &prepared.runner)?;
    Ok(PublishedSeries {
        plan_ref: plan_name,
        reparent_ref: reparent_name,
    })
}

fn reparent_ref_name(run_ref: &str) -> Result<String, ApplyError> {
    let tail = run_ref.strip_prefix("refs/gitmonger/run/").ok_or_else(|| {
        ApplyError::new("repo.refs", 5, "reserved run ref has an invalid namespace")
    })?;
    let (branch, slot) = tail.rsplit_once('/').ok_or_else(|| {
        ApplyError::new("repo.refs", 5, "reserved run ref has no branch and slot")
    })?;
    if branch.is_empty() || slot.is_empty() {
        return Err(ApplyError::new(
            "repo.refs",
            5,
            "reserved run ref has an empty branch or slot",
        ));
    }
    Ok(format!("refs/gitmonger/reparents/{branch}/{slot}"))
}

fn cleanup_failed_run<B: VcsBackend>(
    backend: &mut B,
    branch: &str,
    source: &str,
    runner: &Signature,
    backup: String,
    run: String,
    error: &mut ApplyError,
) {
    let _cleanup = tracing::info_span!("cleanup").entered();
    let run_head = match backend.ref_value(&run) {
        Ok(Some(head)) => {
            error.run_ref = Some(run);
            Some(Some(head))
        }
        Ok(None) => Some(None),
        Err(failure) => {
            let _ = write!(error.message, "; cannot inspect run ref: {failure}");
            None
        }
    };
    // The backup is the only `undo` target. A failed publication rollback can
    // leave the branch on this run's replay; keep the backup then, or whenever
    // that cannot be ruled out. A branch moved by another writer still has the
    // source as an ancestor, so its backup is released as before.
    let retained = match backend.ref_value(branch) {
        Ok(Some(current)) if current != source => match &run_head {
            Some(Some(head)) => (head == &current).then_some("still names this run's replay"),
            Some(None) => None,
            None => Some("may name this run's replay"),
        },
        Ok(_) => None,
        Err(_) => Some("cannot be inspected"),
    };
    if let Some(reason) = retained {
        let _ = write!(
            error.message,
            "; backup {backup} retained: {branch} {reason}"
        );
        return;
    }
    if let Err(failure) = backend.edit_refs(
        &[RefEdit {
            name: backup,
            expected: Some(source.to_owned()),
            new: None,
        }],
        runner,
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
    let branch = branch.strip_prefix("refs/heads/").ok_or_else(|| {
        ApplyError::new(
            "repo.detached",
            5,
            format!("HEAD refers to `{branch}`, which is not a local branch"),
        )
    })?;
    let backup_prefix = format!("refs/gitmonger/backup/{branch}/");
    let run_prefix = format!("refs/gitmonger/run/{branch}/");
    let receipt_prefix = format!("refs/gitmonger/reparents/{branch}/");
    // Every branch shares the inventories `backups`, prune and `undo` read, so
    // the room check covers each whole prefix, not only this branch's slots.
    for prefix in [
        crate::admin::BACKUP_PREFIX,
        crate::admin::RUN_PREFIX,
        crate::admin::REPARENT_PREFIX,
    ] {
        crate::resource::ensure_gitmonger_ref_room(backend, prefix).map_err(ApplyError::backend)?;
    }
    let mut slot = u64::try_from(now)
        .map_err(|_| ApplyError::new("repo.clock", 5, "clock predates the Unix epoch"))?;
    for prefix in [&backup_prefix, &run_prefix, &receipt_prefix] {
        for reference in
            crate::resource::gitmonger_refs(backend, prefix).map_err(ApplyError::backend)?
        {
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
        let receipt = format!("{receipt_prefix}{slot}");
        if backend
            .ref_value(&run)
            .map_err(ApplyError::backend)?
            .is_none()
            && backend
                .ref_value(&receipt)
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
    backup_ref: Option<&'a str>,
    run_ref: Option<&'a str>,
    plan_ref: &'a str,
    previous: Option<String>,
    provenance: &'a str,
    reparent_ref: Option<&'a str>,
    reparent_provenance: Option<&'a str>,
}

fn publish<B: VcsBackend>(
    backend: &mut B,
    publication: &Publication<'_>,
    runner: &Signature,
) -> Result<(), ApplyError> {
    let edits = publication_edits(backend, publication)?;
    let result = match backend.edit_refs(&edits, runner) {
        Ok(()) => assert_current(
            backend,
            publication.branch,
            publication.head,
            publication.allowed_untracked,
        ),
        // Only a commit-phase error can have partially written our edits.
        // A prepare/validation failure grants no ownership of an observed
        // proposed value: an external writer may have selected it instead.
        Err(error) if error.code() != "repo.ref_commit" => {
            return Err(ApplyError::backend(error));
        }
        Err(error) => Err(ApplyError::backend(error)),
    };
    if let Err(mut error) = result {
        rollback_publication(backend, publication, runner, &mut error);
        return Err(error);
    }
    Ok(())
}

fn publication_edits<B: VcsBackend>(
    backend: &B,
    publication: &Publication<'_>,
) -> Result<Vec<RefEdit>, ApplyError> {
    let recovery_refs =
        usize::from(publication.backup_ref.is_some()) + usize::from(publication.run_ref.is_some());
    if let Some(name) = publication.backup_ref {
        validate_recovery_ref(backend, name, publication.source, "backup")?;
    }
    if let Some(name) = publication.run_ref {
        validate_recovery_ref(backend, name, publication.head, "run")?;
    }
    let mut edits = Vec::new();
    edits
        .try_reserve(if publication.reparent_ref.is_some() {
            3 + recovery_refs
        } else {
            2 + recovery_refs
        })
        .map_err(|error| ApplyError::new("repo.resources", 5, error.to_string()))?;
    edits.push(RefEdit {
        name: publication.plan_ref.to_owned(),
        expected: publication.previous.clone(),
        new: Some(publication.provenance.to_owned()),
    });
    if let (Some(name), Some(receipt)) = (publication.reparent_ref, publication.reparent_provenance)
    {
        edits.push(RefEdit {
            name: name.to_owned(),
            expected: None,
            new: Some(receipt.to_owned()),
        });
    }
    // Keep recovery refs in the same compare-and-swap transaction as the
    // branch update. These no-op updates make a concurrent deletion or
    // replacement abort before the branch can move.
    if let Some(name) = publication.backup_ref {
        edits.push(RefEdit {
            name: name.to_owned(),
            expected: Some(publication.source.to_owned()),
            new: Some(publication.source.to_owned()),
        });
    }
    if let Some(name) = publication.run_ref {
        edits.push(RefEdit {
            name: name.to_owned(),
            expected: Some(publication.head.to_owned()),
            new: Some(publication.head.to_owned()),
        });
    }
    edits.push(RefEdit {
        name: publication.branch.to_owned(),
        expected: Some(publication.source.to_owned()),
        new: Some(publication.head.to_owned()),
    });
    Ok(edits)
}

fn rollback_publication<B: VcsBackend>(
    backend: &mut B,
    publication: &Publication<'_>,
    runner: &Signature,
    error: &mut ApplyError,
) {
    let mut written_refs = Vec::new();
    if written_refs
        .try_reserve(if publication.reparent_ref.is_some() {
            3
        } else {
            2
        })
        .is_err()
    {
        let _ = write!(error.message, "; cannot reserve publication rollback state");
        return;
    }
    written_refs.push((
        publication.branch,
        publication.head,
        Some(publication.source.to_owned()),
    ));
    if let (Some(name), Some(receipt)) = (publication.reparent_ref, publication.reparent_provenance)
    {
        written_refs.push((name, receipt, None));
    }
    written_refs.push((
        publication.plan_ref,
        publication.provenance,
        publication.previous.clone(),
    ));
    for (name, written, old) in written_refs {
        let restored = match backend.ref_value(name) {
            Ok(Some(current)) if current == written => {
                match backend.edit_refs(
                    &[RefEdit {
                        name: name.to_owned(),
                        expected: Some(written.to_owned()),
                        new: old,
                    }],
                    runner,
                ) {
                    Ok(()) => true,
                    Err(cleanup) => {
                        let _ = write!(error.message, "; cannot restore {name}: {cleanup}");
                        false
                    }
                }
            }
            Ok(_) => true,
            Err(inspect) => {
                let _ = write!(error.message, "; cannot inspect {name}: {inspect}");
                false
            }
        };
        // The branch comes first. While it may still name the replay, its
        // provenance stays published so `undo` can recognize the run.
        if !restored && name == publication.branch {
            let _ = write!(error.message, "; provenance kept for undo");
            return;
        }
    }
}

fn validate_recovery_ref<B: VcsBackend>(
    backend: &B,
    name: &str,
    expected: &str,
    kind: &str,
) -> Result<(), ApplyError> {
    match backend.ref_value(name).map_err(ApplyError::backend)? {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(ApplyError::new(
            "repo.ref_prepare",
            5,
            format!("reserved {kind} ref {name} changed to {actual} before publication"),
        )),
        None => Err(ApplyError::new(
            "repo.ref_prepare",
            5,
            format!("reserved {kind} ref {name} disappeared before publication"),
        )),
    }
}

#[cfg(test)]
mod publication_tests;

#[cfg(test)]
mod review_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use gitmonger_fixtures::{GitRepository, blob_fixture};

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
    fn active_apply_slot_cannot_be_pruned() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
        let mut prune_error = None;
        let report = apply_backend(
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
            |_, _| {
                if prune_error.is_none() {
                    prune_error = Some(
                        crate::backups(repository.path(), true, 0, true)
                            .expect_err("pruning must be blocked by the active apply lock")
                            .code()
                            .to_owned(),
                    );
                }
            },
        )
        .expect("apply");
        assert!(report.applied);
        assert_eq!(prune_error.as_deref(), Some("repo.gate_lock"));
    }

    #[test]
    fn changed_backup_ref_prevents_publication() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let original = repository.head_oid().expect("original head");
        let final_unit = plan.units.len();
        let error = apply_backend(
            &mut Writer::open(repository.path(), Storage::Persistent).expect("backend"),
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
            |unit, _| {
                if unit == final_unit {
                    let backup = repository
                        .git(&[
                            "for-each-ref",
                            "--format=%(refname)",
                            "refs/gitmonger/backup/",
                        ])
                        .expect("backup ref");
                    let backup = backup.lines().next().expect("reserved backup ref");
                    repository
                        .git(&["update-ref", "-d", backup])
                        .expect("delete backup ref");
                }
            },
        )
        .expect_err("publication must require its own backup ref");
        assert_eq!(error.code(), "repo.ref_prepare");
        assert_eq!(repository.head_oid().expect("head"), original);
        assert_eq!(
            repository
                .git(&[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/gitmonger/plans/"
                ])
                .expect("plan refs"),
            ""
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
        assert_eq!(
            backend.refs("refs/gitmonger/plans/").expect("plans"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(
            backend.refs("refs/gitmonger/backup/").expect("backups"),
            [] as [gitmonger_vcs::RefValue; 0]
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
        assert_eq!(
            backend.refs("refs/gitmonger/backup/").expect("backups"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(
            backend.refs("refs/gitmonger/plans/").expect("plans"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(backend.refs("refs/gitmonger/run/").expect("runs").len(), 1);
        assert!(error.run_ref.is_some());
        assert_eq!(
            repository.git(&["status", "--porcelain"]).expect("status"),
            ""
        );
    }

    #[test]
    fn corrupt_rewritten_final_descendant_leaves_only_run_ref_and_never_moves_branch() {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("a.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("base index");
        let base = repository
            .commit_at("base", 1_700_000_000)
            .expect("base commit");
        repository
            .write_file("a.txt", b"target\n")
            .expect("target file");
        repository.add_all().expect("target index");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("target commit");
        repository
            .write_file("a.txt", b"descendant\n")
            .expect("descendant file");
        repository.add_all().expect("descendant index");
        let original = repository
            .commit_at("descendant", 1_700_000_002)
            .expect("descendant commit");
        let original_file = std::fs::read(repository.path().join("a.txt")).expect("file");
        let index = std::fs::read(repository.path().join(".git/index")).expect("index");

        let fixture = blob_fixture().expect("fixture");
        let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml)
            .expect("reference plan");
        plan.meta.base = base;
        plan.meta.target = target;
        plan.units = vec![model::Unit {
            message: "split target".to_owned(),
            body: None,
            paths: vec!["a.txt".to_owned()],
            hunks: Vec::new(),
        }];
        plan.policy.sign = Some(false);

        let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
        let base_tree = backend.tree_of(&plan.meta.base).expect("base tree");
        let split_count = plan.units.len();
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
            |number, spec| {
                if number == split_count + 1 {
                    spec.tree.clone_from(&base_tree);
                }
            },
        )
        .expect_err("rewritten descendant corruption must fail verification");

        assert_eq!(error.exit_code(), 4);
        assert_eq!(repository.head_oid().expect("head after failure"), original);
        assert_eq!(
            std::fs::read(repository.path().join("a.txt")).expect("file after failure"),
            original_file
        );
        assert_eq!(
            std::fs::read(repository.path().join(".git/index")).expect("index after failure"),
            index
        );
        assert_eq!(
            backend.refs("refs/gitmonger/backup/").expect("backups"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(
            backend.refs("refs/gitmonger/plans/").expect("plans"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(
            backend
                .refs("refs/gitmonger/reparents/")
                .expect("reparent receipts"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(backend.refs("refs/gitmonger/run/").expect("runs").len(), 1);
        assert!(error.run_ref.is_some());
        assert_eq!(
            repository.git(&["status", "--porcelain"]).expect("status"),
            ""
        );
    }

    /// Apply the reference plan after creating `count` stale run refs under
    /// `prefix` and one symbolic ref to `refs/heads/main` per `symbolic` name.
    fn apply_with_run_refs(
        prefix: &str,
        count: usize,
        symbolic: &[&str],
    ) -> (
        gitmonger_fixtures::BlobFixture,
        String,
        Result<ApplyReport, ApplyError>,
    ) {
        let fixture = blob_fixture().expect("fixture");
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let repository = fixture.fixture().repository();
        let source = repository.head_oid().expect("head");
        crate::resource::create_numbered_refs(repository, prefix, count, &source)
            .expect("stale run refs");
        for name in symbolic {
            let status = repository
                .command()
                .args(["symbolic-ref", name, "refs/heads/main"])
                .status()
                .expect("git symbolic-ref");
            assert!(status.success(), "symbolic ref {name}");
        }
        let result = apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        );
        (fixture, source, result)
    }

    #[test]
    fn slot_reservation_fills_a_prefix_up_to_the_ref_limit() {
        let limit = crate::resource::MAX_PROVENANCE_COMMITS;
        let (fixture, _, result) = apply_with_run_refs("refs/gitmonger/run/main/", limit - 1, &[]);
        let repository = fixture.fixture().repository();
        let report = result.expect("apply below the ref limit");
        assert!(report.applied);
        let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
        assert_eq!(
            backend.refs("refs/gitmonger/run/").expect("runs").len(),
            limit
        );
        crate::admin::backups(repository.path(), false, 0, false)
            .expect("the inventory stays readable at the limit");
    }

    #[test]
    fn slot_reservation_refuses_a_full_prefix_across_branches() {
        let limit = crate::resource::MAX_PROVENANCE_COMMITS;
        for (count, symbolic) in [
            (limit, &[][..]),
            (limit - 1, &["refs/gitmonger/run/other/link"][..]),
        ] {
            let (fixture, source, result) =
                apply_with_run_refs("refs/gitmonger/run/other/", count, symbolic);
            let repository = fixture.fixture().repository();
            let error = result.expect_err("apply must not push the run inventory past its limit");
            assert_eq!(error.code(), "repo.resources");
            assert_eq!(error.exit_code(), 5);
            assert!(
                error.to_string().contains(&format!(
                    "`refs/gitmonger/run/` already holds {limit} or more references"
                )),
                "{error}"
            );
            assert_eq!(repository.head_oid().expect("head after refusal"), source);
            let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
            assert_eq!(
                backend
                    .refs("refs/gitmonger/backup/")
                    .expect("backups")
                    .len(),
                0
            );
        }
    }

    #[test]
    fn slot_reservation_refuses_more_branch_refs_than_the_limit() {
        let limit = crate::resource::MAX_PROVENANCE_COMMITS;
        let (fixture, source, result) =
            apply_with_run_refs("refs/gitmonger/run/main/", limit + 1, &[]);
        let repository = fixture.fixture().repository();
        let error = result.expect_err("apply must refuse an oversized slot inventory");
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(error.exit_code(), 5);
        assert!(
            error.to_string().contains(&format!(
                "`refs/gitmonger/run/` already holds {limit} or more references"
            )),
            "{error}"
        );
        assert_eq!(repository.head_oid().expect("head after refusal"), source);
        let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
        assert_eq!(
            backend
                .refs("refs/gitmonger/backup/")
                .expect("backups")
                .len(),
            0
        );
    }
}
