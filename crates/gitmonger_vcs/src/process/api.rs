use std::fmt::{self, Display, Formatter};
use std::io;
use std::process::ExitStatus;
use std::time::Duration;
use thiserror::Error;

/// Default time output readers get to reach end-of-file once the direct child
/// has exited, and again once its process group has been killed.
///
/// A child's own output is already in the pipe when it exits and copies out in
/// microseconds, so the grace only elapses when a descendant still holds a
/// pipe open.
pub const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// One captured output stream of a supervised child.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stream {
    /// The child's standard output.
    Stdout,
    /// The child's standard error.
    Stderr,
}

impl Display for Stream {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdout => formatter.write_str("stdout"),
            Self::Stderr => formatter.write_str("stderr"),
        }
    }
}

/// What happens when a stream produces more bytes than its limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Overflow {
    /// Keep the prefix, drain and discard the rest, and set
    /// [`Capture::truncated`].
    Truncate,
    /// Keep the prefix and stop the process group as soon as the limit is
    /// exceeded; [`Outcome::overflowed`] names the stream.
    Stop,
}

/// Bounds for one supervised run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Options {
    /// Wall-clock limit from the start of the run, including spawn and capture
    /// setup; `None` waits without a limit.
    pub deadline: Option<Duration>,
    /// Maximum bytes retained from standard output.
    pub stdout_limit: usize,
    /// Maximum bytes retained from standard error.
    pub stderr_limit: usize,
    /// Behaviour when a stream exceeds its limit.
    pub overflow: Overflow,
    /// Time readers get to reach end-of-file after the direct child exits and
    /// again after the group is killed.
    pub drain_grace: Duration,
    /// Whether a [`super::interrupt`] request stops the run.
    pub interruptible: bool,
}

impl Options {
    /// Truncating capture limits with no deadline and the default
    /// [`DRAIN_GRACE`].
    #[must_use]
    pub const fn new(stdout_limit: usize, stderr_limit: usize) -> Self {
        Self {
            deadline: None,
            stdout_limit,
            stderr_limit,
            overflow: Overflow::Truncate,
            drain_grace: DRAIN_GRACE,
            interruptible: false,
        }
    }
}

/// The retained prefix of one output stream.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Capture {
    /// Raw retained bytes; they may not be UTF-8.
    pub bytes: Vec<u8>,
    /// Whether the stream produced more bytes than its limit.
    pub truncated: bool,
}

/// The result of a supervised run whose child was started.
#[derive(Debug)]
pub struct Outcome {
    /// Raw status of the direct child. A timed-out or stopped child reports
    /// the status of its kill.
    pub status: ExitStatus,
    /// Retained standard output.
    pub stdout: Capture,
    /// Retained standard error.
    pub stderr: Capture,
    /// Whether the deadline elapsed and the child was killed.
    pub timed_out: bool,
    /// Whether a [`super::interrupt`] request arrived and the child was killed.
    pub interrupted: bool,
    /// The first stream that exceeded its limit under [`Overflow::Stop`].
    pub overflowed: Option<Stream>,
    /// Whether an output stream was still open [`Options::drain_grace`] after
    /// the direct child exited or was killed, meaning a descendant held it.
    pub orphaned: bool,
}

/// Failure while starting or supervising a child.
#[derive(Debug, Error)]
pub enum Error {
    /// The executable could not be started.
    #[error("could not spawn the process: {source}")]
    Spawn {
        /// Operating-system spawn error.
        #[source]
        source: io::Error,
    },
    /// A required child pipe was unavailable.
    #[error("process {stream} pipe was unavailable")]
    MissingPipe {
        /// Missing output stream.
        stream: Stream,
    },
    /// A reader thread or its cancellation channel could not be created.
    #[error("could not capture process {stream}: {source}")]
    ReaderSpawn {
        /// Output stream assigned to the reader.
        stream: Stream,
        /// Operating-system error.
        #[source]
        source: io::Error,
    },
    /// The child's state could not be collected.
    #[error("could not wait for the process: {source}")]
    Wait {
        /// Operating-system wait error.
        #[source]
        source: io::Error,
    },
    /// A child that had not exited could not be killed.
    #[error("could not stop the process: {source}")]
    Kill {
        /// Operating-system kill error.
        #[source]
        source: io::Error,
    },
    /// Reading an output stream failed.
    #[error("could not read process {stream}: {source}")]
    Capture {
        /// Output stream that failed.
        stream: Stream,
        /// Operating-system read error.
        #[source]
        source: io::Error,
    },
    /// A bounded output buffer could not be allocated.
    #[error("could not allocate bounded process {stream} output")]
    CaptureResources {
        /// Output stream whose buffer could not grow.
        stream: Stream,
    },
    /// A reader thread terminated unexpectedly.
    #[error("process {stream} capture thread terminated unexpectedly")]
    ReaderPanic {
        /// Output stream assigned to the thread.
        stream: Stream,
    },
}
