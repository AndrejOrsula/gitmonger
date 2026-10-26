//! gate execution regressions against real temporary Git repositories.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use gitmonger_core::gate::session::GateReport;
    use gitmonger_core::model::{Meta, Policy, Timestamps, Unit};
    use gitmonger_core::{
        ApplyError, ApplyOptions, CacheMode, GateOptions, GateStage, Plan, Severity,
    };
    use gitmonger_fixtures::GitRepository;
    use tempfile::TempDir;

    const GATE: &str = r"
from pathlib import Path
import subprocess
import sys

root = Path('.')
state = tuple((root / name).read_text() for name in ('a.txt', 'b.txt', 'c.txt'))
head = subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip()
target = sys.argv[8]
if sys.argv[9] != 'literal argument':
    raise SystemExit(19)
if state == ('base-a\n', 'base-b\n', 'base-c\n'):
    stage = 0
elif state == ('target-a\n', 'base-b\n', 'base-c\n'):
    stage = 1
elif state == ('target-a\n', 'target-b\n', 'base-c\n'):
    stage = 2
elif state == ('target-a\n', 'target-b\n', 'target-c\n'):
    stage = 4 if head == target else 3
else:
    stage = -1

with Path(sys.argv[1]).open('a', encoding='utf-8') as stream:
    stream.write(f'{stage}\n')

mutate = int(sys.argv[3])
staged_add = int(sys.argv[4])
output = int(sys.argv[5])
move_branch = int(sys.argv[6])
foreign_checkout = int(sys.argv[7])
if stage == mutate:
    (root / 'a.txt').write_text('gate mutation\n')
if stage == staged_add:
    (root / 'gate-added.txt').write_text('gate addition\n')
    subprocess.run(['git', 'add', '--', 'gate-added.txt'], check=True)
if stage == output:
    (root / 'gate-output.txt').write_text('gate output\n')
if stage == move_branch:
    subprocess.run(['git', 'update-ref', 'refs/heads/main', 'HEAD^'], check=True)
if stage == foreign_checkout:
    subprocess.run(['git', 'checkout', '--detach', target], check=True)
    (root / 'b.txt').write_text('foreign checkout work\n')

fail = {int(value) for value in sys.argv[2].split(',') if value}
if stage in fail:
    print(f'gate failure at stage {stage}', file=sys.stderr)
    raise SystemExit(17)
";

    struct ThreeUnitFixture {
        repository: GitRepository,
        base: String,
        target: String,
    }

    struct GateLog {
        _directory: TempDir,
        path: PathBuf,
    }

    impl GateLog {
        fn new() -> Self {
            let directory = tempfile::tempdir().expect("gate log directory");
            let path = directory.path().join("invocations.log");
            Self {
                _directory: directory,
                path,
            }
        }

        fn stages(&self) -> Vec<i32> {
            match fs::read_to_string(&self.path) {
                Ok(text) => text
                    .lines()
                    .map(|line| line.parse::<i32>().expect("gate stage"))
                    .collect(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(error) => panic!("read gate log: {error}"),
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    struct GateConfig {
        fail: &'static [usize],
        mutate: Option<usize>,
        staged_add: Option<usize>,
        output: Option<usize>,
        move_branch: Option<usize>,
        foreign_checkout: bool,
        keep_going: bool,
    }

    fn three_unit_fixture() -> ThreeUnitFixture {
        let repository = GitRepository::new().expect("temporary repository");
        repository.write_file("a.txt", b"base-a\n").expect("base a");
        repository.write_file("b.txt", b"base-b\n").expect("base b");
        repository.write_file("c.txt", b"base-c\n").expect("base c");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("fixture: base", 1_700_000_000)
            .expect("base commit");

        repository
            .write_file("a.txt", b"target-a\n")
            .expect("target a");
        repository
            .write_file("b.txt", b"target-b\n")
            .expect("target b");
        repository
            .write_file("c.txt", b"target-c\n")
            .expect("target c");
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("fixture: target", 1_700_000_001)
            .expect("target commit");

        ThreeUnitFixture {
            repository,
            base,
            target,
        }
    }

    fn plan(fixture: &ThreeUnitFixture) -> Plan {
        Plan {
            meta: Meta {
                target: fixture.target.clone(),
                base: fixture.base.clone(),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: Policy {
                sign: Some(false),
                ..Policy::default()
            },
            units: ["a.txt", "b.txt", "c.txt"]
                .into_iter()
                .enumerate()
                .map(|(index, path)| Unit {
                    message: format!("fixture: unit {}", index + 1),
                    body: None,
                    paths: vec![path.to_owned()],
                    hunks: Vec::new(),
                })
                .collect(),
        }
    }

    fn gate_options(fixture: &ThreeUnitFixture, log: &GateLog, config: GateConfig) -> GateOptions {
        let stage_arg = |stage: Option<usize>| {
            stage.map_or_else(
                || "-1".to_owned(),
                |stage| {
                    i32::try_from(stage)
                        .expect("gate stage fits in the Python argument")
                        .to_string()
                },
            )
        };
        let argv = vec![
            "python3".to_owned(),
            "-c".to_owned(),
            GATE.to_owned(),
            log.path.to_string_lossy().into_owned(),
            config
                .fail
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
            stage_arg(config.mutate),
            stage_arg(config.staged_add),
            stage_arg(config.output),
            stage_arg(config.move_branch),
            if config.foreign_checkout { "0" } else { "-1" }.to_owned(),
            fixture.target.clone(),
            "literal argument".to_owned(),
        ];
        GateOptions {
            argv,
            keep_going: config.keep_going,
            cache: CacheMode::Bypass,
            timeout: None,
        }
    }

    fn files(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
        fn visit(
            root: &Path,
            directory: &Path,
            result: &mut BTreeMap<PathBuf, Vec<u8>>,
        ) -> std::io::Result<()> {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let path = entry.path();
                if path.file_name().is_some_and(|name| name == ".git") {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    visit(root, &path, result)?;
                } else {
                    let relative = path
                        .strip_prefix(root)
                        .map_err(std::io::Error::other)?
                        .to_owned();
                    result.insert(relative, fs::read(path)?);
                }
            }
            Ok(())
        }

        let mut result = BTreeMap::new();
        visit(root, root, &mut result)?;
        Ok(result)
    }

    fn refs(repository: &GitRepository) -> String {
        format!(
            "{}\n{}",
            repository.head_oid().expect("HEAD"),
            repository
                .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
                .expect("references")
        )
    }

    fn objects(repository: &GitRepository) -> String {
        repository
            .git(&["count-objects", "-v"])
            .expect("object state")
    }

    fn assert_original_checkout(
        fixture: &ThreeUnitFixture,
        expected_files: &BTreeMap<PathBuf, Vec<u8>>,
    ) {
        assert_eq!(
            fixture.repository.head_oid().expect("restored HEAD"),
            fixture.target
        );
        assert_eq!(
            fixture
                .repository
                .rev_parse("refs/heads/main")
                .expect("restored branch"),
            fixture.target
        );
        assert_eq!(
            files(fixture.repository.path()).expect("restored files"),
            *expected_files
        );
    }

    fn assert_stages(gate: &GateReport, expected: &[GateStage]) {
        assert_eq!(gate.runs.len(), expected.len());
        for (run, expected_stage) in gate.runs.iter().zip(expected) {
            assert_eq!(&run.stage, expected_stage);
            assert!(!run.cached);
        }
    }

    fn finding_units(error: &ApplyError, code: &str) -> Vec<usize> {
        error
            .findings
            .iter()
            .filter(|finding| finding.code == code)
            .filter_map(|finding| finding.unit)
            .collect()
    }

    #[test]
    fn base_failure_reports_raw_status_and_restores_branch_and_files() {
        if gitmonger_fixtures::skip_without_host_tool(
            "base_failure_reports_raw_status_and_restores_branch_and_files",
            &["python3"],
        ) {
            return;
        }
        let fixture = three_unit_fixture();
        let before = files(fixture.repository.path()).expect("before files");
        let log = GateLog::new();
        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(gate_options(
                    &fixture,
                    &log,
                    GateConfig {
                        fail: &[0],
                        ..GateConfig::default()
                    },
                )),
                ..ApplyOptions::default()
            },
        )
        .expect_err("base failure");

        assert_eq!(error.exit_code(), 5);
        assert_eq!(error.code(), "gate.base_failed");
        let gate = error.gate.expect("gate report");
        assert!(gate.restored);
        assert_stages(&gate, &[GateStage::Base]);
        let result = gate.runs[0].result.as_ref().expect("base result");
        assert!(!result.status.success);
        assert_eq!(result.status.code, Some(17));
        assert_eq!(log.stages(), vec![0]);
        assert_original_checkout(&fixture, &before);
    }

    #[test]
    fn target_baseline_failure_is_exit_five_and_restores_original_checkout() {
        if gitmonger_fixtures::skip_without_host_tool(
            "target_baseline_failure_is_exit_five_and_restores_original_checkout",
            &["python3"],
        ) {
            return;
        }
        let fixture = three_unit_fixture();
        let before = files(fixture.repository.path()).expect("before files");
        let log = GateLog::new();
        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(gate_options(
                    &fixture,
                    &log,
                    GateConfig {
                        fail: &[4],
                        ..GateConfig::default()
                    },
                )),
                ..ApplyOptions::default()
            },
        )
        .expect_err("target failure");

        assert_eq!(error.exit_code(), 5);
        assert_eq!(error.code(), "gate.target_failed");
        let gate = error.gate.expect("gate report");
        assert!(gate.restored);
        assert_stages(&gate, &[GateStage::Base, GateStage::Target]);
        let result = gate.runs[1].result.as_ref().expect("target result");
        assert!(!result.status.success);
        assert_eq!(result.status.code, Some(17));
        assert_eq!(log.stages(), vec![0, 4]);
        assert_original_checkout(&fixture, &before);
    }

    #[test]
    fn keep_going_reports_all_failing_units_and_counts_raw_invocations() {
        if gitmonger_fixtures::skip_without_host_tool(
            "keep_going_reports_all_failing_units_and_counts_raw_invocations",
            &["python3"],
        ) {
            return;
        }
        let fixture = three_unit_fixture();
        let before = files(fixture.repository.path()).expect("before files");
        let log = GateLog::new();
        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(gate_options(
                    &fixture,
                    &log,
                    GateConfig {
                        fail: &[1, 3],
                        keep_going: true,
                        ..GateConfig::default()
                    },
                )),
                ..ApplyOptions::default()
            },
        )
        .expect_err("unit failures");

        assert_eq!(error.exit_code(), 3);
        assert_eq!(error.code(), "gate.failed");
        assert_eq!(finding_units(&error, "gate.failed"), vec![1, 3]);
        let gate = error.gate.expect("gate report");
        assert!(gate.restored);
        assert_stages(
            &gate,
            &[
                GateStage::Base,
                GateStage::Target,
                GateStage::Unit { unit: 1 },
                GateStage::Unit { unit: 2 },
                GateStage::Unit { unit: 3 },
            ],
        );
        assert_eq!(log.stages(), vec![0, 4, 1, 2, 3]);
        assert_original_checkout(&fixture, &before);
    }

    #[test]
    fn failing_unit_stops_without_keep_going_and_restores_branch_and_files() {
        if gitmonger_fixtures::skip_without_host_tool(
            "failing_unit_stops_without_keep_going_and_restores_branch_and_files",
            &["python3"],
        ) {
            return;
        }
        let fixture = three_unit_fixture();
        let before = files(fixture.repository.path()).expect("before files");
        let log = GateLog::new();
        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(gate_options(
                    &fixture,
                    &log,
                    GateConfig {
                        fail: &[2],
                        ..GateConfig::default()
                    },
                )),
                ..ApplyOptions::default()
            },
        )
        .expect_err("unit two failure");

        assert_eq!(error.exit_code(), 3);
        assert_eq!(error.code(), "gate.failed");
        assert_eq!(finding_units(&error, "gate.failed"), vec![2]);
        let gate = error.gate.expect("gate report");
        assert!(gate.restored);
        assert_stages(
            &gate,
            &[
                GateStage::Base,
                GateStage::Target,
                GateStage::Unit { unit: 1 },
                GateStage::Unit { unit: 2 },
            ],
        );
        assert_eq!(log.stages(), vec![0, 4, 1, 2]);
        assert_original_checkout(&fixture, &before);
    }

    #[test]
    fn tracked_gate_mutation_is_exit_three_and_tracked_bytes_are_restored() {
        if gitmonger_fixtures::skip_without_host_tool(
            "tracked_gate_mutation_is_exit_three_and_tracked_bytes_are_restored",
            &["python3"],
        ) {
            return;
        }
        let fixture = three_unit_fixture();
        let before = files(fixture.repository.path()).expect("before files");
        let log = GateLog::new();
        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(gate_options(
                    &fixture,
                    &log,
                    GateConfig {
                        mutate: Some(1),
                        ..GateConfig::default()
                    },
                )),
                ..ApplyOptions::default()
            },
        )
        .expect_err("tracked gate mutation");

        assert_eq!(error.exit_code(), 3);
        assert_eq!(error.code(), "gate.dirtied_working_copy");
        assert!(
            error
                .findings
                .iter()
                .any(|finding| finding.code == "gate.dirtied_working_copy"
                    && finding.path.as_deref() == Some("a.txt"))
        );
        let gate = error.gate.expect("gate report");
        assert!(gate.restored);
        assert_eq!(log.stages(), vec![0, 4, 1]);
        assert_original_checkout(&fixture, &before);
    }

    #[test]
    fn staged_gate_addition_is_refused_as_tracked_mutation_but_bytes_remain_untracked() {
        if gitmonger_fixtures::skip_without_host_tool(
            "staged_gate_addition_is_refused_as_tracked_mutation_but_bytes_remain_untracked",
            &["python3"],
        ) {
            return;
        }
        let fixture = three_unit_fixture();
        let before = files(fixture.repository.path()).expect("before files");
        let log = GateLog::new();
        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(gate_options(
                    &fixture,
                    &log,
                    GateConfig {
                        staged_add: Some(1),
                        ..GateConfig::default()
                    },
                )),
                ..ApplyOptions::default()
            },
        )
        .expect_err("staged gate addition must fail gate isolation");

        assert_eq!(error.exit_code(), 3);
        assert_eq!(error.code(), "gate.dirtied_working_copy");
        assert!(error.findings.iter().any(|finding| {
            finding.code == "gate.dirtied_working_copy"
                && finding.path.as_deref() == Some("gate-added.txt")
        }));
        let gate = error.gate.expect("gate report");
        assert!(gate.restored);
        assert!(
            gate.untracked
                .iter()
                .any(|path| path == Path::new("gate-added.txt"))
        );
        assert!(error.findings.iter().any(|finding| {
            finding.code == "gate.untracked_output"
                && finding.path.as_deref() == Some("gate-added.txt")
        }));
        assert_eq!(
            fs::read(fixture.repository.path().join("gate-added.txt")).expect("addition"),
            b"gate addition\n"
        );
        let mut expected = before;
        expected.insert(PathBuf::from("gate-added.txt"), b"gate addition\n".to_vec());
        assert_original_checkout(&fixture, &expected);
        let status = fixture
            .repository
            .git(&["status", "--porcelain=v1"])
            .expect("status");
        assert!(
            status
                .lines()
                .any(|line| line.starts_with("?? ") && line.ends_with("gate-added.txt"))
        );
        assert_eq!(log.stages(), vec![0, 4, 1]);
    }

    #[test]
    fn unrelated_untracked_gate_output_is_reported_and_publication_is_allowed() {
        if gitmonger_fixtures::skip_without_host_tool(
            "unrelated_untracked_gate_output_is_reported_and_publication_is_allowed",
            &["python3"],
        ) {
            return;
        }
        let fixture = three_unit_fixture();
        let log = GateLog::new();
        let report = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(gate_options(
                    &fixture,
                    &log,
                    GateConfig {
                        output: Some(1),
                        ..GateConfig::default()
                    },
                )),
                ..ApplyOptions::default()
            },
        )
        .expect("untracked gate output");

        assert!(report.applied);
        let gate = report.gate.expect("gate report");
        assert!(gate.restored);
        assert!(
            gate.untracked
                .iter()
                .any(|path| path == Path::new("gate-output.txt"))
        );
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "gate.untracked_output")
        );
        assert_eq!(
            fs::read(fixture.repository.path().join("gate-output.txt")).expect("output"),
            b"gate output\n"
        );
        assert_eq!(
            fixture.repository.head_oid().expect("published head"),
            report.head
        );
        assert_eq!(log.stages(), vec![0, 4, 1, 2, 3]);
    }

    #[cfg(unix)]
    #[test]
    fn a_gate_that_leaves_a_process_holding_its_output_cannot_hang_apply() {
        let fixture = three_unit_fixture();
        let started = Instant::now();
        let report = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(GateOptions {
                    argv: vec![
                        "sh".to_owned(),
                        "-c".to_owned(),
                        "sleep 60 & echo gate passed".to_owned(),
                    ],
                    keep_going: false,
                    cache: CacheMode::Bypass,
                    timeout: None,
                }),
                ..ApplyOptions::default()
            },
        )
        .expect("daemonising gate");

        // Five gate runs (base, target, three units), each bounded by the
        // drain grace rather than by the sleeping grandchild.
        assert!(started.elapsed() < Duration::from_secs(45));
        assert!(report.applied);
        let gate = report.gate.expect("gate report");
        assert!(gate.restored);
        let orphaned = report
            .findings
            .iter()
            .filter(|finding| finding.code == "gate.orphaned_output")
            .count();
        assert_eq!(orphaned, 5, "{:?}", report.findings);
        assert!(
            !fixture
                .repository
                .path()
                .join(".git/gitmonger-gate.lock")
                .exists()
        );
    }

    fn timed_gate(script: &str, timeout: Duration) -> GateOptions {
        GateOptions {
            argv: vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()],
            keep_going: false,
            cache: CacheMode::Bypass,
            timeout: Some(timeout),
        }
    }

    #[test]
    fn a_unit_gate_past_its_timeout_fails_the_unit_and_restores_the_branch() {
        let fixture = three_unit_fixture();
        let before_head = fixture.repository.head_oid().expect("head before apply");
        let started = Instant::now();
        // Only unit 1 has the target `a.txt` beside the base `b.txt`.
        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(timed_gate(
                    "if grep -q target-a a.txt && grep -q base-b b.txt; then sleep 60; fi",
                    Duration::from_secs(2),
                )),
                ..ApplyOptions::default()
            },
        )
        .expect_err("a timed-out unit must fail apply");

        assert!(started.elapsed() < Duration::from_secs(30));
        assert_eq!(error.code(), "gate.failed");
        assert_eq!(error.exit_code(), 3);
        let timeout = error
            .findings
            .iter()
            .find(|finding| finding.code == "gate.timeout")
            .expect("gate.timeout finding");
        assert_eq!(timeout.severity, Severity::Warn);
        assert_eq!(timeout.unit, Some(1));
        let failure = error
            .findings
            .iter()
            .find(|finding| finding.code == "gate.failed")
            .expect("gate.failed finding");
        assert_eq!(failure.unit, Some(1));
        assert!(
            failure.message.contains("timed out after 2 s"),
            "{failure:?}"
        );
        assert!(
            !error
                .findings
                .iter()
                .any(|finding| finding.code == "gate.repair_hint"),
            "{:?}",
            error.findings
        );
        let gate = error.gate.as_ref().expect("gate report");
        assert!(gate.restored);
        assert_eq!(
            fixture.repository.head_oid().expect("head after apply"),
            before_head
        );
        assert!(
            !fixture
                .repository
                .path()
                .join(".git/gitmonger-gate.lock")
                .exists()
        );
    }

    #[test]
    fn a_baseline_gate_past_its_timeout_exits_as_a_baseline_failure() {
        let fixture = three_unit_fixture();
        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(timed_gate("sleep 60", Duration::from_millis(500))),
                ..ApplyOptions::default()
            },
        )
        .expect_err("a timed-out baseline must fail apply");

        assert_eq!(error.code(), "gate.base_failed");
        assert_eq!(error.exit_code(), 5);
        let timeout = error
            .findings
            .iter()
            .find(|finding| finding.code == "gate.timeout")
            .expect("gate.timeout finding");
        assert_eq!(timeout.unit, None);
        assert!(timeout.message.contains("500 ms"), "{timeout:?}");
        let runs = &error.gate.as_ref().expect("gate report").runs;
        assert_eq!(runs.len(), 1, "no gate may run after a failed baseline");
    }

    #[test]
    fn dirty_working_copy_is_rejected_before_persistent_gate_writes() {
        let fixture = three_unit_fixture();
        let log = GateLog::new();
        let before_refs = refs(&fixture.repository);
        let before_objects = objects(&fixture.repository);
        fixture
            .repository
            .write_file("a.txt", b"dirty before apply\n")
            .expect("dirty tracked file");
        let before_files = files(fixture.repository.path()).expect("dirty files");

        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(gate_options(&fixture, &log, GateConfig::default())),
                ..ApplyOptions::default()
            },
        )
        .expect_err("dirty repository");

        assert_eq!(error.code(), "plan.invalid");
        assert_eq!(error.exit_code(), 5);
        assert!(
            error
                .findings
                .iter()
                .any(|finding| finding.code == "repo.dirty")
        );
        assert!(error.gate.is_none());
        assert_eq!(refs(&fixture.repository), before_refs);
        assert_eq!(objects(&fixture.repository), before_objects);
        assert_eq!(
            files(fixture.repository.path()).expect("after files"),
            before_files
        );
        assert_eq!(log.stages(), [] as [i32; 0]);
    }

    #[test]
    fn dry_run_validates_gate_but_executes_nothing_and_keeps_repository_bytes() {
        let fixture = three_unit_fixture();
        let log = GateLog::new();
        let before_refs = refs(&fixture.repository);
        let before_objects = objects(&fixture.repository);
        let before_files = files(fixture.repository.path()).expect("before files");

        let report = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                gate: Some(gate_options(&fixture, &log, GateConfig::default())),
                ..ApplyOptions::default()
            },
        )
        .expect("dry run");

        assert!(!report.applied);
        assert!(report.gate.is_none());
        assert_eq!(refs(&fixture.repository), before_refs);
        assert_eq!(objects(&fixture.repository), before_objects);
        assert_eq!(
            files(fixture.repository.path()).expect("after files"),
            before_files
        );
        assert_eq!(log.stages(), [] as [i32; 0]);
    }

    #[test]
    fn invalid_argv_is_rejected_before_persistent_refs_or_objects() {
        let fixture = three_unit_fixture();
        let before_refs = refs(&fixture.repository);
        let before_objects = objects(&fixture.repository);
        let before_files = files(fixture.repository.path()).expect("before files");

        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(GateOptions {
                    argv: Vec::new(),
                    keep_going: false,
                    cache: CacheMode::Bypass,
                    timeout: None,
                }),
                ..ApplyOptions::default()
            },
        )
        .expect_err("empty gate argv");

        assert_eq!(error.code(), "usage");
        assert_eq!(error.exit_code(), 1);
        assert!(error.gate.is_none());
        assert_eq!(refs(&fixture.repository), before_refs);
        assert_eq!(objects(&fixture.repository), before_objects);
        assert_eq!(
            files(fixture.repository.path()).expect("after files"),
            before_files
        );
    }

    #[test]
    fn gate_branch_move_refuses_to_overwrite_the_moved_branch() {
        if gitmonger_fixtures::skip_without_host_tool(
            "gate_branch_move_refuses_to_overwrite_the_moved_branch",
            &["python3"],
        ) {
            return;
        }
        let fixture = three_unit_fixture();
        let log = GateLog::new();
        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(gate_options(
                    &fixture,
                    &log,
                    GateConfig {
                        move_branch: Some(1),
                        ..GateConfig::default()
                    },
                )),
                ..ApplyOptions::default()
            },
        )
        .expect_err("moved branch must not be overwritten");

        assert_eq!(error.exit_code(), 5);
        assert_eq!(error.code(), "repo.branch_moved");
        assert_eq!(
            fixture
                .repository
                .rev_parse("refs/heads/main")
                .expect("moved branch"),
            fixture.base
        );
        assert_ne!(
            fixture
                .repository
                .rev_parse("refs/heads/main")
                .expect("branch"),
            fixture.target
        );
        assert_eq!(log.stages(), vec![0, 4, 1]);
    }

    #[test]
    fn unexpected_gate_checkout_stops_without_restoring_foreign_head_or_bytes() {
        if gitmonger_fixtures::skip_without_host_tool(
            "unexpected_gate_checkout_stops_without_restoring_foreign_head_or_bytes",
            &["python3"],
        ) {
            return;
        }
        let fixture = three_unit_fixture();
        let before = files(fixture.repository.path()).expect("before files");
        let log = GateLog::new();
        let error = gitmonger_core::apply(
            fixture.repository.path(),
            &plan(&fixture),
            &ApplyOptions {
                write: true,
                gate: Some(gate_options(
                    &fixture,
                    &log,
                    GateConfig {
                        foreign_checkout: true,
                        ..GateConfig::default()
                    },
                )),
                ..ApplyOptions::default()
            },
        )
        .expect_err("unexpected gate checkout must stop the session");

        assert_eq!(error.exit_code(), 5);
        assert_eq!(error.code(), "repo.head_changed");
        assert!(
            error
                .findings
                .iter()
                .any(|finding| finding.code == "repo.head_changed")
        );
        let gate = error.gate.expect("gate report");
        assert!(!gate.restored);
        assert_eq!(gate.runs.len(), 1);
        assert!(matches!(gate.runs[0].stage, GateStage::Base));
        assert!(
            gate.runs[0]
                .result
                .as_ref()
                .is_some_and(|result| result.status.success)
        );
        assert_eq!(log.stages(), vec![0]);
        assert_eq!(
            fixture.repository.head_oid().expect("foreign HEAD"),
            fixture.target
        );
        assert!(
            fixture
                .repository
                .git(&["symbolic-ref", "--quiet", "HEAD"])
                .is_err()
        );
        assert_eq!(
            fixture
                .repository
                .rev_parse("refs/heads/main")
                .expect("original branch"),
            fixture.target
        );
        let mut expected = before;
        expected.insert(PathBuf::from("b.txt"), b"foreign checkout work\n".to_vec());
        assert_eq!(
            files(fixture.repository.path()).expect("foreign files"),
            expected
        );
    }
}
