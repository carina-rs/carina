//! Cumulative apply checkpoints and per-record write acknowledgements.
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::oneshot;

use super::{
    AcceptedRequest, CreateWriteback, EffectFailure, EffectFailureKind, ExecutionObserver,
    ExecutionResult, FailureEventContext, FailureReport, ImportOutcome, ProgressInfo,
    complete_create_for_writeback,
};
use crate::effect::Effect;
use crate::provider::{
    HostCreateFailure, HostCreateOutcome, HostError, HostProvider, Timestamp, UnknownCreateOutcome,
};
use crate::resource::{ModuleSource, ResourceId};
use crate::state_document::{CurrentInstance, StateWritten};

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
///
/// There is no dispatcher that accepts an unrecorded permit.
///
/// ```compile_fail,E0432
/// use carina_core::executor::dispatch_create;
/// ```
pub struct RecordedCreate {
    permit: crate::replacement::CreatePermit,
    _written: WrittenCreate,
}

impl RecordedCreate {
    pub(crate) fn into_permit(self) -> crate::replacement::CreatePermit {
        self.permit
    }
    pub(crate) fn prepared_write(&self) -> &super::PreparedWrite<crate::provider::CreateRequest> {
        self.permit.prepared_write()
    }
}

/// Dispatch a prepared create and retain its desired values for every writeback result.
///
/// Core mints the initial-attempt witness and cancellation receiver during
/// dispatch. The supervising caller must retain the receiver until the returned
/// future settles. Executor-owned abandonment paths drain it before saving
/// the cancellation classification.
/// A caller cannot replace the admitted request, even at the same identity:
///
/// ```compile_fail,E0061
/// use carina_core::{executor::{dispatch_create_for_writeback, RecordedCreate}, provider::HostProvider, replacement::CreatePermit};
/// fn create_dispatch_rejects_a_permit_for_another_target(provider: &dyn HostProvider, recorded: RecordedCreate, other: CreatePermit) {
///     let _ = dispatch_create_for_writeback(provider, recorded, other);
/// }
/// ```
///
/// Raw resource IDs cannot authorize a create, including a replacement:
///
/// ```compile_fail,E0308
/// use carina_core::{executor::dispatch_create_for_writeback, provider::HostProvider, resource::ResourceId};
/// fn bypass(provider: &dyn HostProvider, target: &ResourceId) {
///     let _ = dispatch_create_for_writeback(provider, target);
/// }
/// ```
/// The former raw dispatch shape cannot bypass either admission check:
///
/// ```compile_fail,E0061
/// use carina_core::{executor::dispatch_create_for_writeback, provider::{CreateRequest, HostProvider}, resource::ResourceId};
/// fn bypass(provider: &dyn HostProvider, id: &ResourceId, request: CreateRequest) {
///     let _ = dispatch_create_for_writeback(provider, id, request);
/// }
/// ```
///
/// A discharged request alone cannot bypass scheduler readiness:
///
/// ```compile_fail,E0308
/// use carina_core::{executor::{dispatch_create_for_writeback, PreparedWrite}, provider::{CreateRequest, HostProvider}};
/// fn bypass(provider: &dyn HostProvider, discharged: PreparedWrite<CreateRequest>) {
///     let _ = dispatch_create_for_writeback(provider, discharged);
/// }
/// ```
///
/// Preparing and checking a raw request cannot manufacture scheduler readiness:
///
/// ```compile_fail,E0277
/// use carina_core::{
///     executor::{prepare_create_request, ProviderPreparationContext},
///     replacement::CreatePermit, resource::Resource,
/// };
/// async fn bypass(raw: Resource, context: &ProviderPreparationContext<'_>) -> CreatePermit {
///     let request = prepare_create_request(raw, context).await.unwrap();
///     request.into()
/// }
/// ```
pub fn dispatch_create_for_writeback<'a, P: HostProvider + ?Sized>(
    provider: &'a P,
    recorded: RecordedCreate,
) -> (
    impl std::future::Future<Output = Result<CreateWriteback, HostCreateFailure>> + 'a,
    crate::provider::CreateCallCancellationReceiver,
) {
    let (create, request, cancellation) = dispatch_recorded_create(provider, recorded);
    (
        async move {
            create.await.map(|outcome| {
                let identifier = outcome.identifier().clone();
                let (state, request, diagnostic, read_back_end) =
                    complete_create_for_writeback(outcome, request);
                CreateWriteback {
                    identifier,
                    state,
                    request,
                    diagnostic,
                    read_back_end,
                }
            })
        },
        cancellation,
    )
}

fn dispatch_recorded_create<'a, P: HostProvider + ?Sized>(
    provider: &'a P,
    recorded: RecordedCreate,
) -> (
    impl std::future::Future<Output = Result<HostCreateOutcome, HostCreateFailure>> + 'a,
    AcceptedRequest,
    crate::provider::CreateCallCancellationReceiver,
) {
    let request = AcceptedRequest::from_prepared_create(recorded.prepared_write());
    let (reporter, cancellation) = crate::provider::CreateCallCancellationReporter::channel();
    let create = async move {
        let (permit, attempt) = crate::provider::CreateAttempt::from_recorded(recorded, reporter);
        let (request, writeback) = permit.into_write().into_parts();
        let id = request.resource().id.clone();
        let request_attributes = writeback.sent_attributes().as_set();
        match provider.create(&id, request, attempt).await {
            Ok(outcome) => Ok(outcome),
            Err(failure) => match failure.into_kind() {
                crate::provider::CreateFailureKind::OutcomeUnknown { unknown, error } => Err(
                    HostCreateFailure::outcome_unknown_at_dispatch(unknown, error),
                ),
                crate::provider::CreateFailureKind::IdentifierReported { identified, error } => {
                    let (identified, valid) = identified.validate_request_sent(request_attributes);
                    let identified = identified.into_writeback(writeback);
                    let error = if valid {
                        error
                    } else {
                        HostError::internal_caused_by(
                            "provider returned sent attributes outside the checked create request",
                            error,
                        )
                        .for_resource(id.clone())
                    };
                    Err(HostCreateFailure::identifier_reported(identified, error))
                }
                crate::provider::CreateFailureKind::InFlight { pending, error } => {
                    let (pending, valid) = pending.validate_fresh_sent(request_attributes);
                    let pending = pending.into_writeback(writeback);
                    let error = if valid {
                        error
                    } else {
                        HostError::internal_caused_by(
                            "provider returned sent attributes outside the checked create request",
                            error,
                        )
                        .for_resource(id.clone())
                    };
                    Err(HostCreateFailure::in_flight(pending, error))
                }
                crate::provider::CreateFailureKind::NoResource(error) => {
                    Err(HostCreateFailure::not_created_at_dispatch(error))
                }
            },
        }
    };
    (create, request, cancellation)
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

/// Enumerates current rows from the document supplied to a checkpoint write.
/// Core selects the outcome-unknown rows that match its outstanding records.
pub trait CreateRecordRows {
    fn create_record_rows(&self) -> impl Iterator<Item = (ResourceId, &CurrentInstance)>;
}

/// A document whose write completed successfully through a checkpoint commit.
/// Its fields are private, and it cannot be cloned or serialized.
///
/// ```compile_fail,E0451
/// use carina_core::{executor::Written, state_document::StateWritten};
/// fn forge<D>(document: &D) -> Written<'_, D> {
///     Written { document, _receipt: StateWritten }
/// }
/// ```
///
/// ```compile_fail,E0599
/// use carina_core::executor::Written;
/// fn duplicate<D>(written: Written<'_, D>) {
///     let _ = written.clone();
/// }
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::executor::Written;
/// fn serialize<D>(written: Written<'_, D>) {
///     let _ = serde_json::to_string(&written);
/// }
/// ```
pub struct Written<'d, D: ?Sized> {
    document: &'d D,
    _receipt: StateWritten,
}

impl<D: ?Sized> std::fmt::Debug for Written<'_, D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Written").finish_non_exhaustive()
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
/// Separate rows cannot acknowledge a create without committing their document.
///
/// ```compile_fail,E0599
/// use carina_core::{executor::ExecutionCheckpoint, resource::ResourceId, state_document::CurrentInstance};
/// fn rows_cannot_acknowledge(checkpoint: &ExecutionCheckpoint, id: ResourceId, current: &CurrentInstance) {
///     checkpoint.acknowledge_written([(id, current)]).unwrap();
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

    /// Write one immutable document, then compare its create records with this
    /// checkpoint. Only a completed write containing a matching row can mint
    /// a dispatch proof; write errors and missing records reject their waiters.
    ///
    /// The writer receives a shared reference and cannot mutate the document.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::{executor::{CreateRecordRows, ExecutionCheckpoint}, state_document::StateWritten};
    /// async fn cannot_mutate_document<D: CreateRecordRows>(checkpoint: &ExecutionCheckpoint, document: &D) {
    ///     let _ = checkpoint.commit(document, |document| {
    ///         let _: &mut D = document;
    ///         std::future::ready(Ok::<_, std::io::Error>(StateWritten))
    ///     }).await;
    /// }
    /// ```
    ///
    /// A unit-valued success cannot stand in for a backend write receipt.
    ///
    /// ```compile_fail,E0271
    /// use carina_core::executor::{CreateRecordRows, ExecutionCheckpoint};
    /// async fn no_receipt<D: CreateRecordRows>(checkpoint: &ExecutionCheckpoint, document: &D) {
    ///     let _ = checkpoint.commit(document, |_| {
    ///         std::future::ready(Ok::<(), std::io::Error>(()))
    ///     }).await;
    /// }
    /// ```
    pub async fn commit<'d, D, E, Fut>(
        &self,
        document: &'d D,
        write: impl FnOnce(&'d D) -> Fut,
    ) -> Result<Written<'d, D>, CheckpointWriteError>
    where
        D: CreateRecordRows + ?Sized,
        E: std::error::Error + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<StateWritten, E>>,
    {
        let receipt = match write(document).await {
            Ok(receipt) => receipt,
            Err(error) => {
                let error = CheckpointWriteError::new(error);
                self.reject(error.clone());
                return Err(error);
            }
        };
        let written = Written {
            document,
            _receipt: receipt,
        };
        let rows: HashSet<_> = written
            .document
            .create_record_rows()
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
        match failure {
            Some(error) => Err(error),
            None => Ok(written),
        }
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
    result: ExecutionResult<S>,
    publisher: ExecutionCheckpointSink<S>,
}

impl<S> ExecutionWriteback<S> {
    pub(super) fn from_execution(
        result: ExecutionResult<S>,
        publisher: ExecutionCheckpointSink<S>,
    ) -> Self {
        Self { result, publisher }
    }
    pub(super) fn record_type_check_diagnostics(
        &mut self,
        diagnostics: Vec<crate::validation::deferred_types::ProviderTypeCheckDiagnostic>,
    ) {
        let result = &mut self.result;
        for diagnostic in diagnostics {
            let message = match diagnostic {
                crate::validation::deferred_types::ProviderTypeCheckDiagnostic::Deferred(warning)
                | crate::validation::deferred_types::ProviderTypeCheckDiagnostic::UnsettledLoadedCheck(warning) => warning.into_warning().message,
            };
            if !result
                .failures
                .failures
                .iter()
                .any(|failure| failure.kind.to_string().contains(&message))
            {
                result.failures.failures.push(EffectFailure {
                    endpoint: None,
                    kind: EffectFailureKind::message(message),
                });
            }
        }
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
    let (create, cancellation) = dispatch_create_for_writeback(provider, recorded);
    let _cancellation = cancellation;
    create.await
}

#[cfg(all(any(test, feature = "test-utils"), not(target_arch = "wasm32")))]
pub(crate) fn dispatch_fixture_create_outcome<'a, P: HostProvider + ?Sized>(
    provider: &'a P,
    permit: crate::replacement::CreatePermit,
) -> (
    impl std::future::Future<Output = Result<HostCreateOutcome, HostCreateFailure>> + 'a,
    crate::provider::CreateCallCancellationReceiver,
) {
    let (mut accumulator, _) =
        super::ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let waiting = accumulator.record_create(permit);
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    // The fixture sink acknowledges synchronously before the waiter is polled.
    let recorded = crate::test_utils::provider_text::block_on(waiting.wait())
        .expect("fixture record was written");
    let (create, _request, cancellation) = dispatch_recorded_create(provider, recorded);
    (create, cancellation)
}
