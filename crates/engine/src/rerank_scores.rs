//! Request-scoped collection of model log probabilities.
//!
//! Record scores on the thread that started the capture. Model work delegated
//! to a worker pool returns its scores to the caller before recording them.

use std::cell::RefCell;

thread_local! {
    static SCORES: RefCell<Option<Vec<(String, f32)>>> = const { RefCell::new(None) };
}

pub fn enabled() -> bool {
    SCORES.with(|slot| slot.borrow().is_some())
}

pub fn record<I: IntoIterator<Item = (String, f32)>>(scores: impl FnOnce() -> I) {
    SCORES.with(|slot| {
        if let Some(current) = slot.borrow_mut().as_mut() {
            current.extend(scores());
        }
    });
}

pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<(String, f32)>) {
    struct Restore(Option<Vec<(String, f32)>>);

    impl Drop for Restore {
        fn drop(&mut self) {
            SCORES.with(|slot| slot.replace(self.0.take()));
        }
    }

    let _restore = Restore(SCORES.with(|slot| slot.replace(Some(Vec::new()))));
    let result = f();
    (result, SCORES.with(|slot| slot.take().unwrap_or_default()))
}
