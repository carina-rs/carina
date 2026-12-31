use std::sync::Arc;
use std::time::Duration;

use std::sync::Mutex as StdMutex;

use tokio::sync::{Mutex, Notify, oneshot};
use tokio::task::JoinHandle;

use crate::{BackendError, HeldLock, StateBackend};

/// Starts the single renewal task that owns a state lock during execution.
pub struct LockHeartbeat;

/// Owns both the lock capability and its renewal task.
///
/// Use [`HeartbeatGuard::writer`] for state checkpoints while renewals are
/// active. Call [`HeartbeatGuard::stop`] before the final raw state save or
/// lock release, including after catching an execution panic. Dropping the
/// guard aborts the task without returning the lock capability.
pub struct HeartbeatGuard {
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<Result<(), BackendError>>>,
    backend: Arc<dyn StateBackend>,
    ownership: Arc<LockOwnership>,
}

/// Serialized state writer that shares the heartbeat's current lock capability.
///
/// Clones all point at the same lock slot. A write holds that slot's mutex and
/// uses the heartbeat's current capability, so it cannot race a renewal.
#[derive(Clone)]
pub struct LockedStateWriter {
    backend: Arc<dyn StateBackend>,
    ownership: Arc<LockOwnership>,
}

struct LockOwnership {
    lock: Mutex<Option<HeldLock>>,
    lost_message: StdMutex<Option<String>>,
    on_lost: StdMutex<Option<Box<dyn FnOnce() + Send + 'static>>>,
    lost: Notify,
}

impl LockOwnership {
    fn new(lock: HeldLock, on_lost: impl FnOnce() + Send + 'static) -> Self {
        Self {
            lock: Mutex::new(Some(lock)),
            lost_message: StdMutex::new(None),
            on_lost: StdMutex::new(Some(Box::new(on_lost))),
            lost: Notify::new(),
        }
    }

    fn record_lock_loss(&self, error: &BackendError) {
        let BackendError::LockNotHeld(message) = error else {
            return;
        };
        let first_loss = {
            let mut recorded = self
                .lost_message
                .lock()
                .expect("lock-loss diagnostic mutex poisoned");
            if recorded.is_some() {
                false
            } else {
                *recorded = Some(message.clone());
                true
            }
        };
        if !first_loss {
            return;
        }
        if let Some(on_lost) = self
            .on_lost
            .lock()
            .expect("lock-loss callback mutex poisoned")
            .take()
        {
            on_lost();
        }
        self.lost.notify_one();
    }

    fn lock_loss_error(&self) -> Option<BackendError> {
        self.lost_message
            .lock()
            .expect("lock-loss diagnostic mutex poisoned")
            .as_ref()
            .map(|message| BackendError::LockNotHeld(message.clone()))
    }
}

/// A heartbeat renewal proved that this process no longer owns the state lock.
#[derive(Debug)]
pub struct LockLost {
    error: BackendError,
}

impl LockLost {
    /// Consume the terminal diagnostic and return its backend detail.
    pub fn into_error(self) -> BackendError {
        self.error
    }
}

impl std::fmt::Display for LockLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "state lock heartbeat lost ownership: {}", self.error)
    }
}

impl std::error::Error for LockLost {}

impl LockHeartbeat {
    /// Start renewing `lock` every third of its TTL.
    pub fn start(
        backend: Arc<dyn StateBackend>,
        lock: HeldLock,
        on_lost: impl FnOnce() + Send + 'static,
    ) -> HeartbeatGuard {
        let interval = (lock.renewal_ttl() / 3).max(Duration::from_millis(1));
        let (stop_tx, mut stop_rx) = oneshot::channel();
        let ownership = Arc::new(LockOwnership::new(lock, on_lost));
        let task_ownership = Arc::clone(&ownership);
        let task_backend = Arc::clone(&backend);
        let task = tokio::spawn(async move {
            let mut warned_for_failure_streak = false;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => return Ok(()),
                    _ = task_ownership.lost.notified() => {
                        return Err(task_ownership.lock_loss_error().expect(
                            "lock-loss notification must carry a diagnostic",
                        ));
                    }
                    _ = tokio::time::sleep(interval) => {}
                }

                let mut lock = task_ownership.lock.lock().await;
                if let Some(error) = task_ownership.lock_loss_error() {
                    return Err(error);
                }
                let current = lock
                    .as_ref()
                    .expect("heartbeat lock must exist until the guard stops");
                match task_backend.renew_lock(current).await {
                    Ok(renewed) => {
                        *lock = Some(renewed);
                        warned_for_failure_streak = false;
                    }
                    Err(error @ BackendError::LockNotHeld(_)) => {
                        task_ownership.record_lock_loss(&error);
                        return Err(error);
                    }
                    Err(error) => {
                        // A transient backend failure leaves the current lock
                        // capability intact. Retry on the next tick.
                        if !warned_for_failure_streak {
                            log::warn!(
                                "State lock heartbeat renewal failed; retrying on the next tick: {error}"
                            );
                            warned_for_failure_streak = true;
                        }
                    }
                }
            }
        });

        HeartbeatGuard {
            stop: Some(stop_tx),
            task: Some(task),
            backend,
            ownership,
        }
    }
}

impl LockedStateWriter {
    /// Write state with the heartbeat's current lock capability while
    /// excluding renewal from the same capability slot.
    ///
    /// A plain state document cannot bypass serial preparation.
    ///
    /// ```compile_fail,E0308
    /// use carina_state::{LockedStateWriter, StateFile};
    /// async fn unprepared(writer: &LockedStateWriter, state: &StateFile) {
    ///     writer.write_state(state).await.unwrap();
    /// }
    /// ```
    pub async fn write_state(
        &self,
        state: &crate::PreparedStateWrite<'_>,
    ) -> crate::BackendResult<crate::StateWritten> {
        let slot = self.ownership.lock.lock().await;
        if let Some(error) = self.ownership.lock_loss_error() {
            return Err(error);
        }
        let current = slot.as_ref().ok_or_else(|| {
            BackendError::Io("state lock heartbeat has stopped; writer is no longer active".into())
        })?;
        let result = self
            .backend
            .write_state_locked(state.as_ref(), current)
            .await;
        if let Err(error @ BackendError::LockNotHeld(_)) = &result {
            self.ownership.record_lock_loss(error);
        }
        result
    }
}

impl HeartbeatGuard {
    /// Obtain a state writer backed by the heartbeat's serialized lock slot.
    pub fn writer(&self) -> LockedStateWriter {
        LockedStateWriter {
            backend: Arc::clone(&self.backend),
            ownership: Arc::clone(&self.ownership),
        }
    }

    /// Stop renewals, join any renewal already in progress, and recover the
    /// most recently renewed lock capability.
    pub async fn stop(mut self) -> Result<HeldLock, LockLost> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let outcome = self
            .task
            .as_mut()
            .expect("heartbeat task must exist until stop")
            .await
            .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
        self.task.take();
        self.finish(outcome).await
    }

    /// Stop renewals without waiting for a renewal already in flight.
    ///
    /// Cleanup priority may have only a small process-exit budget. Aborting the
    /// task is safe because the last completed lock capability lives in the
    /// guard-owned slot, not in the renewal future.
    pub async fn stop_for_cleanup(mut self) -> Result<HeldLock, LockLost> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let outcome = if let Some(task) = self.task.take() {
            task.abort();
            match task.await {
                Ok(outcome) => outcome,
                Err(error) if error.is_cancelled() => Ok(()),
                Err(error) => std::panic::resume_unwind(error.into_panic()),
            }
        } else {
            Ok(())
        };
        self.finish(outcome).await
    }

    async fn take_lock(&self) -> HeldLock {
        self.ownership
            .lock
            .lock()
            .await
            .take()
            .expect("heartbeat guard must retain its lock capability")
    }

    async fn finish(&self, outcome: Result<(), BackendError>) -> Result<HeldLock, LockLost> {
        let lock = self.take_lock().await;
        let outcome = match outcome {
            Ok(()) => self.ownership.lock_loss_error().map_or(Ok(()), Err),
            Err(error) => Err(error),
        };
        match outcome {
            Ok(()) => Ok(lock),
            Err(error) => {
                drop(lock);
                Err(LockLost { error })
            }
        }
    }
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, Once};
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::{Notify, Semaphore, oneshot};

    use super::LockHeartbeat;
    use crate::{BackendError, BackendResult, HeldLock, StateBackend, StateFile};

    struct WarningLogger {
        messages: Mutex<Vec<String>>,
    }

    impl log::Log for WarningLogger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() == log::Level::Warn && metadata.target() == "carina_state::heartbeat"
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                self.messages
                    .lock()
                    .expect("warning logger lock")
                    .push(record.args().to_string());
            }
        }

        fn flush(&self) {}
    }

    static WARNING_LOGGER: WarningLogger = WarningLogger {
        messages: Mutex::new(Vec::new()),
    };
    static INIT_WARNING_LOGGER: Once = Once::new();

    fn clear_captured_warnings() {
        INIT_WARNING_LOGGER.call_once(|| {
            log::set_logger(&WARNING_LOGGER).expect("install warning logger");
            log::set_max_level(log::LevelFilter::Warn);
        });
        WARNING_LOGGER
            .messages
            .lock()
            .expect("warning logger lock")
            .clear();
    }

    fn captured_warnings() -> Vec<String> {
        WARNING_LOGGER
            .messages
            .lock()
            .expect("warning logger lock")
            .clone()
    }

    fn renewal_stamp(sequence: usize) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(4_102_444_800, 0).unwrap()
            + chrono::Duration::milliseconds(i64::try_from(sequence).unwrap())
    }

    struct RecordingBackend {
        renewals: AtomicUsize,
        renewing: AtomicBool,
        save_overlapped_renewal: AtomicBool,
        write_used_latest_lock: AtomicBool,
        renewals_at_write: AtomicUsize,
        latest_renewed_at: Mutex<Option<chrono::DateTime<chrono::Utc>>>,
        renewal_started: Notify,
        renewal_completed: Semaphore,
        renewal_delay: Duration,
        renewal_never_completes: bool,
        lose_lock: AtomicBool,
        transient_failure_script: Mutex<VecDeque<bool>>,
    }

    impl RecordingBackend {
        fn new(renewal_delay: Duration) -> Self {
            Self {
                renewals: AtomicUsize::new(0),
                renewing: AtomicBool::new(false),
                save_overlapped_renewal: AtomicBool::new(false),
                write_used_latest_lock: AtomicBool::new(false),
                renewals_at_write: AtomicUsize::new(usize::MAX),
                latest_renewed_at: Mutex::new(None),
                renewal_started: Notify::new(),
                renewal_completed: Semaphore::new(0),
                renewal_delay,
                renewal_never_completes: false,
                lose_lock: AtomicBool::new(false),
                transient_failure_script: Mutex::new(VecDeque::new()),
            }
        }

        fn with_never_completing_renewal() -> Self {
            Self {
                renewal_never_completes: true,
                ..Self::new(Duration::ZERO)
            }
        }

        fn with_transient_failure_script(script: impl IntoIterator<Item = bool>) -> Self {
            Self {
                transient_failure_script: Mutex::new(script.into_iter().collect()),
                ..Self::new(Duration::ZERO)
            }
        }
    }

    #[async_trait]
    impl StateBackend for RecordingBackend {
        fn cleanup_budget(&self) -> carina_core::shutdown::CleanupBudget {
            carina_core::shutdown::CleanupBudget::TWO_SECOND
        }

        async fn read_state(&self) -> BackendResult<Option<StateFile>> {
            Ok(None)
        }

        async fn read_state_bytes(&self) -> BackendResult<Option<crate::RawState>> {
            Ok(None)
        }

        async fn write_state(
            &self,
            _state: &StateFile,
            _section: &carina_core::shutdown::CleanupSection,
        ) -> BackendResult<crate::StateWritten> {
            Ok(crate::StateWritten)
        }

        async fn acquire_lock(
            &self,
            operation: &str,
            section: carina_core::shutdown::CleanupSection,
        ) -> BackendResult<crate::HeldLock> {
            Ok(crate::HeldLock::for_test_with_section(
                crate::LockInfo::for_test(operation),
                section,
            ))
        }

        async fn release_lock(&self, _lock: &crate::HeldLock) -> BackendResult<()> {
            Ok(())
        }

        async fn renew_lock(&self, lock: &crate::HeldLock) -> BackendResult<crate::HeldLock> {
            if self.lose_lock.load(Ordering::SeqCst) {
                return Err(BackendError::LockNotHeld(
                    "test lock was replaced".to_string(),
                ));
            }
            if self
                .transient_failure_script
                .lock()
                .expect("transient failure script lock")
                .pop_front()
                .unwrap_or(false)
            {
                return Err(BackendError::Io("temporary test failure".to_string()));
            }
            if self.renewing.swap(true, Ordering::SeqCst) {
                return Err(BackendError::LockNotHeld(
                    "concurrent renewal replaced the lock capability".to_string(),
                ));
            }
            self.renewal_started.notify_one();
            if self.renewal_never_completes {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(self.renewal_delay).await;
            let sequence = self.renewals.fetch_add(1, Ordering::SeqCst) + 1;
            let renewed = lock.renewed_at_for_test(renewal_stamp(sequence));
            *self.latest_renewed_at.lock().expect("latest renewed lock") =
                Some(renewed.last_updated());
            self.renewal_completed.add_permits(1);
            self.renewing.store(false, Ordering::SeqCst);
            Ok(renewed)
        }

        async fn write_state_locked(
            &self,
            _state: &StateFile,
            lock: &crate::HeldLock,
        ) -> BackendResult<crate::StateWritten> {
            self.renewals_at_write
                .store(self.renewals.load(Ordering::SeqCst), Ordering::SeqCst);
            if self.renewing.load(Ordering::SeqCst) {
                self.save_overlapped_renewal.store(true, Ordering::SeqCst);
            }
            let used_latest = self
                .latest_renewed_at
                .lock()
                .expect("latest renewed lock")
                .is_some_and(|last_updated| last_updated == lock.last_updated());
            self.write_used_latest_lock
                .store(used_latest, Ordering::SeqCst);
            Ok(crate::StateWritten)
        }

        async fn force_unlock(&self, _lock_id: &str) -> BackendResult<()> {
            Ok(())
        }

        async fn storage_readiness(&self) -> BackendResult<crate::StorageReadiness> {
            Ok(crate::StorageReadiness::Ready)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_renews_and_stop_returns_the_latest_lock() {
        let backend = Arc::new(RecordingBackend::new(Duration::ZERO));
        let lock = HeldLock::for_test_with_timeout("apply", Duration::from_millis(60));
        let original_id = lock.id().to_owned();
        let guard =
            LockHeartbeat::start(backend.clone(), lock, || panic!("lock should not be lost"));

        tokio::time::timeout(
            Duration::from_secs(5),
            backend.renewal_completed.acquire_many(2),
        )
        .await
        .expect("heartbeat should complete two renewals")
        .expect("renewal completion semaphore must remain open")
        .forget();
        let renewed = guard.stop().await.expect("lock should remain held");

        assert!(backend.renewals.load(Ordering::SeqCst) >= 2);
        assert_eq!(renewed.id(), original_id);
        let last_sequence = backend.renewals.load(Ordering::SeqCst);
        assert_eq!(renewed.last_updated(), renewal_stamp(last_sequence));
        assert_ne!(renewed.last_updated(), renewal_stamp(1));
        assert_eq!(
            Some(renewed.last_updated()),
            *backend.latest_renewed_at.lock().unwrap(),
            "stop must return the last completed renewal's capability"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stop_joins_an_in_progress_renewal_before_save() {
        let backend = Arc::new(RecordingBackend::new(Duration::from_millis(50)));
        let lock = HeldLock::for_test_with_timeout("destroy", Duration::from_millis(30));
        let guard =
            LockHeartbeat::start(backend.clone(), lock, || panic!("lock should not be lost"));

        backend.renewal_started.notified().await;
        let lock = guard.stop().await.expect("lock should remain held");
        backend
            .write_state_locked(&StateFile::new(), &lock)
            .await
            .unwrap();

        assert_eq!(backend.renewals.load(Ordering::SeqCst), 1);
        assert!(!backend.save_overlapped_renewal.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn stopped_writer_fails_without_writing_or_invalidating_returned_lock() {
        let backend = Arc::new(RecordingBackend::new(Duration::ZERO));
        let lock = HeldLock::for_test_with_timeout("apply", Duration::from_millis(60));
        let lock_id = lock.id().to_owned();
        let guard =
            LockHeartbeat::start(backend.clone(), lock, || panic!("lock should not be lost"));
        let writer = guard.writer();
        let lock = guard.stop().await.expect("lock should remain held");
        let mut state = StateFile::new();
        let document = state.prepare_write();

        let error = writer
            .write_state(&document)
            .await
            .expect_err("a stopped writer must return an error");

        assert!(!matches!(error, BackendError::LockNotHeld(_)));
        assert_eq!(error.save_failure_kind(), crate::SaveFailureKind::Failed);
        assert!(writer.ownership.lock_loss_error().is_none());
        assert_eq!(backend.renewals_at_write.load(Ordering::SeqCst), usize::MAX);
        assert_eq!(lock.id(), lock_id);
        backend
            .write_state_locked(document.as_ref(), &lock)
            .await
            .expect("the returned lock must still allow a direct state write");
        backend.release_lock(&lock).await.unwrap();
    }

    #[tokio::test]
    async fn locked_writer_preserves_exact_json_with_preincremented_serial() {
        let directory = tempfile::tempdir().unwrap();
        let state_path = directory.path().join("state.json");
        let backend = Arc::new(crate::LocalBackend::with_path(state_path.clone()));
        let lock = backend
            .acquire_lock("apply", carina_core::shutdown::testing::cleanup_section())
            .await
            .unwrap();
        let guard =
            LockHeartbeat::start(backend.clone(), lock, || panic!("lock should not be lost"));
        let writer = guard.writer();
        let mut state = StateFile::with_lineage("00000000-0000-0000-0000-000000004814".into());
        state.serial = 41;
        state.carina_version = "older-version".into();
        let document = state.prepare_write();

        // This exact JSON is the locked writer's pre-refactor output for serial 41.
        let expected = format!(
            r#"{{
  "version": 23,
  "exports_version": 1,
  "serial": 42,
  "lineage": "00000000-0000-0000-0000-000000004814",
  "carina_version": "{}",
  "resources": []
}}
"#,
            env!("CARGO_PKG_VERSION"),
        );
        writer.write_state(&document).await.unwrap();
        assert_eq!(std::fs::read_to_string(&state_path).unwrap(), expected);
        assert_eq!(
            state.serial, 42,
            "the writer must not increment the serial again"
        );

        let lock = guard.stop().await.unwrap();
        backend.release_lock(&lock).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn writer_serializes_with_renewal_uses_latest_lock_and_heartbeat_continues() {
        let backend = Arc::new(RecordingBackend::new(Duration::from_millis(50)));
        let lock = HeldLock::for_test_with_timeout("apply", Duration::from_millis(30));
        let guard =
            LockHeartbeat::start(backend.clone(), lock, || panic!("lock should not be lost"));
        let writer = guard.writer();

        backend.renewal_started.notified().await;
        let mut state = StateFile::new();
        let document = state.prepare_write();
        writer
            .write_state(&document)
            .await
            .expect("writer must wait for the renewal and keep ownership");
        let renewals_after_write = backend.renewals.load(Ordering::SeqCst);
        backend
            .renewal_completed
            .acquire()
            .await
            .expect("first heartbeat renewal completion must be recorded")
            .forget();

        tokio::time::timeout(Duration::from_secs(5), backend.renewal_completed.acquire())
            .await
            .expect("heartbeat must continue renewing after the write")
            .expect("renewal semaphore must remain open")
            .forget();
        let _lock = guard.stop().await.expect("lock should remain held");

        assert_eq!(state.serial, 1);
        assert_eq!(
            backend.renewals_at_write.load(Ordering::SeqCst),
            1,
            "checkpoint writes must reuse the heartbeat's current capability without renewing"
        );
        assert!(backend.renewals.load(Ordering::SeqCst) > renewals_after_write);
        assert!(
            !backend.save_overlapped_renewal.load(Ordering::SeqCst),
            "renewal and write must use the same serialized lock slot"
        );
        assert!(
            backend.write_used_latest_lock.load(Ordering::SeqCst),
            "state write must receive the capability returned by the heartbeat renewal"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_stop_aborts_an_in_progress_renewal_and_returns_the_last_lock() {
        let backend = Arc::new(RecordingBackend::with_never_completing_renewal());
        let renewal_started = backend.renewal_started.notified();
        tokio::pin!(renewal_started);
        let lock = HeldLock::for_test_with_timeout("destroy", Duration::from_millis(30));
        let lock_id = lock.id().to_owned();
        let guard =
            LockHeartbeat::start(backend.clone(), lock, || panic!("lock should not be lost"));

        renewal_started.await;
        let returned = tokio::time::timeout(Duration::from_millis(100), guard.stop_for_cleanup())
            .await
            .expect("cleanup-priority stop must not wait for a hung renewal")
            .expect("aborting an in-flight renewal does not prove lock loss");

        assert_eq!(returned.id(), lock_id);
    }

    #[tokio::test(start_paused = true)]
    async fn transient_renewal_failure_warns_once_per_failure_streak() {
        clear_captured_warnings();
        let backend = Arc::new(RecordingBackend::with_transient_failure_script([
            true, true, false, true, true, false,
        ]));
        let lock = HeldLock::for_test_with_timeout("apply", Duration::from_millis(30));
        let guard =
            LockHeartbeat::start(backend.clone(), lock, || panic!("lock should not be lost"));

        tokio::time::timeout(
            Duration::from_secs(5),
            backend.renewal_completed.acquire_many(2),
        )
        .await
        .expect("heartbeat should recover from both scripted failure streaks")
        .expect("renewal completion semaphore must remain open")
        .forget();
        let _lock = guard.stop().await.expect("lock should remain held");

        assert!(
            backend
                .transient_failure_script
                .lock()
                .expect("transient failure script lock")
                .is_empty(),
            "heartbeat must consume every scripted renewal outcome"
        );
        let warnings = captured_warnings();
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
        assert!(
            warnings
                .iter()
                .all(|warning| warning.contains("I/O error: temporary test failure")),
            "warnings must preserve the backend diagnostic: {warnings:?}"
        );
    }

    #[tokio::test]
    async fn lock_not_held_is_reported_by_the_guard() {
        let backend = Arc::new(RecordingBackend::new(Duration::ZERO));
        backend.lose_lock.store(true, Ordering::SeqCst);
        let lock = HeldLock::for_test_with_timeout("apply", Duration::from_millis(30));
        let (lost_tx, lost_rx) = oneshot::channel();
        let guard = LockHeartbeat::start(backend, lock, move || {
            let _ = lost_tx.send(());
        });

        lost_rx.await.expect("LockNotHeld should be observable");
        let lost = guard.stop().await.expect_err("guard must report lock loss");
        let rendered = lost.to_string();
        assert!(rendered.contains("test lock was replaced"));
        assert_eq!(rendered.matches("test lock was replaced").count(), 1);
        assert!(
            std::error::Error::source(&lost).is_none(),
            "LockLost is a terminal diagnostic"
        );
        assert!(matches!(lost.into_error(), BackendError::LockNotHeld(_)));
    }
}
