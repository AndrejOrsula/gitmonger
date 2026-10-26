//! Apply preparation: split counts, descendants, publication checks, dates
//! and trailers.

use super::{ApplyError, ApplyOptions, ApplyTrailer};
use crate::limits::{
    MAX_DESCENDANT_COMMITS, MAX_DESCENDANT_IDENTITY_BYTES, MAX_DESCENDANT_MESSAGE_BYTES,
    MAX_DESCENDANT_MESSAGE_TOTAL_BYTES, MAX_PROVENANCE_PLAN_BYTES, MAX_SCHEDULE_FILE_BYTES,
};
use crate::metadata::{PreparedDates, Timestamp};
use crate::{CheckReport, Finding, Plan, Severity, model};
use gitmonger_vcs::write::{SignMode, Signature, VcsBackend};
use std::path::Path;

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
        .as_deref()
        .ok_or_else(|| ApplyError::new("repo.unborn", 5, "current branch has no HEAD commit"))?;
    let original = backend
        .read_commit(original_oid)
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
    let mut checked = crate::check::check_with_catalog(&effective, &snapshot, &catalog);
    if !checked.ok() {
        return Err(ApplyError::invalid(checked));
    }
    let descendants = validate_descendants(backend, &snapshot, &original)?;
    let author = match crate::range::resolve_author(&snapshot, &effective.policy)
        .map_err(|error| ApplyError::new(error.code(), 2, error.message()))?
    {
        Some(author) => author.into_owned(),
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
    canonical_plan_text_with_limit(plan, MAX_PROVENANCE_PLAN_BYTES, model::to_toml)
}

fn canonical_plan_text_with_limit(
    plan: &Plan,
    limit: usize,
    serialize: impl FnOnce(&Plan) -> Result<String, model::ParseError>,
) -> Result<String, ApplyError> {
    // `toml::to_string` has no bounded writer. Reject only when bytes that
    // must appear in canonical TOML already exceed the cap. The counter is a
    // lower bound: string contents and their delimiters, collection brackets,
    // array-table headers, and hunk inline-table braces are all emitted. Any
    // escaping, keys, separators, indentation, and scalar values only add bytes.
    let minimum = minimum_canonical_plan_bytes(plan).ok_or_else(|| {
        plan_provenance_size_error(limit, "minimum canonical plan size overflows usize")
    })?;
    if minimum > limit {
        // The model serializer validates the typed plan before producing
        // output. Preserve that schema-error precedence for invalid plans.
        model::validate_plan(plan).map_err(|message| {
            ApplyError::new(
                "plan.schema",
                2,
                model::ParseError::Schema {
                    format: model::PlanFormat::Toml,
                    message,
                }
                .to_string(),
            )
        })?;
        return Err(plan_provenance_size_error(
            limit,
            &format!("minimum canonical plan size is at least {minimum} bytes"),
        ));
    }

    // Keep the model serializer's validation and error precedence. Invalid
    // typed plans fail validation before TOML serialization in this call.
    let text =
        serialize(plan).map_err(|error| ApplyError::new("plan.schema", 2, error.to_string()))?;
    if text.len() > limit {
        return Err(plan_provenance_size_error(
            limit,
            &format!("canonical plan provenance has {} bytes", text.len()),
        ));
    }
    Ok(text)
}

fn plan_provenance_size_error(limit: usize, detail: &str) -> ApplyError {
    ApplyError::new(
        "repo.resources",
        5,
        format!("{detail}; limit is {limit} bytes"),
    )
}

fn minimum_canonical_plan_bytes(plan: &Plan) -> Option<usize> {
    let Plan {
        meta,
        policy,
        units,
    } = plan;
    let mut size = 0usize;
    minimum_meta_bytes(meta, &mut size)?;
    minimum_policy_bytes(policy, &mut size)?;
    for unit in units {
        minimum_unit_bytes(unit, &mut size)?;
    }
    Some(size)
}

fn minimum_meta_bytes(meta: &model::Meta, size: &mut usize) -> Option<()> {
    let model::Meta {
        target,
        base,
        timestamps,
        schedule,
    } = meta;

    // The table headers are fixed syntax emitted for these nonempty structs.
    add_minimum_bytes(size, "[meta]".len())?;
    add_minimum_string(size, target)?;
    add_minimum_string(size, base)?;
    add_minimum_string(
        size,
        match timestamps {
            model::Timestamps::Preserve => "preserve",
            model::Timestamps::Now => "now",
            model::Timestamps::Schedule => "schedule",
        },
    )?;
    if let Some(schedule) = schedule {
        add_minimum_string(size, schedule)?;
    }
    Some(())
}

fn minimum_policy_bytes(policy: &model::Policy, size: &mut usize) -> Option<()> {
    let model::Policy {
        sign,
        signer,
        signoff,
        style,
        body_wrap,
        subject_max,
        require_trailers,
        deny_trailers,
        couples,
        gate,
        author,
    } = policy;

    add_minimum_bytes(size, "[policy]".len())?;
    if let Some(sign) = sign {
        add_minimum_bytes(size, if *sign { "true".len() } else { "false".len() })?;
    }
    add_minimum_string(
        size,
        match signer {
            model::Signer::Gix => "gix",
            model::Signer::Git => "git",
        },
    )?;
    add_minimum_bytes(
        size,
        if *signoff {
            "true".len()
        } else {
            "false".len()
        },
    )?;
    add_minimum_string(
        size,
        match style {
            model::MessageStyle::None => "none",
            model::MessageStyle::Conventional => "conventional",
            model::MessageStyle::Imperative => "imperative",
        },
    )?;
    let _ = (body_wrap, subject_max); // Their canonical integer forms each occupy at least one byte.
    add_minimum_bytes(size, 2)?; // The two integer fields, each at least one byte.
    add_minimum_string_array(size, require_trailers)?;
    add_minimum_string_array(size, deny_trailers)?;
    add_minimum_bytes(size, 2)?; // The outer `couples` array, including when empty.
    for couple in couples {
        add_minimum_bytes(size, 2)?; // Each nested array, including an empty one.
        for path in couple {
            add_minimum_string(size, path)?;
        }
    }
    add_minimum_string_array(size, gate)?;
    if let Some(author) = author {
        add_minimum_string(size, author)?;
    }
    Some(())
}

fn minimum_unit_bytes(unit: &model::Unit, size: &mut usize) -> Option<()> {
    let model::Unit {
        message,
        body,
        paths,
        hunks,
    } = unit;
    add_minimum_bytes(size, "[[unit]]".len())?;
    add_minimum_string(size, message)?;
    if let Some(body) = body {
        add_minimum_string(size, body)?;
    }
    add_minimum_string_array(size, paths)?;
    add_minimum_bytes(size, 2)?; // The hunk array, including when empty.
    for hunk in hunks {
        minimum_hunk_bytes(hunk, size)?;
    }
    Some(())
}

fn minimum_hunk_bytes(hunk: &model::Hunk, size: &mut usize) -> Option<()> {
    let model::Hunk {
        path,
        index,
        fingerprint,
        lines,
    } = hunk;
    add_minimum_bytes(size, 2)?; // The custom Hunk serializer emits `{ ... }`.
    add_minimum_string(size, path)?;
    if let Some(lines) = lines {
        add_minimum_string(size, lines)?;
    } else {
        let _ = index; // Canonical positive integer indices occupy at least one byte.
        add_minimum_bytes(size, 1)?;
        add_minimum_string(size, fingerprint)?;
    }
    Some(())
}

fn add_minimum_bytes(size: &mut usize, bytes: usize) -> Option<()> {
    *size = size.checked_add(bytes)?;
    Some(())
}

fn add_minimum_string(size: &mut usize, value: &str) -> Option<()> {
    add_minimum_bytes(size, value.len().checked_add(2)?)
}

fn add_minimum_string_array(size: &mut usize, values: &[String]) -> Option<()> {
    add_minimum_bytes(size, 2)?; // `[]`, including for an empty collection.
    for value in values {
        add_minimum_string(size, value)?;
    }
    Some(())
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
    use std::io::Read;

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

#[cfg(test)]
mod provenance_bound_tests {
    use std::cell::Cell;

    use super::{canonical_plan_text_with_limit, minimum_canonical_plan_bytes};
    use crate::model::{Hunk, MessageStyle, Meta, Plan, Policy, Signer, Timestamps, Unit};

    fn representative_plan() -> Plan {
        Plan {
            meta: Meta {
                target: "target\nwith escape".into(),
                base: "base".into(),
                timestamps: Timestamps::Schedule,
                schedule: Some("dates.txt".into()),
            },
            policy: Policy {
                sign: Some(false),
                signer: Signer::Git,
                signoff: true,
                style: MessageStyle::Conventional,
                body_wrap: 72,
                subject_max: 90,
                require_trailers: vec!["Reviewed-by".into()],
                deny_trailers: Vec::new(),
                couples: vec![Vec::new(), vec!["src/a.rs".into()]],
                gate: vec!["cargo".into(), "test".into()],
                author: Some("A <a@example.invalid>".into()),
            },
            units: vec![Unit {
                message: "fix: parser".into(),
                body: Some("body\u{1}".into()),
                paths: vec![String::new(), "src/a.rs".into()],
                hunks: vec![
                    Hunk {
                        path: "src/a.rs".into(),
                        index: 1,
                        fingerprint: "deadbeef".into(),
                        lines: None,
                    },
                    Hunk {
                        path: "src/b.rs".into(),
                        index: 0,
                        fingerprint: String::new(),
                        lines: Some("12-14".into()),
                    },
                ],
            }],
        }
    }

    #[test]
    fn lower_bound_covers_emitted_plan_fields_and_collections() {
        let plan = representative_plan();
        let text = crate::model::to_toml(&plan).expect("representative plan serializes");
        let minimum = minimum_canonical_plan_bytes(&plan).expect("minimum size does not overflow");
        assert!(
            minimum <= text.len(),
            "minimum {minimum}, actual {}",
            text.len()
        );
        assert_eq!(
            canonical_plan_text_with_limit(&plan, text.len(), crate::model::to_toml)
                .expect("output exactly at limit is accepted"),
            text
        );
    }

    #[test]
    fn oversized_lower_bound_skips_serializer() {
        let mut plan = representative_plan();
        let baseline = crate::model::to_toml(&plan).expect("baseline plan serializes");
        let limit = baseline.len();
        assert!(
            minimum_canonical_plan_bytes(&plan).expect("baseline minimum") <= limit,
            "unchanged baseline must fit the chosen limit"
        );
        assert_eq!(
            canonical_plan_text_with_limit(&plan, limit, crate::model::to_toml)
                .expect("unchanged baseline fits"),
            baseline
        );

        plan.meta.target.push_str(&"x".repeat(limit));
        assert!(
            minimum_canonical_plan_bytes(&plan).expect("grown minimum") > limit,
            "added payload must exceed the chosen limit by its lower bound"
        );
        let called = Cell::new(false);
        let error = canonical_plan_text_with_limit(&plan, limit, |plan| {
            called.set(true);
            crate::model::to_toml(plan)
        })
        .expect_err("oversized lower bound is rejected");
        assert_eq!(error.code(), "repo.resources");
        assert!(
            !called.get(),
            "serializer must not run for a known oversized plan"
        );
    }

    #[test]
    fn escape_expansion_still_uses_exact_serialized_limit() {
        let plan = representative_plan();
        let minimum = minimum_canonical_plan_bytes(&plan).expect("minimum size");
        let exact = crate::model::to_toml(&plan).expect("plan serializes");
        assert!(
            exact.len() > minimum,
            "fixed TOML syntax must exceed the lower bound"
        );
        let called = Cell::new(false);
        let error = canonical_plan_text_with_limit(&plan, minimum, |plan| {
            called.set(true);
            crate::model::to_toml(plan)
        })
        .expect_err("exact serialized output exceeds lower-bound limit");
        assert_eq!(error.code(), "repo.resources");
        assert!(
            called.get(),
            "serializer must run when only escaping/fixed syntax exceeds limit"
        );
        assert!(
            error
                .to_string()
                .contains(&format!("{} bytes", exact.len()))
        );
    }

    #[test]
    fn schema_error_precedes_size_error_for_invalid_oversized_plan() {
        let mut plan = representative_plan();
        plan.units[0].hunks[0].fingerprint = "invalid".into();
        let expected = crate::model::to_toml(&plan)
            .expect_err("invalid fingerprint is a schema error")
            .to_string();
        let error = canonical_plan_text_with_limit(&plan, 64, crate::model::to_toml)
            .expect_err("invalid plan remains a schema error");
        assert_eq!(error.code(), "plan.schema");
        assert_eq!(error.to_string(), expected);
    }
}
