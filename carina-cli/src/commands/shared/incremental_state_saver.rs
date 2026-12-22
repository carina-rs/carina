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
                    Err(error)
                        if matches!(
                            error.as_ref(),
                            AppError::Backend(BackendError::LockNotHeld(_))
                        ) =>
                    {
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
    use std::time::Duration;

    use async_trait::async_trait;
    use carina_core::executor::ExecutionResult;
    use carina_core::resource::{ResolvedResource, Resource, ResourceId};
    use carina_core::shutdown::ShutdownToken;
    use carina_state::{BackendError, BackendResult, LockInfo, StateBackend, StateFile};
    use tokio::sync::{Notify, Semaphore};

    use super::{IncrementalStateSaver, MidRunStateWriter};
    use crate::commands::apply::save_state_unlocked;
    use crate::commands::shared::lock_heartbeat::StateLock;
    use crate::commands::shared::managed_refresh::ApplyStateRemovals;
    use crate::commands::shared::state_writeback::ApplyStateSaveInputs;

    struct RecordingBackend {
        writes: std::sync::Mutex<Vec<u64>>,
        states: std::sync::Mutex<Vec<StateFile>>,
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
                states: std::sync::Mutex::new(Vec::new()),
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

        fn states(&self) -> Vec<StateFile> {
            self.states.lock().expect("states lock").clone()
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
            self.states.lock().expect("states lock").push(state.clone());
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

    fn start_intent_saver(
        backend: Arc<RecordingBackend>,
        resource: Resource,
    ) -> IncrementalStateSaver {
        start_intent_saver_with_writer(
            vec![resource],
            MidRunStateWriter::unlocked_for_test(backend),
        )
    }

    fn start_intent_saver_with_writer(
        resources: Vec<Resource>,
        writer: MidRunStateWriter,
    ) -> IncrementalStateSaver {
        let inputs = ApplyStateSaveInputs::new_for_test(
            resources
                .into_iter()
                .map(|resource| ResolvedResource::new(resource.into_value_snapshot()))
                .collect(),
            carina_core::plan::Plan::new(),
            carina_core::schema::SchemaRegistry::new(),
            None,
            ApplyStateRemovals::new(
                carina_state::ResolvedRemovedClaims::resolve(&[], None),
                Default::default(),
            ),
        );
        IncrementalStateSaver::start(
            StateFile::new(),
            writer,
            move |state, checkpoint: &ExecutionResult| {
                let mut state = inputs.build_state(state, checkpoint)?.into_state();
                state.insert_export_json_for_test(
                    "checkpoint",
                    serde_json::json!(checkpoint.success_count),
                );
                Ok(state)
            },
        )
    }

    async fn wait_for_backend_writes(backend: &RecordingBackend, count: usize, scenario: &str) {
        let completed = tokio::time::timeout(Duration::from_secs(3), async {
            while backend.states().len() < count {
                backend.write_completed.notified().await;
            }
        })
        .await;
        assert!(
            completed.is_ok(),
            "{scenario}: backend must finish {count} writes within 3 seconds"
        );
    }

    fn has_intent(state: &StateFile, id: &ResourceId) -> bool {
        state.find_resource_for_id(id).is_some_and(|row| {
            matches!(
                row.current(),
                carina_state::CurrentInstance::CreateOutcomeUnknown { .. }
            )
        })
    }

    fn write_cause(
        error: &carina_core::executor::CreateIntentError,
    ) -> &(dyn std::error::Error + Send + Sync + 'static) {
        assert!(std::error::Error::source(error).is_some());
        let carina_core::executor::CreateIntentError::NotRecorded { source, .. } = error else {
            panic!("the intent error must retain its write cause");
        };
        source.as_ref()
    }

    #[tokio::test]
    async fn create_intent_s2_second_writer_cannot_release_or_erase_an_unwritten_intent() {
        let backend = Arc::new(RecordingBackend::slow_first());
        let resource = Resource::with_provider("mock", "test.Resource", "first", None);
        let permit = carina_core::test_utils::prepared_write::create_permit(&resource);
        let id = resource.id.clone();
        let mut saver = start_intent_saver(backend.clone(), resource);
        let sink = saver.checkpoint_sink();

        // Occupy the saver, so both later publications precede its next read.
        sink.publish_for_test(&ExecutionResult::empty());
        tokio::time::timeout(Duration::from_secs(3), backend.first_started.notified())
            .await
            .expect("S2: the initial backend write must start within 3 seconds");
        let wait = sink.publish_create_intent_for_test(permit);
        tokio::pin!(wait);
        assert!(
            futures::FutureExt::now_or_never(wait.as_mut()).is_none(),
            "S2: an unwritten intent must leave its barrier pending"
        );

        // This test publisher exercises another executor publication on the
        // same saver, with no row for this intent.
        sink.publish_for_test(&ExecutionResult::empty());
        backend.release_first.add_permits(1);
        wait_for_backend_writes(&backend, 2, "S2").await;
        let written = backend.states();
        let retained = has_intent(&written[1], &id);
        let barrier = futures::FutureExt::now_or_never(wait.as_mut());

        // A saver may overlay the still-unsent intent onto the second writer's
        // snapshot. Only that covering backend write may release the barrier.
        assert!(
            retained || barrier.is_none(),
            "S2: the second writer's write without the intent released its barrier; backend retained intent row = {retained}"
        );
        assert!(
            retained,
            "S2: the second writer erased an unwritten intent from the state received by the backend"
        );
        saver.stop(&ShutdownToken::running()).await;
    }

    #[tokio::test]
    async fn create_intent_s3_import_replacing_queued_snapshot_preserves_intent_and_releases_barrier()
     {
        let backend = Arc::new(RecordingBackend::slow_first());
        let resource = Resource::with_provider("mock", "test.Resource", "first", None);
        let permit = carina_core::test_utils::prepared_write::create_permit(&resource);
        let id = resource.id.clone();
        let mut saver = start_intent_saver(backend.clone(), resource);
        let import_publisher = saver.result_publisher();
        let sink = saver.checkpoint_sink();

        sink.publish_for_test(&ExecutionResult::empty());
        tokio::time::timeout(Duration::from_secs(3), backend.first_started.notified())
            .await
            .expect("S3: the initial backend write must start within 3 seconds");
        let wait = sink.publish_create_intent_for_test(permit);
        tokio::pin!(wait);
        assert!(
            futures::FutureExt::now_or_never(wait.as_mut()).is_none(),
            "S3: the queued intent must leave its barrier pending"
        );

        // Replace the intent-bearing watch slot while the first write is held.
        // Do not republish the executor snapshot to rescue a stranded barrier.
        import_publisher.publish(&ExecutionResult::empty());
        backend.release_first.add_permits(1);
        wait_for_backend_writes(&backend, 2, "S3").await;
        let written = backend.states();
        let retained = has_intent(&written[1], &id);
        let barrier = tokio::time::timeout(Duration::from_secs(3), wait).await;
        assert!(
            barrier.is_ok(),
            "S3: replacing the queued intent snapshot with an import snapshot stranded the barrier for 3 seconds; backend retained intent row = {retained}"
        );
        barrier
            .unwrap()
            .expect("S3: the retained intent's successful write must authorize the create");
        assert!(
            retained,
            "S3: replacing the queued snapshot with an import snapshot lost the intent row received by the backend"
        );
        saver.stop(&ShutdownToken::running()).await;
    }

    #[tokio::test]
    async fn saver_acknowledges_the_intents_in_the_snapshot_it_wrote() {
        let backend = Arc::new(RecordingBackend::slow_first());
        let resource = Resource::with_provider("mock", "test.Resource", "first", None);
        let permit = carina_core::test_utils::prepared_write::create_permit(&resource);
        let id = resource.id.clone();
        let mut saver = start_intent_saver(backend.clone(), resource);
        let sink = saver.checkpoint_sink();
        let wait = sink.publish_create_intent_for_test(permit);
        tokio::pin!(wait);
        backend.first_started.notified().await;
        assert!(futures::FutureExt::now_or_never(wait.as_mut()).is_none());
        backend.release_first.add_permits(1);
        wait.await
            .expect("the intent's successful write releases it");
        assert!(has_intent(&backend.states()[0], &id));
        saver.stop(&ShutdownToken::running()).await;
    }

    #[tokio::test]
    async fn slow_write_coalesces_queued_snapshots_to_the_newest() {
        let backend = Arc::new(RecordingBackend::slow_first());
        let mut saver = start_saver(backend.clone());
        let publisher = checkpoint_publisher(&mut saver);

        publisher(1);
        backend.first_started.notified().await;
        publisher(2);
        publisher(3);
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
        let resource = Resource::with_provider("mock", "test.Resource", "first", None);
        let permit = carina_core::test_utils::prepared_write::create_permit(&resource);
        let mut saver = start_intent_saver(backend.clone(), resource);
        let sink = saver.checkpoint_sink();
        let wait = sink.publish_create_intent_for_test(permit);
        let error = wait.await.unwrap_err();
        assert!(write_cause(&error).is::<crate::error::AppError>());
        sink.publish_for_test(&ExecutionResult::empty());
        saver.stop(&ShutdownToken::running()).await;
        assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
        assert!(backend.writes().is_empty());
    }

    #[tokio::test]
    async fn create_intent_failed_write_fails_its_waiters_but_not_later_registrations() {
        let backend = Arc::new(RecordingBackend::slow_first());
        backend.fail_next_write.store(true, Ordering::SeqCst);
        let first = Resource::with_provider("mock", "test.Resource", "first", None);
        let second = Resource::with_provider("mock", "test.Resource", "second", None);
        let first_permit = carina_core::test_utils::prepared_write::create_permit(&first);
        let second_permit = carina_core::test_utils::prepared_write::create_permit(&second);
        let later_permit = carina_core::test_utils::prepared_write::create_permit(&second);
        let first_id = first.id.clone();
        let second_id = second.id.clone();
        let mut saver = start_intent_saver_with_writer(
            vec![first, second],
            MidRunStateWriter::unlocked_for_test(backend.clone()),
        );
        let sink = saver.checkpoint_sink();
        let first_wait = sink.publish_create_intent_for_test(first_permit);
        backend.first_started.notified().await;
        let second_wait = sink.publish_create_intent_for_test(second_permit);
        backend.release_first.add_permits(1);
        for error in [
            first_wait.await.unwrap_err(),
            second_wait.await.unwrap_err(),
        ] {
            let rendered = crate::error::format_error_with_source_chain(&error);
            assert!(rendered.contains("was not sent"), "{rendered}");
            assert_eq!(
                rendered.matches("injected write failure").count(),
                1,
                "{rendered}"
            );
            assert!(write_cause(&error).is::<crate::error::AppError>());
        }
        // A fresh token at the same address cannot inherit the failed attempt.
        let later_wait = sink.publish_create_intent_for_test(later_permit);
        later_wait
            .await
            .expect("intent registered after failure must survive");
        sink.publish_for_test(&ExecutionResult::empty());
        wait_for_backend_writes(&backend, 3, "failure followed by success").await;
        assert!(
            backend
                .states()
                .iter()
                .all(|state| !has_intent(state, &first_id))
        );
        assert!(has_intent(backend.states().last().unwrap(), &second_id));
        saver.stop(&ShutdownToken::running()).await;
    }

    #[tokio::test]
    async fn create_intent_build_failure_is_shared_with_all_waiters_without_backend_write() {
        let backend = Arc::new(RecordingBackend::immediate());
        let first = Resource::with_provider("mock", "test.Resource", "first", None);
        let second = Resource::with_provider("mock", "test.Resource", "second", None);
        let mut saver = IncrementalStateSaver::start(
            StateFile::new(),
            MidRunStateWriter::unlocked_for_test(backend.clone()),
            move |_, _: &ExecutionResult| {
                Err(crate::error::AppError::Backend(BackendError::LockNotFound(
                    "injected build failure".into(),
                )))
            },
        );
        let sink = saver.checkpoint_sink();
        let first_wait = sink.publish_create_intent_for_test(
            carina_core::test_utils::prepared_write::create_permit(&first),
        );
        let second_wait = sink.publish_create_intent_for_test(
            carina_core::test_utils::prepared_write::create_permit(&second),
        );
        let first_error = first_wait.await.unwrap_err();
        let second_error = second_wait.await.unwrap_err();
        let carina_core::executor::CreateIntentError::NotRecorded {
            source: first_cause,
            ..
        } = &first_error
        else {
            panic!("write failure must be retained");
        };
        let carina_core::executor::CreateIntentError::NotRecorded {
            source: second_cause,
            ..
        } = &second_error
        else {
            panic!("write failure must be retained");
        };
        assert!(Arc::ptr_eq(first_cause, second_cause));
        for error in [first_error, second_error] {
            let rendered = crate::error::format_error_with_source_chain(&error);
            assert_eq!(
                rendered.matches("injected build failure").count(),
                1,
                "{rendered}"
            );
            assert!(!format!("{error:?}").contains("injected build failure"));
        }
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
        let resource = Resource::with_provider("mock", "test.Resource", "first", None);
        let permit = carina_core::test_utils::prepared_write::create_permit(&resource);
        let mut saver = start_intent_saver_with_writer(
            vec![resource],
            MidRunStateWriter::locked(heartbeat.writer()),
        );
        let sink = saver.checkpoint_sink();
        let wait = sink.publish_create_intent_for_test(permit);
        tokio::pin!(wait);
        backend.first_started.notified().await;
        assert!(futures::FutureExt::now_or_never(wait.as_mut()).is_none());
        backend.release_first.add_permits(1);
        wait.await.expect("locked write must release the intent");
        saver.stop(&ShutdownToken::running()).await;
        heartbeat.stop().await.unwrap();
    }
}
