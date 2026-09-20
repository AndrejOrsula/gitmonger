//! Resource regressions for guarded reparent undo.
#![forbid(unsafe_code)]

use gitmonger_core::model::{self, Plan, Timestamps, Unit};
use gitmonger_core::{ApplyOptions, apply, undo};
use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{CommitSpec, RefEdit, SignMode, Storage, VcsBackend, Writer};

fn repository_state(
    repository: &GitRepository,
) -> Result<(String, String, String), Box<dyn std::error::Error>> {
    Ok((
        repository.git(&["for-each-ref", "--format=%(refname) %(objectname)"])?,
        repository.git(&["write-tree"])?,
        repository.git(&["status", "--porcelain"])?,
    ))
}

fn raw_commit(
    repository: &GitRepository,
    tree: &str,
    parent: &str,
    header_value: &str,
    timestamp: i64,
) -> Result<String, Box<dyn std::error::Error>> {
    let identity = "Fixture Author <fixture@example.invalid>";
    let payload = format!(
        "tree {tree}\nparent {parent}\nauthor {identity} {timestamp} +0000\ncommitter {identity} {timestamp} +0000\nx-review {header_value}\n\nreview\n"
    );
    let path = repository.path().join("raw-commit");
    std::fs::write(&path, payload)?;
    let oid = repository.git(&["hash-object", "-t", "commit", "-w", "raw-commit"])?;
    std::fs::remove_file(path)?;
    let oid = oid.trim().to_owned();
    repository.git(&["update-ref", "HEAD", &oid])?;
    Ok(oid)
}

#[test]
fn undo_accepts_near_limit_large_header_reparent_series() -> Result<(), Box<dyn std::error::Error>>
{
    let repository = GitRepository::new()?;
    repository.write_file("a.txt", b"base\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("a.txt", b"target\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    let target_tree = repository.tree_oid(&target)?;
    let header_value = "x".repeat(14 * 1024 * 1024);
    let first = raw_commit(
        &repository,
        &target_tree,
        &target,
        &header_value,
        1_700_000_002,
    )?;
    let original_head = raw_commit(
        &repository,
        &target_tree,
        &first,
        &header_value,
        1_700_000_003,
    )?;

    let plan = Plan {
        meta: model::Meta {
            target: target.clone(),
            base,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            ..model::Policy::default()
        },
        units: vec![Unit {
            message: "split target".to_owned(),
            body: None,
            paths: vec!["a.txt".to_owned()],
            hunks: Vec::new(),
        }],
    };
    let applied = apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )?;
    if applied.original_head != original_head {
        return Err("apply changed the recorded original head".into());
    }

    let undone = undo(repository.path(), true)?;
    if !undone.applied || undone.to != original_head || repository.head_oid()? != original_head {
        return Err("undo did not restore the original head".into());
    }
    Ok(())
}

#[test]
fn undo_rejects_oversized_receipt_before_branch_move() -> Result<(), Box<dyn std::error::Error>> {
    let repository = GitRepository::new()?;
    repository.write_file("a.txt", b"base\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("a.txt", b"target\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    let target_tree = repository.tree_oid(&target)?;
    let original_head = raw_commit(&repository, &target_tree, &target, "small", 1_700_000_002)?;
    let plan = Plan {
        meta: model::Meta {
            target,
            base,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            ..model::Policy::default()
        },
        units: vec![Unit {
            message: "split target".to_owned(),
            body: None,
            paths: vec!["a.txt".to_owned()],
            hunks: Vec::new(),
        }],
    };
    let applied = apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )?;
    if applied.original_head != original_head {
        return Err("apply changed the recorded original head".into());
    }
    let receipt_ref = applied.reparent_ref.ok_or("missing reparent receipt")?;
    let backup_ref = applied.backup_ref.ok_or("missing backup ref")?;
    let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
    let old_receipt_oid = writer
        .ref_value(&receipt_ref)?
        .ok_or("missing receipt object")?;
    let backup_oid = writer
        .ref_value(&backup_ref)?
        .ok_or("missing backup object")?;
    let old_receipt = writer.read_commit(&old_receipt_oid)?;
    let oversized = writer.commit(&CommitSpec {
        tree: old_receipt.tree,
        parents: vec![backup_oid],
        author: old_receipt.author,
        committer: old_receipt.committer,
        message: old_receipt.message,
        extra_headers: vec![("x-review".to_owned(), vec![b'x'; 16 * 1024 * 1024])],
        sign: SignMode::Off,
    })?;
    let runner = writer.runner()?;
    writer.edit_refs(
        &[RefEdit {
            name: receipt_ref,
            expected: Some(old_receipt_oid),
            new: Some(oversized),
        }],
        &runner,
    )?;
    let before = repository_state(&repository)?;

    let Err(error) = undo(repository.path(), true) else {
        return Err("oversized receipt unexpectedly succeeded".into());
    };
    if error.code() != "repo.undo_no_completed_backup" || repository_state(&repository)? != before {
        return Err("oversized receipt changed the branch".into());
    }
    Ok(())
}

#[test]
fn undo_rejects_oversized_run_record_before_branch_move() -> Result<(), Box<dyn std::error::Error>>
{
    let repository = GitRepository::new()?;
    repository.write_file("a.txt", b"base\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("a.txt", b"target\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    let target_tree = repository.tree_oid(&target)?;
    let original_head = raw_commit(&repository, &target_tree, &target, "small", 1_700_000_002)?;
    let plan = Plan {
        meta: model::Meta {
            target,
            base,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            ..model::Policy::default()
        },
        units: vec![Unit {
            message: "split target".to_owned(),
            body: None,
            paths: vec!["a.txt".to_owned()],
            hunks: Vec::new(),
        }],
    };
    let applied = apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )?;
    if applied.original_head != original_head {
        return Err("apply changed the recorded original head".into());
    }
    let run_ref = applied.run_ref.ok_or("missing run ref")?;
    let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
    let old_run_oid = writer.ref_value(&run_ref)?.ok_or("missing run object")?;
    let old_run = writer.read_commit(&old_run_oid)?;
    let malicious = writer.commit(&CommitSpec {
        tree: old_run.tree,
        parents: vec![applied.split_head],
        author: old_run.author,
        committer: old_run.committer,
        message: old_run.message,
        extra_headers: vec![("x-review".to_owned(), vec![b'x'; 16 * 1024 * 1024])],
        sign: SignMode::Off,
    })?;
    let branch = writer.state()?.branch.ok_or("missing branch")?;
    let runner = writer.runner()?;
    writer.edit_refs(
        &[
            RefEdit {
                name: run_ref,
                expected: Some(old_run_oid.clone()),
                new: Some(malicious.clone()),
            },
            RefEdit {
                name: branch,
                expected: Some(old_run_oid),
                new: Some(malicious.clone()),
            },
        ],
        &runner,
    )?;
    let before = repository_state(&repository)?;

    let Err(error) = undo(repository.path(), true) else {
        return Err("oversized run unexpectedly succeeded".into());
    };
    if error.code() != "repo.undo_no_completed_backup" || repository_state(&repository)? != before {
        return Err("oversized run changed the branch".into());
    }
    Ok(())
}
