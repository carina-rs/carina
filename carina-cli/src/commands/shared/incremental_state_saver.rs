use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use carina_core::shutdown::{CleanupInterrupted, LoopStep, ShutdownToken};
use carina_state::{BackendError, LockedStateWriter, PreparedStateWrite, StateBackend, StateFile};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::commands::shared::lock_heartbeat::UnlockedStateLock;
use crate::error::AppError;

/// State-write capability used only while effect execution is still running.
///
/// The locked arm can only be obtained from the heartbeat guard, which makes
/// the heartbeat and incremental saves share one serialized lock owner. The
/// unlocked arm retains the cleanup section registered at `--lock=false`.
#[derive(Clone)]
pub(crate) enum MidRunStateWriter {
    Locked(LockedStateWriter),
    Unlocked {
        backend: Arc<dyn StateBackend>,
        section: Arc<carina_core::shutdown::CleanupSection>,
    },
}

impl MidRunStateWriter {
    pub(crate) fn locked(writer: LockedStateWriter) -> Self {
        Self::Locked(writer)
    }

    pub(crate) fn unlocked(backend: Arc<dyn StateBackend>, unlocked: &UnlockedStateLock) -> Self {
        Self::Unlocked {
            backend,
            section: unlocked.section_handle(),
        }
    }

    #[cfg(test)]
    fn unlocked_for_test(backend: Arc<dyn StateBackend>) -> Self {
        Self::Unlocked {
            backend,
            section: Arc::new(carina_core::shutdown::testing::cleanup_section()),
        }
    }

    pub(crate) async fn write_state(
        &self,
        state: &PreparedStateWrite<'_>,
    ) -> carina_state::BackendResult<carina_state::StateWritten> {
        match self {
            Self::Locked(writer) => writer.write_state(state).await,
            Self::Unlocked { backend, section } => {
                backend.write_state(state.as_ref(), section.as_ref()).await
            }
        }
    }

    pub(crate) async fn write_removals(
        &self,
        state: &mut StateFile,
        removed: &carina_state::RemovedRows,
    ) -> Result<(), AppError> {
        removed.apply_to(state);
        let prepared = state.prepare_write();
        self.write_state(&prepared)
            .await
            .map(|_| ())
            .map_err(AppError::Backend)
    }
}

/// Proof that the background saver has stopped before final state is built.
///
/// Production code cannot construct this directly. Consuming it is the only
/// way to obtain the state base used by the final write, which makes the final
/// write statically follow saver shutdown.
pub(crate) struct FinalStateBase {
    state: StateFile,
}

impl FinalStateBase {
    pub(crate) fn into_state(self) -> StateFile {
        self.state
    }

    #[cfg(test)]
    pub(crate) fn for_test(state: Option<StateFile>) -> Self {
        Self {
            state: state.unwrap_or_default(),
        }
    }
}

// A watch sender retains its last value even after its receiver stops. Clear
// that value on every task exit, including abort, so queued record waits settle.
struct ClearCheckpointOnDrop<S> {
    publisher: watch::Sender<Option<Arc<S>>>,
    accepting: Arc<std::sync::Mutex<bool>>,
}
impl<S> Drop for ClearCheckpointOnDrop<S> {
    fn drop(&mut self) {
        let mut accepting = self
            .accepting
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *accepting = false;
        self.publisher.send_replace(None);
    }
}

/// A serial is consumed only after a checkpoint state has been built.
pub(crate) struct StateWriteSerial {
    latest_attempted_serial: Arc<AtomicU64>,
}

impl StateWriteSerial {
    fn assign_to(self, state: &mut StateFile) -> PreparedStateWrite<'_> {
        let previous_serial = self.latest_attempted_serial.fetch_add(1, Ordering::SeqCst);
        state.prepare_write_after(previous_serial)
    }
}

/// Fixed apply-start inputs, retained by the saver for all checkpoint writes.
pub(crate) struct ApplyCheckpointWriter<S> {
    base_state: StateFile,
    writer: MidRunStateWriter,
    inputs: Arc<super::state_writeback::ApplyStateSaveInputs<S>>,
}

impl<S> ApplyCheckpointWriter<S> {
    pub(crate) fn new(
        base_state: StateFile,
        writer: MidRunStateWriter,
        inputs: Arc<super::state_writeback::ApplyStateSaveInputs<S>>,
    ) -> Self {
        Self {
            base_state,
            writer,
            inputs,
        }
    }
}

pub(crate) async fn write_apply_checkpoint<S: Clone>(
    checkpoint: &carina_core::executor::ExecutionCheckpoint<S>,
    fixed: &ApplyCheckpointWriter<S>,
    serial: StateWriteSerial,
) -> Result<(), AppError> {
    use carina_core::executor::CheckpointWriteError;
    let result = async {
        let mut state = fixed
            .inputs
            .build_state(fixed.base_state.clone(), checkpoint.result())?
            .into_state();
        let prepared = serial.assign_to(&mut state);
        checkpoint
            .commit(&prepared, |state| fixed.writer.write_state(state))
            .await
            .map(|_| ())
            .map_err(AppError::Checkpoint)
    }
    .await;
    result.map_err(|error| {
        let error = match error {
            AppError::Checkpoint(error) => error,
            // AppError's transparent backend arm otherwise skips the backend
            // value in its source chain. Retain the original typed write error.
            AppError::Backend(error) => CheckpointWriteError::new(error),
            error => CheckpointWriteError::new(error),
        };
        checkpoint.reject(error.clone());
        AppError::Checkpoint(error)
    })
}

fn lost_state_lock(error: &AppError) -> bool {
    if matches!(error, AppError::Backend(BackendError::LockNotHeld(_))) {
        return true;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = source {
        if matches!(
            error.downcast_ref::<BackendError>(),
            Some(BackendError::LockNotHeld(_))
        ) {
            return true;
        }
        source = error.source();
    }
    false
}

/// Coalescing background state saver.
///
/// While one write is in progress, a watch channel retains only the newest
/// cumulative snapshot. Normal stop waits for the current write and discards
/// anything queued behind it; cleanup-priority stop aborts it promptly. The
/// final write rebuilds from [`FinalStateBase`] and therefore supersedes any
/// discarded snapshot.
pub(crate) struct IncrementalStateSaver<S> {
    publisher: watch::Sender<Option<Arc<S>>>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
    base_state: StateFile,
    latest_attempted_serial: Arc<AtomicU64>,
    accepting: Arc<std::sync::Mutex<bool>>,
}

impl<S: Send + Sync + 'static> IncrementalStateSaver<S> {
    pub(crate) fn start(
        base_state: StateFile,
        writer: MidRunStateWriter,
        build_state: impl Fn(StateFile, &S) -> Result<StateFile, AppError> + Send + Sync + 'static,
    ) -> Self {
        let base = base_state.clone();
        let build_state = Arc::new(build_state);
        Self::start_with_write(
            base_state,
            move |snapshot: Arc<S>, serial: StateWriteSerial| {
                let base = base.clone();
                let build_state = Arc::clone(&build_state);
                let writer = writer.clone();
                Box::pin(async move {
                    let mut state = build_state(base, snapshot.as_ref())?;
                    let prepared = serial.assign_to(&mut state);
                    writer
                        .write_state(&prepared)
                        .await
                        .map(|_| ())
                        .map_err(AppError::Backend)
                })
            },
        )
    }

    pub(crate) fn start_with_write(
        base_state: StateFile,
        write: impl Fn(
            Arc<S>,
            StateWriteSerial,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), AppError>> + Send>,
        > + Send
        + Sync
        + 'static,
    ) -> Self {
        let (sender, mut receiver) = watch::channel::<Option<Arc<S>>>(None);
        let (stop_tx, mut stop_rx) = oneshot::channel();
        let latest_attempted_serial = Arc::new(AtomicU64::new(base_state.serial));
        let task_serial = Arc::clone(&latest_attempted_serial);
        let accepting = Arc::new(std::sync::Mutex::new(true));
        let task_publisher = ClearCheckpointOnDrop {
            publisher: sender.clone(),
            accepting: Arc::clone(&accepting),
        };
        let task = tokio::spawn(async move {
            let _clear_queued_checkpoints = task_publisher;
            let mut warned_for_failure_streak = false;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    changed = receiver.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }

                let Some(snapshot) = receiver.borrow_and_update().clone() else {
                    continue;
                };
                let serial = StateWriteSerial {
                    latest_attempted_serial: Arc::clone(&task_serial),
                };
                match write(snapshot, serial).await {
                    Ok(()) => warned_for_failure_streak = false,
                    Err(error) if lost_state_lock(&error) => break,
                    Err(error) => {
                        if !warned_for_failure_streak {
                            log::warn!(
                                "Incremental state checkpoint failed; retrying with the next snapshot: {}",
                                crate::error::format_error_with_source_chain(&error)
                            );
                            warned_for_failure_streak = true;
                        }
                    }
                }

                match stop_rx.try_recv() {
                    Ok(()) | Err(tokio::sync::oneshot::error::TryRecvError::Closed) => break,
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                }
            }
        });

        Self {
            publisher: sender,
            stop: Some(stop_tx),
            task: Some(task),
            base_state,
            latest_attempted_serial,
            accepting,
        }
    }

    pub(crate) fn publisher(&self) -> watch::Sender<Option<Arc<S>>> {
        self.publisher.clone()
    }

    pub(crate) async fn stop(mut self, shutdown: &ShutdownToken) -> FinalStateBase {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(mut task) = self.task.take() {
            match shutdown.cleanup_aware_loop().step() {
                LoopStep::Abandon => Self::abort_task(task).await,
                LoopStep::Continue(wait) => match wait.until_cleanup_priority(&mut task).await {
                    CleanupInterrupted::Completed(outcome) => {
                        outcome.expect("incremental state saver task panicked");
                    }
                    CleanupInterrupted::Abandoned => Self::abort_task(task).await,
                },
            }
        }
        self.publisher.send_replace(None);
        self.final_state_base()
    }

    async fn abort_task(task: JoinHandle<()>) {
        task.abort();
        match task.await {
            Ok(()) => {}
            Err(error) if error.is_cancelled() => {}
            Err(error) => panic!("incremental state saver task panicked: {error}"),
        }
    }

    fn final_state_base(&self) -> FinalStateBase {
        let mut state = self.base_state.clone();
        state.serial = self.latest_attempted_serial.load(Ordering::SeqCst);
        FinalStateBase { state }
    }
}

impl<S> Drop for IncrementalStateSaver<S> {
    fn drop(&mut self) {
        *self
            .accepting
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = false;
        self.publisher.send_replace(None);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl<S: Clone + Send + Sync + 'static>
    IncrementalStateSaver<carina_core::executor::ExecutionCheckpoint<S>>
{
    pub(crate) fn checkpoint_sink(&self) -> carina_core::executor::ExecutionCheckpointSink<S> {
        let publisher = self.publisher.clone();
        let accepting = Arc::clone(&self.accepting);
        carina_core::executor::ExecutionCheckpointSink::new(move |checkpoint| {
            let accepting = accepting
                .lock()
                .expect("checkpoint publication gate poisoned");
            if *accepting {
                publisher.send_replace(Some(checkpoint));
            } else {
                checkpoint.reject(carina_core::executor::CheckpointWriteError::new(
                    std::io::Error::other("apply state saver stopped"),
                ));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use carina_core::shutdown::ShutdownToken;
    use carina_state::{BackendError, BackendResult, LockInfo, StateBackend, StateFile};
    use tokio::sync::{Notify, Semaphore, watch};

    use super::{ClearCheckpointOnDrop, IncrementalStateSaver, MidRunStateWriter};
    use crate::commands::apply::save_state_unlocked;
    use crate::commands::shared::lock_heartbeat::StateLock;

    struct RecordingBackend {
        writes: std::sync::Mutex<Vec<u64>>,
        serials: std::sync::Mutex<Vec<u64>>,
        attempts: AtomicUsize,
        block_first: AtomicBool,
        first_started: Notify,
        release_first: Semaphore,
        write_completed: Notify,
        lose_lock: AtomicBool,
        reject_stale: AtomicBool,
    }

    impl RecordingBackend {
        fn slow_first() -> Self {
            Self {
                writes: std::sync::Mutex::new(Vec::new()),
                serials: std::sync::Mutex::new(Vec::new()),
                attempts: AtomicUsize::new(0),
                block_first: AtomicBool::new(true),
                first_started: Notify::new(),
                release_first: Semaphore::new(0),
                write_completed: Notify::new(),
                lose_lock: AtomicBool::new(false),
                reject_stale: AtomicBool::new(false),
            }
        }

        fn immediate() -> Self {
            Self {
                block_first: AtomicBool::new(false),
                ..Self::slow_first()
            }
        }

        fn marker(state: &StateFile) -> u64 {
            state
                .exports
                .get("checkpoint")
                .and_then(|value| serde_json::to_value(value).ok())
                .and_then(|value| value.as_u64())
                .expect("test state must contain a checkpoint marker")
        }

        fn writes(&self) -> Vec<u64> {
            self.writes.lock().expect("writes lock").clone()
        }

        fn serials(&self) -> Vec<u64> {
            self.serials.lock().expect("serials lock").clone()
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

        async fn read_state_bytes(&self) -> BackendResult<Option<carina_state::RawState>> {
            Ok(None)
        }

        async fn write_state(
            &self,
            state: &StateFile,
            _section: &carina_core::shutdown::CleanupSection,
        ) -> BackendResult<carina_state::StateWritten> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.reject_stale.load(Ordering::SeqCst) {
                self.write_completed.notify_one();
                return Err(BackendError::StaleStateWrite {
                    lineage: state.lineage.clone(),
                    serial: state.serial,
                    last_written: state.serial + 1,
                });
            }
            if self.lose_lock.load(Ordering::SeqCst) {
                self.write_completed.notify_one();
                return Err(BackendError::LockNotHeld(
                    "test lock was replaced".to_string(),
                ));
            }
            if attempt == 0 && self.block_first.load(Ordering::SeqCst) {
                self.first_started.notify_one();
                self.release_first
                    .acquire()
                    .await
                    .expect("release semaphore")
                    .forget();
            }
            self.writes
                .lock()
                .expect("writes lock")
                .push(Self::marker(state));
            self.serials
                .lock()
                .expect("serials lock")
                .push(state.serial);
            self.write_completed.notify_one();
            Ok(carina_state::StateWritten)
        }

        async fn acquire_lock(
            &self,
            operation: &str,
            section: carina_core::shutdown::CleanupSection,
        ) -> BackendResult<carina_state::HeldLock> {
            Ok(carina_state::HeldLock::for_test_with_section(
                LockInfo::for_test(operation),
                section,
            ))
        }

        async fn release_lock(&self, _lock: &carina_state::HeldLock) -> BackendResult<()> {
            Ok(())
        }

        async fn renew_lock(
            &self,
            lock: &carina_state::HeldLock,
        ) -> BackendResult<carina_state::HeldLock> {
            Ok(lock.renewed_for_test())
        }

        async fn write_state_locked(
            &self,
            state: &StateFile,
            _lock: &carina_state::HeldLock,
        ) -> BackendResult<carina_state::StateWritten> {
            self.write_state(state, &carina_core::shutdown::testing::cleanup_section())
                .await
        }

        async fn force_unlock(&self, _lock_id: &str) -> BackendResult<()> {
            Ok(())
        }

        async fn storage_readiness(
            &self,
        ) -> carina_state::BackendResult<carina_state::StorageReadiness> {
            Ok(carina_state::StorageReadiness::Ready)
        }
    }

    fn start_saver(backend: Arc<RecordingBackend>) -> IncrementalStateSaver<u64> {
        IncrementalStateSaver::start(
            StateFile::new(),
            MidRunStateWriter::unlocked_for_test(backend),
            |mut state, checkpoint| {
                state.insert_export_json_for_test("checkpoint", serde_json::json!(checkpoint));
                Ok(state)
            },
        )
    }

    fn poison_gate(accepting: &std::sync::Mutex<bool>) {
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _accepting = accepting.lock().unwrap();
                panic!("poison checkpoint publication gate for the Drop regression test");
            }))
            .is_err()
        );
        assert!(accepting.is_poisoned());
    }

    #[test]
    fn clear_checkpoint_on_drop_recovers_poisoned_gate() {
        let accepting = Arc::new(std::sync::Mutex::new(true));
        let (publisher, _receiver) = watch::channel(Some(Arc::new(1_u64)));
        let guard = ClearCheckpointOnDrop {
            publisher: publisher.clone(),
            accepting: Arc::clone(&accepting),
        };
        poison_gate(&accepting);

        let dropped = catch_unwind(AssertUnwindSafe(|| drop(guard)));
        let still_accepting = *accepting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cleared = publisher.borrow().is_none();
        accepting.clear_poison();

        assert!(
            dropped.is_ok(),
            "dropping the checkpoint cleanup guard must not panic"
        );
        assert!(!still_accepting, "checkpoint publication must stop");
        assert!(cleared, "the queued checkpoint must be cleared");
    }

    #[tokio::test]
    async fn incremental_state_saver_drop_recovers_poisoned_gate() {
        let backend = Arc::new(RecordingBackend::slow_first());
        let saver = start_saver(backend.clone());
        let accepting = Arc::clone(&saver.accepting);
        let publisher = saver.publisher();
        let task = saver.task.as_ref().expect("saver task").abort_handle();

        // A blocked write keeps a missed abort from looking like normal shutdown.
        publisher.send_replace(Some(Arc::new(1)));
        backend.first_started.notified().await;
        publisher.send_replace(Some(Arc::new(2)));
        poison_gate(&accepting);

        let dropped = catch_unwind(AssertUnwindSafe(|| drop(saver)));
        let still_accepting = *accepting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cleared = publisher.borrow().is_none();
        tokio::task::yield_now().await;
        let task_finished = task.is_finished();
        // Assertion unwinding must also safely drop the task's cleanup guard.
        accepting.clear_poison();
        task.abort();

        assert!(dropped.is_ok(), "dropping the state saver must not panic");
        assert!(!still_accepting, "checkpoint publication must stop");
        assert!(cleared, "the queued checkpoint must be cleared");
        assert!(task_finished, "the background saver task must have ended");
    }

    #[tokio::test]
    async fn failed_state_build_preserves_the_next_checkpoint_and_final_write_serials() {
        let backend = Arc::new(RecordingBackend::immediate());
        let mut base = StateFile::new();
        base.serial = 41;
        let build_failed = Arc::new(Notify::new());
        let failed_notification = Arc::clone(&build_failed);
        let build_attempts = AtomicUsize::new(0);
        let saver = IncrementalStateSaver::start(
            base,
            MidRunStateWriter::unlocked_for_test(backend.clone()),
            move |mut state, checkpoint: &u64| {
                if build_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    failed_notification.notify_one();
                    return Err(crate::error::AppError::Validation(
                        "first state build failed".into(),
                    ));
                }
                state.insert_export_json_for_test("checkpoint", serde_json::json!(checkpoint));
                Ok(state)
            },
        );
        let publisher = saver.publisher();
        publisher.send_replace(Some(Arc::new(1)));
        build_failed.notified().await;
        assert!(backend.writes().is_empty());
        assert_eq!(backend.attempts.load(Ordering::SeqCst), 0);
        assert_eq!(saver.final_state_base().into_state().serial, 41);

        publisher.send_replace(Some(Arc::new(2)));
        backend.write_completed.notified().await;
        assert_eq!(backend.writes(), [2]);
        assert_eq!(
            backend.serials(),
            [42],
            "a failed build must not reserve a serial"
        );

        let mut final_state = saver.stop(&ShutdownToken::running()).await.into_state();
        assert_eq!(
            final_state.serial, 42,
            "final state starts at the last attempted write"
        );
        final_state.insert_export_json_for_test("checkpoint", serde_json::json!(99));
        let lock = StateLock::disabled_for_test();
        let super::super::lock_heartbeat::StateLockMode::Disabled(disabled) = lock.as_ref().mode()
        else {
            unreachable!()
        };
        save_state_unlocked(backend.as_ref(), disabled, &mut final_state)
            .await
            .unwrap();
        assert_eq!(backend.writes(), [2, 99]);
        assert_eq!(backend.serials(), [42, 43]);
        assert_eq!(final_state.serial, 43);
    }

    #[tokio::test]
    async fn slow_write_coalesces_queued_snapshots_to_the_newest() {
        let backend = Arc::new(RecordingBackend::slow_first());
        let saver = start_saver(backend.clone());
        let publisher = saver.publisher();

        publisher.send_replace(Some(Arc::new(1)));
        backend.first_started.notified().await;
        publisher.send_replace(Some(Arc::new(2)));
        publisher.send_replace(Some(Arc::new(3)));
        backend.release_first.add_permits(1);
        while backend.writes().len() < 2 {
            backend.write_completed.notified().await;
        }

        let _final_base = saver.stop(&ShutdownToken::running()).await;
        assert_eq!(backend.writes(), [1, 3]);
        assert_eq!(backend.serials(), [1, 2]);
    }

    #[tokio::test]
    async fn stopping_saver_before_final_write_makes_final_write_last() {
        let backend = Arc::new(RecordingBackend::immediate());
        let saver = start_saver(backend.clone());
        let publisher = saver.publisher();
        publisher.send_replace(Some(Arc::new(1)));
        backend.write_completed.notified().await;

        let final_base = saver.stop(&ShutdownToken::running()).await;
        let mut final_state = final_base.into_state();
        final_state.insert_export_json_for_test("checkpoint", serde_json::json!(99));
        let lock = StateLock::disabled_for_test();
        let super::super::lock_heartbeat::StateLockMode::Disabled(disabled) = lock.as_ref().mode()
        else {
            unreachable!()
        };
        save_state_unlocked(backend.as_ref(), disabled, &mut final_state)
            .await
            .unwrap();

        assert_eq!(backend.writes(), [1, 99]);
        assert_eq!(backend.serials(), [1, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_stop_aborts_an_in_flight_checkpoint_before_final_write() {
        let backend = Arc::new(RecordingBackend::slow_first());
        let saver = start_saver(backend.clone());
        saver.publisher().send_replace(Some(Arc::new(1)));
        backend.first_started.notified().await;
        let (trigger, shutdown) = carina_core::shutdown::testing::shutdown_channel();
        trigger.prioritize_cleanup();

        let final_base =
            tokio::time::timeout(std::time::Duration::from_millis(100), saver.stop(&shutdown))
                .await
                .expect("cleanup stop must not wait for the blocked checkpoint write");
        let mut final_state = final_base.into_state();
        final_state.insert_export_json_for_test("checkpoint", serde_json::json!(99));
        let lock = StateLock::disabled_for_test();
        let super::super::lock_heartbeat::StateLockMode::Disabled(disabled) = lock.as_ref().mode()
        else {
            unreachable!()
        };
        save_state_unlocked(backend.as_ref(), disabled, &mut final_state)
            .await
            .unwrap();

        assert_eq!(backend.writes(), [99]);
        assert_eq!(backend.serials(), [2]);
    }

    #[tokio::test(start_paused = true)]
    async fn normal_stop_escalates_to_cleanup_while_a_checkpoint_is_hung() {
        let backend = Arc::new(RecordingBackend::slow_first());
        let saver = start_saver(backend.clone());
        saver.publisher().send_replace(Some(Arc::new(1)));
        backend.first_started.notified().await;
        let (trigger, shutdown) = carina_core::shutdown::testing::shutdown_channel();

        let mut stop_task = tokio::spawn(async move { saver.stop(&shutdown).await });
        tokio::task::yield_now().await;
        trigger.prioritize_cleanup();

        let outcome =
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut stop_task).await;
        if outcome.is_err() {
            stop_task.abort();
            let _ = stop_task.await;
            panic!("cleanup escalation must abort the already-joining checkpoint write");
        }
        let final_base = outcome
            .expect("checked above")
            .expect("stop task must not panic");

        assert_eq!(final_base.into_state().serial, 1);
        assert!(backend.writes().is_empty());
    }

    #[tokio::test]
    async fn lock_not_held_stops_saver_without_consuming_later_snapshots() {
        let backend = Arc::new(RecordingBackend::immediate());
        backend.lose_lock.store(true, Ordering::SeqCst);
        let saver = start_saver(backend.clone());
        let publisher = saver.publisher();
        publisher.send_replace(Some(Arc::new(1)));
        backend.write_completed.notified().await;
        publisher.send_replace(Some(Arc::new(2)));

        let _final_base = saver.stop(&ShutdownToken::running()).await;
        assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
        assert!(backend.writes().is_empty());
    }

    mod create_record_contracts {
        include!("create_record_saver_tests.rs");
    }
}
