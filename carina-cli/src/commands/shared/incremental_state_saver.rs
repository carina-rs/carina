use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use carina_core::shutdown::{CleanupInterrupted, LoopStep, ShutdownToken};
use carina_state::{LockedStateWriter, PreparedStateWrite, StateBackend, StateFile};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::commands::shared::lock_heartbeat::{StateWrites, UnlockedStateLock};
use crate::error::AppError;
use carina_core::executor::{MutationLog, MutationMark};

mod final_state_write;
pub(crate) use final_state_write::FinalStateWrite;

/// State-write capability used only while effect execution is still running.
///
/// The locked writer can only be obtained from the heartbeat guard, which makes
/// the heartbeat and incremental saves share one serialized lock owner. The
/// unlocked writer retains the cleanup section registered at `--lock=false`.
#[derive(Clone)]
pub(crate) struct MidRunStateWriter {
    writer: MidRunWriter,
    writes: StateWrites,
}

#[derive(Clone)]
enum MidRunWriter {
    Locked(LockedStateWriter),
    Unlocked {
        backend: Arc<dyn StateBackend>,
        section: Arc<carina_core::shutdown::CleanupSection>,
    },
}

impl MidRunStateWriter {
    pub(crate) fn locked(writer: LockedStateWriter, writes: StateWrites) -> Self {
        Self {
            writer: MidRunWriter::Locked(writer),
            writes,
        }
    }

    pub(crate) fn unlocked(backend: Arc<dyn StateBackend>, unlocked: &UnlockedStateLock) -> Self {
        Self {
            writer: MidRunWriter::Unlocked {
                backend,
                section: unlocked.section_handle(),
            },
            writes: unlocked.writes().clone(),
        }
    }

    #[cfg(test)]
    fn unlocked_for_test(backend: Arc<dyn StateBackend>) -> Self {
        Self {
            writer: MidRunWriter::Unlocked {
                backend,
                section: Arc::new(carina_core::shutdown::testing::cleanup_section()),
            },
            writes: StateWrites::default(),
        }
    }

    pub(crate) async fn write_state(
        &self,
        state: &PreparedStateWrite<'_>,
    ) -> carina_state::BackendResult<carina_state::StateWritten> {
        self.writes
            .write(|| async {
                match &self.writer {
                    MidRunWriter::Locked(writer) => writer.write_state(state).await,
                    MidRunWriter::Unlocked { backend, section } => {
                        backend.write_state(state.as_ref(), section.as_ref()).await
                    }
                }
            })
            .await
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
    error: Option<AppError>,
}

impl FinalStateBase {
    pub(crate) fn end_without_writing(
        self,
        reason: AppError,
        project_dir: &std::path::Path,
    ) -> AppError {
        crate::error::StateRecordingFailures::finish(
            Vec::new(),
            std::iter::once(reason).chain(self.error).collect(),
            project_dir,
        )
        .expect_err("ending without writing always includes a reason")
    }

    #[cfg(test)]
    pub(crate) fn into_parts(self) -> (StateFile, Option<AppError>) {
        (self.state, self.error)
    }

    #[cfg(test)]
    pub(crate) fn for_test(state: Option<StateFile>) -> Self {
        Self {
            state: state.unwrap_or_default(),
            error: None,
        }
    }
}

pub(crate) struct ScopedState<T> {
    value: T,
    base: FinalStateBase,
}

impl<T> ScopedState<T> {
    pub(crate) fn into_parts(self) -> (T, FinalStateBase) {
        (self.value, self.base)
    }
}

pub(crate) struct StateSaverHandle<S> {
    publisher: watch::Sender<Option<Arc<S>>>,
    accepting: Arc<std::sync::Mutex<bool>>,
}

impl<S> StateSaverHandle<S> {
    #[cfg(test)]
    pub(crate) fn publisher(&self) -> watch::Sender<Option<Arc<S>>> {
        self.publisher.clone()
    }

    pub(crate) fn into_publisher(self) -> watch::Sender<Option<Arc<S>>> {
        self.publisher
    }

    #[cfg(test)]
    fn accepting(&self) -> bool {
        *self
            .accepting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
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
    pub(super) fn assign_to(self, state: &mut StateFile) -> PreparedStateWrite<'_> {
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
    fixed
        .inputs
        .build_checkpoint_state(&fixed.base_state, checkpoint.result())
        .write(checkpoint, &fixed.writer, serial)
        .await
}

type CheckpointWriteFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AppError>> + Send>>;

type CheckpointWrite<S> =
    Box<dyn Fn(Arc<S>, StateWriteSerial) -> CheckpointWriteFuture + Send + Sync>;

pub(crate) struct StateSaverWrites<S> {
    base: StateFile,
    write: CheckpointWrite<S>,
    owner: StateWrites,
}

impl<S: Send + Sync + 'static> StateSaverWrites<S> {
    pub(crate) fn new(
        base: StateFile,
        writer: &MidRunStateWriter,
        write: impl Fn(Arc<S>, StateWriteSerial) -> CheckpointWriteFuture + Send + Sync + 'static,
    ) -> Self {
        Self {
            base,
            write: Box::new(write),
            owner: writer.writes.clone(),
        }
    }

    #[cfg(test)]
    fn for_test(
        base: StateFile,
        write: impl Fn(Arc<S>, StateWriteSerial) -> CheckpointWriteFuture + Send + Sync + 'static,
    ) -> Self {
        Self {
            base,
            write: Box::new(write),
            owner: StateWrites::default(),
        }
    }

    pub(crate) fn snapshots(
        base: StateFile,
        writer: MidRunStateWriter,
        mark: impl Fn(&S) -> Option<&MutationMark> + Send + Sync + 'static,
        build: impl Fn(StateFile, &S) -> Result<StateFile, AppError> + Send + Sync + 'static,
    ) -> Self {
        let snapshot_base = base.clone();
        let build = Arc::new(build);
        let mark = Arc::new(mark);
        let owner = writer.writes.clone();
        let write = move |snapshot: Arc<S>, serial: StateWriteSerial| {
            let base = snapshot_base.clone();
            let build = Arc::clone(&build);
            let mark = Arc::clone(&mark);
            let writer = writer.clone();
            Box::pin(async move {
                let mut state = build(base, snapshot.as_ref())?;
                let prepared = serial.assign_to(&mut state);
                let written = writer
                    .write_state(&prepared)
                    .await
                    .map_err(AppError::Backend)?;
                if let Some(mark) = mark(snapshot.as_ref()) {
                    mark.confirm(&written);
                }
                Ok(())
            }) as CheckpointWriteFuture
        };
        Self {
            base,
            owner,
            write: Box::new(write),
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
pub(crate) struct IncrementalStateSaver<S> {
    publisher: watch::Sender<Option<Arc<S>>>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
    base_state: StateFile,
    latest_attempted_serial: Arc<AtomicU64>,
    accepting: Arc<std::sync::Mutex<bool>>,
}

impl<S: Send + Sync + 'static> IncrementalStateSaver<S> {
    pub(crate) async fn scope<T, Fut: std::future::Future<Output = T>>(
        writes: StateSaverWrites<S>,
        log: &MutationLog,
        shutdown: &ShutdownToken,
        execute: impl FnOnce(StateSaverHandle<S>) -> Fut,
    ) -> ScopedState<T> {
        writes.owner.adopt(log);
        Self::start_with_write(writes.base, writes.write)
            .run(shutdown, execute)
            .await
    }

    async fn run<T, Fut: std::future::Future<Output = T>>(
        self,
        shutdown: &ShutdownToken,
        execute: impl FnOnce(StateSaverHandle<S>) -> Fut,
    ) -> ScopedState<T> {
        let handle = StateSaverHandle {
            publisher: self.publisher.clone(),
            accepting: Arc::clone(&self.accepting),
        };
        let value = Box::pin(execute(handle)).await;
        let base = self.stop(shutdown).await;
        ScopedState { value, base }
    }

    #[cfg(test)]
    fn start(
        base_state: StateFile,
        writer: MidRunStateWriter,
        build_state: impl Fn(StateFile, &S) -> Result<StateFile, AppError> + Send + Sync + 'static,
    ) -> Self {
        let writes = StateSaverWrites::snapshots(base_state, writer, |_| None, build_state);
        Self::start_with_write(writes.base, writes.write)
    }

    fn start_with_write(
        base_state: StateFile,
        write: impl Fn(Arc<S>, StateWriteSerial) -> CheckpointWriteFuture + Send + Sync + 'static,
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
                    Err(error) if error.state_lock_was_lost() => break,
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

    #[cfg(test)]
    fn publisher(&self) -> watch::Sender<Option<Arc<S>>> {
        self.publisher.clone()
    }

    async fn stop(mut self, shutdown: &ShutdownToken) -> FinalStateBase {
        let mut error = None;
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(mut task) = self.task.take() {
            error = match shutdown.cleanup_aware_loop().step() {
                LoopStep::Abandon => Self::abort_task(task).await,
                LoopStep::Continue(wait) => match wait.until_cleanup_priority(&mut task).await {
                    CleanupInterrupted::Completed(outcome) => {
                        outcome.err().map(AppError::StateSaverTask)
                    }
                    CleanupInterrupted::Abandoned => Self::abort_task(task).await,
                },
            };
        }
        self.publisher.send_replace(None);
        let mut base = self.final_state_base();
        base.error = error;
        base
    }

    async fn abort_task(task: JoinHandle<()>) -> Option<AppError> {
        task.abort();
        match task.await {
            Ok(()) => None,
            Err(error) if error.is_cancelled() => None,
            Err(error) => Some(AppError::StateSaverTask(error)),
        }
    }

    fn final_state_base(&self) -> FinalStateBase {
        let mut state = self.base_state.clone();
        state.serial = self.latest_attempted_serial.load(Ordering::SeqCst);
        FinalStateBase { state, error: None }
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
    StateSaverHandle<carina_core::executor::ExecutionCheckpoint<S>>
{
    pub(crate) fn checkpoint_sink(&self) -> carina_core::executor::ExecutionCheckpointSink<S> {
        let publisher = self.publisher.clone();
        let accepting = Arc::clone(&self.accepting);
        carina_core::executor::ExecutionCheckpointSink::new(move |checkpoint| {
            let accepting = accepting.lock().unwrap_or_else(PoisonError::into_inner);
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

    fn stopped_state(base: super::FinalStateBase) -> StateFile {
        let (state, error) = base.into_parts();
        assert!(error.is_none(), "{error:?}");
        state
    }

    async fn panicked_base(state: StateFile) -> super::FinalStateBase {
        let writes = super::StateSaverWrites::for_test(state, |_snapshot: Arc<u64>, _serial| {
            Box::pin(async { panic!("injected saver panic") })
        });
        let scoped = IncrementalStateSaver::scope(
            writes,
            &carina_core::executor::MutationLog::default(),
            &ShutdownToken::running(),
            |handle| async move {
                handle.publisher().send_replace(Some(Arc::new(1)));
                while handle.accepting() {
                    tokio::task::yield_now().await;
                }
            },
        )
        .await;
        let ((), base) = scoped.into_parts();
        base
    }

    #[tokio::test]
    async fn final_write_reports_row_failure_saver_panic_and_save_error_together() {
        use crate::commands::shared::state_writeback::{ApplyStateSaveInputs, FinalizeApplyInput};
        use crate::error::AppError;
        use carina_core::resource::{ModuleSource, ResolvedResource, Resource, SnapshotState};

        let backend = RecordingBackend::immediate();
        backend.reject_stale.store(true, Ordering::SeqCst);
        let lock = StateLock::disabled_for_test();
        let resource =
            ResolvedResource::collect_resolved([Resource::<ModuleSource>::with_provider(
                "mock",
                "test.resource",
                "target",
                None,
            )])
            .unwrap()
            .remove(0);
        let inputs = ApplyStateSaveInputs::new_for_test(
            vec![resource.clone()],
            carina_core::plan::Plan::new(),
            carina_core::schema::SchemaRegistry::new(),
            None,
            crate::commands::shared::managed_refresh::ApplyStateRemovals::new(
                carina_state::ResolvedRemovedClaims::resolve(&[], None),
                Default::default(),
            ),
        )
        .with_invocation_hooks(&{
            let mut hooks = crate::runtime::InvocationHooks::default();
            hooks.fail_state_row = Some(resource.id.to_string());
            hooks
        });
        let mut result = carina_core::executor::ExecutionResult::empty();
        result.applied_states.insert(
            resource.id.clone(),
            carina_core::executor::Applied::Imported(
                SnapshotState::existing(resource.id.clone(), []).with_identifier("imported-id"),
            ),
        );
        let result = carina_core::test_utils::execution_checkpoint(result);
        let error = crate::commands::apply::finalize_apply(
            crate::output_style::ColorMode::Plain,
            FinalizeApplyInput {
                result: &result,
                state_base: panicked_base(StateFile::new()).await,
                state_save_inputs: Arc::new(inputs),
                export_resolution_inputs: None,
                backend: &backend,
                lock: lock.as_ref(),
                wait_aliases: &[],
                pre_resolve_compositions: &[],
            },
            crate::commands::shared::finalize::StatePersistence::Normal,
            std::path::Path::new("."),
        )
        .await
        .unwrap_err();

        assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
        let AppError::StateRecording(failures) = error else {
            panic!("expected all three recording failures, got {error:?}");
        };
        assert_eq!(failures.rows().len(), 1);
        assert_eq!(failures.rows()[0].id(), &resource.id);
        assert!(matches!(
            failures.rows()[0].cause(),
            AppError::ResourceStateEncoding(_)
        ));
        assert_eq!(failures.other_errors().len(), 2);
        assert!(matches!(
            &failures.other_errors()[0],
            AppError::StateSaverTask(error) if error.is_panic()
        ));
        assert!(matches!(
            &failures.other_errors()[1],
            AppError::Backend(BackendError::StaleStateWrite { .. })
        ));
    }

    #[tokio::test]
    async fn ending_without_writing_keeps_interrupted_and_the_saver_error() {
        use crate::error::AppError;

        let error = panicked_base(StateFile::new())
            .await
            .end_without_writing(AppError::Interrupted, std::path::Path::new("."));
        let AppError::StateRecording(failures) = error else {
            panic!("expected interruption and saver failure, got {error:?}");
        };
        assert!(failures.rows().is_empty());
        assert_eq!(failures.other_errors().len(), 2);
        assert!(matches!(failures.other_errors()[0], AppError::Interrupted));
        assert!(matches!(
            &failures.other_errors()[1],
            AppError::StateSaverTask(error) if error.is_panic()
        ));
    }

    #[tokio::test]
    async fn ordinary_save_errors_keep_backend_variants_in_both_finalizers() {
        use crate::commands::shared::state_writeback::{ApplyStateSaveInputs, FinalizeApplyInput};
        for lose_lock in [false, true] {
            let backend = Arc::new(RecordingBackend::immediate());
            backend.lose_lock.store(lose_lock, Ordering::SeqCst);
            backend.reject_stale.store(!lose_lock, Ordering::SeqCst);
            let lock = StateLock::disabled_for_test();
            let inputs = Arc::new(
                ApplyStateSaveInputs::<carina_core::resource::ModuleSource>::new_for_test(
                    Vec::new(),
                    carina_core::plan::Plan::new(),
                    carina_core::schema::SchemaRegistry::new(),
                    None,
                    crate::commands::shared::managed_refresh::ApplyStateRemovals::new(
                        carina_state::ResolvedRemovedClaims::resolve(&[], None),
                        Default::default(),
                    ),
                ),
            );
            let result = carina_core::test_utils::execution_checkpoint(
                carina_core::executor::ExecutionResult::empty(),
            );
            let apply = crate::commands::apply::finalize_apply(
                crate::output_style::ColorMode::Plain,
                FinalizeApplyInput {
                    result: &result,
                    state_base: super::FinalStateBase::for_test(None),
                    state_save_inputs: inputs,
                    export_resolution_inputs: None,
                    backend: backend.as_ref(),
                    lock: lock.as_ref(),
                    wait_aliases: &[],
                    pre_resolve_compositions: &[],
                },
                crate::commands::shared::finalize::StatePersistence::Normal,
                std::path::Path::new("."),
            )
            .await
            .unwrap_err();
            let destroy = crate::commands::destroy::finalize_destroy(
                crate::output_style::ColorMode::Plain,
                crate::commands::destroy::FinalizeDestroyInput {
                    backend: backend.as_ref(),
                    lock: lock.as_ref(),
                    mark: None,
                    state_base: super::FinalStateBase::for_test(None),
                    destroyed_instances: &[],
                    planned: PlannedDeletes::for_test([]),
                    shutdown: &ShutdownToken::running(),
                },
                crate::commands::shared::finalize::StatePersistence::Normal,
                std::path::Path::new("."),
            )
            .await
            .unwrap_err();
            for error in [apply, destroy] {
                if lose_lock {
                    assert!(matches!(
                        error,
                        crate::error::AppError::Backend(BackendError::LockNotHeld(_))
                    ));
                } else {
                    assert!(matches!(
                        error,
                        crate::error::AppError::Backend(BackendError::StaleStateWrite { .. })
                    ));
                }
            }
        }
    }

    #[tokio::test]
    async fn apply_saves_provider_rows_before_returning_a_saver_panic() {
        use crate::commands::shared::state_writeback::{ApplyStateSaveInputs, FinalizeApplyInput};
        use carina_core::resource::{ModuleSource, ResolvedResource, Resource};
        let directory = tempfile::tempdir().unwrap();
        let backend = crate::commands::local_backend_for_test(directory.path().join("state.json"));
        let lock = StateLock::disabled_for_test();
        let resource =
            ResolvedResource::collect_resolved([Resource::<ModuleSource>::with_provider(
                "mock",
                "test.resource",
                "target",
                None,
            )])
            .unwrap()
            .remove(0);
        let inputs = Arc::new(ApplyStateSaveInputs::new_for_test(
            vec![resource.clone()],
            carina_core::plan::Plan::new(),
            carina_core::schema::SchemaRegistry::new(),
            None,
            crate::commands::shared::managed_refresh::ApplyStateRemovals::new(
                carina_state::ResolvedRemovedClaims::resolve(&[], None),
                Default::default(),
            ),
        ));
        let mut result = carina_core::executor::ExecutionResult::empty();
        result.applied_states.insert(
            resource.id.clone(),
            carina_core::executor::Applied::Imported(
                carina_core::resource::SnapshotState::existing(
                    resource.id.clone(),
                    std::collections::BTreeMap::new(),
                )
                .with_identifier("created-id"),
            ),
        );
        let checkpoint = carina_core::test_utils::execution_checkpoint(result);
        let error = crate::commands::apply::finalize_apply(
            crate::output_style::ColorMode::Plain,
            FinalizeApplyInput {
                result: &checkpoint,
                state_base: panicked_base(StateFile::new()).await,
                state_save_inputs: inputs,
                export_resolution_inputs: None,
                backend: backend.as_ref(),
                lock: lock.as_ref(),
                wait_aliases: &[],
                pre_resolve_compositions: &[],
            },
            crate::commands::shared::finalize::StatePersistence::Normal,
            directory.path(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, crate::error::AppError::StateSaverTask(_)));
        let saved = backend.read_state().await.unwrap().unwrap();
        assert_eq!(
            saved
                .find_resource_for_id(&resource.id)
                .unwrap()
                .identifier()
                .unwrap()
                .as_str(),
            "created-id"
        );
    }

    #[tokio::test]
    async fn destroy_saves_deleted_rows_before_returning_a_saver_panic() {
        let directory = tempfile::tempdir().unwrap();
        let backend = crate::commands::local_backend_for_test(directory.path().join("state.json"));
        let lock = StateLock::disabled_for_test();
        let mut state = StateFile::new();
        state
            .upsert_resource(
                carina_state::ResourceState::try_applied(
                    "test.resource",
                    "target",
                    "mock",
                    "old-id",
                )
                .unwrap(),
            )
            .unwrap();
        let destroyed = [
            crate::commands::shared::state_writeback::DestroyedInstance {
                id: carina_core::resource::ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    "target",
                    None,
                ),
                generation: carina_core::effect::EffectGeneration::Current,
            },
        ];
        let error = crate::commands::destroy::finalize_destroy(
            crate::output_style::ColorMode::Plain,
            crate::commands::destroy::FinalizeDestroyInput {
                backend: backend.as_ref(),
                lock: lock.as_ref(),
                mark: None,
                state_base: panicked_base(state).await,
                destroyed_instances: &destroyed,
                planned: PlannedDeletes::for_test(destroyed.clone()),
                shutdown: &ShutdownToken::running(),
            },
            crate::commands::shared::finalize::StatePersistence::Normal,
            directory.path(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, crate::error::AppError::StateSaverTask(_)));
        assert!(
            backend
                .read_state()
                .await
                .unwrap()
                .unwrap()
                .resources()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn early_closure_error_still_returns_the_stopped_base() {
        let writes =
            super::StateSaverWrites::for_test(StateFile::new(), |_snapshot: Arc<u64>, _serial| {
                Box::pin(async { Ok(()) })
            });
        let scoped = IncrementalStateSaver::scope(
            writes,
            &carina_core::executor::MutationLog::default(),
            &ShutdownToken::running(),
            |_handle| async {
                Err::<(), _>(crate::error::AppError::Validation(
                    "execution failed".into(),
                ))?;
                Ok::<_, crate::error::AppError>(())
            },
        )
        .await;
        let (execution, base) = scoped.into_parts();
        assert!(execution.is_err());
        let (_, saver_error) = base.into_parts();
        assert!(saver_error.is_none());
    }

    #[tokio::test]
    async fn panicked_saver_still_returns_the_scope_value_and_final_base() {
        let mut base = StateFile::new();
        base.serial = 41;
        let scoped = IncrementalStateSaver::scope(
            super::StateSaverWrites::for_test(base, |_snapshot: Arc<u64>, _serial| {
                Box::pin(async { panic!("injected saver panic") })
            }),
            &carina_core::executor::MutationLog::default(),
            &ShutdownToken::running(),
            |handle| async move {
                handle.publisher().send_replace(Some(Arc::new(1)));
                while handle.accepting() {
                    tokio::task::yield_now().await;
                }
                7
            },
        )
        .await;
        let (value, base) = scoped.into_parts();
        let (state, error) = base.into_parts();
        assert_eq!(value, 7);
        assert_eq!(state.serial, 41);
        assert!(matches!(
            error,
            Some(crate::error::AppError::StateSaverTask(_))
        ));
    }

    use super::{ClearCheckpointOnDrop, IncrementalStateSaver, MidRunStateWriter};
    use crate::commands::apply::save_state;
    use crate::commands::shared::lock_heartbeat::StateLock;
    use crate::commands::shared::state_writeback::PlannedDeletes;

    struct RecordingBackend {
        writes: std::sync::Mutex<Vec<u64>>,
        serials: std::sync::Mutex<Vec<u64>>,
        state_path: Option<std::path::PathBuf>,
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
                state_path: None,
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
            if let Some(path) = &self.state_path {
                std::fs::write(path, serde_json::to_vec(state).unwrap()).unwrap();
            }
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
        assert_eq!(stopped_state(saver.final_state_base()).serial, 41);

        publisher.send_replace(Some(Arc::new(2)));
        backend.write_completed.notified().await;
        assert_eq!(backend.writes(), [2]);
        assert_eq!(
            backend.serials(),
            [42],
            "a failed build must not reserve a serial"
        );

        let mut final_state = stopped_state(saver.stop(&ShutdownToken::running()).await);
        assert_eq!(
            final_state.serial, 42,
            "final state starts at the last attempted write"
        );
        final_state.insert_export_json_for_test("checkpoint", serde_json::json!(99));
        let lock = StateLock::disabled_for_test();
        save_state(backend.as_ref(), lock.as_ref(), &mut final_state)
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
        let mut final_state = stopped_state(final_base);
        final_state.insert_export_json_for_test("checkpoint", serde_json::json!(99));
        let lock = StateLock::disabled_for_test();
        save_state(backend.as_ref(), lock.as_ref(), &mut final_state)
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
        let mut final_state = stopped_state(final_base);
        final_state.insert_export_json_for_test("checkpoint", serde_json::json!(99));
        let lock = StateLock::disabled_for_test();
        save_state(backend.as_ref(), lock.as_ref(), &mut final_state)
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

        assert_eq!(stopped_state(final_base).serial, 1);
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
