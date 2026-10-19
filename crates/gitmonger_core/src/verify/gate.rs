//! Gate reruns over the verified commits.

use super::{
    BackendError, ChangedEntry, VcsBackend, VerifyError, VerifyReport, allocation_error,
    commit_changes, discover_reparent_receipt, is_regular_mode,
};

pub(super) fn run_gate<B: VcsBackend>(
    backend: &mut B,
    report: &mut VerifyReport,
    options: &crate::GateOptions,
) -> Result<(), VerifyError> {
    // The caller owns this lock for the complete checkout, execution, and
    // restoration sequence.  The session coordinator assumes it is held.
    let _lock = backend
        .acquire_operation_lock()
        .map_err(VerifyError::Backend)?;
    let state = backend.state().map_err(VerifyError::Backend)?;
    if state.dirty {
        return Err(VerifyError::Backend(BackendError::new(
            "repo.dirty",
            "gated verification requires a clean working copy",
        )));
    }
    let commits = gate_commits(backend, report)?;
    let gate_report = crate::gate::session::execute(backend, &commits, options, None);
    report.findings.extend(gate_report.findings.iter().cloned());
    report.gate = Some(gate_report);
    report.matches = report.exit_code() == 0;
    Ok(())
}

pub(super) fn gate_commits<B: VcsBackend>(
    backend: &B,
    report: &VerifyReport,
) -> Result<Vec<crate::gate::session::GateCommit>, VerifyError> {
    let base = backend
        .read_commit(&report.base)
        .map_err(VerifyError::Backend)?;
    let target = backend
        .read_commit(&report.against)
        .map_err(VerifyError::Backend)?;
    let capacity = report
        .commits
        .len()
        .checked_add(2)
        .ok_or_else(|| allocation_error("gate commit count overflow"))?;
    let mut commits = Vec::new();
    commits
        .try_reserve_exact(capacity)
        .map_err(|error| allocation_error(&format!("gate commit sequence: {error}")))?;
    let descendant_start =
        discover_reparent_receipt(backend, &target.oid, &report.head, &report.base, 0)
            .ok()
            .flatten()
            .and_then(|receipt| receipt.plan)
            .map(|plan| plan.units.len());
    commits.push(crate::gate::session::GateCommit {
        stage: crate::GateStage::Base,
        oid: base.oid,
        tree: base.tree,
        paths: Vec::new(),
    });
    commits.push(crate::gate::session::GateCommit {
        stage: crate::GateStage::Target,
        oid: target.oid,
        tree: target.tree,
        paths: Vec::new(),
    });
    for (index, verified) in report.commits.iter().enumerate() {
        let unit = index
            .checked_add(1)
            .ok_or_else(|| allocation_error("gate unit index overflow"))?;
        let record = backend
            .read_commit(&verified.oid)
            .map_err(VerifyError::Backend)?;
        let changes = commit_changes(backend, &record, 0)?;
        commits.push(crate::gate::session::GateCommit {
            stage: descendant_start.filter(|start| index >= *start).map_or(
                crate::GateStage::Unit { unit },
                |start| crate::GateStage::Descendant {
                    descendant: index.saturating_sub(start).saturating_add(1),
                },
            ),
            oid: record.oid,
            tree: record.tree,
            paths: gate_paths(&changes),
        });
    }
    Ok(commits)
}

pub(super) fn gate_paths(changes: &[ChangedEntry]) -> Vec<String> {
    changes
        .iter()
        .filter_map(|change| {
            change
                .after
                .as_ref()
                .filter(|entry| is_regular_mode(entry.mode))
                .map(|_| change.path.clone())
        })
        .collect()
}
