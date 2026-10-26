use super::{Options, Overflow, Stream, interrupt};
#[cfg(target_os = "linux")]
use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

fn shell(script: &str) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", script]);
    command
}

fn process_exists(pid: &str) -> bool {
    Command::new("sh")
        .args(["-c", "kill -0 \"$1\" 2>/dev/null", "gitmonger-test", pid])
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether `pid` is gone or a zombie awaiting its new parent's reap.
#[cfg(target_os = "linux")]
fn ended(pid: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat
                .rsplit_once(") ")
                .and_then(|(_, rest)| rest.split_whitespace().next().map(str::to_owned)),
            Err(source) if proc_error_proves_exit(pid, source.kind()) => return true,
            Err(_) => None,
        };
        match state.as_deref() {
            Some(state) if proc_state_proves_exit(Some(state)) => return true,
            Some(_) | None if Instant::now() >= deadline => return false,
            Some(_) | None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

#[cfg(target_os = "linux")]
fn proc_state_proves_exit(state: Option<&str>) -> bool {
    matches!(state, Some("Z" | "X"))
}

#[cfg(target_os = "linux")]
fn proc_error_proves_exit(pid: &str, kind: io::ErrorKind) -> bool {
    if kind != io::ErrorKind::NotFound || !std::path::Path::new("/proc").exists() {
        return false;
    }
    matches!(
        std::path::Path::new("/proc").join(pid).try_exists(),
        Ok(false)
    )
}

#[cfg(target_os = "linux")]
#[test]
fn unknown_proc_evidence_does_not_prove_exit() {
    assert!(!proc_state_proves_exit(None));
    assert!(!proc_error_proves_exit(
        "self",
        io::ErrorKind::PermissionDenied
    ));
    assert!(!proc_error_proves_exit("self", io::ErrorKind::NotFound));
    assert!(proc_error_proves_exit("not-a-pid", io::ErrorKind::NotFound));
    assert!(proc_state_proves_exit(Some("Z")));
    assert!(proc_state_proves_exit(Some("X")));
    assert!(!proc_state_proves_exit(Some("S")));
}

#[test]
fn first_observed_stderr_overflow_is_not_replaced_by_stdout() {
    let first = AtomicU8::new(0);
    super::supervisor::record_overflow(&first, Stream::Stderr);
    super::supervisor::record_overflow(&first, Stream::Stdout);
    assert_eq!(
        super::supervisor::stream_for_overflow(first.load(Ordering::Acquire)),
        Some(Stream::Stderr)
    );
}

#[test]
fn captures_both_streams_and_the_raw_status() {
    let outcome = super::run(
        shell("printf out; printf err >&2; exit 3"),
        &Options::new(16, 16),
    )
    .expect("supervised shell");
    assert_eq!(outcome.status.code(), Some(3));
    assert_eq!(outcome.stdout.bytes, b"out");
    assert_eq!(outcome.stderr.bytes, b"err");
    assert!(!outcome.stdout.truncated && !outcome.stderr.truncated);
    assert!(!outcome.timed_out && !outcome.orphaned);
    assert_eq!(outcome.overflowed, None);
}

#[test]
fn truncation_keeps_the_prefix_and_drains_the_rest() {
    let outcome = super::run(
        shell("head -c 100000 /dev/zero | tr '\\0' x; printf done >&2"),
        &Options::new(10, 64),
    )
    .expect("verbose shell");
    assert!(outcome.status.success());
    assert_eq!(outcome.stdout.bytes, b"xxxxxxxxxx");
    assert!(outcome.stdout.truncated);
    assert_eq!(outcome.stderr.bytes, b"done");
    assert_eq!(outcome.overflowed, None);
}

#[test]
fn a_stopping_limit_kills_the_child_and_names_the_stream() {
    let options = Options {
        overflow: Overflow::Stop,
        ..Options::new(1024, 1024)
    };
    let started = Instant::now();
    let outcome = super::run(
        shell("printf start >&2; while :; do printf x; done"),
        &options,
    )
    .expect("endless writer");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(outcome.overflowed, Some(Stream::Stdout));
    assert_eq!(outcome.stdout.bytes.len(), 1024);
    assert!(!outcome.status.success());
    assert_eq!(outcome.stderr.bytes, b"start");
}

#[test]
fn a_deadline_kills_the_whole_group() {
    let options = Options {
        deadline: Some(Duration::from_millis(100)),
        ..Options::new(64, 64)
    };
    let started = Instant::now();
    let outcome = super::run(
        shell("printf child-ready >&2; sleep 30 & echo $!; wait"),
        &options,
    )
    .expect("sleeping shell");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(outcome.timed_out);
    assert!(!outcome.status.success());
    assert_eq!(outcome.stderr.bytes, b"child-ready");
    #[cfg(target_os = "linux")]
    {
        let pid = String::from_utf8(outcome.stdout.bytes).expect("pid text");
        assert!(
            ended(pid.trim()),
            "the grandchild {pid} survived the timeout"
        );
    }
}

// The only test in this binary that touches the process-wide interrupt
// state; every other run here is not interruptible.
#[test]
fn an_interrupt_request_stops_only_interruptible_runs() {
    assert!(interrupt::immediate().load(Ordering::Acquire));
    let outer = interrupt::Section::enter();
    let inner = interrupt::Section::enter();
    drop(inner);
    assert!(!interrupt::immediate().load(Ordering::Acquire));
    drop(outer);
    assert!(interrupt::immediate().load(Ordering::Acquire));

    interrupt::clear();
    let plain = super::run(shell("sleep 0.2; echo done"), &Options::new(64, 64));
    let marker = tempfile::NamedTempFile::new().expect("PID marker file");
    let marker_path = marker.path().to_owned();
    let started = Instant::now();
    let requester_path = marker_path.clone();
    let requester = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(contents) = std::fs::read_to_string(&requester_path) {
                let pid = contents.trim();
                if pid.parse::<u32>().is_ok() && process_exists(pid) {
                    interrupt::request().store(2, Ordering::Release);
                    return true;
                }
            }
            if Instant::now() >= deadline {
                interrupt::request().store(2, Ordering::Release);
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let mut command = shell(
        "sleep 30 & child=$!; printf '%s\\n' \"$child\" > \"$GITMONGER_TEST_PID_FILE\"; wait",
    );
    command.env("GITMONGER_TEST_PID_FILE", &marker_path);
    let stopped = super::run(
        command,
        &Options {
            interruptible: true,
            ..Options::new(64, 64)
        },
    );
    let marker_ready = requester.join().expect("interrupt requester");
    assert_eq!(interrupt::requested(), Some(2));
    interrupt::clear();
    assert_eq!(interrupt::requested(), None);
    assert!(marker_ready, "child PID marker did not become live in time");

    let plain = plain.expect("uninterruptible shell");
    assert!(plain.status.success());
    assert!(!plain.interrupted);
    assert_eq!(plain.stdout.bytes, b"done\n");
    let stopped = stopped.expect("interruptible shell");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(stopped.interrupted);
    assert!(!stopped.timed_out);
    assert!(!stopped.status.success());
    #[cfg(target_os = "linux")]
    {
        let pid = std::fs::read_to_string(marker.path()).expect("child PID marker");
        assert!(
            ended(pid.trim()),
            "the grandchild {pid} survived the interrupt"
        );
    }
}

#[test]
fn a_grandchild_holding_the_pipes_cannot_hang_the_run() {
    let options = Options {
        drain_grace: Duration::from_millis(200),
        ..Options::new(64, 64)
    };
    let started = Instant::now();
    let outcome = super::run(shell("sleep 30 & echo $!"), &options).expect("daemonising shell");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(outcome.status.success());
    assert!(outcome.orphaned);
    assert!(!outcome.timed_out);
    #[cfg(target_os = "linux")]
    {
        let pid = String::from_utf8(outcome.stdout.bytes).expect("pid text");
        assert!(ended(pid.trim()), "the grandchild {pid} survived the run");
    }
}

#[test]
fn a_descendant_outside_the_group_is_cut_off_after_the_grace() {
    let Some(setsid) = which("setsid") else {
        return;
    };
    let options = Options {
        drain_grace: Duration::from_millis(200),
        ..Options::new(64, 64)
    };
    let started = Instant::now();
    let outcome = super::run(shell(&format!("{setsid} sleep 3 & echo started")), &options)
        .expect("escaping shell");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(outcome.orphaned);
    assert_eq!(outcome.stdout.bytes, b"started\n");
}

fn which(program: &str) -> Option<String> {
    let output = Command::new("sh")
        .args(["-c", &format!("command -v {program}")])
        .output()
        .ok()?;
    let path = String::from_utf8(output.stdout).ok()?;
    let path = path.trim();
    if output.status.success() && !path.is_empty() {
        Some(path.to_owned())
    } else {
        None
    }
}

#[test]
fn a_spawn_failure_is_an_error() {
    let error = super::run(
        Command::new("/nonexistent/gitmonger-test-program"),
        &Options::new(1, 1),
    )
    .expect_err("missing program");
    assert!(matches!(error, super::Error::Spawn { .. }), "{error}");
}
