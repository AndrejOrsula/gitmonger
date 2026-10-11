//! general-hunk CLI acceptance at the process boundary.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::{Command, Output};

    use gitmonger_fixtures::GitRepository;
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

    fn fixture_repository() -> (GitRepository, String) {
        let repository = GitRepository::new().expect("fixture repository");
        let mut base = String::new();
        for line in 1..=32 {
            base.push_str("line ");
            base.push_str(&line.to_string());
            base.push('\n');
        }
        repository
            .write_file("docs/ordinary.txt", base.as_bytes())
            .expect("write base text");
        repository.add_all().expect("stage base");
        repository
            .commit_at("fixture: base", 1_700_000_000)
            .expect("commit base");

        let target = base
            .replace("line 3\n", "line three updated\n")
            .replace("line 28\n", "line twenty-eight updated\n");
        repository
            .write_file("docs/ordinary.txt", target.as_bytes())
            .expect("write target text");
        repository.add_all().expect("stage target");
        let target_oid = repository
            .commit_at("fixture: target", 1_700_000_001)
            .expect("commit target");
        (repository, target_oid)
    }

    fn ordinary_hunks(repository: &GitRepository, target: &str) -> Vec<Value> {
        let listed = cli(repository.path(), &["hunks", target, "--format", "json"])
            .expect("hunks subprocess");
        assert_eq!(listed.status.code(), Some(0), "{listed:?}");
        let report = json_report(&listed);
        let path = report["paths"]
            .as_array()
            .expect("hunk paths")
            .iter()
            .find(|path| path["path"] == "docs/ordinary.txt")
            .expect("ordinary text path");
        assert!(path["unavailable"].is_null(), "{path}");
        let hunks = path["hunks"].as_array().expect("ordinary text hunks");
        assert_eq!(hunks.len(), 2, "{path}");
        hunks.clone()
    }

    fn two_unit_plan(target: String, hunks: &[Value]) -> gitmonger::Plan {
        gitmonger::Plan {
            meta: gitmonger::Meta {
                target,
                base: "auto".into(),
                timestamps: gitmonger::Timestamps::Preserve,
                schedule: None,
            },
            policy: gitmonger::Policy::default(),
            units: hunks
                .iter()
                .enumerate()
                .map(|(index, hunk)| gitmonger::Unit {
                    message: format!("Update ordinary text section {}", index + 1),
                    body: None,
                    paths: Vec::new(),
                    hunks: vec![gitmonger::Hunk {
                        path: "docs/ordinary.txt".into(),
                        index: usize::try_from(hunk["index"].as_u64().expect("hunk index"))
                            .expect("hunk index fits usize"),
                        fingerprint: hunk["fingerprint"].as_str().expect("fingerprint").into(),
                        lines: None,
                    }],
                })
                .collect(),
        }
    }

    fn write_plan(plan: &gitmonger::Plan) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::with_suffix(".json").expect("plan file");
        std::fs::write(
            file.path(),
            gitmonger::model::to_json(plan).expect("encode plan"),
        )
        .expect("write plan");
        file
    }

    fn assert_check_and_explain(repository: &GitRepository, plan_path: &str) {
        let checked = cli(repository.path(), &["check", plan_path, "--format", "json"])
            .expect("check subprocess");
        assert_eq!(checked.status.code(), Some(0), "{checked:?}");
        assert_eq!(json_report(&checked)["ok"], true);

        let explained = cli(
            repository.path(),
            &["explain", plan_path, "--format", "json"],
        )
        .expect("explain subprocess");
        assert_eq!(explained.status.code(), Some(0), "{explained:?}");
        assert_eq!(json_report(&explained)["ok"], true);
    }

    fn assert_stale_rejected(
        repository: &GitRepository,
        plan: &gitmonger::Plan,
        plan_file: &tempfile::NamedTempFile,
        plan_path: &str,
    ) {
        let mut stale = plan.clone();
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
            gitmonger::model::to_json(&stale).expect("encode stale plan"),
        )
        .expect("write stale plan");
        let stale_output = cli(repository.path(), &["check", plan_path, "--format", "json"])
            .expect("stale check subprocess");
        assert_eq!(stale_output.status.code(), Some(2), "{stale_output:?}");
        assert!(
            json_report(&stale_output)["findings"]
                .as_array()
                .expect("findings")
                .iter()
                .any(|finding| finding["code"] == "hunk.stale")
        );
    }

    #[test]
    fn ordinary_text_file_accepts_disjoint_hunks_and_rejects_stale_address() {
        let (repository, target) = fixture_repository();
        let hunks = ordinary_hunks(&repository, &target);
        let plan = two_unit_plan(target, &hunks);
        let plan_file = write_plan(&plan);
        let plan_path = plan_file.path().to_str().expect("UTF-8 plan path");

        assert_check_and_explain(&repository, plan_path);
        assert_stale_rejected(&repository, &plan, &plan_file, plan_path);
    }
}
