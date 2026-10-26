//! Managed interruption of the command-line binary.
//!
//! Gates and planner commands run in their own process groups, so a terminal
//! interrupt reaches gitmonger but not them. [`install`] routes `SIGINT`,
//! `SIGTERM` and `SIGHUP` to [`gitmonger::interrupt`]: when the section count
//! is known to be zero, the first signal exits at once with 128 plus its
//! number, as the default action would. While a section is active or the count
//! is unknown, it stops the running child, lets the section finish its cleanup
//! and the command report, and a second signal exits at once.

/// A signal whose handlers could not be installed, with the reason.
pub type Unhandled = (i32, std::io::Error);

/// Install the handlers. Failure leaves the default actions in place and is
/// returned, so it can be logged once the subscriber exists.
#[must_use]
pub fn install() -> Vec<Unhandled> {
    #[cfg(unix)]
    {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
        use signal_hook::flag;

        let pending = Arc::new(AtomicBool::new(false));
        let mut unhandled = Vec::new();
        for signal in [SIGINT, SIGTERM, SIGHUP] {
            let status = 128 + signal;
            // Registration order is execution order: the exits come first.
            let installed = flag::register_conditional_shutdown(
                signal,
                status,
                gitmonger::interrupt::immediate(),
            )
            .and_then(|_| flag::register_conditional_shutdown(signal, status, Arc::clone(&pending)))
            .and_then(|_| flag::register(signal, Arc::clone(&pending)))
            .and_then(|_| {
                flag::register_usize(
                    signal,
                    gitmonger::interrupt::request(),
                    usize::try_from(signal).unwrap_or(usize::MAX),
                )
            });
            if let Err(error) = installed {
                unhandled.push((signal, error));
            }
        }
        unhandled
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

/// Log the signals [`install`] could not route.
pub fn report(unhandled: Vec<Unhandled>) {
    for (signal, error) in unhandled {
        tracing::warn!(signal, %error, "could not install an interrupt handler");
    }
}

/// The exit status for an interrupt that was requested during the command:
/// 128 plus the signal number.
#[must_use]
pub fn status() -> Option<u8> {
    let signal = gitmonger::interrupt::requested()?;
    Some(
        u8::try_from(signal)
            .ok()
            .and_then(|signal| signal.checked_add(128))
            .unwrap_or(u8::MAX),
    )
}
