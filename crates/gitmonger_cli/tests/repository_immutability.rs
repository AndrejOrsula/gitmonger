//! acceptance at the actual process boundary, including repository immutability.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use gitmonger_fixtures::blob_fixture;
use serde_json::Value;

fn cli(repository: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_gitmonger"))
        .current_dir(repository)
        .args(args)
        .output()
}

fn state(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    fn visit(directory: &Path, entries: &mut BTreeMap<PathBuf, Vec<u8>>) -> std::io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                visit(&path, entries)?;
            } else if kind.is_symlink() {
                let target = fs::read_link(&path)?;
                let mut bytes = b"link\0".to_vec();
                bytes.extend_from_slice(target.as_os_str().as_encoded_bytes());
                entries.insert(path, bytes);
            } else {
                let mut bytes = b"file\0".to_vec();
                bytes.extend_from_slice(&fs::read(&path)?);
                entries.insert(path, bytes);
            }
        }
        Ok(())
    }
    let mut entries = BTreeMap::new();
    visit(root, &mut entries)?;
    Ok(entries)
}

#[test]
fn complete_and_dropped_path_plans_have_correct_exit_codes_and_never_write_the_repo() {
    let fixture = blob_fixture().expect("fixture");
    let root = fixture.fixture().repository().path();
    let before = state(root).expect("initial repository state");
    let proposed = cli(root, &["plan", "--format", "json"]).expect("plan subprocess");
    assert_eq!(proposed.status.code(), Some(0), "{proposed:?}");
    let envelope: Value = serde_json::from_slice(&proposed.stdout).expect("plan JSON envelope");
    assert_eq!(envelope["schema"], "gitmonger.result.v1");
    assert_eq!(envelope["ok"], true);
    let mut plan: gitmonger::Plan = serde_json::from_value(envelope["plan"].clone()).expect("plan");
    let plan_file = tempfile::Builder::new()
        .suffix(".json")
        .tempfile()
        .expect("plan file");
    let path = plan_file.path().to_str().expect("UTF-8 temp path");
    fs::write(path, serde_json::to_vec_pretty(&plan).expect("encode plan")).expect("write plan");
    let complete = cli(root, &["check", path, "--format", "json"]).expect("complete check");
    assert_eq!(complete.status.code(), Some(0), "{complete:?}");
    let report: Value = serde_json::from_slice(&complete.stdout).expect("check JSON envelope");
    assert_eq!(report["summary"]["paths"], 86);
    assert_eq!(report["summary"]["assigned"], 86);

    let removed = plan
        .units
        .iter_mut()
        .find_map(|unit| unit.paths.pop())
        .expect("changed path");
    fs::write(
        path,
        serde_json::to_vec_pretty(&plan).expect("encode changed plan"),
    )
    .expect("write plan");
    let missing = cli(root, &["check", path, "--format", "json"]).expect("missing check");
    assert_eq!(missing.status.code(), Some(2), "{missing:?}");
    let report: Value = serde_json::from_slice(&missing.stdout).expect("missing JSON envelope");
    assert_eq!(report["ok"], false);
    assert!(
        report["findings"]
            .as_array()
            .expect("findings")
            .iter()
            .any(|finding| finding["code"] == "coverage.missing" && finding["path"] == removed)
    );
    let human = cli(root, &["check", path]).expect("human check");
    assert_eq!(human.status.code(), Some(2));
    assert!(
        String::from_utf8(human.stdout)
            .expect("human output")
            .contains(&removed)
    );
    assert_eq!(state(root).expect("final repository state"), before);
}

#[test]
fn syntax_schema_and_clap_usage_errors_remain_distinct() {
    let fixture = blob_fixture().expect("fixture");
    let root = fixture.fixture().repository().path();
    let file = tempfile::Builder::new()
        .suffix(".json")
        .tempfile()
        .expect("file");
    let path = file.path().to_str().expect("path");
    fs::write(path, b"{").expect("syntax input");
    let syntax = cli(root, &["check", path, "--format", "json"]).expect("syntax check");
    assert_eq!(syntax.status.code(), Some(1), "{syntax:?}");
    let _: Value = serde_json::from_slice(&syntax.stdout).expect("syntax error envelope");
    fs::write(path, br#"{"meta":{"target":42}}"#).expect("schema input");
    let schema = cli(root, &["check", path, "--format", "json"]).expect("schema check");
    assert_eq!(schema.status.code(), Some(2), "{schema:?}");
    let report: Value = serde_json::from_slice(&schema.stdout).expect("schema error envelope");
    assert!(
        report["findings"]
            .as_array()
            .expect("findings")
            .iter()
            .any(|f| f["code"] == "plan.schema")
    );
    let usage = cli(root, &["--format", "json", "--unknown"]).expect("usage subprocess");
    assert_eq!(usage.status.code(), Some(1), "{usage:?}");
    let _: Value = serde_json::from_slice(&usage.stdout).expect("usage error envelope");
    for flag in ["--help", "--version"] {
        assert_eq!(
            cli(root, &[flag])
                .expect("clap informational output")
                .status
                .code(),
            Some(0)
        );
    }
}

#[test]
fn plan_toml_roundtrips_and_dirty_repository_is_reported() {
    let fixture = blob_fixture().expect("fixture");
    let root = fixture.fixture().repository().path();
    let output = cli(root, &["plan"]).expect("human plan");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let file = tempfile::Builder::new()
        .suffix(".toml")
        .tempfile()
        .expect("file");
    let path = file.path().to_str().expect("path");
    fs::write(path, output.stdout).expect("TOML plan");
    let clean = cli(root, &["check", path]).expect("roundtrip check");
    assert_eq!(clean.status.code(), Some(0), "{clean:?}");
    fs::write(root.join("untracked.txt"), "uncommitted").expect("dirty fixture");
    let before = state(root).expect("dirty state");
    let dirty_plan = cli(root, &["plan"]).expect("dirty human plan");
    assert_eq!(dirty_plan.status.code(), Some(5), "{dirty_plan:?}");
    let text = std::str::from_utf8(&dirty_plan.stdout).expect("TOML output");
    gitmonger::model::parse(text, gitmonger::PlanFormat::Toml)
        .expect("diagnostics must not corrupt plan stdout");
    assert!(
        String::from_utf8(dirty_plan.stderr)
            .expect("diagnostics")
            .contains("repo.dirty")
    );
    let dirty = cli(root, &["check", path, "--format", "json"]).expect("dirty check");
    assert_eq!(dirty.status.code(), Some(5), "{dirty:?}");
    let report: Value = serde_json::from_slice(&dirty.stdout).expect("dirty JSON");
    assert!(
        report["findings"]
            .as_array()
            .expect("findings")
            .iter()
            .any(|f| f["code"] == "repo.dirty")
    );
    assert_eq!(state(root).expect("after dirty check"), before);
}

#[test]
fn reserved_hunks_and_explicit_message_policy_are_rejected_through_the_cli() {
    let fixture = blob_fixture().expect("fixture");
    let root = fixture.fixture().repository().path();
    let original = gitmonger::model::parse(fixture.reference_plan(), gitmonger::PlanFormat::Toml)
        .expect("reference plan");
    let file = tempfile::Builder::new()
        .suffix(".json")
        .tempfile()
        .expect("file");
    let path = file.path().to_str().expect("path");
    for code in [
        "hunk.unsupported",
        "message.multiline",
        "message.body_wrap",
        "policy.missing_trailer",
        "policy.forbidden_trailer",
    ] {
        let mut plan = original.clone();
        let unit = plan.units.first_mut().expect("reference unit");
        match code {
            "hunk.unsupported" => {
                unit.hunks.push(gitmonger::Hunk {
                    path: unit.paths.pop().expect("reference path"),
                    index: 1,
                    fingerprint: "deadbeef".into(),
                    lines: None,
                });
            }
            "message.multiline" => unit.message.push_str("\nextra subject line"),
            "message.body_wrap" => {
                plan.policy.body_wrap = 8;
                unit.body = Some("long body line".into());
            }
            "policy.missing_trailer" => plan.policy.require_trailers.push("Reviewed-by".into()),
            "policy.forbidden_trailer" => {
                plan.policy.deny_trailers.push("Co-Authored-By".into());
                unit.body = Some("co-authored-by: Example <example@example.test>".into());
            }
            _ => panic!("unknown policy test case: {code}"),
        }
        fs::write(
            path,
            gitmonger::model::to_json(&plan).expect("encoded plan"),
        )
        .expect("input");
        let output = cli(root, &["check", path, "--format", "json"]).expect("policy check");
        assert_eq!(output.status.code(), Some(2), "{code}: {output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).expect("policy result");
        assert!(
            report["findings"]
                .as_array()
                .expect("findings")
                .iter()
                .any(|finding| finding["code"] == code),
            "{code}: {report}"
        );
    }
}
