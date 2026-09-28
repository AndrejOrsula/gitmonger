//! Review regressions for CLI error codes and command envelopes.
#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use gitmonger_fixtures::blob_fixture;
use serde_json::Value;

fn cli(repository: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_gitmonger"))
        .current_dir(repository)
        .args(args)
        .output()
}

fn json(output: &Output) -> serde_json::Result<Value> {
    serde_json::from_slice(&output.stdout)
}

#[test]
fn oversized_order_plan_is_a_plan_failure() {
    let fixture = blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository().path();
    let target = fixture.fixture().target_oid();
    let unit = r#"{"message":"x","paths":[],"hunks":[]}"#;
    let count = 100_001;
    let mut source = format!(r#"{{"meta":{{"target":"{target}","base":"auto"}},"unit":["#);
    source.push_str(unit);
    for _ in 1..count {
        source.push(',');
        source.push_str(unit);
    }
    source.push_str("]}");

    let plan = tempfile::NamedTempFile::with_suffix(".json").expect("plan file");
    fs::write(plan.path(), source).expect("oversized unit plan");
    let plan_path = plan.path().to_str().expect("UTF-8 plan path");
    let output =
        cli(repository, &["order", plan_path, "--format", "json"]).expect("order subprocess");

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let report = json(&output).expect("order JSON");
    assert_eq!(report["command"], "order");
    assert_eq!(report["findings"][0]["code"], "order.resources");
}
