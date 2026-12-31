//! Cumulative apply checkpoints and per-record write acknowledgements.
use std::collections::HashSet;
use std::ops::Deref;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::Notify;

use super::{
    AcceptedRequest, CreateWriteback, EffectFailure, EffectFailureKind, ExecutionObserver,
    ExecutionResult, FailureEventContext, FailureReport, ImportOutcome, ProgressCounter,
    complete_create_for_writeback,
};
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
    guard: CreateRecordGuard,
    _written: WrittenCreate,
}

impl RecordedCreate {
    pub(crate) fn prepared_write(&self) -> &super::PreparedWrite<crate::provider::CreateRequest> {
        self.permit.prepared_write()
    }

    fn into_dispatched(self) -> DispatchedCreate {
        let Self {
            permit,
            guard,
            _written,
        } = self;
        let (cancellation, receiver) = crate::provider::CreateCallCancellationReporter::channel();
        // This consuming proof path alone transitions Recorded to Dispatched.
        // The guard cannot withdraw after this transition, including on drop.
        *guard
            .slot
            .progress
            .lock()
            .expect("create progress poisoned") = CreateProgress::Dispatched(receiver);
        DispatchedCreate {
            permit,
            slot: Arc::clone(&guard.slot),
            cancellation,
        }
    }

    /// Dispatch and classify this create through its single progress slot.
    pub async fn dispatch<P: HostProvider + ?Sized>(
        self,
        provider: &P,
    ) -> Result<CreateWriteback, HostCreateFailure> {
        let request = AcceptedRequest::from_prepared_create(
            self.prepared_write(),
            super::CreateProvenance::Fresh(Arc::clone(&self.guard.slot.record)),
        );
        dispatch_recorded_create(provider, self)
            .await
            .map(|outcome| {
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
    }

    #[cfg(test)]
    pub(super) fn target(&self) -> &ResourceId {
        self.permit.target()
    }
}

/// Owns withdrawal until the recorded permit is consumed by dispatch.
/// Keeping Drop on this field lets the permit and slot move without Options.
struct CreateRecordGuard {
    slot: Arc<CreateSlot>,
}

impl Drop for CreateRecordGuard {
    fn drop(&mut self) {
        self.slot.withdraw();
    }
}

/// A permit whose slot already owns the provider cancellation receiver.
/// Only the recorded dispatcher can construct this value.
pub(crate) struct DispatchedCreate {
    permit: crate::replacement::CreatePermit,
    slot: Arc<CreateSlot>,
    cancellation: crate::provider::CreateCallCancellationReporter,
}

impl DispatchedCreate {
    pub(crate) fn started_at(&self) -> &Timestamp {
        self.slot.record.started_at()
    }
    pub(crate) fn into_parts(
        self,
    ) -> (
        crate::replacement::CreatePermit,
        crate::provider::CreateCallCancellationReporter,
    ) {
        (self.permit, self.cancellation)
    }
}

/// Dispatch a prepared create and retain its desired values for every writeback result.
///
/// The recorded value atomically binds dispatch and cancellation reporting to
/// its slot before entering the provider. Callers cannot dispatch and forget
/// to register the cancellation receiver.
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
pub async fn dispatch_create_for_writeback<P: HostProvider + ?Sized>(
    provider: &P,
    recorded: RecordedCreate,
) -> Result<CreateWriteback, HostCreateFailure> {
    recorded.dispatch(provider).await
}

async fn dispatch_recorded_create<P: HostProvider + ?Sized>(
    provider: &P,
    recorded: RecordedCreate,
) -> Result<HostCreateOutcome, HostCreateFailure> {
    let dispatched = recorded.into_dispatched();
    let slot = Arc::clone(&dispatched.slot);
    let (permit, attempt) = crate::provider::CreateAttempt::from_dispatched(dispatched);
    let (request, prepared) = permit.into_write().into_parts();
    let writeback = super::CreateResultWriteback::fresh(prepared, Arc::clone(&slot.record));
    let id = request.resource().id.clone();
    let request_attributes = writeback.sent_attributes().as_set();
    let call = provider
        .mutation_log()
        .append(super::MutationOperation::Create, id.clone());
    let result = provider.create(&id, request, attempt).await;
    call.answered();
    let outcome = match result {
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
    };
    slot.settle(&outcome);
    outcome
}

/// Minted only by comparison against the written current instance.
struct WrittenCreate;

/// One synchronized value owns durability, dispatch and terminal classification.
enum CreateProgress {
    Recording {
        permit: Box<crate::replacement::CreatePermit>,
        written: Option<Result<WrittenCreate, CheckpointWriteError>>,
    },
    Recorded,
    Dispatched(crate::provider::CreateCallCancellationReceiver),
    Settled {
        outcome: CreateSettlement,
        cancellation: crate::provider::CreateCallCancellationReceiver,
    },
    Withdrawn,
}

impl CreateProgress {
    fn settle(&mut self, outcome: CreateSettlement) {
        let cancellation = match std::mem::replace(self, Self::Withdrawn) {
            Self::Dispatched(cancellation) | Self::Settled { cancellation, .. } => cancellation,
            _ => unreachable!("only a dispatched create can settle"),
        };
        *self = Self::Settled {
            outcome,
            cancellation,
        };
    }
}

enum CreateSettlement {
    NotCreated,
    Unknown,
    Reported,
}

pub(crate) struct CreateSlot {
    record: Arc<UnknownCreateOutcome>,
    progress: Mutex<CreateProgress>,
    changed: Notify,
}

impl CreateSlot {
    #[cfg(test)]
    pub(super) fn record(&self) -> &UnknownCreateOutcome {
        &self.record
    }

    fn withdraw(&self) {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(
            *progress,
            CreateProgress::Recording { .. } | CreateProgress::Recorded
        ) {
            *progress = CreateProgress::Withdrawn;
            self.changed.notify_one();
        }
    }

    fn settle(&self, outcome: &Result<HostCreateOutcome, HostCreateFailure>) {
        let settlement = match outcome {
            Err(failure) => match failure.kind() {
                crate::provider::HostCreateFailureKind::NoResource(_) => {
                    CreateSettlement::NotCreated
                }
                crate::provider::HostCreateFailureKind::OutcomeUnknown { .. } => {
                    CreateSettlement::Unknown
                }
                crate::provider::HostCreateFailureKind::IdentifierReported { .. }
                | crate::provider::HostCreateFailureKind::InFlight { .. } => {
                    CreateSettlement::Reported
                }
            },
            Ok(_) => CreateSettlement::Reported,
        };
        self.progress
            .lock()
            .expect("create progress poisoned")
            .settle(settlement);
    }

    fn has_replacement_outcome(&self) -> bool {
        matches!(
            *self.progress.lock().expect("create progress poisoned"),
            CreateProgress::Settled {
                outcome: CreateSettlement::Reported,
                ..
            }
        )
    }

    fn acknowledge(&self, result: Result<WrittenCreate, CheckpointWriteError>) {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        if let CreateProgress::Recording { written, .. } = &mut *progress
            && written.is_none()
        {
            *written = Some(result);
            self.changed.notify_one();
        }
    }

    fn pending_write(&self) -> bool {
        matches!(
            *self.progress.lock().expect("create progress poisoned"),
            CreateProgress::Recording { written: None, .. }
        )
    }

    /// Drain cancellation reports and retain only records still required by this slot.
    pub(super) fn reconcile(&self) -> bool {
        let mut progress = self.progress.lock().expect("create progress poisoned");
        let reports = match &*progress {
            CreateProgress::Dispatched(receiver) => receiver.drain(),
            _ => Vec::new(),
        };
        for report in reports {
            progress.settle(match report {
                crate::provider::CancelledCreateReport::NotCreated => CreateSettlement::NotCreated,
                crate::provider::CancelledCreateReport::OutcomeUnknown => {
                    // The status cannot replace this slot's original record.
                    CreateSettlement::Unknown
                }
            });
        }
        !matches!(
            &*progress,
            CreateProgress::Withdrawn
                | CreateProgress::Settled {
                    outcome: CreateSettlement::NotCreated,
                    ..
                }
        )
    }

    #[cfg(test)]
    pub(super) fn is_dispatched(&self) -> bool {
        matches!(
            *self.progress.lock().unwrap(),
            CreateProgress::Dispatched(_)
        )
    }
    #[cfg(test)]
    pub(super) fn is_settled(&self) -> bool {
        matches!(
            *self.progress.lock().unwrap(),
            CreateProgress::Settled { .. }
        )
    }

    #[cfg(test)]
    pub(crate) fn cancellation_reports(
        &self,
    ) -> Vec<(crate::provider::CancelledCreateReport, UnknownCreateOutcome)> {
        let reports = match &*self.progress.lock().expect("create progress poisoned") {
            CreateProgress::Dispatched(receiver)
            | CreateProgress::Settled {
                cancellation: receiver,
                ..
            } => receiver.drain(),
            _ => Vec::new(),
        };
        reports
            .into_iter()
            .map(|report| (report, self.record.as_ref().clone()))
            .collect()
    }
}

pub(super) struct RecordAcknowledgement {
    row: CreateRecordRow,
    slot: Weak<CreateSlot>,
}

impl RecordAcknowledgement {
    fn is_pending(&self) -> bool {
        self.slot.upgrade().is_some_and(|slot| slot.pending_write())
    }
    fn settle(&self, result: Result<WrittenCreate, CheckpointWriteError>) {
        if let Some(slot) = self.slot.upgrade() {
            slot.acknowledge(result);
        }
    }
}
impl Drop for RecordAcknowledgement {
    fn drop(&mut self) {
        self.settle(Err(CheckpointWriteError::new(CheckpointNotWritten)));
    }
}

pub(super) struct PendingRecordedCreate {
    guard: CreateRecordGuard,
}
impl PendingRecordedCreate {
    #[cfg(test)]
    pub(super) fn slot(&self) -> &Arc<CreateSlot> {
        &self.guard.slot
    }

    pub(super) fn delete_receipts(&self) -> Vec<super::input_discharge::DeleteDischargeReceipt> {
        let progress = self
            .guard
            .slot
            .progress
            .lock()
            .expect("create progress poisoned");
        match &*progress {
            CreateProgress::Recording { permit, .. } => permit.prepared_write().delete_receipts(),
            _ => Vec::new(),
        }
    }

    pub(super) async fn wait(self) -> Result<RecordedCreate, CheckpointWriteError> {
        let slot = Arc::clone(&self.guard.slot);
        loop {
            let changed = slot.changed.notified();
            let ready = {
                let mut progress = slot.progress.lock().expect("create progress poisoned");
                match std::mem::replace(&mut *progress, CreateProgress::Withdrawn) {
                    CreateProgress::Recording { permit, written } => match written {
                        Some(Ok(written)) => {
                            *progress = CreateProgress::Recorded;
                            Some(Ok((*permit, written)))
                        }
                        Some(Err(error)) => Some(Err(error)),
                        None => {
                            *progress = CreateProgress::Recording {
                                permit,
                                written: None,
                            };
                            None
                        }
                    },
                    other => {
                        *progress = other;
                        Some(Err(CheckpointWriteError::new(CheckpointNotWritten)))
                    }
                }
            };
            if let Some(ready) = ready {
                drop(changed);
                let (permit, written) = ready?;
                return Ok(RecordedCreate {
                    permit,
                    guard: self.guard,
                    _written: written,
                });
            }
            changed.await;
        }
    }
}
/// The accumulator's single entry for an initial create, including publication ownership.
pub(super) struct CreateEntry {
    pub(super) slot: Arc<CreateSlot>,
    acknowledgement: Weak<RecordAcknowledgement>,
    unpublished: Option<Arc<RecordAcknowledgement>>,
}
impl CreateEntry {
    pub(super) fn register(
        permit: crate::replacement::CreatePermit,
    ) -> (Self, PendingRecordedCreate) {
        let record = Arc::new(UnknownCreateOutcome::from_prepared_create(
            permit.prepared_write(),
        ));
        let slot = Arc::new(CreateSlot {
            record,
            progress: Mutex::new(CreateProgress::Recording {
                permit: Box::new(permit),
                written: None,
            }),
            changed: Notify::new(),
        });
        let acknowledgement = Arc::new(RecordAcknowledgement {
            row: CreateRecordRow::from_record(&slot.record),
            slot: Arc::downgrade(&slot),
        });
        let pending = PendingRecordedCreate {
            guard: CreateRecordGuard {
                slot: Arc::clone(&slot),
            },
        };
        (
            Self {
                slot,
                acknowledgement: Arc::downgrade(&acknowledgement),
                unpublished: Some(acknowledgement),
            },
            pending,
        )
    }
    pub(super) fn acknowledgement(&self) -> Option<Arc<RecordAcknowledgement>> {
        self.acknowledgement
            .upgrade()
            .filter(|ack| ack.is_pending())
    }
    pub(super) fn published(&mut self) {
        self.unpublished = None;
    }
}

pub(super) enum AccumulatedApplied {
    Settled(Box<super::Applied>),
    Create(CreateEntry),
}
impl AccumulatedApplied {
    pub(super) fn snapshot(&self) -> super::Applied {
        match self {
            Self::Settled(applied) => applied.as_ref().clone(),
            Self::Create(entry) => {
                super::Applied::CreateOutcomeUnknown(entry.slot.record.as_ref().clone())
            }
        }
    }

    /// Ordinary effect outcomes cannot erase a live or unanswered create record.
    pub(super) fn retains_record(&self, next: &super::Applied) -> bool {
        match self {
            Self::Create(entry) => {
                !entry.slot.has_replacement_outcome()
                    || matches!(next, super::Applied::CreateOutcomeUnknown(_))
            }
            Self::Settled(applied) => matches!(
                (applied.as_ref(), next),
                (
                    super::Applied::CreateOutcomeUnknown(_),
                    super::Applied::CreateOutcomeUnknown(_)
                )
            ),
        }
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
    /// A mark covered by the complete document is confirmed after the write
    /// receipt and before any acknowledgement is settled.
    ///
    /// The writer receives a shared reference and cannot mutate the document.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::{executor::{CreateRecordRows, ExecutionCheckpoint}, state_document::StateWritten};
    /// async fn cannot_mutate_document<D: CreateRecordRows>(checkpoint: &ExecutionCheckpoint, document: &D) {
    ///     let _ = checkpoint.commit(document, None, |document| {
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
    ///     let _ = checkpoint.commit(document, None, |_| {
    ///         std::future::ready(Ok::<(), std::io::Error>(()))
    ///     }).await;
    /// }
    /// ```
    pub async fn commit<'d, D, E, Fut>(
        &self,
        document: &'d D,
        covered: Option<&super::MutationMark>,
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
        // Confirm covered mutations before waking any create that may dispatch
        // and panic as soon as its record acknowledgement becomes ready.
        if let Some(mark) = covered {
            mark.confirm(&receipt);
        }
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
/// use carina_core::{effect::ImportEffect, executor::{ExecutionWriteback, ImportOutcome, ExecutionObserver, ProgressCounter}, resource::ModuleSource};
/// fn import_cannot_publish_after_finish(mut owner: ExecutionWriteback, import: ImportEffect<'_, ModuleSource>, outcome: ImportOutcome, observer: &dyn ExecutionObserver, counter: &ProgressCounter) {
///     let _ = owner.finish();
///     owner.record_import_outcome(import, outcome, observer, counter);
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
        import: crate::effect::ImportEffect<'_, S>,
        outcome: ImportOutcome,
        observer: &dyn ExecutionObserver<S>,
        counter: &ProgressCounter,
    ) {
        let effect = import.effect();
        let outcome = match outcome {
            ImportOutcome::Imported(state) if effect.resource_id() != &state.id => {
                ImportOutcome::Failed(EffectFailureKind::message(format!(
                    "provider returned import outcome for {} instead of {}",
                    state.id,
                    effect.resource_id(),
                )))
            }
            outcome => outcome,
        };
        match outcome {
            ImportOutcome::Imported(state) => {
                self.result
                    .applied_states
                    .insert(state.id.clone(), super::Applied::Imported(state));
                self.result.success_count += 1;
                counter.emit_terminal(|_| {});
            }
            ImportOutcome::Failed(kind) => counter.emit_terminal(|progress| {
                self.result.failure_sink().record(
                    observer,
                    FailureReport::Effect {
                        effect,
                        kind,
                        context: FailureEventContext {
                            recovery: None,
                            duration: crate::provider_call_time::ProviderCallTime::not_called(),
                            progress,
                        },
                    },
                );
            }),
            ImportOutcome::Interrupted => return,
        }
        self.publisher
            .publish_checkpoint(ExecutionCheckpoint::from_cumulative(
                self.result.clone(),
                Vec::new(),
            ));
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
    let waiting = accumulator
        .record_create(permit)
        .expect("fixture create entry must be vacant");
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    let recorded = waiting.wait().await.expect("fixture record was written");
    recorded.dispatch(provider).await
}

#[cfg(all(any(test, feature = "test-utils"), not(target_arch = "wasm32")))]
pub(crate) fn dispatch_fixture_create_outcome<'a, P: HostProvider + ?Sized>(
    provider: &'a P,
    permit: crate::replacement::CreatePermit,
) -> (
    impl std::future::Future<Output = Result<HostCreateOutcome, HostCreateFailure>> + 'a,
    crate::test_utils::prepared_write::CreateCancellationFixture,
) {
    let (mut accumulator, _) =
        super::ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let waiting = accumulator
        .record_create(permit)
        .expect("fixture create entry must be vacant");
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    // The fixture sink acknowledges synchronously before the waiter is polled.
    let recorded = crate::test_utils::provider_text::block_on(waiting.wait())
        .expect("fixture record was written");
    let cancellation = crate::test_utils::prepared_write::CreateCancellationFixture::new(
        Arc::clone(&recorded.guard.slot),
    );
    (dispatch_recorded_create(provider, recorded), cancellation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn create_entry() -> (CreateEntry, PendingRecordedCreate) {
        let resource = crate::resource::Resource::with_provider("mock", "test", "poisoned", None);
        CreateEntry::register(crate::test_utils::prepared_write::create_permit(&resource))
    }

    fn poison_progress(slot: &CreateSlot) {
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _progress = slot.progress.lock().unwrap();
                panic!("poison create progress for the Drop regression test");
            }))
            .is_err()
        );
        assert!(slot.progress.is_poisoned());
    }

    #[test]
    fn create_record_guard_drop_recovers_poisoned_progress() {
        let (entry, pending) = create_entry();
        poison_progress(&entry.slot);
        let dropped = catch_unwind(AssertUnwindSafe(|| drop(pending)));
        let withdrawn = matches!(
            *entry
                .slot
                .progress
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            CreateProgress::Withdrawn
        );
        // Remaining fixture destructors must also be safe if an assertion fails.
        entry.slot.progress.clear_poison();
        assert!(dropped.is_ok(), "dropping the create guard must not panic");
        assert!(withdrawn, "the unsent create must still be withdrawn");
    }

    #[test]
    fn record_acknowledgement_drop_recovers_poisoned_progress() {
        let (mut entry, pending) = create_entry();
        let acknowledgement = entry.unpublished.take().unwrap();
        poison_progress(&entry.slot);
        let dropped = catch_unwind(AssertUnwindSafe(|| drop(acknowledgement)));
        let rejected = matches!(
            &*entry
                .slot
                .progress
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            CreateProgress::Recording {
                written: Some(Err(_)),
                ..
            }
        );
        entry.slot.progress.clear_poison();
        drop(pending);
        assert!(
            dropped.is_ok(),
            "dropping the acknowledgement must not panic"
        );
        assert!(rejected, "the unwritten create must still be rejected");
    }
}
