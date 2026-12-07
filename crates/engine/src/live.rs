//! Background refinement shared by desktop input frontends.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::time::{Duration, Instant};

use crate::{Converter, ConverterApi};

/// Default settle window before running neural live refinement (0 = off).
const DEFAULT_LIVE_DEBOUNCE: Duration = Duration::ZERO;

type Completion = Box<dyn FnOnce(String, String) + Send>;

struct Job {
    window: Option<isize>,
    converter: &'static (dyn ConverterApi + Send + Sync),
    reading: String,
    left_context: String,
    debounce: Duration,
    done: Completion,
    submitted_at: Instant,
    /// Set when a newer request for the same window replaces this one while
    /// it runs, so the reranker can stop before finishing.
    cancel: Arc<AtomicBool>,
}

impl Job {
    fn replaced_by(&self, newer: &Job) -> bool {
        self.window.is_some()
            && newer.window == self.window
            && (newer.reading != self.reading || newer.left_context != self.left_context)
    }
}

/// The request being converted: its window, reading, left context and flag.
type Running = (Option<isize>, String, String, Arc<AtomicBool>);

struct PendingState {
    job: Option<Job>,
    generation: u64,
    running: Option<Running>,
}

/// A process-lifetime worker that retains only the latest pending request.
pub struct LiveConversionWorker {
    started: Once,
    pending: Mutex<PendingState>,
    ready: Condvar,
}

impl Default for LiveConversionWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveConversionWorker {
    pub const fn new() -> Self {
        Self {
            started: Once::new(),
            pending: Mutex::new(PendingState {
                job: None,
                generation: 0,
                running: None,
            }),
            ready: Condvar::new(),
        }
    }

    /// Replaces any pending request using the default debounce window. The
    /// callback receives the reading and refined surface on the worker thread.
    pub fn submit(
        &'static self,
        converter: &'static (dyn ConverterApi + Send + Sync),
        reading: String,
        left_context: String,
        done: impl FnOnce(String, String) + Send + 'static,
    ) {
        self.submit_with_debounce(
            converter,
            reading,
            left_context,
            DEFAULT_LIVE_DEBOUNCE,
            done,
        );
    }

    /// Replaces any pending request with a caller-chosen settle delay.
    /// `Duration::ZERO` runs immediately without waiting.
    pub fn submit_with_debounce(
        &'static self,
        converter: &'static (dyn ConverterApi + Send + Sync),
        reading: String,
        left_context: String,
        debounce: Duration,
        done: impl FnOnce(String, String) + Send + 'static,
    ) {
        self.enqueue(Job {
            window: None,
            converter,
            reading,
            left_context,
            debounce,
            done: Box::new(done),
            submitted_at: Instant::now(),
            cancel: Arc::default(),
        });
    }

    /// Refines a window's current reading. A different request for that same
    /// window can stop obsolete work between conversion stages.
    pub fn submit_for_window(
        &'static self,
        window: isize,
        converter: &'static (dyn ConverterApi + Send + Sync),
        reading: String,
        left_context: String,
        debounce: Duration,
        done: impl FnOnce(String, String) + Send + 'static,
    ) {
        self.enqueue(Job {
            window: Some(window),
            converter,
            reading,
            left_context,
            debounce,
            done: Box::new(done),
            submitted_at: Instant::now(),
            cancel: Arc::default(),
        });
    }

    fn enqueue(&'static self, job: Job) {
        self.started.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("sweet-ime-live".into())
                .spawn(|| self.run());
        });
        let replaced = {
            let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((window, reading, left_context, cancel)) = &state.running
                && job.window.is_some()
                && job.window == *window
                && (job.reading != *reading || job.left_context != *left_context)
            {
                cancel.store(true, Ordering::Relaxed);
            }
            state.generation = state.generation.wrapping_add(1);
            state.job.replace(job)
        };
        self.ready.notify_one();
        drop(replaced);
    }

    fn run(&self) {
        loop {
            let job = {
                let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    state = self
                        .ready
                        .wait_while(state, |s| s.job.is_none())
                        .unwrap_or_else(|e| e.into_inner());
                    let generation = state.generation;
                    let (debounce, elapsed) = {
                        let job = state.job.as_ref().unwrap();
                        (job.debounce, job.submitted_at.elapsed())
                    };
                    if !debounce.is_zero()
                        && let Some(wait) = debounce.checked_sub(elapsed)
                    {
                        let (next_state, _) = self
                            .ready
                            .wait_timeout_while(state, wait, |s| s.generation == generation)
                            .unwrap_or_else(|e| e.into_inner());
                        state = next_state;
                        if state.generation != generation {
                            continue;
                        }
                    }
                    if let Some(job) = state.job.take() {
                        state.running = Some((
                            job.window,
                            job.reading.clone(),
                            job.left_context.clone(),
                            Arc::clone(&job.cancel),
                        ));
                        break job;
                    }
                }
            };
            let still_needed = || {
                !job.cancel.load(Ordering::Relaxed)
                    && !self
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .job
                        .as_ref()
                        .is_some_and(|pending| job.replaced_by(pending))
            };
            let result = catch_unwind(AssertUnwindSafe(|| {
                crate::cancel::with_flag(&job.cancel, || {
                    job.converter
                        .convert_best_while(&job.reading, &[], &job.left_context, &still_needed)
                        .first()
                        .map(|conversion| conversion.surface())
                })
            }));
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .running = None;
            if let Ok(Some(surface)) = result
                && still_needed()
            {
                (job.done)(job.reading, surface);
            }
        }
    }
}

impl Converter {
    /// Refines the whole reading with the current reranker settings.
    pub fn refine_live(&self, reading: &str, left_context: &str) -> Option<String> {
        self.convert_best(reading, &[], left_context)
            .first()
            .map(|conversion| conversion.surface())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    use crate::Dictionary;

    use super::*;

    #[test]
    fn newer_reading_for_the_same_window_skips_obsolete_generation() {
        struct PausedReranker {
            started: Sender<()>,
            release: Mutex<Receiver<()>>,
            generated: Sender<String>,
        }

        impl crate::Reranker for PausedReranker {
            fn choose(&self, reading: &str, _: &str, _: &[crate::Conversion]) -> Option<usize> {
                if reading == "こうえん" {
                    self.started.send(()).unwrap();
                    self.release.lock().unwrap().recv().unwrap();
                }
                None
            }

            fn generate(&self, reading: &str, _: &str, _: &crate::Conversion) -> Option<String> {
                self.generated.send(reading.to_owned()).unwrap();
                None
            }
        }

        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/system.dict");
        let Ok(dictionary) = Dictionary::open(path) else {
            return;
        };
        static WORKER: LiveConversionWorker = LiveConversionWorker::new();
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel();
        let (generated_tx, generated_rx) = channel();
        let converter = Box::leak(Box::new(Converter::new(dictionary).with_reranker(
            Box::new(PausedReranker {
                started: started_tx,
                release: Mutex::new(release_rx),
                generated: generated_tx,
            }),
        )));
        let timeout = Duration::from_secs(5);
        let (done_tx, done_rx) = channel();
        let old_done = done_tx.clone();
        WORKER.submit_for_window(
            1,
            converter,
            "こうえん".into(),
            String::new(),
            Duration::ZERO,
            move |reading, _| old_done.send(reading).unwrap(),
        );
        started_rx.recv_timeout(timeout).unwrap();
        let latest = "こうえんにいく";
        WORKER.submit_for_window(
            1,
            converter,
            latest.into(),
            String::new(),
            Duration::ZERO,
            move |reading, _| done_tx.send(reading).unwrap(),
        );
        release_tx.send(()).unwrap();

        assert_eq!(done_rx.recv_timeout(timeout).unwrap(), latest);
        assert_eq!(generated_rx.try_recv().unwrap(), latest);
        assert!(generated_rx.try_recv().is_err());
    }

    #[test]
    fn newer_reading_for_the_same_window_cancels_the_running_conversion() {
        struct PausedReranker {
            started: Sender<()>,
            release: Mutex<Receiver<()>>,
            cancelled: Sender<(String, bool)>,
        }

        impl crate::Reranker for PausedReranker {
            fn choose(&self, reading: &str, _: &str, _: &[crate::Conversion]) -> Option<usize> {
                if reading == "こうえん" {
                    self.started.send(()).unwrap();
                    self.release.lock().unwrap().recv().unwrap();
                }
                let cancelled = crate::cancel::is_cancelled();
                self.cancelled
                    .send((reading.to_owned(), cancelled))
                    .unwrap();
                None
            }
        }

        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/system.dict");
        let Ok(dictionary) = Dictionary::open(path) else {
            return;
        };
        static WORKER: LiveConversionWorker = LiveConversionWorker::new();
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel();
        let (cancelled_tx, cancelled_rx) = channel();
        let converter = Box::leak(Box::new(Converter::new(dictionary).with_reranker(
            Box::new(PausedReranker {
                started: started_tx,
                release: Mutex::new(release_rx),
                cancelled: cancelled_tx,
            }),
        )));
        let timeout = Duration::from_secs(5);
        let (done_tx, done_rx) = channel();
        let old_done = done_tx.clone();
        WORKER.submit_for_window(
            1,
            converter,
            "こうえん".into(),
            String::new(),
            Duration::ZERO,
            move |reading, _| old_done.send(reading).unwrap(),
        );
        started_rx.recv_timeout(timeout).unwrap();
        let latest = "こうえんにいく";
        WORKER.submit_for_window(
            1,
            converter,
            latest.into(),
            String::new(),
            Duration::ZERO,
            move |reading, _| done_tx.send(reading).unwrap(),
        );
        release_tx.send(()).unwrap();

        assert_eq!(done_rx.recv_timeout(timeout).unwrap(), latest);
        let seen: Vec<_> = cancelled_rx.try_iter().collect();
        assert!(seen.contains(&("こうえん".into(), true)), "{seen:?}");
        assert!(
            seen.iter()
                .filter(|(reading, _)| reading == latest)
                .all(|&(_, cancelled)| !cancelled),
            "{seen:?}"
        );
        assert!(!crate::cancel::is_cancelled());
    }

    #[test]
    fn keeps_only_the_latest_pending_reading() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/system.dict");
        let Ok(dictionary) = Dictionary::open(path) else {
            return;
        };
        static WORKER: LiveConversionWorker = LiveConversionWorker::new();
        let converter = Box::leak(Box::new(Converter::new(dictionary)));
        let timeout = Duration::from_secs(5);
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel();
        WORKER.submit(converter, "きょう".into(), String::new(), move |_, _| {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(timeout);
        });
        started_rx.recv_timeout(timeout).unwrap();

        let (result_tx, result_rx) = channel();
        let superseded = result_tx.clone();
        WORKER.submit(
            converter,
            "あした".into(),
            String::new(),
            move |reading, surface| {
                let _ = superseded.send((reading, surface));
            },
        );
        let reading = "にほんご";
        let expected = converter.refine_live(reading, "").unwrap();
        WORKER.submit(
            converter,
            reading.into(),
            String::new(),
            move |reading, surface| {
                let _ = result_tx.send((reading, surface));
            },
        );
        release_tx.send(()).unwrap();

        assert_eq!(
            result_rx.recv_timeout(timeout).unwrap(),
            (reading.into(), expected)
        );
        assert!(result_rx.try_recv().is_err());
    }
}
