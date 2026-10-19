//! Managed interruption of a gated apply at the process boundary.
#![forbid(unsafe_code)]

#[cfg(unix)]
mod tests {
    use std::io::Read;
    use std::path::Path;
    use std::process::{Child, Command, Output, Stdio};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use gitmonger_fixtures::blob_fixture;
    use serde_json::Value;

    type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

    /// Write the fixture's reference plan unsigned and return its unit count.
    fn plan_file(
        fixture: &gitmonger_fixtures::BlobFixture,
    ) -> TestResult<(tempfile::NamedTempFile, usize)> {
        let file = tempfile::NamedTempFile::with_suffix(".json")?;
        let mut plan =
            gitmonger::model::parse(fixture.reference_plan(), gitmonger::PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        std::fs::write(file.path(), gitmonger::model::to_json(&plan)?)?;
        Ok((file, plan.units.len()))
    }

    fn alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn git(repository: &Path, args: &[&str]) -> TestResult<String> {
        let output = Command::new("git")
            .current_dir(repository)
            .args(args)
            .output()?;
        Ok(String::from_utf8(output.stdout)?)
    }

    fn spawn_apply(repository: &Path, plan: &Path, gate: &str) -> TestResult<Child> {
        let plan = plan.to_str().ok_or("non-UTF-8 plan path")?;
        Ok(Command::new(env!("CARGO_BIN_EXE_gitmonger"))
            .current_dir(repository)
            .args(["apply", plan, "--gate", gate, "--apply", "--format", "json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?)
    }

    /// Wait for the child while draining its pipes, so a large report cannot
    /// block it on a full pipe.
    fn wait_with_deadline(mut child: Child, limit: Duration) -> TestResult<Output> {
        fn drain(mut pipe: impl Read + Send + 'static) -> JoinHandle<std::io::Result<Vec<u8>>> {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                pipe.read_to_end(&mut bytes).map(|_| bytes)
            })
        }
        let stdout = drain(child.stdout.take().ok_or("stdout is not piped")?);
        let stderr = drain(child.stderr.take().ok_or("stderr is not piped")?);
        let deadline = Instant::now() + limit;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                return Err("gitmonger did not stop after SIGINT".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        Ok(Output {
            status,
            stdout: stdout.join().map_err(|_| "stdout reader panicked")??,
            stderr: stderr.join().map_err(|_| "stderr reader panicked")??,
        })
    }

    /// What an apply left behind: its exit, report and checkout state.
    #[derive(Debug, PartialEq, Eq)]
    struct Observed {
        code: Option<i32>,
        ok: Value,
        interrupted: bool,
        head: String,
        branch: String,
        clean: bool,
        locked: bool,
    }

    impl Observed {
        fn of(output: &Output, repository: &Path) -> TestResult<Self> {
            let report: Value = serde_json::from_slice(&output.stdout)?;
            let findings = report["findings"].as_array().ok_or("findings")?;
            Ok(Self {
                code: output.status.code(),
                ok: report["ok"].clone(),
                interrupted: findings
                    .iter()
                    .any(|finding| finding["code"] == "gate.interrupted"),
                head: git(repository, &["rev-parse", "HEAD"])?,
                branch: git(repository, &["symbolic-ref", "HEAD"])?,
                clean: git(repository, &["status", "--porcelain"])?.is_empty(),
                locked: repository.join(".git/gitmonger-gate.lock").exists(),
            })
        }

        /// An apply that exited 130 with `gate.interrupted`, published nothing
        /// and left a clean, unlocked checkout on the original branch.
        fn interrupted_without_publication(head: String, branch: String) -> Self {
            Self {
                code: Some(130),
                ok: Value::Bool(false),
                interrupted: true,
                head,
                branch,
                clean: true,
                locked: false,
            }
        }
    }

    #[test]
    fn sigint_stops_the_gate_restores_the_branch_and_exits_130() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository().path();
        let (plan, _) = plan_file(&fixture).expect("plan file");
        let scratch = tempfile::tempdir().expect("scratch directory");
        let pid_file = scratch.path().join("gate.pid");
        let gate = format!(
            "sh -c 'echo $$ > {}; exec sleep 30'",
            pid_file.to_str().expect("UTF-8 pid path")
        );
        let head_before = git(repository, &["rev-parse", "HEAD"]).expect("git");
        let branch_before = git(repository, &["symbolic-ref", "HEAD"]).expect("git");

        let mut child = spawn_apply(repository, plan.path(), &gate).expect("gitmonger apply");
        let started = Instant::now();
        let gate_pid = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && text.ends_with('\n')
            {
                break text.trim().to_owned();
            }
            if started.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
                panic!("the gate never started: {:?}", child.wait_with_output());
            }
            std::thread::sleep(Duration::from_millis(20));
        };

        let signalled = Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .expect("kill -INT");
        assert!(signalled.success());
        let output = wait_with_deadline(child, Duration::from_secs(20)).expect("gitmonger output");

        assert_eq!(
            Observed::of(&output, repository).expect("observed state"),
            Observed::interrupted_without_publication(head_before, branch_before),
            "{output:?}"
        );
        assert!(
            !alive(&gate_pid),
            "the gate {gate_pid} survived the interrupt"
        );
    }

    #[test]
    fn sigint_during_the_last_passing_gate_still_publishes_nothing() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository().path();
        let (plan, units) = plan_file(&fixture).expect("plan file");
        // The base, the target and every unit run the gate once.
        let runs = units + 2;
        let scratch = tempfile::tempdir().expect("scratch directory");
        let gate = scratch.path().join("gate");
        let count = scratch.path().join("runs");
        let script = format!(
            "#!/bin/sh\necho run >> '{count}'\n\
             if [ \"$(wc -l < '{count}')\" -eq {runs} ]; then kill -INT \"$PPID\"; fi\n\
             exit 0\n",
            count = count.to_str().expect("UTF-8 count path"),
        );
        gitmonger_fixtures::write_executable(&gate, script.as_bytes()).expect("gate script");
        let head_before = git(repository, &["rev-parse", "HEAD"]).expect("git");
        let branch_before = git(repository, &["symbolic-ref", "HEAD"]).expect("git");

        let child = spawn_apply(
            repository,
            plan.path(),
            gate.to_str().expect("UTF-8 gate path"),
        )
        .expect("gitmonger apply");
        let output = wait_with_deadline(child, Duration::from_secs(60)).expect("gitmonger output");

        let ran = std::fs::read_to_string(&count).expect("run count");
        assert_eq!(ran.lines().count(), runs, "{output:?}");
        assert_eq!(
            Observed::of(&output, repository).expect("observed state"),
            Observed::interrupted_without_publication(head_before, branch_before),
            "{output:?}"
        );
    }
}
