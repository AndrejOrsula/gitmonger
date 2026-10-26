use super::interrupt;
use super::platform;
use super::{Capture, Error, Options, Outcome, Overflow, Stream};
use std::io;
use std::panic::AssertUnwindSafe;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const READ_CHUNK_BYTES: usize = 8192;
const NO_OVERFLOW: u8 = 0;
const STDOUT_OVERFLOW: u8 = 1;
const STDERR_OVERFLOW: u8 = 2;

/// Run `command` under supervision and return its status and bounded output.
///
/// The command's standard output and standard error are replaced by pipes;
/// its standard input, arguments, directory and environment are the caller's.
/// On Unix the child becomes the leader of a new process group. Cleanup attempts
/// to kill the whole group before this function returns. A non-zero or signal
/// status is an [`Outcome`], not an error.
///
/// # Errors
///
/// Returns an error when the child cannot be spawned, waited for or stopped,
/// or when output capture fails. Cleanup is best effort. If killing an active
/// child fails, this returns [`Error::Kill`] without reaping it.
pub fn run(mut command: Command, options: &Options) -> Result<Outcome, Error> {
    let started = Instant::now();
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    platform::isolate_process_group(&mut command);
    let child = command.spawn().map_err(|source| Error::Spawn { source })?;
    let mut owned = Owned { child, armed: true };
    let stdout = owned.child.stdout.take().ok_or(Error::MissingPipe {
        stream: Stream::Stdout,
    })?;
    let stderr = owned.child.stderr.take().ok_or(Error::MissingPipe {
        stream: Stream::Stderr,
    })?;

    let stop = Arc::new(AtomicBool::new(false));
    let first_overflow = Arc::new(AtomicU8::new(NO_OVERFLOW));
    let mut stdout = Reader::spawn(
        stdout,
        Stream::Stdout,
        options.stdout_limit,
        options.overflow,
        &stop,
        &first_overflow,
    )?;
    let mut stderr = Reader::spawn(
        stderr,
        Stream::Stderr,
        options.stderr_limit,
        options.overflow,
        &stop,
        &first_overflow,
    )?;

    let ending = wait(&mut owned.child, options, &stop, started)?;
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

    let overflowed = if options.overflow == Overflow::Stop {
        stream_for_overflow(first_overflow.load(Ordering::Acquire))
    } else {
        None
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
fn wait(
    child: &mut Child,
    options: &Options,
    stop: &AtomicBool,
    started: Instant,
) -> Result<Ending, Error> {
    loop {
        if let Some(limit) = options.deadline
            && started.elapsed() >= limit
        {
            tracing::debug!(
                process_id = child.id(),
                timeout_ms = limit.as_millis(),
                "process timed out"
            );
            return Ok(Ending::TimedOut);
        }
        if platform::has_exited(child).map_err(|source| Error::Wait { source })? {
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
            Some(limit) => limit.saturating_sub(started.elapsed()).min(POLL_INTERVAL),
            None => POLL_INTERVAL,
        };
        thread::sleep(nap);
    }
}

fn deadline_after(grace: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(grace).unwrap_or(now)
}

/// Owns the child until it is reaped; on drop, attempts to kill its group and
/// child, then reap it.
struct Owned {
    child: Child,
    armed: bool,
}

impl Owned {
    /// Kill the process group and the direct child. A kill failure matters
    /// only for a child that had not exited.
    fn end_group(&mut self, exited: bool) -> Result<(), Error> {
        platform::kill_group(&self.child);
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
            platform::kill_group(&self.child);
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
    cancel: platform::Cancel,
    handle: Option<JoinHandle<Result<Capture, Failure>>>,
}

impl Reader {
    fn spawn<P: platform::Pipe>(
        pipe: P,
        stream: Stream,
        limit: usize,
        overflow: Overflow,
        stop: &Arc<AtomicBool>,
        first_overflow: &Arc<AtomicU8>,
    ) -> Result<Self, Error> {
        let (cancel, wake) =
            platform::cancel_pair().map_err(|source| Error::ReaderSpawn { stream, source })?;
        let (done_sender, done) = mpsc::channel();
        let stop = Arc::clone(stop);
        let first_overflow = Arc::clone(first_overflow);
        let handle = thread::Builder::new()
            .name(format!("gitmonger-process-{stream}"))
            .spawn(move || {
                let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    drain(pipe, &wake, limit, overflow, &stop, &first_overflow, stream)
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
            platform::cancel(&self.cancel);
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
            platform::cancel(&self.cancel);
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

fn drain<P: platform::Pipe>(
    mut pipe: P,
    wake: &platform::Wake,
    limit: usize,
    overflow: Overflow,
    stop: &AtomicBool,
    first_overflow: &AtomicU8,
    stream: Stream,
) -> Result<Capture, Failure> {
    let mut capture = Capture::default();
    let mut chunk = [0_u8; READ_CHUNK_BYTES];
    loop {
        let read = match platform::read_chunk(&mut pipe, wake, &mut chunk) {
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
                record_overflow(first_overflow, stream);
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

pub(super) fn record_overflow(first: &AtomicU8, stream: Stream) {
    let value = match stream {
        Stream::Stdout => STDOUT_OVERFLOW,
        Stream::Stderr => STDERR_OVERFLOW,
    };
    // The successful compare-exchange is the observation's linearization point.
    let _ = first.compare_exchange(NO_OVERFLOW, value, Ordering::AcqRel, Ordering::Acquire);
}

pub(super) fn stream_for_overflow(value: u8) -> Option<Stream> {
    match value {
        STDOUT_OVERFLOW => Some(Stream::Stdout),
        STDERR_OVERFLOW => Some(Stream::Stderr),
        _ => None,
    }
}
