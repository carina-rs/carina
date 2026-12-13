use std::sync::Arc;

use carina_core::shutdown::{CleanupSection, ShutdownPhase, ShutdownToken};
use carina_state::{HeldLock, LockHeartbeat, LockLost, StateBackend};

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

    pub(crate) async fn acquire(
        self,
        backend: &dyn StateBackend,
        operation: &str,
    ) -> carina_state::BackendResult<HeldLock> {
        backend.acquire_lock(operation, self.section).await
    }

    pub(crate) fn disabled_by_cli_flag(self) -> StateLock {
        StateLock::disabled_by_cli_flag(self.section)
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self::new(carina_core::shutdown::testing::cleanup_section())
    }
}

/// Unlocked state writes authorized at the CLI flag boundary.
#[derive(Debug)]
pub(crate) struct UnlockedStateLock {
    section: Arc<CleanupSection>,
}

impl UnlockedStateLock {
    pub(crate) fn section(&self) -> &CleanupSection {
        &self.section
    }

    pub(crate) fn section_handle(&self) -> Arc<CleanupSection> {
        Arc::clone(&self.section)
    }
}

#[derive(Debug)]
pub(crate) enum StateLock {
    Disabled(UnlockedStateLock),
    Held(HeldLock),
}

/// A borrow minted only by the owner of a sectioned state lock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StateLockRef<'a> {
    mode: StateLockMode<'a>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum StateLockMode<'a> {
    Disabled(&'a UnlockedStateLock),
    Held(&'a HeldLock),
}

impl<'a> StateLockRef<'a> {
    pub(crate) fn mode(self) -> StateLockMode<'a> {
        self.mode
    }
}

/// Result of a phase run under the optional state-lock heartbeat.
///
/// The lost variant intentionally carries no `HeldLock` capability, so callers
/// cannot save state or release a lock that another process may now own.
pub(crate) enum HeartbeatOutcome<T> {
    Kept { result: T, lock: StateLock },
    Lost { result: T, lost: LockLost },
}

impl StateLock {
    #[cfg(test)]
    pub(crate) fn held(lock: HeldLock) -> Self {
        Self::Held(lock)
    }

    pub(crate) fn disabled_by_cli_flag(section: CleanupSection) -> Self {
        Self::Disabled(UnlockedStateLock {
            section: Arc::new(section),
        })
    }

    #[cfg(test)]
    pub(crate) fn disabled_for_test() -> Self {
        Self::disabled_by_cli_flag(carina_core::shutdown::testing::cleanup_section())
    }

    pub(crate) fn as_ref(&self) -> StateLockRef<'_> {
        StateLockRef {
            mode: match self {
                Self::Disabled(unlocked) => StateLockMode::Disabled(unlocked),
                Self::Held(held) => StateLockMode::Held(held),
            },
        }
    }

    pub(crate) fn is_held(&self) -> bool {
        matches!(self, Self::Held(_))
    }
}

/// Run one command phase while the heartbeat owns its optional sectioned lock,
/// then stop the heartbeat and return the lock capability with the phase result.
/// The lock and checkpoint writers retain the same cleanup obligation throughout.
pub(crate) async fn with_lock_heartbeat<T>(
    backend: Arc<dyn StateBackend>,
    lock: StateLock,
    shutdown: ShutdownToken,
    operation: impl AsyncFnOnce(ShutdownToken, MidRunStateWriter) -> T,
) -> HeartbeatOutcome<T> {
    match lock {
        StateLock::Held(lock) => {
            let (trigger, run_shutdown) = shutdown.with_graceful_shutdown_trigger();
            let heartbeat = LockHeartbeat::start(backend, lock, move || {
                trigger.request_graceful_shutdown();
            });
            let writer = MidRunStateWriter::locked(heartbeat.writer());
            // Command phases retain large provider preparation/execution futures.
            // Heap-pin the phase before embedding it in the heartbeat state machine.
            let result = Box::pin(operation(run_shutdown, writer)).await;
            let stopped = match shutdown.phase() {
                ShutdownPhase::CleanupPriority => heartbeat.stop_for_cleanup().await,
                ShutdownPhase::Running | ShutdownPhase::Graceful => heartbeat.stop().await,
            };
            match stopped {
                Ok(lock) => HeartbeatOutcome::Kept {
                    result,
                    lock: StateLock::Held(lock),
                },
                Err(lost) => HeartbeatOutcome::Lost { result, lost },
            }
        }
        StateLock::Disabled(unlocked) => {
            let writer = MidRunStateWriter::unlocked(Arc::clone(&backend), &unlocked);
            let result = Box::pin(operation(shutdown, writer)).await;
            HeartbeatOutcome::Kept {
                result,
                lock: StateLock::Disabled(unlocked),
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

    use super::{HeartbeatOutcome, StateLock, with_lock_heartbeat};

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
                let lock =
                    StateLock::disabled_by_cli_flag(shutdown.enter_cleanup_section().unwrap());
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
        ) -> BackendResult<()> {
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
        ) -> BackendResult<()> {
            Ok(())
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
        let simulated_run = tokio::spawn(with_lock_heartbeat(
            backend.clone(),
            StateLock::held(lock),
            shutdown.clone(),
            async move |run_shutdown, _writer| {
                let _ = run_shutdown_tx.send(run_shutdown.clone());
                let mut dispatch_count = 0;
                while matches!(run_shutdown.phase(), ShutdownPhase::Running) {
                    dispatch_count += 1;
                    run_first_dispatched.notify_one();
                    run_finish_first.notified().await;
                }
                (dispatch_count, run_shutdown.phase())
            },
        ));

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
        let HeartbeatOutcome::Lost {
            result: (dispatch_count, phase),
            lost,
        } = outcome
        else {
            panic!("LockNotHeld must return the lost-lock variant");
        };

        assert_eq!(phase, ShutdownPhase::Graceful);
        assert_eq!(dispatch_count, 1, "no new effect may be dispatched");
        assert!(matches!(lost.into_error(), BackendError::LockNotHeld(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_priority_uses_bounded_stop_for_a_hung_renewal() {
        let backend = Arc::new(LostLockBackend::with_never_completing_renewal());
        let lock =
            carina_state::HeldLock::for_test_with_timeout("destroy", Duration::from_millis(30));
        let (trigger, shutdown) = carina_core::shutdown::testing::shutdown_channel();
        let run_backend = backend.clone();

        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            with_lock_heartbeat(
                backend,
                StateLock::held(lock),
                shutdown,
                async move |_, _writer| {
                    run_backend.renewal_started.notified().await;
                    trigger.prioritize_cleanup();
                },
            ),
        )
        .await
        .expect("cleanup priority must abort a hung heartbeat renewal");
        let HeartbeatOutcome::Kept {
            result: (),
            lock: returned_lock,
        } = outcome
        else {
            panic!("aborting an in-flight renewal must not report lock loss");
        };

        assert!(returned_lock.is_held());
    }
}
