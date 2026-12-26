//! Provider-call time, excluding waits for a shared guest instance.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// Time from provider dispatch to its result, including retries and polling.
/// `Effect::Wait` stores its elapsed waiting time, including instance waits,
/// through the crate-private constructor instead.
///
/// ```compile_fail,E0423
/// use carina_core::provider_call_time::ProviderCallTime;
/// let duration = ProviderCallTime(std::time::Duration::ZERO);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCallTime(Duration);

impl ProviderCallTime {
    pub fn get(self) -> Duration {
        self.0
    }

    pub fn not_called() -> Self {
        Self(Duration::ZERO)
    }

    pub(crate) fn wait_elapsed(duration: Duration) -> Self {
        Self(duration)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(duration: Duration) -> Self {
        Self(duration)
    }
}

#[derive(Default)]
struct PausedTime {
    total: Duration,
    since: Option<Instant>,
    depth: usize,
}

impl PausedTime {
    fn total(&self) -> Duration {
        self.total + self.since.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

tokio::task_local! {
    static CALL_CLOCK: Arc<Mutex<PausedTime>>;
}

/// Each future installs its own scope on every poll, even within one task.
pub async fn measure<F: Future>(future: F) -> (F::Output, ProviderCallTime) {
    let paused = Arc::new(Mutex::new(PausedTime::default()));
    CALL_CLOCK
        .scope(Arc::clone(&paused), async move {
            let started = Instant::now();
            let result = future.await;
            let elapsed = started.elapsed();
            let excluded = paused.lock().expect("call clock poisoned").total();
            (result, ProviderCallTime(elapsed.saturating_sub(excluded)))
        })
        .await
}

struct InstanceWait(Arc<Mutex<PausedTime>>);

impl Drop for InstanceWait {
    fn drop(&mut self) {
        let mut paused = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        paused.depth = paused.depth.saturating_sub(1);
        if paused.depth == 0
            && let Some(since) = paused.since.take()
        {
            paused.total += since.elapsed();
        }
    }
}

/// Await the instance queue; callers without a measured scope simply await.
pub async fn while_waiting_for_instance<F: Future>(future: F) -> F::Output {
    let _wait = CALL_CLOCK
        .try_with(|clock| {
            let mut paused = clock.lock().expect("call clock poisoned");
            if paused.depth == 0 {
                paused.since = Some(Instant::now());
            }
            paused.depth += 1;
            InstanceWait(Arc::clone(clock))
        })
        .ok();
    future.await
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{StreamExt, stream::FuturesUnordered};
    use std::panic::catch_unwind;
    use std::time::Duration;
    use tokio::sync::Mutex;

    fn poisoned_call_clock() -> Arc<std::sync::Mutex<PausedTime>> {
        let clock = Arc::new(std::sync::Mutex::new(PausedTime {
            since: Some(Instant::now()),
            depth: 1,
            ..Default::default()
        }));
        assert!(
            catch_unwind(|| {
                let _guard = clock.lock().unwrap();
                panic!("poison call clock");
            })
            .is_err()
        );
        assert!(clock.is_poisoned());
        clock
    }

    #[test]
    fn instance_wait_drop_recovers_a_poisoned_clock() {
        let clock = poisoned_call_clock();
        drop(InstanceWait(Arc::clone(&clock)));
        let paused = clock.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(paused.depth, 0);
        assert!(paused.since.is_none());
    }

    #[test]
    fn instance_wait_drop_preserves_the_original_panic_with_a_poisoned_clock() {
        let clock = poisoned_call_clock();
        let result = catch_unwind(|| {
            let _wait = InstanceWait(Arc::clone(&clock));
            panic!("original panic");
        });
        let payload = result.expect_err("original panic must propagate");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"original panic"));
        let paused = clock.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(paused.depth, 0);
        assert!(paused.since.is_none());
    }

    #[test]
    fn instance_wait_drop_tolerates_a_missing_start_time() {
        for depth in [0, 1] {
            let clock = Arc::new(std::sync::Mutex::new(PausedTime {
                total: Duration::from_secs(3),
                depth,
                ..Default::default()
            }));
            drop(InstanceWait(Arc::clone(&clock)));
            let paused = clock.lock().unwrap();
            assert_eq!(paused.depth, 0);
            assert_eq!(paused.total, Duration::from_secs(3));
            assert!(paused.since.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn instance_wait_is_excluded() {
        let (_, duration) = measure(async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            while_waiting_for_instance(tokio::time::sleep(Duration::from_secs(100))).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
        })
        .await;
        assert_eq!(duration.get(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_instance_waits_exclude_each_queue_but_include_poll_intervals() {
        let (_, duration) = measure(async {
            for _ in 0..3 {
                while_waiting_for_instance(tokio::time::sleep(Duration::from_secs(100))).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        })
        .await;
        assert_eq!(duration.get(), Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_calls_have_independent_pause_totals() {
        let mutex = Mutex::new(());
        let calls = FuturesUnordered::new();
        for seconds in [2, 3] {
            let mutex = &mutex;
            calls.push(measure(async move {
                let _guard = while_waiting_for_instance(mutex.lock()).await;
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                seconds
            }));
        }
        let results: Vec<_> = calls.collect().await;
        assert_eq!(results.len(), 2);
        for (seconds, duration) in results {
            assert_eq!(duration.get(), Duration::from_secs(seconds));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_queue_wait_stops_pausing_the_call() {
        let mutex = Mutex::new(());
        let _guard = mutex.lock().await;
        let (_, duration) = measure(async {
            assert!(
                tokio::time::timeout(
                    Duration::from_secs(100),
                    while_waiting_for_instance(mutex.lock()),
                )
                .await
                .is_err()
            );
            tokio::time::sleep(Duration::from_secs(3)).await;
        })
        .await;
        assert_eq!(duration.get(), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn instance_wait_without_a_clock_just_awaits() {
        assert_eq!(while_waiting_for_instance(async { 42 }).await, 42);
    }

    #[tokio::test(start_paused = true)]
    async fn measuring_starts_on_the_first_poll() {
        let call = measure(async { tokio::time::sleep(Duration::from_secs(3)).await });
        tokio::time::advance(Duration::from_secs(100)).await;
        let ((), duration) = call.await;
        assert_eq!(duration.get(), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_a_measured_queue_wait_restores_the_scope() {
        let mutex = Mutex::new(());
        let _held = mutex.lock().await;
        let mut call = Box::pin(measure(while_waiting_for_instance(mutex.lock())));
        assert!(futures::poll!(call.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(100)).await;
        drop(call);
        let ((), duration) = measure(tokio::time::sleep(Duration::from_secs(3))).await;
        assert_eq!(duration.get(), Duration::from_secs(3));
    }
}
