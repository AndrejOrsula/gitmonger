//! gate-cache acceptance against the real child process and Git notes.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use gitmonger_core::gate::process::{ProcessResult, ProcessStatus};
    use gitmonger_core::gate::{argv_hash, cache};
    use gitmonger_core::{
        ApplyOptions, ApplyReport, CacheMode, GateOptions, GateReport, GateRun, GateStage, Plan,
        PlanFormat, Severity, model,
    };
    use gitmonger_fixtures::GitRepository;
    use gitmonger_vcs::{Storage, VcsBackend, Writer};
    use tempfile::TempDir;

    const COUNTER_GATE: &str = r#"
import pathlib
import sys

counter = pathlib.Path(sys.argv[1])
value = int(counter.read_text() or "0") if counter.exists() else 0
counter.write_text(str(value + 1))
"#;

    fn plan(fixture: &gitmonger_fixtures::BlobFixture) -> Plan {
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        plan
    }

    fn counter_gate(counter: &Path, variant: &str, cache: CacheMode) -> ApplyOptions {
        let counter = counter.to_str().expect("UTF-8 counter path");
        ApplyOptions {
            write: true,
            gate: Some(GateOptions {
                argv: vec![
                    "python3".to_owned(),
                    "-c".to_owned(),
                    COUNTER_GATE.to_owned(),
                    counter.to_owned(),
                    variant.to_owned(),
                ],
                keep_going: false,
                cache,
                timeout: None,
            }),
            ..ApplyOptions::default()
        }
    }

    fn counter(path: &Path) -> usize {
        let count: usize = fs::read_to_string(path)
            .expect("gate counter")
            .parse()
            .expect("numeric gate counter");
        count
    }

    fn assert_successful_gate(report: &ApplyReport) -> &GateReport {
        let gate = report.gate.as_ref().expect("gate report");
        assert!(gate.restored, "gate must restore the original checkout");
        assert_eq!(gate.runs.len(), 70, "base, target, and 68 units");
        assert_eq!(gate.exit_code(), 0, "gate findings: {:?}", gate.findings);
        assert!(
            gate.findings
                .iter()
                .all(|finding| finding.severity != Severity::Error),
            "gate findings: {:?}",
            gate.findings
        );
        gate
    }

    fn unit_run(gate: &GateReport, unit: usize) -> &GateRun {
        gate.runs
            .iter()
            .find(|run| run.stage == GateStage::Unit { unit })
            .unwrap_or_else(|| panic!("missing gate run for unit {unit}"))
    }

    fn baseline_run<'a>(gate: &'a GateReport, stage: &GateStage) -> &'a GateRun {
        gate.runs
            .iter()
            .find(|run| &run.stage == stage)
            .unwrap_or_else(|| panic!("missing gate run for {stage:?}"))
    }

    fn gate_notes(repository: &Path, gate: &GateReport) -> BTreeMap<String, Option<Vec<u8>>> {
        gate.runs
            .iter()
            .map(|run| {
                let writer = Writer::open(repository, Storage::Persistent).expect("open writer");
                let note = writer.gate_note(&run.tree).expect("read gate note");
                (run.tree.clone(), note)
            })
            .collect()
    }

    fn write_gate_note(repository: &Path, tree: &str, note: &[u8]) {
        let mut writer = Writer::open(repository, Storage::Persistent).expect("open writer");
        let committer = writer.runner().expect("configured runner identity");
        writer
            .write_gate_note(tree, note, &committer)
            .expect("write gate note");
    }

    fn restore_source(repository: &GitRepository, source: &str) {
        gitmonger_core::undo(repository.path(), true).expect("undo gated replay");
        assert_eq!(repository.head_oid().expect("read restored HEAD"), source);
    }

    fn clone_repository(source: &GitRepository, destination: &Path) {
        let destination = destination.to_str().expect("UTF-8 destination");
        let output = source
            .command()
            .args(["clone", "--quiet", "--no-hardlinks", ".", destination])
            .output()
            .expect("spawn git clone");
        assert!(
            output.status.success(),
            "git clone failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        for (key, value) in [
            ("user.name", "gitmonger cache test"),
            ("user.email", "cache@gitmonger.invalid"),
        ] {
            let output = Command::new("git")
                .args(["-C", destination, "config", key, value])
                .output()
                .expect("spawn git config");
            assert!(output.status.success(), "git config {key}");
        }
    }

    fn restore_source_at(repository: &Path, source: &str) {
        gitmonger_core::undo(repository, true).expect("undo gated replay");
        let repository = repository.to_str().expect("UTF-8 repository path");
        let output = Command::new("git")
            .args(["-C", repository, "rev-parse", "HEAD"])
            .output()
            .expect("spawn git rev-parse");
        assert!(output.status.success(), "git rev-parse HEAD");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), source);
    }

    fn counter_dir() -> TempDir {
        tempfile::tempdir().expect("external counter directory")
    }

    #[test]
    fn changed_unit_41_invalidates_only_its_tree_and_keeps_baselines_cached() {
        if gitmonger_fixtures::skip_without_host_tool(
            "changed_unit_41_invalidates_only_its_tree_and_keeps_baselines_cached",
            &["python3"],
        ) {
            return;
        }
        let fixture = gitmonger_fixtures::blob_fixture().expect("68-unit fixture");
        let repository = fixture.fixture().repository();
        let counter_dir = counter_dir();
        let counter_path = counter_dir.path().join("invocations");
        let mut plan = plan(&fixture);
        let first = gitmonger_core::apply(
            repository.path(),
            &plan,
            &counter_gate(&counter_path, "same", CacheMode::Use),
        )
        .expect("first gated apply");
        let first_gate = assert_successful_gate(&first);
        assert_eq!(counter(&counter_path), 70, "raw child invocations");
        assert!(first_gate.runs.iter().all(|run| !run.cached));

        restore_source(repository, fixture.fixture().target_oid());
        plan.units.swap(40, 41);
        let second = gitmonger_core::apply(
            repository.path(),
            &plan,
            &counter_gate(&counter_path, "same", CacheMode::Use),
        )
        .expect("second gated apply");
        let second_gate = assert_successful_gate(&second);
        assert_eq!(counter(&counter_path), 71, "only unit 41 reruns");
        assert!(baseline_run(second_gate, &GateStage::Base).cached);
        assert!(baseline_run(second_gate, &GateStage::Target).cached);
        for unit in 1..=40 {
            assert!(unit_run(second_gate, unit).cached, "unit {unit} should hit");
        }
        assert!(!unit_run(second_gate, 41).cached);
        for unit in 42..=68 {
            assert!(unit_run(second_gate, unit).cached, "unit {unit} should hit");
        }
        assert_eq!(
            second.tree,
            fixture.fixture().target_tree_oid().expect("target tree")
        );
    }

    #[test]
    fn changed_gate_argv_misses_every_cached_stage() {
        if gitmonger_fixtures::skip_without_host_tool(
            "changed_gate_argv_misses_every_cached_stage",
            &["python3"],
        ) {
            return;
        }
        let fixture = gitmonger_fixtures::blob_fixture().expect("68-unit fixture");
        let repository = fixture.fixture().repository();
        let counter_dir = counter_dir();
        let counter_path = counter_dir.path().join("invocations");
        let plan = plan(&fixture);
        let first = gitmonger_core::apply(
            repository.path(),
            &plan,
            &counter_gate(&counter_path, "argv-a", CacheMode::Use),
        )
        .expect("first gated apply");
        assert_successful_gate(&first);
        assert_eq!(counter(&counter_path), 70);

        restore_source(repository, fixture.fixture().target_oid());
        let second = gitmonger_core::apply(
            repository.path(),
            &plan,
            &counter_gate(&counter_path, "argv-b", CacheMode::Use),
        )
        .expect("changed-argv gated apply");
        let second_gate = assert_successful_gate(&second);
        assert_eq!(
            counter(&counter_path),
            140,
            "changed argv reruns every stage"
        );
        assert!(second_gate.runs.iter().all(|run| !run.cached));
    }

    #[test]
    fn bypass_reruns_every_stage_without_changing_existing_notes() {
        if gitmonger_fixtures::skip_without_host_tool(
            "bypass_reruns_every_stage_without_changing_existing_notes",
            &["python3"],
        ) {
            return;
        }
        let fixture = gitmonger_fixtures::blob_fixture().expect("68-unit fixture");
        let repository = fixture.fixture().repository();
        let counter_dir = counter_dir();
        let counter_path = counter_dir.path().join("invocations");
        let plan = plan(&fixture);
        let first = gitmonger_core::apply(
            repository.path(),
            &plan,
            &counter_gate(&counter_path, "same", CacheMode::Use),
        )
        .expect("first gated apply");
        let first_gate = assert_successful_gate(&first);
        assert_eq!(counter(&counter_path), 70);
        let notes_before = gate_notes(repository.path(), first_gate);
        assert_eq!(
            notes_before.len(),
            69,
            "one cache note per unique gate tree"
        );
        assert!(notes_before.values().all(Option::is_some));

        restore_source(repository, fixture.fixture().target_oid());
        let second = gitmonger_core::apply(
            repository.path(),
            &plan,
            &counter_gate(&counter_path, "same", CacheMode::Bypass),
        )
        .expect("bypass gated apply");
        let second_gate = assert_successful_gate(&second);
        assert_eq!(counter(&counter_path), 140, "bypass reruns every stage");
        assert!(second_gate.runs.iter().all(|run| !run.cached));
        assert_eq!(gate_notes(repository.path(), second_gate), notes_before);
    }

    #[test]
    fn malformed_tree_note_is_a_cache_miss_for_that_tree_only() {
        if gitmonger_fixtures::skip_without_host_tool(
            "malformed_tree_note_is_a_cache_miss_for_that_tree_only",
            &["python3"],
        ) {
            return;
        }
        let fixture = gitmonger_fixtures::blob_fixture().expect("68-unit fixture");
        let repository = fixture.fixture().repository();
        let counter_dir = counter_dir();
        let counter_path = counter_dir.path().join("invocations");
        let plan = plan(&fixture);
        let first = gitmonger_core::apply(
            repository.path(),
            &plan,
            &counter_gate(&counter_path, "same", CacheMode::Use),
        )
        .expect("first gated apply");
        let first_gate = assert_successful_gate(&first);
        let unit_41_tree = unit_run(first_gate, 41).tree.clone();
        assert_eq!(counter(&counter_path), 70);

        restore_source(repository, fixture.fixture().target_oid());
        write_gate_note(repository.path(), &unit_41_tree, b"{");
        let second = gitmonger_core::apply(
            repository.path(),
            &plan,
            &counter_gate(&counter_path, "same", CacheMode::Use),
        )
        .expect("malformed-note gated apply");
        let second_gate = assert_successful_gate(&second);
        assert_eq!(counter(&counter_path), 71, "only malformed tree reruns");
        assert!(baseline_run(second_gate, &GateStage::Base).cached);
        assert!(baseline_run(second_gate, &GateStage::Target).cached);
        for unit in 1..=68 {
            assert_eq!(
                unit_run(second_gate, unit).cached,
                unit != 41,
                "unit {unit}"
            );
        }
    }

    #[test]
    fn cached_nonzero_baseline_fails_without_running_the_child() {
        let fixture = gitmonger_fixtures::blob_fixture().expect("68-unit fixture");
        let repository = fixture.fixture().repository();
        let counter_dir = counter_dir();
        let counter_path = counter_dir.path().join("invocations");
        let plan = plan(&fixture);
        let options = counter_gate(&counter_path, "same", CacheMode::Use);
        let argv = &options.gate.as_ref().expect("gate options").argv;
        let hash = argv_hash(argv).expect("gate argv hash");
        let base_tree = fixture
            .fixture()
            .repository()
            .tree_oid(fixture.fixture().base_oid())
            .expect("base tree");
        let host = cache::host_fingerprint(repository.path()).expect("host fingerprint");
        let entry = cache::new(
            hash,
            host,
            1_700_000_000,
            ProcessResult {
                status: ProcessStatus {
                    code: Some(7),
                    success: false,
                    signal: None,
                },
                stdout: b"cached stdout\n".to_vec(),
                stderr: b"cached stderr\n".to_vec(),
                stdout_truncated: false,
                stderr_truncated: false,
            },
            Vec::new(),
        );
        let note = cache::encode(&entry).expect("valid nonzero cache note");
        write_gate_note(repository.path(), &base_tree, &note);

        let error = gitmonger_core::apply(repository.path(), &plan, &options)
            .expect_err("cached gate failure");
        assert_eq!(error.exit_code(), 5);
        assert_eq!(error.code(), "gate.base_failed");
        let gate = error.gate.as_ref().expect("cached failure gate report");
        assert!(gate.restored);
        assert_eq!(gate.runs.len(), 1);
        let base = &gate.runs[0];
        assert_eq!(base.stage, GateStage::Base);
        assert!(base.cached);
        assert_eq!(
            base.result.as_ref().expect("cached result").status.code,
            Some(7)
        );
        assert!(
            !counter_path.exists(),
            "cached failure must not spawn child"
        );
        assert_eq!(
            repository.head_oid().expect("restored source"),
            fixture.fixture().target_oid()
        );
    }

    #[test]
    fn other_host_and_version_two_failures_are_rerun_not_honoured() {
        if gitmonger_fixtures::skip_without_host_tool(
            "other_host_and_version_two_failures_are_rerun_not_honoured",
            &["python3"],
        ) {
            return;
        }
        let fixture = gitmonger_fixtures::blob_fixture().expect("68-unit fixture");
        let repository = fixture.fixture().repository();
        let counter_dir = counter_dir();
        let counter_path = counter_dir.path().join("invocations");
        let plan = plan(&fixture);
        let options = counter_gate(&counter_path, "same", CacheMode::Use);
        let argv = &options.gate.as_ref().expect("gate options").argv;
        let hash = argv_hash(argv).expect("gate argv hash");
        let host = cache::host_fingerprint(repository.path()).expect("host fingerprint");
        let failed = ProcessResult {
            status: ProcessStatus {
                code: Some(7),
                success: false,
                signal: None,
            },
            stdout: Vec::new(),
            stderr: b"failed elsewhere\n".to_vec(),
            stdout_truncated: false,
            stderr_truncated: false,
        };
        let other_host = cache::HostFingerprint {
            rustc_host: format!("other-{}", host.rustc_host),
            ..host.clone()
        };
        let foreign = cache::new(
            hash.clone(),
            other_host,
            1_700_000_000,
            failed.clone(),
            Vec::new(),
        );
        let base_tree = repository
            .tree_oid(fixture.fixture().base_oid())
            .expect("base tree");
        let note = cache::encode(&foreign).expect("other-host cache note");
        write_gate_note(repository.path(), &base_tree, &note);

        // Version two is version four without the host fingerprint.
        let current = cache::new(hash, host, 1_700_000_000, failed, Vec::new());
        let mut version_two = serde_json::to_value(&current).expect("cache note value");
        let object = version_two.as_object_mut().expect("cache note object");
        object.insert("version".to_owned(), serde_json::json!(2));
        object.remove("host").expect("host fingerprint field");
        let target_tree = fixture.fixture().target_tree_oid().expect("target tree");
        let note = serde_json::to_vec(&version_two).expect("version-two note");
        write_gate_note(repository.path(), &target_tree, &note);

        let report =
            gitmonger_core::apply(repository.path(), &plan, &options).expect("gated apply reruns");
        let gate = assert_successful_gate(&report);
        assert_eq!(counter(&counter_path), 70, "both baselines rerun");
        assert!(!baseline_run(gate, &GateStage::Base).cached);
        assert!(!baseline_run(gate, &GateStage::Target).cached);
    }

    #[cfg(unix)]
    #[test]
    fn replacing_the_configured_cargo_compiler_invalidates_cached_gates() {
        if gitmonger_fixtures::skip_without_host_tool(
            "replacing_the_configured_cargo_compiler_invalidates_cached_gates",
            &["python3"],
        ) {
            return;
        }
        if std::env::var_os("RUSTC").is_some() || std::env::var_os("CARGO_BUILD_RUSTC").is_some() {
            eprintln!("skip: explicit compiler environment overrides Cargo config");
            return;
        }
        let fixture = gitmonger_fixtures::blob_fixture().expect("68-unit fixture");
        let outer = tempfile::tempdir().expect("outer repository directory");
        let repository_path = outer.path().join("repository");
        clone_repository(fixture.fixture().repository(), &repository_path);
        let counter_dir = counter_dir();
        let counter_path = counter_dir.path().join("invocations");
        let compiler = counter_dir.path().join("rustc");
        let install_compiler = |release: &str| {
            if compiler.exists() {
                fs::remove_file(&compiler).expect("remove prior fake compiler");
            }
            gitmonger_fixtures::write_executable(
                &compiler,
                format!(
                    "#!/bin/sh\nprintf 'release: {release}\\ncommit-hash: same\\nhost: test-host\\n'\n"
                )
                .as_bytes(),
            )
            .expect("write fake compiler");
        };
        install_compiler("1.92.0-test-a");
        let cargo = outer.path().join(".cargo");
        fs::create_dir_all(&cargo).expect("Cargo config directory");
        fs::write(
            cargo.join("config.toml"),
            format!("[build]\nrustc = {compiler:?}\n"),
        )
        .expect("Cargo config");

        let plan = plan(&fixture);
        let first = gitmonger_core::apply(
            &repository_path,
            &plan,
            &counter_gate(&counter_path, "same", CacheMode::Use),
        )
        .expect("first gated apply");
        assert_successful_gate(&first);
        assert_eq!(counter(&counter_path), 70);

        restore_source_at(&repository_path, fixture.fixture().target_oid());
        install_compiler("1.92.0-test-b");
        let second = gitmonger_core::apply(
            &repository_path,
            &plan,
            &counter_gate(&counter_path, "same", CacheMode::Use),
        )
        .expect("gated apply after compiler replacement");
        let gate = assert_successful_gate(&second);
        assert_eq!(counter(&counter_path), 140);
        assert!(gate.runs.iter().all(|run| !run.cached));
    }

    #[test]
    fn a_cargo_config_path_override_disables_cache_reads_and_writes() {
        // Both tools are needed, and `skip_without_host_tool` treats its
        // list as alternatives, so ask for each.
        if ["cargo", "python3"].iter().any(|tool| {
            gitmonger_fixtures::skip_without_host_tool(
                "a_cargo_config_path_override_disables_cache_reads_and_writes",
                &[tool],
            )
        }) {
            return;
        }
        let fixture = gitmonger_fixtures::blob_fixture().expect("68-unit fixture");
        let repository = fixture.fixture().repository();
        let config_dir = counter_dir();
        let config_path = config_dir.path().join("cargo-config.toml");
        fs::write(&config_path, "[build]\njobs = 1\n").expect("initial config");
        let config = config_path.to_str().expect("UTF-8 config path").to_owned();
        let options = ApplyOptions {
            write: true,
            gate: Some(GateOptions {
                argv: vec![
                    "cargo".to_owned(),
                    "--config".to_owned(),
                    config,
                    "--version".to_owned(),
                ],
                keep_going: false,
                cache: CacheMode::Use,
                timeout: None,
            }),
            ..ApplyOptions::default()
        };
        let plan = plan(&fixture);
        let first =
            gitmonger_core::apply(repository.path(), &plan, &options).expect("first gated apply");
        let first_gate = assert_successful_gate(&first);
        assert!(first_gate.runs.iter().all(|run| !run.cached));
        assert_eq!(
            first_gate
                .findings
                .iter()
                .filter(|finding| finding.code == "gate.cache_read")
                .count(),
            1
        );
        assert!(
            gate_notes(repository.path(), first_gate)
                .values()
                .all(Option::is_none)
        );

        restore_source(repository, fixture.fixture().target_oid());
        fs::write(&config_path, "[build]\njobs = 2\n").expect("replacement config");
        let second = gitmonger_core::apply(repository.path(), &plan, &options)
            .expect("gated apply after config replacement");
        let second_gate = assert_successful_gate(&second);
        assert!(second_gate.runs.iter().all(|run| !run.cached));
        assert_eq!(
            second_gate
                .findings
                .iter()
                .filter(|finding| finding.code == "gate.cache_read")
                .count(),
            1
        );
        assert!(
            gate_notes(repository.path(), second_gate)
                .values()
                .all(Option::is_none)
        );
    }
}
