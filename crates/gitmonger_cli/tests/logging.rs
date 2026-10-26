//! Diagnostic logs at the process boundary: stderr only, `GITMONGER_LOG` over
//! `RUST_LOG`, and warnings visible without either variable.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::{Command, Output};

    use serde_json::Value;

    type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

    /// The span context of the apply preview's preparation phase.
    const PREPARE: &str = "apply{write=false}:prepare";

    /// Write the fixture's reference plan unsigned.
    fn plan_file(fixture: &gitmonger_fixtures::BlobFixture) -> TestResult<tempfile::NamedTempFile> {
        let file = tempfile::NamedTempFile::with_suffix(".json")?;
        let mut plan =
            gitmonger::model::parse(fixture.reference_plan(), gitmonger::PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        std::fs::write(file.path(), gitmonger::model::to_json(&plan)?)?;
        Ok(file)
    }

    /// Run gitmonger with no log or colour variables except `log`.
    fn run(repository: &Path, args: &[&str], log: &[(&str, &str)]) -> TestResult<Output> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gitmonger"));
        command
            .current_dir(repository)
            .args(args)
            .env_remove("GITMONGER_LOG")
            .env_remove("RUST_LOG")
            .env_remove("NO_COLOR")
            .envs(log.iter().copied());
        Ok(command.output()?)
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    #[test]
    fn log_filters_never_change_json_stdout() {
        let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository().path();
        let plan = plan_file(&fixture).expect("plan file");
        let plan_path = plan.path().to_str().expect("UTF-8 plan path");
        let args = ["apply", plan_path, "--format", "json"];

        let quiet = run(repository, &args, &[]).expect("apply without log variables");
        assert_eq!(quiet.status.code(), Some(0), "{quiet:?}");
        assert!(quiet.stderr.is_empty(), "{}", text(&quiet.stderr));
        let report: Value = serde_json::from_slice(&quiet.stdout).expect("JSON report");
        assert_eq!(report["ok"], true);

        let invalid = run(repository, &args, &[("GITMONGER_LOG", "gitmonger=loud")])
            .expect("apply with an invalid filter");
        assert_eq!(invalid.status.code(), Some(0), "{invalid:?}");
        assert_eq!(invalid.stdout, quiet.stdout);
        let stderr = text(&invalid.stderr);
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(stderr.contains("WARN"), "{stderr}");
        assert!(
            stderr.contains("ignoring invalid GITMONGER_LOG"),
            "{stderr}"
        );

        let verbose =
            run(repository, &args, &[("GITMONGER_LOG", "trace")]).expect("apply with trace logs");
        assert_eq!(verbose.status.code(), Some(0), "{verbose:?}");
        assert_eq!(verbose.stdout, quiet.stdout);
        assert!(text(&verbose.stderr).contains(PREPARE), "{verbose:?}");
    }

    #[test]
    fn gitmonger_log_overrides_rust_log() {
        let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository().path();
        let plan = plan_file(&fixture).expect("plan file");
        let plan_path = plan.path().to_str().expect("UTF-8 plan path");
        let args = ["apply", plan_path, "--format", "json"];

        let rust_log = run(repository, &args, &[("RUST_LOG", "info")]).expect("RUST_LOG=info");
        assert_eq!(rust_log.status.code(), Some(0), "{rust_log:?}");
        let stderr = text(&rust_log.stderr);
        assert!(stderr.contains(PREPARE), "{stderr}");
        assert!(stderr.contains("apply{write=false}:build"), "{stderr}");
        assert!(!stderr.contains("DEBUG"), "{stderr}");

        let silenced = run(
            repository,
            &args,
            &[("RUST_LOG", "info"), ("GITMONGER_LOG", "off")],
        )
        .expect("GITMONGER_LOG=off over RUST_LOG=info");
        assert_eq!(silenced.status.code(), Some(0), "{silenced:?}");
        assert!(silenced.stderr.is_empty(), "{}", text(&silenced.stderr));

        let selected = run(
            repository,
            &args,
            &[("RUST_LOG", "off"), ("GITMONGER_LOG", "info")],
        )
        .expect("GITMONGER_LOG=info over RUST_LOG=off");
        assert_eq!(selected.status.code(), Some(0), "{selected:?}");
        assert!(text(&selected.stderr).contains(PREPARE), "{selected:?}");
        assert_eq!(selected.stdout, silenced.stdout);
    }

    /// Without log variables, a private Cargo target directory that cannot be
    /// removed is reported on stderr (B16). The stand-in `cargo` replaces its
    /// directory with a file, which `remove_dir_all` refuses.
    #[cfg(unix)]
    #[test]
    fn default_filter_reports_a_target_directory_left_behind() {
        let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository().path();
        let plan = plan_file(&fixture).expect("plan file");
        let plan_path = plan.path().to_str().expect("UTF-8 plan path");
        let scratch = tempfile::tempdir().expect("scratch directory");
        let temp = scratch.path().join("tmp");
        std::fs::create_dir(&temp).expect("private TMPDIR");
        let cargo = scratch.path().join("cargo");
        gitmonger_fixtures::write_executable(
            &cargo,
            b"#!/bin/sh\nrm -rf \"$CARGO_TARGET_DIR\" && : > \"$CARGO_TARGET_DIR\"\n",
        )
        .expect("stand-in cargo");
        let gate = format!("{} check", cargo.to_str().expect("UTF-8 cargo path"));

        let output = Command::new(env!("CARGO_BIN_EXE_gitmonger"))
            .current_dir(repository)
            .args([
                "apply",
                plan_path,
                "--apply",
                "--gate",
                &gate,
                "--no-gate-cache",
                "--format",
                "json",
            ])
            .env_remove("GITMONGER_LOG")
            .env_remove("RUST_LOG")
            .env("TMPDIR", &temp)
            .output()
            .expect("gated apply");

        let report: Value = serde_json::from_slice(&output.stdout).expect("JSON report");
        assert_eq!(report["command"], "apply", "{output:?}");
        let stderr = text(&output.stderr);
        assert!(stderr.contains("WARN"), "{stderr}");
        assert!(
            stderr.contains("could not clean up private Cargo target directory"),
            "{stderr}"
        );
        assert!(!text(&output.stdout).contains("could not clean up"));
        let left = std::fs::read_dir(&temp)
            .expect("private TMPDIR entries")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("gitmonger-cargo-target-")
            })
            .count();
        assert_eq!(left, 1, "{stderr}");
    }
}
