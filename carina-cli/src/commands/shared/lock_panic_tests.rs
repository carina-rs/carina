use super::*;
use async_trait::async_trait;
use carina_state::{BackendResult, StateFile, StateWritten, StorageReadiness};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Clone, Copy, Default)]
enum WriteBehavior {
    #[default]
    Success,
    Panic,
    Pending,
    Unconfirmed,
    Failed,
    Lost,
}

#[derive(Clone, Copy, Default)]
enum ReleaseBehavior {
    #[default]
    Success,
    Failed,
    Panic,
}

#[derive(Default)]
struct Backend {
    write: WriteBehavior,
    release: ReleaseBehavior,
    panic_read: bool,
    lose_renewal: bool,
    panic_renewal: bool,
    held: AtomicBool,
    releases: AtomicUsize,
    writes: AtomicUsize,
    renewal_started: Notify,
    renewal_gate: Option<Arc<Notify>>,
    renewal_completed: AtomicBool,
}

impl Backend {
    fn new() -> Self {
        Self {
            held: AtomicBool::new(true),
            ..Self::default()
        }
    }

    async fn save(&self) -> BackendResult<StateWritten> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        match self.write {
            WriteBehavior::Success => Ok(StateWritten),
            WriteBehavior::Panic => panic!("write panic"),
            WriteBehavior::Pending => std::future::pending().await,
            WriteBehavior::Unconfirmed => Err(BackendError::UnconfirmedStateSave {
                error: Box::new(BackendError::Io("write answer missing".into())),
            }),
            WriteBehavior::Failed => Err(BackendError::Io("write rejected".into())),
            WriteBehavior::Lost => Err(BackendError::LockNotHeld("replaced".into())),
        }
    }
}

#[async_trait]
impl StateBackend for Backend {
    fn cleanup_budget(&self) -> carina_core::shutdown::CleanupBudget {
        carina_core::shutdown::CleanupBudget::TWO_SECOND
    }

    async fn read_state(&self) -> BackendResult<Option<StateFile>> {
        assert!(!self.panic_read, "forget read panic");
        Ok(None)
    }

    async fn read_state_bytes(&self) -> BackendResult<Option<carina_state::RawState>> {
        Ok(None)
    }

    async fn write_state(&self, _: &StateFile, _: &CleanupSection) -> BackendResult<StateWritten> {
        self.save().await
    }

    async fn acquire_lock(
        &self,
        operation: &str,
        section: CleanupSection,
    ) -> BackendResult<HeldLock> {
        Ok(HeldLock::for_test_with_section(
            carina_state::LockInfo::for_test(operation),
            section,
        ))
    }

    async fn release_lock(&self, _: &HeldLock) -> BackendResult<()> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        match self.release {
            ReleaseBehavior::Success => {
                self.held.store(false, Ordering::SeqCst);
                Ok(())
            }
            ReleaseBehavior::Failed => Err(BackendError::Io("release rejected".into())),
            ReleaseBehavior::Panic => panic!("release panic"),
        }
    }

    async fn renew_lock(&self, lock: &HeldLock) -> BackendResult<HeldLock> {
        self.renewal_started.notify_one();
        if let Some(gate) = &self.renewal_gate {
            gate.notified().await;
        }
        self.renewal_completed.store(true, Ordering::SeqCst);
        assert!(!self.panic_renewal, "renewal panic");
        if self.lose_renewal {
            return Err(BackendError::LockNotHeld("replaced".into()));
        }
        Ok(lock.renewed_for_test())
    }

    async fn write_state_locked(&self, _: &StateFile, _: &HeldLock) -> BackendResult<StateWritten> {
        self.save().await
    }

    async fn force_unlock(&self, _: &str) -> BackendResult<()> {
        Ok(())
    }

    async fn storage_readiness(&self) -> BackendResult<StorageReadiness> {
        Ok(StorageReadiness::Ready)
    }
}

#[tokio::test(start_paused = true)]
async fn lost_lock_is_not_released_on_panic() {
    let backend = Arc::new(Backend {
        lose_renewal: true,
        ..Backend::new()
    });
    let shutdown = ShutdownToken::running();
    let published = PublishedBackend::for_test(backend.clone(), &shutdown);
    let original = Arc::new(());
    let payload = Arc::clone(&original);
    let result = AssertUnwindSafe(run_with_state_lock::<()>(
        ColorMode::Plain,
        MutationLog::default(),
        FinalizationContext::new(&published, Path::new(".")),
        StateLock::held(HeldLock::for_test_with_timeout(
            "apply",
            Duration::from_millis(30),
        )),
        async |run| {
            with_lock_heartbeat(backend.clone(), run, shutdown.clone(), async |cancel, _| {
                cancel.cancelled().await;
                std::panic::panic_any(payload);
            })
            .await
        },
    ))
    .catch_unwind()
    .await
    .unwrap_err();
    assert!(Arc::ptr_eq(
        result.downcast_ref::<Arc<()>>().unwrap(),
        &original
    ));
    assert_eq!(backend.releases.load(Ordering::SeqCst), 0);
    assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    assert!(backend.held.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn panicking_locked_write_drops_its_future_before_joining_heartbeat() {
    let backend = Arc::new(Backend {
        write: WriteBehavior::Panic,
        ..Backend::new()
    });
    let shutdown = ShutdownToken::running();
    let published = PublishedBackend::for_test(backend.clone(), &shutdown);
    let operation = run_with_state_lock::<()>(
        ColorMode::Plain,
        MutationLog::default(),
        FinalizationContext::new(&published, Path::new(".")),
        StateLock::held(HeldLock::for_test("apply")),
        async |run| {
            with_lock_heartbeat(backend.clone(), run, shutdown.clone(), async |_, writer| {
                let mut state = StateFile::new();
                let prepared = state.prepare_write();
                writer
                    .write_state(&prepared)
                    .await
                    .map(|_| ())
                    .map_err(AppError::Backend)
            })
            .await?
        },
    );
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        AssertUnwindSafe(operation).catch_unwind(),
    )
    .await
    .expect("panic cleanup must not deadlock")
    .unwrap_err();
    assert_eq!(result.downcast_ref::<&str>(), Some(&"write panic"));
    assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    assert_eq!(backend.releases.load(Ordering::SeqCst), 0);
    assert!(backend.held.load(Ordering::SeqCst));
}

#[tokio::test]
async fn dropped_and_unconfirmed_writes_keep_the_lock_but_definite_failure_releases() {
    for (write, release_count) in [
        (WriteBehavior::Pending, 0),
        (WriteBehavior::Unconfirmed, 0),
        (WriteBehavior::Failed, 1),
        (WriteBehavior::Success, 1),
    ] {
        let backend = Arc::new(Backend {
            write,
            ..Backend::new()
        });
        let shutdown = ShutdownToken::running();
        let published = PublishedBackend::for_test(backend.clone(), &shutdown);
        let result = AssertUnwindSafe(run_with_state_lock::<()>(
            ColorMode::Plain,
            MutationLog::default(),
            FinalizationContext::new(&published, Path::new(".")),
            StateLock::held(HeldLock::for_test("apply")),
            async |run| {
                let mut state = StateFile::new();
                let mut saving = Box::pin(crate::commands::apply::save_state(
                    backend.as_ref(),
                    run.as_ref()?,
                    &mut state,
                ));
                if matches!(write, WriteBehavior::Pending) {
                    assert!(futures::poll!(saving.as_mut()).is_pending());
                } else {
                    let saved = saving.as_mut().await;
                    assert_eq!(saved.is_ok(), matches!(write, WriteBehavior::Success));
                }
                drop(saving);
                panic!("original panic");
            },
        ))
        .catch_unwind()
        .await
        .unwrap_err();
        assert_eq!(result.downcast_ref::<&str>(), Some(&"original panic"));
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
        assert_eq!(backend.releases.load(Ordering::SeqCst), release_count);
        assert_eq!(backend.held.load(Ordering::SeqCst), release_count == 0);
    }
}

#[tokio::test]
async fn failing_and_panicking_release_preserve_the_original_payload() {
    for release in [ReleaseBehavior::Failed, ReleaseBehavior::Panic] {
        let backend = Arc::new(Backend {
            release,
            ..Backend::new()
        });
        let shutdown = ShutdownToken::running();
        let published = PublishedBackend::for_test(backend.clone(), &shutdown);
        let original = Arc::new(());
        let payload = Arc::clone(&original);
        let result = AssertUnwindSafe(run_with_state_lock::<()>(
            ColorMode::Plain,
            MutationLog::default(),
            FinalizationContext::new(&published, Path::new(".")),
            StateLock::held(HeldLock::for_test("apply")),
            async |_| {
                std::panic::panic_any(payload);
            },
        ))
        .catch_unwind()
        .await
        .unwrap_err();
        assert!(Arc::ptr_eq(
            result.downcast_ref::<Arc<()>>().unwrap(),
            &original
        ));
        assert_eq!(backend.releases.load(Ordering::SeqCst), 1);
        assert!(backend.held.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn panic_inside_state_forget_before_writing_releases_the_lock() {
    let backend = Arc::new(Backend {
        panic_read: true,
        ..Backend::new()
    });
    let shutdown = ShutdownToken::running();
    let published = PublishedBackend::for_test(backend.clone(), &shutdown);
    let runtime = crate::test_support::TestCommandRuntime::new();
    let address = carina_core::parser::StateBlockAddress::new("mock", "test.resource", "a");
    let result = AssertUnwindSafe(run_with_state_lock::<()>(
        ColorMode::Plain,
        MutationLog::default(),
        FinalizationContext::new(&published, Path::new(".")),
        StateLock::held(HeldLock::for_test("state forget")),
        async |run| {
            Box::pin(crate::commands::state::run_state_forget_locked(
                &runtime,
                backend.as_ref(),
                run.as_ref()?,
                &address,
                Path::new("."),
                true,
                tokio::io::BufReader::new(std::io::Cursor::new(Vec::<u8>::new())),
                shutdown.clone(),
            ))
            .await
        },
    ))
    .catch_unwind()
    .await
    .unwrap_err();
    assert_eq!(result.downcast_ref::<&str>(), Some(&"forget read panic"));
    assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    assert_eq!(backend.releases.load(Ordering::SeqCst), 1);
    assert!(!backend.held.load(Ordering::SeqCst));
}

#[tokio::test]
async fn unlocked_panic_tracks_an_unconfirmed_write_without_releasing() {
    let backend = Arc::new(Backend {
        write: WriteBehavior::Unconfirmed,
        ..Backend::new()
    });
    let shutdown = ShutdownToken::running();
    let published = PublishedBackend::for_test(backend.clone(), &shutdown);
    let mut facts = None;
    let result = AssertUnwindSafe(run_with_state_lock::<()>(
        ColorMode::Plain,
        MutationLog::default(),
        FinalizationContext::new(&published, Path::new(".")),
        StateLock::disabled_for_test(),
        async |run| {
            assert!(run.lock_id().is_none());
            facts = Some(run.writes().clone());
            let mut state = StateFile::new();
            assert!(
                crate::commands::apply::save_state(backend.as_ref(), run.as_ref()?, &mut state)
                    .await
                    .is_err()
            );
            panic!("unlocked panic");
        },
    ))
    .catch_unwind()
    .await
    .unwrap_err();
    assert_eq!(result.downcast_ref::<&str>(), Some(&"unlocked panic"));
    assert!(facts.unwrap().outstanding());
    assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    assert_eq!(backend.releases.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_lost_write_capability_cannot_write_again_or_release() {
    let backend = Arc::new(Backend {
        write: WriteBehavior::Lost,
        ..Backend::new()
    });
    let shutdown = ShutdownToken::running();
    let published = PublishedBackend::for_test(backend.clone(), &shutdown);
    let result = AssertUnwindSafe(run_with_state_lock::<()>(
        ColorMode::Plain,
        MutationLog::default(),
        FinalizationContext::new(&published, Path::new(".")),
        StateLock::held(HeldLock::for_test("apply")),
        async |run| {
            let capability = run.as_ref()?;
            let mut state = StateFile::new();
            let error =
                crate::commands::apply::save_state(backend.as_ref(), capability, &mut state)
                    .await
                    .unwrap_err();
            assert!(matches!(
                error,
                AppError::Backend(BackendError::LockNotHeld(ref message)) if message == "replaced"
            ));
            assert!(
                run.as_ref().is_ok(),
                "normal finalization retains its release capability"
            );
            let error =
                crate::commands::apply::save_state(backend.as_ref(), capability, &mut state)
                    .await
                    .unwrap_err();
            assert!(matches!(
                error,
                AppError::Backend(BackendError::LockNotHeld(ref message)) if message == "replaced"
            ));
            panic!("lost panic");
        },
    ))
    .catch_unwind()
    .await
    .unwrap_err();
    assert_eq!(result.downcast_ref::<&str>(), Some(&"lost panic"));
    assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    assert_eq!(backend.releases.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn panicked_heartbeat_keeps_the_lock_and_preserves_the_original_payload() {
    let backend = Arc::new(Backend {
        panic_renewal: true,
        ..Backend::new()
    });
    let shutdown = ShutdownToken::running();
    let published = PublishedBackend::for_test(backend.clone(), &shutdown);
    let original = Arc::new(());
    let payload = Arc::clone(&original);
    let result = AssertUnwindSafe(run_with_state_lock::<()>(
        ColorMode::Plain,
        MutationLog::default(),
        FinalizationContext::new(&published, Path::new(".")),
        StateLock::held(HeldLock::for_test_with_timeout(
            "apply",
            Duration::from_millis(30),
        )),
        async |run| {
            with_lock_heartbeat(backend.clone(), run, shutdown.clone(), async |_, _| {
                backend.renewal_started.notified().await;
                std::panic::panic_any(payload);
            })
            .await
        },
    ))
    .catch_unwind()
    .await
    .unwrap_err();
    assert!(Arc::ptr_eq(
        result.downcast_ref::<Arc<()>>().unwrap(),
        &original
    ));
    assert_eq!(backend.releases.load(Ordering::SeqCst), 0);
    assert!(backend.held.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn panic_joins_an_active_renewal_even_during_cleanup_priority() {
    let gate = Arc::new(Notify::new());
    let backend = Arc::new(Backend {
        renewal_gate: Some(gate.clone()),
        ..Backend::new()
    });
    let (trigger, shutdown) = carina_core::shutdown::testing::shutdown_channel();
    let published = PublishedBackend::for_test(backend.clone(), &shutdown);
    let panicking = Notify::new();
    let operation = AssertUnwindSafe(run_with_state_lock::<()>(
        ColorMode::Plain,
        MutationLog::default(),
        FinalizationContext::new(&published, Path::new(".")),
        StateLock::held(HeldLock::for_test_with_timeout(
            "apply",
            Duration::from_millis(30),
        )),
        async |run| {
            with_lock_heartbeat(backend.clone(), run, shutdown.clone(), async |_, _| {
                backend.renewal_started.notified().await;
                trigger.prioritize_cleanup();
                panicking.notify_one();
                panic!("original panic");
            })
            .await
        },
    ))
    .catch_unwind();
    tokio::pin!(operation);
    tokio::select! {
        _ = panicking.notified() => {},
        _ = operation.as_mut() => panic!("panic cleanup aborted the active renewal"),
    }
    assert!(!backend.renewal_completed.load(Ordering::SeqCst));
    assert_eq!(backend.releases.load(Ordering::SeqCst), 0);
    gate.notify_one();
    let payload = operation.await.unwrap_err();
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"original panic"));
    assert!(backend.renewal_completed.load(Ordering::SeqCst));
    assert_eq!(backend.releases.load(Ordering::SeqCst), 1);
    assert!(!backend.held.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn normal_lock_loss_preserves_the_heartbeat_error_and_skips_release() {
    let backend = Arc::new(Backend {
        lose_renewal: true,
        ..Backend::new()
    });
    let shutdown = ShutdownToken::running();
    let published = PublishedBackend::for_test(backend.clone(), &shutdown);
    let result = run_with_state_lock::<()>(
        ColorMode::Plain,
        MutationLog::default(),
        FinalizationContext::new(&published, Path::new(".")),
        StateLock::held(HeldLock::for_test_with_timeout(
            "apply",
            Duration::from_millis(30),
        )),
        async |run| {
            with_lock_heartbeat(backend.clone(), run, shutdown.clone(), async |cancel, _| {
                cancel.cancelled().await;
            })
            .await
        },
    )
    .await;
    let Err(AppError::StateLockLost {
        error: BackendError::LockNotHeld(message),
    }) = result
    else {
        panic!("lock loss must retain its typed error");
    };
    assert_eq!(message, "replaced");
    assert_eq!(backend.releases.load(Ordering::SeqCst), 0);
    assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn final_save_lock_not_held_preserves_row_failures_and_attempts_release() {
    use crate::commands::shared::finalize::StatePersistence;
    use crate::error::{StateRecordingFailures, StateRowFailure, StateRowFallback};

    for lose_renewal in [false, true] {
        for row_failure in [false, true] {
            for release in [ReleaseBehavior::Success, ReleaseBehavior::Failed] {
                let backend = Arc::new(Backend {
                    write: WriteBehavior::Lost,
                    lose_renewal,
                    release,
                    ..Backend::new()
                });
                let shutdown = ShutdownToken::running();
                let published = PublishedBackend::for_test(backend.clone(), &shutdown);
                let id = carina_core::resource::ResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    "a",
                    None,
                );
                let result = run_with_state_lock::<()>(
                    ColorMode::Plain,
                    MutationLog::default(),
                    FinalizationContext::new(&published, Path::new(".")),
                    StateLock::held(HeldLock::for_test("apply")),
                    async |run| {
                        let mut state = StateFile::new();
                        let error = crate::commands::apply::save_state_after_execute(
                            backend.as_ref(),
                            run.as_ref()?,
                            &mut state,
                            StatePersistence::Normal,
                        )
                        .await
                        .unwrap_err();
                        let rows = if row_failure {
                            vec![StateRowFailure::new(
                                id.clone(),
                                StateRowFallback::NoRow,
                                AppError::Validation("row failed".into()),
                            )]
                        } else {
                            Vec::new()
                        };
                        StateRecordingFailures::finish(rows, vec![error], Path::new("."))
                    },
                )
                .await;
                let error = result.unwrap_err();
                let save_error = if row_failure {
                    let AppError::StateRecording(failures) = &error else {
                        panic!("the final save must retain the row failure: {error:?}");
                    };
                    assert_eq!(failures.rows().len(), 1);
                    assert_eq!(failures.rows()[0].id(), &id);
                    assert_eq!(failures.rows()[0].cause().to_string(), "row failed");
                    assert_eq!(failures.other_errors().len(), 1);
                    &failures.other_errors()[0]
                } else {
                    &error
                };
                assert!(matches!(
                    save_error,
                    AppError::Backend(BackendError::LockNotHeld(message)) if message == "replaced"
                ));
                assert_eq!(
                    backend.writes.load(Ordering::SeqCst),
                    usize::from(!lose_renewal)
                );
                assert_eq!(backend.releases.load(Ordering::SeqCst), 1);
                assert_eq!(
                    backend.held.load(Ordering::SeqCst),
                    matches!(release, ReleaseBehavior::Failed)
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn heartbeat_loss_preserves_body_row_failures_and_cannot_be_swallowed() {
    use crate::error::{StateRecordingFailures, StateRowFailure, StateRowFallback};

    for row_failure in [false, true] {
        let backend = Arc::new(Backend {
            lose_renewal: true,
            ..Backend::new()
        });
        let shutdown = ShutdownToken::running();
        let published = PublishedBackend::for_test(backend.clone(), &shutdown);
        let result = run_with_state_lock::<()>(
            ColorMode::Plain,
            MutationLog::default(),
            FinalizationContext::new(&published, Path::new(".")),
            StateLock::held(HeldLock::for_test_with_timeout(
                "apply",
                Duration::from_millis(30),
            )),
            async |run| {
                let error = with_lock_heartbeat(
                    backend.clone(),
                    run,
                    shutdown.clone(),
                    async |cancel, _| {
                        cancel.cancelled().await;
                    },
                )
                .await
                .unwrap_err();
                if row_failure {
                    StateRecordingFailures::finish(
                        vec![StateRowFailure::new(
                            carina_core::resource::ResourceId::with_provider_identity(
                                "mock",
                                "test.resource",
                                "a",
                                None,
                            ),
                            StateRowFallback::NoRow,
                            AppError::Validation("row failed".into()),
                        )],
                        vec![error],
                        Path::new("."),
                    )
                } else {
                    Ok(())
                }
            },
        )
        .await;
        let error = result.unwrap_err();
        let lost = if row_failure {
            let AppError::StateRecording(failures) = &error else {
                panic!("heartbeat loss must retain the body's row failure: {error:?}");
            };
            assert_eq!(failures.rows().len(), 1);
            assert_eq!(failures.rows()[0].cause().to_string(), "row failed");
            assert_eq!(failures.other_errors().len(), 1);
            &failures.other_errors()[0]
        } else {
            &error
        };
        assert!(matches!(
            lost,
            AppError::StateLockLost { error: BackendError::LockNotHeld(message) }
                if message == "replaced"
        ));
        assert_eq!(backend.releases.load(Ordering::SeqCst), 0);
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    }
}
