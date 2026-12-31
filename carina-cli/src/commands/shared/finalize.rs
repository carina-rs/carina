use crate::error::AppError;
use crate::output_style::Colorize;
use carina_core::hint::ProjectCommand;
use carina_core::shutdown::{CleanupBudget, ShutdownPhase, ShutdownToken, duration_for_log};
use carina_state::{PublishedBackend, SaveFailureKind};
use std::future::Future;
use std::path::Path;

use super::lock_heartbeat::{LockRun, StateLockMode};
use futures::FutureExt;
use std::panic::{AssertUnwindSafe, resume_unwind};

/// Project identity carried through state flushing and lock release.
#[derive(Clone, Copy)]
pub(crate) struct FinalizationContext<'a> {
    backend: &'a PublishedBackend,
    project_dir: &'a Path,
}

impl<'a> FinalizationContext<'a> {
    pub(crate) fn new(backend: &'a PublishedBackend, project_dir: &'a Path) -> Self {
        Self {
            backend,
            project_dir,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum StatePersistence<'a> {
    Normal,
    CancellationCleanup(&'a PublishedBackend),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CleanupStageMode {
    Normal,
    CancellationCleanup,
}

impl CleanupStageMode {
    fn at_start(already_cancelled: bool, phase: ShutdownPhase) -> Self {
        match phase {
            ShutdownPhase::Running => {
                if already_cancelled {
                    Self::CancellationCleanup
                } else {
                    Self::Normal
                }
            }
            ShutdownPhase::Graceful => Self::CancellationCleanup,
            ShutdownPhase::CleanupPriority => Self::CancellationCleanup,
        }
    }
}

async fn release_lock_after_execute(
    context: FinalizationContext<'_>,
    lock: &carina_state::HeldLock,
) -> Result<(), AppError> {
    let backend = context.backend;
    let shutdown = backend.shutdown();
    let release = async {
        match shutdown.phase() {
            ShutdownPhase::CleanupPriority | ShutdownPhase::Graceful => {
                backend.release_lock_for_cleanup(lock).await
            }
            ShutdownPhase::Running => backend.release_lock(lock).await,
        }
    };
    await_cleanup_stage(
        release,
        shutdown,
        false,
        "releasing state lock...",
        "state lock released.",
        "state lock release failed",
    )
    .await
    .map_err(AppError::Backend)
}

/// Finish a lock-owning command, attempting release while its slot is retained.
/// If the operation and release both fail, warn about the release failure and return
/// the operation error unchanged, including `AppError::Interrupted`.
pub(crate) async fn finish_lock_command<T>(
    color_mode: crate::output_style::ColorMode,
    context: FinalizationContext<'_>,
    run: &mut LockRun,
    result: Result<T, AppError>,
) -> Result<T, AppError> {
    if let Some(lost) = run.take_loss() {
        return match result {
            Err(error) => Err(error),
            Ok(_) => Err(lost),
        };
    }
    let lock = run.as_ref()?;
    let release_result = match lock.mode() {
        StateLockMode::Held(held) => {
            match AssertUnwindSafe(release_lock_after_execute(context, held))
                .catch_unwind()
                .await
            {
                Ok(result) => result.map_err(|error| (error, held.id())),
                Err(payload) => {
                    eprintln!(
                        "{}",
                        lock_release_failure_warning(
                            &release_panic_error(),
                            held.id(),
                            context.project_dir
                        )
                    );
                    resume_unwind(payload)
                }
            }
        }
        StateLockMode::Disabled(_) => Ok(()),
    };
    if matches!(lock.mode(), StateLockMode::Held(_))
        && release_result.is_ok()
        && (result.is_ok() || matches!(result, Err(AppError::Interrupted)))
    {
        println!("  {} Lock released", "✓".green(color_mode));
    }
    match (result, release_result) {
        (Err(error), Err((release_error, lock_id))) => {
            eprintln!(
                "{}",
                lock_release_failure_warning(&release_error, lock_id, context.project_dir)
            );
            Err(error)
        }
        (Err(error), Ok(())) | (Ok(_), Err((error, _))) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
    }
}

fn release_panic_error() -> AppError {
    AppError::Validation("state lock release panicked".into())
}

pub(crate) async fn finish_panicked_lock_command(context: FinalizationContext<'_>, run: &LockRun) {
    let unsaved = run.writes().unsaved();
    let outstanding = run.writes().outstanding();
    if run.lock_id().is_some() && run.is_lost() {
        eprintln!("warning: the state lock is no longer held and was not released.");
    }
    if !unsaved.is_empty() || outstanding {
        if run.lock_id().is_some() && !run.is_lost() {
            eprintln!(
                "warning: the state lock is kept because these changes could not be confirmed as saved to state:"
            );
        } else {
            eprintln!("warning: these changes could not be confirmed as saved to state:");
        }
        for entry in unsaved {
            let operation = match entry.operation {
                carina_core::executor::MutationOperation::Create => "create",
                carina_core::executor::MutationOperation::Update => "update",
                carina_core::executor::MutationOperation::Delete => "delete",
            };
            eprintln!("  {operation} {}", entry.id);
        }
        if outstanding {
            eprintln!("  the last state write could not be confirmed as saved.");
        }
        if !run.is_lost()
            && let Some(id) = run.lock_id()
        {
            eprintln!(
                "Check them against the provider, then run: `{}`",
                ProjectCommand::new("force-unlock", context.project_dir).with_argument(id)
            );
        }
        return;
    }
    if run.is_lost() {
        return;
    }
    if !run.has_slot() {
        if let Some(id) = run.lock_id() {
            eprintln!("warning: the state lock could not be recovered and was not released.");
            eprintln!(
                "Check ownership, then run: `{}`",
                ProjectCommand::new("force-unlock", context.project_dir).with_argument(id)
            );
        }
        return;
    }
    if let Ok(lock) = run.as_ref()
        && let StateLockMode::Held(held) = lock.mode()
    {
        let release = AssertUnwindSafe(release_lock_after_execute(context, held))
            .catch_unwind()
            .await;
        let error = match release {
            Ok(Ok(())) => return,
            Ok(Err(error)) => error,
            Err(payload) => {
                std::mem::forget(payload);
                release_panic_error()
            }
        };
        eprintln!(
            "{}",
            lock_release_failure_warning(&error, held.id(), context.project_dir)
        );
    }
}

/// Handle state finalization after a mutating command has observed execution.
///
/// Four cases:
/// 1. not cancelled + finalize Ok    -> return the finalized value
/// 2. not cancelled + finalize Err   -> Err(finalize_err)
/// 3. cancelled     + finalize Ok    -> Err(Interrupted)
/// 4. cancelled     + finalize Err   -> Err(Interrupted) after logging warning
///
/// On cancellation, `Interrupted` takes precedence so the user sees the
/// interruption instead of a cleanup error. The finalize error is still logged.
pub(crate) async fn finalize_after_execute<'a, T, MakeFinalize, F>(
    context: FinalizationContext<'a>,
    make_finalize: MakeFinalize,
    execution_cancelled: bool,
) -> Result<T, AppError>
where
    MakeFinalize: FnOnce(StatePersistence<'a>) -> F,
    F: Future<Output = Result<T, AppError>>,
{
    let backend = context.backend;
    let shutdown = backend.shutdown();
    let persistence = match shutdown.phase() {
        ShutdownPhase::Running if !execution_cancelled => StatePersistence::Normal,
        ShutdownPhase::Running | ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
            StatePersistence::CancellationCleanup(backend)
        }
    };
    let finalize = make_finalize(persistence);
    let Some(finalize_result) =
        await_state_flush_stage(finalize, context, execution_cancelled).await
    else {
        eprintln!(
            "{}",
            state_flush_timeout_message(backend.cleanup_budget(), context.project_dir)
        );
        return Err(AppError::Interrupted);
    };
    match shutdown.phase() {
        ShutdownPhase::Running if !execution_cancelled => finalize_result,
        ShutdownPhase::Running | ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
            Err(AppError::Interrupted)
        }
    }
}

fn state_flush_timeout_message(budget: CleanupBudget, project_dir: &Path) -> String {
    let refresh = ProjectCommand::new("state refresh", project_dir);
    format!(
        "Cancellation cleanup: the state save could not be confirmed within {}; continuing to state lock release. Run `{refresh}` to reconcile state with the provider.",
        duration_for_log(budget.state_flush())
    )
}

fn lock_release_failure_warning(error: &AppError, lock_id: &str, project_dir: &Path) -> String {
    let warning = format!(
        "warning: failed to release the state lock: {}",
        crate::error::format_error_with_source_chain(error)
    );
    // Only LockNotFound and LockMismatch prove our lock is absent. LockNotHeld does not:
    // the GitHub backend can also return it while a lock file with our ID remains.
    if matches!(
        error,
        AppError::Backend(
            carina_state::BackendError::LockNotFound(_)
                | carina_state::BackendError::LockMismatch { .. }
        )
    ) {
        warning
    } else {
        format!(
            "{warning}\nThe state lock may still be held. If no other run is using this state, run: `{}`",
            ProjectCommand::new("force-unlock", project_dir).with_argument(lock_id)
        )
    }
}

async fn await_cleanup_stage<T, E, F>(
    future: F,
    shutdown: &ShutdownToken,
    already_cancelled: bool,
    started: &str,
    completed: &str,
    failed: &str,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    tokio::pin!(future);
    let result = match CleanupStageMode::at_start(already_cancelled, shutdown.phase()) {
        CleanupStageMode::Normal => {
            tokio::select! {
                result = &mut future => result,
                _ = shutdown.cancelled() => {
                    eprintln!("Cancellation cleanup: {started}");
                    future.await
                }
            }
        }
        CleanupStageMode::CancellationCleanup => {
            eprintln!("Cancellation cleanup: {started}");
            future.await
        }
    };

    match shutdown.phase() {
        ShutdownPhase::Running if !already_cancelled => {}
        ShutdownPhase::Running | ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
            eprintln!(
                "{}",
                cleanup_stage_terminal_message(&result, completed, failed)
            );
        }
    }
    result
}

async fn await_state_flush_stage<T, F>(
    future: F,
    context: FinalizationContext<'_>,
    already_cancelled: bool,
) -> Option<Result<T, AppError>>
where
    F: Future<Output = Result<T, AppError>>,
{
    let shutdown = context.backend.shutdown();
    let budget = context.backend.cleanup_budget();
    tokio::pin!(future);
    let cutoff = shutdown.state_flush_budget_expired(budget);
    tokio::pin!(cutoff);
    let mut mode = CleanupStageMode::at_start(already_cancelled, shutdown.phase());
    match mode {
        CleanupStageMode::Normal => {}
        CleanupStageMode::CancellationCleanup => {
            eprintln!("Cancellation cleanup: flushing state...");
        }
    }

    let result = loop {
        tokio::select! {
            biased;
            result = &mut future => break Some(result),
            _ = &mut cutoff => break None,
            _ = shutdown.cancelled(), if matches!(mode, CleanupStageMode::Normal) => {
                mode = CleanupStageMode::CancellationCleanup;
                eprintln!("Cancellation cleanup: flushing state...");
            }
        }
    };

    match shutdown.phase() {
        ShutdownPhase::Running if !already_cancelled => {}
        ShutdownPhase::Running | ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
            if let Some(stage_result) = result.as_ref() {
                eprintln!(
                    "{}",
                    state_flush_terminal_message(stage_result, budget, context.project_dir)
                );
            }
        }
    }
    result
}

fn state_flush_terminal_message<T>(
    result: &Result<T, AppError>,
    budget: CleanupBudget,
    project_dir: &Path,
) -> String {
    let failure = result
        .as_ref()
        .err()
        .and_then(|error| error.state_save_failure_kind());
    match (failure, result) {
        (Some(SaveFailureKind::Unconfirmed), Err(err @ AppError::StateRecording(_))) => {
            format!(
                "{}\n{err}",
                state_flush_timeout_message(budget, project_dir)
            )
        }
        (Some(SaveFailureKind::Unconfirmed), _) => state_flush_timeout_message(budget, project_dir),
        (None, Err(err @ AppError::StateRecording(_))) => {
            format!("Cancellation cleanup: state flushed, but {err}")
        }
        (Some(SaveFailureKind::Failed) | None, _) => {
            cleanup_stage_terminal_message(result, "state flushed.", "state flush failed")
        }
    }
}

fn cleanup_stage_terminal_message<T, E: std::fmt::Display>(
    result: &Result<T, E>,
    completed: &str,
    failed: &str,
) -> String {
    match result {
        Ok(_) => format!("Cancellation cleanup: {completed}"),
        Err(err) => format!("Cancellation cleanup: {failed}: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::shared::lock_heartbeat::StateLock;

    fn held(lock: &StateLock) -> &carina_state::HeldLock {
        let StateLockMode::Held(held) = lock.as_ref().mode() else {
            panic!("fixture must hold a lock")
        };
        held
    }
    use carina_core::shutdown::CLEANUP_DEADLINE;
    use carina_core::shutdown::testing::shutdown_channel;
    use carina_state::{BackendResult, LockInfo, StateBackend, StateFile};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn cleanup_timeout_hint_preserves_cwd_wording_and_names_a_non_cwd_project() {
        let budget = CleanupBudget::new(Duration::from_secs(5), Duration::from_secs(8));
        let approved = "Cancellation cleanup: the state save could not be confirmed within 5 seconds; continuing to state lock release. Run `carina state refresh` to reconcile state with the provider.";
        assert_eq!(
            state_flush_timeout_message(budget, Path::new(".")),
            approved
        );
        assert_eq!(
            state_flush_timeout_message(budget, Path::new("infra/team project")),
            approved.replace(
                "carina state refresh",
                "carina state refresh 'infra/team project'"
            )
        );
    }

    #[test]
    fn lock_release_warning_omits_advice_only_when_our_lock_is_absent() {
        use carina_state::BackendError;

        let project_dir = Path::new("infra/team project");
        for (error, expected, expected_lines) in [
            (
                BackendError::LockNotFound("our-lock".into()),
                "warning: failed to release the state lock: Lock not found: our-lock",
                1,
            ),
            (
                BackendError::LockMismatch {
                    expected: "our-lock".into(),
                    actual: "other-lock".into(),
                },
                "warning: failed to release the state lock: Lock ID mismatch: expected our-lock, got other-lock",
                1,
            ),
            (
                BackendError::LockNotHeld("our-lock".into()),
                concat!(
                    "warning: failed to release the state lock: Lock no longer held: our-lock\n",
                    "The state lock may still be held. If no other run is using this state, run: `carina force-unlock our-lock 'infra/team project'`",
                ),
                2,
            ),
            (
                BackendError::Io("release failed".into()),
                concat!(
                    "warning: failed to release the state lock: I/O error: release failed\n",
                    "The state lock may still be held. If no other run is using this state, run: `carina force-unlock our-lock 'infra/team project'`",
                ),
                2,
            ),
        ] {
            let warning =
                lock_release_failure_warning(&AppError::Backend(error), "our-lock", project_dir);
            assert_eq!(warning, expected);
            assert_eq!(warning.lines().count(), expected_lines);
        }
    }

    #[test]
    fn failed_cleanup_stage_has_an_explicit_terminal_log_line() {
        let result: Result<(), &str> = Err("simulated S3 timeout");

        assert_eq!(
            cleanup_stage_terminal_message(
                &result,
                "state lock released.",
                "state lock release failed",
            ),
            "Cancellation cleanup: state lock release failed: simulated S3 timeout"
        );
    }

    #[test]
    fn recorded_row_failure_reports_a_successful_cleanup_flush() {
        let result = crate::error::StateRecordingFailures::finish(
            vec![crate::error::StateRowFailure::new(
                carina_core::resource::ResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    "target",
                    None,
                ),
                crate::error::StateRowFallback::NoRow,
                AppError::Validation("row failed".into()),
            )],
            vec![],
            Path::new("."),
        );
        let budget = CleanupBudget::TWO_SECOND;
        assert_eq!(
            state_flush_terminal_message(&result, budget, Path::new(".")),
            "Cancellation cleanup: state flushed, but provider operation finished but row mock.test.resource.target could not be recorded; the state holds no row at this address: row failed"
        );
        let Err(AppError::StateRecording(failures)) = result else {
            panic!("the row failure must remain available to the caller");
        };
        assert_eq!(failures.rows().len(), 1);
        assert!(failures.to_string().contains("row failed"));

        let saved: Result<(), AppError> = Ok(());
        assert_eq!(
            state_flush_terminal_message(&saved, budget, Path::new(".")),
            "Cancellation cleanup: state flushed."
        );

        let not_saved: Result<(), AppError> = Err(AppError::Validation("nothing written".into()));
        assert_eq!(
            state_flush_terminal_message(&not_saved, budget, Path::new(".")),
            cleanup_stage_terminal_message(&not_saved, "state flushed.", "state flush failed")
        );
    }

    #[test]
    fn recorded_row_failure_reports_an_unconfirmed_cleanup_flush() {
        let project_dir = Path::new("infra/team project");
        let id = carina_core::resource::ResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "target",
            None,
        );
        let result = crate::error::StateRecordingFailures::finish(
            vec![crate::error::StateRowFailure::new(
                id.clone(),
                crate::error::StateRowFallback::CreateOutcomeUnknown {
                    address: Box::new(id),
                    identifier: Some("id-1".into()),
                },
                AppError::Validation("row failed".into()),
            )],
            vec![AppError::Backend(
                carina_state::BackendError::UnconfirmedStateSave {
                    error: Box::new(carina_state::BackendError::Io("unconfirmed save".into())),
                },
            )],
            project_dir,
        );
        let budget = CleanupBudget::TWO_SECOND;
        let message = state_flush_terminal_message(&result, budget, project_dir);
        assert!(
            message.starts_with(&format!(
                "{}\n",
                state_flush_timeout_message(budget, project_dir)
            )),
            "{message}"
        );
        for expected in [
            "created identifier: id-1",
            "use this identifier for import",
            "row failed",
        ] {
            assert_eq!(message.matches(expected).count(), 1, "{message}");
        }
    }

    #[test]
    fn unconfirmed_cleanup_flush_without_row_failure_preserves_timeout_hint() {
        let result: Result<(), AppError> = Err(AppError::Backend(
            carina_state::BackendError::UnconfirmedStateSave {
                error: Box::new(carina_state::BackendError::Io("unconfirmed save".into())),
            },
        ));
        let budget = CleanupBudget::TWO_SECOND;
        let project_dir = Path::new("infra/team project");
        assert_eq!(
            state_flush_terminal_message(&result, budget, project_dir),
            state_flush_timeout_message(budget, project_dir)
        );
    }

    #[test]
    fn cleanup_backend_deadline_prints_unconfirmed_save_hint_but_denial_stays_failed() {
        const CHILD: &str = "CARINA_ROUND12_CLEANUP_SAVE_ERROR";
        let Ok(scenario) = std::env::var(CHILD) else {
            for scenario in [
                "deadline",
                "transport_deadline",
                "s3_timeout",
                "denied",
                "aggregate_deadline",
                "aggregate_denied",
            ] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "commands::shared::finalize::tests::cleanup_backend_deadline_prints_unconfirmed_save_hint_but_denial_stays_failed", "--nocapture"])
                    .env(CHILD, scenario)
                    .output().unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    output.status.success(),
                    "{scenario}: {stderr}\n{}",
                    String::from_utf8_lossy(&output.stdout)
                );
                assert!(
                    stderr.contains("Cancellation cleanup: state lock released."),
                    "{stderr}"
                );
                if scenario.ends_with("denied") {
                    if scenario == "denied" {
                        assert!(stderr.contains("Cancellation cleanup: state flush failed: GitHub token needs Contents write"), "{stderr}");
                    } else {
                        assert!(
                            stderr.contains("Cancellation cleanup: state flush failed:"),
                            "{stderr}"
                        );
                        assert!(
                            stderr.contains("GitHub token needs Contents write"),
                            "{stderr}"
                        );
                        assert!(stderr.contains("row failed"), "{stderr}");
                    }
                    assert!(
                        !stderr.contains("state save could not be confirmed"),
                        "{stderr}"
                    );
                } else {
                    let flush = if scenario == "s3_timeout" {
                        "1 second"
                    } else {
                        "5 seconds"
                    };
                    assert!(stderr.contains(&format!("Cancellation cleanup: the state save could not be confirmed within {flush}; continuing to state lock release. Run `carina state refresh 'infra/team project'` to reconcile state with the provider.")), "{scenario}: {stderr}");
                    assert!(!stderr.contains("state flush failed"), "{stderr}");
                    if scenario == "aggregate_deadline" {
                        assert_eq!(stderr.matches("row failed").count(), 1, "{stderr}");
                    } else {
                        assert!(!stderr.contains("row failed"), "{scenario}: {stderr}");
                    }
                }
            }
            return;
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                let error: carina_state::BackendError = match scenario.as_str() {
                    "deadline" | "aggregate_deadline" => {
                        carina_state::BackendError::UnconfirmedStateSave {
                            error: Box::new(carina_state::GitHubError::MutationDeadline.into()),
                        }
                    }
                    "transport_deadline" => carina_state::BackendError::UnconfirmedStateSave {
                        error: Box::new(
                            carina_state::GitHubError::MutationTransportDeadline {
                                error: "offline timeout after dispatch".into(),
                            }
                            .into(),
                        ),
                    },
                    "s3_timeout" => carina_state::BackendError::UnconfirmedStateSave {
                        error: Box::new(carina_state::BackendError::Io(
                            "offline S3 state PUT timeout".into(),
                        )),
                    },
                    "denied" | "aggregate_denied" => {
                        carina_state::GitHubError::ContentsWriteDenied {
                            target: "owner/repo".into(),
                        }
                        .into()
                    }
                    _ => panic!("unknown cleanup scenario"),
                };
                let latency = if scenario == "s3_timeout" {
                    Duration::from_millis(100)
                } else {
                    Duration::from_millis(1500)
                };
                let mut backend = LatencyBackend::with_latencies(latency, Duration::ZERO);
                backend.cleanup_budget = if scenario == "s3_timeout" {
                    CleanupBudget::TWO_SECOND
                } else {
                    CleanupBudget::new(Duration::from_secs(5), Duration::from_secs(8))
                };
                *backend.save_error.lock().unwrap() = Some(error);
                let backend = Arc::new(backend);
                let (trigger, shutdown) = shutdown_channel();
                let published = PublishedBackend::for_test(backend.clone(), &shutdown);
                let lock = StateLock::held(carina_state::HeldLock::for_test("apply"));
                let mut state = StateFile::new();
                trigger.prioritize_cleanup();
                let start = tokio::time::Instant::now();
                let context = FinalizationContext::new(&published, Path::new("infra/team project"));
                let aggregate = scenario.starts_with("aggregate_");
                let save_backend = Arc::clone(&backend);
                let save_lock = lock.as_ref();
                let result = finalize_after_execute(
                    context,
                    |mode| async move {
                        let result = crate::commands::apply::save_state_after_execute(
                            save_backend.as_ref(),
                            save_lock,
                            &mut state,
                            mode,
                        )
                        .await
                        .map(|_| ());
                        if aggregate && let Err(error) = result {
                            return crate::error::StateRecordingFailures::finish(
                                vec![crate::error::StateRowFailure::new(
                                    carina_core::resource::ResourceId::with_provider_identity(
                                        "mock",
                                        "test.resource",
                                        "target",
                                        None,
                                    ),
                                    crate::error::StateRowFallback::NoRow,
                                    AppError::Validation("row failed".into()),
                                )],
                                vec![error],
                                Path::new("infra/team project"),
                            );
                        }
                        result
                    },
                    true,
                )
                .await;
                assert!(matches!(result, Err(AppError::Interrupted)));
                assert_eq!(
                    start.elapsed(),
                    latency * 3,
                    "the backend error must precede the CLI cutoff"
                );
                assert!(!backend.state_written.load(Ordering::SeqCst));
                assert_eq!(
                    backend.operations.lock().unwrap().last(),
                    Some(&"cleanup state PUT")
                );
                release_lock_after_execute(context, held(&lock))
                    .await
                    .unwrap();
                assert!(!backend.lock_held.load(Ordering::SeqCst));
            });
    }

    #[tokio::test(start_paused = true)]
    async fn slow_bounded_cleanup_operations_finish_inside_the_hard_deadline() {
        let backend = Arc::new(LatencyBackend::new(Duration::from_millis(250)));
        let lock = StateLock::held(carina_state::HeldLock::for_test("apply"));
        let mut state = StateFile::new();
        let (trigger, shutdown) = shutdown_channel();
        let published = PublishedBackend::for_test(backend.clone(), &shutdown);
        trigger.prioritize_cleanup();

        tokio::time::timeout(CLEANUP_DEADLINE, async {
            let result = finalize_after_execute(
                FinalizationContext::new(&published, Path::new(".")),
                |mode| {
                    crate::commands::apply::save_state_after_execute(
                        backend.as_ref(),
                        lock.as_ref(),
                        &mut state,
                        mode,
                    )
                },
                true,
            )
            .await;
            assert!(matches!(result, Err(AppError::Interrupted)));
            release_lock_after_execute(
                FinalizationContext::new(&published, Path::new(".")),
                held(&lock),
            )
            .await
            .unwrap();
        })
        .await
        .expect("five slow-but-bounded cleanup operations must fit inside the 2s deadline");

        assert!(backend.state_written.load(Ordering::SeqCst));
        assert!(!backend.lock_held.load(Ordering::SeqCst));
        assert_eq!(
            *backend.operations.lock().unwrap(),
            [
                "cleanup lock GET",
                "cleanup lock renewal PUT",
                "cleanup state PUT",
                "cleanup release GET",
                "cleanup release DELETE",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn slow_state_flush_cannot_starve_cleanup_lock_release() {
        let backend = Arc::new(LatencyBackend::with_latencies(
            Duration::from_secs(5),
            Duration::from_millis(250),
        ));
        let lock = StateLock::held(carina_state::HeldLock::for_test("destroy"));
        let mut state = StateFile::new();
        let (trigger, shutdown) = shutdown_channel();
        let published = PublishedBackend::for_test(backend.clone(), &shutdown);
        trigger.prioritize_cleanup();

        tokio::time::timeout(CLEANUP_DEADLINE, async {
            let result = finalize_after_execute(
                FinalizationContext::new(&published, Path::new(".")),
                |mode| {
                    crate::commands::apply::save_state_after_execute(
                        backend.as_ref(),
                        lock.as_ref(),
                        &mut state,
                        mode,
                    )
                },
                true,
            )
            .await;
            assert!(matches!(result, Err(AppError::Interrupted)));
            release_lock_after_execute(
                FinalizationContext::new(&published, Path::new(".")),
                held(&lock),
            )
            .await
            .unwrap();
        })
        .await
        .expect("state flush must yield the reserved lock-release slice");

        assert!(!backend.state_written.load(Ordering::SeqCst));
        assert!(!backend.lock_held.load(Ordering::SeqCst));
        assert_eq!(
            *backend.operations.lock().unwrap(),
            [
                "cleanup lock GET",
                "cleanup release GET",
                "cleanup release DELETE",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn finalizer_uses_backend_provided_state_flush_budget() {
        for before_finalize in [
            Duration::ZERO,
            Duration::from_millis(350),
            Duration::from_millis(600),
        ] {
            let mut backend = LatencyBackend::new(Duration::from_secs(5));
            backend.cleanup_budget =
                CleanupBudget::new(Duration::from_millis(400), Duration::from_secs(2));
            let backend = Arc::new(backend);
            let lock = StateLock::held(carina_state::HeldLock::for_test("apply"));
            let mut state = StateFile::new();
            let (trigger, shutdown) = shutdown_channel();
            let published = PublishedBackend::for_test(backend.clone(), &shutdown);
            trigger.prioritize_cleanup();
            tokio::time::advance(before_finalize).await;

            let start = tokio::time::Instant::now();
            let result = finalize_after_execute(
                FinalizationContext::new(&published, Path::new(".")),
                |mode| {
                    crate::commands::apply::save_state_after_execute(
                        backend.as_ref(),
                        lock.as_ref(),
                        &mut state,
                        mode,
                    )
                },
                true,
            )
            .await;

            assert!(matches!(result, Err(AppError::Interrupted)));
            assert_eq!(
                start.elapsed(),
                backend
                    .cleanup_budget
                    .state_flush()
                    .saturating_sub(before_finalize)
            );
            assert!(!backend.state_written.load(Ordering::SeqCst));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn github_sized_flush_window_preserves_the_lock_release_slice() {
        for (state_latency, saved, elapsed) in [
            (
                Duration::from_millis(1500),
                true,
                Duration::from_millis(6500),
            ),
            (Duration::from_secs(10), false, Duration::from_secs(7)),
        ] {
            let mut backend = LatencyBackend::with_latencies(state_latency, Duration::from_secs(1));
            backend.cleanup_budget =
                CleanupBudget::new(Duration::from_secs(5), Duration::from_secs(8));
            let backend = Arc::new(backend);
            let (trigger, shutdown) = shutdown_channel();
            let published = PublishedBackend::for_test(backend.clone(), &shutdown);
            let lock = StateLock::held(carina_state::HeldLock::for_test("apply"));
            let mut state = StateFile::new();
            trigger.prioritize_cleanup();
            let start = tokio::time::Instant::now();
            let result = finalize_after_execute(
                FinalizationContext::new(&published, Path::new(".")),
                |mode| {
                    crate::commands::apply::save_state_after_execute(
                        backend.as_ref(),
                        lock.as_ref(),
                        &mut state,
                        mode,
                    )
                },
                true,
            )
            .await;
            assert!(matches!(result, Err(AppError::Interrupted)));
            release_lock_after_execute(
                FinalizationContext::new(&published, Path::new(".")),
                held(&lock),
            )
            .await
            .unwrap();
            assert_eq!(start.elapsed(), elapsed);
            assert!(start.elapsed() < published.cleanup_budget().total());
            assert_eq!(backend.state_written.load(Ordering::SeqCst), saved);
            assert!(!backend.lock_held.load(Ordering::SeqCst));
        }
    }

    struct LatencyBackend {
        cleanup_budget: carina_core::shutdown::CleanupBudget,
        state_operation_latency: Duration,
        release_operation_latency: Duration,
        operations: Arc<Mutex<Vec<&'static str>>>,
        state_written: AtomicBool,
        lock_held: AtomicBool,
        save_error: Mutex<Option<carina_state::BackendError>>,
    }

    impl LatencyBackend {
        fn new(operation_latency: Duration) -> Self {
            Self::with_latencies(operation_latency, operation_latency)
        }

        fn with_latencies(
            state_operation_latency: Duration,
            release_operation_latency: Duration,
        ) -> Self {
            Self {
                cleanup_budget: carina_core::shutdown::CleanupBudget::TWO_SECOND,
                state_operation_latency,
                release_operation_latency,
                operations: Arc::new(Mutex::new(Vec::new())),
                state_written: AtomicBool::new(false),
                lock_held: AtomicBool::new(true),
                save_error: Mutex::new(None),
            }
        }

        async fn operation(&self, name: &'static str, latency: Duration) {
            self.operations.lock().unwrap().push(name);
            tokio::time::sleep(latency).await;
        }
    }

    #[async_trait::async_trait]
    impl StateBackend for LatencyBackend {
        fn cleanup_budget(&self) -> carina_core::shutdown::CleanupBudget {
            self.cleanup_budget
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
            panic!("normal state write must not serve cancellation cleanup")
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
            panic!("normal lock release must not serve cancellation cleanup")
        }

        async fn renew_lock(
            &self,
            _lock: &carina_state::HeldLock,
        ) -> BackendResult<carina_state::HeldLock> {
            panic!("normal lock renewal must not serve cancellation cleanup")
        }

        async fn write_state_locked(
            &self,
            _state: &StateFile,
            _lock: &carina_state::HeldLock,
        ) -> BackendResult<carina_state::StateWritten> {
            panic!("normal locked write must not serve cancellation cleanup")
        }

        async fn write_state_locked_for_cleanup(
            &self,
            _state: &StateFile,
            lock: &carina_state::HeldLock,
            _permit: &carina_state::CleanupPermit<'_>,
        ) -> BackendResult<carina_state::StateWritten> {
            self.operation("cleanup lock GET", self.state_operation_latency)
                .await;
            self.operation("cleanup lock renewal PUT", self.state_operation_latency)
                .await;
            self.operation("cleanup state PUT", self.state_operation_latency)
                .await;
            if let Some(error) = self.save_error.lock().unwrap().take() {
                return Err(error);
            }
            self.state_written.store(true, Ordering::SeqCst);
            assert!(self.lock_held.load(Ordering::SeqCst));
            let _ = lock;
            Ok(carina_state::StateWritten)
        }

        async fn release_lock_for_cleanup(
            &self,
            _lock: &carina_state::HeldLock,
            _permit: &carina_state::CleanupPermit<'_>,
        ) -> BackendResult<()> {
            self.operation("cleanup release GET", self.release_operation_latency)
                .await;
            self.operation("cleanup release DELETE", self.release_operation_latency)
                .await;
            self.lock_held.store(false, Ordering::SeqCst);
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
}
