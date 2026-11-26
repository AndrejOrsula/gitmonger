//! Runs a command without a shell and limits saved output.
//!
//! Returns the command status and output bytes; callers format them.

use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::process::{self as supervisor, Options};

pub use crate::limits::MAX_CAPTURE_BYTES;

/// Default time limit for source checks.
pub(super) const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Which captured output stream encountered a process error.
pub use crate::process::Stream as ProcessStream;

/// Command exit status.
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

/// Command output and status.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProcessResult {
    /// Child status. A failed command still returns `Ok`, so callers can
    /// classify its result.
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

/// Invalid command or error running it.
#[derive(Debug, Error)]
pub enum ProcessError {
    /// No command or arguments were supplied.
    #[error("empty command")]
    EmptyArgv,
    /// The command name is empty.
    #[error("empty program name")]
    EmptyExecutable,
    /// An argument contains a NUL byte, which the operating system cannot pass.
    #[error("command argument {index} contains a NUL byte")]
    NulArgument {
        /// Zero-based argv entry containing the NUL byte.
        index: usize,
    },
    /// The operating system could not start the command.
    #[error("could not start command: {source}")]
    Spawn {
        /// Operating-system spawn error.
        #[source]
        source: io::Error,
    },
    /// The command output pipe could not be opened.
    #[error("command {stream} pipe was unavailable")]
    MissingPipe {
        /// Missing output stream.
        stream: ProcessStream,
    },
    /// Could not start the thread that reads command output.
    #[error("could not start the {stream} reader: {source}")]
    ReaderSpawn {
        /// Output stream assigned to the reader.
        stream: ProcessStream,
        /// Operating-system thread creation error.
        #[source]
        source: io::Error,
    },
    /// Could not collect the command exit status.
    #[error("could not wait for command: {source}")]
    Wait {
        /// Operating-system wait error.
        #[source]
        source: io::Error,
    },
    /// Could not stop the command process.
    #[error("could not stop command: {source}")]
    Kill {
        /// Operating-system kill error.
        #[source]
        source: io::Error,
    },
    /// Reading command output failed.
    #[error("could not read command {stream}: {source}")]
    Capture {
        /// Output stream that failed.
        stream: ProcessStream,
        /// Operating-system read error.
        #[source]
        source: io::Error,
    },
    /// Could not allocate the limited command output buffer.
    #[error("not enough memory for command {stream}")]
    CaptureResources {
        /// Output stream whose buffer could not grow.
        stream: ProcessStream,
    },
    /// The command output reader stopped unexpectedly.
    #[error("the {stream} reader stopped unexpectedly")]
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

/// Check the command arguments before accessing the repository or starting it.
///
/// The first entry names the command. Empty values after it are
/// valid and pass through unchanged. An argument with a NUL byte is rejected
/// because the operating system cannot pass it to a process.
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

/// Run the command in `repository` and limit saved output.
///
/// The command receives no standard input and runs from `repository`. Its
/// standard output and error use separate pipes.
/// Both pipes are read concurrently so a full pipe cannot block the command.
/// A non-zero exit or signal status appears in [`ProcessResult`]
/// instead of being returned as an error.
///
/// # Errors
///
/// Returns an error when argv validation, process creation, waiting, output
/// capture, or bounded-resource handling fails.
pub fn run(repository: &Path, argv: &[String]) -> Result<ProcessResult, ProcessError> {
    run_with_target_dir(repository, argv, None, None).map(|supervised| supervised.result)
}

/// Command output, timeout, interrupt and open-pipe status.
#[derive(Debug)]
pub(super) struct Supervised {
    /// Raw status and bounded output.
    pub(super) result: ProcessResult,
    /// Whether a process started by the command kept output open after it exited.
    pub(super) orphaned: bool,
    /// Whether the command timed out and its process group was killed.
    pub(super) timed_out: bool,
    /// Whether an interrupt stopped the command.
    pub(super) interrupted: bool,
}

/// Run the command with Cargo builds directed to an owned target directory.
///
/// Arguments pass through unchanged. The target override uses child environment
/// variables, which Cargo gives precedence over configuration
/// files. Its process group is killed when the command exits, times out, or
/// receives an interrupt; see [`crate::process`].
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
