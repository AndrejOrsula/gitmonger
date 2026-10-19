//! Direct process execution used by the read-only Jujutsu resolver.

use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use gitmonger_core::process::{self as supervisor, DRAIN_GRACE, Options, Overflow, Stream};
use thiserror::Error;

const MAX_STDOUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 1024 * 1024;

/// Failure while invoking the read-only Jujutsu command.
#[derive(Debug, Error)]
pub(crate) enum ProcessError {
    /// No command arguments were supplied.
    #[error("Jujutsu process argv is empty")]
    EmptyArgv,
    /// The process supervisor failed.
    #[error("Jujutsu process supervisor failed: {0}")]
    Supervision(#[from] supervisor::Error),
    /// The process received an interrupt.
    #[error("Jujutsu process was interrupted")]
    Interrupted,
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
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdout => formatter.write_str("stdout"),
            Self::Stderr => formatter.write_str("stderr"),
        }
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
    let mut command = Command::new(executable);
    command
        .args(arguments)
        .current_dir(repository)
        .stdin(Stdio::null());
    let options = Options {
        deadline: Some(timeout),
        stdout_limit: MAX_STDOUT_BYTES,
        stderr_limit: MAX_STDERR_BYTES,
        overflow: Overflow::Stop,
        drain_grace: DRAIN_GRACE,
        interruptible: true,
    };
    let section = supervisor::interrupt::Section::enter();
    let outcome = supervisor::run(command, &options);
    drop(section);
    let outcome = outcome?;
    if outcome.interrupted {
        return Err(ProcessError::Interrupted);
    }
    match outcome.overflowed {
        Some(Stream::Stdout) => {
            return Err(ProcessError::OutputLimit {
                stream: OutputStream::Stdout,
                limit: MAX_STDOUT_BYTES,
            });
        }
        Some(Stream::Stderr) => {
            return Err(ProcessError::OutputLimit {
                stream: OutputStream::Stderr,
                limit: MAX_STDERR_BYTES,
            });
        }
        None => {}
    }
    if outcome.timed_out {
        return Err(ProcessError::Timeout(timeout));
    }
    if !outcome.status.success() {
        return Err(ProcessError::Exit {
            status: outcome.status,
            stderr: String::from_utf8_lossy(&outcome.stderr.bytes).into_owned(),
        });
    }
    Ok(outcome.stdout.bytes)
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

#[cfg(all(test, unix))]
mod supervisor_tests {
    #![allow(clippy::expect_used)]

    use super::run;
    use std::time::{Duration, Instant};

    #[test]
    fn descendant_cannot_hold_jj_output_capture_open() {
        if let Some(program) = ["sh", "sleep"].iter().find(|program| {
            std::env::var_os("PATH").is_none_or(|path| {
                !std::env::split_paths(&path).any(|directory| {
                    directory.join(program).metadata().is_ok_and(|metadata| {
                        metadata.is_file() && {
                            use std::os::unix::fs::PermissionsExt;
                            metadata.permissions().mode() & 0o111 != 0
                        }
                    })
                })
            })
        }) {
            eprintln!(
                "skipping descendant_cannot_hold_jj_output_capture_open: {program:?} unavailable"
            );
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        let command = vec!["sh".into(), "-c".into(), "sleep 30 & printf ok".into()];
        let started = Instant::now();
        let output = run(repository.path(), &command, Duration::from_secs(20))
            .expect("Jujutsu command output is complete");
        assert_eq!(output, b"ok");
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
