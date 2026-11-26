//! Publication of a built series: the plan budget, ref edits and rollback.

use super::ApplyError;
use super::prepare::Prepared;
use super::series::Series;
use super::{prepare, series, slot};
use gitmonger_vcs::write::{RefEdit, Signature, VcsBackend};
use std::path::PathBuf;

pub(super) struct PublishedSeries {
    pub(super) plan_ref: String,
    pub(super) reparent_ref: Option<String>,
}

pub(super) fn ensure_plan_budget<B: VcsBackend>(
    backend: &B,
    prepared: &Prepared,
    series: &Series,
    plan_oid: &str,
    target: &str,
) -> Result<(), ApplyError> {
    let retained = series::retained_output_bytes(prepared, series)?;
    let mut current_oid = plan_oid.to_owned();
    for _ in 0..crate::limits::MAX_PROVENANCE_COMMITS {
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
                format!("saved-plan commit {} is not single-parent", current.oid),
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
            "saved-plan commit chain does not reach {target} within {} commits",
            crate::limits::MAX_PROVENANCE_COMMITS
        ),
    ))
}

pub(super) fn publish_series<B: VcsBackend>(
    backend: &mut B,
    prepared: &Prepared,
    series: &Series,
    branch: &str,
    backup_ref: Option<&str>,
    run_ref: Option<&str>,
    allowed_untracked: &[PathBuf],
) -> Result<PublishedSeries, ApplyError> {
    let _publish = tracing::info_span!("publish").entered();
    slot::assert_current(backend, branch, &prepared.original.oid, allowed_untracked)?;
    let plan_name = format!("refs/gitmonger/plans/{}", prepared.snapshot.target);
    let previous = backend.ref_value(&plan_name).map_err(ApplyError::backend)?;
    let text = prepare::canonical_plan_text(&prepared.plan)?;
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

pub(super) struct Publication<'a> {
    pub(super) allowed_untracked: &'a [PathBuf],
    pub(super) branch: &'a str,
    pub(super) source: &'a str,
    pub(super) head: &'a str,
    pub(super) backup_ref: Option<&'a str>,
    pub(super) run_ref: Option<&'a str>,
    pub(super) plan_ref: &'a str,
    pub(super) previous: Option<String>,
    pub(super) provenance: &'a str,
    pub(super) reparent_ref: Option<&'a str>,
    pub(super) reparent_provenance: Option<&'a str>,
}

pub(super) fn publish<B: VcsBackend>(
    backend: &mut B,
    publication: &Publication<'_>,
    runner: &Signature,
) -> Result<(), ApplyError> {
    let edits = publication_edits(backend, publication)?;
    let result = match backend.edit_refs(&edits, runner) {
        Ok(()) => slot::assert_current(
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
    use std::fmt::Write as _;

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
        // The branch comes first. While it may still name the replay, keep
        // the saved plan commit published so `undo` can recognize the run.
        if !restored && name == publication.branch {
            let _ = write!(error.message, "; saved plan commit kept for undo");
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
