//! Apply preparation: split counts, descendants, publication checks, dates
//! and trailers.

use super::{
    ApplyError, ApplyOptions, ApplyTrailer, CheckReport, Finding, MAX_DESCENDANT_COMMITS,
    MAX_DESCENDANT_IDENTITY_BYTES, MAX_DESCENDANT_MESSAGE_BYTES,
    MAX_DESCENDANT_MESSAGE_TOTAL_BYTES, MAX_PROVENANCE_PLAN_BYTES, MAX_SCHEDULE_FILE_BYTES, Path,
    Plan, PreparedDates, Read, Severity, SignMode, Signature, Timestamp, VcsBackend,
    check_with_catalog, model,
};

pub(super) struct Prepared {
    pub(super) plan: Plan,
    pub(super) checked: CheckReport,
    pub(super) snapshot: gitmonger_vcs::Snapshot,
    pub(super) base: gitmonger_vcs::write::CommitRecord,
    pub(super) source: gitmonger_vcs::write::CommitRecord,
    pub(super) original: gitmonger_vcs::write::CommitRecord,
    pub(super) descendants: Vec<gitmonger_vcs::write::CommitRecord>,
    pub(super) author: Signature,
    pub(super) runner: Signature,
    pub(super) dates: PreparedDates,
    pub(super) sign: SignMode,
    pub(super) catalog: crate::hunks::Catalog,
}

fn check_split_count(count: usize) -> Result<(), ApplyError> {
    if count > crate::limits::MAX_SPLIT_COMMITS {
        return Err(ApplyError::new(
            "plan.resources",
            2,
            format!(
                "plan exceeds {} split units",
                crate::limits::MAX_SPLIT_COMMITS
            ),
        ));
    }
    Ok(())
}

pub(super) fn prepare<B: VcsBackend>(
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
    if ids.is_empty() || ids.len() > MAX_DESCENDANT_COMMITS || ids.last() != Some(&original.oid) {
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
        if record.message.len() > MAX_DESCENDANT_MESSAGE_BYTES {
            return Err(ApplyError::new(
                "repo.resources",
                5,
                format!("descendant {oid} message exceeds {MAX_DESCENDANT_MESSAGE_BYTES} bytes"),
            ));
        }
        total_message_bytes = total_message_bytes
            .checked_add(record.message.len())
            .ok_or_else(|| {
                ApplyError::new("repo.resources", 5, "descendant message size overflow")
            })?;
        if total_message_bytes > MAX_DESCENDANT_MESSAGE_TOTAL_BYTES {
            return Err(ApplyError::new(
                "repo.resources",
                5,
                format!("descendant messages exceed {MAX_DESCENDANT_MESSAGE_TOTAL_BYTES} bytes"),
            ));
        }
        if record.author.name.len() > MAX_DESCENDANT_IDENTITY_BYTES
            || record.author.email.len() > MAX_DESCENDANT_IDENTITY_BYTES
            || record.committer.name.len() > MAX_DESCENDANT_IDENTITY_BYTES
            || record.committer.email.len() > MAX_DESCENDANT_IDENTITY_BYTES
        {
            return Err(ApplyError::new(
                "repo.resources",
                5,
                format!("descendant {oid} identity exceeds {MAX_DESCENDANT_IDENTITY_BYTES} bytes"),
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

pub(super) fn canonical_plan_text(plan: &Plan) -> Result<String, ApplyError> {
    let text = model::to_toml(plan)
        .map_err(|error| ApplyError::new("plan.schema", 2, error.to_string()))?;
    if text.len() > MAX_PROVENANCE_PLAN_BYTES {
        return Err(ApplyError::new(
            "repo.resources",
            5,
            format!(
                "canonical plan provenance has {} bytes; limit is {MAX_PROVENANCE_PLAN_BYTES} bytes",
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
        let remaining = MAX_SCHEDULE_FILE_BYTES + 1 - bytes.len();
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
        if bytes.len() > MAX_SCHEDULE_FILE_BYTES {
            return Err(format!(
                "schedule {} exceeds {MAX_SCHEDULE_FILE_BYTES}-byte limit",
                path.display()
            ));
        }
    }

    String::from_utf8(bytes)
        .map_err(|error| format!("cannot read schedule {}: {error}", path.display()))
}

pub(super) fn append_trailer(body: &mut Option<String>, name: &str, value: &str) {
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

pub(super) fn message(subject: &str, body: Option<&str>) -> Result<String, ApplyError> {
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

pub(super) fn finding(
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
