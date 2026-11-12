//! Managed interruption of a gated apply at the process boundary.
#![forbid(unsafe_code)]

#[cfg(unix)]
mod tests {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Command, Output, Stdio};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use gitmonger_fixtures::{GitRepository, blob_fixture};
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

    fn two_unit_repository() -> TestResult<(GitRepository, String, String)> {
        const BASE_TIMESTAMP: i64 = 1_700_000_000;

        let repository = GitRepository::new()?;
        repository.write_file("README.md", b"base\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", BASE_TIMESTAMP)?;
        repository.write_file("src/first.rs", b"pub fn first() {}\n")?;
        repository.write_file("src/second.rs", b"pub fn second() {}\n")?;
        repository.add_all()?;
        let target = repository.commit_at("two-unit target", BASE_TIMESTAMP + 1)?;
        Ok((repository, base, target))
    }

    fn two_unit_plan(base: &str, target: &str) -> TestResult<tempfile::NamedTempFile> {
        let file = tempfile::NamedTempFile::with_suffix(".toml")?;
        let text = format!(
            r#"[meta]
target = "{target}"
base = "{base}"

[policy]
sign = false

[[unit]]
message = "first unit"
paths = ["src/first.rs"]

[[unit]]
message = "second unit"
paths = ["src/second.rs"]
"#
        );
        std::fs::write(file.path(), text)?;
        Ok(file)
    }

    fn alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn group_alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", "--", &format!("-{pid}")])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn git(repository: &Path, args: &[&str]) -> TestResult<String> {
        let output = Command::new("git")
            .current_dir(repository)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {args:?} failed with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    fn public_refs(refs: &str) -> Vec<&str> {
        refs.lines()
            .filter(|reference| {
                !reference.starts_with("refs/gitmonger/run/")
                    && !reference.starts_with("refs/gitmonger/backup/")
            })
            .collect()
    }

    fn refs_with_prefix<'a>(refs: &'a str, prefix: &str) -> Vec<&'a str> {
        refs.lines()
            .filter(|reference| reference.starts_with(prefix))
            .collect()
    }

    struct OwnedTestChild {
        child: Child,
        gate_pid_file: std::path::PathBuf,
        armed: bool,
    }

    impl OwnedTestChild {
        fn spawn(mut command: Command, gate_pid_file: &Path) -> TestResult<Self> {
            command.process_group(0);
            Ok(Self {
                child: command.spawn()?,
                gate_pid_file: gate_pid_file.to_path_buf(),
                armed: true,
            })
        }

        fn cleanup(&mut self) {
            if !self.armed {
                return;
            }
            let cli_pid = self.child.id();
            if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                self.armed = false;
                return;
            }

            if let Ok(contents) = std::fs::read_to_string(&self.gate_pid_file)
                && let Some(gate_pid) = contents
                    .split_whitespace()
                    .next()
                    .and_then(|pid| pid.parse::<u32>().ok())
                && gate_group_is_owned_by(gate_pid, cli_pid)
            {
                kill_process_group(gate_pid);
            }
            let _ = Command::new("kill")
                .args(["-INT", &cli_pid.to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                    self.armed = false;
                    return;
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }

            kill_process_group(cli_pid);
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.armed = false;
        }
    }

    impl Drop for OwnedTestChild {
        fn drop(&mut self) {
            self.cleanup();
        }
    }

    fn gate_group_is_owned_by(gate_pid: u32, cli_pid: u32) -> bool {
        let Ok(output) = Command::new("ps")
            .args(["-o", "ppid=", "-o", "pgid=", "-p", &gate_pid.to_string()])
            .output()
        else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        let fields = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        fields.len() == 2 && fields[0] == cli_pid.to_string() && fields[1] == gate_pid.to_string()
    }

    fn kill_process_group(pid: u32) {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .status();
    }

    fn spawn_apply(
        repository: &Path,
        plan: &Path,
        gate: &str,
        gate_pid_file: &Path,
    ) -> TestResult<OwnedTestChild> {
        let plan = plan.to_str().ok_or("non-UTF-8 plan path")?;
        let mut command = Command::new(env!("CARGO_BIN_EXE_gitmonger"));
        command
            .current_dir(repository)
            .args([
                "apply",
                plan,
                "--gate",
                gate,
                "--apply",
                "--no-gate-cache",
                "--format",
                "json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        OwnedTestChild::spawn(command, gate_pid_file)
    }

    /// Wait for the child while draining its pipes, so a large report cannot
    /// block it on a full pipe.
    fn wait_with_deadline(mut child: OwnedTestChild, limit: Duration) -> TestResult<Output> {
        fn drain(mut pipe: impl Read + Send + 'static) -> JoinHandle<std::io::Result<Vec<u8>>> {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                pipe.read_to_end(&mut bytes).map(|_| bytes)
            })
        }
        let stdout = drain(child.child.stdout.take().ok_or("stdout is not piped")?);
        let stderr = drain(child.child.stderr.take().ok_or("stderr is not piped")?);
        let deadline = Instant::now() + limit;
        let status = loop {
            match child.child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(error) => {
                    child.cleanup();
                    let _ = stdout.join();
                    let _ = stderr.join();
                    return Err(error.into());
                }
            }
            if Instant::now() > deadline {
                child.cleanup();
                let _ = stdout.join();
                let _ = stderr.join();
                return Err("gitmonger did not stop after SIGINT".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let output = Output {
            status,
            stdout: stdout.join().map_err(|_| "stdout reader panicked")??,
            stderr: stderr.join().map_err(|_| "stderr reader panicked")??,
        };
        child.armed = false;
        Ok(output)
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

        let child =
            spawn_apply(repository, plan.path(), &gate, &pid_file).expect("gitmonger apply");
        let started = Instant::now();
        let gate_pid = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && text.ends_with('\n')
            {
                break text.trim().to_owned();
            }
            assert!(
                started.elapsed() <= Duration::from_secs(30),
                "the gate never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        };

        let signalled = Command::new("kill")
            .args(["-INT", &child.child.id().to_string()])
            .status()
            .expect("kill -INT");
        assert!(signalled.success(), "SIGINT delivery failed: {signalled}");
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
    fn unwinding_before_gate_readiness_cleans_cli_gate_and_descendant() {
        let (repository, base, target) = two_unit_repository().expect("two-unit repository");
        let plan = two_unit_plan(&base, &target).expect("two-unit plan");
        let scratch = tempfile::tempdir().expect("scratch directory");
        let gate = scratch.path().join("gate");
        let gate_pid_file = scratch.path().join("gate.pid");
        let descendant_pid_file = scratch.path().join("descendant.pid");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{gate_pid_file}'\nsleep 30 &\nprintf '%s\\n' \"$!\" > '{descendant_pid_file}'\nwait\n",
            gate_pid_file = gate_pid_file.to_str().expect("UTF-8 gate pid path"),
            descendant_pid_file = descendant_pid_file
                .to_str()
                .expect("UTF-8 descendant pid path"),
        );
        gitmonger_fixtures::write_executable(&gate, script.as_bytes()).expect("gate script");
        let repository_path = repository.path().to_path_buf();
        let plan_path = plan.path().to_path_buf();
        let gate_path = gate.to_str().expect("UTF-8 gate path").to_owned();
        let (process_sender, process_receiver) = std::sync::mpsc::channel::<(u32, u32, u32)>();
        let worker = std::thread::spawn(move || {
            let child = spawn_apply(&repository_path, &plan_path, &gate_path, &gate_pid_file)
                .expect("gitmonger apply");
            let cli_pid = child.child.id();
            let deadline = Instant::now() + Duration::from_secs(10);
            let (gate_pid, descendant_pid) = loop {
                if let (Ok(gate_text), Ok(descendant_text)) = (
                    std::fs::read_to_string(&gate_pid_file),
                    std::fs::read_to_string(&descendant_pid_file),
                ) && let (Ok(gate_pid), Ok(descendant_pid)) = (
                    gate_text.trim().parse::<u32>(),
                    descendant_text.trim().parse::<u32>(),
                ) && gate_pid > 0
                    && descendant_pid > 0
                {
                    break (gate_pid, descendant_pid);
                }
                assert!(
                    Instant::now() < deadline,
                    "gate process fixture did not start"
                );
                std::thread::sleep(Duration::from_millis(20));
            };
            let cli_pid_text = cli_pid.to_string();
            let gate_pid_text = gate_pid.to_string();
            let descendant_pid_text = descendant_pid.to_string();
            assert!(alive(&cli_pid_text));
            assert!(alive(&gate_pid_text));
            assert!(alive(&descendant_pid_text));
            process_sender
                .send((cli_pid, gate_pid, descendant_pid))
                .expect("send live process IDs to parent");
            // No readiness marker is ever published by this gate fixture.
            std::panic::panic_any("forced pre-readiness unwind");
        });

        let process_ids = process_receiver.recv_timeout(Duration::from_secs(12));
        let unwind = worker.join();
        assert!(
            process_ids.is_ok(),
            "worker did not report live process IDs: {process_ids:?}"
        );
        let panic = unwind.expect_err("the worker should unwind before readiness");
        assert_eq!(
            panic.downcast_ref::<&str>().copied(),
            Some("forced pre-readiness unwind"),
            "the fixture should unwind before readiness"
        );
        let (cli_pid, gate_pid, descendant_pid) = process_ids.expect("live process IDs");
        let cli_pid = cli_pid.to_string();
        let gate_pid = gate_pid.to_string();
        let descendant_pid = descendant_pid.to_string();
        let cleanup_deadline = Instant::now() + Duration::from_secs(5);
        while alive(&cli_pid)
            || alive(&gate_pid)
            || alive(&descendant_pid)
            || group_alive(&gate_pid)
        {
            assert!(
                Instant::now() < cleanup_deadline,
                "owned processes survived unwind: CLI={cli_pid}, gate={gate_pid}, descendant={descendant_pid}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn sigint_during_the_final_gate_invocation_still_publishes_nothing() {
        let (repository, base, target) = two_unit_repository().expect("two-unit repository");
        let repository_path = repository.path();
        let plan = two_unit_plan(&base, &target).expect("two-unit plan");
        let units = 2;
        // The base, target and two unit commits each run the gate once.
        let runs = units + 2;
        let scratch = tempfile::tempdir().expect("scratch directory");
        let gate = scratch.path().join("gate");
        let count = scratch.path().join("runs");
        let ready = scratch.path().join("ready");
        let ready_temp = scratch.path().join("ready.tmp");
        let release = scratch.path().join("release");
        let gate_pid_file = scratch.path().join("active-gate-pid");
        let gate_pid_temp = scratch.path().join("active-gate-pid.tmp");
        let script = format!(
            r#"#!/bin/sh
echo run >> '{count}'
printf '%s\n' "$$" > '{gate_pid_temp}'
mv '{gate_pid_temp}' '{gate_pid_file}'
if [ "$(wc -l < '{count}')" -eq {runs} ]; then
  printf '%s %s\n' "$$" "$PPID" > '{ready_temp}'
  mv '{ready_temp}' '{ready}'
  while [ ! -e '{release}' ]; do sleep 0.01; done
fi
rm -f '{gate_pid_file}'
exit 0
"#,
            count = count.to_str().expect("UTF-8 count path"),
            ready_temp = ready_temp.to_str().expect("UTF-8 ready temp path"),
            ready = ready.to_str().expect("UTF-8 ready path"),
            release = release.to_str().expect("UTF-8 release path"),
            gate_pid_temp = gate_pid_temp.to_str().expect("UTF-8 gate pid temp path"),
            gate_pid_file = gate_pid_file.to_str().expect("UTF-8 gate pid path"),
        );
        gitmonger_fixtures::write_executable(&gate, script.as_bytes()).expect("gate script");
        let head_before = git(repository_path, &["rev-parse", "HEAD"]).expect("git");
        let branch_before = git(repository_path, &["symbolic-ref", "HEAD"]).expect("git");
        let refs_before = git(
            repository_path,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .expect("git refs");

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut child = spawn_apply(
            repository_path,
            plan.path(),
            gate.to_str().expect("UTF-8 gate path"),
            &gate_pid_file,
        )
        .expect("gitmonger apply");
        let cli_pid = child.child.id();
        let gate_pid = wait_for_apply_gate_ready(&mut child, &ready, cli_pid, deadline)
            .expect("ready final apply gate");

        let signalled = Command::new("kill")
            .args(["-INT", &cli_pid.to_string()])
            .status()
            .expect("kill -INT apply");
        assert!(signalled.success(), "SIGINT delivery failed: {signalled}");
        std::fs::write(&release, b"signal sent\n").expect("release final gate");
        let output = wait_with_deadline(child, deadline.saturating_duration_since(Instant::now()))
            .expect("gitmonger output");

        let ran = std::fs::read_to_string(&count)
            .unwrap_or_else(|error| panic!("gate runs: {error}; CLI output: {output:?}"));
        assert_eq!(ran.lines().count(), runs, "{output:?}");
        assert!(
            !alive(&gate_pid),
            "the final gate {gate_pid} survived SIGINT"
        );
        assert_eq!(
            Observed::of(&output, repository_path).expect("observed state"),
            Observed::interrupted_without_publication(head_before, branch_before),
            "{output:?}"
        );
        let refs_after = git(
            repository_path,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .expect("git refs after apply");
        assert_eq!(public_refs(&refs_after), public_refs(&refs_before));
        assert_eq!(
            refs_with_prefix(&refs_after, "refs/gitmonger/backup/"),
            refs_with_prefix(&refs_before, "refs/gitmonger/backup/")
        );
        assert!(refs_with_prefix(&refs_after, "refs/gitmonger/run/").len() <= 1);
    }

    struct VerifyInterruptRun {
        child: Option<OwnedTestChild>,
        repository: GitRepository,
        _scratch: tempfile::TempDir,
        count: std::path::PathBuf,
        ready: std::path::PathBuf,
        release: std::path::PathBuf,
        signal: std::path::PathBuf,
        cli_pid: u32,
        head_before: String,
        branch_before: String,
        refs_before: String,
    }

    struct VerifyInterruptObservation {
        signal_event_fields: Vec<String>,
        gate_runs: usize,
        report: Value,
        exit: Option<i32>,
        observed: Observed,
        refs_after: String,
        gate_alive: bool,
    }

    fn setup_verify_interrupt() -> TestResult<VerifyInterruptRun> {
        let (repository, base, target) = two_unit_repository()?;
        let scratch = tempfile::tempdir()?;
        let gate = scratch.path().join("gate");
        let count = scratch.path().join("runs");
        let ready = scratch.path().join("ready");
        let ready_temp = scratch.path().join("ready.tmp");
        let release = scratch.path().join("release");
        let signal = scratch.path().join("signal");
        let gate_pid_file = scratch.path().join("active-gate-pid");
        let gate_pid_temp = scratch.path().join("active-gate-pid.tmp");
        let script = format!(
            r#"#!/bin/sh
echo run >> '{count}'
printf '%s\n' "$$" > '{gate_pid_temp}'
mv '{gate_pid_temp}' '{gate_pid_file}'
if [ "$(wc -l < '{count}')" -eq 3 ]; then
  printf '%s %s\n' "$$" "$PPID" > '{ready_temp}'
  mv '{ready_temp}' '{ready}'
  while [ ! -e '{release}' ]; do sleep 0.01; done
  kill -INT "$PPID"
  signal_status=$?
  printf '%s %s %s\n' "$$" "$PPID" "$signal_status" > '{signal}'
fi
rm -f '{gate_pid_file}'
exit 0
"#,
            count = count.to_str().ok_or("non-UTF-8 run-count path")?,
            ready_temp = ready_temp.to_str().ok_or("non-UTF-8 ready path")?,
            ready = ready.to_str().ok_or("non-UTF-8 readiness path")?,
            release = release.to_str().ok_or("non-UTF-8 release path")?,
            signal = signal.to_str().ok_or("non-UTF-8 signal path")?,
            gate_pid_temp = gate_pid_temp
                .to_str()
                .ok_or("non-UTF-8 gate pid temp path")?,
            gate_pid_file = gate_pid_file.to_str().ok_or("non-UTF-8 gate pid path")?,
        );
        gitmonger_fixtures::write_executable(&gate, script.as_bytes())?;
        let head_before = git(repository.path(), &["rev-parse", "HEAD"])?;
        let branch_before = git(repository.path(), &["symbolic-ref", "HEAD"])?;
        let refs_before = git(
            repository.path(),
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )?;
        let gate_path = gate.to_str().ok_or("non-UTF-8 gate path")?;
        let range = format!("{base}..{target}");
        let mut command = Command::new(env!("CARGO_BIN_EXE_gitmonger"));
        command
            .current_dir(repository.path())
            .args([
                "--format",
                "json",
                "verify",
                &range,
                "--against",
                &target,
                "--allow-unsigned",
                "--gate",
                gate_path,
                "--no-gate-cache",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = OwnedTestChild::spawn(command, &gate_pid_file)?;
        let cli_pid = child.child.id();
        Ok(VerifyInterruptRun {
            child: Some(child),
            repository,
            _scratch: scratch,
            count,
            ready,
            release,
            signal,
            cli_pid,
            head_before,
            branch_before,
            refs_before,
        })
    }

    fn wait_for_apply_gate_ready(
        child: &mut OwnedTestChild,
        ready: &Path,
        cli_pid: u32,
        deadline: Instant,
    ) -> TestResult<String> {
        let setup_deadline = deadline.min(Instant::now() + Duration::from_secs(20));
        let ready_event = loop {
            if let Ok(text) = std::fs::read_to_string(ready)
                && text.split_whitespace().count() == 2
            {
                break text;
            }
            if let Some(status) = child.child.try_wait()? {
                return Err(
                    format!("apply exited before the final gate was ready: {status}").into(),
                );
            }
            if Instant::now() >= setup_deadline {
                child.cleanup();
                return Err("the final apply gate never became ready".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut fields = ready_event.split_whitespace();
        let gate_pid = fields.next().ok_or("ready event omitted gate PID")?;
        let parent_pid = fields.next().ok_or("ready event omitted parent PID")?;
        if fields.next().is_some() || parent_pid != cli_pid.to_string() {
            return Err(format!("invalid final gate ready event: {ready_event:?}").into());
        }
        if !alive(gate_pid) {
            return Err("the final apply gate was not alive before SIGINT".into());
        }
        Ok(gate_pid.to_owned())
    }

    impl VerifyInterruptRun {
        fn release_ready_gate(&mut self) -> TestResult<String> {
            let setup_deadline = Instant::now() + Duration::from_secs(20);
            let child = self.child.as_mut().ok_or("verify child already taken")?;
            let ready_event = loop {
                if let Ok(text) = std::fs::read_to_string(&self.ready)
                    && text.split_whitespace().count() == 2
                {
                    break text;
                }
                if let Some(status) = child.child.try_wait()? {
                    return Err(format!("verify exited before gate readiness: {status}").into());
                }
                if Instant::now() >= setup_deadline {
                    return Err("the final verify gate never became ready".into());
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let mut fields = ready_event.split_whitespace();
            let gate_pid = fields.next().ok_or("ready event omitted gate PID")?;
            let parent_pid = fields.next().ok_or("ready event omitted parent PID")?;
            if fields.next().is_some() || parent_pid != self.cli_pid.to_string() {
                return Err(format!("invalid gate ready event: {ready_event:?}").into());
            }
            if !alive(gate_pid) {
                return Err("the final gate was not alive before SIGINT".into());
            }
            std::fs::write(&self.release, b"signal now\n")?;
            Ok(gate_pid.to_owned())
        }

        fn observation(
            &self,
            output: &Output,
            gate_pid: &str,
        ) -> TestResult<VerifyInterruptObservation> {
            let signal_event = std::fs::read_to_string(&self.signal)?;
            let signal_event_fields = signal_event.split_whitespace().map(str::to_owned).collect();
            let gate_runs = std::fs::read_to_string(&self.count)?.lines().count();
            let report: Value = serde_json::from_slice(&output.stdout)?;
            let observed = Observed::of(output, self.repository.path())?;
            let refs_after = git(
                self.repository.path(),
                &["for-each-ref", "--format=%(refname) %(objectname)"],
            )?;
            Ok(VerifyInterruptObservation {
                signal_event_fields,
                gate_runs,
                report,
                exit: output.status.code(),
                observed,
                refs_after,
                gate_alive: alive(gate_pid),
            })
        }
    }

    #[test]
    fn sigint_during_gated_verify_reports_interruption_and_exits_130() {
        let mut run = setup_verify_interrupt().expect("verify interrupt fixture");
        let gate_pid = run.release_ready_gate().expect("ready final gate");
        let child = run.child.take().expect("verify child");
        let output = wait_with_deadline(child, Duration::from_secs(20)).expect("verify output");
        let observed = run
            .observation(&output, &gate_pid)
            .expect("interrupted verify observation");
        assert_eq!(observed.signal_event_fields.len(), 3);
        assert_eq!(observed.signal_event_fields[0], gate_pid);
        assert_eq!(observed.signal_event_fields[1], run.cli_pid.to_string());
        assert_eq!(observed.signal_event_fields[2], "0");
        assert_eq!(observed.gate_runs, 3, "{output:?}");
        assert_eq!(observed.report["command"], "verify");
        assert_eq!(observed.report["ok"], false);
        assert!(
            observed.report["findings"]
                .as_array()
                .is_some_and(|findings| {
                    findings
                        .iter()
                        .any(|finding| finding["code"] == "gate.interrupted")
                })
        );
        assert_eq!(observed.report["gate"]["restored"], true);
        assert_eq!(observed.exit, Some(130), "{output:?}");
        assert_eq!(observed.observed.head, run.head_before);
        assert_eq!(observed.observed.branch, run.branch_before);
        assert!(observed.observed.clean);
        assert!(!observed.observed.locked);
        assert_eq!(observed.refs_after, run.refs_before);
        assert!(!observed.gate_alive, "the gate {gate_pid} survived verify");
    }
}
