//! Runs subprocesses for Git, checks, and planning.
//!
//! [`run`] captures bounded output prefixes concurrently, enforces optional
//! deadlines, and cleans up on exit, timeout, overflow, or error.
//! On Unix it starts a process group and tries to stop it during cleanup. If
//! it cannot kill an active child, it returns [`Error::Kill`] without reaping it.
//!
//! After child exit, descendants with open pipes get [`Options::drain_grace`]
//! to finish. Unix then retries group cleanup. [`Outcome::orphaned`] reports
//! pipes still open. Unix wakes and joins readers held by outside pipes; other
//! platforms kill only the child, so surviving descendants may leave readers blocked.
//!
//! Unix groups do not receive terminal interrupts, so [`interrupt`] forwards
//! caller requests to [`Options::interruptible`] runs.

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
