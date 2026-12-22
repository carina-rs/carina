//! Core owns intent identities and receipts; the saver acknowledges written sets.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use super::checkpoint::CheckpointSnapshot;
use super::{Applied, CreateRequest, ExecutionCheckpointSink, ExecutionResult, PreparedWrite};
use crate::provider::UnknownCreateOutcome;
use crate::replacement::CreatePermit;
use crate::resource::{ResolvedResource, ResourceId};
use crate::shutdown::ShutdownToken;

type WriteFailure = Arc<dyn std::error::Error + Send + Sync>;

/// A resource address alone cannot distinguish successive attempts at that address.
/// Tokens are minted by core and are only compared for equality.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct CreateIntentId {
    resource_id: ResourceId,
    token: uuid::Uuid,
}

#[derive(Clone)]
enum IntentStatus {
    Pending,
    Written,
    Failed(WriteFailure),
}

struct TrackedIntent<S> {
    unknown: UnknownCreateOutcome,
    // Registration can precede the publication that contains this child. Keep
    // only its resource until this intent ends, without changing executor context.
    runtime_synthesized_resource: Option<ResolvedResource<S>>,
    status: watch::Sender<IntentStatus>,
}

struct IntentRegistry<S> {
    pending: HashMap<CreateIntentId, TrackedIntent<S>>,
    // Completed executor outcomes outlive coalesced publications. In particular,
    // an ended intent must clear a stale queued intent instead of resurrecting it.
    outcomes: HashMap<ResourceId, Applied>,
    context: Option<Arc<ExecutionResult<S>>>,
    closed: Option<WriteFailure>,
}

#[derive(Clone)]
pub(super) struct CreateIntents<S>(Arc<Mutex<IntentRegistry<S>>>);

impl<S: Clone> CreateIntents<S> {
    fn register(
        &self,
        intent: &PendingCreateIntent<S>,
        runtime_synthesized_resource: Option<ResolvedResource<S>>,
    ) {
        let mut registry = self.0.lock().expect("create intent registry poisoned");
        if let Some(source) = &registry.closed {
            intent
                .status
                .send_replace(IntentStatus::Failed(source.clone()));
        } else {
            registry.pending.insert(
                intent.id.clone(),
                TrackedIntent {
                    unknown: intent.unknown.clone(),
                    runtime_synthesized_resource,
                    status: intent.status.clone(),
                },
            );
        }
    }

    pub(super) fn observe(&self, snapshot: Arc<ExecutionResult<S>>) {
        let mut registry = self.0.lock().expect("create intent registry poisoned");
        registry.context = Some(snapshot);
    }

    /// This is the writing side's single snapshot-building step. Publishers do
    /// not overlay intents. Freeze the identities alongside the rows the writer
    /// actually receives, before starting either the state build or the I/O.
    pub(super) fn prepare(
        &self,
        snapshot: &CheckpointSnapshot<S>,
    ) -> (Arc<ExecutionResult<S>>, HashSet<CreateIntentId>) {
        let registry = self.0.lock().expect("create intent registry poisoned");
        // ponytail: cloning the cumulative snapshot and recorded outcomes costs
        // O(result size) per write; use shared persistent snapshots or delta
        // checkpoints if very large plans make this ceiling material.
        let mut snapshot = match snapshot {
            CheckpointSnapshot::Executor(snapshot) => snapshot.as_ref().clone(),
            CheckpointSnapshot::Result(snapshot) => {
                let mut snapshot = snapshot.as_ref().clone();
                // Standalone destroy has no executor context; its own snapshot
                // remains authoritative for deletion metadata.
                if let Some(context) = &registry.context {
                    replace_executor_metadata(&mut snapshot, context);
                }
                snapshot
            }
        };
        snapshot.applied_states.extend(registry.outcomes.clone());
        let mut runtime_resource_ids: HashSet<_> = snapshot
            .runtime_synthesized_resources
            .iter()
            .map(|resource| resource.id.clone())
            .collect();
        #[allow(clippy::iter_over_hash_type)]
        // commutative: the executor registers one live intent per resource id
        for (id, intent) in &registry.pending {
            if let Some(resource) = &intent.runtime_synthesized_resource
                && runtime_resource_ids.insert(resource.id.clone())
            {
                snapshot
                    .runtime_synthesized_resources
                    .push(resource.clone());
            }
            snapshot.applied_states.insert(
                id.resource_id.clone(),
                Applied::CreateOutcomeUnknown(intent.unknown.clone()),
            );
        }
        (
            Arc::new(snapshot),
            registry.pending.keys().cloned().collect(),
        )
    }
}

/// Import/destroy snapshots carry their own results, but executor metadata comes
/// from its latest publication, including removals. Registration never changes it.
fn replace_executor_metadata<S: Clone>(
    target: &mut ExecutionResult<S>,
    source: &ExecutionResult<S>,
) {
    target
        .runtime_synthesized_resources
        .clone_from(&source.runtime_synthesized_resources);
    target
        .replacement_writeback
        .clone_from(&source.replacement_writeback);
    target.managed_current.clone_from(&source.managed_current);
    target.recovery_reads.clone_from(&source.recovery_reads);
    target
        .successfully_deleted
        .clone_from(&source.successfully_deleted);
    target.failed_refreshes.clone_from(&source.failed_refreshes);
}

/// The single saver owns this capability. Dropping it fails only intents that
/// have not already been acknowledged as written.
pub(super) struct CheckpointAcknowledger<S> {
    intents: CreateIntents<S>,
}

impl<S: Clone> CheckpointAcknowledger<S> {
    pub(super) fn channel() -> (Self, CreateIntents<S>) {
        let intents = CreateIntents(Arc::new(Mutex::new(IntentRegistry {
            pending: HashMap::new(),
            outcomes: HashMap::new(),
            context: None,
            closed: None,
        })));
        (
            Self {
                intents: intents.clone(),
            },
            intents,
        )
    }

    /// Acknowledge exactly the identities contained in a successful write.
    pub(super) fn written(&self, written: &HashSet<CreateIntentId>) {
        let registry = self
            .intents
            .0
            .lock()
            .expect("create intent registry poisoned");
        #[allow(clippy::iter_over_hash_type)]
        // commutative: each identity notifies its own independent barrier
        for id in written {
            if let Some(intent) = registry.pending.get(id) {
                intent.status.send_if_modified(|status| {
                    if matches!(status, IntentStatus::Pending) {
                        *status = IntentStatus::Written;
                        true
                    } else {
                        false
                    }
                });
            }
        }
    }

    /// D1: fail every unsent intent waiting when this write fails, including
    /// queued intents. Registration and failure share the registry lock, so
    /// intents registered after the failure are unaffected.
    pub(super) fn failed(&self, source: WriteFailure) {
        let mut registry = self
            .intents
            .0
            .lock()
            .expect("create intent registry poisoned");
        let mut ended = Vec::new();
        registry.pending.retain(|id, intent| {
            if matches!(*intent.status.borrow(), IntentStatus::Pending) {
                intent
                    .status
                    .send_replace(IntentStatus::Failed(source.clone()));
                ended.push(id.resource_id.clone());
                false
            } else {
                true
            }
        });
        for id in ended {
            registry.outcomes.insert(id, Applied::CreateEnded);
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the state saver stopped before recording the create")]
struct SaverStopped;

impl<S> Drop for CheckpointAcknowledger<S> {
    fn drop(&mut self) {
        let source: WriteFailure = Arc::new(SaverStopped);
        let mut registry = self
            .intents
            .0
            .lock()
            .expect("create intent registry poisoned");
        registry.closed = Some(source.clone());
        let mut ended = Vec::new();
        registry.pending.retain(|id, intent| {
            if matches!(*intent.status.borrow(), IntentStatus::Pending) {
                intent
                    .status
                    .send_replace(IntentStatus::Failed(source.clone()));
                ended.push(id.resource_id.clone());
                false
            } else {
                true
            }
        });
        for id in ended {
            registry.outcomes.insert(id, Applied::CreateEnded);
        }
    }
}

/// Proof that this prepared create was included in a successful state write.
/// Only the core durability barrier constructs this non-cloneable receipt.
///
/// Outside crates cannot construct the receipt:
///
/// ```compile_fail,E0451
/// use carina_core::executor::DurableCreate;
/// let receipt = DurableCreate { permit: todo!(), unknown: todo!() };
/// ```
///
/// A scheduler permit alone cannot dispatch a create:
///
/// ```compile_fail,E0308
/// use carina_core::{executor::dispatch_create, provider::HostProvider, replacement::CreatePermit};
/// fn bypass(provider: &dyn HostProvider, permit: CreatePermit) {
///     let _ = dispatch_create(provider, permit);
/// }
/// ```
///
/// The receipt owns the recorded request's permit. Dispatch has no argument
/// with which to substitute another request, even for the same resource:
///
/// ```compile_fail,E0061
/// use carina_core::{executor::{dispatch_create, DurableCreate}, provider::{CreateRequest, HostProvider}};
/// fn substitute(provider: &dyn HostProvider, receipt: DurableCreate, other: CreateRequest) {
///     let _ = dispatch_create(provider, receipt, other);
/// }
/// ```
pub struct DurableCreate {
    permit: CreatePermit,
    unknown: UnknownCreateOutcome,
}

impl std::fmt::Debug for DurableCreate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DurableCreate")
            .field("resource_id", self.unknown.id())
            .finish_non_exhaustive()
    }
}

impl DurableCreate {
    pub(super) fn prepared_write(&self) -> &PreparedWrite<CreateRequest> {
        self.permit.prepared_write()
    }

    pub(super) fn into_parts(self) -> (CreatePermit, UnknownCreateOutcome) {
        (self.permit, self.unknown)
    }
}

#[derive(thiserror::Error)]
pub enum CreateIntentError {
    #[error(
        // error-chain: caller-renders-sources
        "state could not record the create for {resource_id}; it was not sent"
    )]
    NotRecorded {
        resource_id: ResourceId,
        #[source]
        source: WriteFailure,
    },
    #[error("create for {resource_id} was cancelled before it was sent")]
    Cancelled { resource_id: ResourceId },
}

impl std::fmt::Debug for CreateIntentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, resource_id) = match self {
            Self::NotRecorded { resource_id, .. } => ("NotRecorded", resource_id),
            Self::Cancelled { resource_id } => ("Cancelled", resource_id),
        };
        formatter
            .debug_struct(kind)
            .field("resource_id", resource_id)
            .finish_non_exhaustive()
    }
}

/// Reserved by the barrier, then registered when core inserts the intent into
/// its accumulator. It stays registered, including after release, until core
/// supplies the executor's outcome. Publication alone never removes it.
pub(super) struct PendingCreateIntent<S> {
    id: CreateIntentId,
    unknown: UnknownCreateOutcome,
    status: watch::Sender<IntentStatus>,
    intents: CreateIntents<S>,
}

impl<S: Clone> PendingCreateIntent<S> {
    pub(super) fn unknown(&self) -> &UnknownCreateOutcome {
        &self.unknown
    }

    pub(super) fn register(&self, runtime_synthesized_resource: Option<ResolvedResource<S>>) {
        self.intents.register(self, runtime_synthesized_resource);
    }

    pub(super) fn finish(self, applied: &Applied) {
        let mut registry = self
            .intents
            .0
            .lock()
            .expect("create intent registry poisoned");
        registry.pending.remove(&self.id);
        registry
            .outcomes
            .insert(self.id.resource_id, applied.clone());
    }
}

/// Owns the exact request identified by its paired pending intent. Only its
/// per-intent Written acknowledgement can mint a DurableCreate.
pub(super) struct CreateIntentBarrier<W = PreparedWrite<CreateRequest>> {
    create: W,
    unknown: UnknownCreateOutcome,
    status: watch::Receiver<IntentStatus>,
}

impl<W> CreateIntentBarrier<W> {
    fn new<S: Clone>(
        create: W,
        unknown: UnknownCreateOutcome,
        intents: CreateIntents<S>,
    ) -> (Self, PendingCreateIntent<S>) {
        let (status, receiver) = watch::channel(IntentStatus::Pending);
        let id = CreateIntentId {
            resource_id: unknown.id().clone(),
            token: uuid::Uuid::new_v4(),
        };
        (
            Self {
                create,
                unknown: unknown.clone(),
                status: receiver,
            },
            PendingCreateIntent {
                id,
                unknown,
                status,
                intents,
            },
        )
    }

    pub(super) fn unknown(&self) -> &UnknownCreateOutcome {
        &self.unknown
    }
}

impl CreateIntentBarrier {
    pub(super) fn authorize<S: Clone>(
        self,
        ready: super::scheduler::ReadyCreate<S>,
    ) -> CreateIntentBarrier<CreatePermit> {
        CreateIntentBarrier {
            create: ready.authorize(self.create),
            unknown: self.unknown,
            status: self.status,
        }
    }
}

impl CreateIntentBarrier<CreatePermit> {
    /// The sole production constructor of a durable create receipt. Read the
    /// acknowledgement before considering sender closure: Written is final.
    pub(super) async fn wait(
        mut self,
        shutdown: &ShutdownToken,
    ) -> Result<DurableCreate, CreateIntentError> {
        loop {
            if shutdown.phase() != crate::shutdown::ShutdownPhase::Running {
                return Err(CreateIntentError::Cancelled {
                    resource_id: self.unknown.id().clone(),
                });
            }
            let status = self.status.borrow_and_update().clone();
            match status {
                IntentStatus::Written => {
                    return Ok(DurableCreate {
                        permit: self.create,
                        unknown: self.unknown,
                    });
                }
                IntentStatus::Failed(source) => {
                    return Err(CreateIntentError::NotRecorded {
                        resource_id: self.unknown.id().clone(),
                        source,
                    });
                }
                IntentStatus::Pending => {}
            }
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Err(CreateIntentError::Cancelled { resource_id: self.unknown.id().clone() }),
                changed = self.status.changed() => {
                    if changed.is_err() {
                        // A successful acknowledgement can precede sender drop.
                        // Loop back through the status before reporting closure.
                        if matches!(*self.status.borrow(), IntentStatus::Pending) {
                            return Err(CreateIntentError::NotRecorded { resource_id: self.unknown.id().clone(), source: Arc::new(SaverStopped) });
                        }
                    }
                }
            }
        }
    }
}

impl<S: Clone> ExecutionCheckpointSink<S> {
    pub(super) fn create_intent(
        &self,
        write: PreparedWrite<CreateRequest>,
    ) -> (CreateIntentBarrier, PendingCreateIntent<S>) {
        let unknown = UnknownCreateOutcome::from_prepared_create(&write);
        CreateIntentBarrier::new(write, unknown, self.intents.clone())
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn publish_create_intent_for_test(
        &self,
        permit: CreatePermit,
    ) -> impl std::future::Future<Output = Result<DurableCreate, CreateIntentError>> + use<S> {
        let unknown = UnknownCreateOutcome::from_prepared_create(permit.prepared_write());
        let (barrier, pending) = CreateIntentBarrier::new(permit, unknown, self.intents.clone());
        let (mut accumulated, _) =
            super::ExecutionAccumulator::new(super::ExecutionResult::empty());
        accumulated.insert_create_intent(pending);
        accumulated.publish_if_dirty(self);
        async move { barrier.wait(&ShutdownToken::running()).await }
    }
}

#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub fn durable_create_for_test(permit: CreatePermit) -> DurableCreate {
    let sink = ExecutionCheckpointSink::<crate::resource::ModuleSource>::new(drop);
    let unknown = UnknownCreateOutcome::from_prepared_create(permit.prepared_write());
    let (barrier, pending) = CreateIntentBarrier::new(permit, unknown, sink.intents.clone());
    let (mut accumulated, _) = super::ExecutionAccumulator::new(super::ExecutionResult::empty());
    accumulated.insert_create_intent(pending);
    accumulated.publish_if_dirty(&sink);
    futures::FutureExt::now_or_never(barrier.wait(&ShutdownToken::running()))
        .expect("fixture acknowledgement is ready")
        .expect("fixture checkpoint acknowledged")
}
