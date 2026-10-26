use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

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

/// `true` when the active [`Section`] count is known to be zero.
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
        enter_section(&SECTIONS, &IMMEDIATE);
        Self(())
    }
}

impl Drop for Section {
    fn drop(&mut self) {
        leave_section(&SECTIONS, &IMMEDIATE);
    }
}

fn enter_section(sections: &Mutex<usize>, immediate: &AtomicBool) {
    let Ok(mut active) = sections.lock() else {
        immediate.store(false, Ordering::Release);
        return;
    };
    *active = active.saturating_add(1);
    immediate.store(false, Ordering::Release);
}

fn leave_section(sections: &Mutex<usize>, immediate: &AtomicBool) {
    let Ok(mut active) = sections.lock() else {
        immediate.store(false, Ordering::Release);
        return;
    };
    *active = active.saturating_sub(1);
    if *active == 0 {
        immediate.store(true, Ordering::Release);
    }
}

#[cfg(all(test, panic = "unwind"))]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::{enter_section, leave_section};

    #[test]
    fn poisoned_entry_disables_immediate_without_reading_count() {
        let sections = Arc::new(Mutex::new(0));
        let poisoned_sections = Arc::clone(&sections);
        let poisoner = thread::spawn(move || {
            let _active = poisoned_sections
                .lock()
                .expect("local section mutex starts unpoisoned");
            panic!("intentional entry mutex poison");
        });
        match poisoner.join() {
            Err(payload) => assert_eq!(
                payload.downcast_ref::<&'static str>(),
                Some(&"intentional entry mutex poison")
            ),
            Ok(()) => panic!("entry poisoner must panic while holding the mutex"),
        }

        let immediate = AtomicBool::new(true);
        enter_section(&sections, &immediate);

        assert!(!immediate.load(Ordering::Acquire));
    }

    #[test]
    fn poisoned_exit_disables_immediate_without_reading_count() {
        let sections = Arc::new(Mutex::new(0));
        let poisoned_sections = Arc::clone(&sections);
        let poisoner = thread::spawn(move || {
            let _active = poisoned_sections
                .lock()
                .expect("local section mutex starts unpoisoned");
            panic!("intentional exit mutex poison");
        });
        match poisoner.join() {
            Err(payload) => assert_eq!(
                payload.downcast_ref::<&'static str>(),
                Some(&"intentional exit mutex poison")
            ),
            Ok(()) => panic!("exit poisoner must panic while holding the mutex"),
        }

        let immediate = AtomicBool::new(true);
        leave_section(&sections, &immediate);

        assert!(!immediate.load(Ordering::Acquire));
    }
}
