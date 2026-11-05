//! Bounded subprocess capture for fixtures.
//!
//! Fixtures sit below `gitmonger_vcs` in the dependency graph, so they cannot
//! use its supervisor. [`capture`] replaces `Command::output`, which waits
//! forever and keeps all output: it runs the command in its own process group,
//! limits the bytes kept from each stream and the time spent, and kills the
//! group when either limit is reached. A descendant that keeps a pipe open
//! after the direct child exits counts as a hang and meets the same deadline.

use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// Bounds on one captured subprocess.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// Time allowed for the process to exit and close its output.
    pub(crate) timeout: Duration,
    /// Bytes kept from each of stdout and stderr.
    pub(crate) max_output_bytes: u64,
}

/// Bounds for fixed Git commands; output covers the 100 MiB fixture blob.
pub(crate) const GIT_LIMITS: Limits = Limits {
    timeout: Duration::from_secs(300),
    max_output_bytes: 256 * 1024 * 1024,
};
/// Bounds for Cargo checks of small fixture crates.
#[cfg(test)]
pub(crate) const CARGO_LIMITS: Limits = Limits {
    timeout: Duration::from_secs(900),
    max_output_bytes: 16 * 1024 * 1024,
};

/// How often to look for the exit of a child that closed its output.
const EXIT_POLL: Duration = Duration::from_millis(1);

/// One finished output stream.
struct Drained {
    is_stdout: bool,
    bytes: io::Result<Vec<u8>>,
}

/// Run `command`, feed it `input`, and return its bounded output.
///
/// A non-zero exit is a normal result, as with `Command::output`.
///
/// # Errors
///
/// Returns an error with [`io::ErrorKind::TimedOut`] after the timeout, or
/// another I/O error when a stream exceeds its limit or the process cannot be
/// run. The process group has been killed in both limit cases.
pub(crate) fn capture(command: &mut Command, limits: Limits, input: &[u8]) -> io::Result<Output> {
    let deadline = Instant::now() + limits.timeout;
    isolate(command);
    let stdin = if input.is_empty() {
        Stdio::null()
    } else {
        Stdio::piped()
    };
    let mut child = command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = collect(&mut child, limits, deadline, input);
    if result.is_err() {
        terminate(&mut child);
    }
    result
}

fn collect(
    child: &mut Child,
    limits: Limits,
    deadline: Instant,
    input: &[u8],
) -> io::Result<Output> {
    if let Some(mut stdin) = child.stdin.take() {
        let input = input.to_vec();
        // A child that stops reading reports itself through its exit status.
        thread::spawn(move || drop(stdin.write_all(&input)));
    }
    let (sender, receiver) = mpsc::channel();
    let missing = || io::Error::other("child output pipe is unavailable");
    let stdout = child.stdout.take().ok_or_else(missing)?;
    let stderr = child.stderr.take().ok_or_else(missing)?;
    drain(stdout, true, limits.max_output_bytes, sender.clone());
    drain(stderr, false, limits.max_output_bytes, sender);
    let mut output = (Vec::new(), Vec::new());
    for _ in 0..2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let drained = receiver
            .recv_timeout(remaining)
            .map_err(|_| timed_out(limits))?;
        let bytes = drained.bytes?;
        if drained.is_stdout {
            output.0 = bytes;
        } else {
            output.1 = bytes;
        }
    }
    let status = wait_until(child, limits, deadline)?;
    Ok(Output {
        status,
        stdout: output.0,
        stderr: output.1,
    })
}

/// Read one stream on its own thread so the deadline can outlive a blocked read.
fn drain(stream: impl Read + Send + 'static, is_stdout: bool, limit: u64, sender: Sender<Drained>) {
    thread::spawn(move || {
        let bytes = read_limited(stream, limit);
        // The receiver is gone once the caller has already given up.
        drop(sender.send(Drained { is_stdout, bytes }));
    });
}

fn read_limited(stream: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut limited = stream.take(limit.saturating_add(1));
    limited.read_to_end(&mut bytes)?;
    if limited.limit() == 0 {
        return Err(io::Error::other(format!(
            "child output exceeds {limit} bytes"
        )));
    }
    Ok(bytes)
}

fn wait_until(child: &mut Child, limits: Limits, deadline: Instant) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(timed_out(limits));
        }
        thread::sleep(EXIT_POLL);
    }
}

fn timed_out(limits: Limits) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("child did not finish within {:?}", limits.timeout),
    )
}

#[cfg(unix)]
fn isolate(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    command.process_group(0);
}

#[cfg(not(unix))]
fn isolate(_command: &mut Command) {}

/// Kill the process group and reap the direct child, best effort.
fn terminate(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    drop(child.kill());
    drop(child.wait());
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::io::ErrorKind;
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::{Limits, capture};

    const QUICK: Limits = Limits {
        timeout: Duration::from_millis(300),
        max_output_bytes: 1024,
    };
    const ROOMY: Limits = Limits {
        timeout: Duration::from_secs(30),
        max_output_bytes: 1024,
    };

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    /// Return whether the pid recorded in `file` still names a live process.
    fn recorded_process_alive(file: &Path) -> bool {
        fs::read_to_string(file).is_ok_and(|pid| Path::new("/proc").join(pid.trim()).exists())
    }

    #[test]
    fn returns_streams_and_a_failing_status() {
        let output = capture(&mut shell("echo out; echo err >&2; exit 3"), ROOMY, b"")
            .expect("bounded command");
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
        assert_eq!(output.status.code(), Some(3));
    }

    #[test]
    fn feeds_input_to_the_child() {
        let output = capture(&mut shell("cat"), ROOMY, b"fed\n").expect("bounded command");
        assert_eq!(output.stdout, b"fed\n");
    }

    #[test]
    fn output_at_the_limit_is_kept() {
        let script = "head -c 1024 /dev/zero";
        let output = capture(&mut shell(script), ROOMY, b"").expect("bounded command");
        assert_eq!(output.stdout.len(), 1024);
    }

    #[test]
    fn overflowing_output_is_refused_without_waiting_for_the_child() {
        let started = Instant::now();
        let error = capture(&mut shell("yes"), ROOMY, b"").expect_err("overflow");
        assert!(error.to_string().contains("exceeds 1024 bytes"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_hang_times_out_and_kills_the_process_group() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let file = directory.path().join("pid");
        let script = format!("sleep 60 & echo $! > {}; wait", file.display());
        let started = Instant::now();
        let error = capture(&mut shell(&script), QUICK, b"").expect_err("hang");
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(file.exists(), "the descendant was never started");
        let deadline = Instant::now() + Duration::from_secs(5);
        while recorded_process_alive(&file) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!recorded_process_alive(&file), "descendant survived");
    }

    #[test]
    fn a_child_that_closes_its_output_still_meets_the_deadline() {
        let error =
            capture(&mut shell("exec >&- 2>&-; sleep 60"), QUICK, b"").expect_err("silent hang");
        assert_eq!(error.kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn a_descendant_holding_the_pipe_meets_the_deadline() {
        let error = capture(&mut shell("sleep 60 &"), QUICK, b"").expect_err("held pipe");
        assert_eq!(error.kind(), ErrorKind::TimedOut);
    }
}
