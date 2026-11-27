//! command dispatch at the process boundary.
#![forbid(unsafe_code)]

#[path = "support/runner.rs"]
mod runner;
use runner::cli;

use serde_json::Value;

fn write_unsigned_plan(
    path: &std::path::Path,
    source: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut plan = gitmonger::model::parse(source, gitmonger::PlanFormat::Toml)?;
    plan.policy.sign = Some(false);
    std::fs::write(path, gitmonger::model::to_toml(&plan)?)?;
    Ok(())
}

#[test]
fn apply_dry_run_reports_series_without_writing_refs() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let before = repository.head_oid().expect("source head");
    let plan = tempfile::NamedTempFile::with_suffix(".toml").expect("plan file");
    write_unsigned_plan(plan.path(), fixture.reference_plan())
        .expect("write unsigned fixture plan");
    let plan_path = plan.path().to_str().expect("UTF-8 plan path");

    let output = cli(repository.path(), &["apply", plan_path, "--format", "json"])
        .expect("apply subprocess");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).expect("apply envelope");
    assert_eq!(report["schema"], "gitmonger.result.v1");
    assert_eq!(report["command"], "apply");
    assert_eq!(report["ok"], true);
    assert_eq!(report["applied"], false);
    assert_eq!(report["unsigned_preview"], true);
    assert_eq!(report["commits"].as_array().map(Vec::len), Some(68));
    assert_eq!(repository.head_oid().expect("head after preview"), before);
    let human = cli(repository.path(), &["apply", plan_path]).expect("human preview");
    assert_eq!(human.status.code(), Some(0));
    let text = String::from_utf8(human.stdout).expect("human output");
    assert!(text.contains(report["commits"][0]["oid"].as_str().expect("first oid")));
    assert!(text.contains("unsigned_preview=true"));

    let backups =
        cli(repository.path(), &["backups", "--format", "json"]).expect("backups subprocess");
    assert_eq!(backups.status.code(), Some(0), "{backups:?}");
    let backups: Value = serde_json::from_slice(&backups.stdout).expect("backups envelope");
    assert_eq!(backups["summary"]["refs"], 0);
}

#[test]
fn explain_json_contains_units_and_path_statistics() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let plan = tempfile::NamedTempFile::with_suffix(".toml").expect("plan file");
    std::fs::write(plan.path(), fixture.reference_plan()).expect("plan");
    let plan_path = plan.path().to_str().expect("UTF-8 plan path");

    let output = cli(
        repository.path(),
        &["explain", plan_path, "--format", "json"],
    )
    .expect("explain subprocess");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).expect("explain envelope");
    assert_eq!(report["schema"], "gitmonger.result.v1");
    assert_eq!(report["command"], "explain");
    assert_eq!(report["ok"], true);
    assert_eq!(report["units"].as_array().map(Vec::len), Some(68));
    assert_eq!(report["units"][0]["paths"][0]["additions"], 1);
    assert_eq!(report["units"][0]["paths"][0]["deletions"], 0);
}

#[test]
fn apply_then_undo_preview_and_write_restore_the_source_head() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let source = repository.head_oid().expect("source head");
    let plan = tempfile::NamedTempFile::with_suffix(".toml").expect("plan file");
    write_unsigned_plan(plan.path(), fixture.reference_plan())
        .expect("write unsigned fixture plan");
    let plan_path = plan.path().to_str().expect("UTF-8 plan path");

    let applied = cli(
        repository.path(),
        &["apply", plan_path, "--apply", "--format", "json"],
    )
    .expect("apply subprocess");
    assert_eq!(applied.status.code(), Some(0), "{applied:?}");
    let applied: Value = serde_json::from_slice(&applied.stdout).expect("apply envelope");
    assert_eq!(applied["applied"], true);
    let rewritten = repository.head_oid().expect("rewritten head");
    assert_ne!(rewritten, source);

    let preview =
        cli(repository.path(), &["undo", "--format", "json"]).expect("undo preview subprocess");
    assert_eq!(preview.status.code(), Some(0), "{preview:?}");
    let preview: Value = serde_json::from_slice(&preview.stdout).expect("undo envelope");
    assert_eq!(preview["applied"], false);
    assert_eq!(
        repository.head_oid().expect("head after undo preview"),
        rewritten
    );

    let undo =
        cli(repository.path(), &["undo", "--apply", "--format", "json"]).expect("undo subprocess");
    assert_eq!(undo.status.code(), Some(0), "{undo:?}");
    let undo: Value = serde_json::from_slice(&undo.stdout).expect("undo envelope");
    assert_eq!(undo["applied"], true);
    assert_eq!(repository.head_oid().expect("restored head"), source);
    let listed = cli(repository.path(), &["backups"]).expect("human backup listing");
    assert_eq!(listed.status.code(), Some(0));
    let listed = String::from_utf8(listed.stdout).expect("human output");
    assert!(listed.contains(applied["backup_ref"].as_str().expect("backup ref")));
    assert!(listed.contains(applied["run_ref"].as_str().expect("run ref")));
}

#[test]
fn backups_apply_without_prune_is_a_usage_error() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let output = cli(
        fixture.fixture().repository().path(),
        &["backups", "--apply", "--format", "json"],
    )
    .expect("backups subprocess");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).expect("usage envelope");
    assert_eq!(report["schema"], "gitmonger.result.v1");
    assert_eq!(report["command"], "usage");
    assert_eq!(report["ok"], false);
}

#[test]
fn unsigned_foreign_history_uses_verification_exit_four_in_both_formats() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    for format in ["human", "json"] {
        let output = cli(
            repository.path(),
            &[
                "verify",
                "HEAD^..HEAD",
                "--against",
                "HEAD",
                "--format",
                format,
            ],
        )
        .expect("verify subprocess");
        assert_eq!(output.status.code(), Some(4), "{output:?}");
        let text = String::from_utf8(output.stdout).expect("UTF-8 report");
        assert!(text.contains("verify.signature"), "{text}");
        if format == "json" {
            let report: Value = serde_json::from_str(&text).expect("verify envelope");
            assert_eq!(report["command"], "verify");
            assert_eq!(report["ok"], false);
            assert_eq!(report["commits"][0]["signature"], "N");
        }
    }
}
