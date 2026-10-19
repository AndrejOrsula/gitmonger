//! Supervised subprocess execution shared by Git subprocesses, gates and
//! planner commands.
//!
//! [`run`] starts a command in its own process group (on Unix), drains its
//! standard output and standard error concurrently into bounded prefix
//! captures, enforces an optional deadline, and ends ownership of the whole
//! group before it returns: after the direct child exits, after a timeout,
//! after an output stream overflows a stopping limit, and on every error path.
//!
//! A descendant that keeps an output pipe open after the direct child exits
//! gets [`Options::drain_grace`] to finish. The group is then killed and, on
//! Unix, any reader still blocked on a pipe held by a process outside the group
//! is woken and joined, so such a descendant delays the caller by a bounded
//! amount instead of hanging it. [`Outcome::orphaned`] reports that case.
//!
//! Each run uses its own process group. Waits leave the exited child
//! unreaped so its group id cannot be recycled before the kill, and the
//! post-exit drain and each output stream are bounded.
//!
//! Off Unix there are no process groups: only the direct child is killed, and
//! a reader blocked on a pipe held by a surviving descendant is joined without
//! cancellation.
//!
//! Because the child leads its own group, a terminal's interrupt reaches the
//! caller but not the child. [`interrupt`] carries a caller's request, usually
//! set from a signal handler, to every run with [`Options::interruptible`].

use std::fmt;
use std::io;
use std::panic::AssertUnwindSafe;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use thiserror::Error;

#[cfg(unix)]
#[path = "process/unix.rs"]
mod imp;
#[cfg(not(unix))]
#[path = "process/other.rs"]
mod imp;

/// Default time output readers get to reach end-of-file once the direct child
/// has exited, and again once its process group has been killed.
///
/// A child's own output is already in the pipe when it exits and copies out in
/// microseconds, so the grace only elapses when a descendant still holds a
/// pipe open.
pub const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Process-wide interruption shared with a signal handler.
///
/// A run with [`Options::interruptible`] polls [`requested`] and, once it is
/// set, kills its process group and reports [`Outcome::interrupted`]. Nothing
/// here installs a handler: a binary registers [`request`] and [`immediate`]
/// with one, for example through `signal-hook`'s `flag` module, and library
/// callers that never do see no change.
///
/// [`Section`] marks work that should finish its cleanup, such as a gate
/// session restoring the original checkout, after a first interrupt. While
/// one is active [`immediate`] is `false`; a handler that exits at once when
/// it is `true` therefore keeps the default behavior outside sections.
///
/// [`requested`]: interrupt::requested
/// [`request`]: interrupt::request
/// [`immediate`]: interrupt::immediate
/// [`Section`]: interrupt::Section
pub mod interrupt {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};

    static REQUEST: LazyLock<Arc<AtomicUsize>> = LazyLock::new(|| Arc::new(AtomicUsize::new(0)));
    static IMMEDIATE: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(true)));
    static SECTIONS: Mutex<usize> = Mutex::new(0);

    /// The request cell: zero means none, any other value is the requester's
    /// code, such as a signal number.
    #[must_use]
    pub fn request() -> Arc<AtomicUsize> {
        Arc::clone(&REQUEST)
    }

    /// The pending request code, if any.
    #[must_use]
    pub fn requested() -> Option<usize> {
        match REQUEST.load(Ordering::Acquire) {
            0 => None,
            code => Some(code),
        }
    }

    /// Withdraw a pending request, for embedders that keep running after one.
    pub fn clear() {
        REQUEST.store(0, Ordering::Release);
    }

    /// `true` while no [`Section`] is active.
    #[must_use]
    pub fn immediate() -> Arc<AtomicBool> {
        Arc::clone(&IMMEDIATE)
    }

    /// Work that should run to the end of its cleanup after a first interrupt.
    #[derive(Debug)]
    #[must_use = "the section ends when this guard is dropped"]
    pub struct Section(());

    impl Section {
        /// Begin a section; it ends when the guard is dropped.
        pub fn enter() -> Self {
            let mut active = SECTIONS.lock().unwrap_or_else(PoisonError::into_inner);
            *active = active.saturating_add(1);
            IMMEDIATE.store(false, Ordering::Release);
            Self(())
        }
    }

    impl Drop for Section {
        fn drop(&mut self) {
            let mut active = SECTIONS.lock().unwrap_or_else(PoisonError::into_inner);
            *active = active.saturating_sub(1);
            if *active == 0 {
                IMMEDIATE.store(true, Ordering::Release);
            }
        }
    }
}

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const READ_CHUNK_BYTES: usize = 8192;

/// One captured output stream of a supervised child.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stream {
    /// The child's standard output.
    Stdout,
    /// The child's standard error.
    Stderr,
}

impl fmt::Display for Stream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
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
    /// Wall-clock limit for the direct child; `None` waits without a limit.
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
    /// Whether an [`interrupt`] request stops the run.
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
    /// Whether an [`interrupt`] request arrived and the child was killed.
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

/// Run `command` under supervision and return its status and bounded output.
///
/// The command's standard output and standard error are replaced by pipes;
/// its standard input, arguments, directory and environment are the caller's.
/// On Unix the child becomes the leader of a new process group, and the whole
/// group is killed before this function returns. A non-zero or signal status
/// is an [`Outcome`], not an error.
///
/// # Errors
///
/// Returns an error when the child cannot be spawned, waited for or stopped,
/// or when output capture fails. The child and its group are killed and the
/// child is reaped on every error path after it was spawned.
pub fn run(mut command: Command, options: &Options) -> Result<Outcome, Error> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    imp::isolate_process_group(&mut command);
    let child = command.spawn().map_err(|source| Error::Spawn { source })?;
    let mut owned = Owned { child, armed: true };
    let stdout = owned.child.stdout.take().ok_or(Error::MissingPipe {
        stream: Stream::Stdout,
    })?;
    let stderr = owned.child.stderr.take().ok_or(Error::MissingPipe {
        stream: Stream::Stderr,
    })?;

    let stop = Arc::new(AtomicBool::new(false));
    let mut stdout = Reader::spawn(
        stdout,
        Stream::Stdout,
        options.stdout_limit,
        options.overflow,
        &stop,
    )?;
    let mut stderr = Reader::spawn(
        stderr,
        Stream::Stderr,
        options.stderr_limit,
        options.overflow,
        &stop,
    )?;

    let ending = wait(&mut owned.child, options, &stop)?;
    let mut orphaned = false;
    if ending == Ending::Exited {
        // The child is an unreaped zombie, so its pid still names its group.
        // Its own output is already in the pipes; only a descendant holding
        // a pipe keeps a reader from end-of-file past the grace.
        let deadline = deadline_after(options.drain_grace);
        let stdout_done = stdout.wait_done(deadline);
        let stderr_done = stderr.wait_done(deadline);
        orphaned = !(stdout_done && stderr_done);
    }
    let stopped = owned.end_group(ending == Ending::Exited);
    let deadline = deadline_after(options.drain_grace);
    let stdout_done = stdout.wait_done(deadline);
    let stderr_done = stderr.wait_done(deadline);
    orphaned |= !(stdout_done && stderr_done);
    let stdout = stdout.finish();
    let stderr = stderr.finish();
    if let Err(error) = stopped {
        // A child that could not be killed may never exit; reaping it would
        // block, so it is left to the operating system.
        owned.armed = false;
        return Err(error);
    }
    let status = owned
        .child
        .wait()
        .map_err(|source| Error::Wait { source })?;
    owned.armed = false;
    let stdout = stdout?;
    let stderr = stderr?;

    let overflowed = match options.overflow {
        Overflow::Stop if stdout.truncated => Some(Stream::Stdout),
        Overflow::Stop if stderr.truncated => Some(Stream::Stderr),
        Overflow::Stop | Overflow::Truncate => None,
    };
    if orphaned {
        tracing::debug!(
            process_id = owned.child.id(),
            "process output stayed open after the process ended"
        );
    }
    Ok(Outcome {
        status,
        stdout,
        stderr,
        timed_out: ending == Ending::TimedOut,
        interrupted: ending == Ending::Interrupted,
        overflowed,
        orphaned,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Ending {
    Exited,
    TimedOut,
    Interrupted,
    Stopped,
}

/// Poll until the child exits, the deadline elapses, an interrupt arrives or a
/// reader requests a stop. The exit check leaves the child unreaped.
fn wait(child: &mut Child, options: &Options, stop: &AtomicBool) -> Result<Ending, Error> {
    let started = Instant::now();
    loop {
        if imp::has_exited(child).map_err(|source| Error::Wait { source })? {
            return Ok(Ending::Exited);
        }
        if stop.load(Ordering::Acquire) {
            return Ok(Ending::Stopped);
        }
        if options.interruptible && interrupt::requested().is_some() {
            tracing::debug!(process_id = child.id(), "process interrupted");
            return Ok(Ending::Interrupted);
        }
        let nap = match options.deadline {
            Some(limit) => {
                let remaining = limit.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    tracing::debug!(
                        process_id = child.id(),
                        timeout_ms = limit.as_millis(),
                        "process timed out"
                    );
                    return Ok(Ending::TimedOut);
                }
                remaining.min(POLL_INTERVAL)
            }
            None => POLL_INTERVAL,
        };
        thread::sleep(nap);
    }
}

fn deadline_after(grace: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(grace).unwrap_or(now)
}

/// Owns the child until it is reaped; an early return kills its group and
/// reaps it.
struct Owned {
    child: Child,
    armed: bool,
}

impl Owned {
    /// Kill the process group and the direct child. A kill failure matters
    /// only for a child that had not exited.
    fn end_group(&mut self, exited: bool) -> Result<(), Error> {
        imp::kill_group(&self.child);
        match self.child.kill() {
            Ok(()) => Ok(()),
            Err(_) if exited => Ok(()),
            Err(source) => Err(Error::Kill { source }),
        }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if self.armed {
            imp::kill_group(&self.child);
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A thread draining one pipe into a bounded prefix capture.
struct Reader {
    stream: Stream,
    done: mpsc::Receiver<()>,
    finished: bool,
    cancel: imp::Cancel,
    handle: Option<JoinHandle<Result<Capture, Failure>>>,
}

impl Reader {
    fn spawn<P: imp::Pipe>(
        pipe: P,
        stream: Stream,
        limit: usize,
        overflow: Overflow,
        stop: &Arc<AtomicBool>,
    ) -> Result<Self, Error> {
        let (cancel, wake) =
            imp::cancel_pair().map_err(|source| Error::ReaderSpawn { stream, source })?;
        let (done_sender, done) = mpsc::channel();
        let stop = Arc::clone(stop);
        let handle = thread::Builder::new()
            .name(format!("gitmonger-process-{stream}"))
            .spawn(move || {
                let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    drain(pipe, &wake, limit, overflow, &stop)
                }))
                .unwrap_or_else(|_| {
                    stop.store(true, Ordering::Release);
                    Err(Failure::Panic)
                });
                // The receiver is gone once the caller stopped waiting.
                let _ = done_sender.send(());
                result
            })
            .map_err(|source| Error::ReaderSpawn { stream, source })?;
        Ok(Self {
            stream,
            done,
            finished: false,
            cancel,
            handle: Some(handle),
        })
    }

    /// Wait until `deadline` for the reader to finish; returns whether it has.
    fn wait_done(&mut self, deadline: Instant) -> bool {
        if !self.finished {
            let wait = deadline.saturating_duration_since(Instant::now());
            self.finished = match self.done.recv_timeout(wait) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
                Err(RecvTimeoutError::Timeout) => false,
            };
        }
        self.finished
    }

    /// Cancel the reader if it has not finished, join it and return its
    /// capture.
    fn finish(mut self) -> Result<Capture, Error> {
        let stream = self.stream;
        if !self.finished {
            imp::cancel(&self.cancel);
        }
        match self.handle.take().map(JoinHandle::join) {
            Some(Ok(Ok(capture))) => Ok(capture),
            Some(Ok(Err(Failure::Io(source)))) => Err(Error::Capture { stream, source }),
            Some(Ok(Err(Failure::Resources))) => Err(Error::CaptureResources { stream }),
            Some(Ok(Err(Failure::Panic)) | Err(_)) | None => Err(Error::ReaderPanic { stream }),
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            imp::cancel(&self.cancel);
            let _ = handle.join();
        }
    }
}

#[derive(Debug)]
enum Failure {
    Io(io::Error),
    Resources,
    Panic,
}

fn drain<P: imp::Pipe>(
    mut pipe: P,
    wake: &imp::Wake,
    limit: usize,
    overflow: Overflow,
    stop: &AtomicBool,
) -> Result<Capture, Failure> {
    let mut capture = Capture::default();
    let mut chunk = [0_u8; READ_CHUNK_BYTES];
    loop {
        let read = match imp::read_chunk(&mut pipe, wake, &mut chunk) {
            Ok(Some(0) | None) => return Ok(capture),
            Ok(Some(read)) => read,
            Err(source) => {
                stop.store(true, Ordering::Release);
                return Err(Failure::Io(source));
            }
        };
        let retained = limit.saturating_sub(capture.bytes.len()).min(read);
        if retained < read {
            capture.truncated = true;
            if overflow == Overflow::Stop {
                stop.store(true, Ordering::Release);
            }
        }
        if let Some(bytes) = chunk.get(..retained)
            && !bytes.is_empty()
        {
            if capture.bytes.try_reserve(bytes.len()).is_err() {
                stop.store(true, Ordering::Release);
                return Err(Failure::Resources);
            }
            capture.bytes.extend_from_slice(bytes);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{Options, Overflow, Stream, interrupt, run};
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    /// Whether `pid` is gone or a zombie awaiting its new parent's reap.
    #[cfg(target_os = "linux")]
    fn ended(pid: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| {
                    stat.rsplit_once(") ")
                        .and_then(|(_, rest)| rest.split_whitespace().next().map(str::to_owned))
                });
            match state.as_deref() {
                None | Some("Z" | "X") => return true,
                Some(_) if Instant::now() >= deadline => return false,
                Some(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    #[test]
    fn captures_both_streams_and_the_raw_status() {
        let outcome = run(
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
        let outcome = run(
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
        let outcome = run(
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
            deadline: Some(Duration::from_millis(200)),
            ..Options::new(64, 64)
        };
        let started = Instant::now();
        let outcome = run(shell("sleep 30 & echo $!; wait"), &options).expect("sleeping shell");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(outcome.timed_out);
        assert!(!outcome.status.success());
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
        assert!(interrupt::immediate().load(std::sync::atomic::Ordering::Acquire));
        let outer = interrupt::Section::enter();
        let inner = interrupt::Section::enter();
        drop(inner);
        assert!(!interrupt::immediate().load(std::sync::atomic::Ordering::Acquire));
        drop(outer);
        assert!(interrupt::immediate().load(std::sync::atomic::Ordering::Acquire));

        interrupt::request().store(2, std::sync::atomic::Ordering::Release);
        assert_eq!(interrupt::requested(), Some(2));
        let plain = run(shell("sleep 0.2; echo done"), &Options::new(64, 64));
        let started = Instant::now();
        let stopped = run(
            shell("sleep 30 & echo $!; wait"),
            &Options {
                interruptible: true,
                ..Options::new(64, 64)
            },
        );
        interrupt::clear();
        assert_eq!(interrupt::requested(), None);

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
            let pid = String::from_utf8(stopped.stdout.bytes).expect("pid text");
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
        let outcome = run(shell("sleep 30 & echo $!"), &options).expect("daemonising shell");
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
        let Ok(setsid) = which("setsid") else {
            return;
        };
        let options = Options {
            drain_grace: Duration::from_millis(200),
            ..Options::new(64, 64)
        };
        let started = Instant::now();
        let outcome = run(shell(&format!("{setsid} sleep 3 & echo started")), &options)
            .expect("escaping shell");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(outcome.orphaned);
        assert_eq!(outcome.stdout.bytes, b"started\n");
    }

    fn which(program: &str) -> Result<String, ()> {
        let output = Command::new("sh")
            .args(["-c", &format!("command -v {program}")])
            .output()
            .map_err(|_| ())?;
        let path = String::from_utf8(output.stdout).map_err(|_| ())?;
        let path = path.trim();
        if output.status.success() && !path.is_empty() {
            Ok(path.to_owned())
        } else {
            Err(())
        }
    }

    #[test]
    fn a_spawn_failure_is_an_error() {
        let error = run(
            Command::new("/nonexistent/gitmonger-test-program"),
            &Options::new(1, 1),
        )
        .expect_err("missing program");
        assert!(matches!(error, super::Error::Spawn { .. }), "{error}");
    }
}
