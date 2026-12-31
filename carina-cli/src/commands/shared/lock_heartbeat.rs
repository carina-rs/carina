use std::future::Future;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use carina_core::executor::MutationLog;
use carina_core::shutdown::{CleanupSection, ShutdownPhase, ShutdownToken};
use carina_state::{
    BackendError, HeldLock, LockHeartbeat, PublishedBackend, SaveFailureKind, StateBackend,
};
use futures::FutureExt;

use crate::error::AppError;
use crate::output_style::{ColorMode, Colorize};
use crate::runtime::CommandRuntime;

use super::finalize::{FinalizationContext, finish_lock_command, finish_panicked_lock_command};
use super::incremental_state_saver::MidRunStateWriter;

/// Cleanup responsibility before storage preparation and lock acquisition.
#[derive(Debug)]
pub(crate) struct StateLockPreparation {
    section: CleanupSection,
}

impl StateLockPreparation {
    pub(crate) fn new(section: CleanupSection) -> Self {
        Self { section }
    }

    pub(crate) fn section(&self) -> &CleanupSection {
        &self.section
    }
}

#[derive(Default)]
struct WriteFacts {
    outstanding: AtomicUsize,
    lost: Mutex<Option<String>>,
    log: MutationLog,
}

/// Shared write facts and the command's mutation log retained until finalization.
/// An unfinished or unconfirmed write, or a mutation beyond a saved mark,
/// prevents panic cleanup from releasing the lock; loss refuses later writes.
#[derive(Clone, Default)]
pub(crate) struct StateWrites(Arc<WriteFacts>);

impl StateWrites {
    fn new(log: MutationLog) -> Self {
        Self(Arc::new(WriteFacts {
            outstanding: AtomicUsize::new(0),
            lost: Mutex::new(None),
            log,
        }))
    }

    pub(crate) async fn write<
        F: Future<Output = carina_state::BackendResult<carina_state::StateWritten>>,
    >(
        &self,
        write: impl FnOnce() -> F,
    ) -> carina_state::BackendResult<carina_state::StateWritten> {
        if let Some(error) = self.loss() {
            return Err(error);
        }
        self.0.outstanding.fetch_add(1, Ordering::SeqCst);
        let result = write().await;
        if let Err(error) = &result {
            self.observe_loss(error);
        }
        if result
            .as_ref()
            .err()
            .is_none_or(|error| error.save_failure_kind() == SaveFailureKind::Failed)
        {
            self.0.outstanding.fetch_sub(1, Ordering::SeqCst);
        }
        result
    }

    pub(crate) fn observe_loss(&self, error: &BackendError) {
        if let BackendError::LockNotHeld(message) = error {
            self.0
                .lost
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(|| message.clone());
        }
    }

    fn loss(&self) -> Option<BackendError> {
        self.0
            .lost
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .map(BackendError::LockNotHeld)
    }

    fn is_lost(&self) -> bool {
        self.loss().is_some()
    }

    pub(super) fn outstanding(&self) -> bool {
        self.0.outstanding.load(Ordering::SeqCst) != 0
    }

    pub(super) fn unsaved(&self) -> Vec<carina_core::executor::MutationEntry> {
        self.0.log.unsaved()
    }
}

/// Unlocked state writes authorized at the CLI flag boundary.
pub(crate) struct UnlockedStateLock {
    section: Arc<CleanupSection>,
    writes: StateWrites,
}

impl UnlockedStateLock {
    pub(crate) fn section(&self) -> &CleanupSection {
        &self.section
    }
    pub(crate) fn section_handle(&self) -> Arc<CleanupSection> {
        Arc::clone(&self.section)
    }
    pub(crate) fn writes(&self) -> &StateWrites {
        &self.writes
    }
}

enum OwnedStateLock {
    Disabled(UnlockedStateLock),
    Held(HeldLock),
}

pub(crate) struct StateLock {
    mode: OwnedStateLock,
    writes: StateWrites,
}

/// A borrow minted only by the owner of a sectioned state lock.
#[derive(Clone, Copy)]
pub(crate) struct StateLockRef<'a> {
    mode: StateLockMode<'a>,
    writes: &'a StateWrites,
}

#[derive(Clone, Copy)]
pub(crate) enum StateLockMode<'a> {
    Disabled(&'a UnlockedStateLock),
    Held(&'a HeldLock),
}

impl<'a> StateLockRef<'a> {
    pub(crate) fn mode(self) -> StateLockMode<'a> {
        self.mode
    }
    pub(crate) fn writes(self) -> &'a StateWrites {
        self.writes
    }
}

impl StateLock {
    #[cfg(test)]
    pub(crate) fn held(lock: HeldLock) -> Self {
        Self {
            mode: OwnedStateLock::Held(lock),
            writes: StateWrites::default(),
        }
    }

    fn disabled(section: CleanupSection) -> Self {
        let writes = StateWrites::default();
        Self {
            mode: OwnedStateLock::Disabled(UnlockedStateLock {
                section: Arc::new(section),
                writes: writes.clone(),
            }),
            writes,
        }
    }

    #[cfg(test)]
    pub(crate) fn disabled_for_test() -> Self {
        Self::disabled(carina_core::shutdown::testing::cleanup_section())
    }

    pub(crate) fn as_ref(&self) -> StateLockRef<'_> {
        StateLockRef {
            mode: match &self.mode {
                OwnedStateLock::Disabled(unlocked) => StateLockMode::Disabled(unlocked),
                OwnedStateLock::Held(held) => StateLockMode::Held(held),
            },
            writes: &self.writes,
        }
    }
}

/// Owns the command's lock slot and write facts across normal return and unwind.
/// Heartbeat-proven loss leaves no `HeldLock` capability, so callers cannot
/// save state or release a lock that another process may now own.
pub(crate) struct LockRun {
    slot: Option<StateLock>,
    writes: StateWrites,
    lock_id: Option<String>,
}

impl LockRun {
    fn new(mut lock: StateLock, log: MutationLog) -> Self {
        lock.writes = StateWrites::new(log);
        if let OwnedStateLock::Disabled(unlocked) = &mut lock.mode {
            unlocked.writes = lock.writes.clone();
        }
        let lock_id = match &lock.mode {
            OwnedStateLock::Held(held) => Some(held.id().to_owned()),
            OwnedStateLock::Disabled(_) => None,
        };
        Self {
            writes: lock.writes.clone(),
            slot: Some(lock),
            lock_id,
        }
    }

    pub(crate) fn as_ref(&self) -> Result<StateLockRef<'_>, AppError> {
        // Write failures retain the capability for normal release. StateWrites
        // refuses subsequent writes and governs release during panic cleanup.
        self.slot
            .as_ref()
            .map(StateLock::as_ref)
            .ok_or_else(|| AppError::StateLockLost {
                error: self.writes.loss().unwrap_or_else(|| {
                    BackendError::LockNotHeld("state lock capability is unavailable".into())
                }),
            })
    }

    pub(super) fn writes(&self) -> &StateWrites {
        &self.writes
    }
    pub(super) fn lock_id(&self) -> Option<&str> {
        self.lock_id.as_deref()
    }
    pub(super) fn is_lost(&self) -> bool {
        self.writes.is_lost()
    }
    pub(super) fn has_slot(&self) -> bool {
        self.slot.is_some()
    }
    pub(super) fn loss(&self) -> Option<AppError> {
        if self.has_slot() {
            return None;
        }
        Some(AppError::StateLockLost {
            error: self.writes.loss().unwrap_or_else(|| {
                BackendError::LockNotHeld("state lock capability is unavailable".into())
            }),
        })
    }
}

pub(crate) async fn with_state_lock<T>(
    runtime: &CommandRuntime,
    backend: &PublishedBackend,
    project_dir: &Path,
    enabled: bool,
    operation: &str,
    preparation: StateLockPreparation,
    body: impl AsyncFnOnce(&mut LockRun) -> Result<T, AppError>,
) -> Result<T, AppError> {
    let color_mode = runtime.color_mode();
    let lock = if enabled {
        println!("{}", "Acquiring state lock...".cyan(color_mode));
        let lock = backend
            .acquire_lock(operation, preparation.section)
            .await
            .map_err(|error| crate::commands::state::map_lock_error(error, project_dir))?;
        println!("  {} Lock acquired", "✓".green(color_mode));
        StateLock {
            mode: OwnedStateLock::Held(lock),
            writes: StateWrites::default(),
        }
    } else {
        println!("{}", "Warning: State locking is disabled. This is unsafe if others might run commands against the same state."
            .yellow(color_mode).bold(color_mode));
        StateLock::disabled(preparation.section)
    };
    Box::pin(run_with_state_lock(
        color_mode,
        runtime.mutation_log().clone(),
        FinalizationContext::new(backend, project_dir),
        lock,
        body,
    ))
    .await
}

// Command phases retain large provider preparation/execution futures. Require
// callers to heap-pin them before embedding them in the unwind state machine.
async fn catch_body<T, F>(mut body: Pin<Box<F>>) -> std::thread::Result<T>
where
    F: Future<Output = T> + ?Sized,
{
    let result = AssertUnwindSafe(body.as_mut()).catch_unwind().await;
    let dropped = std::panic::catch_unwind(AssertUnwindSafe(|| drop(body)));
    match (result, dropped) {
        (Err(original), Err(cleanup)) => {
            // A secondary payload's destructor must not replace the first unwind.
            std::mem::forget(cleanup);
            Err(original)
        }
        (Ok(value), Err(payload)) => {
            std::mem::forget(value);
            Err(payload)
        }
        (result, Ok(())) => result,
    }
}

pub(crate) async fn run_with_state_lock<T>(
    color_mode: ColorMode,
    log: MutationLog,
    context: FinalizationContext<'_>,
    lock: StateLock,
    body: impl AsyncFnOnce(&mut LockRun) -> Result<T, AppError>,
) -> Result<T, AppError> {
    let mut run = LockRun::new(lock, log);
    let result = catch_body(Box::pin(body(&mut run))).await;
    match result {
        Ok(result) => finish_lock_command(color_mode, context, &mut run, result).await,
        Err(payload) => {
            if let Err(cleanup) = AssertUnwindSafe(finish_panicked_lock_command(context, &run))
                .catch_unwind()
                .await
            {
                std::mem::forget(cleanup);
            }
            resume_unwind(payload)
        }
    }
}

/// Run one command phase while the heartbeat owns its optional sectioned lock,
/// then stop the heartbeat and restore the capability to the run if still held.
/// The lock and checkpoint writers retain the same cleanup obligation throughout.
pub(crate) async fn with_lock_heartbeat<T>(
    backend: Arc<dyn StateBackend>,
    run: &mut LockRun,
    shutdown: ShutdownToken,
    operation: impl AsyncFnOnce(ShutdownToken, MidRunStateWriter) -> T,
) -> Result<T, AppError> {
    run.as_ref()?;
    let lock = run.slot.take().ok_or_else(|| AppError::StateLockLost {
        error: BackendError::LockNotHeld("state lock capability is unavailable".into()),
    })?;
    let StateLock { mode, writes } = lock;
    match mode {
        OwnedStateLock::Held(lock) => {
            let (trigger, run_shutdown) = shutdown.with_graceful_shutdown_trigger();
            let heartbeat = LockHeartbeat::start(backend, lock, move || {
                trigger.request_graceful_shutdown();
            });
            let writer = MidRunStateWriter::locked(heartbeat.writer(), writes.clone());
            let result = catch_body(Box::pin(operation(run_shutdown, writer))).await;
            let panicked = result.is_err();
            let stopped = AssertUnwindSafe(async {
                match (panicked, shutdown.phase()) {
                    (false, ShutdownPhase::CleanupPriority) => heartbeat.stop_for_cleanup().await,
                    _ => heartbeat.stop().await,
                }
            })
            .catch_unwind()
            .await;
            match stopped {
                Ok(Ok(lock)) => {
                    run.slot = Some(StateLock {
                        mode: OwnedStateLock::Held(lock),
                        writes,
                    })
                }
                Ok(Err(lost)) => {
                    let error = lost.into_error();
                    run.writes.observe_loss(&error);
                }
                Err(payload) => {
                    if let Err(original) = result {
                        std::mem::forget(payload);
                        resume_unwind(original);
                    }
                    resume_unwind(payload);
                }
            }
            match result {
                Err(payload) => resume_unwind(payload),
                Ok(result) => match run.loss() {
                    Some(error) => Err(error),
                    None => Ok(result),
                },
            }
        }
        OwnedStateLock::Disabled(unlocked) => {
            let writer = MidRunStateWriter::unlocked(backend, &unlocked);
            let result = catch_body(Box::pin(operation(shutdown, writer))).await;
            run.slot = Some(StateLock {
                mode: OwnedStateLock::Disabled(unlocked),
                writes,
            });
            match result {
                Ok(result) => Ok(result),
                Err(payload) => resume_unwind(payload),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use carina_core::shutdown::{ShutdownPhase, ShutdownToken};
    use carina_state::{BackendError, BackendResult, LockInfo, StateBackend, StateFile};
    use tokio::sync::{Notify, oneshot};

    use super::{LockRun, StateLock, with_lock_heartbeat};

    #[tokio::test]
    async fn cleanup_section_survives_unlocked_midrun_writer() {
        use carina_core::shutdown::{
            ExitProcess, ShutdownEvents, ShutdownSignal, Supervised, supervise_shutdown_events,
        };
        use std::sync::atomic::{AtomicI32, Ordering};

        struct Events(tokio::sync::mpsc::UnboundedReceiver<ShutdownSignal>);
        impl ShutdownEvents for Events {
            async fn recv(&mut self) -> Option<ShutdownSignal> {
                self.0.recv().await
            }
        }
        struct Exit(Arc<AtomicI32>);
        impl ExitProcess for Exit {
            fn exit(&self, code: i32, message: &str, messages: &mut dyn std::io::Write) {
                let _ = writeln!(messages, "{message}");
                self.0.store(code, Ordering::SeqCst);
            }
        }

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let exit = Arc::new(AtomicI32::new(0));
        let outcome = supervise_shutdown_events(
            |shutdown| async move {
                let lock = StateLock::disabled(shutdown.enter_cleanup_section().unwrap());
                let super::StateLockMode::Disabled(disabled) = lock.as_ref().mode() else {
                    panic!("test lock must be unlocked");
                };
                let writer =
                    super::MidRunStateWriter::unlocked(Arc::new(LostLockBackend::new()), disabled);
                drop(lock);
                tx.send(ShutdownSignal::Terminate).unwrap();
                shutdown.cancelled().await;
                drop(writer);
            },
            Events(rx),
            Exit(Arc::clone(&exit)),
        )
        .await;
        assert!(matches!(outcome, Supervised::Completed(())));
        assert_eq!(exit.load(Ordering::SeqCst), 0);
    }

    struct LostLockBackend {
        renewal_started: Notify,
        fail_renewal: Notify,
        renewal_never_completes: bool,
    }

    impl LostLockBackend {
        fn new() -> Self {
            Self {
                renewal_started: Notify::new(),
                fail_renewal: Notify::new(),
                renewal_never_completes: false,
            }
        }

        fn with_never_completing_renewal() -> Self {
            Self {
                renewal_never_completes: true,
                ..Self::new()
            }
        }
    }

    #[async_trait]
    impl StateBackend for LostLockBackend {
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
            _state: &StateFile,
            _section: &carina_core::shutdown::CleanupSection,
        ) -> BackendResult<carina_state::StateWritten> {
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
            _lock: &carina_state::HeldLock,
        ) -> BackendResult<carina_state::HeldLock> {
            self.renewal_started.notify_one();
            if self.renewal_never_completes {
                std::future::pending::<()>().await;
            }
            self.fail_renewal.notified().await;
            Err(BackendError::LockNotHeld(
                "test lock was replaced".to_string(),
            ))
        }

        async fn write_state_locked(
            &self,
            _state: &StateFile,
            _lock: &carina_state::HeldLock,
        ) -> BackendResult<carina_state::StateWritten> {
            Ok(carina_state::StateWritten)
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

    #[tokio::test(start_paused = true)]
    async fn lock_not_held_cancels_before_another_dispatch() {
        let backend = Arc::new(LostLockBackend::new());
        let lock =
            carina_state::HeldLock::for_test_with_timeout("apply", Duration::from_millis(30));
        let shutdown = ShutdownToken::running();

        let first_dispatched = Arc::new(Notify::new());
        let finish_first = Arc::new(Notify::new());
        let (run_shutdown_tx, run_shutdown_rx) = oneshot::channel();
        let run_first_dispatched = first_dispatched.clone();
        let run_finish_first = finish_first.clone();
        let run_backend = backend.clone();
        let simulated_run = tokio::spawn(async move {
            let mut run = LockRun::new(
                StateLock::held(lock),
                carina_core::executor::MutationLog::default(),
            );
            let result = with_lock_heartbeat(
                run_backend,
                &mut run,
                shutdown.clone(),
                async move |run_shutdown, _writer| {
                    let _ = run_shutdown_tx.send(run_shutdown.clone());
                    let mut dispatch_count = 0;
                    while matches!(run_shutdown.phase(), ShutdownPhase::Running) {
                        dispatch_count += 1;
                        run_first_dispatched.notify_one();
                        run_finish_first.notified().await;
                    }
                    assert_eq!(run_shutdown.phase(), ShutdownPhase::Graceful);
                    assert_eq!(dispatch_count, 1, "no new effect may be dispatched");
                },
            )
            .await;
            (result, run)
        });

        let observed_cancel = run_shutdown_rx
            .await
            .expect("execution should expose its derived shutdown token");
        first_dispatched.notified().await;
        backend.renewal_started.notified().await;
        backend.fail_renewal.notify_one();
        tokio::time::timeout(Duration::from_secs(1), observed_cancel.cancelled())
            .await
            .expect("LockNotHeld should cancel the run");
        finish_first.notify_one();

        let outcome = tokio::time::timeout(Duration::from_secs(1), simulated_run)
            .await
            .expect("LockNotHeld should cancel the run")
            .expect("simulated run task should not panic");
        let (result, run) = outcome;
        assert!(matches!(
            result,
            Err(crate::error::AppError::StateLockLost {
                error: BackendError::LockNotHeld(_)
            })
        ));
        assert!(run.slot.is_none());
        assert!(run.as_ref().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_priority_uses_bounded_stop_for_a_hung_renewal() {
        let backend = Arc::new(LostLockBackend::with_never_completing_renewal());
        let lock =
            carina_state::HeldLock::for_test_with_timeout("destroy", Duration::from_millis(30));
        let (trigger, shutdown) = carina_core::shutdown::testing::shutdown_channel();
        let run_backend = backend.clone();

        let mut run = LockRun::new(
            StateLock::held(lock),
            carina_core::executor::MutationLog::default(),
        );
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            with_lock_heartbeat(backend, &mut run, shutdown, async move |_, _writer| {
                run_backend.renewal_started.notified().await;
                trigger.prioritize_cleanup();
            }),
        )
        .await
        .expect("cleanup priority must abort a hung heartbeat renewal");
        outcome.expect("aborting an in-flight renewal must not report lock loss");
        assert!(matches!(
            run.as_ref().unwrap().mode(),
            super::StateLockMode::Held(_)
        ));
    }
}

#[cfg(test)]
#[path = "lock_panic_tests.rs"]
mod panic_tests;
