//! Review hardening regressions for persistent administrative transactions.
#![forbid(unsafe_code)]

use std::error::Error as StdError;

use gitmonger_core::{ApplyOptions, PlanFormat, model};
use gitmonger_vcs::write::{CommitSpec, RefEdit, SignMode, Storage, VcsBackend, Writer};

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;
const PROVENANCE_LIMIT: usize = 64 * 1024 * 1024;

#[test]
fn persistent_operations_acquire_the_lock_before_snapshots() -> Result {
    let fixture = gitmonger_fixtures::blob_fixture()?;
    let repository = fixture.fixture().repository();
    let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
    plan.policy.sign = Some(false);
    plan.meta.target = "missing-target".to_owned();

    let writer = Writer::open(repository.path(), Storage::Persistent)?;
    let lock = writer.acquire_operation_lock()?;

    let apply_error = gitmonger_core::apply::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .err()
    .ok_or("persistent apply unexpectedly succeeded")?;
    if apply_error.code() != "repo.gate_lock" {
        return Err(format!("apply used code {}", apply_error.code()).into());
    }

    let prune_error = gitmonger_core::admin::backups(
        repository.path(),
        /* prune */ true,
        0,
        /* write */ true,
    )
    .err()
    .ok_or("prune unexpectedly succeeded while the lock was held")?;
    if prune_error.code() != "repo.gate_lock" {
        return Err(format!("prune used code {}", prune_error.code()).into());
    }

    let undo_error = gitmonger_core::admin::undo(repository.path(), true)
        .err()
        .ok_or("undo unexpectedly succeeded while the lock was held")?;
    if undo_error.code() != "repo.gate_lock" {
        return Err(format!("undo used code {}", undo_error.code()).into());
    }

    drop(lock);
    Ok(())
}

#[test]
fn undo_rejects_merge_shaped_normal_provenance() -> Result {
    let fixture = gitmonger_fixtures::blob_fixture()?;
    let repository = fixture.fixture().repository();
    let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
    plan.policy.sign = Some(false);
    let applied = gitmonger_core::apply::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )?;
    let plan_ref = applied.plan_ref.ok_or("missing plan provenance")?;

    let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
    let previous = writer
        .ref_value(&plan_ref)?
        .ok_or("missing stored plan commit")?;
    let template = writer.read_commit(&previous)?;
    let merge = writer.commit(&CommitSpec {
        tree: template.tree,
        parents: vec![applied.source, applied.head.clone()],
        author: template.author,
        committer: template.committer,
        message: template.message,
        extra_headers: template.extra_headers,
        sign: SignMode::Off,
    })?;
    let runner = writer.runner()?;
    writer.edit_refs(
        &[RefEdit {
            name: plan_ref,
            expected: Some(previous),
            new: Some(merge),
        }],
        &runner,
    )?;
    drop(writer);

    let undo_error = gitmonger_core::admin::undo(repository.path(), true)
        .err()
        .ok_or("undo unexpectedly accepted merge-shaped provenance")?;
    if undo_error.code() != "repo.undo_no_completed_backup" {
        return Err(format!("merge provenance used code {}", undo_error.code()).into());
    }
    if repository.head_oid()? != applied.head {
        return Err("merge provenance changed the branch".into());
    }
    Ok(())
}

#[test]
fn oversized_provenance_is_rejected_before_backup_reservation() -> Result {
    let fixture = gitmonger_fixtures::blob_fixture()?;
    let repository = fixture.fixture().repository();
    let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
    plan.policy.sign = Some(false);
    plan.units
        .first_mut()
        .ok_or("fixture plan has no units")?
        .body = Some("x".repeat(PROVENANCE_LIMIT));

    let error = gitmonger_core::apply::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .err()
    .ok_or("oversized provenance unexpectedly applied")?;
    if error.code() != "repo.resources" {
        return Err(format!("oversized provenance used code {}", error.code()).into());
    }
    let writer = Writer::open(repository.path(), Storage::Persistent)?;
    if !writer.refs("refs/gitmonger/backup/")?.is_empty()
        || !writer.refs("refs/gitmonger/run/")?.is_empty()
    {
        return Err("oversized provenance reserved administrative refs".into());
    }
    Ok(())
}
