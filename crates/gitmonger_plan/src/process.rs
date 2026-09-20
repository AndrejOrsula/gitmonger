//! Direct process execution used by the read-only Jujutsu resolver.
//!
//! This early baseline stops the directly invoked child on timeout or overflow.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::tempfile_in;
use thiserror::Error;

const MAX_STDOUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Failure while invoking the read-only Jujutsu command.
#[derive(Debug, Error)]
pub(crate) enum ProcessError {
    /// No command arguments were supplied.
    #[error("Jujutsu process argv is empty")]
    EmptyArgv,
    /// An operating-system operation failed.
    #[error("Jujutsu process operation failed while {operation}: {source}")]
    Io {
        /// Operation that failed.
        operation: &'static str,
        /// Underlying operating-system error.
        #[source]
        source: io::Error,
    },
    /// The process exceeded its deadline.
    #[error("Jujutsu process exceeded its {0:?} deadline")]
    Timeout(Duration),
    /// The process exceeded an output stream limit.
    #[error("Jujutsu process {stream} exceeded its {limit}-byte limit")]
    OutputLimit {
        /// Stream that exceeded its byte bound.
        stream: OutputStream,
        /// Maximum permitted stream length.
        limit: usize,
    },
    /// The process returned a failure status.
    #[error("Jujutsu process exited with {status}; stderr: {stderr}")]
    Exit {
        /// Raw operating-system status.
        status: ExitStatus,
        /// Bounded diagnostic text.
        stderr: String,
    },
}

/// Captured process output stream.
#[derive(Clone, Copy, Debug)]
pub(crate) enum OutputStream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}
impl std::fmt::Display for OutputStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        })
    }
}

pub(crate) fn run(
    repository: &Path,
    argv: &[String],
    timeout: Duration,
) -> Result<Vec<u8>, ProcessError> {
    let Some((executable, arguments)) = argv.split_first() else {
        return Err(ProcessError::EmptyArgv);
    };
    let directory = temporary_directory(repository)?;
    let mut stdout = temporary_file(&directory, "creating stdout")?;
    let mut stderr = temporary_file(&directory, "creating stderr")?;
    let stdout_child = stdout
        .try_clone()
        .map_err(|e| io_error("cloning stdout", e))?;
    let stderr_child = stderr
        .try_clone()
        .map_err(|e| io_error("cloning stderr", e))?;
    let mut command = Command::new(executable);
    command
        .args(arguments)
        .current_dir(repository)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_child))
        .stderr(Stdio::from(stderr_child));
    let mut child = command.spawn().map_err(|e| io_error("starting jj", e))?;
    let status = match wait_for_child(&mut child, &stdout, &stderr, timeout) {
        Ok(status) => status,
        Err(failure) => return abort_child(&mut child, failure),
    };
    let stdout = capture(&mut stdout, MAX_STDOUT_BYTES, OutputStream::Stdout)?;
    let stderr = capture(&mut stderr, MAX_STDERR_BYTES, OutputStream::Stderr)?;
    if !status.success() {
        return Err(ProcessError::Exit {
            status,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        });
    }
    Ok(stdout)
}

fn temporary_directory(repository: &Path) -> Result<PathBuf, ProcessError> {
    let repository = repository
        .canonicalize()
        .map_err(|e| io_error("resolving repository", e))?;
    let temp = std::env::temp_dir()
        .canonicalize()
        .map_err(|e| io_error("resolving temp directory", e))?;
    if temp.starts_with(&repository) {
        return Err(io_error(
            "selecting temp directory",
            io::Error::other("system temporary directory is inside the repository"),
        ));
    }
    Ok(temp)
}
fn temporary_file(directory: &Path, operation: &'static str) -> Result<File, ProcessError> {
    tempfile_in(directory).map_err(|e| io_error(operation, e))
}
fn file_len(file: &File) -> Result<u64, ProcessError> {
    file.metadata()
        .map(|metadata| metadata.len())
        .map_err(|e| io_error("checking output size", e))
}
fn wait_for_child(
    child: &mut Child,
    stdout: &File,
    stderr: &File,
    timeout: Duration,
) -> Result<ExitStatus, ProcessError> {
    let started = Instant::now();
    loop {
        check_limit(stdout, OutputStream::Stdout, MAX_STDOUT_BYTES)?;
        check_limit(stderr, OutputStream::Stderr, MAX_STDERR_BYTES)?;
        if let Some(status) = child
            .try_wait()
            .map_err(|e| io_error("waiting for jj", e))?
        {
            return Ok(status);
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            return Err(ProcessError::Timeout(timeout));
        }
        thread::sleep(POLL_INTERVAL.min(timeout.saturating_sub(elapsed)));
    }
}
fn check_limit(file: &File, stream: OutputStream, limit: usize) -> Result<(), ProcessError> {
    let limit_u64 = u64::try_from(limit).map_err(|_| {
        io_error(
            "converting output limit",
            io::Error::other("limit does not fit in u64"),
        )
    })?;
    if file_len(file)? > limit_u64 {
        return Err(ProcessError::OutputLimit { stream, limit });
    }
    Ok(())
}
fn capture(file: &mut File, limit: usize, stream: OutputStream) -> Result<Vec<u8>, ProcessError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| io_error("rewinding output", e))?;
    let limit_u64 = u64::try_from(limit).map_err(|_| {
        io_error(
            "converting capture limit",
            io::Error::other("limit does not fit in u64"),
        )
    })?;
    let capacity = limit.saturating_add(1);
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(capacity).map_err(|_| {
        io_error(
            "allocating output capture",
            io::Error::other("bounded allocation failed"),
        )
    })?;
    file.take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| io_error("reading output", e))?;
    if bytes.len() > limit {
        return Err(ProcessError::OutputLimit { stream, limit });
    }
    Ok(bytes)
}
fn abort_child<T>(child: &mut Child, failure: ProcessError) -> Result<T, ProcessError> {
    stop_child(child)?;
    Err(failure)
}
fn stop_child(child: &mut Child) -> Result<(), ProcessError> {
    let kill_error = child
        .kill()
        .err()
        .filter(|e| e.kind() != io::ErrorKind::NotFound);
    let wait_result = child.wait();
    if let Some(source) = kill_error {
        return Err(io_error("stopping jj", source));
    }
    wait_result
        .map(|_| ())
        .map_err(|e| io_error("reaping jj", e))
}
fn io_error(operation: &'static str, source: io::Error) -> ProcessError {
    ProcessError::Io { operation, source }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::expect_used)]

    use super::{OutputStream, ProcessError, run};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    fn command(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    fn available(program: &str) -> bool {
        let Some(path) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&path).any(|directory| {
            let candidate = directory.join(program);
            candidate.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
    }

    fn skip_if_missing(test: &str, programs: &[&str]) -> bool {
        if let Some(program) = programs.iter().find(|program| !available(program)) {
            eprintln!("skipping {test}: required command {program:?} is unavailable");
            return true;
        }
        false
    }

    #[test]
    fn invokes_jj_with_null_stdin() {
        if skip_if_missing("invokes_jj_with_null_stdin", &["sh"]) {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        let output = run(
            repository.path(),
            &command("test ! -t 0 || exit 1; if IFS= read -r value; then exit 1; fi; printf ok"),
            Duration::from_secs(2),
        )
        .expect("command sees empty standard input");
        assert_eq!(output, b"ok");
    }

    #[test]
    fn stops_jj_at_its_deadline() {
        if skip_if_missing("stops_jj_at_its_deadline", &["sh", "sleep"]) {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        let error = run(
            repository.path(),
            &command("exec sleep 30"),
            Duration::from_millis(30),
        )
        .expect_err("sleeping command exceeds deadline");
        assert!(matches!(&error, ProcessError::Timeout(_)), "{error}");
    }

    #[test]
    fn stops_jj_when_stdout_exceeds_its_bound() {
        if skip_if_missing("stops_jj_when_stdout_exceeds_its_bound", &["sh", "head"]) {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        let error = run(
            repository.path(),
            &command("exec head -c 8388609 /dev/zero"),
            Duration::from_secs(5),
        )
        .expect_err("oversized output is stopped");
        assert!(
            matches!(
                &error,
                ProcessError::OutputLimit {
                    stream: OutputStream::Stdout,
                    ..
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn preserves_jj_exit_status_and_stderr() {
        if skip_if_missing("preserves_jj_exit_status_and_stderr", &["sh"]) {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        let error = run(
            repository.path(),
            &command("printf 'jj diagnostic\n' >&2; exit 23"),
            Duration::from_secs(2),
        )
        .expect_err("nonzero command status is returned");
        assert!(error.to_string().contains("23"), "{error}");
        assert!(error.to_string().contains("jj diagnostic"), "{error}");
    }

    #[test]
    fn stops_jj_when_stderr_exceeds_its_bound() {
        if skip_if_missing("stops_jj_when_stderr_exceeds_its_bound", &["sh", "head"]) {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        let error = run(
            repository.path(),
            &command("exec head -c 1048577 /dev/zero >&2"),
            Duration::from_secs(5),
        )
        .expect_err("oversized diagnostics are stopped");
        assert!(
            matches!(
                &error,
                ProcessError::OutputLimit {
                    stream: OutputStream::Stderr,
                    ..
                }
            ),
            "{error}"
        );
    }
}
