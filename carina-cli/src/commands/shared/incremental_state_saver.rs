use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use carina_core::executor::{ExecutionCheckpointSink, ExecutionResult, ExecutionResultPublisher};
use carina_core::shutdown::{CleanupInterrupted, LoopStep, ShutdownToken};
use carina_state::{BackendError, LockedStateWriter, StateBackend, StateFile};
use tokio::sync::oneshot;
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

    pub(crate) async fn write_state(&self, state: &mut StateFile) -> Result<(), AppError> {
        match self {
            Self::Locked(writer) => writer.write_state(state).await.map_err(AppError::Backend),
            Self::Unlocked { backend, section } => {
                state.increment_serial();
                backend
                    .write_state(state, section.as_ref())
                    .await
                    .map_err(AppError::Backend)
            }
        }
    }

    pub(crate) async fn write_removals(
        &self,
        state: &mut StateFile,
        removed: &carina_state::RemovedRows,
    ) -> Result<(), AppError> {
        removed.apply_to(state);
        self.write_state(state).await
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

/// Coalescing background state saver.
///
/// While one write is in progress, a watch channel retains only the newest
/// cumulative snapshot. Normal stop waits for the current write and discards
/// anything queued behind it; cleanup-priority stop aborts it promptly. The
/// final write rebuilds from [`FinalStateBase`] and therefore supersedes any
/// discarded snapshot.
pub(crate) struct IncrementalStateSaver<S = carina_core::resource::ModuleSource> {
    checkpoint_sink: Option<ExecutionCheckpointSink<S>>,
    publisher: ExecutionResultPublisher<S>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
    base_state: StateFile,
    latest_attempted_serial: Arc<AtomicU64>,
    #[cfg(test)]
    durability: carina_core::executor::CheckpointDurability,
}

impl<S: Clone + Send + Sync + 'static> IncrementalStateSaver<S> {
    pub(crate) fn start(
        base_state: StateFile,
        writer: MidRunStateWriter,
        build_state: impl Fn(StateFile, &ExecutionResult<S>) -> Result<StateFile, AppError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let (stop_tx, mut stop_rx) = oneshot::channel();
        let latest_attempted_serial = Arc::new(AtomicU64::new(base_state.serial));
        let task_serial = Arc::clone(&latest_attempted_serial);
        let task_base = base_state.clone();
        let (checkpoint_sink, mut receiver) =
            ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult<S>>| {
                let state = build_state(task_base.clone(), snapshot.as_ref());
                let task_serial = Arc::clone(&task_serial);
                let writer = writer.clone();
                async move {
                    let mut state = state?;
                    let previous_serial = task_serial.fetch_add(1, Ordering::SeqCst);
                    state.serial = previous_serial;
                    writer.write_state(&mut state).await
                }
            });
        let publisher = checkpoint_sink.result_publisher();
        #[cfg(test)]
        let durability = receiver.durability_for_test();
        let task = tokio::spawn(async move {
            let mut warned_for_failure_streak = false;
            loop {
                let checkpoint = tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    checkpoint = receiver.next() => checkpoint,
                };
                let Some(checkpoint) = checkpoint else {
                    break;
                };
                match checkpoint.persist().await {
                    Ok(()) => {
                        warned_for_failure_streak = false;
                    }
                    Err(AppError::Backend(BackendError::LockNotHeld(_))) => {
                        break;
                    }
                    Err(error) => {
                        if !warned_for_failure_streak {
                            log::warn!(
                                "Incremental state checkpoint failed; retrying with the next snapshot: {error}"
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
            checkpoint_sink: Some(checkpoint_sink),
            publisher,
            stop: Some(stop_tx),
            task: Some(task),
            base_state,
            latest_attempted_serial,
            #[cfg(test)]
            durability,
        }
    }

    pub(crate) fn result_publisher(&self) -> ExecutionResultPublisher<S> {
        self.publisher.clone()
    }

    pub(crate) fn checkpoint_sink(&mut self) -> ExecutionCheckpointSink<S> {
        self.checkpoint_sink
            .take()
            .expect("a saver hands its unique sink to one executor")
    }

    #[cfg(test)]
    fn durability(&self) -> carina_core::executor::CheckpointDurability {
        self.durability.clone()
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
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use carina_core::executor::{CheckpointGeneration, ExecutionResult};
    use carina_core::shutdown::ShutdownToken;
    use carina_state::{BackendError, BackendResult, LockInfo, StateBackend, StateFile};
    use tokio::sync::{Notify, Semaphore};

    use super::{IncrementalStateSaver, MidRunStateWriter};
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
        fail_next_write: AtomicBool,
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
                fail_next_write: AtomicBool::new(false),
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
        ) -> BackendResult<()> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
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
            if self.fail_next_write.swap(false, Ordering::SeqCst) {
                self.write_completed.notify_one();
                return Err(BackendError::LockNotFound("injected write failure".into()));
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
            Ok(())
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
        ) -> BackendResult<()> {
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

    fn start_saver(backend: Arc<RecordingBackend>) -> IncrementalStateSaver {
        IncrementalStateSaver::start(
            StateFile::new(),
            MidRunStateWriter::unlocked_for_test(backend),
            |mut state, checkpoint: &ExecutionResult| {
                state.insert_export_json_for_test(
                    "checkpoint",
                    serde_json::json!(checkpoint.success_count),
                );
                Ok(state)
            },
        )
    }

    fn checkpoint_publisher(saver: &mut IncrementalStateSaver) -> impl Fn(usize) + use<> {
        let sink = saver.checkpoint_sink();
        move |checkpoint| {
            let mut result = ExecutionResult::empty();
            result.success_count = checkpoint;
            sink.publish_for_test(&result);
        }
    }

    #[tokio::test]
    async fn saver_acknowledges_the_execution_snapshot_it_wrote() {
        let backend = Arc::new(RecordingBackend::slow_first());
        let mut saver = IncrementalStateSaver::start(
            StateFile::new(),
            MidRunStateWriter::unlocked_for_test(backend.clone()),
            |mut state, _: &ExecutionResult| {
                state.insert_export_json_for_test("checkpoint", serde_json::json!(1));
                Ok(state)
            },
        );
        let durability = saver.durability();
        let sink = saver.checkpoint_sink();
        sink.publish_for_test(&ExecutionResult::empty());
        backend.first_started.notified().await;
        assert_eq!(
            durability.status_for_test().0,
            CheckpointGeneration::default()
        );
        backend.release_first.add_permits(1);
        backend.write_completed.notified().await;
        assert_eq!(
            durability.status_for_test().0,
            CheckpointGeneration::for_test(1),
            "every saver must acknowledge the generation of the snapshot it wrote"
        );
        saver.stop(&ShutdownToken::running()).await;
    }

    #[tokio::test]
    async fn slow_write_coalesces_queued_snapshots_to_the_newest() {
        let backend = Arc::new(RecordingBackend::slow_first());
        let mut saver = start_saver(backend.clone());
        let publisher = checkpoint_publisher(&mut saver);
        let durability = saver.durability();

        publisher(1);
        backend.first_started.notified().await;
        assert_eq!(
            durability.status_for_test().0,
            CheckpointGeneration::default()
        );
        publisher(2);
        publisher(3);
        backend.release_first.add_permits(1);
        while backend.writes().len() < 2 {
            backend.write_completed.notified().await;
        }

        let _final_base = saver.stop(&ShutdownToken::running()).await;
        assert_eq!(backend.writes(), [1, 3]);
        assert_eq!(backend.serials(), [1, 2]);
        assert_eq!(
            durability.status_for_test().0,
            CheckpointGeneration::for_test(3)
        );
    }

    #[tokio::test]
    async fn stopping_saver_before_final_write_makes_final_write_last() {
        let backend = Arc::new(RecordingBackend::immediate());
        let mut saver = start_saver(backend.clone());
        let publisher = checkpoint_publisher(&mut saver);
        publisher(1);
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
        let mut saver = start_saver(backend.clone());
        let publisher = checkpoint_publisher(&mut saver);
        publisher(1);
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
        let mut saver = start_saver(backend.clone());
        let publisher = checkpoint_publisher(&mut saver);
        publisher(1);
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
        let mut saver = start_saver(backend.clone());
        let durability = saver.durability();
        let publisher = checkpoint_publisher(&mut saver);
        publisher(1);
        backend.write_completed.notified().await;
        publisher(2);

        let _final_base = saver.stop(&ShutdownToken::running()).await;
        assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
        assert!(backend.writes().is_empty());
        assert_eq!(
            durability.status_for_test(),
            (
                CheckpointGeneration::default(),
                CheckpointGeneration::for_test(1),
                true
            )
        );
    }

    #[tokio::test]
    async fn create_intent_failed_write_marks_every_queued_generation_and_keeps_failure_after_success()
     {
        let backend = Arc::new(RecordingBackend::slow_first());
        backend.fail_next_write.store(true, Ordering::SeqCst);
        let mut saver = start_saver(backend.clone());
        let durability = saver.durability();
        let publisher = checkpoint_publisher(&mut saver);
        publisher(1);
        backend.first_started.notified().await;
        publisher(2);
        backend.release_first.add_permits(1);
        while backend.writes().is_empty() {
            backend.write_completed.notified().await;
        }
        assert_eq!(backend.writes(), [2]);
        assert_eq!(
            durability.status_for_test(),
            (
                CheckpointGeneration::for_test(2),
                CheckpointGeneration::for_test(2),
                false
            )
        );
        publisher(3);
        while backend.writes().len() < 2 {
            backend.write_completed.notified().await;
        }
        assert_eq!(
            durability.status_for_test(),
            (
                CheckpointGeneration::for_test(3),
                CheckpointGeneration::for_test(2),
                false
            )
        );
        saver.stop(&ShutdownToken::running()).await;
    }

    #[tokio::test]
    async fn create_intent_build_failure_is_acknowledged_without_backend_write() {
        let backend = Arc::new(RecordingBackend::immediate());
        let build_failed = Arc::new(Notify::new());
        let build_notify = build_failed.clone();
        let mut saver = IncrementalStateSaver::start(
            StateFile::new(),
            MidRunStateWriter::unlocked_for_test(backend.clone()),
            move |_, _: &ExecutionResult| {
                build_notify.notify_one();
                Err(crate::error::AppError::Backend(BackendError::LockNotFound(
                    "injected build failure".into(),
                )))
            },
        );
        let durability = saver.durability();
        let publisher = checkpoint_publisher(&mut saver);
        publisher(1);
        build_failed.notified().await;
        assert_eq!(
            durability.status_for_test(),
            (
                CheckpointGeneration::default(),
                CheckpointGeneration::for_test(1),
                false
            )
        );
        assert_eq!(backend.attempts.load(Ordering::SeqCst), 0);
        saver.stop(&ShutdownToken::running()).await;
    }

    #[tokio::test]
    async fn create_intent_locked_writer_acknowledges_only_completed_writes() {
        let backend = Arc::new(RecordingBackend::slow_first());
        let lock = backend
            .acquire_lock("apply", carina_core::shutdown::testing::cleanup_section())
            .await
            .unwrap();
        let heartbeat = carina_state::LockHeartbeat::start(backend.clone(), lock, || {});
        let mut saver = IncrementalStateSaver::start(
            StateFile::new(),
            MidRunStateWriter::locked(heartbeat.writer()),
            |mut state, checkpoint: &ExecutionResult| {
                state.insert_export_json_for_test(
                    "checkpoint",
                    serde_json::json!(checkpoint.success_count),
                );
                Ok(state)
            },
        );
        let durability = saver.durability();
        let publisher = checkpoint_publisher(&mut saver);
        publisher(1);
        backend.first_started.notified().await;
        assert_eq!(
            durability.status_for_test().0,
            CheckpointGeneration::default()
        );
        backend.release_first.add_permits(1);
        backend.write_completed.notified().await;
        assert_eq!(
            durability.status_for_test().0,
            CheckpointGeneration::for_test(1)
        );
        saver.stop(&ShutdownToken::running()).await;
        heartbeat.stop().await.unwrap();
    }
}
