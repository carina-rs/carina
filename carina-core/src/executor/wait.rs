//! Polling loop for `Effect::Wait`.
//!
//! The wait construct (carina#2825) is dispatched by carina-core's
//! executor — not by the provider — so providers (including WASM
//! plugins) need no contract change beyond the existing
//! [`Provider::read`] trait method.
//!
//! See `notes/specs/2026-05-09-wait-construct-design.md` §Executor logic.

#[cfg(test)]
use crate::provider::{Provider, ProviderError};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use tokio::time::Instant;

use crate::effect::Effect;
use crate::executor::scheduler::FailureView;
use crate::executor::{ExecutionEvent, ExecutionObserver, ProgressInfo};
use crate::provider::{
    AppliedIdentifier, CancelledCreateReport, CreateCallCancellationReceiver, HostError,
    HostPartialReadDiagnostic, HostProvider,
};
#[cfg(test)]
use crate::provider::{ReadOutcome, fixture_read_outcome_for_identifier};
use crate::resource::{Current, ResolvedResourceId, ResourceId, SnapshotState as State};
use crate::shutdown::{CleanupAwareLoop, CleanupInterrupted, LoopStep};
use crate::value::format_attribute_user_facing;
use crate::wait::predicate::WaitPredicate;
use crate::wait::{ManagedWaitTarget, WaitObservation};

pub(crate) type WaitIdentifierResolver<'a> =
    dyn Fn(&ResourceId) -> Option<AppliedIdentifier> + Send + Sync + 'a;
pub(crate) type SharedWaitIdentifiers = Arc<Mutex<HashMap<ResourceId, Option<AppliedIdentifier>>>>;

/// Proof that an [`ExecutionEvent::EffectStarted`] event was emitted through
/// the executor's registered in-flight start path.
///
/// The constructor is private to this module, where it is paired with the
/// in-flight registry update in [`InFlightStart::emit_started`].
pub struct StartMarker {
    _private: (),
}

impl StartMarker {
    fn new() -> Self {
        Self { _private: () }
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub(super) fn effect_started_for_test<S>(effect: &Effect<S>) -> ExecutionEvent<'_, S> {
    ExecutionEvent::EffectStarted {
        effect,
        start: StartMarker::new(),
    }
}

/// Borrowed, internally consistent view of one [`Effect::Wait`].
pub(super) struct WaitEffectRef<'a, S> {
    effect: &'a Effect<S>,
    id: &'a ResolvedResourceId,
    target: &'a ManagedWaitTarget,
    until: &'a WaitPredicate,
    timeout: Duration,
    interval: Duration,
}

impl<'a, S> WaitEffectRef<'a, S> {
    pub(super) fn from_effect(effect: &'a Effect<S>) -> Option<Self> {
        let Effect::Wait {
            id,
            target_id,
            until,
            timeout,
            interval,
            ..
        } = effect
        else {
            return None;
        };
        Some(Self {
            effect,
            id,
            target: target_id,
            until,
            timeout: *timeout,
            interval: *interval,
        })
    }

    pub(super) fn id(&self) -> &ResolvedResourceId {
        self.id
    }

    pub(super) fn target(&self) -> &ManagedWaitTarget {
        self.target
    }
}

pub(super) fn initial_wait_identifiers(
    managed_current: &HashMap<ResourceId, Current>,
) -> SharedWaitIdentifiers {
    let identifiers: HashMap<ResourceId, Option<AppliedIdentifier>> = managed_current
        .iter()
        .map(|(id, current)| {
            let identifier = match current {
                Current::Absent(_state) => None,
                Current::Present(present) => Some(present.identifier().clone()),
                Current::CreateInFlight(_pending) => None,
                Current::CreateOutcomeUnknown(_unknown) => None,
                Current::MissingIdentifier(_state) => None,
            };
            (id.clone(), identifier)
        })
        .collect();
    Arc::new(Mutex::new(identifiers))
}

pub(crate) fn resolve_wait_identifier(
    shared: &SharedWaitIdentifiers,
    target_id: &ResourceId,
) -> Option<AppliedIdentifier> {
    shared
        .lock()
        .expect("wait identifier map poisoned")
        .get(target_id)
        .cloned()
        .flatten()
}

/// Outcome of polling a Wait effect. The variants distinguish:
/// - `Satisfied`: the wait condition was met; carries the resource state.
/// - `Cancelled`: external cancel observed mid-poll; abort early without failure.
/// - `Abandoned`: cleanup priority interrupted the wait; abort without failure.
/// - `Unsatisfiable`: the wait can never be satisfied, such as when no
///   remaining mutator can change the target.
/// - `Timeout`: wait window elapsed without satisfying the condition.
/// - `NotFound`: provider reported the resource missing during polling.
/// - `ReadFailed`: provider read failed mid-poll.
#[derive(Debug)]
pub enum WaitOutcome {
    Satisfied {
        state: State,
    },
    Cancelled,
    Abandoned,
    Unsatisfiable(UnsatisfiableReason),
    Timeout {
        last_attrs: BTreeMap<String, crate::resource::SnapshotValue>,
        elapsed: Duration,
    },
    NotFound(HostError),
    ReadFailed(HostError),
    UnavailableSecret(crate::resource::UnavailableSecretError),
}

/// Why a wait condition cannot become true.
///
/// `DependencyFailed` is found before dispatch from failed explicit
/// dependencies. `NoMutatorRemaining` is found dynamically when only waits
/// remain in flight and no other effect can still dispatch.
#[derive(Debug)]
pub enum UnsatisfiableReason {
    DependencyFailed { binding: String },
    NoMutatorRemaining,
}

/// Returns the longer of 30s and five polling intervals to limit heartbeat
/// spam. In the loop, the triggering `now` sample is taken on the first poll
/// at or after this period has elapsed since the last emit.
pub(crate) fn default_heartbeat_cadence(interval: Duration) -> Duration {
    Duration::from_secs(30).max(interval * 5)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InFlightKind {
    Wait,
    NonWait,
}

/// Signal sent on the watch channel that controls an in-flight Wait future.
/// - `Continue`: initial sentinel, polling proceeds normally.
/// - `NoMutatorRemaining`: dispatching loop has no other effects that could
///   resolve the dependency; the Wait should abort as Unsatisfiable.
/// - `Cancelled`: external cancel observed; the Wait should abort and report
///   `WaitOutcome::Cancelled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitSignal {
    Continue,
    NoMutatorRemaining,
    Cancelled,
}

pub(super) fn unsatisfiable_reason_message(reason: &UnsatisfiableReason) -> String {
    match reason {
        UnsatisfiableReason::DependencyFailed { binding } => {
            format!("dependency '{binding}' failed")
        }
        UnsatisfiableReason::NoMutatorRemaining => "no mutator remaining".to_string(),
    }
}

pub(super) fn wait_failure(
    outcome: WaitOutcome,
    target_id: &ResourceId,
) -> super::EffectFailureKind {
    match outcome {
        WaitOutcome::Timeout {
            last_attrs,
            elapsed,
        } => {
            let observed = format_wait_last_attrs(&last_attrs);
            super::EffectFailureKind::message(format!(
                "wait on {} timed out after {:?} (last observed attributes: {})",
                target_id, elapsed, observed
            ))
        }
        WaitOutcome::UnavailableSecret(error) => super::EffectFailureKind::execution(error),
        WaitOutcome::NotFound(error) | WaitOutcome::ReadFailed(error) => {
            super::EffectFailureKind::provider(error)
        }
        WaitOutcome::Satisfied { .. }
        | WaitOutcome::Cancelled
        | WaitOutcome::Abandoned
        | WaitOutcome::Unsatisfiable(_) => unreachable!(
            "satisfied, cancelled, abandoned, and unsatisfiable waits are not failures"
        ),
    }
}

fn format_wait_last_attrs(last_attrs: &BTreeMap<String, crate::resource::SnapshotValue>) -> String {
    let mut keys: Vec<_> = last_attrs.keys().collect();
    keys.sort();
    if keys.is_empty() {
        return "no observed attributes".to_string();
    }
    keys.into_iter()
        .map(|key| format_attribute_user_facing(key, &last_attrs[key]))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Skip reason emitted on `EffectSkipped` when an effect is dropped or
/// aborted due to cancel observation. Consumers may match on this exact
/// string to render cancelled effects distinctly from cascade failures.
pub(super) const SKIP_REASON_CANCELLED: &str = "cancelled";

/// Signal all in-flight Wait effect cancellers, causing their polling to
/// abort early. Used when cancel observation needs to drain in-flight Wait
/// effects without waiting for their natural timeout.
///
/// `send` errors are intentionally ignored: a dropped receiver means the
/// Wait future has already completed and removed itself from
/// `wait_cancellers`, so signaling that channel is a no-op.
pub(super) fn signal_in_flight_waits(
    wait_cancellers: &BTreeMap<usize, tokio::sync::watch::Sender<WaitSignal>>,
) {
    for tx in wait_cancellers.values() {
        // Receiver dropped == Wait future completed; nothing to cancel.
        let _ = tx.send(WaitSignal::Cancelled);
    }
}

pub(super) fn cancel_waits_if_terminal(
    in_flight_kinds: &HashMap<usize, InFlightKind>,
    undispatched_count: usize,
    wait_cancellers: &BTreeMap<usize, tokio::sync::watch::Sender<WaitSignal>>,
) {
    let only_waits = !in_flight_kinds.is_empty()
        && in_flight_kinds
            .values()
            .all(|kind| matches!(kind, InFlightKind::Wait));
    if only_waits && undispatched_count == 0 {
        for cancel in wait_cancellers.values() {
            let _ = cancel.send(WaitSignal::NoMutatorRemaining);
        }
    }
}

/// Count effects that are not yet dispatched and not effectively
/// pre-skipped by a failed dependency. An effect whose direct dependency is
/// already visible through `view` will be skipped on its next dispatch attempt
/// without producing work; treating it as still "undispatched" for the
/// terminal-with-pending-waits check would keep waits polling forever when
/// their consumer downstream is blocked on a failing sibling. (carina#3544)
pub(super) fn count_effectively_undispatched<S>(
    actionable_indices: &[usize],
    dispatched: &HashSet<usize>,
    view: &FailureView<'_, S>,
) -> usize {
    actionable_indices
        .iter()
        .filter(|&&idx| !dispatched.contains(&idx))
        .filter(|&&idx| !view.is_effectively_pre_skipped(idx))
        .count()
}

/// Wait-aware in-flight future set with typestate-guarded terminal checks.
///
/// You cannot push while a [`TerminalCheck`] or [`NextReady`] is alive because
/// both hold a mutable borrow of this set. The only way to await the next
/// completed future is through `cancel_if_terminal().next_completed()`, so the
/// terminal wait cancellation check cannot be skipped.
#[allow(clippy::type_complexity)]
pub(super) struct WaitAwareInFlight<'fut, R, S> {
    inner: FuturesUnordered<Pin<Box<dyn Future<Output = (usize, R)> + 'fut>>>,
    kinds: HashMap<usize, InFlightKind>,
    cancellers: BTreeMap<usize, tokio::sync::watch::Sender<WaitSignal>>,
    interrupted: Arc<Mutex<InterruptedRegistry<S>>>,
}

struct InterruptedEffect<S> {
    idx: usize,
    effect: Effect<S>,
    progress: ProgressInfo,
}

struct InterruptedRegistry<S> {
    abandoning: bool,
    effects: Vec<InterruptedEffect<S>>,
    create_cancellations: HashMap<usize, CreateCallCancellationReceiver>,
    create_intents: HashMap<usize, ResourceId>,
    create_reports: Vec<CancelledCreateReport>,
    fail_safe_count: usize,
}

impl<S> Default for InterruptedRegistry<S> {
    fn default() -> Self {
        Self {
            abandoning: false,
            effects: Vec::new(),
            create_cancellations: HashMap::new(),
            create_intents: HashMap::new(),
            create_reports: Vec::new(),
            fail_safe_count: 0,
        }
    }
}

impl<S> InterruptedRegistry<S> {
    fn retain_create_cancellation_reports(
        &mut self,
        receivers: impl IntoIterator<Item = CreateCallCancellationReceiver>,
    ) {
        self.create_reports
            .extend(receivers.into_iter().flat_map(|receiver| receiver.drain()));
    }

    fn retain_create_cancellation_report(&mut self, idx: usize) {
        let receiver = self.create_cancellations.remove(&idx);
        let dispatched = receiver
            .as_ref()
            .is_some_and(CreateCallCancellationReceiver::provider_entered);
        let id = self.create_intents.remove(&idx);
        let previous_count = self.create_reports.len();
        self.retain_create_cancellation_reports(receiver);
        // Passing the barrier and registering a receiver do not enter the
        // provider. An unpolled dispatch is still known to be unsent.
        if !dispatched
            && self.create_reports.len() == previous_count
            && let Some(id) = id
        {
            self.create_reports
                .push(CancelledCreateReport::NotCreated(id));
        }
    }

    fn retain_all_create_cancellation_reports(&mut self) {
        let mut indices = self
            .create_cancellations
            .keys()
            .chain(self.create_intents.keys())
            .copied()
            .collect::<Vec<_>>();
        indices.sort_unstable();
        indices.dedup();
        for idx in indices {
            self.retain_create_cancellation_report(idx);
        }
    }
}

/// Creates the started-effect token at the same point an in-flight effect
/// emits its `EffectStarted` event.
pub(super) struct InFlightStart<S> {
    idx: usize,
    interrupted: Arc<Mutex<InterruptedRegistry<S>>>,
}

impl<S: Clone> InFlightStart<S> {
    pub(super) fn track_create_intent(&mut self, id: ResourceId) {
        self.interrupted
            .lock()
            .expect("interrupted effect registry poisoned")
            .create_intents
            .insert(self.idx, id);
    }
    pub(super) fn emit_started<'a>(
        self,
        observer: &'a dyn ExecutionObserver<S>,
        effect: &Effect<S>,
        progress: ProgressInfo,
    ) -> StartedEffect<'a, S> {
        observer.on_event(&ExecutionEvent::EffectStarted {
            effect,
            start: StartMarker::new(),
        });
        StartedEffect {
            idx: self.idx,
            progress,
            interrupted: self.interrupted,
            observer,
            effect: Some(effect.clone()),
            terminal_emitted: false,
        }
    }
}

/// Linear proof that an effect emitted `EffectStarted` and still owes exactly
/// one terminal event.
pub(super) struct StartedEffect<'a, S> {
    idx: usize,
    progress: ProgressInfo,
    interrupted: Arc<Mutex<InterruptedRegistry<S>>>,
    observer: &'a dyn ExecutionObserver<S>,
    effect: Option<Effect<S>>,
    terminal_emitted: bool,
}

#[cfg(test)]
pub(super) fn started_effect_for_test<'a, S: Clone>(
    observer: &'a dyn ExecutionObserver<S>,
    effect: &Effect<S>,
) -> StartedEffect<'a, S> {
    InFlightStart {
        idx: 0,
        interrupted: Arc::new(Mutex::new(InterruptedRegistry::default())),
    }
    .emit_started(
        observer,
        effect,
        ProgressInfo {
            completed: 1,
            total: 1,
        },
    )
}

impl<S> StartedEffect<'_, S> {
    fn finish(&mut self) -> ProgressInfo {
        let mut registry = self
            .interrupted
            .lock()
            .expect("interrupted effect registry poisoned");
        registry.create_cancellations.remove(&self.idx);
        registry.create_intents.remove(&self.idx);
        self.terminal_emitted = true;
        self.progress
    }

    pub(super) fn track_create_cancellation(&mut self, receiver: CreateCallCancellationReceiver) {
        let previous = self
            .interrupted
            .lock()
            .expect("interrupted effect registry poisoned")
            .create_cancellations
            .insert(self.idx, receiver);
        assert!(
            previous.is_none(),
            "one started effect may own only one guest-create cancellation reporter"
        );
    }

    fn effect(&self) -> &Effect<S> {
        self.effect
            .as_ref()
            .expect("started effect must own its effect")
    }

    /// Use the validated, redacted identifier for read progress and terminal events.
    pub(super) fn import_reading(&mut self, identifier_display: &str) {
        let Some(Effect::Import { id, identifier }) = self.effect.as_mut() else {
            unreachable!("only an import can report import read progress")
        };
        *identifier = crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
            identifier_display.into(),
        ));
        self.observer.on_event(&ExecutionEvent::ImportReading {
            id,
            identifier: identifier_display,
        });
    }

    pub(super) fn succeeded(mut self, state: Option<&State>, duration: Duration) {
        let progress = self.finish();
        self.observer.on_event(&ExecutionEvent::EffectSucceeded {
            effect: self.effect(),
            state,
            duration,
            progress,
        });
    }

    pub(super) fn partially_succeeded(
        mut self,
        state: &State,
        diagnostic: &HostPartialReadDiagnostic,
        duration: Duration,
    ) {
        let progress = self.finish();
        self.observer
            .on_event(&ExecutionEvent::EffectPartiallySucceeded {
                effect: self.effect(),
                state,
                diagnostic,
                duration,
                progress,
            });
    }

    pub(super) fn failed(
        self,
        accumulator: &mut super::ExecutionAccumulator<S>,
        kind: super::EffectFailureKind,
        duration: Duration,
    ) where
        S: Clone,
    {
        self.failed_with_recovery(accumulator, kind, None, duration);
    }

    pub(super) fn failed_with_recovery(
        mut self,
        accumulator: &mut super::ExecutionAccumulator<S>,
        kind: super::EffectFailureKind,
        recovery: Option<&crate::plan::PlanError>,
        duration: Duration,
    ) where
        S: Clone,
    {
        let progress = self.finish();
        super::record_effect_failure(
            accumulator,
            self.observer,
            self.effect(),
            kind,
            super::FailureEventContext {
                recovery,
                duration,
                progress,
            },
        );
    }

    pub(super) fn skipped(mut self, reason: &str) {
        let progress = self.finish();
        self.observer.on_event(&ExecutionEvent::EffectSkipped {
            effect: self.effect(),
            reason,
            progress,
        });
    }
}

impl<S> Drop for StartedEffect<'_, S> {
    fn drop(&mut self) {
        if std::thread::panicking() || self.terminal_emitted {
            return;
        }

        let interrupted = Arc::clone(&self.interrupted);
        let mut registry = interrupted
            .lock()
            .expect("interrupted effect registry poisoned");
        if registry.abandoning {
            self.terminal_emitted = true;
            registry.effects.push(InterruptedEffect {
                idx: self.idx,
                effect: self
                    .effect
                    .take()
                    .expect("started effect must own its effect"),
                progress: self.progress,
            });
            return;
        }
        registry.fail_safe_count += 1;
        registry.retain_create_cancellation_report(self.idx);
        drop(registry);

        debug_assert!(
            false,
            "started effect token dropped outside WaitAwareInFlight::abandon"
        );
        self.terminal_emitted = true;
        self.observer.on_event(&ExecutionEvent::EffectInterrupted {
            effect: self.effect(),
            progress: self.progress,
        });
    }
}

impl<'fut, R, S> WaitAwareInFlight<'fut, R, S> {
    /// Create an empty wait-aware in-flight set.
    pub(super) fn new() -> Self {
        Self {
            inner: FuturesUnordered::new(),
            kinds: HashMap::new(),
            cancellers: BTreeMap::new(),
            interrupted: Arc::new(Mutex::new(InterruptedRegistry::default())),
        }
    }

    /// Return `true` when no futures are currently in flight.
    pub(super) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Return the number of futures currently in flight.
    pub(super) fn len(&self) -> usize {
        self.inner.len()
    }

    /// Signal every in-flight wait to stop because external cancellation was observed.
    pub(super) fn signal_in_flight_waits(&self) {
        signal_in_flight_waits(&self.cancellers);
    }

    /// Dispatch a non-wait future and record its in-flight kind.
    pub(super) fn push_non_wait<MkFut, F>(&mut self, idx: usize, make_future: MkFut)
    where
        MkFut: FnOnce(InFlightStart<S>) -> F,
        F: Future<Output = (usize, R)> + 'fut,
    {
        let start = InFlightStart {
            idx,
            interrupted: Arc::clone(&self.interrupted),
        };
        self.inner.push(Box::pin(make_future(start)));
        self.kinds.insert(idx, InFlightKind::NonWait);
    }

    /// Dispatch a wait future and register its cancellation sender.
    pub(super) fn push_wait<MkFut>(&mut self, idx: usize, mk_fut: MkFut)
    where
        MkFut: FnOnce(
            tokio::sync::watch::Receiver<WaitSignal>,
            InFlightStart<S>,
        ) -> Pin<Box<dyn Future<Output = (usize, R)> + 'fut>>,
    {
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(WaitSignal::Continue);
        let start = InFlightStart {
            idx,
            interrupted: Arc::clone(&self.interrupted),
        };
        self.cancellers.insert(idx, cancel_tx);
        self.kinds.insert(idx, InFlightKind::Wait);
        self.inner.push(mk_fut(cancel_rx, start));
    }

    /// Drop every unresolved future, emit its interruptions in effect-index
    /// order, and return those plus any fail-safe interruptions emitted earlier.
    pub(super) fn abandon(self, observer: &dyn ExecutionObserver<S>) -> Abandonment {
        let interrupted_registry = Arc::clone(&self.interrupted);
        interrupted_registry
            .lock()
            .expect("interrupted effect registry poisoned")
            .abandoning = true;
        drop(self);
        let (mut interrupted, fail_safe_count, create_reports) = {
            let mut registry = interrupted_registry
                .lock()
                .expect("interrupted effect registry poisoned");
            registry.retain_all_create_cancellation_reports();
            (
                std::mem::take(&mut registry.effects),
                std::mem::take(&mut registry.fail_safe_count),
                std::mem::take(&mut registry.create_reports),
            )
        };
        interrupted.sort_by_key(|entry| entry.idx);
        let count = fail_safe_count + interrupted.len();
        for InterruptedEffect {
            effect, progress, ..
        } in interrupted
        {
            observer.on_event(&ExecutionEvent::EffectInterrupted {
                effect: &effect,
                progress,
            });
        }
        Abandonment {
            interrupted_count: count,
            create_reports,
        }
    }

    /// Begin the required terminal wait cancellation check before awaiting.
    #[must_use = "TerminalCheck must be consumed via cancel_if_terminal() to advance the loop"]
    pub(super) fn check_terminal(
        &mut self,
        undispatched_count: usize,
    ) -> TerminalCheck<'_, 'fut, R, S> {
        TerminalCheck {
            parent: self,
            undispatched_count,
        }
    }
}

pub(super) struct Abandonment {
    pub(super) interrupted_count: usize,
    pub(super) create_reports: Vec<CancelledCreateReport>,
}

/// Terminal-check typestate handle that blocks further pushes while alive.
#[must_use = "TerminalCheck must be consumed via cancel_if_terminal()"]
pub(super) struct TerminalCheck<'a, 'fut, R, S> {
    parent: &'a mut WaitAwareInFlight<'fut, R, S>,
    undispatched_count: usize,
}

impl<'a, 'fut, R, S> TerminalCheck<'a, 'fut, R, S> {
    /// Cancel waits if only waits remain and no undispatched effects exist.
    pub(super) fn cancel_if_terminal(self) -> NextReady<'a, 'fut, R, S> {
        cancel_waits_if_terminal(
            &self.parent.kinds,
            self.undispatched_count,
            &self.parent.cancellers,
        );
        NextReady {
            parent: self.parent,
        }
    }
}

/// Ready-to-await typestate handle produced after terminal checking.
#[must_use = "NextReady must be awaited or explicitly dropped"]
pub(super) struct NextReady<'a, 'fut, R, S> {
    parent: &'a mut WaitAwareInFlight<'fut, R, S>,
}

impl<'a, 'fut, R, S> NextReady<'a, 'fut, R, S> {
    /// Await the next completion and clean up its wait-aware bookkeeping.
    pub(super) async fn next_completed(self) -> Option<(usize, R)> {
        let (idx, result) = self.parent.inner.next().await?;
        self.parent.kinds.remove(&idx);
        self.parent.cancellers.remove(&idx);
        Some((idx, result))
    }

    /// Explicitly drop this ready handle without awaiting a completion.
    pub(super) fn drop_without_awaiting(self) {}
}

/// Poll `provider.read()` until `until` is satisfied, the wait fails or times
/// out, cancellation makes it unsatisfiable, or cleanup priority abandons it.
///
/// * `cleanup_loop` – shutdown state sampled immediately before every poll. If
///   cleanup priority is already active, the function returns
///   [`WaitOutcome::Abandoned`] before resolving the target identifier or
///   calling `provider.read()`. Cleanup priority can also interrupt either an
///   in-flight provider read or the following interval sleep.
/// * `timeout` – maximum elapsed time before returning [`WaitOutcome::Timeout`].
/// * `interval` – sleep duration between provider reads.
///
/// A missing target or failed read ends polling. Each poll makes one classified
/// read attempt; typed transient errors fail immediately without inner retries.
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_wait_effect<S>(
    cleanup_loop: &CleanupAwareLoop<'_>,
    provider: &dyn HostProvider,
    wait: WaitEffectRef<'_, S>,
    identifier_resolver: &WaitIdentifierResolver<'_>,
    cancel: tokio::sync::watch::Receiver<WaitSignal>,
    observer: &dyn ExecutionObserver<S>,
) -> WaitOutcome {
    let heartbeat_cadence = default_heartbeat_cadence(wait.interval);
    execute_wait_effect_with_heartbeat_cadence(
        cleanup_loop,
        provider,
        wait,
        identifier_resolver,
        cancel,
        observer,
        heartbeat_cadence,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_wait_effect_with_heartbeat_cadence<S>(
    cleanup_loop: &CleanupAwareLoop<'_>,
    provider: &dyn HostProvider,
    wait: WaitEffectRef<'_, S>,
    identifier_resolver: &WaitIdentifierResolver<'_>,
    mut cancel: tokio::sync::watch::Receiver<WaitSignal>,
    observer: &dyn ExecutionObserver<S>,
    heartbeat_cadence: Duration,
) -> WaitOutcome {
    let WaitEffectRef {
        effect,
        id: _,
        target,
        until,
        timeout,
        interval,
    } = wait;
    let binding = target.id().identity_str();
    let target_id: &ResourceId = target.id();
    let start = Instant::now();
    let mut last_heartbeat_at: Option<Instant> = None;
    loop {
        let cleanup_wait = match cleanup_loop.step() {
            LoopStep::Continue(wait) => wait,
            LoopStep::Abandon => return WaitOutcome::Abandoned,
        };
        let iteration = async {
            let Some(target_identifier) = identifier_resolver(target_id) else {
                return Some(WaitOutcome::ReadFailed(
                    HostError::internal(format!(
                        "wait target {} has no provider identifier",
                        target_id
                    ))
                    .for_resource(target_id.clone()),
                ));
            };
            let observation = match crate::managed_read::read_managed_resource_once(
                provider,
                target_id,
                &target_identifier,
            )
            .await
            {
                Ok(observation) => observation,
                Err(err) => return Some(WaitOutcome::ReadFailed(err)),
            };
            let state = match observation.into_present(|| {
                HostError::not_found(format!(
                    "wait target {} not found (deleted out-of-band?)",
                    target_id
                ))
                .for_resource(target_id.clone())
            }) {
                Ok(state) => state,
                Err(error) => return Some(WaitOutcome::NotFound(error)),
            };

            // Sample `now` before the sleep deliberately: it timestamps this poll,
            // not the following wakeup. With `>=`, the cadence is a floor, not a
            // target: emits are never early but can be late when the interval does
            // not divide 30s or provider/scheduler work delays a poll.
            // Observer-side timestamps can drift further through event construction
            // and callback delay.
            let now = Instant::now();
            let should_emit_heartbeat = last_heartbeat_at
                .map(|last| now.duration_since(last) >= heartbeat_cadence)
                .unwrap_or(true);
            if should_emit_heartbeat {
                let observation =
                    WaitObservation::new(binding, target_id, until, &state.attributes);
                observer.on_event(&ExecutionEvent::WaitPolling {
                    effect,
                    observation,
                    elapsed: start.elapsed(),
                });
                last_heartbeat_at = Some(now);
            }

            let inputs = match crate::wait::evaluation_inputs(until, &state.attributes) {
                Ok(inputs) => inputs,
                Err(error) => return Some(WaitOutcome::UnavailableSecret(error)),
            };
            if until.evaluate(&inputs) {
                return Some(WaitOutcome::Satisfied { state });
            }
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                return Some(WaitOutcome::Timeout {
                    last_attrs: state.attributes,
                    elapsed,
                });
            }
            tokio::select! {
                biased;
                changed = cancel.changed() => {
                    if changed.is_ok() {
                        match *cancel.borrow() {
                            WaitSignal::Cancelled => Some(WaitOutcome::Cancelled),
                            WaitSignal::NoMutatorRemaining => {
                                Some(WaitOutcome::Unsatisfiable(
                                    UnsatisfiableReason::NoMutatorRemaining
                                ))
                            }
                            WaitSignal::Continue => None,
                        }
                    } else {
                        None
                    }
                }
                () = tokio::time::sleep(interval) => None,
            }
        };
        match cleanup_wait.until_cleanup_priority(iteration).await {
            CleanupInterrupted::Completed(Some(outcome)) => return outcome,
            CleanupInterrupted::Completed(None) => {}
            CleanupInterrupted::Abandoned => return WaitOutcome::Abandoned,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::{ExecutionEvent, ExecutionObserver};
    use crate::provider::{
        AppliedState, BoxFuture, CreateRequest, ProviderResult, ReadRequest, UpdateRequest,
    };
    use crate::resource::{
        ApplyTimeUnknown, ConcreteValue, DeferredValue, ResolvedResource, Value,
    };
    use crate::wait::predicate::{AttrPath, WaitPredicate};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::watch;

    const CLEANUP_TEST_BOUND: Duration = Duration::from_secs(1);

    #[test]
    fn provider_text_wait_last_attrs_escapes_keys_after_raw_sorting_and_lookup() {
        let raw = "\x1b]52;c;ZXZpbA==\x07\x1b[2J";
        let attrs = std::collections::BTreeMap::from([
            (
                raw.to_string(),
                Value::Concrete(ConcreteValue::String("observed".into())),
            ),
            (
                "A".to_string(),
                Value::Concrete(ConcreteValue::String("second".into())),
            ),
        ]);
        let rendered = format_wait_last_attrs(&attrs);
        assert_eq!(
            rendered,
            "\\u{1b}]52;c;ZXZpbA==\\u{7}\\u{1b}[2J=observed, A=second"
        );
        assert!(attrs.contains_key(raw));
    }

    fn managed_wait_target() -> ManagedWaitTarget {
        ManagedWaitTarget::new(&ResolvedResource::from_id(ResolvedResourceId::new(
            ResourceId::with_identity("acm.Certificate", "cert"),
        )))
    }

    fn wait_effect(timeout: Duration, interval: Duration) -> Effect {
        Effect::Wait {
            id: crate::resource::ResolvedResourceId::with_identity("__wait", "cert_issued"),
            target_id: managed_wait_target(),
            until: equals_status("ISSUED"),
            until_surface: "cert.status == ISSUED".to_string(),
            timeout,
            interval,
            explicit_dependencies: Default::default(),
        }
    }

    fn provider_identifier(_: &ResourceId) -> Option<AppliedIdentifier> {
        Some(
            AppliedIdentifier::new("wait-target-id")
                .expect("fixture provider identifier is non-empty"),
        )
    }

    #[test]
    fn initial_wait_identifiers_include_managed_current() {
        let id = ResourceId::with_identity("test.resource", "target");
        let managed_current = HashMap::from([(
            id.clone(),
            Current::from_snapshot(
                State::existing(id.clone(), HashMap::new()).with_identifier("managed-id"),
            ),
        )]);

        let identifiers = initial_wait_identifiers(&managed_current);

        assert_eq!(
            resolve_wait_identifier(&identifiers, &id)
                .expect("managed identifier must be available to waits")
                .as_str(),
            "managed-id"
        );
    }

    /// Minimal test provider: returns a queue of pre-canned read
    /// responses in order, then repeats the last one. Counts every
    /// `read` call so tests can assert polling behaviour.
    struct ReadSequenceProvider {
        responses: Mutex<Vec<State>>,
        reads: Mutex<usize>,
        read_started: tokio::sync::Notify,
        pending: bool,
        not_found_error: bool,
        transient_error: bool,
    }

    impl ReadSequenceProvider {
        fn new(responses: Vec<State>) -> Self {
            Self {
                responses: Mutex::new(responses),
                reads: Mutex::new(0),
                read_started: tokio::sync::Notify::new(),
                pending: false,
                not_found_error: false,
                transient_error: false,
            }
        }

        fn pending() -> Self {
            Self {
                responses: Mutex::new(Vec::new()),
                reads: Mutex::new(0),
                read_started: tokio::sync::Notify::new(),
                pending: true,
                not_found_error: false,
                transient_error: false,
            }
        }

        fn read_count(&self) -> usize {
            *self.reads.lock().unwrap()
        }
    }

    impl Provider for ReadSequenceProvider {
        fn name(&self) -> &str {
            "mock-wait"
        }

        fn read(
            &self,
            _id: &ResourceId,
            identifier: &AppliedIdentifier,
            _request: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
            let identifier = identifier.clone();
            Box::pin(async move {
                {
                    let mut reads = self.reads.lock().unwrap();
                    *reads += 1;
                }
                self.read_started.notify_one();
                if self.pending {
                    return std::future::pending().await;
                }
                if self.not_found_error {
                    return Err(ProviderError::not_found("poll target disappeared"));
                }
                if self.transient_error {
                    return Err(ProviderError::timeout("poll temporarily unavailable")
                        .with_retryability(crate::provider_text::Retryability::Transient));
                }
                let mut responses = self.responses.lock().unwrap();
                if responses.len() > 1 {
                    Ok(fixture_read_outcome_for_identifier(
                        responses.remove(0),
                        &identifier,
                    ))
                } else if let Some(last) = responses.last() {
                    Ok(fixture_read_outcome_for_identifier(
                        last.clone(),
                        &identifier,
                    ))
                } else {
                    Err(ProviderError::api_error("no canned response"))
                }
            })
        }

        fn read_data_source(
            &self,
            resource: &crate::provider::ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
            let id = resource.id.clone();
            Box::pin(async move { Ok(crate::resource::State::existing(id, HashMap::new())) })
        }

        fn create(
            &self,
            id: &ResourceId,
            _request: CreateRequest,
            _attempt: crate::provider::CreateAttempt,
        ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>>
        {
            let id = id.clone();
            Box::pin(async move {
                Ok(crate::provider::CreateOutcome::fixture_success(
                    AppliedState::new(id, "created-id", HashMap::new())
                        .expect("fixture identifier is non-empty"),
                ))
            })
        }

        fn resume_create(
            &self,
            _request: crate::provider::ResumeCreateRequest,
        ) -> BoxFuture<'_, Result<crate::provider::ResumeOutcome, crate::provider::ResumeFailure>>
        {
            Box::pin(async { panic!("unexpected resume_create") })
        }

        fn update(
            &self,
            id: &ResourceId,
            identifier: &crate::provider::AppliedIdentifier,
            _request: UpdateRequest,
            _attempt: crate::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
            let id = id.clone();
            let identifier = identifier.to_string();
            Box::pin(async move {
                Ok(crate::provider::UpdateOutcome::success(
                    AppliedState::new(id, identifier, HashMap::new())
                        .expect("provider input identifier is non-empty"),
                ))
            })
        }

        fn delete(
            &self,
            _attempt: crate::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            Box::pin(async move { Ok(()) })
        }
    }

    fn state_with_status(status: &str) -> State {
        let mut attrs = HashMap::new();
        attrs.insert(
            "status".to_string(),
            Value::Concrete(ConcreteValue::String(status.to_string().into())),
        );
        State::existing(ResourceId::with_identity("acm.Certificate", "cert"), attrs)
    }

    fn equals_status(value: &str) -> WaitPredicate {
        WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<crate::wait::WaitRhs>(
                serde_json::json!({"String": format!("'{value}'")}),
            )
            .unwrap(),
        )
        .unwrap()
    }

    struct NoopWaitObserver;

    impl ExecutionObserver for NoopWaitObserver {
        fn on_event(&self, _event: &ExecutionEvent) {}
    }

    struct HeartbeatObserver {
        heartbeats: Mutex<Vec<(ResourceId, Vec<AttrPath>)>>,
    }

    impl HeartbeatObserver {
        fn new() -> Self {
            Self {
                heartbeats: Mutex::new(Vec::new()),
            }
        }

        fn heartbeats(&self) -> Vec<(ResourceId, Vec<AttrPath>)> {
            self.heartbeats.lock().unwrap().clone()
        }
    }

    impl ExecutionObserver for HeartbeatObserver {
        fn on_event(&self, event: &ExecutionEvent) {
            if let ExecutionEvent::WaitPolling {
                effect,
                observation,
                elapsed: _,
            } = event
            {
                let watched_attrs = observation
                    .watched_attrs()
                    .iter()
                    .map(|attr| (*attr).clone())
                    .collect();
                self.heartbeats
                    .lock()
                    .unwrap()
                    .push((effect.resource_id().clone(), watched_attrs));
            }
        }
    }

    #[test]
    fn fail_safe_interruption_is_included_in_abandon_count() {
        let observer = NoopWaitObserver;
        let in_flight: WaitAwareInFlight<'_, (), crate::resource::ModuleSource> =
            WaitAwareInFlight::new();
        let start = InFlightStart {
            idx: 1,
            interrupted: Arc::clone(&in_flight.interrupted),
        };
        let effect = wait_effect(Duration::from_secs(60), Duration::from_secs(5));
        let started = start.emit_started(
            &observer,
            &effect,
            ProgressInfo {
                completed: 1,
                total: 1,
            },
        );

        let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(started)));

        assert!(
            dropped.is_err(),
            "debug builds must catch the invariant violation"
        );
        let abandonment = in_flight.abandon(&observer);
        assert_eq!(abandonment.interrupted_count, 1);
        assert!(abandonment.create_reports.is_empty());
    }

    #[test]
    fn fail_safe_drop_retains_unknown_create_report_for_checkpoint() {
        let observer = NoopWaitObserver;
        let in_flight: WaitAwareInFlight<'_, (), crate::resource::ModuleSource> =
            WaitAwareInFlight::new();
        let id = ResourceId::with_provider_identity(
            "test",
            "test.resource",
            "unknown-after-fail-safe",
            None,
        );
        let (attempt, receiver) = crate::provider::CreateAttempt::new(id.clone());
        let guest_call = attempt.start_guest_call();
        guest_call.egress_recorder().begin_request().dispatched();
        drop(guest_call);

        let start = InFlightStart {
            idx: 1,
            interrupted: Arc::clone(&in_flight.interrupted),
        };
        let effect = wait_effect(Duration::from_secs(60), Duration::from_secs(5));
        let mut started = start.emit_started(
            &observer,
            &effect,
            ProgressInfo {
                completed: 1,
                total: 1,
            },
        );
        started.track_create_cancellation(receiver);

        let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(started)));
        assert!(
            dropped.is_err(),
            "debug builds must catch the invariant violation"
        );

        let abandonment = in_flight.abandon(&observer);
        let [CancelledCreateReport::OutcomeUnknown(unknown)] =
            abandonment.create_reports.as_slice()
        else {
            panic!("the fail-safe drop lost the queued outcome-unknown report")
        };
        assert_eq!(unknown.id(), &id);
    }

    #[test]
    fn default_heartbeat_cadence_uses_maximum_of_floor_and_interval_multiple() {
        assert_eq!(
            default_heartbeat_cadence(Duration::from_millis(1)),
            Duration::from_secs(30)
        );
        assert_eq!(
            default_heartbeat_cadence(Duration::from_secs(60)),
            Duration::from_secs(300)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_abandons_in_flight_provider_read_when_cleanup_is_prioritized() {
        tokio::time::timeout(CLEANUP_TEST_BOUND, async {
            let provider = ReadSequenceProvider::pending();
            let effect = wait_effect(Duration::from_secs(60), Duration::from_secs(60));
            let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
            let observer = NoopWaitObserver;
            let (trigger, shutdown) = crate::shutdown::testing::shutdown_channel();
            let cleanup_loop = shutdown.cleanup_aware_loop();

            let provider_boundary = crate::provider::ProviderBoundary::fixture(&provider);
            let wait = execute_wait_effect(
                &cleanup_loop,
                &provider_boundary,
                WaitEffectRef::from_effect(&effect).unwrap(),
                &provider_identifier,
                cancel_rx,
                &observer,
            );
            tokio::pin!(wait);

            std::future::poll_fn(|cx| {
                assert!(
                    wait.as_mut().poll(cx).is_pending(),
                    "wait returned before provider.read was in flight"
                );
                std::task::Poll::Ready(())
            })
            .await;
            assert_eq!(
                provider.read_count(),
                1,
                "the test must park inside the first provider.read"
            );

            trigger.prioritize_cleanup();
            let result = std::future::poll_fn(|cx| match wait.as_mut().poll(cx) {
                std::task::Poll::Ready(outcome) => std::task::Poll::Ready(outcome),
                std::task::Poll::Pending => {
                    panic!("cleanup priority did not abandon the in-flight provider.read")
                }
            })
            .await;
            assert!(
                matches!(result, WaitOutcome::Abandoned),
                "cleanup priority returned the wrong outcome: {result:?}"
            );
        })
        .await
        .expect("in-flight cleanup regression test exceeded its one-second bound");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_abandons_while_parked_in_sleep_interval() {
        tokio::time::timeout(CLEANUP_TEST_BOUND, async {
            let provider = ReadSequenceProvider::new(vec![state_with_status("PENDING")]);
            let effect = wait_effect(Duration::from_secs(600), Duration::from_secs(30));
            let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
            let observer = NoopWaitObserver;
            let (trigger, shutdown) = crate::shutdown::testing::shutdown_channel();
            let cleanup_loop = shutdown.cleanup_aware_loop();

            let provider_boundary = crate::provider::ProviderBoundary::fixture(&provider);
            let wait = execute_wait_effect(
                &cleanup_loop,
                &provider_boundary,
                WaitEffectRef::from_effect(&effect).unwrap(),
                &provider_identifier,
                cancel_rx,
                &observer,
            );
            tokio::pin!(wait);

            std::future::poll_fn(|cx| {
                assert!(
                    wait.as_mut().poll(cx).is_pending(),
                    "wait returned before parking in the polling interval"
                );
                std::task::Poll::Ready(())
            })
            .await;
            assert_eq!(
                provider.read_count(),
                1,
                "the first provider.read must complete before the wait parks in sleep"
            );

            trigger.prioritize_cleanup();
            let result = std::future::poll_fn(|cx| match wait.as_mut().poll(cx) {
                std::task::Poll::Ready(outcome) => std::task::Poll::Ready(outcome),
                std::task::Poll::Pending => {
                    panic!("cleanup priority did not abandon the wait parked in sleep")
                }
            })
            .await;
            assert!(
                matches!(result, WaitOutcome::Abandoned),
                "cleanup priority returned the wrong sleep-parked outcome: {result:?}"
            );
        })
        .await
        .expect("sleep-parked cleanup regression test exceeded its one-second bound");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_abandons_before_read_when_cleanup_is_already_prioritized() {
        let provider = Arc::new(ReadSequenceProvider::new(vec![state_with_status("ISSUED")]));
        let (trigger, shutdown) = crate::shutdown::testing::shutdown_channel();
        trigger.prioritize_cleanup();
        assert_eq!(
            shutdown.phase(),
            crate::shutdown::ShutdownPhase::CleanupPriority,
            "the test trigger and shutdown token must share cleanup-priority state"
        );

        let effect = wait_effect(Duration::from_secs(60), Duration::from_secs(60));
        let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
        let observer = NoopWaitObserver;
        let cleanup_loop = shutdown.cleanup_aware_loop();
        let result = tokio::time::timeout(
            CLEANUP_TEST_BOUND,
            execute_wait_effect(
                &cleanup_loop,
                &crate::provider::ProviderBoundary::fixture(provider.as_ref()),
                WaitEffectRef::from_effect(&effect).unwrap(),
                &provider_identifier,
                cancel_rx,
                &observer,
            ),
        )
        .await
        .expect("already-active cleanup must abandon before starting a read");

        assert!(
            matches!(result, WaitOutcome::Abandoned),
            "already-active cleanup priority returned the wrong outcome: {result:?}"
        );
        assert_eq!(
            provider.read_count(),
            0,
            "already-active cleanup priority must abandon before provider.read; got {result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_reaches_satisfied_during_graceful_shutdown() {
        tokio::time::timeout(CLEANUP_TEST_BOUND, async {
            let provider = ReadSequenceProvider::new(vec![state_with_status("ISSUED")]);
            let effect = wait_effect(Duration::from_secs(60), Duration::from_secs(30));
            let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
            let observer = NoopWaitObserver;
            let (trigger, shutdown) = crate::shutdown::testing::shutdown_channel();
            trigger.request_graceful_shutdown();
            assert_eq!(
                shutdown.phase(),
                crate::shutdown::ShutdownPhase::Graceful,
                "the wait must start while graceful shutdown is active"
            );
            let cleanup_loop = shutdown.cleanup_aware_loop();

            let result = execute_wait_effect(
                &cleanup_loop,
                &crate::provider::ProviderBoundary::fixture(&provider),
                WaitEffectRef::from_effect(&effect).unwrap(),
                &provider_identifier,
                cancel_rx,
                &observer,
            )
            .await;

            assert!(
                matches!(result, WaitOutcome::Satisfied { .. }),
                "graceful shutdown abandoned a satisfiable wait: {result:?}"
            );
            assert_eq!(
                provider.read_count(),
                1,
                "graceful shutdown must allow the provider read to complete"
            );
        })
        .await
        .expect("graceful-shutdown wait test exceeded its one-second bound");
    }

    #[tokio::test]
    async fn wait_returns_immediately_when_until_already_true() {
        let provider = ReadSequenceProvider::new(vec![state_with_status("ISSUED")]);
        let effect = wait_effect(Duration::from_secs(60), Duration::from_millis(10));
        let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
        let observer = NoopWaitObserver;
        let shutdown = crate::shutdown::ShutdownToken::running();
        let cleanup_loop = shutdown.cleanup_aware_loop();
        let result = execute_wait_effect(
            &cleanup_loop,
            &crate::provider::ProviderBoundary::fixture(&provider),
            WaitEffectRef::from_effect(&effect).unwrap(),
            &provider_identifier,
            cancel_rx,
            &observer,
        )
        .await;
        let WaitOutcome::Satisfied { state } = result else {
            panic!("expected satisfied wait, got {result:?}");
        };
        crate::assert_differ_eq!(
            state.attributes.get("status"),
            Some(&Value::Concrete(ConcreteValue::String("ISSUED".into())))
        );
        assert_eq!(provider.read_count(), 1);
    }

    #[tokio::test]
    async fn wait_polls_until_predicate_becomes_true() {
        let provider = ReadSequenceProvider::new(vec![
            state_with_status("PENDING_VALIDATION"),
            state_with_status("PENDING_VALIDATION"),
            state_with_status("ISSUED"),
        ]);
        let effect = wait_effect(Duration::from_secs(60), Duration::from_millis(1));
        let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
        let observer = NoopWaitObserver;
        let shutdown = crate::shutdown::ShutdownToken::running();
        let cleanup_loop = shutdown.cleanup_aware_loop();
        let result = execute_wait_effect(
            &cleanup_loop,
            &crate::provider::ProviderBoundary::fixture(&provider),
            WaitEffectRef::from_effect(&effect).unwrap(),
            &provider_identifier,
            cancel_rx,
            &observer,
        )
        .await;
        assert!(
            matches!(result, WaitOutcome::Satisfied { .. }),
            "wait should succeed after 3 reads, got {result:?}"
        );
        assert_eq!(provider.read_count(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_timeout_when_predicate_stays_false() {
        let provider = ReadSequenceProvider::new(vec![state_with_status("PENDING_VALIDATION")]);
        let effect = wait_effect(Duration::from_millis(10), Duration::from_millis(2));
        let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
        let observer = NoopWaitObserver;
        let shutdown = crate::shutdown::ShutdownToken::running();
        let cleanup_loop = shutdown.cleanup_aware_loop();
        let result = execute_wait_effect(
            &cleanup_loop,
            &crate::provider::ProviderBoundary::fixture(&provider),
            WaitEffectRef::from_effect(&effect).unwrap(),
            &provider_identifier,
            cancel_rx,
            &observer,
        )
        .await;
        let WaitOutcome::Timeout {
            last_attrs,
            elapsed,
        } = result
        else {
            panic!("expected Timeout, got {result:?}");
        };
        assert_eq!(elapsed, Duration::from_millis(10));
        assert_eq!(provider.read_count(), 6);
        crate::assert_differ_eq!(
            last_attrs.get("status"),
            Some(&Value::Concrete(ConcreteValue::String(
                "PENDING_VALIDATION".into()
            )))
        );
    }

    #[test]
    fn wait_timeout_failure_message_uses_display_formatting_for_last_attrs() {
        let target = ResolvedResourceId::new(ResourceId::with_identity("acm.Certificate", "cert"));
        let outcome = WaitOutcome::Timeout {
            last_attrs: std::collections::BTreeMap::from([
                (
                    "status".to_string(),
                    Value::Concrete(ConcreteValue::String("pending".into())),
                ),
                (
                    "arn".to_string(),
                    Value::Concrete(ConcreteValue::String(
                        "arn:aws:acm:1:certificate/abc".into(),
                    )),
                ),
            ]),
            elapsed: Duration::from_secs(1),
        };

        let message = wait_failure(outcome, &target).to_string();

        assert!(message.contains(
            "last observed attributes: arn=arn:aws:acm:1:certificate/abc, status=pending"
        ));
        assert!(!message.contains("Concrete"));
        assert!(!message.contains("String("));
    }

    #[test]
    fn wait_timeout_failure_message_handles_empty_last_attrs() {
        let target = ResolvedResourceId::new(ResourceId::with_identity("acm.Certificate", "cert"));
        let outcome = WaitOutcome::Timeout {
            last_attrs: std::collections::BTreeMap::new(),
            elapsed: Duration::from_secs(1),
        };

        let message = wait_failure(outcome, &target).to_string();

        assert!(message.contains("last observed attributes: no observed attributes"));
    }

    #[test]
    fn wait_timeout_failure_message_handles_unknown_and_deferred_attrs() {
        let target = ResolvedResourceId::new(ResourceId::with_identity("acm.Certificate", "cert"));
        let outcome = WaitOutcome::Timeout {
            last_attrs: crate::test_support::snapshot_attributes(HashMap::from([
                (
                    "status".to_string(),
                    Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                        crate::resource::PendingReRead::not_found(),
                    ))),
                ),
                (
                    "target".to_string(),
                    Value::root_resource_ref("vpc", "id", vec![]),
                ),
            ])),
            elapsed: Duration::from_secs(1),
        };

        let message = wait_failure(outcome, &target).to_string();

        assert!(
            message.contains(
                "last observed attributes: status=(unknown until next refresh: resource was not found during read after apply), target=vpc.id"
            ),
            "{message}"
        );
        assert!(!message.contains("Deferred"));
        assert!(!message.contains("Unknown("));
        assert!(!message.contains("ResourceRef"));
    }

    #[tokio::test]
    async fn wait_returns_not_found_when_target_disappears() {
        let provider = ReadSequenceProvider::new(vec![
            state_with_status("PENDING_VALIDATION"),
            State::not_found(ResourceId::with_identity("acm.Certificate", "cert")),
        ]);
        let effect = wait_effect(Duration::from_secs(60), Duration::from_millis(1));
        let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
        let observer = NoopWaitObserver;
        let shutdown = crate::shutdown::ShutdownToken::running();
        let cleanup_loop = shutdown.cleanup_aware_loop();
        let result = execute_wait_effect(
            &cleanup_loop,
            &crate::provider::ProviderBoundary::fixture(&provider),
            WaitEffectRef::from_effect(&effect).unwrap(),
            &provider_identifier,
            cancel_rx,
            &observer,
        )
        .await;
        assert!(
            matches!(result, WaitOutcome::NotFound(_)),
            "expected NotFound, got {result:?}"
        );
    }

    #[tokio::test]
    async fn wait_not_found_error_uses_shared_absence_and_preserves_diagnostic() {
        let mut provider = ReadSequenceProvider::new(vec![]);
        provider.not_found_error = true;
        let effect = wait_effect(Duration::from_secs(60), Duration::from_millis(1));
        let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
        let shutdown = crate::shutdown::ShutdownToken::running();
        let result = execute_wait_effect(
            &shutdown.cleanup_aware_loop(),
            &crate::provider::ProviderBoundary::fixture(&provider),
            WaitEffectRef::from_effect(&effect).unwrap(),
            &provider_identifier,
            cancel_rx,
            &NoopWaitObserver,
        )
        .await;
        let WaitOutcome::NotFound(error) = result else {
            panic!("expected classified absence, got {result:?}");
        };
        assert!(error.to_string().contains("poll target disappeared"));
        assert_eq!(provider.read_count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_transient_read_error_has_no_inner_retries_or_backoff() {
        let mut provider = ReadSequenceProvider::new(vec![]);
        provider.transient_error = true;
        let effect = wait_effect(Duration::from_millis(10), Duration::from_millis(1));
        let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
        let shutdown = crate::shutdown::ShutdownToken::running();
        let began = tokio::time::Instant::now();
        let result = execute_wait_effect(
            &shutdown.cleanup_aware_loop(),
            &crate::provider::ProviderBoundary::fixture(&provider),
            WaitEffectRef::from_effect(&effect).unwrap(),
            &provider_identifier,
            cancel_rx,
            &NoopWaitObserver,
        )
        .await;
        let WaitOutcome::ReadFailed(error) = result else {
            panic!("a single transient poll must fail immediately: {result:?}");
        };
        assert!(error.is_transient());
        assert_eq!(provider.read_count(), 1);
        assert_eq!(began.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_unsatisfiable_when_cancelled() {
        let provider = ReadSequenceProvider::new(vec![state_with_status("PENDING_VALIDATION")]);
        let effect = wait_effect(Duration::from_secs(60), Duration::from_millis(1));
        let (cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
        let observer = NoopWaitObserver;
        let reads_seen = AtomicUsize::new(0);
        let shutdown = crate::shutdown::ShutdownToken::running();
        let cleanup_loop = shutdown.cleanup_aware_loop();

        let provider_boundary = crate::provider::ProviderBoundary::fixture(&provider);
        let result = tokio::join!(
            async {
                loop {
                    if provider.read_count() >= 3 {
                        reads_seen.store(provider.read_count(), Ordering::SeqCst);
                        let _ = cancel_tx.send(WaitSignal::NoMutatorRemaining);
                        break;
                    }
                    provider.read_started.notified().await;
                }
            },
            execute_wait_effect(
                &cleanup_loop,
                &provider_boundary,
                WaitEffectRef::from_effect(&effect).unwrap(),
                &provider_identifier,
                cancel_rx,
                &observer,
            )
        )
        .1;

        assert!(
            reads_seen.load(Ordering::SeqCst) >= 3,
            "test should cancel only after a few polls"
        );
        assert!(
            matches!(
                result,
                WaitOutcome::Unsatisfiable(UnsatisfiableReason::NoMutatorRemaining)
            ),
            "expected unsatisfiable wait after cancellation, got {result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_emits_exact_heartbeat_count_for_cadence() {
        let provider = ReadSequenceProvider::new(vec![state_with_status("PENDING_VALIDATION")]);
        let (_cancel_tx, cancel_rx) = watch::channel(WaitSignal::Continue);
        let observer = HeartbeatObserver::new();
        let shutdown = crate::shutdown::ShutdownToken::running();
        let cleanup_loop = shutdown.cleanup_aware_loop();
        let effect: crate::effect::Effect = crate::effect::Effect::Wait {
            id: crate::resource::ResolvedResourceId::with_identity("__wait", "cert_issued"),
            target_id: managed_wait_target(),
            until: equals_status("ISSUED"),
            until_surface: "cert.status == ISSUED".to_string(),
            timeout: Duration::from_millis(100),
            interval: Duration::from_millis(1),
            explicit_dependencies: Default::default(),
        };

        let result = execute_wait_effect_with_heartbeat_cadence(
            &cleanup_loop,
            &crate::provider::ProviderBoundary::fixture(&provider),
            WaitEffectRef::from_effect(&effect).unwrap(),
            &provider_identifier,
            cancel_rx,
            &observer,
            Duration::from_millis(5),
        )
        .await;

        assert!(
            matches!(result, WaitOutcome::Timeout { .. }),
            "heartbeat test should end by timeout, got {result:?}"
        );
        let heartbeats = observer.heartbeats();
        // With Tokio time paused, each 1ms sleep advances exactly one virtual
        // millisecond. The loop therefore reads at 0ms through 100ms inclusive
        // and emits every 5ms from 0ms through 100ms inclusive: 21 heartbeats.
        // The final emit at 100ms occurs only because heartbeat emission
        // precedes the timeout check; with those checks reversed, the loop
        // would exit first and emit 20 heartbeats.
        // These exact counts guard against both a silent and a noisy cadence
        // without imposing a scheduler-latency floor on real time.
        const EXPECTED_READS: usize = 101;
        const EXPECTED_HEARTBEATS: usize = 21;
        assert_eq!(provider.read_count(), EXPECTED_READS);
        assert_eq!(
            heartbeats.len(),
            EXPECTED_HEARTBEATS,
            "5ms heartbeat cadence over a virtual 100ms timeout should emit \
             exactly {EXPECTED_HEARTBEATS} heartbeats"
        );
        assert_eq!(heartbeats[0].0, effect.resource_id().clone());
        assert_eq!(heartbeats[0].1, vec![AttrPath::single("status")]);
    }
}
