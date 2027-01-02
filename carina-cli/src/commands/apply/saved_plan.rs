use carina_core::paths::ResolvedPath;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use carina_core::data_source_value::{DataSourceValue, DataSourceValues};
use carina_core::differ::{Orphan, Orphans, restore_current_move_source};
use carina_core::input_rules::{InputAdmissionFailure, InputCheckedPlan, InputTypeContext};
use carina_core::parser::{
    ExpandedInferredExportParam as InferredExportParam, ProviderContext, ResolvedProviderConfigs,
    SavedProviderConfigs,
};
type ExecutableSavedPlan = carina_core::saved_replay::AdmittedSavedPlanReplay;
use carina_core::provider::{
    HostProvider, PersistedAttributes, ProviderInstanceKey, ProviderRouter,
};
use carina_core::resource::{
    Current, DataSource, NoPlaceholder, ResolvedResourceId, Resource, ResourceId, SavedComposition,
    SavedDataSource, SavedModuleSource, SavedResource, SnapshotLeaf, SnapshotState as State, Value,
};
use carina_state::{RefreshRows, RefreshableCurrent, ResourceState, StateFile};

use super::{ApplyTarget, saved_plan_secret_rehydration_error};
use crate::commands::plan::{
    DecodedPlanFile, MovedOrigins, PlanSchemaReferences, PlanWaitBinding, PreparedPlanIdentityData,
    RecordedProviderArtifact, ReloadedCurrentStateEntry, ReloadedPlanFile, ResolvedProviderInputs,
    SavedPlanResource, UnresolvedReloadedPlanFile, UpstreamSource,
    prepare_plan_identity_and_provider_inputs, recorded_provider_artifacts,
};
use crate::commands::shared::managed_refresh::{ConfirmedNotFound, ManagedRefreshRead};
use crate::error::{
    AppError, SavedPlanProviderArtifactDifference, SavedPlanProviderArtifactMismatchError,
    SavedPlanProviderInstanceMismatchError, SavedPlanSchemaMismatchError,
};
use crate::wiring::{
    CheckedSavedPlanInputs, CompleteProviderLoad, ExpandedCanonicalResources, SavedPlanReplayMoves,
    StateBlockResolution, ValidatedConfig, WiringContext,
};

pub(super) type PlannedSecretHashes = HashMap<ResourceId, PersistedAttributes>;

fn verify_saved_plan_provider_instances(
    recorded: &BTreeSet<ProviderInstanceKey>,
    provider: &ProviderRouter,
    apply_target: ApplyTarget<'_>,
) -> Result<(), AppError> {
    let initialized = provider.provider_instances();
    if let Some(instance) = recorded.difference(&initialized).next() {
        return Err(AppError::SavedPlanProviderInstanceMismatch(Box::new(
            SavedPlanProviderInstanceMismatchError {
                instance: instance.clone(),
                replan_command: apply_target.replan_command().to_string(),
            },
        )));
    }
    Ok(())
}

fn planned_secret_hashes<D>(
    resources: &[Resource<
        SavedModuleSource,
        SnapshotLeaf,
        carina_core::resource::AbsoluteBindingAddress,
        D,
    >],
) -> PlannedSecretHashes {
    resources
        .iter()
        .filter(|resource| {
            resource
                .attributes
                .values()
                .any(carina_core::value::contains_redacted_secret)
        })
        .map(|resource| {
            (
                resource.id.clone(),
                PersistedAttributes::from_saved_plan_attributes(&resource.attributes),
            )
        })
        .collect()
}

pub(crate) type HistoricalResourceAddresses = MovedOrigins;

struct HistoricalStateVerifier<'a> {
    provider: &'a dyn HostProvider,
    actual_states: &'a mut HashMap<ResourceId, State>,
    verified_planned_states: &'a mut HashMap<ResourceId, State>,
    apply_target: ApplyTarget<'a>,
}

impl HistoricalStateVerifier<'_> {
    async fn verify(
        &mut self,
        id: &ResourceId,
        state: &State,
        loaded: &RefreshableCurrent,
    ) -> Result<Option<State>, AppError> {
        if !state
            .attributes
            .values()
            .any(carina_core::value::contains_redacted_secret)
        {
            return Ok(None);
        }

        if let Some(verified) = self.verified_planned_states.get(id) {
            return Ok(Some(verified.clone()));
        }

        // Orphans do not participate in ordinary drift reads. Read them here
        // because their historical secret still needs verification.
        if !self.actual_states.contains_key(id) {
            let target = loaded.read_target().ok_or_else(|| {
                AppError::Validation(format!(
                    "saved plan resource {id} has no valid provider identifier; create a new plan before applying"
                ))
            })?;
            let mut actual = crate::wiring::read_with_retry(self.provider, &target)
                .await
                .map_err(AppError::Provider)?;
            if !actual.exists {
                return Err(super::saved_plan_secret_orphan_vanished_error(
                    id.to_string(),
                    self.apply_target,
                ));
            }
            actual.id = id.clone();
            self.actual_states.insert(id.clone(), actual);
        }
        let actual = self.actual_states.get(id).ok_or_else(|| {
            super::saved_plan_secret_shape_error(id.to_string(), self.apply_target)
        })?;
        let verified = carina_core::value::rehydrate_state_secrets_from_plaintext(state, actual)
            .map_err(|error| saved_plan_secret_rehydration_error(error, self.apply_target))?;
        self.verified_planned_states
            .insert(id.clone(), verified.clone());
        Ok(Some(verified))
    }
}

/// Result of the one typed placeholder inventory performed after decoding.
///
/// Both payload fields are private. The parent apply module can inspect only
/// the metadata needed to select a backend; it cannot recover a raw
/// deserialized `PlanFile` and route it to execution.
pub(super) enum InspectedPlanFile {
    Verified(VerifiedPlanFile),
    NeedsSecretVerification(PendingPlanFile),
}

/// Decoded placeholder-free plan. It still cannot expose managed current
/// state until its in-flight markers are reconciled under the state lock.
pub(super) struct VerifiedPlanFile {
    plan_file: DecodedPlanFile,
    schema_references: PlanSchemaReferences,
}

impl InspectedPlanFile {
    pub(super) fn inspect(plan_file: DecodedPlanFile) -> Self {
        let schema_references = plan_file.referenced_schema_types();
        if plan_file.contains_redacted_secret_placeholders() {
            Self::NeedsSecretVerification(PendingPlanFile {
                plan_file,
                schema_references,
            })
        } else {
            Self::Verified(VerifiedPlanFile {
                plan_file,
                schema_references,
            })
        }
    }

    pub(super) fn provider_configs(&self) -> &SavedProviderConfigs {
        match self {
            Self::Verified(plan) => &plan.plan_file.provider_configs,
            Self::NeedsSecretVerification(plan) => &plan.plan_file.provider_configs,
        }
    }
}

/// Inspected saved plan bound to the provider-load state required by its
/// secret shape. The mismatched states (a secret plan with an unchecked load,
/// or a placeholder-free plan with checked current-config inputs) have no
/// representation.
pub(super) enum ProviderBoundPlanFile {
    Verified {
        plan: VerifiedPlanFile,
        providers: CompleteProviderLoad,
    },
    NeedsSecretVerification {
        plan: PendingPlanFile,
        providers: CheckedSavedPlanInputs,
    },
}

impl carina_core::name_override::AuthoredNameInputs for ProviderBoundPlanFile {
    type Source = SavedModuleSource;
    type Leaf = SnapshotLeaf;
    type Dependencies = ();
    fn authored_name_resources(
        &self,
    ) -> Vec<
        &Resource<
            SavedModuleSource,
            SnapshotLeaf,
            carina_core::resource::AbsoluteBindingAddress,
            (),
        >,
    > {
        let plan = match self {
            Self::Verified { plan, .. } => &plan.plan_file,
            Self::NeedsSecretVerification { plan, .. } => &plan.plan_file,
        };
        plan.sorted_resources.iter().collect()
    }
}

impl ProviderBoundPlanFile {
    pub(super) fn validate_locked_objects(
        &self,
        state: Option<&StateFile>,
        apply_target: ApplyTarget<'_>,
    ) -> Result<(), AppError> {
        let plan = match self {
            Self::Verified { plan, .. } => &plan.plan_file.plan,
            Self::NeedsSecretVerification { plan, .. } => &plan.plan_file.plan,
        };
        carina_core::planning_state::validate_saved_plan_objects(
            plan,
            &state.map(StateFile::planning_rows).unwrap_or_default(),
        )
        .map_err(|source| AppError::SavedPlanObjectsChanged {
            source: Box::new(source),
            replan_command: apply_target.replan_command().to_string(),
        })
    }

    pub(super) fn verified(plan: VerifiedPlanFile, providers: CompleteProviderLoad) -> Self {
        Self::Verified { plan, providers }
    }

    pub(super) fn needs_secret_verification(
        plan: PendingPlanFile,
        providers: CheckedSavedPlanInputs,
    ) -> Self {
        Self::NeedsSecretVerification { plan, providers }
    }

    pub(super) fn backend_config(&self) -> &crate::commands::plan::SavedBackendConfig {
        match self {
            Self::Verified { plan, .. } => &plan.plan_file.backend_config,
            Self::NeedsSecretVerification { plan, .. } => &plan.plan_file.backend_config,
        }
    }

    pub(super) fn state_lineage(&self) -> Option<&str> {
        match self {
            Self::Verified { plan, .. } => plan.plan_file.state_lineage.as_deref(),
            Self::NeedsSecretVerification { plan, .. } => plan.plan_file.state_lineage.as_deref(),
        }
    }

    pub(super) fn state_serial(&self) -> Option<u64> {
        match self {
            Self::Verified { plan, .. } => plan.plan_file.state_serial,
            Self::NeedsSecretVerification { plan, .. } => plan.plan_file.state_serial,
        }
    }

    pub(super) fn legacy_data_source_ids(&self) -> Vec<ResourceId> {
        let origins = match self {
            Self::Verified { plan, .. } => &plan.plan_file.data_source_origins,
            Self::NeedsSecretVerification { plan, .. } => &plan.plan_file.data_source_origins,
        };
        origins.iter().map(|source| source.id.clone()).collect()
    }

    pub(super) fn admit_names(
        self,
        state: Option<&StateFile>,
    ) -> Result<
        (
            carina_core::name_override::NameOverrideAdmitted<Self>,
            carina_core::name_override::NameOverrideCleanup,
        ),
        AppError,
    > {
        let plan = match &self {
            Self::Verified { plan, .. } => &plan.plan_file,
            Self::NeedsSecretVerification { plan, .. } => &plan.plan_file,
        };
        let moves = plan
            .plan
            .effects()
            .iter()
            .filter_map(|effect| match effect {
                carina_core::effect::UnresolvedSavedEffect::Move(move_edge) => {
                    Some(move_edge.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let projected = crate::wiring::ProjectedStateRead::from_pairs(state, &moves);
        carina_core::name_override::NameOverrideAdmitted::admit(self, &projected)
            .map_err(AppError::from)
    }

    pub(super) fn reload_in_flight_from_locked_state(
        admitted: carina_core::name_override::NameOverrideAdmitted<Self>,
        state_file: Option<&carina_state::StateFile>,
        project_dir: &ResolvedPath,
    ) -> Result<ReloadedProviderBoundPlanFile, AppError> {
        match admitted.into_inputs() {
            Self::Verified {
                plan:
                    VerifiedPlanFile {
                        plan_file,
                        schema_references,
                    },
                providers,
            } => plan_file
                .reload_in_flight_from_locked_state(state_file)
                .map(|plan_file| ReloadedProviderBoundPlanFile::Verified {
                    plan: ReloadedVerifiedPlanFile {
                        plan_file,
                        schema_references,
                    },
                    providers,
                })
                .map_err(|source| {
                    AppError::from_locked_state_reload(source, &project_dir.source_label())
                }),
            Self::NeedsSecretVerification {
                plan:
                    PendingPlanFile {
                        plan_file,
                        schema_references,
                    },
                providers,
            } => plan_file
                .reload_in_flight_from_locked_state(state_file)
                .map(
                    |plan_file| ReloadedProviderBoundPlanFile::NeedsSecretVerification {
                        plan: ReloadedPendingPlanFile {
                            plan_file,
                            schema_references,
                        },
                        providers,
                    },
                )
                .map_err(|source| {
                    AppError::from_locked_state_reload(source, &project_dir.source_label())
                }),
        }
    }

    #[cfg(test)]
    pub(super) fn for_test(
        plan: InspectedPlanFile,
        providers: CompleteProviderLoad,
        base_dir: &ResolvedPath,
    ) -> Result<Self, AppError> {
        match plan {
            InspectedPlanFile::Verified(plan) => Ok(Self::verified(plan, providers)),
            InspectedPlanFile::NeedsSecretVerification(plan) => {
                let unresolved = carina_core::parser::ParsedFile::default();
                let providers = providers.check_saved_plan_config_pair(
                    carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(
                        carina_core::parser::InferredFile::default(),
                    ),
                    carina_core::config_loader::UnresolvedConfigSnapshot::from_parsed(unresolved),
                    base_dir,
                    false,
                    &[],
                )?;
                Ok(Self::needs_secret_verification(plan, providers))
            }
        }
    }
}

/// Provider-bound saved-plan state after the only locked-state reload.
pub(super) enum ReloadedProviderBoundPlanFile {
    Verified {
        plan: ReloadedVerifiedPlanFile,
        providers: CompleteProviderLoad,
    },
    NeedsSecretVerification {
        plan: ReloadedPendingPlanFile,
        providers: CheckedSavedPlanInputs,
    },
}

/// Placeholder-free saved plan awaiting provider-schema verification.
pub(super) struct ReloadedVerifiedPlanFile {
    plan_file: UnresolvedReloadedPlanFile,
    schema_references: PlanSchemaReferences,
}

/// Proof that one saved plan's artifact identities and schemas were checked
/// against the borrowed provider context.
///
/// Its constructor is private to this module. Wiring can consume the proof,
/// but no other caller can manufacture a successful saved-plan transition.
pub(crate) struct SavedPlanArtifactsChecked<'context, T> {
    plan: T,
    context: std::marker::PhantomData<&'context WiringContext>,
}

impl<'context, T> SavedPlanArtifactsChecked<'context, T> {
    fn new(plan: T, _context: &'context WiringContext) -> Self {
        Self {
            plan,
            context: std::marker::PhantomData,
        }
    }

    pub(crate) fn into_plan(self) -> T {
        self.plan
    }
}

impl ReloadedVerifiedPlanFile {
    /// Consume a complete provider load and return the checked plan together
    /// with the only wiring value that can execute it.
    pub(super) fn verify_provider_load(
        self,
        providers: CompleteProviderLoad,
        apply_target: ApplyTarget<'_>,
    ) -> Result<ValidatedDesiredPlan, AppError> {
        let Self {
            plan_file,
            schema_references,
        } = self;
        let (plan, config) = providers.verify_saved_plan_artifacts(move |ctx| {
            check_loaded_providers(&plan_file, &schema_references, ctx, apply_target)?;
            let plan_file = plan_file
                .resolve_with_schemas(ctx.schemas())?
                .into_live_without_secrets()
                .map_err(|error| saved_plan_secret_rehydration_error(error, apply_target))?;
            Ok(SavedPlanArtifactsChecked::new(
                RehydratedPlanFile {
                    plan_file,
                    planned_secret_hashes: HashMap::new(),
                },
                ctx,
            ))
        })?;
        Ok(ValidatedDesiredPlan::without_current_config(plan, config))
    }
}

impl ReloadedPendingPlanFile {
    /// Verify artifacts against the complete load that already checked the
    /// current config, and return its retained canonical pair with the checked
    /// plan and executable wiring.
    pub(super) fn verify_provider_load(
        self,
        providers: CheckedSavedPlanInputs,
        apply_target: ApplyTarget<'_>,
    ) -> Result<
        (
            SchemaCheckedPendingPlanFile,
            ValidatedConfig<crate::wiring::CanonicalResourcePair<InferredExportParam>>,
        ),
        AppError,
    > {
        let Self {
            plan_file,
            schema_references,
        } = self;
        providers.verify_saved_plan_artifacts(move |ctx| {
            check_loaded_providers(&plan_file, &schema_references, ctx, apply_target)?;
            let plan_file = plan_file.resolve_with_schemas(ctx.schemas())?;
            Ok(SavedPlanArtifactsChecked::new(
                SchemaCheckedPendingPlanFile { plan_file },
                ctx,
            ))
        })
    }
}

/// Check artifact identities and schemas against the context borrowed by the
/// consuming wiring transition.
fn check_loaded_providers(
    plan_file: &UnresolvedReloadedPlanFile,
    schema_references: &PlanSchemaReferences,
    ctx: &WiringContext,
    apply_target: ApplyTarget<'_>,
) -> Result<(), AppError> {
    let recorded_artifacts = plan_file.provider_artifacts();
    let loaded_artifacts = recorded_provider_artifacts(ctx);
    let provider_names = recorded_artifacts
        .keys()
        .chain(loaded_artifacts.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    let providers = provider_names
        .into_iter()
        .filter_map(|provider| {
            let recorded = recorded_artifacts.get(&provider);
            let loaded = loaded_artifacts.get(&provider);
            if recorded == loaded {
                None
            } else {
                Some((
                    provider,
                    SavedPlanProviderArtifactDifference {
                        recorded: recorded.map(RecordedProviderArtifact::summary),
                        loaded: loaded.map(RecordedProviderArtifact::summary),
                    },
                ))
            }
        })
        .collect::<BTreeMap<_, _>>();
    if !providers.is_empty() {
        return Err(AppError::SavedPlanProviderArtifactMismatch(
            SavedPlanProviderArtifactMismatchError {
                providers,
                replan_command: apply_target.replan_command().to_string(),
            },
        ));
    }

    plan_file
        .verify_schema_fingerprints(schema_references, ctx.schemas())
        .map_err(
            |mismatch: crate::commands::plan::PlanSchemaFingerprintMismatch| {
                AppError::SavedPlanSchemaMismatch(SavedPlanSchemaMismatchError {
                    providers: mismatch.providers,
                    replan_command: apply_target.replan_command().to_string(),
                })
            },
        )?;
    carina_core::validation::admission::configuration::provider::validate_keys(
        plan_file.provider_configs().as_provider_configs(),
        &ctx.configuration_factories(),
    )
    .map_err(|error| {
        AppError::SavedPlanProviderConfiguration(Box::new(
            crate::error::SavedPlanProviderConfigurationError {
                error: Box::new(error),
                replan_command: apply_target.replan_command().to_string(),
            },
        ))
    })
}

/// Deserialized saved plan whose typed placeholders still need fresh desired
/// values. There is intentionally no accessor for the inner plan.
pub(super) struct PendingPlanFile {
    plan_file: DecodedPlanFile,
    schema_references: PlanSchemaReferences,
}

/// Reloaded saved plan whose desired secret placeholders still need fresh
/// source values.
pub(super) struct ReloadedPendingPlanFile {
    plan_file: UnresolvedReloadedPlanFile,
    schema_references: PlanSchemaReferences,
}

pub(super) struct ExpansionPriorStates {
    pub managed: HashMap<ResourceId, Current>,
    pub orphans: Orphans,
    pub already_refreshed: HashSet<ResourceId>,
}

fn saved_orphan_from_current(current: Current, row: &ResourceState) -> Orphan {
    let mut orphan = match current {
        Current::Absent(state) => {
            Orphan::absent(state, row.binding.clone(), row.directives().clone())
        }
        Current::Present(present) => {
            Orphan::present(present, row.binding.clone(), row.directives().clone())
        }
        Current::CreateInFlight(pending) => {
            Orphan::create_in_flight(pending, row.binding.clone(), row.directives().clone())
        }
        Current::CreateOutcomeUnknown(unknown) => {
            Orphan::create_outcome_unknown(unknown, row.binding.clone(), row.directives().clone())
        }
        Current::MissingIdentifier(state) => {
            Orphan::missing_identifier(state, row.binding.clone(), row.directives().clone())
        }
    };
    orphan.set_dependency_bindings(row.dependency_bindings.clone());
    orphan
}

/// Fresh source values whose managed-resource slice is proven to have crossed
/// the same deferred-`for` expansion seam as plan recording.
///
/// The fields are private and the production constructor consumes the opaque
/// [`ExpandedCanonicalResources`] witness, so a pending saved plan cannot be
/// verified accidentally against the parser's pre-expansion resource view.
pub(super) struct SavedPlanSecretCandidates {
    source: carina_core::paths::ResolvedPath,
    validated: ValidatedConfig<
        ExpandedCanonicalResources<carina_core::parser::ExpandedInferredExportParam>,
    >,
    provider_inputs: VerifiedSavedPlanProviderInputs,
}

/// Current source values are candidates for hash verification, never
/// construction configuration. Only verification can unwrap them.
pub(super) struct SavedPlanCurrentCandidates {
    inputs: ResolvedProviderInputs,
}

pub(super) async fn prepare_current_candidates(
    validated: &mut ValidatedConfig,
    state_file: &mut Option<StateFile>,
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
) -> Result<(SavedPlanCurrentCandidates, StateBlockResolution), AppError> {
    let PreparedPlanIdentityData {
        provider_inputs,
        state_blocks,
    } = prepare_plan_identity_and_provider_inputs(
        validated,
        state_file,
        base_dir,
        provider_context,
    )
    .await?;
    Ok((
        SavedPlanCurrentCandidates {
            inputs: provider_inputs,
        },
        state_blocks,
    ))
}

/// Only recorded values whose secret hashes have been verified can initialize
/// saved-plan providers or normalizers. Construction takes this owner rather
/// than the current source inputs.
pub(crate) struct VerifiedSavedPlanProviderInputs<S = SavedProviderConfigs<NoPlaceholder>> {
    configs: ResolvedProviderConfigs,
    saved: S,
}

/// The recorded values have moved into the live plan; construction retains
/// the same verified configuration projection.
pub(super) struct RehydratedProviderInputs;

impl VerifiedSavedPlanProviderInputs {
    fn from_recorded(
        saved: SavedProviderConfigs<NoPlaceholder>,
        apply_target: ApplyTarget<'_>,
    ) -> Result<Self, AppError> {
        let configs = ResolvedProviderConfigs::try_from(saved.clone()).map_err(|error| {
            AppError::SavedProviderConfig {
                error,
                replan_command: apply_target.replan_command().to_string(),
            }
        })?;
        Ok(Self { configs, saved })
    }

    pub(super) fn into_rehydrated(
        self,
    ) -> (
        SavedProviderConfigs<NoPlaceholder>,
        VerifiedSavedPlanProviderInputs<RehydratedProviderInputs>,
    ) {
        (
            self.saved,
            VerifiedSavedPlanProviderInputs {
                configs: self.configs,
                saved: RehydratedProviderInputs,
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn for_test(configs: ResolvedProviderConfigs) -> Self {
        let snapshot = SavedProviderConfigs::from(&configs);
        let saved = snapshot
            .rehydrate_secrets(&snapshot)
            .expect("resolved fixture configurations contain no unavailable secrets");
        Self { configs, saved }
    }
}

impl<S> VerifiedSavedPlanProviderInputs<S> {
    pub(crate) fn configs(&self) -> &ResolvedProviderConfigs {
        &self.configs
    }

    pub(super) async fn create_providers(
        &self,
        context: &WiringContext,
        plan: &carina_core::provider::ProviderPlan,
    ) -> Result<ProviderRouter, AppError> {
        crate::wiring::create_providers_from_configs_with_ctx(context, self, plan).await
    }

    pub(super) async fn create_normalizers(
        &self,
        context: &WiringContext,
        plan: &carina_core::provider::ProviderPlan,
    ) -> Result<carina_core::provider::NormalizerRouter, AppError> {
        crate::wiring::create_normalizers_from_configs_with_ctx(context, self, plan).await
    }
}

#[cfg(test)]
pub(super) struct TestSavedPlanSecretCandidates {
    parsed: carina_core::parser::ExpandedInferredFile,
    provider_inputs: ResolvedProviderInputs,
}

#[cfg(test)]
impl TestSavedPlanSecretCandidates {
    pub(super) fn parsed(&self) -> &carina_core::parser::ExpandedInferredFile {
        &self.parsed
    }

    pub(super) fn provider_inputs(&self) -> &ResolvedProviderInputs {
        &self.provider_inputs
    }
}

impl SavedPlanSecretCandidates {
    pub(super) fn from_expansion(
        validated: ValidatedConfig<
            ExpandedCanonicalResources<carina_core::parser::ExpandedInferredExportParam>,
        >,
        provider_inputs: VerifiedSavedPlanProviderInputs,
        source: carina_core::paths::ResolvedPath,
    ) -> Self {
        Self {
            source,
            validated,
            provider_inputs,
        }
    }

    #[cfg(test)]
    pub(super) fn from_test_parts(
        parsed: carina_core::parser::ExpandedInferredFile,
        provider_inputs: ResolvedProviderInputs,
    ) -> TestSavedPlanSecretCandidates {
        TestSavedPlanSecretCandidates {
            parsed,
            provider_inputs,
        }
    }
}

/// Schema-checked saved plan whose desired secret placeholders still need
/// verification against the current configuration.
pub(crate) struct SchemaCheckedPendingPlanFile {
    plan_file: ReloadedPlanFile<SnapshotLeaf>,
}

impl SchemaCheckedPendingPlanFile {
    pub(super) fn verify_provider_inputs(
        &self,
        candidates: SavedPlanCurrentCandidates,
        apply_target: ApplyTarget<'_>,
    ) -> Result<
        (
            VerifiedSavedPlanProviderInputs,
            crate::commands::plan::LoadedUpstreamBindings,
        ),
        AppError,
    > {
        let SavedPlanCurrentCandidates { inputs } = candidates;
        let (configs, remote_bindings) = inputs.into_parts();
        let fresh = SavedProviderConfigs::from(&configs);
        let saved = self
            .plan_file
            .provider_configs()
            .rehydrate_secrets(&fresh)
            .map_err(|error| saved_plan_secret_rehydration_error(error, apply_target))?;
        Ok((
            VerifiedSavedPlanProviderInputs::from_recorded(saved, apply_target)?,
            remote_bindings,
        ))
    }

    pub(super) fn verify_provider_instances(
        &self,
        provider: &ProviderRouter,
        apply_target: ApplyTarget<'_>,
    ) -> Result<(), AppError> {
        verify_saved_plan_provider_instances(
            self.plan_file.provider_instances(),
            provider,
            apply_target,
        )
    }

    /// Reconstruct the minimal plan-time prior-state view needed by
    /// deferred-`for` expansion. Saved snapshots have already crossed address
    /// reconciliation, so move targets are restored through their plan-minted
    /// move authority before the current configuration replays those moves.
    /// Unrelated managed snapshots contribute only their refreshed address,
    /// avoiding a deep clone of every saved state.
    pub(super) fn expansion_prior_states(
        &self,
        required_managed: &[Resource],
        replay_moves: &SavedPlanReplayMoves,
        state_file: &Option<StateFile>,
    ) -> Result<ExpansionPriorStates, AppError> {
        let required_managed: HashSet<&ResourceId> = required_managed
            .iter()
            .map(|resource| &resource.id)
            .collect();
        let plan = self.plan_file.plan();
        let moved_origins = MovedOrigins::from_plan(plan);
        let mut managed = HashMap::new();
        let mut orphans = Orphans::new();
        let mut already_refreshed = HashSet::new();
        for entry in self.plan_file.current_states() {
            let ReloadedCurrentStateEntry::Managed { id, current } = entry;
            let plan_origin = moved_origins.origin_for(id);
            let replay_origin = if plan_origin != id && replay_moves.replays_origin(plan_origin) {
                plan_origin
            } else {
                id
            };
            if !required_managed.contains(id) && !matches!(current.as_ref(), Current::Absent(_)) {
                // A post-expansion orphan was refreshed before plan recording.
                // Replaying its move from the restored origin must not make the
                // child refresh pass read the moved-to address a second time.
                already_refreshed.insert(id.clone());
            }
            if required_managed.contains(id) || plan_origin != id {
                let current = if replay_origin == id {
                    current.as_ref().clone()
                } else {
                    let authority = plan.move_authority(replay_origin, id).ok_or_else(|| {
                        AppError::Validation(format!(
                            "saved plan has no move authority from {replay_origin} to {id}"
                        ))
                    })?;
                    restore_current_move_source(current.as_ref().clone(), &authority)?
                };
                if replay_origin != id && replay_moves.replays_as_explicit_move(replay_origin) {
                    let row = state_file
                        .as_ref()
                        .and_then(|state_file| state_file.find_resource_for_id(replay_origin))
                        .ok_or_else(|| AppError::MoveSourceNotLoaded {
                            from: Box::new(ResolvedResourceId::new(replay_origin.clone())),
                            to: Box::new(ResolvedResourceId::new(id.clone())),
                        })?;
                    let key = ResolvedResourceId::with_provider_identity(
                        row.provider().to_owned(),
                        row.resource_type().to_owned(),
                        row.identity().clone(),
                        row.directives().provider_instance.clone(),
                    );
                    orphans.insert(key, saved_orphan_from_current(current, row));
                } else {
                    managed.insert(replay_origin.clone(), current);
                }
            } else if !matches!(current.as_ref(), Current::Absent(_)) {
                // Plan-time orphan refresh owns these addresses. Keep only
                // their ids: expansion needs the exclusion set, not a deep
                // clone of every unrelated saved state.
                already_refreshed.insert(id.clone());
            }
        }
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: distinct required IDs fill absent managed-current entries
        for id in required_managed {
            managed
                .entry((*id).clone())
                .or_insert_with(|| Current::absent((*id).clone()));
        }
        Ok(ExpansionPriorStates {
            managed,
            orphans,
            already_refreshed,
        })
    }

    pub(super) fn data_source_values(
        &self,
        data_sources: &[DataSource],
    ) -> Result<DataSourceValues, AppError> {
        super::data_source_values_from_saved_plan(data_sources, self.plan_file.data_source_values())
    }
    pub(super) fn verify_desired(
        self,
        candidates: SavedPlanSecretCandidates,
        apply_target: ApplyTarget<'_>,
    ) -> Result<
        (
            ValidatedDesiredPlan,
            VerifiedSavedPlanProviderInputs<RehydratedProviderInputs>,
        ),
        AppError,
    > {
        let planned_secret_hashes = planned_secret_hashes(self.plan_file.sorted_resources());
        let SavedPlanSecretCandidates {
            source,
            validated,
            provider_inputs,
        } = candidates;
        let (plan_file, provider_inputs) =
            super::rehydrate_desired_plan_file_with_verified_configs(
                self.plan_file,
                validated.resources().parsed(),
                provider_inputs,
                &source,
                apply_target,
                validated.context().provider_context(),
            )?;
        Ok((
            ValidatedDesiredPlan::with_current_config(
                DesiredPlanFile::NeedsHistoricalVerification(DesiredVerifiedPlanFile {
                    plan_file,
                    planned_secret_hashes,
                }),
                validated,
            ),
            provider_inputs,
        ))
    }
}

/// Common post-schema-check and desired-verification state. Historical
/// placeholders may still require provider reads before execution.
pub(super) enum DesiredPlanFile {
    Verified(RehydratedPlanFile),
    NeedsHistoricalVerification(DesiredVerifiedPlanFile),
}

enum SavedPlanExecutionConfig {
    WithoutCurrentConfig(Box<ValidatedConfig<()>>),
    WithCurrentConfig(Box<ValidatedConfig<ExpandedCanonicalResources<InferredExportParam>>>),
}

impl SavedPlanExecutionConfig {
    fn context(&self) -> &WiringContext {
        match self {
            Self::WithoutCurrentConfig(config) => config.context(),
            Self::WithCurrentConfig(config) => config.context(),
        }
    }
}

/// A desired saved plan bound to the exact validated provider context used
/// for artifact verification and, when needed, current-config validation.
pub(super) struct ValidatedDesiredPlan {
    plan: DesiredPlanFile,
    config: SavedPlanExecutionConfig,
}

impl ValidatedDesiredPlan {
    fn without_current_config(plan: RehydratedPlanFile, config: ValidatedConfig<()>) -> Self {
        Self {
            plan: DesiredPlanFile::Verified(plan),
            config: SavedPlanExecutionConfig::WithoutCurrentConfig(Box::new(config)),
        }
    }

    fn with_current_config(
        plan: DesiredPlanFile,
        config: ValidatedConfig<ExpandedCanonicalResources<InferredExportParam>>,
    ) -> Self {
        Self {
            plan,
            config: SavedPlanExecutionConfig::WithCurrentConfig(Box::new(config)),
        }
    }

    pub(super) fn context(&self) -> &WiringContext {
        self.config.context()
    }

    pub(super) fn provider_configs(&self) -> &SavedProviderConfigs<NoPlaceholder> {
        self.plan.provider_configs()
    }

    pub(super) fn provider_inputs(
        &self,
        apply_target: ApplyTarget<'_>,
    ) -> Result<VerifiedSavedPlanProviderInputs, AppError> {
        VerifiedSavedPlanProviderInputs::from_recorded(
            self.provider_configs().clone(),
            apply_target,
        )
    }

    pub(super) fn provider_plan(&self) -> carina_core::provider::ProviderPlan {
        match &self.plan {
            DesiredPlanFile::Verified(plan) => plan.plan_file.provider_plan(),
            DesiredPlanFile::NeedsHistoricalVerification(plan) => plan.plan_file.provider_plan(),
        }
    }

    pub(super) fn sorted_resources(&self) -> &[SavedPlanResource] {
        self.plan.sorted_resources()
    }

    pub(super) fn current_states(&self) -> &[ReloadedCurrentStateEntry] {
        self.plan.current_states()
    }

    pub(super) fn historical_resource_addresses(&self) -> HistoricalResourceAddresses {
        self.plan.historical_resource_addresses()
    }

    pub(super) fn verify_provider_instances(
        self,
        provider: ProviderRouter,
        apply_target: ApplyTarget<'_>,
    ) -> Result<InitializedDesiredPlan, AppError> {
        let recorded = match &self.plan {
            DesiredPlanFile::Verified(plan) => plan.plan_file.provider_instances(),
            DesiredPlanFile::NeedsHistoricalVerification(plan) => {
                plan.plan_file.provider_instances()
            }
        };
        verify_saved_plan_provider_instances(recorded, &provider, apply_target)?;
        Ok(InitializedDesiredPlan {
            plan: self,
            provider,
        })
    }

    async fn verify_historical(
        self,
        provider: &dyn HostProvider,
        actual_states: &mut HashMap<ResourceId, State>,
        verified_planned_states: &mut HashMap<ResourceId, State>,
        historical_addresses: &HistoricalResourceAddresses,
        apply_target: ApplyTarget<'_>,
    ) -> Result<ValidatedExecutablePlan, AppError> {
        let Self { plan, config } = self;
        let plan = plan
            .verify_historical(
                provider,
                actual_states,
                verified_planned_states,
                historical_addresses,
                apply_target,
                config.context().schemas(),
                config.context().runtime().color_mode(),
            )
            .await?;
        Ok(ValidatedExecutablePlan { plan, config })
    }
}

/// A desired saved plan whose recorded provider instances are all initialized.
pub(super) struct InitializedDesiredPlan {
    plan: ValidatedDesiredPlan,
    provider: ProviderRouter,
}

/// Authority for a Remove recorded without an absent current-state snapshot.
/// Only the saved-plan removal decode below can mint this routed witness.
pub(crate) struct RecordedSavedPlanRemoval {
    id: ResolvedResourceId,
}

impl RecordedSavedPlanRemoval {
    pub(crate) fn id(&self) -> &ResolvedResourceId {
        &self.id
    }
}

fn confirmed_saved_plan_absence(
    observed: ManagedRefreshRead,
    id: &ResourceId,
) -> Result<ConfirmedNotFound, AppError> {
    observed.not_found.ok_or_else(|| {
        let reason = if observed.value.exists {
            "the resource exists again"
        } else {
            "the state row changed since the plan: identifier or provider route differs"
        };
        AppError::Validation(format!(
            "Infrastructure drift detected for {}: {reason}; create a new plan before applying",
            id.human(),
        ))
    })
}

impl InitializedDesiredPlan {
    /// Decode recorded removals once. A non-absent snapshot executes as
    /// recorded; an absent snapshot needs a fresh read of the locked row.
    pub(super) async fn confirm_state_removals(
        &self,
        state_file: Option<&StateFile>,
    ) -> Result<crate::commands::shared::managed_refresh::ApplyStateRemovals, AppError> {
        use crate::commands::shared::managed_refresh::{
            ApplyStateRemovals, MissingStateRetirements, read_managed_observation,
        };
        let mut missing = MissingStateRetirements::default();
        let mut displaced_missing = MissingStateRetirements::default();
        let mut missing_readers = MissingStateRetirements::default();
        let mut recorded = Vec::new();
        let mut already_removed = Vec::new();
        let historical_addresses = self.historical_resource_addresses();
        let rows = carina_state::PreparedRows::from_state(
            state_file,
            &carina_state::ResolvedRemovedClaims::resolve(&[], None),
        )
        .refreshable;
        for effect in self.observation_plan().effects() {
            if let carina_core::effect::Effect::Create(resource) = effect
                && self.current_states().iter().any(|entry| {
                    let ReloadedCurrentStateEntry::Managed { id, current } = entry;
                    id == &resource.id && matches!(current.as_ref(), Current::Absent(_))
                })
                && let Some(target) = rows
                    .current(historical_addresses.origin_for(&resource.id))
                    .and_then(|row| row.read_target())
            {
                let observed = read_managed_observation(self.provider(), &target, state_file)
                    .await
                    .map_err(AppError::Provider)?;
                let evidence = confirmed_saved_plan_absence(observed, &resource.id)?;
                if historical_addresses.origin_for(&resource.id) == &resource.id {
                    displaced_missing.record(Some(evidence));
                } else {
                    // Moved absence releases readers without changing writeback.
                    missing_readers.record(Some(evidence));
                }
            }
            let carina_core::effect::Effect::Remove { id } = effect else {
                continue;
            };
            let automatic = self.current_states().iter().any(|entry| {
                let ReloadedCurrentStateEntry::Managed {
                    id: saved_id,
                    current,
                } = entry;
                saved_id == id.as_inner() && matches!(current.as_ref(), Current::Absent(_))
            });
            if !automatic {
                recorded.push(RecordedSavedPlanRemoval { id: id.clone() });
                continue;
            }
            if self
                .sorted_resources()
                .iter()
                .any(|resource| &resource.id == id.as_inner())
            {
                return Err(AppError::Validation(format!(
                    "Saved plan contains an automatic removal for configured resource {}; create a new plan before applying",
                    id.human(),
                )));
            }
            let row = state_file.and_then(|state| {
                state.find_resource(&id.provider, &id.resource_type, id.identity_str())
            });
            if row.is_none_or(|row| !row.has_current_instance()) {
                already_removed.push(id.clone());
                continue;
            }
            let target = rows.current(id.as_inner()).and_then(|row| row.read_target()).ok_or_else(|| {
                AppError::Validation(format!(
                    "Cannot confirm saved removal for {}: persisted lifecycle or provider route changed; create a new plan before applying",
                    id.human(),
                ))
            })?;
            let observed = read_managed_observation(self.provider(), &target, state_file)
                .await
                .map_err(AppError::Provider)?;
            let evidence = confirmed_saved_plan_absence(observed, id.as_inner())?;
            missing.record(Some(evidence));
        }
        let removals = ApplyStateRemovals::new(
            carina_state::ResolvedRemovedClaims::resolve(&[], None),
            missing,
        )
        .with_displaced_missing(displaced_missing)
        .with_missing_readers(missing_readers)
        .with_recorded_saved_plan_removals(recorded)
        .with_already_removed(already_removed);
        removals.validate(self.observation_plan().effects())?;
        Ok(removals)
    }

    pub(super) fn observation_plan(&self) -> &carina_core::plan::Plan<SavedModuleSource> {
        self.plan.plan.observation_plan()
    }
    pub(super) fn refresh_rows(&self) -> &RefreshRows {
        match &self.plan.plan {
            DesiredPlanFile::Verified(plan) => plan.plan_file.refresh_rows(),
            DesiredPlanFile::NeedsHistoricalVerification(plan) => plan.plan_file.refresh_rows(),
        }
    }
    pub(super) fn context(&self) -> &WiringContext {
        self.plan.context()
    }

    pub(super) fn sorted_resources(&self) -> &[SavedPlanResource] {
        self.plan.sorted_resources()
    }

    pub(super) fn current_states(&self) -> &[ReloadedCurrentStateEntry] {
        self.plan.current_states()
    }

    pub(super) fn historical_resource_addresses(&self) -> HistoricalResourceAddresses {
        self.plan.historical_resource_addresses()
    }

    pub(super) fn provider(&self) -> &ProviderRouter {
        &self.provider
    }

    pub(super) async fn verify_historical(
        self,
        actual_states: &mut HashMap<ResourceId, State>,
        verified_planned_states: &mut HashMap<ResourceId, State>,
        historical_addresses: &HistoricalResourceAddresses,
        apply_target: ApplyTarget<'_>,
    ) -> Result<InitializedExecutablePlan, AppError> {
        let Self { plan, provider } = self;
        let plan = plan
            .verify_historical(
                &provider,
                actual_states,
                verified_planned_states,
                historical_addresses,
                apply_target,
            )
            .await?;
        Ok(InitializedExecutablePlan { plan, provider })
    }
}

/// Executable saved plan retaining the initialized provider instances.
pub(super) struct InitializedExecutablePlan {
    plan: ValidatedExecutablePlan,
    provider: ProviderRouter,
}

impl InitializedExecutablePlan {
    pub(super) fn into_parts(self) -> (ValidatedExecutablePlan, ProviderRouter) {
        (self.plan, self.provider)
    }
}

impl std::ops::Deref for InitializedExecutablePlan {
    type Target = ExecutablePlanFile;

    fn deref(&self) -> &Self::Target {
        &self.plan
    }
}

/// Executable saved-plan payload retaining its validated configuration owner.
pub(super) struct ValidatedExecutablePlan {
    plan: ExecutablePlanFile,
    config: SavedPlanExecutionConfig,
}

impl ValidatedExecutablePlan {
    pub(super) fn context(&self) -> &WiringContext {
        self.config.context()
    }
}

impl std::ops::Deref for ValidatedExecutablePlan {
    type Target = ExecutablePlanFile;

    fn deref(&self) -> &Self::Target {
        &self.plan
    }
}

impl DesiredPlanFile {
    pub(super) fn provider_configs(&self) -> &SavedProviderConfigs<NoPlaceholder> {
        match self {
            Self::Verified(plan) => plan.provider_configs(),
            Self::NeedsHistoricalVerification(plan) => plan.provider_configs(),
        }
    }

    pub(super) fn sorted_resources(&self) -> &[SavedPlanResource] {
        match self {
            Self::Verified(plan) => plan.sorted_resources(),
            Self::NeedsHistoricalVerification(plan) => plan.sorted_resources(),
        }
    }

    pub(super) fn current_states(&self) -> &[ReloadedCurrentStateEntry] {
        match self {
            Self::Verified(plan) => plan.current_states(),
            Self::NeedsHistoricalVerification(plan) => plan.current_states(),
        }
    }

    pub(super) fn historical_resource_addresses(&self) -> HistoricalResourceAddresses {
        let plan = match self {
            Self::Verified(plan) => plan.plan(),
            Self::NeedsHistoricalVerification(plan) => plan.plan_file.plan(),
        };
        MovedOrigins::from_plan(plan)
    }

    pub(super) fn observation_plan(&self) -> &carina_core::plan::Plan<SavedModuleSource> {
        match self {
            Self::Verified(plan) => plan.plan(),
            Self::NeedsHistoricalVerification(plan) => plan.plan_file.plan(),
        }
    }

    /// Complete historical secret verification and mint the sole executable
    /// saved-plan capability while retaining the schema-check proof.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn verify_historical(
        self,
        provider: &dyn HostProvider,
        actual_states: &mut HashMap<ResourceId, State>,
        verified_planned_states: &mut HashMap<ResourceId, State>,
        historical_addresses: &HistoricalResourceAddresses,
        apply_target: ApplyTarget<'_>,
        schemas: &carina_core::schema::SchemaRegistry,
        color_mode: crate::output_style::ColorMode,
    ) -> Result<ExecutablePlanFile, AppError> {
        let mut plan = match self {
            Self::Verified(plan) => plan,
            Self::NeedsHistoricalVerification(plan) => {
                plan.verify_historical(
                    provider,
                    actual_states,
                    verified_planned_states,
                    historical_addresses,
                    apply_target,
                )
                .await?
            }
        };
        plan.plan_file
            .plan_mut()
            .rebase_ignored_update_sources(actual_states);
        let RehydratedPlanFile {
            plan_file,
            planned_secret_hashes,
        } = plan;
        let plan_file = plan_file
            .try_map_plan(|draft| draft.admit(schemas))
            .map_err(|error| match error {
                carina_core::plan::PlanAdmissionError::DeleteCycles(cycles) => {
                    crate::commands::shared::plan_errors::render_plan_errors(
                        color_mode,
                        &cycles.into_plan_errors(),
                        apply_target.source_dir(),
                    )
                }
                carina_core::plan::PlanAdmissionError::KeptDeleteCycles(cycles) => {
                    crate::commands::shared::plan_errors::render_plan_errors(
                        color_mode,
                        &cycles.into_plan_errors(),
                        apply_target.source_dir(),
                    )
                }
                error @ carina_core::plan::PlanAdmissionError::Replacement(_) => error.into(),
            })?;
        Ok(ExecutablePlanFile {
            plan: RehydratedPlanFile {
                plan_file,
                planned_secret_hashes,
            },
        })
    }
}

/// A saved plan whose source-derived desired values and provider
/// configuration have been verified. Historical placeholders may still need
/// fresh provider reads, so this type deliberately cannot reach the executor.
pub(super) struct DesiredVerifiedPlanFile {
    plan_file: ReloadedPlanFile,
    planned_secret_hashes: PlannedSecretHashes,
}

impl DesiredVerifiedPlanFile {
    pub(super) fn provider_configs(&self) -> &SavedProviderConfigs<NoPlaceholder> {
        self.plan_file.provider_configs()
    }

    pub(super) fn sorted_resources(&self) -> &[SavedPlanResource] {
        self.plan_file.sorted_resources()
    }

    pub(super) fn current_states(&self) -> &[ReloadedCurrentStateEntry] {
        self.plan_file.current_states()
    }

    /// Verify every historical placeholder against a fresh provider read and
    /// return the rehydrated payload to the outer executor-gate transition.
    async fn verify_historical(
        mut self,
        provider: &dyn HostProvider,
        actual_states: &mut HashMap<ResourceId, State>,
        verified_planned_states: &mut HashMap<ResourceId, State>,
        historical_addresses: &HistoricalResourceAddresses,
        apply_target: ApplyTarget<'_>,
    ) -> Result<RehydratedPlanFile, AppError> {
        let mut redacted_states = HashMap::new();
        for entry in self.plan_file.current_states() {
            let ReloadedCurrentStateEntry::Managed { id, current } = entry;
            match current.as_ref() {
                carina_core::resource::Current::Absent(state) => {
                    redacted_states.insert(id.clone(), state.state().clone());
                }
                carina_core::resource::Current::Present(present) => {
                    redacted_states.insert(id.clone(), present.state().clone());
                }
                carina_core::resource::Current::CreateInFlight(_pending) => {}
                carina_core::resource::Current::CreateOutcomeUnknown(_unknown) => {}
                carina_core::resource::Current::MissingIdentifier(state) => {
                    redacted_states.insert(id.clone(), state.state().clone());
                }
            }
        }
        for saved in self.plan_file.data_source_values() {
            if let DataSourceValue::Read(state) = &saved.value {
                redacted_states.insert(saved.id.clone(), state.as_ref().clone());
            }
        }
        {
            let refresh_rows = self.plan_file.refresh_rows().clone();
            let data_source_refresh_rows = self.plan_file.data_source_refresh_rows().clone();
            let mut verifier = HistoricalStateVerifier {
                provider,
                actual_states,
                verified_planned_states,
                apply_target,
            };
            for entry in self.plan_file.current_states_mut() {
                let ReloadedCurrentStateEntry::Managed { id, current } = entry;
                let Some(loaded) = refresh_rows.current(historical_addresses.origin_for(id)) else {
                    continue;
                };
                let verified = match current.as_ref() {
                    carina_core::resource::Current::Absent(state) => {
                        verifier.verify(id, state.state(), &loaded).await?
                    }
                    carina_core::resource::Current::Present(present) => {
                        verifier.verify(id, present.state(), &loaded).await?
                    }
                    carina_core::resource::Current::CreateInFlight(_pending) => None,
                    carina_core::resource::Current::CreateOutcomeUnknown(_unknown) => None,
                    carina_core::resource::Current::MissingIdentifier(state) => {
                        verifier.verify(id, state.state(), &loaded).await?
                    }
                };
                if let Some(verified) = verified
                    && let Some(mut state) = current.state_bearing_mut()
                {
                    *state.attributes_mut() = verified.attributes;
                }
            }
            for saved in self.plan_file.data_source_values_mut() {
                if let DataSourceValue::Read(state) = &mut saved.value {
                    let Some(loaded) = data_source_refresh_rows.current(&saved.id) else {
                        continue;
                    };
                    if let Some(verified) = verifier.verify(&saved.id, state, &loaded).await? {
                        **state = verified;
                    }
                }
            }
        }
        let rehydrated_plan = self
            .plan_file
            .plan()
            .rehydrate_historical(&redacted_states, verified_planned_states)
            .map_err(|error| saved_plan_secret_rehydration_error(error, apply_target))?;
        *self.plan_file.plan_mut() = rehydrated_plan;

        Ok(RehydratedPlanFile {
            plan_file: self.plan_file,
            planned_secret_hashes: self.planned_secret_hashes,
        })
    }
}

/// A saved plan that has crossed both typed secret-verification boundaries.
///
/// This is still not executable: the schema-checked [`DesiredPlanFile`]
/// transition is the only path that can wrap it in [`ExecutablePlanFile`].
pub(crate) struct RehydratedPlanFile<P = carina_core::saved_replay::SavedPlanReplay> {
    plan_file: ReloadedPlanFile<NoPlaceholder, P>,
    planned_secret_hashes: PlannedSecretHashes,
}

impl<P> RehydratedPlanFile<P> {
    fn plan(&self) -> &P {
        self.plan_file.plan()
    }

    fn provider_configs(&self) -> &SavedProviderConfigs<NoPlaceholder> {
        self.plan_file.provider_configs()
    }

    fn sorted_resources(&self) -> &[SavedPlanResource] {
        self.plan_file.sorted_resources()
    }

    fn planned_secret_hashes(&self) -> &PlannedSecretHashes {
        &self.planned_secret_hashes
    }

    fn unresolved_resources(&self) -> &[SavedResource] {
        self.plan_file.unresolved_resources()
    }

    fn compositions(&self) -> &[SavedComposition<NoPlaceholder>] {
        self.plan_file.compositions()
    }

    fn data_sources(&self) -> &[SavedDataSource] {
        self.plan_file.data_sources()
    }

    fn data_source_origins(&self) -> &[SavedDataSource] {
        self.plan_file.data_source_origins()
    }

    fn data_source_values(&self) -> &[crate::commands::plan::SavedDataSourceValue] {
        self.plan_file.data_source_values()
    }

    fn current_states(&self) -> &[ReloadedCurrentStateEntry] {
        self.plan_file.current_states()
    }

    fn upstream_snapshot(&self) -> &BTreeMap<String, BTreeMap<String, Value>> {
        self.plan_file.upstream_snapshot()
    }

    fn upstream_sources(&self) -> &[UpstreamSource] {
        self.plan_file.upstream_sources()
    }

    fn wait_bindings(&self) -> &[PlanWaitBinding] {
        self.plan_file.wait_bindings()
    }
}

/// Provider- and secret-verified effects awaiting input re-admission.
/// Construction is private to [`DesiredPlanFile::verify_historical`].
pub(super) struct ExecutablePlanFile {
    plan: RehydratedPlanFile<ExecutableSavedPlan>,
}

impl ExecutablePlanFile {
    pub(super) fn check_inputs(
        &self,
        schemas: &carina_core::schema::SchemaRegistry,
        current: &HashMap<ResourceId, Current>,
        types: &InputTypeContext<SavedModuleSource>,
        readers: &carina_core::live_readers::LiveReaders,
    ) -> Result<InputCheckedExecutablePlanFile<'_>, InputAdmissionFailure<SavedModuleSource>> {
        let plan = self
            .plan()
            .check_inputs_with_types(schemas, current, types, readers)?;
        Ok(InputCheckedExecutablePlanFile {
            plan_file: self,
            plan,
        })
    }

    pub(super) fn reloaded_plan_file(
        &self,
    ) -> &ReloadedPlanFile<NoPlaceholder, ExecutableSavedPlan> {
        &self.plan.plan_file
    }

    pub(super) fn plan(&self) -> &ExecutableSavedPlan {
        self.plan.plan()
    }

    pub(super) fn sorted_resources(&self) -> &[SavedPlanResource] {
        self.plan.sorted_resources()
    }

    pub(super) fn planned_secret_hashes(&self) -> &PlannedSecretHashes {
        self.plan.planned_secret_hashes()
    }

    pub(super) fn unresolved_resources(&self) -> &[SavedResource] {
        self.plan.unresolved_resources()
    }

    pub(super) fn compositions(&self) -> &[SavedComposition<NoPlaceholder>] {
        self.plan.compositions()
    }

    pub(super) fn data_sources(&self) -> &[SavedDataSource] {
        self.plan.data_sources()
    }

    pub(super) fn data_source_origins(&self) -> &[SavedDataSource] {
        self.plan.data_source_origins()
    }

    pub(super) fn data_source_values(&self) -> &[crate::commands::plan::SavedDataSourceValue] {
        self.plan.data_source_values()
    }

    pub(super) fn current_states(&self) -> &[ReloadedCurrentStateEntry] {
        self.plan.current_states()
    }

    pub(super) fn upstream_snapshot(&self) -> &BTreeMap<String, BTreeMap<String, Value>> {
        self.plan.upstream_snapshot()
    }

    pub(super) fn upstream_sources(&self) -> &[UpstreamSource] {
        self.plan.upstream_sources()
    }

    pub(super) fn wait_bindings(&self) -> &[PlanWaitBinding] {
        self.plan.wait_bindings()
    }
}

/// Executor capability retaining both verification of this exact saved file
/// and the non-serializable input witness rebuilt under the apply lock.
pub(super) struct InputCheckedExecutablePlanFile<'a> {
    plan_file: &'a ExecutablePlanFile,
    plan: InputCheckedPlan<SavedModuleSource>,
}

impl InputCheckedExecutablePlanFile<'_> {
    pub(super) fn plan(&self) -> &InputCheckedPlan<SavedModuleSource> {
        &self.plan
    }
}

impl std::ops::Deref for InputCheckedExecutablePlanFile<'_> {
    type Target = ExecutablePlanFile;

    fn deref(&self) -> &Self::Target {
        self.plan_file
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    #[cfg(test)]
    use std::path::Path;

    use carina_core::data_source_value::DataSourceValue;
    use carina_core::effect::Effect;
    use carina_core::parser::{ExpandedProviderConfig, ProviderConfig};
    #[cfg(test)]
    use carina_core::plan::Plan;
    use carina_core::provider::{BoxFuture, ProviderFactory, ProviderResult};
    use carina_core::resource::{
        BindingAddress, ConcreteValue, Current, DataSource, DeferredValue, NoPlaceholder,
        ResolvedResourceId, Resource, ResourceId, State, Value,
    };
    use carina_state::{ResourceState, StateFile};

    use super::{
        DesiredVerifiedPlanFile, HistoricalResourceAddresses, InspectedPlanFile,
        ReloadedVerifiedPlanFile, SchemaCheckedPendingPlanFile, VerifiedPlanFile,
    };
    use crate::commands::apply::ApplyTarget;
    use crate::commands::plan::{
        CurrentStateEntry, PlanFile, PlanFileContents, RecordedProviderArtifact,
        SavedDataSourceValue, SavedManagedCurrent,
    };
    use crate::error::AppError;
    use crate::wiring::{
        LoadedProviderFactory, ProviderLoad, SavedPlanReplayMoves, ValidatedConfig,
    };

    struct ArtifactFactory {
        name: &'static str,
    }

    impl ProviderFactory for ArtifactFactory {
        fn name(&self) -> &str {
            self.name
        }

        fn display_name(&self) -> &str {
            "Saved-plan artifact test provider"
        }

        fn validate_config(
            &self,
            _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
            _session: &carina_core::provider::ProviderValidationInputs,
        ) -> ProviderResult<()> {
            Ok(())
        }

        fn create_provider(
            &self,
            _config: &carina_core::provider::ProviderSession,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
            Box::pin(async {
                Ok(carina_core::provider::UnboundProvider::new(Box::new(
                    carina_provider_mock::ConfiguredBuiltinMock::new(
                        carina_provider_mock::MockBehavior::default(),
                        carina_provider_mock::MockScope::memory(),
                    )
                    .create_provider()
                    .into_inner_for_test(),
                )
                    as Box<dyn carina_core::provider::Provider>))
            })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                Default::default(),
                Vec::new(),
            )
            .unwrap()
        }

        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            Vec::new()
        }
    }

    fn provider_config<B: BindingAddress>(name: &str) -> ProviderConfig<NoPlaceholder, B> {
        ProviderConfig {
            name: name.to_string(),
            source: Some(format!("file://{name}.wasm").parse().unwrap()),
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
            attributes: Default::default(),
            default_tags: Default::default(),
        }
    }

    fn remote_provider_config<B: BindingAddress>(
        name: &str,
        source: &str,
    ) -> ProviderConfig<NoPlaceholder, B> {
        ProviderConfig {
            source: Some(source.parse().unwrap()),
            ..provider_config(name)
        }
    }

    fn wasm_context(name: &'static str, bytes: &[u8]) -> ValidatedConfig<()> {
        ValidatedConfig::for_test(
            &crate::test_support::TestCommandRuntime::new(),
            (),
            vec![LoadedProviderFactory::for_test_with_bytes(
                Box::new(ArtifactFactory { name }),
                bytes,
            )],
            &[provider_config(name)],
        )
    }

    fn wasm_load(name: &'static str, bytes: &[u8]) -> ProviderLoad {
        ProviderLoad::for_test(
            &crate::test_support::TestCommandRuntime::new(),
            vec![LoadedProviderFactory::for_test_with_bytes(
                Box::new(ArtifactFactory { name }),
                bytes,
            )],
            &[provider_config(name)],
        )
    }

    fn builtin_context() -> ValidatedConfig<()> {
        ValidatedConfig::from_factories_for_test(
            &crate::test_support::TestCommandRuntime::new(),
            (),
            Vec::new(),
            &[],
        )
    }

    fn builtin_load() -> ProviderLoad {
        ProviderLoad::for_test_with_provider_phase::<
            carina_core::resource::NoPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
        >(
            &crate::test_support::TestCommandRuntime::new(),
            Vec::new(),
            &[],
        )
    }

    fn saved_provider_configs(
        configs: Vec<ExpandedProviderConfig>,
    ) -> carina_core::parser::SavedProviderConfigs {
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers = configs;
        let resolved = carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .expect("test provider configs must resolve");
        carina_core::parser::SavedProviderConfigs::from(&resolved)
    }

    fn empty_plan_contents(provider_configs: Vec<ExpandedProviderConfig>) -> PlanFileContents {
        PlanFileContents {
            version: PlanFile::CURRENT_VERSION,
            carina_version: "test".to_string(),
            timestamp: "2026-10-28T00:00:00Z".to_string(),
            source_path: carina_core::paths::PersistedPath::new("main.crn").unwrap(),
            source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
            state_lineage: None,
            state_serial: None,
            provider_configs: saved_provider_configs(provider_configs),
            backend_config: crate::commands::plan::SavedBackendConfig::default(),
            plan: carina_core::plan::SnapshotPlan::default(),
            sorted_resources: Vec::new(),
            sorted_value_destroy_dependencies: Vec::new(),
            sorted_explicit_destroy_dependencies: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: Vec::new(),
            data_source_origins: Vec::new(),
            data_source_values: Vec::new(),
            current_states: Vec::new(),
            upstream_snapshot: Default::default(),
            upstream_sources: Vec::new(),
            wait_bindings: Vec::new(),
        }
    }

    fn plan_recorded_with<R>(
        ctx: &ValidatedConfig<R>,
        provider_configs: Vec<ExpandedProviderConfig>,
    ) -> PlanFile {
        empty_plan_contents(provider_configs)
            .record_for_test(ctx, Vec::new())
            .expect("test plan provider evidence must be valid")
    }

    fn apply_target() -> ApplyTarget<'static> {
        ApplyTarget::SavedPlan {
            plan_file: Path::new("reviewed-plan.json"),
            source_dir: Path::new("."),
        }
    }

    fn reloaded(plan: PlanFile) -> ReloadedVerifiedPlanFile {
        let InspectedPlanFile::Verified(VerifiedPlanFile {
            plan_file,
            schema_references,
        }) = InspectedPlanFile::inspect(plan.decode_for_test())
        else {
            panic!("artifact fixture unexpectedly contains secret placeholders")
        };
        ReloadedVerifiedPlanFile {
            plan_file: plan_file
                .reload_in_flight_from_locked_state(None)
                .expect("reload saved plan"),
            schema_references,
        }
    }

    fn named_instance_plan() -> PlanFile {
        let context = wasm_context("mock", b"artifact A");
        let mut config = provider_config("mock");
        config.binding = Some("east".to_string());
        plan_recorded_with(&context, vec![config])
    }

    fn named_instance_router(bindings: &[&str]) -> carina_core::provider::ProviderRouter {
        let mut router = carina_core::provider::ProviderRouter::new();
        for binding in bindings {
            router.add_provider_instance(
                carina_core::provider::ProviderInstanceKey::new(
                    "mock",
                    Some((*binding).to_string()),
                ),
                crate::provider_text_fixtures::initialized(
                    carina_core::test_utils::provider_text::idle_provider(),
                ),
            );
        }
        router
    }

    #[tokio::test]
    async fn saved_plan_absent_read_with_changed_row_reports_identifier_or_route_drift() {
        let id = ResourceId::with_provider_identity("mock", "test.resource", "r", None);
        let target = crate::test_support::refresh_target(
            &id,
            &carina_core::provider::AppliedIdentifier::new("r-id").unwrap(),
        );
        for behavior in [
            carina_provider_mock::MockBehavior::default(),
            carina_provider_mock::MockBehavior {
                read_not_found_error_for: Some(carina_provider_mock::ResourceSelector::Any),
                ..Default::default()
            },
        ] {
            let provider = crate::provider_text_fixtures::boundary(Box::new(
                carina_provider_mock::ConfiguredBuiltinMock::new(
                    behavior,
                    carina_provider_mock::MockScope::memory(),
                )
                .create_provider()
                .into_inner_for_test(),
            ));
            for (identifier, route) in [("changed-id", None), ("r-id", Some("other"))] {
                let mut state = StateFile::new();
                let row = ResourceState::try_applied("test.resource", "r", "mock", identifier)
                    .unwrap()
                    .with_provider_instance_for_test(route.map(str::to_owned));
                state.upsert_resource(row).unwrap();
                let observed = crate::commands::shared::managed_refresh::read_managed_observation(
                    &provider,
                    &target,
                    Some(&state),
                )
                .await
                .unwrap();
                assert!(!observed.value.exists);
                assert!(observed.not_found.is_none());
                let AppError::Validation(message) =
                    super::confirmed_saved_plan_absence(observed, &id)
                        .err()
                        .unwrap()
                else {
                    panic!("changed state must require replanning")
                };
                assert_eq!(
                    message,
                    "Infrastructure drift detected for mock.test.resource r: the state row changed since the plan: identifier or provider route differs; create a new plan before applying",
                );
            }
        }
    }

    #[test]
    fn saved_plan_present_read_reports_resource_exists_again() {
        let id = ResourceId::with_provider_identity("mock", "test.resource", "r", None);
        let observed = crate::commands::shared::managed_refresh::ManagedRefreshRead {
            duration: carina_core::provider_call_time::ProviderCallTime::not_called(),
            value: State::<NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("r-id")
                .to_snapshot(),
            not_found: None,
        };
        let AppError::Validation(message) = super::confirmed_saved_plan_absence(observed, &id)
            .err()
            .unwrap()
        else {
            panic!("present resource must require replanning")
        };
        assert_eq!(
            message,
            "Infrastructure drift detected for mock.test.resource r: the resource exists again; create a new plan before applying",
        );
    }

    #[test]
    fn saved_plan_apply_refuses_uninitialized_provider_instances_before_drift() {
        let loaded = wasm_load("mock", b"artifact A").into_complete().unwrap();
        let checked = reloaded(named_instance_plan())
            .verify_provider_load(loaded, apply_target())
            .unwrap();
        let error = checked
            .verify_provider_instances(named_instance_router(&[]), apply_target())
            .err()
            .expect("a missing recorded instance must stop saved-plan apply before drift");
        let AppError::SavedPlanProviderInstanceMismatch(mismatch) = &error else {
            panic!("unexpected error: {error}")
        };
        assert_eq!(mismatch.instance.provider(), "mock");
        assert_eq!(mismatch.instance.provider_instance(), Some("east"));
        assert_eq!(
            error.to_string(),
            "Provider instance mismatch for `mock.east`: recorded in the saved plan but not initialized.\nRe-run `carina plan --out reviewed-plan.json` to produce a new saved plan before applying."
        );
    }

    #[test]
    fn saved_plan_apply_accepts_extra_initialized_provider_instances() {
        let loaded = wasm_load("mock", b"artifact A").into_complete().unwrap();
        let checked = reloaded(named_instance_plan())
            .verify_provider_load(loaded, apply_target())
            .unwrap();
        assert!(
            checked
                .verify_provider_instances(named_instance_router(&["east", "west"]), apply_target())
                .is_ok()
        );
    }

    #[test]
    fn saved_plan_provider_instances_are_checked_before_secret_preparation() {
        let context = wasm_context("mock", b"artifact A");
        let pending = SchemaCheckedPendingPlanFile {
            plan_file: named_instance_plan()
                .decode_for_test()
                .reload_in_flight_from_locked_state(None)
                .unwrap()
                .resolve_with_schemas(context.context().schemas())
                .unwrap(),
        };
        assert!(matches!(
            pending.verify_provider_instances(&named_instance_router(&[]), apply_target()),
            Err(AppError::SavedPlanProviderInstanceMismatch(_))
        ));
        for bindings in [&["east"][..], &["east", "west"][..]] {
            pending
                .verify_provider_instances(&named_instance_router(bindings), apply_target())
                .unwrap();
        }
    }

    #[test]
    fn saved_plan_apply_accepts_matching_initialized_provider_instances() {
        let loaded = wasm_load("mock", b"artifact A").into_complete().unwrap();
        let checked = reloaded(named_instance_plan())
            .verify_provider_load(loaded, apply_target())
            .unwrap();
        assert!(
            checked
                .verify_provider_instances(named_instance_router(&["east"]), apply_target())
                .is_ok()
        );
    }

    #[test]
    fn saved_plan_undeclared_provider_key_is_terminal_and_requires_replanning() {
        let context = builtin_context();
        let mut config = provider_config("mock");
        config.source = None;
        config.attributes.insert(
            "regoin",
            carina_core::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String(
                "ap-northeast-1".into(),
            )))
            .unwrap()
            .into(),
        );
        let plan = plan_recorded_with(&context, vec![config]);
        let bytes = serde_json::to_vec(&plan).unwrap();
        let decoded: PlanFile = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            serde_json::to_vec(&decoded).unwrap(),
            bytes,
            "wire round-trip must remain exact"
        );
        let loaded = builtin_load().into_complete().unwrap();
        let error = reloaded(decoded)
            .verify_provider_load(loaded, apply_target())
            .err()
            .expect("a decoded undeclared key cannot authorize saved-plan execution");
        let message = crate::error::format_error_with_source_chain(&error);
        assert!(message.contains("Unknown attribute 'regoin'"), "{message}");
        assert!(
            message.contains("Re-run `carina plan --out reviewed-plan.json`"),
            "{message}"
        );
        assert_eq!(message.matches("Unknown attribute 'regoin'").count(), 1);
    }

    fn schema_checked_move_plan(
        from: ResourceId,
        to: ResourceId,
        current: Current,
    ) -> (SchemaCheckedPendingPlanFile, Option<StateFile>) {
        let mut contents = empty_plan_contents(Vec::new());
        contents
            .plan
            .add(Effect::Move(carina_core::effect::MoveEdge::for_test(
                ResolvedResourceId::new(from.clone()),
                ResolvedResourceId::new(to.clone()),
                None,
            )));
        contents.current_states.push(CurrentStateEntry::Managed {
            id: to,
            current: SavedManagedCurrent::from_current(current),
        });
        let mut source_row = ResourceState::try_applied(
            from.resource_type.clone(),
            from.identity().cloned().expect("move source is resolved"),
            from.provider.clone(),
            "resource-id",
        )
        .expect("fixture identifier is non-empty");
        source_row = source_row.with_provider_instance_for_test(from.provider_instance.clone());
        let mut locked_state = StateFile::new();
        locked_state
            .upsert_resource(source_row)
            .expect("test state setup must be valid");
        let plan_file = contents
            .record_for_test(&builtin_context(), Vec::new())
            .expect("test plan provider evidence must be valid")
            .decode_for_test()
            .reload_in_flight_from_locked_state(Some(&locked_state))
            .expect("reload saved move plan")
            .resolve_with_schemas(&carina_core::schema::SchemaRegistry::new())
            .expect("resolve saved move plan");
        (
            SchemaCheckedPendingPlanFile { plan_file },
            Some(locked_state),
        )
    }

    #[test]
    fn saved_move_refresh_keeps_managed_and_data_source_snapshots_separate() {
        let data_source: DataSource = DataSource::with_provider("mock", "iam.Roles", "old", None);
        let from = data_source.id.clone();
        let to = ResourceId::with_provider_identity("mock", "iam.Roles", "new", None);
        // Saved move snapshots are at the destination, while the locked state
        // still owns the source. The data-source snapshot stays at the source.
        let source_row = ResourceState::try_applied(
            from.resource_type.clone(),
            from.identity().cloned().expect("move source is resolved"),
            from.provider.clone(),
            "managed-id",
        )
        .expect("fixture identifier is non-empty");
        let mut locked_state = StateFile::new();
        locked_state
            .upsert_resource(source_row)
            .expect("test state setup must be valid");

        let mut contents = empty_plan_contents(Vec::new());
        contents.state_lineage = Some(locked_state.lineage.clone());
        contents.state_serial = Some(locked_state.serial);
        let desired = Resource::from_id(to.clone()).into_value_snapshot();
        contents.sorted_resources.push(desired.to_snapshot());
        contents.unresolved_resources.push(desired.to_snapshot());
        contents
            .sorted_value_destroy_dependencies
            .push(Default::default());
        contents
            .sorted_explicit_destroy_dependencies
            .push(Default::default());
        contents
            .plan
            .add(Effect::Move(carina_core::effect::MoveEdge::for_test(
                ResolvedResourceId::new(from.clone()),
                ResolvedResourceId::new(to.clone()),
                None,
            )));
        contents.current_states.push(CurrentStateEntry::managed(
            to.clone(),
            State::<carina_core::resource::NoPlaceholder>::existing(to, HashMap::new())
                .with_identifier("managed-id"),
        ));
        contents.data_source_values.push(SavedDataSourceValue {
            id: from.clone(),
            value: DataSourceValue::read(
                (State::<carina_core::resource::NoPlaceholder>::existing(
                    from.clone(),
                    HashMap::new(),
                )
                .with_identifier("data-source-id"))
                .to_snapshot(),
            ),
        });
        contents
            .data_source_origins
            .push(data_source.clone().into_value_snapshot().to_snapshot());
        contents
            .data_sources
            .push(data_source.into_value_snapshot().to_snapshot());
        let plan_file = contents
            .record_for_test(&builtin_context(), Vec::new())
            .expect("test plan provider evidence must be valid")
            .decode_for_test()
            .reload_in_flight_from_locked_state(Some(&locked_state))
            .expect("reload saved move plan")
            .resolve_with_schemas(&carina_core::schema::SchemaRegistry::new())
            .expect("resolve saved move plan");

        let managed_target = plan_file
            .refresh_rows()
            .current(&from)
            .expect("moved managed snapshot must remain refreshable")
            .read_target()
            .expect("managed snapshot has an identifier");
        assert_eq!(managed_target.id(), &from);
        assert_eq!(managed_target.identifier().as_str(), "managed-id");

        let data_source_target = plan_file
            .data_source_refresh_rows()
            .current(&from)
            .expect("data-source snapshot must remain refreshable at the move source")
            .read_target()
            .expect("data-source snapshot has an identifier");
        assert_eq!(data_source_target.id(), &from);
        assert_eq!(data_source_target.identifier().as_str(), "data-source-id");
    }

    #[test]
    fn saved_move_replay_keeps_routed_desired_target_placeholder() {
        let from = ResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "old",
            Some("target-route".to_string()),
        );
        let to = ResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "new",
            Some("target-route".to_string()),
        );
        let planned = Current::from_state(
            State::<carina_core::resource::NoPlaceholder>::existing(to.clone(), HashMap::new())
                .with_identifier("resource-id"),
        );
        let (pending, state_file) = schema_checked_move_plan(from.clone(), to.clone(), planned);

        let prior = pending
            .expansion_prior_states(
                &[Resource::from_id(to.clone())],
                &SavedPlanReplayMoves::for_test_explicit([from.clone()]),
                &state_file,
            )
            .expect("saved move replay state must restore");

        assert!(prior.orphans.contains_key(&from));
        assert!(!prior.managed.contains_key(&from));
        assert!(matches!(
            prior.managed.get(&to),
            Some(Current::Absent(state)) if state.state().id == to
        ));
    }

    #[test]
    fn saved_move_replay_keeps_absent_source_as_an_orphan() {
        let from = ResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "old",
            Some("target-route".to_string()),
        );
        let to = ResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "new",
            Some("target-route".to_string()),
        );
        let planned = Current::absent(to.clone());
        let (pending, state_file) = schema_checked_move_plan(from.clone(), to.clone(), planned);

        let prior = pending
            .expansion_prior_states(
                &[Resource::from_id(to.clone())],
                &SavedPlanReplayMoves::for_test_explicit([from.clone()]),
                &state_file,
            )
            .expect("saved absent move replay state must restore");

        assert!(matches!(
            prior.orphans.get(&from).map(|orphan| orphan.current()),
            Some(Current::Absent(state)) if state.state().id == from
        ));
        assert!(!prior.managed.contains_key(&from));
        assert!(matches!(
            prior.managed.get(&to),
            Some(Current::Absent(state)) if state.state().id == to
        ));
    }

    #[test]
    fn saved_move_replay_retains_moved_orphan_refresh_exclusion() {
        let from = ResourceId::with_provider_identity("mock", "test.resource", "old", None);
        let to = ResourceId::with_provider_identity("mock", "test.resource", "retired", None);
        let planned = Current::from_state(
            State::<carina_core::resource::NoPlaceholder>::existing(to.clone(), HashMap::new())
                .with_identifier("resource-id"),
        );
        let (pending, state_file) = schema_checked_move_plan(from.clone(), to.clone(), planned);

        let prior = pending
            .expansion_prior_states(
                &[],
                &SavedPlanReplayMoves::for_test_explicit([from.clone()]),
                &state_file,
            )
            .expect("saved moved orphan replay state must restore");

        assert!(prior.orphans.contains_key(&from));
        assert!(!prior.managed.contains_key(&from));
        assert!(
            prior.already_refreshed.contains(&to),
            "the post-move orphan address was refreshed when the plan was recorded"
        );
    }

    #[test]
    fn saved_early_automatic_move_restores_its_origin_for_replay() {
        let from = ResourceId::with_provider_identity("mock", "test.resource", "old", None);
        let to = ResourceId::with_provider_identity("mock", "test.resource", "fresh", None);
        let planned = Current::from_state(
            State::<carina_core::resource::NoPlaceholder>::existing(to.clone(), HashMap::new())
                .with_identifier("resource-id"),
        );
        let (pending, state_file) = schema_checked_move_plan(from.clone(), to.clone(), planned);

        let prior = pending
            .expansion_prior_states(
                &[Resource::from_id(to.clone())],
                &SavedPlanReplayMoves::for_test_automatic([from.clone()]),
                &state_file,
            )
            .expect("early automatic move replay state must restore");

        assert!(prior.managed.contains_key(&from));
        assert!(matches!(prior.managed.get(&to), Some(Current::Absent(_))));
    }

    #[test]
    fn saved_late_automatic_move_remains_at_target_when_late_detection_is_not_replayed() {
        let from = ResourceId::with_provider_identity("mock", "test.resource", "old", None);
        let to = ResourceId::with_provider_identity("mock", "test.resource", "fresh", None);
        let planned = Current::from_state(
            State::<carina_core::resource::NoPlaceholder>::existing(to.clone(), HashMap::new())
                .with_identifier("resource-id"),
        );
        let (pending, state_file) = schema_checked_move_plan(from.clone(), to.clone(), planned);

        let prior = pending
            .expansion_prior_states(
                &[Resource::from_id(to.clone())],
                &SavedPlanReplayMoves::for_test_automatic([]),
                &state_file,
            )
            .expect("late automatic move target must remain addressed");

        assert!(!prior.managed.contains_key(&from));
        assert!(matches!(prior.managed.get(&to), Some(Current::Present(_))));
    }

    #[test]
    fn saved_chained_move_restores_root_and_creates_intermediate_placeholder() {
        let root = ResourceId::with_provider_identity("mock", "test.resource", "root", None);
        let intermediate =
            ResourceId::with_provider_identity("mock", "test.resource", "intermediate", None);
        let target = ResourceId::with_provider_identity("mock", "test.resource", "target", None);
        let planned = Current::from_state(
            State::<carina_core::resource::NoPlaceholder>::existing(target.clone(), HashMap::new())
                .with_identifier("resource-id"),
        );
        let (pending, state_file) = schema_checked_move_plan(root.clone(), target.clone(), planned);

        let prior = pending
            .expansion_prior_states(
                &[Resource::from_id(intermediate.clone())],
                &SavedPlanReplayMoves::for_test_automatic([root.clone()]),
                &state_file,
            )
            .expect("chained move replay state must restore");

        assert!(prior.managed.contains_key(&root));
        assert!(matches!(
            prior.managed.get(&intermediate),
            Some(Current::Absent(_))
        ));
        assert!(!prior.managed.contains_key(&target));
        assert!(prior.already_refreshed.contains(&target));
    }

    #[test]
    fn changed_artifact_with_identical_schemas_fails_before_schema_checked_state() {
        let planned = wasm_context("mock", b"artifact A");
        let loaded = wasm_load("mock", b"artifact B");

        let result = reloaded(plan_recorded_with(&planned, vec![provider_config("mock")]))
            .verify_provider_load(
                loaded
                    .into_complete()
                    .expect("test provider load is complete"),
                apply_target(),
            );

        let Err(AppError::SavedPlanProviderArtifactMismatch(mismatch)) = result else {
            panic!("changed provider bytes must not produce a checked plan")
        };
        assert_eq!(mismatch.providers.keys().collect::<Vec<_>>(), vec!["mock"]);
    }

    #[test]
    fn record_rejects_artifact_origin_that_does_not_match_config_source() {
        let context = wasm_context("mock", b"artifact");
        let error = empty_plan_contents(vec![remote_provider_config("mock", "carina-rs/mock")])
            .record_for_test(&context, Vec::new())
            .expect_err("a file-origin load cannot evidence a remote provider source")
            .to_string();

        assert!(error.contains("mock"), "provider is missing: {error}");
        assert!(
            error.contains("carina-rs/mock"),
            "expected source is missing: {error}"
        );
        assert!(
            error.contains("file"),
            "recorded origin is missing: {error}"
        );
    }

    #[test]
    fn decode_rejects_locked_artifact_source_that_does_not_match_config_source() {
        let context = wasm_context("mock", b"artifact");
        let plan = plan_recorded_with(&context, vec![provider_config("mock")]);
        let mut encoded = serde_json::to_value(plan).expect("saved plan serializes");
        encoded["provider_configs"][0]["source"] = serde_json::json!("carina-rs/mock");
        encoded["provider_artifacts"]["mock"]["origin"] = serde_json::json!({
            "kind": "locked",
            "source": "other/mock",
            "version": {
                "kind": "version",
                "version": "1.0.0"
            }
        });

        let error = serde_json::from_value::<PlanFile>(encoded)
            .expect_err("decode must bind a locked artifact to the saved remote source")
            .to_string();

        assert!(
            error.contains("carina-rs/mock"),
            "expected source is missing: {error}"
        );
        assert!(
            error.contains("other/mock"),
            "recorded source is missing: {error}"
        );
    }

    #[test]
    fn valid_file_artifact_origin_round_trips() {
        let context = wasm_context("mock", b"artifact");
        let plan = plan_recorded_with(&context, vec![provider_config("mock")]);
        let encoded = serde_json::to_vec(&plan).expect("saved plan serializes");
        let decoded =
            serde_json::from_slice::<PlanFile>(&encoded).expect("matching file origin must decode");

        assert_eq!(decoded.provider_artifacts(), plan.provider_artifacts());
    }

    #[test]
    fn unchanged_artifact_and_schemas_produce_schema_checked_state() {
        let planned = wasm_context("mock", b"artifact A");
        let loaded = wasm_load("mock", b"artifact A");

        let result = reloaded(plan_recorded_with(&planned, vec![provider_config("mock")]))
            .verify_provider_load(
                loaded
                    .into_complete()
                    .expect("test provider load is complete"),
                apply_target(),
            );

        assert!(result.is_ok());
    }

    #[test]
    fn saved_plan_verification_bundles_checked_plan_with_checked_wiring() {
        let planned = wasm_context("mock", b"artifact A");
        let loaded = wasm_load("mock", b"artifact A")
            .into_complete()
            .expect("test provider load is complete");

        let checked = reloaded(plan_recorded_with(&planned, vec![provider_config("mock")]))
            .verify_provider_load(loaded, apply_target())
            .expect("matching artifacts and schemas must verify together");

        assert!(checked.context().provider_artifacts().contains_key("mock"));
    }

    #[test]
    fn builtin_artifact_records_and_verifies_as_builtin() {
        let planned = builtin_context();
        let plan = plan_recorded_with(&planned, Vec::new());
        assert_eq!(
            plan.provider_artifacts().get("mock"),
            Some(&RecordedProviderArtifact::BuiltIn)
        );

        let loaded = builtin_load()
            .into_complete()
            .expect("test provider load is complete");
        let result = reloaded(plan).verify_provider_load(loaded, apply_target());

        assert!(result.is_ok());
    }

    #[test]
    fn builtin_vs_wasm_and_missing_or_extra_provider_keys_are_mismatches() {
        let builtin_plan = plan_recorded_with(&builtin_context(), Vec::new());

        let same_name = reloaded(builtin_plan.clone()).verify_provider_load(
            wasm_load("mock", b"artifact")
                .into_complete()
                .expect("test provider load is complete"),
            apply_target(),
        );
        assert!(matches!(
            same_name,
            Err(AppError::SavedPlanProviderArtifactMismatch(ref mismatch))
                if mismatch.providers.contains_key("mock")
        ));

        let changed_keys = reloaded(builtin_plan).verify_provider_load(
            wasm_load("other", b"artifact")
                .into_complete()
                .expect("test provider load is complete"),
            apply_target(),
        );
        let Err(AppError::SavedPlanProviderArtifactMismatch(mismatch)) = changed_keys else {
            panic!("missing and extra provider keys must invalidate a saved plan")
        };
        assert_eq!(
            mismatch.providers.keys().collect::<Vec<_>>(),
            vec!["mock", "other"]
        );
    }

    #[tokio::test]
    async fn review6_4283_secret_saved_plan_approval_after_historical_verification() {
        for create_first in [false, true] {
            let (plan_file, schemas, provider) = Box::pin(
                crate::commands::apply::tests::issue_4283::saved_plan_conversion_fixture(
                    create_first,
                    true,
                ),
            )
            .await;
            let origins = HistoricalResourceAddresses::from_plan(plan_file.plan());
            let pending =
                super::DesiredPlanFile::NeedsHistoricalVerification(DesiredVerifiedPlanFile {
                    plan_file,
                    planned_secret_hashes: HashMap::new(),
                });
            let provider = crate::provider_text_fixtures::boundary(provider);
            let executable = Box::pin(pending.verify_historical(
                &provider,
                &mut HashMap::new(),
                &mut HashMap::new(),
                &origins,
                apply_target(),
                &schemas,
                crate::output_style::ColorMode::Plain,
            ))
            .await
            .expect("secret restoration and final admission succeed");
            let glyph = executable
                .plan()
                .effects()
                .iter()
                .find_map(|effect| match effect {
                    Effect::DeferredReplace(payload) => Some(payload.display_glyph()),
                    _ => None,
                })
                .expect("fixture retains a deferred replacement");
            assert_eq!(
                glyph,
                if create_first { "+/-" } else { "-/+" },
                "approval must use the admission after all secret transformations"
            );
        }
    }

    #[tokio::test]
    async fn historical_verification_rehydrates_read_outcome_without_current_state_row() {
        let mut data_source: DataSource =
            DataSource::with_provider("mock", "iam.Roles", "roles", None);
        data_source.binding = Some(carina_core::resource::absolute_binding_address_for_test(
            "roles",
        ));
        let plaintext = Value::Concrete(ConcreteValue::String("provider-secret".into()));
        let state_with_secret = State::<carina_core::resource::NoPlaceholder>::existing(
            data_source.id.clone(),
            HashMap::from([(
                "token".to_string(),
                Value::Deferred(DeferredValue::Secret(
                    carina_core::resource::SecretPayload::from_observation(plaintext.clone()),
                )),
            )]),
        );
        let redacted = crate::test_support::protected_observation(&state_with_secret.to_snapshot())
            .snapshot()
            .unwrap();
        let actual = State::<carina_core::resource::NoPlaceholder>::existing(
            data_source.id.clone(),
            HashMap::from([("token".to_string(), plaintext.clone())]),
        );
        let plan = Plan::new();
        let plan_file = PlanFileContents {
            version: PlanFile::CURRENT_VERSION,
            carina_version: "test".to_string(),
            timestamp: "2026-10-28T00:00:00Z".to_string(),
            source_path: carina_core::paths::PersistedPath::new("main.crn").unwrap(),
            source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
            state_lineage: None,
            state_serial: None,
            provider_configs: serde_json::from_value(serde_json::json!([]))
                .expect("empty saved provider configs"),
            backend_config: crate::commands::plan::SavedBackendConfig::default(),
            plan: plan.clone().to_snapshot(),
            sorted_resources: Vec::new(),
            sorted_value_destroy_dependencies: Vec::new(),
            sorted_explicit_destroy_dependencies: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: (vec![data_source.clone().into_value_snapshot()])
                .into_iter()
                .map(|value| value.to_snapshot())
                .collect(),
            data_source_origins: Vec::new(),
            data_source_values: vec![SavedDataSourceValue {
                id: data_source.id.clone(),
                value: DataSourceValue::read(redacted.to_snapshot()),
            }],
            current_states: Vec::new(),
            upstream_snapshot: Default::default(),
            upstream_sources: Vec::new(),
            wait_bindings: Vec::new(),
        }
        .record_for_test(&builtin_context(), Vec::new())
        .expect("test plan provider evidence must be valid")
        .decode_for_test()
        .reload_in_flight_from_locked_state(None)
        .expect("reload saved plan")
        .resolve_with_schemas(&carina_core::schema::SchemaRegistry::new())
        .expect("resolve saved plan");
        let plan_file = plan_file
            .into_live_without_secrets()
            .expect("desired data-source inputs contain no hashes");
        let pending = DesiredVerifiedPlanFile {
            plan_file,
            planned_secret_hashes: HashMap::new(),
        };
        let mut actual_states = HashMap::from([(data_source.id.clone(), actual.to_snapshot())]);
        let mut verified_planned_states = HashMap::new();

        let rehydrated = pending
            .verify_historical(
                &crate::provider_text_fixtures::boundary(Box::new(
                    carina_provider_mock::ConfiguredBuiltinMock::new(
                        carina_provider_mock::MockBehavior::default(),
                        carina_provider_mock::MockScope::memory(),
                    )
                    .create_provider()
                    .into_inner_for_test(),
                )),
                &mut actual_states,
                &mut verified_planned_states,
                &HistoricalResourceAddresses::from_plan(&plan),
                ApplyTarget::SavedPlan {
                    plan_file: Path::new("saved.plan"),
                    source_dir: Path::new("."),
                },
            )
            .await
            .expect("verify data-source historical secret");

        let DataSourceValue::Read(verified) = &rehydrated.data_source_values()[0].value else {
            panic!("read outcome changed variants")
        };
        carina_core::assert_differ_eq!(
            verified.attributes.get("token"),
            Some(&plaintext.to_snapshot())
        );
    }

    #[derive(Debug)]
    struct ReceivedConfiguration {
        phase: &'static str,
        binding: Option<String>,
        attributes: carina_core::parser::ConfigurationAttributes<Value>,
    }

    struct ConfigurationRecordingFactory {
        received: std::sync::Arc<std::sync::Mutex<Vec<ReceivedConfiguration>>>,
    }

    impl ProviderFactory for ConfigurationRecordingFactory {
        fn name(&self) -> &str {
            "test"
        }
        fn display_name(&self) -> &str {
            "Configuration recording fixture"
        }
        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            Vec::new()
        }
        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            use carina_core::schema::{
                AttributeType, ValidatedConfigSchema, ValidatedProviderSchemaWitness,
            };
            let config = ValidatedConfigSchema::validate(
                ["setting", "token", "current_only"]
                    .into_iter()
                    .map(|name| (name.to_string(), AttributeType::string()))
                    .collect(),
            )
            .unwrap();
            ValidatedProviderSchemaWitness::new(Vec::new(), config, Vec::new()).unwrap()
        }
        fn validate_config(
            &self,
            attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
            _: &carina_core::provider::ProviderValidationInputs,
        ) -> ProviderResult<()> {
            self.received.lock().unwrap().push(ReceivedConfiguration {
                phase: "validate",
                binding: None,
                attributes: attributes.attributes().clone(),
            });
            Ok(())
        }
        fn create_provider(
            &self,
            session: &carina_core::provider::ProviderSession,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
            self.received.lock().unwrap().push(ReceivedConfiguration {
                phase: "provider",
                binding: session.binding().map(str::to_owned),
                attributes: session.configuration().attributes().clone(),
            });
            Box::pin(async {
                Ok(carina_core::provider::UnboundProvider::new(
                    carina_core::test_utils::provider_text::idle_provider(),
                ))
            })
        }
        fn create_normalizer(
            &self,
            session: &carina_core::provider::ProviderSession,
        ) -> BoxFuture<'_, ProviderResult<Box<dyn carina_core::provider::ProviderNormalizer>>>
        {
            self.received.lock().unwrap().push(ReceivedConfiguration {
                phase: "normalizer",
                binding: session.binding().map(str::to_owned),
                attributes: session.configuration().attributes().clone(),
            });
            Box::pin(async {
                Ok(Box::new(carina_core::provider::NoopNormalizer)
                    as Box<dyn carina_core::provider::ProviderNormalizer>)
            })
        }
    }

    #[tokio::test]
    async fn saved_plan_provider_and_normalizer_receive_only_recorded_fields() {
        for with_token in [false, true] {
            for has_default in [false, true] {
                let bindings = if has_default {
                    vec![None, Some("secondary")]
                } else {
                    vec![Some("primary"), Some("secondary")]
                };
                let mut recorded: Vec<ExpandedProviderConfig> = Vec::new();
                for binding in bindings {
                    let mut config = provider_config("test");
                    config.binding = binding.map(str::to_owned);
                    config.attributes.insert(
                        "setting",
                        carina_core::resource::PublicValue::admit(Value::Concrete(
                            ConcreteValue::String(
                                format!("recorded-{}", binding.unwrap_or("default")).into(),
                            ),
                        ))
                        .unwrap()
                        .into(),
                    );
                    if with_token {
                        config.attributes.insert(
                            "token",
                            carina_core::resource::PublicValue::admit(Value::Concrete(
                                ConcreteValue::String("verified-token".into()),
                            ))
                            .unwrap()
                            .into(),
                        );
                    }
                    recorded.push(config);
                }
                let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let context = ValidatedConfig::from_factories_for_test_with_provider_phase(
                    &crate::test_support::TestCommandRuntime::new(),
                    (),
                    vec![Box::new(ConfigurationRecordingFactory {
                        received: received.clone(),
                    })],
                    &recorded,
                );
                let mut contents = empty_plan_contents(recorded.clone());
                contents.provider_configs = contents.provider_configs.redact_secrets().unwrap();
                let pending = SchemaCheckedPendingPlanFile {
                    plan_file: contents
                        .record_for_test(&context, Vec::new())
                        .unwrap()
                        .decode_for_test()
                        .reload_in_flight_from_locked_state(None)
                        .unwrap()
                        .resolve_with_schemas(context.context().schemas())
                        .unwrap(),
                };
                let mut parsed = carina_core::parser::ExpandedInferredFile::default();
                parsed.providers = recorded.clone();
                for config in &mut parsed.providers {
                    config.attributes.insert(
                        "setting",
                        carina_core::resource::PublicValue::admit(Value::Concrete(
                            ConcreteValue::String("unrecorded-current-setting".into()),
                        ))
                        .unwrap()
                        .into(),
                    );
                    config.attributes.insert(
                        "current_only",
                        carina_core::resource::PublicValue::admit(Value::Concrete(
                            ConcreteValue::String("must-not-reach-factory".into()),
                        ))
                        .unwrap()
                        .into(),
                    );
                }
                let base = carina_core::paths::ResolvedPath::new(".").unwrap();
                let inputs = crate::commands::plan::load_and_resolve_provider_configs(
                    context.context().runtime(),
                    &parsed,
                    &base,
                    context.context().provider_context().as_provider_context(),
                    context.context().schemas(),
                    context.context().credential_catalog(),
                )
                .await
                .unwrap();
                let (verified, _remote_bindings) = pending
                    .verify_provider_inputs(
                        super::SavedPlanCurrentCandidates { inputs },
                        apply_target(),
                    )
                    .unwrap();
                assert!(
                    received.lock().unwrap().is_empty(),
                    "verification must not call the factory"
                );
                let plan = carina_core::provider::ProviderPlan::state_only();
                let _providers = verified
                    .create_providers(context.context(), &plan)
                    .await
                    .unwrap();
                let _normalizers = verified
                    .create_normalizers(context.context(), &plan)
                    .await
                    .unwrap();
                let received = received.lock().unwrap();
                for event in received.iter() {
                    assert!(
                        recorded
                            .iter()
                            .any(|config| carina_core::resource::DifferEq::differ_eq(
                                &(config
                                    .attributes
                                    .clone()
                                    .into_try_map(|value| Ok::<_, std::convert::Infallible>(
                                        value.as_public().unwrap().as_value().clone()
                                    ))
                                    .unwrap()),
                                &(event.attributes)
                            )),
                        "{event:?}"
                    );
                    if event.phase != "validate" {
                        carina_core::assert_differ_eq!(
                            event.attributes,
                            recorded
                                .iter()
                                .find(|config| config.binding == event.binding)
                                .unwrap()
                                .attributes
                                .clone()
                                .into_try_map(|value| Ok::<_, std::convert::Infallible>(
                                    value.as_public().unwrap().as_value().clone()
                                ))
                                .unwrap()
                        );
                    }
                }
                for (phase, count) in [
                    ("provider", recorded.len()),
                    ("normalizer", 2 * recorded.len()),
                ] {
                    assert_eq!(
                        received.iter().filter(|event| event.phase == phase).count(),
                        count
                    );
                }
            }
        }
    }
}
