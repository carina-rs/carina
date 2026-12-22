//! Plan executor - Executes a Plan by dispatching Effects to a Provider.
//!
//! This module contains the core execution logic extracted from the CLI apply command.
//! It uses an `ExecutionObserver` trait for UI separation, allowing the CLI to provide
//! colored progress output while keeping the execution logic testable.
//!
//! ## Module structure
//!
//! - `basic`: Single-effect execution (Create/Update/Delete), resource resolution, binding map
//! - `parallel`: Dependency computation and fine-grained parallel scheduling
//! - `deferred_dispatch`: DeferredCreate and DeferredReplace materialization/dispatch
//! - `replace`: Shared update patch helpers

pub(crate) mod basic;
mod checkpoint;
pub use checkpoint::{CheckpointToPersist, ExecutionCheckpointReceiver, ExecutionResultPublisher};
mod create_intent;
use create_intent::CheckpointAcknowledger;
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use create_intent::CheckpointDurability;
#[cfg(not(any(test, feature = "test-utils")))]
use create_intent::CheckpointDurability;
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use create_intent::durable_create_for_test;
pub use create_intent::{CheckpointGeneration, CreateIntentError, DurableCreate};
mod deferred_dispatch;
mod delete;
mod import;
pub(crate) mod input_discharge;
pub mod normalized;
#[cfg(test)]
mod normalized_tests;
mod parallel;
pub mod provider_ready;
#[cfg(test)]
mod provider_wire_tests;
mod replace;
pub(super) mod scheduler;
pub(crate) mod wait;

pub use deferred_dispatch::{
    AnonymousIdentityCollisionSource, DeferredChildOperation, DeferredCreateFailure,
};
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use delete::delete_permit_for_test;
pub use delete::{
    DeleteCompletion, DeleteRelease, DeleteScheduleError, DeleteScheduler, ScheduledDelete,
    dispatch_delete,
};
pub use import::{ImportOutcome, execute_import};
#[doc(hidden)]
pub use input_discharge::PreparedRequest;
pub use input_discharge::{DeletePermit, PreparedCreateWriteback, PreparedWrite};
pub use parallel::classify_stalled_effects;
pub use wait::StartMarker;

pub use crate::data_source_value::UnresolvedDataSourceInput;
pub use crate::effect::deps::UnresolvedResource;
pub use provider_ready::{
    DataSourcePreparationContext, ModuleConstraintFailure, ModuleConstraintGate,
    ModuleConstraintGateError, ModuleConstraintViolations, ProviderConfigPreparationError,
    ProviderConfigValidationError, ProviderPreparationContext, ProviderPreparationError,
    ProviderReadyConfig, ProviderValueConstraintErrors, prepare_create_request,
    prepare_data_source_query, prepare_provider_ready_data_source, prepare_provider_ready_resource,
    prepare_update_request,
};
/// Phase of an executor scheduler endpoint after deferred replacements have
/// been expanded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PlanSchedulerPhase {
    /// The plan effect itself, including a deferred replacement's create gate.
    Primary,
    /// A delete absorbed into a [`Effect::DeferredReplace`].
    DeferredReplaceTeardown,
}

/// One endpoint of an executor dependency edge, projected back to the plan
/// effect that produced it while retaining its execution phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PlanSchedulerEndpoint {
    pub effect_index: usize,
    pub phase: PlanSchedulerPhase,
}

/// Build the executor's apply-order edges for a plan, projected back to the
/// original plan effects.
///
/// Deferred replacements are expanded exactly as they are at execution time;
/// endpoint phase preserves whether an edge touches an absorbed teardown.
/// Dependency-analysis failures retain their partial edge graph, matching the
/// scheduler's behavior for unaffected effects.
///
/// Continuations must be specialized before projecting a diagram:
///
/// ```compile_fail,E0308
/// use carina_core::{executor::build_plan_scheduler_dependency_edges, plan::AdmittedPlan};
/// fn unspecialized(plan: &AdmittedPlan) {
///     build_plan_scheduler_dependency_edges(plan, &Default::default(), &carina_core::effect::deps::ApplyGraphInputs::before_reads());
/// }
/// ```
///
/// An effects-only schedule has no admitted plan to project back to:
///
/// ```compile_fail,E0308
/// use carina_core::{executor::build_plan_scheduler_dependency_edges, replacement::ScheduledEffects};
/// fn unattached(scheduled: &ScheduledEffects) {
///     build_plan_scheduler_dependency_edges(scheduled, &Default::default(), &carina_core::effect::deps::ApplyGraphInputs::before_reads());
/// }
/// ```
pub fn build_plan_scheduler_dependency_edges(
    scheduled: &crate::replacement::ScheduledPlan<'_>,
    unresolved_resources: &HashMap<ResolvedResourceId, &UnresolvedResource>,
    apply_inputs: &crate::effect::deps::ApplyGraphInputs,
) -> BTreeSet<(PlanSchedulerEndpoint, PlanSchedulerEndpoint)> {
    let (admitted, deferred_replace_teardowns, source_effect_indices) =
        scheduled.clone().expand_deferred_replacements();
    let scheduler::SchedulerDeps { deps_of, .. } =
        scheduler::build_scheduler_deps(&admitted, unresolved_resources.keys(), apply_inputs);

    deps_of
        .into_iter()
        .flat_map(|(dependent, dependencies)| {
            let source_effect_indices = &source_effect_indices;
            let deferred_replace_teardowns = &deferred_replace_teardowns;
            dependencies.into_iter().filter_map(move |dependency| {
                let endpoint = |expanded_idx| {
                    Some(PlanSchedulerEndpoint {
                        effect_index: *source_effect_indices.get(expanded_idx)?,
                        phase: if deferred_replace_teardowns.contains(&expanded_idx) {
                            PlanSchedulerPhase::DeferredReplaceTeardown
                        } else {
                            PlanSchedulerPhase::Primary
                        },
                    })
                };
                let from = endpoint(dependency)?;
                let to = endpoint(dependent)?;
                (from != to).then_some((from, to))
            })
        })
        .collect()
}

use crate::resource::ResolvedResourceId;
use crate::schema::LeafPath;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use crate::binding_index::{ResolvedBindings, SecretPreservingAttributes};
use crate::effect::{DeletedInstanceKey, Effect};
use crate::parser::ResolvedProviderConfigs;
use crate::provider::{
    AppliedIdentifier, CreateRequest, HostCreateFailure, HostCreateOutcome, HostError,
    HostIdentifiedCreate, HostNormalizer, HostPartialReadDiagnostic, HostProvider,
    HostResumeFailure, HostResumeOutcome, InFlightCreate, PlannedPatchOp, ProviderReadyDataSource,
    ResumeCreateRequest, SentAttributes, SentDesiredAttributes, UnknownCreateOutcome,
    UpdateRequest,
};
#[cfg(test)]
use crate::resource::ApplyTimeUnknown;
use crate::resource::{
    Current, DataSource, ModuleSource, ResolvedResource, Resource, ResourceId, ResourceIdentity,
    SavedModuleSource, SnapshotState as State,
};
use crate::wait::WaitObservation;

use crate::shutdown::ShutdownToken;
use parallel::execute_effects_sequential;

pub const TEST_UNCAPPED: NonZeroUsize = NonZeroUsize::new(usize::MAX).unwrap();

mod create_dispatch {
    use super::{HostCreateFailure, HostCreateOutcome, HostProvider, dispatch_create_with_attempt};

    /// Dispatch a permitted create with its cancellation receiver and raw host outcome.
    pub fn dispatch_create<'a, P: HostProvider + ?Sized>(
        provider: &'a P,
        durable: super::DurableCreate,
    ) -> (
        impl std::future::Future<Output = Result<HostCreateOutcome, HostCreateFailure>> + 'a,
        crate::provider::CreateCallCancellationReceiver,
    ) {
        let (permit, unknown) = durable.into_parts();
        let (reporter, cancellation) = crate::provider::CreateCallCancellationReporter::channel();
        (
            async move {
                let attempt =
                    crate::provider::CreateAttempt::from_recorded_create(unknown, reporter);
                dispatch_create_with_attempt(provider, permit, attempt).await
            },
            cancellation,
        )
    }
}

#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use create_dispatch::dispatch_create;
#[cfg(not(any(test, feature = "test-utils")))]
pub(crate) use create_dispatch::dispatch_create;

/// A completed create's identifier, provider state, and prepared writeback evidence.
#[derive(Debug)]
pub struct CreateWriteback {
    pub identifier: crate::provider::AppliedIdentifier,
    pub state: State,
    pub request: AcceptedRequest,
    pub diagnostic: Option<HostPartialReadDiagnostic>,
    pub read_back_end: crate::provider::ReadBackEnd,
}

/// Dispatch a prepared create and retain its desired values for every writeback result.
///
/// The core barrier returns the recorded request and its receipt as one value. Dispatch builds
/// the attempt from that receipt and creates a cancellation receiver.
/// The supervising caller must retain the receiver until the returned
/// future settles. Executor-owned abandonment paths drain it before saving
/// the cancellation classification.
/// A caller cannot replace the admitted request, even at the same identity:
///
/// ```compile_fail,E0061
/// use carina_core::{executor::{dispatch_create_for_writeback, DurableCreate}, provider::{CreateRequest, HostProvider}};
/// fn create_dispatch_rejects_another_request(provider: &dyn HostProvider, durable: DurableCreate, other: CreateRequest) {
///     let _ = dispatch_create_for_writeback(provider, durable, other);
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
    durable: DurableCreate,
) -> (
    impl std::future::Future<Output = Result<CreateWriteback, HostCreateFailure>> + 'a,
    crate::provider::CreateCallCancellationReceiver,
) {
    let request = AcceptedRequest::from_prepared_create(durable.prepared_write());
    let (create, cancellation) = dispatch_create(provider, durable);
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

/// Scheduled update dispatch also consumes the exact checked patch.
///
/// ```compile_fail,E0308
/// use carina_core::{executor::dispatch_update, provider::{HostProvider, AppliedIdentifier, UpdateRequest}};
/// fn bypass(provider: &dyn HostProvider, id: &AppliedIdentifier, raw: UpdateRequest) {
///     let _ = dispatch_update(provider, raw);
/// }
/// ```
///
/// Even an input-discharged update cannot construct scheduler readiness:
///
/// ```compile_fail,E0451
/// use carina_core::{
///     executor::PreparedWrite,
///     provider::{AppliedIdentifier, UpdateRequest},
///     replacement::UpdatePermit,
/// };
/// fn bypass(identifier: AppliedIdentifier, write: PreparedWrite<UpdateRequest>) -> UpdatePermit {
///     UpdatePermit { write, identifier }
/// }
/// ```
pub async fn dispatch_update<P: HostProvider + ?Sized>(
    provider: &P,
    permit: crate::replacement::UpdatePermit,
) -> crate::provider::HostResult<crate::provider::HostUpdateOutcome> {
    let id = permit.write.resource_id().clone();
    let request = permit.write.request().clone();
    let identifier = permit.identifier.clone();
    let attempt = crate::provider::UpdateAttempt::new(permit);
    provider.update(&id, &identifier, request, attempt).await
}

async fn dispatch_create_with_attempt<P: HostProvider + ?Sized>(
    provider: &P,
    permit: crate::replacement::CreatePermit,
    attempt: crate::provider::CreateAttempt,
) -> Result<HostCreateOutcome, HostCreateFailure> {
    let (request, writeback) = permit.into_write().into_parts();
    let id = request.resource().id.clone();
    let request_attributes = writeback.sent_attributes().as_set();
    attempt.mark_provider_entered();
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
}

/// Dispatch a checked resume request through the same sent-attribute
/// validation seam as an initial create, using its prepared desired values
/// to produce host records for state writeback.
pub async fn dispatch_resume_create<P: HostProvider + ?Sized>(
    provider: &P,
    request: ResumeCreateRequest,
) -> Result<HostResumeOutcome, HostResumeFailure> {
    // Resume validation retains both the starting witness and the provider result.
    // Bound that frame before embedding it in every scheduled basic operation.
    Box::pin(dispatch_resume_create_raw(provider, request)).await
}

async fn dispatch_resume_create_raw<P: HostProvider + ?Sized>(
    provider: &P,
    request: ResumeCreateRequest,
) -> Result<HostResumeOutcome, HostResumeFailure> {
    let writeback = request.writeback().clone();
    let id = request.id().clone();
    let starting = request.pending_for_dispatch();
    let request_attributes = writeback.sent_attributes().as_set();
    match provider.resume_create(request).await {
        Ok(outcome) if outcome.id() == &id => Ok(outcome.into_writeback(writeback)),
        Ok(_outcome) => Err(starting.into_writeback(writeback).into_resume_failure(
            HostError::internal("provider returned a resume outcome for another resource")
                .for_resource(id),
        )),
        Err(failure) => match failure.into_kind() {
            crate::provider::ResumeFailureKind::IdentifierReported { identified, error } => {
                if identified.id() != &id {
                    return Err(starting.into_writeback(writeback).into_resume_failure(
                        HostError::internal_caused_by(
                            "provider returned a resumed failure for another resource",
                            error,
                        )
                        .for_resource(id),
                    ));
                }
                let (identified, valid) = identified.validate_request_sent(request_attributes);
                let identified = identified.into_writeback(writeback);
                let error = if valid {
                    error
                } else {
                    HostError::internal_caused_by(
                        "provider returned sent attributes outside the checked create request",
                        error,
                    )
                    .for_resource(id)
                };
                Err(HostResumeFailure::identifier_reported(identified, error))
            }
            crate::provider::ResumeFailureKind::InFlight { pending, error } => {
                if pending.id() != &id {
                    return Err(starting.into_writeback(writeback).into_resume_failure(
                        HostError::internal_caused_by(
                            "provider returned a resumed continuation for another resource",
                            error,
                        )
                        .for_resource(id),
                    ));
                }
                let (pending, valid) = pending.validate_fresh_sent(request_attributes);
                let pending = pending.into_writeback(writeback);
                let error = if valid {
                    error
                } else {
                    HostError::internal_caused_by(
                        "provider returned sent attributes outside the checked create request",
                        error,
                    )
                    .for_resource(id)
                };
                Err(HostResumeFailure::in_flight(pending, error))
            }
            crate::provider::ResumeFailureKind::NoResource(error) => {
                Err(HostResumeFailure::no_resource_from_verdict(error))
            }
        },
    }
}

/// Dispatch a continuation whose request can only yield an identified poll
/// witness. This path cannot issue a new create or obtain a resend attempt.
pub async fn dispatch_poll_create<P: HostProvider + ?Sized>(
    provider: &P,
    request: crate::provider::PollCreateRequest,
) -> Result<HostResumeOutcome, HostResumeFailure> {
    dispatch_resume_create(provider, request.into_resume_request()).await
}

/// The accepted provider request whose result produced a complete state.
///
/// Update `sent` contains exactly the attributes for which the accepted patch
/// carried a value. Removals stay separate so writeback can drop a previously
/// persisted write-only value without treating the absent desired value as sent.
#[derive(Debug, Clone)]
pub struct AcceptedRequest {
    kind: AcceptedRequestKind,
    sent_attributes: SentAttributes,
    /// Provider-ready desired attributes accepted for this operation. This is
    /// kept separate from the plan-time authored resource so state writeback
    /// masks secrets against the value shape actually sent to the provider.
    resolved_desired_attributes: SecretPreservingAttributes,
}

/// Read-only shape of the request accepted by the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptedRequestKind {
    Create,
    Update {
        sent: BTreeMap<String, SentKey>,
        removed: BTreeSet<String>,
    },
}

/// One sent update key and the observed leaves grafted into its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentKey {
    grafted_leaves: Vec<LeafPath>,
}

impl SentKey {
    pub fn grafted_leaves(&self) -> &[LeafPath] {
        &self.grafted_leaves
    }
}

impl AcceptedRequest {
    fn from_prepared_create(write: &PreparedWrite<CreateRequest>) -> Self {
        let writeback = write.create_writeback();
        Self {
            kind: AcceptedRequestKind::Create,
            sent_attributes: writeback.sent_attributes().clone(),
            resolved_desired_attributes: writeback.attributes().clone(),
        }
    }

    fn from_update_request(write: &PreparedWrite<UpdateRequest>) -> Self {
        let request = write.request();
        let mut sent = BTreeMap::new();
        let mut removed = BTreeSet::new();
        for op in request.planned_ops() {
            match op {
                PlannedPatchOp::Add(sent_op)
                | PlannedPatchOp::Replace(sent_op)
                | PlannedPatchOp::Reassert(sent_op) => {
                    let (key, grafted_leaves) = sent_op.sent_parts();
                    sent.insert(
                        key.to_string(),
                        SentKey {
                            grafted_leaves: grafted_leaves.to_vec(),
                        },
                    );
                }
                PlannedPatchOp::Remove { key } => {
                    removed.insert(key.clone());
                }
            }
        }
        let sent_attributes = SentAttributes::only(sent.keys().cloned().collect());
        Self {
            kind: AcceptedRequestKind::Update { sent, removed },
            sent_attributes,
            resolved_desired_attributes: write.writeback().clone(),
        }
    }

    /// Retain the exact prepared create's values and send membership in fixtures.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn from_create_permit_for_test(permit: &crate::replacement::CreatePermit) -> Self {
        Self::from_prepared_create(permit.prepared_write())
    }

    /// Retain the exact prepared update's values and checked patch in fixtures.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn from_update_permit_for_test(permit: &crate::replacement::UpdatePermit) -> Self {
        Self::from_update_request(&permit.write)
    }

    pub fn kind(&self) -> &AcceptedRequestKind {
        &self.kind
    }

    pub fn sent_attributes(&self) -> &SentAttributes {
        &self.sent_attributes
    }

    /// Desired values, sent membership, and removals from the same accepted write.
    pub fn sent_desired_attributes(&self) -> SentDesiredAttributes<'_> {
        let (kind, removed) = match &self.kind {
            AcceptedRequestKind::Create => {
                (crate::provider::SentDesiredKind::Create, BTreeSet::new())
            }
            AcceptedRequestKind::Update { removed, .. } => {
                (crate::provider::SentDesiredKind::Update, removed.clone())
            }
        };
        SentDesiredAttributes::new(
            self.resolved_desired_attributes.values().iter(),
            self.sent_attributes.clone(),
            removed,
            kind,
        )
    }

    pub fn resolved_desired_attributes(&self) -> &SecretPreservingAttributes {
        &self.resolved_desired_attributes
    }
}

/// Convert a successful provider create into the state and provenance used by
/// normal apply writeback. Partial-success diagnostics are folded into the
/// state before it is persisted.
pub(crate) fn complete_create_for_writeback(
    outcome: HostCreateOutcome,
    request: AcceptedRequest,
) -> (
    State,
    AcceptedRequest,
    Option<HostPartialReadDiagnostic>,
    crate::provider::ReadBackEnd,
) {
    let diagnostic = outcome.diagnostic().cloned();
    let read_back_end = outcome.read_back_end();
    let state = outcome.into_state_for_writeback();
    (state, request, diagnostic, read_back_end)
}

/// Provenance-preserving result of one effect. State writeback must classify
/// every arm explicitly instead of treating every state-shaped value alike.
#[derive(Debug, Clone)]
pub enum Applied {
    Complete {
        state: State,
        request: AcceptedRequest,
    },
    Observed(Arc<HostIdentifiedCreate>),
    CreateInFlight(InFlightCreate),
    CreateOutcomeUnknown(UnknownCreateOutcome),
    CreateEnded,
    Imported(State),
    Moved {
        state: State,
        from: ResolvedResourceId,
    },
    DataSource(State),
    WaitSnapshot(State),
}

/// Input data required to execute a plan.
///
/// ```compile_fail,E0308
/// use carina_core::{executor::LiveExecutionInput, plan::Plan};
/// fn bypass<'a>(input: &mut LiveExecutionInput<'a>, raw: &'a Plan) { input.plan = raw; }
/// ```
pub struct LiveExecutionInput<'a> {
    pub plan: &'a crate::input_rules::InputCheckedPlan,
    /// Explicitly identifies whether provider-bound effects contain authored
    /// values or plan-normalized values paired with their authored origins.
    /// The executor never infers this from a missing map entry.
    pub provider_check_inputs: ProviderCheckInputs<'a, ModuleSource>,
    /// Virtual resources (module attribute containers). carina#3181:
    /// compositions are a distinct typestate from managed resources, so the
    /// executor's dependency walk receives them as their own slice. A
    /// managed resource that depends on `<module-instance>.<attr>` —
    /// where the module-instance binding is a composition — has that edge
    /// followed through the composition's own attribute refs (#2543).
    pub compositions: &'a [crate::resource::LiveComposition],
    pub bindings: ResolvedBindings,
    pub managed_current: HashMap<ResourceId, Current>,
    /// One executor-safe outcome for every configured data source. This type
    /// cannot contain a plan-error-blocked read.
    pub data_source_values: crate::data_source_value::ExecutableDataSourceValues<ModuleSource>,
    /// The same provider normalizer that ran at plan time
    /// (`PlanPreprocessor`). Apply-time reference re-resolution rebuilds
    /// attributes from the un-normalized source, so the executor must
    /// re-apply this after each resolution and before constructing the
    /// provider request — otherwise plan-time normalization is silently
    /// undone (carina#3060).
    pub normalizer: &'a dyn HostNormalizer,
    /// Provider configs whose default_tags participate in desired-side
    /// normalization before provider patch construction.
    pub provider_configs: &'a ResolvedProviderConfigs,
    /// Provider factories used for provider-defined custom type validation at
    /// the apply boundary. Enum resolution uses the schema registry below and
    /// never delegates spelling conversion to a factory.
    pub provider_context: crate::parser::ProviderContext,
    pub factories: &'a [Box<dyn crate::provider::ProviderFactory>],
    /// Schema registry used to re-apply structural and enum canonicalization
    /// after apply-time reference resolution and provider normalization.
    pub schemas: &'a crate::schema::SchemaRegistry,
    /// Maximum concurrent provider operations.
    pub parallelism: NonZeroUsize,
    /// Successful state-only operations completed synchronously by the caller
    /// before provider dispatch.
    pub precompleted_success_count: usize,
    /// Required handoff for accumulated execution snapshots. Production
    /// callers must choose and construct the handoff explicitly; tests that do
    /// not persist effect results may use the test-only no-op constructor.
    pub checkpoint_sink: ExecutionCheckpointSink<ModuleSource>,
}

/// Saved-plan counterpart of [`LiveExecutionInput`].
///
/// Keeping the composition slice in a distinct input type prevents a
/// deserialized plan from entering the live validation/expansion lifecycle.
///
/// ```compile_fail,E0308
/// use carina_core::{executor::SavedExecutionInput, plan::Plan, resource::SavedModuleSource};
/// fn bypass<'a>(input: &mut SavedExecutionInput<'a>, raw: &'a Plan<SavedModuleSource>) {
///     input.plan = raw;
/// }
/// ```
pub struct SavedExecutionInput<'a> {
    pub plan: &'a crate::input_rules::InputCheckedPlan<SavedModuleSource>,
    pub provider_check_inputs: ProviderCheckInputs<'a, SavedModuleSource>,
    pub compositions: &'a [crate::resource::SavedComposition<crate::resource::NoPlaceholder>],
    pub bindings: ResolvedBindings,
    pub managed_current: HashMap<ResourceId, Current>,
    pub data_source_values: crate::data_source_value::ExecutableDataSourceValues<SavedModuleSource>,
    pub normalizer: &'a dyn HostNormalizer,
    pub provider_configs: &'a ResolvedProviderConfigs,
    pub provider_context: crate::parser::ProviderContext,
    pub factories: &'a [Box<dyn crate::provider::ProviderFactory>],
    pub schemas: &'a crate::schema::SchemaRegistry,
    pub parallelism: NonZeroUsize,
    pub precompleted_success_count: usize,
    pub checkpoint_sink: ExecutionCheckpointSink<SavedModuleSource>,
}

#[derive(Clone, Copy)]
pub(super) enum RuntimeCompositions<'a> {
    Live(&'a [crate::resource::LiveComposition]),
    Saved(&'a [crate::resource::SavedComposition<crate::resource::NoPlaceholder>]),
}

impl RuntimeCompositions<'_> {
    fn module_constraint_gate(self) -> ModuleConstraintGate {
        match self {
            Self::Live(compositions) => ModuleConstraintGate::from_live_compositions(compositions),
            Self::Saved(compositions) => {
                ModuleConstraintGate::from_saved_compositions(compositions)
            }
        }
    }
}

pub(super) struct RuntimeExecutionInput<'a, S = ModuleSource> {
    input_checks: Vec<crate::input_rules::PendingInputObligation>,
    pub(super) plan: &'a crate::plan::AdmittedPlan<S>,
    pub(super) provider_check_inputs: ProviderCheckInputs<'a, S>,
    pub(super) compositions: RuntimeCompositions<'a>,
    pub(super) bindings: ResolvedBindings,
    pub(super) managed_current: HashMap<ResourceId, Current>,
    pub(super) data_source_values: crate::data_source_value::ExecutableDataSourceValues<S>,
    pub(super) normalizer: &'a dyn HostNormalizer,
    pub(super) provider_configs: &'a ResolvedProviderConfigs,
    pub(super) type_checks: &'a dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    pub(super) factories: &'a [Box<dyn crate::provider::ProviderFactory>],
    pub(super) schemas: &'a crate::schema::SchemaRegistry,
    pub(super) parallelism: NonZeroUsize,
    pub(super) precompleted_success_count: usize,
    pub(super) checkpoint_sink: ExecutionCheckpointSink<S>,
}

impl<'a> LiveExecutionInput<'a> {
    fn in_session<'s>(
        self,
        type_checks: &'s dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> RuntimeExecutionInput<'s, ModuleSource>
    where
        'a: 's,
    {
        let LiveExecutionInput {
            plan,
            provider_check_inputs,
            compositions,
            bindings,
            managed_current,
            data_source_values,
            normalizer,
            provider_configs,
            provider_context: _provider_context,
            factories,
            schemas,
            parallelism,
            precompleted_success_count,
            checkpoint_sink,
        } = self;
        RuntimeExecutionInput {
            input_checks: plan.execution_input_checks(),
            plan,
            provider_check_inputs,
            compositions: RuntimeCompositions::Live(compositions),
            bindings,
            managed_current,
            data_source_values,
            normalizer,
            provider_configs,
            type_checks,
            factories,
            schemas,
            parallelism,
            precompleted_success_count,
            checkpoint_sink,
        }
    }
}

impl<'a> SavedExecutionInput<'a> {
    fn in_session<'s>(
        self,
        type_checks: &'s dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> RuntimeExecutionInput<'s, SavedModuleSource>
    where
        'a: 's,
    {
        let SavedExecutionInput {
            plan,
            provider_check_inputs,
            compositions,
            bindings,
            managed_current,
            data_source_values,
            normalizer,
            provider_configs,
            provider_context: _provider_context,
            factories,
            schemas,
            parallelism,
            precompleted_success_count,
            checkpoint_sink,
        } = self;
        RuntimeExecutionInput {
            input_checks: plan.execution_input_checks(),
            plan,
            provider_check_inputs,
            compositions: RuntimeCompositions::Saved(compositions),
            bindings,
            managed_current,
            data_source_values,
            normalizer,
            provider_configs,
            type_checks,
            factories,
            schemas,
            parallelism,
            precompleted_success_count,
            checkpoint_sink,
        }
    }
}

/// Value provenance for provider-bound effects in one execution.
///
/// Runtime-synthesized deferred-for children are authored values and are
/// classified explicitly by the scheduler. Every resource or data-source
/// effect already present in a normalized plan must have an entry in the
/// corresponding origin map; a missing entry is an executor invariant error.
/// A raw origin map cannot implicitly select a validation mode:
///
/// ```compile_fail
/// use std::collections::HashMap;
/// use carina_core::executor::{ProviderCheckInputs, UnresolvedResource};
/// use carina_core::resource::ResourceId;
///
/// let origins: HashMap<ResourceId, UnresolvedResource> = HashMap::new();
/// let _: ProviderCheckInputs<'_> = (&origins).into();
/// ```
pub enum ProviderCheckInputs<'a, S = ModuleSource> {
    Authored,
    PlanNormalized {
        resource_origins: &'a HashMap<ResolvedResourceId, UnresolvedResource<S>>,
        data_source_origins: &'a [DataSource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            (),
        >],
    },
}

impl<S: Clone> ProviderCheckInputs<'_, S> {
    fn resource_origins(&self) -> Option<&HashMap<ResolvedResourceId, UnresolvedResource<S>>> {
        match self {
            Self::Authored => None,
            Self::PlanNormalized {
                resource_origins, ..
            } => Some(resource_origins),
        }
    }

    pub(in crate::executor) fn resource_input(
        &self,
        resolved: &Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            (),
        >,
        runtime_authored: bool,
    ) -> Result<provider_ready::ResourceCheckInput<S>, String> {
        if runtime_authored || matches!(self, Self::Authored) {
            return Ok(provider_ready::CheckInput::Authored(resolved.clone()));
        }
        let Self::PlanNormalized {
            resource_origins, ..
        } = self
        else {
            unreachable!("authored inputs returned above")
        };
        let authored = resource_origins.get(&resolved.id).ok_or_else(|| {
            format!(
                "executor invariant violated: missing authored value origin for plan-normalized resource {}",
                resolved.id
            )
        })?;
        Ok(provider_ready::CheckInput::PlanNormalized {
            resolved: resolved.clone(),
            authored: authored.as_resource().clone(),
        })
    }

    pub(in crate::executor) fn data_source_input(
        &self,
        resolved: &DataSource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            (),
        >,
    ) -> Result<provider_ready::DataSourceCheckInput<S>, String> {
        match self {
            Self::Authored => Ok(provider_ready::CheckInput::Authored(resolved.clone())),
            Self::PlanNormalized {
                data_source_origins,
                ..
            } => {
                let authored = data_source_origins
                    .iter()
                    .find(|origin| origin.id == resolved.id)
                    .ok_or_else(|| {
                    format!(
                        "executor invariant violated: missing authored value origin for plan-normalized data source {}",
                        resolved.id
                    )
                })?;
                Ok(provider_ready::CheckInput::PlanNormalized {
                    resolved: resolved.clone(),
                    authored: authored.clone(),
                })
            }
        }
    }
}

pub fn unresolved_data_source_inputs<S, D>(
    resource: &DataSource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
) -> Vec<UnresolvedDataSourceInput> {
    resource
        .attributes
        .iter()
        .filter_map(|(attribute, value)| UnresolvedDataSourceInput::collect(attribute, value))
        .collect()
}

/// Read a data source through the provider with the same transient-error retry
/// policy the CLI refresh path uses.
pub async fn read_data_source_with_retry(
    provider: &dyn HostProvider,
    resource: &ProviderReadyDataSource,
) -> Result<State, HostError> {
    read_data_source_with_retry_observed(provider, resource, |delay| {
        eprintln!(
            "  Transient error reading {}, retrying in {}s...",
            resource.id,
            delay.as_secs()
        );
    })
    .await
}

/// Keep retry policy identical while allowing provisional planners to hold
/// progress notices until the read's outcome is retained or discarded.
pub async fn read_data_source_with_retry_observed(
    provider: &dyn HostProvider,
    resource: &ProviderReadyDataSource,
    mut on_retry: impl FnMut(Duration),
) -> Result<State, HostError> {
    let max_retries = 3;
    for attempt in 0..=max_retries {
        match provider.read_data_source(resource).await {
            Ok(state) => return Ok(state.into()),
            Err(e) if attempt < max_retries && e.is_transient() => {
                let delay = Duration::from_secs(1 << attempt);
                on_retry(delay);
                tokio::time::sleep(delay).await;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Non-blocking handoff for accumulated execution snapshots.
///
/// The executor only clones the accumulated result into an `Arc` and invokes
/// this synchronous callback. Implementations must hand the snapshot to a
/// background consumer and must not perform state I/O in the callback.
///
/// An external publisher cannot replace a waiting intent with a newer generation:
///
/// ```compile_fail,E0599
/// use carina_core::executor::{ExecutionCheckpointSink, ExecutionResult};
/// fn bypass(sink: &ExecutionCheckpointSink, result: &ExecutionResult) {
///     sink.publish(result);
/// }
/// ```
///
/// There is exactly one executor publisher for a generation counter:
///
/// ```compile_fail,E0599
/// use carina_core::executor::ExecutionCheckpointSink;
/// fn duplicate(sink: ExecutionCheckpointSink) { let _ = sink.clone(); }
/// ```
///
/// Callers cannot assemble a sink from an unrelated saver's acknowledgements:
///
/// ```compile_fail,E0624
/// use carina_core::executor::ExecutionCheckpointSink;
/// let _ = ExecutionCheckpointSink::<carina_core::resource::ModuleSource>::with_durability(drop, todo!());
/// ```
///
/// Acknowledgement construction is private to the paired persistence channel:
///
/// ```compile_fail,E0603
/// use carina_core::executor::CheckpointAcknowledger;
/// let _ = CheckpointAcknowledger::channel();
/// ```
pub struct ExecutionCheckpointSink<S = ModuleSource> {
    publish: Arc<dyn Fn(Arc<ExecutionResult<S>>) + Send + Sync>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    durability: CheckpointDurability,
}

impl<S: Clone> ExecutionCheckpointSink<S> {
    fn with_durability(
        publish: impl Fn(Arc<ExecutionResult<S>>) + Send + Sync + 'static,
        durability: CheckpointDurability,
    ) -> Self {
        Self {
            publish: Arc::new(publish),
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            durability,
        }
    }

    /// Tests that do not persist state explicitly simulate successful writes.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn new(publish: impl Fn(Arc<ExecutionResult<S>>) + Send + Sync + 'static) -> Self {
        let (acknowledger, durability) = CheckpointAcknowledger::channel();
        Self::with_durability(
            move |snapshot| {
                let generation = snapshot.checkpoint_generation();
                publish(snapshot);
                acknowledger.durable(generation);
            },
            durability,
        )
    }

    /// Explicit sink for callers that do not persist executor results.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn noop() -> Self
    where
        S: 'static,
    {
        Self::new(drop)
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn publish_for_test(&self, result: &ExecutionResult<S>) {
        self.publish_owned(result.clone());
    }

    fn publish_owned(&self, mut result: ExecutionResult<S>) -> CheckpointGeneration {
        result.checkpoint_generation = CheckpointGeneration::next(&self.generation);
        let generation = result.checkpoint_generation;
        (self.publish)(Arc::new(result));
        generation
    }
}

impl<S> std::fmt::Debug for ExecutionCheckpointSink<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionCheckpointSink")
            .finish_non_exhaustive()
    }
}

/// Public reporting context constructed from labels owned by the executor.
#[derive(Debug, Clone)]
pub enum PublicReportContext {
    SecretAttribute { attribute: String },
}

impl std::fmt::Display for PublicReportContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::SecretAttribute { attribute } => format!(
                "Attribute '{attribute}': {}",
                crate::resource::INSIDE_SECRET_MESSAGE
            ),
        };
        crate::provider_text::DiagnosticText::new(message).fmt(f)
    }
}

/// Cloneable ownership wrapper for a typed execution error.
#[derive(Clone)]
pub struct ReportedError {
    inner: Arc<dyn std::error::Error + Send + Sync>,
}

impl ReportedError {
    pub fn new(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self {
            inner: Arc::new(error),
        }
    }

    pub fn message(message: impl Into<String>) -> Self {
        Self::new(MessageError(crate::provider_text::DiagnosticText::new(
            message,
        )))
    }

    pub fn context(
        context: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::new(source).with_context(context)
    }

    pub fn with_context(self, context: impl Into<String>) -> Self {
        Self::new(UntrustedContextError {
            context: crate::provider_text::DiagnosticText::new(context),
            source: self,
        })
    }

    pub fn with_public_context(self, context: PublicReportContext) -> Self {
        Self::new(ContextError {
            context,
            source: self,
        })
    }

    pub fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self.inner.as_ref()
    }
}

impl crate::resource::InsideSecret for ReportedError {
    fn inside_secret(self) -> Self {
        if let Some(error) = self.as_error().downcast_ref::<ContextError>() {
            return error
                .source
                .clone()
                .inside_secret()
                .with_public_context(error.context.clone());
        }
        if let Some(error) = self.as_error().downcast_ref::<UntrustedContextError>() {
            return error.source.clone().inside_secret();
        }
        // Preserve typed, safe context through reporting wrappers. Each source
        // error owns its protection policy, including public upstream reasons.
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(self.as_error());
        while let Some(error) = cause {
            if let Some(error) = error.downcast_ref::<crate::value::SerializationError>() {
                return Self::new(crate::resource::InsideSecret::inside_secret(error.clone()));
            }
            if let Some(error) = error.downcast_ref::<crate::resolver::ResolutionError>() {
                return Self::new(crate::resource::InsideSecret::inside_secret(error.clone()));
            }
            if let Some(error) = error.downcast_ref::<crate::resource::UnavailableSecretError>() {
                return Self::new(crate::resource::InsideSecret::inside_secret(error.clone()));
            }
            cause = error.source();
        }
        Self::message(crate::resource::INSIDE_SECRET_MESSAGE)
    }
}

impl std::fmt::Debug for ReportedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("ReportedError")
            .field(&self.inner.to_string())
            .finish()
    }
}

impl std::fmt::Display for ReportedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(formatter)
    }
}

/// Render a diagnostic and each typed cause without flattening its ownership.
pub fn render_error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut rendered = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        rendered.push_str("\ncaused by: ");
        rendered.push_str(&cause.to_string());
        source = cause.source();
    }
    rendered
}

#[derive(Debug)]
struct MessageError(crate::provider_text::DiagnosticText);

impl std::fmt::Display for MessageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for MessageError {}

#[derive(Debug)]
struct ContextError {
    context: PublicReportContext,
    source: ReportedError,
}

impl std::fmt::Display for ContextError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.context.fmt(formatter)
    }
}

impl std::error::Error for ContextError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_error())
    }
}

/// Arbitrary context remains useful outside secrets; it has no public-label
/// authority and is discarded when the cause crosses a secret boundary.
#[derive(Debug)]
struct UntrustedContextError {
    context: crate::provider_text::DiagnosticText,
    source: ReportedError,
}
impl std::fmt::Display for UntrustedContextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.context.fmt(f)
    }
}
impl std::error::Error for UntrustedContextError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_error())
    }
}

/// Operation component of an owned effect endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EffectOperation {
    Read,
    Create,
    ResumeCreate,
    Update,
    Delete,
    Import,
    Remove,
    Move,
    ReleaseListKeys,
    Wait,
    DeferredCreate,
    DeferredReplace,
}

impl std::fmt::Display for EffectOperation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Read => "read",
            Self::Create => "create",
            Self::ResumeCreate => "resume create",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::Import => "import",
            Self::Remove => "remove",
            Self::Move => "move",
            Self::ReleaseListKeys => "release list keys",
            Self::Wait => "wait",
            Self::DeferredCreate => "deferred create",
            Self::DeferredReplace => "deferred replace",
        })
    }
}

/// Owned identity of an effect that can outlive the borrowed execution event.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EffectEndpoint {
    resource_id: ResourceId,
    operation: EffectOperation,
}

impl EffectEndpoint {
    pub fn from_effect<S>(effect: &Effect<S>) -> Self {
        let operation = match effect {
            Effect::Read { .. } => EffectOperation::Read,
            Effect::Create(_) => EffectOperation::Create,
            Effect::ResumeCreate { .. } => EffectOperation::ResumeCreate,
            Effect::Update { .. } => EffectOperation::Update,
            Effect::Delete { .. } => EffectOperation::Delete,
            Effect::Import { .. } => EffectOperation::Import,
            Effect::Remove { .. } => EffectOperation::Remove,
            Effect::Move { .. } => EffectOperation::Move,
            Effect::ReleaseListKeys { .. } => EffectOperation::ReleaseListKeys,
            Effect::Wait { .. } => EffectOperation::Wait,
            Effect::DeferredCreate(_) => EffectOperation::DeferredCreate,
            Effect::DeferredReplace(_) => EffectOperation::DeferredReplace,
        };
        Self {
            resource_id: effect.resource_id().clone(),
            operation,
        }
    }

    pub fn resource_id(&self) -> &ResourceId {
        &self.resource_id
    }

    pub fn operation(&self) -> EffectOperation {
        self.operation
    }
}

impl std::fmt::Display for EffectEndpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} {}", self.operation, self.resource_id)
    }
}

/// A strongly connected component that prevented scheduler progress.
#[derive(Debug, Clone)]
pub struct DependencyCycle {
    members: Vec<EffectEndpoint>,
}

impl DependencyCycle {
    pub fn new(members: Vec<EffectEndpoint>) -> Self {
        Self { members }
    }

    pub fn members(&self) -> &[EffectEndpoint] {
        &self.members
    }
}

impl std::fmt::Display for DependencyCycle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let members = self
            .members
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        write!(formatter, "dependency cycle among {{{members}}}")
    }
}

/// An unfinished scheduling dependency, including a malformed missing index.
#[derive(Debug, Clone)]
pub enum UnsatisfiedDependency {
    Effect(EffectEndpoint),
    MissingEffect { index: usize },
}

impl std::fmt::Display for UnsatisfiedDependency {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Effect(endpoint) => endpoint.fmt(formatter),
            Self::MissingEffect { index } => write!(formatter, "missing effect #{index}"),
        }
    }
}

/// Typed reason an effect did not complete successfully.
#[derive(Debug, Clone)]
pub enum EffectFailureKind {
    InputRuleEvaluation {
        failure: Box<crate::input_rules::InputEvaluationFailure>,
    },
    InputRule {
        violation: crate::schema::InputViolation,
    },
    UnresolvedInputRule {
        path: crate::schema::InputDiagnosticPath,
        code: crate::schema::InputRuleCode,
    },
    Provider {
        error: ReportedError,
        note: Option<crate::provider_text::DiagnosticText>,
    },
    Execution {
        error: ReportedError,
    },
    DeferredMaterialization {
        failure: Arc<DeferredCreateFailure>,
    },
    MissingDependency {
        identity: ResourceIdentity,
    },
    DependencyCycle {
        cycle: Arc<DependencyCycle>,
    },
    BlockedByDependencyCycle {
        cycle: Arc<DependencyCycle>,
    },
    NoProgress {
        waiting_on: Vec<UnsatisfiedDependency>,
    },
    ModuleConstraint {
        failure: Box<ModuleConstraintFailure>,
    },
}

impl EffectFailureKind {
    /// Short final-summary label. The observer renders the full cause once.
    pub fn label(&self) -> &'static str {
        match self {
            Self::InputRuleEvaluation { failure } => {
                if failure.has_findings() {
                    "input rule violation"
                } else {
                    "input rule unresolved"
                }
            }
            Self::InputRule { .. } => "input rule violation",
            Self::UnresolvedInputRule { .. } => "input rule unresolved",
            Self::Provider { .. } => "provider error",
            Self::Execution { .. } => "execution error",
            Self::DeferredMaterialization { .. } => "loop expansion failed",
            Self::MissingDependency { .. } => "missing dependency",
            Self::DependencyCycle { .. } => "dependency cycle",
            Self::BlockedByDependencyCycle { .. } => "blocked by dependency cycle",
            Self::NoProgress { .. } => "no scheduler progress",
            Self::ModuleConstraint { .. } => "module constraint failure",
        }
    }

    pub fn provider(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Provider {
            error: ReportedError::new(error),
            note: None,
        }
    }

    pub fn provider_with_context(
        context: impl Into<String>,
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Provider {
            error: ReportedError::context(context, error),
            note: None,
        }
    }

    pub fn provider_with_note(
        error: impl std::error::Error + Send + Sync + 'static,
        note: impl Into<crate::provider_text::DiagnosticText>,
    ) -> Self {
        Self::Provider {
            error: ReportedError::new(error),
            note: Some(note.into()),
        }
    }

    pub fn execution(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Execution {
            error: ReportedError::new(error),
        }
    }

    pub fn execution_with_context(
        context: impl Into<String>,
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Execution {
            error: ReportedError::context(context, error),
        }
    }

    pub fn message(message: impl Into<String>) -> Self {
        Self::Execution {
            error: ReportedError::message(message),
        }
    }

    pub fn deferred(failure: DeferredCreateFailure) -> Self {
        Self::DeferredMaterialization {
            failure: Arc::new(failure),
        }
    }

    fn render(&self) -> String {
        let Some(error) = self.reported_error() else {
            return self.to_string();
        };
        let mut rendered = render_error_chain(error);
        if let Self::Provider {
            note: Some(note), ..
        } = self
        {
            rendered.push('\n');
            rendered.push_str(note);
        }
        rendered
    }

    fn reported_error(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Provider { error, .. } | Self::Execution { error } => Some(error.as_error()),
            Self::DeferredMaterialization { failure } => Some(failure.as_ref()),
            Self::MissingDependency { .. }
            | Self::InputRule { .. }
            | Self::InputRuleEvaluation { .. }
            | Self::UnresolvedInputRule { .. }
            | Self::DependencyCycle { .. }
            | Self::BlockedByDependencyCycle { .. }
            | Self::NoProgress { .. }
            | Self::ModuleConstraint { .. } => None,
        }
    }
}

impl std::fmt::Display for EffectFailureKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InputRuleEvaluation { failure } => failure.fmt(formatter),
            Self::InputRule { violation } => violation.fmt(formatter),
            Self::UnresolvedInputRule { path, code } => write!(
                formatter,
                "input rule {code} at {path} could not be discharged"
            ),
            Self::Provider { error, note } => {
                error.fmt(formatter)?;
                if let Some(note) = note {
                    write!(formatter, "\n{note}")?;
                }
                Ok(())
            }
            Self::Execution { error } => error.fmt(formatter),
            Self::DeferredMaterialization { failure } => failure.fmt(formatter),
            Self::MissingDependency { identity } => {
                write!(
                    formatter,
                    "required scheduling target `{identity}` is missing"
                )
            }
            Self::DependencyCycle { cycle } => cycle.fmt(formatter),
            Self::BlockedByDependencyCycle { cycle } => match cycle.members().first() {
                Some(member) => write!(
                    formatter,
                    "blocked by the dependency cycle containing {member}"
                ),
                None => write!(formatter, "blocked by {cycle}"),
            },
            Self::NoProgress { waiting_on } => {
                if waiting_on.is_empty() {
                    formatter.write_str("no progress: effect was not dispatched despite all dependencies completing")
                } else {
                    write!(
                        formatter,
                        "no progress: waiting on {}",
                        waiting_on
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            }
            Self::ModuleConstraint { failure } => failure.fmt(formatter),
        }
    }
}

impl std::error::Error for EffectFailureKind {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.reported_error()
    }
}

/// One failed effect and its retained typed cause.
#[derive(Debug, Clone)]
pub struct EffectFailure {
    endpoint: Option<EffectEndpoint>,
    kind: EffectFailureKind,
}

impl EffectFailure {
    pub fn new<S>(effect: &Effect<S>, kind: EffectFailureKind) -> Self {
        Self {
            endpoint: Some(EffectEndpoint::from_effect(effect)),
            kind,
        }
    }

    pub fn module_constraint(failure: impl Into<Box<ModuleConstraintFailure>>) -> Self {
        Self {
            endpoint: None,
            kind: EffectFailureKind::ModuleConstraint {
                failure: failure.into(),
            },
        }
    }

    pub fn endpoint(&self) -> Option<&EffectEndpoint> {
        self.endpoint.as_ref()
    }

    pub fn kind(&self) -> &EffectFailureKind {
        &self.kind
    }
}

impl std::fmt::Display for EffectFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.kind.render())
    }
}

/// Proof that a failure has been retained by a [`FailureSink`]. Only the sink
/// can issue this borrowed token, and it only lends it to the observer.
pub struct RecordedFailure<'a> {
    failure: &'a EffectFailure,
}

impl std::ops::Deref for RecordedFailure<'_> {
    type Target = EffectFailure;

    fn deref(&self) -> &Self::Target {
        self.failure
    }
}

impl std::fmt::Display for RecordedFailure<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.failure.fmt(formatter)
    }
}

/// Private-storage failure ledger. Recording retains the failure and emits
/// its typed event together; there is no observer-free insertion API.
///
/// An unretained effect failure cannot be reported by constructing an event:
///
/// ```compile_fail
/// use carina_core::effect::Effect;
/// use carina_core::executor::{EffectFailure, ExecutionEvent, ProgressInfo};
/// fn unretained<'a>(effect: &'a Effect, failure: &'a EffectFailure) -> ExecutionEvent<'a> {
///     ExecutionEvent::EffectFailed {
///         effect, failure, recovery: None, duration: std::time::Duration::ZERO,
///         progress: ProgressInfo { completed: 1, total: 1 },
///     }
/// }
/// ```
///
/// Module constraint failures must use the same ledger:
///
/// ```compile_fail
/// use carina_core::executor::{EffectFailure, ExecutionEvent};
/// fn unretained(failure: &EffectFailure) -> ExecutionEvent<'_> {
///     ExecutionEvent::ModuleConstraintFailed { failure }
/// }
/// ```
#[derive(Debug, Clone, Default)]
pub struct FailureSink {
    failures: Vec<EffectFailure>,
}

pub enum FailureReport<'a, S> {
    Effect {
        effect: &'a Effect<S>,
        kind: EffectFailureKind,
        context: FailureEventContext<'a>,
    },
    InputChecks(ReportedError),
    ModuleConstraint(Box<ModuleConstraintFailure>),
    ModuleConstraintResolution(crate::module_resolver::ModuleConstraintResolutionError),
}

impl FailureSink {
    pub fn failures(&self) -> &[EffectFailure] {
        &self.failures
    }

    pub fn record<S>(&mut self, observer: &dyn ExecutionObserver<S>, report: FailureReport<'_, S>) {
        let (failure, effect_context) = match report {
            FailureReport::Effect {
                effect,
                kind,
                context,
            } => (EffectFailure::new(effect, kind), Some((effect, context))),
            FailureReport::InputChecks(error) => (
                EffectFailure {
                    endpoint: None,
                    kind: EffectFailureKind::Execution { error },
                },
                None,
            ),
            FailureReport::ModuleConstraint(failure) => {
                (EffectFailure::module_constraint(failure), None)
            }
            FailureReport::ModuleConstraintResolution(error) => (
                EffectFailure {
                    endpoint: None,
                    kind: EffectFailureKind::Execution {
                        error: ReportedError::new(error),
                    },
                },
                None,
            ),
        };
        self.failures.push(failure);
        let recorded = RecordedFailure {
            failure: self.failures.last().expect("just retained a failure"),
        };
        if let Some((effect, context)) = effect_context {
            observer.on_event(&ExecutionEvent::EffectFailed {
                effect,
                failure: &recorded,
                recovery: context.recovery,
                duration: context.duration,
                progress: context.progress,
            });
        } else {
            observer.on_event(&ExecutionEvent::ModuleConstraintFailed { failure: &recorded });
        }
    }
}

/// Result of executing a plan's effects.
#[derive(Clone)]
pub struct ExecutionResult<S = ModuleSource> {
    checkpoint_generation: CheckpointGeneration,
    pub success_count: usize,
    failures: FailureSink,
    pub partial_count: usize,
    pub partial_diagnostics: Vec<(ResourceId, HostPartialReadDiagnostic)>,
    pub skip_count: usize,
    pub interrupted_count: usize,
    pub applied_states: std::collections::HashMap<ResourceId, Applied>,
    pub runtime_synthesized_resources: Vec<ResolvedResource<S>>,
    pub replacement_writeback: Vec<crate::replacement::ReplacementWriteback>,
    pub successfully_deleted: HashSet<DeletedInstanceKey>,
    /// Classified recovery reads, retained through checkpoint and final writeback.
    pub recovery_reads: HashMap<ResourceId, crate::managed_read::ManagedObservation>,
    pub managed_current: HashMap<ResourceId, Current>,
    pub data_source_states: HashMap<ResourceId, State>,
    pub bindings: ResolvedBindings,
    pub failed_refreshes: HashSet<ResourceId>,
}

impl<S> ExecutionResult<S> {
    pub fn empty() -> Self {
        Self {
            checkpoint_generation: CheckpointGeneration::default(),
            success_count: 0,
            failures: FailureSink::default(),
            partial_count: 0,
            partial_diagnostics: Vec::new(),
            skip_count: 0,
            interrupted_count: 0,
            applied_states: HashMap::new(),
            runtime_synthesized_resources: Vec::new(),
            replacement_writeback: Vec::new(),
            successfully_deleted: HashSet::new(),
            recovery_reads: HashMap::new(),
            managed_current: HashMap::new(),
            data_source_states: HashMap::new(),
            bindings: ResolvedBindings::default(),
            failed_refreshes: HashSet::new(),
        }
    }

    pub fn failure_count(&self) -> usize {
        self.failures().len()
    }

    pub fn checkpoint_generation(&self) -> CheckpointGeneration {
        self.checkpoint_generation
    }

    pub fn failures(&self) -> &[EffectFailure] {
        self.failures.failures()
    }

    pub fn failure_sink(&mut self) -> &mut FailureSink {
        &mut self.failures
    }
}

/// Mutable execution-result fields other than applied states.
///
/// Keeping `applied_states` out of this mutation view makes it impossible for
/// an executor branch to add a state without explicitly choosing whether its
/// identifier is published to downstream Wait effects.
#[derive(Clone)]
pub(super) struct ExecutionResultFields<S = ModuleSource> {
    pub(super) success_count: usize,
    failures: FailureSink,
    pub(super) partial_count: usize,
    pub(super) partial_diagnostics: Vec<(ResourceId, HostPartialReadDiagnostic)>,
    pub(super) skip_count: usize,
    pub(super) interrupted_count: usize,
    pub(super) runtime_synthesized_resources: Vec<ResolvedResource<S>>,
    pub(super) replacement_writeback: Vec<crate::replacement::ReplacementWriteback>,
    pub(super) successfully_deleted: HashSet<DeletedInstanceKey>,
    pub(super) recovery_reads: HashMap<ResourceId, crate::managed_read::ManagedObservation>,
    pub(super) managed_current: HashMap<ResourceId, Current>,
    pub(super) data_source_states: HashMap<ResourceId, State>,
    pub(super) bindings: ResolvedBindings,
    pub(super) failed_refreshes: HashSet<ResourceId>,
}

impl<S> ExecutionResultFields<S> {
    pub(super) fn failure_count(&self) -> usize {
        self.failures.failures().len()
    }

    fn into_result(
        self,
        applied_states: std::collections::HashMap<ResourceId, Applied>,
    ) -> ExecutionResult<S> {
        let Self {
            success_count,
            failures,
            partial_count,
            partial_diagnostics,
            skip_count,
            interrupted_count,
            runtime_synthesized_resources,
            replacement_writeback,
            successfully_deleted,
            recovery_reads,
            managed_current,
            data_source_states,
            bindings,
            failed_refreshes,
        } = self;
        ExecutionResult {
            checkpoint_generation: CheckpointGeneration::default(),
            success_count,
            failures,
            partial_count,
            partial_diagnostics,
            skip_count,
            interrupted_count,
            applied_states,
            runtime_synthesized_resources,
            replacement_writeback,
            successfully_deleted,
            recovery_reads,
            managed_current,
            data_source_states,
            bindings,
            failed_refreshes,
        }
    }
}

/// The executor's single mutable result, with applied-state publication and
/// checkpoint dirtiness attached.
pub(super) struct ExecutionAccumulator<S = ModuleSource> {
    fields: ExecutionResultFields<S>,
    applied_states: std::collections::HashMap<ResourceId, Applied>,
    pending_create_intents: HashMap<ResourceId, create_intent::PendingCreateIntent>,
    wait_identifiers: wait::SharedWaitIdentifiers,
    dirty: bool,
}

impl<S: Clone> ExecutionAccumulator<S> {
    pub(super) fn new(result: ExecutionResult<S>) -> (Self, wait::SharedWaitIdentifiers) {
        let ExecutionResult {
            checkpoint_generation: _,
            success_count,
            failures,
            partial_count,
            partial_diagnostics,
            skip_count,
            interrupted_count,
            applied_states,
            runtime_synthesized_resources,
            replacement_writeback,
            successfully_deleted,
            recovery_reads,
            managed_current,
            data_source_states,
            bindings,
            failed_refreshes,
        } = result;
        assert!(
            applied_states.is_empty(),
            "execution accumulator must start without applied states"
        );
        let wait_identifiers = wait::initial_wait_identifiers(&managed_current);
        let accumulator = Self {
            fields: ExecutionResultFields {
                success_count,
                failures,
                partial_count,
                partial_diagnostics,
                skip_count,
                interrupted_count,
                runtime_synthesized_resources,
                replacement_writeback,
                successfully_deleted,
                recovery_reads,
                managed_current,
                data_source_states,
                bindings,
                failed_refreshes,
            },
            applied_states,
            pending_create_intents: HashMap::new(),
            wait_identifiers: wait_identifiers.clone(),
            dirty: false,
        };
        (accumulator, wait_identifiers)
    }

    pub(super) fn result(&self) -> &ExecutionResultFields<S> {
        &self.fields
    }

    #[cfg(test)]
    pub(super) fn applied_states(&self) -> &HashMap<ResourceId, Applied> {
        &self.applied_states
    }

    pub(super) fn mutate<T>(
        &mut self,
        mutation: impl FnOnce(&mut ExecutionResultFields<S>) -> T,
    ) -> T {
        self.dirty = true;
        mutation(&mut self.fields)
    }

    pub(super) fn record_replacement_metadata(
        &mut self,
        admitted: &crate::replacement::AdmittedReplacementEffects<S>,
    ) {
        // Admission describes future work. Include its metadata in subsequent
        // checkpoints without publishing a checkpoint before execution progresses.
        self.fields.replacement_writeback = admitted.writeback().to_vec();
    }

    pub(super) fn insert_published(&mut self, id: ResourceId, applied: Applied, state: &State) {
        self.pending_create_intents.remove(&id);
        match &applied {
            Applied::Complete {
                state: _,
                request: _,
            }
            | Applied::Observed(_)
            | Applied::CreateInFlight(_)
            | Applied::CreateOutcomeUnknown(_)
            | Applied::CreateEnded
            | Applied::Imported(_)
            | Applied::Moved { .. }
            | Applied::WaitSnapshot(_) => {
                self.wait_identifiers
                    .lock()
                    .expect("wait identifier map poisoned")
                    .insert(
                        id.clone(),
                        state
                            .identifier
                            .as_deref()
                            .and_then(|identifier| AppliedIdentifier::new(identifier).ok()),
                    );
            }
            Applied::DataSource(_) => {}
        }
        self.applied_states.insert(id, applied);
        self.dirty = true;
    }

    pub(super) fn insert_unpublished(&mut self, id: ResourceId, applied: Applied) {
        self.pending_create_intents.remove(&id);
        self.applied_states.insert(id, applied);
        self.dirty = true;
    }

    fn insert_create_intent(&mut self, intent: create_intent::PendingCreateIntent) {
        let unknown = intent.unknown().clone();
        let id = unknown.id().clone();
        self.insert_unpublished(id.clone(), Applied::CreateOutcomeUnknown(unknown));
        self.pending_create_intents.insert(id, intent);
    }

    pub(super) fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub(super) fn publish_if_dirty(&mut self, sink: &ExecutionCheckpointSink<S>) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        // ponytail: this still clones the full cumulative result once per
        // executor iteration; use delta checkpoints if very large plans make
        // that remaining ceiling material.
        let generation =
            sink.publish_owned(self.fields.clone().into_result(self.applied_states.clone()));
        // This unique executor publisher owns all generations. State-only
        // publishers cannot advance durability past a waiting intent.
        for intent in std::mem::take(&mut self.pending_create_intents).into_values() {
            intent.published(generation);
        }
    }

    pub(super) fn finish(mut self, sink: &ExecutionCheckpointSink<S>) -> ExecutionResult<S> {
        self.publish_if_dirty(sink);
        self.fields.into_result(self.applied_states)
    }
}

/// Outcome of executing a plan: either it ran to completion, or a
/// cancel request was observed and the run unwound after in-flight
/// effects finished. Both variants carry the `ExecutionResult` of
/// whatever the run produced; callers must destructure to decide
/// whether to surface an `Interrupted` error after persisting state.
///
/// The enum intentionally provides no `?` shortcut and no `From` /
/// `Into` to `Result<ExecutionResult, _>`. A future caller cannot
/// silently drop the `Cancelled` arm — the compiler forces explicit
/// handling. See [`ExecutionOutcomeCannotBeQuestionMarked`] for the
/// compile-fail evidence.
pub enum ExecutionOutcome<S = ModuleSource> {
    Completed(ExecutionResult<S>),
    Cancelled(ExecutionResult<S>),
}

/// Marker type whose `compile_fail` doctest is the type-safety evidence
/// that `ExecutionOutcome` cannot be `?`-ed into a `Result`. The marker
/// is hidden from rustdoc — it exists only so `cargo test --doc
/// ExecutionOutcomeCannotBeQuestionMarked` runs the guard.
///
/// ```compile_fail
/// use carina_core::executor::{ExecutionOutcome, ExecutionResult};
///
/// fn must_not_compile(outcome: ExecutionOutcome) -> Result<ExecutionResult, String> {
///     let result = outcome?;
///     Ok(result)
/// }
/// ```
#[doc(hidden)]
pub struct ExecutionOutcomeCannotBeQuestionMarked;

/// Progress information for effect execution.
#[derive(Debug, Clone, Copy)]
pub struct ProgressInfo {
    /// Number of effects completed so far (including this one).
    pub completed: usize,
    /// Total number of actionable effects (excluding Read).
    pub total: usize,
}

/// Events emitted during plan execution.
pub enum ExecutionEvent<'a, S = ModuleSource> {
    /// An effect is waiting for dependencies to complete before it can start.
    Waiting {
        effect: &'a Effect<S>,
        /// Binding names of the dependencies that have not yet completed.
        pending_dependencies: Vec<String>,
    },
    /// An import has a resolved, redacted identifier and is about to read it.
    ImportReading {
        id: &'a ResolvedResourceId,
        identifier: &'a str,
    },
    EffectStarted {
        effect: &'a Effect<S>,
        start: StartMarker,
    },
    /// The effect was started and then abandoned under cleanup priority.
    ///
    /// Its provider-side outcome is unknown because its in-flight future was
    /// dropped before a terminal result could be observed.
    EffectInterrupted {
        effect: &'a Effect<S>,
        progress: ProgressInfo,
    },
    EffectSucceeded {
        effect: &'a Effect<S>,
        state: Option<&'a State>,
        duration: Duration,
        progress: ProgressInfo,
    },
    EffectPartiallySucceeded {
        effect: &'a Effect<S>,
        state: &'a State,
        diagnostic: &'a HostPartialReadDiagnostic,
        duration: Duration,
        progress: ProgressInfo,
    },
    EffectFailed {
        effect: &'a Effect<S>,
        failure: &'a RecordedFailure<'a>,
        recovery: Option<&'a crate::plan::PlanError>,
        duration: Duration,
        progress: ProgressInfo,
    },
    EffectSkipped {
        effect: &'a Effect<S>,
        reason: &'a str,
        progress: ProgressInfo,
    },
    /// Heartbeat emitted while a wait poll loop is still alive.
    ///
    /// Emitted at `max(30s, interval * 5)` cadence with the elapsed time and
    /// last observed attributes so operators can see what the wait is reading.
    WaitPolling {
        effect: &'a Effect<S>,
        observation: WaitObservation<'a>,
        elapsed: Duration,
    },
    CascadeUpdateSucceeded {
        id: &'a ResourceId,
    },
    CascadeUpdateFailed {
        id: &'a ResourceId,
        error: &'a str,
    },
    RefreshStarted,
    RefreshSucceeded {
        id: &'a ResourceId,
    },
    RefreshFailed {
        id: &'a ResourceId,
        error: &'a HostError,
    },
    /// A terminal module constraint failed without an owning provider effect.
    ModuleConstraintFailed {
        failure: &'a RecordedFailure<'a>,
    },
}

pub struct FailureEventContext<'a> {
    pub recovery: Option<&'a crate::plan::PlanError>,
    pub duration: Duration,
    pub progress: ProgressInfo,
}

/// The only executor path that both publishes and retains an effect failure.
pub(super) fn record_effect_failure<S: Clone>(
    accumulator: &mut ExecutionAccumulator<S>,
    observer: &dyn ExecutionObserver<S>,
    effect: &Effect<S>,
    kind: EffectFailureKind,
    context: FailureEventContext<'_>,
) {
    accumulator.mutate(|result| {
        result.failures.record(
            observer,
            FailureReport::Effect {
                effect,
                kind,
                context,
            },
        );
    });
}

fn record_module_constraint_failure<S: Clone>(
    accumulator: &mut ExecutionAccumulator<S>,
    observer: &dyn ExecutionObserver<S>,
    error: ModuleConstraintGateError,
) {
    accumulator.mutate(|result| match error {
        ModuleConstraintGateError::UnavailableSecret(error) => result
            .failures
            .record(observer, FailureReport::ModuleConstraintResolution(error)),
        ModuleConstraintGateError::Violations(violations) => {
            for failure in violations.into_failures() {
                result
                    .failures
                    .record(observer, FailureReport::ModuleConstraint(Box::new(failure)));
            }
        }
    });
}

impl<'a, S> ExecutionEvent<'a, S> {
    /// Construct a start event for observer-focused tests without exposing the
    /// production start marker constructor.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn effect_started_for_test(effect: &'a Effect<S>) -> Self {
        wait::effect_started_for_test(effect)
    }
}

/// Observer trait for UI separation during plan execution.
///
/// Implementations must handle concurrent calls from parallel effect execution.
/// Use interior mutability (e.g., `Mutex`) if mutable state is needed.
pub trait ExecutionObserver<S = ModuleSource>: Send + Sync {
    fn on_event(&self, event: &ExecutionEvent<S>);
}

#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub struct NoopExecutionObserver;

#[cfg(any(test, feature = "test-utils"))]
impl<S> ExecutionObserver<S> for NoopExecutionObserver {
    fn on_event(&self, _event: &ExecutionEvent<S>) {}
}

/// Execute a plan by dispatching effects to a provider.
///
/// This function contains the core execution logic, including:
/// - Reference resolution via the canonical `ResolvedBindings` view
/// - Binding map updates after each effect
/// - Failure propagation (failed_bindings)
/// - Dependency skip
/// - Pending state refreshes
pub async fn execute_live_plan(
    provider: &crate::provider::ProviderRouter,
    input: LiveExecutionInput<'_>,
    observer: &dyn ExecutionObserver,
    shutdown: ShutdownToken,
) -> ExecutionOutcome {
    let catalog = input.provider_context.clone();
    let checks =
        crate::validation::deferred_types::TypeCheckSession::run_async(&catalog, async |session| {
            execute_runtime_plan(
                provider,
                provider,
                input.in_session(session),
                observer,
                shutdown,
            )
            .await
        })
        .await;
    publish_execution_checks(checks)
}

/// Test-only execution entry point for focused provider fixtures without an
/// initialized provider instance. Comparison routes are admitted from fixture resources.
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub async fn execute_live_plan_for_test(
    provider: &dyn HostProvider,
    input: LiveExecutionInput<'_>,
    observer: &dyn ExecutionObserver,
    shutdown: ShutdownToken,
) -> ExecutionOutcome {
    execute_test_runtime_plan(provider, input, observer, shutdown).await
}

#[cfg(test)]
pub(crate) type ExecutionInput<'a> = LiveExecutionInput<'a>;

#[cfg(test)]
async fn execute_plan(
    provider: &dyn crate::provider::Provider,
    input: LiveExecutionInput<'_>,
    observer: &dyn ExecutionObserver,
    shutdown: ShutdownToken,
) -> ExecutionOutcome {
    let mut boundary = crate::provider::ProviderBoundary::fixture(provider);
    let session = input
        .plan
        .provider_plan()
        .test_session(provider.name(), None, None);
    boundary.set_fixture_session(session, input.schemas);
    execute_test_runtime_plan(&boundary, input, observer, shutdown).await
}

pub async fn execute_saved_plan(
    provider: &crate::provider::ProviderRouter,
    input: SavedExecutionInput<'_>,
    observer: &dyn ExecutionObserver<SavedModuleSource>,
    shutdown: ShutdownToken,
) -> ExecutionOutcome<SavedModuleSource> {
    let catalog = input.provider_context.clone();
    let checks =
        crate::validation::deferred_types::TypeCheckSession::run_async(&catalog, async |session| {
            execute_runtime_plan(
                provider,
                provider,
                input.in_session(session),
                observer,
                shutdown,
            )
            .await
        })
        .await;
    publish_execution_checks(checks)
}

fn publish_execution_checks<S>(
    checks: crate::validation::deferred_types::ProviderTypeCheckResult<ExecutionOutcome<S>>,
) -> ExecutionOutcome<S> {
    let mut sink = ExecutionTypeCheckSink {
        diagnostics: Vec::new(),
    };
    let mut outcome = checks.publish(&mut sink);
    let result = match &mut outcome {
        ExecutionOutcome::Completed(result) | ExecutionOutcome::Cancelled(result) => result,
    };
    for diagnostic in sink.diagnostics {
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
    outcome
}

struct ExecutionTypeCheckSink {
    diagnostics: Vec<crate::validation::deferred_types::ProviderTypeCheckDiagnostic>,
}
impl crate::validation::deferred_types::ProviderTypeCheckSink for ExecutionTypeCheckSink {
    fn record(
        &mut self,
        diagnostic: crate::validation::deferred_types::ProviderTypeCheckDiagnostic,
    ) {
        self.diagnostics.push(diagnostic);
    }
}

async fn execute_runtime_plan<S: Clone + crate::resource::AnonymousIdentityModuleSource>(
    provider: &dyn HostProvider,
    comparison_provider: &crate::provider::ProviderRouter,
    mut input: RuntimeExecutionInput<'_, S>,
    observer: &dyn ExecutionObserver<S>,
    shutdown: ShutdownToken,
) -> ExecutionOutcome<S> {
    let (result, was_cancelled) = execute_effects_sequential(
        provider,
        comparison_provider,
        &mut input,
        observer,
        &shutdown,
    )
    .await;
    if was_cancelled {
        ExecutionOutcome::Cancelled(result)
    } else {
        ExecutionOutcome::Completed(result)
    }
}

#[cfg(any(test, feature = "test-utils"))]
async fn execute_test_runtime_plan(
    provider: &dyn HostProvider,
    input: LiveExecutionInput<'_>,
    observer: &dyn ExecutionObserver,
    shutdown: ShutdownToken,
) -> ExecutionOutcome {
    let (mut schemas, comparison_provider) = crate::provider::comparison_fixture_for_test(
        input.schemas,
        input.plan.effects().iter().map(Effect::resource_id),
    );
    for effect in input.plan.effects() {
        if let Some(resource) = effect.as_resource_ref() {
            let kind = if matches!(effect, Effect::Read { .. }) {
                crate::schema::SchemaKind::DataSource
            } else {
                crate::schema::SchemaKind::Resource
            };
            match resource {
                crate::parser::ResourceRef::Resource(resource) => {
                    crate::test_utils::complete_fixture_schema(
                        &mut schemas,
                        &resource.id,
                        kind,
                        &resource.attributes,
                    )
                }
                crate::parser::ResourceRef::DataSource(resource) => {
                    crate::test_utils::complete_fixture_schema(
                        &mut schemas,
                        &resource.id,
                        kind,
                        &resource.attributes,
                    )
                }
                _ => {}
            }
        }
        match effect {
            Effect::DeferredCreate(payload) => crate::test_utils::complete_fixture_schema(
                &mut schemas,
                payload.template.template_resource_id(),
                crate::schema::SchemaKind::Resource,
                payload.template.attributes(),
            ),
            Effect::DeferredReplace(payload) => crate::test_utils::complete_fixture_schema(
                &mut schemas,
                payload.template.template_resource_id(),
                crate::schema::SchemaKind::Resource,
                payload.template.attributes(),
            ),
            _ => {}
        }
    }
    let catalog = input.provider_context.clone();
    let checks =
        crate::validation::deferred_types::TypeCheckSession::run_async(&catalog, async |session| {
            let mut input = input.in_session(session);
            input.schemas = &schemas;
            execute_runtime_plan(provider, &comparison_provider, input, observer, shutdown).await
        })
        .await;
    publish_execution_checks(checks)
}

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-utils"))]
pub use provider_ready::prepare_provider_ready_config;
