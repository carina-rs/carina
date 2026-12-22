//! Core owns create receipts; the state saver only acknowledges checkpoints.

use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::{oneshot, watch};

use super::{CreateRequest, ExecutionCheckpointSink, PreparedWrite};
use crate::provider::UnknownCreateOutcome;
use crate::replacement::CreatePermit;
use crate::resource::ResourceId;
use crate::shutdown::ShutdownToken;

/// A cumulative executor snapshot's generation, independent of state serials.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct CheckpointGeneration(u64);

impl CheckpointGeneration {
    pub(super) fn current(counter: &AtomicU64) -> Self {
        Self(counter.load(Ordering::Relaxed))
    }

    pub(super) fn next(counter: &AtomicU64) -> Self {
        let previous = counter
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .expect("checkpoint generation exhausted");
        Self(previous + 1)
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn for_test(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Clone, Copy, Default)]
struct DurabilityStatus {
    durable: CheckpointGeneration,
    failed_through: CheckpointGeneration,
}

/// The single state saver reports completed writes through this capability.
/// It cannot construct a [`DurableCreate`]. Dropping it fails waiters.
pub(super) struct CheckpointAcknowledger(watch::Sender<DurabilityStatus>);

impl CheckpointAcknowledger {
    pub(super) fn channel() -> (Self, CheckpointDurability) {
        let (sender, receiver) = watch::channel(DurabilityStatus::default());
        (Self(sender), CheckpointDurability(receiver))
    }

    /// Call only after the snapshot's state write has succeeded.
    pub(super) fn durable(&self, generation: CheckpointGeneration) {
        self.0
            .send_modify(|status| status.durable = status.durable.max(generation));
    }

    /// Fail all pending intents through the newest queued snapshot on the
    /// first failed write. This watermark survives subsequent successful writes.
    pub(super) fn failed(&self, through: CheckpointGeneration) {
        self.0
            .send_modify(|status| status.failed_through = status.failed_through.max(through));
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(super) fn durability_for_test(&self) -> CheckpointDurability {
        CheckpointDurability(self.0.subscribe())
    }
}

/// Read side of the saver's cumulative durability acknowledgements.
#[derive(Clone)]
pub struct CheckpointDurability(watch::Receiver<DurabilityStatus>);

#[cfg(any(test, feature = "test-utils"))]
impl CheckpointDurability {
    #[doc(hidden)]
    pub fn status_for_test(&self) -> (CheckpointGeneration, CheckpointGeneration, bool) {
        let status = *self.0.borrow();
        (
            status.durable,
            status.failed_through,
            self.0.has_changed().is_err(),
        )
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

#[derive(Debug, thiserror::Error)]
pub enum CreateIntentError {
    #[error("state could not record the create for {resource_id}; it was not sent")]
    NotRecorded { resource_id: ResourceId },
    #[error("create for {resource_id} was cancelled before it was sent")]
    Cancelled { resource_id: ResourceId },
}

/// An intent awaiting insertion into the accumulator and its first publication.
pub(super) struct PendingCreateIntent {
    unknown: UnknownCreateOutcome,
    published: oneshot::Sender<CheckpointGeneration>,
}

impl PendingCreateIntent {
    pub(super) fn unknown(&self) -> &UnknownCreateOutcome {
        &self.unknown
    }

    pub(super) fn published(self, generation: CheckpointGeneration) {
        let _ = self.published.send(generation);
    }
}

/// Owns the exact create recorded by its paired pending intent. Publication
/// supplies the generation before the barrier can wait for its durability.
pub(super) struct CreateIntentBarrier<W = PreparedWrite<CreateRequest>> {
    create: W,
    unknown: UnknownCreateOutcome,
    published: oneshot::Receiver<CheckpointGeneration>,
    durability: CheckpointDurability,
}

impl<W> CreateIntentBarrier<W> {
    fn new(
        create: W,
        unknown: UnknownCreateOutcome,
        durability: CheckpointDurability,
    ) -> (Self, PendingCreateIntent) {
        let (sender, published) = oneshot::channel();
        (
            Self {
                create,
                unknown: unknown.clone(),
                published,
                durability,
            },
            PendingCreateIntent {
                unknown,
                published: sender,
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
            published: self.published,
            durability: self.durability,
        }
    }
}

impl CreateIntentBarrier<CreatePermit> {
    /// The sole production constructor of a durable create receipt.
    pub(super) async fn wait(
        mut self,
        shutdown: &ShutdownToken,
    ) -> Result<DurableCreate, CreateIntentError> {
        let generation = loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Err(CreateIntentError::Cancelled { resource_id: self.unknown.id().clone() }),
                published = &mut self.published => break published.map_err(|_| CreateIntentError::NotRecorded { resource_id: self.unknown.id().clone() })?,
                changed = self.durability.0.changed() => {
                    changed.map_err(|_| CreateIntentError::NotRecorded { resource_id: self.unknown.id().clone() })?;
                }
            }
        };
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Err(CreateIntentError::Cancelled { resource_id: self.unknown.id().clone() }),
                result = async {
                    let status = *self.durability.0.borrow_and_update();
                    if self.durability.0.has_changed().is_err() || status.failed_through >= generation {
                        return Err(CreateIntentError::NotRecorded { resource_id: self.unknown.id().clone() });
                    }
                    if status.durable >= generation {
                        return Ok(true);
                    }
                    self.durability.0.changed().await.map_err(|_| CreateIntentError::NotRecorded { resource_id: self.unknown.id().clone() })?;
                    Ok(false)
                } => if result? {
                    return Ok(DurableCreate { permit: self.create, unknown: self.unknown });
                }
            }
        }
    }
}

impl<S: Clone> ExecutionCheckpointSink<S> {
    pub(super) fn create_intent(
        &self,
        write: PreparedWrite<CreateRequest>,
    ) -> (CreateIntentBarrier, PendingCreateIntent) {
        let unknown = UnknownCreateOutcome::from_prepared_create(&write);
        CreateIntentBarrier::new(write, unknown, self.durability.clone())
    }
}

/// Dispatch fixtures still obtain their receipt through a barrier and a
/// simulated successful checkpoint acknowledgement.
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub fn durable_create_for_test(permit: CreatePermit) -> DurableCreate {
    let sink = ExecutionCheckpointSink::<crate::resource::ModuleSource>::new(drop);
    let unknown = UnknownCreateOutcome::from_prepared_create(permit.prepared_write());
    let (barrier, pending) = CreateIntentBarrier::new(permit, unknown, sink.durability.clone());
    let (mut accumulated, _) = super::ExecutionAccumulator::new(super::ExecutionResult::empty());
    accumulated.insert_create_intent(pending);
    accumulated.publish_if_dirty(&sink);
    futures::FutureExt::now_or_never(barrier.wait(&ShutdownToken::running()))
        .expect("fixture acknowledgement is ready")
        .expect("fixture checkpoint acknowledged")
}
