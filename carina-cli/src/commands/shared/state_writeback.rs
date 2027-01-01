//! State write-back helpers shared between `apply` and `destroy`.
//!
//! These helpers translate the in-memory execution result into a persisted
//! `StateFile`: cleaning admitted compatibility records, building the post-apply state,
//! resolving exports, and (for destroy) removing destroyed resources.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::output_style::Colorize;
use carina_core::data_source_value::{DataSourceValues, ExecutableDataSourceValues};
use carina_core::effect::{
    DeferredReplaceDelete, DeletedInstanceKey, Effect, EffectGeneration,
    PriorInstanceDestroyDependencies,
};
#[cfg(test)]
use carina_core::executor::ExecutionResult;
use carina_core::executor::{AcceptedRequest, Applied, CheckpointResult};
use carina_core::parser::StateBlockAddress;
use carina_core::plan::{Plan, ReplaceDisplayInfo, ReplacementPreviousAttributesForStateWriteback};
#[cfg(test)]
use carina_core::provider::SentRecord;
use carina_core::provider::{
    AppliedIdentifier, HostIdentifiedCreate, InFlightCreate, InFlightPersistence,
    PersistedAttributes, ProviderRouter, ResolvedComparisonTable, UnknownCreateOutcome,
};
use carina_core::resource::{
    AbsoluteBindingAddress, Current, ModuleSource, PersistedDirectiveFieldChange,
    PersistedDirectives, ResolvedResource, ResolvedResourceId, Resource, ResourceId, SnapshotState,
};
#[cfg(test)]
use carina_core::resource::{PersistedDirectiveField, State, Value};
use carina_core::schema::{CompiledResourceSchema as ResourceSchema, SchemaRegistry};
use carina_core::value::PersistedExportValue;
#[cfg(test)]
use carina_core::value::PersistedValue;
use carina_state::{
    BackendError, CurrentInstance, DeposedAttributes, DeposedInstance, DeposedKey, ResourceState,
    RowBasis, StateBackend, StateFile,
};
use serde::{Deserialize, Serialize};

use crate::commands::plan::{LoadedUpstreamBindings, MovedOrigins};
use crate::commands::shared::incremental_state_saver::FinalStateBase;
use crate::commands::shared::lock_heartbeat::StateLockRef;
use crate::commands::shared::managed_refresh::{ApplyStateRemovals, RemovalAuthority};
use crate::error::{
    AppError, RetainedCurrentInstance, StateRowFailure, StateRowFallback, WritebackConflict,
};

mod post_writeback;
pub(crate) use post_writeback::PostWritebackState;

#[cfg(test)]
mod normal_displaced_tests;

#[cfg(test)]
fn absolute_binding(name: impl Into<String>) -> AbsoluteBindingAddress {
    carina_core::resource::absolute_binding_address_for_test(name)
}

#[cfg(test)]
pub(crate) fn post_writeback_fixture(
    state: StateFile,
    result: &ExecutionResult<ModuleSource>,
    resources: &[Resource<
        ModuleSource,
        carina_core::resource::NoPlaceholder,
        AbsoluteBindingAddress,
        (),
    >],
) -> PostWritebackState {
    ApplyStateSaveInputs::<ModuleSource>::new_for_test(
        Vec::new(),
        Plan::new(),
        SchemaRegistry::new(),
        None,
        ApplyStateRemovals::new(
            carina_state::ResolvedRemovedClaims::resolve(&[], None),
            Default::default(),
        ),
    )
    .build_state(
        state,
        &carina_core::test_utils::execution_checkpoint(result.clone()),
    )
    .with_resources_for_test(resources)
}

#[cfg(test)]
fn root_resource_ref(
    binding: impl Into<String>,
    attribute: impl Into<String>,
    fields: Vec<String>,
) -> Value {
    carina_core::resource::Value::<
        carina_core::resource::NoPlaceholder,
        carina_core::resource::RelativeBindingName,
    >::resource_ref(binding.into(), attribute.into(), fields)
    .resolve_root_for_test()
}

#[cfg(test)]
trait WithTestBinding {
    fn with_test_binding(self, binding: impl Into<String>) -> Self;
}

#[cfg(test)]
impl<S, P: carina_core::resource::PlaceholderKind> WithTestBinding for Resource<S, P> {
    fn with_test_binding(mut self, binding: impl Into<String>) -> Self {
        self.binding = Some(absolute_binding(binding));
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedDirectiveChange {
    pub(crate) resource_id: ResolvedResourceId,
    pub(crate) fields: Vec<PersistedDirectiveFieldChange>,
}

/// Describe managed resources whose authored, persisted directives differ
/// from the row currently in state and have no managed mutation in the plan.
///
/// Resources already handled by a mutating effect persist their desired
/// metadata through normal apply writeback. The remaining state-only set uses
/// the same full routed identity as planning; a row owned by another provider
/// instance is infrastructure to create, not metadata to rewrite in place.
pub(crate) fn persisted_directive_changes<S>(
    state_file: Option<&StateFile>,
    resources: &[ResolvedResource<S>],
    plan: &Plan<S>,
) -> Vec<PersistedDirectiveChange> {
    let Some(state_file) = state_file else {
        return Vec::new();
    };
    let mutated_resource_ids = plan
        .effects()
        .iter()
        .filter(|effect| effect.is_mutating())
        .map(|effect| effect.resource_id().clone())
        .collect::<HashSet<_>>();
    resources
        .iter()
        .filter_map(|resource| {
            if mutated_resource_ids.contains(&resource.id) {
                return None;
            }
            let row = state_file.find_resource_for_id(&resource.id)?;
            let desired = PersistedDirectives::desired_for(resource);
            let fields = row.directives().field_changes_to(&desired);

            (!fields.is_empty()).then(|| PersistedDirectiveChange {
                resource_id: resource.resolved_id(),
                fields,
            })
        })
        .collect()
}

/// Apply a previously computed directive change set without rebuilding any
/// resource rows. The only mutable bytes are the selected rows' `directives`;
/// serial/version bookkeeping remains the responsibility of the state writer.
pub(crate) fn apply_persisted_directive_changes<S>(
    state: &mut StateFile,
    resources: &[ResolvedResource<S>],
    changes: &[PersistedDirectiveChange],
) -> Result<(), AppError> {
    let resources_by_id = resources
        .iter()
        .map(|resource| (resource.resolved_id(), resource))
        .collect::<HashMap<_, _>>();

    for change in changes {
        let resource = resources_by_id.get(&change.resource_id).ok_or_else(|| {
            AppError::PersistedDirectiveTargetMissingFromDesired {
                resource_id: Box::new(change.resource_id.clone()),
            }
        })?;
        let desired = PersistedDirectives::desired_for(resource);
        if !state.update_resource_directives(&change.resource_id, desired) {
            return Err(AppError::PersistedDirectiveTargetMissingFromLockedState {
                resource_id: Box::new(change.resource_id.clone()),
            });
        }
    }
    Ok(())
}

/// Queue a state refresh for a resource after a failed operation.
///
/// This is kept for use by tests in `tests.rs`. The core executor has its own
/// internal version.
#[cfg(test)]
pub(crate) fn queue_state_refresh(
    pending_refreshes: &mut HashMap<ResourceId, AppliedIdentifier>,
    id: &ResourceId,
    identifier: &AppliedIdentifier,
) {
    pending_refreshes.insert(id.clone(), identifier.clone());
}

/// Evidence that export resolution follows no provider writes in this command.
/// Minted only from the export-only apply context or the completed read-only
/// state-refresh context; neither context is available after executor execution.
pub(crate) struct NoProviderWrites {
    _private: (),
}

impl NoProviderWrites {
    pub(in crate::commands) fn from_export_only_apply(
        _: &crate::commands::apply::SourceApplyPersistExports,
    ) -> Self {
        Self { _private: () }
    }

    pub(in crate::commands) fn from_state_refresh(
        _: &crate::commands::state::RefreshedState<'_>,
    ) -> Self {
        Self { _private: () }
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self { _private: () }
    }
}

mod managed_observations {
    use super::{Current, HashMap, NoProviderWrites, ResourceId, SchemaRegistry, StateFile};

    /// Managed observations admitted at the post-observation boundary.
    /// The private field prevents a pre-apply map from bypassing either
    /// state-row reconstruction or the no-provider-writes witness.
    #[derive(Debug, Clone)]
    pub(super) struct ManagedObservations {
        current: HashMap<ResourceId, Current>,
    }

    impl ManagedObservations {
        pub(super) fn from_saved_state<'a>(
            state: &StateFile,
            identities: impl Iterator<Item = &'a ResourceId>,
        ) -> Self {
            // Execution outcomes have already been materialized into these
            // rows. A completed delete with no current row is explicitly Absent;
            // a surviving or recreated current row remains authoritative.
            let mut current = HashMap::new();
            Self::overlay_state_rows(&mut current, state);
            for id in identities {
                current
                    .entry(id.clone())
                    .or_insert_with(|| Current::absent(id.clone()));
            }
            Self { current }
        }

        pub(super) fn without_mutations(
            _no_provider_writes: NoProviderWrites,
            observations: &HashMap<ResourceId, Current>,
            state: &StateFile,
            schemas: &SchemaRegistry,
        ) -> Self {
            let mut current = observations.clone();
            for row in state.resources() {
                let id = row.id().into_inner();
                let Some(observation) = current.get_mut(&id) else {
                    continue;
                };
                let mut snapshot = match observation {
                    Current::Present(present) => present.state().clone(),
                    Current::MissingIdentifier(unidentified) => unidentified.state().clone(),
                    Current::Absent(_absent) => continue,
                    Current::CreateInFlight(_pending) => continue,
                    Current::CreateOutcomeUnknown(_unknown) => continue,
                };
                // State refresh uses its cancellation-aware read loop instead
                // of `read_managed_state_with_retry`, so it still needs this
                // restoration of provider-omitted write-only values.
                state.restore_recorded_write_only_attributes_in_state(&mut snapshot, schemas);
                observation
                    .state_bearing_mut()
                    .expect("only state-bearing observations reach write-only restoration")
                    .apply_transformed_state(snapshot);
            }
            Self { current }
        }

        fn overlay_state_rows(current: &mut HashMap<ResourceId, Current>, state: &StateFile) {
            for row in state.resources() {
                let id = row.id().into_inner();
                let observation = state.build_state_for_resource(&id);
                current.insert(id, observation);
            }
        }

        pub(super) fn current(&self) -> &HashMap<ResourceId, Current> {
            &self.current
        }
    }
}

/// Managed identities and observations ready for export resolution after an
/// apply or state refresh.
///
/// Resources supply binding identities and schema correspondence only.
/// Managed values after execution come from the state rows produced by
/// writeback, including recorded create/read outcomes. Missing rows classify
/// known identities as Absent; the executor's pre-apply snapshots cannot enter
/// this view. After execution, `PostWritebackState` supplies the writeback rows,
/// outcome identities and full resource list, including runtime children.
/// Without provider writes, refreshed observations enter behind
/// `NoProviderWrites` and supply all readable values.
///
/// Saved rows supply accepted write-only values omitted by provider reads;
/// values returned by the provider take precedence. Accepted nested write-only
/// values come from the same current state rows.
/// Transient data-source values remain separate because they have no managed
/// state rows (carina#3266, carina#3271).
#[derive(Debug, Clone)]
pub(crate) struct PostApplyStates<S = ModuleSource> {
    managed_resources:
        Vec<Resource<S, carina_core::resource::NoPlaceholder, AbsoluteBindingAddress, ()>>,
    managed_observations: managed_observations::ManagedObservations,
    accepted: carina_core::provider::RawSavedAttrs,
    data_source_values: DataSourceValues<ModuleSource, ()>,
}

impl<S: Clone> PostApplyStates<S> {
    /// Use resources, rows and outcome identities captured by the same writeback.
    pub(crate) fn from_execution(
        data_source_values: &ExecutableDataSourceValues,
        post_writeback: &PostWritebackState<S>,
    ) -> Self {
        post_writeback.post_apply_states(data_source_values)
    }
}

impl PostApplyStates {
    /// Combine refreshed observations when no mutation ran in this process.
    ///
    /// Refreshed observations are authoritative; saved rows supply only
    /// accepted write-only values that the provider cannot return.
    pub(crate) fn without_mutations(
        no_provider_writes: NoProviderWrites,
        resources: &[Resource<
            ModuleSource,
            carina_core::resource::NoPlaceholder,
            AbsoluteBindingAddress,
            (),
        >],
        managed_current: &HashMap<ResourceId, Current>,
        data_source_values: &DataSourceValues,
        state: &StateFile,
        schemas: &SchemaRegistry,
    ) -> Self {
        let managed_observations = managed_observations::ManagedObservations::without_mutations(
            no_provider_writes,
            managed_current,
            state,
            schemas,
        );
        Self::from_observations(
            resources,
            managed_observations,
            data_source_values.clone().into_value_snapshot(),
            state,
        )
    }
}

impl<S: Clone> PostApplyStates<S> {
    fn from_observations(
        resources: &[Resource<
            S,
            carina_core::resource::NoPlaceholder,
            AbsoluteBindingAddress,
            (),
        >],
        managed_observations: managed_observations::ManagedObservations,
        data_source_values: DataSourceValues<ModuleSource, ()>,
        state: &StateFile,
    ) -> Self {
        Self {
            managed_resources: resources.to_vec(),
            managed_observations,
            accepted: state.build_saved_attrs(),
            data_source_values,
        }
    }

    pub(crate) fn managed_current(&self) -> &HashMap<ResourceId, Current> {
        self.managed_observations.current()
    }

    pub(crate) fn data_source_values(&self) -> &DataSourceValues<ModuleSource, ()> {
        &self.data_source_values
    }
}

/// Immutable inputs shared by every checkpoint and the final apply write.
///
/// Owning these together prevents the background saver and final write from
/// silently diverging on the desired resources, plan, schemas, or saved-plan
/// secret hashes.
fn writeback_comparison_ids<'a, S>(
    sorted_resources: &'a [ResolvedResource<S>],
    plan: &'a Plan<S>,
) -> Vec<&'a ResourceId> {
    let mut ids = sorted_resources
        .iter()
        .map(|resource| &resource.id)
        .collect::<Vec<_>>();
    for effect in plan.effects() {
        match effect {
            Effect::DeferredCreate(payload) => {
                ids.push(payload.template.template_resource_id());
            }
            Effect::DeferredReplace(payload) => {
                ids.push(payload.template.template_resource_id());
            }
            Effect::Read { .. }
            | Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Update { .. }
            | Effect::Delete { .. }
            | Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. }
            | Effect::Wait { .. } => {}
        }
    }
    ids
}

#[derive(Default)]
struct StateRowEncoding {
    #[cfg(any(test, feature = "test-utils"))]
    fail_row: Option<String>,
}

impl StateRowEncoding {
    fn check(&self, _id: &ResourceId) -> Result<(), AppError> {
        #[cfg(any(test, feature = "test-utils"))]
        if self.fail_row.as_deref().is_some_and(|fail_row| {
            let id = _id.to_string();
            fail_row.split(',').any(|address| address == id)
        }) {
            return Err(AppError::from_resource_state_encoding(
                _id.clone(),
                carina_state::ResourceStateEncodingError::StateRowProjection(
                    serde_json::Error::io(std::io::Error::other(format!(
                        "injected state encoding failure for {_id}"
                    ))),
                ),
            ));
        }
        Ok(())
    }
}

fn resolve_key_releases<S>(
    plan: &Plan<S>,
    schemas: &SchemaRegistry,
) -> Result<Vec<(usize, carina_core::schema::FieldName)>, AppError> {
    let mut releases = Vec::new();
    for (index, effect) in plan.effects().iter().enumerate() {
        let Some(release) = effect.as_release_list_keys() else {
            continue;
        };
        let schema = schemas
            .get(
                &release.id().provider,
                &release.id().resource_type,
                carina_core::schema::SchemaKind::Resource,
            )
            .ok_or_else(|| {
                BackendError::InvalidState(format!(
                    "cannot apply keyed list release for {}: validated schema is missing",
                    release.id()
                ))
            })?;
        let keyed = schema.schema().effective_attribute(release.attribute()).and_then(|attribute| attribute.keyed_partial_update()).ok_or_else(|| {
            BackendError::InvalidState(format!("cannot apply keyed list release for {}.{}: validated keyed partial-update declaration is missing", release.id(), release.attribute()))
        })?;
        if keyed.key_field() != release.key_field() {
            return Err(BackendError::InvalidState(format!("cannot apply keyed list release for {}.{}: saved key field '{}' does not match validated schema key field '{}'", release.id(), release.attribute(), release.key_field(), keyed.key_field())).into());
        }
        releases.push((index, keyed.key_field().clone()));
    }
    Ok(releases)
}

enum ResolvedRemoval {
    Cleanup,
    Missing(Box<super::managed_refresh::ConfirmedNotFound>),
    AlreadyRemoved,
}

struct ResolvedStateRemovals {
    rows: Vec<(ResolvedResourceId, ResolvedRemoval)>,
}

impl ResolvedStateRemovals {
    fn new<S>(plan: &Plan<S>, removals: &ApplyStateRemovals) -> Result<Self, AppError> {
        let mut rows = Vec::new();
        for effect in plan.effects() {
            if let Effect::Remove { id } = effect {
                let removal = match removals.authority(id)? {
                    RemovalAuthority::Explicit | RemovalAuthority::RecordedInSavedPlan => {
                        ResolvedRemoval::Cleanup
                    }
                    RemovalAuthority::ConfirmedMissing(evidence) => {
                        ResolvedRemoval::Missing(Box::new(evidence.clone()))
                    }
                    RemovalAuthority::AlreadyRemoved => ResolvedRemoval::AlreadyRemoved,
                };
                rows.push((id.clone(), removal));
            }
        }
        Ok(Self { rows })
    }

    fn cleanup(&self, id: &ResolvedResourceId) -> bool {
        self.rows
            .iter()
            .any(|(row, action)| row == id && matches!(action, ResolvedRemoval::Cleanup))
    }

    fn apply_to(&self, state: &mut StateFile) -> Vec<(ResourceId, AppError)> {
        let mut failures = Vec::new();
        for (id, action) in &self.rows {
            let result = match action {
                ResolvedRemoval::Cleanup => Ok(()),
                ResolvedRemoval::Missing(evidence) => {
                    super::managed_refresh::retire_confirmed_missing(state, evidence).map(|_| ())
                }
                ResolvedRemoval::AlreadyRemoved
                    if state
                        .find_resource_for_id(id.as_inner())
                        .is_some_and(ResourceState::has_current_instance) =>
                {
                    Err(AppError::Validation(format!(
                        "Cannot skip saved removal for {}: the persisted current instance changed; create a new plan before applying",
                        id.human()
                    )))
                }
                ResolvedRemoval::AlreadyRemoved => Ok(()),
            };
            if let Err(error) = result {
                failures.push((id.as_inner().clone(), error));
            }
        }
        failures
    }
}

pub(super) struct AssembledState {
    state: StateFile,
    failures: Vec<StateRowFailure>,
    mark: Option<carina_core::executor::MutationMark>,
    skipped_retirements: Vec<super::managed_refresh::SkippedRetirement>,
}

impl AssembledState {
    pub(super) fn without_failures(
        state: StateFile,
        mark: Option<carina_core::executor::MutationMark>,
    ) -> Self {
        Self {
            state,
            failures: Vec::new(),
            mark,
            skipped_retirements: Vec::new(),
        }
    }

    pub(super) fn state(&self) -> &StateFile {
        &self.state
    }

    pub(super) fn state_mut(&mut self) -> &mut StateFile {
        &mut self.state
    }

    pub(super) fn has_failures(&self) -> bool {
        !self.failures.is_empty()
    }

    pub(super) fn covered_mutations(&self) -> Option<&carina_core::executor::MutationMark> {
        if self.has_failures() || !self.skipped_retirements.is_empty() {
            None
        } else {
            self.mark.as_ref()
        }
    }

    pub(super) fn skipped_retirements(&self) -> &[super::managed_refresh::SkippedRetirement] {
        &self.skipped_retirements
    }

    pub(super) fn finish(
        self,
        errors: Vec<AppError>,
        project_dir: &std::path::Path,
    ) -> Result<(), AppError> {
        crate::error::StateRecordingFailures::finish(self.failures, errors, project_dir)
    }

    #[cfg(test)]
    pub(super) fn into_parts(self) -> (StateFile, Vec<StateRowFailure>) {
        (self.state, self.failures)
    }
}

pub(crate) struct ApplyStateSaveInputs<S = ModuleSource> {
    sorted_resources: Vec<ResolvedResource<S>>,
    plan: Plan<S>,
    schemas: SchemaRegistry,
    planned_secret_hashes: Option<HashMap<ResourceId, PersistedAttributes>>,
    comparisons: ResolvedComparisonTable,
    references: Option<carina_core::references::ResolvedReferences>,
    final_desired: Option<crate::wiring::ReleaseWitness>,
    name_override_cleanup: carina_core::name_override::NameOverrideCleanup,
    removals: ApplyStateRemovals,
    resolved_removals: ResolvedStateRemovals,
    recovery_state: Option<StateFile>,
    releases: Vec<(usize, carina_core::schema::FieldName)>,
    row_encoding: StateRowEncoding,
}

impl<S: Clone> ApplyStateSaveInputs<S> {
    pub(crate) fn new(
        sorted_resources: Vec<ResolvedResource<S>>,
        plan: Plan<S>,
        schemas: SchemaRegistry,
        planned_secret_hashes: Option<HashMap<ResourceId, PersistedAttributes>>,
        removals: ApplyStateRemovals,
        provider: &ProviderRouter,
        locked_state: Option<&StateFile>,
    ) -> Result<Self, AppError> {
        let resolved_removals = ResolvedStateRemovals::new(&plan, &removals)?;
        if let Some(state) = locked_state {
            let failures = resolved_removals.apply_to(&mut state.clone());
            if let Some((_, error)) = failures.into_iter().next() {
                return Err(error);
            }
            for resource in &sorted_resources {
                removals.confirms_displaced_missing(state, &resource.id)?;
            }
        }
        let releases = resolve_key_releases(&plan, &schemas)?;
        let comparison_ids = writeback_comparison_ids(&sorted_resources, &plan);
        let comparisons = provider.resolve_comparisons(&schemas, comparison_ids)?;
        Ok(Self {
            sorted_resources,
            plan,
            schemas,
            planned_secret_hashes,
            comparisons,
            references: None,
            final_desired: None,
            name_override_cleanup: Default::default(),
            removals,
            resolved_removals,
            recovery_state: locked_state.cloned(),
            releases,
            row_encoding: StateRowEncoding::default(),
        })
    }

    pub(crate) fn with_invocation_hooks(self, _hooks: &crate::runtime::InvocationHooks) -> Self {
        Self {
            row_encoding: StateRowEncoding {
                #[cfg(any(test, feature = "test-utils"))]
                fail_row: _hooks.fail_state_row.clone(),
            },
            ..self
        }
    }

    #[cfg(test)]
    pub(crate) fn with_recovery_state(mut self, state: Option<&StateFile>) -> Self {
        self.recovery_state = state.cloned();
        self
    }

    pub(crate) fn with_reference_evidence(
        mut self,
        references: Option<carina_core::references::ResolvedReferences>,
    ) -> Self {
        self.references = references;
        self
    }

    pub(crate) fn with_final_desired(mut self, desired: crate::wiring::ReleaseWitness) -> Self {
        self.final_desired = Some(desired);
        self
    }

    pub(crate) fn with_name_override_cleanup(
        mut self,
        cleanup: carina_core::name_override::NameOverrideCleanup,
    ) -> Self {
        self.name_override_cleanup = cleanup;
        self
    }

    pub(crate) fn schemas(&self) -> &SchemaRegistry {
        &self.schemas
    }

    /// The same required removal authority drives persistence, reporting and
    /// subsequent state rebuilds; callers cannot supply separate collections.
    pub(crate) async fn execute_state_only_effects(
        &self,
        color_mode: crate::output_style::ColorMode,
        state: Option<&mut StateFile>,
        writer: &super::incremental_state_saver::MidRunStateWriter,
        cancel: &carina_core::shutdown::ShutdownToken,
    ) -> Result<usize, AppError> {
        self.removals
            .persist(state, writer, &self.sorted_resources, &self.schemas, cancel)
            .await?;
        super::effect_execution::execute_state_only_effects(
            color_mode,
            self.plan.effects(),
            &self.removals,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        sorted_resources: Vec<ResolvedResource<S>>,
        plan: Plan<S>,
        schemas: SchemaRegistry,
        planned_secret_hashes: Option<HashMap<ResourceId, PersistedAttributes>>,
        removals: ApplyStateRemovals,
    ) -> Self {
        let comparison_ids = writeback_comparison_ids(&sorted_resources, &plan);
        let (schemas, provider) =
            carina_core::provider::comparison_fixture_for_test(&schemas, comparison_ids);
        Self::new(
            sorted_resources,
            plan,
            schemas,
            planned_secret_hashes,
            removals,
            &provider,
            None,
        )
        .expect("test state-save inputs must resolve every comparison")
    }
}

/// Source inputs for resolving exports against the resources owned by writeback.
///
/// Saved-plan apply supplies no inputs and preserves existing exports.
pub(crate) struct ExportResolutionInputs<'a> {
    pub export_params: &'a carina_core::validation::ExportsCheckedPreApply<
        carina_core::parser::ExpandedInferredExportParam,
    >,
    /// Total post-read outcomes. Apply-time reads replace their deferred
    /// entries before this reaches export resolution.
    pub data_source_values: &'a ExecutableDataSourceValues,
    pub remote_bindings: &'a LoadedUpstreamBindings,
    /// Loaded provider custom types used when post-apply bindings make a
    /// previously deferred export expression concrete.
    pub provider_context: &'a carina_core::parser::LoadedProviderContext,
}

/// Input parameters for `finalize_apply`.
///
/// Groups the execution result, resource data, and backend configuration
/// needed to save state after an apply operation.
pub(crate) struct FinalizeApplyInput<'a, S = ModuleSource> {
    pub result: &'a CheckpointResult<S>,
    pub state_base: FinalStateBase,
    pub state_save_inputs: Arc<ApplyStateSaveInputs<S>>,
    /// `Some(inputs)` rebuilds `state.exports` from the source
    /// configuration's `exports {}` block — empty `params` clears the
    /// map (#2932). `None` preserves the existing `state.exports` and
    /// is used by `apply --plan` because saved plan files do not
    /// persist `export_params` today; with `None` the apply path
    /// neither resolves nor wipes them, leaving the prior values
    /// intact for the next source-driven `carina apply` to
    /// reconcile.
    pub export_resolution_inputs: Option<ExportResolutionInputs<'a>>,
    pub backend: &'a dyn StateBackend,
    pub lock: StateLockRef<'a>,
    /// Wait-binding aliases (carina#3085). When export expressions
    /// reference a `wait` binding (`exports { x = cert_issued.arn }`),
    /// these make `<wait-binding>.<attr>` resolve to `<target>.<attr>`
    /// at writeback, the same passthrough the plan path now applies.
    /// Empty when the configuration declares no `wait` bindings, or
    /// for the `apply --plan` path that has no source-side wait view
    /// (paired with `export_resolution_inputs: None`, so no export resolution
    /// runs there anyway).
    pub wait_aliases: &'a [carina_core::binding_index::WaitAliasSpec],
    /// Pre-resolve snapshot of every `LiveComposition` in the
    /// configuration: each one carries its **authored**
    /// `ResourceRef` attribute values (e.g. `role_arn = role.arn`),
    /// not the pre-apply-resolved concrete values.
    ///
    /// `apply` mutates a working copy of `sorted_resources`
    /// in-place via `resolve_refs_with_state_and_remote` at the head
    /// of the pipeline, which collapses every `ResourceRef` —
    /// including the ones inside composition `attributes` — into
    /// pre-apply concrete values. By the time `finalize_apply`
    /// runs, the resolved copy holds the *pre-apply* values, and a
    /// post-apply re-resolve has nothing to chase.
    ///
    /// This field carries the unresolved snapshot taken **before**
    /// that head-of-pipeline pass, so the export-resolution path
    /// (#3169 / #3177) can re-resolve compositions against the
    /// post-apply state. Empty for the `apply --plan` path, where
    /// `export_resolution_inputs` is also `None` and no export resolution
    /// runs.
    pub pre_resolve_compositions: &'a [carina_core::resource::LiveComposition],
}

/// Export writeback result split by per-export outcome.
///
/// This deliberately avoids the all-or-nothing `HashMap` shape that
/// caused carina#3551: a partially failed apply can leave exports that
/// depend on the failed resource unresolved, but carina#3498 requires
/// successfully completed resources from the same run to still be
/// persisted. Resolved exports are written to `state.exports`; skipped
/// exports are omitted, surfaced per-export on stdout, and returned to the
/// caller as [`SkippedExports`] for exit-status handling.
pub(crate) struct ExportResolution {
    /// Exports that resolved to concrete JSON and are safe to persist.
    resolved: HashMap<String, PersistedExportValue>,
    /// Exports omitted because their value still depends on unresolved
    /// apply-time data.
    skipped: Vec<SkippedExport>,
}

/// Export names that could not be written during an otherwise successful
/// state writeback.
///
/// [`ExportResolution::write_into`] returns this after merging resolved values
/// into an in-memory state file. Command callers must carry it through the
/// backend save and only then choose a failing exit status, preserving the
/// partial-apply writeback contract.
///
/// That returned API flow is the real fix; `must_use` is an extra compile-time
/// tripwire against a future caller silently discarding the summary.
#[must_use = "skipped export summaries must be handled after state is saved"]
#[derive(Debug, Default)]
pub(crate) struct SkippedExports {
    names: Vec<String>,
}

impl SkippedExports {
    #[cfg(test)]
    pub(crate) fn from_names_for_test(names: &[&str]) -> Self {
        Self {
            names: names.iter().map(|name| (*name).to_string()).collect(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub(crate) fn count_description(&self) -> String {
        format!(
            "{} export{} not written",
            self.len(),
            if self.len() == 1 { "" } else { "s" },
        )
    }

    pub(crate) fn write_failure_description(&self) -> String {
        format!(
            "{} to state: {}",
            self.count_description(),
            self.names.join(", "),
        )
    }

    pub(crate) fn failure_message(&self) -> String {
        format!(
            "{} (see '! export ...' lines above).",
            self.write_failure_description(),
        )
    }
}

impl ExportResolution {
    /// Persist export resolution into `state.exports` and emit one
    /// operator-visible stdout line per omitted export.
    ///
    /// This is a three-way merge: resolved exports win with their new
    /// values, skipped exports preserve any prior persisted value, and
    /// names absent from both sets are dropped so source-side export
    /// removals still converge (carina#3551, carina#2932).
    ///
    /// Consumes `self` and returns a [`SkippedExports`] summary that callers
    /// thread through state saving into the command's exit status
    /// (carina#3710). This also prevents callers from reading only the resolved
    /// half and silently dropping skipped diagnostics
    /// (carina#3551 / CLAUDE.md "Long-term view alongside root-cause").
    pub(crate) fn write_into(
        self,
        color_mode: crate::output_style::ColorMode,
        state: &mut StateFile,
    ) -> SkippedExports {
        let Self { resolved, skipped } = self;
        let mut next = HashMap::new();
        for skipped in &skipped {
            println!("{}", render_skipped(color_mode, skipped));
            if let Some(prior) = state.exports.get(&skipped.name) {
                next.insert(skipped.name.clone(), prior.clone());
            }
        }
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: distinct resolved exports have explicit precedence over retained skipped entries
        for (name, value) in resolved {
            next.insert(name, value);
        }
        state.exports = next;

        SkippedExports {
            names: skipped.into_iter().map(|export| export.name).collect(),
        }
    }

    #[cfg(test)]
    pub(crate) fn into_parts(self) -> (HashMap<String, PersistedExportValue>, Vec<SkippedExport>) {
        (self.resolved, self.skipped)
    }
}

fn render_skipped(color_mode: crate::output_style::ColorMode, skipped: &SkippedExport) -> String {
    format!(
        "  {} export {} not written: {}",
        "!".yellow(color_mode),
        skipped.name,
        skipped.reason
    )
}

/// Diagnostic for an export omitted during state writeback.
///
/// carina#3551 showed that unresolved sibling-resource references must
/// not abort the whole writeback after carina#3498 made partial apply
/// persistence meaningful. The reason is pre-formatted diagnostic text
/// for the operator-visible progress log on stdout, not data intended
/// for programmatic matching.
#[derive(Debug)]
pub(crate) struct SkippedExport {
    /// Export name from the source `exports {}` block.
    name: String,
    /// Pre-formatted human reason for the omission. This is
    /// diagnostic data for the progress log on stdout, not a stable
    /// machine contract.
    reason: String,
}

/// Resolve export expressions using bindings built from applied state.
///
/// `post_apply_states` carries managed resources, including runtime children.
/// `pre_resolve_compositions` supplies compositions synthesised by module-call
/// expansion (`expand_module_call`). Virtual resources are not persisted to
/// `state.resources` because they have no provider-side identity, so a
/// writeback that consults `state.resources` alone misses module-call
/// bindings — a downstream `exports { x = my_module_call.attr }` then
/// fails with `unresolved reference my_module_call.attr` even though
/// `carina plan` rendered the value cleanly. Issue #2479.
///
/// # Post-apply composition re-resolution (#3169)
///
/// Before #3177 this function fed `sorted_resources` directly into
/// `from_resources_with_state`. That captured each composition's
/// **pre-apply** attribute snapshot — for a composition whose
/// `attributes.role_arn = role.arn` and a managed `role` that was
/// `Replace`d during apply, the pre-apply `role.arn` was the
/// *old* ARN. The writeback path then wrote that stale ARN into
/// `state.exports`, even though `state.resources[role].attributes.arn`
/// already held the new ARN. Issue #3169.
///
/// The resolver keeps managed resources separate and re-resolves composition
/// attributes against the post-apply view before exports use them:
///
/// 1. Build `post_apply_states` from writeback rows, outcome identities and the
///    full execution resource list, including runtime children. Classify missing
///    rows as Absent and keep transient data-source values separate (carina#3266).
/// 2. Use those resources for managed binding identities and the authored
///    `pre_resolve_compositions` snapshot for the composition view.
/// 3. Build an observation-only managed view through
///    [`ResolvedBindings::post_observation_live`]. An unobserved resource has
///    no binding; configured attributes cannot stand in for a failed write.
/// 4. Re-resolve each composition's `ResourceRef`s against that view via
///    [`resolve_live_composition_refs_post_apply`] (#3175), so a composition that
///    references a Replaced managed gets the *post*-replace value.
/// 5. Layer the re-resolved compositions onto the bindings view via
///    `layer_live_compositions_post_apply` (#3176).
/// 6. Resolve export expressions against the combined view.
///
/// # Partial-apply tolerance (carina#3551 / carina#3498)
///
/// Export expressions can reference a resource attribute that remains
/// unresolved because that resource's Create or Update failed while
/// earlier resources in the same apply succeeded. Those per-export
/// resolution failures are reported in [`ExportResolution::skipped`]
/// and omitted from `state.exports` so the writeback still persists
/// completed resources. Genuine serialization corruption remains an error
/// and aborts writeback.
pub(crate) struct ResolveExportValuesPostApplyInput<'a, S = ModuleSource> {
    pub export_params: &'a carina_core::validation::ExportsCheckedPreApply<
        carina_core::parser::ExpandedInferredExportParam,
    >,
    pub pre_resolve_compositions: &'a [carina_core::resource::LiveComposition],
    pub post_apply_states: &'a PostApplyStates<S>,
    pub remote_bindings: &'a LoadedUpstreamBindings,
    pub schemas: &'a SchemaRegistry,
    pub wait_aliases: &'a [carina_core::binding_index::WaitAliasSpec],
    pub provider_context: &'a carina_core::parser::LoadedProviderContext,
}

pub(crate) fn resolve_export_values_post_apply<S: Clone>(
    input: ResolveExportValuesPostApplyInput<'_, S>,
) -> Result<
    carina_core::validation::CheckedExportValues<carina_core::parser::ExpandedInferredExportParam>,
    AppError,
> {
    crate::wiring::settle_type_checks(
        carina_core::validation::deferred_types::TypeCheckSession::run(
            input.provider_context,
            |session| {
                use carina_core::resolver::resolve_live_composition_refs_post_apply;

                // Step 1: the post-apply state view was assembled by
                // the PostApplyStates constructor before this call.
                // See that type's doc-comment for the merge rule that pins
                // carina#3266 (data-source survives) and carina#3271 (state
                // refresh path uses the same shape).

                // compositions: fresh clone of the **pre-resolve** snapshot. Their
                // attributes still carry `ResourceRef`s, so the post-apply
                // resolver below can pick up the post-apply state values for
                // any managed sibling that was Replaced during apply
                // (#3169 / #3177).
                let mut compositions: Vec<carina_core::resource::LiveComposition> =
                    input.pre_resolve_compositions.to_vec();

                // Step 3: build the bindings view from the managed slice plus
                // post-apply states, **with data sources but no compositions yet**.
                // The compositions' attribute maps still hold pre-apply
                // `ResourceRef`s and need to be re-resolved against the
                // post-apply state in Step 4; only after that re-resolution can
                // they be layered into the bindings view. We use `post_observation_live`
                // with `compositions: &[]` here, then call
                // `layer_live_compositions_post_apply` once the re-resolution is done.
                // (carina#3181, carina#3248)
                let plan_input_current = carina_core::resource::into_plan_input_current_map(
                    input.post_apply_states.managed_current().clone(),
                    input.schemas,
                    &input.post_apply_states.managed_resources,
                );
                let mut bindings = crate::wiring::post_observation_live_bindings(
                    &input.post_apply_states.managed_resources,
                    &[],
                    &plan_input_current,
                    &input.post_apply_states.accepted.clone().lift(input.schemas),
                    input.post_apply_states.data_source_values(),
                    input.remote_bindings,
                    input.wait_aliases,
                );

                // Step 4: re-resolve each composition's attributes against the
                // post-apply bindings view. After this, a composition's
                // `role_arn = role.arn` no longer holds the pre-apply
                // `ResourceRef`; it holds the post-apply concrete value.
                resolve_live_composition_refs_post_apply(&mut compositions, &bindings, session)?;

                // Step 5: layer the re-resolved compositions onto the bindings view.
                // Now `exports { foo = some_module.role_arn }` resolves against
                // a binding whose `role_arn` is the post-apply value.
                bindings.layer_live_compositions_post_apply(&compositions)?;

                // Step 6: resolve the export expressions against the combined
                // view. The input is already checked at the pre-apply boundary, but a
                // reference can become concrete only after a successful mutation. Run the
                // same constructor again so the post-apply value is checked before the
                // serializer can observe it.
                let phase = carina_core::parser::retained::ProjectedPhase::apply_context(
                    &carina_core::resource::knowledge::KnowledgeContext::apply(&bindings),
                );
                carina_core::validation::resolve_export_values_post_apply(
                    input.export_params,
                    bindings,
                    session,
                    phase,
                )
                .map_err(AppError::Validation)
            },
        ),
        AppError::Validation,
    )
}

/// Convert post-apply checked export values into the state writeback shape.
///
/// Requiring [`carina_core::validation::CheckedExportValues`] here makes it
/// impossible to serialize the pre-apply display snapshot.
pub(crate) fn materialize_exports(
    export_params: &carina_core::validation::CheckedExportValues<
        carina_core::parser::ExpandedInferredExportParam,
    >,
) -> Result<ExportResolution, AppError> {
    use carina_core::value::SerializationError;

    let mut resolved_exports = HashMap::new();
    let mut skipped = Vec::new();
    for outcome in export_params.iter() {
        let param = match outcome {
            carina_core::validation::CheckedExportValue::Resolved(parameter) => parameter,
            carina_core::validation::CheckedExportValue::UnwrittenManaged { parameter, error } => {
                skipped.push(SkippedExport {
                    name: parameter.name.clone(),
                    reason: error.to_string(),
                });
                continue;
            }
        };
        if let Some(ref value) = param.value {
            match PersistedExportValue::encode(value) {
                Ok(json) => {
                    resolved_exports.insert(param.name.clone(), json);
                }
                Err(SerializationError::UnresolvedResourceRef { path, .. }) => {
                    skipped.push(SkippedExport {
                        name: param.name.clone(),
                        reason: format!("unresolved reference {path}"),
                    });
                }
                Err(SerializationError::UnknownNotAllowed { reason, .. }) => {
                    skipped.push(SkippedExport {
                        name: param.name.clone(),
                        reason: format!("value not yet known ({reason})"),
                    });
                }
                Err(SerializationError::UnresolvedInterpolation { .. }) => {
                    skipped.push(SkippedExport {
                        name: param.name.clone(),
                        reason: "unresolved interpolation".into(),
                    });
                }
                Err(SerializationError::UnresolvedCoalesce { .. }) => {
                    skipped.push(SkippedExport {
                        name: param.name.clone(),
                        reason: "unresolved coalesce expression".into(),
                    });
                }
                Err(SerializationError::UnresolvedFunctionCall { name, .. }) => {
                    skipped.push(SkippedExport {
                        name: param.name.clone(),
                        reason: format!("unresolved function call {name}(...)"),
                    });
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(ExportResolution {
        resolved: resolved_exports,
        skipped,
    })
}

pub(crate) struct ApplyStateSave<'a, S = ModuleSource> {
    pub state_file: StateFile,
    pub sorted_resources: &'a [ResolvedResource<S>],
    pub cumulative: &'a CheckpointResult<S>,
    pub plan: &'a Plan<S>,
    pub schemas: &'a SchemaRegistry,
}

/// Typed plan of state-file writes computed from an apply result.
///
/// Enforces the invariant that **upsert and cleanup are mutually
/// exclusive for any given `ResourceId`**: `add_upsert` and
/// `add_cleanup` reject overlapping writes with `WritebackConflict`.
/// Deposes intentionally coexist with an upsert, are applied after
/// upserts and before cleanups, and are merged by identifier plus
/// provider-instance routing.
///
/// `Effect::Move` finalizes the address transfer after Phase 1 writes the
/// `to` row. For
/// Move+Replace / Move+Update / Move+Create the `to` row is fed by
/// `applied_states[to]` (the provider's post-apply State); for a pure
/// rename, by `managed_current[to]` (which `materialize_moved_states`
/// has already populated from the `from` row before writeback runs). The
/// final typed move operation merges every source-side deposed generation
/// not deleted by this apply into `to`, then drops the stale `from` row. See
/// carina#3170 for the overwrite bug class this prevents.
pub(crate) struct WritebackPlan<'a, S = ModuleSource> {
    upserts: indexmap::IndexMap<ResourceId, PlannedUpsert<'a, S>>,
    deposes: Vec<PlannedDepose>,
    replacement_recovery: Vec<ReplacementRecovery<'a>>,
    remove_deposed: Vec<PlannedRemoveDeposed>,
    clear_currents: HashSet<ResolvedResourceId>,
    cleanups: HashSet<ResolvedResourceId>,
    moved_from_rows: HashSet<ResolvedResourceId>,
    failures: Vec<PendingRowFailure>,
    failed_rows: indexmap::IndexSet<ResourceId>,
}

/// A cause collected before row recovery has selected what can be recorded.
/// It becomes a StateRowFailure only after that recovery is complete.
struct PendingRowFailure {
    id: ResourceId,
    cause: AppError,
    context: RowFailureContext,
}

enum RowFailureContext {
    RecoverRow,
    KeyRelease,
    DeposedAttributes {
        identifier: String,
        provider_instance: Option<String>,
    },
}

impl PendingRowFailure {
    fn new(id: ResourceId, cause: AppError) -> Self {
        Self {
            id,
            cause,
            context: RowFailureContext::RecoverRow,
        }
    }

    fn deposed(id: ResourceId, instance: &DeposedInstance, cause: AppError) -> Self {
        Self {
            id,
            cause,
            context: RowFailureContext::DeposedAttributes {
                identifier: instance.identifier.clone(),
                provider_instance: instance.provider_instance.clone(),
            },
        }
    }

    #[cfg(test)]
    fn into_cause(self) -> AppError {
        self.cause
    }
}

/// One planned upsert. Carrying the desired `&ResolvedResource` here (rather
/// than re-deriving it from `sorted_resources` in the apply loop)
/// makes the "every upsert has a desired resource" invariant
/// representable in the type — there is no separate lookup that can
/// miss.
struct PlannedUpsert<'a, S = ModuleSource> {
    resource: &'a ResolvedResource<S>,
    source: UpsertSource<'a>,
}

/// Provenance of a row write. Keeping these cases separate prevents an
/// observed failure or continuation from taking the complete-state path.
enum UpsertSource<'a> {
    Complete {
        state: &'a SnapshotState,
        request: &'a AcceptedRequest,
    },
    Observed(&'a HostIdentifiedCreate),
    CreateInFlight(&'a InFlightCreate),
    Imported(&'a SnapshotState),
    CurrentPresent(&'a SnapshotState),
    CurrentCreateInFlight(&'a InFlightCreate),
    CreateOutcomeUnknown(&'a UnknownCreateOutcome),
    CurrentCreateOutcomeUnknown(&'a UnknownCreateOutcome),
    CurrentMissingIdentifier(&'a SnapshotState),
}

impl<'a> UpsertSource<'a> {
    fn fresh_create_record(&self) -> Option<&UnknownCreateOutcome> {
        use carina_core::executor::{AcceptedRequestKind, CreateProvenance};
        let provenance = match self {
            Self::Complete { request, .. } => match request.kind() {
                AcceptedRequestKind::Create(provenance) => provenance,
                AcceptedRequestKind::Update { .. } => return None,
            },
            Self::Observed(identified) => identified.writeback().provenance(),
            Self::CreateInFlight(pending) => match pending.persistence() {
                InFlightPersistence::Fresh(fresh) => fresh.writeback().provenance(),
                InFlightPersistence::Persisted => return None,
            },
            Self::CreateOutcomeUnknown(record) => return Some(record),
            _ => return None,
        };
        match provenance {
            CreateProvenance::Fresh(record) => Some(record),
            CreateProvenance::Resumed => None,
        }
    }

    fn created_identifier(&self) -> Option<&str> {
        match self {
            Self::Complete { state, .. } | Self::Imported(state) => state.identifier.as_deref(),
            Self::Observed(identified) => Some(identified.identifier().as_str()),
            Self::CreateInFlight(pending) => pending.identifier().map(|value| value.as_str()),
            Self::CurrentPresent(_state) => None,
            Self::CurrentCreateInFlight(_pending) => None,
            Self::CreateOutcomeUnknown(_unknown) => None,
            Self::CurrentCreateOutcomeUnknown(_unknown) => None,
            Self::CurrentMissingIdentifier(_state) => None,
        }
    }

    fn is_create_result(&self) -> bool {
        match self {
            Self::Complete { .. } => true,
            Self::Observed(_identified) => true,
            Self::CreateInFlight(pending) => {
                matches!(pending.persistence(), InFlightPersistence::Fresh(_))
            }
            Self::Imported(_state) => true,
            Self::CurrentPresent(_state) => false,
            Self::CurrentCreateInFlight(_pending) => false,
            Self::CreateOutcomeUnknown(_unknown) => true,
            Self::CurrentCreateOutcomeUnknown(_unknown) => false,
            Self::CurrentMissingIdentifier(_state) => false,
        }
    }

    fn preserves_row_after_delete(&self) -> bool {
        match self {
            Self::Observed(_identified) => true,
            Self::CreateInFlight(_pending) => true,
            Self::CurrentCreateInFlight(_pending) => true,
            Self::CreateOutcomeUnknown(_unknown) => true,
            Self::CurrentCreateOutcomeUnknown(_unknown) => true,
            Self::Complete { .. } => false,
            Self::Imported(_state) => false,
            Self::CurrentPresent(_state) => false,
            Self::CurrentMissingIdentifier(_state) => false,
        }
    }
}

struct PlannedDepose {
    id: ResolvedResourceId,
    instance: DeposedInstance,
    encoding_failure: Option<AppError>,
}

struct PlannedRemoveDeposed {
    id: ResolvedResourceId,
    key: DeposedKey,
}

enum ReplacementOutcome {
    CurrentRowOnly,
    CurrentRowRetireOldAddress(ResolvedResourceId),
    CreateAppliedDeposeOld(Box<PlannedDepose>),
    DeleteSucceededCreateAbsent(ResolvedResourceId),
    DeposedDeleteSucceeded(PlannedRemoveDeposed),
    KeepOld,
}

enum ReplacementCreateResult<'upsert, 'resource, S = ModuleSource> {
    Upsert(&'upsert PlannedUpsert<'resource, S>),
    Ended,
    Absent,
}

impl<'a, S> WritebackPlan<'a, S> {
    fn new() -> Self {
        Self {
            upserts: indexmap::IndexMap::new(),
            deposes: Vec::new(),
            replacement_recovery: Vec::new(),
            remove_deposed: Vec::new(),
            clear_currents: HashSet::new(),
            cleanups: HashSet::new(),
            moved_from_rows: HashSet::new(),
            failures: Vec::new(),
            failed_rows: indexmap::IndexSet::new(),
        }
    }

    fn fail(&mut self, id: ResourceId, error: AppError) {
        self.failed_rows.insert(id.clone());
        self.failures.push(PendingRowFailure::new(id, error));
    }

    fn note_conflict(&mut self, result: Result<(), WritebackConflict>) {
        if let Err(error) = result {
            let id = match &error {
                WritebackConflict::DuplicateUpsert { id }
                | WritebackConflict::UpsertCleanupOverlap { id } => id.clone(),
            };
            self.fail(id, error.into());
        }
    }

    fn claims(&self, id: &ResourceId, except: WriteClaim) -> bool {
        (except != WriteClaim::Upsert && self.upserts.contains_key(id))
            || (except != WriteClaim::ClearCurrent
                && self
                    .clear_currents
                    .iter()
                    .any(|claimed| claimed.as_inner() == id))
            || (except != WriteClaim::Cleanup
                && self.cleanups.iter().any(|claimed| claimed.as_inner() == id))
            || (except != WriteClaim::MovedFromRow
                && self
                    .moved_from_rows
                    .iter()
                    .any(|claimed| claimed.as_inner() == id))
    }

    /// Register an upsert for `resource` with `source`. The first call
    /// wins for this id; subsequent calls return `DuplicateUpsert`.
    /// Calling after `add_cleanup` for the same id returns
    /// `UpsertCleanupOverlap`.
    fn add_upsert(
        &mut self,
        resource: &'a ResolvedResource<S>,
        source: UpsertSource<'a>,
    ) -> Result<(), WritebackConflict> {
        let id = resource.resolved_id();
        if self.claims(id.as_inner(), WriteClaim::Upsert) {
            return Err(WritebackConflict::UpsertCleanupOverlap {
                id: id.into_inner(),
            });
        }
        if self.upserts.contains_key(id.as_inner()) {
            return Err(WritebackConflict::DuplicateUpsert {
                id: id.into_inner(),
            });
        }
        self.upserts
            .insert(id.into_inner(), PlannedUpsert { resource, source });
        Ok(())
    }

    /// Register a cleanup against `id`. Calling after `add_upsert(id)`
    /// returns `UpsertCleanupOverlap`. Cleanup is idempotent.
    fn add_cleanup(&mut self, id: ResolvedResourceId) -> Result<(), WritebackConflict> {
        if self.claims(id.as_inner(), WriteClaim::Cleanup) {
            return Err(WritebackConflict::UpsertCleanupOverlap {
                id: id.into_inner(),
            });
        }
        self.cleanups.insert(id);
        Ok(())
    }

    /// Register a provider verdict that clears the current create slot while
    /// retaining address metadata for any deposed generations.
    fn add_clear_current(&mut self, id: ResolvedResourceId) -> Result<(), WritebackConflict> {
        if self.claims(id.as_inner(), WriteClaim::ClearCurrent) {
            return Err(WritebackConflict::UpsertCleanupOverlap {
                id: id.into_inner(),
            });
        }
        self.clear_currents.insert(id);
        Ok(())
    }

    /// Claim a move source for the final typed row transfer. Unlike ordinary
    /// cleanup, finalization moves any still-live deposed generations to the
    /// destination before removing this whole source row.
    fn add_moved_from_row(&mut self, id: ResolvedResourceId) -> Result<(), WritebackConflict> {
        if self.claims(id.as_inner(), WriteClaim::MovedFromRow) {
            return Err(WritebackConflict::UpsertCleanupOverlap {
                id: id.into_inner(),
            });
        }
        self.moved_from_rows.insert(id);
        Ok(())
    }

    fn apply_replacement_outcome(
        &mut self,
        classified: ClassifiedReplacement<'a>,
    ) -> Result<(), WritebackConflict> {
        self.replacement_recovery.extend(classified.recovery);
        match classified.outcome {
            ReplacementOutcome::CurrentRowOnly | ReplacementOutcome::KeepOld => Ok(()),
            ReplacementOutcome::CurrentRowRetireOldAddress(id) => self.add_cleanup(id),
            ReplacementOutcome::CreateAppliedDeposeOld(depose) => {
                self.deposes.push(*depose);
                Ok(())
            }
            ReplacementOutcome::DeleteSucceededCreateAbsent(id) => {
                self.upserts.shift_remove(id.as_inner());
                self.add_cleanup(id)
            }
            ReplacementOutcome::DeposedDeleteSucceeded(remove) => {
                self.add_remove_deposed(remove.id, remove.key);
                Ok(())
            }
        }
    }

    fn add_remove_deposed(&mut self, id: ResolvedResourceId, key: DeposedKey) {
        self.remove_deposed.push(PlannedRemoveDeposed { id, key });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteClaim {
    Upsert,
    ClearCurrent,
    Cleanup,
    MovedFromRow,
}

#[derive(Clone)]
struct ReplacementDeleteInput<'a> {
    id: &'a ResolvedResourceId,
    identifier: &'a str,
    provider_instance: Option<String>,
    generation: &'a EffectGeneration,
    prior_dependencies: carina_core::effect::PriorInstanceDestroyDependencies,
    previous_attributes: Option<ReplacementPreviousAttributesForStateWriteback<'a>>,
}

fn delete_succeeded(
    successfully_deleted: &HashSet<DeletedInstanceKey>,
    id: &ResolvedResourceId,
    generation: &EffectGeneration,
    identifier: &str,
) -> bool {
    successfully_deleted.contains(&DeletedInstanceKey::new(
        id.clone().into_inner(),
        generation.clone(),
        identifier.to_string(),
    ))
}

fn identifier_was_successfully_deleted(
    successfully_deleted: &HashSet<DeletedInstanceKey>,
    id: &ResolvedResourceId,
    provider_instance: &Option<String>,
    identifier: &str,
) -> bool {
    let mut delete_id = id.as_inner().clone();
    delete_id.provider_instance = provider_instance.clone();
    successfully_deleted.contains(&DeletedInstanceKey::current(
        delete_id,
        identifier.to_string(),
    ))
}

struct ReplacementRecovery<'a> {
    target: ResourceId,
    delete: ReplacementDeleteInput<'a>,
}

struct ClassifiedReplacement<'a> {
    outcome: ReplacementOutcome,
    recovery: Option<ReplacementRecovery<'a>>,
}

fn classify_replacement_outcome<'a, S>(
    delete: ReplacementDeleteInput<'a>,
    create_result: ReplacementCreateResult<'_, '_, S>,
    state_file: &StateFile,
    managed_current: &HashMap<ResourceId, Current>,
    moved_origins: &MovedOrigins,
    successfully_deleted: &HashSet<DeletedInstanceKey>,
    schemas: &SchemaRegistry,
) -> ClassifiedReplacement<'a> {
    let recovery = match &create_result {
        ReplacementCreateResult::Upsert(upsert)
            if delete.generation.is_current() && upsert.source.fresh_create_record().is_some() =>
        {
            let old_address = StateBlockAddress::new(
                delete.id.provider.clone(),
                delete.id.resource_type.clone(),
                delete.id.identity().clone(),
            );
            if old_address.matches_resource_id(&upsert.resource.id)
                || old_address.matches_resource_id(moved_origins.origin_for(&upsert.resource.id))
            {
                Some(ReplacementRecovery {
                    target: upsert.resource.id.clone(),
                    delete: delete.clone(),
                })
            } else {
                None
            }
        }
        ReplacementCreateResult::Upsert(_)
        | ReplacementCreateResult::Ended
        | ReplacementCreateResult::Absent => None,
    };
    let outcome = classify_replacement_action(
        delete,
        create_result,
        state_file,
        managed_current,
        moved_origins,
        successfully_deleted,
        schemas,
    );
    ClassifiedReplacement { outcome, recovery }
}

fn classify_replacement_action<S>(
    delete: ReplacementDeleteInput<'_>,
    create_result: ReplacementCreateResult<'_, '_, S>,
    state_file: &StateFile,
    managed_current: &HashMap<ResourceId, Current>,
    moved_origins: &MovedOrigins,
    successfully_deleted: &HashSet<DeletedInstanceKey>,
    schemas: &SchemaRegistry,
) -> ReplacementOutcome {
    match delete.generation {
        EffectGeneration::Current => {}
        EffectGeneration::Deposed(key) => {
            return if delete_succeeded(
                successfully_deleted,
                delete.id,
                delete.generation,
                delete.identifier,
            ) {
                ReplacementOutcome::DeposedDeleteSucceeded(PlannedRemoveDeposed {
                    id: delete.id.clone(),
                    key: key.clone(),
                })
            } else {
                ReplacementOutcome::KeepOld
            };
        }
    }
    let create_upsert = match create_result {
        ReplacementCreateResult::Upsert(upsert) => Some(upsert),
        ReplacementCreateResult::Ended => return ReplacementOutcome::CurrentRowOnly,
        ReplacementCreateResult::Absent => None,
    };
    let create_result = create_upsert.filter(|upsert| upsert.source.is_create_result());
    match create_result {
        Some(upsert)
            if delete_succeeded(
                successfully_deleted,
                delete.id,
                delete.generation,
                delete.identifier,
            ) =>
        {
            // A runtime replacement can adopt a legacy address without a
            // Move. Keep its new upsert and retire the distinct old row.
            // Explicit moves transfer their source row during finalization.
            let old_address = StateBlockAddress::new(
                delete.id.provider.clone(),
                delete.id.resource_type.clone(),
                delete.id.identity().clone(),
            );
            if !old_address.matches_resource_id(&upsert.resource.id)
                && !old_address.matches_resource_id(moved_origins.origin_for(&upsert.resource.id))
            {
                ReplacementOutcome::CurrentRowRetireOldAddress(delete.id.clone())
            } else {
                ReplacementOutcome::CurrentRowOnly
            }
        }
        Some(upsert) => {
            let new_identifier = upsert.source.created_identifier();
            if new_identifier == Some(delete.identifier) {
                return ReplacementOutcome::CurrentRowOnly;
            }
            ReplacementOutcome::CreateAppliedDeposeOld(Box::new(planned_depose(
                delete,
                upsert.resource,
                schemas
                    .get_for(upsert.resource)
                    .map(|schema| schema.schema().as_schema()),
                state_file,
                managed_current,
                moved_origins,
            )))
        }
        None if delete_succeeded(
            successfully_deleted,
            delete.id,
            delete.generation,
            delete.identifier,
        ) && create_upsert
            .is_some_and(|upsert| upsert.source.preserves_row_after_delete()) =>
        {
            ReplacementOutcome::CurrentRowOnly
        }
        None if delete_succeeded(
            successfully_deleted,
            delete.id,
            delete.generation,
            delete.identifier,
        ) =>
        {
            ReplacementOutcome::DeleteSucceededCreateAbsent(delete.id.clone())
        }
        None => ReplacementOutcome::KeepOld,
    }
}

fn replacement_create_result<'upsert, 'resource, S>(
    id: &ResourceId,
    upserts: &'upsert indexmap::IndexMap<ResourceId, PlannedUpsert<'resource, S>>,
    applied_states: &HashMap<ResourceId, Applied>,
) -> ReplacementCreateResult<'upsert, 'resource, S> {
    if let Some(upsert) = upserts.get(id) {
        return ReplacementCreateResult::Upsert(upsert);
    }
    match applied_states.get(id) {
        Some(Applied::CreateEnded) => ReplacementCreateResult::Ended,
        Some(
            Applied::Complete { .. }
            | Applied::Observed(_)
            | Applied::CreateInFlight(_)
            | Applied::CreateOutcomeUnknown(_)
            | Applied::Imported(_)
            | Applied::Moved { .. }
            | Applied::DataSource(_)
            | Applied::WaitSnapshot(_),
        ) => ReplacementCreateResult::Absent,
        None => ReplacementCreateResult::Absent,
    }
}

fn planned_depose<S>(
    delete: ReplacementDeleteInput<'_>,
    desired_resource: &ResolvedResource<S>,
    schema: Option<&ResourceSchema>,
    state_file: &StateFile,
    managed_current: &HashMap<ResourceId, Current>,
    moved_origins: &MovedOrigins,
) -> PlannedDepose {
    let existing = moved_origins.find_persisted_row_at_address(state_file, delete.id.as_inner());
    let current = managed_current.get(delete.id.as_inner());
    let current_state = current.and_then(|current| match current {
        Current::Absent(state) => Some(state.state()),
        Current::Present(present) => Some(present.state()),
        Current::CreateInFlight(_pending) => None,
        Current::CreateOutcomeUnknown(_unknown) => None,
        Current::MissingIdentifier(state) => Some(state.state()),
    });
    let existing_attributes = existing.and_then(ResourceState::persisted_attributes);

    let encoded_attributes = if let Some(existing) = existing
        && existing.identifier().map(AppliedIdentifier::as_str) == Some(delete.identifier)
    {
        // Desired secret shapes only mask values carried by the old
        // generation. Compare-only hashes never let a newly desired or
        // provider-echoed write-only value enter this snapshot.
        existing.deposed_attributes_from_current_generation(desired_resource, schema)
    } else {
        if let Some(previous) = delete.previous_attributes {
            ResourceState::deposed_attributes_from_replacement_history(
                desired_resource,
                schema,
                previous,
                existing_attributes,
            )
        } else if let Some(current) = current_state {
            ResourceState::deposed_attributes_without_previous(
                desired_resource,
                schema,
                &current.attributes,
                existing_attributes,
            )
        } else {
            Ok(DeposedAttributes::default())
        }
    }
    .map_err(|source| AppError::from_resource_state_encoding(delete.id.as_inner().clone(), source));

    let refreshed_dependencies = current_state
        .map(PriorInstanceDestroyDependencies::from_refreshed_state)
        .map(PriorInstanceDestroyDependencies::into_persisted)
        .filter(|bindings| !bindings.is_empty());
    let dependency_bindings = existing
        .map(|rs| rs.dependency_bindings.clone())
        .filter(|bindings| !bindings.is_empty())
        .or(refreshed_dependencies)
        .unwrap_or_else(|| delete.prior_dependencies.clone().into_persisted());

    assemble_deposed_generation(delete, dependency_bindings, encoded_attributes)
}

fn assemble_deposed_generation(
    delete: ReplacementDeleteInput<'_>,
    dependency_bindings: carina_core::resource::StateDestroyDependencies,
    encoded_attributes: Result<DeposedAttributes, AppError>,
) -> PlannedDepose {
    let (attributes, encoding_failure) = match encoded_attributes {
        Ok(attributes) => (attributes, None),
        Err(error) => (DeposedAttributes::default(), Some(error)),
    };
    PlannedDepose {
        id: delete.id.clone(),
        encoding_failure,
        instance: DeposedInstance::from_persisted_attributes(
            DeposedKey::new_unique(),
            delete.identifier.to_owned(),
            delete.provider_instance,
            attributes,
            dependency_bindings,
        ),
    }
}

fn delete_input_from_effect<'a, S>(
    effect: &'a Effect<S>,
    previous_attributes: Option<ReplacementPreviousAttributesForStateWriteback<'a>>,
) -> Option<ReplacementDeleteInput<'a>> {
    let prior_dependencies = effect.prior_instance_destroy_dependencies()?;
    let Effect::Delete {
        id,
        identifier,
        generation,
        ..
    } = effect
    else {
        return None;
    };
    Some(ReplacementDeleteInput {
        id,
        identifier: identifier.as_str(),
        provider_instance: id.as_inner().provider_instance.clone(),
        generation,
        previous_attributes,
        prior_dependencies,
    })
}

fn delete_input_from_deferred(delete: &DeferredReplaceDelete) -> ReplacementDeleteInput<'_> {
    ReplacementDeleteInput {
        id: &delete.id,
        identifier: delete.identifier.as_str(),
        provider_instance: delete.id.as_inner().provider_instance.clone(),
        generation: &delete.generation,
        previous_attributes: None,
        prior_dependencies: delete.prior_instance_destroy_dependencies(),
    }
}

fn create_side_upsert_ids<S>(plan: &Plan<S>) -> HashSet<ResourceId> {
    let mut ids = HashSet::new();
    for effect in plan.effects() {
        match effect {
            Effect::Create(resource) => {
                ids.insert(resource.id.clone());
            }
            Effect::ResumeCreate { resource, .. } => {
                ids.insert(resource.id.clone());
            }
            Effect::DeferredReplace(payload) => {
                ids.extend(
                    payload
                        .deletes
                        .iter()
                        .map(|delete| delete.id.clone().into_inner()),
                );
            }
            Effect::Read { .. }
            | Effect::Update { .. }
            | Effect::Delete { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. }
            | Effect::Import { .. }
            | Effect::DeferredCreate(_)
            | Effect::Wait { .. } => {}
        }
    }
    ids
}

fn plan_displaced_identifier_deposes<S>(
    wb: &mut WritebackPlan<'_, S>,
    input: &DecomposeInput<'_, '_, S>,
    moved_origins: &MovedOrigins,
    removals: &ApplyStateRemovals,
) {
    let create_side_ids = create_side_upsert_ids(input.plan);
    for (id, upsert) in &wb.upserts {
        if !upsert.source.is_create_result() {
            continue;
        }
        if !create_side_ids.contains(id) {
            continue;
        }
        let id = upsert.resource.resolved_id();
        let Some(existing) =
            moved_origins.find_persisted_row_at_address(input.state_file, id.as_inner())
        else {
            continue;
        };
        let Some(displaced_identifier) = existing.identifier().map(AppliedIdentifier::as_str)
        else {
            continue;
        };
        if !input.failed_refreshes.contains(id.as_inner()) {
            match removals.confirms_displaced_missing(input.state_file, id.as_inner()) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    wb.failed_rows.insert(id.as_inner().clone());
                    wb.failures
                        .push(PendingRowFailure::new(id.into_inner(), error));
                    continue;
                }
            }
        }
        let new_identifier = upsert.source.created_identifier();
        if new_identifier == Some(displaced_identifier) {
            continue;
        }
        if identifier_was_successfully_deleted(
            input.successfully_deleted,
            &id,
            &existing.directives().provider_instance,
            displaced_identifier,
        ) {
            continue;
        }
        if wb.deposes.iter().any(|depose| {
            depose.id == id
                && depose.instance.identifier == displaced_identifier
                && depose.instance.provider_instance == existing.directives().provider_instance
        }) {
            continue;
        }

        wb.deposes.push(planned_depose(
            ReplacementDeleteInput {
                id: &id,
                identifier: displaced_identifier,
                provider_instance: existing.directives().provider_instance.clone(),
                generation: &EffectGeneration::Current,
                previous_attributes: None,
                prior_dependencies: PriorInstanceDestroyDependencies::default(),
            },
            upsert.resource,
            input
                .schemas
                .get_for(upsert.resource)
                .map(|schema| schema.schema().as_schema()),
            input.state_file,
            input.managed_current,
            moved_origins,
        ));
    }
}

/// Build the typed writeback plan from the raw apply inputs.
///
/// Phase 1 (`sorted_resources` walk) registers upserts from
/// `applied_states` first, falling back to `managed_current` when the
/// resource exists but had no provider call, and emitting cleanups
/// when the resource was absent post-refresh. Phase 2 (`plan.effects()`
/// walk) classifies replacement outcomes for decomposed replacements
/// and `DeferredReplace`, then registers ordinary cleanups for
/// `Delete` / `Remove` / `Move`'s `from`. `Effect::Move` deliberately
/// does **not** touch the `to` slot — that is Phase 1's job.
struct DecomposeInput<'a, 's, S = ModuleSource> {
    state_file: &'s StateFile,
    sorted_resources: &'a [ResolvedResource<S>],
    runtime_synthesized_resources: &'a [ResolvedResource<S>],
    managed_current: &'a HashMap<ResourceId, Current>,
    applied_states: &'a HashMap<ResourceId, Applied>,
    plan: &'a Plan<S>,
    successfully_deleted: &'a HashSet<DeletedInstanceKey>,
    failed_refreshes: &'a HashSet<ResourceId>,
    schemas: &'a SchemaRegistry,
}

#[cfg(test)]
fn decompose<'a, S>(input: DecomposeInput<'a, '_, S>) -> Result<WritebackPlan<'a, S>, AppError> {
    let moved_origins = MovedOrigins::from_plan(input.plan);
    let removals = explicit_removals_for_test(input.plan);
    let resolved_removals = ResolvedStateRemovals::new(input.plan, &removals)?;
    let mut writeback =
        decompose_with_moved_origins(input, &moved_origins, &[], &removals, &resolved_removals);
    if !writeback.failures.is_empty() {
        return Err(writeback.failures.remove(0).into_cause());
    }
    Ok(writeback)
}

fn decompose_with_moved_origins<'a, S>(
    input: DecomposeInput<'a, '_, S>,
    moved_origins: &MovedOrigins,
    runtime_replacements: &'a [carina_core::replacement::ReplacementWriteback],
    removals: &ApplyStateRemovals,
    resolved_removals: &ResolvedStateRemovals,
) -> WritebackPlan<'a, S> {
    let state_file = input.state_file;
    let sorted_resources = input.sorted_resources;
    let runtime_synthesized_resources = input.runtime_synthesized_resources;
    let managed_current = input.managed_current;
    let applied_states = input.applied_states;
    let plan = input.plan;
    let successfully_deleted = input.successfully_deleted;
    let failed_refreshes = input.failed_refreshes;
    let schemas = input.schemas;
    let mut wb = WritebackPlan::new();

    for (id, key) in plan.abandoned_deposed_generations() {
        wb.add_remove_deposed(id.clone(), key.clone());
    }

    fn add_applied<'a, S>(
        wb: &mut WritebackPlan<'a, S>,
        resource: &'a ResolvedResource<S>,
        applied: &'a Applied,
    ) -> Result<(), WritebackConflict> {
        match applied {
            Applied::Complete { state, request } => {
                wb.add_upsert(resource, UpsertSource::Complete { state, request })
            }
            Applied::Observed(identified) => {
                wb.add_upsert(resource, UpsertSource::Observed(identified))
            }
            Applied::CreateInFlight(pending) => {
                wb.add_upsert(resource, UpsertSource::CreateInFlight(pending))
            }
            Applied::CreateOutcomeUnknown(unknown) => {
                wb.add_upsert(resource, UpsertSource::CreateOutcomeUnknown(unknown))
            }
            Applied::CreateEnded => wb.add_clear_current(resource.resolved_id()),
            Applied::Imported(state) => wb.add_upsert(resource, UpsertSource::Imported(state)),
            Applied::Moved { state, from } => {
                wb.add_upsert(resource, UpsertSource::CurrentPresent(state))?;
                wb.add_moved_from_row(from.clone())
            }
            Applied::DataSource(_state) | Applied::WaitSnapshot(_state) => Ok(()),
        }
    }

    for resource in sorted_resources {
        let row_result = (|| -> Result<(), WritebackConflict> {
            if let Some(applied) = applied_states.get(&resource.id) {
                add_applied(&mut wb, resource, applied)?;
            } else if failed_refreshes.contains(&resource.id) {
                return Ok(());
            } else if let Some(current) = managed_current.get(&resource.id) {
                match current {
                    Current::Absent(_) => {}
                    Current::Present(present) => {
                        wb.add_upsert(resource, UpsertSource::CurrentPresent(present.state()))?
                    }
                    Current::CreateInFlight(pending) => {
                        wb.add_upsert(resource, UpsertSource::CurrentCreateInFlight(pending))?
                    }
                    Current::CreateOutcomeUnknown(unknown) => {
                        wb.add_upsert(resource, UpsertSource::CurrentCreateOutcomeUnknown(unknown))?
                    }
                    Current::MissingIdentifier(state) => wb.add_upsert(
                        resource,
                        UpsertSource::CurrentMissingIdentifier(state.state()),
                    )?,
                }
            }
            Ok(())
        })();
        wb.note_conflict(row_result);
    }

    for resource in runtime_synthesized_resources {
        if let Some(applied) = applied_states.get(&resource.id) {
            let row_result = add_applied(&mut wb, resource, applied);
            wb.note_conflict(row_result);
        }
    }

    let runtime_by_delete: HashMap<_, _> = runtime_replacements
        .iter()
        .flat_map(|replacement| {
            replacement
                .old_instances()
                .iter()
                .enumerate()
                .filter(|(_, old)| old.generation.is_current())
                .map(move |(index, old)| {
                    (
                        old.instance_key(),
                        (
                            replacement.target(),
                            old,
                            replacement.previous_attributes_for_state_writeback(index),
                        ),
                    )
                })
        })
        .collect();

    let replacement_by_delete_idx: HashMap<usize, ReplaceDisplayInfo<'_>> = plan
        .replace_display_info()
        .map(|replacement| (replacement.delete_idx, replacement))
        .collect();

    for (idx, effect) in plan.effects().iter().enumerate() {
        let row_result = (|| -> Result<(), WritebackConflict> {
            if let Some(replacement) = replacement_by_delete_idx.get(&idx) {
                let previous_attributes = plan
                    .replacement_previous_attributes_for_state_writeback(replacement.delete_idx);
                if let Some(delete) = delete_input_from_effect(effect, previous_attributes) {
                    let create_id = plan.effects()[replacement.create_idx].resource_id();
                    let outcome = classify_replacement_outcome(
                        delete,
                        replacement_create_result(create_id, &wb.upserts, applied_states),
                        state_file,
                        managed_current,
                        moved_origins,
                        successfully_deleted,
                        schemas,
                    );
                    wb.apply_replacement_outcome(outcome)?;
                }
                return Ok(());
            }

            if let Effect::Delete {
                id,
                identifier,
                generation,
                ..
            } = effect
            {
                let key = DeletedInstanceKey::new(
                    id.as_inner().clone(),
                    generation.clone(),
                    identifier.as_str().to_owned(),
                );
                if let Some((target, old, previous)) = runtime_by_delete.get(&key) {
                    let mut delete = delete_input_from_deferred(old);
                    delete.previous_attributes = Some(*previous);
                    let outcome = classify_replacement_outcome(
                        delete,
                        replacement_create_result(target.as_inner(), &wb.upserts, applied_states),
                        state_file,
                        managed_current,
                        moved_origins,
                        successfully_deleted,
                        schemas,
                    );
                    wb.apply_replacement_outcome(outcome)?;
                    return Ok(());
                }
            }

            if let Effect::DeferredReplace(payload) = effect {
                for delete in &payload.deletes {
                    let key = delete.instance_key();
                    let mut delete = delete_input_from_deferred(delete);
                    let target = if let Some((target, _old, previous)) = runtime_by_delete.get(&key)
                    {
                        delete.previous_attributes = Some(*previous);
                        target.as_inner()
                    } else {
                        delete.id.as_inner()
                    };
                    let create_result =
                        replacement_create_result(target, &wb.upserts, applied_states);
                    let outcome = classify_replacement_outcome(
                        delete,
                        create_result,
                        state_file,
                        managed_current,
                        moved_origins,
                        successfully_deleted,
                        schemas,
                    );
                    let claim = wb.apply_replacement_outcome(outcome);
                    wb.note_conflict(claim);
                }
                return Ok(());
            }

            if let Effect::Delete {
                id,
                identifier,
                generation: generation @ EffectGeneration::Deposed(key),
                ..
            } = effect
                && delete_succeeded(successfully_deleted, id, generation, identifier.as_str())
            {
                wb.add_remove_deposed(id.clone(), key.clone());
            }

            if let Effect::Move(edge) = effect {
                wb.add_moved_from_row(edge.from().clone())?;
            } else if let Effect::Remove { id } = effect {
                if resolved_removals.cleanup(id) {
                    wb.add_cleanup(id.clone())?;
                }
            } else {
                for id in effect.writeback_cleanup_ids(successfully_deleted) {
                    let claim = wb.add_cleanup(id);
                    wb.note_conflict(claim);
                }
            }
            Ok(())
        })();
        wb.note_conflict(row_result);
    }

    plan_displaced_identifier_deposes(&mut wb, &input, moved_origins, removals);

    wb
}

#[cfg(test)]
fn explicit_removals_for_test<S>(plan: &Plan<S>) -> ApplyStateRemovals {
    ApplyStateRemovals::new(
        carina_state::ResolvedRemovedClaims::from_effects(plan.effects()),
        super::managed_refresh::MissingStateRetirements::default(),
    )
}

fn execution_resources<'a, S>(
    sorted_resources: &'a [ResolvedResource<S>],
    result: &'a CheckpointResult<S>,
) -> impl Iterator<Item = &'a ResolvedResource<S>> {
    // Runtime children come last so their bindings take precedence.
    sorted_resources
        .iter()
        .chain(result.runtime_synthesized_resources.iter())
}

#[cfg(test)]
pub(crate) fn build_state_after_apply<S: Clone>(
    save: ApplyStateSave<'_, S>,
    planned_secret_hashes: Option<&HashMap<ResourceId, PersistedAttributes>>,
) -> Result<StateFile, AppError> {
    let ApplyStateSave {
        state_file,
        sorted_resources,
        cumulative,
        plan,
        schemas,
    } = save;
    let resources = execution_resources(sorted_resources, cumulative).collect::<Vec<_>>();
    let (complete_schemas, provider) = carina_core::provider::comparison_fixture_for_test(
        schemas,
        resources.iter().map(|resource| &resource.id),
    );

    let comparisons = provider
        .resolve_comparisons(
            &complete_schemas,
            resources.iter().map(|resource| &resource.id),
        )
        .map_err(AppError::from)?;

    let recording_base = state_file.clone();
    let assembled = build_state_after_apply_with_comparisons(
        ApplyStateSave {
            state_file,
            sorted_resources,
            cumulative,
            plan,
            schemas: &complete_schemas,
        },
        StateAssemblyContext {
            planned_secret_hashes,
            comparisons: &comparisons,
            references: None,
            final_desired: None,
            removals: &explicit_removals_for_test(plan),
            resolved_removals: &ResolvedStateRemovals::new(
                plan,
                &explicit_removals_for_test(plan),
            )?,
            releases: &resolve_key_releases(plan, &complete_schemas)?,
            row_encoding: &StateRowEncoding::default(),
            recording_base: &recording_base,
        },
    );
    let (state, mut failures) = assembled.into_parts();
    if !failures.is_empty() {
        return Err(failures.remove(0).into_cause());
    }
    Ok(state)
}

fn upsert_at_address<'a, 'resource, S>(
    upserts: &'a indexmap::IndexMap<ResourceId, PlannedUpsert<'resource, S>>,
    id: &ResourceId,
) -> Option<&'a PlannedUpsert<'resource, S>> {
    upserts.get(id).or_else(|| {
        upserts.values().find(|planned| {
            let resource_id = planned.resource.resolved_id();
            StateBlockAddress::new(
                resource_id.provider.clone(),
                resource_id.resource_type.clone(),
                resource_id.identity().clone(),
            )
            .matches_resource_id(id)
        })
    })
}

struct RowRecoveryInputs<'a> {
    prior: &'a StateFile,
    managed_current: &'a HashMap<ResourceId, Current>,
    moved_origins: &'a MovedOrigins,
    schemas: &'a SchemaRegistry,
    successfully_deleted: &'a HashSet<DeletedInstanceKey>,
    failed_refreshes: &'a HashSet<ResourceId>,
    removals: &'a ApplyStateRemovals,
    replacement_recovery: &'a [ReplacementRecovery<'a>],
}

struct RecoveredGeneration {
    id: ResolvedResourceId,
    instance: DeposedInstance,
    encoding_failure: Option<AppError>,
}

fn recover_displaced_generation<S>(
    planned: &PlannedUpsert<'_, S>,
    inputs: &RowRecoveryInputs<'_>,
    deposes: &[RecoveredGeneration],
    failures: &mut Vec<PendingRowFailure>,
) -> Option<RecoveredGeneration> {
    let id = planned.resource.resolved_id();
    let existing = inputs
        .moved_origins
        .find_persisted_row_at_address(inputs.prior, &id)?;
    let identifier = existing.identifier()?.as_str();
    if (planned.source.created_identifier() == Some(identifier)
        && existing.provider_instance() == id.provider_instance.as_deref())
        || deposes.iter().any(|old| {
            (old.id == id || old.id == existing.id())
                && old.instance.identifier == identifier
                && old.instance.provider_instance == existing.directives().provider_instance
        })
        || [id.as_inner(), inputs.moved_origins.origin_for(&id)]
            .into_iter()
            .any(|address| {
                identifier_was_successfully_deleted(
                    inputs.successfully_deleted,
                    &ResolvedResourceId::new(address.clone()),
                    &existing.directives().provider_instance,
                    identifier,
                )
            })
    {
        return None;
    }
    if !inputs.failed_refreshes.contains(id.as_inner()) {
        match inputs
            .removals
            .confirms_displaced_missing(inputs.prior, &id)
        {
            Ok(true) => return None,
            Ok(false) => {}
            Err(error) => failures.push(PendingRowFailure::new(id.as_inner().clone(), error)),
        }
    }
    let depose = planned_depose(
        ReplacementDeleteInput {
            id: &id,
            identifier,
            provider_instance: existing.directives().provider_instance.clone(),
            generation: &EffectGeneration::Current,
            previous_attributes: None,
            prior_dependencies: PriorInstanceDestroyDependencies::default(),
        },
        planned.resource,
        inputs
            .schemas
            .get_for(planned.resource)
            .map(|schema| schema.schema().as_schema()),
        inputs.prior,
        inputs.managed_current,
        inputs.moved_origins,
    );
    Some(RecoveredGeneration {
        id: depose.id,
        instance: depose.instance,
        encoding_failure: depose.encoding_failure,
    })
}

fn recover_failed_upsert<S>(
    state: &mut StateFile,
    planned: &PlannedUpsert<'_, S>,
    inputs: &RowRecoveryInputs<'_>,
    failures: &mut Vec<PendingRowFailure>,
) -> Option<StateRowFallback> {
    let id = &planned.resource.id;
    let Some(record) = planned.source.fresh_create_record() else {
        if let UpsertSource::Complete {
            state: updated,
            request,
        } = &planned.source
            && matches!(
                request.kind(),
                carina_core::executor::AcceptedRequestKind::Update { .. }
            )
            && let Some(identifier) = &updated.identifier
            && let Ok(identifier) = AppliedIdentifier::new(identifier)
        {
            state.update_applied_identifier(
                &ResolvedResourceId::new(inputs.moved_origins.origin_for(id).clone()),
                identifier,
            );
        }
        return None;
    };
    let existing = inputs
        .moved_origins
        .find_persisted_row_at_address(inputs.prior, id);
    if existing
        .and_then(ResourceState::identifier)
        .map(AppliedIdentifier::as_str)
        == planned.source.created_identifier()
        && planned.source.created_identifier().is_some()
        && existing.is_some_and(|row| row.id().as_inner() == id)
    {
        return None;
    }
    let mut old_generations = Vec::new();
    for recovery in inputs
        .replacement_recovery
        .iter()
        .filter(|recovery| &recovery.target == id)
    {
        let depose = planned_depose(
            recovery.delete.clone(),
            planned.resource,
            inputs
                .schemas
                .get_for(planned.resource)
                .map(|schema| schema.schema().as_schema()),
            inputs.prior,
            inputs.managed_current,
            inputs.moved_origins,
        );
        old_generations.push(RecoveredGeneration {
            id: depose.id,
            instance: depose.instance,
            encoding_failure: depose.encoding_failure,
        });
    }
    if let Some(depose) = recover_displaced_generation(planned, inputs, &old_generations, failures)
    {
        old_generations.push(depose);
    }
    state.record_failed_create(
        planned.resource,
        record,
        existing,
        inputs.prior.dependency_target_rows(inputs.schemas),
        old_generations.into_iter().filter_map(|mut depose| {
            let deleted = |address: &ResourceId| {
                identifier_was_successfully_deleted(
                    inputs.successfully_deleted,
                    &ResolvedResourceId::new(address.clone()),
                    &depose.instance.provider_instance,
                    &depose.instance.identifier,
                )
            };
            // Only live Current instances may become new deposed generations.
            if deleted(depose.id.as_inner())
                || deleted(inputs.moved_origins.origin_for(id))
                || deleted(id)
            {
                return None;
            }
            if let Some(error) = depose.encoding_failure.take() {
                failures.push(PendingRowFailure::deposed(
                    id.clone(),
                    &depose.instance,
                    error,
                ));
            }
            Some(depose.instance)
        }),
    );
    Some(StateRowFallback::CreateOutcomeUnknown {
        address: Box::new(record.id().clone()),
        identifier: planned.source.created_identifier().map(str::to_owned),
    })
}

fn reconcile_successful_deletes<S>(
    state: &mut StateFile,
    successfully_deleted: &HashSet<DeletedInstanceKey>,
    failed_rows: &[PendingRowFailure],
    upserts: &indexmap::IndexMap<ResourceId, PlannedUpsert<'_, S>>,
    plan: &Plan<S>,
) {
    if successfully_deleted.is_empty() || failed_rows.is_empty() {
        return;
    }
    let failed_addresses: Vec<_> = failed_rows
        .iter()
        .filter_map(|failure| {
            let id = &failure.id;
            Some(StateBlockAddress::new(
                id.provider.clone(),
                id.resource_type.clone(),
                id.identity()?.clone(),
            ))
        })
        .collect();
    let removals: Vec<_> = state
        .resources()
        .iter()
        .filter_map(|row| {
            let id = row.id();
            let address = StateBlockAddress::new(
                id.provider.clone(),
                id.resource_type.clone(),
                id.identity().clone(),
            );
            let mut addresses = vec![id.as_inner()];
            for authority in plan.move_authorities() {
                if address.matches_resource_id(authority.from())
                    || address.matches_resource_id(authority.to())
                {
                    addresses.extend([authority.from(), authority.to()]);
                }
            }
            // Normally recorded rows already applied their deletes through the plan.
            if !addresses.iter().any(|id| {
                failed_addresses
                    .iter()
                    .any(|address| address.matches_resource_id(id))
            }) {
                return None;
            }
            let deleted = |generation: EffectGeneration,
                           identifier: &str,
                           provider_instance: &Option<String>| {
                addresses.iter().any(|address| {
                    let mut instance_id = (*address).clone();
                    instance_id.provider_instance = provider_instance.clone();
                    successfully_deleted.contains(&DeletedInstanceKey::new(
                        instance_id,
                        generation.clone(),
                        identifier,
                    ))
                })
            };
            let recreated = addresses
                .iter()
                .filter_map(|address| upsert_at_address(upserts, address))
                .any(|planned| {
                    let create_returned = match &planned.source {
                        UpsertSource::Complete { request, .. } => matches!(
                            request.kind(),
                            carina_core::executor::AcceptedRequestKind::Create(_)
                        ),
                        UpsertSource::Observed(_) | UpsertSource::CreateInFlight(_) => true,
                        _ => false,
                    };
                    create_returned
                        && planned.source.created_identifier().is_some()
                        && planned.source.created_identifier()
                            == row.identifier().map(AppliedIdentifier::as_str)
                        && planned.resource.id.provider_instance.as_deref()
                            == row.provider_instance()
                });
            let clear_current = !recreated
                && row.identifier().is_some_and(|identifier| {
                    deleted(
                        EffectGeneration::Current,
                        identifier.as_str(),
                        &row.directives().provider_instance,
                    )
                });
            let deposed: Vec<_> = row
                .deposed
                .iter()
                .filter(|old| {
                    deleted(
                        EffectGeneration::Deposed(old.key.clone()),
                        &old.identifier,
                        &old.provider_instance,
                    )
                })
                .map(|old| old.key.clone())
                .collect();
            let clear_current =
                clear_current || (!row.has_current_instance() && !deposed.is_empty());
            (clear_current || !deposed.is_empty()).then_some((id, clear_current, deposed))
        })
        .collect();
    for (id, clear_current, deposed) in removals {
        for key in deposed {
            state.remove_deposed_generation(
                &id.provider,
                &id.resource_type,
                id.identity_str(),
                &key,
            );
        }
        // Clear last so an address with no surviving instances is removed.
        if clear_current {
            state.clear_current_instance_preserving_address_metadata(
                &id.provider,
                &id.resource_type,
                id.identity_str(),
            );
        }
    }
}

fn retained_current(row: &ResourceState) -> RetainedCurrentInstance {
    match row.current() {
        CurrentInstance::Applied { .. } => RetainedCurrentInstance::Applied,
        CurrentInstance::MissingIdentifier { .. } => RetainedCurrentInstance::MissingIdentifier,
        CurrentInstance::CreateInFlight { .. } => RetainedCurrentInstance::CreateInFlight,
        CurrentInstance::CreateOutcomeUnknown { .. } => {
            RetainedCurrentInstance::CreateOutcomeUnknown
        }
        CurrentInstance::None => RetainedCurrentInstance::None,
    }
}

fn row_at_address<'a>(state: &'a StateFile, id: &ResourceId) -> Option<&'a ResourceState> {
    state.find_resource(&id.provider, &id.resource_type, id.identity_str()?)
}

fn move_source_for_row<S>(plan: &Plan<S>, id: &ResourceId) -> Option<ResourceId> {
    let address = StateBlockAddress::new(
        id.provider.clone(),
        id.resource_type.clone(),
        id.identity()?.clone(),
    );
    plan.move_authorities()
        .find(|authority| {
            address.matches_resource_id(authority.from())
                || address.matches_resource_id(authority.to())
        })
        .map(|authority| authority.from().clone())
}

fn retained_row_fallback<S>(
    state: &StateFile,
    id: &ResourceId,
    plan: &Plan<S>,
    successfully_deleted: &HashSet<DeletedInstanceKey>,
) -> StateRowFallback {
    let source = move_source_for_row(plan, id);
    let Some(row) = row_at_address(state, source.as_ref().unwrap_or(id)) else {
        return StateRowFallback::NoRow;
    };
    if source.is_none()
        && row.identifier().is_some_and(|identifier| {
            identifier_was_successfully_deleted(
                successfully_deleted,
                &row.id(),
                &row.directives().provider_instance,
                identifier.as_str(),
            )
        })
    {
        return StateRowFallback::PriorRowKeptAfterDelete;
    }
    StateRowFallback::PriorRow {
        source: source.map(Box::new),
        current: retained_current(row),
    }
}

fn unencoded_deposed_is_recorded<S>(
    state: &StateFile,
    failure: &PendingRowFailure,
    plan: &Plan<S>,
) -> bool {
    let RowFailureContext::DeposedAttributes {
        identifier,
        provider_instance,
    } = &failure.context
    else {
        return false;
    };
    let source = move_source_for_row(plan, &failure.id);
    [Some(&failure.id), source.as_ref()]
        .into_iter()
        .flatten()
        .filter_map(|id| row_at_address(state, id))
        .any(|row| {
            row.deposed.iter().any(|old| {
                &old.identifier == identifier
                    && &old.provider_instance == provider_instance
                    && old.persisted_attributes().is_empty()
            })
        })
}

fn finish_row_failures<S>(
    state: &StateFile,
    pending: Vec<PendingRowFailure>,
    restored_rows: &indexmap::IndexSet<ResourceId>,
    recovered_fallbacks: &HashMap<ResourceId, StateRowFallback>,
    plan: &Plan<S>,
    successfully_deleted: &HashSet<DeletedInstanceKey>,
) -> Vec<StateRowFailure> {
    // Restoration can undo earlier release/depose writes, and successful deletes
    // can remove a restored current instance. Decide the retained-row fallback
    // here, at the end of recovery, so all causes describe the final row.
    let unencoded_deposed: HashSet<_> = pending
        .iter()
        .filter(|failure| unencoded_deposed_is_recorded(state, failure, plan))
        .map(|failure| failure.id.clone())
        .collect();
    pending
        .into_iter()
        .map(|failure| {
            let recovered = || {
                recovered_fallbacks
                    .get(&failure.id)
                    .cloned()
                    .unwrap_or_else(|| {
                        retained_row_fallback(state, &failure.id, plan, successfully_deleted)
                    })
            };
            let fallback = match &failure.context {
                RowFailureContext::DeposedAttributes { identifier, .. }
                    if unencoded_deposed_is_recorded(state, &failure, plan) =>
                {
                    StateRowFallback::DeposedWithoutAttributes {
                        identifier: identifier.clone(),
                    }
                }
                RowFailureContext::KeyRelease if !restored_rows.contains(&failure.id) => {
                    StateRowFallback::KeyReleaseNotRecorded {
                        deposed_attributes_missing: unencoded_deposed.contains(&failure.id),
                    }
                }
                _ => recovered(),
            };
            StateRowFailure::new(failure.id, fallback, failure.cause)
        })
        .collect()
}

struct StateAssemblyContext<'a> {
    planned_secret_hashes: Option<&'a HashMap<ResourceId, PersistedAttributes>>,
    comparisons: &'a ResolvedComparisonTable,
    references: Option<&'a carina_core::references::ResolvedReferences>,
    final_desired: Option<&'a crate::wiring::ReleaseWitness>,
    removals: &'a ApplyStateRemovals,
    resolved_removals: &'a ResolvedStateRemovals,
    releases: &'a [(usize, carina_core::schema::FieldName)],
    row_encoding: &'a StateRowEncoding,
    recording_base: &'a StateFile,
}

fn build_state_after_apply_with_comparisons<S: Clone>(
    save: ApplyStateSave<'_, S>,
    context: StateAssemblyContext<'_>,
) -> AssembledState {
    let StateAssemblyContext {
        planned_secret_hashes,
        comparisons,
        references,
        final_desired,
        removals,
        resolved_removals,
        releases,
        row_encoding,
        recording_base,
    } = context;
    let ApplyStateSave {
        state_file,
        sorted_resources,
        cumulative,
        plan,
        schemas,
    } = save;
    let runtime_synthesized_resources = &cumulative.runtime_synthesized_resources;
    let managed_current = &cumulative.managed_current;
    let applied_states = &cumulative.applied_states;
    let successfully_deleted = &cumulative.successfully_deleted;
    let failed_refreshes = &cumulative.failed_refreshes;
    let prior = recording_base;
    let mut state = state_file;
    let removal_failures = resolved_removals.apply_to(&mut state);
    let moved_origins = MovedOrigins::from_plan(plan);

    let mut writeback = decompose_with_moved_origins(
        DecomposeInput {
            state_file: &state,
            sorted_resources,
            runtime_synthesized_resources,
            managed_current,
            applied_states,
            plan,
            successfully_deleted,
            failed_refreshes,
            schemas,
        },
        &moved_origins,
        &cumulative.replacement_writeback,
        removals,
        resolved_removals,
    );
    for (id, error) in removal_failures {
        writeback.fail(id, error);
    }
    let create_resources =
        carina_state::CreateRowResources::new(execution_resources(sorted_resources, cumulative));
    let mut rewritten_rows = std::collections::BTreeSet::new();
    for (id, planned) in &writeback.upserts {
        if writeback.failed_rows.contains(id) {
            continue;
        }
        let row_result = (|| -> Result<(), AppError> {
            let resource = planned.resource;
            let metadata = cumulative.carried_metadata(plan, id);
            let existing = moved_origins.find_persisted_row(&state, id);
            create_resources
                .get(&resource.resolved_id())
                .map_err(|source| AppError::from_resource_state_encoding(id.clone(), source))?;
            if !matches!(
                planned.source,
                UpsertSource::CreateOutcomeUnknown(_)
                    | UpsertSource::CurrentCreateOutcomeUnknown(_)
            ) {
                row_encoding.check(id)?;
            }
            let preferred_hashes = planned_secret_hashes.and_then(|hashes| hashes.get(id));
            let resolved_comparison = comparisons
                .comparison_for(&resource.id)
                .map_err(AppError::from)?;
            let owner_schema = resolved_comparison.owner_schema();
            let resource_state = carina_core::differ::AuthoringComparison::with_authoring(
                references,
                &resource.id,
                |comparison| {
                    let schema = Some(owner_schema.schema().as_schema());
                    Ok::<_, AppError>(match &planned.source {
                        UpsertSource::Complete { state, request } => {
                            crate::wiring::write_resource_state(
                                resource,
                                carina_state::ResourceStateWrite::Provider {
                                    state,
                                    basis: RowBasis::Applied(request, &metadata),
                                },
                                existing,
                                prior.dependency_target_rows(schemas),
                                schema,
                                final_desired,
                                preferred_hashes,
                                comparison,
                            )
                            .map_err(|source| {
                                AppError::from_resource_state_encoding(id.clone(), source)
                            })?
                        }
                        UpsertSource::Imported(state) => {
                            // Import sends no resource attributes, so it establishes no
                            // write-only baseline. An updatable key is sent by the next
                            // plan; a create-only key remains subject to the #1232 guard.
                            crate::wiring::write_resource_state(
                                resource,
                                carina_state::ResourceStateWrite::Provider {
                                    state,
                                    basis: RowBasis::Imported,
                                },
                                existing,
                                prior.dependency_target_rows(schemas),
                                schema,
                                final_desired,
                                preferred_hashes,
                                comparison,
                            )
                            .map_err(|source| {
                                AppError::from_resource_state_encoding(id.clone(), source)
                            })?
                        }
                        UpsertSource::CurrentPresent(state)
                        | UpsertSource::CurrentMissingIdentifier(state) => {
                            crate::wiring::write_resource_state(
                                resource,
                                carina_state::ResourceStateWrite::Provider {
                                    state,
                                    basis: RowBasis::Carried(&metadata),
                                },
                                existing,
                                prior.dependency_target_rows(schemas),
                                schema,
                                final_desired,
                                preferred_hashes,
                                comparison,
                            )
                            .map_err(|source| {
                                AppError::from_resource_state_encoding(id.clone(), source)
                            })?
                        }
                        UpsertSource::Observed(identified) => crate::wiring::write_resource_state(
                            resource,
                            carina_state::ResourceStateWrite::Observation(identified, &metadata),
                            existing,
                            prior.dependency_target_rows(schemas),
                            schema,
                            final_desired,
                            preferred_hashes,
                            comparison,
                        )
                        .map_err(|source| {
                            AppError::from_resource_state_encoding(id.clone(), source)
                        })?,
                        UpsertSource::CreateInFlight(pending)
                        | UpsertSource::CurrentCreateInFlight(pending) => {
                            ResourceState::from_in_flight(
                                create_resources.in_flight(pending).map_err(|source| {
                                    AppError::from_resource_state_encoding(id.clone(), source)
                                })?,
                                existing,
                                prior.dependency_target_rows(schemas),
                                schema,
                                preferred_hashes,
                                &metadata,
                                comparison,
                            )
                            .map_err(|source| {
                                AppError::from_resource_state_encoding(id.clone(), source)
                            })?
                        }
                        UpsertSource::CreateOutcomeUnknown(unknown)
                        | UpsertSource::CurrentCreateOutcomeUnknown(unknown) => {
                            ResourceState::from_unknown_create_outcome(
                                create_resources
                                    .outcome_unknown(unknown)
                                    .map_err(|source| {
                                        AppError::from_resource_state_encoding(id.clone(), source)
                                    })?,
                                existing,
                                prior.dependency_target_rows(schemas),
                                schema,
                                comparison,
                            )
                        }
                    })
                },
            )??;
            state.upsert_resource(resource_state)?;
            rewritten_rows.insert(resource.resolved_id());
            Ok(())
        })();
        if let Err(error) = row_result {
            writeback.failed_rows.insert(id.clone());
            writeback
                .failures
                .push(PendingRowFailure::new(id.clone(), error));
        }
    }

    for mut planned in writeback.deposes {
        let id = planned.id.as_inner().clone();
        if writeback.failed_rows.contains(&id) {
            continue;
        }
        if let Some(error) = planned.encoding_failure.take() {
            writeback.failures.push(PendingRowFailure::deposed(
                id.clone(),
                &planned.instance,
                error,
            ));
        }
        if let Err(error) = apply_planned_depose(&mut state, planned) {
            writeback.failed_rows.insert(id.clone());
            writeback.failures.push(PendingRowFailure::new(id, error));
        }
    }

    for planned in &writeback.remove_deposed {
        if writeback.failed_rows.contains(planned.id.as_inner()) {
            continue;
        }
        state.remove_deposed_generation(
            &planned.id.provider,
            &planned.id.resource_type,
            planned.id.identity_str(),
            &planned.key,
        );
    }

    #[allow(clippy::iter_over_hash_type)]
    // commutative: clearing distinct current rows preserves retained row order
    for id in &writeback.clear_currents {
        if writeback.failed_rows.contains(id.as_inner()) {
            continue;
        }
        state.clear_current_instance_preserving_address_metadata(
            &id.provider,
            &id.resource_type,
            id.identity_str(),
        );
    }

    #[allow(clippy::iter_over_hash_type)]
    // commutative: removing distinct rows preserves survivor order
    for id in &writeback.cleanups {
        if writeback.failed_rows.contains(id.as_inner()) {
            continue;
        }
        state.remove_resource(&id.provider, &id.resource_type, id.identity_str());
    }

    for (index, key_field) in releases {
        let Some(release) = plan.effects()[*index].as_release_list_keys() else {
            continue;
        };
        if writeback.failed_rows.contains(release.id().as_inner()) {
            continue;
        }
        if let Err(error) = state.release_list_keys(release, key_field) {
            writeback.failures.push(PendingRowFailure {
                id: release.id().as_inner().clone(),
                cause: error.into(),
                context: RowFailureContext::KeyRelease,
            });
        }
    }

    let recovery_inputs = RowRecoveryInputs {
        prior,
        managed_current,
        moved_origins: &moved_origins,
        schemas,
        successfully_deleted,
        failed_refreshes,
        removals,
        replacement_recovery: &writeback.replacement_recovery,
    };
    let mut restored_rows = writeback.failed_rows.clone();
    let mut recovered_fallbacks = HashMap::new();
    for id in &writeback.failed_rows {
        state.restore_resource_row(prior, id);
        rewritten_rows.remove(&ResolvedResourceId::new(id.clone()));
        if let Some(planned) = upsert_at_address(&writeback.upserts, id)
            && let Some(fallback) = recover_failed_upsert(
                &mut state,
                planned,
                &recovery_inputs,
                &mut writeback.failures,
            )
        {
            rewritten_rows.insert(ResolvedResourceId::new(id.clone()));
            recovered_fallbacks.insert(id.clone(), fallback);
        }
    }

    let mut completed_moves = BTreeMap::new();
    for authority in plan.move_authorities() {
        let failed_source = writeback.failed_rows.contains(authority.from());
        let failed_destination = writeback.failed_rows.contains(authority.to());
        let move_error = if (failed_source || failed_destination)
            && !recovered_fallbacks.contains_key(authority.to())
        {
            None
        } else if writeback.moved_from_rows.contains(authority.from()) {
            match state.complete_resource_move(authority) {
                Ok(_) => {
                    completed_moves.insert(
                        ResolvedResourceId::new(authority.from().clone()),
                        ResolvedResourceId::new(authority.to().clone()),
                    );
                    continue;
                }
                Err(error) => Some(error),
            }
        } else {
            continue;
        };
        if !recovered_fallbacks.contains_key(authority.from()) {
            completed_moves.retain(|from, to| {
                from.as_inner() != authority.from() && to.as_inner() != authority.from()
            });
            state.restore_resource_row(prior, authority.from());
            rewritten_rows.remove(&ResolvedResourceId::new(authority.from().clone()));
            restored_rows.insert(authority.from().clone());
        }
        completed_moves.retain(|from, to| {
            from.as_inner() != authority.to() && to.as_inner() != authority.to()
        });
        state.restore_resource_row(prior, authority.to());
        rewritten_rows.remove(&ResolvedResourceId::new(authority.to().clone()));
        restored_rows.insert(authority.to().clone());
        let planned = writeback.upserts.get(authority.to());
        if let Some(error) = move_error {
            writeback
                .failures
                .push(PendingRowFailure::new(authority.to().clone(), error.into()));
        } else if failed_source && !failed_destination {
            writeback.failures.push(PendingRowFailure::new(
                authority.to().clone(),
                AppError::MoveWritebackBlocked {
                    from: Box::new(authority.from().clone()),
                    to: Box::new(authority.to().clone()),
                },
            ));
        }
        if let Some(planned) = planned
            && let Some(fallback) = recover_failed_upsert(
                &mut state,
                planned,
                &recovery_inputs,
                &mut writeback.failures,
            )
        {
            rewritten_rows.insert(ResolvedResourceId::new(authority.to().clone()));
            recovered_fallbacks.insert(authority.to().clone(), fallback);
        }
    }

    reconcile_successful_deletes(
        &mut state,
        successfully_deleted,
        &writeback.failures,
        &writeback.upserts,
        plan,
    );
    state.map_unwritten_value_dependencies(&rewritten_rows, &completed_moves);
    // Only a target removed during this write proves its old edges obsolete.
    // Pre-existing dangling edges may belong to preserved or restored rows;
    // absence alone cannot retire their dependency evidence after a failure.
    let desired_dependencies = execution_resources(sorted_resources, cumulative)
        .map(|resource| {
            (
                resource.resolved_id(),
                resource.state_value_destroy_dependencies().clone(),
            )
        })
        .collect();
    state.prune_absent_value_dependencies(prior, &desired_dependencies);
    let failures = finish_row_failures(
        &state,
        writeback.failures,
        &restored_rows,
        &recovered_fallbacks,
        plan,
        successfully_deleted,
    );
    AssembledState {
        state,
        failures,
        mark: None,
        skipped_retirements: Vec::new(),
    }
}

fn apply_planned_depose(state: &mut StateFile, planned: PlannedDepose) -> Result<(), AppError> {
    let row_provider_instance = planned.instance.provider_instance.clone();
    state.upsert_deposed_generation(
        &planned.id.provider,
        &planned.id.resource_type,
        planned.id.identity(),
        row_provider_instance,
        planned.instance,
    )?;
    Ok(())
}

mod destroy_completion {
    use super::DestroyedInstance;
    use carina_core::effect::Effect;
    use carina_core::planning_state::DestroyPlan;
    use carina_core::shutdown::{ShutdownPhase, ShutdownToken};
    use std::collections::HashSet;

    pub(crate) struct PlannedDeletes {
        instances: HashSet<DestroyedInstance>,
    }

    impl PlannedDeletes {
        pub(crate) fn of<S>(plan: &DestroyPlan<S>) -> Self {
            Self {
                instances: plan
                    .plan()
                    .effects()
                    .iter()
                    .map(|effect| match effect {
                        Effect::Delete { id, generation, .. } => DestroyedInstance {
                            id: id.clone(),
                            generation: generation.clone(),
                        },
                        _ => unreachable!("destroy plan only contains delete effects"),
                    })
                    .collect(),
            }
        }

        #[cfg(test)]
        pub(crate) fn for_test(instances: impl IntoIterator<Item = DestroyedInstance>) -> Self {
            Self {
                instances: instances.into_iter().collect(),
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct DestroyCompletion {
        complete: bool,
    }

    impl DestroyCompletion {
        pub(crate) fn judge(
            planned: PlannedDeletes,
            destroyed: &[DestroyedInstance],
            shutdown: &ShutdownToken,
        ) -> Self {
            let destroyed: HashSet<_> = destroyed.iter().collect();
            Self {
                complete: shutdown.phase() == ShutdownPhase::Running
                    && planned
                        .instances
                        .iter()
                        .all(|instance| destroyed.contains(instance)),
            }
        }

        pub(super) fn is_complete(self) -> bool {
            self.complete
        }
    }
}

pub(crate) use destroy_completion::{DestroyCompletion, PlannedDeletes};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DestroyStateWrite {
    Checkpoint,
    Final(DestroyCompletion),
}

/// Apply destroy results to the state file.
pub(crate) fn apply_destroy_to_state(
    state: &mut carina_state::StateFile,
    destroyed: &[DestroyedInstance],
    write: DestroyStateWrite,
) {
    let prior = state.clone();
    for destroyed in destroyed {
        match &destroyed.generation {
            EffectGeneration::Current => {
                state.remove_resource(
                    &destroyed.id.provider,
                    &destroyed.id.resource_type,
                    destroyed.id.identity_str(),
                );
            }
            EffectGeneration::Deposed(key) => {
                state.remove_deposed_generation(
                    &destroyed.id.provider,
                    &destroyed.id.resource_type,
                    destroyed.id.identity_str(),
                    key,
                );
            }
        }
    }
    // Partial destroy can leave surviving readers with conservative edges to
    // rows that were deleted. Destroy has no desired value edges to preserve.
    state.prune_absent_value_dependencies(&prior, &Default::default());
    match write {
        DestroyStateWrite::Checkpoint => {}
        DestroyStateWrite::Final(completion) => {
            if completion.is_complete() {
                state.exports.clear();
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DestroyedInstance {
    pub id: ResolvedResourceId,
    pub generation: EffectGeneration,
}

#[cfg(test)]
mod post_apply_states_tests {
    use super::*;
    use carina_core::resource::{ConcreteValue, ResourceId, State, Value};
    use carina_state::{DeposedInstance, DeposedKey, ResourceState, StateFile};

    #[test]
    fn post_execution_absence_uses_outcomes_captured_with_writeback() {
        let ended_id = ResourceId::with_provider_identity("mock", "test.resource", "ended", None);
        let deleted_id =
            ResourceId::with_provider_identity("mock", "test.resource", "deleted", None);
        let mut result = ExecutionResult::<ModuleSource>::empty();
        result
            .applied_states
            .insert(ended_id.clone(), Applied::CreateEnded);
        result
            .successfully_deleted
            .insert(DeletedInstanceKey::current(
                deleted_id.clone(),
                "deleted-id",
            ));
        let post_writeback = ApplyStateSaveInputs::new_for_test(
            Vec::new(),
            Plan::new(),
            SchemaRegistry::new(),
            None,
            ApplyStateRemovals::new(
                carina_state::ResolvedRemovedClaims::resolve(&[], None),
                Default::default(),
            ),
        )
        .build_state(
            StateFile::new(),
            &carina_core::test_utils::execution_checkpoint(result.clone()),
        );
        drop(result);

        let post =
            PostApplyStates::from_execution(&ExecutableDataSourceValues::empty(), &post_writeback);

        for id in [&ended_id, &deleted_id] {
            assert!(
                matches!(post.managed_current().get(id), Some(Current::Absent(_))),
                "writeback must retain its execution's absent identity: {id}"
            );
        }
        assert_eq!(post.managed_current().len(), 2);
    }

    #[test]
    fn post_execution_observation_requires_matching_provider_instance() {
        let old_id = ResourceId::with_provider_identity("mock", "test.resource", "r", None);
        let resource =
            Resource::with_provider("mock", "test.resource", "r", Some("other".to_string()))
                .with_test_binding("r");
        let observed = State::<carina_core::resource::NoPlaceholder>::existing(
            old_id.clone(),
            HashMap::from([(
                "comment".into(),
                Value::Concrete(ConcreteValue::String("c4".into())),
            )]),
        )
        .with_identifier("old-id");
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::from_provider_state("test.resource", "r", "mock", &observed)
                    .unwrap(),
            )
            .unwrap();
        let mut result = ExecutionResult::<ModuleSource>::empty();
        result
            .managed_current
            .insert(resource.id.clone(), Current::absent(resource.id.clone()));

        let post = PostApplyStates::from_execution(
            &ExecutableDataSourceValues::empty(),
            &post_writeback_fixture(
                (state).clone(),
                &result,
                &[resource.clone().into_value_snapshot()],
            ),
        );

        let current = post.managed_current().get(&resource.id).unwrap();
        assert!(matches!(current, Current::Absent(_)), "{current:?}");
        assert!(matches!(
            post.managed_current().get(&old_id),
            Some(Current::Present(_))
        ));
    }

    #[test]
    fn completed_delete_without_recreation_is_absent_after_execution() {
        let resource = Resource::with_provider("mock", "test.resource", "r", None)
            .with_test_binding("r")
            .with_attribute(
                "comment",
                Value::Concrete(ConcreteValue::String("c5".into())),
            );
        let old = State::<carina_core::resource::NoPlaceholder>::existing(
            resource.id.clone(),
            HashMap::from([(
                "comment".into(),
                Value::Concrete(ConcreteValue::String("c4".into())),
            )]),
        )
        .with_identifier("old-id");
        let mut result = ExecutionResult::<ModuleSource>::empty();
        result.managed_current.insert(
            resource.id.clone(),
            Current::from_snapshot(old.to_snapshot()),
        );
        result
            .successfully_deleted
            .insert(DeletedInstanceKey::current(resource.id.clone(), "old-id"));

        let post = PostApplyStates::from_execution(
            &ExecutableDataSourceValues::empty(),
            &post_writeback_fixture(
                (StateFile::new()).clone(),
                &result,
                &[resource.clone().into_value_snapshot()],
            ),
        );

        let current = post.managed_current().get(&resource.id).unwrap();
        assert!(matches!(current, Current::Absent(_)), "{current:?}");
    }

    #[test]
    fn completed_delete_does_not_hide_saved_replacement_observation() {
        let resource = Resource::with_provider("mock", "test.resource", "r", None)
            .with_test_binding("r")
            .with_attribute(
                "comment",
                Value::Concrete(ConcreteValue::String("configured".into())),
            );
        let old = State::<carina_core::resource::NoPlaceholder>::existing(
            resource.id.clone(),
            HashMap::from([(
                "comment".into(),
                Value::Concrete(ConcreteValue::String("c4".into())),
            )]),
        )
        .with_identifier("old-id");
        let observed = State::<carina_core::resource::NoPlaceholder>::existing(
            resource.id.clone(),
            HashMap::from([(
                "comment".into(),
                Value::Concrete(ConcreteValue::String("c5".into())),
            )]),
        )
        .with_identifier("new-id");
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::from_provider_state("test.resource", "r", "mock", &observed)
                    .unwrap(),
            )
            .unwrap();
        let mut result = ExecutionResult::<ModuleSource>::empty();
        result.managed_current.insert(
            resource.id.clone(),
            Current::from_snapshot(old.to_snapshot()),
        );
        result
            .successfully_deleted
            .insert(DeletedInstanceKey::current(resource.id.clone(), "old-id"));

        let post = PostApplyStates::from_execution(
            &ExecutableDataSourceValues::empty(),
            &post_writeback_fixture(
                (state).clone(),
                &result,
                &[resource.clone().into_value_snapshot()],
            ),
        );

        let current = post.managed_current().get(&resource.id).unwrap();
        let Current::Present(current) = current else {
            panic!("saved replacement must remain present: {current:?}");
        };
        assert_eq!(current.identifier().as_str(), "new-id");
        carina_core::assert_differ_eq!(
            current.state().attributes.get("comment"),
            observed.to_snapshot().attributes.get("comment"),
        );
    }

    /// Type-level contract pin for the carina#3266 + carina#3271 read outcomes.
    ///
    /// `without_mutations` must:
    /// 1. Preserve every `DataSourceValue::Read` outcome; these transient reads
    ///    are never persisted to `state.resources`.
    /// 2. Preserve refreshed managed observations independently of the older
    ///    saved rows used for accepted write-only records.
    #[test]
    fn data_source_reads_survive_without_state_resource_rows() {
        let ds_id =
            ResourceId::with_provider_identity("aws", "iam.Roles", "admin_access_roles", None);
        let mut ds_attrs = HashMap::new();
        ds_attrs.insert(
            "arns".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("arn:aws:iam::1:role/x".into()),
            )])),
        );
        let data_sources = [carina_core::resource::DataSource::with_provider(
            "aws",
            "iam.Roles",
            "admin_access_roles",
            None,
        )];
        let data_source_values =
            DataSourceValues::from_data_sources(&data_sources, |data_source| {
                carina_core::data_source_value::DataSourceValue::read(
                    (State::<carina_core::resource::NoPlaceholder>::existing(
                        data_source.id.clone(),
                        ds_attrs.clone(),
                    ))
                    .to_snapshot(),
                )
            });

        // state.resources has no entry for the data source — that is
        // the production reality the bug springs from.
        let state = StateFile::new();

        let post = PostApplyStates::without_mutations(
            NoProviderWrites::for_test(),
            &[],
            &HashMap::new(),
            &data_source_values,
            &state,
            &carina_core::schema::SchemaRegistry::new(),
        );
        let entry = post
            .data_source_values()
            .read_states()
            .find_map(|(id, state)| (id == &ds_id).then_some(state))
            .expect("data-source read outcome must survive");
        carina_core::assert_differ_eq!(
            entry.attributes.get("arns").cloned(),
            ds_attrs.get("arns").map(|value| value.to_snapshot()),
        );
    }

    #[test]
    fn refreshed_observation_wins_over_saved_resource_row() {
        let id = ResourceId::with_provider_identity("awscc", "s3.Bucket", "log", None);

        // The refresh is newer than the saved resource row.
        let mut pre_attrs = HashMap::new();
        pre_attrs.insert(
            "versioning".to_string(),
            Value::Concrete(ConcreteValue::String("Suspended".into())),
        );
        let mut managed_states = HashMap::new();
        managed_states.insert(
            id.clone(),
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), pre_attrs)
                .with_identifier("log-bucket"),
        );

        // The saved row retains the previous observation.
        let json = serde_json::json!({
            "version": 23,
            "exports_version": 1,
            "serial": 1,
            "lineage": "test",
            "carina_version": "0.4.0",
            "resources": [
                {
                    "resource_type": "s3.Bucket",
                    "identity": "log",
                    "provider": "awscc",
                    "current": {
                        "kind": "applied",
                        "identifier": "log-bucket",
                        "attributes": { "versioning": "Enabled" },
                        "nested_write_only": {}
                    }
                }
            ]
        });
        let state = carina_state::load_state(&json.to_string()).unwrap();

        let managed_current = crate::managed_current_from_states(managed_states);
        let post = PostApplyStates::without_mutations(
            NoProviderWrites::for_test(),
            &[],
            &managed_current,
            &DataSourceValues::empty(),
            &state,
            &carina_core::schema::SchemaRegistry::new(),
        );
        let current = post.managed_current().get(&id).expect("merged entry");
        let present = match current {
            Current::Absent(state) => {
                panic!("identifier row was classified absent: {state:?}")
            }
            Current::Present(present) => present,
            Current::CreateInFlight(pending) => {
                panic!("identifier row was classified in flight: {pending:?}")
            }
            Current::CreateOutcomeUnknown(unknown) => {
                panic!("identifier row was classified outcome unknown: {unknown:?}")
            }
            Current::MissingIdentifier(state) => {
                panic!("identifier row lost its identifier: {state:?}")
            }
        };
        assert_eq!(present.identifier().as_str(), "log-bucket");
        let entry = present.state();
        match entry.attributes.get("versioning") {
            Some(Value::Concrete(ConcreteValue::String(s))) => assert_eq!(s, "Suspended"),
            other => panic!("expected refreshed 'Suspended', got: {other:?}"),
        }
    }

    #[test]
    fn refreshed_absence_is_not_replaced_by_saved_present_row() {
        let id = ResourceId::with_provider_identity("mock", "test.resource", "r", None);
        let saved = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "comment".into(),
                Value::Concrete(ConcreteValue::String("old".into())),
            )]),
        )
        .with_identifier("r-id");
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::from_provider_state("test.resource", "r", "mock", &saved).unwrap(),
            )
            .unwrap();
        for refreshed in [
            HashMap::from([(id.clone(), Current::absent(id.clone()))]),
            HashMap::new(),
        ] {
            let post = PostApplyStates::without_mutations(
                NoProviderWrites::for_test(),
                &[],
                &refreshed,
                &DataSourceValues::empty(),
                &state,
                &carina_core::schema::SchemaRegistry::new(),
            );
            assert_eq!(post.managed_current().len(), refreshed.len());
            assert!(
                post.managed_current()
                    .get(&id)
                    .is_none_or(|current| matches!(current, Current::Absent(_)))
            );
        }
    }

    #[test]
    fn deposed_only_shell_is_absent_from_post_apply_current() {
        let id = ResourceId::with_provider_identity("mock", "test.Resource", "main", None);
        let mut row = ResourceState::new("test.Resource", "main", "mock");
        row.deposed.push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            "old-id".to_string(),
            None,
            HashMap::new(),
            Default::default(),
        ));
        let mut state = StateFile::new();
        state
            .upsert_resource(row)
            .expect("deposed-only fixture must be valid");

        let post = PostApplyStates::from_execution(
            &ExecutableDataSourceValues::empty(),
            &crate::commands::shared::state_writeback::post_writeback_fixture(
                (state).clone(),
                &ExecutionResult::<carina_core::resource::ModuleSource>::empty(),
                &[],
            ),
        );
        let current = post
            .managed_current()
            .get(&id)
            .expect("deposed-only row must retain its address classification");

        match current {
            Current::Absent(state) => {
                assert!(!state.state().exists);
                assert!(state.state().attributes.is_empty());
            }
            Current::Present(present) => {
                panic!("deposed-only row was classified present: {present:?}")
            }
            Current::CreateInFlight(pending) => {
                panic!("deposed-only row was classified in flight: {pending:?}")
            }
            Current::CreateOutcomeUnknown(unknown) => {
                panic!("deposed-only row was classified outcome unknown: {unknown:?}")
            }
            Current::MissingIdentifier(state) => {
                panic!("deposed-only row was treated as malformed current state: {state:?}")
            }
        }
    }

    #[test]
    fn identifierless_current_row_is_missing_identifier_post_apply() {
        let id = ResourceId::with_provider_identity("mock", "test.Resource", "main", None);
        let row = ResourceState::new("test.Resource", "main", "mock")
            .with_attribute("name", serde_json::json!("main"));
        let mut state = StateFile::new();
        state
            .upsert_resource(row)
            .expect("identifierless fixture must be valid");

        let post = PostApplyStates::from_execution(
            &ExecutableDataSourceValues::empty(),
            &crate::commands::shared::state_writeback::post_writeback_fixture(
                (state).clone(),
                &ExecutionResult::<carina_core::resource::ModuleSource>::empty(),
                &[],
            ),
        );
        let current = post
            .managed_current()
            .get(&id)
            .expect("identifierless row must retain its address classification");

        match current {
            Current::Absent(state) => {
                panic!("malformed current row was classified absent: {state:?}")
            }
            Current::Present(present) => {
                panic!("identifierless row was classified present: {present:?}")
            }
            Current::CreateInFlight(pending) => {
                panic!("identifierless row was classified in flight: {pending:?}")
            }
            Current::CreateOutcomeUnknown(unknown) => {
                panic!("identifierless row was classified outcome unknown: {unknown:?}")
            }
            Current::MissingIdentifier(state) => {
                assert!(state.state().exists);
                carina_core::assert_differ_eq!(
                    state.state().attributes.get("name"),
                    Some(&Value::Concrete(ConcreteValue::String("main".into())))
                );
            }
        }
    }
}

#[cfg(test)]
mod apply_state_save_tests {
    use crate::commands::shared::managed_refresh::MissingStateRetirements;
    use crate::test_support::StoredAuthoringAssertions;
    use carina_core::schema::{
        PatternAttributeSchema, PatternAttributeType, PatternResourceSchema,
    };

    use super::*;
    use carina_core::differ::create_plan_for_test as create_plan;
    use carina_core::effect::{DeferredReplaceDelete, Effect, NonEmptyDeletes};
    use carina_core::explicit::ExplicitFields;
    use carina_core::hint::ProjectCommand;
    use carina_core::parser::{DeferredForExpression, ForBinding};
    use carina_core::plan::Plan;
    use carina_core::provider::ProviderRouter;
    use carina_core::resource::{
        ApplyTimeUnknown, ConcreteValue, DeferredValue, Directives, ResolvedResourceId, Resource,
        ResourceId, State, Value,
    };
    use carina_core::schema::SchemaRegistry;
    use carina_state::{CurrentInstance, DeposedInstance, DeposedKey, NameOverride};
    use std::path::Path;

    const LEGACY_SECRET_PREFIX: &str = "_secret:argon2:";

    fn resolved(resource: Resource) -> ResolvedResource {
        ResolvedResource::collect_resolved([resource])
            .expect("fixture identity resolves")
            .remove(0)
    }

    fn state_with_default_directives() -> StateFile {
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("test.Resource", "main", "mock", "provider-main")
                    .expect("fixture identifier is valid"),
            )
            .expect("fixture row is unique");
        state
    }

    fn removal_state() -> StateFile {
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("test.resource", "r", "mock", "r-id").unwrap(),
            )
            .unwrap();
        state
    }

    #[test]
    fn automatic_remove_without_live_evidence_is_rejected_before_execution() {
        let mut state = removal_state();
        let before = serde_json::to_value(&state).unwrap();
        let mut plan: Plan = Plan::new();
        plan.add(Effect::Remove {
            id: ResolvedResourceId::with_provider_identity("mock", "test.resource", "r", None),
        });
        let no_evidence = || {
            ApplyStateRemovals::new(
                carina_state::ResolvedRemovedClaims::resolve(&[], None),
                MissingStateRetirements::default(),
            )
        };
        let error = ApplyStateSaveInputs::new(
            vec![],
            plan.clone(),
            SchemaRegistry::new(),
            None,
            no_evidence(),
            &ProviderRouter::new(),
            None,
        )
        .err()
        .expect("a bare Remove must fail apply setup");
        assert!(
            error
                .to_string()
                .contains("without an explicit `removed` claim or live not-found evidence")
        );
        assert!(
            super::super::effect_execution::execute_state_only_effects(
                crate::output_style::ColorMode::Plain,
                plan.effects(),
                &no_evidence(),
            )
            .is_err()
        );
        assert!(
            ResolvedStateRemovals::new(&plan, &no_evidence())
                .map(|removals| removals.apply_to(&mut state))
                .is_err()
        );
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
    }

    #[test]
    fn already_removed_saved_effect_is_a_noop_and_cannot_retire_current() {
        let id = ResolvedResourceId::with_provider_identity("mock", "test.resource", "r", None);
        let mut plan: Plan = Plan::new();
        plan.add(Effect::Remove { id: id.clone() });
        let removals = ApplyStateRemovals::new(
            carina_state::ResolvedRemovedClaims::resolve(&[], None),
            MissingStateRetirements::default(),
        )
        .with_already_removed([id.clone()]);
        assert_eq!(
            super::super::effect_execution::execute_state_only_effects(
                crate::output_style::ColorMode::Plain,
                plan.effects(),
                &removals,
            )
            .unwrap(),
            0,
        );
        let removals = ResolvedStateRemovals::new(&plan, &removals).unwrap();
        let mut absent = StateFile::new();
        assert!(removals.apply_to(&mut absent).is_empty());
        assert!(absent.resources().is_empty());
        let mut current = removal_state();
        let before = serde_json::to_value(&current).unwrap();
        let failures = removals.apply_to(&mut current);
        assert_eq!(failures.len(), 1);
        assert_eq!(&failures[0].0, id.as_inner());
        assert!(
            failures[0]
                .1
                .to_string()
                .contains("the persisted current instance changed")
        );
        assert_eq!(serde_json::to_value(&current).unwrap(), before);
    }

    #[test]
    fn recovery_selects_one_retained_row_fallback_for_all_its_causes() {
        for (live, moved) in [(true, false), (true, true), (false, false), (false, true)] {
            let id =
                ResolvedResourceId::with_provider_identity("mock", "test.resource", "target", None);
            let source = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                if moved { "source" } else { "target" },
                None,
            );
            let old = DeposedInstance::from_persisted_json(
                DeposedKey::new_unique(),
                "old-id".into(),
                None,
                HashMap::from([("comment".into(), serde_json::json!("before"))]),
                Default::default(),
            );
            let mut row = ResourceState::try_applied(
                "test.resource",
                if moved { "source" } else { "target" },
                "mock",
                "current-id",
            )
            .unwrap();
            row.deposed.push(old.clone());
            let mut state = StateFile::new();
            state.upsert_resource(row).unwrap();
            if !live {
                state.clear_current_instance_preserving_address_metadata(
                    "mock",
                    "test.resource",
                    source.identity_str(),
                );
            }
            let mut plan: Plan<ModuleSource> = Plan::new();
            if moved {
                plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
                    source.clone(),
                    id.clone(),
                    None,
                )));
            }
            let failures = finish_row_failures(
                &state,
                vec![
                    PendingRowFailure::new(
                        id.as_inner().clone(),
                        AppError::Validation("row failed".into()),
                    ),
                    PendingRowFailure::deposed(
                        id.as_inner().clone(),
                        &old,
                        AppError::Validation("depose failed before restoration".into()),
                    ),
                    PendingRowFailure {
                        id: id.as_inner().clone(),
                        cause: AppError::Validation("release failed before restoration".into()),
                        context: RowFailureContext::KeyRelease,
                    },
                ],
                &indexmap::IndexSet::from([id.as_inner().clone()]),
                &HashMap::new(),
                &plan,
                &HashSet::new(),
            );
            let expected = if moved {
                StateRowFallback::PriorRow {
                    source: Some(Box::new(source.into_inner())),
                    current: if live {
                        RetainedCurrentInstance::Applied
                    } else {
                        RetainedCurrentInstance::None
                    },
                }
            } else if live {
                StateRowFallback::PriorRow {
                    source: None,
                    current: RetainedCurrentInstance::Applied,
                }
            } else {
                StateRowFallback::PriorRow {
                    source: None,
                    current: RetainedCurrentInstance::None,
                }
            };
            assert!(
                failures
                    .iter()
                    .all(|failure| failure.fallback() == &expected)
            );
            let message =
                crate::error::StateRecordingFailures::finish(failures, vec![], Path::new("."))
                    .unwrap_err()
                    .to_string();
            assert_eq!(
                message.contains(&ProjectCommand::new("state refresh", Path::new(".")).to_string()),
                live && !moved,
                "{message}"
            );
            assert!(!message.contains("only the key release"), "{message}");
            assert!(!message.contains("attributes are not"), "{message}");
        }
        let state = StateFile::new();
        let id = ResourceId::with_provider_identity("mock", "test.resource", "target", None);
        assert_eq!(
            retained_row_fallback(&state, &id, &Plan::<ModuleSource>::new(), &HashSet::new()),
            StateRowFallback::NoRow
        );
    }

    #[test]
    fn recorded_depose_and_release_failures_do_not_claim_only_release_failed() {
        let id = ResourceId::with_provider_identity("mock", "test.resource", "target", None);
        let old = DeposedInstance::from_persisted_attributes(
            DeposedKey::new_unique(),
            "old-id".into(),
            None,
            DeposedAttributes::default(),
            Default::default(),
        );
        let mut row =
            ResourceState::try_applied("test.resource", "target", "mock", "new-id").unwrap();
        row.deposed.push(old.clone());
        let mut state = StateFile::new();
        state.upsert_resource(row).unwrap();
        let failures = finish_row_failures(
            &state,
            vec![
                PendingRowFailure::deposed(
                    id.clone(),
                    &old,
                    AppError::Validation("depose cause".into()),
                ),
                PendingRowFailure {
                    id,
                    cause: AppError::Validation("release cause".into()),
                    context: RowFailureContext::KeyRelease,
                },
            ],
            &indexmap::IndexSet::new(),
            &HashMap::new(),
            &Plan::<ModuleSource>::new(),
            &HashSet::new(),
        );
        assert_eq!(
            failures[0].fallback(),
            &StateRowFallback::DeposedWithoutAttributes {
                identifier: "old-id".into()
            }
        );
        assert_eq!(
            failures[1].fallback(),
            &StateRowFallback::KeyReleaseNotRecorded {
                deposed_attributes_missing: true
            }
        );
        let message =
            crate::error::StateRecordingFailures::finish(failures, vec![], Path::new("."))
                .unwrap_err()
                .to_string();
        assert!(
            message.contains("old-id is recorded for deletion but its attributes are not"),
            "{message}"
        );
        assert!(!message.contains("only the key release"), "{message}");
        assert!(!message.contains("carina state refresh"), "{message}");
    }

    #[test]
    fn conflicting_row_keeps_prior_and_saves_other_rows() {
        let target = resolved(Resource::with_provider(
            "mock",
            "test.resource",
            "target",
            None,
        ));
        let sibling = resolved(Resource::with_provider(
            "mock",
            "test.resource",
            "sibling",
            None,
        ));
        let mut prior = StateFile::new();
        let target_row = ResourceState::try_applied("test.resource", "target", "mock", "prior-id")
            .unwrap()
            .with_attribute("comment", serde_json::json!("before"));
        prior.upsert_resource(target_row.clone()).unwrap();
        let plan = Plan::new();
        let inputs = ApplyStateSaveInputs::new_for_test(
            vec![target.clone(), target.clone(), sibling.clone()],
            plan.clone(),
            SchemaRegistry::new(),
            None,
            explicit_removals_for_test(&plan),
        );
        let mut result = ExecutionResult::empty();
        for resource in [&target, &sibling] {
            result.applied_states.insert(
                resource.id.clone(),
                Applied::Imported(
                    State::<carina_core::resource::NoPlaceholder>::existing(
                        resource.id.clone(),
                        HashMap::new(),
                    )
                    .with_identifier("after-id")
                    .to_snapshot(),
                ),
            );
        }
        let (state, failures) = inputs
            .build_state(
                prior,
                &carina_core::test_utils::execution_checkpoint(result),
            )
            .into_parts();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].id(), &target.id);
        assert!(matches!(
            failures[0].cause(),
            AppError::WritebackConflict(_)
        ));
        assert_eq!(
            failures[0].fallback(),
            &StateRowFallback::PriorRow {
                source: None,
                current: RetainedCurrentInstance::Applied
            }
        );
        assert_eq!(
            serde_json::to_value(state.find_resource_for_id(&target.id).unwrap()).unwrap(),
            serde_json::to_value(target_row).unwrap()
        );
        assert_eq!(
            state
                .find_resource_for_id(&sibling.id)
                .unwrap()
                .identifier()
                .unwrap()
                .as_str(),
            "after-id"
        );
    }

    #[test]
    fn unwritten_and_deposed_readers_follow_only_completed_producer_moves() {
        for rolled_back in [false, true] {
            let destination =
                resolved(Resource::with_provider("mock", "test.resource", "aa", None));
            let source =
                ResolvedResourceId::with_provider_identity("mock", "test.resource", "a", None);
            let mut reader =
                ResourceState::try_applied("test.resource", "d", "mock", "d-id").unwrap();
            reader.dependency_bindings = crate::test_support::persisted([source.clone()]);
            reader.deposed.push(DeposedInstance::from_persisted_json(
                DeposedKey::new_unique(),
                "old-d".into(),
                None,
                HashMap::new(),
                reader.dependency_bindings.clone(),
            ));
            let mut prior = StateFile::new();
            prior
                .upsert_resource(
                    ResourceState::try_applied("test.resource", "a", "mock", "a-id").unwrap(),
                )
                .unwrap();
            prior.upsert_resource(reader).unwrap();
            let mut plan = Plan::new();
            plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
                source.clone(),
                destination.resolved_id(),
                None,
            )));
            let inputs = ApplyStateSaveInputs::new_for_test(
                vec![destination.clone()],
                plan.clone(),
                SchemaRegistry::new(),
                None,
                explicit_removals_for_test(&plan),
            )
            .with_invocation_hooks(&{
                let mut hooks = crate::runtime::InvocationHooks::default();
                if rolled_back {
                    hooks.fail_state_row = Some(destination.id.to_string());
                }
                hooks
            });
            let mut result = ExecutionResult::empty();
            result.applied_states.insert(
                destination.id.clone(),
                Applied::Moved {
                    state: SnapshotState::existing(destination.id.clone(), [])
                        .with_identifier("a-id"),
                    from: source.clone(),
                },
            );
            let (state, failures) = inputs
                .build_state(
                    prior,
                    &carina_core::test_utils::execution_checkpoint(result),
                )
                .into_parts();
            assert_eq!(failures.is_empty(), !rolled_back);
            assert_eq!(
                state.find_resource_for_id(source.as_inner()).is_some(),
                rolled_back
            );
            assert_eq!(
                state.find_resource_for_id(&destination.id).is_some(),
                !rolled_back
            );
            let reader = state.find_resource("mock", "test.resource", "d").unwrap();
            let expected = crate::test_support::persisted([if rolled_back {
                source
            } else {
                destination.resolved_id()
            }]);
            assert_eq!(
                reader.dependency_bindings, expected,
                "rolled_back={rolled_back}"
            );
            assert_eq!(
                reader.deposed[0].dependency_bindings, expected,
                "rolled_back={rolled_back}",
            );
        }
    }

    #[test]
    fn failed_update_keeps_the_prior_row_with_the_returned_identifier_even_at_a_move_source() {
        for moved in [false, true] {
            let resource = resolved(
                Resource::with_provider("mock", "test.resource", "target", None).with_attribute(
                    "comment",
                    Value::Concrete(ConcreteValue::String("after".into())),
                ),
            );
            let source = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                if moved { "source" } else { "target" },
                None,
            );
            let mut prior_row = ResourceState::try_applied(
                "test.resource",
                source.identity().clone(),
                "mock",
                "old-id",
            )
            .unwrap()
            .with_attribute("comment", serde_json::json!("before"));
            prior_row.binding = Some(absolute_binding("prior_binding"));
            prior_row.deposed.push(DeposedInstance::from_persisted_json(
                DeposedKey::new_unique(),
                "older-id".into(),
                None,
                HashMap::new(),
                Default::default(),
            ));
            let mut prior = StateFile::new();
            prior.upsert_resource(prior_row.clone()).unwrap();
            let mut plan = Plan::new();
            if moved {
                plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
                    source.clone(),
                    resource.resolved_id(),
                    None,
                )));
            }
            let inputs = ApplyStateSaveInputs::new_for_test(
                vec![resource.clone()],
                plan.clone(),
                SchemaRegistry::new(),
                None,
                explicit_removals_for_test(&plan),
            )
            .with_invocation_hooks(&{
                let mut hooks = crate::runtime::InvocationHooks::default();
                hooks.fail_state_row = Some(resource.id.to_string());
                hooks
            });
            let mut result = ExecutionResult::empty();
            result.applied_states.insert(
                resource.id.clone(),
                complete_update(
                    State::<carina_core::resource::NoPlaceholder>::existing(
                        resource.id.clone(),
                        HashMap::from([(
                            "comment".into(),
                            Value::Concrete(ConcreteValue::String("before".into())),
                        )]),
                    )
                    .with_identifier("old-id")
                    .to_snapshot(),
                    State::existing(
                        resource.id.clone(),
                        HashMap::from([(
                            "comment".into(),
                            Value::Concrete(ConcreteValue::String("after".into())),
                        )]),
                    )
                    .with_identifier("new-id"),
                    &["comment"],
                    resource.as_resource(),
                ),
            );
            let (state, failures) = inputs
                .build_state(
                    prior,
                    &carina_core::test_utils::execution_checkpoint(result),
                )
                .into_parts();
            assert_eq!(failures.len(), 1);
            let mut expected = serde_json::to_value(prior_row).unwrap();
            expected["current"]["identifier"] = serde_json::json!("new-id");
            assert_eq!(
                serde_json::to_value(state.find_resource_for_id(&source).unwrap()).unwrap(),
                expected
            );
            if moved {
                assert!(state.find_resource_for_id(&resource.id).is_none());
            }
        }
    }

    #[test]
    fn conflicting_unknown_create_keeps_its_own_record() {
        let target = resolved(Resource::with_provider(
            "mock",
            "test.resource",
            "target",
            None,
        ));
        let sibling = resolved(Resource::with_provider(
            "mock",
            "test.resource",
            "sibling",
            None,
        ));
        let permit = carina_core::test_utils::prepared_write::create_permit(target.as_resource());
        let request = AcceptedRequest::from_create_permit_for_test(&permit);
        let carina_core::executor::AcceptedRequestKind::Create(
            carina_core::executor::CreateProvenance::Fresh(record),
        ) = request.kind()
        else {
            unreachable!()
        };
        let record = record.as_ref();
        let plan = Plan::new();
        let inputs = ApplyStateSaveInputs::new_for_test(
            vec![target.clone(), target.clone(), sibling.clone()],
            plan.clone(),
            SchemaRegistry::new(),
            None,
            explicit_removals_for_test(&plan),
        );
        let mut result = ExecutionResult::empty();
        result.applied_states.insert(
            target.id.clone(),
            Applied::CreateOutcomeUnknown(record.clone()),
        );
        result.applied_states.insert(
            sibling.id.clone(),
            Applied::Imported(
                State::<carina_core::resource::NoPlaceholder>::existing(
                    sibling.id.clone(),
                    HashMap::new(),
                )
                .with_identifier("sibling-id")
                .to_snapshot(),
            ),
        );
        let (state, failures) = inputs
            .build_state(
                StateFile::new(),
                &carina_core::test_utils::execution_checkpoint(result),
            )
            .into_parts();
        assert_eq!(failures.len(), 1);
        let CurrentInstance::CreateOutcomeUnknown { unknown } =
            state.find_resource_for_id(&target.id).unwrap().current()
        else {
            panic!("an unknown create must retain its record")
        };
        assert_eq!(unknown, record);
        assert_eq!(
            state
                .find_resource_for_id(&sibling.id)
                .unwrap()
                .identifier()
                .unwrap()
                .as_str(),
            "sibling-id"
        );
    }

    #[test]
    fn failed_fresh_create_uses_its_result_record_and_preserves_equal_identifier() {
        for existing_identifier in [None, Some("created-id")] {
            let resource = resolved(
                Resource::with_provider("mock", "test.resource", "target", None).with_attribute(
                    "name",
                    Value::Concrete(ConcreteValue::String("issued-name".into())),
                ),
            );
            let plan = Plan::new();
            let inputs = ApplyStateSaveInputs::new_for_test(
                vec![resource.clone()],
                plan.clone(),
                SchemaRegistry::new(),
                None,
                explicit_removals_for_test(&plan),
            )
            .with_invocation_hooks(&{
                let mut hooks = crate::runtime::InvocationHooks::default();
                hooks.fail_state_row = Some(resource.id.to_string());
                hooks
            });
            let mut prior = StateFile::new();
            if let Some(identifier) = existing_identifier {
                prior
                    .upsert_resource(
                        ResourceState::try_applied("test.resource", "target", "mock", identifier)
                            .unwrap()
                            .with_attribute("comment", serde_json::json!("before")),
                    )
                    .unwrap();
            }
            let applied = complete_create(
                State::existing(resource.id.clone(), HashMap::new()).with_identifier("created-id"),
                resource.as_resource(),
            );
            let Applied::Complete { request, .. } = &applied else {
                unreachable!()
            };
            let carina_core::executor::AcceptedRequestKind::Create(
                carina_core::executor::CreateProvenance::Fresh(record),
            ) = request.kind()
            else {
                unreachable!()
            };
            let expected_record = record.clone();
            let mut result = ExecutionResult::empty();
            result.applied_states.insert(resource.id.clone(), applied);
            let (state, failures) = inputs
                .build_state(
                    prior.clone(),
                    &carina_core::test_utils::execution_checkpoint(result),
                )
                .into_parts();
            assert_eq!(failures.len(), 1);
            let row = state.find_resource_for_id(&resource.id).unwrap();
            if existing_identifier.is_some() {
                assert_eq!(
                    failures[0].fallback(),
                    &StateRowFallback::PriorRow {
                        source: None,
                        current: RetainedCurrentInstance::Applied
                    }
                );
                assert_eq!(
                    serde_json::to_value(row).unwrap(),
                    serde_json::to_value(prior.find_resource_for_id(&resource.id).unwrap())
                        .unwrap()
                );
            } else {
                let CurrentInstance::CreateOutcomeUnknown { unknown } = row.current() else {
                    panic!("failed fresh create must block a second create")
                };
                assert!(
                    matches!(failures[0].fallback(), StateRowFallback::CreateOutcomeUnknown { identifier: Some(identifier), .. } if identifier == "created-id")
                );
                assert_eq!(unknown, expected_record.as_ref());
                let error =
                    crate::error::StateRecordingFailures::finish(failures, vec![], Path::new("."))
                        .unwrap_err();
                assert!(error.to_string().contains("created-id"));
            }
        }
    }

    #[test]
    fn failed_create_row_still_records_successful_deposed_deletes() {
        let resource = resolved(Resource::with_provider(
            "mock",
            "test.resource",
            "target",
            None,
        ));
        let old_key = DeposedKey::new_unique();
        let mut prior_row =
            ResourceState::try_applied("test.resource", "target", "mock", "old-current").unwrap();
        prior_row
            .deposed
            .push(DeposedInstance::from_persisted_attributes(
                old_key.clone(),
                "old-deposed".into(),
                None,
                DeposedAttributes::default(),
                Default::default(),
            ));
        let mut prior = StateFile::new();
        prior.upsert_resource(prior_row).unwrap();
        let mut plan = Plan::new();
        plan.add(Effect::Create(resource.clone()));
        plan.add(Effect::Delete {
            id: resource.resolved_id(),
            identifier: crate::fixture_applied_identifier("old-deposed"),
            generation: EffectGeneration::Deposed(old_key.clone()),
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        let inputs = ApplyStateSaveInputs::new_for_test(
            vec![resource.clone()],
            plan.clone(),
            SchemaRegistry::new(),
            None,
            explicit_removals_for_test(&plan),
        )
        .with_invocation_hooks(&{
            let mut hooks = crate::runtime::InvocationHooks::default();
            hooks.fail_state_row = Some(resource.id.to_string());
            hooks
        });
        let mut result = ExecutionResult::empty();
        result.applied_states.insert(
            resource.id.clone(),
            complete_create(
                State::existing(resource.id.clone(), HashMap::new()).with_identifier("new-id"),
                resource.as_resource(),
            ),
        );
        result.successfully_deleted.insert(DeletedInstanceKey::new(
            resource.id.clone(),
            EffectGeneration::Deposed(old_key.clone()),
            "old-deposed",
        ));
        let (state, failures) = inputs
            .build_state(
                prior,
                &carina_core::test_utils::execution_checkpoint(result),
            )
            .into_parts();
        assert_eq!(failures.len(), 1);
        let row = state.find_resource_for_id(&resource.id).unwrap();
        assert!(matches!(
            row.current(),
            CurrentInstance::CreateOutcomeUnknown { .. }
        ));
        assert!(!row.deposed.iter().any(|old| old.key == old_key));
        assert!(
            row.deposed
                .iter()
                .any(|old| old.identifier == "old-current")
        );
    }

    #[test]
    fn failed_row_fallback_removes_only_the_exact_deleted_deposed_generation() {
        for moved in [false, true] {
            for mismatch in [
                None,
                Some("generation"),
                Some("identifier"),
                Some("provider"),
            ] {
                let resource = resolved(Resource::with_provider(
                    "mock",
                    "test.resource",
                    "target",
                    None,
                ));
                let prior_id = ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    if moved { "source" } else { "target" },
                    None,
                );
                let key = DeposedKey::new_unique();
                let mut prior_row = ResourceState::try_applied(
                    "test.resource",
                    if moved { "source" } else { "target" },
                    "mock",
                    "current-id",
                )
                .unwrap();
                for (key, route) in [(key.clone(), "old"), (DeposedKey::new_unique(), "other")] {
                    prior_row
                        .deposed
                        .push(DeposedInstance::from_persisted_attributes(
                            key,
                            "deposed-id".into(),
                            Some(route.into()),
                            DeposedAttributes::default(),
                            Default::default(),
                        ));
                }
                let mut prior = StateFile::new();
                prior.upsert_resource(prior_row.clone()).unwrap();
                let mut delete_id = resource.id.clone();
                delete_id.provider_instance = Some("old".into());
                let mut plan = Plan::new();
                if moved {
                    plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
                        prior_id.clone(),
                        resource.resolved_id(),
                        None,
                    )));
                }
                plan.add(Effect::Delete {
                    id: ResolvedResourceId::new(delete_id.clone()),
                    identifier: crate::fixture_applied_identifier("deposed-id"),
                    generation: EffectGeneration::Deposed(key.clone()),
                    directives: Default::default(),
                    binding: None,
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                });
                let inputs = ApplyStateSaveInputs::new_for_test(
                    vec![resource.clone()],
                    plan.clone(),
                    SchemaRegistry::new(),
                    None,
                    explicit_removals_for_test(&plan),
                )
                .with_invocation_hooks(&{
                    let mut hooks = crate::runtime::InvocationHooks::default();
                    hooks.fail_state_row = Some(resource.id.to_string());
                    hooks
                });
                let mut result = ExecutionResult::empty();
                result.applied_states.insert(
                    resource.id.clone(),
                    Applied::Imported(
                        State::<carina_core::resource::NoPlaceholder>::existing(
                            resource.id.clone(),
                            HashMap::new(),
                        )
                        .with_identifier("current-id")
                        .to_snapshot(),
                    ),
                );
                if mismatch == Some("provider") {
                    delete_id.provider_instance = Some("unrelated".into());
                }
                result.successfully_deleted.insert(DeletedInstanceKey::new(
                    delete_id,
                    EffectGeneration::Deposed(if mismatch == Some("generation") {
                        DeposedKey::new_unique()
                    } else {
                        key.clone()
                    }),
                    if mismatch == Some("identifier") {
                        "unrelated-id"
                    } else {
                        "deposed-id"
                    },
                ));
                let checkpoint = carina_core::test_utils::execution_checkpoint(result);
                for _ in 0..2 {
                    let (state, failures) = inputs.build_state(prior, &checkpoint).into_parts();
                    assert_eq!(failures.len(), 1);
                    let row = state.find_resource_for_id(prior_id.as_inner()).unwrap();
                    assert_eq!(row.identifier(), prior_row.identifier());
                    assert_eq!(row.persisted_attributes(), prior_row.persisted_attributes());
                    assert_eq!(
                        row.deposed.iter().any(|old| old.key == key),
                        mismatch.is_some()
                    );
                    assert!(
                        row.deposed
                            .iter()
                            .any(|old| old.provider_instance.as_deref() == Some("other"))
                    );
                    if moved {
                        assert!(state.find_resource_for_id(&resource.id).is_none());
                    }
                    prior = state;
                }
            }
        }
    }

    #[test]
    fn failed_row_fallback_preserves_deposed_generation_after_current_delete_with_same_identifier()
    {
        for moved in [false, true] {
            let resource = resolved(Resource::with_provider(
                "mock",
                "test.resource",
                "target",
                None,
            ));
            let prior_id = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                if moved { "source" } else { "target" },
                None,
            );
            let mut prior_row = ResourceState::try_applied(
                "test.resource",
                if moved { "source" } else { "target" },
                "mock",
                "current-id",
            )
            .unwrap();
            prior_row.deposed.push(DeposedInstance::from_persisted_json(
                DeposedKey::new_unique(),
                "shared-id".into(),
                None,
                HashMap::from([("name".into(), serde_json::json!("old-name"))]),
                Default::default(),
            ));
            let mut prior = StateFile::new();
            prior.upsert_resource(prior_row.clone()).unwrap();
            let mut plan = Plan::new();
            if moved {
                plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
                    prior_id.clone(),
                    resource.resolved_id(),
                    None,
                )));
            }
            let inputs = ApplyStateSaveInputs::new_for_test(
                vec![resource.clone()],
                plan.clone(),
                SchemaRegistry::new(),
                None,
                explicit_removals_for_test(&plan),
            )
            .with_invocation_hooks(&{
                let mut hooks = crate::runtime::InvocationHooks::default();
                hooks.fail_state_row = Some(resource.id.to_string());
                hooks
            });
            let mut result = ExecutionResult::empty();
            result.applied_states.insert(
                resource.id.clone(),
                Applied::Imported(
                    State::<carina_core::resource::NoPlaceholder>::existing(
                        resource.id.clone(),
                        HashMap::new(),
                    )
                    .with_identifier("current-id")
                    .to_snapshot(),
                ),
            );
            result
                .successfully_deleted
                .insert(DeletedInstanceKey::current(
                    resource.id.clone(),
                    "shared-id",
                ));
            let checkpoint = carina_core::test_utils::execution_checkpoint(result);
            for _ in 0..2 {
                let (state, failures) = inputs.build_state(prior, &checkpoint).into_parts();
                assert_eq!(failures.len(), 1);
                let row = state.find_resource_for_id(prior_id.as_inner()).unwrap();
                assert_eq!(
                    serde_json::to_value(row).unwrap(),
                    serde_json::to_value(&prior_row).unwrap(),
                    "a Current-generation delete result must not remove an existing deposed generation"
                );
                if moved {
                    assert!(state.find_resource_for_id(&resource.id).is_none());
                }
                let message =
                    crate::error::StateRecordingFailures::finish(failures, vec![], Path::new("."))
                        .unwrap_err()
                        .to_string();
                assert_eq!(
                    message.contains(
                        &ProjectCommand::new("state refresh", Path::new(".")).to_string()
                    ),
                    !moved,
                    "{message}"
                );
                prior = state;
            }
        }
    }

    #[test]
    fn failed_row_fallback_clears_deleted_current_and_preserves_live_deposed_metadata() {
        for (deposed_deleted, moved, current_already_cleared) in [
            (None, false, false),
            (Some(false), false, false),
            (Some(true), false, false),
            (Some(true), false, true),
            (None, true, false),
            (Some(false), true, false),
            (Some(true), true, false),
            (Some(true), true, true),
        ] {
            let resource = resolved(Resource::with_provider(
                "mock",
                "test.resource",
                if moved { "destination" } else { "target" },
                None,
            ));
            let prior_id = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                if moved { "source" } else { "target" },
                None,
            );
            let mut prior_row = ResourceState::try_applied(
                "test.resource",
                if moved { "source" } else { "target" },
                "mock",
                "deleted-id",
            )
            .unwrap()
            .into_writable()
            .unwrap()
            .with_prefixes_for_test([("name".into(), "target-".into())].into());
            prior_row.binding = Some(absolute_binding("target"));
            prior_row.dependency_bindings =
                crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    "dependency",
                    None,
                )]);
            let deposed_key = DeposedKey::new_unique();
            if deposed_deleted.is_some() {
                prior_row
                    .deposed
                    .push(DeposedInstance::from_persisted_attributes(
                        deposed_key.clone(),
                        "deposed-id".into(),
                        None,
                        DeposedAttributes::default(),
                        Default::default(),
                    ));
            }
            let mut prior = StateFile::new();
            prior.upsert_resource(prior_row.clone()).unwrap();
            if current_already_cleared {
                prior.clear_current_instance_preserving_address_metadata(
                    "mock",
                    "test.resource",
                    prior_id.identity_str(),
                );
            }
            let mut plan = Plan::new();
            if moved {
                plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
                    prior_id.clone(),
                    resource.resolved_id(),
                    None,
                )));
            }
            let inputs = ApplyStateSaveInputs::new_for_test(
                vec![resource.clone()],
                plan.clone(),
                SchemaRegistry::new(),
                None,
                explicit_removals_for_test(&plan),
            )
            .with_invocation_hooks(&{
                let mut hooks = crate::runtime::InvocationHooks::default();
                hooks.fail_state_row = Some(resource.id.to_string());
                hooks
            });
            let mut result = ExecutionResult::empty();
            result.applied_states.insert(
                resource.id.clone(),
                Applied::Imported(
                    State::<carina_core::resource::NoPlaceholder>::existing(
                        resource.id.clone(),
                        HashMap::new(),
                    )
                    .with_identifier("deleted-id")
                    .to_snapshot(),
                ),
            );
            result
                .successfully_deleted
                .insert(DeletedInstanceKey::current(
                    resource.id.clone(),
                    "deleted-id",
                ));
            if deposed_deleted == Some(true) {
                result.successfully_deleted.insert(DeletedInstanceKey::new(
                    resource.id.clone(),
                    EffectGeneration::Deposed(deposed_key),
                    "deposed-id",
                ));
            }
            let checkpoint = carina_core::test_utils::execution_checkpoint(result);
            for _ in 0..2 {
                let (state, failures) = inputs.build_state(prior, &checkpoint).into_parts();
                assert_eq!(failures.len(), 1);
                if deposed_deleted == Some(false) {
                    let row = state.find_resource_for_id(prior_id.as_inner()).unwrap();
                    assert!(!row.has_current_instance());
                    let mut expected = serde_json::to_value(&prior_row).unwrap();
                    expected["current"] = serde_json::to_value(CurrentInstance::None).unwrap();
                    assert_eq!(serde_json::to_value(row).unwrap(), expected);
                } else {
                    assert!(state.resources().is_empty());
                }
                if moved {
                    assert!(state.find_resource_for_id(&resource.id).is_none());
                }
                let message =
                    crate::error::StateRecordingFailures::finish(failures, vec![], Path::new("."))
                        .unwrap_err()
                        .to_string();
                assert!(!message.contains("carina state refresh"), "{message}");
                prior = state;
            }
        }
    }

    #[test]
    fn delete_first_replacement_with_same_identifier_survives_row_failure() {
        for fail_row in [false, true] {
            let resource = resolved(Resource::new("test.resource", "target").with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("after".into())),
            ));
            let old = State::existing(
                resource.id.clone(),
                HashMap::from([(
                    "name".into(),
                    Value::Concrete(ConcreteValue::String("before".into())),
                )]),
            )
            .with_identifier("reused-id");
            let mut prior = StateFile::new();
            prior
                .upsert_resource(
                    ResourceState::from_provider_state("test.resource", "target", "", &old)
                        .unwrap(),
                )
                .unwrap();
            let mut schemas = SchemaRegistry::new();
            schemas.insert(
                "",
                PatternResourceSchema::new("test.resource")
                    .attribute(
                        PatternAttributeSchema::optional("name", PatternAttributeType::string())
                            .create_only()
                            .build(),
                    )
                    .validate()
                    .unwrap(),
            );
            let plan = create_plan(
                std::slice::from_ref(&resource),
                &[],
                &ProviderRouter::new(),
                carina_core::differ::PlanPriorStates::new(
                    &crate::plan_input_current_from_states::<
                        carina_core::resource::UnexpandedDependencyFields,
                    >(
                        HashMap::from([(resource.id.clone(), old)]),
                        &SchemaRegistry::new(),
                        &[],
                    ),
                    &carina_core::differ::Orphans::new(),
                ),
                &HashMap::new(),
                &schemas,
                &crate::empty_lifted_saved_attrs(),
                &HashMap::new(),
                &[],
            )
            .unwrap();
            let replacement = plan.replace_display_info().next().unwrap();
            assert!(replacement.delete_idx < replacement.create_idx);
            let inputs = ApplyStateSaveInputs::new_for_test(
                vec![resource.clone()],
                plan.clone(),
                schemas,
                None,
                explicit_removals_for_test(&plan),
            )
            .with_invocation_hooks(&{
                let mut hooks = crate::runtime::InvocationHooks::default();
                hooks.fail_state_row = fail_row.then(|| resource.id.to_string());
                hooks
            });
            let mut result = ExecutionResult::empty();
            result.applied_states.insert(
                resource.id.clone(),
                complete_create(
                    State::existing(resource.id.clone(), HashMap::new())
                        .with_identifier("reused-id"),
                    resource.as_resource(),
                ),
            );
            result
                .successfully_deleted
                .insert(DeletedInstanceKey::current(
                    resource.id.clone(),
                    "reused-id",
                ));
            let (state, failures) = inputs
                .build_state(
                    prior.clone(),
                    &carina_core::test_utils::execution_checkpoint(result),
                )
                .into_parts();
            assert_eq!(failures.len(), usize::from(fail_row));
            let row = state.find_resource_for_id(&resource.id).unwrap();
            assert_eq!(row.identifier().unwrap().as_str(), "reused-id");
            assert!(row.deposed.is_empty());
            if fail_row {
                assert_eq!(
                    serde_json::to_value(row).unwrap(),
                    serde_json::to_value(&prior.resources()[0]).unwrap()
                );
                assert_eq!(
                    failures[0].fallback(),
                    &StateRowFallback::PriorRowKeptAfterDelete
                );
                let message =
                    crate::error::StateRecordingFailures::finish(failures, vec![], Path::new("."))
                        .unwrap_err()
                        .to_string();
                assert!(!message.contains("carina state refresh"), "{message}");
            }
        }
    }

    #[test]
    fn failed_replacement_row_keeps_only_live_plan_old_instances() {
        for (old_deleted, with_prior) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let mut desired = Resource::new("test.resource", "target").with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("after".into())),
            );
            desired.directives.create_before_destroy = true;
            let resource = resolved(desired);
            let old = State::existing(
                resource.id.clone(),
                HashMap::from([(
                    "name".into(),
                    Value::Concrete(ConcreteValue::String("before".into())),
                )]),
            )
            .with_identifier("old-id");
            let mut prior = StateFile::new();
            if with_prior {
                prior
                    .upsert_resource(
                        ResourceState::from_provider_state("test.resource", "target", "", &old)
                            .unwrap(),
                    )
                    .unwrap();
            }
            let current_states = HashMap::from([(resource.id.clone(), old)]);
            let mut schemas = SchemaRegistry::new();
            schemas.insert(
                "",
                PatternResourceSchema::new("test.resource")
                    .attribute(
                        PatternAttributeSchema::optional("name", PatternAttributeType::string())
                            .create_only()
                            .build(),
                    )
                    .with_unique_name_attribute("name")
                    .validate()
                    .unwrap(),
            );
            let plan = create_plan(
                std::slice::from_ref(&resource),
                &[],
                &ProviderRouter::new(),
                carina_core::differ::PlanPriorStates::new(
                    &crate::plan_input_current_from_states::<
                        carina_core::resource::UnexpandedDependencyFields,
                    >(current_states.clone(), &SchemaRegistry::new(), &[]),
                    &carina_core::differ::Orphans::new(),
                ),
                &HashMap::new(),
                &schemas,
                &crate::empty_lifted_saved_attrs(),
                &HashMap::new(),
                &[],
            )
            .unwrap();
            assert_eq!(plan.replace_display_info().count(), 1);
            let inputs = ApplyStateSaveInputs::new_for_test(
                vec![resource.clone()],
                plan.clone(),
                schemas,
                None,
                explicit_removals_for_test(&plan),
            )
            .with_invocation_hooks(&{
                let mut hooks = crate::runtime::InvocationHooks::default();
                hooks.fail_state_row = Some(resource.id.to_string());
                hooks
            });
            let mut result = ExecutionResult::empty();
            result.managed_current = crate::managed_current_from_states(current_states);
            result.applied_states.insert(
                resource.id.clone(),
                complete_create(
                    State::existing(resource.id.clone(), HashMap::new()).with_identifier("new-id"),
                    resource.as_resource(),
                ),
            );
            if old_deleted {
                result
                    .successfully_deleted
                    .insert(DeletedInstanceKey::current(resource.id.clone(), "old-id"));
            }
            let (state, failures) = inputs
                .build_state(
                    prior,
                    &carina_core::test_utils::execution_checkpoint(result),
                )
                .into_parts();
            assert_eq!(failures.len(), 1);
            let row = state.find_resource_for_id(&resource.id).unwrap();
            assert!(matches!(
                row.current(),
                CurrentInstance::CreateOutcomeUnknown { .. }
            ));
            if old_deleted {
                assert!(row.deposed.is_empty());
                assert!(!serde_json::to_string(&state).unwrap().contains("old-id"));
            } else {
                assert_eq!(row.deposed[0].identifier, "old-id");
            }
        }
    }

    #[test]
    fn failed_create_on_a_new_provider_instance_keeps_the_old_generation_route() {
        for (created_identifier, old_deleted) in [
            ("new-id", false),
            ("old-id", false),
            ("new-id", true),
            ("old-id", true),
        ] {
            let resource = resolved(Resource::with_provider(
                "mock",
                "test.resource",
                "target",
                Some("new".into()),
            ));
            let plan = Plan::new();
            let inputs = ApplyStateSaveInputs::new_for_test(
                vec![resource.clone()],
                plan.clone(),
                SchemaRegistry::new(),
                None,
                explicit_removals_for_test(&plan),
            )
            .with_invocation_hooks(&{
                let mut hooks = crate::runtime::InvocationHooks::default();
                hooks.fail_state_row = Some(resource.id.to_string());
                hooks
            });
            let mut prior = StateFile::new();
            prior
                .upsert_resource(
                    ResourceState::try_applied("test.resource", "target", "mock", "old-id")
                        .unwrap()
                        .with_provider_instance_for_test(Some("old".into())),
                )
                .unwrap();
            let mut result = ExecutionResult::empty();
            result.applied_states.insert(
                resource.id.clone(),
                complete_create(
                    State::existing(resource.id.clone(), HashMap::new())
                        .with_identifier(created_identifier),
                    resource.as_resource(),
                ),
            );
            if old_deleted {
                let mut deleted_id = resource.id.clone();
                deleted_id.provider_instance = Some("old".into());
                result
                    .successfully_deleted
                    .insert(DeletedInstanceKey::current(deleted_id, "old-id"));
            }
            let (state, failures) = inputs
                .build_state(
                    prior,
                    &carina_core::test_utils::execution_checkpoint(result),
                )
                .into_parts();
            assert_eq!(failures.len(), 1);
            let row = state.find_resource_for_id(&resource.id).unwrap();
            assert!(matches!(
                row.current(),
                CurrentInstance::CreateOutcomeUnknown { .. }
            ));
            if old_deleted {
                assert!(row.deposed.is_empty());
            } else {
                assert_eq!(row.deposed[0].identifier, "old-id");
                assert_eq!(row.deposed[0].provider_instance.as_deref(), Some("old"));
            }
        }
    }

    #[test]
    fn failed_moved_fresh_create_records_at_destination_and_deposes_source() {
        let source = resolved(Resource::with_provider(
            "mock",
            "test.resource",
            "source",
            None,
        ));
        let destination = resolved(Resource::with_provider(
            "mock",
            "test.resource",
            "destination",
            None,
        ));
        let mut plan = Plan::new();
        plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
            source.resolved_id(),
            destination.resolved_id(),
            None,
        )));
        let inputs = ApplyStateSaveInputs::new_for_test(
            vec![destination.clone()],
            plan.clone(),
            SchemaRegistry::new(),
            None,
            explicit_removals_for_test(&plan),
        )
        .with_invocation_hooks(&{
            let mut hooks = crate::runtime::InvocationHooks::default();
            hooks.fail_state_row = Some(destination.id.to_string());
            hooks
        });
        let mut prior = StateFile::new();
        prior
            .upsert_resource(
                ResourceState::try_applied("test.resource", "source", "mock", "old-id").unwrap(),
            )
            .unwrap();
        let applied = complete_create(
            State::existing(destination.id.clone(), HashMap::new()).with_identifier("new-id"),
            destination.as_resource(),
        );
        let Applied::Complete { request, .. } = &applied else {
            unreachable!()
        };
        let carina_core::executor::AcceptedRequestKind::Create(
            carina_core::executor::CreateProvenance::Fresh(record),
        ) = request.kind()
        else {
            unreachable!()
        };
        let expected = record.clone();
        let mut result = ExecutionResult::empty();
        result
            .applied_states
            .insert(destination.id.clone(), applied);
        let (state, failures) = inputs
            .build_state(
                prior,
                &carina_core::test_utils::execution_checkpoint(result),
            )
            .into_parts();
        assert_eq!(failures.len(), 1);
        assert!(state.find_resource_for_id(&source.id).is_none());
        let row = state.find_resource_for_id(&destination.id).unwrap();
        let CurrentInstance::CreateOutcomeUnknown { unknown } = row.current() else {
            panic!("the destination must retain its dispatched create record")
        };
        assert_eq!(unknown, expected.as_ref());
        assert_eq!(row.deposed[0].identifier, "old-id");
        assert!(matches!(
            failures[0].fallback(),
            StateRowFallback::CreateOutcomeUnknown { address, .. } if address.as_ref() == &destination.id
        ));
    }

    #[test]
    fn failed_resumed_create_encoding_keeps_prior_in_flight_row() {
        let prior_row: ResourceState = serde_json::from_value(serde_json::json!({
            "provider": "mock", "resource_type": "test.resource", "identity": "target",
            "current": { "kind": "create_in_flight", "started_at": "2026-10-23T08:00:00Z", "envelope": {
                "token": "prior-token", "identifier": null, "write_only": {}, "secrets": {}, "issued_names": { "name": "prior-name" }
            }}
        })).unwrap();
        let CurrentInstance::CreateInFlight { pending } = prior_row.current() else {
            unreachable!()
        };
        let mut result = ExecutionResult::empty();
        result.applied_states.insert(
            pending.id().clone(),
            Applied::CreateInFlight(pending.clone()),
        );
        let resource = resolved(Resource::with_provider(
            "mock",
            "test.resource",
            "target",
            None,
        ));
        let plan = Plan::new();
        let inputs = ApplyStateSaveInputs::new_for_test(
            vec![resource.clone()],
            plan.clone(),
            SchemaRegistry::new(),
            None,
            explicit_removals_for_test(&plan),
        )
        .with_invocation_hooks(&{
            let mut hooks = crate::runtime::InvocationHooks::default();
            hooks.fail_state_row = Some(resource.id.to_string());
            hooks
        });
        let mut prior = StateFile::new();
        prior.upsert_resource(prior_row.clone()).unwrap();
        let (state, failures) = inputs
            .build_state(
                prior,
                &carina_core::test_utils::execution_checkpoint(result),
            )
            .into_parts();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[0].fallback(),
            &StateRowFallback::PriorRow {
                source: None,
                current: RetainedCurrentInstance::CreateInFlight
            }
        );
        assert_eq!(
            serde_json::to_value(state.find_resource_for_id(&resource.id).unwrap()).unwrap(),
            serde_json::to_value(prior_row).unwrap()
        );
    }

    #[test]
    fn depose_encoding_failure_keeps_old_identity_route_and_dependencies() {
        let id = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "target",
            Some("second".into()),
        );
        let dependencies =
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "dependency",
                None,
            )]);
        let mut deposed = assemble_deposed_generation(
            ReplacementDeleteInput {
                id: &id,
                identifier: "old-id",
                provider_instance: Some("second".into()),
                generation: &EffectGeneration::Current,
                prior_dependencies: PriorInstanceDestroyDependencies::default(),
                previous_attributes: None,
            },
            dependencies.clone(),
            Err(AppError::Validation(
                "injected depose encoding failure".into(),
            )),
        );
        assert!(deposed.encoding_failure.take().is_some());
        let mut state = StateFile::new();
        apply_planned_depose(&mut state, deposed).unwrap();
        let old = &state.find_resource_for_id(id.as_inner()).unwrap().deposed[0];
        assert_eq!(old.identifier, "old-id");
        assert_eq!(old.provider_instance.as_deref(), Some("second"));
        assert_eq!(old.dependency_bindings, dependencies);
        assert!(old.persisted_attributes().is_empty());
    }

    #[test]
    fn hand_built_absent_current_cannot_retire_persisted_row() {
        let resource = resolved(Resource::with_provider(
            "mock",
            "test.Resource",
            "main",
            None,
        ));
        let state = state_with_default_directives();
        let absent = HashMap::from([(
            resource.id.clone(),
            Current::from_snapshot(SnapshotState::not_found(resource.id.clone())),
        )]);
        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: state,
                sorted_resources: std::slice::from_ref(&resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current = absent.clone();
                    result
                }),
                plan: &Plan::new(),
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .unwrap();
        assert!(saved.find_resource_for_id(&resource.id).is_some());
    }

    #[test]
    fn hand_built_absence_cannot_discard_displaced_identifier() {
        let resource = resolved(Resource::with_provider(
            "mock",
            "test.Resource",
            "main",
            None,
        ));
        let id = resource.id.clone();
        let mut plan = Plan::new();
        plan.add(Effect::Create(resource.clone()));
        let absent = HashMap::from([(id.clone(), Current::absent(id.clone()))]);
        let applied = HashMap::from([(
            id.clone(),
            Applied::Imported(
                SnapshotState::existing(id.clone(), []).with_identifier("provider-new"),
            ),
        )]);
        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: state_with_default_directives(),
                sorted_resources: std::slice::from_ref(&resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current = absent.clone();
                    result.applied_states = applied.clone();
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .unwrap();
        let row = saved.find_resource_for_id(&id).unwrap();
        assert_eq!(row.identifier().unwrap().as_str(), "provider-new");
        assert_eq!(row.deposed.len(), 1);
        assert_eq!(row.deposed[0].identifier, "provider-main");
    }

    #[test]
    fn persisted_directive_changes_describe_every_persisted_field() {
        let changed = |resource: ResolvedResource, expected_field: PersistedDirectiveField| {
            let plan = Plan::new();
            let changes = persisted_directive_changes(
                Some(&state_with_default_directives()),
                &[resource],
                &plan,
            );
            assert_eq!(changes.len(), 1);
            assert_eq!(
                changes[0].resource_id,
                ResolvedResourceId::with_provider_identity("mock", "test.Resource", "main", None,)
            );
            assert_eq!(changes[0].fields.len(), 1);
            assert_eq!(changes[0].fields[0].name(), expected_field);
        };

        let mut force_delete = Resource::with_provider("mock", "test.Resource", "main", None);
        force_delete.directives.force_delete = true;
        changed(resolved(force_delete), PersistedDirectiveField::ForceDelete);

        let mut create_before_destroy =
            Resource::with_provider("mock", "test.Resource", "main", None);
        create_before_destroy.directives.create_before_destroy = true;
        changed(
            resolved(create_before_destroy),
            PersistedDirectiveField::CreateBeforeDestroy,
        );

        let mut prevent_destroy = Resource::with_provider("mock", "test.Resource", "main", None);
        prevent_destroy.directives.set_prevent_destroy(false);
        changed(
            resolved(prevent_destroy),
            PersistedDirectiveField::PreventDestroy,
        );

        let depends_on = Resource::with_provider("mock", "test.Resource", "main", None);
        let dependency = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.Dependency",
            "dependency",
            None,
        );
        let depends_on = ResolvedResource::new(depends_on.into_value_snapshot())
            .with_saved_destroy_dependencies(
                Default::default(),
                crate::test_support::persisted([dependency]).to_persisted(),
            );
        changed(depends_on, PersistedDirectiveField::DependsOn);

        let mut provider_instance = Resource::with_provider("mock", "test.Resource", "main", None);
        provider_instance.directives.provider_instance = Some("secondary".to_string());
        changed(
            resolved(provider_instance),
            PersistedDirectiveField::ProviderInstance,
        );
    }

    #[test]
    fn persisted_directive_changes_treat_depends_on_as_a_set() {
        let mut row = ResourceState::try_applied("test.Resource", "main", "mock", "provider-main")
            .expect("fixture identifier is valid");
        let first =
            ResolvedResourceId::with_provider_identity("mock", "test.Dependency", "first", None);
        let second =
            ResolvedResourceId::with_provider_identity("mock", "test.Dependency", "second", None);
        {
            let mut directives = row.directives().clone();
            directives.depends_on =
                crate::test_support::persisted([first.clone(), second.clone()]).to_persisted();
            row.update_directives(directives);
        }
        let mut state = StateFile::new();
        state.upsert_resource(row).expect("fixture row is unique");

        let resource = Resource::with_provider("mock", "test.Resource", "main", None);
        let resource = ResolvedResource::new(resource.into_value_snapshot())
            .with_saved_destroy_dependencies(
                Default::default(),
                crate::test_support::persisted([second, first]).to_persisted(),
            );

        assert_eq!(
            persisted_directive_changes(Some(&state), &[resource], &Plan::new()),
            Vec::new(),
            "reordering an authored set must not produce a persisted directive change"
        );
    }

    #[test]
    fn persisted_directive_changes_exclude_resources_with_managed_updates() {
        let mut resource = Resource::with_provider("mock", "test.Resource", "main", None);
        resource.directives.force_delete = true;
        let resource = resolved(resource);
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            from: Box::new(
                (State::<carina_core::resource::NoPlaceholder>::existing(
                    resource.id.clone(),
                    HashMap::new(),
                )
                .with_identifier("provider-main"))
                .to_snapshot(),
            ),
            identifier: crate::fixture_applied_identifier("provider-main"),
            to: resource.clone(),
            changed_attributes: vec!["value".to_string()],
        });
        assert_eq!(plan.mutation_count(), 1, "fixture must contain an update");

        assert_eq!(
            persisted_directive_changes(
                Some(&state_with_default_directives()),
                std::slice::from_ref(&resource),
                &plan,
            ),
            Vec::new(),
            "an updated resource must appear only in the execution plan"
        );
    }

    #[test]
    fn persisted_directive_changes_require_the_exact_provider_route() {
        let resource = resolved(Resource::with_provider(
            "mock",
            "test.Resource",
            "main",
            Some("secondary".to_string()),
        ));
        let plan = Plan::new();
        assert!(
            !plan.has_mutations(),
            "fixture isolates routed state lookup from effect filtering"
        );

        assert_eq!(
            persisted_directive_changes(
                Some(&state_with_default_directives()),
                std::slice::from_ref(&resource),
                &plan,
            ),
            Vec::new(),
            "a row owned by another provider instance is not a state-only directive target"
        );

        let mut create_plan = Plan::new();
        create_plan.add(Effect::Create(resource.clone()));
        assert_eq!(
            persisted_directive_changes(
                Some(&state_with_default_directives()),
                std::slice::from_ref(&resource),
                &create_plan,
            ),
            Vec::new(),
            "a provider-route change planned as Create must not be state-only"
        );
    }

    #[test]
    fn directive_change_lookup_failures_preserve_typed_resource_ids() {
        let mut desired = Resource::with_provider("mock", "test.Resource", "main", None);
        desired.directives.force_delete = true;
        let desired = resolved(desired);
        let changes = persisted_directive_changes(
            Some(&state_with_default_directives()),
            std::slice::from_ref(&desired),
            &Plan::new(),
        );
        assert_eq!(changes.len(), 1, "fixture must contain a directive change");

        let no_resources: Vec<ResolvedResource> = Vec::new();
        let error = apply_persisted_directive_changes(
            &mut state_with_default_directives(),
            &no_resources,
            &changes,
        )
        .expect_err("missing desired resource must fail");
        assert!(matches!(
            error,
            AppError::PersistedDirectiveTargetMissingFromDesired { resource_id }
                if *resource_id == desired.resolved_id()
        ));

        let error = apply_persisted_directive_changes(
            &mut StateFile::new(),
            std::slice::from_ref(&desired),
            &changes,
        )
        .expect_err("missing locked row must fail");
        assert!(matches!(
            error,
            AppError::PersistedDirectiveTargetMissingFromLockedState { resource_id }
                if *resource_id == desired.resolved_id()
        ));
    }

    #[test]
    fn directive_change_equality_includes_provider_routing() {
        let mut desired = Resource::with_provider("mock", "test.Resource", "main", None);
        desired.directives.force_delete = true;
        let desired = resolved(desired);
        let mut changes = persisted_directive_changes(
            Some(&state_with_default_directives()),
            std::slice::from_ref(&desired),
            &Plan::new(),
        );
        let default_route = changes.pop().expect("fixture directive change");
        let mut secondary_route = default_route.clone();
        secondary_route.resource_id = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.Resource",
            "main",
            Some("secondary".to_string()),
        );

        assert_eq!(
            default_route.resource_id.to_string(),
            secondary_route.resource_id.to_string(),
            "the legacy display key omits provider routing"
        );
        assert_ne!(
            default_route, secondary_route,
            "saved-plan mismatch comparison must use the typed routed ID"
        );
    }

    #[test]
    fn apply_state_save_inputs_resolve_comparisons_before_writeback() {
        let resource = resolved(Resource::with_provider(
            "mock",
            "test.Resource",
            "main",
            None,
        ));
        let id = resource.id.clone();
        let mut provider = ProviderRouter::new();
        provider.add_provider(
            "mock".to_string(),
            crate::provider_text_fixtures::initialized(Box::new(
                carina_provider_mock::ConfiguredBuiltinMock::new(
                    carina_provider_mock::MockBehavior::default(),
                    carina_provider_mock::MockScope::memory(),
                )
                .create_provider()
                .into_inner_for_test(),
            )),
        );

        let plan = Plan::new();
        let removals = explicit_removals_for_test(&plan);
        let result = ApplyStateSaveInputs::new(
            vec![resource],
            plan,
            SchemaRegistry::new(),
            None,
            removals,
            &provider,
            None,
        );
        let Err(error) = result else {
            panic!("apply setup must reject a missing comparison before execution starts")
        };
        assert!(matches!(
            error,
            AppError::ComparisonResolution(carina_core::provider::ComparisonResolutionError::MissingResourceSchema {
                id: actual
            }) if actual == id
        ));
    }

    #[tokio::test]
    async fn writeback_pairs_reference_lists_with_prepared_identity_evidence() {
        use carina_core::explicit::ExplicitFields;
        use carina_core::provider::RawSavedAttrs;
        use carina_core::schema::{AttributeSchema, AttributeType, StructField};
        let schema = carina_core::schema::ResourceSchema::new("keys.Resource")
            .attribute(
                AttributeSchema::optional(
                    "rules",
                    AttributeType::unordered_list(AttributeType::struct_(
                        "Rule",
                        vec![
                            StructField::optional(
                                "reference",
                                AttributeType::reference(
                                    carina_provider_mock::references::identity(),
                                    None,
                                    None,
                                ),
                            )
                            .build(),
                            StructField::optional("provider_default", AttributeType::string())
                                .build(),
                        ],
                    )),
                )
                .build(),
            )
            .validate()
            .unwrap();
        let mut schemas = SchemaRegistry::new();
        schemas.insert("mock", schema);
        let runtime = crate::test_support::TestCommandRuntime::with_mock(
            carina_provider_mock::MockBehavior::default().with_reference_table(
                serde_json::from_value(serde_json::json!({
                    "alias/live": {"Ok": {"Resolved": "key/a"}},
                    "key/a": {"Ok": {"Resolved": "key/a"}},
                }))
                .unwrap(),
            ),
            carina_provider_mock::MockScope::memory(),
        );
        let mut provider = ProviderRouter::new();
        provider.add_provider(
            "mock".into(),
            crate::provider_text_fixtures::initialized(Box::new(
                runtime
                    .builtin_mock()
                    .unwrap()
                    .create_provider()
                    .into_inner_for_test(),
            )),
        );
        let rules = |key: &str, default: bool| {
            let mut fields = indexmap::IndexMap::from([(
                "reference".into(),
                Value::Concrete(ConcreteValue::String(key.into())),
            )]);
            if default {
                fields.insert(
                    "provider_default".into(),
                    Value::Concrete(ConcreteValue::String("generated".into())),
                );
            }
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(fields),
            )]))
        };
        let resource = resolved(
            Resource::with_provider("mock", "keys.Resource", "example", None)
                .with_attribute("rules", rules("alias/live", false)),
        );
        let id = resource.id.clone();
        let previous = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            resource.resolved_attributes(),
        )
        .with_identifier("id-123");
        let comparison = provider.comparison_for(&schemas, &id).unwrap();
        let row = carina_core::differ::ObservationComparison::with_observation(|observation| {
            ResourceState::from_provider_state_for_resource_and_schema(
                &resource,
                &previous,
                None,
                carina_state::StateFile::new()
                    .dependency_target_rows(&carina_core::schema::SchemaRegistry::new()),
                Some(comparison.owner_schema().schema().as_schema()),
                RowBasis::Imported,
                None,
                observation,
            )
        })
        .unwrap()
        .unwrap();
        let prior_explicit = row.stored_explicit_for_test().authored_for_assertion();
        let mut state = StateFile::new();
        state.upsert_resource(row).unwrap();
        let fresh = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([("rules".into(), rules("key/a", true))]),
        )
        .with_identifier("id-123");
        let current = HashMap::from([(id.clone(), Current::from_state(fresh.clone()))]);
        let plan_current = carina_core::resource::into_plan_input_current_map(
            current.clone(),
            &schemas,
            &[resource.as_resource().clone()],
        );
        let saved = RawSavedAttrs::from_decoded_values_for_test(HashMap::from([(
            id.clone(),
            previous.to_snapshot().attributes,
        )]))
        .lift(&schemas);
        let references = carina_core::references::ReferencePreparation::default()
            .prepare(
                std::slice::from_ref(&resource),
                &plan_current,
                &schemas,
                &saved,
                &provider,
            )
            .await
            .unwrap();
        let plan = Plan::new();
        let removals = explicit_removals_for_test(&plan);
        let inputs = ApplyStateSaveInputs::new(
            vec![resource],
            plan,
            schemas,
            None,
            removals,
            &provider,
            None,
        )
        .unwrap()
        .with_reference_evidence(Some(references));
        let mut result = ExecutionResult::empty();
        result.managed_current = current;
        let (state, row_failures) = inputs
            .build_state(
                state,
                &carina_core::test_utils::execution_checkpoint(result.clone()),
            )
            .into_parts();
        assert!(row_failures.is_empty(), "{row_failures:?}");
        let row = state
            .find_resource("mock", "keys.Resource", "example")
            .unwrap();
        assert_eq!(
            row.stored_explicit_for_test().authored_for_assertion(),
            prior_explicit
        );
        assert!(matches!(
            &row.stored_explicit_for_test().authored_for_assertion(),
            ExplicitFields::Struct { .. }
        ));
        carina_core::assert_differ_eq!(
            row.persisted_attributes().unwrap().to_values(),
            fresh.to_snapshot().attributes,
            "canonical identities must not replace provider observation bytes"
        );
    }

    #[test]
    fn apply_state_save_inputs_pre_resolve_deferred_runtime_comparisons() {
        let mut plan = Plan::new();
        let template = DeferredForExpression::new(
            Some("main.crn".to_string()),
            1,
            "for (_, opt) in cert.domain_validation_options".to_string(),
            carina_core::parser::DeferredForTarget::bound(
                carina_core::resource::absolute_binding_address_for_test("validation_records"),
            )
            .expect("fixture binding is valid"),
            root_resource_ref("cert", "domain_validation_options", Vec::new()),
            ForBinding::Indexed("_".into(), "opt".to_string()),
            // Comparison pre-resolution keys the materialized template by
            // provider instance and type before any runtime child exists.
            Resource::pending_with_provider("aws", "route53.Record", None),
        );
        plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
            Box::new(template),
        )));
        let runtime_id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );

        let removals = explicit_removals_for_test(&plan);
        let inputs = ApplyStateSaveInputs::new_for_test(
            Vec::new(),
            plan,
            SchemaRegistry::new(),
            None,
            removals,
        );
        let comparison = inputs
            .comparisons
            .comparison_for(&runtime_id)
            .expect("the deferred template must pre-resolve its runtime comparison key");

        assert_eq!(comparison.owner_schema().owner(), "aws");
    }

    fn complete_create<S, D>(
        state: State,
        desired: &carina_core::resource::Resource<
            S,
            carina_core::resource::NoPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
            D,
        >,
    ) -> Applied {
        Applied::Complete {
            state: state.to_snapshot(),
            request: AcceptedRequest::from_create_permit_for_test(
                &carina_core::test_utils::prepared_write::create_permit(desired),
            ),
        }
    }

    fn complete_update<S, D>(
        from: carina_core::resource::SnapshotState,
        state: State,
        changed: &[&str],
        desired: &carina_core::resource::Resource<
            S,
            carina_core::resource::NoPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
            D,
        >,
    ) -> Applied {
        Applied::Complete {
            state: state.to_snapshot(),
            request: AcceptedRequest::from_update_permit_for_test(
                &carina_core::test_utils::prepared_write::update_permit(desired, from, changed),
            ),
        }
    }

    fn structural_legacy_secret(hash_hex: &str) -> serde_json::Value {
        serde_json::json!({
            carina_core::value::PERSISTED_SECRET_KEY:
                format!("argon2-legacy:73616c74:{hash_hex}"),
        })
    }

    fn seed_compatibility_record(mut state: StateFile, id: &ResourceId) -> StateFile {
        let mut row = state.find_resource_for_id(id).unwrap().clone();
        row.name_overrides.insert(
            "name".into(),
            NameOverride {
                temp_value: "stable-cbd".into(),
                original_value: Some("stable".into()),
            },
        );
        state.upsert_resource(row).unwrap();
        state
    }

    fn applied_name_state(id: &ResourceId, name: &str) -> State {
        State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String(name.to_string().into())),
            )]),
        )
        .with_identifier(format!("{name}-id"))
    }

    fn fresh_in_flight(
        id: &ResourceId,
        token: &str,
        identifier: Option<&str>,
        sent: carina_core::provider::Sent,
        attributes: &indexmap::IndexMap<String, Value>,
    ) -> carina_core::provider::InFlightCreate {
        let mut resource = Resource::from_id(id.clone());
        resource.attributes = attributes.clone();
        crate::fixture_in_flight_create_for_resource(resource, token, identifier, sent)
    }

    fn secret_string(value: &str) -> Value {
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String(value.to_string().into()),
            )),
        ))
    }

    fn identified_create(
        id: &ResourceId,
        attributes: HashMap<String, Value>,
        sent: carina_core::provider::Sent,
        desired: &indexmap::IndexMap<String, Value>,
    ) -> carina_core::provider::HostIdentifiedCreate {
        let mut resource = Resource::from_id(id.clone());
        resource.attributes = desired.clone();
        crate::fixture_identified_create(resource, attributes, sent)
    }

    #[test]
    fn outcome_unknown_apply_result_writes_tokenless_protected_row() {
        let resource = Resource::with_provider("mock", "test.Resource", "unknown", None);
        let id = resource.id.clone();
        let resolved_resource = resolved(resource);
        let unknown = crate::fixture_unknown_create_outcome(
            &id,
            carina_core::provider::ProviderError::api_error("guest trapped"),
        );

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: std::slice::from_ref(&resolved_resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id.clone(), Applied::CreateOutcomeUnknown(unknown))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("outcome-unknown writeback");

        let row = state.find_resource_for_id(&id).expect("protected row");
        assert!(matches!(
            row.current(),
            CurrentInstance::CreateOutcomeUnknown { .. }
        ));
        let encoded = serde_json::to_value(row).unwrap();
        assert!(encoded["current"].get("identifier").is_none());
        assert!(encoded["current"].get("token").is_none());
    }

    #[derive(Clone, Copy)]
    enum ReplacementAppliedKind {
        Complete,
        Observed,
        CreateInFlight,
        CreateEnded,
    }

    fn replacement_matrix_state(kind: ReplacementAppliedKind, delete_first: bool) -> StateFile {
        let resource =
            Resource::with_provider("aws", "route53.Record", "validation_records[0]", None)
                .with_test_binding("validation_records[0]")
                .with_attribute(
                    "name",
                    Value::Concrete(ConcreteValue::String("new.example.com".into())),
                );
        let id = resource.id.clone();
        let resolved_resource = resolved(resource.clone());

        let mut state = match kind {
            ReplacementAppliedKind::Complete
            | ReplacementAppliedKind::Observed
            | ReplacementAppliedKind::CreateInFlight => {
                let row = ResourceState::try_applied(
                    "route53.Record",
                    "validation_records[0]",
                    "aws",
                    "old-record-id",
                )
                .expect("fixture identifier is non-empty")
                .with_attribute("name", serde_json::json!("old.example.com"));
                let mut state = StateFile::new();
                state
                    .upsert_resource(row)
                    .expect("old current fixture must be valid");
                state
            }
            ReplacementAppliedKind::CreateEnded => build_state_after_apply(
                ApplyStateSave {
                    state_file: StateFile::new(),
                    sorted_resources: std::slice::from_ref(&resolved_resource),
                    cumulative: &carina_core::test_utils::execution_checkpoint({
                        let mut result = carina_core::executor::ExecutionResult::empty();
                        result.applied_states = HashMap::from([(
                            id.clone(),
                            Applied::CreateInFlight(fresh_in_flight(
                                &id,
                                "persisted-token",
                                Some("pending-id"),
                                carina_core::provider::Sent::AllRequestAttributes,
                                &resolved_resource.attributes,
                            )),
                        )]);
                        result
                    }),
                    plan: &Plan::new(),
                    schemas: &SchemaRegistry::new(),
                },
                None,
            )
            .expect("in-flight matrix fixture must be valid"),
        };

        state
            .upsert_deposed_generation(
                &id.provider,
                &id.resource_type,
                resolved_resource.identity(),
                id.provider_instance.clone(),
                DeposedInstance::from_persisted_json(
                    DeposedKey::new_unique(),
                    "older-deposed-id".to_string(),
                    None,
                    HashMap::from([("name".to_string(), serde_json::json!("older"))]),
                    Default::default(),
                ),
            )
            .expect("older deposed fixture must be valid");
        if matches!(kind, ReplacementAppliedKind::CreateEnded) && !delete_first {
            state
                .upsert_deposed_generation(
                    &id.provider,
                    &id.resource_type,
                    resolved_resource.identity(),
                    id.provider_instance.clone(),
                    DeposedInstance::from_persisted_json(
                        DeposedKey::new_unique(),
                        "old-record-id".to_string(),
                        None,
                        HashMap::from([("name".to_string(), serde_json::json!("old.example.com"))]),
                        Default::default(),
                    ),
                )
                .expect("CBD old generation fixture must be valid");
        }

        let managed_current = HashMap::from([(id.clone(), state.build_state_for_resource(&id))]);
        let applied = match kind {
            ReplacementAppliedKind::Complete => complete_create(
                State::<carina_core::resource::NoPlaceholder>::existing(
                    id.clone(),
                    HashMap::from([(
                        "name".to_string(),
                        Value::Concrete(ConcreteValue::String("complete.example.com".into())),
                    )]),
                )
                .with_identifier("complete-id"),
                &resolved_resource,
            ),
            ReplacementAppliedKind::Observed => Applied::Observed(
                identified_create(
                    &id,
                    HashMap::from([(
                        "name".to_string(),
                        Value::Concrete(ConcreteValue::String("observed.example.com".into())),
                    )]),
                    carina_core::provider::Sent::AllRequestAttributes,
                    &resolved_resource.attributes,
                )
                .into(),
            ),
            ReplacementAppliedKind::CreateInFlight => Applied::CreateInFlight(fresh_in_flight(
                &id,
                "new-token",
                Some("pending-id"),
                carina_core::provider::Sent::AllRequestAttributes,
                &resolved_resource.attributes,
            )),
            ReplacementAppliedKind::CreateEnded => Applied::CreateEnded,
        };
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));
        let successfully_deleted = if delete_first {
            HashSet::from([DeletedInstanceKey::current(id.clone(), "old-record-id")])
        } else {
            HashSet::new()
        };

        build_state_after_apply(
            ApplyStateSave {
                state_file: state,
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.runtime_synthesized_resources =
                        (std::slice::from_ref(&resolved_resource)).to_vec();
                    result.managed_current = managed_current.clone();
                    result.applied_states = HashMap::from([(id, applied)]);
                    result.successfully_deleted = successfully_deleted.clone();
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("replacement matrix writeback must succeed")
    }

    fn assert_applied_current(row: &ResourceState, expected_identifier: &str) {
        match row.current() {
            CurrentInstance::Applied {
                identifier,
                attributes,
                write_only_attributes,
                nested_write_only,
                partial_read,
            } => {
                assert_eq!(identifier.as_str(), expected_identifier);
                assert!(!attributes.is_empty());
                assert!(write_only_attributes.is_empty());
                assert!(nested_write_only.is_empty());
                assert!(partial_read.is_none());
            }
            CurrentInstance::None => panic!("expected an applied current instance, got none"),
            CurrentInstance::CreateInFlight { pending } => panic!(
                "expected applied current, got in-flight {:?} from {}",
                pending,
                pending.started_at().as_str()
            ),
            CurrentInstance::CreateOutcomeUnknown { unknown } => {
                panic!("expected applied current, got outcome unknown: {unknown:?}")
            }
            CurrentInstance::MissingIdentifier {
                attributes,
                write_only_attributes,
                nested_write_only,
                partial_read,
            } => panic!(
                "expected applied current, got identifierless state ({attributes:?}, {write_only_attributes:?}, {nested_write_only:?}, {partial_read:?})"
            ),
        }
    }

    fn assert_in_flight_current(row: &ResourceState) {
        match row.current() {
            CurrentInstance::CreateInFlight { pending } => {
                assert_eq!(pending.token().expose_for_provider_call(), "new-token");
                assert_eq!(
                    pending.identifier().map(AppliedIdentifier::as_str),
                    Some("pending-id")
                );
                assert!(!pending.started_at().as_str().is_empty());
            }
            CurrentInstance::None => panic!("expected an in-flight current instance, got none"),
            CurrentInstance::Applied {
                identifier,
                attributes,
                write_only_attributes,
                nested_write_only,
                partial_read,
            } => panic!(
                "expected in-flight current, got applied {} ({attributes:?}, {write_only_attributes:?}, {nested_write_only:?}, {partial_read:?})",
                identifier.as_str()
            ),
            CurrentInstance::CreateOutcomeUnknown { unknown } => {
                panic!("expected in-flight current, got outcome unknown: {unknown:?}")
            }
            CurrentInstance::MissingIdentifier {
                attributes,
                write_only_attributes,
                nested_write_only,
                partial_read,
            } => panic!(
                "expected in-flight current, got identifierless state ({attributes:?}, {write_only_attributes:?}, {nested_write_only:?}, {partial_read:?})"
            ),
        }
    }

    fn assert_no_current(row: &ResourceState) {
        match row.current() {
            CurrentInstance::None => {}
            CurrentInstance::Applied {
                identifier,
                attributes,
                write_only_attributes,
                nested_write_only,
                partial_read,
            } => panic!(
                "expected no current instance, got applied {} ({attributes:?}, {write_only_attributes:?}, {nested_write_only:?}, {partial_read:?})",
                identifier.as_str()
            ),
            CurrentInstance::CreateInFlight { pending } => panic!(
                "expected no current instance, got in-flight {:?} from {}",
                pending,
                pending.started_at().as_str()
            ),
            CurrentInstance::CreateOutcomeUnknown { unknown } => {
                panic!("expected no current instance, got outcome unknown: {unknown:?}")
            }
            CurrentInstance::MissingIdentifier {
                attributes,
                write_only_attributes,
                nested_write_only,
                partial_read,
            } => panic!(
                "expected no current instance, got identifierless state ({attributes:?}, {write_only_attributes:?}, {nested_write_only:?}, {partial_read:?})"
            ),
        }
    }

    fn assert_replacement_matrix_case(kind: ReplacementAppliedKind, delete_first: bool) {
        let state = replacement_matrix_state(kind, delete_first);
        let row = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("deposed sentinel keeps the replacement row");
        match kind {
            ReplacementAppliedKind::Complete => assert_applied_current(row, "complete-id"),
            ReplacementAppliedKind::Observed => assert_applied_current(row, "created-id"),
            ReplacementAppliedKind::CreateInFlight => assert_in_flight_current(row),
            ReplacementAppliedKind::CreateEnded => assert_no_current(row),
        }
        assert!(
            row.deposed
                .iter()
                .any(|instance| instance.identifier == "older-deposed-id"),
            "unrelated deposed generation must survive"
        );
        assert_eq!(
            row.deposed
                .iter()
                .any(|instance| instance.identifier == "old-record-id"),
            !delete_first,
            "the replaced old instance is deposed only when its delete did not succeed"
        );
    }

    #[test]
    fn create_before_destroy_writeback_matrix_is_lossless() {
        for kind in [
            ReplacementAppliedKind::Complete,
            ReplacementAppliedKind::Observed,
            ReplacementAppliedKind::CreateInFlight,
            ReplacementAppliedKind::CreateEnded,
        ] {
            assert_replacement_matrix_case(kind, false);
        }
    }

    #[test]
    fn delete_first_writeback_matrix_is_lossless() {
        for kind in [
            ReplacementAppliedKind::Complete,
            ReplacementAppliedKind::Observed,
            ReplacementAppliedKind::CreateInFlight,
            ReplacementAppliedKind::CreateEnded,
        ] {
            assert_replacement_matrix_case(kind, true);
        }
    }

    #[test]
    fn repended_cbd_replacement_does_not_reclassify_the_old_generation() {
        let initial = replacement_matrix_state(ReplacementAppliedKind::CreateInFlight, false);
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let desired =
            Resource::with_provider("aws", "route53.Record", "validation_records[0]", None)
                .with_test_binding("validation_records[0]")
                .with_attribute(
                    "name",
                    Value::Concrete(ConcreteValue::String("changed.example.com".into())),
                );
        let resolved_desired = resolved(desired);
        let before = initial
            .find_resource_for_id(&id)
            .expect("initial replacement row")
            .clone();
        let Current::CreateInFlight(pending) = initial.build_state_for_resource(&id) else {
            panic!("matrix fixture must load an in-flight current instance");
        };
        let repended = crate::fixture_repend_in_flight_create(
            pending,
            "repended-token",
            &resolved_desired.attributes,
        );
        let managed_current = HashMap::from([(id.clone(), initial.build_state_for_resource(&id))]);
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: initial,
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.runtime_synthesized_resources =
                        (std::slice::from_ref(&resolved_desired)).to_vec();
                    result.managed_current = managed_current.clone();
                    result.applied_states =
                        HashMap::from([(id.clone(), Applied::CreateInFlight(repended))]);
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("re-pended replacement writeback");

        let after = saved
            .find_resource_for_id(&id)
            .expect("re-pended replacement row");
        assert_eq!(
            serde_json::to_value(&after.deposed).expect("deposed state serializes"),
            serde_json::to_value(&before.deposed).expect("deposed state serializes"),
            "re-pending must not regenerate or replace the old generation"
        );
        let CurrentInstance::CreateInFlight { pending } = after.current() else {
            panic!("re-pended replacement must remain in flight");
        };
        assert_eq!(pending.token().expose_for_provider_call(), "repended-token");
        let CurrentInstance::CreateInFlight {
            pending: before_pending,
        } = before.current()
        else {
            panic!("initial replacement must be in flight");
        };
        assert_eq!(pending.identifier(), before_pending.identifier());
        let SentRecord::Persisted(envelope) = pending.sent() else {
            panic!("written continuation must carry persisted values");
        };
        let SentRecord::Persisted(before_envelope) = before_pending.sent() else {
            panic!("loaded continuation must carry persisted values");
        };
        assert_eq!(envelope.write_only(), before_envelope.write_only());
        assert_eq!(envelope.secrets(), before_envelope.secrets());
        assert_eq!(pending.started_at(), before_pending.started_at());
    }

    fn plan_after_writeback(
        resource: &Resource,
        state: &StateFile,
        schemas: &SchemaRegistry,
    ) -> Plan {
        let current = HashMap::from([(
            resource.id.clone(),
            state.build_state_for_resource(&resource.id),
        )]);
        let plan_input = carina_core::resource::into_plan_input_current_map::<
            carina_core::resource::ModuleSource,
            carina_core::resource::UnexpandedDependencyFields,
        >(current, schemas, &[]);
        let saved_attrs = state.build_saved_attrs().lift(schemas);
        create_plan(
            std::slice::from_ref(&resolved(resource.clone())),
            &[],
            &ProviderRouter::new(),
            carina_core::differ::PlanPriorStates::new(
                &plan_input,
                &carina_core::differ::Orphans::new(),
            ),
            &state.build_directives(),
            schemas,
            &saved_attrs,
            &state.build_explicit(),
            &[],
        )
        .expect("post-writeback plan should build")
    }

    fn write_only_password_schema() -> SchemaRegistry {
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (PatternResourceSchema::new("test.resource")
                .attribute(
                    PatternAttributeSchema::optional("comment", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "replacement_key",
                        PatternAttributeType::string(),
                    )
                    .create_only()
                    .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("password", PatternAttributeType::string())
                        .write_only()
                        .build(),
                ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        schemas
    }

    fn state_after_accepted_create(
        resource: &Resource,
        provider_attributes: HashMap<String, Value>,
        schemas: &SchemaRegistry,
    ) -> StateFile {
        let id = resource.id.clone();
        build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: std::slice::from_ref(&resolved(resource.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = HashMap::from([(
                        id.clone(),
                        complete_create(
                            State::<carina_core::resource::NoPlaceholder>::existing(
                                id,
                                provider_attributes,
                            )
                            .with_identifier("provider-id"),
                            resource,
                        ),
                    )]);
                    result
                }),
                plan: &Plan::new(),
                schemas,
            },
            None,
        )
        .expect("accepted create fixture should write state")
    }

    fn state_with_write_only_password(id: &ResourceId, password: &str) -> StateFile {
        let row = ResourceState::try_applied(
            id.resource_type.clone(),
            id.identity().expect("fixture identity is resolved").clone(),
            id.provider.clone(),
            "provider-id",
        )
        .expect("fixture identifier is non-empty")
        .with_attribute("password", serde_json::json!(password));
        let row =
            crate::fixture_resource_state_metadata(row, Some(vec!["password".to_string()]), None);
        let mut state = StateFile::new();
        state
            .upsert_resource(row)
            .expect("write-only fixture row is valid");
        state
    }

    fn assert_stored_password(state: &StateFile, id: &ResourceId, expected: Option<&str>) {
        let attributes = state
            .find_resource_for_id(id)
            .and_then(ResourceState::persisted_attributes)
            .expect("fixture row has applied attributes");
        carina_core::assert_differ_eq!(
            attributes.get("password"),
            expected.map(|value| Value::Concrete(ConcreteValue::String(value.into())))
        );
    }

    #[test]
    fn failed_update_carries_previous_write_only_value_and_next_plan_retries_it() {
        let desired = Resource::with_provider("mock", "test.resource", "failed-update", None)
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("new".into())),
            );
        let id = desired.id.clone();
        let existing = state_with_write_only_password(&id, "old");
        let refreshed =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("provider-id");
        let schemas = write_only_password_schema();

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current =
                        HashMap::from([(id.clone(), Current::from_state(refreshed))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("failed-update refresh should write state");

        assert_stored_password(&saved, &id, Some("old"));
        let next_plan = plan_after_writeback(&desired, &saved, &schemas);
        assert!(next_plan.effects().iter().any(|effect| matches!(
            effect,
            Effect::Update {
                changed_attributes,
                ..
            } if changed_attributes.iter().any(|key| key == "password")
        )));
    }

    #[test]
    fn failed_update_carries_live_pending_removal_and_next_plan_retries_attribute() {
        let name = Value::Concrete(ConcreteValue::String("x".into()));
        let tags = Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
            "environment".to_string(),
            Value::Concrete(ConcreteValue::String("production".into())),
        )])));
        let applied = Resource::with_provider("mock", "ec2.InternetGateway", "igw", None)
            .with_attribute("name", name.clone())
            .with_attribute("tags", tags.clone());
        let desired = Resource::with_provider("mock", "ec2.InternetGateway", "igw", None)
            .with_attribute("name", name.clone());
        let id = desired.id.clone();
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (PatternResourceSchema::new("ec2.InternetGateway")
                .attribute(
                    PatternAttributeSchema::optional("name", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "tags",
                        PatternAttributeType::map(PatternAttributeType::string()),
                    )
                    .build(),
                ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let existing = state_after_accepted_create(
            &applied,
            HashMap::from([("name".to_string(), name), ("tags".to_string(), tags)]),
            &schemas,
        );
        let failed_plan = plan_after_writeback(&desired, &existing, &schemas);
        assert!(
            failed_plan.effects().iter().any(|effect| matches!(
                effect,
                Effect::Update {
                    changed_attributes,
                    ..
                } if changed_attributes.iter().any(|key| key == "tags")
            )),
            "removing authored tags must initially plan an update: {failed_plan:#?}"
        );
        let managed_current = HashMap::from([(id.clone(), existing.build_state_for_resource(&id))]);

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current = managed_current.clone();
                    result
                }),
                plan: &failed_plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("failed update should write refreshed current state");

        let row = saved.find_resource_for_id(&id).expect("saved IGW row");
        assert_eq!(
            row.stored_explicit_for_test().authored_for_assertion(),
            ExplicitFields::Struct {
                children: HashMap::from([("name".to_string(), ExplicitFields::Leaf)]),
            },
            "an unapplied update must rebuild explicit from current desired fields"
        );
        assert_eq!(
            serde_json::to_value(row.stored_explicit_for_test().pending_for_assertion()).unwrap(),
            serde_json::json!([["tags"]]),
            "the still-live tags removal must be recorded separately"
        );
        let retry_plan = plan_after_writeback(&desired, &saved, &schemas);
        assert!(
            retry_plan.effects().iter().any(|effect| matches!(
                effect,
                Effect::Update {
                    changed_attributes,
                    ..
                } if changed_attributes.iter().any(|key| key == "tags")
            )),
            "the next plan must retry the unapplied tags removal: {retry_plan:#?}"
        );
    }

    #[test]
    fn failed_update_nested_struct_pending_removal_survives_writeback() {
        let settings = |description: Option<&str>| {
            let mut fields = indexmap::IndexMap::from([(
                "enabled".to_string(),
                Value::Concrete(ConcreteValue::Bool(true)),
            )]);
            if let Some(description) = description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String(description.to_string().into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let applied_settings = settings(Some("web"));
        let applied = Resource::with_provider("mock", "test.Resource", "main", None)
            .with_attribute("settings", applied_settings.clone());
        let desired = Resource::with_provider("mock", "test.Resource", "main", None)
            .with_attribute("settings", settings(None));
        let id = desired.id.clone();
        let schemas = SchemaRegistry::new();
        let existing = state_after_accepted_create(
            &applied,
            HashMap::from([("settings".to_string(), applied_settings)]),
            &schemas,
        );
        let failed_plan = plan_after_writeback(&desired, &existing, &schemas);
        assert!(
            failed_plan.effects().iter().any(|effect| matches!(
                effect,
                Effect::Update {
                    changed_attributes,
                    ..
                } if changed_attributes.iter().any(|key| key == "settings")
            )),
            "an Applied row must initially plan the nested struct removal: {failed_plan:#?}"
        );
        let managed_current = HashMap::from([(id.clone(), existing.build_state_for_resource(&id))]);

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current = managed_current.clone();
                    result
                }),
                plan: &failed_plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("failed update should carry the refreshed current state");

        let row = saved
            .find_resource_for_id(&id)
            .expect("carried row must exist");
        assert_eq!(
            row.stored_explicit_for_test().authored_for_assertion(),
            ExplicitFields::Struct {
                children: HashMap::from([(
                    "settings".to_string(),
                    ExplicitFields::Struct {
                        children: HashMap::from([("enabled".to_string(), ExplicitFields::Leaf)]),
                    },
                )]),
            },
            "explicit must omit the removed description child"
        );
        assert_eq!(
            serde_json::to_value(row.stored_explicit_for_test().pending_for_assertion()).unwrap(),
            serde_json::json!([["settings", "description"]]),
            "the still-live struct child must be recorded as its exact pending path"
        );
        let retry_plan = plan_after_writeback(&desired, &saved, &schemas);
        assert!(
            retry_plan.effects().iter().any(|effect| matches!(
                effect,
                Effect::Update {
                    changed_attributes,
                    ..
                } if changed_attributes.iter().any(|key| key == "settings")
            )),
            "the carried row must retain the pending nested struct removal; explicit={:#?}, plan={retry_plan:#?}",
            row.stored_explicit_for_test().authored_for_assertion(),
        );
    }

    #[test]
    fn failed_update_list_element_nested_pending_removal_survives_writeback() {
        let rule = |port, description: Option<&str>| {
            let mut fields = indexmap::IndexMap::from([(
                "port".to_string(),
                Value::Concrete(ConcreteValue::Int(port)),
            )]);
            if let Some(description) = description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String(description.to_string().into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let applied_rules = Value::Concrete(ConcreteValue::List(vec![
            rule(80, Some("web")),
            rule(443, None),
        ]));
        let desired_rules =
            Value::Concrete(ConcreteValue::List(vec![rule(80, None), rule(443, None)]));
        let applied = Resource::with_provider("mock", "test.Resource", "main", None)
            .with_attribute("rules", applied_rules.clone());
        let desired = Resource::with_provider("mock", "test.Resource", "main", None)
            .with_attribute("rules", desired_rules);
        let id = desired.id.clone();
        let schemas = SchemaRegistry::new();
        let existing = state_after_accepted_create(
            &applied,
            HashMap::from([("rules".to_string(), applied_rules)]),
            &schemas,
        );
        let failed_plan = plan_after_writeback(&desired, &existing, &schemas);
        assert!(
            failed_plan.effects().iter().any(|effect| matches!(
                effect,
                Effect::Update {
                    changed_attributes,
                    ..
                } if changed_attributes.iter().any(|key| key == "rules")
            )),
            "an Applied row must initially plan the list-element removal: {failed_plan:#?}"
        );
        let managed_current = HashMap::from([(id.clone(), existing.build_state_for_resource(&id))]);

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current = managed_current.clone();
                    result
                }),
                plan: &failed_plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("failed update should carry the refreshed current state");

        let row = saved
            .find_resource_for_id(&id)
            .expect("carried row must exist");
        let retry_plan = plan_after_writeback(&desired, &saved, &schemas);
        assert!(
            retry_plan.effects().iter().any(|effect| matches!(
                effect,
                Effect::Update {
                    changed_attributes,
                    ..
                } if changed_attributes.iter().any(|key| key == "rules")
            )),
            "the carried row must retain the pending list-element removal; explicit={:#?}, plan={retry_plan:#?}",
            row.stored_explicit_for_test().authored_for_assertion(),
        );
    }

    #[test]
    fn replacement_create_does_not_carry_removed_write_only_value() {
        let schemas = write_only_password_schema();
        let old = Resource::with_provider("mock", "test.resource", "replace", None)
            .with_attribute(
                "replacement_key",
                Value::Concrete(ConcreteValue::String("old-key".into())),
            )
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("old-password".into())),
            );
        let id = old.id.clone();
        let existing = state_after_accepted_create(
            &old,
            HashMap::from([(
                "replacement_key".to_string(),
                Value::Concrete(ConcreteValue::String("old-key".into())),
            )]),
            &schemas,
        );
        let desired = Resource::with_provider("mock", "test.resource", "replace", None)
            .with_attribute(
                "replacement_key",
                Value::Concrete(ConcreteValue::String("new-key".into())),
            );
        let plan = plan_after_writeback(&desired, &existing, &schemas);
        assert!(
            plan.effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Create(resource) if resource.id == id)),
            "create-only change must plan a replacement create: {plan:#?}"
        );
        let managed_current = HashMap::from([(id.clone(), existing.build_state_for_resource(&id))]);
        let applied = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "replacement_key".to_string(),
                Value::Concrete(ConcreteValue::String("new-key".into())),
            )]),
        )
        .with_identifier("replacement-id");

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current = managed_current.clone();
                    result.applied_states =
                        HashMap::from([(id.clone(), complete_create(applied, &desired))]);
                    result
                }),
                plan: &plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("replacement create should write state");

        assert_stored_password(&saved, &id, None);
    }

    #[test]
    fn carry_previous_recovers_legacy_unmarked_write_only_value() {
        let desired = Resource::with_provider("mock", "test.resource", "legacy-echo", None)
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("new".into())),
            );
        let id = desired.id.clone();
        let legacy_row = ResourceState::try_applied(
            id.resource_type.clone(),
            id.identity().expect("fixture identity is resolved").clone(),
            id.provider.clone(),
            "provider-id",
        )
        .expect("fixture identifier is non-empty")
        .with_attribute("password", serde_json::json!("old"));
        assert!(legacy_row.write_only_attributes().is_empty());
        let mut existing = StateFile::new();
        existing
            .upsert_resource(legacy_row)
            .expect("legacy provider-echo row is valid");
        let refreshed =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("provider-id");
        let schemas = write_only_password_schema();

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current =
                        HashMap::from([(id.clone(), Current::from_state(refreshed))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("legacy provider-echo value should carry through refresh writeback");

        assert_stored_password(&saved, &id, Some("old"));
        assert_eq!(
            saved
                .find_resource_for_id(&id)
                .expect("saved row exists")
                .write_only_attributes(),
            ["password"]
        );
        let next_plan = plan_after_writeback(&desired, &saved, &schemas);
        assert!(next_plan.effects().iter().any(|effect| matches!(
            effect,
            Effect::Update {
                changed_attributes,
                ..
            } if changed_attributes.iter().any(|key| key == "password")
        )));
    }

    #[test]
    fn successful_update_without_write_only_key_carries_previous_value() {
        let desired = Resource::with_provider("mock", "test.resource", "partial-request", None)
            .with_attribute(
                "comment",
                Value::Concrete(ConcreteValue::String("changed".into())),
            )
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("new".into())),
            );
        let id = desired.id.clone();
        let existing = state_with_write_only_password(&id, "old");
        let applied = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([
                (
                    "comment".to_string(),
                    Value::Concrete(ConcreteValue::String("changed".into())),
                ),
                (
                    "password".to_string(),
                    Value::Concrete(ConcreteValue::String("provider-value".into())),
                ),
            ]),
        )
        .with_identifier("provider-id");
        let schemas = write_only_password_schema();

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = HashMap::from([(
                        id.clone(),
                        complete_update(
                            carina_core::resource::SnapshotState::existing(
                                desired.id.clone(),
                                std::collections::BTreeMap::new(),
                            ),
                            applied,
                            &["comment"],
                            &desired,
                        ),
                    )]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("successful update should write state");

        assert_stored_password(&saved, &id, Some("old"));
    }

    #[test]
    fn successful_update_with_write_only_key_records_desired_value() {
        let desired = Resource::with_provider("mock", "test.resource", "sent-password", None)
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("new".into())),
            );
        let id = desired.id.clone();
        let existing = state_with_write_only_password(&id, "old");
        let applied =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("provider-id");
        let schemas = write_only_password_schema();

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = HashMap::from([(
                        id.clone(),
                        complete_update(
                            carina_core::resource::SnapshotState::existing(
                                desired.id.clone(),
                                std::collections::BTreeMap::new(),
                            ),
                            applied,
                            &["password"],
                            &desired,
                        ),
                    )]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("successful update should write state");

        assert_stored_password(&saved, &id, Some("new"));
    }

    #[test]
    fn carried_write_only_plaintext_is_hashed_when_desired_wraps_it_in_secret() {
        let desired = Resource::with_provider("mock", "test.resource", "secret-promotion", None)
            .with_attribute("password", secret_string("old"));
        let id = desired.id.clone();
        let existing = state_with_write_only_password(&id, "old");
        let schemas = write_only_password_schema();

        let next_plan = plan_after_writeback(&desired, &existing, &schemas);
        assert_eq!(next_plan.mutation_count(), 0);

        let refreshed =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("provider-id");
        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired)),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current =
                        HashMap::from([(id.clone(), Current::from_state(refreshed))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("secret promotion should protect the carried value during writeback");

        let stored = saved
            .find_resource_for_id(&id)
            .and_then(ResourceState::persisted_attributes)
            .and_then(|attributes| attributes.get("password"))
            .expect("carried write-only secret must be stored as a hash");
        assert!(
            stored
                .verify_secret(&Value::Concrete(ConcreteValue::String("old".into())))
                .expect("fixture secret material serializes")
        );
    }

    #[test]
    fn successful_update_that_removed_write_only_key_drops_previous_value() {
        let desired = Resource::with_provider("mock", "test.resource", "removed-password", None);
        let id = desired.id.clone();
        let existing = state_with_write_only_password(&id, "old");
        let applied = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "password".to_string(),
                Value::Concrete(ConcreteValue::String("stale-provider-value".into())),
            )]),
        )
        .with_identifier("provider-id");
        let schemas = write_only_password_schema();

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = HashMap::from([(
                        id.clone(),
                        complete_update(applied.to_snapshot(), applied, &["password"], &desired),
                    )]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("successful removal should write state");

        assert_stored_password(&saved, &id, None);
    }

    #[test]
    fn removed_write_only_key_is_sent_dropped_and_converges() {
        let schemas = write_only_password_schema();
        let before = Resource::with_provider("mock", "test.resource", "remove-converges", None)
            .with_attribute(
                "comment",
                Value::Concrete(ConcreteValue::String("before".into())),
            )
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("old-password".into())),
            );
        let id = before.id.clone();
        let existing = state_after_accepted_create(
            &before,
            HashMap::from([(
                "comment".to_string(),
                Value::Concrete(ConcreteValue::String("before".into())),
            )]),
            &schemas,
        );
        let desired = Resource::with_provider("mock", "test.resource", "remove-converges", None)
            .with_attribute(
                "comment",
                Value::Concrete(ConcreteValue::String("after".into())),
            );
        let plan = plan_after_writeback(&desired, &existing, &schemas);
        let changed_attributes = plan
            .effects()
            .iter()
            .find_map(|effect| match effect {
                Effect::Update {
                    changed_attributes, ..
                } => Some(changed_attributes),
                _ => None,
            })
            .expect("removing a write-only key with another change should plan an update");
        assert!(changed_attributes.iter().any(|key| key == "comment"));
        assert!(
            changed_attributes.iter().any(|key| key == "password"),
            "the differ must include the removed write-only key: {changed_attributes:?}"
        );
        let managed_current = HashMap::from([(id.clone(), existing.build_state_for_resource(&id))]);
        let applied = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "comment".to_string(),
                Value::Concrete(ConcreteValue::String("after".into())),
            )]),
        )
        .with_identifier("provider-id");

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: existing,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current = managed_current.clone();
                    result.applied_states = HashMap::from([(
                        id.clone(),
                        complete_update(
                            State::existing(before.id.clone(), before.resolved_attributes())
                                .to_snapshot(),
                            applied,
                            &["comment", "password"],
                            &desired,
                        ),
                    )]);
                    result
                }),
                plan: &plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("accepted update removal should write state");

        assert_stored_password(&saved, &id, None);
        assert!(
            !saved
                .find_resource_for_id(&id)
                .expect("saved row exists")
                .write_only_attributes()
                .iter()
                .any(|key| key == "password")
        );
        let next_plan = plan_after_writeback(&desired, &saved, &schemas);
        assert_eq!(next_plan.mutation_count(), 0, "{next_plan:#?}");
    }

    #[test]
    fn import_records_no_write_only_value_and_next_plan_sends_updatable_key() {
        let desired = Resource::with_provider("mock", "test.resource", "imported", None)
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("import-baseline".into())),
            );
        let id = desired.id.clone();
        let imported =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("provider-id");
        let schemas = write_only_password_schema();

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id.clone(), Applied::Imported(imported.to_snapshot()))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("import should write state");

        assert_stored_password(&saved, &id, None);
        let ExplicitFields::Struct { children } = &saved
            .find_resource_for_id(&id)
            .expect("imported row exists")
            .stored_explicit_for_test()
            .authored_for_assertion()
        else {
            panic!("import must establish a desired authoring record");
        };
        assert!(
            children.contains_key("password"),
            "authoring provenance must be independent of CarryPrevious write-only provenance"
        );
        let next_plan = plan_after_writeback(&desired, &saved, &schemas);
        assert!(next_plan.effects().iter().any(|effect| matches!(
            effect,
            Effect::Update {
                changed_attributes,
                ..
            } if changed_attributes.iter().any(|key| key == "password")
        )));
    }

    #[test]
    fn import_create_only_write_only_key_is_skipped_by_1232_guard() {
        let desired =
            Resource::with_provider("mock", "test.resource", "imported-create-only", None)
                .with_attribute(
                    "password",
                    Value::Concrete(ConcreteValue::String("cannot-update".into())),
                );
        let id = desired.id.clone();
        let imported =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("provider-id");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (PatternResourceSchema::new("test.resource").attribute(
                PatternAttributeSchema::optional("password", PatternAttributeType::string())
                    .write_only()
                    .create_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id.clone(), Applied::Imported(imported.to_snapshot()))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("import should write state");

        assert_stored_password(&saved, &id, None);
        assert_eq!(
            plan_after_writeback(&desired, &saved, &schemas).mutation_count(),
            0
        );
    }

    fn write_observed_fixture(
        resource: &Resource,
        observed_attributes: HashMap<String, Value>,
        sent: carina_core::provider::Sent,
        schemas: &SchemaRegistry,
    ) -> StateFile {
        let id = resource.id.clone();
        let identified = identified_create(&id, observed_attributes, sent, &resource.attributes);
        build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: std::slice::from_ref(&resolved(resource.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id, Applied::Observed(identified.into()))]);
                    result
                }),
                plan: &Plan::new(),
                schemas,
            },
            None,
        )
        .expect("observed create writeback")
    }

    fn assert_secret_matches(value: carina_core::resource::SnapshotValue, plaintext: &str) {
        assert!(
            value.secret_hash().is_some(),
            "expected a redacted secret hash"
        );
        let material: Value = Value::Concrete(ConcreteValue::String(plaintext.into()));
        assert!(
            value
                .verify_secret(&material)
                .expect("fixture secret material serializes"),
            "secret hash did not match the fixture value"
        );
    }

    #[test]
    fn observed_attributes_are_recorded_and_secret_marked_values_are_masked() {
        let resource = Resource::with_provider("mock", "test.resource", "observed", None)
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("desired-name".into())),
            )
            .with_attribute("credential", secret_string("desired-secret"));
        let state = write_observed_fixture(
            &resource,
            HashMap::from([
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("cloud-name".into())),
                ),
                (
                    "credential".to_string(),
                    Value::Concrete(ConcreteValue::String("cloud-secret".into())),
                ),
            ]),
            carina_core::provider::Sent::AllRequestAttributes,
            &SchemaRegistry::new(),
        );
        let attributes = state
            .find_resource_for_id(&resource.id)
            .and_then(ResourceState::persisted_attributes)
            .expect("observed row has applied attributes");

        carina_core::assert_differ_eq!(
            attributes.get("name"),
            Some(Value::Concrete(ConcreteValue::String("cloud-name".into())))
        );
        assert_secret_matches(
            attributes
                .get("credential")
                .expect("observed secret is recorded"),
            "cloud-secret",
        );
    }

    #[test]
    fn observation_records_only_sent_unobserved_write_only_and_secret_values() {
        let resource = Resource::with_provider("mock", "test.resource", "sent", None)
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("desired-name".into())),
            )
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("sent-password".into())),
            )
            .with_attribute("api_key", secret_string("sent-api-key"))
            .with_attribute("unsent_secret", secret_string("not-sent"));
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (PatternResourceSchema::new("test.resource")
                .attribute(
                    PatternAttributeSchema::optional("name", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("password", PatternAttributeType::string())
                        .write_only()
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("api_key", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "unsent_secret",
                        PatternAttributeType::string(),
                    )
                    .build(),
                ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let state = write_observed_fixture(
            &resource,
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("cloud-name".into())),
            )]),
            carina_core::provider::Sent::only(["password", "api_key"]),
            &schemas,
        );
        let row = state
            .find_resource_for_id(&resource.id)
            .expect("observed row exists");
        let attributes = row
            .persisted_attributes()
            .expect("observed row has attributes");

        carina_core::assert_differ_eq!(
            attributes.get("password"),
            Some(Value::Concrete(ConcreteValue::String(
                "sent-password".into()
            )))
        );
        assert_secret_matches(
            attributes.get("api_key").expect("sent secret is recorded"),
            "sent-api-key",
        );
        assert!(!attributes.contains_key("unsent_secret"));
        assert_eq!(row.write_only_attributes(), ["password"]);
    }

    #[test]
    fn failed_follow_up_secret_is_absent_and_next_plan_sends_it() {
        let resource = Resource::with_provider("mock", "test.resource", "follow-up", None)
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("created".into())),
            )
            .with_attribute("tag_secret", secret_string("desired-tag"));
        let state = write_observed_fixture(
            &resource,
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("created".into())),
            )]),
            carina_core::provider::Sent::only(["name"]),
            &SchemaRegistry::new(),
        );
        let attributes = state
            .find_resource_for_id(&resource.id)
            .and_then(ResourceState::persisted_attributes)
            .expect("observed row has attributes");
        assert!(!attributes.contains_key("tag_secret"));

        let plan = plan_after_writeback(&resource, &state, &SchemaRegistry::new());
        assert!(plan.effects().iter().any(|effect| matches!(
            effect,
            Effect::Update {
                changed_attributes,
                ..
            } if changed_attributes.iter().any(|key| key == "tag_secret")
        )));
    }

    #[test]
    fn readable_secret_records_observed_hash_and_next_plan_sends_desired() {
        let resource = Resource::with_provider("mock", "test.resource", "readable-secret", None)
            .with_attribute("credential", secret_string("desired-secret"));
        let state = write_observed_fixture(
            &resource,
            HashMap::from([(
                "credential".to_string(),
                Value::Concrete(ConcreteValue::String("cloud-secret".into())),
            )]),
            carina_core::provider::Sent::AllRequestAttributes,
            &SchemaRegistry::new(),
        );
        let attributes = state
            .find_resource_for_id(&resource.id)
            .and_then(ResourceState::persisted_attributes)
            .expect("observed row has attributes");
        assert_secret_matches(
            attributes
                .get("credential")
                .expect("observed readable secret is recorded"),
            "cloud-secret",
        );

        let plan = plan_after_writeback(&resource, &state, &SchemaRegistry::new());
        assert!(plan.effects().iter().any(|effect| matches!(
            effect,
            Effect::Update {
                changed_attributes,
                ..
            } if changed_attributes.iter().any(|key| key == "credential")
        )));
    }

    #[test]
    fn sent_create_only_write_only_attribute_causes_no_replacement() {
        let resource = Resource::with_provider("mock", "test.resource", "write-only", None)
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("sent-password".into())),
            );
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (PatternResourceSchema::new("test.resource").attribute(
                PatternAttributeSchema::optional("password", PatternAttributeType::string())
                    .write_only()
                    .create_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let state = write_observed_fixture(
            &resource,
            HashMap::new(),
            carina_core::provider::Sent::only(["password"]),
            &schemas,
        );
        let row = state
            .find_resource_for_id(&resource.id)
            .expect("observed row exists");
        assert_eq!(row.write_only_attributes(), ["password"]);

        let plan = plan_after_writeback(&resource, &state, &schemas);
        assert_eq!(
            plan.mutation_count(),
            0,
            "sent create-only value must converge"
        );
    }

    #[test]
    fn missing_applied_entry_keeps_current_in_flight_row_byte_for_byte() {
        let resource = Resource::with_provider("mock", "test.resource", "pending", None)
            .with_test_binding("pending")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("stable".into())),
            );
        let id = resource.id.clone();
        let resolved_resource = resolved(resource.clone());
        let pending = fresh_in_flight(
            &id,
            "first-token",
            Some("issued-id"),
            carina_core::provider::Sent::AllRequestAttributes,
            &resolved_resource.attributes,
        );
        let initial = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: std::slice::from_ref(&resolved_resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id.clone(), Applied::CreateInFlight(pending))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("initial in-flight writeback");
        let initial = seed_compatibility_record(initial, &id);
        let before = serde_json::to_value(
            initial
                .find_resource_for_id(&id)
                .expect("initial in-flight row exists"),
        )
        .expect("row serializes");
        let managed_current = HashMap::from([(id.clone(), initial.build_state_for_resource(&id))]);

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: initial,
                sorted_resources: std::slice::from_ref(&resolved_resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current = managed_current.clone();
                    result
                }),
                plan: &Plan::new(),
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("skipped resume writeback");
        let after = serde_json::to_value(
            saved
                .find_resource_for_id(&id)
                .expect("skipped resume keeps the row"),
        )
        .expect("row serializes");

        assert_eq!(after, before);
    }

    #[test]
    fn moved_in_flight_without_applied_entry_is_written_at_destination() {
        let source =
            ResourceId::with_provider_identity("mock", "test.resource", "old_address", None);
        let destination =
            ResourceId::with_provider_identity("mock", "test.resource", "new_address", None);
        let source_resource = resolved(
            Resource::from_id(source.clone())
                .with_test_binding("old_address")
                .with_attribute(
                    "name",
                    Value::Concrete(ConcreteValue::String("stable".into())),
                ),
        );
        let pending = fresh_in_flight(
            &source,
            "original-token",
            Some("issued-id"),
            carina_core::provider::Sent::AllRequestAttributes,
            &source_resource.attributes,
        );
        let initial = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: std::slice::from_ref(&source_resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(source.clone(), Applied::CreateInFlight(pending))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("initial source writeback");
        let before = serde_json::to_value(
            initial
                .find_resource_for_id(&source)
                .expect("source continuation exists"),
        )
        .expect("source row serializes");
        let move_effect = Effect::Move(carina_core::effect::MoveEdge::for_test(
            ResolvedResourceId::new(source.clone()),
            ResolvedResourceId::new(destination.clone()),
            None,
        ));
        let authority = move_effect
            .move_authority()
            .expect("the fixture effect is a move");
        let moved_current = carina_core::differ::rebind_current_for_move(
            initial.build_state_for_resource(&source),
            &authority,
        )
        .expect("fixture move source route matches");
        let Current::CreateInFlight(rebound) = moved_current else {
            panic!("source continuation must stay in flight while moving")
        };
        let destination_resource = resolved(
            Resource::from_id(destination.clone())
                .with_test_binding("new_address")
                .with_attribute(
                    "name",
                    Value::Concrete(ConcreteValue::String("stable".into())),
                ),
        );
        let mut plan = Plan::new();
        plan.add(move_effect);

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: initial,
                sorted_resources: std::slice::from_ref(&destination_resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current =
                        HashMap::from([(destination.clone(), Current::CreateInFlight(rebound))]);
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("skipped moved resume writeback");

        assert!(
            saved.find_resource_for_id(&source).is_none(),
            "move cleanup must remove only the source address"
        );
        let after = serde_json::to_value(
            saved
                .find_resource_for_id(&destination)
                .expect("unchanged continuation must land at the destination"),
        )
        .expect("destination row serializes");
        let mut expected = before;
        expected["identity"] = serde_json::Value::String("new_address".to_string());
        assert_eq!(after, expected);
    }

    #[test]
    fn checkpoint_after_moved_update_contains_only_the_destination() {
        let source = ResourceId::with_provider_identity("mock", "test.resource", "a", None);
        let destination = ResourceId::with_provider_identity("mock", "test.resource", "b", None);
        let destination_resource = resolved(Resource::from_id(destination.clone()).with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("after".into())),
        ));
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (PatternResourceSchema::new("test.resource").attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string()).build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let mut initial = StateFile::new();
        initial
            .upsert_resource(
                ResourceState::try_applied("test.resource", "a", "mock", "stable-id")
                    .expect("fixture identifier is non-empty")
                    .with_attribute("name", serde_json::json!("before")),
            )
            .expect("fixture row is valid");
        let applied = State::<carina_core::resource::NoPlaceholder>::existing(
            destination.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("after".into())),
            )]),
        )
        .with_identifier("stable-id");
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            identifier: crate::fixture_applied_identifier("stable-id"),
            from: Box::new(
                (State::<carina_core::resource::NoPlaceholder>::existing(
                    source.clone(),
                    HashMap::new(),
                )
                .with_identifier("stable-id"))
                .to_snapshot(),
            ),
            to: destination_resource.clone(),
            changed_attributes: vec!["name".to_string()],
        });
        plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
            ResolvedResourceId::new(source.clone()),
            ResolvedResourceId::new(destination.clone()),
            None,
        )));

        // Crash-shaped checkpoint: the provider Update on `b` has completed,
        // but the old post-executor state-only phase has not run yet.
        let checkpoint = build_state_after_apply(
            ApplyStateSave {
                state_file: initial,
                sorted_resources: std::slice::from_ref(&destination_resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = HashMap::from([(
                        destination.clone(),
                        complete_update(
                            carina_core::resource::SnapshotState::existing(
                                destination_resource.id.clone(),
                                std::collections::BTreeMap::new(),
                            ),
                            applied,
                            &["name"],
                            &destination_resource,
                        ),
                    )]);
                    result
                }),
                plan: &plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("checkpoint writeback should succeed");

        assert!(
            checkpoint.find_resource_for_id(&source).is_none(),
            "a durable provider result must not leave the moved-from row behind"
        );
        assert_eq!(
            checkpoint
                .find_resource_for_id(&destination)
                .and_then(|row| row.identifier())
                .map(|identifier| identifier.as_str()),
            Some("stable-id")
        );
    }

    #[test]
    fn repend_keeps_envelope_values_started_at_and_name_overrides() {
        let resource = Resource::with_provider("mock", "test.resource", "pending", None)
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("stable".into())),
            )
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("first-password".into())),
            )
            .with_attribute("api_key", secret_string("first-api-key"));
        let id = resource.id.clone();
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (PatternResourceSchema::new("test.resource")
                .attribute(
                    PatternAttributeSchema::optional("name", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("password", PatternAttributeType::string())
                        .write_only()
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("api_key", PatternAttributeType::string())
                        .build(),
                ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let resolved_resource = resolved(resource.clone());
        let pending = fresh_in_flight(
            &id,
            "first-token",
            Some("issued-id"),
            carina_core::provider::Sent::only(["password", "api_key"]),
            &resolved_resource.attributes,
        );
        let initial = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: std::slice::from_ref(&resolved_resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id.clone(), Applied::CreateInFlight(pending))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("initial in-flight writeback");
        let initial = seed_compatibility_record(initial, &id);
        let initial_row = initial
            .find_resource_for_id(&id)
            .expect("initial in-flight row");
        let CurrentInstance::CreateInFlight {
            pending: initial_pending,
        } = initial_row.current()
        else {
            panic!("expected in-flight current slot");
        };
        let SentRecord::Persisted(initial_envelope) = initial_pending.sent() else {
            panic!("written continuation must carry persisted values");
        };
        let initial_write_only = initial_envelope.write_only().clone();
        let initial_secrets = initial_envelope.secrets().clone();
        let initial_started_at = initial_pending.started_at().clone();
        let initial_name_overrides = initial_row.name_overrides.clone();
        assert!(!initial_name_overrides.is_empty());

        let Current::CreateInFlight(loaded) = initial.build_state_for_resource(&id) else {
            panic!("written pending row must load as in flight");
        };
        let repended = crate::fixture_repend_in_flight_create(
            loaded,
            "second-token",
            &resolved_resource.attributes,
        );
        let changed_resource = resource
            .clone()
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("changed-password".into())),
            )
            .with_attribute("api_key", secret_string("changed-api-key"));
        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: initial,
                sorted_resources: std::slice::from_ref(&resolved(changed_resource)),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id.clone(), Applied::CreateInFlight(repended))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("re-pend writeback");

        let row = saved.find_resource_for_id(&id).expect("re-pended row");
        let CurrentInstance::CreateInFlight { pending } = row.current() else {
            panic!("expected re-pended current slot");
        };
        assert_eq!(pending.token().expose_for_provider_call(), "second-token");
        let SentRecord::Persisted(envelope) = pending.sent() else {
            panic!("re-pended continuation must carry persisted values");
        };
        assert_eq!(envelope.write_only(), &initial_write_only);
        assert_eq!(envelope.secrets(), &initial_secrets);
        assert_eq!(pending.started_at(), &initial_started_at);
        assert_eq!(row.name_overrides, initial_name_overrides);
    }

    #[test]
    fn persisted_repend_seeds_unrecorded_explicit_from_desired() {
        let resource = Resource::with_provider("mock", "test.resource", "pending", None)
            .with_attribute("name", Value::Concrete(ConcreteValue::String("x".into())));
        let resolved_resource = resolved(resource.clone());
        let fresh = fresh_in_flight(
            &resource.id,
            "first-token",
            None,
            carina_core::provider::Sent::AllRequestAttributes,
            &resolved_resource.attributes,
        );
        let mut existing = ResourceState::from_in_flight(
            carina_state::CreateRowResources::new([&resolved_resource])
                .in_flight(&fresh)
                .unwrap(),
            None,
            carina_state::StateFile::new()
                .dependency_target_rows(&carina_core::schema::SchemaRegistry::new()),
            None,
            None,
            &carina_core::executor::CarriedMetadata::unchanged_for_test(),
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("fresh continuation must encode");
        existing.set_stored_explicit_for_test(crate::test_support::stored_authoring_fixture(
            ExplicitFields::Unrecorded,
            None,
        ));

        let mut state = StateFile::new();
        state
            .upsert_resource(existing.clone())
            .expect("in-flight fixture must be valid");
        let Current::CreateInFlight(loaded) = state.build_state_for_resource(&resource.id) else {
            panic!("persisted fixture must load as in flight");
        };
        let repended = crate::fixture_repend_in_flight_create(
            loaded,
            "second-token",
            &resolved_resource.attributes,
        );

        let seeded_without_prior = ResourceState::from_in_flight(
            carina_state::CreateRowResources::new([&resolved_resource])
                .in_flight(&repended)
                .unwrap(),
            None,
            carina_state::StateFile::new()
                .dependency_target_rows(&carina_core::schema::SchemaRegistry::new()),
            None,
            None,
            &carina_core::executor::CarriedMetadata::unchanged_for_test(),
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("persisted re-pend without a prior row must encode");
        assert_eq!(
            seeded_without_prior
                .stored_explicit_for_test()
                .authored_for_assertion(),
            ExplicitFields::Struct {
                children: HashMap::from([("name".to_string(), ExplicitFields::Leaf)])
            }
        );

        let repaired = ResourceState::from_in_flight(
            carina_state::CreateRowResources::new([&resolved_resource])
                .in_flight(&repended)
                .unwrap(),
            Some(&existing),
            carina_state::StateFile::new()
                .dependency_target_rows(&carina_core::schema::SchemaRegistry::new()),
            None,
            None,
            &carina_core::executor::CarriedMetadata::unchanged_for_test(),
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("persisted re-pend must encode");
        assert_eq!(
            repaired.stored_explicit_for_test().authored_for_assertion(),
            ExplicitFields::Struct {
                children: HashMap::from([("name".to_string(), ExplicitFields::Leaf)])
            }
        );
    }

    #[test]
    fn moved_repend_keeps_its_provider_route() {
        let source = ResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "old_address",
            Some("west".to_string()),
        );
        let destination = ResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "new_address",
            Some("west".to_string()),
        );
        let source_resource = resolved(Resource::from_id(source.clone()));
        let destination_resource = resolved(Resource::from_id(destination.clone()));

        let source_pending = fresh_in_flight(
            &source,
            "source-token",
            None,
            carina_core::provider::Sent::AllRequestAttributes,
            &source_resource.attributes,
        );
        let source_row = ResourceState::from_in_flight(
            carina_state::CreateRowResources::new([&source_resource])
                .in_flight(&source_pending)
                .unwrap(),
            None,
            carina_state::StateFile::new()
                .dependency_target_rows(&carina_core::schema::SchemaRegistry::new()),
            None,
            None,
            &carina_core::executor::CarriedMetadata::unchanged_for_test(),
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("source continuation must encode");
        let mut initial = StateFile::new();
        initial
            .upsert_resource(source_row)
            .expect("source row must be valid");

        // Reload the destination continuation before re-pending it.
        let destination_pending = fresh_in_flight(
            &destination,
            "destination-token",
            None,
            carina_core::provider::Sent::AllRequestAttributes,
            &destination_resource.attributes,
        );
        let destination_row = ResourceState::from_in_flight(
            carina_state::CreateRowResources::new([&destination_resource])
                .in_flight(&destination_pending)
                .unwrap(),
            None,
            carina_state::StateFile::new()
                .dependency_target_rows(&carina_core::schema::SchemaRegistry::new()),
            None,
            None,
            &carina_core::executor::CarriedMetadata::unchanged_for_test(),
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("destination continuation must encode");
        let mut destination_state = StateFile::new();
        destination_state
            .upsert_resource(destination_row)
            .expect("destination row must be valid");
        let Current::CreateInFlight(loaded_destination) =
            destination_state.build_state_for_resource(&destination)
        else {
            panic!("destination continuation must load as in flight");
        };
        let repended = crate::fixture_repend_in_flight_create(
            loaded_destination,
            "destination-repended-token",
            &destination_resource.attributes,
        );

        let mut plan = Plan::new();
        plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
            ResolvedResourceId::new(source.clone()),
            ResolvedResourceId::new(destination.clone()),
            None,
        )));
        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: initial,
                sorted_resources: std::slice::from_ref(&destination_resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(destination.clone(), Applied::CreateInFlight(repended))]);
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("moved re-pend writeback");

        let row = saved
            .find_resource_for_id(&destination)
            .expect("the destination route must own the persisted continuation");
        assert_eq!(row.directives().provider_instance.as_deref(), Some("west"));
    }

    #[test]
    fn only_create_ended_clears_current_and_keeps_deposed() {
        let resource = Resource::with_provider("mock", "test.resource", "pending", None)
            .with_test_binding("pending")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("stable".into())),
            );
        let id = resource.id.clone();
        let resolved_resource = resolved(resource.clone());
        let pending = fresh_in_flight(
            &id,
            "first-token",
            Some("issued-id"),
            carina_core::provider::Sent::AllRequestAttributes,
            &resolved_resource.attributes,
        );
        let mut initial = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: std::slice::from_ref(&resolved_resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id.clone(), Applied::CreateInFlight(pending))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("initial in-flight writeback");
        initial = seed_compatibility_record(initial, &id);
        initial
            .upsert_deposed_generation(
                &id.provider,
                &id.resource_type,
                resolved_resource.identity(),
                id.provider_instance.clone(),
                DeposedInstance::from_persisted_json(
                    DeposedKey::new_unique(),
                    "old-id".to_string(),
                    None,
                    HashMap::from([("name".to_string(), serde_json::json!("old"))]),
                    carina_core::resource::StateDestroyDependencies::from_test_dependencies([
                        ResolvedResourceId::with_provider_identity(
                            "mock",
                            "test.Dependency",
                            "dependency",
                            None,
                        ),
                    ]),
                ),
            )
            .expect("deposed fixture is valid");
        // Keep the deposed reader's dependency assertion about a live producer.
        initial
            .upsert_resource(
                ResourceState::try_applied(
                    "test.Dependency",
                    "dependency",
                    "mock",
                    "dependency-id",
                )
                .unwrap(),
            )
            .unwrap();
        let before = initial
            .find_resource_for_id(&id)
            .expect("row with deposed generation")
            .clone();

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: initial,
                sorted_resources: std::slice::from_ref(&resolved_resource),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = HashMap::from([(id.clone(), Applied::CreateEnded)]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("ended create writeback");

        let row = saved
            .find_resource_for_id(&id)
            .expect("deposed generation keeps the address row");
        assert!(matches!(row.current(), CurrentInstance::None));
        assert_eq!(
            serde_json::to_value(&row.deposed).unwrap(),
            serde_json::to_value(&before.deposed).unwrap()
        );
        assert_eq!(row.binding, before.binding);
        assert_eq!(row.dependency_bindings, before.dependency_bindings);
        assert_eq!(row.directives(), before.directives());
        assert_eq!(row.prefixes(), before.prefixes());
        assert_eq!(row.name_overrides, before.name_overrides);
        assert_eq!(
            row.stored_explicit_for_test().authored_for_assertion(),
            before.stored_explicit_for_test().authored_for_assertion()
        );
        assert_eq!(row.protected, before.protected);
    }

    #[test]
    fn apply_writeback_stores_list_and_aligned_authoring_atomically_across_round_trip() {
        let rule = |port, description: Option<&str>| {
            let mut fields = indexmap::IndexMap::from([(
                "port".to_string(),
                Value::Concrete(ConcreteValue::Int(port)),
            )]);
            if let Some(description) = description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String(description.to_string().into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let resource = Resource::with_provider("mock", "listener.Listener", "listener", None)
            .with_attribute(
                "rules",
                Value::Concrete(ConcreteValue::List(vec![
                    rule(80, Some("web")),
                    rule(443, None),
                ])),
            );
        let id = resource.id.clone();
        let sibling = Resource::with_provider("mock", "test.Resource", "sibling", None)
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("before".into())),
            );
        let sibling_id = sibling.id.clone();
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "rules".to_string(),
                Value::Concrete(ConcreteValue::List(vec![
                    rule(443, Some("provider-default")),
                    rule(80, Some("web")),
                ])),
            )]),
        )
        .with_identifier("listener-id");
        let sibling_state = State::<carina_core::resource::NoPlaceholder>::existing(
            sibling_id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("before".into())),
            )]),
        )
        .with_identifier("sibling-id");
        let resources = vec![resolved(resource.clone()), resolved(sibling.clone())];
        let applied_states = HashMap::from([
            (id.clone(), complete_create(applied_state, &resources[0])),
            (
                sibling_id.clone(),
                complete_create(sibling_state, &resources[1]),
            ),
        ]);
        let state = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: &resources,
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = applied_states.clone();
                    result
                }),
                plan: &Plan::new(),
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("apply writeback");

        let assert_aligned = |state: &StateFile| {
            let row = state
                .find_resource("mock", "listener.Listener", "listener")
                .expect("written listener row");
            let stored_json = PersistedValue::encode_provider_value(
                &row.persisted_attributes()
                    .expect("listener has applied attributes")
                    .get("rules")
                    .expect("stored rules"),
                None,
            )
            .expect("stored rules are JSON");
            let stored = stored_json.as_json().as_array().expect("stored rules");
            assert_eq!(stored.len(), 2);
            assert_eq!(stored[0]["port"], 443);
            assert_eq!(stored[1]["port"], 80);
            let ExplicitFields::Struct { children } =
                &row.stored_explicit_for_test().authored_for_assertion()
            else {
                panic!("expected root Struct");
            };
            let ExplicitFields::ListElements { elements } = &children["rules"] else {
                panic!("expected aligned ListElements");
            };
            assert_eq!(elements.len(), stored.len());
            let ExplicitFields::Struct { children: first } = &elements[0] else {
                panic!("expected first Struct authoring");
            };
            assert_eq!(first.len(), 1);
            assert!(first.contains_key("port"));
            let ExplicitFields::Struct { children: second } = &elements[1] else {
                panic!("expected second Struct authoring");
            };
            assert_eq!(second.len(), 2);
            assert!(second.contains_key("port"));
            assert!(second.contains_key("description"));
        };

        assert_aligned(&state);
        let serialized = serde_json::to_string(&state).expect("serialize state");
        let round_tripped = carina_state::load_state(&serialized).expect("deserialize state");
        assert_aligned(&round_tripped);

        let listener_current = round_tripped.build_state_for_resource(&id);
        let sibling = Resource::with_provider("mock", "test.Resource", "sibling", None)
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("after".into())),
            );
        let sibling_state = State::<carina_core::resource::NoPlaceholder>::existing(
            sibling_id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("after".into())),
            )]),
        )
        .with_identifier("sibling-id");
        let resources = vec![resolved(resource.clone()), resolved(sibling)];
        let managed_current = HashMap::from([(id.clone(), listener_current)]);
        let applied_states = HashMap::from([(
            sibling_id,
            complete_update(
                carina_core::resource::SnapshotState::existing(
                    resources[1].id.clone(),
                    std::collections::BTreeMap::new(),
                ),
                sibling_state,
                &["name"],
                &resources[1],
            ),
        )]);
        let carried = build_state_after_apply(
            ApplyStateSave {
                state_file: round_tripped,
                sorted_resources: &resources,
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current = managed_current.clone();
                    result.applied_states = applied_states.clone();
                    result
                }),
                plan: &Plan::new(),
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("unrelated apply writeback");

        assert_aligned(&carried);
        let removed_description =
            Resource::with_provider("mock", "listener.Listener", "listener", None).with_attribute(
                "rules",
                Value::Concrete(ConcreteValue::List(vec![rule(80, None), rule(443, None)])),
            );
        let retry_plan =
            plan_after_writeback(&removed_description, &carried, &SchemaRegistry::new());
        assert!(
            retry_plan.effects().iter().any(|effect| matches!(
                effect,
                Effect::Update {
                    changed_attributes,
                    ..
                } if changed_attributes.iter().any(|key| key == "rules")
            )),
            "removing the authored nested field must still plan an update after unrelated writeback: {retry_plan:#?}"
        );
    }

    #[test]
    fn writeback_drops_admitted_record_at_checkpoint_and_final_save() {
        let resource = Resource::with_provider("mock", "test.resource", "thing", None)
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("dsl-new".into())),
            );
        let id = resource.id.clone();
        let mut existing = ResourceState::new("test.resource", "thing", "mock");
        existing.name_overrides.insert(
            "name".into(),
            NameOverride {
                temp_value: "old-temp".into(),
                original_value: Some("stale-dsl".into()),
            },
        );
        let mut base = StateFile::new();
        base.upsert_resource(existing).unwrap();
        let (_, cleanup) = carina_core::name_override::NameOverrideAdmitted::admit(
            std::slice::from_ref(&resource),
            &base,
        )
        .unwrap();
        let resources = vec![resolved(resource)];
        let plan = Plan::new();
        let removals = explicit_removals_for_test(&plan);
        let inputs = ApplyStateSaveInputs::new_for_test(
            resources.clone(),
            plan,
            SchemaRegistry::new(),
            None,
            removals,
        )
        .with_name_override_cleanup(cleanup);
        let mut result = ExecutionResult::empty();
        result.applied_states.insert(
            id.clone(),
            complete_create(applied_name_state(&id, "dsl-new"), &resources[0]),
        );
        let (checkpoint, row_failures) = inputs
            .build_state(
                base,
                &carina_core::test_utils::execution_checkpoint(result.clone()),
            )
            .into_parts();
        assert!(row_failures.is_empty(), "{row_failures:?}");
        let (final_state, row_failures) = inputs
            .build_state(
                checkpoint.clone(),
                &carina_core::test_utils::execution_checkpoint(result.clone()),
            )
            .into_parts();
        assert!(row_failures.is_empty(), "{row_failures:?}");
        for state in [checkpoint, final_state] {
            let row = state.find_resource_for_id(&id).unwrap();
            assert!(row.name_overrides.is_empty());
            let json = serde_json::to_value(row).unwrap();
            assert!(json.get("name_overrides").is_none());
            assert_eq!(json["current"]["attributes"]["name"], "dsl-new");
        }
    }

    #[test]
    fn writeback_cannot_manufacture_original_value_for_legacy_records() {
        let mut resource = Resource::with_provider("mock", "test.resource", "thing", None);
        resource.set_attr(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("dsl-value".into())),
        );
        let id = resource.id.clone();
        let sorted_resources = vec![resource];
        let mut existing = ResourceState::new("test.resource", "thing", "mock");
        existing.name_overrides.insert(
            "name".to_string(),
            NameOverride {
                temp_value: "legacy-temp".to_string(),
                original_value: None,
            },
        );
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let applied_states = HashMap::from([(
            id.clone(),
            complete_create(applied_name_state(&id, "legacy-temp"), &sorted_resources[0]),
        )]);
        let plan = Plan::new();

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: &ResolvedResource::collect_resolved(sorted_resources.clone())
                    .unwrap(),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = applied_states.clone();
                    result
                }),
                plan: &plan,
                schemas: &carina_core::schema::SchemaRegistry::new(),
            },
            None,
        )
        .expect("state writeback should succeed");

        let saved = state
            .find_resource("mock", "test.resource", "thing")
            .expect("resource should be persisted");
        assert_eq!(
            saved.name_overrides.get("name"),
            Some(&NameOverride {
                temp_value: "legacy-temp".to_string(),
                original_value: None,
            })
        );
    }

    #[test]
    fn build_state_after_apply_persists_runtime_synthesized_resources() {
        let runtime_child = Resource::new("route53.Record", "validation_records[0]")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("_dns_record_name_".into())),
            );
        let child_id = runtime_child.id.clone();
        let child_state = State::<carina_core::resource::NoPlaceholder>::existing(
            child_id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("_dns_record_name_".into())),
            )]),
        )
        .with_identifier("record-id");

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.runtime_synthesized_resources =
                        (std::slice::from_ref(&resolved(runtime_child.clone()))).to_vec();
                    result.applied_states = HashMap::from([(
                        child_id.clone(),
                        complete_create(child_state, &runtime_child),
                    )]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &carina_core::schema::SchemaRegistry::new(),
            },
            None,
        )
        .expect("state writeback should accept runtime-synthesized child");

        assert!(
            state
                .resources()
                .iter()
                .any(|row| row.provider() == child_id.provider
                    && row.resource_type() == child_id.resource_type
                    && row.identity().as_str() == "validation_records[0]"),
            "runtime-synthesized child must be persisted in state"
        );
    }

    #[test]
    fn runtime_synthesized_resource_without_applied_result_preserves_prior_row() {
        let runtime_child = resolved(
            Resource::with_provider("mock", "test.resource", "rs[0]", None)
                .with_test_binding("rs[0]")
                .with_attribute("name", Value::Concrete(ConcreteValue::String("a".into()))),
        );
        let id = runtime_child.id.clone();
        let current_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([
                (
                    "name".into(),
                    Value::Concrete(ConcreteValue::String("a".into())),
                ),
                (
                    "parent".into(),
                    Value::Concrete(ConcreteValue::String("x-id".into())),
                ),
            ]),
        )
        .with_identifier("child-id");
        let mut prior_row =
            ResourceState::from_provider_state("test.resource", "rs[0]", "mock", &current_state)
                .unwrap();
        prior_row.binding = Some(absolute_binding("rs[0]"));
        prior_row.dependency_bindings =
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "x",
                None,
            )]);
        let before = serde_json::to_value(&prior_row).unwrap();
        let mut state_file = StateFile::new();
        state_file.upsert_resource(prior_row).unwrap();
        let mut result = ExecutionResult::empty();
        result.runtime_synthesized_resources.push(runtime_child);
        result
            .managed_current
            .insert(id.clone(), Current::from_state(current_state));
        assert!(matches!(
            result.managed_current.get(&id),
            Some(Current::Present(_))
        ));
        assert!(!result.applied_states.contains_key(&id));
        let cumulative = carina_core::test_utils::execution_checkpoint(result);
        let plan = Plan::new();
        let schemas = SchemaRegistry::new();

        let writeback = decompose(DecomposeInput {
            state_file: &state_file,
            sorted_resources: &[],
            runtime_synthesized_resources: &cumulative.runtime_synthesized_resources,
            managed_current: &cumulative.managed_current,
            applied_states: &cumulative.applied_states,
            plan: &plan,
            successfully_deleted: &cumulative.successfully_deleted,
            failed_refreshes: &cumulative.failed_refreshes,
            schemas: &schemas,
        })
        .unwrap();
        assert!(writeback.upserts.is_empty());

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: &[],
                cumulative: &cumulative,
                plan: &plan,
                schemas: &schemas,
            },
            None,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(state.find_resource_for_id(&id).unwrap()).unwrap(),
            before
        );
    }

    #[test]
    fn successfully_deleted_uses_full_resource_id_not_identity_only() {
        let id_a = ResourceId::with_provider_identity("mock", "type.A", "shared", None);
        let id_b = ResourceId::with_provider_identity("mock", "type.B", "shared", None);
        let row_a = ResourceState::try_applied("type.A", "shared", "mock", "a-old")
            .expect("fixture identifier is non-empty");
        let row_b = ResourceState::try_applied("type.B", "shared", "mock", "b-old")
            .expect("fixture identifier is non-empty");
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(row_a)
            .expect("test state setup must be valid");
        state_file
            .upsert_resource(row_b)
            .expect("test state setup must be valid");

        let mut plan = Plan::new();
        for (id, identifier) in [(&id_a, "a-old"), (&id_b, "b-old")] {
            plan.add(Effect::Delete {
                id: carina_core::resource::ResolvedResourceId::new(id.clone()),
                identifier: crate::fixture_applied_identifier(identifier),
                generation: EffectGeneration::Current,
                directives: Directives::default(),
                binding: None,
                dependencies: Default::default(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            });
        }
        let successfully_deleted =
            HashSet::from([DeletedInstanceKey::current(id_a.clone(), "a-old")]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.successfully_deleted = successfully_deleted.clone();
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("writeback should accept independent deletes");

        assert!(
            state.find_resource("mock", "type.A", "shared").is_none(),
            "the succeeded delete row should be cleaned"
        );
        assert!(
            state.find_resource("mock", "type.B", "shared").is_some(),
            "the failed delete row with the same identity string must remain"
        );
    }

    #[test]
    fn top_level_deposed_delete_next_to_deferred_create_removes_entry_on_success() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let deposed_key = DeposedKey::new_unique();
        let mut row = ResourceState::try_applied(
            "route53.Record",
            "validation_records[0]",
            "aws",
            "new-record-id",
        )
        .expect("fixture identifier is non-empty");
        row.deposed.push(DeposedInstance::from_persisted_json(
            deposed_key.clone(),
            "old-record-id".to_string(),
            None,
            HashMap::from([("name".to_string(), serde_json::json!("old.example.com"))]),
            carina_core::resource::StateDestroyDependencies::from_test_dependencies([
                ResolvedResourceId::with_provider_identity("aws", "acm.Certificate", "cert", None),
            ]),
        ));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let mut plan = Plan::new();
        plan.add(Effect::Delete {
            id: carina_core::resource::ResolvedResourceId::new(id.clone()),
            identifier: crate::fixture_applied_identifier("old-record-id"),
            generation: EffectGeneration::Deposed(deposed_key.clone()),
            directives: Directives::default(),
            binding: Some(absolute_binding("validation_records[0]")),
            dependencies: crate::test_support::persisted([
                ResolvedResourceId::with_provider_identity("aws", "acm.Certificate", "cert", None),
            ])
            .into(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        let template = DeferredForExpression::new(
            Some("main.crn".to_string()),
            1,
            "for (_, opt) in cert.domain_validation_options".to_string(),
            carina_core::parser::DeferredForTarget::bound(
                carina_core::resource::absolute_binding_address_for_test("validation_records"),
            )
            .expect("fixture binding is valid"),
            root_resource_ref("cert", "domain_validation_options", Vec::new()),
            ForBinding::Indexed("_".into(), "opt".to_string()),
            Resource::with_provider("aws", "route53.Record", "validation_records", None)
                .with_test_binding("validation_records"),
        );
        plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
            Box::new(template),
        )));
        let successfully_deleted = HashSet::from([DeletedInstanceKey::new(
            id.clone(),
            EffectGeneration::Deposed(deposed_key),
            "old-record-id",
        )]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.successfully_deleted = successfully_deleted.clone();
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("writeback should remove successful top-level deposed delete");

        let row = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("current row should remain");
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("new-record-id")
        );
        assert!(
            row.deposed.is_empty(),
            "successful top-level deposed delete must remove its stored generation"
        );
    }

    fn deferred_replace_delete(id: &ResourceId) -> DeferredReplaceDelete {
        DeferredReplaceDelete {
            generation: carina_core::effect::EffectGeneration::Current,
            previous_attributes: Default::default(),
            id: carina_core::resource::ResolvedResourceId::new(id.clone()),
            identifier: crate::fixture_applied_identifier("old-record-id"),
            directives: Directives::default(),
            binding: Some(absolute_binding("validation_records[0]")),
            dependencies: crate::test_support::persisted([
                ResolvedResourceId::with_provider_identity("aws", "acm.Certificate", "cert", None),
            ])
            .into(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        }
    }

    fn deferred_replace_effect(id: &ResourceId) -> Effect {
        let template_resource = Resource::with_provider(
            &id.provider,
            &id.resource_type,
            "validation_records",
            id.provider_instance.clone(),
        )
        .with_test_binding("validation_records");
        Effect::DeferredReplace(Box::new(crate::test_support::compiled_replace(
            NonEmptyDeletes::try_new(vec![deferred_replace_delete(id)])
                .expect("fixture has one delete"),
            Box::new(DeferredForExpression::new(
                Some("main.crn".to_string()),
                1,
                "for (_, opt) in cert.domain_validation_options".to_string(),
                carina_core::parser::DeferredForTarget::bound(
                    carina_core::resource::absolute_binding_address_for_test("validation_records"),
                )
                .expect("fixture binding is valid"),
                root_resource_ref("cert", "domain_validation_options", Vec::new()),
                ForBinding::Indexed("_".into(), "opt".to_string()),
                template_resource,
            )),
        )))
    }

    #[test]
    fn deferred_replace_delete_and_create_same_id_writes_one_upsert_no_cleanup() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let runtime_child =
            Resource::with_provider("aws", "route53.Record", "validation_records[0]", None)
                .with_test_binding("validation_records[0]");
        let applied_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("new-record-id");
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));
        let current_states = HashMap::new();
        let applied_states =
            HashMap::from([(id.clone(), complete_create(applied_state, &runtime_child))]);
        let successfully_deleted =
            HashSet::from([DeletedInstanceKey::current(id.clone(), "old-record-id")]);
        let failed_refreshes = HashSet::new();
        let schemas = SchemaRegistry::new();

        let runtime_child = resolved(runtime_child.clone());
        let wb = decompose(DecomposeInput {
            state_file: &StateFile::new(),
            sorted_resources: &[],
            runtime_synthesized_resources: std::slice::from_ref(&runtime_child),
            managed_current: &current_states,
            applied_states: &applied_states,
            plan: &plan,
            successfully_deleted: &successfully_deleted,
            failed_refreshes: &failed_refreshes,
            schemas: &schemas,
        })
        .expect("successful DeferredReplace writeback must not collide");

        assert_eq!(wb.upserts.len(), 1);
        assert!(wb.upserts.contains_key(&id));
        assert!(
            !wb.cleanups.contains(&id),
            "successful create half must suppress cleanup for the replaced id"
        );
        assert!(wb.cleanups.is_empty());
    }

    #[test]
    fn deferred_replace_create_success_delete_not_successful_deposes_old_instance() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            Some("west".to_string()),
        );
        let runtime_child = Resource::with_provider(
            "aws",
            "route53.Record",
            "validation_records[0]",
            Some("west".to_string()),
        )
        .with_test_binding("validation_records[0]");
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("new.example.com".into())),
            )]),
        )
        .with_identifier("new-record-id");
        let current_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("old.example.com".into())),
            )]),
        )
        .with_identifier("old-record-id");
        let mut existing = ResourceState::try_applied(
            "route53.Record",
            "validation_records[0]",
            "aws",
            "old-record-id",
        )
        .expect("fixture identifier is non-empty")
        .with_attribute("name", serde_json::json!("old.example.com"));
        existing = existing.with_provider_instance_for_test(Some("west".to_string()));
        existing.dependency_bindings =
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "aws",
                "acm.Certificate",
                "cert",
                None,
            )]);
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));
        let current_states = HashMap::from([(id.clone(), current_state)]);
        let applied_states =
            HashMap::from([(id.clone(), complete_create(applied_state, &runtime_child))]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.runtime_synthesized_resources =
                        (std::slice::from_ref(&resolved(runtime_child.clone()))).to_vec();
                    result.managed_current =
                        (crate::managed_current_from_states(current_states.clone())).clone();
                    result.applied_states = applied_states.clone();
                    result
                }),
                plan: &plan,
                schemas: &carina_core::schema::SchemaRegistry::new(),
            },
            None,
        )
        .expect("writeback should preserve old absorbed delete as deposed");

        let saved = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("new child row should be persisted");
        assert_eq!(
            saved.identifier().map(|value| value.as_str()),
            Some("new-record-id")
        );
        assert_eq!(
            saved.directives().provider_instance.as_deref(),
            Some("west")
        );
        let saved_json = serde_json::to_value(saved).expect("resource state should serialize");
        let deposed = saved_json
            .get("deposed")
            .and_then(serde_json::Value::as_array)
            .unwrap_or_else(|| {
                panic!("expected old-record-id to be retained as deposed; row: {saved_json:#?}")
            });
        assert_eq!(deposed.len(), 1);
        assert_eq!(deposed[0]["identifier"], serde_json::json!("old-record-id"));
        assert_eq!(deposed[0]["provider_instance"], serde_json::json!("west"));
    }

    #[test]
    fn replacement_create_same_identifier_does_not_depose() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let runtime_child =
            Resource::with_provider("aws", "route53.Record", "validation_records[0]", None)
                .with_test_binding("validation_records[0]");
        let applied_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("old-record-id");
        let current_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("old-record-id");
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));
        let current_states = HashMap::from([(id.clone(), current_state)]);
        let applied_states =
            HashMap::from([(id.clone(), complete_create(applied_state, &runtime_child))]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.runtime_synthesized_resources =
                        (std::slice::from_ref(&resolved(runtime_child.clone()))).to_vec();
                    result.managed_current =
                        (crate::managed_current_from_states(current_states.clone())).clone();
                    result.applied_states = applied_states.clone();
                    result
                }),
                plan: &plan,
                schemas: &carina_core::schema::SchemaRegistry::new(),
            },
            None,
        )
        .expect("same-identifier replacement should write only the current row");

        let saved = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("current row should be persisted");
        assert_eq!(
            saved.identifier().map(|value| value.as_str()),
            Some("old-record-id")
        );
        assert!(
            saved.deposed.is_empty(),
            "same remote object must not be recorded as a deposed generation"
        );
    }

    #[test]
    fn update_only_applied_identifier_change_does_not_phantom_depose_old_identifier() {
        let desired = Resource::with_provider("awscc", "ec2.Vpc", "main", None)
            .with_test_binding("main")
            .with_attribute(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            );
        let id = desired.id.clone();
        let existing = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-canonical-old")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", serde_json::json!("10.0.0.0/16"));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let from_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            )]),
        )
        .with_identifier("vpc-canonical-old");
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            )]),
        )
        .with_identifier("vpc-canonical-new");
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            identifier: crate::fixture_applied_identifier("vpc-canonical-old"),
            from: Box::new(from_state.to_snapshot()),
            to: resolved(desired.clone()),
            changed_attributes: vec!["cidr_block".to_string()],
        });

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = HashMap::from([(
                        id,
                        complete_update(
                            carina_core::resource::SnapshotState::existing(
                                desired.id.clone(),
                                std::collections::BTreeMap::new(),
                            ),
                            applied_state,
                            &["cidr_block"],
                            &desired,
                        ),
                    )]);
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("update writeback should not depose canonicalized identifiers");

        let row = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .expect("current row should remain");
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("vpc-canonical-new")
        );
        assert!(
            row.deposed.is_empty(),
            "update-only identifier rewrites are the same live remote object"
        );
    }

    #[test]
    fn applied_upsert_that_displaces_undeleted_current_identifier_deposes_old_identifier() {
        let desired = Resource::with_provider("awscc", "ec2.Vpc", "main", None)
            .with_test_binding("main")
            .with_attribute(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            );
        let id = desired.id.clone();
        let mut existing = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-old")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", serde_json::json!("10.0.0.0/16"));
        existing.dependency_bindings =
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "awscc",
                "ec2.InternetGateway",
                "igw",
                None,
            )]);
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        // The displaced generation protects a producer that is still managed.
        state_file
            .upsert_resource(
                ResourceState::try_applied("ec2.InternetGateway", "igw", "awscc", "igw-id")
                    .unwrap(),
            )
            .unwrap();
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            )]),
        )
        .with_identifier("vpc-new");
        let mut plan = Plan::new();
        plan.add(Effect::Create(
            carina_core::resource::ResolvedResource::new((desired.clone()).into_value_snapshot()),
        ));

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id, complete_create(applied_state, &desired))]);
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("writeback should depose the displaced current identifier");

        let row = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .expect("current row should remain");
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("vpc-new")
        );
        assert_eq!(row.deposed.len(), 1);
        assert_eq!(row.deposed[0].identifier, "vpc-old");
        carina_core::assert_differ_eq!(
            row.deposed[0].persisted_attributes().get("cidr_block"),
            carina_core::value::json_to_dsl_value(&serde_json::json!("10.0.0.0/16"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(
            row.deposed[0].dependency_bindings,
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "awscc",
                "ec2.InternetGateway",
                "igw",
                None
            )])
        );
    }

    #[tokio::test]
    async fn applied_recreate_after_confirmed_missing_current_does_not_depose_old_identifier() {
        let desired = Resource::with_provider("awscc", "ec2.Vpc", "main", None)
            .with_test_binding("main")
            .with_attribute(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            );
        let id = desired.id.clone();
        let existing = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-old")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", serde_json::json!("10.0.0.0/16"));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let provider = crate::provider_text_fixtures::boundary(Box::new(
            carina_provider_mock::ConfiguredBuiltinMock::new(
                carina_provider_mock::MockBehavior::default(),
                carina_provider_mock::MockScope::memory(),
            )
            .create_provider()
            .into_inner_for_test(),
        ));
        let target = crate::test_support::refresh_target(
            &id,
            &carina_core::provider::AppliedIdentifier::new("vpc-old").unwrap(),
        );
        let read = super::super::managed_refresh::read_managed_observation(
            &provider,
            &target,
            Some(&state_file),
        )
        .await
        .unwrap();
        let mut missing = super::super::managed_refresh::MissingStateRetirements::default();
        assert!(read.not_found.is_some());
        missing.record(read.not_found);
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            )]),
        )
        .with_identifier("vpc-new");
        let mut plan = Plan::new();
        plan.add(Effect::Create(
            carina_core::resource::ResolvedResource::new((desired.clone()).into_value_snapshot()),
        ));

        for confirmed_missing in [false, true] {
            for failed_refresh in [false, true] {
                for fail_row in [false, true] {
                    let inputs = ApplyStateSaveInputs::new_for_test(
                        vec![resolved(desired.clone())],
                        plan.clone(),
                        SchemaRegistry::new(),
                        None,
                        ApplyStateRemovals::new(
                            carina_state::ResolvedRemovedClaims::resolve(&[], None),
                            Default::default(),
                        )
                        .with_displaced_missing(if confirmed_missing {
                            missing.clone()
                        } else {
                            Default::default()
                        }),
                    )
                    .with_invocation_hooks(&{
                        let mut hooks = crate::runtime::InvocationHooks::default();
                        hooks.fail_state_row = fail_row.then(|| id.to_string());
                        hooks
                    });
                    let mut result = ExecutionResult::empty();
                    result
                        .managed_current
                        .insert(id.clone(), Current::from_snapshot(read.value.clone()));
                    result
                        .applied_states
                        .insert(id.clone(), complete_create(applied_state.clone(), &desired));
                    if failed_refresh {
                        result.failed_refreshes.insert(id.clone());
                    }
                    let (state, row_failures) = inputs
                        .build_state(
                            state_file.clone(),
                            &carina_core::test_utils::execution_checkpoint(result),
                        )
                        .into_parts();
                    assert_eq!(
                        row_failures.len(),
                        usize::from(fail_row),
                        "{row_failures:?}"
                    );
                    let row = state.find_resource("awscc", "ec2.Vpc", "main").unwrap();
                    if fail_row {
                        assert!(matches!(
                            row.current(),
                            CurrentInstance::CreateOutcomeUnknown { .. }
                        ));
                    } else {
                        assert_eq!(row.identifier().unwrap().as_str(), "vpc-new");
                    }
                    assert_eq!(row.deposed.is_empty(), confirmed_missing && !failed_refresh);
                    if !row.deposed.is_empty() {
                        assert_eq!(row.deposed.len(), 1);
                        assert_eq!(row.deposed[0].identifier, "vpc-old");
                    }
                }
            }
        }
    }

    #[test]
    fn displaced_identifier_depose_records_existing_row_provider_instance() {
        let desired =
            Resource::with_provider("awscc", "ec2.Vpc", "main", Some("new-provider".to_string()))
                .with_test_binding("main")
                .with_attribute(
                    "cidr_block",
                    Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
                );
        let id = desired.id.clone();
        let mut existing = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-old")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", serde_json::json!("10.0.0.0/16"));
        existing = existing.with_provider_instance_for_test(Some("old-provider".to_string()));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            )]),
        )
        .with_identifier("vpc-new");
        let mut plan = Plan::new();
        plan.add(Effect::Create(
            carina_core::resource::ResolvedResource::new((desired.clone()).into_value_snapshot()),
        ));

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id, complete_create(applied_state, &desired))]);
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("writeback should depose the displaced current identifier");

        let row = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .expect("current row should remain");
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("vpc-new")
        );
        assert_eq!(row.deposed.len(), 1);
        assert_eq!(row.deposed[0].identifier, "vpc-old");
        assert_eq!(
            row.deposed[0].provider_instance.as_deref(),
            Some("old-provider"),
            "the deposed generation must route to the provider instance where the displaced object lived"
        );
    }

    #[test]
    fn rerouted_replacement_with_successful_old_routing_delete_does_not_depose_displaced_identifier()
     {
        let desired =
            Resource::with_provider("awscc", "ec2.Vpc", "main", Some("new-provider".to_string()))
                .with_test_binding("main")
                .with_attribute(
                    "cidr_block",
                    Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
                );
        let create_id = desired.id.clone();
        let delete_id = ResourceId::with_provider_identity(
            "awscc",
            "ec2.Vpc",
            "main",
            Some("old-provider".to_string()),
        );
        let mut existing = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-old")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", serde_json::json!("10.0.0.0/16"));
        existing = existing.with_provider_instance_for_test(Some("old-provider".to_string()));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            create_id.clone(),
            HashMap::from([(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            )]),
        )
        .with_identifier("vpc-new");
        let mut plan = Plan::new();
        plan.add(Effect::Delete {
            id: carina_core::resource::ResolvedResourceId::new(delete_id.clone()),
            identifier: crate::fixture_applied_identifier("vpc-old"),
            generation: EffectGeneration::Current,
            directives: Directives::default(),
            binding: Some(absolute_binding("main")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        plan.add(Effect::Create(
            carina_core::resource::ResolvedResource::new((desired.clone()).into_value_snapshot()),
        ));
        let previous_attributes: HashMap<String, Value> = HashMap::from([(
            "cidr_block".to_string(),
            Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
        )]);
        let mut plan_json = serde_json::to_value(&plan).expect("plan should serialize");
        plan_json["replace_display"] = serde_json::json!([
            {
                "create_idx": 1,
                "delete_idx": 0,
                "create_before_destroy": false,
                "changed_create_only": ["cidr_block"],
                "cascade_ref_hints": [],
                "previous_attributes": previous_attributes,
            }
        ]);
        let snapshot_plan =
            serde_json::from_value::<carina_core::plan::UnresolvedSavedPlan>(plan_json)
                .expect("replacement metadata should deserialize")
                .resolve_with_schemas(&SchemaRegistry::new())
                .expect("replacement metadata should admit");
        let plan = carina_core::value::rehydrate_plan_desired_secrets(
            &snapshot_plan,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            carina_core::parser::ExpandedInferredFile::default().deferred_for_expressions(),
        )
        .expect("ordinary desired fixtures cross the snapshot boundary");
        let saved_desired =
            carina_core::resource::SavedResolvedResource::from(resolved(desired.clone()));
        let successfully_deleted =
            HashSet::from([DeletedInstanceKey::current(delete_id, "vpc-old")]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: std::slice::from_ref(&saved_desired),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = HashMap::from([(
                        create_id,
                        complete_create(applied_state, &saved_desired),
                    )]);
                    result.successfully_deleted = successfully_deleted.clone();
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("writeback should treat the old routed delete as successful");

        let row = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .expect("current row should remain");
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("vpc-new")
        );
        assert!(
            row.deposed.is_empty(),
            "a displaced identifier that was deleted through the old provider routing must not be phantom-deposed"
        );
    }

    #[test]
    fn successful_delete_on_other_provider_instance_does_not_suppress_displaced_depose() {
        let desired =
            Resource::with_provider("awscc", "ec2.Vpc", "main", Some("new-provider".to_string()))
                .with_test_binding("main")
                .with_attribute(
                    "cidr_block",
                    Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
                );
        let create_id = desired.id.clone();
        let mut existing = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "shared-name")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", serde_json::json!("10.0.0.0/16"));
        existing = existing.with_provider_instance_for_test(Some("old-provider".to_string()));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            create_id.clone(),
            HashMap::from([(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            )]),
        )
        .with_identifier("vpc-new");
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(desired.clone())));
        let successfully_deleted = HashSet::from([DeletedInstanceKey::current(
            create_id.clone(),
            "shared-name",
        )]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(create_id, complete_create(applied_state, &desired))]);
                    result.successfully_deleted = successfully_deleted.clone();
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("writeback should not confuse provider-instance-local identifiers");

        let row = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .expect("current row should remain");
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("vpc-new")
        );
        assert_eq!(row.deposed.len(), 1);
        assert_eq!(row.deposed[0].identifier, "shared-name");
        assert_eq!(
            row.deposed[0].provider_instance.as_deref(),
            Some("old-provider")
        );
    }

    #[test]
    fn replacement_rerun_deposes_displaced_current_even_when_failed_delete_already_deposed_same_id()
    {
        let desired = Resource::with_provider(
            "aws",
            "route53.Record",
            "validation_records[0]",
            Some("west".to_string()),
        )
        .with_test_binding("validation_records[0]")
        .with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("new-2.example.com".into())),
        );
        let id = desired.id.clone();
        let mut existing = ResourceState::try_applied(
            "route53.Record",
            "validation_records[0]",
            "aws",
            "new-1-record-id",
        )
        .expect("fixture identifier is non-empty")
        .with_attribute("name", serde_json::json!("new-1.example.com"));
        existing = existing.with_provider_instance_for_test(Some("west".to_string()));
        existing.deposed.push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            "old-record-id".to_string(),
            Some("west".to_string()),
            HashMap::from([("name".to_string(), serde_json::json!("old.example.com"))]),
            Default::default(),
        ));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");

        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("new-2.example.com".into())),
            )]),
        )
        .with_identifier("new-2-record-id");
        let mut plan = Plan::new();
        plan.add(Effect::Delete {
            id: carina_core::resource::ResolvedResourceId::new(id.clone()),
            identifier: crate::fixture_applied_identifier("old-record-id"),
            generation: EffectGeneration::Current,
            directives: Directives::default(),
            binding: Some(absolute_binding("validation_records[0]")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        plan.add(Effect::Create(
            carina_core::resource::ResolvedResource::new((desired.clone()).into_value_snapshot()),
        ));
        let previous_attributes: HashMap<String, Value> = HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("old.example.com".into())),
        )]);
        let mut plan_json = serde_json::to_value(&plan).expect("plan should serialize");
        plan_json["replace_display"] = serde_json::json!([
            {
                "create_idx": 1,
                "delete_idx": 0,
                "create_before_destroy": false,
                "changed_create_only": ["name"],
                "cascade_ref_hints": [],
                "previous_attributes": previous_attributes,
            }
        ]);
        let snapshot_plan =
            serde_json::from_value::<carina_core::plan::UnresolvedSavedPlan>(plan_json)
                .expect("replacement metadata should deserialize")
                .resolve_with_schemas(&SchemaRegistry::new())
                .expect("replacement metadata should admit");
        let plan = carina_core::value::rehydrate_plan_desired_secrets(
            &snapshot_plan,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            carina_core::parser::ExpandedInferredFile::default().deferred_for_expressions(),
        )
        .expect("ordinary desired fixtures cross the snapshot boundary");
        let saved_desired =
            carina_core::resource::SavedResolvedResource::from(resolved(desired.clone()));

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: std::slice::from_ref(&saved_desired),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id, complete_create(applied_state, &saved_desired))]);
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("writeback should preserve both failed old delete and displaced current");

        let row = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("current row should remain");
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("new-2-record-id")
        );
        let mut deposed: Vec<_> = row
            .deposed
            .iter()
            .map(|entry| {
                (
                    entry.identifier.as_str(),
                    entry.provider_instance.as_deref(),
                )
            })
            .collect();
        deposed.sort_unstable();
        assert_eq!(
            deposed,
            vec![
                ("new-1-record-id", Some("west")),
                ("old-record-id", Some("west"))
            ],
            "same-id dedup must only skip the exact displaced generation, not a different failed delete"
        );
    }

    #[test]
    fn replacement_rerun_deposes_displaced_current_and_retains_old_deposed_after_current_delete_success()
     {
        let desired = Resource::with_provider(
            "aws",
            "route53.Record",
            "validation_records[0]",
            Some("west".to_string()),
        )
        .with_test_binding("validation_records[0]")
        .with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("new-2.example.com".into())),
        );
        let id = desired.id.clone();
        let mut existing = ResourceState::try_applied(
            "route53.Record",
            "validation_records[0]",
            "aws",
            "new-1-record-id",
        )
        .expect("fixture identifier is non-empty")
        .with_attribute("name", serde_json::json!("new-1.example.com"));
        existing = existing.with_provider_instance_for_test(Some("west".to_string()));
        existing.deposed.push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            "old-record-id".to_string(),
            Some("west".to_string()),
            HashMap::from([("name".to_string(), serde_json::json!("old.example.com"))]),
            Default::default(),
        ));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");

        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("new-2.example.com".into())),
            )]),
        )
        .with_identifier("new-2-record-id");
        let mut plan = Plan::new();
        plan.add(Effect::Delete {
            id: carina_core::resource::ResolvedResourceId::new(id.clone()),
            identifier: crate::fixture_applied_identifier("old-record-id"),
            generation: EffectGeneration::Current,
            directives: Directives::default(),
            binding: Some(absolute_binding("validation_records[0]")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        plan.add(Effect::Create(
            carina_core::resource::ResolvedResource::new((desired.clone()).into_value_snapshot()),
        ));
        let previous_attributes: HashMap<String, Value> = HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("old.example.com".into())),
        )]);
        let mut plan_json = serde_json::to_value(&plan).expect("plan should serialize");
        plan_json["replace_display"] = serde_json::json!([
            {
                "create_idx": 1,
                "delete_idx": 0,
                "create_before_destroy": false,
                "changed_create_only": ["name"],
                "cascade_ref_hints": [],
                "previous_attributes": previous_attributes,
            }
        ]);
        let snapshot_plan =
            serde_json::from_value::<carina_core::plan::UnresolvedSavedPlan>(plan_json)
                .expect("replacement metadata should deserialize")
                .resolve_with_schemas(&SchemaRegistry::new())
                .expect("replacement metadata should admit");
        let plan = carina_core::value::rehydrate_plan_desired_secrets(
            &snapshot_plan,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            carina_core::parser::ExpandedInferredFile::default().deferred_for_expressions(),
        )
        .expect("ordinary desired fixtures cross the snapshot boundary");
        let saved_desired =
            carina_core::resource::SavedResolvedResource::from(resolved(desired.clone()));
        let successfully_deleted =
            HashSet::from([DeletedInstanceKey::current(id.clone(), "old-record-id")]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: std::slice::from_ref(&saved_desired),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id, complete_create(applied_state, &saved_desired))]);
                    result.successfully_deleted = successfully_deleted.clone();
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("writeback should depose displaced current and retain existing deposed entry");

        let row = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("current row should remain");
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("new-2-record-id")
        );
        let mut deposed: Vec<_> = row
            .deposed
            .iter()
            .map(|entry| {
                (
                    entry.identifier.as_str(),
                    entry.provider_instance.as_deref(),
                )
            })
            .collect();
        deposed.sort_unstable();
        assert_eq!(
            deposed,
            vec![
                ("new-1-record-id", Some("west")),
                ("old-record-id", Some("west"))
            ],
            "a Current-generation delete result must not remove an existing deposed generation"
        );
    }

    #[test]
    fn refresh_current_state_upsert_does_not_phantom_depose_displaced_identifier() {
        let desired = Resource::with_provider("awscc", "ec2.Vpc", "main", None)
            .with_test_binding("main")
            .with_attribute(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            );
        let id = desired.id.clone();
        let existing = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-old")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", serde_json::json!("10.0.0.0/16"));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let refreshed_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            )]),
        )
        .with_identifier("vpc-new");

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current =
                        HashMap::from([(id, Current::from_state(refreshed_state))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("refresh writeback should update the current row only");

        let row = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .expect("current row should remain");
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("vpc-new")
        );
        assert!(
            row.deposed.is_empty(),
            "refresh-only current-state upserts must not depose the previous identifier"
        );
    }

    #[test]
    fn apply_writeback_secret_to_plain_demotion_converges() {
        let desired = Resource::with_provider("awscc", "db.Instance", "main", None).with_attribute(
            "password",
            Value::Concrete(ConcreteValue::String("plain-secret".into())),
        );
        let id = desired.id.clone();
        let existing = ResourceState::try_applied("db.Instance", "main", "awscc", "db-1")
            .expect("fixture identifier is non-empty")
            .with_attribute("password", structural_legacy_secret(&"ab".repeat(32)));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let from_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "password".to_string(),
                Value::Concrete(ConcreteValue::String("old-secret".into())),
            )]),
        )
        .with_identifier("db-1");
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "password".to_string(),
                Value::Concrete(ConcreteValue::String("plain-secret".into())),
            )]),
        )
        .with_identifier("db-1");
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            identifier: crate::fixture_applied_identifier("db-1"),
            from: Box::new(from_state.to_snapshot()),
            to: resolved(desired.clone()),
            changed_attributes: vec!["password".to_string()],
        });

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = HashMap::from([(
                        id.clone(),
                        complete_update(
                            carina_core::resource::SnapshotState::existing(
                                desired.id.clone(),
                                std::collections::BTreeMap::new(),
                            ),
                            applied_state,
                            &["password"],
                            &desired,
                        ),
                    )]);
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("secret-to-plain demotion should write state");

        let row = saved
            .find_resource("awscc", "db.Instance", "main")
            .expect("row should be saved");
        carina_core::assert_differ_eq!(
            row.persisted_attributes()
                .expect("row has applied attributes")
                .get("password"),
            carina_core::value::json_to_dsl_value(&serde_json::json!("plain-secret"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );

        let loaded = saved.build_state_for_resource(&id);
        let current_state = match loaded {
            carina_core::resource::Current::Absent(state) => state.into_state(),
            carina_core::resource::Current::Present(present) => present.into_parts().0,
            carina_core::resource::Current::MissingIdentifier(state) => state.into_state(),
            carina_core::resource::Current::CreateInFlight(pending) => {
                panic!("saved applied row unexpectedly remained in flight: {pending:?}")
            }
            carina_core::resource::Current::CreateOutcomeUnknown(unknown) => {
                panic!("saved applied row unexpectedly became outcome unknown: {unknown:?}")
            }
        };
        let current_states = HashMap::from([(id.clone(), current_state)]);
        let second_plan = create_plan(
            std::slice::from_ref(&resolved(desired.clone())),
            &[],
            &ProviderRouter::new(),
            carina_core::differ::PlanPriorStates::new(
                &crate::plan_input_current_from_snapshots::<
                    carina_core::resource::UnexpandedDependencyFields,
                >(current_states.clone(), &SchemaRegistry::new(), &[]),
                &carina_core::differ::Orphans::new(),
            ),
            &HashMap::new(),
            &SchemaRegistry::new(),
            &crate::empty_lifted_saved_attrs(),
            &HashMap::new(),
            &[],
        )
        .expect("test provider hints should succeed");

        assert_eq!(
            second_plan.mutation_count(),
            0,
            "second plan after secret-to-plain demotion must be empty"
        );
    }

    #[test]
    fn apply_writeback_keeps_plain_raw_legacy_marker_in_write_only_attribute() {
        let marker = format!("{LEGACY_SECRET_PREFIX}{}", "ab".repeat(32));
        let desired = Resource::with_provider("mock", "test.resource", "plain-marker", None)
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String(marker.clone().into())),
            );
        let id = desired.id.clone();
        let applied_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("provider-id");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (PatternResourceSchema::new("test.resource").attribute(
                PatternAttributeSchema::optional("password", PatternAttributeType::string())
                    .write_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states =
                        HashMap::from([(id.clone(), complete_create(applied_state, &desired))]);
                    result
                }),
                plan: &Plan::new(),
                schemas: &schemas,
            },
            None,
        )
        .expect("a marker-shaped plain string must remain an ordinary string");

        let row = saved
            .find_resource("mock", "test.resource", "plain-marker")
            .expect("applied row must be saved");
        carina_core::assert_differ_eq!(
            row.persisted_attributes()
                .expect("row has applied attributes")
                .get("password"),
            carina_core::value::json_to_dsl_value(&serde_json::json!(marker))
                .unwrap()
                .map(|value| value.to_snapshot()),
        );
    }

    #[test]
    fn apply_writeback_write_only_secret_to_plain_demotion_converges() {
        let desired = Resource::with_provider("awscc", "db.Instance", "main", None).with_attribute(
            "password",
            Value::Concrete(ConcreteValue::String("plain-secret".into())),
        );
        let id = desired.id.clone();
        let existing = ResourceState::try_applied("db.Instance", "main", "awscc", "db-1")
            .expect("fixture identifier is non-empty")
            .with_attribute("password", structural_legacy_secret(&"ab".repeat(32)));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let from_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("db-1");
        let applied_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("db-1");
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            identifier: crate::fixture_applied_identifier("db-1"),
            from: Box::new(from_state.to_snapshot()),
            to: resolved(desired.clone()),
            changed_attributes: vec!["password".to_string()],
        });
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "awscc",
            (PatternResourceSchema::new("db.Instance").attribute(
                PatternAttributeSchema::optional("password", PatternAttributeType::string())
                    .write_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );

        let saved = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: std::slice::from_ref(&resolved(desired.clone())),
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.applied_states = HashMap::from([(
                        id.clone(),
                        complete_update(
                            carina_core::resource::SnapshotState::existing(
                                desired.id.clone(),
                                std::collections::BTreeMap::new(),
                            ),
                            applied_state,
                            &["password"],
                            &desired,
                        ),
                    )]);
                    result
                }),
                plan: &plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("write-only secret-to-plain demotion should write state");

        let row = saved
            .find_resource("awscc", "db.Instance", "main")
            .expect("row should be saved");
        carina_core::assert_differ_eq!(
            row.persisted_attributes()
                .expect("row has applied attributes")
                .get("password"),
            carina_core::value::json_to_dsl_value(&serde_json::json!("plain-secret"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(row.write_only_attributes(), ["password"]);

        let loaded = saved.build_state_for_resource(&id);
        let current_state = match loaded {
            carina_core::resource::Current::Absent(state) => state.into_state(),
            carina_core::resource::Current::Present(present) => present.into_parts().0,
            carina_core::resource::Current::MissingIdentifier(state) => state.into_state(),
            carina_core::resource::Current::CreateInFlight(pending) => {
                panic!("saved applied row unexpectedly remained in flight: {pending:?}")
            }
            carina_core::resource::Current::CreateOutcomeUnknown(unknown) => {
                panic!("saved applied row unexpectedly became outcome unknown: {unknown:?}")
            }
        };
        let current_states = HashMap::from([(id.clone(), current_state)]);
        let second_plan = create_plan(
            std::slice::from_ref(&resolved(desired.clone())),
            &[],
            &ProviderRouter::new(),
            carina_core::differ::PlanPriorStates::new(
                &crate::plan_input_current_from_snapshots::<
                    carina_core::resource::UnexpandedDependencyFields,
                >(current_states.clone(), &schemas, &[]),
                &carina_core::differ::Orphans::new(),
            ),
            &HashMap::new(),
            &schemas,
            &crate::empty_lifted_saved_attrs(),
            &HashMap::new(),
            &[],
        )
        .expect("test provider hints should succeed");

        assert_eq!(
            second_plan.mutation_count(),
            0,
            "second plan after write-only secret-to-plain demotion must be empty"
        );
    }

    #[test]
    fn cbd_deposed_generation_keeps_old_dependencies_in_precedence_order() {
        let id = ResourceId::with_provider_identity("mock", "test.resource", "main", None);
        let old_dependency =
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "a", None);
        let new_dependency =
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "b", None);
        let desired = resolved(
            Resource::with_provider("mock", "test.resource", "main", None)
                .with_absolute_binding(absolute_binding("main")),
        )
        .with_saved_destroy_dependencies(
            carina_core::resource::PersistedDestroyDependencies::from_test_dependencies([
                new_dependency,
            ]),
            carina_core::resource::PersistedDestroyDependencies::default(),
        );
        let existing =
            ResourceState::try_applied("test.resource", "main", "mock", "old-provider-id")
                .expect("fixture identifier");
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("old row is unique");
        let delete: Effect = Effect::Delete {
            id: ResolvedResourceId::new(id.clone()),
            identifier: crate::fixture_applied_identifier("old-provider-id"),
            generation: EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding("main")),
            dependencies: crate::test_support::persisted([old_dependency.clone()]).into(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let plan = Plan::new();
        let moved_origins = MovedOrigins::from_plan(&plan);
        let expected = carina_core::resource::StateDestroyDependencies::from_test_dependencies([
            old_dependency.clone(),
        ]);

        let refreshed =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("old-provider-id")
                .with_dependency_bindings(crate::test_support::persisted([old_dependency]));
        let managed_current =
            crate::managed_current_from_states(HashMap::from([(id.clone(), refreshed)]));
        let from_refreshed = planned_depose(
            delete_input_from_effect(&delete, None).expect("delete input"),
            &desired,
            None,
            &state_file,
            &managed_current,
            &moved_origins,
        );
        assert_eq!(from_refreshed.instance.dependency_bindings, expected);

        let from_delete = planned_depose(
            delete_input_from_effect(&delete, None).expect("delete input"),
            &desired,
            None,
            &state_file,
            &HashMap::new(),
            &moved_origins,
        );
        assert_eq!(
            from_delete.instance.dependency_bindings, expected,
            "the new generation's B dependency must never replace old-generation A"
        );
    }

    #[test]
    fn cbd_replacement_does_not_add_new_write_only_secret_to_deposed_old_generation() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let runtime_child =
            Resource::with_provider("aws", "route53.Record", "validation_records[0]", None)
                .with_test_binding("validation_records[0]")
                .with_attribute(
                    "name",
                    Value::Concrete(ConcreteValue::String("new.example.com".into())),
                )
                .with_attribute("password", secret_string("new-password"));
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("new.example.com".into())),
            )]),
        )
        .with_identifier("new-record-id");
        let current_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("old.example.com".into())),
            )]),
        )
        .with_identifier("old-record-id");
        let existing = ResourceState::try_applied(
            "route53.Record",
            "validation_records[0]",
            "aws",
            "old-record-id",
        )
        .expect("fixture identifier is non-empty")
        .with_attribute("name", serde_json::json!("old.example.com"));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("old current fixture must be valid");
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "aws",
            (PatternResourceSchema::new("route53.Record")
                .attribute(
                    PatternAttributeSchema::optional("name", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("password", PatternAttributeType::string())
                        .write_only()
                        .build(),
                ))
            .validate()
            .expect("schema fixture must be valid"),
        );

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.runtime_synthesized_resources =
                        (std::slice::from_ref(&resolved(runtime_child.clone()))).to_vec();
                    result.managed_current = crate::managed_current_from_states(HashMap::from([(
                        id.clone(),
                        current_state,
                    )]));
                    result.applied_states = HashMap::from([(
                        id.clone(),
                        complete_create(applied_state, &runtime_child),
                    )]);
                    result
                }),
                plan: &plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("create-before-destroy replacement should write state");

        let deposed = state
            .find_resource_for_id(&id)
            .expect("replacement row should be persisted")
            .deposed
            .iter()
            .find(|generation| generation.identifier == "old-record-id")
            .expect("old generation should be deposed");
        assert!(
            !deposed.persisted_attributes().contains_key("password"),
            "the old generation never received the new write-only password"
        );
    }

    #[test]
    fn replacement_plan_fallback_does_not_persist_provider_echoed_write_only_value() {
        let mut desired = Resource::with_provider("mock", "test.resource", "main", None)
            .with_attribute(
                "replacement_key",
                Value::Concrete(ConcreteValue::String("new".into())),
            );
        desired.directives.create_before_destroy = true;
        let id = desired.id.clone();
        let current_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([
                (
                    "replacement_key".to_string(),
                    Value::Concrete(ConcreteValue::String("old".into())),
                ),
                (
                    "password".to_string(),
                    Value::Concrete(ConcreteValue::String("provider-echo".into())),
                ),
            ]),
        )
        .with_identifier("old-id");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (PatternResourceSchema::new("test.resource")
                .attribute(
                    PatternAttributeSchema::optional(
                        "replacement_key",
                        PatternAttributeType::string(),
                    )
                    .create_only()
                    .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("password", PatternAttributeType::string())
                        .write_only()
                        .build(),
                )
                .with_coexisting_replacement())
            .validate()
            .expect("schema fixture must be valid"),
        );
        let sorted_resources = vec![resolved(desired.clone())];
        let current_states = HashMap::from([(id.clone(), current_state.clone())]);
        let plan = create_plan(
            &sorted_resources,
            &[],
            &ProviderRouter::new(),
            carina_core::differ::PlanPriorStates::new(
                &crate::plan_input_current_from_states::<
                    carina_core::resource::UnexpandedDependencyFields,
                >(current_states.clone(), &schemas, &[]),
                &carina_core::differ::Orphans::new(),
            ),
            &HashMap::new(),
            &schemas,
            &crate::empty_lifted_saved_attrs(),
            &HashMap::new(),
            &[],
        )
        .expect("create-only change should plan a replacement");
        assert!(
            plan.replace_display_info()
                .next()
                .is_some_and(|replacement| replacement.create_before_destroy),
            "fixture must exercise the create-before-destroy replacement fallback"
        );
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "replacement_key".to_string(),
                Value::Concrete(ConcreteValue::String("new".into())),
            )]),
        )
        .with_identifier("new-id");

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: &sorted_resources,
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current =
                        (crate::managed_current_from_states(current_states)).clone();
                    result.applied_states = HashMap::from([(
                        id.clone(),
                        complete_create(applied_state, &sorted_resources[0]),
                    )]);
                    result
                }),
                plan: &plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("replacement writeback should succeed");

        let deposed = state
            .find_resource_for_id(&id)
            .expect("replacement row should be persisted")
            .deposed
            .iter()
            .find(|generation| generation.identifier == "old-id")
            .expect("failed old delete should leave a deposed generation");
        assert!(
            !deposed.persisted_attributes().contains_key("password"),
            "plan-time provider echoes are not previous persisted values"
        );
    }

    #[test]
    fn deposed_fallback_attributes_hash_secrets_and_skip_unknowns() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let runtime_child =
            Resource::with_provider("aws", "route53.Record", "validation_records[0]", None)
                .with_test_binding("validation_records[0]")
                .with_attribute(
                    "password",
                    Value::Deferred(DeferredValue::Secret(
                        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                            ConcreteValue::String("plain-secret".into()),
                        )),
                    )),
                );
        let applied_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("new-record-id");
        let current_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([
                (
                    "password".to_string(),
                    Value::Concrete(ConcreteValue::String("plain-secret".into())),
                ),
                (
                    "unknown".to_string(),
                    Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                        carina_core::resource::PendingReRead::not_found(),
                    ))),
                ),
            ]),
        )
        .with_identifier("old-record-id");
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));
        let current_states = HashMap::from([(id.clone(), current_state)]);
        let applied_states =
            HashMap::from([(id.clone(), complete_create(applied_state, &runtime_child))]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.runtime_synthesized_resources =
                        (std::slice::from_ref(&resolved(runtime_child.clone()))).to_vec();
                    result.managed_current =
                        (crate::managed_current_from_states(current_states.clone())).clone();
                    result.applied_states = applied_states.clone();
                    result
                }),
                plan: &plan,
                schemas: &carina_core::schema::SchemaRegistry::new(),
            },
            None,
        )
        .expect("unknown deposed fallback attributes should be skipped, not fail writeback");

        let saved = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("new child row should be persisted");
        let deposed = saved
            .deposed
            .first()
            .expect("old instance should be deposed");
        let persisted = deposed.persisted_attributes();
        let stored_secret = persisted
            .redacted_secret_hash("password")
            .expect("secret fallback should be stored as a hash");
        assert!(stored_secret.encoded_digest().starts_with("$argon2id$"));
        assert!(
            !stored_secret.encoded_digest().contains("plain-secret"),
            "deposed attributes must not persist plaintext secrets"
        );
        assert!(
            !deposed.persisted_attributes().contains_key("unknown"),
            "unserializable fallback attributes should be skipped"
        );
    }

    #[test]
    fn deferred_replace_depose_hashes_old_secret_demoted_in_new_desired() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let runtime_child =
            Resource::with_provider("aws", "route53.Record", "validation_records[0]", None)
                .with_test_binding("validation_records[0]")
                .with_attribute(
                    "password",
                    Value::Concrete(ConcreteValue::String("plain-new".into())),
                );
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "password".to_string(),
                Value::Concrete(ConcreteValue::String("plain-new".into())),
            )]),
        )
        .with_identifier("new-record-id");
        let current_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "password".to_string(),
                Value::Concrete(ConcreteValue::String("plain-old".into())),
            )]),
        )
        .with_identifier("old-record-id");
        let existing = ResourceState::try_applied(
            "route53.Record",
            "validation_records[0]",
            "aws",
            "stale-record-id",
        )
        .expect("fixture identifier is non-empty")
        .with_attribute("password", structural_legacy_secret(&"ab".repeat(32)));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));
        let current_states = HashMap::from([(id.clone(), current_state)]);
        let applied_states =
            HashMap::from([(id.clone(), complete_create(applied_state, &runtime_child))]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.runtime_synthesized_resources =
                        (std::slice::from_ref(&resolved(runtime_child.clone()))).to_vec();
                    result.managed_current =
                        (crate::managed_current_from_states(current_states.clone())).clone();
                    result.applied_states = applied_states.clone();
                    result
                }),
                plan: &plan,
                schemas: &SchemaRegistry::new(),
            },
            None,
        )
        .expect("deferred replacement should write state");

        let saved = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("new child row should be persisted");
        let deposed = saved
            .deposed
            .iter()
            .find(|entry| entry.identifier == "old-record-id")
            .expect("old instance should be deposed");
        let stored_secret = deposed
            .persisted_attributes()
            .redacted_secret_hash("password")
            .expect("old plaintext password should be re-hashed");
        assert!(stored_secret.encoded_digest().starts_with("$argon2id$"));
        assert!(!stored_secret.encoded_digest().contains("plain-old"));
    }

    #[test]
    fn deposed_fallback_drops_schema_write_only_attribute_removed_from_new_desired() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let runtime_child =
            Resource::with_provider("aws", "route53.Record", "validation_records[0]", None)
                .with_test_binding("validation_records[0]")
                .with_attribute(
                    "name",
                    Value::Concrete(ConcreteValue::String("new.example.com".into())),
                );
        let applied_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("new-record-id");
        let current_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("old.example.com".into())),
                ),
                (
                    "password".to_string(),
                    Value::Concrete(ConcreteValue::String("plain-secret".into())),
                ),
            ]),
        )
        .with_identifier("old-record-id");
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));
        let current_states = HashMap::from([(id.clone(), current_state)]);
        let applied_states =
            HashMap::from([(id.clone(), complete_create(applied_state, &runtime_child))]);
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "aws",
            (PatternResourceSchema::new("route53.Record").attribute(
                PatternAttributeSchema::optional("password", PatternAttributeType::string())
                    .write_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file: StateFile::new(),
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.runtime_synthesized_resources =
                        (std::slice::from_ref(&resolved(runtime_child.clone()))).to_vec();
                    result.managed_current =
                        (crate::managed_current_from_states(current_states.clone())).clone();
                    result.applied_states = applied_states.clone();
                    result
                }),
                plan: &plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("schema-protected removed attributes should not fail writeback");

        let row = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("new child row should be persisted");
        let deposed = row.deposed.first().expect("old instance should be deposed");
        carina_core::assert_differ_eq!(
            deposed.persisted_attributes().get("name"),
            carina_core::value::json_to_dsl_value(&serde_json::json!("old.example.com"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert!(
            !deposed.persisted_attributes().contains_key("password"),
            "schema write-only fallback must not persist removed plaintext"
        );
        let serialized = serde_json::to_string(&deposed).expect("deposed should serialize");
        assert!(
            !serialized.contains("plain-secret"),
            "deposed entry must not contain plaintext secret"
        );
    }

    #[test]
    fn apply_planned_depose_inserts_shell_when_row_missing() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            Some("west".to_string()),
        );
        let mut state = StateFile::new();

        apply_planned_depose(
            &mut state,
            PlannedDepose {
                encoding_failure: None,
                id: ResolvedResourceId::new(id.clone()),
                instance: DeposedInstance::from_persisted_json(
                    DeposedKey::new_unique(),
                    "old-record-id".to_string(),
                    Some("west".to_string()),
                    HashMap::from([("name".to_string(), serde_json::json!("old.example.com"))]),
                    carina_core::resource::StateDestroyDependencies::from_test_dependencies([
                        ResolvedResourceId::with_provider_identity(
                            "aws",
                            "acm.Certificate",
                            "cert",
                            None,
                        ),
                    ]),
                ),
            },
        )
        .expect("test deposed setup must be valid");

        let row = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("missing row should be created for deposed instance");
        assert_eq!(row.identifier(), None);
        assert!(row.persisted_attributes().is_none());
        assert_eq!(row.directives().provider_instance.as_deref(), Some("west"));
        assert_eq!(row.deposed.len(), 1);
        assert_eq!(row.deposed[0].identifier, "old-record-id");
        assert_eq!(row.deposed[0].provider_instance.as_deref(), Some("west"));
    }

    #[test]
    fn apply_planned_depose_replaces_existing_entry_with_same_identifier() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            Some("west".to_string()),
        );
        let east_key = DeposedKey::new_unique();
        let west_key = DeposedKey::new_unique();
        let replacement_west_key = DeposedKey::new_unique();
        let mut row = ResourceState::new("route53.Record", "validation_records[0]", "aws");
        row = row.with_provider_instance_for_test(Some("west".to_string()));
        row.deposed.push(DeposedInstance::from_persisted_json(
            east_key.clone(),
            "old-record-id".to_string(),
            Some("east".to_string()),
            HashMap::from([("name".to_string(), serde_json::json!("stale"))]),
            carina_core::resource::StateDestroyDependencies::from_test_dependencies([
                ResolvedResourceId::with_provider_identity("mock", "test.Dependency", "old", None),
            ]),
        ));
        let mut state = StateFile::new();
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        apply_planned_depose(
            &mut state,
            PlannedDepose {
                encoding_failure: None,
                id: ResolvedResourceId::new(id.clone()),
                instance: DeposedInstance::from_persisted_json(
                    west_key.clone(),
                    "old-record-id".to_string(),
                    Some("west".to_string()),
                    HashMap::from([("name".to_string(), serde_json::json!("fresh"))]),
                    carina_core::resource::StateDestroyDependencies::from_test_dependencies([
                        ResolvedResourceId::with_provider_identity(
                            "mock",
                            "test.Dependency",
                            "new",
                            None,
                        ),
                    ]),
                ),
            },
        )
        .expect("test deposed setup must be valid");

        let row = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("row should still exist");
        assert_eq!(
            row.deposed.len(),
            2,
            "same identifier under different provider routing should be retained separately"
        );
        assert_eq!(row.deposed[0].key, east_key);
        assert_eq!(row.deposed[0].provider_instance.as_deref(), Some("east"));
        assert_eq!(row.deposed[1].key, west_key);
        assert_eq!(row.deposed[1].provider_instance.as_deref(), Some("west"));

        apply_planned_depose(
            &mut state,
            PlannedDepose {
                encoding_failure: None,
                id: ResolvedResourceId::new(id),
                instance: DeposedInstance::from_persisted_json(
                    replacement_west_key.clone(),
                    "old-record-id".to_string(),
                    Some("west".to_string()),
                    HashMap::from([("name".to_string(), serde_json::json!("newer"))]),
                    carina_core::resource::StateDestroyDependencies::from_test_dependencies([
                        ResolvedResourceId::with_provider_identity(
                            "mock",
                            "test.Dependency",
                            "newer",
                            None,
                        ),
                    ]),
                ),
            },
        )
        .expect("test deposed setup must be valid");

        let row = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("row should still exist");
        assert_eq!(row.deposed.len(), 2);
        let deposed = &row.deposed[1];
        assert_eq!(deposed.identifier, "old-record-id");
        assert_eq!(deposed.key, replacement_west_key);
        assert_eq!(deposed.provider_instance.as_deref(), Some("west"));
        carina_core::assert_differ_eq!(
            deposed.persisted_attributes().get("name"),
            carina_core::value::json_to_dsl_value(&serde_json::json!("newer"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(
            deposed.dependency_bindings,
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Dependency",
                "newer",
                None
            )])
        );
    }

    #[test]
    fn replacement_writeback_appends_second_deposed_generation() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let runtime_child =
            Resource::with_provider("aws", "route53.Record", "validation_records[0]", None)
                .with_test_binding("validation_records[0]");
        let applied_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("new-record-id");
        let current_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("old.example.com".into())),
            )]),
        )
        .with_identifier("old-record-id");
        let first_key = DeposedKey::new_unique();
        let mut existing = ResourceState::try_applied(
            "route53.Record",
            "validation_records[0]",
            "aws",
            "old-record-id",
        )
        .expect("fixture identifier is non-empty")
        .with_attribute("name", serde_json::json!("old.example.com"));
        existing.deposed.push(DeposedInstance::from_persisted_json(
            first_key.clone(),
            "older-record-id".to_string(),
            None,
            HashMap::from([("name".to_string(), serde_json::json!("older"))]),
            carina_core::resource::StateDestroyDependencies::from_test_dependencies([
                ResolvedResourceId::with_provider_identity("aws", "acm.Certificate", "cert", None),
            ]),
        ));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));
        let current_states = HashMap::from([(id.clone(), current_state)]);
        let applied_states =
            HashMap::from([(id.clone(), complete_create(applied_state, &runtime_child))]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: &[],
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.runtime_synthesized_resources =
                        (std::slice::from_ref(&resolved(runtime_child.clone()))).to_vec();
                    result.managed_current =
                        (crate::managed_current_from_states(current_states.clone())).clone();
                    result.applied_states = applied_states.clone();
                    result
                }),
                plan: &plan,
                schemas: &carina_core::schema::SchemaRegistry::new(),
            },
            None,
        )
        .expect("writeback should preserve existing deposed entries and append the new one");

        let saved = state
            .find_resource("aws", "route53.Record", "validation_records[0]")
            .expect("new child row should be persisted");
        assert_eq!(
            saved.identifier().map(|value| value.as_str()),
            Some("new-record-id")
        );
        assert_eq!(saved.deposed.len(), 2);
        assert_eq!(saved.deposed[0].identifier, "older-record-id");
        assert_eq!(saved.deposed[1].identifier, "old-record-id");
        assert_ne!(saved.deposed[0].key, saved.deposed[1].key);
        assert_eq!(saved.deposed[0].key, first_key);
    }

    #[test]
    fn deferred_replace_delete_success_create_failure_writes_cleanup() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let mut plan = Plan::new();
        plan.add(deferred_replace_effect(&id));
        let current_states: HashMap<ResourceId, Current> = HashMap::new();
        let applied_states = HashMap::new();
        let successfully_deleted =
            HashSet::from([DeletedInstanceKey::current(id.clone(), "old-record-id")]);
        let failed_refreshes = HashSet::new();
        let schemas = SchemaRegistry::new();

        let wb = decompose(DecomposeInput {
            state_file: &StateFile::new(),
            sorted_resources: &[],
            runtime_synthesized_resources: &[],
            managed_current: &current_states,
            applied_states: &applied_states,
            plan: &plan,
            successfully_deleted: &successfully_deleted,
            failed_refreshes: &failed_refreshes,
            schemas: &schemas,
        })
        .expect("delete-only half of DeferredReplace should still write cleanup");

        assert!(wb.upserts.is_empty());
        assert_eq!(wb.cleanups, HashSet::from([ResolvedResourceId::new(id)]));
    }

    #[test]
    fn review10_4283_absorbed_deposed_delete_retires_only_its_generation() {
        for current_deleted in [false, true] {
            let id = ResourceId::with_provider_identity(
                "aws",
                "route53.Record",
                "validation_records[0]",
                None,
            );
            let retained_key = DeposedKey::new_unique();
            let deleted_key = DeposedKey::new_unique();
            let mut row = ResourceState::try_applied(
                "route53.Record",
                "validation_records[0]",
                "aws",
                "old-record-id",
            )
            .unwrap();
            for (key, identifier) in [(&retained_key, "retained-id"), (&deleted_key, "deleted-id")]
            {
                row.deposed.push(DeposedInstance::from_persisted_json(
                    key.clone(),
                    identifier.into(),
                    None,
                    HashMap::new(),
                    Default::default(),
                ));
            }
            let mut initial = StateFile::new();
            initial.upsert_resource(row).unwrap();
            let Effect::DeferredReplace(payload) = deferred_replace_effect(&id) else {
                unreachable!()
            };
            let current = payload.deletes[0].clone();
            let mut deletes = vec![current.clone()];
            for (key, identifier) in [(&retained_key, "retained-id"), (&deleted_key, "deleted-id")]
            {
                let mut old = current.clone();
                old.generation = EffectGeneration::Deposed(key.clone());
                old.identifier = crate::fixture_applied_identifier(identifier);
                deletes.push(old);
            }
            let payload = Box::new(carina_core::effect::DeferredReplacePayload::new(
                NonEmptyDeletes::try_new(deletes).unwrap(),
                payload.template.clone(),
                payload.dependency_template().clone(),
            ));
            let mut plan = Plan::new();
            plan.add(Effect::DeferredReplace(payload));
            let mut deleted = HashSet::from([DeletedInstanceKey::new(
                id.clone(),
                EffectGeneration::Deposed(deleted_key),
                "deleted-id",
            )]);
            if current_deleted {
                deleted.insert(DeletedInstanceKey::current(id.clone(), "old-record-id"));
            }
            let state = build_state_after_apply(
                ApplyStateSave {
                    state_file: initial,
                    sorted_resources: &[],
                    cumulative: &carina_core::test_utils::execution_checkpoint({
                        let mut result = carina_core::executor::ExecutionResult::empty();
                        result.successfully_deleted = deleted.clone();
                        result
                    }),
                    plan: &plan,
                    schemas: &SchemaRegistry::new(),
                },
                None,
            )
            .unwrap();
            let saved = state
                .find_resource("aws", "route53.Record", "validation_records[0]")
                .expect("undeleted deposed generation must retain its row");
            assert_eq!(
                saved.identifier().map(|identifier| identifier.as_str()),
                (!current_deleted).then_some("old-record-id")
            );
            assert_eq!(saved.deposed.len(), 1);
            assert_eq!(saved.deposed[0].key, retained_key);
            assert_eq!(saved.deposed[0].identifier, "retained-id");
        }
    }

    #[test]
    fn plain_replacement_delete_success_create_failure_writes_cleanup() {
        let resource = Resource::new("ec2.Vpc", "main").with_attribute(
            "cidr_block",
            Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
        );
        let id = resource.id.clone();
        let sorted_resources = vec![resolved(resource)];
        let current_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            )]),
        )
        .with_identifier("vpc-old");
        let current_states = HashMap::from([(id.clone(), current_state)]);
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "",
            (PatternResourceSchema::new("ec2.Vpc").attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .create_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let plan = create_plan(
            &sorted_resources,
            &[],
            &ProviderRouter::new(),
            carina_core::differ::PlanPriorStates::new(
                &crate::plan_input_current_from_states::<
                    carina_core::resource::UnexpandedDependencyFields,
                >(current_states.clone(), &SchemaRegistry::new(), &[]),
                &carina_core::differ::Orphans::new(),
            ),
            &HashMap::new(),
            &schemas,
            &crate::empty_lifted_saved_attrs(),
            &HashMap::new(),
            &[],
        )
        .expect("test provider hints should succeed");
        assert_eq!(plan.replace_display_info().count(), 1);
        let applied_states = HashMap::new();
        let successfully_deleted =
            HashSet::from([DeletedInstanceKey::current(id.clone(), "vpc-old")]);
        let failed_refreshes = HashSet::new();

        let managed_current = crate::managed_current_from_states(current_states.clone());
        let wb = decompose(DecomposeInput {
            state_file: &StateFile::new(),
            sorted_resources: &sorted_resources,
            runtime_synthesized_resources: &[],
            managed_current: &managed_current,
            applied_states: &applied_states,
            plan: &plan,
            successfully_deleted: &successfully_deleted,
            failed_refreshes: &failed_refreshes,
            schemas: &schemas,
        })
        .expect("delete-success/create-failure replacement should write cleanup");

        assert!(
            wb.upserts.is_empty(),
            "stale current-state fallback must not be written after the old instance was deleted"
        );
        assert_eq!(wb.cleanups, HashSet::from([ResolvedResourceId::new(id)]));
    }

    #[test]
    fn moved_target_replacement_delete_failure_deposes_old_instance() {
        let from_id = ResourceId::with_provider_identity("awscc", "s3.Bucket", "old_bucket", None);
        let mut resource = Resource::with_provider("awscc", "s3.Bucket", "new_bucket", None)
            .with_attribute(
                "bucket_name",
                Value::Concrete(ConcreteValue::String("new-name".into())),
            );
        resource.directives.create_before_destroy = true;
        let id = resource.id.clone();
        let sorted_resources = vec![resolved(resource)];
        let current_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([
                (
                    "bucket_name".to_string(),
                    Value::Concrete(ConcreteValue::String("old-name".into())),
                ),
                (
                    "comment".to_string(),
                    Value::Concrete(ConcreteValue::String("previously-secret".into())),
                ),
            ]),
        )
        .with_identifier("bucket-old-id");
        let current_states = HashMap::from([(id.clone(), current_state)]);
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "awscc",
            (PatternResourceSchema::new("s3.Bucket")
                .attribute(
                    PatternAttributeSchema::optional("bucket_name", PatternAttributeType::string())
                        .create_only()
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("comment", PatternAttributeType::string())
                        .build(),
                )
                .with_coexisting_replacement())
            .validate()
            .expect("schema fixture must be valid"),
        );
        let mut plan = create_plan(
            &sorted_resources,
            &[],
            &ProviderRouter::new(),
            carina_core::differ::PlanPriorStates::new(
                &crate::plan_input_current_from_states::<
                    carina_core::resource::UnexpandedDependencyFields,
                >(current_states.clone(), &schemas, &[]),
                &carina_core::differ::Orphans::new(),
            ),
            &HashMap::new(),
            &schemas,
            &crate::empty_lifted_saved_attrs(),
            &HashMap::new(),
            &[],
        )
        .expect("test provider hints should succeed");
        let replacement = plan
            .replace_display_info()
            .next()
            .expect("create-only diff should produce replacement metadata");
        assert!(replacement.create_before_destroy);
        let state_blocks: Vec<carina_core::parser::ExpandedStateBlock> = Vec::new();
        let state_file_for_wiring = Some(StateFile::new());
        let bindings = carina_core::binding_index::ResolvedBindings::default();

        let raw_sorted_resources: Vec<_> = sorted_resources
            .iter()
            .map(|resource| resource.as_resource().clone())
            .collect();
        let mut move_plan: carina_core::plan::Plan = carina_core::plan::Plan::new();
        move_plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
            ResolvedResourceId::new(from_id.clone()),
            ResolvedResourceId::new(id.clone()),
            None,
        )));
        let moved_pairs =
            carina_core::effect::ResolvedMovePairs::from_saved_plan(move_plan.move_effects());
        carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                crate::wiring::add_state_block_effects(
                    &mut plan,
                    &crate::wiring::admit_state_block_effects(
                        &state_blocks,
                        &raw_sorted_resources,
                        &[],
                        &moved_pairs,
                        &state_file_for_wiring,
                    )
                    .expect("fixture move destination is declared"),
                    &state_file_for_wiring,
                    &raw_sorted_resources,
                    crate::wiring::StateBlockEvaluationContext {
                        removed: &carina_state::ResolvedRemovedClaims::resolve(
                            &state_blocks,
                            state_file_for_wiring.as_ref(),
                        ),
                        bindings: &bindings,
                        session,
                    },
                )
                .expect("state block identifiers resolve")
            },
        );

        assert_eq!(
            plan.replace_display_info().count(),
            1,
            "moved target replacement metadata must survive state-block suppression"
        );
        assert!(
            plan.effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Delete { id: delete_id, .. } if delete_id.as_ref() == &id)),
            "replacement Delete for moved target must not be suppressed"
        );

        let persisted_secret = PersistedValue::encode_provider_value(
            &Value::<carina_core::resource::NoPlaceholder>::Deferred(
                carina_core::resource::DeferredValue::Secret(
                    carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                        ConcreteValue::String("previously-secret".into()),
                    )),
                ),
            ),
            None,
        )
        .expect("persist previous secret marker");
        let mut existing =
            ResourceState::try_applied("s3.Bucket", "old_bucket", "awscc", "bucket-old-id")
                .expect("fixture identifier is non-empty")
                .with_attribute("bucket_name", serde_json::json!("old-name"))
                .with_attribute("comment", persisted_secret.as_json().clone());
        existing.dependency_bindings =
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "awscc",
                "s3.Bucket",
                "logs",
                None,
            )]);
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "bucket_name".to_string(),
                Value::Concrete(ConcreteValue::String("new-name".into())),
            )]),
        )
        .with_identifier("bucket-new-id");
        let applied_states = HashMap::from([(
            id.clone(),
            complete_create(applied_state, &sorted_resources[0]),
        )]);

        let state = build_state_after_apply(
            ApplyStateSave {
                state_file,
                sorted_resources: &sorted_resources,
                cumulative: &carina_core::test_utils::execution_checkpoint({
                    let mut result = carina_core::executor::ExecutionResult::empty();
                    result.managed_current =
                        (crate::managed_current_from_states(current_states.clone())).clone();
                    result.applied_states = applied_states.clone();
                    result
                }),
                plan: &plan,
                schemas: &schemas,
            },
            None,
        )
        .expect("moved replacement writeback should preserve the failed delete as deposed");

        let row = state
            .find_resource("awscc", "s3.Bucket", "new_bucket")
            .expect("moved target row should be persisted");
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("bucket-new-id")
        );
        assert_eq!(row.deposed.len(), 1);
        assert_eq!(row.deposed[0].identifier, "bucket-old-id");
        assert_eq!(row.deposed[0].provider_instance, None);
        carina_core::assert_differ_eq!(
            row.deposed[0].persisted_attributes().get("bucket_name"),
            carina_core::value::json_to_dsl_value(&serde_json::json!("old-name"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        let deposed_attributes = serde_json::to_value(row.deposed[0].persisted_attributes())
            .expect("serialize deposed attributes");
        assert_eq!(
            &deposed_attributes["comment"],
            persisted_secret.as_json(),
            "Move + Replace must use the source row as previous-hash authority when deposing the old generation",
        );
    }

    #[test]
    fn move_from_overlapping_desired_resource_still_errors() {
        let id = ResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        );
        let desired =
            Resource::with_provider("aws", "route53.Record", "validation_records[0]", None);
        let applied_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("new-record-id");
        let mut plan = Plan::new();
        plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
            carina_core::resource::ResolvedResourceId::new(id.clone()),
            carina_core::resource::ResolvedResourceId::new(ResourceId::with_provider_identity(
                "aws",
                "route53.Record",
                "validation_records[1]",
                None,
            )),
            None,
        )));
        let current_states = HashMap::new();
        let applied_states =
            HashMap::from([(id.clone(), complete_create(applied_state, &desired))]);
        let successfully_deleted = HashSet::new();
        let failed_refreshes = HashSet::new();
        let schemas = SchemaRegistry::new();

        let desired = resolved(desired.clone());
        let result = decompose(DecomposeInput {
            state_file: &StateFile::new(),
            sorted_resources: std::slice::from_ref(&desired),
            runtime_synthesized_resources: &[],
            managed_current: &current_states,
            applied_states: &applied_states,
            plan: &plan,
            successfully_deleted: &successfully_deleted,
            failed_refreshes: &failed_refreshes,
            schemas: &schemas,
        });
        let err = match result {
            Ok(_) => panic!("Move from-address cleanup must still collide with desired upsert"),
            Err(err) => err,
        };

        let AppError::WritebackConflict(error) = err else {
            panic!("overlapping writeback claims must retain their conflict: {err:?}");
        };
        let message = error.to_string();
        assert_eq!(
            message,
            WritebackConflict::UpsertCleanupOverlap { id }.to_string()
        );
    }
    #[test]
    fn review_4283_runtime_authored_name_survives_checkpoint_and_final_writeback() {
        let resource = resolved(
            Resource::with_provider("mock", "test.resource", "thing", None).with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("new-temp".into())),
            ),
        );
        let id = resource.id.clone();
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            PatternResourceSchema::new("test.resource")
                .attribute(
                    PatternAttributeSchema::optional("name", PatternAttributeType::string())
                        .create_only()
                        .build(),
                )
                .with_unique_name_attribute("name")
                .validate()
                .unwrap(),
        );
        let plan = Plan::new();
        let removals = explicit_removals_for_test(&plan);
        let inputs = ApplyStateSaveInputs::new_for_test(
            vec![resolved(Resource::with_provider(
                "mock",
                "test.resource",
                "template",
                None,
            ))],
            plan,
            schemas.clone(),
            None,
            removals,
        );
        let mut result = ExecutionResult::empty();
        result.runtime_synthesized_resources.push(resource);
        result.applied_states.insert(
            id.clone(),
            complete_create(
                applied_name_state(&id, "new-temp"),
                &result.runtime_synthesized_resources[0],
            ),
        );
        let (checkpoint, row_failures) = inputs
            .build_state(
                StateFile::new(),
                &carina_core::test_utils::execution_checkpoint(result.clone()),
            )
            .into_parts();
        assert!(row_failures.is_empty(), "{row_failures:?}");
        let (final_state, row_failures) = inputs
            .build_state(
                checkpoint.clone(),
                &carina_core::test_utils::execution_checkpoint(result.clone()),
            )
            .into_parts();
        assert!(row_failures.is_empty(), "{row_failures:?}");
        for state in [&checkpoint, &final_state] {
            let row = state.find_resource_for_id(&id).unwrap();
            assert!(row.name_overrides.is_empty());
            let desired = [
                Resource::with_provider("mock", "test.resource", "thing", None).with_attribute(
                    "name",
                    Value::Concrete(ConcreteValue::String("new-temp".into())),
                ),
            ];
            let next_plan = plan_after_writeback(&desired[0], state, &schemas);
            assert!(
                !next_plan.has_mutations(),
                "runtime naming must converge: {next_plan:?}"
            );
        }
    }
}

#[cfg(test)]
mod export_writeback_tests {
    use super::*;
    use carina_core::parser::{
        ExpandedInferredExportParam, InferredExportParam, ResolveExportBindingPhase,
    };
    use carina_core::resource::{
        ApplyTimeUnknown, AuthoredAccessPath, ConcreteValue, DeferredValue, InterpolationPart,
        NoPlaceholder, PartialReadMarker, PendingReRead, RelativeBindingName, Value,
    };
    use carina_state::{ResourceState, StateFile};

    fn export_param(
        name: &str,
        value: Value<NoPlaceholder, RelativeBindingName>,
    ) -> ExpandedInferredExportParam {
        InferredExportParam::<NoPlaceholder, RelativeBindingName>::for_test(
            name.to_string(),
            carina_core::static_type::ExportStaticType::Inferred(
                carina_core::static_type::StaticType::Unchecked(
                    carina_core::static_type::InferredUncheckedReason::NotInferable(
                        carina_core::static_type::NotInferableReason::SchemaUnavailable {
                            binding: "test fixture".to_string(),
                        },
                    ),
                ),
            ),
            Some(value),
        )
        .resolve_root_for_test()
    }

    fn resolve_export_parts(
        export_params: &[ExpandedInferredExportParam],
    ) -> (HashMap<String, PersistedExportValue>, Vec<SkippedExport>) {
        let state = StateFile::new();
        let post_apply_states = PostApplyStates::without_mutations(
            NoProviderWrites::for_test(),
            &[],
            &HashMap::new(),
            &DataSourceValues::empty(),
            &state,
            &carina_core::schema::SchemaRegistry::new(),
        );
        resolve_export_parts_with_states(export_params, &post_apply_states)
    }

    fn resolve_export_parts_with_states(
        export_params: &[ExpandedInferredExportParam],
        post_apply_states: &PostApplyStates,
    ) -> (HashMap<String, PersistedExportValue>, Vec<SkippedExport>) {
        let values = resolve_export_values_with_states(export_params, post_apply_states)
            .expect("post-apply export resolution should succeed");
        materialize_exports(&values)
            .expect("unresolved exports should be skipped, not abort writeback")
            .into_parts()
    }

    fn resolve_export_values_with_states(
        export_params: &[ExpandedInferredExportParam],
        post_apply_states: &PostApplyStates,
    ) -> Result<carina_core::validation::CheckedExportValues<ExpandedInferredExportParam>, AppError>
    {
        let checked = carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                carina_core::validation::check_export_values_pre_apply(
                    export_params,
                    &carina_core::binding_index::ResolvedBindings::default(),
                    session,
                    carina_core::parser::retained::ProjectedPhase::plan_context::<
                        carina_core::resource::NoPlaceholder,
                        carina_core::resource::AbsoluteBindingAddress,
                    >(
                        &carina_core::resource::knowledge::KnowledgeContext::plan(
                            &carina_core::binding_index::ResolvedBindings::default(),
                        ),
                    ),
                )
            },
        )
        .expect("test exports must pass the secret boundary");
        resolve_export_values_post_apply(ResolveExportValuesPostApplyInput {
            export_params: &checked,
            pre_resolve_compositions: &[],
            post_apply_states,
            remote_bindings: &LoadedUpstreamBindings::for_test(Default::default()),
            schemas: &carina_core::schema::SchemaRegistry::new(),
            wait_aliases: &[],
            provider_context: &carina_core::parser::LoadedProviderContext::empty_for_test(),
        })
    }

    fn dependent_resource(comment: &str) -> Resource {
        Resource::with_provider("mock", "test.resource", "d", None)
            .with_test_binding("d")
            .with_attribute(
                "comment",
                Value::Concrete(ConcreteValue::String(comment.into())),
            )
    }

    fn assert_dependent_export(post: &PostApplyStates, expected: &str) {
        let params = [export_param(
            "dc",
            Value::<NoPlaceholder, RelativeBindingName>::resource_ref("d", "comment", vec![]),
        )];
        let (exports, skipped) = resolve_export_parts_with_states(&params, post);
        assert!(skipped.is_empty());
        assert_eq!(exports["dc"].as_json(), &serde_json::json!(expected));
    }

    const SECRET_TOKEN: &str = "PXold9";

    fn saved_secret_export_fixture() -> (Resource, State<NoPlaceholder>, StateFile) {
        let resource = dependent_resource("configured");
        let observed = State::<NoPlaceholder>::existing(
            resource.id.clone(),
            HashMap::from([
                (
                    "comment".into(),
                    Value::Concrete(ConcreteValue::String(SECRET_TOKEN.into())),
                ),
                (
                    "name".into(),
                    Value::Concrete(ConcreteValue::String("public".into())),
                ),
            ]),
        )
        .with_identifier("d-id");
        let hash = format!("argon2-legacy:73616c74:{}", "ab".repeat(32));
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("test.resource", "d", "mock", "d-id")
                    .unwrap()
                    .with_attribute("comment", serde_json::json!({ "$secret": hash }))
                    .with_attribute("name", serde_json::json!("public")),
            )
            .unwrap();
        (resource, observed, state)
    }

    fn assert_saved_secret_export_rejected(post: &PostApplyStates) {
        let params = [export_param(
            "comment",
            Value::<NoPlaceholder, RelativeBindingName>::resource_ref("d", "comment", vec![]),
        )];
        let error = resolve_export_values_with_states(&params, post)
            .expect_err("saved secret export must be rejected")
            .to_string();
        assert!(!error.contains(SECRET_TOKEN));

        let params = [export_param(
            "name",
            Value::<NoPlaceholder, RelativeBindingName>::resource_ref("d", "name", vec![]),
        )];
        let (exports, skipped) = resolve_export_parts_with_states(&params, post);
        assert!(skipped.is_empty());
        assert_eq!(exports["name"].as_json(), &serde_json::json!("public"));
    }

    #[test]
    fn without_mutations_rejects_saved_secret_exports_and_preserves_public_siblings() {
        let (resource, observed, state) = saved_secret_export_fixture();
        let current = HashMap::from([(
            resource.id.clone(),
            Current::from_snapshot(observed.to_snapshot()),
        )]);
        let post = PostApplyStates::without_mutations(
            NoProviderWrites::for_test(),
            &[resource.into_value_snapshot()],
            &current,
            &DataSourceValues::empty(),
            &state,
            &SchemaRegistry::new(),
        );
        assert_saved_secret_export_rejected(&post);
    }

    #[test]
    fn from_execution_rejects_saved_secret_exports_and_preserves_public_siblings() {
        let (resource, observed, state) = saved_secret_export_fixture();
        let mut result = ExecutionResult::<ModuleSource>::empty();
        result.applied_states.insert(
            resource.id.clone(),
            Applied::Imported(observed.to_snapshot()),
        );
        let post = PostApplyStates::from_execution(
            &ExecutableDataSourceValues::empty(),
            &post_writeback_fixture(state, &result, &[resource.into_value_snapshot()]),
        );
        assert_saved_secret_export_rejected(&post);
    }

    #[test]
    fn completed_writes_export_provider_read_back_values() {
        let before = dependent_resource("alpha-id");
        let accepted = dependent_resource("beta-id");
        // Read-back normalization is authoritative even when the accepted
        // desired attributes differ from the provider's observation.
        let observed = State::<NoPlaceholder>::existing(
            before.id.clone(),
            HashMap::from([(
                "comment".to_string(),
                Value::Concrete(ConcreteValue::String("BETA-ID".into())),
            )]),
        )
        .with_identifier("d-id");
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::from_provider_state("test.resource", "d", "mock", &observed)
                    .unwrap(),
            )
            .unwrap();
        let outcomes = [
            Applied::Complete {
                state: observed.to_snapshot(),
                request: AcceptedRequest::from_create_permit_for_test(
                    &carina_core::test_utils::prepared_write::create_permit(&accepted),
                ),
            },
            Applied::Complete {
                state: observed.to_snapshot(),
                request: AcceptedRequest::from_update_permit_for_test(
                    &carina_core::test_utils::prepared_write::update_permit(
                        &accepted,
                        State::<NoPlaceholder>::existing(
                            before.id.clone(),
                            before.resolved_attributes(),
                        )
                        .with_identifier("d-id")
                        .to_snapshot(),
                        &["comment"],
                    ),
                ),
            },
            Applied::Observed(
                crate::fixture_identified_create(
                    accepted,
                    observed.attributes.clone().into_iter().collect(),
                    carina_core::provider::Sent::AllRequestAttributes,
                )
                .into(),
            ),
        ];
        for outcome in outcomes {
            let mut result = ExecutionResult::<ModuleSource>::empty();
            result.applied_states.insert(before.id.clone(), outcome);
            let post = PostApplyStates::from_execution(
                &ExecutableDataSourceValues::empty(),
                &post_writeback_fixture(
                    (state).clone(),
                    &result,
                    &[before.clone().into_value_snapshot()],
                ),
            );
            assert_dependent_export(&post, "BETA-ID");
        }
    }

    #[test]
    fn resources_without_completed_writes_export_observed_values() {
        let before = dependent_resource("alpha-id");
        let observed_desired = dependent_resource("beta-id");
        let observed = State::<NoPlaceholder>::existing(
            before.id.clone(),
            observed_desired.resolved_attributes(),
        )
        .with_identifier("d-id");
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::from_provider_state("test.resource", "d", "mock", &observed)
                    .unwrap(),
            )
            .unwrap();
        let outcomes = [
            None,
            Some(Applied::CreateInFlight(
                crate::fixture_in_flight_create_for_resource(
                    observed_desired,
                    "pending-token",
                    Some("d-id"),
                    carina_core::provider::Sent::AllRequestAttributes,
                ),
            )),
            Some(Applied::CreateOutcomeUnknown(
                crate::fixture_unknown_create_outcome(
                    &before.id,
                    carina_core::provider::ProviderError::api_error("outcome unknown"),
                ),
            )),
            Some(Applied::CreateEnded),
            Some(Applied::Imported(observed.to_snapshot())),
            Some(Applied::Moved {
                state: observed.to_snapshot(),
                from: ResolvedResourceId::new(before.id.clone()),
            }),
            Some(Applied::DataSource(observed.to_snapshot())),
            Some(Applied::WaitSnapshot(observed.to_snapshot())),
        ];
        let resources = [before.clone().into_value_snapshot()];
        for outcome in outcomes {
            let mut result = ExecutionResult::<ModuleSource>::empty();
            if let Some(outcome) = outcome {
                result.applied_states.insert(before.id.clone(), outcome);
            }
            let post = PostApplyStates::from_execution(
                &ExecutableDataSourceValues::empty(),
                &post_writeback_fixture((state).clone(), &result, &resources),
            );
            assert_dependent_export(&post, "beta-id");
        }
        let post = PostApplyStates::without_mutations(
            NoProviderWrites::for_test(),
            &resources,
            &HashMap::from([(
                before.id.clone(),
                Current::from_snapshot(observed.to_snapshot()),
            )]),
            &DataSourceValues::empty(),
            &state,
            &carina_core::schema::SchemaRegistry::new(),
        );
        assert_dependent_export(&post, "beta-id");
    }

    #[test]
    fn completed_write_does_not_publish_unobserved_desired_secrets() {
        let before = dependent_resource("alpha-id");
        let accepted = before.clone().with_attribute(
            "credentials",
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(indexmap::IndexMap::from([(
                    "token".to_string(),
                    Value::Deferred(DeferredValue::Secret(
                        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                            ConcreteValue::String("secret".into()),
                        )),
                    )),
                )])),
            )])),
        );
        let mut result = ExecutionResult::<ModuleSource>::empty();
        result.applied_states.insert(
            before.id.clone(),
            Applied::Complete {
                state: State::<NoPlaceholder>::existing(before.id.clone(), HashMap::new())
                    .with_identifier("d-id")
                    .to_snapshot(),
                request: AcceptedRequest::from_create_permit_for_test(
                    &carina_core::test_utils::prepared_write::create_permit(&accepted),
                ),
            },
        );
        let post = PostApplyStates::from_execution(
            &ExecutableDataSourceValues::empty(),
            &post_writeback_fixture(
                (StateFile::new()).clone(),
                &result,
                &[before.into_value_snapshot()],
            ),
        );
        let params = [export_param(
            "credentials",
            Value::<NoPlaceholder, RelativeBindingName>::resource_ref("d", "credentials", vec![]),
        )];
        let (exports, skipped) = resolve_export_parts_with_states(&params, &post);
        assert!(exports.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].name, "credentials");
    }

    #[test]
    fn partial_read_row_keeps_runtime_unknown_out_of_persisted_exports() {
        let id = ResourceId::with_provider_identity("mock", "test.Resource", "main", None);
        let provider_state =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("main-id");
        let mut row =
            ResourceState::from_provider_state("test.Resource", "main", "mock", &provider_state)
                .expect("partial-read fixture must encode");
        row = crate::fixture_resource_state_metadata(
            row,
            None,
            Some(PartialReadMarker::new(
                PendingReRead::incomplete(
                    "provider read after create did not return every attribute",
                ),
                std::collections::BTreeSet::from(["computed".to_string()]),
            )),
        );
        row.dependency_bindings =
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Resource",
                "upstream",
                None,
            )]);
        let mut state = StateFile::new();
        state
            .upsert_resource(row)
            .expect("partial-read fixture must be valid");

        let resource = Resource::with_provider("mock", "test.Resource", "main", None)
            .with_test_binding("instance");
        let reference = Value::<NoPlaceholder, RelativeBindingName>::resource_ref(
            "instance",
            "computed",
            vec![],
        );
        let export_params = [export_param("computed", reference.clone())];
        let checked = carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                carina_core::validation::check_export_values_pre_apply(
                    &export_params,
                    &carina_core::binding_index::ResolvedBindings::default(),
                    session,
                    carina_core::parser::retained::ProjectedPhase::plan_context::<
                        carina_core::resource::NoPlaceholder,
                        carina_core::resource::AbsoluteBindingAddress,
                    >(
                        &carina_core::resource::knowledge::KnowledgeContext::plan(
                            &carina_core::binding_index::ResolvedBindings::default(),
                        ),
                    ),
                )
            },
        )
        .expect("test export must pass the secret boundary");
        let post_apply_states = PostApplyStates::from_execution(
            &ExecutableDataSourceValues::empty(),
            &crate::commands::shared::state_writeback::post_writeback_fixture(
                (state).clone(),
                &ExecutionResult::<carina_core::resource::ModuleSource>::empty(),
                &[resource.into_value_snapshot()],
            ),
        );
        let current = post_apply_states
            .managed_current()
            .get(&id)
            .expect("partial-read row must be in the post-apply view");
        match current {
            Current::Absent(state) => panic!("partial-read row was classified absent: {state:?}"),
            Current::Present(present) => {
                assert!(matches!(
                    &present.state().partial_read,
                    Some(marker) if marker.missing_attributes().contains("computed")
                ));
                assert_eq!(
                    *present.state().dependency_bindings,
                    crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                        "mock",
                        "test.Resource",
                        "upstream",
                        None
                    )])
                );
            }
            Current::MissingIdentifier(state) => {
                panic!("partial-read row lost its identifier: {state:?}")
            }
            Current::CreateInFlight(pending) => {
                panic!("partial-read row unexpectedly remained in flight: {pending:?}")
            }
            Current::CreateOutcomeUnknown(unknown) => {
                panic!("partial-read row unexpectedly became outcome unknown: {unknown:?}")
            }
        }

        let values = resolve_export_values_post_apply(ResolveExportValuesPostApplyInput {
            export_params: &checked,
            pre_resolve_compositions: &[],
            post_apply_states: &post_apply_states,
            remote_bindings: &LoadedUpstreamBindings::for_test(Default::default()),
            schemas: &carina_core::schema::SchemaRegistry::new(),
            wait_aliases: &[],
            provider_context: &carina_core::parser::LoadedProviderContext::empty_for_test(),
        })
        .expect("post-apply export resolution should succeed");

        let carina_core::validation::CheckedExportValue::Resolved(parameter) =
            &values.as_slice()[0]
        else {
            panic!("partial read-back remains a pending export value");
        };
        assert!(matches!(
            parameter.value.as_ref().map(|value| value.as_value()),
            Some(Value::Deferred(DeferredValue::Unknown(
                ApplyTimeUnknown::PendingReRead(pending)
            ))) if pending == &PendingReRead::incomplete(
                "provider read after create did not return every attribute"
            )
        ));
        let (_, skipped) = materialize_exports(&values)
            .expect("unresolved export must be skippable")
            .into_parts();
        assert_eq!(skipped.len(), 1);
        assert_eq!(
            skipped[0].reason,
            "value not yet known (read after apply was incomplete: provider read after create did not return every attribute)"
        );
    }

    #[test]
    fn unresolved_export_is_skipped_without_dropping_resolved_exports() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let export_params = vec![
            export_param(
                "target_group_arn",
                Value::Deferred(DeferredValue::ResourceRef {
                    path: AuthoredAccessPath::with_fields(
                        "registry_publish",
                        "target_group",
                        vec!["arn".into()],
                    ),
                }),
            ),
            export_param(
                "ok_export",
                Value::Concrete(ConcreteValue::String("ok".into())),
            ),
        ];

        let (resolved, skipped) = resolve_export_parts(&export_params);

        assert_eq!(
            resolved.get("ok_export").map(PersistedExportValue::as_json),
            Some(&serde_json::json!("ok"))
        );
        assert!(
            !resolved.contains_key("target_group_arn"),
            "unresolved export must be omitted from resolved map"
        );
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].name, "target_group_arn");
        assert!(
            skipped[0]
                .reason
                .contains("registry_publish.target_group.arn"),
            "skip reason should name unresolved path, got: {:?}",
            skipped[0]
        );
        assert_eq!(
            render_skipped(color_mode, &skipped[0]),
            "  ! export target_group_arn not written: unresolved reference registry_publish.target_group.arn"
        );
    }

    #[test]
    fn multiple_unresolved_exports_are_skipped_in_export_order() {
        let export_params = vec![
            export_param(
                "first_missing",
                Value::Deferred(DeferredValue::ResourceRef {
                    path: AuthoredAccessPath::new("first", "id"),
                }),
            ),
            export_param(
                "ok_export",
                Value::Concrete(ConcreteValue::String("ok".into())),
            ),
            export_param(
                "second_missing",
                Value::Deferred(DeferredValue::ResourceRef {
                    path: AuthoredAccessPath::new("second", "id"),
                }),
            ),
        ];

        let (resolved, skipped) = resolve_export_parts(&export_params);

        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved.get("ok_export").map(PersistedExportValue::as_json),
            Some(&serde_json::json!("ok"))
        );
        assert_eq!(skipped.len(), 2);
        assert_eq!(skipped[0].name, "first_missing");
        assert_eq!(skipped[1].name, "second_missing");
    }

    #[test]
    fn unresolved_interpolation_export_is_skipped() {
        let export_params = vec![export_param(
            "template",
            Value::Deferred(DeferredValue::Interpolation(vec![
                InterpolationPart::Literal("x".into()),
                InterpolationPart::Expr(Value::Deferred(DeferredValue::ResourceRef {
                    path: AuthoredAccessPath::new("missing", "value"),
                })),
            ])),
        )];

        let (resolved, skipped) = resolve_export_parts(&export_params);

        assert!(resolved.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].name, "template");
        assert_eq!(skipped[0].reason, "unresolved interpolation");
    }

    #[test]
    fn unresolved_coalesce_export_is_skipped_without_dropping_resolved_exports() {
        let export_params = vec![
            export_param(
                "coalesced",
                Value::Deferred(DeferredValue::Coalesce {
                    value: Box::new(Value::Deferred(DeferredValue::ResourceRef {
                        path: AuthoredAccessPath::new("missing", "value"),
                    })),
                    default: Box::new(Value::Concrete(ConcreteValue::String("fallback".into()))),
                }),
            ),
            export_param(
                "ok_export",
                Value::Concrete(ConcreteValue::String("ok".into())),
            ),
        ];

        let (resolved, skipped) = resolve_export_parts(&export_params);

        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved.get("ok_export").map(PersistedExportValue::as_json),
            Some(&serde_json::json!("ok")),
        );
        assert!(!resolved.contains_key("coalesced"));
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].name, "coalesced");
        assert_eq!(skipped[0].reason, "unresolved coalesce expression");
        assert_eq!(
            render_skipped(crate::output_style::ColorMode::Plain, &skipped[0]),
            "  ! export coalesced not written: unresolved coalesce expression",
        );
    }

    #[test]
    fn unresolved_function_call_export_is_skipped() {
        let export_params = vec![export_param(
            "joined",
            Value::Deferred(DeferredValue::FunctionCall {
                name: carina_core::builtins::BuiltinFunction::join,
                args: vec![
                    Value::Concrete(ConcreteValue::String("-".into()))
                        .try_into()
                        .unwrap(),
                    Value::Concrete(ConcreteValue::List(vec![Value::Deferred(
                        DeferredValue::ResourceRef {
                            path: AuthoredAccessPath::new("missing", "value"),
                        },
                    )]))
                    .try_into()
                    .unwrap(),
                ],
                source_line: 0.into(),
            }),
        )];

        let (resolved, skipped) = resolve_export_parts(&export_params);

        assert!(resolved.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].name, "joined");
        assert_eq!(skipped[0].reason, "unresolved function call join(...)");
    }

    #[test]
    fn write_into_preserves_prior_skipped_exports_and_drops_orphans() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut state = StateFile::new();
        state.insert_export_json_for_test("ax", serde_json::json!("old-a"));
        state.insert_export_json_for_test("bx", serde_json::json!("old-b"));
        state.insert_export_json_for_test("orphan", serde_json::json!("old-orphan"));

        let skipped = ExportResolution {
            resolved: HashMap::from([(
                "ax".to_string(),
                serde_json::from_value(serde_json::json!("new-a")).unwrap(),
            )]),
            skipped: vec![SkippedExport {
                name: "bx".to_string(),
                reason: "unresolved reference b.name".to_string(),
            }],
        }
        .write_into(color_mode, &mut state);

        assert_eq!(skipped.len(), 1);
        assert_eq!(state.exports.len(), 2);
        assert_eq!(
            state.exports.get("ax").map(PersistedExportValue::as_json),
            Some(&serde_json::json!("new-a"))
        );
        assert_eq!(
            state.exports.get("bx").map(PersistedExportValue::as_json),
            Some(&serde_json::json!("old-b"))
        );
        assert!(!state.exports.contains_key("orphan"));
    }

    #[test]
    fn skipped_exports_failure_message_names_each_export() {
        let skipped = SkippedExports::from_names_for_test(&["role_arn", "policy_arn"]);

        assert_eq!(
            skipped.failure_message(),
            "2 exports not written to state: role_arn, policy_arn (see '! export ...' lines above).",
        );
    }
}

#[cfg(test)]
mod stage4_unknown_err_tests {
    use super::*;
    use carina_core::resource::{
        AccessPath, ApplyTimeUnknown, ConcreteValue, DeferredValue, Value,
    };
    use carina_core::value::{SerializationContext, SerializationError};

    /// RFC #2371 stage 4 contract pin: the persisted export encoder returns
    /// `Err(SerializationError::UnknownNotAllowed)` for `Value::Deferred(DeferredValue::Unknown)`.
    /// State files must never carry the variant (constraint b); a
    /// silent fallback would re-introduce v1 corruption.
    #[test]
    fn unknown_returns_err_from_persisted_export_encode() {
        let v = Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            carina_core::resource::PendingReRead::not_found(),
        )));
        let err = PersistedExportValue::encode(&v).unwrap_err();
        match err {
            SerializationError::UnknownNotAllowed {
                reason,
                context: SerializationContext::StateWriteback,
            } => {
                let ApplyTimeUnknown::PendingReRead(pending) = *reason else {
                    panic!("expected reread unknown");
                };
                assert_eq!(pending, carina_core::resource::PendingReRead::not_found());
            }
            other => {
                panic!("expected UnknownNotAllowed/PendingReRead/StateWriteback, got: {other:?}")
            }
        }
    }

    /// `Value::Deferred(DeferredValue::ResourceRef)` reaching apply-time export resolution
    /// is a resolver bug — surface as `UnresolvedResourceRef` instead
    /// of silently dropping the export. (#2385)
    #[test]
    fn resource_ref_returns_unresolved_err() {
        let v = Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::with_fields("net", "vpc", vec!["vpc_id".into()])
                .resolve_root_for_test(),
        });
        let err = PersistedExportValue::encode(&v).unwrap_err();
        assert!(
            matches!(
                &err,
                SerializationError::UnresolvedResourceRef {
                    path,
                    context: SerializationContext::StateWriteback,
                } if path == "net.vpc.vpc_id"
            ),
            "expected UnresolvedResourceRef/net.vpc.vpc_id/StateWriteback, got: {err:?}"
        );
    }

    #[test]
    fn coalesce_returns_unresolved_err() {
        let value = Value::Deferred(DeferredValue::Coalesce {
            value: Box::new(root_resource_ref("net", "optional", vec![])),
            default: Box::new(Value::Concrete(ConcreteValue::String("fallback".into()))),
        });
        let error = PersistedExportValue::encode(&value).unwrap_err();
        assert!(matches!(
            error,
            SerializationError::UnresolvedCoalesce {
                context: SerializationContext::StateWriteback,
            }
        ));
    }

    /// `Value::Deferred(DeferredValue::Interpolation)` reaching apply-time is a resolver /
    /// canonicalize bug — surface as `UnresolvedInterpolation`. (#2386)
    #[test]
    fn interpolation_returns_unresolved_err() {
        use carina_core::resource::InterpolationPart;
        let v = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("x".into()),
        ]));
        let err = PersistedExportValue::encode(&v).unwrap_err();
        assert!(
            matches!(
                &err,
                SerializationError::UnresolvedInterpolation {
                    context: SerializationContext::StateWriteback,
                }
            ),
            "expected UnresolvedInterpolation/StateWriteback, got: {err:?}"
        );
    }

    /// `Value::Deferred(DeferredValue::FunctionCall)` reaching apply-time is a resolver bug —
    /// surface as `UnresolvedFunctionCall`. (#2386)
    #[test]
    fn function_call_returns_unresolved_err() {
        let v = Value::Deferred(DeferredValue::FunctionCall {
            name: carina_core::builtins::BuiltinFunction::join,
            args: vec![],
            source_line: 0.into(),
        });
        let err = PersistedExportValue::encode(&v).unwrap_err();
        assert!(
            matches!(
                &err,
                SerializationError::UnresolvedFunctionCall {
                    name,
                    context: SerializationContext::StateWriteback,
                } if name == "join"
            ),
            "expected UnresolvedFunctionCall/join/StateWriteback, got: {err:?}"
        );
    }

    /// `Value::Deferred(DeferredValue::Secret)` must never be silently dropped. Export
    /// validation rejects it earlier, and this serialization boundary is the invariant
    /// backstop.
    #[test]
    fn secret_returns_an_error() {
        let v = Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("password".into()),
            )),
        ));
        let error = PersistedExportValue::encode(&v).expect_err("secret export must be rejected");
        assert!(
            matches!(
                error,
                SerializationError::SecretNotAllowed {
                    context: SerializationContext::StateWriteback,
                }
            ),
            "{error}",
        );
    }

    fn enum_shaped_user_map() -> Value {
        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
            "Enum".to_string(),
            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                (
                    "identity".to_string(),
                    Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                        (
                            "provider".to_string(),
                            Value::Concrete(ConcreteValue::String("aws".into())),
                        ),
                        (
                            "segments".to_string(),
                            Value::Concrete(ConcreteValue::List(vec![
                                Value::Concrete(ConcreteValue::String("ec2".into())),
                                Value::Concrete(ConcreteValue::String("Eip".into())),
                            ])),
                        ),
                        (
                            "kind".to_string(),
                            Value::Concrete(ConcreteValue::String("Domain".into())),
                        ),
                    ]))),
                ),
                (
                    "api_value".to_string(),
                    Value::Concrete(ConcreteValue::String("vpc".into())),
                ),
            ]))),
        )])))
    }

    #[test]
    fn enum_shaped_user_map_round_trips_through_attribute_and_export_writeback() {
        let value = enum_shaped_user_map();
        let id = ResourceId::with_provider_identity("mock", "test.Resource", "main", None);
        let state = State::<carina_core::resource::NoPlaceholder>::existing(
            id,
            HashMap::from([("payload".to_string(), value.clone())]),
        );
        let row = ResourceState::from_provider_state("test.Resource", "main", "mock", &state)
            .expect("attribute writeback succeeds");

        carina_core::assert_differ_eq!(
            row.persisted_attributes()
                .expect("row has applied attributes")
                .get("payload"),
            Some(value.to_snapshot())
        );

        let export_json = PersistedExportValue::encode(&value).expect("export writeback succeeds");
        let context =
            carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let admitted =
            carina_core::validation::deferred_types::with_session_for_test(&context, |session| {
                carina_core::upstream_exports::ResolvedUpstreamSource::for_test("upstream", None)
                    .decode_and_admit([("payload".into(), &export_json)], session)
            })
            .unwrap();
        carina_core::assert_differ_eq!(admitted.get("payload").cloned(), Some(value));
    }

    #[test]
    fn canonical_enum_serializes_as_typed_object() {
        let attr_type = carina_core::schema::CompiledAttributeType::enum_(
            carina_core::schema::TypeIdentity::new(Some("aws"), ["ec2", "Eip"], "Domain"),
            Some(vec!["vpc".to_string()]),
            Vec::new(),
            None,
            None,
        );
        let canonical = carina_core::resource::EnumValueResolver::new(&attr_type)
            .resolve_state_text("vpc")
            .unwrap();
        let v = Value::Concrete(ConcreteValue::CanonicalEnum(canonical));

        assert_eq!(
            PersistedExportValue::encode(&v).unwrap().as_json(),
            &serde_json::json!({
                "$enum": {
                    "identity": {
                        "provider": "aws",
                        "segments": ["ec2", "Eip"],
                        "kind": "Domain"
                    },
                    "api_value": "vpc"
                }
            })
        );
    }

    /// Malformed numeric exports fail before they can enter state bindings.
    #[test]
    fn overflowing_export_is_rejected_during_loading() {
        for json in ["1e999", "-1e999", "[1e999]", r#"{"nested":-1e999}"#] {
            let error = serde_json::from_str::<PersistedExportValue>(json).unwrap_err();
            assert!(error.to_string().contains("number out of range"), "{error}");
        }
    }
}
