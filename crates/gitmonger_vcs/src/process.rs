//! Supervised subprocess execution shared by Git subprocesses, gates and
//! planner commands.
//!
//! [`run`] starts a command in its own process group (on Unix), drains its
//! standard output and standard error concurrently into bounded prefix
//! captures, enforces an optional deadline, and attempts to clean up the child
//! and its process group before it returns: after the direct child exits, after
//! a timeout, after an output stream overflows a stopping limit, and on error
//! paths. Cleanup is best effort: if killing an active child fails, [`run`]
//! returns [`Error::Kill`] without reaping it.
//!
//! A descendant that keeps an output pipe open after the direct child exits
//! gets [`Options::drain_grace`] to finish. The supervisor then attempts to
//! kill the group and, on Unix, any reader still blocked on a pipe held by a
//! process outside the group is woken and joined, so such a descendant delays
//! the caller by a bounded amount instead of hanging it.
//! [`Outcome::orphaned`] reports that case.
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

#[path = "process/api.rs"]
mod api;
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
#[path = "process/interrupt.rs"]
pub mod interrupt;
#[path = "process/supervisor.rs"]
mod supervisor;
#[cfg(all(test, unix))]
#[path = "process/tests.rs"]
mod tests;

#[cfg(unix)]
#[path = "process/unix.rs"]
mod platform;
#[cfg(not(unix))]
#[path = "process/other.rs"]
mod platform;

pub use api::{Capture, DRAIN_GRACE, Error, Options, Outcome, Overflow, Stream};
pub use supervisor::run;
