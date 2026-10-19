//! Direct, bounded subprocess execution for gate commands.
//!
//! Gate commands are supplied as an argument vector.  This module never
//! inserts a shell between the caller and the executable, and it returns the
//! child's raw status together with bounded byte captures of both output
//! streams.  Rendering those bytes is the caller's responsibility.

use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::process::{self as supervisor, Options};

/// Maximum number of bytes retained from either gate output stream.
///
/// Excess bytes are drained and discarded, and the corresponding truncation
/// flag in [`ProcessResult`] is set.  Keeping the bound per stream prevents a
/// compiler diagnostic or a misbehaving command from growing memory without
/// limit while both pipes are drained concurrently.
pub const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

/// Which captured output stream encountered a process error.
pub use crate::process::Stream as ProcessStream;

/// The raw status returned by a completed gate child.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProcessStatus {
    /// Exit code when the child returned normally.
    pub code: Option<i32>,
    /// Whether the child reported a successful exit status.
    pub success: bool,
    /// Signal number when the child was terminated by a signal on Unix, or
    /// `None` on platforms without a signal status.
    pub signal: Option<i32>,
}

impl ProcessStatus {
    fn from_exit_status(status: ExitStatus) -> Self {
        Self {
            code: status.code(),
            success: status.success(),
            signal: signal_of(status),
        }
    }

    /// Return the terminating signal when the platform reports one.
    #[must_use]
    pub const fn signal(&self) -> Option<i32> {
        self.signal
    }
}

#[cfg(unix)]
fn signal_of(status: ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;

    status.signal()
}

#[cfg(not(unix))]
const fn signal_of(_status: ExitStatus) -> Option<i32> {
    None
}

/// Raw gate output and status.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProcessResult {
    /// Raw child status.  A non-success status is still a successful process
    /// invocation and is returned as `Ok` so callers can classify it.
    pub status: ProcessStatus,
    /// Raw bytes captured from standard output; they may not be UTF-8.
    pub stdout: Vec<u8>,
    /// Raw bytes captured from standard error; they may not be UTF-8.
    pub stderr: Vec<u8>,
    /// Whether standard output exceeded [`MAX_CAPTURE_BYTES`] and was
    /// truncated after the retained prefix.
    pub stdout_truncated: bool,
    /// Whether standard error exceeded [`MAX_CAPTURE_BYTES`] and was
    /// truncated after the retained prefix.
    pub stderr_truncated: bool,
}

/// Failure while validating or running a gate process.
#[derive(Debug, Error)]
pub enum ProcessError {
    /// No executable and arguments were supplied.
    #[error("gate argv is empty")]
    EmptyArgv,
    /// The executable entry is empty.
    #[error("gate executable is empty")]
    EmptyExecutable,
    /// An argv entry contains an embedded NUL byte.
    #[error("gate argv entry {index} contains a NUL byte")]
    NulArgument {
        /// Zero-based argv entry containing the NUL byte.
        index: usize,
    },
    /// The executable could not be started.
    #[error("could not spawn gate: {source}")]
    Spawn {
        /// Operating-system spawn error.
        #[source]
        source: io::Error,
    },
    /// A required child pipe was unavailable.
    #[error("gate {stream} pipe was unavailable")]
    MissingPipe {
        /// Missing output stream.
        stream: ProcessStream,
    },
    /// A reader thread could not be created.
    #[error("could not capture gate {stream}: {source}")]
    ReaderSpawn {
        /// Output stream assigned to the reader.
        stream: ProcessStream,
        /// Operating-system thread creation error.
        #[source]
        source: io::Error,
    },
    /// The process status could not be collected.
    #[error("could not wait for gate: {source}")]
    Wait {
        /// Operating-system wait error.
        #[source]
        source: io::Error,
    },
    /// The child could not be stopped.
    #[error("could not stop gate: {source}")]
    Kill {
        /// Operating-system kill error.
        #[source]
        source: io::Error,
    },
    /// Reading a child output stream failed.
    #[error("could not read gate {stream}: {source}")]
    Capture {
        /// Output stream that failed.
        stream: ProcessStream,
        /// Operating-system read error.
        #[source]
        source: io::Error,
    },
    /// A bounded output buffer could not be allocated.
    #[error("could not allocate bounded gate {stream} output")]
    CaptureResources {
        /// Output stream whose buffer could not grow.
        stream: ProcessStream,
    },
    /// A capture reader thread terminated unexpectedly.
    #[error("gate {stream} capture thread terminated unexpectedly")]
    ReaderPanic {
        /// Output stream assigned to the thread.
        stream: ProcessStream,
    },
}

impl ProcessError {
    /// Return the stable machine-readable code for this process failure.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::EmptyArgv | Self::EmptyExecutable | Self::NulArgument { .. } => "usage",
            Self::Spawn { .. } => "gate.spawn",
            Self::MissingPipe { .. }
            | Self::ReaderSpawn { .. }
            | Self::Capture { .. }
            | Self::CaptureResources { .. }
            | Self::ReaderPanic { .. } => "gate.capture",
            Self::Wait { .. } => "gate.wait",
            Self::Kill { .. } => "gate.kill",
        }
    }
}

/// Validate an argv vector before touching the repository or spawning a child.
///
/// The first entry is the executable.  Empty argument values after it are
/// valid and are passed through unchanged; an embedded NUL is rejected in any
/// entry because operating-system process APIs cannot represent it.
///
/// # Errors
///
/// Returns [`ProcessError::EmptyArgv`], [`ProcessError::EmptyExecutable`], or
/// [`ProcessError::NulArgument`] when the vector cannot be executed directly.
pub fn validate_argv(argv: &[String]) -> Result<(), ProcessError> {
    let Some(executable) = argv.first() else {
        return Err(ProcessError::EmptyArgv);
    };
    if executable.is_empty() {
        return Err(ProcessError::EmptyExecutable);
    }
    for (index, argument) in argv.iter().enumerate() {
        if argument.as_bytes().contains(&0) {
            return Err(ProcessError::NulArgument { index });
        }
    }
    Ok(())
}

/// Run an argv gate in `repository`, directly and with bounded output capture.
///
/// The command receives a null standard input, the repository as its current
/// directory, and independent pipes for standard output and standard error.
/// Both pipes are drained concurrently so a verbose child cannot deadlock on
/// a full pipe.  A non-zero or signal status is returned in [`ProcessResult`]
/// rather than converted into an error.
///
/// # Errors
///
/// Returns an error when argv validation, process creation, waiting, output
/// capture, or bounded-resource handling fails.
pub fn run(repository: &Path, argv: &[String]) -> Result<ProcessResult, ProcessError> {
    run_with_target_dir(repository, argv, None, None).map(|supervised| supervised.result)
}

/// A gate result together with supervision facts that are not part of the
/// cached result.
#[derive(Debug)]
pub(super) struct Supervised {
    /// Raw status and bounded output.
    pub(super) result: ProcessResult,
    /// Whether a descendant held an output stream open after the gate exited.
    pub(super) orphaned: bool,
    /// Whether the timeout elapsed and the gate's process group was killed.
    pub(super) timed_out: bool,
    /// Whether an interrupt request stopped the gate.
    pub(super) interrupted: bool,
}

/// Run a gate while directing Cargo builds to an owned target directory.
///
/// The argument vector remains literal. The override is applied only through
/// the child environment, which Cargo gives precedence over configuration
/// files. The gate runs in its own process group, which is killed once the
/// gate exits, `timeout` elapses or an interrupt is requested; see
/// [`crate::process`].
pub(super) fn run_with_target_dir(
    repository: &Path,
    argv: &[String],
    target_dir: Option<&Path>,
    timeout: Option<Duration>,
) -> Result<Supervised, ProcessError> {
    validate_argv(argv)?;
    let Some((executable, arguments)) = argv.split_first() else {
        return Err(ProcessError::EmptyArgv);
    };

    let mut command = Command::new(executable);
    command
        .args(arguments)
        .current_dir(repository)
        .stdin(Stdio::null());
    if let Some(target_dir) = target_dir {
        command
            .env("CARGO_TARGET_DIR", target_dir)
            .env("CARGO_BUILD_TARGET_DIR", target_dir)
            .env("CARGO_BUILD_BUILD_DIR", target_dir);
    }
    let options = Options {
        deadline: timeout,
        interruptible: true,
        ..Options::new(MAX_CAPTURE_BYTES, MAX_CAPTURE_BYTES)
    };
    let outcome = supervisor::run(command, &options).map_err(ProcessError::from)?;
    Ok(Supervised {
        result: ProcessResult {
            status: ProcessStatus::from_exit_status(outcome.status),
            stdout: outcome.stdout.bytes,
            stderr: outcome.stderr.bytes,
            stdout_truncated: outcome.stdout.truncated,
            stderr_truncated: outcome.stderr.truncated,
        },
        orphaned: outcome.orphaned,
        timed_out: outcome.timed_out,
        interrupted: outcome.interrupted,
    })
}

impl From<supervisor::Error> for ProcessError {
    fn from(error: supervisor::Error) -> Self {
        match error {
            supervisor::Error::Spawn { source } => Self::Spawn { source },
            supervisor::Error::MissingPipe { stream } => Self::MissingPipe { stream },
            supervisor::Error::ReaderSpawn { stream, source } => {
                Self::ReaderSpawn { stream, source }
            }
            supervisor::Error::Wait { source } => Self::Wait { source },
            supervisor::Error::Kill { source } => Self::Kill { source },
            supervisor::Error::Capture { stream, source } => Self::Capture { stream, source },
            supervisor::Error::CaptureResources { stream } => Self::CaptureResources { stream },
            supervisor::Error::ReaderPanic { stream } => Self::ReaderPanic { stream },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_CAPTURE_BYTES, ProcessError, run, run_with_target_dir, validate_argv};
    use std::path::Path;

    #[test]
    fn rejects_invalid_argv_before_touching_repository() {
        let missing_repository = Path::new("/this/path/does/not/exist");
        assert!(matches!(
            run(missing_repository, &[]),
            Err(ProcessError::EmptyArgv)
        ));
        assert_eq!(ProcessError::EmptyArgv.code(), "usage");

        let empty = vec![String::new()];
        assert!(matches!(
            run(missing_repository, &empty),
            Err(ProcessError::EmptyExecutable)
        ));

        let nul = vec![String::from("git\0monger")];
        assert!(matches!(
            run(missing_repository, &nul),
            Err(ProcessError::NulArgument { index: 0 })
        ));
    }

    #[test]
    fn validation_allows_empty_non_executable_arguments() {
        let argv = vec![String::from("git"), String::new()];
        assert!(validate_argv(&argv).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn captures_output_and_preserves_nonzero_status() {
        let repository = tempfile::tempdir().expect("temporary repository path");
        let output = run(
            repository.path(),
            &[
                String::from("/usr/bin/printf"),
                String::from("%d"),
                String::from("x"),
            ],
        )
        .expect("direct gate invocation");

        assert!(!output.status.success);
        assert!(output.status.code.is_some());
        assert_eq!(output.status.signal(), None);
        assert_eq!(output.stdout, b"0");
        assert_ne!(output.stderr, b"");
        assert!(!output.stdout_truncated);
        assert!(!output.stderr_truncated);
    }

    #[cfg(unix)]
    #[test]
    fn a_daemonising_gate_returns_and_reports_orphaned_output() {
        let repository = tempfile::tempdir().expect("temporary repository path");
        let started = std::time::Instant::now();
        let supervised = run_with_target_dir(
            repository.path(),
            &[
                String::from("sh"),
                String::from("-c"),
                String::from("sleep 30 & echo built"),
            ],
            None,
            None,
        )
        .expect("daemonising gate");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(supervised.orphaned);
        assert!(!supervised.timed_out);
        assert!(supervised.result.status.success);
        assert_eq!(supervised.result.stdout, b"built\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_gate_past_its_timeout_is_killed_with_its_output_so_far() {
        let repository = tempfile::tempdir().expect("temporary repository path");
        let started = std::time::Instant::now();
        let supervised = run_with_target_dir(
            repository.path(),
            &[
                String::from("sh"),
                String::from("-c"),
                String::from("echo started; sleep 30"),
            ],
            None,
            Some(std::time::Duration::from_millis(500)),
        )
        .expect("timed-out gate");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(supervised.timed_out);
        assert!(!supervised.result.status.success);
        assert_eq!(supervised.result.status.signal(), Some(9));
        assert_eq!(supervised.result.stdout, b"started\n");
    }

    #[cfg(unix)]
    #[test]
    fn reports_truncated_output_without_unbounded_capture() {
        let repository = tempfile::tempdir().expect("temporary repository path");
        let output = run(
            repository.path(),
            &[
                String::from("/usr/bin/head"),
                String::from("-c"),
                (MAX_CAPTURE_BYTES + 1).to_string(),
                String::from("/dev/zero"),
            ],
        )
        .expect("verbose direct gate invocation");

        assert!(output.status.success);
        assert_eq!(output.status.code, Some(0));
        assert_eq!(output.stdout.len(), MAX_CAPTURE_BYTES);
        assert!(output.stdout_truncated);
        assert!(!output.stderr_truncated);
    }
}
