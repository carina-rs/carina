//! Provider loading and command wiring.
//!
//! Raw loaders and [`WiringContext`] constructors are private to this module.
//! A [`ProviderLoad`] exposes neither its context nor its factories. Concrete
//! config validation or saved-plan artifact verification consumes that load
//! and mints a [`ValidatedConfig`], which owns both the validated resources and
//! their [`ValidatedWiring`]. Identity preparation, planning, execution, and
//! plan recording accept that owner rather than an independently selectable
//! context and resource value. Production code may inspect the owner's
//! resources, but cannot take ownership of, replace, or mutably borrow them;
//! concrete owner methods perform the permitted in-place reconciliation and
//! normalization steps, while consuming transitions carry the same wiring into
//! the next owner state. Validation therefore cannot load independently, and
//! every downstream use observes the exact context and resources that crossed
//! the same minting transition.
//!
//! Calling `ProviderLoad::load` twice remains possible. It cannot create the
//! former divergence: each result must itself be validated or artifact-verified
//! with the resources it owns before it can reach a downstream consumer.
//! Production command paths call the loader once; formatting calls its separate
//! loader once per provider-declaring directory and receives schemas rather
//! than a context. `carina_core` returns only plain block-name-resolved files;
//! this module alone can mint their canonical pair, and no planning,
//! execution, or recording entry point accepts the plain values instead.
//!
//! ```compile_fail,E0603
//! let providers = Vec::new();
//! let _ = carina_cli::wiring::build_factories_from_providers(
//!     &providers,
//!     std::path::Path::new("."),
//! );
//! ```
//!
//! ```compile_fail,E0624
//! let providers = Vec::new();
//! let _ = carina_cli::wiring::WiringContext::new(runtime, Vec::new(), &providers);
//! ```
//!
//! A raw provider load is not accepted where recorded plan evidence requires
//! the owner returned by planning.
//!
//! ```compile_fail,E0308
//! use carina_cli::commands::plan::PlanFileContents;
//! use carina_cli::wiring::ProviderLoad;
//!
//! fn record_raw_load(contents: PlanFileContents, providers: ProviderLoad) {
//!     let _ = contents.record(&providers, Vec::new());
//! }
//! ```
//!
//! A raw wiring context is not accepted either.
//!
//! ```compile_fail,E0308
//! use carina_cli::commands::plan::PlanFileContents;
//! use carina_cli::wiring::WiringContext;
//!
//! fn record_raw_context(contents: PlanFileContents, context: WiringContext) {
//!     let _ = contents.record(&context, Vec::new());
//! }
//! ```
//!
//! Raw loads do not expose their wiring context.
//!
//! ```compile_fail,E0599
//! use carina_cli::wiring::ProviderLoad;
//!
//! fn borrow_raw_context(providers: &ProviderLoad) {
//!     let _ = providers.context();
//! }
//! ```

mod desired_addresses;
mod plan_reads;
mod release_witness;
pub use desired_addresses::ResolvedDesiredAddresses;
use plan_reads::PostExpansionPlanInput;
pub(crate) use release_witness::{ReleaseWitness, write_resource_state};

use carina_core::effect::{AddressedMoves, ResolvedExplicitMove, ResolvedMovePairs};
use carina_core::paths::ResolvedPath;
use carina_core::provider::{MetadataComparisonResolver, ResourceComparisonResolver};
use carina_core::resource::PersistedDirectives;
use carina_core::validation::admission::configuration::provider::{
    construction as prepare_provider_construction, empty_construction,
};
#[cfg(feature = "test-utils")]
pub mod identity_probe;

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
#[cfg(test)]
use std::path::Path;
#[cfg(any(test, feature = "test-utils"))]
use std::path::PathBuf;

use indexmap::IndexMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::output_style::{ColorMode, Colorize};
use futures::stream::{self, StreamExt};

mod credential_inputs;
pub(crate) use credential_inputs::pre_read_declared_provider_secrets;
#[cfg(test)]
pub(crate) use credential_inputs::test_catalog as test_credential_catalog;
pub use credential_inputs::{PreparedProviderSecrets, RuntimeCredentialCatalog};

use crate::commands::plan::LoadedUpstreamBindings;
use crate::runtime::CommandRuntime;
use carina_core::binding_index::{LivePreApplyInputs, ResolvedBindings, WaitAliasSpec};
use carina_core::data_source_value::{DataSourceValue, DataSourceValues};
use carina_core::deps::{
    get_composition_dependencies, get_data_source_dependencies, get_resource_dependencies,
    sort_resources_by_dependencies,
};
use carina_core::differ::{CascadeDependents, DeferredCreateTargets};
use carina_core::differ::{
    Orphan, Orphans, PlanPriorStates, into_all_prior_states, lift_prior_state_enum_leaves,
    provider_states_for, rekey_current_for_move, transform_prior_managed_provider_states,
    transform_prior_provider_states,
};
use carina_core::effect::{Effect, MoveAuthority, OutcomeUnknownImportReplacement, ResolvedMove};
use carina_core::executor::normalized::states_contain_unknown;
use carina_core::executor::{
    UnresolvedDataSourceInput, UnresolvedResource, unresolved_data_source_inputs,
};
use carina_core::hint::ProjectCommand;
use carina_core::identifier::{
    self, AnonymousIdBindingStateInfo, AnonymousIdStateInfo, PrefixStateInfo, StateBlockClaims,
};
use carina_core::module_resolver;
use carina_core::name_override::{NameOverride, NameOverrideSource};
use carina_core::parser::{
    ExpandedFile, ExpandedInferredExportParam, ExpandedInferredFile, ExpandedProviderConfig,
    IntoExpandedExportParam, ProviderConfig, ProviderConfiguration, ProviderConfigurations,
    ProviderContext, ProviderLoadingConfig, ReadOnlyProviderConfigs, ResolvedProviderConfigs,
    StateBlock, StateBlockAddress, WarningKind,
};
#[cfg(test)]
use carina_core::parser::{MovedAddresses, ParseWarning};
use carina_core::plan::{Plan, PlanError, PlanErrorKind};
use carina_core::provider::{
    self as provider_mod, AppliedIdentifier, BoxFuture, HostError, HostNormalizer, HostProvider,
    LiftedSavedAttrs, LoadedProviderSnapshot, NormalizerRouter, ProviderFactory,
    ProviderLoadedSchemaRegistry, ProviderRouter,
};
use carina_core::provider_source::ProviderSource;
use carina_core::resolved_graph::DataSourceReadGraphMetadata;
#[cfg(test)]
use carina_core::resource::DeferredValue;
use carina_core::resource::{
    AbsoluteBindingAddress, BindingAddress, ConcreteValue, Current, DataSource, LiveComposition,
    ModuleSource, NoPlaceholder, ParserPlaceholder, PartialReadMarker, PlaceholderKind,
    ResolvedResource, ResolvedResourceId, Resource, ResourceId, SnapshotState as State, Value,
};
#[cfg(any(test, feature = "test-utils"))]
use carina_core::schema::ValidatedResourceSchema;
use carina_core::schema::{
    CompiledResourceSchema as ResourceSchema, OwnerBoundResourceSchema, SchemaKind, SchemaRegistry,
    TypeError, ValidatedProviderSchemaWitness, resolve_file_block_names_with_schemas,
};
use carina_core::shutdown::{ShutdownPhase, ShutdownToken};
use carina_core::validation;
use carina_provider_mock::{BUILTIN_PROVIDER_NAME, ConfiguredBuiltinMock};
use carina_state::{
    LoadedOrphans, PreparedRows, RefreshRows, RefreshTarget, RefreshableCurrent, RefreshableOrphan,
    RefreshableOrphans, ResolvedRemovedClaims, ResourceState, StateFile,
};

#[cfg(test)]
use crate::commands::shared::progress::RecordedProgressLines;
use crate::commands::shared::progress::{ProgressBackend, ProgressSink, RefreshPhase};
use crate::commands::split_validation_message;
use crate::error::AppError;
use crate::module_walk::ModuleWalk;

mod resource_views;

pub(crate) use resource_views::ParserCanonicalResourcePair;
pub use resource_views::{
    CanonicalResourceIdentityError, CanonicalResourcePair, RebuildBindingsInputs,
    ResolvedResourceOriginIndexError, ResolvedResourceViews,
};

/// Keep loaded upstream evidence intact until constructing the core binding view.
pub(crate) fn post_observation_live_bindings<D>(
    managed: &[Resource<ModuleSource, NoPlaceholder, AbsoluteBindingAddress, D>],
    compositions: &[LiveComposition],
    managed_current: &HashMap<ResourceId, carina_core::resource::PlanInputCurrent>,
    data_source_values: &DataSourceValues,
    remote_bindings: &LoadedUpstreamBindings,
    wait_aliases: &[WaitAliasSpec],
) -> ResolvedBindings {
    ResolvedBindings::post_observation_live(LivePreApplyInputs {
        managed,
        compositions,
        managed_current,
        data_source_values,
        remote_bindings: remote_bindings.as_admitted(),
        wait_aliases,
    })
}

/// Saved-plan binding construction retains the same loaded-upstream boundary.
pub(crate) fn pre_apply_saved_bindings(
    managed: &[carina_core::resource::SavedResource],
    compositions: &[carina_core::resource::SavedComposition<NoPlaceholder>],
    managed_current: &HashMap<ResourceId, carina_core::resource::PlanInputCurrent>,
    data_source_values: &DataSourceValues<carina_core::resource::SavedModuleSource, ()>,
    remote_bindings: &LoadedUpstreamBindings,
    wait_aliases: &[WaitAliasSpec],
) -> ResolvedBindings {
    ResolvedBindings::pre_apply_saved(carina_core::binding_index::SavedPreApplyInputs {
        managed,
        compositions,
        managed_current,
        data_source_values,
        remote_bindings: remote_bindings.as_admitted(),
        wait_aliases,
    })
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn resolve_fixture_upstream_inputs<
    E: carina_core::parser::ExportParamLike<NoPlaceholder, AbsoluteBindingAddress> + Clone,
>(
    parsed: &ExpandedFile<E>,
    remote_bindings: &LoadedUpstreamBindings,
    provider_context: &carina_core::parser::ProviderContext,
    input_context: &carina_core::parser::LoadedProviderContext,
) -> Result<ResolvedProviderConfigs, AppError> {
    let configs = carina_core::validation::deferred_types::with_session_for_test(
        provider_context,
        |session| {
            carina_core::parser::resolve_provider_attributes_with_remote(
                parsed,
                remote_bindings.as_admitted(),
                session,
                &carina_core::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .expect("fixture provider configs must resolve");
    carina_core::validation::deferred_types::with_session_for_test(input_context, |session| {
        carina_core::resolver::resolve_loaded_inputs(parsed, remote_bindings.as_admitted(), session)
    })
    .map_err(AppError::ValueResolution)?;
    Ok(configs)
}

#[derive(Debug)]
pub struct TrustedLocalGrantInputs {
    cli_values: Vec<String>,
    env_value: Option<std::ffi::OsString>,
    parsed: OnceLock<carina_provider_resolver::TrustedLocalGrants>,
}

impl TrustedLocalGrantInputs {
    pub fn new(cli_values: Vec<String>, env_value: Option<std::ffi::OsString>) -> Self {
        Self {
            cli_values,
            env_value,
            parsed: OnceLock::new(),
        }
    }

    fn get(
        &self,
    ) -> Result<
        &carina_provider_resolver::TrustedLocalGrants,
        carina_provider_resolver::GrantParseError,
    > {
        if let Some(grants) = self.parsed.get() {
            return Ok(grants);
        }
        let grants = carina_provider_resolver::TrustedLocalGrants::parse_os(
            &self.cli_values,
            self.env_value.as_deref(),
        )?;
        Ok(self.parsed.get_or_init(|| grants))
    }
}

/// Whether this planning invocation needs human-readable attribute rows.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RowRequest {
    Render(carina_core::detail_rows::DetailLevel),
    None,
}

/// A successful plan either owns its requested display or has no rows at all.
/// Diagnostics never inhabit this type.
///
/// Raw admitted observations are private to execution and recording.
///
/// ```compile_fail,E0308
/// use carina_cli::wiring::PlannedPlan;
/// use carina_core::plan::AdmittedPlan;
/// fn raw_output(plan: &PlannedPlan) -> &AdmittedPlan { plan }
/// ```
///
/// ```compile_fail,E0308
/// use carina_cli::wiring::PlannedPlan;
/// use carina_core::plan::AdmittedPlan;
/// fn raw_output(plan: &PlannedPlan) -> &AdmittedPlan {
///     match plan {
///         PlannedPlan::Rendered { plan, .. } | PlannedPlan::Unrendered { plan, .. } => plan,
///     }
/// }
/// ```
pub enum PlannedPlan {
    Rendered {
        plan: PlannedExecutionPlan,
        display: Box<carina_core::detail_rows::PreparedPlanDisplay>,
        references: carina_core::references::ResolvedReferences,
    },
    Unrendered {
        plan: PlannedExecutionPlan,
        references: carina_core::references::ResolvedReferences,
    },
}

impl fmt::Debug for PlannedPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Rendered { .. } => "PlannedPlan::Rendered(<protected>)",
            Self::Unrendered { .. } => "PlannedPlan::Unrendered(<execution>)",
        })
    }
}

/// Opaque execution evidence retained by a planned outcome. Output consumers
/// can extract this wrapper but cannot reach raw Update observations through it.
pub struct PlannedExecutionPlan(
    Box<carina_core::input_rules::InputCheckedPlan>,
    Box<carina_core::classified_plan::ClassifiedPlan>,
);
impl fmt::Debug for PlannedExecutionPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PlannedExecutionPlan(<execution>)")
    }
}
impl PlannedExecutionPlan {
    pub(crate) fn classified(&self) -> &carina_core::classified_plan::ClassifiedPlan {
        &self.1
    }
    pub(crate) fn checked(&self) -> &carina_core::input_rules::InputCheckedPlan {
        &self.0
    }
    #[cfg(feature = "test-utils")]
    pub(crate) fn into_checked(self) -> carina_core::input_rules::InputCheckedPlan {
        *self.0
    }
}
#[cfg(test)]
impl From<Box<carina_core::input_rules::InputCheckedPlan>> for PlannedExecutionPlan {
    fn from(plan: Box<carina_core::input_rules::InputCheckedPlan>) -> Self {
        let classified = carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan);
        Self(plan, Box::new(classified))
    }
}
impl PlannedPlan {
    pub(crate) fn classified(&self) -> &carina_core::classified_plan::ClassifiedPlan {
        match self {
            Self::Rendered {
                plan,
                display: _display,
                references: _references,
            } => plan.classified(),
            Self::Unrendered {
                plan,
                references: _references,
            } => plan.classified(),
        }
    }
    pub(crate) fn checked(&self) -> &carina_core::input_rules::InputCheckedPlan {
        match self {
            Self::Rendered { plan, .. } | Self::Unrendered { plan, .. } => plan.checked(),
        }
    }
    pub(crate) fn references(&self) -> &carina_core::references::ResolvedReferences {
        match self {
            Self::Rendered { references, .. } | Self::Unrendered { references, .. } => references,
        }
    }
}

/// Command planning keeps diagnostics separate from every display-capable plan.
#[derive(Debug)]
///
/// A public outcome cannot coerce to a raw observation-bearing plan either.
///
/// ```compile_fail,E0308
/// use carina_cli::wiring::PlanOutcome;
/// use carina_core::plan::Plan;
/// fn raw_output(outcome: &PlanOutcome) -> &Plan { outcome }
/// ```
///
/// The diagnostics arm cannot expose its raw plan either.
///
/// ```compile_fail,E0308
/// use carina_cli::wiring::PlanOutcome;
/// use carina_core::plan::Plan;
/// fn diagnostic_plan(outcome: &PlanOutcome) -> Option<&Plan> {
///     match outcome {
///         PlanOutcome::Diagnostics(diagnostics) => Some(diagnostics),
///         PlanOutcome::Planned(_) => None,
///     }
/// }
/// ```
pub enum PlanOutcome {
    Planned(PlannedPlan),
    Diagnostics(DiagnosticPlan),
}

#[derive(Debug)]
pub struct DiagnosticPlan {
    plan: Box<Plan>,
    pub(crate) errors: NonEmptyPlanErrors,
}

impl DiagnosticPlan {
    pub(crate) fn plan(&self) -> &Plan {
        &self.plan
    }
    #[cfg(test)]
    pub(crate) fn errors(&self) -> &[carina_core::plan::PlanError] {
        self.plan().errors()
    }
}

impl PlanOutcome {
    pub(crate) fn as_plan(&self) -> &Plan {
        match self {
            Self::Planned(plan) => plan.checked(),
            Self::Diagnostics(plan) => plan.plan(),
        }
    }
    #[cfg(test)]
    pub(crate) fn effects(&self) -> &[Effect] {
        self.as_plan().effects()
    }
    #[cfg(test)]
    pub(crate) fn summary(&self) -> carina_core::plan::PlanSummary {
        match self {
            Self::Planned(plan) => plan.classified().summary(),
            Self::Diagnostics(_diagnostics) => carina_core::plan::PlanSummary::default(),
        }
    }
    pub(crate) fn mutation_count(&self) -> usize {
        self.as_plan().mutation_count()
    }
    #[cfg(test)]
    pub(crate) fn errors(&self) -> &[carina_core::plan::PlanError] {
        self.as_plan().errors()
    }
    #[cfg(test)]
    pub(crate) fn has_errors(&self) -> bool {
        self.as_plan().has_errors()
    }
    #[cfg(test)]
    pub(crate) fn has_mutations(&self) -> bool {
        self.as_plan().has_mutations()
    }
}

/// Seal the finalized plan according to the command's display request. Error
/// plans exit through a distinct type before a historical view is constructed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_plan_outcome(
    plan: carina_core::input_rules::FinalizedPlan,
    planning: carina_core::references::ResolvedReferences,
    preparation: &mut carina_core::references::ReferencePreparation,
    row_request: RowRequest,
    managed_current: &HashMap<ResourceId, Current>,
    data_source_values: &DataSourceValues,
    state_file: &carina_state::ObservedStateFile,
    schemas: &SchemaRegistry,
    input_types: &carina_core::input_rules::InputTypeContext,
    explicit: &HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    provider: &ProviderRouter,
) -> Result<PlanOutcome, AppError> {
    let plan = match plan.check_inputs_with_types(schemas, managed_current, input_types) {
        Ok(plan) => plan,
        Err(plan) => {
            let plan = plan.into_plan();
            let errors = NonEmptyPlanErrors::try_from(plan.errors().to_vec())
                .expect("input rejection contains diagnostics");
            return Ok(PlanOutcome::Diagnostics(DiagnosticPlan {
                plan: Box::new(plan),
                errors,
            }));
        }
    };
    let historical = crate::commands::plan::collect_historical_display_attributes_with_reads(
        &plan,
        managed_current,
        state_file,
        data_source_values,
    )?;
    let executable_values = data_source_values.clone().into_executable()?;
    let classified = carina_core::classified_plan::ClassifiedPlan::from_checked(
        &plan,
        &executable_values,
        &historical,
    )?;
    let planned = match row_request {
        RowRequest::Render(detail) => {
            let display = preparation
                .display(
                    &classified,
                    &planning,
                    historical,
                    detail,
                    schemas,
                    explicit,
                    provider,
                )
                .await?;
            PlannedPlan::Rendered {
                plan: PlannedExecutionPlan(Box::new(plan), Box::new(classified)),
                display: Box::new(display.value),
                references: display.references,
            }
        }
        RowRequest::None => PlannedPlan::Unrendered {
            plan: PlannedExecutionPlan(Box::new(plan), Box::new(classified)),
            references: planning,
        },
    };
    Ok(PlanOutcome::Planned(planned))
}

/// Result of creating a plan, with context needed for saving.
/// Raw observations are internal to comparison and execution.
/// Each boundary check below is Previously: the raw access compiled.
///
/// ```compile_fail,E0616
/// use carina_cli::wiring::PlanContext;
/// fn raw(ctx: &PlanContext) { let _ = &ctx.managed_current; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_cli::wiring::PlanContext;
/// fn raw(ctx: &PlanContext) { let _ = &ctx.data_source_values; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_cli::wiring::PlanContext;
/// fn raw(ctx: &PlanContext) { let _ = &ctx.plan; }
/// ```
pub struct PlanContext {
    pub(crate) plan: PlanOutcome,
    pub(crate) name_override_cleanup: carina_core::name_override::NameOverrideCleanup,
    pub provider: ProviderRouter,
    /// Evaluated desired resources after the identity-resolution boundary.
    pub sorted_resources: Vec<ResolvedResource>,
    /// Pre-value-resolution snapshots with the same resolved identities.
    pub unresolved_resources: Vec<UnresolvedResource>,
    /// Module compositions after plan-time constraint evaluation. Pending
    /// constraints must survive in saved plans for apply-time re-evaluation.
    pub compositions: Vec<LiveComposition>,
    /// Data sources exactly as supplied to the differ. Plan-known inputs are
    /// concrete; inputs that need apply retain structural refs and the graph
    /// preserves dependency provenance for saved-plan execution.
    pub data_sources: Vec<DataSource>,
    pub(crate) managed_current: HashMap<ResourceId, Current>,
    pub(crate) data_source_values: DataSourceValues,
    pub(crate) observation_authority: carina_state::ObservationStateAuthority,
    /// Maps moved-to resource IDs to their original (moved-from) IDs.
    /// Used by display to show "(moved from: ...)" annotations on Update/Replace effects.
    pub moved_origins: HashMap<ResourceId, ResourceId>,
    /// Snapshot of `upstream_state` bindings as resolved at plan time.
    /// Persisted to the plan file (#2303) so apply-from-plan can verify
    /// the upstream values have not drifted before re-using them for
    /// cascade re-resolution. Empty when the configuration declares no
    /// `upstream_state` blocks.
    pub upstream_snapshot: carina_core::upstream_exports::AdmittedRemoteBindings,
    /// Per-resource user-authoring trees lifted from the saved state.
    /// Forwarded to the display layer so server-side default fields the
    /// user never wrote do not surface in plan output (refs awscc#206).
    pub prev_explicit: HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    /// Deferred-for loops still unresolved after the post-refresh
    /// expansion (carina#3132). The iterable is genuinely unknowable at
    /// plan time (e.g. depends on a not-yet-created resource); the loop
    /// legitimately stays deferred and is rendered as the carina#3128
    /// validate/plan placeholder. Replaces the pre-refresh
    /// `parsed.deferred_for_expressions` the caller used to pass to
    /// `print_plan` — expansion no longer mutates `parsed`.
    pub residual_deferred_for: carina_core::parser::ResolvedDeferredForExpressions,
    /// Plan-scoped lineage of leaves back to the composition call sites
    /// that produced them (#3306, #3307). Forwarded to the display
    /// layer so the rendered tree folds leaves under composition rows.
    pub expansion_trace: carina_core::resource::ExpansionTrace,
}

impl PlanContext {
    pub(crate) fn protected_observations(
        &self,
    ) -> Result<carina_core::value::ProtectedObservations, carina_core::value::SerializationError>
    {
        self.observation_authority
            .protect(carina_core::value::ObservationInputs::Plan {
                deleted: &std::collections::HashMap::new(),
                plan: self.plan.as_plan(),
                current: &self.managed_current,
                reads: self.data_source_values.observed_reads(),
            })
    }
}

/// A completed plan together with the exact canonical resources consumed by
/// its deferred-`for` expansion. Field access dereferences to [`PlanContext`]
/// so existing plan consumers do not need a second, untyped resource channel.
///
/// The type is public so [`PlanFileContents::record`](crate::commands::plan::PlanFileContents::record)
/// can name the required owner state. Its fields and constructors remain
/// private; production values are returned only by the planning transition.
pub struct ExpandedPlanContext<E> {
    context: PlanContext,
    canonical_resources: PostExpansionConfiguration<E>,
    #[cfg(test)]
    candidate_passes: usize,
}

impl<E> ExpandedPlanContext<E> {
    fn new(context: PlanContext, canonical_resources: PostExpansionConfiguration<E>) -> Self {
        Self {
            context,
            canonical_resources,
            #[cfg(test)]
            candidate_passes: 1,
        }
    }

    pub(crate) fn parsed(&self) -> &ExpandedFile<E> {
        self.canonical_resources.parsed()
    }

    #[cfg(test)]
    pub(crate) fn into_context(self) -> PlanContext {
        self.context
    }
}

impl<E> std::ops::Deref for ExpandedPlanContext<E> {
    type Target = PlanContext;

    fn deref(&self) -> &Self::Target {
        &self.context
    }
}

/// State-block targets resolved while constructing [`StateBlockClaims`].
///
/// This keeps plan-time collision checks on the same effectiveness
/// resolution as the heuristic-claim pass. In particular, `removed`
/// targets are resolved here once for refresh preparation, collision checks,
/// and Remove effects.
#[derive(Debug, Clone)]
pub struct ResolvedStateBlockTargets {
    pub removed_from: ResolvedRemovedClaims,
}

#[derive(Debug, Clone)]
pub struct StateBlockResolution {
    pub claims: StateBlockClaims,
    pub targets: ResolvedStateBlockTargets,
}

/// Cached provider factories and schemas owned by provider-load typestate.
///
/// Production commands can borrow this only through a [`ValidatedConfig`]
/// minted by config validation or saved-plan artifact verification. Formatting
/// extracts schemas from its private context and never exposes the context
/// itself.
pub struct WiringContext {
    loaded_providers: Arc<LoadedProviderSnapshot>,
    known_providers: HashSet<String>,
    builtin_mock: Option<ConfiguredBuiltinMock>,
    runtime: CommandRuntime,
    provider_artifacts: BTreeMap<String, LoadedProviderArtifact>,
    credential_catalog: RuntimeCredentialCatalog,
}

/// A WASM provider factory paired with the resolver-minted identity of the
/// exact artifact bytes that produced it.
pub struct LoadedProviderFactory {
    factory: Box<dyn ProviderFactory>,
    artifact: carina_provider_resolver::LoadedArtifactIdentity,
    credential_names: Option<carina_provider_resolver::ConsentedCredentialNames>,
}

impl LoadedProviderFactory {
    /// Attach resolver-minted test identities to in-process factories.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(factories: Vec<Box<dyn ProviderFactory>>) -> Vec<Self> {
        factories
            .into_iter()
            .map(|factory| {
                let bytes = format!("in-process test factory {}", factory.name());
                Self::for_test_with_bytes(factory, bytes)
            })
            .collect()
    }

    /// Attach a resolver-minted test identity for explicit artifact bytes.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test_with_bytes(factory: Box<dyn ProviderFactory>, bytes: impl AsRef<[u8]>) -> Self {
        let identity = carina_provider_resolver::ProviderLoadIdentity::for_test(
            factory.name(),
            carina_provider_resolver::ProviderTrustClass::Untrusted,
        );
        let verified = carina_provider_resolver::VerifiedLoad::for_test(bytes, identity);
        Self::new(factory, verified.artifact().clone(), None)
    }

    fn new(
        factory: Box<dyn ProviderFactory>,
        artifact: carina_provider_resolver::LoadedArtifactIdentity,
        credential_names: Option<carina_provider_resolver::ConsentedCredentialNames>,
    ) -> Self {
        Self {
            factory,
            artifact,
            credential_names,
        }
    }

    fn into_factory(self) -> Box<dyn ProviderFactory> {
        self.factory
    }
}

/// Provider-kind artifacts that participate in one CLI wiring context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadedProviderArtifact {
    BuiltIn,
    Wasm(carina_provider_resolver::LoadedArtifactIdentity),
}

/// The opaque context and diagnostics produced by one provider load operation.
///
/// This raw state cannot expose its context. A concrete validation or
/// saved-plan verification transition must consume it before planners and
/// executors can obtain a [`ValidatedConfig`]. The type does not prevent a
/// caller from loading twice; it prevents either result from reaching those
/// consumers with resources validated by the other result.
pub struct ProviderLoad {
    context: WiringContext,
    load_errors: HashMap<String, String>,
}

/// Provider wiring whose loader diagnostics have been checked exactly once.
///
/// This type still exposes no context or factories. Concrete config validation
/// or saved-plan artifact verification must consume it before execution can
/// obtain a [`ValidatedConfig`].
pub(crate) struct CompleteProviderLoad {
    context: WiringContext,
}

/// A complete load bound to the canonical current configuration checked for
/// saved-plan secret verification.
///
/// Both fields are private so the pair cannot be detached from its provider
/// load before saved-plan artifact verification mints the executable owner.
pub(crate) struct CheckedSavedPlanInputs {
    load: CompleteProviderLoad,
    canonical_resources: Box<
        ValidationReady<CanonicalResourcePair<carina_core::parser::ExpandedInferredExportParam>>,
    >,
}

/// Schema and custom-type provider state used by collect-all validation and
/// lint.
///
/// A hard loader failure may produce this value with an empty context. It has
/// no transition into [`CompleteProviderLoad`] or [`ValidatedConfig`].
pub(crate) struct ReportingProviderLoad {
    context: WiringContext,
    load_errors: HashMap<String, String>,
}

/// Capability for entering the raw validation pipeline.
///
/// The type is nameable by `commands`, but its private field means only this
/// module can construct it. That keeps the pipeline's raw canonical-pair
/// result behind the owner-minting transitions.
pub(crate) struct ValidationPipelineAccess {
    provider_configuration: ProviderConfigurationPurpose,
    warning_policy: DeferredForWarningPolicy,
}

/// The same mode gates desired-resource and upstream-derived checks. Recovery
/// commands retain ordinary judgement but cannot obtain the full-check capability.
#[derive(Clone, Copy)]
pub(crate) enum ValidationMode {
    Full(FullValidation),
    Recovery,
}

/// Only the wiring transitions can mint permission to check function promises.
#[derive(Clone, Copy)]
pub(crate) struct FullValidation(());

/// The CLI's only boundary-promise exit borrows the existing full-check
/// capability. Neither validation mode nor its capability needs a new state.
pub(crate) fn complete_boundary_findings<T>(
    full: &FullValidation,
    findings: validation::SinkFindings<T>,
    errors: &mut validation::ConversionValidation<AppError>,
    subject: validation::FindingSubject,
) -> T {
    struct Permission<'a> {
        _full: &'a FullValidation,
    }
    impl validation::BoundaryPromiseCapability for Permission<'_> {}
    findings.into_full_validation(errors, subject, &Permission { _full: full })
}

impl ValidationMode {
    fn from_skip_resource_validation(skip: bool) -> Self {
        if skip {
            Self::Recovery
        } else {
            Self::Full(FullValidation(()))
        }
    }

    pub(crate) fn checks_resources(self) -> bool {
        matches!(self, Self::Full(_))
    }
}

enum ProviderConfigurationPurpose {
    SourceExecution,
    SavedPlanSecretCandidates,
}

/// Marker for a configuration that may still contain reusable module-template
/// nodes. Validation reports and editor/lint paths are allowed to operate in
/// this state, but planning and serialization entry points are not.
#[derive(Debug)]
pub struct TemplateConfig;

/// Marker for a configuration that passed the exhaustive root-graph audit.
///
/// The marker is carried by [`ValidatedConfig`] and its value is never exposed;
/// only this module can construct the owner that planning and apply accept.
#[derive(Debug)]
pub struct ExpandedConfig;

impl ValidationPipelineAccess {
    fn new() -> Self {
        Self {
            provider_configuration: ProviderConfigurationPurpose::SourceExecution,
            warning_policy: DeferredForWarningPolicy::Print,
        }
    }

    fn refresh_shadow() -> Self {
        Self {
            warning_policy: RefreshDesiredMode::warning_policy(),
            ..Self::new()
        }
    }

    pub(crate) fn publish_warnings(&self, publish: impl FnOnce()) {
        self.warning_policy.publish(publish);
    }

    fn saved_plan_secret_candidates() -> Self {
        Self {
            provider_configuration: ProviderConfigurationPurpose::SavedPlanSecretCandidates,
            warning_policy: DeferredForWarningPolicy::Print,
        }
    }

    pub(crate) fn check_provider_configuration<E>(
        &self,
        ctx: &WiringContext,
        parsed: &carina_core::parser::File<E, ParserPlaceholder, ParserPlaceholder>,
    ) -> Vec<AppError> {
        match self.provider_configuration {
            ProviderConfigurationPurpose::SourceExecution => {
                validate_provider_region_with_ctx(ctx, parsed)
            }
            // Current values supply only secret candidates. Full admission and
            // factory callbacks belong to the verified recorded configuration.
            ProviderConfigurationPurpose::SavedPlanSecretCandidates => {
                carina_core::validation::admission::configuration::provider::validate_keys(
                    &parsed.providers,
                    &ctx.configuration_factories(),
                )
                .err()
                .into_iter()
                .flat_map(|error| error.into_diagnostics())
                .map(|error| AppError::ProviderConfiguration(Box::new(error)))
                .collect()
            }
        }
    }

    /// Resolve both configuration snapshots inside the sealed validation
    /// pipeline. The capability cannot be constructed outside this module, so
    /// no other crate path can obtain an unowned canonical pair from this API.
    pub(crate) fn resolve_config_names<'s, E>(
        &self,
        ctx: &'s WiringContext,
        parsed: carina_core::parser::ModuleResolvedFile<E>,
        unresolved: carina_core::config_loader::UnresolvedConfigSnapshot,
    ) -> Result<ParserCanonicalResourcePair<'s, E>, Vec<AppError>> {
        resolve_config_names_with_ctx(self, ctx, parsed, unresolved)
    }
}

/// Provider wiring retained inside [`ValidatedConfig`] after a concrete
/// validation or saved-plan artifact-verification transition.
///
/// Its context accessor is crate-private. Production downstream entry points
/// receive the enclosing owner, so wiring cannot be detached from the exact
/// resources checked with it.
pub struct ValidatedWiring {
    load: CompleteProviderLoad,
}

#[derive(Debug)]
enum ValidationReadyOrigin {
    Parsed,
    SavedPlanArtifact,
    #[cfg(any(test, feature = "test-utils"))]
    Fixture,
}

/// Sealed payload accepted by [`ValidatedConfig`].
///
/// Production parsed configurations can enter this wrapper only with the
/// resolved file returned by the core bare-binding authority. Saved plans use
/// a separate private constructor because serialized artifacts contain no
/// parser-authored side data.
pub struct ValidationReady<R> {
    inner: R,
    origin: ValidationReadyOrigin,
    provider_plan: provider_mod::ProviderPlan,
}

impl ValidationReady<()> {
    fn from_saved_plan_artifact() -> Self {
        Self {
            inner: (),
            origin: ValidationReadyOrigin::SavedPlanArtifact,
            provider_plan: provider_mod::ProviderPlan::state_only(),
        }
    }
}

impl<R> ValidationReady<R> {
    #[cfg(any(test, feature = "test-utils"))]
    fn for_fixture(inner: R) -> Self {
        Self {
            inner,
            origin: ValidationReadyOrigin::Fixture,
            provider_plan: provider_mod::ProviderPlan::state_only(),
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn into_inner(self) -> R {
        self.inner
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn try_map_with_output_preserving_binding_use_resolution<T, O, E>(
        self,
        transform: impl FnOnce(R) -> Result<(T, O), E>,
    ) -> Result<(ValidationReady<T>, O), E> {
        let (inner, output) = transform(self.inner)?;
        Ok((
            ValidationReady {
                inner,
                origin: self.origin,
                provider_plan: self.provider_plan,
            },
            output,
        ))
    }

    async fn try_map_async_with_output_preserving_binding_use_resolution<T, O, E, F, Fut>(
        self,
        transform: F,
    ) -> Result<(ValidationReady<T>, O), E>
    where
        F: FnOnce(R) -> Fut,
        Fut: std::future::Future<Output = Result<(T, O), E>>,
    {
        let Self {
            inner,
            origin,
            provider_plan,
        } = self;
        // Configuration transitions retain large provider preparation futures.
        // Keep the inner phase off callers' stacks as transitions are composed.
        let (inner, output) = Box::pin(transform(inner)).await?;
        Ok((
            ValidationReady {
                inner,
                origin,
                provider_plan,
            },
            output,
        ))
    }

    async fn try_map_async_preserving_binding_use_resolution<T, E, F, Fut>(
        self,
        transform: F,
    ) -> Result<ValidationReady<T>, E>
    where
        F: FnOnce(R) -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
    {
        let inner = Box::pin(transform(self.inner)).await?;
        Ok(ValidationReady {
            inner,
            origin: self.origin,
            provider_plan: self.provider_plan,
        })
    }
}

impl<E> ValidationReady<ExpandedFile<E>> {
    fn from_resolved_file(file: carina_core::validation::ResolvedFile<E>) -> Self {
        let provider_plan = file.provider_plan();
        Self {
            inner: file.into_file(),
            origin: ValidationReadyOrigin::Parsed,
            provider_plan,
        }
    }
}

impl<E> ValidationReady<CanonicalResourcePair<E>> {
    fn from_resolved_pair(
        parsed: carina_core::validation::ResolvedFile<E>,
        unresolved: Vec<Resource>,
    ) -> Self {
        let provider_plan = parsed.provider_plan();
        Self {
            inner: CanonicalResourcePair::from_resolved_file(parsed, unresolved),
            origin: ValidationReadyOrigin::Parsed,
            provider_plan,
        }
    }
}

impl<R> std::ops::Deref for ValidationReady<R> {
    type Target = R;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// Provider wiring and the exact configuration state validated against it.
///
/// Callers outside validation cannot construct this owner by pairing arbitrary
/// resources with unrelated wiring:
///
/// ```compile_fail,E0451
/// use carina_cli::wiring::{CanonicalResourcePair, ValidatedConfig, ValidatedWiring};
/// use carina_core::parser::InferredExportParam;
///
/// fn rebind(
///     wiring: ValidatedWiring,
///     resources: CanonicalResourcePair<InferredExportParam>,
/// ) {
///     let _ = ValidatedConfig { wiring, resources };
/// }
/// ```
///
/// A raw canonical pair is not accepted by saved-plan recording, which takes
/// the completed-plan owner that retains its validated wiring:
///
/// ```compile_fail,E0308
/// use carina_cli::commands::plan::PlanFileContents;
/// use carina_cli::wiring::CanonicalResourcePair;
/// use carina_core::parser::InferredExportParam;
///
/// fn record_unbound(
///     contents: PlanFileContents,
///     resources: CanonicalResourcePair<InferredExportParam>,
/// ) {
///     let _ = contents.record(&resources, Vec::new());
/// }
/// ```
///
/// Validated resources cannot be replaced while retaining their original
/// wiring owner:
///
/// ```compile_fail,E0614
/// use carina_cli::wiring::ValidatedConfig;
/// use carina_core::parser::InferredFile;
///
/// fn replace_resources(mut config: ValidatedConfig<InferredFile>, other: InferredFile) {
///     *config = other;
/// }
/// ```
///
/// Two owners cannot swap their validated resources independently of their
/// wiring:
///
/// ```compile_fail,E0614
/// use carina_cli::wiring::ValidatedConfig;
/// use carina_core::parser::InferredFile;
///
/// fn swap_resources(
///     mut first: ValidatedConfig<InferredFile>,
///     mut second: ValidatedConfig<InferredFile>,
/// ) {
///     std::mem::swap(&mut *first, &mut *second);
/// }
/// ```
///
/// A raw parsed file is not the payload stored by this owner. The binding-use
/// authority must first consume every parser-side pending slot and mint the
/// sealed validation-ready witness:
///
/// ```compile_fail,E0308
/// use carina_cli::wiring::{ValidatedConfig, ValidatedWiring};
/// use carina_core::parser::InferredFile;
///
/// fn bypass_binding_use_validation(wiring: ValidatedWiring, raw: InferredFile) {
///     let _ = ValidatedConfig::<InferredFile> {
///         wiring,
///         resources: raw,
///     };
/// }
/// ```
pub struct ValidatedConfig<
    R = CanonicalResourcePair<ExpandedInferredExportParam>,
    C = ExpandedConfig,
> {
    wiring: ValidatedWiring,
    resources: ValidationReady<R>,
    config_state: std::marker::PhantomData<C>,
}

impl<R, C> ValidatedConfig<R, C> {
    pub fn provider_plan(&self) -> &provider_mod::ProviderPlan {
        &self.resources.provider_plan
    }
}

impl<R: fmt::Debug, C> fmt::Debug for ValidatedConfig<R, C> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ValidatedConfig")
            .field("resources", &self.resources.inner)
            .finish()
    }
}

/// One or more validation diagnostics.
///
/// The inner vector is private and every constructor establishes the
/// non-empty invariant, so a failed validation report cannot carry an empty
/// diagnostic list.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct OrdinaryErrorRefs<'a>(Vec<&'a AppError>);
#[cfg(test)]
impl<'a> OrdinaryErrorRefs<'a> {
    pub(crate) fn iter(&self) -> impl Iterator<Item = &'a AppError> + '_ {
        self.0.iter().copied()
    }
}
#[cfg(test)]
impl<'a> std::ops::Deref for OrdinaryErrorRefs<'a> {
    type Target = [&'a AppError];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug)]
pub(crate) struct NonEmptyValidationErrors(Vec<crate::error::PresentedAppError>);

#[derive(Debug)]
pub(crate) struct EmptyValidationErrors;

impl TryFrom<Vec<AppError>> for NonEmptyValidationErrors {
    type Error = EmptyValidationErrors;

    fn try_from(errors: Vec<AppError>) -> Result<Self, Self::Error> {
        if errors.is_empty() {
            Err(EmptyValidationErrors)
        } else {
            Ok(Self(errors.into_iter().map(Into::into).collect()))
        }
    }
}

impl NonEmptyValidationErrors {
    pub(crate) fn from_presented(
        errors: Vec<crate::error::PresentedAppError>,
    ) -> Result<Self, EmptyValidationErrors> {
        if errors.is_empty() {
            Err(EmptyValidationErrors)
        } else {
            Ok(Self(errors))
        }
    }
    pub(crate) fn as_slice(&self) -> &[crate::error::PresentedAppError] {
        &self.0
    }

    pub(crate) fn into_vec(self) -> Vec<crate::error::PresentedAppError> {
        self.0
    }

    fn extend(&mut self, errors: impl IntoIterator<Item = AppError>) {
        self.0.extend(errors.into_iter().map(Into::into));
    }
}

/// Publish a phase only after consuming the session that checked it.
pub(crate) fn settle_type_checks<T, E: std::fmt::Display>(
    checks: carina_core::validation::deferred_types::ProviderTypeCheckResult<Result<T, E>>,
    make_error: impl FnOnce(String) -> E,
) -> Result<T, E> {
    settle_type_checks_with_warning_policy(checks, make_error, DeferredForWarningPolicy::Print)
}

fn settle_type_checks_with_warning_policy<T, E: std::fmt::Display>(
    checks: carina_core::validation::deferred_types::ProviderTypeCheckResult<Result<T, E>>,
    make_error: impl FnOnce(String) -> E,
    warning_policy: DeferredForWarningPolicy,
) -> Result<T, E> {
    settle_type_checks_buffered(checks, make_error, warning_policy, None)
}

fn settle_type_checks_buffered<T, E: std::fmt::Display>(
    checks: carina_core::validation::deferred_types::ProviderTypeCheckResult<Result<T, E>>,
    make_error: impl FnOnce(String) -> E,
    warning_policy: DeferredForWarningPolicy,
    warnings: Option<&mut Vec<carina_core::parser::ParseWarning>>,
) -> Result<T, E> {
    let mut sink = CliTypeCheckSink {
        errors: Vec::new(),
        warning_policy,
        warnings,
    };
    let result = checks.publish(&mut sink);
    if sink.errors.is_empty() {
        return result;
    }
    if let Err(error) = result {
        sink.errors.insert(0, error.to_string());
    }
    Err(make_error(sink.errors.join("\n")))
}

/// Only persisted upstream admission introduces a typed primary error that must
/// survive additional diagnostics. Existing settlement retains main's factory.
pub(crate) fn settle_upstream_admission<T>(
    checks: carina_core::validation::deferred_types::ProviderTypeCheckResult<
        Result<T, carina_core::upstream_exports::UpstreamExportAdmissionError>,
    >,
) -> Result<T, crate::error::UpstreamLoadFailure> {
    let mut sink = CliTypeCheckSink {
        errors: vec![],
        warning_policy: DeferredForWarningPolicy::Print,
        warnings: None,
    };
    match checks.publish(&mut sink) {
        Err(error) => Err(crate::error::UpstreamLoadFailure::Admission {
            error: Box::new(error),
            diagnostics: sink.errors,
        }),
        Ok(value) if sink.errors.is_empty() => Ok(value),
        Ok(_) => Err(AppError::Validation(sink.errors.join("\n")).into()),
    }
}

struct CliTypeCheckSink<'a> {
    errors: Vec<String>,
    warning_policy: DeferredForWarningPolicy,
    warnings: Option<&'a mut Vec<carina_core::parser::ParseWarning>>,
}

/// A failed directory parse cannot establish a complete provider catalog.
/// Keep the parse failure and check declarations in every readable valid file
/// under that same explicitly unloaded authority.
pub(crate) fn failed_configuration_report<T>(
    path: &ResolvedPath,
    error: AppError,
    environment: carina_core::EnvironmentSnapshot,
) -> carina_core::validation::deferred_types::ProviderTypeCheckResult<Result<T, AppError>> {
    carina_core::validation::deferred_types::TypeCheckSession::run(
        &carina_core::parser::ProviderContext::new(environment),
        |session| {
            let mut errors = vec![error.to_string()];
            let files = if path.is_file() {
                vec![path.clone()]
            } else {
                carina_core::config_loader::find_crn_files_in_dir(path).unwrap_or_default()
            };
            for file in files {
                if let Ok(source) = file.read_to_string()
                    && let Ok(mut parsed) = carina_core::parser::parse_file(
                        &source,
                        &file.source_label(),
                        session.catalog(),
                    )
                {
                    errors.extend(
                        validation::resolve_file_type_exprs(&mut parsed, session)?
                            .into_iter()
                            .map(|error| error.to_string()),
                    );
                }
            }
            Err(AppError::Validation(errors.join("\n")))
        },
    )
}

/// A failed source load retains its primary error and recovered sibling findings.
/// Only these constructors choose recovery's schema context; report consumers
/// cannot accidentally retry a known secret slot as an ordinary expression.
pub(crate) struct FailedValidateConfiguration {
    errors: Vec<AppError>,
    provider_warnings: Vec<carina_core::parser::ParseWarning>,
    parser_warnings: Vec<carina_core::parser::ParseWarning>,
}

impl FailedValidateConfiguration {
    pub(crate) fn before_providers(
        path: &ResolvedPath,
        error: AppError,
        environment: carina_core::EnvironmentSnapshot,
    ) -> Self {
        Self::recover(path, error, &ProviderContext::new(environment))
    }

    fn after_providers(path: &ResolvedPath, error: AppError, loaded: &ProviderContext) -> Self {
        let mut context = ProviderContext::new(loaded.environment.clone());
        context.provider_config_schemas = loaded.provider_config_schemas.clone();
        Self::recover(path, error, &context)
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        Vec<AppError>,
        Vec<carina_core::parser::ParseWarning>,
        Vec<carina_core::parser::ParseWarning>,
    ) {
        (self.errors, self.provider_warnings, self.parser_warnings)
    }

    fn recover(path: &ResolvedPath, error: AppError, context: &ProviderContext) -> Self {
        let checks =
            carina_core::validation::deferred_types::TypeCheckSession::run(context, |session| {
                let mut errors = vec![error];
                let mut parser_warnings = Vec::new();
                let files = if path.is_file() {
                    vec![path.clone()]
                } else {
                    carina_core::config_loader::find_crn_files_in_dir(path).unwrap_or_default()
                };
                for file in files {
                    let Ok(source) = file.read_to_string() else {
                        continue;
                    };
                    let mut parsed = match carina_core::config_loader::ParsedSourceBuffer::parse(
                        &source,
                        &file.source_label(),
                        session.catalog(),
                    ) {
                        Ok(buffer) => buffer.parsed().clone(),
                        Err(_) => {
                            // Syntax findings survive value failures such as a
                            // duplicate let, just as they do in editor buffers.
                            if let Ok(metadata) = carina_core::parser::parse_syntax_inventory(
                                &source,
                                &file.source_label(),
                            ) {
                                errors.extend(
                                    validation::resource_directive_findings(&metadata)
                                        .iter()
                                        .cloned()
                                        .map(|finding| {
                                            AppError::ResourceDirective(Box::new(finding))
                                        }),
                                );
                            }
                            continue;
                        }
                    };
                    parser_warnings.extend(parsed.warnings.iter().cloned().map(|mut warning| {
                        warning
                            .file
                            .get_or_insert_with(|| file.source_label().display().to_string());
                        warning
                    }));
                    errors.extend(
                        validation::resource_directive_findings(&parsed.parser_binding_metadata)
                            .iter()
                            .cloned()
                            .map(|finding| AppError::ResourceDirective(Box::new(finding))),
                    );
                    match validation::resolve_file_type_exprs(&mut parsed, session) {
                        Ok(findings) => errors.extend(
                            findings
                                .into_iter()
                                .map(|finding| AppError::TypeResolution(Box::new(finding))),
                        ),
                        Err(error) => errors.push(AppError::AnalysisInvariant(error)),
                    }
                }
                (errors, parser_warnings)
            });
        let ((mut errors, parser_warnings), sink) = settle_provider_checks(checks);
        errors.extend(sink.errors);
        Self {
            errors,
            provider_warnings: sink.warnings,
            parser_warnings,
        }
    }
}

impl carina_core::validation::deferred_types::ProviderTypeCheckSink for CliTypeCheckSink<'_> {
    fn record(
        &mut self,
        diagnostic: carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic,
    ) {
        match diagnostic {
            carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic::Deferred(warning) => {
                let warning = warning.into_warning();
                if let Some(warnings) = self.warnings.as_mut() {
                    warnings.push(warning);
                } else {
                    self.warning_policy.publish(|| {
                        crate::commands::validate::print_provider_type_warning(&warning);
                    });
                }
            }
            carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic::UnsettledLoadedCheck(error) => self.errors.push(error.into_warning().message),
        }
    }
}

pub(crate) type ValidationProviderCatalog<'a> =
    dyn carina_core::validation::deferred_types::ProviderTypeCheckContext + 'a;

pub(crate) trait ValidationProviderCatalogExt {
    fn type_context<'a, E, D, B: BindingAddress>(
        &'a self,
        file: &'a carina_core::parser::retained::JudgedFile<'_, E, D, B>,
        signatures: &'a carina_core::module_resolver::ResolvedModuleSignatures,
    ) -> validation::ValidationTypeContext<'a, B>
    where
        D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>;
}

impl ValidationProviderCatalogExt for ValidationProviderCatalog<'_> {
    fn type_context<'a, E, D, B: BindingAddress>(
        &'a self,
        file: &'a carina_core::parser::retained::JudgedFile<'_, E, D, B>,
        signatures: &'a carina_core::module_resolver::ResolvedModuleSignatures,
    ) -> validation::ValidationTypeContext<'a, B>
    where
        D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        validation::ValidationTypeContext::in_session(file, self, signatures)
    }
}

/// Terminal validation output, constructed only from a scoped settlement.
pub(crate) struct ValidationReport<
    'a,
    T = carina_core::identifier::PrefixCanonicalized<
        'a,
        carina_core::parser::ModuleResolvedInferredFile,
    >,
> {
    result: Result<T, NonEmptyValidationErrors>,
    authored_inputs: carina_core::input_rules::AuthoredInputs,
    warnings: Vec<carina_core::parser::ParseWarning>,
    input_warnings: Vec<carina_core::input_rules::InputFinding>,
    early_warnings: Vec<crate::commands::ConfigurationWarning>,
    parser_warnings: Vec<carina_core::parser::ParseWarning>,
    schemas: &'a SchemaRegistry,
}

pub(crate) struct ValidationReportParts<'a, T> {
    pub result: Result<T, NonEmptyValidationErrors>,
    pub schemas: &'a SchemaRegistry,
    pub warnings: Vec<carina_core::parser::ParseWarning>,
    pub input_warnings: Vec<carina_core::input_rules::InputFinding>,
    pub early_warnings: Vec<crate::commands::ConfigurationWarning>,
    pub parser_warnings: Vec<carina_core::parser::ParseWarning>,
}

impl ValidationReport<'_> {
    /// Explicit validate/editor preview only. Execution-oriented validation
    /// retains the effect-specific input gate instead.
    pub(crate) fn check_authored_inputs(mut self) -> Self {
        let mut errors = Vec::new();
        for outcome in
            carina_core::input_rules::check_authored_inputs(&self.authored_inputs, self.schemas)
        {
            match outcome {
                carina_core::input_rules::AuthoredInputOutcome::Finding(finding) => {
                    match finding.severity() {
                        carina_core::input_rules::InputFindingSeverity::Error => {
                            errors.push(AppError::InputFinding(Box::new(finding)));
                        }
                        carina_core::input_rules::InputFindingSeverity::Warning => {
                            self.input_warnings.push(finding);
                        }
                    }
                }
                carina_core::input_rules::AuthoredInputOutcome::Pending(_) => {}
                carina_core::input_rules::AuthoredInputOutcome::PreparationFailed(error) => {
                    errors.push(AppError::InputPreparation(error));
                }
            }
        }
        self.result = append_load_findings(self.result, errors);
        self
    }
}

struct ValidationReportSink {
    warnings: Vec<carina_core::parser::ParseWarning>,
    errors: Vec<AppError>,
}
impl carina_core::validation::deferred_types::ProviderTypeCheckSink for ValidationReportSink {
    fn record(
        &mut self,
        diagnostic: carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic,
    ) {
        match diagnostic {
            carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic::Deferred(warning) => self.warnings.push(warning.into_warning()),
            carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic::UnsettledLoadedCheck(error) => self.errors.push(AppError::ProviderTypeCheck(Box::new(error.into_warning()))),
        }
    }
}

fn settle_provider_checks<T>(
    checks: carina_core::validation::deferred_types::ProviderTypeCheckResult<T>,
) -> (T, ValidationReportSink) {
    let mut sink = ValidationReportSink {
        warnings: Vec::new(),
        errors: Vec::new(),
    };
    (checks.publish(&mut sink), sink)
}

impl<'a, T> ValidationReport<'a, T> {
    fn settle(
        checks: carina_core::validation::deferred_types::ProviderTypeCheckResult<
            crate::commands::ConfigurationValidation<T>,
        >,
        schemas: &'a SchemaRegistry,
    ) -> Self {
        let (
            crate::commands::ConfigurationValidation {
                result,
                authored_inputs,
                warnings,
            },
            sink,
        ) = settle_provider_checks(checks);
        let result = append_load_findings(result, sink.errors);
        let mut early_warnings = Vec::new();
        let mut parser_warnings = Vec::new();
        for warning in warnings {
            match warning {
                crate::commands::ConfigurationWarning::Parser(warning) => {
                    parser_warnings.push(warning)
                }
                warning => early_warnings.push(warning),
            }
        }
        Self {
            result,
            authored_inputs,
            warnings: sink.warnings,
            input_warnings: Vec::new(),
            early_warnings,
            parser_warnings,
            schemas,
        }
    }
    #[cfg(test)]
    pub(crate) fn provider_type_warnings(&self) -> Vec<&carina_core::parser::ParseWarning> {
        self.early_warnings
            .iter()
            .filter_map(|warning| match warning {
                crate::commands::ConfigurationWarning::Provider(warning) => Some(warning),
                _ => None,
            })
            .chain(self.warnings.iter())
            .collect()
    }
    #[cfg(test)]
    pub(crate) fn errors(&self) -> OrdinaryErrorRefs<'_> {
        OrdinaryErrorRefs(match &self.result {
            Ok(_) => Vec::new(),
            Err(errors) => errors
                .as_slice()
                .iter()
                .filter_map(|error| match error {
                    crate::error::PresentedAppError::Ordinary(error) => Some(error),
                    crate::error::PresentedAppError::Conversion(_)
                    | crate::error::PresentedAppError::FunctionPromise(_) => None,
                })
                .collect(),
        })
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn into_errors(self) -> Vec<AppError> {
        match self.into_parts().0 {
            Ok(_) => Vec::new(),
            Err(errors) => errors
                .into_vec()
                .into_iter()
                .map(crate::error::PresentedAppError::into_rendered)
                .collect(),
        }
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn into_result(self) -> Result<T, NonEmptyValidationErrors> {
        self.into_parts().0
    }
    pub(crate) fn print_warnings(&self) {
        for warning in &self.early_warnings {
            match warning {
                crate::commands::ConfigurationWarning::Dependency(warning) => {
                    eprintln!("warning: {warning}")
                }
                crate::commands::ConfigurationWarning::Provider(warning) => {
                    crate::commands::validate::print_provider_type_warning(warning)
                }
                crate::commands::ConfigurationWarning::Parser(_) => {}
            }
        }
        for warning in &self.warnings {
            crate::commands::validate::print_provider_type_warning(warning);
        }
        for warning in &self.input_warnings {
            crate::commands::validate::print_input_warning(warning);
        }
    }

    pub(crate) fn into_parts(self) -> (Result<T, NonEmptyValidationErrors>, &'a SchemaRegistry) {
        (self.result, self.schemas)
    }

    pub(crate) fn into_diagnostic_parts(self) -> ValidationReportParts<'a, T> {
        ValidationReportParts {
            result: self.result,
            schemas: self.schemas,
            warnings: self.warnings,
            input_warnings: self.input_warnings,
            early_warnings: self.early_warnings,
            parser_warnings: self.parser_warnings,
        }
    }

    #[cfg(test)]
    pub(crate) fn schemas(&self) -> &SchemaRegistry {
        self.schemas
    }
}

#[allow(clippy::too_many_arguments)]
fn validation_report_from<'a>(
    context: &'a WiringContext,
    load_errors: &HashMap<String, String>,
    parsed: &carina_core::config_loader::InferredRootDirectory,
    base_dir: &ResolvedPath,
    skip_resource_validation: bool,
    duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
) -> ValidationReport<'a> {
    validation_report_with(
        context,
        load_errors,
        parsed,
        base_dir,
        ValidationMode::from_skip_resource_validation(skip_resource_validation),
        duplicate_declarations,
        crate::commands::ConfigNameResolution::EvaluatedOnly,
        |parsed, _catalog| Ok(parsed),
    )
}

#[allow(clippy::too_many_arguments)]
fn validation_report_with<'a, T>(
    context: &'a WiringContext,
    load_errors: &HashMap<String, String>,
    parsed: &carina_core::config_loader::InferredRootDirectory,
    base_dir: &ResolvedPath,
    mode: ValidationMode,
    duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
    name_resolution: crate::commands::ConfigNameResolution,
    finish: impl FnOnce(
        carina_core::identifier::PrefixCanonicalized<
            'a,
            carina_core::parser::ModuleResolvedInferredFile,
        >,
        &ValidationProviderCatalog<'_>,
    ) -> Result<T, AppError>,
) -> ValidationReport<'a, T> {
    let catalog = context.validation_catalog(&parsed.providers, load_errors);
    let load_findings = provider_load_findings(context, load_errors, &parsed.providers, mode);
    let checks =
        carina_core::validation::deferred_types::TypeCheckSession::run(&catalog, |catalog| {
            let crate::commands::ConfigurationValidation {
                result,
                authored_inputs,
                warnings,
            } = crate::commands::validate_and_resolve_report_inner(
                &ValidationPipelineAccess::new(),
                parsed.clone(),
                base_dir,
                context,
                catalog,
                load_errors,
                mode,
                duplicate_declarations,
                name_resolution,
            );
            let result = match result {
                Ok(crate::commands::ResolvedConfig::Evaluated { parsed }) => {
                    finish(*parsed, catalog).map_err(|error| {
                        NonEmptyValidationErrors::try_from(vec![error])
                            .expect("one readiness error")
                    })
                }
                Ok(crate::commands::ResolvedConfig::Paired { .. }) => {
                    unreachable!("evaluated-only validation returned pair")
                }
                Err(errors) => Err(errors),
            };
            crate::commands::ConfigurationValidation {
                result: append_load_findings(result, load_findings),
                authored_inputs,
                warnings,
            }
        });
    ValidationReport::settle(checks, context.schemas())
}

fn append_load_findings<T>(
    result: Result<T, NonEmptyValidationErrors>,
    findings: Vec<AppError>,
) -> Result<T, NonEmptyValidationErrors> {
    if findings.is_empty() {
        return result;
    }
    match result {
        Ok(_) => {
            Err(NonEmptyValidationErrors::try_from(findings).expect("load findings are nonempty"))
        }
        Err(mut errors) => {
            errors.extend(findings);
            Err(errors)
        }
    }
}

fn provider_load_findings<P: PlaceholderKind, B: BindingAddress>(
    context: &WiringContext,
    load_errors: &HashMap<String, String>,
    providers: &[ProviderConfig<P, B>],
    mode: ValidationMode,
) -> Vec<AppError> {
    let mut findings = sorted_provider_load_errors(load_errors);
    if mode.checks_resources() {
        let missing = providers
            .iter()
            .filter(|provider| {
                provider.is_default()
                    && !context.known_providers.contains(&provider.name)
                    && !load_errors.contains_key(&provider.name)
            })
            .map(|provider| provider.name.as_str())
            .collect::<BTreeSet<_>>();
        for name in missing {
            let provider = providers
                .iter()
                .find(|provider| provider.name == name && provider.is_default())
                .expect("declared provider");
            findings.push(AppError::Validation(if provider.source.is_none() {
                crate::commands::missing_provider_source_message(name)
            } else {
                format!("Provider '{name}' schemas are unavailable")
            }));
        }
    }
    findings
}

fn sorted_provider_load_errors(load_errors: &HashMap<String, String>) -> Vec<AppError> {
    let mut load_errors = load_errors.iter().collect::<Vec<_>>();
    load_errors.sort_unstable_by_key(|(provider, _)| *provider);
    load_errors
        .into_iter()
        .map(|(_provider, reason)| AppError::Validation(reason.clone()))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn resolve_config_pair_errors_with_context(
    access: &ValidationPipelineAccess,
    context: &WiringContext,
    load_errors: &HashMap<String, String>,
    parsed: carina_core::config_loader::InferredRootDirectory,
    unresolved: carina_core::config_loader::UnresolvedConfigSnapshot,
    base_dir: &ResolvedPath,
    mode: ValidationMode,
    duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
) -> Result<ReadyConfigPair, NonEmptyValidationErrors> {
    let catalog = context.validation_catalog(&parsed.providers, load_errors);
    let load_findings = provider_load_findings(context, load_errors, &parsed.providers, mode);
    resolve_config_pair_errors_with_catalog(
        access,
        ProviderValidationInputs {
            context,
            catalog,
            load_findings,
        },
        parsed,
        unresolved,
        base_dir,
        mode,
        duplicate_declarations,
    )
}

/// A pair whose final binding checks have run and whose provider checks are
/// settled before it can leave the validation pipeline.
type ReadyConfigPair = ValidationReady<CanonicalResourcePair<ExpandedInferredExportParam>>;

struct ProviderValidationInputs<'a> {
    context: &'a WiringContext,
    catalog: carina_core::parser::ProviderContext,
    load_findings: Vec<AppError>,
}

/// Resolve and settle using the same catalog through binding readiness.
fn resolve_config_pair_errors_with_catalog(
    access: &ValidationPipelineAccess,
    providers: ProviderValidationInputs<'_>,
    parsed: carina_core::config_loader::InferredRootDirectory,
    unresolved: carina_core::config_loader::UnresolvedConfigSnapshot,
    base_dir: &ResolvedPath,
    mode: ValidationMode,
    duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
) -> Result<ReadyConfigPair, NonEmptyValidationErrors> {
    let ProviderValidationInputs {
        context,
        catalog,
        load_findings,
    } = providers;
    let checks =
        carina_core::validation::deferred_types::TypeCheckSession::run(&catalog, |catalog| {
            let result = crate::commands::validate_and_resolve_errors_inner(
                access,
                parsed,
                base_dir,
                context,
                catalog,
                &HashMap::new(),
                mode,
                duplicate_declarations,
                crate::commands::ConfigNameResolution::Paired(Box::new(unresolved)),
            )
            .and_then(|resolved| {
                let resources = match resolved {
                    crate::commands::ResolvedConfig::Paired { resources } => resources,
                    crate::commands::ResolvedConfig::Evaluated { .. } => {
                        unreachable!("paired validation returned evaluated-only")
                    }
                };
                resolve_pair_binding_uses(*resources, base_dir, context, catalog)
                    .map(|(parsed, unresolved)| {
                        ValidationReady::from_resolved_pair(parsed, unresolved)
                    })
                    .map_err(|error| {
                        NonEmptyValidationErrors::try_from(vec![error])
                            .expect("one readiness error")
                    })
            });
            append_load_findings(result, load_findings)
        });
    let (result, sink) = settle_provider_checks(checks);
    access.publish_warnings(|| {
        for warning in sink.warnings {
            crate::commands::validate::print_provider_type_warning(&warning);
        }
    });
    append_load_findings(result, sink.errors)
}

#[allow(clippy::too_many_arguments)]
fn resolve_config_pair_with_context(
    context: &WiringContext,
    load_errors: &HashMap<String, String>,
    parsed: carina_core::config_loader::InferredRootDirectory,
    unresolved: carina_core::config_loader::UnresolvedConfigSnapshot,
    base_dir: &ResolvedPath,
    skip_resource_validation: bool,
    duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
) -> Result<ReadyConfigPair, AppError> {
    resolve_config_pair_errors_with_context(
        &ValidationPipelineAccess::new(),
        context,
        load_errors,
        parsed,
        unresolved,
        base_dir,
        ValidationMode::from_skip_resource_validation(skip_resource_validation),
        duplicate_declarations,
    )
    .map_err(|errors| crate::commands::collapse_presented_errors(errors.into_vec()))
}

fn binding_use_report_error(report: carina_core::validation::BindingUseReport) -> AppError {
    AppError::BindingUseReport(Box::new(report))
}

fn resolve_file_error(error: carina_core::validation::ResolveFileError) -> AppError {
    match error {
        carina_core::validation::ResolveFileError::Unjudged(error) => {
            AppError::Config(error.to_string())
        }
        carina_core::validation::ResolveFileError::SecretUse(finding) => {
            AppError::SecretUse(finding)
        }
        carina_core::validation::ResolveFileError::Expression(finding) => {
            AppError::ExpressionType(finding)
        }
        carina_core::validation::ResolveFileError::ResourceDirective(finding) => {
            AppError::ResourceDirective(finding)
        }
        carina_core::validation::ResolveFileError::BindingUse(report) => {
            binding_use_report_error(report)
        }
        carina_core::validation::ResolveFileError::Expansion(error) => error.into(),
    }
}

fn require_expanded_config<E>(
    file: carina_core::identifier::ModuleResolvedFileRead<'_, E>,
    base_dir: &ResolvedPath,
) -> Result<(), AppError>
where
    E: carina_core::parser::ExportParamLike<ParserPlaceholder, AbsoluteBindingAddress>,
{
    file.ensure_expanded_root_graph()
        .map_err(|error| AppError::Config(error.display_relative_to(&base_dir.source_label())))
}

fn resolve_file_binding_uses<E: IntoExpandedExportParam<AbsoluteBindingAddress>>(
    file: carina_core::identifier::PrefixCanonicalized<
        '_,
        carina_core::parser::ModuleResolvedFile<E>,
    >,
    base_dir: &ResolvedPath,
    context: &WiringContext,
    catalog: &ValidationProviderCatalog<'_>,
) -> Result<carina_core::validation::ResolvedFile<E::Expanded>, AppError> {
    let module_signatures = file.parsed().module_signatures(base_dir, catalog.catalog());
    file.resolve_binding_uses(context.schemas(), catalog, &module_signatures)
        .map_err(resolve_file_error)
}

fn resolve_pair_binding_uses<E: IntoExpandedExportParam<AbsoluteBindingAddress>>(
    pair: ParserCanonicalResourcePair<'_, E>,
    base_dir: &ResolvedPath,
    context: &WiringContext,
    catalog: &ValidationProviderCatalog<'_>,
) -> Result<
    (
        carina_core::validation::ResolvedFile<E::Expanded>,
        Vec<Resource>,
    ),
    AppError,
> {
    require_expanded_config(pair.parsed(), base_dir)?;
    let (parsed, unresolved) = pair.into_parts();
    let parsed = resolve_file_binding_uses(parsed, base_dir, context, catalog)?;
    let unresolved = unresolved
        .into_iter()
        .map(|resource| resource.into_expanded(context.schemas()))
        .collect::<Result<_, _>>()?;
    Ok((parsed, unresolved))
}

/// Loader events keep their source type until command presentation. Successful
/// trust/cache notices are informational; failure notices accompany an error.
pub(crate) enum ProviderLoadEvent {
    Failure(String),
    Resolver(carina_provider_resolver::ProviderLoadNotice),
    Cache(carina_plugin_host::WasmLoadNotice),
}

impl ProviderLoadEvent {
    pub(crate) fn render_human(&self, color: ColorMode) -> String {
        match self {
            Self::Failure(message) => message.red(color).to_string(),
            Self::Resolver(notice) => notice.to_string(),
            Self::Cache(notice) => notice.to_string(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ProviderNoticeSink(std::sync::Arc<std::sync::Mutex<ProviderNoticeCallback>>);
type ProviderNoticeCallback = Box<dyn FnMut(ProviderLoadEvent) + Send>;

impl ProviderNoticeSink {
    pub(crate) fn new(sink: impl FnMut(ProviderLoadEvent) + Send + 'static) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(Box::new(sink))))
    }
    pub(crate) fn emit(&self, notice: ProviderLoadEvent) {
        self.0.lock().expect("provider notice sink poisoned")(notice);
    }
}

impl ProviderLoad {
    pub(crate) fn load_configuration_using(
        runtime: &CommandRuntime,
        project: &ResolvedPath,
        base: &ProviderContext,
        load: impl FnOnce(
            &CommandRuntime,
            &[ProviderLoadingConfig],
            &ResolvedPath,
        ) -> Result<Self, AppError>,
    ) -> Result<(Self, carina_core::config_loader::LoadedConfig), AppError> {
        let sources = carina_core::config_loader::ProviderConfigurationSources::read(project)
            .map_err(|error| AppError::ConfigurationLoad(Box::new(error)))?;
        let providers = load(runtime, sources.providers(), project)?;
        let configuration = providers
            .context
            .load_configuration_sources(sources, base)?;
        Ok((providers, configuration))
    }

    pub(crate) fn load_configuration(
        runtime: &CommandRuntime,
        project: &ResolvedPath,
        base: &ProviderContext,
        notices: &mut ProviderNoticeSink,
    ) -> Result<(Self, carina_core::config_loader::LoadedConfig), AppError> {
        Self::load_configuration_using(runtime, project, base, |runtime, providers, project| {
            Self::load_loading(runtime, providers, project, notices)
        })
    }

    /// Retain the real paired validation source for optional desired preparation.
    /// Read-only validation remains authoritative for whether refresh may run.
    pub(crate) fn validate_state_refresh_config(
        self,
        parsed: carina_core::config_loader::InferredRootDirectory,
        unresolved: carina_core::config_loader::UnresolvedConfigSnapshot,
        base_dir: &ResolvedPath,
        duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
    ) -> Result<ValidatedStateRefresh, AppError> {
        let desired_source = resolve_config_pair_errors_with_context(
            &ValidationPipelineAccess::refresh_shadow(),
            &self.context,
            &self.load_errors,
            parsed.clone(),
            unresolved,
            base_dir,
            ValidationMode::Recovery,
            duplicate_declarations,
        )
        .inspect_err(|_| {
            // Validation errors can contain values; keep this record value-free.
            log::debug!(
                "State refresh desired source unavailable; retaining previous secret hashes"
            );
        })
        .ok();
        let configuration =
            self.validate_read_only_config(parsed, base_dir, duplicate_declarations)?;
        Ok(ValidatedStateRefresh {
            configuration,
            desired_source,
        })
    }

    /// Load the providers declared by one command configuration.
    #[cfg(test)]
    pub(crate) fn load<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        providers: &[ProviderConfig<P, B>],
        base_dir: &ResolvedPath,
        notices: &mut ProviderNoticeSink,
    ) -> Result<Self, AppError> {
        Self::load_loading(
            runtime,
            &provider_loading_configs(providers),
            base_dir,
            notices,
        )
    }

    pub(crate) fn load_loading(
        runtime: &CommandRuntime,
        providers: &[ProviderLoadingConfig],
        base_dir: &ResolvedPath,
        notices: &mut ProviderNoticeSink,
    ) -> Result<Self, AppError> {
        let (factories, load_errors) =
            build_factories_from_providers(runtime, providers, base_dir, notices)?;
        Ok(Self {
            context: WiringContext::from_loading(runtime, factories, providers)?,
            load_errors,
        })
    }

    /// Attempt one provider load while retaining a context for collect-all diagnostics.
    ///
    /// A hard loader error prevents factories from being trusted, so validation and
    /// lint continue with an empty context and report the loader error alongside
    /// schema-independent findings.
    pub(crate) fn load_reporting<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        providers: &[ProviderConfig<P, B>],
        base_dir: &ResolvedPath,
        notices: &mut ProviderNoticeSink,
    ) -> Result<(ReportingProviderLoad, Option<AppError>), AppError> {
        let providers = provider_loading_configs(providers);
        Self::load_reporting_loading(runtime, &providers, base_dir, notices)
    }

    pub(crate) fn load_reporting_loading(
        runtime: &CommandRuntime,
        providers: &[ProviderLoadingConfig],
        base_dir: &ResolvedPath,
        notices: &mut ProviderNoticeSink,
    ) -> Result<(ReportingProviderLoad, Option<AppError>), AppError> {
        Ok(
            match build_schema_factories_from_providers(runtime, providers, base_dir, notices) {
                Ok((factories, load_errors)) => (
                    ReportingProviderLoad {
                        context: WiringContext::from_loading(runtime, factories, providers)?,
                        load_errors,
                    },
                    None,
                ),
                Err(error) => (
                    ReportingProviderLoad {
                        context: WiringContext::from_loading(runtime, Vec::new(), providers)?,
                        load_errors: HashMap::new(),
                    },
                    Some(error),
                ),
            },
        )
    }

    /// Consume the loader result after proving that every declared provider
    /// loaded successfully.
    pub(crate) fn into_complete(self) -> Result<CompleteProviderLoad, AppError> {
        let Self {
            context,
            load_errors,
        } = self;
        if load_errors.is_empty() {
            return Ok(CompleteProviderLoad { context });
        }

        Err(crate::commands::collapse_errors(
            sorted_provider_load_errors(&load_errors),
        ))
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn into_reporting(self) -> ReportingProviderLoad {
        ReportingProviderLoad {
            context: self.context,
            load_errors: self.load_errors,
        }
    }

    /// Test-support report that validates without minting executable wiring.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn validation_report<'a>(
        &'a self,
        parsed: &carina_core::config_loader::InferredRootDirectory,
        base_dir: &ResolvedPath,
        skip_resource_validation: bool,
        duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
    ) -> ValidationReport<'a> {
        validation_report_from(
            &self.context,
            &self.load_errors,
            parsed,
            base_dir,
            skip_resource_validation,
            duplicate_declarations,
        )
    }

    /// Validate configuration for read/delete commands without resolving tags
    /// that cannot reach a desired provider payload.
    pub fn validate_read_only_config(
        self,
        parsed: carina_core::config_loader::InferredRootDirectory,
        base_dir: &ResolvedPath,
        duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
    ) -> Result<ValidatedConfig<ExpandedInferredFile>, AppError> {
        self.validate_evaluated_config_for(
            parsed,
            base_dir,
            ValidationMode::Recovery,
            duplicate_declarations,
            crate::commands::ConfigNameResolution::ReadOnly,
        )
    }

    /// Validate an evaluated config and consume this exact load and file into
    /// one executable owner.
    pub fn validate_evaluated_config(
        self,
        parsed: carina_core::config_loader::InferredRootDirectory,
        base_dir: &ResolvedPath,
        skip_resource_validation: bool,
        duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
    ) -> Result<ValidatedConfig<ExpandedInferredFile>, AppError> {
        self.validate_evaluated_config_for(
            parsed,
            base_dir,
            ValidationMode::from_skip_resource_validation(skip_resource_validation),
            duplicate_declarations,
            crate::commands::ConfigNameResolution::EvaluatedOnly,
        )
    }

    fn validate_evaluated_config_for(
        self,
        parsed: carina_core::config_loader::InferredRootDirectory,
        base_dir: &ResolvedPath,
        mode: ValidationMode,
        duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
        name_resolution: crate::commands::ConfigNameResolution,
    ) -> Result<ValidatedConfig<ExpandedInferredFile>, AppError> {
        let report = validation_report_with(
            &self.context,
            &self.load_errors,
            &parsed,
            base_dir,
            mode,
            duplicate_declarations,
            name_resolution,
            |parsed, catalog| {
                require_expanded_config(parsed.parsed(), base_dir)?;
                resolve_file_binding_uses(parsed, base_dir, &self.context, catalog)
            },
        );
        report.print_warnings();
        let (result, schemas) = report.into_parts();
        debug_assert_eq!(schemas.len(), self.context.schemas().len());
        let parsed = match result {
            Ok(parsed) => parsed,
            Err(errors) => {
                return Err(crate::commands::collapse_presented_errors(
                    errors.into_vec(),
                ));
            }
        };

        Ok(ValidatedConfig {
            wiring: ValidatedWiring {
                load: self.into_complete()?,
            },
            resources: ValidationReady::from_resolved_file(parsed),
            config_state: std::marker::PhantomData,
        })
    }

    /// Validate and canonicalize both snapshots, then bind the pair to this
    /// exact provider load in one executable owner.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn validate_config_pair(
        self,
        parsed: carina_core::config_loader::InferredRootDirectory,
        unresolved: carina_core::config_loader::UnresolvedConfigSnapshot,
        base_dir: &ResolvedPath,
        skip_resource_validation: bool,
        duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
    ) -> Result<ValidatedConfig, AppError> {
        let canonical_resources = match resolve_config_pair_errors_with_context(
            &ValidationPipelineAccess::new(),
            &self.context,
            &self.load_errors,
            parsed,
            unresolved,
            base_dir,
            ValidationMode::from_skip_resource_validation(skip_resource_validation),
            duplicate_declarations,
        ) {
            Ok(canonical_resources) => canonical_resources,
            Err(errors) => {
                return Err(crate::commands::collapse_presented_errors(
                    errors.into_vec(),
                ));
            }
        };
        Ok(ValidatedConfig {
            wiring: ValidatedWiring {
                load: self.into_complete()?,
            },
            resources: canonical_resources,
            config_state: std::marker::PhantomData,
        })
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig],
    ) -> Self {
        Self {
            context: WiringContext::new(runtime, factories, provider_configs)
                .expect("test mock inputs must be valid"),
            load_errors: HashMap::new(),
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test_with_provider_phase<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig<P, B>],
    ) -> Self {
        Self {
            context: WiringContext::new(runtime, factories, provider_configs)
                .expect("test mock inputs must be valid"),
            load_errors: HashMap::new(),
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test_loading(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderLoadingConfig],
    ) -> Self {
        Self {
            context: WiringContext::from_loading(runtime, factories, provider_configs)
                .expect("test mock inputs must be valid"),
            load_errors: HashMap::new(),
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn for_test_loading_with_load_errors(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderLoadingConfig],
        load_errors: HashMap<String, String>,
    ) -> Self {
        Self {
            context: WiringContext::from_loading(runtime, factories, provider_configs)
                .expect("test mock inputs must be valid"),
            load_errors,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_load_errors<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig<P, B>],
        load_errors: HashMap<String, String>,
    ) -> Self {
        Self {
            context: WiringContext::new(runtime, factories, provider_configs)
                .expect("test mock inputs must be valid"),
            load_errors,
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn for_fixture_with_additional_schemas<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig<P, B>],
        additional_schemas: impl IntoIterator<Item = (String, ValidatedResourceSchema)>,
    ) -> Self {
        Self {
            context: WiringContext::new_with_additional_schemas(
                runtime,
                factories,
                provider_configs,
                additional_schemas,
            )
            .expect("fixture mock inputs must be valid"),
            load_errors: HashMap::new(),
        }
    }
}

pub(crate) struct ValidatedStateRefresh {
    configuration: ValidatedConfig<ExpandedInferredFile>,
    desired_source: Option<ReadyConfigPair>,
}

impl std::ops::Deref for ValidatedStateRefresh {
    type Target = ValidatedConfig<ExpandedInferredFile>;
    fn deref(&self) -> &Self::Target {
        &self.configuration
    }
}

impl ValidatedStateRefresh {
    pub(crate) fn into_parts(
        self,
    ) -> (
        ValidatedConfig<ExpandedInferredFile>,
        Option<ReadyConfigPair>,
    ) {
        (self.configuration, self.desired_source)
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl From<ValidatedConfig<ExpandedInferredFile>> for ValidatedStateRefresh {
    fn from(configuration: ValidatedConfig<ExpandedInferredFile>) -> Self {
        let parsed = configuration.resources().clone();
        // Keep the paired top-level topology; deferred bodies remain in `parsed`.
        let unresolved = parsed.resources.clone(); // allow: direct — fixture test inspection
        let desired_source = Some(ValidationReady::for_fixture(
            CanonicalResourcePair::for_test(parsed, unresolved),
        ));
        Self {
            configuration,
            desired_source,
        }
    }
}

impl CompleteProviderLoad {
    pub(crate) fn load_saved_candidate_sources(
        &self,
        sources: carina_core::config_loader::ProviderConfigurationSources,
        base: &ProviderContext,
    ) -> Result<
        carina_core::config_loader::LoadedConfig,
        carina_core::config_loader::ConfigurationLoadFailure,
    > {
        sources.load_saved_candidates(&self.context.loaded_providers, base)
    }

    /// Check current source for secret candidates, retaining its canonical pair
    /// with this load. Provider-config value callbacks wait for verification of
    /// the recorded configuration; current keys receive host-only checks.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_saved_plan_config_pair(
        self,
        parsed: carina_core::config_loader::InferredRootDirectory,
        unresolved: carina_core::config_loader::UnresolvedConfigSnapshot,
        base_dir: &ResolvedPath,
        skip_resource_validation: bool,
        duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
    ) -> Result<CheckedSavedPlanInputs, AppError> {
        let canonical_resources = resolve_config_pair_errors_with_context(
            &ValidationPipelineAccess::saved_plan_secret_candidates(),
            &self.context,
            &HashMap::new(),
            parsed,
            unresolved,
            base_dir,
            ValidationMode::from_skip_resource_validation(skip_resource_validation),
            duplicate_declarations,
        )
        .map_err(|errors| crate::commands::collapse_presented_errors(errors.into_vec()))?;
        Ok(CheckedSavedPlanInputs {
            load: self,
            canonical_resources: Box::new(canonical_resources),
        })
    }

    /// Bind a saved-plan artifact proof to this exact complete provider load.
    pub(crate) fn verify_saved_plan_artifacts<T>(
        self,
        check: impl for<'context> FnOnce(
            &'context WiringContext,
        ) -> Result<
            crate::commands::apply::saved_plan::SavedPlanArtifactsChecked<'context, T>,
            AppError,
        >,
    ) -> Result<(T, ValidatedConfig<()>), AppError> {
        let checked = check(&self.context)?;
        let checked_plan = checked.into_plan();
        Ok((
            checked_plan,
            ValidatedConfig {
                wiring: ValidatedWiring { load: self },
                resources: ValidationReady::from_saved_plan_artifact(),
                config_state: std::marker::PhantomData,
            },
        ))
    }
}

impl CheckedSavedPlanInputs {
    pub(crate) fn parsed(&self) -> &ExpandedInferredFile {
        self.canonical_resources.inner.parsed()
    }

    /// Bind saved-plan artifact proof to the load that already checked the
    /// retained current-config pair, returning the checked plan and bound
    /// configuration owner together.
    pub(crate) fn verify_saved_plan_artifacts<T>(
        self,
        check: impl for<'context> FnOnce(
            &'context WiringContext,
        ) -> Result<
            crate::commands::apply::saved_plan::SavedPlanArtifactsChecked<'context, T>,
            AppError,
        >,
    ) -> Result<(T, ValidatedConfig), AppError> {
        let Self {
            load,
            canonical_resources,
        } = self;
        let (plan, validated) = load.verify_saved_plan_artifacts(check)?;
        Ok((
            plan,
            ValidatedConfig {
                wiring: validated.wiring,
                resources: *canonical_resources,
                config_state: std::marker::PhantomData,
            },
        ))
    }
}

impl ReportingProviderLoad {
    pub(crate) fn load_configuration_sources(
        &self,
        sources: carina_core::config_loader::ProviderConfigurationSources,
        base: &ProviderContext,
        project: &ResolvedPath,
    ) -> Result<carina_core::config_loader::LoadedConfig, FailedValidateConfiguration> {
        self.context
            .load_configuration_sources(sources, base)
            .map_err(|error| {
                FailedValidateConfiguration::after_providers(
                    project,
                    error,
                    self.context.provider_context().as_provider_context(),
                )
            })
    }

    pub(crate) fn validation_report<'a>(
        &'a self,
        parsed: &carina_core::config_loader::InferredRootDirectory,
        base_dir: &ResolvedPath,
        skip_resource_validation: bool,
        duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
    ) -> ValidationReport<'a> {
        validation_report_from(
            &self.context,
            &self.load_errors,
            parsed,
            base_dir,
            skip_resource_validation,
            duplicate_declarations,
        )
    }

    pub(crate) fn schemas(&self) -> &SchemaRegistry {
        self.context.schemas()
    }

    pub(crate) fn validation_catalog<P: PlaceholderKind, B: BindingAddress>(
        &self,
        providers: &[ProviderConfig<P, B>],
    ) -> carina_core::parser::ProviderContext {
        self.context
            .validation_catalog(providers, &self.load_errors)
    }

    pub(crate) fn load_findings<P: PlaceholderKind, B: BindingAddress>(
        &self,
        providers: &[ProviderConfig<P, B>],
        skip_resource_validation: bool,
    ) -> Vec<AppError> {
        provider_load_findings(
            &self.context,
            &self.load_errors,
            providers,
            ValidationMode::from_skip_resource_validation(skip_resource_validation),
        )
    }
}

impl ValidatedWiring {
    /// Borrow the exact context that passed the minting transition.
    pub(crate) fn context(&self) -> &WiringContext {
        &self.load.context
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig],
    ) -> Self {
        Self {
            load: ProviderLoad::for_test(runtime, factories, provider_configs)
                .into_complete()
                .expect("test provider load must be complete"),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_provider_phase<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig<P, B>],
    ) -> Self {
        Self {
            load: ProviderLoad::for_test_with_provider_phase(runtime, factories, provider_configs)
                .into_complete()
                .expect("test provider load must be complete"),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_factories_for_test(
        runtime: &CommandRuntime,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderConfig],
    ) -> Self {
        Self::for_test(
            runtime,
            LoadedProviderFactory::for_test(factories),
            provider_configs,
        )
    }

    #[cfg(test)]
    pub(crate) fn from_factories_for_test_with_provider_phase<
        P: PlaceholderKind,
        B: BindingAddress,
    >(
        runtime: &CommandRuntime,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderConfig<P, B>],
    ) -> Self {
        Self::for_test_with_provider_phase(
            runtime,
            LoadedProviderFactory::for_test(factories),
            provider_configs,
        )
    }

    #[cfg(test)]
    pub(crate) fn validated_parser_pair_for_test<
        E: IntoExpandedExportParam<AbsoluteBindingAddress>,
    >(
        &self,
        resources: ParserCanonicalResourcePair<'_, E>,
    ) -> ValidatedConfig<CanonicalResourcePair<E::Expanded>> {
        let (parsed, unresolved) = carina_core::validation::deferred_types::with_session_for_test(
            self.context().provider_context(),
            |session| {
                resolve_pair_binding_uses(
                    resources,
                    &ResolvedPath::new(".").unwrap(),
                    self.context(),
                    session,
                )
                .expect("test parser placeholders must be fully expanded")
            },
        );
        ValidatedConfig {
            wiring: ValidatedWiring {
                load: CompleteProviderLoad {
                    context: WiringContext {
                        loaded_providers: Arc::clone(&self.load.context.loaded_providers),
                        known_providers: self.load.context.known_providers.clone(),
                        builtin_mock: self.load.context.builtin_mock.clone(),
                        runtime: self.load.context.runtime.clone(),
                        provider_artifacts: self.load.context.provider_artifacts.clone(),
                        credential_catalog: self.load.context.credential_catalog.clone(),
                    },
                },
            },
            resources: ValidationReady::from_resolved_pair(parsed, unresolved),
            config_state: std::marker::PhantomData,
        }
    }

    /// Test-only witness for fixtures that separately exercise the real
    /// loader and the bootstrap revalidation transition.
    #[cfg(test)]
    pub(crate) fn from_load_for_test(load: ProviderLoad) -> Self {
        Self {
            load: load
                .into_complete()
                .expect("test provider load must be complete"),
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn for_fixture_with_additional_schemas<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig<P, B>],
        additional_schemas: impl IntoIterator<Item = (String, ValidatedResourceSchema)>,
    ) -> Self {
        Self {
            load: ProviderLoad::for_fixture_with_additional_schemas(
                runtime,
                factories,
                provider_configs,
                additional_schemas,
            )
            .into_complete()
            .expect("fixture provider load must be complete"),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_factories_with_additional_schemas_for_test<
        P: PlaceholderKind,
        B: BindingAddress,
    >(
        runtime: &CommandRuntime,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderConfig<P, B>],
        additional_schemas: impl IntoIterator<Item = (String, ValidatedResourceSchema)>,
    ) -> Self {
        Self::for_fixture_with_additional_schemas(
            runtime,
            LoadedProviderFactory::for_test(factories),
            provider_configs,
            additional_schemas,
        )
    }
}

impl<R> ValidatedConfig<R> {
    #[cfg(test)]
    pub(crate) fn from_factories_for_test_loading(
        runtime: &CommandRuntime,
        resources: R,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderLoadingConfig],
    ) -> Self {
        Self::from_wiring_for_test(
            ValidatedWiring {
                load: ProviderLoad::for_test_loading(
                    runtime,
                    LoadedProviderFactory::for_test(factories),
                    provider_configs,
                )
                .into_complete()
                .expect("test provider load must be complete"),
            },
            resources,
        )
    }

    #[cfg(test)]
    pub(crate) fn from_factories_with_additional_schemas_loading_for_test(
        runtime: &CommandRuntime,
        resources: R,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderLoadingConfig],
        additional_schemas: impl IntoIterator<Item = (String, ValidatedResourceSchema)>,
    ) -> Self {
        let context = WiringContext::from_loading_with_additional_schemas(
            runtime,
            LoadedProviderFactory::for_test(factories),
            provider_configs,
            additional_schemas,
        )
        .expect("test mock inputs must be valid");
        Self::from_wiring_for_test(
            ValidatedWiring {
                load: CompleteProviderLoad { context },
            },
            resources,
        )
    }

    /// Borrow the exact provider context that validated this configuration.
    pub fn context(&self) -> &WiringContext {
        self.wiring.context()
    }

    /// Borrow the validated resources without allowing them to be detached or
    /// replaced independently of their wiring owner.
    pub(crate) fn resources(&self) -> &R {
        &self.resources.inner
    }

    /// Borrow the context and its validated resources together.
    ///
    /// The two borrows originate from one owner, so callers cannot retain the
    /// resources while substituting a context from another provider load.
    pub(crate) fn context_and_resources(&self) -> (&WiringContext, &R) {
        (self.wiring.context(), &self.resources.inner)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(
        runtime: &CommandRuntime,
        resources: R,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig],
    ) -> Self {
        Self {
            wiring: ValidatedWiring::for_test(runtime, factories, provider_configs),
            resources: ValidationReady::for_fixture(resources),
            config_state: std::marker::PhantomData,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_provider_phase<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        resources: R,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig<P, B>],
    ) -> Self {
        Self {
            wiring: ValidatedWiring::for_test_with_provider_phase(
                runtime,
                factories,
                provider_configs,
            ),
            resources: ValidationReady::for_fixture(resources),
            config_state: std::marker::PhantomData,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_factories_for_test(
        runtime: &CommandRuntime,
        resources: R,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderConfig],
    ) -> Self {
        Self::for_test(
            runtime,
            resources,
            LoadedProviderFactory::for_test(factories),
            provider_configs,
        )
    }

    #[cfg(test)]
    pub(crate) fn from_factories_for_test_with_provider_phase<
        P: PlaceholderKind,
        B: BindingAddress,
    >(
        runtime: &CommandRuntime,
        resources: R,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderConfig<P, B>],
    ) -> Self {
        Self::for_test_with_provider_phase(
            runtime,
            resources,
            LoadedProviderFactory::for_test(factories),
            provider_configs,
        )
    }

    #[cfg(test)]
    pub(crate) fn from_wiring_for_test(wiring: ValidatedWiring, resources: R) -> Self {
        Self {
            wiring,
            resources: ValidationReady::for_fixture(resources),
            config_state: std::marker::PhantomData,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_wiring_ref_for_test(wiring: &ValidatedWiring, resources: R) -> Self {
        Self {
            wiring: ValidatedWiring {
                load: CompleteProviderLoad {
                    context: WiringContext {
                        loaded_providers: Arc::clone(&wiring.load.context.loaded_providers),
                        known_providers: wiring.load.context.known_providers.clone(),
                        builtin_mock: wiring.load.context.builtin_mock.clone(),
                        runtime: wiring.load.context.runtime.clone(),
                        provider_artifacts: wiring.load.context.provider_artifacts.clone(),
                        credential_catalog: wiring.load.context.credential_catalog.clone(),
                    },
                },
            },
            resources: ValidationReady::for_fixture(resources),
            config_state: std::marker::PhantomData,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_factories_with_additional_schemas_for_test<
        P: PlaceholderKind,
        B: BindingAddress,
    >(
        runtime: &CommandRuntime,
        resources: R,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderConfig<P, B>],
        additional_schemas: impl IntoIterator<Item = (String, ValidatedResourceSchema)>,
    ) -> Self {
        Self {
            wiring: ValidatedWiring::from_factories_with_additional_schemas_for_test(
                runtime,
                factories,
                provider_configs,
                additional_schemas,
            ),
            resources: ValidationReady::for_fixture(resources),
            config_state: std::marker::PhantomData,
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn for_fixture_with_additional_schemas<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        resources: R,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig<P, B>],
        additional_schemas: impl IntoIterator<Item = (String, ValidatedResourceSchema)>,
    ) -> Self {
        Self {
            wiring: ValidatedWiring::for_fixture_with_additional_schemas(
                runtime,
                factories,
                provider_configs,
                additional_schemas,
            ),
            resources: ValidationReady::for_fixture(resources),
            config_state: std::marker::PhantomData,
        }
    }

    /// Fixture-only bridge for the intentionally separate validation and
    /// rendering contexts documented in `fixture_plan`.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn into_resources_for_fixture(self) -> R {
        self.resources.into_inner()
    }
}

impl ValidatedConfig<CanonicalResourcePair<ExpandedInferredExportParam>> {
    /// Revalidate the post-bootstrap configuration against this same provider
    /// load, consuming the old canonical pair into its replacement owner.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn revalidate_config_pair(
        self,
        parsed: carina_core::config_loader::InferredRootDirectory,
        unresolved: carina_core::config_loader::UnresolvedConfigSnapshot,
        base_dir: &ResolvedPath,
        skip_resource_validation: bool,
        duplicate_declarations: &[carina_core::config_loader::DuplicateDeclaration],
    ) -> Result<ValidatedConfig, AppError> {
        let Self {
            wiring,
            resources: _,
            config_state: _,
        } = self;
        let resources = resolve_config_pair_with_context(
            wiring.context(),
            &HashMap::new(),
            parsed,
            unresolved,
            base_dir,
            skip_resource_validation,
            duplicate_declarations,
        )?;
        Ok(ValidatedConfig {
            wiring,
            resources,
            config_state: std::marker::PhantomData,
        })
    }
}

impl<E> ValidatedConfig<CanonicalResourcePair<E>> {
    /// Apply the state-aware identity reconciliation sequence to this owner's
    /// canonical pair without exposing a mutable pair to the caller.
    pub(crate) fn reconcile_identities_with_state(
        &mut self,
        state_file: &Option<StateFile>,
    ) -> StateBlockResolution
    where
        E: carina_core::parser::ExportParamLike<NoPlaceholder, AbsoluteBindingAddress>,
    {
        reconcile_canonical_identities(self.wiring.context(), &mut self.resources.inner, state_file)
    }

    /// Fixture-only identity preparation that still mutates through the owner.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn compute_anonymous_identifiers_for_fixture(
        &mut self,
        providers: &[ExpandedProviderConfig],
    ) -> Result<Vec<AppError>, AppError> {
        let Self {
            wiring, resources, ..
        } = self;
        compute_canonical_pair_anonymous_identifiers_with_ctx(
            wiring.context(),
            &mut resources.inner,
            providers,
        )
    }
}

fn reconcile_canonical_identities<E>(
    ctx: &WiringContext,
    resources: &mut CanonicalResourcePair<E>,
    state_file: &Option<StateFile>,
) -> StateBlockResolution
where
    E: carina_core::parser::ExportParamLike<NoPlaceholder, AbsoluteBindingAddress>,
{
    reconcile_canonical_prefixed_names(resources, state_file);
    let parsed = resources.parsed();
    let state_blocks = resolve_state_blocks(
        &parsed.state_blocks,
        state_file,
        &parsed.resources,
        ctx.schemas(),
    );
    if let Some(state) = state_file.as_ref() {
        resources.reconcile_anonymous_module_instances(
            &|provider, resource_type| {
                state
                    .resources_by_type(provider, resource_type)
                    .into_iter()
                    .map(|resource| resource.identity.to_string())
                    .collect()
            },
            &state_blocks.claims,
        );
    }
    state_blocks
}

impl ValidatedConfig<ExpandedInferredFile> {
    /// Integration-test read view of the evaluated configuration. Mutation
    /// remains confined to the owner's concrete transition methods.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn evaluated_resources_for_test(&self) -> &ExpandedInferredFile {
        &self.resources.inner
    }

    /// Reconcile the evaluated destroy view against state without releasing a
    /// mutable file from the owner.
    pub(crate) fn reconcile_for_destroy(
        &mut self,
        state_file: &Option<StateFile>,
    ) -> StateBlockResolution {
        self.reconcile_evaluated_identities(state_file, true)
    }

    /// Reconcile the evaluated state-refresh view against state without
    /// applying module-instance reconciliation, preserving its existing
    /// command semantics.
    pub(crate) fn reconcile_for_state_refresh(
        &mut self,
        state_file: &Option<StateFile>,
    ) -> StateBlockResolution {
        self.reconcile_evaluated_identities(state_file, false)
    }

    fn reconcile_evaluated_identities(
        &mut self,
        state_file: &Option<StateFile>,
        reconcile_modules: bool,
    ) -> StateBlockResolution {
        let Self {
            wiring, resources, ..
        } = self;
        let ctx = wiring.context();
        let resources = &mut resources.inner;
        reconcile_prefixed_names(&mut resources.resources, state_file);
        let state_blocks = resolve_state_blocks(
            &resources.state_blocks,
            state_file,
            &resources.resources,
            ctx.schemas(),
        );
        if reconcile_modules && let Some(state) = state_file.as_ref() {
            module_resolver::reconcile_anonymous_module_instances(
                resources,
                &|provider, resource_type| {
                    state
                        .resources_by_type(provider, resource_type)
                        .into_iter()
                        .map(|resource| resource.identity.to_string())
                        .collect()
                },
                &state_blocks.claims,
            );
        }
        state_blocks
    }
}

impl<E: Clone> ValidatedConfig<ExpandedFile<E>> {
    /// Run the address-preserving state-refresh expansion through this owner,
    /// keeping the mutated file bound to its validating wiring.
    pub(crate) async fn expand_refresh_and_lift_states<P: HostProvider + HostNormalizer>(
        &mut self,
        inputs: ValidatedExpandRefreshAndLiftInputs<
            '_,
            '_,
            P,
            PreparedAddressPreservingDeferredForExpansion,
        >,
    ) -> Result<Vec<Resource>, AppError> {
        let Self {
            wiring, resources, ..
        } = self;
        let ValidatedExpandRefreshAndLiftInputs {
            provider,
            comparison_provider,
            expansion,
            warning_policy,
            remote_bindings,
            state_file,
            saved_dep_bindings,
            refresh_phase,
        } = inputs;
        expand_refresh_and_lift_states(
            &mut resources.inner,
            ExpandRefreshAndLiftInputs {
                provider,
                comparison_provider,
                expansion,
                warning_policy,
                remote_bindings,
                state_file,
                saved_dep_bindings,
                refresh_phase,
                schemas: wiring.context().schemas(),
                identity_context: wiring.context(),
            },
        )
        .await
    }
}

pub(crate) fn resources_at_destroy_addresses(
    resources: Vec<Resource>,
    moved_pairs: &ResolvedMovePairs,
) -> Vec<Resource> {
    resources
        .into_iter()
        .map(|mut resource| {
            if let Some((source, _)) = moved_pairs
                .iter()
                .find(|(_, target)| target.as_inner() == &resource.id)
            {
                resource.id = source.as_inner().clone();
            }
            resource
        })
        .collect()
}

impl<E> ValidatedConfig<ExpandedCanonicalResources<E>> {
    /// Normalize the expanded desired side using only the schemas retained by
    /// this owner.
    pub(crate) async fn prepare_desired_side_for_plan(
        &mut self,
        provider_configs: &[ExpandedProviderConfig],
        normalizer: &dyn HostNormalizer,
    ) -> carina_core::provider::HostResult<()> {
        let Self {
            wiring, resources, ..
        } = self;
        resources
            .inner
            .prepare_desired_side_for_plan(provider_configs, normalizer, wiring.context().schemas())
            .await
    }
}

#[cfg(test)]
impl<E> ValidatedConfig<ExpandedPlanContext<E>> {
    pub(crate) fn into_context_for_test(self) -> PlanContext {
        self.resources.into_inner().into_context()
    }
}

impl<E: Clone> ValidatedConfig<CanonicalResourcePair<E>> {
    /// Consume this validated pair through the shared deferred-`for`
    /// expansion transition while retaining its validating provider load.
    pub(crate) async fn expand_deferred_for(
        self,
        prepared: &PreparedDeferredForExpansion,
        remote_bindings: &LoadedUpstreamBindings,
        warning_policy: DeferredForWarningPolicy,
        provider: &ProviderRouter,
    ) -> Result<
        (
            ValidatedConfig<ExpandedCanonicalResources<E>>,
            DeferredForExpansion,
        ),
        AppError,
    > {
        let Self {
            wiring, resources, ..
        } = self;
        let (resources, expansion) = resources
            .try_map_async_with_output_preserving_binding_use_resolution(|resources| async {
                prepared
                    .expand(
                        resources,
                        wiring.context(),
                        remote_bindings,
                        warning_policy,
                        provider,
                        None,
                    )
                    .await
            })
            .await?;
        Ok((
            ValidatedConfig {
                wiring,
                resources,
                config_state: std::marker::PhantomData,
            },
            expansion,
        ))
    }

    /// Fixture-plan counterpart of [`Self::expand_deferred_for`] that consumes
    /// the prepared state into the inseparable post-expansion plan view.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn expand_deferred_for_plan(
        self,
        prepared: PreparedDeferredForExpansion,
        remote_bindings: &LoadedUpstreamBindings,
        warning_policy: DeferredForWarningPolicy,
        provider: &ProviderRouter,
    ) -> Result<ValidatedConfig<PostExpansionPlanView<E, ChildrenPending>>, AppError> {
        let Self {
            wiring, resources, ..
        } = self;
        let (resources, ()) =
            resources.try_map_with_output_preserving_binding_use_resolution(|resources| {
                futures::executor::block_on(prepared.expand_for_plan(
                    resources,
                    wiring.context(),
                    remote_bindings,
                    warning_policy,
                    provider,
                    None,
                ))
                .map(|expanded| (expanded, ()))
            })?;
        Ok(ValidatedConfig {
            wiring,
            resources,
            config_state: std::marker::PhantomData,
        })
    }
}

/// Provider factories paired with provider-specific load diagnostics.
type ProviderFactoryLoad = (Vec<LoadedProviderFactory>, HashMap<String, String>);

#[derive(Clone, Copy)]
enum ProviderFactoryNetwork {
    SchemaOnly,
    Runtime,
}

struct ProviderFactoryLoadScope<'a> {
    project: &'a ResolvedPath,
    network: ProviderFactoryNetwork,
}

struct CliAwsCredentialProvisioner {
    source: tokio::sync::OnceCell<Arc<dyn carina_plugin_host::AwsCredentialSource>>,
}

impl CliAwsCredentialProvisioner {
    fn new() -> Self {
        Self {
            source: tokio::sync::OnceCell::new(),
        }
    }
}

impl carina_plugin_host::AwsCredentialProvisioner for CliAwsCredentialProvisioner {
    fn provision(
        &self,
    ) -> BoxFuture<
        '_,
        Result<
            Arc<dyn carina_plugin_host::AwsCredentialSource>,
            carina_plugin_host::AwsCredentialError,
        >,
    > {
        Box::pin(async move {
            let source = self
                .source
                .get_or_try_init(|| async {
                    carina_credentials_aws::AwsSdkCredentialSource::new()
                        .await
                        .map(|source| {
                            Arc::new(source) as Arc<dyn carina_plugin_host::AwsCredentialSource>
                        })
                })
                .await?
                .clone();
            source.current().await?;
            Ok(source)
        })
    }
}

#[derive(Debug)]
pub(crate) enum ProviderFactoryDiagnostic {
    LockConstraint(carina_provider_resolver::LockConstraintError),
    Message(String),
}

impl fmt::Display for ProviderFactoryDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LockConstraint(error) => error.fmt(f),
            Self::Message(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ProviderFactoryDiagnostic {}

impl From<String> for ProviderFactoryDiagnostic {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

type FormattingFactoryLoad = (
    Vec<LoadedProviderFactory>,
    HashMap<String, ProviderFactoryDiagnostic>,
);

pub(crate) struct FormattingProviderLoad {
    schemas: SchemaRegistry,
    load_errors: HashMap<String, ProviderFactoryDiagnostic>,
}

impl FormattingProviderLoad {
    pub(crate) fn load<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        providers: &[ProviderConfig<P, B>],
        base_dir: &ResolvedPath,
        notices: &mut ProviderNoticeSink,
    ) -> Result<Self, AppError> {
        let providers = provider_loading_configs(providers);
        let (factories, load_errors) =
            build_factories_from_providers_for_formatting(runtime, &providers, base_dir, notices)?;
        let context = WiringContext::from_loading(runtime, factories, &providers)?;
        Ok(Self {
            schemas: context.schemas().clone(),
            load_errors,
        })
    }

    pub(crate) fn into_parts(self) -> (SchemaRegistry, HashMap<String, ProviderFactoryDiagnostic>) {
        (self.schemas, self.load_errors)
    }

    #[cfg(test)]
    pub(crate) fn for_test<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig<P, B>],
        load_errors: HashMap<String, ProviderFactoryDiagnostic>,
    ) -> Self {
        let context = WiringContext::new(runtime, factories, provider_configs)
            .expect("test mock inputs must be valid");
        Self {
            schemas: context.schemas().clone(),
            load_errors,
        }
    }
}

/// Return the source for provider configurations that participate in factory loading.
///
/// A source-less named instance reuses its kind's default factory later during
/// provider routing; it does not cause a factory to be loaded on its own.
pub(crate) fn provider_factory_source(config: &ProviderLoadingConfig) -> Option<&ProviderSource> {
    config.source()
}

impl WiringContext {
    #[cfg(any(test, feature = "test-utils"))]
    fn new<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig<P, B>],
    ) -> Result<Self, AppError> {
        Self::from_loading(
            runtime,
            factories,
            &provider_loading_configs(provider_configs),
        )
    }

    fn from_loading(
        runtime: &CommandRuntime,
        factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderLoadingConfig],
    ) -> Result<Self, AppError> {
        Self::from_loading_with_schema_registry(
            runtime,
            factories,
            provider_configs,
            SchemaRegistry::new(),
        )
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn new_with_additional_schemas<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        loaded_factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderConfig<P, B>],
        additional_schemas: impl IntoIterator<Item = (String, ValidatedResourceSchema)>,
    ) -> Result<Self, AppError> {
        Self::from_loading_with_additional_schemas(
            runtime,
            loaded_factories,
            &provider_loading_configs(provider_configs),
            additional_schemas,
        )
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn from_loading_with_additional_schemas(
        runtime: &CommandRuntime,
        loaded_factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderLoadingConfig],
        additional_schemas: impl IntoIterator<Item = (String, ValidatedResourceSchema)>,
    ) -> Result<Self, AppError> {
        let mut schemas = SchemaRegistry::new();
        for (provider, schema) in additional_schemas {
            schemas.insert(provider, schema);
        }
        Self::from_loading_with_schema_registry(
            runtime,
            loaded_factories,
            provider_configs,
            schemas,
        )
    }

    fn from_loading_with_schema_registry(
        runtime: &CommandRuntime,
        loaded_factories: Vec<LoadedProviderFactory>,
        provider_configs: &[ProviderLoadingConfig],
        mut schemas: SchemaRegistry,
    ) -> Result<Self, AppError> {
        let uses_builtin_mock =
            carina_provider_mock::uses_builtin_provider(provider_configs, |provider_name| {
                loaded_factories
                    .iter()
                    .any(|loaded| loaded.factory.name() == provider_name)
            });
        let builtin_mock = uses_builtin_mock
            .then(|| runtime.builtin_mock().cloned())
            .transpose()?;
        let mut provider_artifacts = loaded_factories
            .iter()
            .map(|loaded| {
                (
                    loaded.factory.name().to_string(),
                    LoadedProviderArtifact::Wasm(loaded.artifact.clone()),
                )
            })
            .collect::<BTreeMap<_, _>>();
        if uses_builtin_mock {
            provider_artifacts.insert(
                BUILTIN_PROVIDER_NAME.to_string(),
                LoadedProviderArtifact::BuiltIn,
            );
        }
        let credential_catalog = RuntimeCredentialCatalog::from_consented(
            loaded_factories
                .iter()
                .filter_map(|loaded| loaded.credential_names.clone()),
        );
        let factories = loaded_factories
            .into_iter()
            .map(LoadedProviderFactory::into_factory)
            .collect::<Vec<_>>();
        if uses_builtin_mock {
            let builtin = carina_provider_mock::builtin_schema_witness();
            let missing = builtin.resources().iter().filter(|schema| {
                let parts = schema.parts();
                let already_registered = if matches!(parts.kind, SchemaKind::DataSource) {
                    schemas.has_data_source(BUILTIN_PROVIDER_NAME, parts.resource_type)
                } else {
                    schemas.has_managed(BUILTIN_PROVIDER_NAME, parts.resource_type)
                };
                !already_registered
            });
            let missing = ValidatedProviderSchemaWitness::new(
                missing.cloned().collect(),
                builtin.config().clone(),
                builtin.reference_forms().clone(),
                Vec::new(),
            )
            .expect("the filtered built-in mock schemas remain a valid aggregate witness");
            schemas
                .insert_provider_witness(BUILTIN_PROVIDER_NAME, &missing)
                .expect("the built-in mock exposes one consistent schema witness");
        }
        let mut known_providers = factories
            .iter()
            .map(|factory| factory.name().to_string())
            .collect::<HashSet<_>>();
        if uses_builtin_mock {
            known_providers.insert(BUILTIN_PROVIDER_NAME.to_string());
        }
        let factories = Arc::new(factories);
        let loaded_providers = Arc::new(provider_mod::loaded_provider_snapshot_from_factories(
            Arc::clone(&factories),
            schemas,
            runtime.environment().clone(),
        ));
        Ok(Self {
            loaded_providers,
            known_providers,
            builtin_mock,
            runtime: runtime.clone(),
            provider_artifacts,
            credential_catalog,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        runtime: &CommandRuntime,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderConfig],
    ) -> Self {
        Self::new(
            runtime,
            LoadedProviderFactory::for_test(factories),
            provider_configs,
        )
        .expect("test mock inputs must be valid")
    }

    #[cfg(test)]
    pub(crate) fn new_for_test_with_provider_phase<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderConfig<P, B>],
    ) -> Self {
        Self::new(
            runtime,
            LoadedProviderFactory::for_test(factories),
            provider_configs,
        )
        .expect("test mock inputs must be valid")
    }

    #[cfg(test)]
    pub(crate) fn new_for_test_with_additional_schemas<P: PlaceholderKind, B: BindingAddress>(
        runtime: &CommandRuntime,
        factories: Vec<Box<dyn ProviderFactory>>,
        provider_configs: &[ProviderConfig<P, B>],
        additional_schemas: impl IntoIterator<Item = (String, ValidatedResourceSchema)>,
    ) -> Self {
        Self::new_with_additional_schemas(
            runtime,
            LoadedProviderFactory::for_test(factories),
            provider_configs,
            additional_schemas,
        )
        .expect("test mock inputs must be valid")
    }

    pub fn factories(&self) -> &[Box<dyn ProviderFactory>] {
        self.loaded_providers.factories()
    }

    /// Construction and configuration admission also include the host-owned
    /// native factory, without registering it as a plugin custom-type source.
    pub fn configuration_factories(&self) -> Vec<&dyn ProviderFactory> {
        self.factories()
            .iter()
            .map(Box::as_ref)
            .chain(
                self.builtin_mock()
                    .map(|factory| factory as &dyn ProviderFactory),
            )
            .collect()
    }

    fn configuration_factory(&self, name: &str) -> Option<&dyn ProviderFactory> {
        self.configuration_factories()
            .into_iter()
            .find(|factory| factory.name() == name)
    }

    pub fn factories_arc(&self) -> Arc<Vec<Box<dyn ProviderFactory>>> {
        self.loaded_providers.factories_arc()
    }

    pub fn custom_type_resolver(&self) -> &dyn carina_core::parser::CustomTypeResolver {
        self.provider_context().custom_type_resolver()
    }

    pub fn provider_context(&self) -> &carina_core::parser::LoadedProviderContext {
        self.loaded_providers.provider_context()
    }

    pub(crate) fn load_configuration_sources(
        &self,
        sources: carina_core::config_loader::ProviderConfigurationSources,
        base: &ProviderContext,
    ) -> Result<carina_core::config_loader::LoadedConfig, AppError> {
        sources
            .load(&self.loaded_providers, base)
            .map_err(|error| AppError::ConfigurationLoad(Box::new(error)))
    }

    pub fn schemas(&self) -> &SchemaRegistry {
        self.loaded_providers.schema_registry()
    }

    pub(crate) fn loaded_provider_schemas(&self) -> &ProviderLoadedSchemaRegistry {
        self.loaded_providers.schemas()
    }

    pub fn known_providers(&self) -> &HashSet<String> {
        &self.known_providers
    }

    fn unavailable_provider_kinds<P: PlaceholderKind, B: BindingAddress>(
        &self,
        providers: &[ProviderConfig<P, B>],
        load_errors: &HashMap<String, String>,
    ) -> BTreeSet<String> {
        carina_core::parser::unavailable_provider_kinds(
            &provider_loading_configs(providers),
            &self.known_providers,
            load_errors,
        )
    }

    fn validation_catalog<P: PlaceholderKind, B: BindingAddress>(
        &self,
        providers: &[ProviderConfig<P, B>],
        load_errors: &HashMap<String, String>,
    ) -> carina_core::parser::ProviderContext {
        let unavailable = self.unavailable_provider_kinds(providers, load_errors);
        let loaded = self.provider_context();
        carina_core::parser::ProviderContext {
            environment: self.runtime.environment().clone(),
            decryptor: None,
            custom_types: loaded.custom_types.with_failed_providers(unavailable),
            resource_types: loaded.resource_types.clone(),
            provider_config_schemas: loaded.provider_config_schemas.clone(),
        }
    }

    pub fn provider_artifacts(&self) -> &BTreeMap<String, LoadedProviderArtifact> {
        &self.provider_artifacts
    }

    pub(crate) fn credential_catalog(&self) -> &RuntimeCredentialCatalog {
        &self.credential_catalog
    }

    pub(crate) fn runtime(&self) -> &CommandRuntime {
        &self.runtime
    }

    fn builtin_mock(&self) -> Option<&ConfiguredBuiltinMock> {
        self.builtin_mock.as_ref()
    }
}

/// Build provider factories from provider configs that have a `source` attribute.
///
/// For each provider with a `source`, resolves the WASM component path and creates a
/// `WasmProviderFactory`. Providers without `source` are skipped.
///
/// Returns `(factories, load_errors)` where `load_errors` maps provider names
/// to their failure reasons, so callers can show accurate diagnostics. A stale
/// lock constraint is returned to the supervised command rather than exiting.
pub(crate) fn provider_loading_configs<P: PlaceholderKind, B: BindingAddress>(
    providers: &[ProviderConfig<P, B>],
) -> Vec<ProviderLoadingConfig> {
    providers
        .iter()
        .map(ProviderConfig::loading_projection)
        .collect()
}

fn build_factories_from_providers(
    runtime: &CommandRuntime,
    providers: &[ProviderLoadingConfig],
    base_dir: &ResolvedPath,
    notices: &mut ProviderNoticeSink,
) -> Result<ProviderFactoryLoad, AppError> {
    carina_provider_resolver::validate_lock_constraints(base_dir, providers)?;

    build_factories_from_providers_impl(
        runtime,
        providers,
        base_dir,
        true,
        ProviderFactoryNetwork::Runtime,
        notices,
    )
}

fn build_schema_factories_from_providers(
    runtime: &CommandRuntime,
    providers: &[ProviderLoadingConfig],
    base_dir: &ResolvedPath,
    notices: &mut ProviderNoticeSink,
) -> Result<ProviderFactoryLoad, AppError> {
    carina_provider_resolver::validate_lock_constraints(base_dir, providers)?;

    build_factories_from_providers_impl(
        runtime,
        providers,
        base_dir,
        true,
        ProviderFactoryNetwork::SchemaOnly,
        notices,
    )
}

/// Best-effort factory loading for schema-aware formatting.
///
/// Provider resolution is optional on this path: a missing, invalid, or stale
/// provider installation must fall back to plain formatting rather than make
/// `carina fmt` fail or emit a hard provider error.
/// Suppressed provider and lock-constraint failures are returned as load errors
/// so `--check` can report degraded conversion without failing formatting.
fn build_factories_from_providers_for_formatting(
    runtime: &CommandRuntime,
    providers: &[ProviderLoadingConfig],
    base_dir: &ResolvedPath,
    notices: &mut ProviderNoticeSink,
) -> Result<FormattingFactoryLoad, AppError> {
    if let Err(error) = carina_provider_resolver::validate_lock_constraints(base_dir, providers) {
        return Ok((
            Vec::new(),
            HashMap::from([(
                "carina-providers.lock".to_string(),
                ProviderFactoryDiagnostic::LockConstraint(error),
            )]),
        ));
    }

    let (factories, load_errors) = build_factories_from_providers_impl(
        runtime,
        providers,
        base_dir,
        false,
        ProviderFactoryNetwork::SchemaOnly,
        notices,
    )?;
    Ok((
        factories,
        load_errors
            .into_iter()
            .map(|(provider, message)| (provider, ProviderFactoryDiagnostic::Message(message)))
            .collect(),
    ))
}

fn build_factories_from_providers_impl(
    runtime: &CommandRuntime,
    providers: &[ProviderLoadingConfig],
    base_dir: &ResolvedPath,
    report_errors: bool,
    network: ProviderFactoryNetwork,
    notices: &mut ProviderNoticeSink,
) -> Result<ProviderFactoryLoad, AppError> {
    #[cfg(any(test, feature = "test-utils"))]
    runtime.record_provider_load();

    let grant_inputs = runtime.grants();
    let loader_user_dirs = runtime.user_dirs().clone();
    let loader_project_dir = base_dir.clone();
    let aws = Arc::new(CliAwsCredentialProvisioner::new());
    let loader_notices = notices.clone();
    build_factories_from_providers_impl_using(
        runtime,
        providers,
        ProviderFactoryLoadScope {
            project: base_dir,
            network,
        },
        report_errors,
        grant_inputs,
        notices,
        move |verified| {
            let user_dirs = loader_user_dirs.clone();
            let project_dir = loader_project_dir.clone();
            let aws = Arc::clone(&aws);
            let notices = loader_notices.clone();
            async move {
                let events = notices.clone();
                let mut host_notices = carina_plugin_host::WasmLoadNoticeSink::new(move |notice| {
                    events.emit(ProviderLoadEvent::Cache(notice))
                });
                let result = match network {
                    ProviderFactoryNetwork::SchemaOnly => {
                        carina_plugin_host::WasmProviderFactory::from_bytes(
                            verified,
                            &user_dirs,
                            &mut host_notices,
                        )
                        .await
                    }
                    ProviderFactoryNetwork::Runtime => {
                        match carina_provider_resolver::load_locked_egress(&project_dir, &verified)
                        {
                            Ok(locked_egress) => {
                                carina_plugin_host::WasmProviderFactory::from_bytes_with_egress(
                                    verified,
                                    &user_dirs,
                                    locked_egress.as_ref(),
                                    aws.as_ref(),
                                    &mut host_notices,
                                )
                                .await
                            }
                            Err(error) => Err(error.into()),
                        }
                    }
                };
                (result, Vec::new())
            }
        },
    )
}

#[cfg(test)]
fn build_factories_from_providers_impl_using_for_test<L, Fut>(
    runtime: &CommandRuntime,
    providers: &[ProviderLoadingConfig],
    base_dir: &ResolvedPath,
    report_errors: bool,
    grant_inputs: &TrustedLocalGrantInputs,
    mut loader: L,
    notices: &mut ProviderNoticeSink,
) -> Result<ProviderFactoryLoad, AppError>
where
    L: FnMut(carina_provider_resolver::VerifiedLoad) -> Fut,
    Fut: std::future::Future<
            Output = Result<
                carina_plugin_host::WasmProviderFactory,
                carina_plugin_host::WasmProviderLoadError,
            >,
        >,
{
    build_factories_from_providers_impl_using(
        runtime,
        providers,
        ProviderFactoryLoadScope {
            project: base_dir,
            network: ProviderFactoryNetwork::SchemaOnly,
        },
        report_errors,
        grant_inputs,
        notices,
        move |verified| {
            let loaded = loader(verified);
            async move { (loaded.await, Vec::new()) }
        },
    )
}

fn build_factories_from_providers_impl_using<L, Fut>(
    runtime: &CommandRuntime,
    providers: &[ProviderLoadingConfig],
    scope: ProviderFactoryLoadScope<'_>,
    report_errors: bool,
    grant_inputs: &TrustedLocalGrantInputs,
    notices: &mut ProviderNoticeSink,
    mut loader: L,
) -> Result<ProviderFactoryLoad, AppError>
where
    L: FnMut(carina_provider_resolver::VerifiedLoad) -> Fut,
    Fut: std::future::Future<
            Output = (
                Result<
                    carina_plugin_host::WasmProviderFactory,
                    carina_plugin_host::WasmProviderLoadError,
                >,
                Vec<ProviderLoadEvent>,
            ),
        >,
{
    let ProviderFactoryLoadScope {
        project: base_dir,
        network,
    } = scope;
    let mut factories = Vec::new();
    let mut load_errors: HashMap<String, String> = HashMap::new();
    let mut attempted_default_sources = HashSet::new();

    for config in providers {
        let Some(source) = provider_factory_source(config) else {
            continue;
        };
        if config.is_default() && !attempted_default_sources.insert(config.name().to_owned()) {
            let reason = format!(
                "Provider kind '{}' is declared more than once with a source; declare exactly one top-level `provider {}` block.",
                config.name(),
                config.name()
            );
            if report_errors {
                return Err(AppError::Validation(reason));
            }
            load_errors.insert(config.name().to_owned(), reason);
            continue;
        }

        let installed = match carina_provider_resolver::find_installed_provider(base_dir, config) {
            Ok(installed) => installed,
            Err(e) => {
                let reason = format!("Provider '{}' {}", config.name(), e);
                if report_errors {
                    notices.emit(ProviderLoadEvent::Failure(reason.clone()));
                }
                load_errors.insert(config.name().to_owned(), reason);
                continue;
            }
        };

        let grants = grant_inputs.get()?;
        let mut cache_notices = Vec::new();
        let factory_result = tokio::task::block_in_place(|| {
            if let Some(dir) = &runtime.hooks().provider_load_handshake_dir {
                let _ = std::fs::write(dir.join("ready"), b"");
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                // wall-clock-ok: bounded synchronous stand-in for provider compilation in child-process tests.
                while !dir.join("proceed").exists() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            tokio::runtime::Handle::current().block_on(installed.load_with(
                runtime.user_dirs(),
                grants,
                |notice| notices.emit(ProviderLoadEvent::Resolver(notice)),
                |verified| {
                    let artifact = verified.artifact().clone();
                    let names = match network {
                        ProviderFactoryNetwork::SchemaOnly => Ok(None),
                        ProviderFactoryNetwork::Runtime => {
                            credential_inputs::load_consented_credentials(base_dir, &verified)
                                .map(Some)
                        }
                    };
                    let loaded = names.map(|names| (loader(verified), names));
                    let collected = &mut cache_notices;
                    async move {
                        let (loaded, names) = loaded.map_err(|error| *error)?;
                        let (result, events) = loaded.await;
                        *collected = events;
                        result.map(|factory| (factory, artifact, names))
                    }
                },
            ))
        });
        for notice in cache_notices {
            notices.emit(notice);
        }

        match factory_result {
            Ok((factory, artifact, names)) => {
                if let Some(constraint) = config.version()
                    && let Err(message) = factory.verify_version(&constraint.raw)
                {
                    let reason = installed
                        .with_load_error(carina_plugin_host::WasmProviderLoadError::Other(
                            message.into(),
                        ))
                        .to_string();
                    if report_errors {
                        notices.emit(ProviderLoadEvent::Failure(reason.clone()));
                    }
                    load_errors.insert(config.name().to_owned(), reason);
                    continue;
                }
                let runtime_artifact = installed.clone();
                let factory = factory.with_runtime_instantiation_error_mapper(move |error| {
                    runtime_instantiation_error_with_provenance(&runtime_artifact, error)
                });
                factories.push(LoadedProviderFactory::new(
                    Box::new(factory),
                    artifact,
                    names,
                ));
            }
            Err(error) => {
                let error = match take_unverified_official_load_error(error) {
                    Ok(unverified) => return Err(AppError::from(unverified)),
                    Err(error) => error,
                };
                if let Some(carina_plugin_host::WasmProviderLoadError::AwsCredentials(error)) =
                    error.loader_error()
                {
                    return Err(crate::error::AwsCredentialStartupError::new(error.clone()).into());
                }
                if report_errors
                    && let Some(mismatch) =
                        source_provider_kind_mismatch_from_load_error(source, &error)
                {
                    return Err(mismatch);
                }
                // Final UI boundary: `ProviderArtifactLoadError::Display`
                // renders the structured host chain first, followed by the
                // resolver-owned provenance and mode-accurate hint.
                let reason = if matches!(
                    error.loader_error(),
                    Some(
                        carina_plugin_host::WasmProviderLoadError::EgressConsent(_)
                            | carina_plugin_host::WasmProviderLoadError::CredentialConsent(_)
                    )
                ) {
                    format!(
                        "{error}\nRun `{}`.",
                        ProjectCommand::for_display_path("init", base_dir.display())
                    )
                } else {
                    error.to_string()
                };
                if report_errors {
                    notices.emit(ProviderLoadEvent::Failure(reason.clone()));
                }
                load_errors.insert(config.name().to_owned(), reason);
            }
        }
    }

    Ok((factories, load_errors))
}

fn runtime_instantiation_error_with_provenance<E>(
    installed: &carina_provider_resolver::InstalledProvider,
    error: E,
) -> carina_core::provider::ProviderError
where
    E: std::error::Error + Send + Sync + 'static,
{
    carina_core::provider::ProviderError::internal_caused_by(
        "Failed to instantiate WASM provider runtime instance",
        installed.with_load_error(error),
    )
}

/// Lift a core-validation `Result<(), String>` into per-finding
/// `AppError::Validation` entries. The underlying `validation::*`
/// helpers join every finding with `\n`, so splitting here lets
/// callers surface each finding as its own `AppError`.
fn lift_validation_result(res: Result<(), String>) -> Vec<AppError> {
    let Err(joined) = res else {
        return Vec::new();
    };
    split_validation_message(&joined)
}

fn block_name_errors<T: fmt::Display>(conflicts: impl IntoIterator<Item = T>) -> Vec<AppError> {
    conflicts
        .into_iter()
        .map(|conflict| AppError::Validation(conflict.to_string()))
        .collect()
}

#[cfg(test)]
pub fn validate_resources_with_ctx<
    E: Clone,
    P: PlaceholderKind,
    T: PlaceholderKind,
    B: BindingAddress,
    D: carina_core::parser::DeferredForPhaseTraversal<P, T, B> + Clone,
>(
    ctx: &WiringContext,
    parsed: &carina_core::parser::File<E, P, T, D, B>,
    provider_context: &carina_core::parser::ProviderContext,
) -> Vec<AppError> {
    let mut sink = CliTypeCheckSink {
        errors: Vec::new(),
        warning_policy: DeferredForWarningPolicy::Print,
        warnings: None,
    };
    let mut errors = lift_validation_result(carina_core::test_utils::legacy_validate_resources(
        parsed,
        ctx.schemas(),
        ctx.known_providers(),
        provider_context,
        &mut sink,
    ));
    errors.extend(sink.errors.into_iter().map(AppError::Validation));
    errors
}

/// Shared authored admission pass; callers supply their enriched binding index.
pub fn validate_resource_admissions_with_ctx<
    E: carina_core::parser::ExportParamLike<ParserPlaceholder, B>,
    B: BindingAddress,
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
>(
    ctx: &WiringContext,
    judged: &carina_core::identifier::PrefixCanonicalized<
        '_,
        carina_core::parser::retained::JudgedFile<'_, E, D, B>,
    >,
    bindings: &carina_core::binding_index::BindingIndex<'_, B>,
) -> Vec<crate::error::PresentedAppError> {
    let (errors, warnings) = resource_admission_report_with_ctx(ctx, judged, bindings);
    for warning in warnings {
        crate::commands::validate::print_provider_type_warning(&warning);
    }
    errors
}

pub(crate) fn resource_admission_report_with_ctx<
    E: carina_core::parser::ExportParamLike<ParserPlaceholder, B>,
    B: BindingAddress,
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
>(
    ctx: &WiringContext,
    judged: &carina_core::identifier::PrefixCanonicalized<
        '_,
        carina_core::parser::retained::JudgedFile<'_, E, D, B>,
    >,
    bindings: &carina_core::binding_index::BindingIndex<'_, B>,
) -> (
    Vec<crate::error::PresentedAppError>,
    Vec<carina_core::parser::ParseWarning>,
) {
    let mut sink = ValidationReportSink {
        errors: Vec::new(),
        warnings: Vec::new(),
    };
    let mut errors = match validation::resource_admission_findings(
        judged,
        bindings,
        ctx.known_providers(),
        &mut sink,
    ) {
        Ok(findings) => findings
            .into_iter()
            .map(|finding| {
                crate::error::PresentedAppError::from_presented(finding, |never| match never {})
            })
            .collect(),
        Err(error) => {
            vec![AppError::AnalysisInvariant(error).into()]
        }
    };
    errors.extend(sink.errors.into_iter().map(Into::into));
    (errors, sink.warnings)
}

pub(crate) fn resource_admission_report_in_run<
    E: carina_core::parser::ExportParamLike<ParserPlaceholder, B>,
    B: BindingAddress,
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
>(
    ctx: &WiringContext,
    judged: &carina_core::identifier::PrefixCanonicalized<
        '_,
        carina_core::parser::retained::JudgedFile<'_, E, D, B>,
    >,
    bindings: &carina_core::binding_index::BindingIndex<'_, B>,
    run: &mut validation::ConversionValidation<AppError>,
) -> Vec<carina_core::parser::ParseWarning> {
    let mut sink = ValidationReportSink {
        errors: Vec::new(),
        warnings: Vec::new(),
    };
    if let Err(error) = validation::resource_admission_findings_in(
        run,
        judged,
        bindings,
        ctx.known_providers(),
        &mut sink,
        validation::FindingSubject::Root,
    ) {
        run.push(AppError::AnalysisInvariant(error));
    }
    run.extend(sink.errors);
    sink.warnings
}

/// Surface `directives.depends_on` analysis-pass error diagnostics as
/// `AppError::Validation`. Warnings are emitted to stderr (no
/// AppError::Warning variant exists today) so they don't fail the
/// command but remain visible.
pub fn validate_depends_on_with_ctx<B, D, E>(
    tree: &carina_core::parser::AnalysisTree<'_, ParserPlaceholder, ParserPlaceholder, D, B, E>,
    argument_types: &validation::ResolvedArgumentTypes,
) -> Vec<AppError>
where
    B: BindingAddress,
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    use carina_core::validation::depends_on::{Severity, validate_depends_on};
    let mut errors = Vec::new();
    for diag in validate_depends_on(tree, argument_types) {
        match diag.severity {
            Severity::Error => errors.push(AppError::DependsOn(Box::new(diag))),
            Severity::Warning => eprintln!("warning: {diag}"),
        }
    }
    errors
}

/// Surface `wait <target> { ... }` diagnostics as `AppError::Validation`.
/// Shared with the LSP via the underlying
/// `carina_core::validation::wait::validate_wait_bindings` pass.
pub fn validate_wait_bindings_with_ctx<D, B, E>(
    ctx: &WiringContext,
    tree: &carina_core::parser::AnalysisTree<'_, ParserPlaceholder, ParserPlaceholder, D, B, E>,
) -> Vec<AppError>
where
    B: BindingAddress,
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    carina_core::validation::wait::validate_wait_bindings(tree, ctx.schemas())
        .into_iter()
        .map(|diagnostic| AppError::Wait(Box::new(diagnostic)))
        .collect()
}

/// Surface deferred-populate-bound chained references that lack a
/// synchronizing `wait` block as `AppError::Validation`. Shared with
/// the LSP via the underlying
/// `carina_core::validation::deferred_populate::validate_deferred_populate_refs`
/// pass. carina#3034.
pub fn validate_deferred_populate_refs_with_ctx<
    E,
    B: BindingAddress,
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
>(
    ctx: &WiringContext,
    tree: &carina_core::parser::AnalysisTree<'_, ParserPlaceholder, ParserPlaceholder, D, B, E>,
) -> Vec<AppError> {
    carina_core::validation::deferred_populate::validate_deferred_populate_refs(tree, ctx.schemas())
        .into_iter()
        .map(|diagnostic| AppError::DeferredPopulate(Box::new(diagnostic)))
        .collect()
}

#[cfg(test)]
pub fn validate_resource_ref_types_with_ctx<
    E: carina_core::parser::ExportParamLike<ParserPlaceholder, B> + Clone,
    B: BindingAddress,
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B> + Clone,
>(
    ctx: &WiringContext,
    judged: &carina_core::parser::retained::JudgedFile<'_, E, D, B>,
    argument_names: &HashSet<String>,
) -> Vec<AppError> {
    // A raw fixture enters the same canonicalization step as production.
    let canonical = carina_core::test_utils::load_canonical_buffer_configuration(
        judged.file(),
        ctx.schemas(),
        ctx.provider_context().as_provider_context(),
        carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
    );
    let judged = &canonical;
    let bindings = judged
        .parsed()
        .binding_index(ctx.provider_context().as_provider_context());
    let mut sink = CliTypeCheckSink {
        errors: Vec::new(),
        warning_policy: DeferredForWarningPolicy::Print,
        warnings: None,
    };
    let mut errors =
        match validation::validate_resource_ref_types(judged, argument_names, &bindings, &mut sink)
        {
            Ok(()) => Vec::new(),
            Err(validation::ResourceRefTypeValidationError::Validation(message)) => {
                split_validation_message(&message.to_string())
            }
            Err(validation::ResourceRefTypeValidationError::AnalysisInvariant(error)) => {
                vec![AppError::AnalysisInvariant(error)]
            }
        };
    errors.extend(sink.errors.into_iter().map(AppError::Validation));
    errors
}

pub fn validate_composition_ref_types_with_ctx<
    E,
    D: carina_core::parser::DeferredForPhaseTraversal<
            ParserPlaceholder,
            ParserPlaceholder,
            AbsoluteBindingAddress,
        >,
>(
    ctx: &WiringContext,
    parsed: &carina_core::parser::File<
        E,
        ParserPlaceholder,
        ParserPlaceholder,
        D,
        AbsoluteBindingAddress,
    >,
) -> Vec<AppError> {
    let bindings = carina_core::binding_index::BindingIndex::from_parsed(
        parsed,
        ctx.schemas(),
        ctx.provider_context().as_provider_context(),
    );
    validation::validate_composition_ref_types_with_bindings(&parsed.compositions, &bindings)
        .into_iter()
        .map(|error| AppError::Validation(error.to_string()))
        .collect()
}

pub fn validate_attribute_param_ref_types_with_ctx<
    E,
    B: BindingAddress,
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
>(
    ctx: &WiringContext,
    parsed: &carina_core::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
) -> Vec<AppError> {
    let bindings = carina_core::binding_index::BindingIndex::from_parsed(
        parsed,
        ctx.schemas(),
        ctx.provider_context().as_provider_context(),
    );
    lift_validation_result(
        validation::validate_attribute_param_ref_types_with_bindings(
            &parsed.attribute_params,
            &bindings,
        ),
    )
}

/// File-level name resolution also covers residual deferred-for templates.
type PrefixCanonicalFile<'s, E, P, T, D, B> =
    carina_core::identifier::PrefixCanonicalized<'s, carina_core::parser::File<E, P, T, D, B>>;

pub(crate) fn resolve_file_names_with_ctx<
    's,
    E,
    P: PlaceholderKind,
    T: PlaceholderKind,
    B: BindingAddress,
    D: carina_core::parser::DeferredForPhaseTraversal<P, T, B>,
>(
    ctx: &'s WiringContext,
    mut parsed: carina_core::parser::File<E, P, T, D, B>,
) -> Result<PrefixCanonicalFile<'s, E, P, T, D, B>, Vec<AppError>> {
    let mut errors = resolve_file_block_names_with_schemas(&mut parsed, ctx.schemas())
        .err()
        .map(block_name_errors)
        .unwrap_or_default();
    let canonical = carina_core::identifier::canonicalize_file_prefixes(parsed, ctx.schemas());
    errors.extend(
        canonical
            .rejections()
            .iter()
            .cloned()
            .map(|error| AppError::AttributePrefix(Box::new(error.into()))),
    );
    if errors.is_empty() {
        Ok(canonical)
    } else {
        Err(errors)
    }
}

fn resolve_config_names_with_ctx<'s, E>(
    access: &ValidationPipelineAccess,
    ctx: &'s WiringContext,
    parsed: carina_core::parser::ModuleResolvedFile<E>,
    unresolved: carina_core::config_loader::UnresolvedConfigSnapshot,
) -> Result<ParserCanonicalResourcePair<'s, E>, Vec<AppError>> {
    ParserCanonicalResourcePair::resolve_block_names(access, parsed, unresolved, ctx.schemas())
        .map_err(block_name_errors)?
        .resolve_attr_prefixes_report()
        .map_err(|errors| {
            errors
                .into_iter()
                .map(|error| AppError::AttributePrefix(Box::new(error.into())))
                .collect()
        })
}

/// Resolve block names for tests without running later validation-wiring
/// transformations such as attribute-prefix resolution.
#[cfg(any(test, feature = "test-utils"))]
pub fn resolve_config_block_names_for_test<E>(
    parsed: carina_core::parser::ModuleResolvedFile<E>,
    unresolved: carina_core::config_loader::UnresolvedConfigSnapshot,
    registry: &SchemaRegistry,
) -> Result<
    CanonicalResourcePair<E, ParserPlaceholder, ParserPlaceholder>,
    Vec<carina_core::schema::BlockNameConflict>,
> {
    CanonicalResourcePair::<E, ParserPlaceholder, ParserPlaceholder>::resolve_block_names(
        &ValidationPipelineAccess::new(),
        parsed,
        unresolved,
        registry,
    )
}

pub fn resolve_attr_prefixes_with_ctx<
    X,
    P: carina_core::resource::PlaceholderKind,
    T: carina_core::resource::PlaceholderKind,
    D: carina_core::parser::DeferredForPhaseTraversal<P, T, B>,
    B: BindingAddress,
>(
    ctx: &WiringContext,
    file: &mut carina_core::parser::File<X, P, T, D, B>,
) -> Vec<AppError> {
    let findings = identifier::resolve_attr_prefix_findings(file, ctx.schemas());
    findings
        .into_live_findings()
        .into_iter()
        .map(|error| AppError::AttributePrefix(Box::new(error)))
        .collect()
}

pub fn reconcile_prefixed_names(resources: &mut [Resource], state_file: &Option<StateFile>) {
    let state_file = match state_file {
        Some(sf) => sf,
        None => return,
    };

    identifier::reconcile_prefixed_names(resources, &|provider, resource_type, name| {
        let persisted = state_file.find_resource(provider, resource_type, name)?;
        prefix_state_info(persisted, None)
    });
}

pub(crate) fn reconcile_canonical_prefixed_names<E>(
    resources: &mut CanonicalResourcePair<E>,
    state_file: &Option<StateFile>,
) {
    let Some(state_file) = state_file else {
        return;
    };

    resources.reconcile_prefixed_names(&|provider, resource_type, name| {
        let persisted = state_file.find_resource(provider, resource_type, name)?;
        prefix_state_info(persisted, None)
    });
}

/// Build the one prefix-reconciliation view used before and after refresh.
///
/// `current == None` means no refresh has run yet, so both persisted values
/// and its pending re-read marker are authoritative. Once a refreshed state
/// is supplied, its concrete strings and marker take precedence; persisted
/// concrete strings remain only as the read-omission/out-of-band-deletion
/// fallback, and a persisted marker is deliberately ignored.
fn prefix_state_info(
    persisted: &ResourceState,
    current: Option<&State>,
) -> Option<PrefixStateInfo> {
    let persisted_attributes = persisted.persisted_attributes()?;
    let persisted_values = persisted_attributes.plain_string_values();
    let mut attribute_values = BTreeMap::new();

    if let Some(current) = current {
        attribute_values.extend(current.attributes.iter().filter_map(|(name, value)| {
            let Value::Concrete(ConcreteValue::String(value)) = value else {
                return None;
            };
            Some((
                name.clone(),
                identifier::PrefixStateValue::Known(value.expose_plaintext().to_string()),
            ))
        }));
        if let Some(marker) = current.partial_read.as_ref() {
            for attribute in marker.missing_attributes() {
                attribute_values
                    .entry(attribute.clone())
                    .or_insert_with(|| {
                        identifier::PrefixStateValue::PendingReRead(marker.pending().clone())
                    });
            }
        }
        for (name, value) in persisted_values {
            attribute_values
                .entry(name)
                .or_insert(identifier::PrefixStateValue::Known(value));
        }
    } else {
        attribute_values.extend(
            persisted_values
                .into_iter()
                .map(|(name, value)| (name, identifier::PrefixStateValue::Known(value))),
        );
        if let Some(marker) = persisted.partial_read() {
            for attribute in marker.missing_attributes() {
                attribute_values
                    .entry(attribute.clone())
                    .or_insert_with(|| {
                        identifier::PrefixStateValue::PendingReRead(marker.pending().clone())
                    });
            }
        }
    }

    Some(PrefixStateInfo {
        prefixes: persisted.prefixes.clone(),
        attribute_values,
    })
}

type PrefixStateKey = (String, String, String);

fn prefix_state_key(provider: &str, resource_type: &str, identity: &str) -> PrefixStateKey {
    (
        provider.to_string(),
        resource_type.to_string(),
        identity.to_string(),
    )
}

/// Prefix inputs proven to have been computed after managed refresh/hydration.
/// The private variants distinguish a legitimate no-state-file path from a
/// computed map and prevent an empty "not computed" map from reaching
/// canonical deferred-for expansion.
#[derive(Clone)]
enum RefreshedPrefixStateInfo {
    NoStateFile,
    Computed(HashMap<PrefixStateKey, PrefixStateInfo>),
}

impl RefreshedPrefixStateInfo {
    fn get(&self, key: &PrefixStateKey) -> Option<&PrefixStateInfo> {
        match self {
            Self::NoStateFile => None,
            Self::Computed(values) => values.get(key),
        }
    }
}

/// Build prefix reconciliation inputs from the hydrated current snapshot.
/// Refreshed values and markers take precedence, while a persisted generated
/// value remains a fallback for keeping the desired name stable. This never
/// writes the fallback into provider-read current state, so an omitted
/// attribute remains observable as drift.
fn refreshed_prefix_state_info(
    resources: &[Resource],
    state_file: &Option<StateFile>,
    managed_current: &HashMap<ResourceId, Current>,
) -> RefreshedPrefixStateInfo {
    let Some(state_file) = state_file.as_ref() else {
        return RefreshedPrefixStateInfo::NoStateFile;
    };
    RefreshedPrefixStateInfo::Computed(
        resources
            .iter()
            .filter(|resource| !resource.prefixes.is_empty())
            .filter_map(|resource| {
                let identity = resource.id.identity_str()?;
                let persisted = state_file.find_resource(
                    &resource.id.provider,
                    &resource.id.resource_type,
                    identity,
                )?;
                let current_state = match managed_current.get(&resource.id)? {
                    Current::Absent(state) => state.state(),
                    Current::Present(present) => present.state(),
                    Current::CreateInFlight(_pending) => return None,
                    Current::CreateOutcomeUnknown(_unknown) => return None,
                    Current::MissingIdentifier(state) => state.state(),
                };
                let state_info = prefix_state_info(persisted, Some(current_state))?;
                Some((
                    prefix_state_key(&resource.id.provider, &resource.id.resource_type, identity),
                    state_info,
                ))
            })
            .collect(),
    )
}

/// Persisted rows indexed at their effective addresses after every move that
/// has already been applied to [`AddressedState`].
struct AnonymousReconciliationStateView {
    by_type: HashMap<(String, String), Vec<AnonymousIdStateInfo>>,
    existence_only_by_type: HashMap<(String, String), HashSet<String>>,
    origins_by_projected_name: HashMap<(String, String), HashMap<String, Vec<ResourceId>>>,
    by_binding: HashMap<AbsoluteBindingAddress, Vec<AnonymousIdBindingViewEntry>>,
}

struct AnonymousIdBindingViewEntry {
    value: AnonymousIdBindingStateInfo,
    origin: ResourceId,
    effective: ResourceId,
}

impl AnonymousIdBindingViewEntry {
    fn is_visible_to_binding_resolution(&self, claims: &StateBlockClaims) -> bool {
        // A claimed source is normally unavailable to heuristic reads. A
        // moved row is the exception: its matching target claim makes the
        // projected address readable. A removed row has no target claim and
        // therefore remains hidden even if another phase projected it.
        !claims.claims_from(&self.origin) || claims.claims_to(&self.effective)
    }
}

impl AnonymousReconciliationStateView {
    fn new(
        ctx: &WiringContext,
        state_file: &StateFile,
        moved_pairs: &[(ResolvedResourceId, ResolvedResourceId)],
        resources: &[Resource],
    ) -> Self {
        let mut by_type = HashMap::<_, Vec<_>>::new();
        let mut existence_only_by_type = HashMap::<_, HashSet<_>>::new();
        let mut origins_by_projected_name = HashMap::<_, HashMap<String, Vec<ResourceId>>>::new();
        let mut by_binding = HashMap::<_, Vec<_>>::new();
        let moved_targets = moved_pairs
            .iter()
            .map(|(from, to)| (from.as_inner().clone(), to.clone()))
            .collect::<HashMap<_, _>>();
        for state_resource in state_file.resources() {
            let state_row_id = resolved_state_row_id(
                state_resource,
                state_resource.directives.provider_instance.clone(),
            );
            let projected_target = moved_targets.get(state_row_id.as_inner());
            let projected_id = projected_target
                .cloned()
                .unwrap_or_else(|| state_row_id.clone());
            let has_persisted_attributes = state_resource.persisted_attributes().is_some();
            let attribute_values = state_resource
                .persisted_attributes()
                .map(|persisted| persisted.to_values())
                .unwrap_or_default();
            let type_key = (
                projected_id.provider().to_string(),
                projected_id.resource_type().to_string(),
            );
            let state_info = if let Some(schema) = ctx.schemas().get(
                projected_id.provider(),
                projected_id.resource_type(),
                carina_core::schema::SchemaKind::Resource,
            ) {
                AnonymousIdStateInfo::try_from_state_row(
                    state_row_id.clone(),
                    projected_target.cloned(),
                    schema.schema(),
                    &attribute_values,
                    &state_resource.name_overrides,
                )
            } else {
                AnonymousIdStateInfo::try_without_comparable_attributes(
                    state_row_id.clone(),
                    projected_target.cloned(),
                )
            };
            let projected_name = projected_id.identity_str().to_string();
            if let Some(state_info) = state_info {
                origins_by_projected_name
                    .entry(type_key.clone())
                    .or_default()
                    .entry(projected_name.clone())
                    .or_default()
                    .push(state_row_id.as_inner().clone());
                if !has_persisted_attributes {
                    existence_only_by_type
                        .entry(type_key.clone())
                        .or_default()
                        .insert(projected_name.clone());
                }

                by_type.entry(type_key).or_default().push(state_info);
            }
            let effective_binding = if let Some(projected_target) = projected_target {
                resources
                    .iter()
                    .find(|resource| &resource.id == projected_target.as_inner())
                    .and_then(|resource| resource.binding.clone())
            } else {
                state_resource.binding.clone()
            };
            if let Some(effective_binding) = effective_binding {
                by_binding.entry(effective_binding).or_default().push(
                    AnonymousIdBindingViewEntry {
                        value: AnonymousIdBindingStateInfo {
                            name: projected_name,
                            attribute_values,
                        },
                        origin: state_row_id.as_inner().clone(),
                        effective: projected_id.as_inner().clone(),
                    },
                );
            }
        }

        Self {
            by_type,
            existence_only_by_type,
            origins_by_projected_name,
            by_binding,
        }
    }

    fn entries_by_type(
        &self,
        claims: &StateBlockClaims,
        provider: &str,
        resource_type: &str,
    ) -> identifier::ScreenedStateEntries<AnonymousIdStateInfo> {
        let type_key = (provider.to_string(), resource_type.to_string());
        let entries = self.by_type.get(&type_key).into_iter().flatten().cloned();
        let existence_only = self.existence_only_by_type.get(&type_key);
        let claimed_origin_names = self
            .origins_by_projected_name
            .get(&type_key)
            .into_iter()
            .flat_map(HashMap::iter)
            .filter_map(|(projected_name, origins)| {
                origins
                    .iter()
                    .any(|origin| claims.claims_from(origin))
                    .then_some(projected_name.as_str())
            })
            .collect::<HashSet<_>>();
        claims
            .screen_entries(provider, resource_type, entries, AnonymousIdStateInfo::name)
            .exclude_candidates(|entry| {
                existence_only.is_some_and(|names| names.contains(entry.name()))
                    || claimed_origin_names.contains(entry.name())
            })
    }

    fn entries_by_binding(
        &self,
        claims: &StateBlockClaims,
        binding: &str,
    ) -> Vec<AnonymousIdBindingStateInfo> {
        self.by_binding
            .iter()
            .find(|(address, _entries)| address.as_str() == binding)
            .map(|(_address, entries)| entries)
            .into_iter()
            .flatten()
            .filter(|entry| entry.is_visible_to_binding_resolution(claims))
            .map(|entry| entry.value.clone())
            .collect()
    }
}

fn reconcile_anonymous_identifiers_with_ctx(
    ctx: &WiringContext,
    comparison_provider: &dyn ResourceComparisonResolver,
    resources: &[Resource],
    data_sources: &[DataSource],
    state_view: &AnonymousReconciliationStateView,
    claims: &StateBlockClaims,
) -> Result<Vec<ResolvedMove>, AppError> {
    Ok(identifier::reconcile_anonymous_identifiers(
        resources,
        data_sources,
        identifier::IdentityEvaluationContext {
            schemas: ctx.schemas(),
            provider_context: ctx.provider_context().as_provider_context(),
        },
        comparison_provider,
        &|provider, resource_type| state_view.entries_by_type(claims, provider, resource_type),
        &|binding| state_view.entries_by_binding(claims, binding),
        claims,
    )
    .map_err(Box::new)?)
}

fn detect_legacy_loop_moves_with_ctx(
    ctx: &WiringContext,
    comparison_provider: &dyn ResourceComparisonResolver,
    resources: &[Resource],
    state_view: &AnonymousReconciliationStateView,
    claims: &StateBlockClaims,
    reserved_moves: &[ResolvedMove],
) -> Result<Vec<ResolvedMove>, AppError> {
    Ok(identifier::detect_legacy_loop_address_moves(
        resources,
        identifier::IdentityEvaluationContext {
            schemas: ctx.schemas(),
            provider_context: ctx.provider_context().as_provider_context(),
        },
        comparison_provider,
        &|provider, resource_type| state_view.entries_by_type(claims, provider, resource_type),
        &|binding| state_view.entries_by_binding(claims, binding),
        claims,
        reserved_moves,
    )
    .map_err(Box::new)?)
}

fn detect_anonymous_to_named_moves_with_ctx(
    ctx: &WiringContext,
    comparison_provider: &dyn ResourceComparisonResolver,
    candidates: identifier::AnonymousToNamedCandidates<'_>,
    providers: &[ExpandedProviderConfig],
    state_view: &AnonymousReconciliationStateView,
    claims: &StateBlockClaims,
) -> Result<identifier::AnonymousToNamedRenameDetection, AppError> {
    let canonical_providers = carina_core::value::canonicalize_provider_configs_with_schemas(
        providers,
        &|provider_name| {
            provider_mod::find_factory(ctx.factories(), provider_name)
                .map(|factory| factory.schema_witness().config().clone())
        },
    )?;
    Ok(identifier::detect_anonymous_to_named_renames(
        candidates,
        identifier::IdentityEvaluationContext {
            schemas: ctx.schemas(),
            provider_context: ctx.provider_context().as_provider_context(),
        },
        comparison_provider,
        identifier::AnonymousToNamedStateLookup::new(
            &|provider, resource_type| state_view.entries_by_type(claims, provider, resource_type),
            &|binding| state_view.entries_by_binding(claims, binding),
        ),
        &canonical_providers,
        &|name| {
            provider_mod::find_factory(ctx.factories(), name)
                .map(|factory| {
                    factory
                        .identity_attributes()
                        .into_iter()
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        },
        claims,
    )
    .map_err(Box::new)?)
}

fn detect_anonymous_to_named_moves_to_fixed_point(
    ctx: &WiringContext,
    comparison_provider: &dyn ResourceComparisonResolver,
    resources: &[Resource],
    providers: &[ExpandedProviderConfig],
    state_file: &StateFile,
    initial_moved_pairs: &[(ResolvedResourceId, ResolvedResourceId)],
    claims: &StateBlockClaims,
) -> Result<Vec<ResolvedMove>, AppError> {
    let mut contested_resources = HashSet::new();

    'recompute: loop {
        let mut projected_pairs = initial_moved_pairs.to_vec();
        let mut detected = Vec::new();
        let mut unsatisfied = resources
            .iter()
            .filter(|resource| resource.binding.is_some())
            .map(|resource| resource.id.clone())
            .filter(|resource_id| !contested_resources.contains(resource_id))
            .collect::<HashSet<_>>();

        while !unsatisfied.is_empty() {
            let state_view =
                AnonymousReconciliationStateView::new(ctx, state_file, &projected_pairs, resources);
            let claimed_origins = identifier::AnonymousToNamedClaimedOrigins::from_moves(&detected);
            let detection = detect_anonymous_to_named_moves_with_ctx(
                ctx,
                comparison_provider,
                identifier::AnonymousToNamedCandidates::new(
                    resources,
                    &unsatisfied,
                    &claimed_origins,
                ),
                providers,
                &state_view,
                claims,
            )?;
            let (pass, cross_pass_contests) = detection.into_parts();
            if !cross_pass_contests.is_empty() {
                for contest in cross_pass_contests {
                    let (origin, incumbent, contender) = contest.into_parts();
                    debug_assert!(
                        detected
                            .iter()
                            .any(|resolved_move| resolved_move.from() == &origin)
                    );
                    contested_resources.insert(incumbent);
                    contested_resources.insert(contender);
                }
                continue 'recompute;
            }
            if pass.is_empty() {
                break;
            }
            let satisfied = pass
                .iter()
                .map(|resolved_move| resolved_move.to().as_inner())
                .collect::<HashSet<_>>();
            unsatisfied.retain(|resource_id| !satisfied.contains(resource_id));
            projected_pairs.extend(
                pass.iter().map(|resolved_move| {
                    (resolved_move.from().clone(), resolved_move.to().clone())
                }),
            );
            detected.extend(pass);
        }

        return Ok(detected);
    }
}

pub(crate) struct LateAnonymousIdentityInputs<'a, 'd> {
    pub resources: &'a mut ResolvedResourceViews,
    pub deferred_for: &'d carina_core::parser::ResolvedDeferredForExpressions,
    pub addressed: &'a mut AddressedState,
    pub data_sources: &'a [DataSource],
    pub state_file: Option<&'a StateFile>,
    pub state_block_claims: &'a StateBlockClaims,
    pub providers: &'a [ExpandedProviderConfig],
    pub comparison_provider: &'a ProviderRouter,
}

pub(crate) fn reconcile_late_anonymous_identities<'d>(
    ctx: &WiringContext,
    inputs: LateAnonymousIdentityInputs<'_, 'd>,
) -> Result<ResolvedDesiredAddresses<'d>, AppError> {
    let canonical_resources = carina_core::value::canonicalize_resources_with_schemas(
        inputs.resources.resources_mut(),
        ctx.schemas(),
    )?;
    compute_anonymous_identifiers_result_with_ctx(
        ctx,
        canonical_resources,
        inputs.providers,
        identifier::AnonymousIdentityConflictPolicy::RejectAttributeDerived,
    )?;

    let mut moves = Vec::new();
    if let Some(state_file) = inputs.state_file {
        let state_view = AnonymousReconciliationStateView::new(
            ctx,
            state_file,
            &inputs.addressed.moved_pairs,
            inputs.resources.resources(),
        );
        moves = detect_legacy_loop_moves_with_ctx(
            ctx,
            inputs.comparison_provider,
            inputs.resources.resources(),
            &state_view,
            inputs.state_block_claims,
            &[],
        )?;
        let mut projected_pairs = inputs.addressed.moved_pairs.as_slice().to_vec();
        projected_pairs.extend(
            moves
                .iter()
                .map(|migration| (migration.from().clone(), migration.to().clone())),
        );
        let state_view = AnonymousReconciliationStateView::new(
            ctx,
            state_file,
            &projected_pairs,
            inputs.resources.resources(),
        );
        moves.extend(reconcile_anonymous_identifiers_with_ctx(
            ctx,
            inputs.comparison_provider,
            inputs.resources.resources(),
            inputs.data_sources,
            &state_view,
            inputs.state_block_claims,
        )?);
        let mut projected_pairs = inputs.addressed.moved_pairs.as_slice().to_vec();
        projected_pairs.extend(
            moves
                .iter()
                .map(|resolved_move| (resolved_move.from().clone(), resolved_move.to().clone())),
        );
        moves.extend(detect_anonymous_to_named_moves_to_fixed_point(
            ctx,
            inputs.comparison_provider,
            inputs.resources.resources(),
            inputs.providers,
            state_file,
            &projected_pairs,
            inputs.state_block_claims,
        )?);
    }

    let unavailable_schema_errors = validation::validate_anonymous_resource_schemas(
        inputs.resources.resources(),
        ctx.schemas(),
        ctx.known_providers(),
    );
    if !unavailable_schema_errors.is_empty() {
        return Err(AppError::Config(
            unavailable_schema_errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        ));
    }

    // Validate the resolved-key invariant at this seam so two separately
    // scoped module leaves that map to the same state-visible identity return
    // the existing typed error instead of reaching map construction or
    // execution as duplicates.
    inputs.resources.unresolved_by_resolved_id()?;

    let desired = ResolvedDesiredAddresses::from_resources(
        inputs.resources.resources(),
        inputs.deferred_for,
    )?;
    apply_detected_resource_moves(
        inputs.addressed,
        moves,
        inputs.state_file,
        MoveOverlapPolicy::ComposeForward,
    )?;
    Ok(desired)
}

pub fn compute_anonymous_identifiers_with_ctx<P: PlaceholderKind>(
    ctx: &WiringContext,
    resources: carina_core::value::CanonicalizedResources<'_, ModuleSource, P>,
    providers: &[ProviderConfig<P, AbsoluteBindingAddress>],
) -> Vec<AppError> {
    compute_anonymous_identifiers_with_policy_with_ctx(
        ctx,
        resources,
        providers,
        identifier::AnonymousIdentityConflictPolicy::RejectAttributeDerived,
    )
}

pub(crate) fn compute_anonymous_identifiers_with_policy_with_ctx<P: PlaceholderKind>(
    ctx: &WiringContext,
    resources: carina_core::value::CanonicalizedResources<'_, ModuleSource, P>,
    providers: &[ProviderConfig<P, AbsoluteBindingAddress>],
    conflict_policy: identifier::AnonymousIdentityConflictPolicy,
) -> Vec<AppError> {
    match compute_anonymous_identifiers_result_with_ctx(ctx, resources, providers, conflict_policy)
    {
        Ok(()) => Vec::new(),
        Err(AppError::AnonymousIdentity(error)) => error
            .into_individual_errors()
            .into_iter()
            .map(AppError::from)
            .collect(),
        Err(error) => vec![error],
    }
}

fn compute_anonymous_identifiers_result_with_ctx<P: PlaceholderKind>(
    ctx: &WiringContext,
    resources: carina_core::value::CanonicalizedResources<'_, ModuleSource, P>,
    providers: &[ProviderConfig<P, AbsoluteBindingAddress>],
    conflict_policy: identifier::AnonymousIdentityConflictPolicy,
) -> Result<(), AppError> {
    match identifier::compute_anonymous_identifiers_with_factories(
        resources,
        providers,
        ctx.factories(),
        ctx.schemas(),
        conflict_policy,
    ) {
        Ok(()) => Ok(()),
        Err(identifier::AnonymousIdentityComputationError::ProviderConfig(error)) => {
            Err(error.into())
        }
        Err(identifier::AnonymousIdentityComputationError::Identity(error)) => {
            Err(AppError::AnonymousIdentity(error))
        }
    }
}

fn compute_canonical_pair_anonymous_identifiers_result_with_ctx<
    E,
    P: PlaceholderKind,
    T: PlaceholderKind,
>(
    ctx: &WiringContext,
    resources: &mut CanonicalResourcePair<E, P, T>,
    providers: &[ProviderConfig<P, AbsoluteBindingAddress>],
    conflict_policy: identifier::AnonymousIdentityConflictPolicy,
) -> Result<(), AppError> {
    match resources.canonicalize_and_compute_anonymous_identifiers(
        ctx.schemas(),
        providers,
        ctx.factories(),
        conflict_policy,
    ) {
        Ok(()) => Ok(()),
        Err(CanonicalResourceIdentityError::EnumCanonicalization(error)) => Err(error.into()),
        Err(CanonicalResourceIdentityError::ProviderConfig(error)) => Err(error.into()),
        Err(CanonicalResourceIdentityError::Identity(error)) => {
            Err(AppError::AnonymousIdentity(error))
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn compute_canonical_pair_anonymous_identifiers_with_ctx<
    E,
    P: PlaceholderKind,
    T: PlaceholderKind,
>(
    ctx: &WiringContext,
    resources: &mut CanonicalResourcePair<E, P, T>,
    providers: &[ProviderConfig<P, AbsoluteBindingAddress>],
) -> Result<Vec<AppError>, AppError> {
    compute_canonical_pair_anonymous_identifiers_with_policy_with_ctx(
        ctx,
        resources,
        providers,
        identifier::AnonymousIdentityConflictPolicy::RejectAttributeDerived,
    )
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn compute_canonical_pair_anonymous_identifiers_with_policy_with_ctx<
    E,
    P: PlaceholderKind,
    T: PlaceholderKind,
>(
    ctx: &WiringContext,
    resources: &mut CanonicalResourcePair<E, P, T>,
    providers: &[ProviderConfig<P, AbsoluteBindingAddress>],
    conflict_policy: identifier::AnonymousIdentityConflictPolicy,
) -> Result<Vec<AppError>, AppError> {
    canonical_identity_errors(resources.canonicalize_and_compute_anonymous_identifiers(
        ctx.schemas(),
        providers,
        ctx.factories(),
        conflict_policy,
    ))
}

pub(crate) fn compute_parser_pair_anonymous_identifiers_with_policy_with_ctx<E>(
    ctx: &WiringContext,
    resources: &mut ParserCanonicalResourcePair<'_, E>,
    providers: &[ProviderConfig<ParserPlaceholder, AbsoluteBindingAddress>],
    conflict_policy: identifier::AnonymousIdentityConflictPolicy,
) -> Result<Vec<AppError>, AppError> {
    canonical_identity_errors(resources.canonicalize_and_compute_anonymous_identifiers(
        ctx.schemas(),
        providers,
        ctx.factories(),
        conflict_policy,
    ))
}

fn canonical_identity_errors(
    result: Result<(), CanonicalResourceIdentityError>,
) -> Result<Vec<AppError>, AppError> {
    match result {
        Ok(()) => Ok(Vec::new()),
        Err(CanonicalResourceIdentityError::EnumCanonicalization(error)) => Err(error.into()),
        Err(CanonicalResourceIdentityError::ProviderConfig(error)) => Ok(vec![error.into()]),
        Err(CanonicalResourceIdentityError::Identity(error)) => Ok(error
            .into_individual_errors()
            .into_iter()
            .map(AppError::from)
            .collect()),
    }
}

/// Encapsulates the plan-time normalization pipeline.
///
/// Ensures the correct ordering of normalization steps that must run
/// between reference resolution and plan creation:
///
/// 1. Host schema canonicalization resolves desired enum identifiers.
/// 2. `normalize_desired` runs provider-specific transforms, followed by
///    strict host canonicalization of the returned provider text.
/// 3. Host default-tag merge adds tags from each routed provider instance.
/// 4. `normalize_state` runs provider-specific state transforms; host schema
///    walks own all enum lifting used for comparison.
pub struct PlanPreprocessor<'a> {
    normalizer: &'a dyn HostNormalizer,
    ctx: &'a WiringContext,
}

pub(crate) async fn hydrate_prior_managed_states(
    managed_current: &mut HashMap<ResourceId, Current>,
    orphans: &mut Orphans,
    normalizer: &dyn HostNormalizer,
    saved_attrs: &LiftedSavedAttrs,
    state_file: Option<&StateFile>,
) -> Result<(), HostError> {
    transform_prior_managed_provider_states(managed_current, orphans, async |states| {
        normalizer
            .hydrate_read_state(states, saved_attrs.as_provider_saved_attrs())
            .await?;
        if let Some(state_file) = state_file {
            state_file.restore_partial_read_markers(states);
        }
        Ok(())
    })
    .await
}

pub(crate) async fn hydrate_prior_data_source_values(
    managed_current: &mut HashMap<ResourceId, Current>,
    data_source_values: &mut DataSourceValues,
    orphans: &mut Orphans,
    normalizer: &dyn HostNormalizer,
    saved_attrs: &LiftedSavedAttrs,
    state: &ProjectedStateRead<'_>,
) -> Result<(), HostError> {
    let mut read_states = data_source_values.read_states_map();
    transform_prior_provider_states(
        managed_current,
        &mut read_states,
        orphans,
        async |states| {
            normalizer
                .hydrate_read_state(states, saved_attrs.as_provider_saved_attrs())
                .await?;
            state.restore_partial_read_markers(states);
            Ok(())
        },
        async |states| {
            let empty_saved_attrs = provider_mod::SavedAttrs::new();
            normalizer
                .hydrate_read_state(states, &empty_saved_attrs)
                .await
        },
    )
    .await?;
    data_source_values
        .merge_read_states(&read_states)
        .map_err(|error| HostError::internal(error.to_string()))?;
    Ok(())
}

pub(crate) fn lift_data_source_value_enum_leaves(
    data_source_values: &mut DataSourceValues,
    data_sources: &[DataSource],
    schemas: &SchemaRegistry,
) {
    let schemas_by_id = data_sources
        .iter()
        .filter_map(|data_source| {
            schemas
                .get_for_data_source(data_source)
                .map(|schema| (&data_source.id, schema.schema().as_schema()))
        })
        .collect::<HashMap<_, _>>();
    for (id, state) in data_source_values.iter_read_states_mut() {
        if let Some(schema) = schemas_by_id.get(id) {
            carina_core::utils::lift_state_enum_leaves(&mut state.attributes, schema);
        }
    }
}

async fn normalize_prior_states(
    managed_current: &mut HashMap<ResourceId, Current>,
    data_source_states: &mut HashMap<ResourceId, State>,
    orphans: &mut Orphans,
    normalizer: &dyn HostNormalizer,
) -> Result<(), HostError> {
    transform_prior_provider_states(
        managed_current,
        data_source_states,
        orphans,
        async |states| {
            // Hard assert (not debug_assert): RFC #2371 constraint b says state
            // files never carry `Value::Deferred(DeferredValue::Unknown)`.
            assert!(
                !states_contain_unknown(states),
                "Value::Deferred(DeferredValue::Unknown) found in prior states — RFC #2371 constraint b violated"
            );
            normalizer.normalize_state(states).await?;
            Ok(())
        },
        async |states| {
            // Hard assert (not debug_assert): RFC #2371 constraint b says state
            // files never carry `Value::Deferred(DeferredValue::Unknown)`.
            assert!(
                !states_contain_unknown(states),
                "Value::Deferred(DeferredValue::Unknown) found in prior states — RFC #2371 constraint b violated"
            );
            normalizer.normalize_state(states).await?;
            Ok(())
        },
    )
    .await
}

async fn normalize_prior_data_source_values(
    managed_current: &mut HashMap<ResourceId, Current>,
    data_source_values: &mut DataSourceValues,
    orphans: &mut Orphans,
    normalizer: &dyn HostNormalizer,
) -> Result<(), HostError> {
    let mut read_states = data_source_values.read_states_map();
    normalize_prior_states(managed_current, &mut read_states, orphans, normalizer).await?;
    data_source_values
        .merge_read_states(&read_states)
        .map_err(|error| HostError::internal(error.to_string()))?;
    Ok(())
}

/// One or more plan diagnostics.
///
/// The inner vector is private and no mutable access is exposed, so every
/// value permanently retains the non-empty invariant established by
/// [`TryFrom`].
#[derive(Debug, Clone, PartialEq)]
pub struct NonEmptyPlanErrors(Vec<PlanError>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("plan diagnostics cannot be empty")]
pub struct EmptyPlanErrors;

impl TryFrom<Vec<PlanError>> for NonEmptyPlanErrors {
    type Error = EmptyPlanErrors;

    fn try_from(errors: Vec<PlanError>) -> Result<Self, Self::Error> {
        if errors.is_empty() {
            Err(EmptyPlanErrors)
        } else {
            Ok(Self(errors))
        }
    }
}

impl NonEmptyPlanErrors {
    pub fn as_slice(&self) -> &[PlanError] {
        &self.0
    }

    fn into_vec(self) -> Vec<PlanError> {
        self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PlanPreparationError {
    #[error(transparent)]
    ModuleConstraint(#[from] carina_core::executor::ModuleConstraintGateError),
    #[error("plan validation failed")]
    Plan(NonEmptyPlanErrors),
    #[error(transparent)]
    Provider(#[from] HostError),
    #[error("{resource}.{attribute}: {error}")]
    Knowledge {
        resource: Box<ResourceId>,
        attribute: String,
        error: carina_core::resource::knowledge::KnowledgeError,
    },
}

fn resolved_constraint_context(
    error: &TypeError,
    origin_attributes: &IndexMap<String, Value>,
    schema: &ResourceSchema,
) -> (Vec<String>, Vec<String>) {
    let mut origins_by_attribute: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (attribute, value) in origin_attributes {
        if !schema.attributes().contains_key(attribute) {
            continue;
        }
        value.visit_resource_refs_for_diagnostics(&mut |reference, _usage| {
            origins_by_attribute
                .entry(attribute.clone())
                .or_default()
                .insert(reference.diagnostic_path().to_dot_string());
        });
    }

    let explicit_attribute = error.attribute_name().map(str::to_string);
    let attributes = if let Some(attribute) = explicit_attribute {
        vec![attribute]
    } else if origins_by_attribute.is_empty() {
        let mut known = origin_attributes
            .keys()
            .filter(|attribute| schema.attributes().contains_key(*attribute))
            .cloned()
            .collect::<Vec<_>>();
        known.sort();
        known
    } else {
        origins_by_attribute.keys().cloned().collect()
    };

    let mut origins = BTreeSet::new();
    for attribute in &attributes {
        if let Some(paths) = origins_by_attribute.get(attribute) {
            origins.extend(paths.iter().cloned());
        }
    }
    if origins.is_empty() {
        origins.extend(origins_by_attribute.into_values().flatten());
    }

    (attributes, origins.into_iter().collect())
}

fn project_plan_attributes<'a>(
    id: &ResourceId,
    attributes: &'a IndexMap<String, Value>,
    bindings: &ResolvedBindings,
    errors: &mut Vec<PlanError>,
) -> IndexMap<String, carina_core::resource::knowledge::PlanResolved<'a>> {
    use carina_core::resource::knowledge::{KnowledgeContext, PlanResolved};
    let cx = KnowledgeContext::plan(bindings);
    attributes
        .iter()
        .filter_map(
            |(name, value)| match value.knowledge(&cx).and_then(PlanResolved::try_from) {
                Ok(value) => Some((name.clone(), value)),
                Err(error) => {
                    errors.push(PlanError {
                        resource_id: id.clone(),
                        kind: carina_core::plan::PlanErrorKind::Knowledge {
                            attribute: name.clone(),
                            error: Box::new(error),
                        },
                    });
                    None
                }
            },
        )
        .collect()
}

fn validate_resolved_value_constraints(
    ctx: &WiringContext,
    bindings: &ResolvedBindings,
    resources: &[Resource],
    resource_origins: &[Resource],
    data_sources: &[DataSource],
    data_source_origins: &[DataSource],
    session: &ValidationProviderCatalog<'_>,
) -> Vec<PlanError> {
    assert_eq!(
        resources.len(),
        resource_origins.len(),
        "plan value checking requires paired managed resources"
    );
    assert_eq!(
        data_sources.len(),
        data_source_origins.len(),
        "plan value checking requires paired data sources"
    );

    let mut plan_errors = Vec::new();
    for (resource, origin) in resources.iter().zip(resource_origins) {
        let Some(schema) = ctx.schemas().get_for(resource) else {
            continue;
        };
        let classified = project_plan_attributes(
            &resource.id,
            &resource.attributes,
            bindings,
            &mut plan_errors,
        );
        append_resolved_value_constraint_errors::<
            carina_core::validation::admission::kind::ResourceAttribute,
        >(
            &mut plan_errors,
            &resource.id,
            schema,
            &classified,
            &resource.quoted_string_attrs,
            &origin.attributes,
            session,
        );
    }

    for (resource, origin) in data_sources.iter().zip(data_source_origins) {
        let Some(schema) = ctx.schemas().get_for_data_source(resource) else {
            continue;
        };
        // Deferred queries keep authored references for saved-plan dependency
        // reconstruction. Resolve a separate candidate for constraint admission.
        let attributes = resource
            .attributes
            .iter()
            .filter_map(
                |(name, value)| match carina_core::resolver::resolve_ref_value_with_config(
                    value, bindings, session,
                ) {
                    Ok(value) => Some((name.clone(), value)),
                    Err(error) => {
                        plan_errors.push(PlanError::new(
                            resource.id.clone(),
                            PlanErrorKind::ValueResolution {
                                attribute: name.clone(),
                                error: Box::new(error),
                            },
                        ));
                        None
                    }
                },
            )
            .collect();
        let classified =
            project_plan_attributes(&resource.id, &attributes, bindings, &mut plan_errors);
        append_resolved_value_constraint_errors::<
            carina_core::validation::admission::kind::DataSourceAttribute,
        >(
            &mut plan_errors,
            &resource.id,
            schema,
            &classified,
            &resource.quoted_string_attrs,
            &origin.attributes,
            session,
        );
    }

    plan_errors
}

fn append_resolved_value_constraint_errors<
    K: carina_core::validation::admission::RechecksResolved,
>(
    plan_errors: &mut Vec<PlanError>,
    resource: &ResourceId,
    schema: OwnerBoundResourceSchema<'_>,
    attributes: &IndexMap<String, carina_core::resource::knowledge::PlanResolved<'_>>,
    quoted_string_attrs: &HashSet<String>,
    origin_attributes: &IndexMap<String, Value>,
    session: &dyn carina_core::validation::deferred_types::ProviderTypeCheckContext,
) {
    let report = carina_core::validation::admission::attributes::admit_plan_attributes::<K>(
        schema,
        resource,
        attributes,
        quoted_string_attrs,
        session,
    );
    for error in report.errors() {
        let (attributes, origins) =
            resolved_constraint_context(error, origin_attributes, schema.schema().as_schema());
        plan_errors.push(PlanError::new(
            resource.clone(),
            PlanErrorKind::ResolvedValueConstraint {
                attributes,
                origins,
                message: report.diagnostic_error(error).to_string().into(),
            },
        ));
    }
}

/// Convert newly reported module failures into diagnostics.
///
/// The gate deliberately returns an error with no failures when the same
/// violation was already reported at an earlier provider boundary. That case
/// is not a new diagnostic outcome, so it becomes `None` here.
pub(crate) fn module_constraint_plan_errors(
    error: carina_core::executor::ModuleConstraintGateError,
) -> Result<Option<NonEmptyPlanErrors>, carina_core::executor::ModuleConstraintGateError> {
    let violations = match error {
        error @ carina_core::executor::ModuleConstraintGateError::UnavailableSecret(_) => {
            return Err(error);
        }
        carina_core::executor::ModuleConstraintGateError::Violations(violations) => violations,
    };
    let errors: Vec<PlanError> = violations
        .failures()
        .iter()
        .cloned()
        .map(|failure| {
            PlanError::new(
                failure.composition_id,
                PlanErrorKind::ModuleConstraint(failure.diagnostic),
            )
        })
        .collect();
    Ok(NonEmptyPlanErrors::try_from(errors).ok())
}

impl<'a> PlanPreprocessor<'a> {
    pub fn new(normalizer: &'a dyn HostNormalizer, ctx: &'a WiringContext) -> Self {
        Self { normalizer, ctx }
    }

    /// Run the full normalization pipeline on desired resources and all prior
    /// states.
    ///
    /// Call after `resolve_refs_with_state_and_remote()` and before
    /// `create_plan()`. This is the single seam both the plan and apply
    /// pipelines traverse for provider normalization and host-owned enum
    /// canonicalization in resources and prior states. `create_plan()` resolves
    /// typed wait RHS values directly against the selected target schema.
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare(
        &self,
        resources: &mut ResolvedResourceViews,
        resource_origins: &[Resource],
        module_gate: &carina_core::executor::ModuleConstraintGate,
        managed_current: &mut HashMap<ResourceId, Current>,
        data_source_values: &mut DataSourceValues,
        orphans: &mut Orphans,
        provider_configs: &[ExpandedProviderConfig],
        data_sources: &mut [DataSource],
        data_source_origins: &[DataSource],
    ) -> Result<(), PlanPreparationError> {
        settle_type_checks(
            carina_core::validation::deferred_types::TypeCheckSession::run_async(
                self.ctx.provider_context(),
                async |session| {
                    let mut errors = validate_resolved_value_constraints(
                        self.ctx,
                        resources.bindings(),
                        resources.resources(),
                        resource_origins,
                        data_sources,
                        data_source_origins,
                        session,
                    );
                    if let Err(error) = module_gate.check(resources.bindings(), session)
                        && let Some(module_errors) = module_constraint_plan_errors(error)?
                    {
                        errors.extend(module_errors.into_vec());
                    }
                    if let Ok(errors) = NonEmptyPlanErrors::try_from(errors) {
                        return Err(PlanPreparationError::Plan(errors));
                    }

                    let resources = resources.resources_mut();
                    prepare_desired_side_for_plan(
                        resources,
                        data_sources,
                        provider_configs,
                        self.normalizer,
                        self.ctx,
                    )
                    .await?;
                    normalize_prior_data_source_values(
                        managed_current,
                        data_source_values,
                        orphans,
                        self.normalizer,
                    )
                    .await?;
                    Ok(())
                },
            )
            .await,
            |message| PlanPreparationError::Provider(HostError::internal(message)),
        )
    }
}

/// The complete desired-side portion of plan preprocessing. Resources retain
/// every desired attribute throughout this host-owned pipeline; any
/// transport-level hiding is internal to the WASM provider boundary.
pub(crate) async fn prepare_desired_side_for_plan(
    resources: &mut [Resource],
    data_sources: &mut [DataSource],
    provider_configs: &[ExpandedProviderConfig],
    normalizer: &dyn HostNormalizer,
    ctx: &WiringContext,
) -> Result<(), HostError> {
    carina_core::value::canonicalize_data_sources_with_schemas(data_sources, ctx.schemas())?;

    carina_core::executor::normalized::apply_host_desired_normalization_slice(
        resources,
        provider_configs,
        normalizer,
        ctx.schemas(),
    )
    .await
}

/// Apply provider-specific state normalization before host schema lifting.
///
/// Enum strings returned by a provider remain API text. The host's later
/// schema-positioned state lift converts recognized members to canonical enum
/// values for comparison.
pub fn normalize_state_with_ctx(
    ctx: &WiringContext,
    provider_configs: &ResolvedProviderConfigs,
    managed_current: &mut HashMap<ResourceId, Current>,
    plan: &provider_mod::ProviderPlan,
) -> Result<(), HostError> {
    // WASM factories bridge their synchronous validation hook to async host
    // calls with `block_in_place` plus `Handle::current`. Preparation must
    // therefore be polled inside a multi-thread runtime, not merely happen
    // before a later async factory call.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("failed to build tokio runtime for normalize_state");
    let mut router = ProviderRouter::new();
    for factory in ctx.factories() {
        let implicit = provider_configs.provider_or_implicit(factory.name());
        let mut configs = provider_configs
            .iter()
            .filter(|config| config.name() == factory.name())
            .collect::<Vec<_>>();
        if configs.is_empty() {
            configs.push(implicit.as_ref());
        }
        for resolved_config in configs {
            let construction = rt
                .block_on(async {
                    prepare_provider_construction(factory.as_ref(), resolved_config, plan)
                })
                .map_err(HostError::from)?;
            router.add_initialized_normalizer(rt.block_on(
                provider_mod::ProviderBoundary::initialize_normalizer(&construction),
            )?);
        }
    }
    // Outermost runtime: not nested.
    let mut provider_states = managed_current
        .iter()
        .filter_map(|(id, current)| {
            let state = match current {
                Current::Absent(state) => Some(state.state()),
                Current::Present(present) => Some(present.state()),
                Current::CreateInFlight(_pending) => None,
                Current::CreateOutcomeUnknown(_unknown) => None,
                Current::MissingIdentifier(state) => Some(state.state()),
            };
            state.map(|state| (id.clone(), state.clone()))
        })
        .collect();
    let result = rt.block_on(carina_core::provider::normalize_host_provider_states(
        &router,
        &mut provider_states,
    ));
    #[allow(clippy::iter_over_hash_type)]
    // keyed rebuild: transformed states transfer by exact resource ID
    for (id, current) in managed_current {
        if let Some(state) = provider_states.remove(id)
            && let Some(target) = current.state_bearing_mut()
        {
            target.apply_transformed_state(state);
        }
    }
    result
}

pub fn validate_provider_region_with_ctx<E>(
    ctx: &WiringContext,
    parsed: &carina_core::parser::File<E, ParserPlaceholder, ParserPlaceholder>,
) -> Vec<AppError> {
    carina_core::validation::admission::configuration::provider::analyze_configs(
        &parsed.providers,
        &ctx.configuration_factories(),
    )
    .err()
    .into_iter()
    .flat_map(|error| error.into_diagnostics())
    .map(|error| AppError::ProviderConfiguration(Box::new(error)))
    .collect()
}

/// Preserve source-local module-output diagnostics when module expansion
/// fails before compositions can be built (for example, on an import cycle).
///
/// Successful validation never calls this fallback: imported module outputs
/// are owned exclusively by the post-expansion composition pass. Without a
/// complete expansion graph, the local [`BindingIndex`] can still validate
/// direct resource/data-source references in each `attributes {}` block, but
/// deliberately does not approximate forwarded composition inference.
pub(crate) fn validate_module_attribute_refs_after_expansion_failure(
    ctx: &WiringContext,
    module_walk: &ModuleWalk,
    config: &ValidationProviderCatalog<'_>,
) -> Vec<AppError> {
    let mut errors = Vec::new();
    for module in module_walk.iter() {
        let mut parsed = module.loaded().parsed().clone();
        let findings = match validation::resolve_file_type_exprs(&mut parsed, config) {
            Ok(findings) => findings,
            Err(error) => {
                errors.push(AppError::AnalysisInvariant(error));
                continue;
            }
        };
        for finding in findings {
            errors.push(AppError::Validation(format!(
                "{}: {finding}",
                module.diagnostic_label()
            )));
        }
        let signatures = carina_core::module_resolver::ResolvedModuleSignatures::default();
        let bindings = carina_core::binding_index::BindingIndex::from_parsed_with_upstream_exports_and_module_signatures_in_session(
            &parsed, ctx.schemas(), None, &signatures, config,
        );
        errors.extend(
            validation::attribute_param_ref_findings(&parsed.attribute_params, &bindings)
                .into_iter()
                .map(|finding| AppError::ParameterReference {
                    prefix: Some(module.diagnostic_label().to_string()),
                    finding: Box::new(finding),
                }),
        );
    }
    errors
}

/// Validate references inside every imported module before substituting call
/// arguments. At this stage `BindingIndex` can use each argument's declaration
/// as the source type, so diagnostics belong to the module definition rather
/// than to whichever caller value happened to be expanded into it.
pub(crate) fn validate_module_internal_ref_types(
    full: &FullValidation,
    ctx: &WiringContext,
    module_walk: &ModuleWalk,
    config: &ValidationProviderCatalog<'_>,
    warnings: &mut Vec<carina_core::parser::ParseWarning>,
    errors: &mut validation::ConversionValidation<AppError>,
) {
    for module in module_walk.iter() {
        let Ok(mut template) = module.loaded().preflight() else {
            // The module placement pass retains the loader rejection with its
            // import path. A rejected module cannot mint preflight authority.
            continue;
        };
        let parsed = template.parsed();
        let prefix = module.diagnostic_label().to_string();
        let configuration = carina_core::config_loader::load_buffer_configuration(
            parsed,
            ctx.schemas(),
            config.catalog(),
            carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
        );
        let expression_report = configuration.judged().report();
        errors.extend(
            carina_core::parser::check_function_body_reference_scope(configuration.parsed())
                .into_iter()
                .map(|error| AppError::Parse(Box::new(error))),
        );
        let declaration_findings = match expression_report.slot_admission() {
            Ok(report) => report.findings(),
            Err(_) => expression_report.inference_findings(),
        };
        errors.extend(
            declaration_findings
                .iter()
                .cloned()
                .map(|finding| AppError::ExpressionType(Box::new(finding))),
        );
        // Module expansion retains the established diagnostic for malformed
        // declarations. This pass only needs successful resolution so valid
        // dotted argument types can act as sources before expansion.
        let findings = match template.resolve_type_exprs(config) {
            Ok(findings) => findings,
            Err(error) => {
                errors.push(AppError::AnalysisInvariant(error));
                continue;
            }
        };
        if !findings.is_empty() {
            // The module resolver owns declaration errors, including their
            // declaration range. This preflight cannot compare references
            // until those declarations resolve. Deferrals are already retained
            // in the shared session on either outcome.
            continue;
        }

        let configuration = template.judge(ctx.schemas(), config.catalog());
        let parsed = configuration.judged().parsed();
        let imported = parsed.module_signatures(module.module_path(), config.catalog());
        let bindings = parsed.binding_index_in_session(None, &imported, config);
        let mut sink = ValidationReportSink {
            errors: Vec::new(),
            warnings: Vec::new(),
        };
        if let Err(error) = validation::resource_reference_preflight_findings_in(
            errors,
            &configuration,
            &bindings,
            &mut sink,
            validation::FindingSubject::Module(prefix.clone()),
        ) {
            errors.push(AppError::AnalysisInvariant(error));
        }
        errors.extend(sink.errors);
        warnings.extend(sink.warnings);
        for parameter in configuration.judged().parsed().attribute_params {
            let parameters = std::slice::from_ref(parameter);
            let values = validation::query_attribute_value_findings(parameters, config);
            let references = validation::attribute_param_ref_findings(parameters, &bindings);
            if references.is_empty() {
                let values = complete_boundary_findings(
                    full,
                    values,
                    errors,
                    validation::FindingSubject::Module(prefix.clone()),
                );
                errors.extend(values.into_iter().map(|finding| AppError::ParameterValue {
                    prefix: Some(prefix.clone()),
                    finding: Box::new(finding),
                }));
            } else {
                errors.extend(
                    references
                        .into_iter()
                        .map(|finding| AppError::ParameterReference {
                            prefix: Some(prefix.clone()),
                            finding: Box::new(finding),
                        }),
                );
            }
        }
    }
}

/// Reject providers in every recursively loaded module and preserve each
/// module's import path in the resulting user-facing diagnostic. The module
/// directory unit deliberately includes imported-but-uncalled nested modules,
/// matching the duplicate and attribute-type validation policy from
/// #3711/#3714. The resolver retains its own expansion-phase backstop for
/// callers that bypass this validation walk.
pub(crate) fn validate_no_provider_in_modules(module_walk: &ModuleWalk) -> Vec<AppError> {
    let mut errors = Vec::new();
    for module in module_walk.iter() {
        if let Err(message) = validation::validate_no_provider_in_module(module.loaded().parsed()) {
            errors.push(AppError::Validation(format!(
                "{}: {message}",
                module.diagnostic_label()
            )));
        }
    }
    errors
}

/// Reject state blocks in every recursively loaded module and preserve each
/// module's import path in the resulting user-facing diagnostic. The module
/// directory unit deliberately includes imported-but-uncalled nested modules,
/// matching the provider validation policy. The resolver retains its own
/// expansion-phase backstop for callers that bypass this validation walk.
pub(crate) fn validate_no_state_blocks_in_modules(module_walk: &ModuleWalk) -> Vec<AppError> {
    let mut errors = Vec::new();
    for module in module_walk.iter() {
        if let Err(message) =
            validation::validate_no_state_blocks_in_module(module.loaded().parsed())
        {
            errors.push(AppError::Validation(format!(
                "{}: {message}",
                module.diagnostic_label()
            )));
        }
    }
    errors
}

/// Reject backend blocks in every recursively loaded module and preserve each
/// module's import path in the resulting user-facing diagnostic. The resolver
/// retains its own expansion-phase backstop for callers that bypass this
/// validation walk.
pub(crate) fn validate_no_backend_in_modules(module_walk: &ModuleWalk) -> Vec<AppError> {
    let mut errors = Vec::new();
    for module in module_walk.iter() {
        if let Err(message) = validation::validate_no_backend_in_module(module.loaded().parsed()) {
            errors.push(AppError::Validation(format!(
                "{}: {message}",
                module.diagnostic_label()
            )));
        }
    }
    errors
}

/// Reject upstream state declarations in every recursively loaded module and
/// preserve each module's import path in the resulting user-facing diagnostic.
/// The resolver retains its own expansion-phase backstop for callers that
/// bypass this validation walk.
pub(crate) fn validate_no_upstream_states_in_modules(module_walk: &ModuleWalk) -> Vec<AppError> {
    let mut errors = Vec::new();
    for module in module_walk.iter() {
        if let Err(message) =
            validation::validate_no_upstream_states_in_module(module.loaded().parsed())
        {
            errors.push(AppError::Validation(format!(
                "{}: {message}",
                module.diagnostic_label()
            )));
        }
    }
    errors
}

/// Reject exports blocks in every recursively loaded module and preserve each
/// module's import path in the resulting user-facing diagnostic. The resolver
/// retains its own expansion-phase backstop for callers that bypass this
/// validation walk.
pub(crate) fn validate_no_exports_in_modules(module_walk: &ModuleWalk) -> Vec<AppError> {
    let mut errors = Vec::new();
    for module in module_walk.iter() {
        if let Err(message) = validation::validate_no_exports_in_module(module.loaded().parsed()) {
            errors.push(AppError::Validation(format!(
                "{}: {message}",
                module.diagnostic_label()
            )));
        }
    }
    errors
}

pub(crate) async fn get_provider_with_ctx(
    ctx: &WiringContext,
    configs: &ResolvedProviderConfigs,
    progress_sink: ProgressSink,
    plan: &provider_mod::ProviderPlan,
) -> Result<ProviderRouter, AppError> {
    build_provider_router(ctx, configs, progress_sink, plan).await
}

pub(crate) async fn get_read_only_provider_with_ctx(
    ctx: &WiringContext,
    configs: &ReadOnlyProviderConfigs,
    progress_sink: ProgressSink,
    plan: &provider_mod::ProviderPlan,
) -> Result<ProviderRouter, AppError> {
    build_provider_router(ctx, configs, progress_sink, plan).await
}

async fn build_provider_router<C: ProviderConfigurations>(
    ctx: &WiringContext,
    configs: &C,
    progress_sink: ProgressSink,
    plan: &provider_mod::ProviderPlan,
) -> Result<ProviderRouter, AppError> {
    let color_mode = ctx.runtime().color_mode();
    let mut router = ProviderRouter::new();

    // Two-pass build so named instances can reuse the kind's factory.
    // Pass 1 handles every default instance (top-level `provider <kind>`
    // blocks). Pass 2 handles each named instance (`let <name> = provider
    // <kind> { ... }`), reusing the same context factory.
    for provider_config in configs
        .configurations()
        .iter()
        .filter(|config| config.is_default())
    {
        instantiate_provider_into_router(
            ctx,
            &mut router,
            provider_config,
            None,
            progress_sink,
            plan,
        )
        .await?;
    }

    for provider_config in configs
        .configurations()
        .iter()
        .filter(|config| !config.is_default())
    {
        let inherited_source = kind_default_source(configs, provider_config.name());
        instantiate_provider_into_router(
            ctx,
            &mut router,
            provider_config,
            inherited_source,
            progress_sink,
            plan,
        )
        .await?;
    }

    if router.is_empty()
        && let Some(builtin_mock) = ctx.builtin_mock()
    {
        // The implicit built-in remains compatible with legacy providerless
        // state while also owning the explicit `mock.*` addresses used by new
        // fixtures and configurations.
        progress_sink.line("Using mock provider".cyan(color_mode));
        router.add_provider(
            BUILTIN_PROVIDER_NAME.to_string(),
            provider_mod::ProviderBoundary::initialize(&empty_construction(
                builtin_mock,
                &provider_mod::ProviderInstanceKey::new(BUILTIN_PROVIDER_NAME, None),
                plan,
            )?)
            .await?,
        );
        router.add_provider(
            String::new(),
            provider_mod::ProviderBoundary::initialize(&empty_construction(
                builtin_mock,
                &provider_mod::ProviderInstanceKey::new("", None),
                plan,
            )?)
            .await?,
        );
    }

    Ok(router)
}

/// Look up the `source` declared on the kind's default instance for a
/// given kind name. Named instances inherit `source` from the kind's
/// default — the parser rejects `source` on `let <name> = provider
/// <kind>` — so this is the only way to get the source URL while
/// processing a named instance's wiring.
fn kind_default_source<'a, C: ProviderConfigurations>(
    configs: &'a C,
    kind: &str,
) -> Option<&'a ProviderSource> {
    configs
        .configurations()
        .iter()
        .find(|config| config.is_default() && config.name() == kind)
        .and_then(|config| config.source())
}

/// Prepare the default instance used by implicit backend operations.
///
/// Both state-bucket bootstrap and deletion route through this typed seam, so
/// neither can recover an attribute map from `parsed.providers`. Providers
/// without a declared block use admitted empty configuration.
pub(crate) fn prepare_default_provider_construction<'a, C: ProviderConfigurations>(
    factory: &'a dyn ProviderFactory,
    provider_name: &str,
    configs: &C,
    plan: &provider_mod::ProviderPlan,
) -> Result<
    carina_core::validation::admission::configuration::provider::ProviderConstruction<'a>,
    carina_core::executor::ProviderConfigPreparationError,
> {
    let config = configs.provider_or_implicit(provider_name);
    carina_core::validation::admission::configuration::provider::default_construction(
        factory,
        config.as_ref(),
        plan,
    )
}

/// Format the "Using <provider>" announcement emitted by both the
/// default-instance and named-instance wiring paths (carina#3067).
///
/// One helper, one shape — the rule is that there is no other place
/// in the codebase that builds this line.
///
/// - `kind` is the kind name (`aws`, `awscc`) — what the user writes
///   in `provider <kind> {}` and routes to via `directives.provider`.
///   Use `ProviderFactory::name()`, not `display_name()`.
/// - `region = None` omits the region from the rendered line.
/// - `binding = None` is the kind's default instance and is rendered
///   as `instance=default`. Explicit, not omitted: the omission is
///   exactly what made the old shape ambiguous.
/// - `source = None` is omitted from the rendered line. Default instances
///   use their own configured source; named instances inherit the kind
///   default's source.
fn format_provider_using_line(
    kind: &str,
    region: Option<&str>,
    binding: Option<&str>,
    source: Option<&ProviderSource>,
) -> String {
    let instance = binding.unwrap_or("default");
    let region = region
        .map(|region| format!("region: {region}, "))
        .unwrap_or_default();
    match source {
        Some(src) => format!("Using {kind} ({region}instance={instance}, source: {src})"),
        None => format!("Using {kind} ({region}instance={instance})"),
    }
}

/// Register a single provider instance into `router`. The config's binding
/// determines whether this is the kind's default or a named instance.
///
/// Every instance is constructed from the factory retained by `ctx`; provider
/// artifacts are resolved exactly once before the context is built.
async fn instantiate_provider_into_router(
    ctx: &WiringContext,
    router: &mut ProviderRouter,
    provider_config: &dyn ProviderConfiguration,
    inherited_source: Option<&ProviderSource>,
    progress_sink: ProgressSink,
    plan: &provider_mod::ProviderPlan,
) -> Result<(), AppError> {
    let color_mode = ctx.runtime().color_mode();
    let binding = provider_config.binding();
    if let Some(factory) = ctx.configuration_factory(provider_config.name()) {
        let construction = prepare_provider_construction(factory, provider_config, plan)?;
        let config = construction.session().configuration();
        let displayed_source = provider_config.source().or(inherited_source);
        let provider = provider_mod::ProviderBoundary::initialize(&construction)
            .await
            .map_err(|e| e.for_provider(provider_config.name().to_string()))?;
        let announcement = if ctx.builtin_mock().is_some()
            && factory.name() == BUILTIN_PROVIDER_NAME
        {
            "Using mock provider".to_owned()
        } else {
            format_provider_using_line(factory.name(), config.region(), binding, displayed_source)
        };
        progress_sink.line(announcement.cyan(color_mode));
        router.add_provider_instance(
            provider_mod::ProviderInstanceKey::new(
                provider_config.name(),
                binding.map(str::to_owned),
            ),
            provider,
        );
    } else if let Some(message) = missing_provider_message(provider_config, inherited_source) {
        eprintln!("{}", message.red(color_mode));
    }
    Ok(())
}

fn missing_provider_message(
    provider_config: &dyn ProviderConfiguration,
    inherited_source: Option<&ProviderSource>,
) -> Option<String> {
    if provider_config.name().is_empty() {
        return None;
    }

    Some(match provider_config.binding() {
        Some(name) => format!(
            "Named provider instance '{}' (kind '{}') cannot be loaded \
             because the kind's default instance is unavailable.",
            name,
            provider_config.name()
        ),
        // A source-backed default that failed to load was already reported at
        // the single factory-load boundary, so do not replace that diagnostic.
        None if provider_config.source().is_some() || inherited_source.is_some() => return None,
        None => format!(
            "Provider '{}' requires 'source' and 'version' attributes.",
            provider_config.name()
        ),
    })
}

fn source_provider_kind_mismatch_from_load_error(
    source: &ProviderSource,
    error: &carina_provider_resolver::ProviderArtifactLoadError<
        carina_plugin_host::WasmProviderLoadError,
    >,
) -> Option<AppError> {
    if let Some((configured, expected)) = error
        .identity_error()
        .and_then(|identity| identity.name_mismatch())
    {
        return Some(AppError::SourceProviderTrustMismatch {
            configured: configured.to_string(),
            expected: expected.to_string(),
            provider_source: source.to_string(),
        });
    }

    match error.loader_error()? {
        carina_plugin_host::WasmProviderLoadError::ProviderNameMismatch {
            configured,
            reported,
        } => Some(AppError::SourceProviderKindMismatch {
            configured: configured.to_string(),
            loaded: reported.clone(),
            provider_source: source.to_string(),
        }),
        carina_plugin_host::WasmProviderLoadError::PrecompiledDeserialization(_)
        | carina_plugin_host::WasmProviderLoadError::EgressDeclaration(_)
        | carina_plugin_host::WasmProviderLoadError::EgressLock(_)
        | carina_plugin_host::WasmProviderLoadError::EgressConsent(_)
        | carina_plugin_host::WasmProviderLoadError::CredentialDeclaration(_)
        | carina_plugin_host::WasmProviderLoadError::CredentialAgreement(_)
        | carina_plugin_host::WasmProviderLoadError::CredentialConsent(_)
        | carina_plugin_host::WasmProviderLoadError::CredentialLock(_)
        | carina_plugin_host::WasmProviderLoadError::Instantiation(_)
        | carina_plugin_host::WasmProviderLoadError::AwsCredentials(_)
        | carina_plugin_host::WasmProviderLoadError::AwsCredentialsImportMissing
        | carina_plugin_host::WasmProviderLoadError::AwsCredentialsRequired
        | carina_plugin_host::WasmProviderLoadError::Metadata(..)
        | carina_plugin_host::WasmProviderLoadError::Other(_) => None,
    }
}

fn take_unverified_official_load_error<E>(
    error: carina_provider_resolver::ProviderArtifactLoadError<E>,
) -> Result<
    carina_provider_resolver::UnverifiedOfficialProviderError,
    carina_provider_resolver::ProviderArtifactLoadError<E>,
> {
    if error
        .identity_error()
        .and_then(|identity| identity.unverified_official())
        .is_none()
    {
        return Err(error);
    }

    let identity = error
        .into_identity_error()
        .unwrap_or_else(|_| unreachable!("the load error was checked as an identity failure"));
    Ok(identity
        .into_unverified_official()
        .unwrap_or_else(|_| unreachable!("the identity failure was checked as unverified")))
}

/// Construct saved-plan providers only from verified recorded configuration.
pub(crate) async fn create_providers_from_configs_with_ctx<S>(
    ctx: &WiringContext,
    inputs: &crate::commands::apply::saved_plan::VerifiedSavedPlanProviderInputs<S>,
    plan: &provider_mod::ProviderPlan,
) -> Result<ProviderRouter, AppError> {
    build_provider_router(ctx, inputs.configs(), ProgressSink::Human, plan).await
}

/// Reproduce plan-time normalization using verified recorded configuration.
pub(crate) async fn create_normalizers_from_configs_with_ctx<S>(
    ctx: &WiringContext,
    inputs: &crate::commands::apply::saved_plan::VerifiedSavedPlanProviderInputs<S>,
    plan: &provider_mod::ProviderPlan,
) -> Result<NormalizerRouter, AppError> {
    let mut router = NormalizerRouter::new();

    for config in inputs.configs().iter() {
        if let Some(factory) = provider_mod::find_factory(ctx.factories(), config.name()) {
            let construction = prepare_provider_construction(factory, config, plan)?;
            router.add_initialized_normalizer(
                provider_mod::ProviderBoundary::initialize_normalizer(&construction).await?,
            );
        }
    }

    if let Some(builtin_mock) = ctx.builtin_mock() {
        let factory = builtin_mock.create_normalizer();
        let construction = empty_construction(
            &factory,
            &provider_mod::ProviderInstanceKey::new(BUILTIN_PROVIDER_NAME, None),
            plan,
        )?;
        router.add_initialized_normalizer(
            provider_mod::ProviderBoundary::initialize_normalizer(&construction).await?,
        );
    }
    Ok(router)
}

/// The expanded children that are safe to re-read from the provider —
/// `new_child_ids` minus any child that is a `moved` block `to` target
/// (carina#3141). [`RefreshableChildIds::select`] also excludes children
/// already owned by the typed orphan collection.
///
/// This is a newtype, not a bare `HashSet<ResourceId>`, on purpose. The
/// plan path and the apply path must refresh *exactly this set* and not
/// the wider `new_child_ids`; if both were `HashSet<ResourceId>` a
/// caller could `new_child_ids.contains(...)` by mistake and the
/// moved-exclusion would silently not apply (the recurring
/// "unit-test path ≠ apply path" parity hazard). The only way to obtain
/// the refresh iterator is [`RefreshableChildIds::select`], which
/// `new_child_ids` does not have — so a path that filters by the wrong
/// set is a *compile error*, not a runtime divergence. See the
/// "Residual structural risk" section of
/// notes/specs/2026-05-18-moved-into-loop-expansion-refresh-design.md.
#[derive(Debug, Clone, Default)]
pub struct RefreshableChildIds(HashSet<ResourceId>);

impl RefreshableChildIds {
    /// From a resource slice, yield exactly the resources that should be
    /// re-read from the provider after a deferred-for expansion: the
    /// expanded children that are not `moved` targets and are not already
    /// owned as typed orphans. Both the plan and apply child-refresh sites
    /// must build their refresh iterator through this method — there is no
    /// other constructor for the refresh set, which is what makes the
    /// plan/apply parity a type-level invariant rather than a reviewer's
    /// responsibility.
    pub fn select<'a>(
        &'a self,
        resources: &'a [Resource],
        orphans: &'a Orphans,
    ) -> impl Iterator<Item = &'a Resource> {
        resources
            .iter()
            .filter(move |r| self.0.contains(&r.id) && !orphans.contains_key(&r.id))
    }

    /// Test/inspection accessor: is this id in the refreshable set?
    pub fn contains(&self, id: &ResourceId) -> bool {
        self.0.contains(id)
    }

    /// Test/inspection accessor: number of refreshable children.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Test/inspection accessor: are there no refreshable children?
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// State and metadata maps that have crossed the shared address-reconciliation
/// boundary.
#[derive(Clone)]
pub(crate) struct AddressedState {
    refresh_rows: RefreshRows,
    managed_current: HashMap<ResourceId, Current>,
    orphans: Orphans,
    saved_attrs: LiftedSavedAttrs,
    prev_explicit: HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    moved_pairs: ResolvedMovePairs,
}

pub(crate) struct AddressedStateParts {
    pub managed_current: HashMap<ResourceId, Current>,
    pub orphans: Orphans,
    pub saved_attrs: LiftedSavedAttrs,
}

impl AddressedState {
    #[cfg(test)]
    pub(crate) fn moved_pairs(&self) -> &[(ResolvedResourceId, ResolvedResourceId)] {
        self.moved_pairs.as_slice()
    }

    pub(crate) fn projected_state<'state>(
        &self,
        state_file: Option<&'state StateFile>,
    ) -> ProjectedStateRead<'state> {
        ProjectedStateRead::from_pairs(state_file, &self.moved_pairs)
    }

    pub(crate) fn into_parts(self) -> AddressedStateParts {
        AddressedStateParts {
            managed_current: self.managed_current,
            orphans: self.orphans,
            saved_attrs: self.saved_attrs,
        }
    }
}

/// Persisted-state reads projected from each desired address back to the row
/// that owned it before address reconciliation.
///
/// Construction is confined to the detected/addressed move pipeline. Later
/// desired-resource consumers receive this view instead of a raw
/// [`StateFile`], so name overrides and other row metadata cannot accidentally
/// be looked up at a freshly moved target.
pub(crate) struct ProjectedStateRead<'state> {
    state_file: Option<&'state StateFile>,
    source_by_target: HashMap<ResourceId, ResolvedResourceId>,
    target_by_source: HashMap<ResourceId, ResolvedResourceId>,
}

impl<'state> ProjectedStateRead<'state> {
    fn from_moves(state_file: Option<&'state StateFile>, moves: &[ResolvedMove]) -> Self {
        Self::from_edges(
            state_file,
            moves
                .iter()
                .map(|resolved_move| (resolved_move.from(), resolved_move.to())),
        )
    }

    pub(crate) fn from_pairs(
        state_file: Option<&'state StateFile>,
        moved_pairs: &[(ResolvedResourceId, ResolvedResourceId)],
    ) -> Self {
        Self::from_edges(state_file, moved_pairs.iter().map(|(from, to)| (from, to)))
    }

    fn from_edges<'edge>(
        state_file: Option<&'state StateFile>,
        edges: impl IntoIterator<Item = (&'edge ResolvedResourceId, &'edge ResolvedResourceId)>,
    ) -> Self {
        let mut source_by_target = HashMap::new();
        for (from, to) in edges {
            let source = source_by_target
                .remove(from.as_inner())
                .unwrap_or_else(|| from.clone());
            source_by_target.insert(to.as_inner().clone(), source);
        }
        let target_by_source = source_by_target
            .iter()
            .map(|(target, source)| {
                (
                    source.as_inner().clone(),
                    ResolvedResourceId::new(target.clone()),
                )
            })
            .collect();
        Self {
            state_file,
            source_by_target,
            target_by_source,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_unmoved(state_file: Option<&'state StateFile>) -> Self {
        Self::from_pairs(state_file, &[])
    }

    fn source_for<'a>(&'a self, desired: &'a ResourceId) -> &'a ResourceId {
        self.source_by_target
            .get(desired)
            .map_or(desired, ResolvedResourceId::as_inner)
    }

    fn build_current(&self, desired: &ResourceId) -> (ResourceId, Current) {
        let source = self.source_for(desired).clone();
        let current = self
            .state_file
            .map(|state_file| state_file.build_state_for_resource(&source))
            .unwrap_or_else(|| Current::absent(source.clone()));
        (source, current)
    }

    fn saved_dependency_bindings(
        &self,
        resources: &[Resource],
    ) -> HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies> {
        let Some(state_file) = self.state_file else {
            return HashMap::new();
        };
        resources
            .iter()
            .filter_map(|resource| {
                let state = state_file.find_resource_for_id(self.source_for(&resource.id))?;
                (!state.dependency_bindings.is_empty())
                    .then(|| (resource.id.clone(), state.dependency_bindings.clone()))
            })
            .collect()
    }

    fn persisted_resource_ids(&self, resources: &[Resource]) -> HashSet<ResourceId> {
        resources
            .iter()
            .map(|resource| self.source_for(&resource.id).clone())
            .collect()
    }

    pub(crate) fn build_directives(&self) -> HashMap<ResourceId, PersistedDirectives> {
        let Some(state_file) = self.state_file else {
            return HashMap::new();
        };
        state_file
            .resources()
            .iter()
            .map(|row| {
                let source = resolved_state_row_id(row, row.directives.provider_instance.clone());
                let id = self
                    .target_by_source
                    .get(source.as_inner())
                    .map_or_else(|| source.into_inner(), |target| target.as_inner().clone());
                (id, row.directives.clone())
            })
            .collect()
    }

    fn restore_partial_read_markers(&self, states: &mut provider_mod::StateTransformMap) {
        for (desired, current) in states.iter_mut() {
            if !current.exists {
                current.partial_read = None;
                continue;
            }
            let marker = self
                .state_file
                .and_then(|state_file| state_file.find_resource_for_id(self.source_for(desired)))
                .and_then(carina_state::ResourceState::partial_read)
                .cloned();
            if let Some(marker) = marker {
                let (pending, mut missing_attributes) = marker.into_parts();
                missing_attributes.retain(|attribute| !current.attributes.contains_key(attribute));
                current.partial_read = PartialReadMarker::new(pending, missing_attributes);
            }
        }
    }
}

impl NameOverrideSource for ProjectedStateRead<'_> {
    fn name_override_origin(&self, resource_id: &ResourceId) -> ResourceId {
        self.source_for(resource_id).clone()
    }

    fn name_overrides_for(
        &self,
        resource_id: &ResourceId,
    ) -> Option<&HashMap<String, NameOverride>> {
        self.state_file?
            .name_overrides_for(self.source_for(resource_id))
    }
}

#[derive(Clone, Copy)]
enum MoveOverlapPolicy {
    ComposeForward,
    RejectOverlap,
}

fn updated_move_pairs(
    moved_pairs: &ResolvedMovePairs,
    resolved_move: &ResolvedMove,
    policy: MoveOverlapPolicy,
) -> Result<ResolvedMovePairs, AppError> {
    let mut updated = moved_pairs.clone();
    let result = match policy {
        MoveOverlapPolicy::ComposeForward => updated.compose_forward(resolved_move.clone()),
        MoveOverlapPolicy::RejectOverlap => updated.append_rejecting_overlap(resolved_move.clone()),
    };
    result.map_err(|error| {
        let (from, to, existing_from, existing_to) = error.into_parts();
        AppError::DetectedMoveConflict {
            from: Box::new(from),
            to: Box::new(to),
            existing_from: Box::new(existing_from),
            existing_to: Box::new(existing_to),
        }
    })?;
    Ok(updated)
}

fn apply_detected_resource_moves(
    addressed: &mut AddressedState,
    moves: Vec<ResolvedMove>,
    state_file: Option<&StateFile>,
    overlap_policy: MoveOverlapPolicy,
) -> Result<(), AppError> {
    for resolved_move in moves {
        let updated_pairs =
            updated_move_pairs(&addressed.moved_pairs, &resolved_move, overlap_policy)?;
        let authority = resolved_move.authority();
        let transfer = promote_orphan_or_move_current_state(
            &mut addressed.managed_current,
            &mut addressed.orphans,
            &authority,
            state_file,
        )?;
        match transfer {
            MoveTransferOutcome::Transferred | MoveTransferOutcome::SourceHasNoCurrentInstance => {}
            MoveTransferOutcome::NotLoaded => {
                return Err(AppError::MoveSourceNotLoaded {
                    from: Box::new(resolved_move.from().clone()),
                    to: Box::new(resolved_move.to().clone()),
                });
            }
        }
        if let Some(keys) = addressed.prev_explicit.remove(authority.from()) {
            addressed.prev_explicit.insert(authority.to().clone(), keys);
        }
        addressed
            .saved_attrs
            .remap_resource_id(authority.from(), authority.to().clone());
        addressed.moved_pairs = updated_pairs;
    }
    Ok(())
}

/// Automatic moves detected once from the persisted pre-refresh view.
///
/// Its borrowed projection drives every phase-1 state read. The value itself
/// is then consumed by address reconciliation, which applies those exact
/// moves rather than running the detectors again.
struct DetectedAutomaticMoves {
    moves: Vec<ResolvedMove>,
}

impl DetectedAutomaticMoves {
    fn from_moves(moves: Vec<ResolvedMove>) -> Self {
        Self { moves }
    }

    fn state_read_projection<'state>(
        &self,
        state_file: Option<&'state StateFile>,
    ) -> ProjectedStateRead<'state> {
        ProjectedStateRead::from_moves(state_file, &self.moves)
    }

    fn into_moves(self) -> Vec<ResolvedMove> {
        self.moves
    }

    fn apply_after_explicit(
        self,
        addressed: &mut AddressedState,
        state_file: Option<&StateFile>,
    ) -> Result<(), AppError> {
        // Phase-1 reads were projected before explicit moves were materialized.
        // Refusing overlap here prevents an explicit -> detected chain from
        // applying state different from the source snapshot phase 1 read.
        apply_detected_resource_moves(
            addressed,
            self.into_moves(),
            state_file,
            MoveOverlapPolicy::RejectOverlap,
        )
    }
}

/// I/O-free state derived from the identity-reconciled configuration/state
/// view before managed and data-source refreshes run.
///
/// A caller must choose one of two typed transitions before it can obtain a
/// prepared expansion value:
///
/// - [`DeferredForExpansionPrelude::detect_moves`] followed by
///   [`ProjectedDeferredForExpansionPrelude::reconcile_addresses`] for
///   planning/apply views, which applies explicit moves and detected
///   anonymous-address moves;
/// - [`DeferredForExpansionPrelude::preserve_addresses`] for `state refresh`,
///   which must refresh the rows at their persisted addresses without applying
///   pending configuration transitions.
///
/// The transitions produce distinct prepared types: canonical plan/apply
/// expansion requires refreshed prefix information, while address-preserving
/// state refresh can expand only its raw parsed file. A future caller cannot
/// silently choose the wrong behavior with a flag or an empty metadata map.
pub struct DeferredForExpansionPrelude<'state> {
    prepared_rows: PreparedRows,
    preserved_move_scope: AddressedMoves,
    state_file: &'state Option<StateFile>,
    sorted_resources: Vec<Resource>,
    saved_attrs: LiftedSavedAttrs,
    prev_explicit: HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    wait_aliases: Vec<WaitAliasSpec>,
}

/// Deferred-expansion prelude after automatic moves have been detected from
/// its owned resource order. Every projected phase-1 read and the eventual
/// address transition use this same value.
pub(crate) struct DetectedDeferredForExpansionPrelude<'state> {
    prelude: DeferredForExpansionPrelude<'state>,
    automatic_moves: DetectedAutomaticMoves,
}

/// Saved-plan move origins that this pre-expansion pipeline will replay.
///
/// A saved Move absent from this set was detected only after plan preparation;
/// its saved current snapshot must remain at the final address because secret
/// verification does not run the late detector.
pub(crate) struct SavedPlanReplayMoves {
    automatic_origins: HashSet<ResourceId>,
    explicit_origins: HashSet<ResourceId>,
}

impl SavedPlanReplayMoves {
    pub(crate) fn replays_origin(&self, origin: &ResourceId) -> bool {
        self.automatic_origins.contains(origin) || self.explicit_origins.contains(origin)
    }

    pub(crate) fn replays_as_explicit_move(&self, origin: &ResourceId) -> bool {
        self.explicit_origins.contains(origin)
    }

    #[cfg(test)]
    pub(crate) fn for_test_automatic(origins: impl IntoIterator<Item = ResourceId>) -> Self {
        Self {
            automatic_origins: origins.into_iter().collect(),
            explicit_origins: HashSet::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_explicit(origins: impl IntoIterator<Item = ResourceId>) -> Self {
        Self {
            automatic_origins: HashSet::new(),
            explicit_origins: origins.into_iter().collect(),
        }
    }
}

/// Phase-1 state bound by value to the exact detected-move handle that
/// projected its reads and orphan selection.
pub(crate) struct ProjectedDeferredForExpansionPrelude<'state> {
    detected: DetectedDeferredForExpansionPrelude<'state>,
    managed_current: HashMap<ResourceId, Current>,
    orphans: Orphans,
    already_refreshed: HashSet<ResourceId>,
}

/// State snapshots for the address-preserving `state refresh` transition.
/// Deliberately excludes move/rename inputs: that operation is not authorized
/// to change state-row ownership.
pub struct PreserveDeferredForExpansionInputs {
    pub managed_current: HashMap<ResourceId, Current>,
    pub orphans: Orphans,
    pub already_refreshed: HashSet<ResourceId>,
}

impl<'state> DeferredForExpansionPrelude<'state> {
    /// Build every state/config-derived input used by deferred `for`
    /// expansion. Call this after prefix/module/anonymous identity
    /// reconciliation has produced the state view the plan pipeline uses.
    pub(crate) fn new<E>(
        resources: &CanonicalResourcePair<E>,
        removed: &ResolvedRemovedClaims,
        state_file: &'state Option<StateFile>,
        schemas: &SchemaRegistry,
    ) -> Result<Self, AppError> {
        Self::from_sorted_resources(
            resources.parsed(),
            resources.sorted_resources().map_err(AppError::Validation)?,
            removed,
            state_file,
            schemas,
        )
    }

    /// Build the same prelude for `state refresh`, whose parsed configuration
    /// intentionally remains outside the planning-only canonical pair and
    /// crosses the address-preserving transition below.
    pub fn new_for_state_refresh<E>(
        parsed: &ExpandedFile<E>,
        removed: &ResolvedRemovedClaims,
        state_file: &'state Option<StateFile>,
        schemas: &SchemaRegistry,
    ) -> Result<Self, AppError> {
        let sorted_resources =
            sort_resources_by_dependencies(&parsed.resources).map_err(AppError::Validation)?;
        Self::from_sorted_resources(parsed, sorted_resources, removed, state_file, schemas)
    }

    #[cfg(test)]
    fn new_for_test<E>(
        parsed: &ExpandedFile<E>,
        state_file: &'state Option<StateFile>,
        schemas: &SchemaRegistry,
    ) -> Result<Self, AppError> {
        Self::new_for_state_refresh(
            parsed,
            &ResolvedRemovedClaims::resolve(&parsed.state_blocks, state_file.as_ref()),
            state_file,
            schemas,
        )
    }

    fn from_sorted_resources<E>(
        parsed: &ExpandedFile<E>,
        sorted_resources: Vec<Resource>,
        removed: &ResolvedRemovedClaims,
        state_file: &'state Option<StateFile>,
        schemas: &SchemaRegistry,
    ) -> Result<Self, AppError> {
        Ok(Self {
            prepared_rows: PreparedRows::from_state(state_file.as_ref(), removed),
            preserved_move_scope: AddressedMoves::preserve_addresses(&parsed.state_blocks),
            state_file,
            sorted_resources,
            saved_attrs: state_file
                .as_ref()
                .map(StateFile::build_saved_attrs)
                .unwrap_or_default()
                .lift(schemas),
            prev_explicit: state_file
                .as_ref()
                .map(StateFile::build_explicit)
                .unwrap_or_default(),
            wait_aliases: parsed
                .wait_bindings
                .iter()
                .map(WaitAliasSpec::from)
                .collect(),
        })
    }

    pub(crate) fn prepared_rows(&self) -> &PreparedRows {
        &self.prepared_rows
    }

    pub fn sorted_resources(&self) -> &[Resource] {
        &self.sorted_resources
    }

    pub fn saved_attrs(&self) -> &LiftedSavedAttrs {
        &self.saved_attrs
    }

    pub fn prev_explicit(&self) -> &HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView> {
        &self.prev_explicit
    }

    pub fn wait_aliases(&self) -> &[WaitAliasSpec] {
        &self.wait_aliases
    }

    /// Read/delete identity comparison consumes only construction attributes.
    /// The temporary overlay preserves authored defaults and never escapes as
    /// a raw configuration that could authorize desired dispatch.
    pub(crate) fn detect_moves_for_read_only(
        self,
        ctx: &WiringContext,
        comparison_provider: &ProviderRouter,
        data_sources: &[DataSource],
        configs: &ReadOnlyProviderConfigs,
        authored: &[ExpandedProviderConfig],
        claims: &StateBlockClaims,
    ) -> Result<DetectedDeferredForExpansionPrelude<'state>, AppError> {
        let mut identity = authored.to_vec();
        for provider in &mut identity {
            if let Some(config) = configs.configurations().iter().find(|config| {
                config.name() == provider.name && config.binding() == provider.binding.as_deref()
            }) {
                provider.attributes = config
                    .attributes()
                    .iter()
                    .map(|(key, value)| {
                        (
                            key.clone(),
                            carina_core::parser::ProviderConfigValue::Resolved(value.clone()),
                        )
                    })
                    .collect();
            }
        }
        self.detect_moves(ctx, comparison_provider, data_sources, &identity, claims)
    }

    pub(crate) fn detect_moves(
        self,
        ctx: &WiringContext,
        comparison_provider: &ProviderRouter,
        data_sources: &[DataSource],
        providers: &[ExpandedProviderConfig],
        claims: &StateBlockClaims,
    ) -> Result<DetectedDeferredForExpansionPrelude<'state>, AppError> {
        let moves = if let Some(state_file) = self.state_file.as_ref() {
            let state_view =
                AnonymousReconciliationStateView::new(ctx, state_file, &[], &self.sorted_resources);
            let mut moves = detect_legacy_loop_moves_with_ctx(
                ctx,
                comparison_provider,
                &self.sorted_resources,
                &state_view,
                claims,
                &[],
            )?;
            let projected_pairs = moves
                .iter()
                .map(|resolved_move| (resolved_move.from().clone(), resolved_move.to().clone()))
                .collect::<Vec<_>>();
            let state_view = AnonymousReconciliationStateView::new(
                ctx,
                state_file,
                &projected_pairs,
                &self.sorted_resources,
            );
            moves.extend(reconcile_anonymous_identifiers_with_ctx(
                ctx,
                comparison_provider,
                &self.sorted_resources,
                data_sources,
                &state_view,
                claims,
            )?);
            let projected_pairs = moves
                .iter()
                .map(|resolved_move| (resolved_move.from().clone(), resolved_move.to().clone()))
                .collect::<Vec<_>>();
            moves.extend(detect_anonymous_to_named_moves_to_fixed_point(
                ctx,
                comparison_provider,
                &self.sorted_resources,
                providers,
                state_file,
                &projected_pairs,
                claims,
            )?);
            moves
        } else {
            Vec::new()
        };
        Ok(DetectedDeferredForExpansionPrelude {
            prelude: self,
            automatic_moves: DetectedAutomaticMoves::from_moves(moves),
        })
    }

    /// Preserve persisted addresses for `state refresh`. This transition is a
    /// different type from [`ReconciledDeferredForExpansion`] so the command
    /// cannot accidentally begin applying pending move/rename declarations.
    pub fn preserve_addresses(
        self,
        inputs: PreserveDeferredForExpansionInputs,
    ) -> AddressPreservingDeferredForExpansion {
        AddressPreservingDeferredForExpansion(AddressedDeferredForExpansionInputs {
            sorted_resources: self.sorted_resources,
            wait_aliases: self.wait_aliases,
            already_refreshed: inputs.already_refreshed,
            state: AddressedState {
                refresh_rows: self.prepared_rows.refreshable,
                managed_current: inputs.managed_current,
                orphans: inputs.orphans,
                saved_attrs: self.saved_attrs,
                prev_explicit: self.prev_explicit,
                moved_pairs: ResolvedMovePairs::from_addressed_moves(self.preserved_move_scope),
            },
        })
    }
}

pub(crate) struct ProjectedPhase1RefreshInputs<'a, 'backend> {
    pub provider: &'a dyn HostProvider,
    pub refresh_phase: &'a RefreshPhase<'backend>,
    pub schemas: &'a SchemaRegistry,
}

impl<'state> DetectedDeferredForExpansionPrelude<'state> {
    pub(crate) fn sorted_resources(&self) -> &[Resource] {
        &self.prelude.sorted_resources
    }

    pub(crate) fn saved_attrs(&self) -> &LiftedSavedAttrs {
        &self.prelude.saved_attrs
    }

    pub(crate) fn saved_dependency_bindings(
        &self,
    ) -> HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies> {
        self.automatic_moves
            .state_read_projection(self.prelude.state_file.as_ref())
            .saved_dependency_bindings(&self.prelude.sorted_resources)
    }

    pub(crate) fn build_current(&self, desired: &ResourceId) -> (ResourceId, Current) {
        self.automatic_moves
            .state_read_projection(self.prelude.state_file.as_ref())
            .build_current(desired)
    }

    pub(crate) fn loaded_orphans(
        &self,
        additionally_reserved: impl IntoIterator<Item = ResourceId>,
    ) -> RefreshableOrphans {
        let desired_ids = self
            .automatic_moves
            .state_read_projection(self.prelude.state_file.as_ref())
            .persisted_resource_ids(&self.prelude.sorted_resources)
            .into_iter()
            .chain(additionally_reserved)
            .collect();
        self.prelude
            .prepared_rows
            .refreshable
            .build_orphans(&desired_ids)
    }

    pub(crate) fn into_destroy_prelude(
        self,
        moved_pairs: &ResolvedMovePairs,
    ) -> DeferredForExpansionPrelude<'state> {
        let Self {
            mut prelude,
            automatic_moves: _,
        } = self;
        prelude.sorted_resources =
            resources_at_destroy_addresses(prelude.sorted_resources, moved_pairs);
        prelude
    }

    pub(crate) fn saved_plan_replay_moves<E>(
        &self,
        parsed: &ExpandedFile<E>,
    ) -> SavedPlanReplayMoves {
        let automatic_origins = self
            .automatic_moves
            .moves
            .iter()
            .map(|resolved_move| resolved_move.from().as_inner().clone())
            .collect::<HashSet<_>>();
        let mut explicit_origins = HashSet::new();
        if let Some(state_file) = self.prelude.state_file.as_ref() {
            for block in &parsed.state_blocks {
                let StateBlock::Moved { addresses } = block else {
                    continue;
                };
                if let Some(row) =
                    state_file.find_resource_by_state_block_address(&addresses.from())
                {
                    explicit_origins.insert(
                        resolved_state_row_id(row, row.directives.provider_instance.clone())
                            .into_inner(),
                    );
                }
            }
        }
        SavedPlanReplayMoves {
            automatic_origins,
            explicit_origins,
        }
    }

    pub(crate) async fn refresh_managed_resource_set(
        &self,
        inputs: ProjectedPhase1RefreshInputs<'_, '_>,
        managed_current: &mut HashMap<ResourceId, Current>,
    ) -> Result<(), AppError> {
        let saved_dep_bindings = self.saved_dependency_bindings();
        let projection = self
            .automatic_moves
            .state_read_projection(self.prelude.state_file.as_ref());
        refresh_resource_set_with_state_reads(
            RefreshResourceSetInputs {
                provider: inputs.provider,
                refresh_phase: inputs.refresh_phase,
                refresh_rows: &self.prelude.prepared_rows.refreshable,
                state_file: self.prelude.state_file.as_ref(),
                schemas: inputs.schemas,
                saved_dep_bindings: &saved_dep_bindings,
            },
            Some(&projection),
            self.prelude.sorted_resources.iter(),
            managed_current,
        )
        .await
    }

    pub(crate) fn bind_projected_phase1_state(
        self,
        managed_current: HashMap<ResourceId, Current>,
        orphans: Orphans,
        already_refreshed: HashSet<ResourceId>,
    ) -> ProjectedDeferredForExpansionPrelude<'state> {
        ProjectedDeferredForExpansionPrelude {
            detected: self,
            managed_current,
            orphans,
            already_refreshed,
        }
    }
}

impl ProjectedDeferredForExpansionPrelude<'_> {
    /// Apply every address-changing state transition once and retain the exact
    /// metadata/alias/exclusion inputs used by expansion.
    pub(crate) fn reconcile_addresses<E>(
        self,
        color_mode: crate::output_style::ColorMode,
        parsed: &ExpandedFile<E>,
        warning_policy: DeferredForWarningPolicy,
    ) -> Result<ReconciledDeferredForExpansion, AppError> {
        let ProjectedDeferredForExpansionPrelude {
            detected:
                DetectedDeferredForExpansionPrelude {
                    mut prelude,
                    automatic_moves,
                },
            mut managed_current,
            mut orphans,
            already_refreshed,
        } = self;
        let prefix_state_info = refreshed_prefix_state_info(
            &prelude.sorted_resources,
            prelude.state_file,
            &managed_current,
        );
        let mut print_warning = |warning: String| eprintln!("{}", warning.yellow(color_mode));
        let mut suppress_warning = |_: String| {};
        let warning_sink: &mut dyn FnMut(String) = match warning_policy {
            DeferredForWarningPolicy::Print => &mut print_warning,
            DeferredForWarningPolicy::Suppress => &mut suppress_warning,
        };
        let moved_pairs = materialize_moved_states_with_warning_sink(
            &mut managed_current,
            &mut orphans,
            &mut prelude.prev_explicit,
            &mut prelude.saved_attrs,
            &parsed.state_blocks,
            prelude.state_file,
            warning_sink,
        )?;
        let mut addressed = AddressedState {
            refresh_rows: prelude.prepared_rows.refreshable,
            managed_current,
            orphans,
            saved_attrs: prelude.saved_attrs,
            prev_explicit: prelude.prev_explicit,
            moved_pairs,
        };
        automatic_moves.apply_after_explicit(&mut addressed, prelude.state_file.as_ref())?;
        Ok(ReconciledDeferredForExpansion(
            AddressedDeferredForExpansionInputs {
                sorted_resources: prelude.sorted_resources,
                wait_aliases: prelude.wait_aliases,
                already_refreshed,
                state: addressed,
            },
            prefix_state_info,
        ))
    }
}

#[derive(Clone)]
struct AddressedDeferredForExpansionInputs {
    sorted_resources: Vec<Resource>,
    wait_aliases: Vec<WaitAliasSpec>,
    already_refreshed: HashSet<ResourceId>,
    state: AddressedState,
}

struct DeferredForExpansionInputs {
    addressed: AddressedDeferredForExpansionInputs,
    data_source_values: DataSourceValues,
}

/// Address-reconciled state before the plan path's data-source I/O phase has
/// finished. This type deliberately has no expansion method: callers must
/// populate its owned data-source snapshot and seal the complete view first.
pub struct ReconciledDeferredForExpansion(
    AddressedDeferredForExpansionInputs,
    RefreshedPrefixStateInfo,
);

/// Inputs shared by plan, live apply, and state refresh after each path has
/// completed its address transition and before deferred-`for` expansion.
pub(crate) struct AddressedDataSourceReadInputs<'a, 'backend> {
    pub graph_metadata: DataSourceReadGraphMetadata,
    pub provider_context: &'a carina_core::parser::LoadedProviderContext,
    pub provider: &'a dyn HostProvider,
    pub refresh_phase: Option<&'a RefreshPhase<'backend>>,
    pub compositions: &'a [LiveComposition],
    pub data_sources: &'a [DataSource],
    pub remote_bindings: &'a LoadedUpstreamBindings,
    pub schemas: &'a SchemaRegistry,
    pub saved_dep_bindings:
        &'a HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies>,
    pub cancel: Option<&'a ShutdownToken>,
}

/// Historical identity rows for value bindings only. Dependency graphs receive
/// typed prior orphans separately so their shared builder owns precedence.
fn data_source_orphan_resources(managed: &[&Resource], orphans: &Orphans) -> Vec<Resource> {
    let mut managed_ids = managed
        .iter()
        .map(|resource| resource.id.clone())
        .collect::<HashSet<_>>();
    let mut occupied_bindings = managed
        .iter()
        .filter_map(|resource| resource.binding.clone())
        .collect::<HashSet<_>>();
    let mut orphan_resources = Vec::new();
    for (id, orphan) in orphans {
        if !managed_ids.insert(id.clone()) {
            continue;
        }
        if let Some(binding) = orphan.binding_address()
            && !occupied_bindings.insert(binding.clone())
        {
            continue;
        }
        // This live resource supplies only binding identity. Historical values
        // are selected from ManagedCurrentView below, across the checked seam.
        let mut resource: Resource = Resource::from_id(id.clone());
        resource.binding = orphan.binding_address().cloned();
        orphan_resources.push(resource);
    }
    orphan_resources
}

async fn read_addressed_data_sources_phase2(
    addressed: &AddressedDeferredForExpansionInputs,
    inputs: AddressedDataSourceReadInputs<'_, '_>,
    error_policy: Phase2ReadErrors<'_>,
) -> Result<ReadDataSourcesPhase2, AppError> {
    if inputs.data_sources.is_empty() {
        return Ok(ReadDataSourcesPhase2 {
            values: DataSourceValues::empty(),
            module_constraint_error: None,
            held_errors: Vec::new(),
        });
    }

    let managed = addressed.sorted_resources.iter().collect::<Vec<_>>();

    read_data_sources_phase2_to_fixpoint(
        ReadDataSourcesInputs {
            graph_metadata: inputs.graph_metadata,
            provider_context: inputs.provider_context,
            provider: inputs.provider,
            refresh_phase: inputs.refresh_phase,
            managed: &managed,
            compositions: inputs.compositions,
            data_sources: inputs.data_sources,
            managed_current: ManagedCurrentView::with_orphans(
                &addressed.state.managed_current,
                &addressed.state.orphans,
            ),
            remote_bindings: inputs.remote_bindings,
            schemas: inputs.schemas,
            wait_aliases: &addressed.wait_aliases,
            saved_dep_bindings: inputs.saved_dep_bindings,
            cancel: inputs.cancel,
        },
        Phase2DataSourceStart::Unread,
        error_policy,
    )
    .await
}

impl ReconciledDeferredForExpansion {
    /// Seal the reconciled managed/data-source/orphan snapshots into the only
    /// state accepted by deferred `for` expansion.
    pub fn seal(self, data_source_values: DataSourceValues) -> PreparedDeferredForExpansion {
        PreparedDeferredForExpansion(
            DeferredForExpansionInputs {
                addressed: self.0,
                data_source_values,
            },
            self.1,
        )
    }
}

/// Address-preserving state prepared specifically for `state refresh`.
pub struct AddressPreservingDeferredForExpansion(AddressedDeferredForExpansionInputs);

impl AddressPreservingDeferredForExpansion {
    pub fn sorted_resources(&self) -> &[Resource] {
        &self.0.sorted_resources
    }

    pub fn managed_current(&self) -> &HashMap<ResourceId, Current> {
        &self.0.state.managed_current
    }

    pub fn wait_aliases(&self) -> &[WaitAliasSpec] {
        &self.0.wait_aliases
    }

    pub(crate) async fn read_data_sources_phase2(
        &self,
        inputs: AddressedDataSourceReadInputs<'_, '_>,
    ) -> Result<ReadDataSourcesPhase2, AppError> {
        read_addressed_data_sources_phase2(&self.0, inputs, Phase2ReadErrors::Immediate).await
    }

    pub fn seal(
        self,
        data_source_values: DataSourceValues,
    ) -> PreparedAddressPreservingDeferredForExpansion {
        PreparedAddressPreservingDeferredForExpansion(DeferredForExpansionInputs {
            addressed: self.0,
            data_source_values,
        })
    }
}

/// Canonical expansion inputs paired with prefix information computed from the
/// refreshed current snapshot. Only this type exposes canonical `expand`.
pub struct PreparedDeferredForExpansion(DeferredForExpansionInputs, RefreshedPrefixStateInfo);

/// Address-preserving state-refresh inputs. This distinct type exposes only
/// raw-file expansion, so a preparation without refreshed prefix information
/// cannot reach canonical [`PreparedDeferredForExpansion::expand`].
pub struct PreparedAddressPreservingDeferredForExpansion(DeferredForExpansionInputs);

trait PreparedExpansionInputs {
    fn inputs_mut(&mut self) -> &mut DeferredForExpansionInputs;
}

impl PreparedExpansionInputs for PreparedDeferredForExpansion {
    fn inputs_mut(&mut self) -> &mut DeferredForExpansionInputs {
        &mut self.0
    }
}

impl PreparedExpansionInputs for PreparedAddressPreservingDeferredForExpansion {
    fn inputs_mut(&mut self) -> &mut DeferredForExpansionInputs {
        &mut self.0
    }
}

/// Planning metadata released only after the prepared value has been
/// consumed. This type cannot be converted back into an expansion witness;
/// callers that need both must expand first, then consume the preparation.
pub(crate) struct PreparedDeferredForExpansionParts {
    pub addressed: AddressedState,
    pub data_source_values: DataSourceValues,
    pub wait_aliases: Vec<WaitAliasSpec>,
}

impl PreparedDeferredForExpansion {
    pub(crate) fn into_parts(self) -> PreparedDeferredForExpansionParts {
        PreparedDeferredForExpansionParts {
            addressed: self.0.addressed.state,
            data_source_values: self.0.data_source_values,
            wait_aliases: self.0.addressed.wait_aliases,
        }
    }
}

impl PreparedAddressPreservingDeferredForExpansion {
    pub(crate) fn into_parts(self) -> PreparedDeferredForExpansionParts {
        PreparedDeferredForExpansionParts {
            addressed: self.0.addressed.state,
            data_source_values: self.0.data_source_values,
            wait_aliases: self.0.addressed.wait_aliases,
        }
    }
}

/// Controls whether parse/expansion warnings are rendered at this call site.
/// Saved-plan verification must be silent because the normal plan invocation
/// already rendered the same warnings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferredForWarningPolicy {
    Print,
    Suppress,
}

impl DeferredForWarningPolicy {
    /// The same publication decision serves validation and expansion sinks.
    pub(crate) fn publish(self, publish: impl FnOnce()) {
        if self == Self::Print {
            publish();
        }
    }
}

/// Outcome of the carina#3132 post-refresh deferred-for expansion.
pub struct DeferredForExpansion {
    type_warnings: Vec<carina_core::parser::ParseWarning>,
    reference_preparation: carina_core::references::ReferencePreparation,
    /// The augmented, re-sorted resource set: every original resource
    /// plus the materialized loop children, topologically ordered.
    /// Equal in length to the input when no loop resolved.
    pub sorted_resources: Vec<Resource>,
    /// Loops still unresolved (iterable genuinely unknowable at plan
    /// time) — rendered as the carina#3128 validate/plan placeholder.
    pub residual_deferred_for: carina_core::parser::ResolvedDeferredForExpressions,
    /// Warnings after resolved/deferred loops have been removed from the
    /// parser view. Retained only by the raw-file test adapter.
    #[cfg(test)]
    residual_warnings: Vec<ParseWarning>,
    /// Complete finalized loop collection after expansion, retained only by
    /// the raw-file test adapter so it can move the collection as a unit.
    #[cfg(test)]
    post_expansion_deferred_for: carina_core::parser::ResolvedDeferredForExpressions,
    /// Loops whose iterable is deferred until apply and should become
    /// state-only `Effect::DeferredCreate` entries in the plan.
    pub deferred_create_targets: DeferredCreateTargets,
    /// Ids of the resources materialized by this expansion (empty when
    /// no loop resolved).
    pub new_child_ids: HashSet<ResourceId>,
    /// Expanded children safe to re-read from the provider: the
    /// `moved`-excluded subset of `new_child_ids` (carina#3141). The
    /// plan and apply child-refresh sites build their refresh iterator
    /// via [`RefreshableChildIds::select`]; see that type's doc for why
    /// it is a newtype (compile-time plan/apply parity).
    pub refreshable_child_ids: RefreshableChildIds,
    /// Whether `print_warnings()` emitted any `⚠` line during expansion.
    pub printed_warnings: bool,
}

impl DeferredForExpansion {
    /// Consume the witness and apply every expansion-owned parser field as a
    /// unit. This avoids the former resources-only clone/swap that left
    /// resolved loops and warnings in a pre-expansion state.
    #[cfg(test)]
    pub(crate) fn into_expanded_file<E>(self, mut parsed: ExpandedFile<E>) -> ExpandedFile<E> {
        parsed.resources = self.sorted_resources;
        // Move the complete post-expansion collection as one finalized value;
        // external code never appends individual expressions.
        parsed.replace_deferred_for_expressions(self.post_expansion_deferred_for);
        parsed.warnings = self.residual_warnings;
        parsed
    }
}

/// Canonical resources proven to have crossed the shared deferred-`for`
/// expansion boundary.
///
/// The pair is owned and the field is private, so callers cannot combine an
/// arbitrary canonical pair with expansion metadata. The only production
/// constructor is [`PreparedDeferredForExpansion::expand`].
pub(crate) struct ExpandedCanonicalResources<E> {
    resources: CanonicalResourcePair<E>,
}

pub(crate) type PostExpansionConfiguration<E> = carina_core::resolved_graph::GraphConfiguration<
    E,
    carina_core::parser::ResolvedDeferredForPhase<
        NoPlaceholder,
        carina_core::resource::LoopSlot,
        AbsoluteBindingAddress,
    >,
>;

pub(crate) type ResolvedPostExpansionGraph<E> = carina_core::resolved_graph::ResolvedExpandedGraph<
    E,
    carina_core::parser::ResolvedDeferredForPhase<
        NoPlaceholder,
        carina_core::resource::LoopSlot,
        AbsoluteBindingAddress,
    >,
>;

fn resolve_post_expansion_graph<E>(
    configuration: ExpandedFile<E>,
    state: Option<&StateFile>,
) -> Result<ResolvedPostExpansionGraph<E>, AppError> {
    let desired_ids = configuration
        .resources
        .iter()
        .map(|resource| resource.id.clone())
        .collect();
    let prior_orphans = state
        .map(|state| state.build_orphans(&desired_ids).into_plan_orphans())
        .unwrap_or_default();
    Ok(carina_core::resolved_graph::resolve_expanded_graph(
        carina_core::resolved_graph::ConfiguredGraphInput::from(configuration)
            .with_prior_orphans(prior_orphans),
    )?)
}

impl<E> ExpandedCanonicalResources<E> {
    pub(crate) fn parsed(&self) -> &ExpandedFile<E> {
        self.resources.parsed()
    }

    pub(crate) fn as_pair(&self) -> &CanonicalResourcePair<E> {
        &self.resources
    }

    fn into_configuration(self) -> ExpandedFile<E> {
        self.resources.into_parts().0
    }

    fn into_plan_configuration(
        self,
        configured: &ResolvedResourceViews,
        data_source_values: &DataSourceValues,
    ) -> ExpandedFile<E> {
        let Self { resources } = self;
        let mut parsed = resources.into_parts().0;
        parsed.resources = configured.resources().to_vec();
        parsed.data_sources = data_source_values.data_sources().to_vec();
        parsed
    }

    async fn prepare_desired_side_for_plan(
        &mut self,
        provider_configs: &[ExpandedProviderConfig],
        normalizer: &dyn HostNormalizer,
        schemas: &SchemaRegistry,
    ) -> carina_core::provider::HostResult<()> {
        self.resources
            .prepare_desired_side_for_plan(provider_configs, normalizer, schemas)
            .await
    }
}

pub struct ManagedBindingStabilityContext<'a> {
    pub managed_current: &'a HashMap<ResourceId, Current>,
    pub data_source_values: &'a DataSourceValues,
    pub schemas: &'a carina_core::schema::SchemaRegistry,
    pub saved_attrs: &'a LiftedSavedAttrs,
    pub prev_explicit: &'a HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    pub remote_bindings: &'a LoadedUpstreamBindings,
    pub wait_aliases: &'a [WaitAliasSpec],
    pub provider: &'a ProviderRouter,
    pub session: &'a ValidationProviderCatalog<'a>,
    pub reference_preparation: &'a mut carina_core::references::ReferencePreparation,
}

pub async fn derive_managed_binding_stability<E>(
    parsed: &ExpandedFile<E>,
    resources: &[Resource],
    context: ManagedBindingStabilityContext<'_>,
) -> Result<HashMap<ResourceId, carina_core::binding_index::ManagedBindingStability>, AppError> {
    let ManagedBindingStabilityContext {
        managed_current,
        data_source_values,
        schemas,
        saved_attrs,
        prev_explicit,
        remote_bindings,
        wait_aliases,
        provider,
        session,
        reference_preparation,
    } = context;
    // These inputs already crossed the plan normalization seam. Re-running
    // provider normalization here can change non-idempotent provider values.
    let plan_input_current = carina_core::resource::into_plan_input_current_map(
        managed_current.clone(),
        schemas,
        resources,
    );
    let optimistic_bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: resources,
        compositions: &parsed.compositions,
        managed_current: &plan_input_current,
        data_source_values,
        remote_bindings: remote_bindings.as_admitted(),
        wait_aliases,
    });
    let mut resolved = resources.to_vec();
    carina_core::resolver::resolve_refs_with_state_and_remote(
        &mut resolved,
        &optimistic_bindings,
        session,
    )
    .map_err(AppError::ValueResolution)?;
    // Keep dependency operands unexpanded until the single graph transition.
    let stability = reference_preparation
        .pre_graph_stability(
            &resolved,
            &plan_input_current,
            schemas,
            saved_attrs,
            prev_explicit,
            provider,
        )
        .await?
        .value;
    Ok(stability)
}

/// Expanded children whose prior-state transition has not run yet.
pub(crate) struct ChildrenPending {
    new_child_ids: HashSet<ResourceId>,
    refreshable_child_ids: RefreshableChildIds,
    printed_warnings: bool,
}

struct LiveChildrenSettled;
struct CachedChildrenSettled;
struct AbsentChildrenSettled;

enum PlanChildrenSettlementKind {
    Live,
    Cached,
    Absent,
}

/// Proof accepted by the plan path. The private kind records which of its
/// three permitted prior-state transitions produced the view.
pub(crate) struct PlanChildrenSettled(PlanChildrenSettlementKind);

enum ApplyChildrenSettlementKind {
    Live,
    Absent,
}

/// Proof accepted by live apply. Cached restoration is unrepresentable.
pub(crate) struct ApplyChildrenSettled(ApplyChildrenSettlementKind);

mod children_settlement {
    pub trait Sealed {}
}

impl children_settlement::Sealed for PlanChildrenSettled {}
impl children_settlement::Sealed for ApplyChildrenSettled {}

/// Canonical resources, state, and expansion metadata produced together by
/// [`PreparedDeferredForExpansion::expand_for_plan`].
///
/// The fields are private so a pre-expansion resource order cannot be paired
/// with a post-expansion canonical resource witness at the plan seam. The
/// `C` marker additionally prevents that seam from accepting expanded loop
/// children before their prior-state transition has completed.
struct PostExpansionPlanData<E> {
    type_warnings: Vec<carina_core::parser::ParseWarning>,
    reference_preparation: carina_core::references::ReferencePreparation,
    expanded_resources: ExpandedCanonicalResources<E>,
    sorted_resources: Vec<Resource>,
    addressed: AddressedState,
    data_source_values: DataSourceValues,
    wait_aliases: Vec<WaitAliasSpec>,
    residual_deferred_for: carina_core::parser::ResolvedDeferredForExpressions,
    deferred_create_targets: DeferredCreateTargets,
}

pub(crate) struct PostExpansionPlanView<E, C> {
    data: PostExpansionPlanData<E>,
    children: C,
}

impl<E, C> PostExpansionPlanView<E, C> {
    fn replace_children<D>(self, children: D) -> PostExpansionPlanView<E, D> {
        PostExpansionPlanView {
            data: self.data,
            children,
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl<E, C> PostExpansionPlanView<E, C> {
    pub(crate) fn parsed(&self) -> &ExpandedFile<E> {
        self.data.expanded_resources.parsed()
    }
}

struct LiveExpandedChildrenInputs<'a, 'backend> {
    provider: &'a dyn HostProvider,
    normalizer: &'a dyn HostNormalizer,
    state_file: &'a StateFile,
    saved_dep_bindings:
        &'a HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies>,
    refresh_phase: &'a RefreshPhase<'backend>,
    schemas: &'a SchemaRegistry,
}

struct CachedExpandedChildrenInputs<'a> {
    normalizer: &'a dyn HostNormalizer,
    state_file: &'a StateFile,
    schemas: &'a SchemaRegistry,
}

impl<E> PostExpansionPlanView<E, ChildrenPending> {
    async fn settle_children_live(
        self,
        inputs: LiveExpandedChildrenInputs<'_, '_>,
    ) -> Result<PostExpansionPlanView<E, LiveChildrenSettled>, AppError> {
        let Self { mut data, children } = self;
        settle_expanded_children_live(&mut data, children, inputs).await?;
        Ok(PostExpansionPlanView {
            data,
            children: LiveChildrenSettled,
        })
    }

    async fn settle_children_from_cache(
        self,
        inputs: CachedExpandedChildrenInputs<'_>,
    ) -> Result<PostExpansionPlanView<E, CachedChildrenSettled>, AppError> {
        let Self { mut data, children } = self;
        settle_expanded_children_from_cache(&mut data, children, inputs).await?;
        Ok(PostExpansionPlanView {
            data,
            children: CachedChildrenSettled,
        })
    }

    fn settle_children_absent(
        self,
        schemas: &SchemaRegistry,
        refresh_phase: Option<&RefreshPhase<'_>>,
    ) -> PostExpansionPlanView<E, AbsentChildrenSettled> {
        let Self { mut data, children } = self;
        settle_expanded_children_absent(&mut data, children, schemas, refresh_phase);
        PostExpansionPlanView {
            data,
            children: AbsentChildrenSettled,
        }
    }
}

impl<E> PostExpansionPlanView<E, LiveChildrenSettled> {
    fn into_plan_settled(self) -> PostExpansionPlanView<E, PlanChildrenSettled> {
        self.replace_children(PlanChildrenSettled(PlanChildrenSettlementKind::Live))
    }

    fn into_apply_settled(self) -> PostExpansionPlanView<E, ApplyChildrenSettled> {
        self.replace_children(ApplyChildrenSettled(ApplyChildrenSettlementKind::Live))
    }
}

impl<E> PostExpansionPlanView<E, CachedChildrenSettled> {
    fn into_plan_settled(self) -> PostExpansionPlanView<E, PlanChildrenSettled> {
        self.replace_children(PlanChildrenSettled(PlanChildrenSettlementKind::Cached))
    }
}

impl<E> PostExpansionPlanView<E, AbsentChildrenSettled> {
    fn into_plan_settled(self) -> PostExpansionPlanView<E, PlanChildrenSettled> {
        self.replace_children(PlanChildrenSettled(PlanChildrenSettlementKind::Absent))
    }

    fn into_apply_settled(self) -> PostExpansionPlanView<E, ApplyChildrenSettled> {
        self.replace_children(ApplyChildrenSettled(ApplyChildrenSettlementKind::Absent))
    }
}

mod post_expansion_mode {
    pub trait Sealed {}
}

/// Preserve unresolved upstream markers for plan display and saved plans.
pub(crate) struct PlanMode;

/// Resolve against the lock-held live state used immediately by apply.
pub(crate) struct ApplyMode;

/// Compute a desired witness from a read-only shadow of refreshed state.
/// Address reconciliation belongs to the shadow; the refresh writer keeps its
/// address-preserving current/graph owners and never consumes this plan.
pub(crate) struct RefreshDesiredMode;

pub(crate) struct RefreshedDesiredInputs<'a, 'backend> {
    pub context: &'a WiringContext,
    pub source: ReadyConfigPair,
    pub provider: &'a ProviderRouter,
    pub state_file: &'a carina_state::ObservedStateFile,
    pub current: &'a HashMap<ResourceId, Current>,
    pub orphans: &'a Orphans,
    pub data_source_values: &'a DataSourceValues,
    pub remote_bindings: &'a LoadedUpstreamBindings,
    pub preread: &'a PreparedProviderSecrets,
    pub refresh_phase: &'a RefreshPhase<'backend>,
    pub saved_dependencies:
        &'a HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies>,
}

/// Re-enter the existing canonical expansion/preparation path using refreshed
/// snapshots. Every address change is confined to owned shadow inputs.
pub(crate) async fn prepare_refreshed_desired(
    input: RefreshedDesiredInputs<'_, '_>,
) -> Result<ReleaseWitness, AppError> {
    let RefreshedDesiredInputs {
        context,
        source,
        provider,
        state_file,
        current,
        orphans,
        data_source_values,
        remote_bindings,
        preread,
        refresh_phase,
        saved_dependencies,
    } = input;
    let mut source = source.inner;
    let state_blocks = reconcile_canonical_identities(context, &mut source, state_file);
    let configs = settle_type_checks_with_warning_policy(
        carina_core::validation::deferred_types::TypeCheckSession::run_async(
            context.provider_context(),
            async |session| {
                ResolvedProviderConfigs::resolve_with_remote(
                    source.parsed(),
                    remote_bindings.as_admitted(),
                    session,
                    preread.as_preread(),
                )
                .map_err(AppError::from)
            },
        )
        .await,
        AppError::Validation,
        RefreshDesiredMode::warning_policy(),
    )?;
    let data_sources = source.parsed().data_sources.clone();
    let managed = current
        .iter()
        .filter(|(id, _)| !orphans.contains_key(id))
        .map(|(id, current)| (id.clone(), current.clone()))
        .collect();
    let already_refreshed = current.keys().cloned().collect();
    let prelude = DeferredForExpansionPrelude::new(
        &source,
        &state_blocks.targets.removed_from,
        state_file,
        context.schemas(),
    )?
    .detect_moves(
        context,
        provider,
        &data_sources,
        configs.as_provider_configs(),
        &state_blocks.claims,
    )?;
    let prepared = prelude
        .bind_projected_phase1_state(managed, orphans.clone(), already_refreshed)
        .reconcile_addresses(
            context.runtime().color_mode(),
            source.parsed(),
            DeferredForWarningPolicy::Suppress,
        )?
        .seal(data_source_values.clone());
    let pending = prepared
        .expand_for_plan(
            source,
            context,
            remote_bindings,
            DeferredForWarningPolicy::Suppress,
            provider,
            None,
        )
        .await?;
    let settled = match state_file.as_ref() {
        Some(file) => pending
            .settle_children_live(LiveExpandedChildrenInputs {
                provider,
                normalizer: provider,
                state_file: file,
                saved_dep_bindings: saved_dependencies,
                refresh_phase,
                schemas: context.schemas(),
            })
            .await?
            .into_plan_settled(),
        None => pending
            .settle_children_absent(context.schemas(), Some(refresh_phase))
            .into_plan_settled(),
    };
    plan_reads::prepare_refresh_desired(
        context,
        settled,
        PostExpansionPlanEnvironment {
            data_sources: &data_sources,
            provider,
            normalizer: provider,
            provider_configs: configs.as_provider_configs(),
            remote_bindings,
            state_file,
            state_block_claims: &state_blocks.claims,
            resolved_state_block_targets: &state_blocks.targets,
            preparation_errors: None,
        },
    )
    .await
}

impl post_expansion_mode::Sealed for PlanMode {}
impl post_expansion_mode::Sealed for ApplyMode {}
impl post_expansion_mode::Sealed for RefreshDesiredMode {}

pub(crate) struct PostExpansionResourceInputs<'a> {
    resource_views: &'a ResolvedResourceViews,
    unresolved_resource_views: &'a ResolvedResourceViews,
    resolved: Vec<ResolvedResource>,
    final_desired: ReleaseWitness,
    paired_unresolved: Vec<Resource>,
    name_override_cleanup: carina_core::name_override::NameOverrideCleanup,
}

/// Consumer-specific warning policy for shared final-input preparation.
/// Refresh participates in preparation; only plan/apply modes build plans.
pub(crate) trait PostExpansionPreparationMode: post_expansion_mode::Sealed + Sized {
    fn warning_policy() -> DeferredForWarningPolicy {
        DeferredForWarningPolicy::Print
    }
}

impl PostExpansionPreparationMode for PlanMode {}
impl PostExpansionPreparationMode for ApplyMode {}
impl PostExpansionPreparationMode for RefreshDesiredMode {
    fn warning_policy() -> DeferredForWarningPolicy {
        DeferredForWarningPolicy::Suppress
    }
}

/// Only plan and apply modes can construct planning/execution resources.
pub(crate) trait PostExpansionMode: PostExpansionPreparationMode {
    type Resources;

    fn build_resources(inputs: PostExpansionResourceInputs<'_>) -> Self::Resources;
}

/// Settlement capability required by one post-expansion consumer mode.
///
/// The sealed implementations below are the only legal pairings: plan accepts
/// all three transitions, while apply can receive only live or absent state.
pub(crate) trait ChildrenSettledFor<M: PostExpansionPreparationMode>:
    children_settlement::Sealed
{
    fn consume(self);
}

impl ChildrenSettledFor<PlanMode> for PlanChildrenSettled {
    fn consume(self) {
        match self.0 {
            PlanChildrenSettlementKind::Live
            | PlanChildrenSettlementKind::Cached
            | PlanChildrenSettlementKind::Absent => {}
        }
    }
}

impl ChildrenSettledFor<RefreshDesiredMode> for PlanChildrenSettled {
    fn consume(self) {
        <Self as ChildrenSettledFor<PlanMode>>::consume(self);
    }
}

impl ChildrenSettledFor<ApplyMode> for ApplyChildrenSettled {
    fn consume(self) {
        match self.0 {
            ApplyChildrenSettlementKind::Live | ApplyChildrenSettlementKind::Absent => {}
        }
    }
}

/// Inputs available after deferred-`for` expansion and any child refreshes.
///
/// This plan-construction seam is shared by production `plan`, live `apply`,
/// and the provider-less fixture planner. Provider behavior enters through the
/// two traits; this seam itself has no fixture-specific branches.
#[derive(Clone)]
pub(crate) struct PostExpansionPlanEnvironment<'a> {
    pub data_sources: &'a [DataSource],
    pub provider: &'a ProviderRouter,
    pub normalizer: &'a dyn HostNormalizer,
    pub provider_configs: &'a [ExpandedProviderConfig],
    pub remote_bindings: &'a LoadedUpstreamBindings,
    pub state_file: &'a carina_state::ObservedStateFile,
    pub state_block_claims: &'a StateBlockClaims,
    pub resolved_state_block_targets: &'a ResolvedStateBlockTargets,
    pub preparation_errors: Option<NonEmptyPlanErrors>,
}

/// Successfully resolved resource views retained for plan consumers.
pub(crate) struct PostExpansionResolvedResources {
    pub name_override_cleanup: carina_core::name_override::NameOverrideCleanup,
    pub resolved: Vec<ResolvedResource>,
    pub unresolved: Vec<UnresolvedResource>,
}

/// Apply-time execution inputs derived by the same seam that built the plan.
pub(crate) struct PostExpansionApplyResources {
    pub name_override_cleanup: carina_core::name_override::NameOverrideCleanup,
    pub resolved: Vec<ResolvedResource>,
    pub final_desired: ReleaseWitness,
    pub paired_unresolved: Vec<Resource>,
    /// Built at the shared seam, but surfaced at the old live-apply execution
    /// boundary so an invalid execution map cannot mask plan diagnostics or
    /// affect the export-only fast path.
    pub unresolved_by_resolved_id:
        Result<HashMap<ResolvedResourceId, UnresolvedResource>, ResolvedResourceOriginIndexError>,
    pub bindings: ResolvedBindings,
}

impl PostExpansionMode for PlanMode {
    type Resources = PostExpansionResolvedResources;

    fn build_resources(inputs: PostExpansionResourceInputs<'_>) -> Self::Resources {
        assert_eq!(
            inputs.resolved.len(),
            inputs.paired_unresolved.len(),
            "paired unresolved resources must match resolved resource count"
        );
        let unresolved = inputs
            .resolved
            .iter()
            .zip(inputs.paired_unresolved)
            .map(|(canonical, authored)| UnresolvedResource::paired(canonical.as_inner(), authored))
            .collect();
        PostExpansionResolvedResources {
            name_override_cleanup: inputs.name_override_cleanup,
            resolved: inputs.resolved,
            unresolved,
        }
    }
}

impl PostExpansionMode for ApplyMode {
    type Resources = PostExpansionApplyResources;

    fn build_resources(inputs: PostExpansionResourceInputs<'_>) -> Self::Resources {
        let unresolved_by_resolved_id = inputs
            .resource_views
            .unresolved_by_resolved_id_with_binding_sources(inputs.unresolved_resource_views);
        PostExpansionApplyResources {
            name_override_cleanup: inputs.name_override_cleanup,
            resolved: inputs.resolved,
            final_desired: inputs.final_desired,
            paired_unresolved: inputs.paired_unresolved,
            unresolved_by_resolved_id,
            bindings: inputs.resource_views.bindings().clone(),
        }
    }
}

/// Artifacts every post-expansion outcome carries, including the exact
/// canonical resource owner that crossed the seam.
pub(crate) struct PostExpansionArtifacts<R> {
    pub expanded_resources: R,
    pub residual_deferred_for: carina_core::parser::ResolvedDeferredForExpressions,
    pub compositions: Vec<LiveComposition>,
    pub data_sources: Vec<DataSource>,
    pub managed_current: HashMap<ResourceId, Current>,
    pub data_source_values: DataSourceValues,
    pub moved_origins: HashMap<ResourceId, ResourceId>,
    pub prev_explicit: HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    pub wait_aliases: Vec<WaitAliasSpec>,
}

impl<R> PostExpansionArtifacts<R> {
    fn map_expanded_resources<T>(self, map: impl FnOnce(R) -> T) -> PostExpansionArtifacts<T> {
        let Self {
            expanded_resources,
            residual_deferred_for,
            compositions,
            data_sources,
            managed_current,
            data_source_values,
            moved_origins,
            prev_explicit,
            wait_aliases,
        } = self;
        PostExpansionArtifacts {
            expanded_resources: map(expanded_resources),
            residual_deferred_for,
            compositions,
            data_sources,
            managed_current,
            data_source_values,
            moved_origins,
            prev_explicit,
            wait_aliases,
        }
    }
}

/// A successfully constructed plan with the resource view selected by `M`.
pub(crate) struct PostExpansionPlan<M: PostExpansionMode, R> {
    pub plan: PlannedPlan,
    pub artifacts: PostExpansionArtifacts<R>,
    pub resources: M::Resources,
}

/// A preparation failure with a diagnostic plan and the artifacts callers
/// need to construct their command-specific error context.
pub(crate) struct PostExpansionDiagnostics<R> {
    artifacts: PostExpansionArtifacts<R>,
    plan: Box<Plan>,
    errors: NonEmptyPlanErrors,
}

impl<R> PostExpansionDiagnostics<R> {
    fn new(
        artifacts: PostExpansionArtifacts<R>,
        plan: Box<Plan>,
        errors: NonEmptyPlanErrors,
    ) -> Self {
        Self {
            artifacts,
            plan,
            errors,
        }
    }

    pub(crate) fn errors(&self) -> &NonEmptyPlanErrors {
        &self.errors
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn into_parts(self) -> (PostExpansionArtifacts<R>, Plan) {
        (self.artifacts, *self.plan)
    }
}

/// The shared seam either constructs the mode's resource view or returns a
/// non-empty diagnostic plan. A successful outcome always has `M::Resources`.
pub(crate) enum PostExpansionOutcome<M: PostExpansionMode, R> {
    Planned(PostExpansionPlan<M, R>),
    Diagnostics(PostExpansionDiagnostics<R>),
}

impl<M: PostExpansionMode, R> PostExpansionOutcome<M, R> {
    fn map_expanded_resources<T>(self, map: impl FnOnce(R) -> T) -> PostExpansionOutcome<M, T> {
        match self {
            Self::Planned(PostExpansionPlan {
                plan,
                artifacts,
                resources,
            }) => PostExpansionOutcome::Planned(PostExpansionPlan {
                plan,
                artifacts: artifacts.map_expanded_resources(map),
                resources,
            }),
            Self::Diagnostics(diagnostics) => {
                let PostExpansionDiagnostics {
                    artifacts,
                    plan,
                    errors,
                } = diagnostics;
                PostExpansionOutcome::Diagnostics(PostExpansionDiagnostics::new(
                    artifacts.map_expanded_resources(map),
                    plan,
                    errors,
                ))
            }
        }
    }
}

/// Build a plan from the exact resource/state view that crossed deferred-`for`
/// expansion.
#[cfg(any(test, feature = "test-utils"))]
async fn build_post_expansion_plan<M: PostExpansionMode, E>(
    input: PostExpansionPlanInput<'_, E, impl ChildrenSettledFor<M>>,
    row_request: RowRequest,
) -> Result<PostExpansionOutcome<M, PostExpansionConfiguration<E>>, AppError> {
    release_witness::prepare_post_expansion_plan::<M, E>(input, row_request).await
}

impl<E> ValidatedConfig<PostExpansionPlanView<E, ChildrenPending>> {
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn retain_fixture_deferred_for(
        &mut self,
        managed_bindings: &HashSet<AbsoluteBindingAddress>,
        non_managed: carina_core::parser::ResolvedDeferredForExpressions,
    ) {
        self.resources
            .inner
            .data
            .deferred_create_targets
            .restrict_to_bindings(managed_bindings);
        self.resources
            .inner
            .data
            .residual_deferred_for
            .append_finalized(non_managed);
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) async fn settle_expanded_children_from_cache(
        self,
        normalizer: &dyn HostNormalizer,
        state_file: &StateFile,
    ) -> Result<ValidatedConfig<PostExpansionPlanView<E, PlanChildrenSettled>>, AppError> {
        let Self {
            wiring, resources, ..
        } = self;
        let ValidationReady {
            inner,
            origin,
            provider_plan,
        } = resources;
        let settled = inner
            .settle_children_from_cache(CachedExpandedChildrenInputs {
                normalizer,
                state_file,
                schemas: wiring.context().schemas(),
            })
            .await?
            .into_plan_settled();
        Ok(ValidatedConfig {
            wiring,
            resources: ValidationReady {
                inner: settled,
                origin,
                provider_plan,
            },
            config_state: std::marker::PhantomData,
        })
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn settle_expanded_children_absent(
        self,
    ) -> ValidatedConfig<PostExpansionPlanView<E, PlanChildrenSettled>> {
        let Self {
            wiring, resources, ..
        } = self;
        let ValidationReady {
            inner,
            origin,
            provider_plan,
        } = resources;
        let settled = inner
            .settle_children_absent(wiring.context().schemas(), None)
            .into_plan_settled();
        ValidatedConfig {
            wiring,
            resources: ValidationReady {
                inner: settled,
                origin,
                provider_plan,
            },
            config_state: std::marker::PhantomData,
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl<E, S> ValidatedConfig<PostExpansionPlanView<E, S>> {
    /// Run the shared plan seam while retaining the exact wiring that validated
    /// and expanded the canonical resource pair.
    pub(crate) async fn finish_post_expansion_plan<M: PostExpansionMode>(
        self,
        environment: PostExpansionPlanEnvironment<'_>,
        row_request: RowRequest,
    ) -> Result<PostExpansionOutcome<M, ValidatedConfig<PostExpansionConfiguration<E>>>, AppError>
    where
        S: ChildrenSettledFor<M>,
    {
        let Self {
            wiring, resources, ..
        } = self;
        let ValidationReady {
            inner: expansion,
            origin,
            provider_plan,
        } = resources;
        let context = wiring.context();
        let outcome = build_post_expansion_plan::<M, E>(
            PostExpansionPlanInput::for_fixture(context, expansion, environment),
            row_request,
        )
        .await?;
        Ok(
            outcome.map_expanded_resources(|expanded_resources| ValidatedConfig {
                wiring,
                resources: ValidationReady {
                    inner: expanded_resources,
                    origin,
                    provider_plan,
                },
                config_state: std::marker::PhantomData,
            }),
        )
    }
}

impl PreparedDeferredForExpansion {
    /// Expand against the exact addressed state/metadata view sealed by
    /// one of the prelude's typed address transitions, consuming the canonical
    /// pair into an [`ExpandedCanonicalResources`] witness.
    pub(crate) async fn expand<E: Clone>(
        &self,
        mut resources: CanonicalResourcePair<E>,
        ctx: &WiringContext,
        remote_bindings: &LoadedUpstreamBindings,
        warning_policy: DeferredForWarningPolicy,
        provider: &ProviderRouter,
        warnings: Option<&mut plan_reads::CandidateWarnings>,
    ) -> Result<(ExpandedCanonicalResources<E>, DeferredForExpansion), AppError> {
        resources.reconcile_refreshed_prefixed_names(&|provider, resource_type, identity| {
            self.1
                .get(&prefix_state_key(provider, resource_type, identity))
                .cloned()
        });
        let sorted_resources = resources.sorted_resources().map_err(AppError::Validation)?;
        let expansion = expand_same_config_deferred_for_target(
            &mut resources,
            &sorted_resources,
            &self.0.addressed.state.managed_current,
            &self.0.data_source_values,
            ctx.schemas(),
            &self.0.addressed.state.saved_attrs,
            &self.0.addressed.state.prev_explicit,
            remote_bindings,
            &self.0.addressed.wait_aliases,
            &self.0.addressed.state.moved_pairs,
            &self.0.addressed.already_refreshed,
            warning_policy,
            provider,
            ctx,
            warnings,
        )
        .await?;
        Ok((ExpandedCanonicalResources { resources }, expansion))
    }

    /// Consume the prepared state and canonical pair as one plan-expansion
    /// transition. The returned bundle is the only input accepted by the
    /// shared post-expansion plan builder.
    pub(crate) async fn expand_for_plan<E: Clone>(
        self,
        resources: CanonicalResourcePair<E>,
        ctx: &WiringContext,
        remote_bindings: &LoadedUpstreamBindings,
        warning_policy: DeferredForWarningPolicy,
        provider: &ProviderRouter,
        warnings: Option<&mut plan_reads::CandidateWarnings>,
    ) -> Result<PostExpansionPlanView<E, ChildrenPending>, AppError> {
        let (expanded_resources, expansion) = self
            .expand(
                resources,
                ctx,
                remote_bindings,
                warning_policy,
                provider,
                warnings,
            )
            .await?;
        let PreparedDeferredForExpansionParts {
            addressed,
            data_source_values,
            wait_aliases,
        } = self.into_parts();
        let DeferredForExpansion {
            type_warnings,
            reference_preparation,
            sorted_resources,
            residual_deferred_for,
            #[cfg(test)]
                residual_warnings: _,
            #[cfg(test)]
                post_expansion_deferred_for: _,
            deferred_create_targets,
            new_child_ids,
            refreshable_child_ids,
            printed_warnings,
        } = expansion;
        Ok(PostExpansionPlanView {
            data: PostExpansionPlanData {
                type_warnings,
                reference_preparation,
                expanded_resources,
                sorted_resources,
                addressed,
                data_source_values,
                wait_aliases,
                residual_deferred_for,
                deferred_create_targets,
            },
            children: ChildrenPending {
                new_child_ids,
                refreshable_child_ids,
                printed_warnings,
            },
        })
    }
}

impl PreparedAddressPreservingDeferredForExpansion {
    /// Raw-file expansion is reserved for address-preserving state refresh and
    /// focused tests; this type cannot invoke canonical prefix reconciliation.
    pub(crate) async fn expand_parsed<E: Clone>(
        &self,
        parsed: &mut ExpandedFile<E>,
        schemas: &SchemaRegistry,
        remote_bindings: &LoadedUpstreamBindings,
        warning_policy: DeferredForWarningPolicy,
        provider: &ProviderRouter,
        identity_context: &WiringContext,
    ) -> Result<DeferredForExpansion, AppError> {
        expand_same_config_deferred_for_target(
            parsed,
            &self.0.addressed.sorted_resources,
            &self.0.addressed.state.managed_current,
            &self.0.data_source_values,
            schemas,
            &self.0.addressed.state.saved_attrs,
            &self.0.addressed.state.prev_explicit,
            remote_bindings,
            &self.0.addressed.wait_aliases,
            &self.0.addressed.state.moved_pairs,
            &self.0.addressed.already_refreshed,
            warning_policy,
            provider,
            identity_context,
            None,
        )
        .await
    }
}

/// Pure core of the carina#3132 fix: project the post-refresh
/// `ResolvedBindings` into the typed iterable view, expand every
/// deferred-for whose iterable is now resolvable, and re-sort the
/// augmented set.
///
/// `ResolvedBindings::pre_apply` merges local DSL ⊕ refreshed managed and
/// data-source state ⊕ `upstream_state`/`wait` bindings, so a same-config
/// `cert.domain_validation_options` loop and an `upstream_state` loop
/// resolve through the *identical* view — one resolution point, no
/// upstream-only carve-out.
///
/// Pure (no provider I/O) so it is unit-testable with a hand-built
/// post-refresh state maps; `create_plan_from_parsed_with_upstream_with_ctx`
/// calls exactly this function, then targeted-refreshes
/// `refreshable_child_ids`.
///
/// `moved_targets` is derived here from the active `moved_pairs` already
/// materialized on plan/apply paths. Children whose id is in this set are
/// kept out of `refreshable_child_ids` so their migrated state survives
/// (carina#3141). Keeping only the pairs in the prepared value prevents the
/// two representations from diverging.
///
/// `already_refreshed` is the set of ResourceIds the phase-1 orphan pass
/// already performed a live provider read for *this run*. A for-loop
/// child applied on a previous run sits in the state file; because
/// expansion happens *after* refresh, that child is not yet a desired
/// resource when the orphan pass runs, so the orphan pass classifies it
/// as an orphan and live-reads it (keyed by the same state name the
/// post-expansion child resolves to → identical provider identity). Such
/// a child is kept out of `refreshable_child_ids` so the post-expansion
/// child refresh does not read the same address a second time
/// (carina#3145). The decision is made here, once, alongside the
/// moved-target exclusion, and carried in the typed `RefreshableChildIds`
/// so the plan and apply paths cannot diverge.
pub(crate) trait DeferredExpansionTarget<E> {
    fn parsed(&self) -> &ExpandedFile<E>;

    fn compute_anonymous_identifiers(
        &mut self,
        ctx: &WiringContext,
        providers: &[ExpandedProviderConfig],
    ) -> Result<(), AppError>;

    fn expand_partitioned(
        &mut self,
        bindings: &carina_core::binding_index::IterableBindings<'_>,
        type_checks: &dyn carina_core::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<
        (
            carina_core::parser::ResolvedDeferredForExpressions,
            DeferredCreateTargets,
        ),
        carina_core::parser::DeferredForExpansionError,
    >;
}

impl<E> DeferredExpansionTarget<E> for CanonicalResourcePair<E> {
    fn parsed(&self) -> &ExpandedFile<E> {
        self.parsed()
    }

    fn compute_anonymous_identifiers(
        &mut self,
        ctx: &WiringContext,
        providers: &[ExpandedProviderConfig],
    ) -> Result<(), AppError> {
        compute_canonical_pair_anonymous_identifiers_result_with_ctx(
            ctx,
            self,
            providers,
            identifier::AnonymousIdentityConflictPolicy::RejectAttributeDerived,
        )
    }

    fn expand_partitioned(
        &mut self,
        bindings: &carina_core::binding_index::IterableBindings<'_>,
        type_checks: &dyn carina_core::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<
        (
            carina_core::parser::ResolvedDeferredForExpressions,
            DeferredCreateTargets,
        ),
        carina_core::parser::DeferredForExpansionError,
    > {
        self.expand_deferred_for_expressions(bindings, type_checks)
    }
}

impl<E> DeferredExpansionTarget<E> for ExpandedFile<E> {
    fn parsed(&self) -> &ExpandedFile<E> {
        self
    }

    fn compute_anonymous_identifiers(
        &mut self,
        ctx: &WiringContext,
        providers: &[ExpandedProviderConfig],
    ) -> Result<(), AppError> {
        let resources = carina_core::value::canonicalize_resources_with_schemas(
            &mut self.resources,
            ctx.schemas(),
        )?;
        compute_anonymous_identifiers_result_with_ctx(
            ctx,
            resources,
            providers,
            identifier::AnonymousIdentityConflictPolicy::RejectAttributeDerived,
        )
    }

    fn expand_partitioned(
        &mut self,
        bindings: &carina_core::binding_index::IterableBindings<'_>,
        type_checks: &dyn carina_core::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<
        (
            carina_core::parser::ResolvedDeferredForExpressions,
            DeferredCreateTargets,
        ),
        carina_core::parser::DeferredForExpansionError,
    > {
        let (selected, retained) = DeferredCreateTargets::partition_for_expansion(
            self.take_deferred_for_expressions(),
            bindings,
            type_checks.catalog(),
        );
        self.warnings.retain(|warning| {
            warning.kind != WarningKind::DeferredFor
                || !retained
                    .templates()
                    .iter()
                    .any(|deferred| deferred.location().matches_deferred_warning(warning))
        });
        self.replace_deferred_for_expressions(selected);
        self.expand_deferred_for_expressions(bindings, type_checks)?;
        let residual = self.deferred_for_expressions().clone();
        self.deferred_for_expressions_mut()
            .append_finalized(retained.templates().clone());
        Ok((residual, retained))
    }
}

#[allow(clippy::too_many_arguments)]
async fn expand_same_config_deferred_for_target<E: Clone, T: DeferredExpansionTarget<E>>(
    target: &mut T,
    sorted_resources: &[Resource],
    managed_current: &HashMap<ResourceId, Current>,
    data_source_values: &DataSourceValues,
    schemas: &carina_core::schema::SchemaRegistry,
    saved_attrs: &LiftedSavedAttrs,
    prev_explicit: &HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    remote_bindings: &LoadedUpstreamBindings,
    wait_aliases: &[WaitAliasSpec],
    moved_pairs: &[(ResolvedResourceId, ResolvedResourceId)],
    already_refreshed: &HashSet<ResourceId>,
    warning_policy: DeferredForWarningPolicy,
    provider: &ProviderRouter,
    identity_context: &WiringContext,
    warnings: Option<&mut plan_reads::CandidateWarnings>,
) -> Result<DeferredForExpansion, AppError> {
    let mut type_warnings = Vec::new();
    let expansion = crate::wiring::settle_type_checks_buffered(
        carina_core::validation::deferred_types::TypeCheckSession::run_async(
            identity_context.provider_context(),
            async |session| {
                let mut reference_preparation =
                    carina_core::references::ReferencePreparation::default();
                let parsed = target.parsed();
                // Common case: no deferred-for at all. Skip the binding projection
                // and the whole-`File` clone entirely (this runs on every plan /
                // validate). Parse warnings still print — with no deferred-for,
                // expansion would remove none of them, so `parsed`'s set is exactly
                // what the post-expansion path would have printed.
                if parsed.deferred_for_expressions().is_empty() {
                    let printed_warnings = warning_policy == DeferredForWarningPolicy::Print
                        && parsed.print_warnings();
                    return Ok(DeferredForExpansion {
                        type_warnings: Vec::new(),
                        reference_preparation,
                        sorted_resources: sorted_resources.to_vec(),
                        residual_deferred_for: parsed.deferred_for_expressions().empty_like(),
                        #[cfg(test)]
                        residual_warnings: parsed.warnings.clone(),
                        #[cfg(test)]
                        post_expansion_deferred_for: parsed.deferred_for_expressions().clone(),
                        deferred_create_targets: DeferredCreateTargets::partition_for_expansion(
                            parsed.deferred_for_expressions().clone(),
                            &carina_core::binding_index::IterableBindings::from_upstream_only(
                                Default::default(),
                            ),
                            &carina_core::parser::ProviderContext::new(
                                carina_core::EnvironmentSnapshot::new([]),
                            ),
                        )
                        .1,
                        new_child_ids: HashSet::new(),
                        refreshable_child_ids: RefreshableChildIds::default(),
                        printed_warnings,
                    });
                }

                let managed_stability = derive_managed_binding_stability(
                    parsed,
                    sorted_resources,
                    ManagedBindingStabilityContext {
                        managed_current,
                        data_source_values,
                        schemas,
                        saved_attrs,
                        prev_explicit,
                        remote_bindings,
                        wait_aliases,
                        provider,
                        reference_preparation: &mut reference_preparation,
                        session,
                    },
                )
                .await?;
                let plan_input_current = carina_core::resource::into_plan_input_current_map(
                    managed_current.clone(),
                    schemas,
                    sorted_resources,
                );
                let resolved_bindings = ResolvedBindings::pre_apply_live_with_stability(
                    LivePreApplyInputs {
                        managed: sorted_resources,
                        compositions: &parsed.compositions,
                        managed_current: &plan_input_current,
                        data_source_values,
                        remote_bindings: remote_bindings.as_admitted(),
                        wait_aliases,
                    },
                    &managed_stability,
                );
                let iterable_bindings = resolved_bindings.project_iterable_bindings();

                let (residual_deferred_for, deferred_create_targets) = target
                    .expand_partitioned(&iterable_bindings, session)
                    .map_err(AppError::DeferredForExpansion)?;
                let providers = target.parsed().providers.clone();
                target.compute_anonymous_identifiers(identity_context, &providers)?;
                let printed_warnings = warning_policy == DeferredForWarningPolicy::Print
                    && target.parsed().print_warnings();
                #[cfg(test)]
                let residual_warnings = target.parsed().warnings.clone();
                let parsed = target.parsed();
                #[cfg(test)]
                let post_expansion_deferred_for = parsed.deferred_for_expressions().clone();

                let pre_ids: HashSet<ResourceId> =
                    sorted_resources.iter().map(|r| r.id.clone()).collect();

                // A length delta means a loop materialized. Compare against the
                // input slice length (not the deduped `pre_ids` set) so the test is
                // a pure "did expansion add resources" check. Re-sort the augmented
                // set: `topological_sort` preserves declaration order for
                // independent resources (#1071), so already-planned resources keep
                // their relative order (carina#3132 re-sort stability requirement)
                // and the children are slotted in per their refs.
                let materialized = parsed.resources.len() != sorted_resources.len(); // allow: direct — topology (dependency sort)
                let resorted = if materialized {
                    sort_resources_by_dependencies(&parsed.resources)
                        .map_err(AppError::Validation)?
                } else {
                    sorted_resources.to_vec()
                };
                let new_child_ids: HashSet<ResourceId> = resorted
                    .iter()
                    .map(|r| r.id.clone())
                    .filter(|id| !pre_ids.contains(id))
                    .collect();

                // Exclude a child from the post-expansion refresh when re-reading it
                // would be wrong or redundant:
                //
                // - carina#3141: a child that is also a `moved` block `to` already
                //   holds the migrated state from `materialize_moved_states`.
                //   Re-reading it would overwrite that state with a `not_found`
                //   provider read (the state file still keys the old name, so no
                //   identifier resolves).
                // - carina#3145: a child applied on a previous run is in the state
                //   file but is not yet a desired resource when the phase-1 orphan
                //   pass runs (expansion is post-refresh), so that pass already
                //   live-read it under the same state name the child resolves to.
                //   Reading it again here is a redundant second provider call for
                //   the same address.
                let moved_targets: HashSet<ResourceId> = moved_pairs
                    .iter()
                    .map(|(_, to)| to.as_inner().clone())
                    .collect();
                let refreshable_child_ids = RefreshableChildIds(
                    new_child_ids
                        .iter()
                        .filter(|id| {
                            !moved_targets.contains(*id) && !already_refreshed.contains(*id)
                        })
                        .cloned()
                        .collect(),
                );

                Ok(DeferredForExpansion {
                    type_warnings: Vec::new(),
                    reference_preparation,
                    sorted_resources: resorted,
                    residual_deferred_for,
                    #[cfg(test)]
                    residual_warnings,
                    #[cfg(test)]
                    post_expansion_deferred_for,
                    deferred_create_targets,
                    new_child_ids,
                    refreshable_child_ids,
                    printed_warnings,
                })
            },
        )
        .await,
        AppError::Validation,
        warning_policy,
        Some(&mut type_warnings),
    );
    if let Some(warnings) = warnings {
        warnings.expansion = target.parsed().warnings.clone();
        warnings.provider.append(&mut type_warnings);
    } else if warning_policy == DeferredForWarningPolicy::Print {
        for warning in type_warnings.drain(..) {
            crate::commands::validate::print_provider_type_warning(&warning);
        }
    }
    let mut expansion = expansion?;
    expansion.type_warnings = type_warnings;
    Ok(expansion)
}

/// Unit-test adapter for focused expansion fixtures that predate the
/// production prelude. Production code cannot construct the prepared witness
/// from independently assembled maps.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn expand_same_config_deferred_for<E: Clone>(
    parsed: &ExpandedFile<E>,
    sorted_resources: &[Resource],
    managed_current: &HashMap<ResourceId, Current>,
    data_source_values: &DataSourceValues,
    schemas: &SchemaRegistry,
    saved_attrs: &LiftedSavedAttrs,
    prev_explicit: &HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    remote_bindings: &carina_core::upstream_exports::AdmittedRemoteBindings,
    wait_aliases: &[WaitAliasSpec],
    moved_targets: &HashSet<ResourceId>,
    already_refreshed: &HashSet<ResourceId>,
) -> Result<DeferredForExpansion, AppError> {
    // Comparison fixtures may synthesize empty schemas for resource types the
    // focused test did not declare. Those schemas are comparison-only: feeding
    // them into anonymous identity assignment would turn a pre-existing
    // pending id into a generated id during expansion and make the resource
    // look like a newly materialized loop child.
    let identity_context = WiringContext::new_for_test_with_additional_schemas(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &parsed.providers,
        schemas
            .iter()
            .map(|(provider, _, _, schema)| (provider.to_string(), schema.clone())),
    );
    let (comparison_schemas, comparison_provider) =
        carina_core::provider::comparison_fixture_for_test(
            schemas,
            sorted_resources.iter().map(|resource| &resource.id),
        );
    let mut move_plan: Plan = Plan::default();
    #[allow(clippy::iter_over_hash_type)]
    // commutative: hash order in the Plan effects Vec is harmless; only ResolvedMovePairs::from_saved_plan consumes it, pairing moves by key
    for target in moved_targets {
        let target = ResolvedResourceId::new(target.clone());
        move_plan.add(Effect::Move {
            from: target.clone(),
            to: target,
            origin: None,
        });
    }
    let moved_pairs = ResolvedMovePairs::from_saved_plan(move_plan.move_effects());
    let prepared = PreparedAddressPreservingDeferredForExpansion(DeferredForExpansionInputs {
        addressed: AddressedDeferredForExpansionInputs {
            sorted_resources: sorted_resources.to_vec(),
            wait_aliases: wait_aliases.to_vec(),
            already_refreshed: already_refreshed.clone(),
            state: AddressedState {
                refresh_rows: RefreshRows::default(),
                managed_current: managed_current.clone(),
                orphans: Orphans::new(),
                saved_attrs: saved_attrs.clone(),
                prev_explicit: prev_explicit.clone(),
                moved_pairs,
            },
        },
        data_source_values: data_source_values.clone(),
    });
    let mut expanded = parsed.clone();
    futures::executor::block_on(prepared.expand_parsed(
        &mut expanded,
        &comparison_schemas,
        &LoadedUpstreamBindings::for_test(remote_bindings.clone()),
        DeferredForWarningPolicy::Print,
        &comparison_provider,
        &identity_context,
    ))
}

/// Shared inputs for the refresh-and-lift constructors.
///
/// Grouped into a struct because the underlying phases need many of
/// the same inputs (provider, schemas, wait_aliases, …) and a flat
/// arg list would already trip the 7-argument lint here.
pub(crate) struct ExpandRefreshAndLiftInputs<'a, 'backend, P: HostProvider + HostNormalizer, E> {
    pub provider: &'a P,
    pub comparison_provider: &'a ProviderRouter,
    /// Address/metadata parity witness produced by the shared I/O-free
    /// prelude. Expansion cannot be invoked with independently assembled
    /// saved attributes, aliases, or exclusion sets.
    pub expansion: &'a mut E,
    pub warning_policy: DeferredForWarningPolicy,
    pub remote_bindings: &'a LoadedUpstreamBindings,
    pub state_file: &'a Option<StateFile>,
    pub saved_dep_bindings:
        &'a HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies>,
    pub refresh_phase: &'a RefreshPhase<'backend>,
    pub schemas: &'a carina_core::schema::SchemaRegistry,
    pub identity_context: &'a WiringContext,
}

/// Refresh-and-lift inputs whose schema registry is supplied by the validated
/// configuration owner rather than as an independently selectable argument.
pub(crate) struct ValidatedExpandRefreshAndLiftInputs<
    'a,
    'backend,
    P: HostProvider + HostNormalizer,
    E,
> {
    pub provider: &'a P,
    pub comparison_provider: &'a ProviderRouter,
    pub expansion: &'a mut E,
    pub warning_policy: DeferredForWarningPolicy,
    pub remote_bindings: &'a LoadedUpstreamBindings,
    pub state_file: &'a Option<StateFile>,
    pub saved_dep_bindings:
        &'a HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies>,
    pub refresh_phase: &'a RefreshPhase<'backend>,
}

/// Run the expand → child-refresh → hydrate → lift quartet in
/// lock-step for address-preserving raw-file state refresh.
async fn expand_refresh_and_lift_states<E: Clone, P: HostProvider + HostNormalizer>(
    parsed: &mut ExpandedFile<E>,
    inputs: ExpandRefreshAndLiftInputs<'_, '_, P, PreparedAddressPreservingDeferredForExpansion>,
) -> Result<Vec<Resource>, AppError> {
    let expansion = inputs
        .expansion
        .expand_parsed(
            parsed,
            inputs.schemas,
            inputs.remote_bindings,
            inputs.warning_policy,
            inputs.comparison_provider,
            inputs.identity_context,
        )
        .await?;
    finish_expanded_refresh_state(expansion, inputs).await
}

/// Live apply retains its validated owner through the same replacement-read
/// loop used by `plan`. Child settlement remains live-or-absent, never cached.
pub(crate) struct LiveReplacementReadInputs<'a, 'backend> {
    pub reconciled: ReconciledDeferredForExpansion,
    pub saved_dep_bindings:
        &'a HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies>,
    pub refresh_phase: &'a RefreshPhase<'backend>,
    pub cancel: &'a ShutdownToken,
}

pub(crate) async fn plan_validated_with_replacement_reads<E: Clone>(
    validated: ValidatedConfig<CanonicalResourcePair<E>>,
    inputs: LiveReplacementReadInputs<'_, '_>,
    environment: PostExpansionPlanEnvironment<'_>,
    row_request: RowRequest,
) -> Result<PostExpansionOutcome<ApplyMode, ValidatedConfig<PostExpansionConfiguration<E>>>, AppError>
{
    let ValidatedConfig {
        wiring, resources, ..
    } = validated;
    let ValidationReady {
        inner: canonical,
        origin,
        provider_plan,
    } = resources;
    let context = wiring.context();
    let child_saved_dep_bindings = HashMap::new();
    let compositions = canonical.parsed().compositions.clone();
    let reads = AddressedDataSourceReadInputs {
        graph_metadata: DataSourceReadGraphMetadata::from_expanded(canonical.parsed()),
        provider_context: context.provider_context(),
        provider: environment.provider,
        refresh_phase: Some(inputs.refresh_phase),
        compositions: &compositions,
        data_sources: environment.data_sources,
        remote_bindings: environment.remote_bindings,
        schemas: context.schemas(),
        saved_dep_bindings: inputs.saved_dep_bindings,
        cancel: Some(inputs.cancel),
    };
    let refresh_phase = inputs.refresh_phase;
    let loop_plan = plan_reads::plan_with_replacement_reads::<ApplyMode, E, _, _, _>(
        context,
        canonical,
        inputs.reconciled,
        reads,
        environment.clone(),
        row_request,
        |pending| async {
            Ok(match environment.state_file.as_ref() {
                Some(state_file) => pending
                    .settle_children_live(LiveExpandedChildrenInputs {
                        provider: environment.provider,
                        normalizer: environment.normalizer,
                        state_file,
                        saved_dep_bindings: &child_saved_dep_bindings,
                        refresh_phase,
                        schemas: context.schemas(),
                    })
                    .await?
                    .into_apply_settled(),
                None => pending
                    .settle_children_absent(context.schemas(), Some(refresh_phase))
                    .into_apply_settled(),
            })
        },
    )
    .await?;
    Ok(loop_plan
        .outcome
        .map_expanded_resources(|inner| ValidatedConfig {
            wiring,
            resources: ValidationReady {
                inner,
                origin,
                provider_plan,
            },
            config_state: std::marker::PhantomData,
        }))
}

async fn settle_expanded_children_live<E>(
    data: &mut PostExpansionPlanData<E>,
    children: ChildrenPending,
    inputs: LiveExpandedChildrenInputs<'_, '_>,
) -> Result<(), AppError> {
    refresh_expanded_children_live(
        &data.sorted_resources,
        &mut data.addressed,
        &mut data.data_source_values,
        &children,
        inputs,
    )
    .await
}

async fn settle_expanded_children_from_cache<E>(
    data: &mut PostExpansionPlanData<E>,
    children: ChildrenPending,
    inputs: CachedExpandedChildrenInputs<'_>,
) -> Result<(), AppError> {
    restore_expanded_children_from_cache(
        &data.sorted_resources,
        &mut data.addressed,
        &mut data.data_source_values,
        &children,
        inputs,
    )
    .await
}

fn settle_expanded_children_absent<E>(
    data: &mut PostExpansionPlanData<E>,
    children: ChildrenPending,
    schemas: &SchemaRegistry,
    refresh_phase: Option<&RefreshPhase<'_>>,
) {
    mark_expanded_children_absent(
        &data.sorted_resources,
        &mut data.addressed,
        &children,
        schemas,
        refresh_phase,
    );
}

async fn refresh_expanded_children_live(
    sorted_resources: &[Resource],
    addressed: &mut AddressedState,
    data_source_values: &mut DataSourceValues,
    children: &ChildrenPending,
    inputs: LiveExpandedChildrenInputs<'_, '_>,
) -> Result<(), AppError> {
    if children.printed_warnings {
        inputs.refresh_phase.note_external_line();
    }
    if !children.new_child_ids.is_empty() {
        // Phase 2: read materialised children that were neither moved targets
        // nor already refreshed orphan rows.
        let projected_state = addressed.projected_state(Some(inputs.state_file));
        let selected = children
            .refreshable_child_ids
            .select(sorted_resources, &addressed.orphans);
        refresh_resource_set(
            RefreshResourceSetInputs {
                provider: inputs.provider,
                refresh_phase: inputs.refresh_phase,
                refresh_rows: &addressed.refresh_rows,
                state_file: Some(inputs.state_file),
                schemas: inputs.schemas,
                saved_dep_bindings: inputs.saved_dep_bindings,
            },
            selected,
            &mut addressed.managed_current,
        )
        .await?;

        // Phase 2.5: carry saved attributes into newly read children. Keeping
        // hydration in the shared live transition prevents plan and apply from
        // diverging.
        hydrate_prior_data_source_values(
            &mut addressed.managed_current,
            data_source_values,
            &mut addressed.orphans,
            inputs.normalizer,
            &addressed.saved_attrs,
            &projected_state,
        )
        .await?;
    }
    lift_prior_state_enum_leaves(
        &mut addressed.managed_current,
        &mut addressed.orphans,
        sorted_resources,
        inputs.schemas,
    );
    Ok(())
}

async fn restore_expanded_children_from_cache(
    sorted_resources: &[Resource],
    addressed: &mut AddressedState,
    data_source_values: &mut DataSourceValues,
    children: &ChildrenPending,
    inputs: CachedExpandedChildrenInputs<'_>,
) -> Result<(), AppError> {
    if !children.new_child_ids.is_empty() {
        let projected_state = addressed.projected_state(Some(inputs.state_file));
        for resource in children
            .refreshable_child_ids
            .select(sorted_resources, &addressed.orphans)
        {
            let current = inputs.state_file.build_state_for_resource(&resource.id);
            addressed
                .managed_current
                .insert(resource.id.clone(), current);
        }
        hydrate_prior_data_source_values(
            &mut addressed.managed_current,
            data_source_values,
            &mut addressed.orphans,
            inputs.normalizer,
            &addressed.saved_attrs,
            &projected_state,
        )
        .await?;
    }
    lift_prior_state_enum_leaves(
        &mut addressed.managed_current,
        &mut addressed.orphans,
        sorted_resources,
        inputs.schemas,
    );
    Ok(())
}

fn mark_expanded_children_absent(
    sorted_resources: &[Resource],
    addressed: &mut AddressedState,
    children: &ChildrenPending,
    schemas: &SchemaRegistry,
    refresh_phase: Option<&RefreshPhase<'_>>,
) {
    if children.printed_warnings
        && let Some(refresh_phase) = refresh_phase
    {
        refresh_phase.note_external_line();
    }
    for resource in children
        .refreshable_child_ids
        .select(sorted_resources, &addressed.orphans)
    {
        addressed
            .managed_current
            .insert(resource.id.clone(), Current::absent(resource.id.clone()));
    }
    lift_prior_state_enum_leaves(
        &mut addressed.managed_current,
        &mut addressed.orphans,
        sorted_resources,
        schemas,
    );
}

async fn finish_expanded_refresh_state<
    P: HostProvider + HostNormalizer,
    E: PreparedExpansionInputs,
>(
    expansion: DeferredForExpansion,
    inputs: ExpandRefreshAndLiftInputs<'_, '_, P, E>,
) -> Result<Vec<Resource>, AppError> {
    let DeferredForExpansion {
        type_warnings: _,
        reference_preparation: _,
        sorted_resources,
        residual_deferred_for: _,
        #[cfg(test)]
            residual_warnings: _,
        #[cfg(test)]
            post_expansion_deferred_for: _,
        deferred_create_targets: _,
        new_child_ids,
        refreshable_child_ids,
        printed_warnings,
    } = expansion;
    let children = ChildrenPending {
        new_child_ids,
        refreshable_child_ids,
        printed_warnings,
    };
    let state_file = inputs.state_file.as_ref();
    let DeferredForExpansionInputs {
        addressed,
        data_source_values,
    } = inputs.expansion.inputs_mut();
    let addressed = &mut addressed.state;
    if let Some(state_file) = state_file {
        refresh_expanded_children_live(
            &sorted_resources,
            addressed,
            data_source_values,
            &children,
            LiveExpandedChildrenInputs {
                provider: inputs.provider,
                normalizer: inputs.provider,
                state_file,
                saved_dep_bindings: inputs.saved_dep_bindings,
                refresh_phase: inputs.refresh_phase,
                schemas: inputs.schemas,
            },
        )
        .await?;
    } else {
        mark_expanded_children_absent(
            &sorted_resources,
            addressed,
            &children,
            inputs.schemas,
            Some(inputs.refresh_phase),
        );
    }

    Ok(sorted_resources)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn create_plan_from_parsed_with_upstream_with_ctx<
    E: Clone,
    C: carina_core::parser::PlanProviderConfigurations,
>(
    validated: ValidatedConfig<CanonicalResourcePair<E>>,
    provider_configs: &C,
    state_file: &carina_state::ObservedStateFile,
    refresh: bool,
    progress_sink: ProgressSink,
    remote_bindings: &LoadedUpstreamBindings,
    state_block_claims: &StateBlockClaims,
    resolved_state_block_targets: &ResolvedStateBlockTargets,
    row_request: RowRequest,
) -> Result<ValidatedConfig<ExpandedPlanContext<E>>, AppError> {
    let ValidatedConfig {
        wiring,
        resources: canonical_resources,
        config_state: _,
    } = validated;
    let provider_plan = canonical_resources.provider_plan.clone();
    let resources = {
        let context = wiring.context();
        canonical_resources
            .try_map_async_preserving_binding_use_resolution(|canonical_resources| async move {
                create_plan_from_parsed_with_upstream_with_ctx_inner(
                    context,
                    canonical_resources,
                    provider_configs,
                    &provider_plan,
                    state_file,
                    refresh,
                    progress_sink,
                    remote_bindings,
                    state_block_claims,
                    resolved_state_block_targets,
                    row_request,
                )
                .await
            })
            .await?
    };
    Ok(ValidatedConfig {
        wiring,
        resources,
        config_state: std::marker::PhantomData,
    })
}

#[allow(clippy::too_many_arguments)]
async fn create_plan_from_parsed_with_upstream_with_ctx_inner<
    E: Clone,
    C: carina_core::parser::PlanProviderConfigurations,
>(
    ctx: &WiringContext,
    canonical_resources: CanonicalResourcePair<E>,
    provider_configs: &C,
    provider_plan: &provider_mod::ProviderPlan,
    state_file: &carina_state::ObservedStateFile,
    refresh: bool,
    progress_sink: ProgressSink,
    remote_bindings: &LoadedUpstreamBindings,
    state_block_claims: &StateBlockClaims,
    resolved_state_block_targets: &ResolvedStateBlockTargets,
    row_request: RowRequest,
) -> Result<ExpandedPlanContext<E>, AppError> {
    let color_mode = ctx.runtime().color_mode();
    let parsed = canonical_resources.parsed();
    let raw_provider_configs = provider_configs.plan_provider_configs();
    // Mutable: a same-config deferred-for loop is expanded into concrete
    // resources *after* refresh (carina#3132) and the augmented set is
    // re-sorted in place below. Every use up to that point sees the
    // pre-expansion set (the loop's iterable source — e.g. `let cert` —
    // is a normal top-level resource already here and refreshed by the
    // normal phase-1 pass; only the loop's generated children are added).
    // carina#3181: `parsed.resources` is managed-only and
    // `parsed.data_sources` holds the `read`-keyword resources. Only
    // managed resources participate in the dependency sort; data sources
    // are refreshed in a later phase against the already-populated
    // `managed_current`.
    // Initialize the exact provider routes before automatic move detection;
    // create-only matching needs each owning instance's comparison scope.
    let provider =
        build_provider_router(ctx, provider_configs, progress_sink, provider_plan).await?;
    let expansion_prelude = DeferredForExpansionPrelude::new(
        &canonical_resources,
        &resolved_state_block_targets.removed_from,
        state_file,
        ctx.schemas(),
    )?
    .detect_moves(
        ctx,
        &provider,
        &parsed.data_sources,
        raw_provider_configs,
        state_block_claims,
    )?;
    // Refresh phases borrow the exact list retained by the typed prelude; no
    // second owned resource graph can diverge before the transition below.
    let sorted_resources = expansion_prelude.sorted_resources();
    let data_sources: Vec<DataSource> = parsed.data_sources.clone();
    let mut managed_current: HashMap<ResourceId, Current> = HashMap::new();

    // The prelude owns lifted saved attributes, authoring metadata, wait
    // aliases, and the pre-expansion resource order. It is consumed only
    // after refresh/hydration, when the shared I/O-free transition applies
    // moves/renames and seals the inputs accepted by expansion.
    // Ids the phase-1 orphan pass already performed a live provider read
    // for this run. A for-loop child applied on a previous run is in the
    // state file but not yet a desired resource at orphan time (expansion
    // is post-refresh), so the orphan pass live-reads it under the same
    // state name the child later resolves to. `expand_same_config_deferred_for`
    // excludes these from the post-expansion child refresh so the same
    // address is not read twice (carina#3145). Mirrored by the apply path
    // in `commands/apply/mod.rs`.
    let mut orphan_refreshed_ids: HashSet<ResourceId> = HashSet::new();
    let mut orphans = Orphans::new();

    let progress_backend = ProgressBackend::new(color_mode, progress_sink);
    let refresh_phase = refresh.then(|| RefreshPhase::start(&progress_backend));
    // Provider reads do not retain Carina-only dependency metadata. Build the
    // restoration map once so both managed refresh and the unconditional
    // data-source phase consume the same snapshot.
    let saved_dep_bindings = expansion_prelude.saved_dependency_bindings();
    let reconciled_expansion = if let Some(refresh_phase) = refresh_phase.as_ref() {
        // Read states for all resources concurrently using the identifier from
        // state. An address with no row is absent; a persisted row without an
        // identifier remains present and invalid so planning can fail closed.
        // Skip composition resources (module attribute containers) — they have no infrastructure.
        let provider_ref = &provider;
        // Refresh in two phases so data sources can see concrete values
        // from their dependencies (#1683). Phase 1: managed resources in
        // parallel. Phase 2: data sources whose input attributes have
        // been resolved against phase 1's `managed_current`.
        expansion_prelude
            .refresh_managed_resource_set(
                ProjectedPhase1RefreshInputs {
                    provider: provider_ref,
                    refresh_phase,
                    schemas: ctx.schemas(),
                },
                &mut managed_current,
            )
            .await?;

        // Refresh orphaned resources (#844). These are tracked in state
        // but removed from the .crn config — they're looked up by their
        // *old* address. Must run before automatic address reconciliation so
        // the transfer has the source state entries to move.
        if state_file.is_some() {
            let loaded_orphans = expansion_prelude.loaded_orphans(std::iter::empty());
            let refreshed = refresh_loaded_orphans(
                provider_ref,
                loaded_orphans,
                refresh_phase,
                state_file.as_ref(),
                ctx.schemas(),
            )
            .await?;
            orphan_refreshed_ids.extend(
                refreshed
                    .iter()
                    .filter(|(_id, loaded)| match loaded.current() {
                        Current::Absent(_state) => false,
                        Current::Present(_present) => true,
                        Current::CreateInFlight(_pending) => true,
                        Current::CreateOutcomeUnknown(_unknown) => true,
                        Current::MissingIdentifier(_state) => true,
                    })
                    .map(|(id, _loaded)| id.clone()),
            );
            orphans = refreshed.into_plan_orphans();
        }

        // Hydrate now — before phase 2 resolves data source refs — so
        // any attributes the provider's read() didn't return are
        // available when building the binding map (#1685).
        hydrate_prior_managed_states(
            &mut managed_current,
            &mut orphans,
            &provider,
            expansion_prelude.saved_attrs(),
            state_file.as_ref(),
        )
        .await?;

        // Transfer state for explicit `moved` blocks and every anonymous
        // address move detectable before phase 2, including anonymous →
        // let-bound moves (#1685). ResourceRef-derived anonymous identities
        // use the typed late-reconciliation pass after plan preparation.
        expansion_prelude
            .bind_projected_phase1_state(managed_current, orphans, orphan_refreshed_ids)
            .reconcile_addresses(color_mode, parsed, DeferredForWarningPolicy::Print)?
    } else {
        // --refresh=false: use cached state from state file instead of calling provider.read()
        if state_file.is_some() {
            for resource in sorted_resources {
                let (loaded_id, current) = expansion_prelude.build_current(&resource.id);
                managed_current.insert(loaded_id, current);
            }

            // Also include orphaned resources from state file
            orphans = expansion_prelude
                .loaded_orphans(std::iter::empty())
                .into_plan_orphans();

            // Transfer state for explicit and detected anonymous address
            // moves so later ref and data-source-input resolution sees the
            // reconciled state view (#1685).
            hydrate_prior_managed_states(
                &mut managed_current,
                &mut orphans,
                &provider,
                expansion_prelude.saved_attrs(),
                state_file.as_ref(),
            )
            .await?;
        } else {
            // No state file: all resources are new (not found)
            for resource in sorted_resources {
                managed_current.insert(resource.id.clone(), Current::absent(resource.id.clone()));
            }
        }
        expansion_prelude
            .bind_projected_phase1_state(managed_current, orphans, orphan_refreshed_ids)
            .reconcile_addresses(color_mode, parsed, DeferredForWarningPolicy::Print)?
    };

    // Phase 2 is unconditional even for --refresh=false. The shared ascending
    // loop alone turns actual replacements into pinned apply-time reads.
    let child_saved_dep_bindings = HashMap::new();
    let loop_plan = plan_reads::plan_with_replacement_reads::<PlanMode, E, _, _, _>(
        ctx,
        canonical_resources.clone(),
        reconciled_expansion,
        AddressedDataSourceReadInputs {
            graph_metadata: DataSourceReadGraphMetadata::from_expanded(parsed),
            provider_context: ctx.provider_context(),
            provider: &provider,
            refresh_phase: refresh_phase.as_ref(),
            compositions: &parsed.compositions,
            data_sources: &data_sources,
            remote_bindings,
            schemas: ctx.schemas(),
            saved_dep_bindings: &saved_dep_bindings,
            cancel: None,
        },
        PostExpansionPlanEnvironment {
            data_sources: &data_sources,
            provider: &provider,
            normalizer: &provider,
            provider_configs: raw_provider_configs,
            remote_bindings,
            state_file,
            state_block_claims,
            resolved_state_block_targets,
            preparation_errors: None,
        },
        row_request,
        |pending_expansion| async {
            Ok(match (refresh_phase.as_ref(), state_file.as_ref()) {
                (Some(refresh_phase), Some(state_file)) => pending_expansion
                    .settle_children_live(LiveExpandedChildrenInputs {
                        provider: &provider,
                        normalizer: &provider,
                        state_file,
                        saved_dep_bindings: &child_saved_dep_bindings,
                        refresh_phase,
                        schemas: ctx.schemas(),
                    })
                    .await?
                    .into_plan_settled(),
                (None, Some(state_file)) => pending_expansion
                    .settle_children_from_cache(CachedExpandedChildrenInputs {
                        normalizer: &provider,
                        state_file,
                        schemas: ctx.schemas(),
                    })
                    .await?
                    .into_plan_settled(),
                (_, None) => pending_expansion
                    .settle_children_absent(ctx.schemas(), refresh_phase.as_ref())
                    .into_plan_settled(),
            })
        },
    )
    .await?;
    drop(refresh_phase);
    let outcome = loop_plan.outcome;
    let (artifacts, plan, sorted_resources, unresolved_resources, name_override_cleanup) =
        match outcome {
            PostExpansionOutcome::Planned(PostExpansionPlan {
                plan,
                artifacts,
                resources,
            }) => (
                artifacts,
                PlanOutcome::Planned(plan),
                resources.resolved,
                resources.unresolved,
                resources.name_override_cleanup,
            ),
            PostExpansionOutcome::Diagnostics(diagnostics) => {
                let PostExpansionDiagnostics {
                    artifacts,
                    plan,
                    errors,
                } = diagnostics;
                (
                    artifacts,
                    PlanOutcome::Diagnostics(DiagnosticPlan { plan, errors }),
                    Vec::new(),
                    Vec::new(),
                    Default::default(),
                )
            }
        };
    let PostExpansionArtifacts {
        expanded_resources,
        residual_deferred_for,
        compositions,
        data_sources,
        managed_current,
        data_source_values,
        moved_origins,
        prev_explicit,
        wait_aliases: _,
    } = artifacts;
    let expansion_trace = expanded_resources.parsed().expansion_trace.clone();
    let result = ExpandedPlanContext::new(
        PlanContext {
            plan,
            name_override_cleanup,
            provider,
            observation_authority: state_file.authority().clone(),
            // Keep the evaluated desired view distinct from the authored
            // pre-resolution snapshot. Before carina#3861 this field was filled
            // with `paired_unresolved_resources`; for let-bound resources that
            // pairing deliberately prefers `unresolved_parsed` and therefore
            // restored unevaluated calls such as `secret("...")`. Anonymous
            // resources have no binding and kept this evaluated view, producing
            // the bound/anonymous saved-plan divergence.
            sorted_resources,
            unresolved_resources,
            compositions,
            data_sources,
            managed_current,
            data_source_values,
            moved_origins,
            upstream_snapshot: remote_bindings.as_admitted().clone(),
            prev_explicit,
            residual_deferred_for,
            expansion_trace,
        },
        expanded_resources,
    );
    #[cfg(test)]
    let result = ExpandedPlanContext {
        candidate_passes: loop_plan.passes,
        ..result
    };
    Ok(result)
}

fn resolved_state_row_id(
    row: &carina_state::ResourceState,
    provider_instance: Option<String>,
) -> ResolvedResourceId {
    ResolvedResourceId::with_provider_identity(
        row.provider.clone(),
        row.resource_type.clone(),
        row.identity.clone(),
        provider_instance,
    )
}

/// One operator-authored move whose state source and desired destination have
/// both been resolved to scheduler addresses.
///
/// Keeping destination membership with the validated move lets the mutating
/// plan path transfer state while read-only consumers reuse the
/// exact same address resolution without fabricating a move pair themselves.
fn resolve_explicit_moved_blocks(
    state_blocks: &[StateBlock],
    state_file: &Option<StateFile>,
    mut desired_id: impl FnMut(&StateBlockAddress) -> Option<ResolvedResourceId>,
    warn_missing: &mut dyn FnMut(String),
) -> Result<AddressedMoves, AppError> {
    AddressedMoves::resolve(state_blocks, |addresses| {
        let from = addresses.from();
        let to = addresses.to();
        // `from`/`to` syntax has no provider-instance slot. Recover source
        // routing from state and destination routing from the finalized
        // desired resource set before minting the typed move.
        let resolved_from = state_file.as_ref().and_then(|state| {
            state
                .find_resource_by_state_block_address(&from)
                .map(|row| resolved_state_row_id(row, row.directives.provider_instance.clone()))
        });
        let Some(resolved_from) = resolved_from else {
            let to_exists = state_file
                .as_ref()
                .is_some_and(|state| state.find_resource_by_state_block_address(&to).is_some());
            if !to_exists {
                warn_missing(format!(
                    "warning: moved block from {} '{}' to {} '{}' was not applied: {} not found in state",
                    from.display_type(),
                    from.name_str(),
                    to.display_type(),
                    to.name_str(),
                    from.name_str()
                ));
            }
            return Ok(None);
        };
        let desired_to = desired_id(&to);
        let target_is_desired = desired_to.is_some();
        let resolved_to = desired_to.unwrap_or_else(|| to.to_unrouted_resource_id());
        Ok(Some((resolved_from, resolved_to, target_is_desired)))
    })
}

/// Resolve every explicit and late anonymous move against one materialized
/// configuration. Callers receive the opaque pair set rather than
/// constructing tuple slices at individual command sites.
pub(crate) fn resolve_moved_pairs<E>(
    ctx: &WiringContext,
    parsed: &ExpandedFile<E>,
    resources: &[Resource],
    data_sources: &[DataSource],
    state_file: &Option<StateFile>,
) -> Result<ResolvedMovePairs, AppError> {
    let mut suppress_warning = |_: String| {};
    let explicit = resolve_explicit_moved_blocks(
        &parsed.state_blocks,
        state_file,
        |to| find_desired_id(to, resources.iter().map(|resource| &resource.id)),
        &mut suppress_warning,
    )?;
    let mut moved_pairs = ResolvedMovePairs::from_addressed_moves(explicit);
    let state_block_claims =
        resolve_state_block_claims(&parsed.state_blocks, state_file, resources, ctx.schemas());
    let comparison = MetadataComparisonResolver::new(resources.iter().map(|resource| &resource.id));
    let automatic = detect_late_anonymous_moves(LateAnonymousMoveDetectionInputs {
        ctx,
        comparison: &comparison,
        resources,
        data_sources,
        state_file: state_file.as_ref(),
        state_block_claims: &state_block_claims,
        providers: &parsed.providers,
        initial_moved_pairs: moved_pairs.as_slice(),
    })?;
    for resolved_move in automatic {
        moved_pairs = updated_move_pairs(
            &moved_pairs,
            &resolved_move,
            MoveOverlapPolicy::ComposeForward,
        )?;
    }
    Ok(moved_pairs)
}

/// Pre-process moved blocks by transferring the typed orphan/current state,
/// `prev_explicit`, and `saved_attrs` from the old resource name to the new
/// name.
///
/// This must be called BEFORE `create_plan()` so the differ sees the moved
/// resource's state under its new name and can produce Update/Replace effects
/// if attributes differ between state and desired. An undeclared destination
/// remains an orphan and is re-keyed as one value so its binding/directives
/// travel with its provider state. Transferring
/// `prev_explicit` ensures attribute removals are detected; transferring
/// `saved_attrs` ensures hydrated attributes are found under the new name.
///
/// Returns a list of active Move pairs (from, to) where the `from` resource
/// existed in state. Callers use this to add Move effects to the plan.
#[cfg(test)]
fn materialize_moved_states(
    color_mode: crate::output_style::ColorMode,
    managed_current: &mut HashMap<ResourceId, Current>,
    orphans: &mut Orphans,
    prev_explicit: &mut HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    saved_attrs: &mut LiftedSavedAttrs,
    state_blocks: &[StateBlock],
    state_file: &Option<StateFile>,
) -> Result<ResolvedMovePairs, AppError> {
    materialize_moved_states_with_warning_sink(
        managed_current,
        orphans,
        prev_explicit,
        saved_attrs,
        state_blocks,
        state_file,
        &mut |warning| eprintln!("{}", warning.yellow(color_mode)),
    )
}

fn materialize_moved_states_with_warning_sink(
    managed_current: &mut HashMap<ResourceId, Current>,
    orphans: &mut Orphans,
    prev_explicit: &mut HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    saved_attrs: &mut LiftedSavedAttrs,
    state_blocks: &[StateBlock],
    state_file: &Option<StateFile>,
    warn_missing: &mut dyn FnMut(String),
) -> Result<ResolvedMovePairs, AppError> {
    let resolved_moves = resolve_explicit_moved_blocks(
        state_blocks,
        state_file,
        |to| find_desired_id(to, managed_current.keys()),
        warn_missing,
    )?;

    for ResolvedExplicitMove {
        resolved_move,
        target_is_desired,
    } in resolved_moves.iter()
    {
        let authority = resolved_move.authority();

        // Transfer state from the old name to the new name so the
        // differ compares desired(to) against actual(from).
        let transfer = if *target_is_desired {
            promote_orphan_or_move_current_state(
                managed_current,
                orphans,
                &authority,
                state_file.as_ref(),
            )?
        } else if orphans.rekey(&authority) || rekey_current_for_move(managed_current, &authority)?
        {
            MoveTransferOutcome::Transferred
        } else {
            classify_unloaded_move_source(state_file.as_ref(), authority.from())
        };
        match transfer {
            MoveTransferOutcome::Transferred | MoveTransferOutcome::SourceHasNoCurrentInstance => {}
            MoveTransferOutcome::NotLoaded => {
                return Err(AppError::MoveSourceNotLoaded {
                    from: Box::new(resolved_move.from().clone()),
                    to: Box::new(resolved_move.to().clone()),
                });
            }
        }

        // Transfer prev_explicit so the differ detects attribute
        // removals under the new resource name.
        if let Some(keys) = prev_explicit.remove(authority.from()) {
            prev_explicit.insert(authority.to().clone(), keys);
        }

        // Transfer saved_attrs so create_plan can look up saved
        // attributes under the new resource name.
        saved_attrs.remap_resource_id(authority.from(), authority.to().clone());
    }

    Ok(ResolvedMovePairs::from_addressed_moves(resolved_moves))
}

fn promote_orphan_or_move_current_state(
    managed_current: &mut HashMap<ResourceId, Current>,
    orphans: &mut Orphans,
    authority: &MoveAuthority<'_>,
    state_file: Option<&StateFile>,
) -> Result<MoveTransferOutcome, carina_core::differ::CurrentMoveRoutingMismatch> {
    if let Some(current) = orphans.take_rebound(authority) {
        managed_current.insert(authority.to().clone(), current);
        Ok(MoveTransferOutcome::Transferred)
    } else if rekey_current_for_move(managed_current, authority)? {
        Ok(MoveTransferOutcome::Transferred)
    } else {
        Ok(classify_unloaded_move_source(state_file, authority.from()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveTransferOutcome {
    Transferred,
    SourceHasNoCurrentInstance,
    NotLoaded,
}

fn classify_unloaded_move_source(
    state_file: Option<&StateFile>,
    source: &ResourceId,
) -> MoveTransferOutcome {
    match state_file.and_then(|state_file| state_file.find_resource_for_id(source)) {
        Some(row) if !row.has_current_instance() => MoveTransferOutcome::SourceHasNoCurrentInstance,
        Some(_row) => MoveTransferOutcome::NotLoaded,
        None => MoveTransferOutcome::NotLoaded,
    }
}

pub fn resolve_state_block_claims(
    blocks: &[StateBlock],
    state_file: &Option<StateFile>,
    desired: &[Resource],
    registry: &SchemaRegistry,
) -> StateBlockClaims {
    resolve_state_blocks(blocks, state_file, desired, registry).claims
}

pub fn resolve_state_blocks(
    blocks: &[StateBlock],
    state_file: &Option<StateFile>,
    desired: &[Resource],
    _registry: &SchemaRegistry,
) -> StateBlockResolution {
    let mut from = HashSet::new();
    let mut to = HashSet::new();
    let resolved_removed_from = ResolvedRemovedClaims::resolve(blocks, state_file.as_ref());

    for block in blocks {
        match block {
            StateBlock::Moved { addresses } => {
                let moved_from = addresses.from();
                let moved_to = addresses.to();
                if state_file.as_ref().is_some_and(|sf| {
                    sf.find_resource_by_state_block_address(&moved_from)
                        .is_some()
                }) {
                    from.insert(moved_from);
                    to.insert(moved_to);
                }
            }
            StateBlock::Removed { .. } => {}
            StateBlock::Import {
                to: import_to, id, ..
            } => {
                let Some(resource) = import_to.find_resource(desired) else {
                    continue;
                };
                if state_block_import(
                    ResolvedResourceId::new(resource.id.clone()),
                    state_file.as_ref(),
                    || id.clone(),
                )
                .is_some()
                {
                    to.insert(import_to.clone());
                }
            }
        }
    }

    from.extend(resolved_removed_from.addresses());
    StateBlockResolution {
        claims: StateBlockClaims::new(from, to),
        targets: ResolvedStateBlockTargets {
            removed_from: resolved_removed_from,
        },
    }
}

pub fn validate_plan_time_state_block_collisions(
    desired: &ResolvedDesiredAddresses<'_>,
    moved_pairs: &[(ResolvedResourceId, ResolvedResourceId)],
    resolved_targets: &ResolvedStateBlockTargets,
    state_file: &Option<StateFile>,
) -> Result<(), AppError> {
    for (from, _to) in moved_pairs {
        if desired.can_produce(from) {
            return Err(AppError::Validation(format!(
                "moved/rename pair from {} collides with a desired resource: applying this plan would both upsert and clean up the same resource id",
                from.human()
            )));
        }
    }

    for from in resolved_targets.removed_from.ids() {
        if desired.can_produce(from) {
            return Err(AppError::Validation(format!(
                "removed block from {} collides with desired resource {}: applying this plan would both upsert and clean up the same resource id",
                from.human(),
                from.human()
            )));
        }
    }

    let mut seen_to: HashMap<&ResolvedResourceId, &ResolvedResourceId> = HashMap::new();
    let mut seen_from: HashMap<&ResolvedResourceId, &ResolvedResourceId> = HashMap::new();
    for (from, to) in moved_pairs {
        match seen_to.entry(to) {
            Entry::Occupied(first) => {
                return Err(AppError::Validation(format!(
                    "two moved/rename pairs resolve to the same target {}: {} -> {} and {} -> {} would overwrite state during plan application",
                    to.human(),
                    first.get().human(),
                    to.human(),
                    from.human(),
                    to.human()
                )));
            }
            Entry::Vacant(slot) => {
                slot.insert(from);
            }
        }

        match seen_from.entry(from) {
            Entry::Occupied(first_to) => {
                return Err(AppError::Validation(format!(
                    "two moved/rename pairs share the same source {}: {} -> {} and {} -> {} cannot both transfer the same state entry",
                    from.human(),
                    from.human(),
                    first_to.get().human(),
                    from.human(),
                    to.human()
                )));
            }
            Entry::Vacant(slot) => {
                slot.insert(to);
            }
        }
    }

    let Some(sf) = state_file.as_ref() else {
        return Ok(());
    };

    for (from, to) in moved_pairs {
        let from_exists = sf
            .find_resource(&from.provider, &from.resource_type, from.identity_str())
            .is_some();
        if from == to && from_exists {
            return Err(AppError::Validation(format!(
                "moved block from and to name the same address {}: a self-move cannot transfer state",
                from.human()
            )));
        }
        let to_exists = sf
            .find_resource(&to.provider, &to.resource_type, to.identity_str())
            .is_some();
        if from_exists && to_exists {
            return Err(AppError::Validation(format!(
                "moved/rename pair {} -> {} would overwrite an existing state entry at {}: applying this plan would drop the occupied target state row",
                from.human(),
                to.human(),
                to.human()
            )));
        }
    }

    Ok(())
}

/// Look up `to`'s full id (with any routed `provider_instance`) in
/// `desired` by matching a [`StateBlockAddress`] against the routed
/// `ResourceId` keys. `StateBlockAddress` is routing-agnostic by
/// construction, so this is the only place the routing for the
/// destination of a `moved { ... }` block can be derived. Returns
/// `None` when no matching key exists, so callers can chain across
/// multiple maps with `.or_else(...)` (carina#3324).
fn find_desired_id<'a>(
    to: &StateBlockAddress,
    mut desired: impl Iterator<Item = &'a ResourceId>,
) -> Option<ResolvedResourceId> {
    desired
        .find(|resource_id| to.matches_resource_id(resource_id))
        .cloned()
        .and_then(ResolvedResourceId::try_new)
}

fn outcome_unknown_import_replacements(
    state_blocks: &[StateBlock],
    state_file: &Option<StateFile>,
    desired_resources: &[Resource],
) -> HashSet<OutcomeUnknownImportReplacement> {
    state_blocks
        .iter()
        .filter_map(|block| {
            let StateBlock::Import { to, id, .. } = block else {
                return None;
            };
            let resource = to.find_resource(desired_resources)?;
            state_block_import(
                ResolvedResourceId::new(resource.id.clone()),
                state_file.as_ref(),
                || id.clone(),
            )?
            .outcome_unknown_replacement
        })
        .collect()
}

struct StateBlockImport {
    effect: Effect,
    outcome_unknown_replacement: Option<OutcomeUnknownImportReplacement>,
}

/// Resolve one import block through the single target-disposition seam.
///
/// A create-outcome-unknown replacement witness can leave this function only
/// beside the `Effect::Import` for the same fully routed resource ID.
fn state_block_import(
    id: ResolvedResourceId,
    state_file: Option<&StateFile>,
    identifier: impl FnOnce() -> Value,
) -> Option<StateBlockImport> {
    match try_state_block_import(id, state_file, || {
        Ok::<_, std::convert::Infallible>(identifier())
    }) {
        Ok(import) => import,
        Err(never) => match never {},
    }
}

fn try_state_block_import<E>(
    id: ResolvedResourceId,
    state_file: Option<&StateFile>,
    identifier: impl FnOnce() -> Result<Value, E>,
) -> Result<Option<StateBlockImport>, E> {
    let disposition = state_file
        .map(|state| state.import_target_disposition_for_id(id.as_inner()))
        .unwrap_or(carina_state::ImportTargetDisposition::Vacant);
    Ok(match disposition {
        carina_state::ImportTargetDisposition::Vacant => Some(StateBlockImport {
            effect: Effect::Import {
                id,
                identifier: identifier()?,
            },
            outcome_unknown_replacement: None,
        }),
        carina_state::ImportTargetDisposition::ReplaceCreateOutcomeUnknown => {
            let (effect, replacement) = Effect::import_replacing_outcome_unknown(id, identifier()?);
            Some(StateBlockImport {
                effect,
                outcome_unknown_replacement: Some(replacement),
            })
        }
        carina_state::ImportTargetDisposition::Occupied => None,
    })
}

pub struct StateBlockEvaluationContext<'a> {
    pub removed: &'a ResolvedRemovedClaims,
    pub bindings: &'a carina_core::binding_index::ResolvedBindings,

    pub session: &'a ValidationProviderCatalog<'a>,
}

/// Add state block effects (import/removed/moved) to the plan.
///
/// State blocks become no-ops on subsequent runs when:
/// - Import: the resource already exists in state
/// - Removed: the resource does not exist in state
/// - Moved: the old resource does not exist in state (already moved)
///
/// For `moved` blocks, `materialize_moved_states()` must be called before
/// `create_plan()` to transfer state entries. The pre-computed `moved_pairs`
/// are passed here to add Move effects without re-checking state.
///
/// This function also removes Delete effects for resources covered by
/// `removed` blocks, since those operations manage state without
/// destroying infrastructure.
pub fn add_state_block_effects<D>(
    plan: &mut impl carina_core::planning_state::StatePlanEdits,
    state_blocks: &[StateBlock],
    state_file: &Option<StateFile>,
    moved_pairs: &[(ResolvedResourceId, ResolvedResourceId)],
    desired_resources: &[Resource<
        ModuleSource,
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
        D,
    >],
    context: StateBlockEvaluationContext<'_>,
) -> Result<(), carina_core::resolver::ResolutionError> {
    // Import identifier expressions use the same bindings as resource attributes.
    let StateBlockEvaluationContext {
        removed,
        bindings,
        session,
    } = context;
    // Collect resource IDs that are covered by removed blocks
    // to suppress orphan Delete effects
    let mut suppress_delete: std::collections::HashSet<ResourceId> =
        std::collections::HashSet::new();
    let mut suppress_create: std::collections::HashSet<ResourceId> =
        std::collections::HashSet::new();
    let mut suppress_identifier_errors: std::collections::HashSet<StateBlockAddress> =
        std::collections::HashSet::new();
    let desired_ids: std::collections::HashSet<ResourceId> = desired_resources
        .iter()
        .map(|resource| resource.id.clone())
        .collect();

    let mut new_effects: Vec<Effect> = Vec::new();

    for block in state_blocks {
        match block {
            StateBlock::Import { to, to_span: _, id } => {
                // carina#3329: resolve any `${binding.attr}` segments in `id`
                // against the same binding view as resource attributes.
                // Managed-resource inputs may still wait for apply.
                let Some(import) = try_state_block_import(
                    resolve_import_target(to, desired_resources),
                    state_file.as_ref(),
                    || carina_core::resolver::resolve_value_for_plan(id, bindings, session),
                )?
                else {
                    continue;
                };
                let StateBlockImport {
                    effect,
                    outcome_unknown_replacement: _,
                } = import;
                let target_id = effect.resource_id().clone();
                let Effect::Import {
                    identifier: resolved_id,
                    ..
                } = &effect
                else {
                    unreachable!("state_block_import always returns an Import effect")
                };
                suppress_create.insert(target_id.clone());
                if resolved_id
                    .knowledge(&carina_core::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .ok()
                    .and_then(|value| carina_core::effect::require_import_value(value).ok())
                    .and_then(|value| carina_core::effect::resolve_import_identifier(&value).ok())
                    .is_some_and(|value| {
                        matches!(
                            carina_core::effect::applied_import_identifier(&value),
                            Err(carina_core::effect::ImportDispatchError::Empty(_))
                        )
                    })
                {
                    plan.add_error(carina_core::plan::PlanError::new(
                        target_id,
                        carina_core::plan::PlanErrorKind::InvalidImportProviderIdentifier,
                    ));
                    continue;
                }
                new_effects.push(effect);
            }
            StateBlock::Removed { .. } => {}
            StateBlock::Moved { .. } => {
                // Moved blocks are handled by materialize_moved_states() + moved_pairs below
            }
        }
    }

    // The same routed claims that prepared refresh inputs own Remove effects.
    for id in removed.ids() {
        suppress_delete.insert(id.as_inner().clone());
        suppress_identifier_errors.insert(StateBlockAddress::new(
            id.provider.clone(),
            id.resource_type.clone(),
            id.identity().clone(),
        ));
        if let Some(row) = state_file
            .as_ref()
            .and_then(|state| state.find_resource_for_id(id.as_inner()))
        {
            for deposed in &row.deposed {
                if AppliedIdentifier::new(deposed.identifier.as_str()).is_err() {
                    plan.abandon_deposed_generation(
                        resolved_state_row_id(row, deposed.provider_instance.clone()),
                        deposed.key.clone(),
                    );
                }
            }
        }
        new_effects.push(Effect::Remove { id: id.clone() });
    }

    // Add Move effects from pre-computed moved pairs.
    // Move effects are always added to the plan (for summary counting),
    // but display skips the Move line when an Update/Replace with
    // "(moved from: ...)" annotation already conveys the information.
    // Also suppress orphan Delete for `to` when there is no desired resource
    // for the target (the moved state entry would otherwise appear as an orphan).
    for (from, to) in moved_pairs {
        if !desired_ids.contains(to.as_inner()) {
            suppress_delete.insert(to.as_inner().clone());
        }
        new_effects.push(Effect::Move {
            from: from.clone(),
            to: to.clone(),
            origin: desired_resources
                .iter()
                .find(|resource| resource.id == *to.as_inner())
                .and_then(|resource| resource.loop_provenance.display_origin())
                .cloned(),
        });
    }

    // Remove Delete effects for resources covered by removed blocks,
    // and Create effects for import targets (they will be imported, not created)
    plan.suppress_current_deletes(&suppress_delete);
    if !suppress_create.is_empty() {
        plan.retain(|effect| {
            !matches!(effect,
                Effect::Create(resource) if suppress_create.contains(&resource.id)
            )
        });
    }

    // Removal abandons the current instance and malformed deposed generations.
    // Suppress their identifier errors even when generation routing differs;
    // valid deposed generations retain their independent Deletes.
    if !suppress_identifier_errors.is_empty() {
        plan.retain_errors(|error| {
            if !matches!(
                error.kind,
                carina_core::plan::PlanErrorKind::MissingProviderIdentifier
                    | carina_core::plan::PlanErrorKind::CreateInFlightOrphan
                    | carina_core::plan::PlanErrorKind::MissingDeposedProviderIdentifier { .. }
            ) {
                return true;
            }
            let Some(identity) = error.resource_id.identity() else {
                return true;
            };
            !suppress_identifier_errors.contains(&StateBlockAddress::new(
                error.resource_id.provider.clone(),
                error.resource_id.resource_type.clone(),
                identity.clone(),
            ))
        });
    }

    // Add the new state block effects
    for effect in new_effects {
        plan.add_state_effect(
            carina_core::planning_state::StateOnlyEffect::try_new(effect)
                .expect("state blocks emit only import, remove and move operations"),
        );
    }
    Ok(())
}

/// Add delete-pending deposed generations from state to the plan.
///
/// Each entry uses its own provider-instance routing and dependency bindings,
/// not the row's current-instance routing.
pub fn add_deposed_delete_effects(
    plan: &mut impl carina_core::planning_state::StatePlanEdits,
    state_file: &Option<StateFile>,
    moved_pairs: &[(ResolvedResourceId, ResolvedResourceId)],
) {
    if let Some(state) = state_file {
        plan.add_deposed_rows(&state.planning_rows(), moved_pairs);
    }
}

#[cfg(test)]
pub(crate) fn deposed_delete_effects_for_row(
    row: &carina_state::ResourceState,
    moved_pairs: &[(ResolvedResourceId, ResolvedResourceId)],
) -> (
    Vec<carina_core::effect::DeferredReplaceDelete>,
    Vec<PlanError>,
) {
    let mut state = StateFile::new();
    state.upsert_resource(row.clone()).unwrap();
    let rows = state.planning_rows();
    carina_core::planning_state::deposed_delete_effects_for_row(&rows[0], moved_pairs)
}

/// Resolve an import block's `to` address to a matching resource in the plan or state.
///
/// Match keys on `(provider, resource_type, name)`. **`provider_instance`
/// is intentionally not part of the address** — `to = X 'addr'` in DSL
/// has no syntax for specifying a routed instance, so the parsed `to`
/// always has `provider_instance = None`. The let-bound resource it
/// targets may carry `directives { provider = <name> }`, which the
/// parser stamps as `provider_instance = Some(<name>)`. Treating the
/// instance as part of the address would falsely make these addresses
/// non-equal and silently emit both an Import and a Create for the
/// same infrastructure (carina#3324).
///
/// The function returns the matched resource's full id (inheriting
/// its `provider_instance`), so:
/// - The Import effect carries the routing the operator's directives
///   selected — apply-time routing sends the import to the right
///   provider instance.
/// - The `suppress_create` set in [`add_state_block_effects`] keys on
///   exactly the same id as the Create's resource, so the Create is
///   suppressed.
///
/// Match precedence:
/// 1. Exact `(provider, resource_type, name)` against the prepared desired
///    resources, inheriting its routed provider instance.
/// 2. The routing-agnostic address from the state block.
pub(crate) fn resolve_import_target<D>(
    to: &StateBlockAddress,
    desired: &[Resource<
        ModuleSource,
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
        D,
    >],
) -> ResolvedResourceId {
    to.find_resource(desired)
        .map(|resource| ResolvedResourceId::new(resource.id.clone()))
        .unwrap_or_else(|| to.to_unrouted_resource_id())
}

/// Read a resource with retry and exponential backoff for typed transient errors.
///
/// Retries up to 3 times with delays of 1s, 2s, 4s when the provider classifies
/// the failure as transient.
pub async fn read_with_retry(
    provider: &dyn HostProvider,
    target: &RefreshTarget,
) -> Result<State, HostError> {
    let id = target.id();
    let identifier = target.identifier();
    let max_retries = 3;
    for attempt in 0..=max_retries {
        match provider
            .read(id, identifier, carina_core::provider::ReadRequest)
            .await
        {
            Ok(outcome) => return Ok(outcome.into_state()),
            Err(HostError::NotFound(_)) => {
                // carina-rs/carina-provider-aws#462: ProviderError::NotFound is
                // the canonical drift signal — the resource is recorded in state
                // but no longer exists in the cloud. Translate it into
                // State::not_found(id) so the planner emits a Create-this-back
                // plan instead of aborting.
                return Ok(State::not_found(id.clone()));
            }
            Err(e) if attempt < max_retries && e.is_transient() => {
                let delay = Duration::from_secs(1 << attempt); // 1s, 2s, 4s
                eprintln!(
                    "  Transient error reading {}, retrying in {}s...",
                    id,
                    delay.as_secs()
                );
                tokio::time::sleep(delay).await;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Read one managed instance and restore host-owned write-only comparison
/// values from the persisted row when the provider omits them.
pub(crate) async fn read_managed_state_with_retry(
    provider: &dyn HostProvider,
    target: &RefreshTarget,
    state_file: Option<&StateFile>,
    schemas: &SchemaRegistry,
) -> Result<State, HostError> {
    let mut state = read_with_retry(provider, target).await?;
    if let Some(state_file) = state_file {
        state_file.restore_recorded_write_only_attributes_in_state(&mut state, schemas);
    }
    Ok(state)
}

/// Refresh one managed state-file entry without erasing a malformed row.
///
/// Only [`Current::Present`] may cross the provider read boundary.
/// A missing-identifier row stays present in cached state so planning can emit
/// its actionable error, while an absent address remains `not_found`.
pub async fn refresh_loaded_resource_with_retry(
    provider: &dyn HostProvider,
    loaded: RefreshableCurrent,
    state_file: Option<&StateFile>,
    schemas: &SchemaRegistry,
) -> Result<Current, HostError> {
    match loaded.read_target() {
        Some(target) => read_managed_state_with_retry(provider, &target, state_file, schemas)
            .await
            .map(Current::from_snapshot),
        None => Ok(loaded.into_current()),
    }
}

/// Refresh an orphan minted from the refreshable partition.
/// Missing identifiers remain typed planner errors without a provider read.
pub async fn refresh_loaded_orphan_with_retry(
    provider: &dyn HostProvider,
    loaded: RefreshableOrphan,
    state_file: Option<&StateFile>,
    schemas: &SchemaRegistry,
) -> Result<Orphan, HostError> {
    match loaded.read_target() {
        Some(target) => {
            let fresh =
                read_managed_state_with_retry(provider, &target, state_file, schemas).await?;
            Ok(loaded.into_orphan().with_refreshed_state(fresh))
        }
        None => Ok(loaded.into_orphan()),
    }
}

async fn refresh_loaded_orphans(
    provider: &dyn HostProvider,
    loaded: RefreshableOrphans,
    refresh_phase: &RefreshPhase<'_>,
    state_file: Option<&StateFile>,
    schemas: &SchemaRegistry,
) -> Result<LoadedOrphans, AppError> {
    let results: Vec<Result<(ResolvedResourceId, Orphan), AppError>> = stream::iter(loaded)
        .map(|(key, loaded)| {
            let progress = refresh_phase.begin(loaded.current().id());
            async move {
                let refreshed =
                    refresh_loaded_orphan_with_retry(provider, loaded, state_file, schemas)
                        .await
                        .map_err(AppError::Provider)?;
                progress.finish();
                Ok((key, refreshed))
            }
        })
        .buffer_unordered(5)
        .collect()
        .await;
    let mut refreshed = LoadedOrphans::default();
    for result in results {
        let (id, orphan) = result?;
        refreshed.insert(id, orphan);
    }
    Ok(refreshed)
}

/// Refresh a set of managed resources concurrently and merge the
/// results into `managed_current`.
///
/// Shared by the phase-1 refresh and the carina#3132 post-expansion
/// child refresh on **both** the plan path (this module) and the apply
/// path (`commands::apply`): same `stream::iter → begin →
/// read_with_retry → buffer_unordered(5)` pipeline. `saved_dep_bindings`
/// restores carina-only `dependency_bindings` the provider's `read()`
/// does not return (#1565); pass an empty map when there is nothing to
/// restore (the new loop children have no prior state-file dep
/// bindings).
pub(crate) struct RefreshResourceSetInputs<'a, 'backend> {
    pub provider: &'a dyn HostProvider,
    pub refresh_phase: &'a RefreshPhase<'backend>,
    pub refresh_rows: &'a RefreshRows,
    pub state_file: Option<&'a StateFile>,
    pub schemas: &'a SchemaRegistry,
    pub saved_dep_bindings:
        &'a HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies>,
}

/// Refresh resources at their own addresses. Post-expansion children use this
/// shape, which cannot accept an automatic-move projection.
pub(crate) async fn refresh_resource_set<'a>(
    inputs: RefreshResourceSetInputs<'_, '_>,
    resources: impl Iterator<Item = &'a Resource>,
    managed_current: &mut HashMap<ResourceId, Current>,
) -> Result<(), AppError> {
    refresh_resource_set_with_state_reads(inputs, None, resources, managed_current).await
}

async fn refresh_resource_set_with_state_reads<'a>(
    inputs: RefreshResourceSetInputs<'_, '_>,
    state_reads: Option<&ProjectedStateRead<'_>>,
    resources: impl Iterator<Item = &'a Resource>,
    managed_current: &mut HashMap<ResourceId, Current>,
) -> Result<(), AppError> {
    let results: Vec<Result<(ResourceId, Current), AppError>> =
        // carina#3181: `resources` is a managed-resource iterator —
        // data sources go through the data-source refresh path and
        // compositions carry no provider state.
        stream::iter(resources)
            .map(|resource| {
                let progress = inputs.refresh_phase.begin(&resource.id);
                let loaded_id = state_reads.map_or(&resource.id, |projection| projection.source_for(&resource.id)).clone();
                let loaded = inputs.refresh_rows.current(&loaded_id);
                let dep_bindings = inputs.saved_dep_bindings.get(&resource.id).cloned();
                async move {
                    let mut current = match loaded {
                        Some(loaded) => refresh_loaded_resource_with_retry(
                            inputs.provider, loaded, inputs.state_file, inputs.schemas,
                        ).await.map_err(AppError::Provider)?,
                        None => Current::absent(loaded_id.clone()),
                    };
                    if let Some(deps) = dep_bindings {
                        current.set_dependency_bindings(deps);
                    }
                    progress.finish();
                    Ok((loaded_id, current))
                }
            })
            .buffer_unordered(5)
            .collect()
            .await;
    for result in results {
        let (id, current) = result?;
        managed_current.insert(id, current);
    }
    Ok(())
}

/// Read a data source resource via the provider with retry on transient errors.
///
/// Same backoff policy as [`read_with_retry`] but uses [`Provider::read_data_source`]
/// so the provider receives the full [`DataSource`](carina_core::resource::DataSource)
/// (including user-supplied input attributes) rather than just the identifier.
pub async fn read_data_source_with_retry(
    provider: &dyn HostProvider,
    resource: &carina_core::resource::DataSource,
    bindings: &ResolvedBindings,
    module_gate: &carina_core::executor::ModuleConstraintGate,
    schemas: &carina_core::schema::SchemaRegistry,
    session: &ValidationProviderCatalog<'_>,
) -> Result<State, AppError> {
    read_data_source_with_retry_observing(
        provider,
        resource,
        bindings,
        module_gate,
        schemas,
        session,
        |delay| {
            eprintln!(
                "  Transient error reading {}, retrying in {}s...",
                resource.id,
                delay.as_secs()
            )
        },
    )
    .await
}

async fn read_data_source_with_retry_observing(
    provider: &dyn HostProvider,
    resource: &carina_core::resource::DataSource,
    bindings: &ResolvedBindings,
    module_gate: &carina_core::executor::ModuleConstraintGate,
    schemas: &carina_core::schema::SchemaRegistry,
    session: &ValidationProviderCatalog<'_>,
    on_retry: impl FnMut(Duration),
) -> Result<State, AppError> {
    let preparation = carina_core::executor::DataSourcePreparationContext::new(
        bindings,
        module_gate,
        schemas,
        session,
    );
    let ready = carina_core::executor::prepare_data_source_query(resource.clone(), &preparation)
        .map_err(|source| AppError::from_resource_preparation(resource.id.clone(), source))?;
    carina_core::executor::read_data_source_with_retry_observed(provider, &ready, on_retry)
        .await
        .map_err(AppError::Provider)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DataSourceRefreshResolution {
    Resolved(DataSource),
    DeferredToApply {
        resource: DataSource,
        unresolved: Vec<UnresolvedDataSourceInput>,
    },
}

/// Complete inputs for the phase-2 data-source fixpoint shared by plan, apply,
/// and state refresh.
pub(crate) struct ReadDataSourcesInputs<'a, 'backend> {
    pub graph_metadata: DataSourceReadGraphMetadata,
    pub provider_context: &'a carina_core::parser::LoadedProviderContext,
    pub provider: &'a dyn HostProvider,
    pub refresh_phase: Option<&'a RefreshPhase<'backend>>,
    pub managed: &'a [&'a Resource],
    pub compositions: &'a [LiveComposition],
    pub data_sources: &'a [DataSource],
    managed_current: ManagedCurrentView<'a>,
    pub remote_bindings: &'a LoadedUpstreamBindings,
    pub schemas: &'a SchemaRegistry,
    pub wait_aliases: &'a [WaitAliasSpec],
    pub saved_dep_bindings:
        &'a HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies>,
    /// When present, stop dispatching new provider reads as soon as the
    /// command enters graceful shutdown. Reads already in flight are drained.
    pub cancel: Option<&'a ShutdownToken>,
}

#[derive(Clone, Copy)]
enum Phase2DataSourceBindings<'a> {
    Unread(&'a [DataSource]),
    Outcomes(&'a DataSourceValues),
}

enum Phase2ReadErrors<'a> {
    Immediate,
    HoldForExistingManaged {
        eligible: &'a HashSet<ResourceId>,
        retry_notices: &'a std::sync::Mutex<Vec<(ResourceId, Duration)>>,
    },
}

impl Phase2ReadErrors<'_> {
    fn holds(&self, id: &ResourceId) -> bool {
        match self {
            Self::Immediate => false,
            Self::HoldForExistingManaged { eligible, .. } => eligible.contains(id),
        }
    }

    fn note_retry(&self, id: &ResourceId, delay: Duration) {
        match self {
            Self::HoldForExistingManaged {
                eligible,
                retry_notices,
            } if eligible.contains(id) => {
                retry_notices
                    .lock()
                    .expect("phase-2 retry notice lock")
                    .push((id.clone(), delay));
            }
            Self::Immediate | Self::HoldForExistingManaged { .. } => {
                eprintln!(
                    "  Transient error reading {id}, retrying in {}s...",
                    delay.as_secs()
                );
            }
        }
    }
}

enum Phase2DataSourceStart {
    Unread,
    Outcomes(DataSourceValues),
}

impl Phase2DataSourceBindings<'_> {
    fn data_sources(&self) -> &[DataSource] {
        match self {
            Self::Unread(data_sources) => data_sources,
            Self::Outcomes(values) => values.data_sources(),
        }
    }
}

#[derive(Clone, Copy)]
struct ManagedCurrentView<'a> {
    base: &'a HashMap<ResourceId, Current>,
    orphans: Option<&'a Orphans>,
}

impl<'a> ManagedCurrentView<'a> {
    #[cfg(any(test, feature = "test-utils"))]
    fn base(base: &'a HashMap<ResourceId, Current>) -> Self {
        Self {
            base,
            orphans: None,
        }
    }

    fn with_orphans(base: &'a HashMap<ResourceId, Current>, orphans: &'a Orphans) -> Self {
        Self {
            base,
            orphans: Some(orphans),
        }
    }

    fn get(&self, id: &ResourceId) -> Option<&'a Current> {
        self.base.get(id).or_else(|| {
            self.orphans
                .and_then(|orphans| orphans.get(id))
                .map(|orphan| orphan.current())
        })
    }

    fn iter(&self) -> impl Iterator<Item = (&'a ResourceId, &'a Current)> {
        self.base
            .iter()
            .chain(self.orphans.into_iter().flat_map(move |orphans| {
                orphans.iter().filter_map(move |(id, orphan)| {
                    (!self.base.contains_key(id)).then_some((id, orphan.current()))
                })
            }))
    }
}

pub(crate) struct ReadDataSourcesPhase2 {
    pub values: DataSourceValues,
    pub module_constraint_error: Option<carina_core::executor::ModuleConstraintGateError>,
    // Tentative unavailable outcomes are internal to planning, never serialized.
    held_errors: Vec<(ResourceId, AppError)>,
}

struct Phase2DataSourceRead {
    id: ResourceId,
    value: DataSourceValue,
    held_error: Option<AppError>,
}

/// Post-expansion inputs for resuming the shared phase-2 fixpoint. Existing
/// `Read` outcomes are retained; only `DeferredToApply` outcomes are retried.
pub(crate) struct ExpandedDataSourceReadInputs<'a, 'backend> {
    pub graph_metadata: DataSourceReadGraphMetadata,
    pub provider_context: &'a carina_core::parser::LoadedProviderContext,
    pub provider: &'a dyn HostProvider,
    pub refresh_phase: Option<&'a RefreshPhase<'backend>>,
    pub managed: &'a [Resource],
    pub compositions: &'a [LiveComposition],
    pub data_sources: &'a [DataSource],
    pub managed_current: &'a HashMap<ResourceId, Current>,
    pub orphans: &'a Orphans,
    pub remote_bindings: &'a LoadedUpstreamBindings,
    pub schemas: &'a SchemaRegistry,
    pub wait_aliases: &'a [WaitAliasSpec],
    pub saved_dep_bindings:
        &'a HashMap<ResourceId, carina_core::resource::PersistedDestroyDependencies>,
    pub cancel: Option<&'a ShutdownToken>,
}

pub(crate) async fn read_expanded_data_sources_phase2(
    values: DataSourceValues,
    inputs: ExpandedDataSourceReadInputs<'_, '_>,
) -> Result<ReadDataSourcesPhase2, AppError> {
    if inputs.data_sources.is_empty() {
        return Ok(ReadDataSourcesPhase2 {
            values,
            module_constraint_error: None,
            held_errors: Vec::new(),
        });
    }
    let managed = inputs.managed.iter().collect::<Vec<_>>();
    read_data_sources_phase2_to_fixpoint(
        ReadDataSourcesInputs {
            graph_metadata: inputs.graph_metadata,
            provider_context: inputs.provider_context,
            provider: inputs.provider,
            refresh_phase: inputs.refresh_phase,
            managed: &managed,
            compositions: inputs.compositions,
            data_sources: inputs.data_sources,
            managed_current: ManagedCurrentView::with_orphans(
                inputs.managed_current,
                inputs.orphans,
            ),
            remote_bindings: inputs.remote_bindings,
            schemas: inputs.schemas,
            wait_aliases: inputs.wait_aliases,
            saved_dep_bindings: inputs.saved_dep_bindings,
            cancel: inputs.cancel,
        },
        Phase2DataSourceStart::Outcomes(values),
        Phase2ReadErrors::Immediate,
    )
    .await
}

impl ReadDataSourcesPhase2 {
    pub fn into_values(self) -> Result<DataSourceValues, AppError> {
        if let Some((_, error)) = self.held_errors.into_iter().next() {
            return Err(error);
        }
        if let Some(error) = self.module_constraint_error {
            return Err(AppError::from(error));
        }
        Ok(self.values)
    }
}

fn collect_data_source_values(
    data_sources: &[DataSource],
    mut values_by_id: HashMap<ResourceId, DataSourceValue>,
) -> Result<DataSourceValues, AppError> {
    DataSourceValues::try_from_data_sources(data_sources, |data_source| {
        values_by_id.remove(&data_source.id).ok_or_else(|| {
            AppError::Config(format!(
                "data-source read phase produced no outcome for `{}`",
                data_source.id
            ))
        })
    })
}

/// Keep the module gate scoped to constraints that govern at least one query.
///
/// A data source can consume a composition directly, through another data
/// source, or through a managed resource. Walk that binding dependency closure
/// and retain only the compositions it reaches. A data source declared inside
/// a module is also governed by that module call even when argument
/// substitution has already made its provider inputs literal.
///
/// These gates belong to composition calls, including calls with constant
/// outputs. Authored bindings and call paths retain that ownership; resolved
/// managed-resource IDs alone cannot identify the module gate.
fn relevant_compositions_for_data_source_reads(
    managed: &[&Resource],
    compositions: &[LiveComposition],
    queries: &[DataSource],
    binding_data_sources: &[DataSource],
) -> Vec<LiveComposition> {
    let managed_by_binding = managed
        .iter()
        .filter_map(|resource| {
            resource
                .binding
                .as_ref()
                .map(|binding| (binding, get_resource_dependencies(resource)))
        })
        .collect::<HashMap<_, _>>();
    let data_sources_by_binding = binding_data_sources
        .iter()
        .filter_map(|data_source| {
            data_source
                .binding
                .as_ref()
                .map(|binding| (binding, get_data_source_dependencies(data_source)))
        })
        .collect::<HashMap<_, _>>();
    let compositions_by_binding = compositions
        .iter()
        .enumerate()
        .filter_map(|(index, composition)| {
            composition
                .binding
                .as_ref()
                .map(|binding| (binding, (index, get_composition_dependencies(composition))))
        })
        .collect::<HashMap<_, _>>();

    let mut pending = queries
        .iter()
        .flat_map(get_data_source_dependencies)
        .collect::<Vec<_>>();
    let mut visited_bindings = HashSet::new();
    let mut relevant_indices = HashSet::new();

    for data_source in queries {
        match data_source.module_source.as_ref() {
            Some(ModuleSource::Module(source)) => {
                for (index, composition) in compositions.iter().enumerate() {
                    if composition
                        .call_path()
                        .is_prefix_of(source.module_call_path())
                    {
                        relevant_indices.insert(index);
                        pending.extend(get_composition_dependencies(composition));
                    }
                }
            }
            Some(ModuleSource::Root) | None => {}
        }
    }

    while let Some(binding) = pending.pop() {
        if !visited_bindings.insert(binding.clone()) {
            continue;
        }
        if let Some(dependencies) = managed_by_binding.get(&binding) {
            pending.extend(dependencies.iter().cloned());
        }
        if let Some(dependencies) = data_sources_by_binding.get(&binding) {
            pending.extend(dependencies.iter().cloned());
        }
        if let Some((index, dependencies)) = compositions_by_binding.get(&binding) {
            relevant_indices.insert(*index);
            pending.extend(dependencies.iter().cloned());
        }
    }

    compositions
        .iter()
        .enumerate()
        .filter(|(index, _)| relevant_indices.contains(index))
        .map(|(_, composition)| composition.clone())
        .collect()
}

/// Drive phase-2 data-source reads to a fixpoint.
///
/// The first pass reads every query that is resolvable from managed state.
/// Later passes retain those `Read` outcomes as bindings and reconsider only
/// `DeferredToApply` outcomes. The loop stops when a pass produces no new read
/// state, leaving only queries that depend on genuinely apply-time values.
async fn read_data_sources_phase2_to_fixpoint(
    inputs: ReadDataSourcesInputs<'_, '_>,
    start: Phase2DataSourceStart,
    error_policy: Phase2ReadErrors<'_>,
) -> Result<ReadDataSourcesPhase2, AppError> {
    let warning_policy = match error_policy {
        Phase2ReadErrors::Immediate => DeferredForWarningPolicy::Print,
        // Stable plan preparation rechecks these same inputs and publishes its
        // own warnings. Provisional reads must leave no discarded diagnostics.
        Phase2ReadErrors::HoldForExistingManaged { .. } => DeferredForWarningPolicy::Suppress,
    };
    crate::wiring::settle_type_checks_with_warning_policy(
        carina_core::validation::deferred_types::TypeCheckSession::run_async(
            inputs.provider_context,
            async |session| {
                if inputs.data_sources.is_empty() {
                    let values = match start {
                        Phase2DataSourceStart::Unread => DataSourceValues::empty(),
                        Phase2DataSourceStart::Outcomes(values) => values,
                    };
                    return Ok(ReadDataSourcesPhase2 {
                        values,
                        module_constraint_error: None,
                        held_errors: Vec::new(),
                    });
                }

                let mut held_errors = Vec::new();
                let mut values = match start {
                    Phase2DataSourceStart::Unread => {
                        let initial = read_data_sources_phase2_pass(
                            &inputs,
                            inputs.data_sources,
                            Phase2DataSourceBindings::Unread(inputs.data_sources),
                            session,
                            &error_policy,
                        )
                        .await?;
                        if initial.module_constraint_error.is_some() {
                            return Ok(initial);
                        }
                        held_errors.extend(initial.held_errors);
                        initial.values
                    }
                    Phase2DataSourceStart::Outcomes(values) => values,
                };

                loop {
                    let deferred_ids = values
                        .iter()
                        .filter_map(|(data_source, value)| {
                            (matches!(value, DataSourceValue::DeferredToApply(_))
                                && !held_errors.iter().any(|(id, _)| id == &data_source.id))
                            .then_some(data_source.id.clone())
                        })
                        .collect::<HashSet<_>>();
                    if deferred_ids.is_empty() {
                        return Ok(ReadDataSourcesPhase2 {
                            values,
                            module_constraint_error: None,
                            held_errors,
                        });
                    }
                    let retry_data_sources = inputs
                        .data_sources
                        .iter()
                        .filter(|data_source| deferred_ids.contains(&data_source.id))
                        .cloned()
                        .collect::<Vec<_>>();
                    let retry = read_data_sources_phase2_pass(
                        &inputs,
                        &retry_data_sources,
                        Phase2DataSourceBindings::Outcomes(&values),
                        session,
                        &error_policy,
                    )
                    .await?;
                    held_errors.extend(retry.held_errors);
                    if let Some(error) = retry.module_constraint_error {
                        return Ok(ReadDataSourcesPhase2 {
                            values,
                            module_constraint_error: Some(error),
                            held_errors,
                        });
                    }
                    let read_states = retry.values.read_states_map();
                    if read_states.is_empty() {
                        return Ok(ReadDataSourcesPhase2 {
                            values,
                            module_constraint_error: None,
                            held_errors,
                        });
                    }
                    values
                        .merge_read_states(&read_states)
                        .map_err(|error| AppError::Config(error.to_string()))?;
                }
            },
        )
        .await,
        AppError::Validation,
        warning_policy,
    )
}

/// Execute one pass of the shared fixpoint. Callers outside the fixpoint must
/// not bypass [`read_data_sources_phase2_to_fixpoint`].
async fn read_data_sources_phase2_pass(
    inputs: &ReadDataSourcesInputs<'_, '_>,
    data_sources: &[DataSource],
    data_source_bindings: Phase2DataSourceBindings<'_>,
    session: &ValidationProviderCatalog<'_>,
    error_policy: &Phase2ReadErrors<'_>,
) -> Result<ReadDataSourcesPhase2, AppError> {
    if data_sources.is_empty() {
        return Ok(ReadDataSourcesPhase2 {
            values: DataSourceValues::empty(),
            module_constraint_error: None,
            held_errors: Vec::new(),
        });
    }
    let bindings = data_source_refresh_bindings_from_refs(
        inputs.managed,
        inputs.compositions,
        data_source_bindings,
        inputs.managed_current,
        inputs.remote_bindings,
        inputs.schemas,
        inputs.wait_aliases,
    );
    let relevant_compositions = relevant_compositions_for_data_source_reads(
        inputs.managed,
        inputs.compositions,
        data_sources,
        data_source_bindings.data_sources(),
    );
    let module_gate =
        carina_core::executor::ModuleConstraintGate::from_live_compositions(&relevant_compositions);
    let resolutions = resolve_data_source_refs_for_refresh_from_refs(
        inputs.managed,
        data_sources,
        data_source_bindings,
        DataSourceRefreshContext {
            graph_metadata: &inputs.graph_metadata,
            compositions: inputs.compositions,
            managed_current: inputs.managed_current,
            remote_bindings: inputs.remote_bindings,
            schemas: inputs.schemas,
            wait_aliases: inputs.wait_aliases,
            session,
        },
    )?;

    if let Err(error) = module_gate.check(&bindings, session) {
        let values_by_id = resolutions
            .into_iter()
            .map(|resolution| match resolution {
                DataSourceRefreshResolution::DeferredToApply {
                    resource,
                    unresolved,
                } => (resource.id, DataSourceValue::deferred_to_apply(unresolved)),
                DataSourceRefreshResolution::Resolved(resource) => {
                    (resource.id, DataSourceValue::blocked_by_plan_error())
                }
            })
            .collect();
        return Ok(ReadDataSourcesPhase2 {
            values: collect_data_source_values(data_sources, values_by_id)?,
            module_constraint_error: Some(error),
            held_errors: Vec::new(),
        });
    }

    let results: Vec<Result<Option<Phase2DataSourceRead>, AppError>> = stream::iter(resolutions)
        .map(|resolution| {
            let bindings = &bindings;
            let module_gate = &module_gate;
            async move {
                if inputs
                    .cancel
                    .is_some_and(|cancel| !matches!(cancel.phase(), ShutdownPhase::Running))
                {
                    return Ok(None);
                }
                match resolution {
                    DataSourceRefreshResolution::DeferredToApply {
                        resource,
                        unresolved,
                    } => Ok(Some(Phase2DataSourceRead {
                        id: resource.id,
                        value: DataSourceValue::deferred_to_apply(unresolved),
                        held_error: None,
                    })),
                    DataSourceRefreshResolution::Resolved(resource) => {
                        let progress = inputs
                            .refresh_phase
                            .map(|refresh_phase| refresh_phase.begin(&resource.id));
                        let state = read_data_source_with_retry_observing(
                            inputs.provider,
                            &resource,
                            bindings,
                            module_gate,
                            inputs.schemas,
                            session,
                            |delay| error_policy.note_retry(&resource.id, delay),
                        )
                        .await;
                        let mut state = match state {
                            Ok(state) => state,
                            Err(error) if error_policy.holds(&resource.id) => {
                                let source = data_sources
                                    .iter()
                                    .find(|source| source.id == resource.id)
                                    .expect("phase-2 resolution retains configured id");
                                return Ok(Some(Phase2DataSourceRead {
                                    id: resource.id,
                                    value: DataSourceValue::deferred_to_apply(
                                        unresolved_data_source_inputs(source),
                                    ),
                                    held_error: Some(error),
                                }));
                            }
                            Err(error) => return Err(error),
                        };
                        if let Some(dependencies) =
                            inputs.saved_dep_bindings.get(&resource.id).cloned()
                        {
                            state.dependency_bindings = dependencies;
                        }
                        if let Some(progress) = progress {
                            progress.finish();
                        }
                        Ok(Some(Phase2DataSourceRead {
                            id: resource.id,
                            value: DataSourceValue::read(state.to_snapshot()),
                            held_error: None,
                        }))
                    }
                }
            }
        })
        .buffer_unordered(5)
        .collect()
        .await;
    let mut values_by_id = HashMap::with_capacity(results.len());
    let mut held_errors = Vec::new();
    for result in results {
        if let Some(Phase2DataSourceRead {
            id,
            value,
            held_error,
        }) = result?
        {
            if let Some(error) = held_error {
                held_errors.push((id.clone(), error));
            }
            values_by_id.insert(id, value);
        }
    }
    if inputs
        .cancel
        .is_some_and(|cancel| !matches!(cancel.phase(), ShutdownPhase::Running))
    {
        return Err(AppError::Interrupted);
    }

    Ok(ReadDataSourcesPhase2 {
        values: collect_data_source_values(data_sources, values_by_id)?,
        module_constraint_error: None,
        held_errors,
    })
}

/// Resolve `ResourceRef` values in refreshable data-source input attributes
/// against already-refreshed managed current state, and explicitly classify reads
/// that must wait for apply-time publication.
///
/// The `managed` slice is passed (not just the data sources) because the
/// resolver builds its binding map from every managed resource with a
/// `binding` — data sources reference those.
#[cfg(test)]
pub(crate) fn resolve_data_source_refs_for_refresh(
    managed: &[Resource],
    data_sources: &[DataSource],
    context: DataSourceRefreshContext<'_>,
) -> Result<Vec<DataSourceRefreshResolution>, AppError> {
    let managed_refs = managed.iter().collect::<Vec<_>>();
    resolve_data_source_refs_for_refresh_from_refs(
        &managed_refs,
        data_sources,
        Phase2DataSourceBindings::Unread(data_sources),
        context,
    )
}

pub(crate) struct DataSourceRefreshContext<'a> {
    graph_metadata: &'a DataSourceReadGraphMetadata,
    compositions: &'a [carina_core::resource::LiveComposition],
    managed_current: ManagedCurrentView<'a>,
    remote_bindings: &'a LoadedUpstreamBindings,
    schemas: &'a carina_core::schema::SchemaRegistry,
    wait_aliases: &'a [WaitAliasSpec],
    session: &'a ValidationProviderCatalog<'a>,
}

fn resolve_data_source_refs_for_refresh_from_refs(
    managed: &[&Resource],
    data_sources: &[DataSource],
    data_source_bindings: Phase2DataSourceBindings<'_>,
    context: DataSourceRefreshContext<'_>,
) -> Result<Vec<DataSourceRefreshResolution>, AppError> {
    let DataSourceRefreshContext {
        graph_metadata,
        compositions,
        managed_current,
        remote_bindings,
        schemas,
        wait_aliases,
        session,
    } = context;
    // carina#3248: unified pre-apply bindings include compositions so a
    // data-source input referencing `<module_instance>.<attr>` chains
    // through the composition layer to the managed sibling literal.
    let bindings = data_source_refresh_bindings_from_refs(
        managed,
        compositions,
        data_source_bindings,
        managed_current,
        remote_bindings,
        schemas,
        wait_aliases,
    );
    let resolved_sources = resolve_provisional_data_source_reads(
        managed,
        managed_current.orphans.unwrap_or(&Orphans::new()),
        compositions,
        data_source_bindings.data_sources(),
        remote_bindings.as_admitted(),
        wait_aliases,
        graph_metadata,
    )?;
    let deferred =
        classify_apply_time_data_source_reads(&resolved_sources, managed, managed_current);

    let mut resolutions = Vec::with_capacity(data_sources.len());
    for resource in data_sources {
        if let Some(unresolved) = deferred.get(&resource.id) {
            resolutions.push(DataSourceRefreshResolution::DeferredToApply {
                resource: resource.clone(),
                unresolved: unresolved.clone(),
            });
            continue;
        }

        let mut resolved = resource.clone();
        carina_core::resolver::resolve_data_source_refs(
            std::slice::from_mut(&mut resolved),
            &bindings,
            session,
        )
        .map_err(AppError::ValueResolution)?;
        carina_core::value::canonicalize_data_sources_with_schemas(
            std::slice::from_mut(&mut resolved),
            schemas,
        )?;
        let unresolved = unresolved_data_source_inputs(&resolved);
        if unresolved.is_empty() {
            resolutions.push(DataSourceRefreshResolution::Resolved(resolved));
        } else {
            resolutions.push(DataSourceRefreshResolution::DeferredToApply {
                resource: resource.clone(),
                unresolved,
            });
        }
    }

    Ok(resolutions)
}

fn data_source_refresh_bindings_from_refs(
    managed: &[&Resource],
    compositions: &[carina_core::resource::LiveComposition],
    data_source_bindings: Phase2DataSourceBindings<'_>,
    managed_current: ManagedCurrentView<'_>,
    remote_bindings: &LoadedUpstreamBindings,
    schemas: &carina_core::schema::SchemaRegistry,
    wait_aliases: &[WaitAliasSpec],
) -> ResolvedBindings {
    let orphan_resources = managed_current
        .orphans
        .map(|orphans| data_source_orphan_resources(managed, orphans))
        .unwrap_or_default();
    let managed = managed
        .iter()
        .copied()
        .chain(orphan_resources.iter())
        .collect::<Vec<_>>();
    let managed_current = carina_core::resource::plan_input_current_map_from_refs(
        managed_current.iter(),
        schemas,
        managed.iter().copied(),
    );
    match data_source_bindings {
        Phase2DataSourceBindings::Unread(data_sources) => {
            ResolvedBindings::pre_data_source_read_from_managed(
                managed.iter().copied(),
                compositions,
                data_sources,
                &managed_current,
                remote_bindings.as_admitted(),
                wait_aliases,
            )
        }
        Phase2DataSourceBindings::Outcomes(values) => ResolvedBindings::pre_apply_from_managed(
            managed.iter().copied(),
            compositions,
            &managed_current,
            values,
            remote_bindings.as_admitted(),
            wait_aliases,
        ),
    }
}

/// Resolve provisional read edges through the same graph resolver as final
/// planning, including individual module outputs and folded-input provenance.
fn resolve_provisional_data_source_reads<S: Clone>(
    managed: &[&Resource],
    prior_orphans: &Orphans,
    compositions: &[LiveComposition],
    data_sources: &[DataSource<S>],
    remote_bindings: &carina_core::upstream_exports::AdmittedRemoteBindings,
    wait_aliases: &[WaitAliasSpec],
    graph_metadata: &DataSourceReadGraphMetadata,
) -> Result<Vec<carina_core::resource::ResolvedDataSource<S>>, AppError> {
    Ok(
        carina_core::resolved_graph::resolve_data_source_read_dependencies(
            managed,
            prior_orphans,
            compositions,
            data_sources,
            remote_bindings,
            wait_aliases,
            graph_metadata,
        )?,
    )
}

/// Classify reads by resolved managed IDs, then close over downstream reads.
fn data_source_read_dependency_closure<S>(
    data_sources: &[carina_core::resource::ResolvedDataSource<S>],
    managed_ids: &HashSet<carina_core::resource::ResolvedResourceId>,
    include_unknowns: bool,
) -> HashMap<ResourceId, Vec<UnresolvedDataSourceInput>> {
    let mut selected = HashMap::new();
    loop {
        let previous = selected.len();
        for source in data_sources {
            if selected.contains_key(&source.id) {
                continue;
            }
            let inputs = unresolved_data_source_inputs(source.as_inner());
            if source
                .value_dependencies()
                .iter()
                .any(|id| managed_ids.contains(id) || selected.contains_key(id.as_inner()))
                || (include_unknowns && inputs.iter().any(UnresolvedDataSourceInput::has_unknowns))
            {
                selected.insert(source.id.clone(), inputs);
            }
        }
        if selected.len() == previous {
            return selected;
        }
    }
}

fn classify_apply_time_data_source_reads<S>(
    data_sources: &[carina_core::resource::ResolvedDataSource<S>],
    managed: &[&Resource],
    managed_current: ManagedCurrentView<'_>,
) -> HashMap<ResourceId, Vec<UnresolvedDataSourceInput>> {
    let missing = managed
        .iter()
        .filter(|resource| {
            resource.id.identity_str().is_some()
                && managed_resource_is_missing_from_state(resource, managed_current)
        })
        .map(|resource| carina_core::resource::ResolvedResourceId::new(resource.id.clone()))
        .chain(
            managed_current
                .orphans
                .into_iter()
                .flat_map(|orphans| orphans.iter())
                .filter(|(id, _)| matches!(managed_current.get(id), Some(Current::Absent(_))))
                .map(|(id, _)| carina_core::resource::ResolvedResourceId::new(id.clone())),
        )
        .collect();
    data_source_read_dependency_closure(data_sources, &missing, true)
}

/// Fixture adapter for the production graph-based existence classifier.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn classify_apply_time_data_source_read_inputs<S: Clone>(
    data_sources: &[DataSource<S>],
    managed: &[Resource],
    managed_current: &HashMap<ResourceId, Current>,
) -> HashMap<ResourceId, Vec<UnresolvedDataSourceInput>> {
    let managed = managed.iter().collect::<Vec<_>>();
    let resolved = resolve_provisional_data_source_reads(
        &managed,
        &Default::default(),
        &[],
        data_sources,
        &Default::default(),
        &[],
        &Default::default(),
    )
    .expect("data-source dependency fixture must resolve");
    classify_apply_time_data_source_reads(
        &resolved,
        &managed,
        ManagedCurrentView::base(managed_current),
    )
}

/// The provisional classifier checks existence only. Actual replacements are
/// handled by the ascending read/plan loop, using the differ's finished plan.
/// Predicting replacements here duplicated provider/default/removal semantics
/// and caused false deferrals (carina#3666). State refresh has no plan and uses
/// only this existence rule; in-place updates keep plan-time reads.
fn managed_resource_is_missing_from_state(
    resource: &Resource,
    managed_current: ManagedCurrentView<'_>,
) -> bool {
    let Some(current) = managed_current.get(&resource.id) else {
        return true;
    };
    match current {
        Current::Absent(_state) => true,
        Current::Present(_present) => false,
        Current::CreateInFlight(_pending) => false,
        Current::CreateOutcomeUnknown(_unknown) => false,
        Current::MissingIdentifier(_state) => false,
    }
}

pub(crate) fn prepare_data_sources_for_plan(
    data_source_values: &DataSourceValues,
    bindings: &ResolvedBindings,
    session: &ValidationProviderCatalog<'_>,
) -> Result<Vec<DataSource>, AppError> {
    use carina_core::resolver::resolve_data_source_refs;

    // Only completed reads resolve their inputs. Deferred and blocked reads
    // retain authored references in the plan and saved plan so apply can
    // resolve them against the resources produced by that execution.
    let mut prepared = Vec::with_capacity(data_source_values.data_sources().len());
    for (source, outcome) in data_source_values.iter() {
        let mut source = source.clone();
        if matches!(outcome, DataSourceValue::Read(_)) {
            resolve_data_source_refs(std::slice::from_mut(&mut source), bindings, session)
                .map_err(AppError::ValueResolution)?;
        }
        prepared.push(source);
    }
    Ok(prepared)
}

/// Convenience wrappers for tests. Each creates a fresh `WiringContext` internally,
/// which is acceptable in test code where the overhead is negligible.
#[cfg(test)]
pub fn validate_resources(resources: &[Resource]) -> Result<(), AppError> {
    use carina_core::parser::ExpandedParsedFile;
    let ctx =
        WiringContext::new_for_test(&crate::test_support::TestCommandRuntime::new(), vec![], &[]);
    let mut parsed = ExpandedParsedFile::default();
    parsed.resources = resources.to_vec();
    errors_to_legacy_result(validate_resources_with_ctx(
        &ctx,
        &parsed,
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    ))
}

#[cfg(test)]
pub fn resolve_names(resources: &mut [Resource]) -> Result<(), AppError> {
    let ctx =
        WiringContext::new_for_test(&crate::test_support::TestCommandRuntime::new(), vec![], &[]);
    let mut parsed = carina_core::parser::ExpandedParsedFile::default();
    parsed.resources = resources.to_vec();
    match resolve_file_names_with_ctx(&ctx, parsed) {
        Ok(canonical) => {
            resources.clone_from_slice(canonical.parsed().resources);
            Ok(())
        }
        Err(errors) => errors_to_legacy_result(errors),
    }
}

#[cfg(test)]
pub fn resolve_attr_prefixes(resources: &mut [Resource]) -> Result<(), AppError> {
    let ctx =
        WiringContext::new_for_test(&crate::test_support::TestCommandRuntime::new(), vec![], &[]);
    let mut file = carina_core::parser::ExpandedParsedFile::default();
    file.resources = resources.to_vec();
    let result = errors_to_legacy_result(resolve_attr_prefixes_with_ctx(&ctx, &mut file));
    resources.clone_from_slice(&file.resources);
    result
}

#[cfg(test)]
pub fn compute_anonymous_identifiers(
    resources: &mut [Resource],
    providers: &[ExpandedProviderConfig],
) -> Result<(), AppError> {
    let ctx = WiringContext::new_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![],
        providers,
    );
    let canonical_resources =
        carina_core::value::canonicalize_resources_with_schemas(resources, ctx.schemas())?;
    let errors = compute_anonymous_identifiers_with_ctx(&ctx, canonical_resources, providers);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(crate::commands::collapse_errors(errors))
    }
}

/// Test-only adapter: collapse a `Vec<AppError>` back into the
/// `Result<(), AppError>` shape pre-#2105 callers expect. Always
/// joins as `AppError::Validation` — the three wrappers that use it
/// only return validation-kind errors.
#[cfg(test)]
fn errors_to_legacy_result(errors: Vec<AppError>) -> Result<(), AppError> {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(AppError::Validation(
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        ))
    }
}

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-utils"))]
fn schema_check_provider_configs(
    providers: &[ProviderConfig<ParserPlaceholder, carina_core::resource::RelativeBindingName>],
    overrides: &IndexMap<String, PathBuf>,
) -> Result<
    Vec<ProviderConfig<ParserPlaceholder, carina_core::resource::RelativeBindingName>>,
    AppError,
> {
    let mut effective = providers.to_vec();
    for (name, path) in overrides {
        let Some(config) = effective
            .iter_mut()
            .find(|config| config.name == *name && config.is_default())
        else {
            return Err(AppError::Validation(format!(
                "provider schema override names undeclared default provider '{name}'"
            )));
        };
        let path = carina_core::paths::DisplayPath::new(path)
            .map_err(|error| AppError::Validation(error.to_string()))?;
        let source = format!("file://{path}")
            .parse::<ProviderSource>()
            .map_err(|error| AppError::Validation(error.to_string()))?;
        config.source = Some(source);
        // The explicitly trusted artifact is the complete selection. A
        // source lock's revision/version constraint does not describe it.
        config.version = None;
        config.revision = None;
    }
    Ok(effective)
}

#[cfg(feature = "test-utils")]
fn build_schema_only_factories_from_providers(
    runtime: &CommandRuntime,
    providers: &[ProviderLoadingConfig],
    base_dir: &ResolvedPath,
    notices: &mut ProviderNoticeSink,
) -> Result<ProviderFactoryLoad, AppError> {
    runtime.record_provider_load();

    let user_dirs = runtime.user_dirs();
    let grants = runtime.grants().get()?;
    let mut factories = Vec::new();
    let mut load_errors = HashMap::new();
    let mut attempted_default_sources = HashSet::new();

    for config in providers {
        let Some(source) = provider_factory_source(config) else {
            continue;
        };
        if config.is_default() && !attempted_default_sources.insert(config.name().to_owned()) {
            load_errors.insert(
                config.name().to_owned(),
                format!(
                    "Provider kind '{}' is declared more than once with a source; declare exactly one top-level `provider {}` block.",
                    config.name(), config.name()
                ),
            );
            continue;
        }

        let installed = match source {
            ProviderSource::File(_) => {
                carina_provider_resolver::find_file_provider_source(base_dir, config)
            }
            ProviderSource::Remote(_) => {
                carina_provider_resolver::find_installed_provider(base_dir, config)
            }
        };
        let installed = match installed {
            Ok(installed) => installed,
            Err(error) => {
                load_errors.insert(
                    config.name().to_owned(),
                    format!("Provider '{}' {error}", config.name()),
                );
                continue;
            }
        };
        let host_events = notices.clone();
        let loaded = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(installed.load_with(
                user_dirs,
                grants,
                |notice| notices.emit(ProviderLoadEvent::Resolver(notice)),
                |verified| {
                    let events = host_events.clone();
                    async move {
                        let artifact = verified.artifact().clone();
                        carina_plugin_host::SchemaOnlyWasmProviderFactory::from_bytes(
                            verified,
                            user_dirs,
                            &mut carina_plugin_host::WasmLoadNoticeSink::new(move |notice| {
                                events.emit(ProviderLoadEvent::Cache(notice))
                            }),
                        )
                        .await
                        .map(|factory| (factory, artifact))
                    }
                },
            ))
        });
        match loaded {
            Ok((factory, artifact)) => {
                if let Some(constraint) = config.version()
                    && let Err(message) = factory.verify_version(&constraint.raw)
                {
                    load_errors.insert(config.name().to_owned(), message);
                    continue;
                }
                factories.push(LoadedProviderFactory::new(
                    Box::new(factory),
                    artifact,
                    None,
                ));
            }
            Err(error) => {
                let error = match take_unverified_official_load_error(error) {
                    Ok(unverified) => return Err(AppError::from(unverified)),
                    Err(error) => error,
                };
                if let Some(mismatch) =
                    source_provider_kind_mismatch_from_load_error(source, &error)
                {
                    return Err(mismatch);
                }
                load_errors.insert(config.name().to_owned(), error.to_string());
            }
        }
    }

    Ok((factories, load_errors))
}

struct LateAnonymousMoveDetectionInputs<'a> {
    ctx: &'a WiringContext,
    comparison: &'a dyn ResourceComparisonResolver,
    resources: &'a [Resource],
    data_sources: &'a [DataSource],
    state_file: Option<&'a StateFile>,
    state_block_claims: &'a StateBlockClaims,
    providers: &'a [ExpandedProviderConfig],
    initial_moved_pairs: &'a [(ResolvedResourceId, ResolvedResourceId)],
}

fn detect_late_anonymous_moves(
    inputs: LateAnonymousMoveDetectionInputs<'_>,
) -> Result<Vec<ResolvedMove>, AppError> {
    let Some(state_file) = inputs.state_file else {
        return Ok(Vec::new());
    };
    let state_view = AnonymousReconciliationStateView::new(
        inputs.ctx,
        state_file,
        inputs.initial_moved_pairs,
        inputs.resources,
    );
    let mut moves = detect_legacy_loop_moves_with_ctx(
        inputs.ctx,
        inputs.comparison,
        inputs.resources,
        &state_view,
        inputs.state_block_claims,
        &[],
    )?;
    let mut projected_pairs = inputs.initial_moved_pairs.to_vec();
    projected_pairs.extend(
        moves
            .iter()
            .map(|migration| (migration.from().clone(), migration.to().clone())),
    );
    let state_view = AnonymousReconciliationStateView::new(
        inputs.ctx,
        state_file,
        &projected_pairs,
        inputs.resources,
    );
    moves.extend(reconcile_anonymous_identifiers_with_ctx(
        inputs.ctx,
        inputs.comparison,
        inputs.resources,
        inputs.data_sources,
        &state_view,
        inputs.state_block_claims,
    )?);
    projected_pairs = inputs.initial_moved_pairs.to_vec();
    projected_pairs.extend(
        moves
            .iter()
            .map(|resolved_move| (resolved_move.from().clone(), resolved_move.to().clone())),
    );
    moves.extend(detect_anonymous_to_named_moves_to_fixed_point(
        inputs.ctx,
        inputs.comparison,
        inputs.resources,
        inputs.providers,
        state_file,
        &projected_pairs,
        inputs.state_block_claims,
    )?);
    Ok(moves)
}

impl<E> ValidatedConfig<ExpandedFile<E>> {
    /// Resolve configuration and prior orphan aliases through the strict graph boundary.
    pub(crate) fn resolve_graph(
        self,
        state: Option<&StateFile>,
    ) -> Result<ValidatedConfig<ResolvedPostExpansionGraph<E>>, AppError> {
        let Self {
            wiring,
            resources,
            config_state: _,
        } = self;
        let ValidationReady {
            inner: parsed,
            origin,
            provider_plan,
        } = resources;
        let graph = resolve_post_expansion_graph(parsed, state)?;
        Ok(ValidatedConfig {
            wiring,
            resources: ValidationReady {
                inner: graph,
                origin,
                provider_plan,
            },
            config_state: std::marker::PhantomData,
        })
    }
}

#[cfg(test)]
pub(crate) fn classify_apply_time_resolved_data_source_read_inputs<S>(
    data_sources: &[carina_core::resource::ResolvedDataSource<S>],
    managed: &[Resource],
    managed_current: &HashMap<ResourceId, Current>,
) -> HashMap<ResourceId, Vec<UnresolvedDataSourceInput>> {
    classify_apply_time_data_source_reads(
        data_sources,
        &managed.iter().collect::<Vec<_>>(),
        ManagedCurrentView::base(managed_current),
    )
}

#[cfg(test)]
mod round6_tests;
