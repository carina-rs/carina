//! Cumulative apply checkpoints and per-record write acknowledgements.
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::oneshot;

use super::{
    ExecutionObserver, ExecutionResult, FailureEventContext, FailureReport, ImportOutcome,
    ProgressInfo,
};
use crate::effect::Effect;
use crate::provider::{Timestamp, UnknownCreateOutcome};
use crate::resource::{ModuleSource, ResourceId};
use crate::state_document::CurrentInstance;

/// Internal identity extracted from an outcome-unknown current instance.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CreateRecordRow {
    id: ResourceId,
    started_at: Timestamp,
}

impl CreateRecordRow {
    fn from_record(record: &UnknownCreateOutcome) -> Self {
        Self {
            id: record.id().clone(),
            started_at: record.started_at().clone(),
        }
    }
    fn from_current(id: ResourceId, current: &CurrentInstance) -> Option<Self> {
        match current {
            CurrentInstance::CreateOutcomeUnknown { unknown } => Some(Self {
                id,
                started_at: unknown.started_at().clone(),
            }),
            _ => None,
        }
    }
}

/// The original state-write error remains available through `Error::source`.
#[derive(Clone, Debug, thiserror::Error)]
#[error("create record write failed")] // error-chain: caller-renders-sources
pub struct CheckpointWriteError {
    #[source]
    source: SharedWriteCause,
}

#[derive(Clone, Debug)]
struct SharedWriteCause(Arc<dyn std::error::Error + Send + Sync>);

// Dereference to the original error so #[source] exposes its concrete type
// directly, without adding a second node that displays the same cause.
impl Deref for SharedWriteCause {
    type Target = dyn std::error::Error + Send + Sync + 'static;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref()
    }
}

impl CheckpointWriteError {
    pub fn new(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self {
            source: SharedWriteCause(Arc::new(error)),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("state saver stopped without writing the create record")]
struct CheckpointNotWritten;

#[derive(Debug, thiserror::Error)]
#[error(
    "written state has no matching create_outcome_unknown record for {id} started at {started_at}"
)]
struct MissingCreateRecord {
    id: ResourceId,
    started_at: String,
}

/// The exact create permit together with proof that its record was written.
/// Neither part can be substituted or extracted through the public API.
///
/// There is no public proof constructor.
///
/// ```compile_fail,E0599
/// use carina_core::executor::RecordedCreate;
/// let _ = RecordedCreate::new();
/// ```
///
/// A scheduler permit cannot dispatch a create without the write proof.
///
/// ```compile_fail,E0308
/// use carina_core::{executor::dispatch_create_for_writeback, provider::HostProvider, replacement::CreatePermit};
/// fn create_cannot_dispatch_without_recorded_proof(provider: &dyn HostProvider, permit: CreatePermit) {
///     let _ = dispatch_create_for_writeback(provider, permit);
/// }
/// ```
pub struct RecordedCreate {
    permit: crate::replacement::CreatePermit,
    _written: WrittenCreate,
}

impl RecordedCreate {
    pub(super) fn into_permit(self) -> crate::replacement::CreatePermit {
        self.permit
    }
    pub(super) fn prepared_write(&self) -> &super::PreparedWrite<crate::provider::CreateRequest> {
        self.permit.prepared_write()
    }
}

/// Minted only by comparison against the written current instance.
struct WrittenCreate;

pub(super) struct RecordAcknowledgement {
    row: CreateRecordRow,
    sender: Mutex<Option<oneshot::Sender<Result<WrittenCreate, CheckpointWriteError>>>>,
}

impl RecordAcknowledgement {
    fn is_pending(&self) -> bool {
        self.sender
            .lock()
            .expect("create acknowledgement poisoned")
            .is_some()
    }
    fn settle(&self, result: Result<WrittenCreate, CheckpointWriteError>) {
        if let Some(sender) = self
            .sender
            .lock()
            .expect("create acknowledgement poisoned")
            .take()
        {
            let _ = sender.send(result);
        }
    }
}

impl Drop for RecordAcknowledgement {
    fn drop(&mut self) {
        self.settle(Err(CheckpointWriteError::new(CheckpointNotWritten)));
    }
}

pub(super) struct PendingRecordedCreate {
    permit: crate::replacement::CreatePermit,
    receiver: oneshot::Receiver<Result<WrittenCreate, CheckpointWriteError>>,
}

impl PendingRecordedCreate {
    pub(super) fn prepared_write(&self) -> &super::PreparedWrite<crate::provider::CreateRequest> {
        self.permit.prepared_write()
    }

    pub(super) async fn wait(self) -> Result<RecordedCreate, CheckpointWriteError> {
        let written = self
            .receiver
            .await
            .unwrap_or_else(|_| Err(CheckpointWriteError::new(CheckpointNotWritten)))?;
        Ok(RecordedCreate {
            permit: self.permit,
            _written: written,
        })
    }
}

/// One indivisible cumulative result, obtainable from an executor checkpoint.
/// Its read-only projection cannot be constructed from a caller's result.
pub struct CheckpointResult<S = ModuleSource> {
    result: ExecutionResult<S>,
}

impl<S> Deref for CheckpointResult<S> {
    type Target = ExecutionResult<S>;
    fn deref(&self) -> &Self::Target {
        &self.result
    }
}

/// The saver's input, made only from the executor's cumulative result.
///
/// ```compile_fail,E0599
/// use carina_core::executor::{ExecutionCheckpoint, ExecutionResult};
/// fn saver_cannot_construct_checkpoint(result: ExecutionResult) {
///     let _ = ExecutionCheckpoint::new(result);
/// }
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::executor::{ExecutionCheckpoint, ExecutionResult};
/// fn arbitrary_result_cannot_become_saver_input(result: ExecutionResult) -> ExecutionCheckpoint {
///     result.into()
/// }
/// ```
///
/// Raw timestamps cannot stand in for current instances from the written state.
///
/// ```compile_fail,E0271
/// use carina_core::{executor::ExecutionCheckpoint, provider::Timestamp, resource::ResourceId};
/// fn raw_pairs_are_not_written_rows(checkpoint: &ExecutionCheckpoint, id: ResourceId, started_at: Timestamp) {
///     checkpoint.acknowledge_written([(id, started_at)]).unwrap();
/// }
/// ```
pub struct ExecutionCheckpoint<S = ModuleSource> {
    result: CheckpointResult<S>,
    acknowledgements: Vec<Arc<RecordAcknowledgement>>,
}

impl<S> ExecutionCheckpoint<S> {
    pub(super) fn from_cumulative(
        result: ExecutionResult<S>,
        acknowledgements: Vec<Arc<RecordAcknowledgement>>,
    ) -> Self {
        Self {
            result: CheckpointResult { result },
            acknowledgements,
        }
    }
    pub fn result(&self) -> &CheckpointResult<S> {
        &self.result
    }

    /// Read the unknown-create identities from the written current instances,
    /// compare them with this checkpoint, then settle each waiter.
    /// Missing rows reject their creates; matching rows alone mint dispatch proofs.
    pub fn acknowledge_written<'a>(
        &self,
        rows: impl IntoIterator<Item = (ResourceId, &'a CurrentInstance)>,
    ) -> Result<(), CheckpointWriteError> {
        let rows: HashSet<_> = rows
            .into_iter()
            .filter_map(|(id, current)| CreateRecordRow::from_current(id, current))
            .collect();
        let mut failure = None;
        for acknowledgement in &self.acknowledgements {
            if rows.contains(&acknowledgement.row) {
                acknowledgement.settle(Ok(WrittenCreate));
            } else {
                let error = CheckpointWriteError::new(MissingCreateRecord {
                    id: acknowledgement.row.id.clone(),
                    started_at: acknowledgement.row.started_at.as_str().to_owned(),
                });
                acknowledgement.settle(Err(error.clone()));
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub fn reject(&self, error: CheckpointWriteError) {
        for acknowledgement in &self.acknowledgements {
            acknowledgement.settle(Err(error.clone()));
        }
    }
}

impl<S> Deref for ExecutionCheckpoint<S> {
    type Target = CheckpointResult<S>;
    fn deref(&self) -> &Self::Target {
        &self.result
    }
}

impl<S> std::fmt::Debug for ExecutionCheckpoint<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionCheckpoint")
            .field("success_count", &self.success_count)
            .field("failure_count", &self.failure_count())
            .finish_non_exhaustive()
    }
}

/// Non-blocking handoff of executor-owned cumulative checkpoints.
pub struct ExecutionCheckpointSink<S = ModuleSource> {
    publish: Box<dyn Fn(Arc<ExecutionCheckpoint<S>>) + Send + Sync>,
}

impl<S: Clone> ExecutionCheckpointSink<S> {
    pub fn new(publish: impl Fn(Arc<ExecutionCheckpoint<S>>) + Send + Sync + 'static) -> Self {
        Self {
            publish: Box::new(publish),
        }
    }
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    /// Test sink that simulates a successful write of the whole checkpoint.
    pub fn noop() -> Self
    where
        S: 'static,
    {
        Self::new(|checkpoint| {
            crate::test_utils::acknowledge_checkpoint(&checkpoint)
                .expect("fixture checkpoint contains its records");
        })
    }
    pub(super) fn publish_checkpoint(&self, checkpoint: ExecutionCheckpoint<S>) {
        (self.publish)(Arc::new(checkpoint));
    }
}

impl<S> std::fmt::Debug for ExecutionCheckpointSink<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionCheckpointSink")
            .finish_non_exhaustive()
    }
}

/// The single owner of the cumulative result and its publisher during imports.
///
/// ```compile_fail,E0599
/// use carina_core::executor::{ExecutionResult, ExecutionWriteback};
/// fn import_cannot_publish_another_result(owner: &mut ExecutionWriteback, other: ExecutionResult) { owner.publish(&other); }
/// ```
///
/// ```compile_fail,E0599
/// use carina_core::executor::ExecutionWriteback;
/// fn import_cannot_clone_result_owner(owner: ExecutionWriteback) { let _ = owner.clone(); }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::executor::ExecutionWriteback;
/// fn import_cannot_extract_publisher(owner: ExecutionWriteback) { let _ = owner.publisher; }
/// ```
///
/// ```compile_fail,E0382
/// use carina_core::{effect::Effect, executor::{ExecutionWriteback, ImportOutcome, ExecutionObserver, ProgressInfo}};
/// fn import_cannot_publish_after_finish(mut owner: ExecutionWriteback, effect: &Effect, outcome: ImportOutcome, observer: &dyn ExecutionObserver, progress: ProgressInfo) {
///     let _ = owner.finish();
///     owner.record_import_outcome(effect, outcome, observer, progress);
/// }
/// ```
pub struct ExecutionWriteback<S = ModuleSource> {
    pub(super) result: ExecutionResult<S>,
    publisher: ExecutionCheckpointSink<S>,
}

impl<S> ExecutionWriteback<S> {
    pub(super) fn from_execution(
        result: ExecutionResult<S>,
        publisher: ExecutionCheckpointSink<S>,
    ) -> Self {
        Self { result, publisher }
    }
    pub fn result(&self) -> &ExecutionResult<S> {
        &self.result
    }
    pub fn finish(self) -> ExecutionCheckpoint<S> {
        ExecutionCheckpoint::from_cumulative(self.result, Vec::new())
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn into_result_for_test(self) -> ExecutionResult<S> {
        self.result
    }
}

impl<S: Clone> ExecutionWriteback<S> {
    pub fn record_import_outcome(
        &mut self,
        effect: &Effect<S>,
        outcome: ImportOutcome,
        observer: &dyn ExecutionObserver<S>,
        progress: ProgressInfo,
    ) {
        assert!(
            matches!(effect, Effect::Import { .. }),
            "only import outcomes can mutate the writeback owner"
        );
        match outcome {
            ImportOutcome::Imported(state) => {
                assert_eq!(
                    effect.resource_id(),
                    &state.id,
                    "import outcome belongs to another resource"
                );
                self.result
                    .applied_states
                    .insert(state.id.clone(), super::Applied::Imported(state));
                self.result.success_count += 1;
            }
            ImportOutcome::Failed(kind) => self.result.failure_sink().record(
                observer,
                FailureReport::Effect {
                    effect,
                    kind,
                    context: FailureEventContext {
                        recovery: None,
                        duration: std::time::Duration::ZERO,
                        progress,
                    },
                },
            ),
            ImportOutcome::Interrupted => return,
        }
        self.publisher
            .publish_checkpoint(ExecutionCheckpoint::from_cumulative(
                self.result.clone(),
                Vec::new(),
            ));
    }
}

#[derive(Default)]
pub(super) struct CreateAcknowledgements {
    published: HashMap<ResourceId, Weak<RecordAcknowledgement>>,
    unpublished: Vec<Arc<RecordAcknowledgement>>,
}

impl CreateAcknowledgements {
    pub(super) fn register(
        &mut self,
        permit: crate::replacement::CreatePermit,
    ) -> (UnknownCreateOutcome, PendingRecordedCreate) {
        let record = UnknownCreateOutcome::from_prepared_create(permit.prepared_write());
        let (sender, receiver) = oneshot::channel();
        let acknowledgement = Arc::new(RecordAcknowledgement {
            row: CreateRecordRow::from_record(&record),
            sender: Mutex::new(Some(sender)),
        });
        self.published
            .insert(record.id().clone(), Arc::downgrade(&acknowledgement));
        self.unpublished.push(acknowledgement);
        (record, PendingRecordedCreate { permit, receiver })
    }
    #[allow(clippy::iter_over_hash_type)] // Sorted immediately after collection.
    pub(super) fn for_checkpoint(&self) -> Vec<Arc<RecordAcknowledgement>> {
        let mut acknowledgements: Vec<_> = self
            .published
            .values()
            .filter_map(Weak::upgrade)
            .filter(|ack| ack.is_pending())
            .collect();
        acknowledgements.sort_by_key(|ack| ack.row.id.to_string());
        acknowledgements
    }
    pub(super) fn published(&mut self) {
        self.unpublished.clear();
    }
    pub(super) fn remove(&mut self, id: &ResourceId) {
        self.published.remove(id);
        self.unpublished.retain(|ack| &ack.row.id != id);
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn checkpoint_for_test<S>(result: ExecutionResult<S>) -> ExecutionCheckpoint<S> {
    ExecutionCheckpoint::from_cumulative(result, Vec::new())
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn writeback_for_test<S>(
    result: ExecutionResult<S>,
    sink: ExecutionCheckpointSink<S>,
) -> ExecutionWriteback<S> {
    ExecutionWriteback::from_execution(result, sink)
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) async fn dispatch_fixture_create<P: crate::provider::HostProvider + ?Sized>(
    provider: &P,
    permit: crate::replacement::CreatePermit,
) -> Result<super::CreateWriteback, crate::provider::HostCreateFailure> {
    let (mut accumulator, _) =
        super::ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let waiting = accumulator.record_create(permit);
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    let recorded = waiting.wait().await.expect("fixture record was written");
    let (create, cancellation) = super::dispatch_create_for_writeback(provider, recorded);
    let _cancellation = cancellation;
    create.await
}
