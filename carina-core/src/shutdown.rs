//! Command-scoped, multi-phase shutdown supervision.
//!
//! Command code receives only [`ShutdownToken`]. It cannot mint the write
//! capability used by the signal supervisor:
//!
//! ```compile_fail
//! let _ = carina_core::shutdown::shutdown_channel();
//! ```

use std::future::Future;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

// The default fits GitHub Actions' 2.5s SIGTERM-to-SIGKILL window.
// Backends can publish longer limits; an external SIGKILL still cuts them off.
pub const CLEANUP_DEADLINE: Duration = CleanupBudget::TWO_SECOND.total();

/// Backend cleanup limits, counted from cleanup priority (the second signal).
///
/// The flush cutoff is measured from cleanup priority, leaving time for lock
/// release. Backend-internal I/O timeouts are separate from these limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CleanupBudget {
    state_flush: Duration,
    total: Duration,
    reason: Option<CleanupWaitReason>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CleanupWaitReason {
    GitHubCommits,
}

impl CleanupBudget {
    pub const TWO_SECOND: Self = Self::new(Duration::from_secs(1), Duration::from_secs(2));

    /// Require a nonzero flush window and reserve time for lock release.
    pub const fn new(state_flush: Duration, total: Duration) -> Self {
        assert!(!state_flush.is_zero() && state_flush.as_nanos() < total.as_nanos());
        Self {
            state_flush,
            total,
            reason: None,
        }
    }

    pub const fn with_reason(mut self, reason: CleanupWaitReason) -> Self {
        self.reason = Some(reason);
        self
    }

    pub const fn state_flush(self) -> Duration {
        self.state_flush
    }

    pub const fn total(self) -> Duration {
        self.total
    }
}

#[derive(Debug, Default)]
struct PublishedCleanupBudget {
    budget: OnceLock<CleanupBudget>,
    published: CancellationToken,
}

impl PublishedCleanupBudget {
    fn current(&self) -> CleanupBudget {
        self.budget
            .get()
            .copied()
            .unwrap_or(CleanupBudget::TWO_SECOND)
    }
}

/// The command-visible shutdown phase.
///
/// Synchronous state inspection returns this enum so a caller must account for
/// cleanup priority rather than independently sampling unrelated booleans.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShutdownPhase {
    Running,
    Graceful,
    CleanupPriority,
}

/// Outcome of a wait that cleanup priority is allowed to abandon.
#[derive(Debug)]
pub enum CleanupInterrupted<T> {
    /// The awaited work finished before cleanup priority was requested.
    Completed(T),
    /// Cleanup priority fired; the work was abandoned mid-flight.
    Abandoned,
}

/// A non-cleanup shutdown phase captured when a cleanup-aware wait is issued.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoopShutdownPhase {
    Running,
    Graceful,
}

/// Couples each cleanup-aware blocking wait to the phase observation that issued it.
#[derive(Debug)]
pub struct CleanupAwareLoop<'a> {
    shutdown: &'a ShutdownToken,
}

/// Whether the latest phase observation permits a cleanup-aware blocking wait.
#[derive(Debug)]
pub enum LoopStep<'a> {
    /// Continue with the only handle that can perform a cleanup-aware wait.
    Continue(CleanupWait<'a>),
    /// Cleanup priority is active, so the loop must be abandoned.
    Abandon,
}

/// A handle issued after observing the shutdown phase for a cleanup-aware wait.
#[derive(Debug)]
pub struct CleanupWait<'a> {
    shutdown: &'a ShutdownToken,
    phase: LoopShutdownPhase,
}

/// A shutdown event understood by the command supervisor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShutdownSignal {
    Interrupt,
    Terminate,
}

/// Source of command shutdown events.
pub trait ShutdownEvents: Send + 'static {
    fn recv(&mut self) -> impl Future<Output = Option<ShutdownSignal>> + Send;
}

/// Process-exit capability held by the supervisor, never by the command.
pub trait ExitProcess: Send + Sync + 'static {
    /// Write the final diagnostic to `messages` inside the same exit claim as process exit.
    fn exit(&self, code: i32, message: &str, messages: &mut dyn Write);
}

/// Result of supervising a command.
pub enum Supervised<T> {
    Completed(T),
    ExitRequested(ShutdownExitReason),
}

/// The event that made the shutdown supervisor request process exit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShutdownExitReason {
    NoCleanupInProgress,
    CleanupCompleted,
    ThirdSignal,
    DeadlineExpired,
}

/// An outstanding obligation to finish state or external-resource cleanup.
///
/// Only [`ShutdownToken::enter_cleanup_section`] can mint this value. Keep it
/// alive from before the first write or lock acquisition through final release.
#[derive(Debug)]
pub struct CleanupSection {
    state: Arc<Mutex<CleanupSections>>,
}

#[derive(Debug, Default)]
struct CleanupSections {
    active: usize,
    exit_decided: bool,
}

/// No supervisor registry can accept a new cleanup obligation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("cleanup requires supervision before an exit decision")]
pub struct CleanupRefused;

impl Drop for CleanupSection {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active -= 1;
    }
}

/// Read-only shutdown state passed through command and executor APIs.
///
/// A token always carries graceful cancellation, cleanup priority, and its
/// start time. A command cannot construct a token missing an escalation
/// phase and cannot advance any phase itself.
#[derive(Clone, Debug)]
pub struct ShutdownToken {
    graceful: CancellationToken,
    cleanup_priority: CancellationToken,
    cleanup_started: Arc<OnceLock<tokio::time::Instant>>,
    cleanup_budget: Arc<PublishedCleanupBudget>,
    cleanup_sections: Option<Arc<Mutex<CleanupSections>>>,
    #[cfg(any(test, feature = "test-shutdown"))]
    test_channel_identity: Arc<()>,
}

/// Write capability for an operation-local graceful-shutdown child.
///
/// Requesting this trigger does not advance the command supervisor or its
/// parent token. It only asks work using the derived token to stop dispatching
/// new operations and drain work already in flight.
#[derive(Clone, Debug)]
pub struct GracefulShutdownTrigger {
    graceful: CancellationToken,
}

/// Private write capability owned only by [`supervise_shutdown_events`].
#[derive(Clone, Debug)]
struct ShutdownTrigger {
    graceful: CancellationToken,
    cleanup_priority: CancellationToken,
    cleanup_started: Arc<OnceLock<tokio::time::Instant>>,
    cleanup_budget: Arc<PublishedCleanupBudget>,
    cleanup_sections: Arc<Mutex<CleanupSections>>,
}

fn shutdown_channel() -> (ShutdownTrigger, ShutdownToken) {
    let graceful = CancellationToken::new();
    let cleanup_priority = CancellationToken::new();
    let cleanup_started = Arc::new(OnceLock::new());
    let cleanup_budget = Arc::new(PublishedCleanupBudget::default());
    let cleanup_sections = Arc::new(Mutex::new(CleanupSections::default()));
    (
        ShutdownTrigger {
            graceful: graceful.clone(),
            cleanup_priority: cleanup_priority.clone(),
            cleanup_started: Arc::clone(&cleanup_started),
            cleanup_budget: Arc::clone(&cleanup_budget),
            cleanup_sections: Arc::clone(&cleanup_sections),
        },
        ShutdownToken {
            graceful,
            cleanup_priority,
            cleanup_started,
            cleanup_budget,
            cleanup_sections: Some(cleanup_sections),
            #[cfg(any(test, feature = "test-shutdown"))]
            test_channel_identity: Arc::new(()),
        },
    )
}

impl ShutdownTrigger {
    fn decide_exit_without_cleanup(&self) -> bool {
        let mut sections = self
            .cleanup_sections
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if sections.active == 0 {
            sections.exit_decided = true;
            true
        } else {
            false
        }
    }

    fn exit<X: ExitProcess, T>(
        &self,
        exit: &X,
        reason: ShutdownExitReason,
        message: &str,
        messages: &mut dyn Write,
    ) -> Supervised<T> {
        self.cleanup_sections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .exit_decided = true;
        exit.exit(130, message, messages);
        Supervised::ExitRequested(reason)
    }

    fn request_graceful_shutdown(&self) {
        self.graceful.cancel();
    }

    fn prioritize_cleanup(&self) {
        self.cleanup_started.get_or_init(tokio::time::Instant::now);
        // Cleanup priority is a strict escalation of graceful shutdown. Firing
        // both makes "priority without cancellation" unrepresentable.
        self.graceful.cancel();
        self.cleanup_priority.cancel();
    }
}

impl ShutdownToken {
    /// Construct an uncancellable token without command supervision.
    ///
    /// This is useful to callers that need to invoke a cancellable API outside
    /// command supervision. This token and its children cannot enter cleanup
    /// sections and cannot authorize supervised writes.
    pub fn running() -> Self {
        Self {
            graceful: CancellationToken::new(),
            cleanup_priority: CancellationToken::new(),
            cleanup_started: Arc::new(OnceLock::new()),
            cleanup_budget: Arc::new(PublishedCleanupBudget::default()),
            cleanup_sections: None,
            #[cfg(any(test, feature = "test-shutdown"))]
            test_channel_identity: Arc::new(()),
        }
    }

    /// Hold cleanup responsibility until the returned section is dropped.
    ///
    /// Registration and the supervisor's no-cleanup exit decision use the same
    /// mutex, so a section cannot start after exit has been decided.
    /// Unsupervised tokens, including [`Self::running`], refuse registration.
    pub fn enter_cleanup_section(&self) -> Result<CleanupSection, CleanupRefused> {
        let registry = self.cleanup_sections.as_ref().ok_or(CleanupRefused)?;
        let mut sections = registry.lock().unwrap_or_else(PoisonError::into_inner);
        if sections.exit_decided {
            return Err(CleanupRefused);
        }
        sections.active += 1;
        Ok(CleanupSection {
            state: Arc::clone(registry),
        })
    }

    /// Derive a token that observes this command's shutdown phases and also
    /// has one operation-local graceful-shutdown trigger.
    pub fn with_graceful_shutdown_trigger(&self) -> (GracefulShutdownTrigger, Self) {
        let graceful = self.graceful.child_token();
        (
            GracefulShutdownTrigger {
                graceful: graceful.clone(),
            },
            Self {
                graceful,
                cleanup_priority: self.cleanup_priority.clone(),
                cleanup_started: Arc::clone(&self.cleanup_started),
                cleanup_budget: Arc::clone(&self.cleanup_budget),
                cleanup_sections: self.cleanup_sections.clone(),
                #[cfg(any(test, feature = "test-shutdown"))]
                test_channel_identity: Arc::clone(&self.test_channel_identity),
            },
        )
    }

    /// Inspect the current shutdown phase as one exhaustive state.
    pub fn phase(&self) -> ShutdownPhase {
        if self.cleanup_priority.is_cancelled() {
            ShutdownPhase::CleanupPriority
        } else if self.graceful.is_cancelled() {
            ShutdownPhase::Graceful
        } else {
            ShutdownPhase::Running
        }
    }

    /// Create a handle that observes shutdown before issuing cleanup-aware waits.
    pub fn cleanup_aware_loop(&self) -> CleanupAwareLoop<'_> {
        CleanupAwareLoop { shutdown: self }
    }

    /// Wait for graceful shutdown (or a later phase) to be requested.
    pub async fn cancelled(&self) {
        self.graceful.cancelled().await;
    }

    /// Publish this command's backend limits once, shared by all child tokens.
    /// Reopening the same kind of backend is harmless; changing limits is rejected.
    pub fn publish_cleanup_budget(&self, budget: CleanupBudget) -> Result<(), CleanupBudget> {
        match self.cleanup_budget.budget.set(budget) {
            Ok(()) => {
                self.cleanup_budget.published.cancel();
                Ok(())
            }
            Err(_) if self.cleanup_budget.current() == budget => Ok(()),
            Err(rejected) => Err(rejected),
        }
    }

    pub fn cleanup_budget(&self) -> CleanupBudget {
        self.cleanup_budget.current()
    }

    /// Absolute supervisor deadline, anchored to the start of cleanup priority.
    pub fn cleanup_deadline(&self) -> Option<tokio::time::Instant> {
        self.cleanup_started
            .get()
            .map(|started| *started + self.cleanup_budget().total())
    }

    /// Wait until this backend's flush budget must yield to lock release.
    /// A late finalizer receives only the time remaining since cleanup priority.
    pub async fn state_flush_budget_expired(&self, budget: CleanupBudget) {
        self.cleanup_priority.cancelled().await;
        let started = self.cleanup_started.get().expect("cleanup priority start");
        tokio::time::sleep_until(*started + budget.state_flush()).await;
    }
}

impl GracefulShutdownTrigger {
    /// Ask users of the derived token to stop new dispatch and drain in-flight work.
    pub fn request_graceful_shutdown(&self) {
        self.graceful.cancel();
    }
}

impl<'a> CleanupAwareLoop<'a> {
    /// Re-sample shutdown and issue one cleanup-aware wait handle when permitted.
    ///
    /// This may be called anywhere the loop handle is in scope, including before
    /// a long nested wait.
    pub fn step(&self) -> LoopStep<'a> {
        match self.shutdown.phase() {
            ShutdownPhase::Running => LoopStep::Continue(CleanupWait {
                shutdown: self.shutdown,
                phase: LoopShutdownPhase::Running,
            }),
            ShutdownPhase::Graceful => LoopStep::Continue(CleanupWait {
                shutdown: self.shutdown,
                phase: LoopShutdownPhase::Graceful,
            }),
            ShutdownPhase::CleanupPriority => LoopStep::Abandon,
        }
    }
}

impl CleanupWait<'_> {
    /// Return the non-cleanup phase observed when this wait handle was issued.
    pub fn phase(&self) -> LoopShutdownPhase {
        self.phase
    }

    /// Await `future`, abandoning it if cleanup priority is requested.
    pub async fn until_cleanup_priority<F: Future>(
        self,
        future: F,
    ) -> CleanupInterrupted<F::Output> {
        tokio::pin!(future);
        tokio::select! {
            biased;
            output = &mut future => CleanupInterrupted::Completed(output),
            _ = self.shutdown.cleanup_priority.cancelled() => CleanupInterrupted::Abandoned,
        }
    }
}

// Command output stays on its original task, including non-Send cleanup guards.
// Cleanup completion is acknowledged only after that task has dropped it.
#[derive(Clone, Default)]
struct CommandCompletion {
    finished: CancellationToken,
    discard_output: CancellationToken,
    output_discarded: CancellationToken,
}

/// Run a command while retaining sole ownership of shutdown escalation and
/// process exit.
///
/// The command can only complete or return cleanup to this function. No
/// signal-driven exit path exists outside this ownership boundary.
pub async fn supervise_shutdown_events<E, X, F, Fut, T>(
    command: F,
    events: E,
    exit: X,
) -> Supervised<T>
where
    E: ShutdownEvents,
    X: ExitProcess,
    F: FnOnce(ShutdownToken) -> Fut,
    Fut: Future<Output = T>,
{
    supervise_shutdown_events_using_writer(command, events, exit, std::io::stderr()).await
}

async fn supervise_shutdown_events_using_writer<E, X, F, Fut, T, W>(
    command: F,
    events: E,
    exit: X,
    messages: W,
) -> Supervised<T>
where
    W: Write + Send + 'static,
    E: ShutdownEvents,
    X: ExitProcess,
    F: FnOnce(ShutdownToken) -> Fut,
    Fut: Future<Output = T>,
{
    let (trigger, token) = shutdown_channel();
    let command = command(token);
    tokio::pin!(command);
    let completion = CommandCompletion::default();
    // JoinSet aborts the listener if supervision itself is dropped. Neither the
    // command nor its output needs to be Send or 'static.
    let mut supervisor = tokio::task::JoinSet::new();
    supervisor.spawn(supervise_signals(
        events,
        trigger,
        exit,
        completion.clone(),
        messages,
    ));
    let (output, outcome) = tokio::select! {
        biased;
        output = &mut command => {
            let mut output = Some(output);
            completion.finished.cancel();
            let outcome = tokio::select! {
                biased;
                _ = completion.discard_output.cancelled() => {
                    drop(output.take());
                    completion.output_discarded.cancel();
                    supervisor.join_next().await
                }
                outcome = supervisor.join_next() => outcome,
            };
            (output, outcome)
        }
        outcome = supervisor.join_next() => (None, outcome),
    };
    match outcome
        .expect("shutdown supervisor task")
        .expect("shutdown supervisor panicked")
    {
        Supervised::Completed(()) => {
            Supervised::Completed(output.expect("completed command output"))
        }
        Supervised::ExitRequested(reason) => Supervised::ExitRequested(reason),
    }
}

async fn supervise_signals<E: ShutdownEvents, X: ExitProcess, W: Write + Send>(
    mut events: E,
    trigger: ShutdownTrigger,
    exit: X,
    completion: CommandCompletion,
    mut messages: W,
) -> Supervised<()> {
    let command = completion.finished.cancelled();
    tokio::pin!(command);
    let first = tokio::select! {
        biased;
        _ = &mut command => return Supervised::Completed(()),
        signal = events.recv() => signal,
    };
    let Some(first) = first else {
        return finish_after_event_stream_ended(
            &completion,
            &mut events,
            &trigger,
            &exit,
            &mut messages,
        )
        .await;
    };
    if trigger.decide_exit_without_cleanup() {
        return trigger.exit(
            &exit,
            ShutdownExitReason::NoCleanupInProgress,
            "\nInterrupted; no cleanup in progress, exiting.",
            &mut messages,
        );
    }
    log_received_signal(&mut messages, first);
    write_shutdown_message(
        &mut messages,
        format_args!("Interrupted! Cleaning up before exit..."),
    );
    trigger.request_graceful_shutdown();

    let second = tokio::select! {
        biased;
        _ = &mut command => return Supervised::Completed(()),
        signal = events.recv() => signal,
    };
    let Some(second) = second else {
        return finish_after_event_stream_ended(
            &completion,
            &mut events,
            &trigger,
            &exit,
            &mut messages,
        )
        .await;
    };
    log_received_signal(&mut messages, second);
    write_shutdown_message(
        &mut messages,
        format_args!("Prioritizing state and lock cleanup; abandoning in-flight operations..."),
    );
    trigger.prioritize_cleanup();

    finish_cleanup_before_exit(
        &completion,
        &mut events,
        true,
        &trigger,
        &exit,
        &mut messages,
    )
    .await
}

async fn finish_after_event_stream_ended<E, X, W>(
    completion: &CommandCompletion,
    events: &mut E,
    trigger: &ShutdownTrigger,
    exit: &X,
    messages: &mut W,
) -> Supervised<()>
where
    E: ShutdownEvents,
    X: ExitProcess,
    W: Write + Send,
{
    write_shutdown_message(
        messages,
        format_args!("Shutdown event stream ended; prioritizing cleanup with a bounded deadline."),
    );
    trigger.prioritize_cleanup();
    finish_cleanup_before_exit(completion, events, false, trigger, exit, messages).await
}

async fn finish_cleanup_before_exit<E, X, W>(
    completion: &CommandCompletion,
    events: &mut E,
    mut events_open: bool,
    trigger: &ShutdownTrigger,
    exit: &X,
    messages: &mut W,
) -> Supervised<()>
where
    E: ShutdownEvents,
    X: ExitProcess,
    W: Write + Send,
{
    let started = trigger
        .cleanup_started
        .get()
        .expect("cleanup priority start");
    let mut budget = trigger.cleanup_budget.current();
    write_shutdown_message(messages, format_args!("{}", cleanup_wait_message(budget)));
    let cleanup_deadline = tokio::time::sleep_until(*started + budget.total());
    tokio::pin!(cleanup_deadline);
    let mut awaiting_publication = true;
    let mut awaiting_output = true;
    // Only makes the current-thread test
    // `completed_cleanup_wins_when_a_third_signal_is_already_pending` deterministic.
    // Production polls the command on the block_on thread.
    tokio::task::yield_now().await;

    loop {
        tokio::select! {
            biased;
            // Harvest completed cleanup before a simultaneously pending third
            // signal. The command task drops its output, so even a non-Send or
            // synchronously blocking destructor cannot block signal handling.
            _ = completion.output_discarded.cancelled() => {
                return trigger.exit(exit, ShutdownExitReason::CleanupCompleted, "Cancellation cleanup complete; exiting.", messages);
            }
            _ = completion.finished.cancelled(), if awaiting_output => {
                awaiting_output = false;
                completion.discard_output.cancel();
            }
            signal = events.recv(), if events_open => {
                if let Some(third) = signal {
                    log_received_signal(messages, third);
                    return trigger.exit(exit, ShutdownExitReason::ThirdSignal, "Force exit after third shutdown signal.", messages);
                }
                events_open = false;
            }
            _ = trigger.cleanup_budget.published.cancelled(), if awaiting_publication => {
                awaiting_publication = false;
                let latest = trigger.cleanup_budget.current();
                if latest != budget {
                    budget = latest;
                    cleanup_deadline.as_mut().reset(*started + budget.total());
                    write_shutdown_message(messages, format_args!("{}", cleanup_wait_message(budget)));
                }
            }
            _ = &mut cleanup_deadline => {
                // Publication can race the timer becoming ready on another thread.
                let latest = trigger.cleanup_budget.current();
                if latest != budget {
                    budget = latest;
                    cleanup_deadline.as_mut().reset(*started + budget.total());
                    continue;
                }
                let message = format!("Cleanup deadline expired after {}; exiting.", duration_for_log(budget.total()));
                return trigger.exit(exit, ShutdownExitReason::DeadlineExpired, &message, messages);
            }
        }
    }
}

fn log_received_signal(messages: &mut impl Write, signal: ShutdownSignal) {
    write_shutdown_message(
        messages,
        format_args!("\nReceived shutdown signal: {signal:?}."),
    );
}

fn write_shutdown_message(messages: &mut impl Write, message: std::fmt::Arguments<'_>) {
    let _ = writeln!(messages, "{message}");
}

fn cleanup_wait_message(budget: CleanupBudget) -> String {
    let reason = match budget.reason {
        Some(CleanupWaitReason::GitHubCommits) => {
            " (GitHub backend: each state or lock write is a separate commit)"
        }
        None => "",
    };
    format!(
        "Waiting up to {} for state and lock cleanup{reason}.",
        duration_for_log(budget.total())
    )
}

pub fn duration_for_log(duration: Duration) -> String {
    if duration.subsec_nanos() == 0 {
        let seconds = duration.as_secs();
        let unit = if seconds == 1 { "second" } else { "seconds" };
        format!("{seconds} {unit}")
    } else {
        format!("{} milliseconds", duration.as_millis())
    }
}

/// Shutdown write access compiled only for tests of command/executor behavior.
#[cfg(any(test, feature = "test-shutdown"))]
pub mod testing {
    use super::{CleanupSection, ShutdownToken, ShutdownTrigger};

    #[derive(Clone, Debug)]
    pub struct TestShutdownTrigger(ShutdownTrigger);

    pub fn shutdown_channel() -> (TestShutdownTrigger, ShutdownToken) {
        let (trigger, token) = super::shutdown_channel();
        (TestShutdownTrigger(trigger), token)
    }

    /// Mint a cleanup section for tests that do not run a supervisor.
    pub fn cleanup_section() -> CleanupSection {
        super::shutdown_channel()
            .1
            .enter_cleanup_section()
            .expect("test cleanup registry accepts registration")
    }

    /// Wait for cleanup-priority mode to be requested in shutdown tests.
    pub async fn cleanup_priority_requested(token: &ShutdownToken) {
        token.cleanup_priority.cancelled().await;
    }

    /// Return whether two test tokens observe the same shutdown channel.
    pub fn same_shutdown_channel(left: &ShutdownToken, right: &ShutdownToken) -> bool {
        std::sync::Arc::ptr_eq(&left.test_channel_identity, &right.test_channel_identity)
    }

    impl TestShutdownTrigger {
        pub fn request_graceful_shutdown(&self) {
            self.0.request_graceful_shutdown();
        }

        pub fn prioritize_cleanup(&self) {
            self.0.prioritize_cleanup();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::cleanup_priority_requested;
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn running_tokens_cannot_enter_cleanup_sections() {
        let token = ShutdownToken::running();
        assert!(matches!(token.enter_cleanup_section(), Err(CleanupRefused)));
        assert!(matches!(
            token.clone().enter_cleanup_section(),
            Err(CleanupRefused)
        ));
        let (_, child) = token.with_graceful_shutdown_trigger();
        assert!(matches!(child.enter_cleanup_section(), Err(CleanupRefused)));
    }

    #[test]
    fn cleanup_section_drop_recovers_poisoned_registry() {
        let (trigger, token) = shutdown_channel();
        let section = token.enter_cleanup_section().unwrap();
        let registry = Arc::clone(token.cleanup_sections.as_ref().unwrap());
        assert!(
            std::thread::spawn(move || {
                let _guard = registry.lock().unwrap_or_else(PoisonError::into_inner);
                panic!("poison the cleanup registry");
            })
            .join()
            .is_err()
        );

        let dropped = std::panic::catch_unwind(|| drop(section));
        assert!(
            dropped.is_ok(),
            "cleanup Drop must recover a poisoned mutex"
        );
        drop(token.enter_cleanup_section().unwrap());
        assert!(trigger.decide_exit_without_cleanup());
        let (exit, calls) = recording_exit();
        let outcome: Supervised<()> = trigger.exit(
            &exit,
            ShutdownExitReason::NoCleanupInProgress,
            "test exit",
            &mut std::io::sink(),
        );
        assert!(matches!(outcome, Supervised::ExitRequested(_)));
        assert_eq!(
            *calls.lock().unwrap_or_else(PoisonError::into_inner),
            vec![130]
        );
    }

    struct BrokenPipeMessages(Arc<std::sync::atomic::AtomicUsize>);

    impl Write for BrokenPipeMessages {
        fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn shutdown_broken_message_sink_still_exits_without_cleanup() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(ShutdownSignal::Terminate).unwrap();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (exit, calls) = recording_exit();
        let outcome = supervise_shutdown_events_using_writer(
            |_| std::future::pending::<()>(),
            ChannelEvents(rx),
            exit,
            BrokenPipeMessages(Arc::clone(&attempts)),
        )
        .await;
        assert!(matches!(
            outcome,
            Supervised::ExitRequested(ShutdownExitReason::NoCleanupInProgress)
        ));
        assert_eq!(*calls.lock().unwrap(), vec![130]);
        assert!(attempts.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test]
    async fn shutdown_broken_message_sink_keeps_cleanup_escalation() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..3 {
            tx.send(ShutdownSignal::Terminate).unwrap();
        }
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (exit, calls) = recording_exit();
        let outcome = supervise_shutdown_events_using_writer(
            |shutdown| {
                let section = shutdown.enter_cleanup_section().unwrap();
                async move {
                    let _section = section;
                    std::future::pending::<()>().await
                }
            },
            ChannelEvents(rx),
            exit,
            BrokenPipeMessages(Arc::clone(&attempts)),
        )
        .await;
        assert!(matches!(
            outcome,
            Supervised::ExitRequested(ShutdownExitReason::ThirdSignal)
        ));
        assert_eq!(*calls.lock().unwrap(), vec![130]);
        assert!(attempts.load(Ordering::SeqCst) >= 5);
    }

    struct ChannelEvents(tokio::sync::mpsc::UnboundedReceiver<ShutdownSignal>);

    impl ShutdownEvents for ChannelEvents {
        async fn recv(&mut self) -> Option<ShutdownSignal> {
            self.0.recv().await
        }
    }

    struct RecordingExit {
        calls: Arc<Mutex<Vec<i32>>>,
        release: Arc<AtomicBool>,
    }

    impl ExitProcess for RecordingExit {
        fn exit(&self, code: i32, message: &str, messages: &mut dyn Write) {
            let _ = writeln!(messages, "{message}");
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(code);
            self.release.store(true, Ordering::SeqCst);
        }
    }

    fn recording_exit() -> (RecordingExit, Arc<Mutex<Vec<i32>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            RecordingExit {
                calls: Arc::clone(&calls),
                release: Arc::new(AtomicBool::new(false)),
            },
            calls,
        )
    }

    #[tokio::test]
    async fn first_signal_without_cleanup_requests_immediate_exit() {
        for signal in [ShutdownSignal::Interrupt, ShutdownSignal::Terminate] {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let (exit, calls) = recording_exit();
            tx.send(signal).unwrap();
            let outcome = supervise_shutdown_events(
                |shutdown| async move { shutdown.cancelled().await },
                ChannelEvents(rx),
                exit,
            )
            .await;
            assert_eq!(
                *calls.lock().unwrap_or_else(PoisonError::into_inner),
                vec![130]
            );
            let Supervised::ExitRequested(reason) = outcome else {
                panic!("a command without cleanup must exit on its first signal");
            };
            assert_eq!(reason, ShutdownExitReason::NoCleanupInProgress);
        }
    }

    #[tokio::test]
    async fn first_signal_with_cleanup_section_preserves_graceful_completion() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (exit, calls) = recording_exit();
        tx.send(ShutdownSignal::Terminate).unwrap();
        let outcome = supervise_shutdown_events(
            |shutdown| {
                let (_, child) = shutdown.with_graceful_shutdown_trigger();
                let section = child.enter_cleanup_section().unwrap();
                async move {
                    shutdown.cancelled().await;
                    assert_eq!(shutdown.phase(), ShutdownPhase::Graceful);
                    drop(section);
                    42
                }
            },
            ChannelEvents(rx),
            exit,
        )
        .await;
        assert!(matches!(outcome, Supervised::Completed(42)));
        assert!(
            calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    #[tokio::test]
    async fn cleanup_section_is_refused_after_no_cleanup_exit_decision() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (exit, _) = recording_exit();
        let saved = Arc::new(Mutex::new(None));
        let saved_token = Arc::clone(&saved);
        tx.send(ShutdownSignal::Terminate).unwrap();
        supervise_shutdown_events(
            move |shutdown| {
                *saved_token.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(shutdown.clone());
                async move { shutdown.cancelled().await }
            },
            ChannelEvents(rx),
            exit,
        )
        .await;
        let token = saved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap();
        assert!(token.enter_cleanup_section().is_err());
        let (_, child) = token.with_graceful_shutdown_trigger();
        assert!(child.enter_cleanup_section().is_err());
    }

    #[tokio::test]
    async fn cleanup_completion_drops_command_output_before_exit() {
        struct ReturnedCleanup {
            _section: CleanupSection,
            cleaned: Arc<AtomicBool>,
            _local: std::rc::Rc<()>,
        }
        impl Drop for ReturnedCleanup {
            fn drop(&mut self) {
                self.cleaned.store(true, Ordering::SeqCst);
            }
        }
        struct ObserveExit {
            cleaned: Arc<AtomicBool>,
            observations: Arc<Mutex<Vec<(i32, bool)>>>,
        }
        impl ExitProcess for ObserveExit {
            fn exit(&self, code: i32, message: &str, messages: &mut dyn Write) {
                let _ = writeln!(messages, "{message}");
                self.observations
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((code, self.cleaned.load(Ordering::SeqCst)));
            }
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let cleaned = Arc::new(AtomicBool::new(false));
        let observations = Arc::new(Mutex::new(Vec::new()));
        let exit = ObserveExit {
            cleaned: cleaned.clone(),
            observations: observations.clone(),
        };
        tx.send(ShutdownSignal::Interrupt).unwrap();
        tx.send(ShutdownSignal::Terminate).unwrap();
        let outcome = supervise_shutdown_events(
            |shutdown| {
                let section = shutdown.enter_cleanup_section().unwrap();
                async move {
                    cleanup_priority_requested(&shutdown).await;
                    ReturnedCleanup {
                        _section: section,
                        cleaned,
                        _local: std::rc::Rc::new(()),
                    }
                }
            },
            ChannelEvents(rx),
            exit,
        )
        .await;
        assert!(matches!(
            outcome,
            Supervised::ExitRequested(ShutdownExitReason::CleanupCompleted)
        ));
        assert_eq!(
            *observations.lock().unwrap_or_else(PoisonError::into_inner),
            vec![(130, true)]
        );
    }

    #[tokio::test]
    async fn dropping_the_last_cleanup_section_restores_immediate_exit() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (exit, calls) = recording_exit();
        tx.send(ShutdownSignal::Terminate).unwrap();
        let outcome = supervise_shutdown_events(
            |shutdown| {
                let first = shutdown.enter_cleanup_section().unwrap();
                let (_, child) = shutdown.with_graceful_shutdown_trigger();
                let second = child.enter_cleanup_section().unwrap();
                drop(first);
                drop(second);
                async move { shutdown.cancelled().await }
            },
            ChannelEvents(rx),
            exit,
        )
        .await;
        assert!(matches!(
            outcome,
            Supervised::ExitRequested(ShutdownExitReason::NoCleanupInProgress)
        ));
        assert_eq!(
            *calls.lock().unwrap_or_else(PoisonError::into_inner),
            vec![130]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn synchronous_command_block_does_not_hide_shutdown_signal() {
        assert_synchronous_block_is_supervised(false, 1, ShutdownExitReason::NoCleanupInProgress)
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn synchronous_command_block_does_not_hide_cleanup_deadline() {
        assert_synchronous_block_is_supervised(true, 2, ShutdownExitReason::DeadlineExpired).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn synchronous_command_block_does_not_hide_third_signal() {
        assert_synchronous_block_is_supervised(true, 3, ShutdownExitReason::ThirdSignal).await;
    }

    async fn assert_synchronous_block_is_supervised(
        holds_cleanup: bool,
        signal_count: usize,
        expected: ShutdownExitReason,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (exit, calls) = recording_exit();
        let release = Arc::clone(&exit.release);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let sender = std::thread::spawn(move || {
            // wall-clock-ok: hang guard for readiness from the deliberately blocked command on another thread.
            ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            for _ in 0..signal_count {
                tx.send(ShutdownSignal::Terminate).unwrap();
            }
            // Keep the stream open until the blocked command has returned.
            // wall-clock-ok: hang guard for command release by the exit fake on another thread.
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let outcome = supervise_shutdown_events(
            |shutdown| {
                let section = holds_cleanup.then(|| shutdown.enter_cleanup_section().unwrap());
                shutdown
                    .publish_cleanup_budget(CleanupBudget::new(
                        Duration::from_millis(50),
                        Duration::from_millis(100),
                    ))
                    .unwrap();
                async move {
                    let _section = section;
                    tokio::task::block_in_place(|| {
                        ready_tx.send(()).unwrap();
                        let deadline = std::time::Instant::now() + Duration::from_secs(3);
                        while !release.load(Ordering::SeqCst) {
                            // wall-clock-ok: hang guard for a deliberately synchronous command; exit must release it.
                            if std::time::Instant::now() >= deadline {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        ready_tx.send(()).unwrap();
                    });
                }
            },
            ChannelEvents(rx),
            exit,
        )
        .await;
        sender.join().unwrap();
        assert_eq!(
            *calls.lock().unwrap_or_else(PoisonError::into_inner),
            vec![130]
        );
        let Supervised::ExitRequested(reason) = outcome else {
            panic!("synchronous work must remain supervised");
        };
        assert_eq!(reason, expected);
    }

    #[test]
    fn per_backend_cleanup_limits_and_publication_are_validated() {
        let budget = CleanupBudget::new(Duration::from_secs(5), Duration::from_secs(8));
        assert_eq!(budget.state_flush(), Duration::from_secs(5));
        assert_eq!(budget.total(), Duration::from_secs(8));
        for (flush, total) in [(0, 2), (1, 0), (2, 2), (3, 2)] {
            assert!(
                std::panic::catch_unwind(|| CleanupBudget::new(
                    Duration::from_secs(flush),
                    Duration::from_secs(total)
                ))
                .is_err()
            );
        }
        let token = ShutdownToken::running();
        let (_, child) = token.with_graceful_shutdown_trigger();
        child.publish_cleanup_budget(budget).unwrap();
        // Resolving another handle cannot replace the command's published limits.
        assert!(
            token
                .publish_cleanup_budget(CleanupBudget::TWO_SECOND)
                .is_err()
        );
        assert_eq!(token.cleanup_budget(), budget);
    }

    #[test]
    fn cleanup_wait_messages_use_the_published_budget_and_typed_reason() {
        assert_eq!(
            cleanup_wait_message(CleanupBudget::TWO_SECOND),
            "Waiting up to 2 seconds for state and lock cleanup."
        );
        let github = CleanupBudget::new(Duration::from_secs(5), Duration::from_secs(8))
            .with_reason(CleanupWaitReason::GitHubCommits);
        assert_eq!(
            cleanup_wait_message(github),
            "Waiting up to 8 seconds for state and lock cleanup (GitHub backend: each state or lock write is a separate commit)."
        );
    }

    #[tokio::test(start_paused = true)]
    async fn supervisor_rechecks_budget_published_after_cleanup_priority() {
        struct NoEvents;
        impl ShutdownEvents for NoEvents {
            async fn recv(&mut self) -> Option<ShutdownSignal> {
                std::future::pending().await
            }
        }
        struct Exit;
        impl ExitProcess for Exit {
            fn exit(&self, code: i32, message: &str, messages: &mut dyn Write) {
                let _ = writeln!(messages, "{message}");
                assert_eq!(code, 130);
            }
        }
        let github = CleanupBudget::new(Duration::from_secs(5), Duration::from_secs(8));
        for (budget, publish_after) in [
            (CleanupBudget::TWO_SECOND, None),
            (github, Some(Duration::ZERO)),
            (github, Some(Duration::from_secs(1))),
            // A late publication must also shorten the default timer correctly.
            (
                CleanupBudget::new(Duration::from_millis(200), Duration::from_millis(500)),
                Some(Duration::from_millis(100)),
            ),
        ] {
            let (trigger, token) = shutdown_channel();
            if publish_after == Some(Duration::ZERO) {
                token.publish_cleanup_budget(budget).unwrap();
            }
            trigger.prioritize_cleanup();
            let started = tokio::time::Instant::now();
            let command = async move {
                if let Some(delay) = publish_after {
                    tokio::time::sleep(delay).await;
                    token.publish_cleanup_budget(budget).unwrap();
                }
                std::future::pending::<()>().await;
            };
            let mut publisher = tokio::task::JoinSet::new();
            publisher.spawn(command);
            let completion = CommandCompletion::default();
            let result = finish_cleanup_before_exit(
                &completion,
                &mut NoEvents,
                true,
                &trigger,
                &Exit,
                &mut std::io::stderr(),
            )
            .await;
            assert!(matches!(
                result,
                Supervised::ExitRequested(ShutdownExitReason::DeadlineExpired)
            ));
            assert_eq!(started.elapsed(), budget.total());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn backend_flush_cutoff_starts_only_at_cleanup_priority_and_survives_child_tokens() {
        let (trigger, token) = shutdown_channel();
        let (_, child) = token.with_graceful_shutdown_trigger();
        let budget = CleanupBudget::new(Duration::from_millis(400), Duration::from_secs(2));
        trigger.request_graceful_shutdown();
        tokio::select! {
            biased;
            _ = child.state_flush_budget_expired(budget) => panic!("graceful shutdown must allow draining"),
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }

        trigger.prioritize_cleanup();
        tokio::time::advance(Duration::from_millis(300)).await;
        trigger.prioritize_cleanup();
        let start = tokio::time::Instant::now();
        child.state_flush_budget_expired(budget).await;
        assert_eq!(start.elapsed(), Duration::from_millis(100));
    }

    #[test]
    fn cleanup_deadline_fits_the_github_actions_sigterm_window() {
        let github_actions_term_to_kill = Duration::from_millis(2_500);

        assert!(
            CLEANUP_DEADLINE < github_actions_term_to_kill,
            "cleanup must finish before GitHub Actions sends SIGKILL 2.5s after SIGTERM"
        );
        assert_eq!(duration_for_log(CLEANUP_DEADLINE), "2 seconds");
    }

    #[test]
    fn operation_local_trigger_cancels_only_the_derived_token() {
        let root = ShutdownToken::running();
        let (trigger, derived) = root.with_graceful_shutdown_trigger();

        trigger.request_graceful_shutdown();

        assert_eq!(derived.phase(), ShutdownPhase::Graceful);
        assert_eq!(root.phase(), ShutdownPhase::Running);
    }

    #[tokio::test]
    async fn cleanup_priority_always_implies_graceful_shutdown() {
        let (trigger, token) = shutdown_channel();

        assert_eq!(token.phase(), ShutdownPhase::Running);
        trigger.request_graceful_shutdown();
        assert_eq!(token.phase(), ShutdownPhase::Graceful);

        trigger.prioritize_cleanup();

        assert_eq!(token.phase(), ShutdownPhase::CleanupPriority);
        token.cancelled().await;
        cleanup_priority_requested(&token).await;
    }

    #[test]
    fn cleanup_aware_loop_step_exposes_only_non_cleanup_phases() {
        let (trigger, token) = shutdown_channel();
        let cleanup_loop = token.cleanup_aware_loop();

        let LoopStep::Continue(wait) = cleanup_loop.step() else {
            panic!("running loop must continue");
        };
        assert_eq!(wait.phase(), LoopShutdownPhase::Running);

        trigger.request_graceful_shutdown();
        let LoopStep::Continue(wait) = cleanup_loop.step() else {
            panic!("graceful loop must continue draining in-flight work");
        };
        assert_eq!(wait.phase(), LoopShutdownPhase::Graceful);

        trigger.prioritize_cleanup();
        assert!(matches!(cleanup_loop.step(), LoopStep::Abandon));
    }

    #[tokio::test]
    async fn cleanup_wait_has_named_completed_and_abandoned_outcomes() {
        let (trigger, token) = shutdown_channel();
        let cleanup_loop = token.cleanup_aware_loop();
        let LoopStep::Continue(wait) = cleanup_loop.step() else {
            panic!("running loop must continue");
        };
        assert!(matches!(
            wait.until_cleanup_priority(async { 42 }).await,
            CleanupInterrupted::Completed(42)
        ));

        let LoopStep::Continue(wait) = cleanup_loop.step() else {
            panic!("running loop must continue");
        };
        trigger.prioritize_cleanup();
        assert!(matches!(
            wait.until_cleanup_priority(std::future::pending::<()>())
                .await,
            CleanupInterrupted::Abandoned
        ));
    }
}
