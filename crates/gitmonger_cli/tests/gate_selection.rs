//! gate selection and report rendering at the process boundary.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {

    use std::path::Path;
    use std::process::Command;
    use std::process::Output;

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

    fn plan_file(fixture: &gitmonger_fixtures::BlobFixture) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::with_suffix(".json").expect("plan file");
        let mut plan =
            gitmonger::model::parse(fixture.reference_plan(), gitmonger::PlanFormat::Toml)
                .expect("reference plan");
        plan.policy.sign = Some(false);
        std::fs::write(
            file.path(),
            gitmonger::model::to_json(&plan).expect("encoded plan"),
        )
        .expect("write plan");
        file
    }

    #[test]
    fn bare_gate_without_policy_is_a_usage_error_for_apply_and_verify() {
        let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let plan = plan_file(&fixture);
        let plan_path = plan.path().to_str().expect("UTF-8 plan path");

        let apply = cli(
            repository.path(),
            &["apply", plan_path, "--gate", "--format", "json"],
        )
        .expect("apply subprocess");
        assert_eq!(apply.status.code(), Some(1), "{apply:?}");
        let report = json_report(&apply);
        assert_eq!(report["command"], "apply");
        assert_eq!(report["findings"][0]["code"], "usage");
        assert_eq!(report["ok"], false);
        assert!(
            report["findings"][0]["message"]
                .as_str()
                .expect("usage message")
                .contains("gate command is empty")
        );

        let verify = cli(
            repository.path(),
            &[
                "verify",
                "HEAD^..HEAD",
                "--against",
                "HEAD",
                "--gate",
                "--format",
                "json",
            ],
        )
        .expect("verify subprocess");
        assert_eq!(verify.status.code(), Some(1), "{verify:?}");
        let report = json_report(&verify);
        assert_eq!(report["command"], "verify");
        assert_eq!(report["findings"][0]["code"], "usage");
        assert!(
            report["findings"][0]["message"]
                .as_str()
                .expect("usage message")
                .contains("gate command is empty")
        );
    }

    #[test]
    fn policy_gate_is_used_only_when_the_flag_is_present() {
        let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let plan = plan_file(&fixture);
        let mut authored =
            gitmonger::model::parse(fixture.reference_plan(), gitmonger::PlanFormat::Toml)
                .expect("reference plan");
        authored.policy.sign = Some(false);
        authored.policy.gate = ["git", "--no-such-option"]
            .into_iter()
            .map(String::from)
            .collect();
        std::fs::write(
            plan.path(),
            gitmonger::model::to_json(&authored).expect("encoded policy plan"),
        )
        .expect("write policy plan");
        let plan_path = plan.path().to_str().expect("UTF-8 plan path");

        let output = cli(repository.path(), &["apply", plan_path, "--format", "json"])
            .expect("apply subprocess");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let report = json_report(&output);
        assert_eq!(report["ok"], true);
        assert_eq!(report["gate"], Value::Null);
    }

    #[test]
    fn direct_gate_failure_preserves_raw_output_and_restoration_details() {
        let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let plan = plan_file(&fixture);
        let plan_path = plan.path().to_str().expect("UTF-8 plan path");

        let output = cli(
            repository.path(),
            &[
                "apply",
                plan_path,
                "--apply",
                "--gate",
                "git --no-such-option",
                "--format",
                "json",
            ],
        )
        .expect("apply subprocess");
        assert_eq!(output.status.code(), Some(5), "{output:?}");
        let report = json_report(&output);
        assert_eq!(report["ok"], false);
        assert_eq!(report["findings"][0]["code"], "gate.base_failed");
        let run = &report["details"]["gate"]["runs"][0];
        assert_eq!(run["cached"], false);
        assert_eq!(run["result"]["status"]["success"], false);
        assert!(
            run["result"]["stderr"]
                .as_array()
                .is_some_and(|bytes| !bytes.is_empty())
        );
        assert_eq!(report["details"]["gate"]["restored"], true);

        let human = cli(
            repository.path(),
            &[
                "apply",
                plan_path,
                "--apply",
                "--gate",
                "git --no-such-option",
            ],
        )
        .expect("human apply subprocess");
        assert_eq!(human.status.code(), Some(5), "{human:?}");
        let text = String::from_utf8(human.stderr).expect("human diagnostics");
        assert!(text.contains("stdout:"), "{text}");
        assert!(text.contains("stderr:"), "{text}");
        assert!(text.contains("gate restored=true"), "{text}");
    }

    /// Count the cached runs of a successful gated apply and return the codes
    /// of its gate findings.
    #[cfg(unix)]
    fn cached_runs(report: &Value) -> (usize, usize, Vec<String>) {
        let gate = &report["gate"];
        let runs = gate["runs"].as_array().map_or(&[][..], Vec::as_slice);
        let cached = runs
            .iter()
            .filter(|run| run["cached"].as_bool() == Some(true))
            .count();
        let codes = gate["findings"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter_map(|finding| finding["code"].as_str().map(str::to_owned))
            .collect();
        (runs.len(), cached, codes)
    }

    #[cfg(unix)]
    #[test]
    fn gate_notes_are_honoured_only_under_the_recording_host_fingerprint() {
        let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let plan = plan_file(&fixture);
        let plan_path = plan.path().to_str().expect("UTF-8 plan path");
        let tools = tempfile::tempdir().expect("fake compiler directory");
        let calls = tools.path().join("calls");
        let rustc = tools.path().join("rustc");
        gitmonger_fixtures::write_executable(
            &rustc,
            b"#!/bin/sh\n\
              printf x >> \"$GITMONGER_TEST_RUSTC_CALLS\"\n\
              printf 'host: %s\\nrelease: 0.0.0-test\\ncommit-hash: unknown\\n' \"$GITMONGER_TEST_RUSTC_HOST\"\n",
        )
        .expect("fake rustc");
        let missing = tools.path().join("missing-rustc");
        let broken = tools.path().join("not-executable");
        std::fs::write(&broken, "").expect("non-executable compiler");
        let probes = || std::fs::read(&calls).map_or(0, |bytes| bytes.len());

        let gated = |compiler: &Path, host: &str, jobs: &str| {
            let output = Command::new(env!("CARGO_BIN_EXE_gitmonger"))
                .current_dir(repository.path())
                .args(["apply", plan_path, "--apply", "--gate", "true"])
                .args(["--format", "json"])
                .env("RUSTC", compiler)
                .env("GITMONGER_TEST_RUSTC_CALLS", &calls)
                .env("GITMONGER_TEST_RUSTC_HOST", host)
                .env("CARGO_BUILD_JOBS", jobs)
                .output()
                .expect("apply subprocess");
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            let report = json_report(&output);
            let undo = cli(repository.path(), &["undo", "--apply"]).expect("undo subprocess");
            assert_eq!(undo.status.code(), Some(0), "{undo:?}");
            cached_runs(&report)
        };

        let (runs, cached, _) = gated(&rustc, "host-a", "1");
        assert_eq!((runs, cached), (70, 0), "first session records notes");
        assert_eq!(probes(), 1, "one compiler probe per gate session");
        let (runs, cached, _) = gated(&rustc, "host-a", "1");
        assert_eq!((runs, cached), (70, 70), "same fingerprint hits");
        assert_eq!(probes(), 2, "second session probes the compiler");

        let (_, cached, _) = gated(&rustc, "host-b", "1");
        assert_eq!(cached, 0, "another rustc host misses");
        let (_, cached, _) = gated(&rustc, "host-b", "2");
        assert_eq!(cached, 0, "another CARGO_BUILD_JOBS misses");
        assert_eq!(probes(), 4, "host and jobs changes probe the compiler");

        let (runs, cached, codes) = gated(&broken, "host-b", "2");
        assert_eq!((runs, cached), (70, 0), "no fingerprint reads no notes");
        assert!(
            codes.iter().any(|code| code == "gate.cache_read"),
            "{codes:?}"
        );
        let (runs, cached, _) = gated(&rustc, "host-b", "2");
        assert_eq!((runs, cached), (70, 70), "no fingerprint wrote no notes");
        assert_eq!(probes(), 5, "restored compiler records its fingerprint");

        let (runs, cached, codes) = gated(&missing, "host-b", "2");
        assert_eq!(
            (runs, cached),
            (70, 0),
            "an absent compiler is its own fingerprint"
        );
        assert!(
            !codes.iter().any(|code| code == "gate.cache_read"),
            "{codes:?}"
        );
        let (_, cached, _) = gated(&missing, "host-b", "2");
        assert_eq!(
            cached, 70,
            "notes without a compiler hit while it stays absent"
        );
        assert_eq!(probes(), 5, "a missing compiler never runs");
    }
}
