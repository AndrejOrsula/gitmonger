//! Supervised subprocess execution for Git, gates, and planner commands.
//!
//! [`run`] captures bounded output prefixes concurrently,
//! enforces an optional deadline, and cleans up after exit, timeout, stopping
//! overflow, or errors. On Unix it starts a process group and attempts to kill
//! the group; failure to kill an active child returns [`Error::Kill`] without
//! reaping it.
//!
//! Descendants holding a pipe after child exit get [`Options::drain_grace`] to
//! finish. The supervisor then attempts group cleanup; on Unix, it also wakes
//! and joins readers blocked by pipes held outside the group.
//! [`Outcome::orphaned`] reports a pipe still open after the grace period.
//! Other platforms kill only the child; a reader may remain blocked on a
//! pipe held by a surviving descendant.
//!
//! Since the child's Unix process group does not receive terminal interrupts,
//! [`interrupt`] forwards caller requests to runs with
//! [`Options::interruptible`].

#[path = "process/api.rs"]
mod api;
/// Process-wide interruption shared with a caller's signal handler.
///
/// An interruptible run polls [`requested`], kills its process group, and sets
/// [`Outcome::interrupted`]. This module installs no handler; callers register
/// [`request`] and [`immediate`] with one. Without that setup, runs are
/// unaffected.
///
/// [`Section`] lets cleanup, such as checkout restoration, finish after the
/// first interrupt. While active, [`immediate`] is `false`, preserving
/// immediate-exit behavior outside the section.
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
