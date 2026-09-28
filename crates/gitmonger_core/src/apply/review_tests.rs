//! Regressions for writer/verifier agreement and provenance publication.

use super::*;
use gitmonger_fixtures::{BlobFixture, blob_fixture};

fn fixture_plan(fixture: &BlobFixture) -> Plan {
    let mut plan =
        model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("fixture plan");
    plan.policy.sign = Some(false);
    plan
}

fn prepared_series() -> (BlobFixture, Writer, Prepared, Series) {
    let fixture = blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let plan = fixture_plan(&fixture);
    let mut backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
    let options = ApplyOptions::default();
    let mut prepared = prepare(&backend, repository.path(), &plan, &options).expect("prepare");
    let series = build_series(
        &mut backend,
        &mut prepared,
        &options,
        None,
        &mut || {
            Ok(Timestamp {
                seconds: 1_800_000_000,
                offset: 0,
            })
        },
        &mut |_, _| {},
    )
    .expect("memory series");
    (fixture, backend, prepared, series)
}

#[test]
fn unit_count_limit_precedes_repository_inspection_and_replay() {
    let fixture = blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let mut plan = fixture_plan(&fixture);
    let unit = plan.units.first().expect("fixture unit").clone();
    plan.units = vec![unit; crate::resource::MAX_SPLIT_COMMITS + 1];
    plan.meta.target = "missing-target".to_owned();
    let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
    let Err(error) = prepare(&backend, repository.path(), &plan, &ApplyOptions::default()) else {
        panic!("oversized plan accepted");
    };
    assert_eq!(error.code(), "plan.resources");
    assert_eq!(error.exit_code(), 2);
}

#[test]
fn unsigned_preview_does_not_require_an_actual_good_signature() {
    let fixture = blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let plan = fixture_plan(&fixture);
    let head = repository.head_oid().expect("head");
    let report = apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            require_good_signature: true,
            ..ApplyOptions::default()
        },
    )
    .expect("unsigned preview");
    assert!(report.unsigned_preview);
    assert!(!report.applied);
    assert_eq!(repository.head_oid().expect("unchanged head"), head);
}

#[test]
fn provenance_budget_requires_single_parent_ancestry_to_the_source() {
    let (_fixture, mut backend, prepared, series) = prepared_series();
    let valid = backend
        .store_plan(&prepared.snapshot.target, "plan", &prepared.runner)
        .expect("valid plan record");
    let template = backend.read_commit(&valid).expect("plan record");
    for parents in [
        Vec::new(),
        vec![
            prepared.snapshot.target.clone(),
            prepared.snapshot.base.clone(),
        ],
        vec![prepared.snapshot.base.clone()],
    ] {
        let malformed = backend
            .commit(&CommitSpec {
                tree: template.tree.clone(),
                parents,
                author: template.author.clone(),
                committer: template.committer.clone(),
                message: template.message.clone(),
                extra_headers: Vec::new(),
                sign: SignMode::Off,
            })
            .expect("malformed provenance record");
        let error = ensure_plan_budget(
            &backend,
            &prepared,
            &series,
            &malformed,
            &prepared.snapshot.target,
        )
        .expect_err("malformed ancestry must fail");
        assert_eq!(error.code(), "repo.provenance");
    }
}

#[test]
fn provenance_depth_accepts_the_boundary_and_rejects_exhaustion() {
    let (_fixture, mut backend, prepared, series) = prepared_series();
    let mut current = prepared.snapshot.target.clone();
    for _ in 0..crate::resource::MAX_PROVENANCE_COMMITS {
        current = backend
            .store_plan(&current, "plan", &prepared.runner)
            .expect("bounded provenance chain");
    }
    ensure_plan_budget(
        &backend,
        &prepared,
        &series,
        &current,
        &prepared.snapshot.target,
    )
    .expect("exact provenance bound");
    current = backend
        .store_plan(&current, "plan", &prepared.runner)
        .expect("extra node");
    let error = ensure_plan_budget(
        &backend,
        &prepared,
        &series,
        &current,
        &prepared.snapshot.target,
    )
    .expect_err("exhausted ancestry must fail");
    assert_eq!(error.code(), "repo.resources");
}

#[test]
fn malformed_existing_provenance_prevents_branch_publication() {
    let fixture = blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let plan = fixture_plan(&fixture);
    let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
    let runner = backend.runner().expect("runner");
    let source = backend.read_commit(&plan.meta.target).expect("source");
    let stored = backend
        .store_plan(&source.oid, "plan", &runner)
        .expect("plan record");
    let tree = backend.tree_of(&stored).expect("plan tree");
    let malformed = backend
        .commit(&CommitSpec {
            tree,
            parents: vec![
                source.oid.clone(),
                source.parents.first().expect("source parent").clone(),
            ],
            author: runner.clone(),
            committer: runner.clone(),
            message: "malformed provenance\n".to_owned(),
            extra_headers: Vec::new(),
            sign: SignMode::Off,
        })
        .expect("malformed prior provenance");
    let plan_ref = format!("refs/gitmonger/plans/{}", source.oid);
    backend
        .edit_refs(
            &[RefEdit {
                name: plan_ref.clone(),
                expected: None,
                new: Some(malformed.clone()),
            }],
            &runner,
        )
        .expect("install malformed fixture ref");
    drop(backend);
    let error = apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect_err("publication must reject malformed ancestry");
    assert_eq!(error.code(), "repo.provenance");
    assert_eq!(repository.head_oid().expect("unchanged branch"), source.oid);
    let backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
    assert_eq!(
        backend.ref_value(&plan_ref).expect("prior provenance"),
        Some(malformed)
    );
    assert!(
        backend
            .refs("refs/gitmonger/backup/")
            .expect("backups")
            .is_empty()
    );
    assert!(
        repository
            .git(&["status", "--porcelain"])
            .expect("clean status")
            .is_empty()
    );
}
