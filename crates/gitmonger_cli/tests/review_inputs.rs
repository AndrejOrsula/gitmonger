//! Review regressions for bounded CLI inputs and forge error classes.
#![forbid(unsafe_code)]

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

const MAX_PLAN_BYTES: usize = 8 * 1024 * 1024;

fn cli(repository: &Path, args: &[&OsStr]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_gitmonger"))
        .current_dir(repository)
        .args(args)
        .output()
}

fn json(output: &Output) -> serde_json::Result<Value> {
    serde_json::from_slice(&output.stdout)
}

#[test]
fn oversized_json_and_toml_plans_return_structured_resource_failures() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let root = fixture.fixture().repository().path();
    let bytes = vec![b' '; MAX_PLAN_BYTES + 1];

    for suffix in [".json", ".toml"] {
        let plan = tempfile::NamedTempFile::with_suffix(suffix).expect("plan file");
        fs::write(plan.path(), &bytes).expect("oversized plan");
        let path = plan.path().as_os_str();
        let output = cli(
            root,
            &[
                OsStr::new("check"),
                path,
                OsStr::new("--format"),
                OsStr::new("json"),
            ],
        )
        .expect("oversized plan subprocess");

        assert_eq!(output.status.code(), Some(2), "{suffix}: {output:?}");
        let report = json(&output).expect("JSON command output");
        assert_eq!(report["command"], "check", "{suffix}: {report}");
        assert_eq!(report["ok"], false, "{suffix}: {report}");
        assert_eq!(
            report["findings"][0]["code"], "plan.resources",
            "{suffix}: {report}"
        );
    }
}

#[test]
fn forge_single_revision_is_a_repository_error() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let root = fixture.fixture().repository().path();
    let output = cli(
        root,
        &[
            OsStr::new("forge"),
            OsStr::new("HEAD"),
            OsStr::new("--base"),
            OsStr::new("main"),
            OsStr::new("--format"),
            OsStr::new("json"),
        ],
    )
    .expect("forge subprocess");

    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let report = json(&output).expect("JSON command output");
    assert_eq!(report["command"], "forge", "{report}");
    assert_eq!(report["ok"], false, "{report}");
    assert_eq!(
        report["findings"][0]["code"], "repo.invalid_range",
        "{report}"
    );
}
