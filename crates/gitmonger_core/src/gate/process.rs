//! Direct, bounded subprocess execution for gate commands.
//!
//! Gate commands are supplied as an argument vector.  This module never
//! inserts a shell between the caller and the executable, and it returns the
//! child's raw status together with bounded byte captures of both output
//! streams.  Rendering those bytes is the caller's responsibility.

use std::fmt;
use std::io::{self, Read};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum number of bytes retained from either gate output stream.
///
/// Excess bytes are drained and discarded, and the corresponding truncation
/// flag in [`ProcessResult`] is set.  Keeping the bound per stream prevents a
/// compiler diagnostic or a misbehaving command from growing memory without
/// limit while both pipes are drained concurrently.
pub const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

const READ_CHUNK_BYTES: usize = 8192;
const WAIT_POLL: Duration = Duration::from_millis(20);

/// Which captured output stream encountered a process error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessStream {
    /// The child's standard output.
    Stdout,
    /// The child's standard error.
    Stderr,
}

impl fmt::Display for ProcessStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdout => formatter.write_str("stdout"),
            Self::Stderr => formatter.write_str("stderr"),
        }
    }
}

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
    /// The child could not be stopped after a capture failure.
    #[error("could not stop gate after a capture failure: {source}")]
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
    run_with_target_dir(repository, argv, None)
}

/// Run a gate while directing Cargo builds to an owned target directory.
///
/// The argument vector remains literal. The override is applied only through
/// the child environment, which Cargo gives precedence over configuration
/// files.
pub(super) fn run_with_target_dir(
    repository: &Path,
    argv: &[String],
    target_dir: Option<&Path>,
) -> Result<ProcessResult, ProcessError> {
    validate_argv(argv)?;
    let Some((executable, arguments)) = argv.split_first() else {
        return Err(ProcessError::EmptyArgv);
    };

    let mut command = Command::new(executable);
    command
        .args(arguments)
        .current_dir(repository)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(target_dir) = target_dir {
        command
            .env("CARGO_TARGET_DIR", target_dir)
            .env("CARGO_BUILD_TARGET_DIR", target_dir)
            .env("CARGO_BUILD_BUILD_DIR", target_dir);
    }
    let mut child = command
        .spawn()
        .map_err(|source| ProcessError::Spawn { source })?;

    let Some(stdout) = child.stdout.take() else {
        stop_child(&mut child);
        return Err(ProcessError::MissingPipe {
            stream: ProcessStream::Stdout,
        });
    };
    let Some(stderr) = child.stderr.take() else {
        stop_child(&mut child);
        return Err(ProcessError::MissingPipe {
            stream: ProcessStream::Stderr,
        });
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stdout_reader = match spawn_reader(stdout, ProcessStream::Stdout, Arc::clone(&stop)) {
        Ok(reader) => reader,
        Err(error) => {
            stop.store(true, Ordering::Release);
            stop_child(&mut child);
            return Err(error);
        }
    };
    let stderr_reader = match spawn_reader(stderr, ProcessStream::Stderr, Arc::clone(&stop)) {
        Ok(reader) => reader,
        Err(error) => {
            stop.store(true, Ordering::Release);
            stop_child(&mut child);
            let _ = stdout_reader.join();
            return Err(error);
        }
    };

    let wait_result = wait_for_child(&mut child, &stop);
    let stdout_result = join_reader(stdout_reader, ProcessStream::Stdout);
    let stderr_result = join_reader(stderr_reader, ProcessStream::Stderr);

    let stdout = stdout_result?;
    let stderr = stderr_result?;
    let status = wait_result?;

    Ok(ProcessResult {
        status: ProcessStatus::from_exit_status(status),
        stdout: stdout.bytes,
        stderr: stderr.bytes,
        stdout_truncated: stdout.truncated,
        stderr_truncated: stderr.truncated,
    })
}

fn spawn_reader(
    reader: impl Read + Send + 'static,
    stream: ProcessStream,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<Result<CapturedOutput, CaptureFailure>>, ProcessError> {
    let capture_stop = Arc::clone(&stop);
    thread::Builder::new()
        .name(format!("gitmonger-gate-{stream}"))
        .spawn(move || {
            if let Ok(result) = std::panic::catch_unwind(AssertUnwindSafe(|| {
                capture(reader, stream, &capture_stop)
            })) {
                result
            } else {
                stop.store(true, Ordering::Release);
                Err(CaptureFailure::Panic { stream })
            }
        })
        .map_err(|source| ProcessError::ReaderSpawn { stream, source })
}

fn capture(
    mut reader: impl Read,
    stream: ProcessStream,
    stop: &AtomicBool,
) -> Result<CapturedOutput, CaptureFailure> {
    let mut output = Vec::new();
    let mut truncated = false;
    let mut buffer = [0_u8; READ_CHUNK_BYTES];
    loop {
        let read = loop {
            match reader.read(&mut buffer) {
                Ok(read) => break read,
                Err(source) if source.kind() == io::ErrorKind::Interrupted => {}
                Err(source) => {
                    stop.store(true, Ordering::Release);
                    return Err(CaptureFailure::Io { stream, source });
                }
            }
        };
        if read == 0 {
            return Ok(CapturedOutput {
                bytes: output,
                truncated,
            });
        }
        let remaining = MAX_CAPTURE_BYTES.saturating_sub(output.len());
        let retained = remaining.min(read);
        if retained < read {
            truncated = true;
        }
        if retained != 0 {
            output.try_reserve_exact(retained).map_err(|_| {
                stop.store(true, Ordering::Release);
                CaptureFailure::Resources { stream }
            })?;
            output.extend(buffer.iter().copied().take(retained));
        }
    }
}

fn wait_for_child(child: &mut Child, stop: &AtomicBool) -> Result<ExitStatus, ProcessError> {
    let mut wait_error = None;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => thread::sleep(WAIT_POLL),
            Err(source) => {
                wait_error = Some(ProcessError::Wait { source });
                break;
            }
        }
    }

    let kill_error = child
        .kill()
        .err()
        .filter(|error| error.kind() != io::ErrorKind::NotFound);
    let status = child
        .wait()
        .map_err(|source| ProcessError::Wait { source })?;
    if let Some(error) = wait_error {
        return Err(error);
    }
    if let Some(source) = kill_error {
        return Err(ProcessError::Kill { source });
    }
    Ok(status)
}

fn stop_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn join_reader(
    reader: JoinHandle<Result<CapturedOutput, CaptureFailure>>,
    stream: ProcessStream,
) -> Result<CapturedOutput, ProcessError> {
    match reader.join() {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(CaptureFailure::Io { stream, source })) => {
            Err(ProcessError::Capture { stream, source })
        }
        Ok(Err(CaptureFailure::Resources { stream })) => {
            Err(ProcessError::CaptureResources { stream })
        }
        Ok(Err(CaptureFailure::Panic { stream })) => Err(ProcessError::ReaderPanic { stream }),
        Err(_) => Err(ProcessError::ReaderPanic { stream }),
    }
}

#[derive(Debug)]
struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

#[derive(Debug)]
enum CaptureFailure {
    Io {
        stream: ProcessStream,
        source: io::Error,
    },
    Resources {
        stream: ProcessStream,
    },
    Panic {
        stream: ProcessStream,
    },
}

#[cfg(test)]
mod tests {
    use super::{MAX_CAPTURE_BYTES, ProcessError, run, validate_argv};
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
