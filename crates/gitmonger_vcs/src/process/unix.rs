//! Unix primitives: process groups, waits that do not reap, and pipe readers
//! that a private socket can wake.

use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command};

use rustix::event::{PollFd, PollFlags};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};

/// A pipe the reader thread can poll.
pub(super) trait Pipe: Read + AsFd + Send + 'static {}

impl<T: Read + AsFd + Send + 'static> Pipe for T {}

/// The caller's end of a reader's cancellation socket.
pub(super) struct Cancel(UnixStream);

/// The reader thread's end of its cancellation socket.
pub(super) struct Wake(UnixStream);

pub(super) fn cancel_pair() -> io::Result<(Cancel, Wake)> {
    let (cancel, wake) = UnixStream::pair()?;
    Ok((Cancel(cancel), Wake(wake)))
}

/// Wake a reader; a failure means the reader already closed its end.
pub(super) fn cancel(cancel: &Cancel) {
    let _ = (&cancel.0).write_all(&[1]);
}

/// Make the child the leader of a new process group, so its pgid is its pid.
pub(super) fn isolate_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;

    command.process_group(0);
}

fn pid_of(child: &Child) -> Option<Pid> {
    i32::try_from(child.id()).ok().and_then(Pid::from_raw)
}

/// `SIGKILL` the child's process group. Best effort: `ESRCH` means the group
/// is already gone.
pub(super) fn kill_group(child: &Child) {
    if let Some(pid) = pid_of(child)
        && let Err(error) = rustix::process::kill_process_group(pid, Signal::KILL)
    {
        tracing::debug!(process_id = child.id(), %error, "process group kill failed");
    }
}

/// Whether the child has exited, **without reaping it**.
///
/// `Child::try_wait` reaps, after which the kernel may hand the pid, which is
/// also the group id, to an unrelated process before the group kill.
/// `waitid` with `WNOWAIT` reports the exit and leaves the zombie in place
/// until the explicit reap.
pub(super) fn has_exited(child: &mut Child) -> io::Result<bool> {
    let Some(pid) = pid_of(child) else {
        return Ok(child.try_wait()?.is_some());
    };
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    Ok(rustix::process::waitid(WaitId::Pid(pid), options)?.is_some())
}

/// Read the next chunk, or `None` once the reader is woken.
pub(super) fn read_chunk<P: Pipe>(
    pipe: &mut P,
    wake: &Wake,
    chunk: &mut [u8],
) -> io::Result<Option<usize>> {
    let events = PollFlags::IN | PollFlags::HUP | PollFlags::ERR;
    loop {
        let (readable, woken) = {
            let mut fds = [PollFd::new(&*pipe, events), PollFd::new(&wake.0, events)];
            match rustix::event::poll(&mut fds, None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
            let [pipe_fd, wake_fd] = &fds;
            (
                pipe_fd.revents().intersects(events | PollFlags::NVAL),
                wake_fd.revents().intersects(events),
            )
        };
        if woken {
            return Ok(None);
        }
        if !readable {
            continue;
        }
        match pipe.read(chunk) {
            Ok(read) => return Ok(Some(read)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(error),
        }
    }
}
