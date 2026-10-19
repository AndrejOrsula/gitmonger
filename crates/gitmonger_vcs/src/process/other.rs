//! Primitives for platforms without Unix process groups: only the direct
//! child is killed, and readers cannot be woken.

use std::io::{self, Read};
use std::process::{Child, Command};

/// A pipe the reader thread drains.
pub(super) trait Pipe: Read + Send + 'static {}

impl<T: Read + Send + 'static> Pipe for T {}

/// Placeholder for the caller's end of a cancellation channel.
pub(super) struct Cancel;

/// Placeholder for the reader's end of a cancellation channel.
pub(super) struct Wake;

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Unix signature, whose socket pair can fail"
)]
pub(super) fn cancel_pair() -> io::Result<(Cancel, Wake)> {
    Ok((Cancel, Wake))
}

pub(super) fn cancel(_cancel: &Cancel) {}

pub(super) fn isolate_process_group(_command: &mut Command) {}

pub(super) fn kill_group(_child: &Child) {}

pub(super) fn has_exited(child: &mut Child) -> io::Result<bool> {
    Ok(child.try_wait()?.is_some())
}

pub(super) fn read_chunk<P: Pipe>(
    pipe: &mut P,
    _wake: &Wake,
    chunk: &mut [u8],
) -> io::Result<Option<usize>> {
    loop {
        match pipe.read(chunk) {
            Ok(read) => return Ok(Some(read)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}
