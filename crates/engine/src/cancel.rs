//! Cooperative cancellation of background conversion work.
//!
//! A frontend runs an obsolete-able conversion inside [`with_flag`]. A
//! reranker reads the flag with [`current`] and stops between steps once it
//! is set, for example when the user has already typed the next character.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

thread_local! {
    static CURRENT: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Runs `f` with `flag` as the cancellation flag of the current thread.
pub fn with_flag<T>(flag: &Arc<AtomicBool>, f: impl FnOnce() -> T) -> T {
    with_current(Some(Arc::clone(flag)), f)
}

/// Runs `f` with `flag`, or with no flag, as the cancellation flag of the
/// current thread.
///
/// Work that moves to another thread must set the flag there even when it
/// has none: a thread pool worker that waits inside cancellable work can run
/// another caller's work, which must not see the first one's flag.
pub fn with_current<T>(flag: Option<Arc<AtomicBool>>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<AtomicBool>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.with(|current| *current.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(CURRENT.with(|current| current.replace(flag)));
    f()
}

/// The cancellation flag of the current thread, if its work can be cancelled.
pub fn current() -> Option<Arc<AtomicBool>> {
    CURRENT.with(|current| current.borrow().clone())
}

/// Whether the current thread's work was cancelled.
pub fn is_cancelled() -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_applies_only_inside_with_flag() {
        let flag = Arc::new(AtomicBool::new(false));
        assert!(current().is_none());
        with_flag(&flag, || {
            assert!(!is_cancelled());
            flag.store(true, Ordering::Relaxed);
            assert!(is_cancelled());
            let inner = Arc::new(AtomicBool::new(false));
            with_flag(&inner, || assert!(!is_cancelled()));
            assert!(is_cancelled());
            with_current(None, || assert!(current().is_none()));
            assert!(is_cancelled());
        });
        assert!(current().is_none());
        assert!(!is_cancelled());
    }
}
