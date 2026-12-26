use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Shared terminal progress, including effects materialized while calls run.
#[derive(Debug, Clone)]
pub struct ProgressCounter {
    state: Arc<Mutex<ProgressInfo>>,
}

impl ProgressCounter {
    pub fn new(total: usize) -> Self {
        Self::with_completed(0, total)
    }

    pub fn with_completed(completed: usize, total: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(ProgressInfo { completed, total })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ProgressInfo> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn add_total(&self, additional: usize) {
        self.lock().total += additional;
    }

    /// Assign the number immediately before emitting a terminal event.
    pub fn emit_terminal<R>(&self, emit: impl for<'a> FnOnce(&'a ProgressInfo) -> R) -> R {
        let progress = {
            let mut state = self.lock();
            state.completed += 1;
            ProgressInfo {
                completed: state.completed,
                total: state.total,
            }
        };
        emit(&progress)
    }

    /// Meta effects report progress without consuming an actionable number.
    pub fn emit_without_number<R>(&self, emit: impl for<'a> FnOnce(&'a ProgressInfo) -> R) -> R {
        let progress = {
            let state = self.lock();
            ProgressInfo {
                completed: state.completed,
                total: state.total,
            }
        };
        emit(&progress)
    }
}

/// A terminal counter borrowed only while [`ProgressCounter`] emits an event.
///
/// ```compile_fail,E0451
/// use carina_core::executor::ProgressInfo;
/// let progress = ProgressInfo { completed: 1, total: 1 };
/// ```
///
/// ```compile_fail,E0507
/// use carina_core::executor::ProgressCounter;
/// let counter = ProgressCounter::new(1);
/// let progress = counter.emit_terminal(|progress| *progress);
/// ```
#[derive(Debug)]
pub struct ProgressInfo {
    completed: usize,
    total: usize,
}

impl ProgressInfo {
    pub fn completed(&self) -> usize {
        self.completed
    }
    pub fn total(&self) -> usize {
        self.total
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(completed: usize, total: usize) -> Self {
        Self { completed, total }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::catch_unwind;

    #[test]
    fn poisoned_counter_numbers_the_next_emission() {
        let counter = ProgressCounter::with_completed(1, 3);
        assert!(
            catch_unwind(|| {
                let _guard = counter.state.lock().unwrap();
                panic!("poison progress counter");
            })
            .is_err()
        );
        assert!(counter.state.is_poisoned());
        counter.add_total(1);
        counter.emit_without_number(|progress| {
            assert_eq!((progress.completed(), progress.total()), (1, 4));
        });
        counter.emit_terminal(|progress| {
            assert_eq!((progress.completed(), progress.total()), (2, 4));
        });
    }

    #[test]
    fn completion_uses_the_current_materialized_total() {
        let counter = ProgressCounter::new(1);
        let in_flight = counter.clone();
        counter.add_total(2);
        in_flight.emit_terminal(|progress| {
            assert_eq!((progress.completed(), progress.total()), (1, 3));
        });
        counter.emit_terminal(|progress| assert_eq!(progress.completed(), 2));
    }

    #[test]
    fn emission_releases_the_counter_lock_and_meta_effects_do_not_increment() {
        let counter = ProgressCounter::new(2);
        counter.emit_terminal(|progress| {
            assert_eq!(progress.completed(), 1);
            counter.emit_without_number(|current| assert_eq!(current.completed(), 1));
            counter.add_total(1);
            counter.emit_terminal(|next| {
                assert_eq!((next.completed(), next.total()), (2, 3));
            });
        });
    }
}
