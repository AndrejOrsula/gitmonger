//! hunk catalogue and plan-check acceptance at the process boundary.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {

    use std::path::Path;
    use std::process::{Command, Output};

    use serde_json::Value;

    fn cli(repository: &Path, args: &[&str]) -> std::io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_gitmonger"))
            .current_dir(repository)
            .args(args)
            .output()
    }

    fn json_report(output: &Output) -> Value {
        serde_json::from_slice(&output.stdout).expect("JSON command output")
    }

    #[test]
    fn hunks_lists_rust_spine_indices_and_unavailable_paths() {
        let fixture = gitmonger_fixtures::rust_crate_fixture().expect("Rust fixture");
        let repository = fixture.fixture().repository();
        let target = fixture.fixture().target_oid();
        let output = cli(repository.path(), &["hunks", target, "--format", "json"])
            .expect("hunks subprocess");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let report = json_report(&output);
        assert_eq!(report["schema"], "gitmonger.result.v1");
        assert_eq!(report["command"], "hunks");
        assert_eq!(report["ok"], true);

        let root = report["paths"]
            .as_array()
            .expect("paths")
            .iter()
            .find(|path| path["path"] == "src/lib.rs")
            .expect("Rust spine path");
        let hunks = root["hunks"].as_array().expect("root hunks");
        assert_eq!(
            hunks
                .iter()
                .map(|hunk| hunk["index"].as_u64().expect("hunk index"))
                .collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        for hunk in hunks {
            assert_eq!(hunk["fingerprint"].as_str().expect("fingerprint").len(), 8);
            assert!(hunk["header"].as_str().expect("header").starts_with("@@ "));
        }

        let unavailable = report["paths"]
            .as_array()
            .expect("paths")
            .iter()
            .find(|path| path["path"] == "src/alpha.rs")
            .expect("non-spine path");
        assert!(
            unavailable["unavailable"]
                .as_str()
                .expect("unavailable reason")
                .contains("structural path transition")
        );

        let human = cli(repository.path(), &["hunks", target]).expect("human hunks subprocess");
        assert_eq!(human.status.code(), Some(0), "{human:?}");
        let human = String::from_utf8(human.stdout).expect("human output");
        assert!(
            human.contains("path src/lib.rs"),
            "missing path src/lib.rs in output: {human:?}"
        );
        assert!(
            human.contains("hunk 1 "),
            "missing first hunk in output: {human:?}"
        );
        let fingerprint = hunks[0]["fingerprint"].as_str().expect("fingerprint");
        assert!(
            human.contains(fingerprint),
            "missing hunk fingerprint {fingerprint:?} in output: {human:?}"
        );
        let header = hunks[0]["header"].as_str().expect("header");
        assert!(
            human.contains(header),
            "missing hunk header {header:?} in output: {human:?}"
        );
        assert!(
            human.contains("unavailable: structural path transition has no hunk catalogue"),
            "missing unavailable-path explanation in output: {human:?}"
        );
    }

    #[test]
    fn check_accepts_catalogued_four_unit_hunks_and_rejects_stale_fingerprint() {
        let fixture = gitmonger_fixtures::rust_crate_fixture().expect("Rust fixture");
        let repository = fixture.fixture().repository();
        let target = fixture.fixture().target_oid();
        let hunks = cli(repository.path(), &["hunks", target, "--format", "json"])
            .expect("hunks subprocess");
        assert_eq!(hunks.status.code(), Some(0), "{hunks:?}");
        let report = json_report(&hunks);
        let root = report["paths"]
            .as_array()
            .expect("paths")
            .iter()
            .find(|path| path["path"] == "src/lib.rs")
            .expect("Rust spine path");
        let root_hunks = root["hunks"].as_array().expect("root hunks");

        let mut plan =
            gitmonger::model::parse(fixture.reference_plan(), gitmonger::PlanFormat::Toml)
                .expect("reference plan");
        for (unit, info) in plan.units.iter_mut().zip(root_hunks) {
            unit.paths.retain(|path| path != "src/lib.rs");
            unit.hunks.push(gitmonger::Hunk {
                path: "src/lib.rs".into(),
                index: usize::try_from(info["index"].as_u64().expect("hunk index"))
                    .expect("hunk index fits usize"),
                fingerprint: info["fingerprint"].as_str().expect("fingerprint").into(),
                lines: None,
            });
        }

        let plan_file = tempfile::NamedTempFile::with_suffix(".json").expect("plan file");
        let plan_path = plan_file.path().to_str().expect("UTF-8 plan path");
        std::fs::write(
            plan_file.path(),
            gitmonger::model::to_json(&plan).expect("encoded plan"),
        )
        .expect("write plan");
        let checked = cli(repository.path(), &["check", plan_path, "--format", "json"])
            .expect("hunk plan check");
        assert_eq!(checked.status.code(), Some(0), "{checked:?}");
        assert_eq!(json_report(&checked)["ok"], true);

        let mut stale = plan;
        let first_hunk = stale
            .units
            .first_mut()
            .expect("first unit")
            .hunks
            .first_mut()
            .expect("first hunk");
        first_hunk.fingerprint = if first_hunk.fingerprint == "00000000" {
            "11111111".into()
        } else {
            "00000000".into()
        };
        std::fs::write(
            plan_file.path(),
            gitmonger::model::to_json(&stale).expect("encoded stale plan"),
        )
        .expect("write stale plan");
        let stale_output = cli(repository.path(), &["check", plan_path, "--format", "json"])
            .expect("stale hunk plan check");
        assert_eq!(stale_output.status.code(), Some(2), "{stale_output:?}");
        assert!(
            json_report(&stale_output)["findings"]
                .as_array()
                .expect("findings")
                .iter()
                .any(|finding| finding["code"] == "hunk.stale")
        );
    }
}
