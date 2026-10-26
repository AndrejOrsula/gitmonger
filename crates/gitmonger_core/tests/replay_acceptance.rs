//! replay acceptance against independent Git fixtures.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use gitmonger_core::{ApplyOptions, PlanFormat, model};

fn files(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut result = BTreeMap::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            result.extend(files(&path)?);
        } else {
            let contents = fs::read(&path)?;
            result.insert(path, contents);
        }
    }
    Ok(result)
}

#[test]
fn dry_run_hashes_the_complete_reference_series_without_repository_writes() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let mut plan =
        model::parse(fixture.reference_plan(), PlanFormat::Toml).expect("reference plan");
    plan.policy.sign = Some(false);
    let before = files(repository.path()).expect("before state");
    let report = gitmonger_core::apply::apply(repository.path(), &plan, &ApplyOptions::default())
        .expect("dry run");
    assert!(!report.applied);
    assert!(report.unsigned_preview);
    assert_eq!(report.commits.len(), 68);
    let target_tree = repository
        .git(&["rev-parse", "HEAD^{tree}"])
        .expect("Git oracle");
    assert_eq!(report.tree, target_tree.trim());
    assert_eq!(files(repository.path()).expect("after state"), before);
}

#[test]
fn reference_series_publishes_only_after_tree_identity_and_keeps_provenance() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let mut plan =
        model::parse(fixture.reference_plan(), PlanFormat::Toml).expect("reference plan");
    plan.policy.sign = Some(false);
    let target = repository.head_oid().expect("source head");
    let target_tree = repository
        .git(&["rev-parse", "HEAD^{tree}"])
        .expect("source tree");
    let report = gitmonger_core::apply::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect("apply");
    assert!(report.applied);
    assert_eq!(report.commits.len(), 68);
    assert_eq!(report.tree, target_tree.trim());
    assert_eq!(repository.head_oid().expect("result head"), report.head);
    assert_eq!(
        repository
            .git(&["rev-parse", "HEAD^{tree}"])
            .expect("Git tree"),
        target_tree
    );
    let backup = report.backup_ref.as_deref().expect("backup ref");
    assert_eq!(
        repository
            .git(&["rev-parse", backup])
            .expect("backup")
            .trim(),
        target
    );
    let provenance = format!("refs/gitmonger/plans/{target}:plan.toml");
    let stored = repository.git(&["show", &provenance]).expect("stored plan");
    assert_eq!(
        model::parse(&stored, PlanFormat::Toml).expect("stored plan parses"),
        plan
    );
    assert_eq!(
        repository.git(&["status", "--porcelain"]).expect("status"),
        ""
    );
}

#[test]
fn invalid_plan_fails_before_writing_any_repository_file() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let mut plan =
        model::parse(fixture.reference_plan(), PlanFormat::Toml).expect("reference plan");
    plan.units.pop();
    let before = files(repository.path()).expect("before state");
    let error = gitmonger_core::apply::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect_err("missing coverage");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(files(repository.path()).expect("after state"), before);
}
