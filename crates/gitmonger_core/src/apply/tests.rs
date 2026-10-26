//! Apply transaction behavior tests.

use super::prepare::append_trailer;
use super::replay::apply_backend;
use super::{ApplyError, ApplyOptions, ApplyReport};
use crate::metadata::Timestamp;
use crate::model;
use gitmonger_fixtures::{BlobFixture, GitRepository, blob_fixture};
use gitmonger_vcs::RefValue;
use gitmonger_vcs::write::{CommitSpec, RefEdit, SignMode, Storage, VcsBackend, Writer};

#[test]
fn repeated_clock_reserves_distinct_slots_and_provenance_chains() {
    let fixture = blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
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
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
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
                    crate::backups(
                        repository.path(),
                        /* prune */ true,
                        0,
                        /* write */ true,
                    )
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
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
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
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
    plan.policy.sign = Some(false);
    let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
    let source = backend.read_commit("HEAD").expect("source");
    let concurrent = backend
        .commit(&CommitSpec {
            tree: source.tree,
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
        [] as [RefValue; 0]
    );
    assert_eq!(
        backend.refs("refs/gitmonger/backup/").expect("backups"),
        [] as [RefValue; 0]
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
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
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
        [] as [RefValue; 0]
    );
    assert_eq!(
        backend.refs("refs/gitmonger/plans/").expect("plans"),
        [] as [RefValue; 0]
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
    let mut plan =
        model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("reference plan");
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
        [] as [RefValue; 0]
    );
    assert_eq!(
        backend.refs("refs/gitmonger/plans/").expect("plans"),
        [] as [RefValue; 0]
    );
    assert_eq!(
        backend
            .refs("refs/gitmonger/reparents/")
            .expect("reparent receipts"),
        [] as [RefValue; 0]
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
) -> (BlobFixture, String, Result<ApplyReport, ApplyError>) {
    let fixture = blob_fixture().expect("fixture");
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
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
    let result = super::replay::apply(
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
    let limit = crate::limits::MAX_PROVENANCE_COMMITS;
    let (fixture, _, result) = apply_with_run_refs("refs/gitmonger/run/main/", limit - 1, &[]);
    let repository = fixture.fixture().repository();
    let report = result.expect("apply below the ref limit");
    assert!(report.applied);
    let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
    assert_eq!(
        backend.refs("refs/gitmonger/run/").expect("runs").len(),
        limit
    );
    crate::admin::backups(
        repository.path(),
        /* prune */ false,
        0,
        /* write */ false,
    )
    .expect("the inventory stays readable at the limit");
}

#[test]
fn slot_reservation_refuses_a_full_prefix_across_branches() {
    let limit = crate::limits::MAX_PROVENANCE_COMMITS;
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
    let limit = crate::limits::MAX_PROVENANCE_COMMITS;
    let (fixture, source, result) = apply_with_run_refs("refs/gitmonger/run/main/", limit + 1, &[]);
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
