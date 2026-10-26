//! Apply entry point and transaction orchestration.

use std::path::Path;

use super::{prepare, publish, series, slot};

use gitmonger_vcs::write::{CommitSpec, Storage, VcsBackend, Writer};

use super::{ApplyError, ApplyOptions, ApplyReport};
use crate::Plan;
use crate::metadata::Timestamp;

/// Replay a plan and verify its final tree before publishing any branch change.
///
/// The default hashes an unsigned series in memory. Persistent replay is
/// explicitly requested through [`ApplyOptions::write`].
///
/// # Errors
///
/// Returns an [`ApplyError`] for invalid plans or repository state, timestamp
/// failures, signing errors, tree mismatches, or failed reference publication
/// or cleanup. Validation errors include their findings.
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
    // The stable coordination guard is a persistent repository file. On a
    // fresh repository, reject invalid requests before the first operation
    // creates it. This is only a hint-based preflight: every successful write
    // still acquires the lock and prepares again in `apply_backend`.
    if options.write && backend.operation_lock_files_absent() {
        prepare::prepare(&backend, repository, plan, options)?;
    }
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

pub(super) fn apply_backend<B: VcsBackend>(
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
    let mut prepared = prepare::prepare(backend, repository, plan, options)?;
    let branch = prepared
        .snapshot
        .branch
        .as_deref()
        .ok_or_else(|| ApplyError::new("repo.detached", 5, "HEAD is detached"))?
        .to_owned();
    let slots = if options.write {
        let now = clock().map_err(|error| ApplyError::new("plan.timestamp", 2, error))?;
        Some(slot::reserve_slot(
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
        let series = series::build_series(
            backend,
            &mut prepared,
            options,
            slots.as_ref().map(|refs| refs.run.as_str()),
            clock,
            &mut before_commit,
        )?;
        series::ensure_verifier_budget(&prepared, &series)?;
        let gate = series::run_gate(backend, &mut prepared, &series, options)?;
        let allowed_untracked = gate
            .as_ref()
            .map_or(&[][..], |report| report.untracked.as_slice());
        let plan_ref = if options.write {
            match publish::publish_series(
                backend,
                &prepared,
                &series,
                &branch,
                slots.as_ref().map(|refs| refs.backup.as_str()),
                slots.as_ref().map(|refs| refs.run.as_str()),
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
            backup_ref: slots.as_ref().map(|refs| refs.backup.clone()),
            run_ref: slots.as_ref().map(|refs| refs.run.clone()),
            plan_ref: publication.as_ref().map(|value| value.plan_ref.clone()),
            reparent_ref: publication.and_then(|value| value.reparent_ref),
        }),
        Err(mut error) => {
            if let Some(refs) = slots {
                slot::cleanup_failed_run(
                    backend,
                    &branch,
                    &prepared.original.oid,
                    &prepared.runner,
                    refs.backup,
                    refs.run,
                    &mut error,
                );
            }
            Err(error)
        }
    }
}
