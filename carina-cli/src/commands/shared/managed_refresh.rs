//! Live managed-read evidence and current-instance retirement.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;

use carina_core::differ::Orphans;
use carina_core::effect::Effect;
use carina_core::managed_read::{ManagedObservation, read_managed_resource};
use carina_core::planning_state::{StateOnlyEffect, StatePlanEdits};
use carina_core::provider::{AppliedIdentifier, HostError, HostProvider};
use carina_core::provider_call_time::{ProviderCallTime, measure};
use carina_core::resource::{
    Current, DeposedKey, Directives, ResolvedResource, ResolvedResourceId, ResourceId,
    SnapshotState,
};
use carina_core::schema::{SchemaKind, SchemaRegistry};
use carina_state::{RefreshTarget, ResolvedRemovedClaims, StateFile};

use super::incremental_state_saver::MidRunStateWriter;
use crate::commands::apply::saved_plan::RecordedSavedPlanRemoval;
use crate::error::AppError;

/// A live not-found observation bound to one persisted instance or generation.
/// Neither saved observations nor partial-read markers can construct it.
///
/// ```compile_fail,E0451
/// use carina_cli::wiring::ConfirmedNotFound;
/// fn forge(target: carina_state::RefreshTarget) -> ConfirmedNotFound {
///     ConfirmedNotFound {
///         id: target.id().clone(), identifier: target.identifier().clone(), instance: todo!(),
///     }
/// }
/// ```
///
/// ```compile_fail,E0277
/// use carina_cli::wiring::ConfirmedNotFound;
/// let _: ConfirmedNotFound = serde_json::from_str("{}").unwrap();
/// ```
///
/// An absent snapshot or current projection grants no retirement authority:
///
/// ```compile_fail,E0277
/// use carina_cli::wiring::ConfirmedNotFound;
/// use carina_core::resource::{ResourceId, SnapshotState};
/// let absent = SnapshotState::not_found(ResourceId::with_identity("test.Resource", "r"));
/// let evidence: ConfirmedNotFound = absent.into();
/// ```
///
/// ```compile_fail,E0277
/// use carina_cli::wiring::ConfirmedNotFound;
/// use carina_core::resource::{Current, ResourceId};
/// let absent = Current::absent(ResourceId::with_identity("test.Resource", "r"));
/// let evidence: ConfirmedNotFound = absent.into();
/// ```
#[derive(Clone)]
pub struct ConfirmedNotFound {
    id: ResourceId,
    identifier: AppliedIdentifier,
    instance: MissingInstance,
}

#[derive(Clone)]
enum MissingInstance {
    Current(serde_json::Value),
    Deposed {
        row_id: ResolvedResourceId,
        key: DeposedKey,
    },
}

enum ObservedInstance<'a> {
    Current,
    Deposed(&'a carina_state::RefreshableDeposed),
}

/// The sole evidence mint: require an absent classified read and bind its
/// actual routed address and identifier to the persisted instance it observed.
fn confirm_not_found(
    observation: &ManagedObservation,
    state: Option<&StateFile>,
    instance: ObservedInstance<'_>,
) -> Option<ConfirmedNotFound> {
    if !observation.is_absent() {
        return None;
    }
    let state = state?;
    let id = observation.id();
    let identifier = observation.identifier();
    let instance = match instance {
        ObservedInstance::Current => {
            let row = state.find_resource_for_id(id)?;
            if row.directives().provider_instance != id.provider_instance
                || row.identifier() != Some(identifier)
            {
                return None;
            }
            MissingInstance::Current(
                serde_json::to_value(row.current()).expect("persisted current instance serializes"),
            )
        }
        ObservedInstance::Deposed(target) => {
            if target.id().as_inner() != id || target.generation().identifier != identifier.as_str()
            {
                return None;
            }
            let row_id = target.row_id();
            let generation = state
                .find_resource(
                    &row_id.provider,
                    &row_id.resource_type,
                    row_id.identity_str(),
                )?
                .deposed
                .iter()
                .find(|generation| generation.key == target.generation().key)?;
            if generation.identifier != identifier.as_str()
                || generation.provider_instance != id.provider_instance
            {
                return None;
            }
            MissingInstance::Deposed {
                row_id: row_id.clone(),
                key: generation.key.clone(),
            }
        }
    };
    Some(ConfirmedNotFound {
        id: id.clone(),
        identifier: identifier.clone(),
        instance,
    })
}

pub(crate) struct ManagedRefreshRead<T = SnapshotState> {
    pub value: T,
    pub not_found: Option<ConfirmedNotFound>,
    pub duration: ProviderCallTime,
}

impl<T> ManagedRefreshRead<T> {
    pub(crate) fn map<U>(self, map: impl FnOnce(T) -> U) -> ManagedRefreshRead<U> {
        ManagedRefreshRead {
            value: map(self.value),
            not_found: self.not_found,
            duration: self.duration,
        }
    }
}

/// Bind the shared live-read classification to a persisted current instance.
/// All absence-driven retirements use the same evidence adapter.
pub(crate) async fn read_managed_observation(
    provider: &dyn HostProvider,
    target: &RefreshTarget,
    state_file: Option<&StateFile>,
) -> Result<ManagedRefreshRead, HostError> {
    let (observation, duration) = measure(read_managed_resource(
        provider,
        target.id(),
        target.identifier(),
    ))
    .await;
    let observation = observation?;
    let not_found = confirm_not_found(&observation, state_file, ObservedInstance::Current);
    Ok(ManagedRefreshRead {
        value: observation.into_state(),
        not_found,
        duration,
    })
}

pub(crate) async fn read_deposed_observation<P: HostProvider + ?Sized>(
    provider: &P,
    target: &carina_state::RefreshableDeposed,
    state: &StateFile,
) -> Result<ManagedRefreshRead, HostError> {
    let read = target
        .read_target()
        .expect("deposed read eligibility was checked");
    let (observation, duration) = measure(read_managed_resource(
        provider,
        read.id(),
        read.identifier(),
    ))
    .await;
    let observation = observation?;
    let not_found = confirm_not_found(&observation, Some(state), ObservedInstance::Deposed(target));
    if observation.is_absent() && not_found.is_none() {
        return Err(HostError::internal(
            "persisted deposed generation changed during refresh",
        ));
    }
    Ok(ManagedRefreshRead {
        value: observation.into_state(),
        not_found,
        duration,
    })
}

/// Retire exactly the current instance observed missing, preserving deposed
/// generations. Repeated checkpoint/final writeback is idempotent.
pub(crate) fn retire_confirmed_missing(
    state: &mut StateFile,
    evidence: &ConfirmedNotFound,
) -> Result<bool, AppError> {
    try_retire_confirmed_missing(state, evidence)
        .map_err(|reason| reason.validation_error(&evidence.id))
}

fn try_retire_confirmed_missing(
    state: &mut StateFile,
    evidence: &ConfirmedNotFound,
) -> Result<bool, RetirementSkipReason> {
    if !confirmed_current_is_unchanged(state, evidence)? {
        return Ok(false);
    }
    let id = &evidence.id;
    state.remove_resource(&id.provider, &id.resource_type, id.identity_str().unwrap());
    Ok(true)
}

fn confirmed_current_is_unchanged(
    state: &StateFile,
    evidence: &ConfirmedNotFound,
) -> Result<bool, RetirementSkipReason> {
    let MissingInstance::Current(current) = &evidence.instance else {
        return Err(RetirementSkipReason::DeposedEvidence);
    };
    let id = &evidence.id;
    let identity = id
        .identity_str()
        .expect("persisted read target has an identity");
    let Some(row) = state.find_resource(&id.provider, &id.resource_type, identity) else {
        return Ok(false);
    };
    if !row.has_current_instance() {
        return Ok(false);
    }
    if row.directives().provider_instance != id.provider_instance
        || row.identifier() != Some(&evidence.identifier)
        || serde_json::to_value(row.current()).expect("persisted current instance serializes")
            != *current
    {
        return Err(RetirementSkipReason::CurrentInstanceChanged);
    }
    Ok(true)
}

/// Retire only the generation whose identifier and route were read. An absent
/// snapshot alone cannot call this operation or authorize removal.
pub(crate) fn retire_confirmed_deposed(
    state: &mut StateFile,
    evidence: &ConfirmedNotFound,
) -> Result<bool, AppError> {
    let MissingInstance::Deposed { row_id, key } = &evidence.instance else {
        return Err(AppError::Validation(
            "current absence cannot retire a deposed generation".into(),
        ));
    };
    let Some(generation) = state
        .find_resource(
            &row_id.provider,
            &row_id.resource_type,
            row_id.identity_str(),
        )
        .and_then(|row| row.deposed.iter().find(|generation| &generation.key == key))
    else {
        return Ok(false);
    };
    if generation.identifier != evidence.identifier.as_str()
        || generation.provider_instance != evidence.id.provider_instance
    {
        return Err(AppError::Validation(format!(
            "Cannot retire {} generation {key} from state: the persisted generation changed; refresh again before applying",
            row_id.human(),
        )));
    }
    state.remove_deposed_generation(
        &row_id.provider,
        &row_id.resource_type,
        row_id.identity_str(),
        key,
    );
    Ok(true)
}

/// Ordering uses the full routed resource identity, without display strings.
#[derive(Clone, PartialEq, Eq)]
struct RetirementId(ResolvedResourceId);

impl Ord for RetirementId {
    fn cmp(&self, other: &Self) -> Ordering {
        (
            &self.0.provider,
            &self.0.resource_type,
            self.0.identity(),
            &self.0.provider_instance,
        )
            .cmp(&(
                &other.0.provider,
                &other.0.resource_type,
                other.0.identity(),
                &other.0.provider_instance,
            ))
    }
}

impl PartialOrd for RetirementId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Default)]
pub(crate) struct MissingStateRetirements(BTreeMap<RetirementId, ConfirmedNotFound>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RetirementSkipReason {
    CurrentInstanceChanged,
    DeposedEvidence,
}

impl RetirementSkipReason {
    fn validation_error(self, id: &ResourceId) -> AppError {
        AppError::Validation(match self {
            Self::CurrentInstanceChanged => format!(
                "Cannot retire {} from state: the persisted current instance changed; create a new plan before applying",
                id.human(),
            ),
            Self::DeposedEvidence => "deposed absence cannot retire a current instance".into(),
        })
    }
}

/// Recovery diagnostics carry only the address and a host-defined reason.
/// Checkpoints discard them; the final save reports them after persistence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SkippedRetirement {
    pub id: ResourceId,
    pub reason: RetirementSkipReason,
}

impl std::fmt::Display for SkippedRetirement {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self.reason {
            RetirementSkipReason::CurrentInstanceChanged => {
                "it was not found after the failed operation, but its state row changed since that read"
            }
            RetirementSkipReason::DeposedEvidence => {
                "the not-found read was for a deposed instance"
            }
        };
        write!(formatter, "Kept {} in state: {reason}", self.id.human())
    }
}

/// Describe protection before retirement removes the persisted current row.
/// Match delete guards: configuration overrides state, then schema defaults apply.
fn retired_row_was_protected(
    state: &StateFile,
    id: &ResourceId,
    configured_directives: Option<&Directives>,
    schemas: &SchemaRegistry,
) -> bool {
    let persisted_directives: Option<Directives> = state
        .find_resource_for_id(id)
        .map(|row| row.directives().into());
    configured_directives
        .or(persisted_directives.as_ref())
        .is_some_and(|directives| {
            schemas
                .resolve_directives(id, SchemaKind::Resource, directives)
                .prevent_destroy_source()
                .is_some()
        })
}

impl MissingStateRetirements {
    pub(crate) fn record(&mut self, evidence: Option<ConfirmedNotFound>) {
        if let Some(evidence) = evidence {
            let id = ResolvedResourceId::try_new(evidence.id.clone())
                .expect("persisted read target has a resolved identity");
            self.0.insert(RetirementId(id), evidence);
        }
    }

    pub(crate) fn get(&self, id: &ResourceId) -> Option<&ConfirmedNotFound> {
        let id = ResolvedResourceId::try_new(id.clone())?;
        self.0.get(&RetirementId(id))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Recovery carries the actual classified reads across the executor
    /// boundary. Bind them to the immutable pre-execution persisted state,
    /// then check that instance again at each checkpoint and the final save.
    pub(crate) fn from_recovery<'a>(
        reads: impl IntoIterator<Item = &'a ManagedObservation>,
        state_at_execution: Option<&StateFile>,
    ) -> Self {
        let mut missing = Self::default();
        for observation in reads {
            missing.record(confirm_not_found(
                observation,
                state_at_execution,
                ObservedInstance::Current,
            ));
        }
        missing
    }

    /// Recovery follows provider mutations. Keep changed instances without
    /// blocking checkpoint or final persistence of the execution result.
    pub(crate) fn retire_in(&self, state: &mut StateFile) -> Vec<SkippedRetirement> {
        let mut skipped = Vec::new();
        for evidence in self.0.values() {
            if let Err(reason) = try_retire_confirmed_missing(state, evidence) {
                skipped.push(SkippedRetirement {
                    id: evidence.id.clone(),
                    reason,
                });
            }
        }
        skipped
    }

    fn confirms_current(&self, state: &StateFile, id: &ResourceId) -> Result<bool, AppError> {
        self.get(id).map_or(Ok(false), |evidence| {
            confirmed_current_is_unchanged(state, evidence)
                .map_err(|reason| reason.validation_error(&evidence.id))
        })
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = ResolvedResourceId> + '_ {
        self.0.keys().map(|id| id.0.clone())
    }

    /// Final orphan ownership selects live evidence after moves and expansion;
    /// an absence projection on its own grants no retirement authority.
    pub(crate) fn add_orphan_effects(
        &self,
        plan: &mut impl StatePlanEdits,
        orphans: &Orphans,
        desired: &HashSet<ResolvedResourceId>,
    ) {
        for id in self.ids() {
            if !desired.contains(&id)
                && orphans
                    .get(id.as_inner())
                    .is_some_and(|orphan| matches!(orphan.current(), Current::Absent(_)))
            {
                plan.add_state_effect(
                    StateOnlyEffect::try_new(Effect::Remove { id }).expect("Remove is state-only"),
                );
            }
        }
    }

    pub(crate) fn for_effects<S>(&self, effects: &[Effect<S>]) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(_, evidence)| {
                    let target = &evidence.id;
                    effects.iter().any(
                        |effect| matches!(effect, Effect::Remove { id } if id.as_inner() == target),
                    )
                })
                .map(|(id, evidence)| (id.clone(), evidence.clone()))
                .collect(),
        )
    }

    /// Use the command's existing locked writer before provider mutations, so
    /// an immediate failure cannot leave an already completed removal unsaved.
    pub(crate) async fn persist<'a>(
        &self,
        state: &mut StateFile,
        writer: &MidRunStateWriter,
        schemas: &SchemaRegistry,
        configured_directives: impl Fn(&ResourceId) -> Option<&'a Directives>,
    ) -> Result<(), AppError> {
        let mut next = state.clone();
        let mut retired = Vec::new();
        for evidence in self.0.values() {
            if retire_confirmed_missing(&mut next, evidence)? {
                let id = &evidence.id;
                retired.push((
                    id,
                    retired_row_was_protected(state, id, configured_directives(id), schemas),
                ));
            }
        }
        if !retired.is_empty() {
            let prepared = next.prepare_write();
            writer.write_state(&prepared).await?;
            *state = next;
            for (id, protected) in retired {
                println!(
                    "Removed {} from state: resource no longer exists{}",
                    id.human(),
                    if protected {
                        " (prevent_destroy row; nothing was deleted)"
                    } else {
                        ""
                    },
                );
            }
        }
        Ok(())
    }
}

/// Required apply input shared by execution, pre-mutation persistence and all
/// checkpoint/final rebuilds. Authority comes only from resolved `removed`
/// claims, `RecordedSavedPlanRemoval` minted by the saved-plan removal decode,
/// or `ConfirmedNotFound` evidence. Nothing else supplies authority.
pub(crate) struct ApplyStateRemovals {
    explicit: ResolvedRemovedClaims,
    recorded: HashMap<ResolvedResourceId, RecordedSavedPlanRemoval>,
    missing: MissingStateRetirements,
    displaced_missing: MissingStateRetirements,
    already_removed: HashSet<ResolvedResourceId>,
}

pub(crate) enum RemovalAuthority<'a> {
    Explicit,
    RecordedInSavedPlan(&'a RecordedSavedPlanRemoval),
    ConfirmedMissing(&'a ConfirmedNotFound),
    AlreadyRemoved,
}

impl ApplyStateRemovals {
    pub(crate) fn new(explicit: ResolvedRemovedClaims, missing: MissingStateRetirements) -> Self {
        Self {
            explicit,
            recorded: HashMap::new(),
            missing,
            displaced_missing: MissingStateRetirements::default(),
            already_removed: HashSet::new(),
        }
    }

    pub(crate) fn with_displaced_missing(mut self, missing: MissingStateRetirements) -> Self {
        self.displaced_missing = missing;
        self
    }

    pub(crate) fn confirms_displaced_missing(
        &self,
        state: &StateFile,
        id: &ResourceId,
    ) -> Result<bool, AppError> {
        self.displaced_missing.confirms_current(state, id)
    }

    /// Accept only routed witnesses minted by the saved-plan removal decode.
    pub(crate) fn with_recorded_saved_plan_removals(
        mut self,
        removals: impl IntoIterator<Item = RecordedSavedPlanRemoval>,
    ) -> Self {
        self.recorded.extend(
            removals
                .into_iter()
                .map(|removal| (removal.id().clone(), removal)),
        );
        self
    }

    /// Saved automatic removals whose locked row has no current instance.
    /// These effects grant no authority to clean up any persisted state.
    pub(crate) fn with_already_removed(
        mut self,
        ids: impl IntoIterator<Item = ResolvedResourceId>,
    ) -> Self {
        self.already_removed.extend(ids);
        self
    }

    pub(crate) fn authority(
        &self,
        id: &ResolvedResourceId,
    ) -> Result<RemovalAuthority<'_>, AppError> {
        if self.explicit.ids().any(|claimed| claimed == id) {
            return Ok(RemovalAuthority::Explicit);
        }
        if let Some(recorded) = self.recorded.get(id) {
            return Ok(RemovalAuthority::RecordedInSavedPlan(recorded));
        }
        if self.already_removed.contains(id) {
            return Ok(RemovalAuthority::AlreadyRemoved);
        }
        self.missing.get(id.as_inner()).map(RemovalAuthority::ConfirmedMissing).ok_or_else(|| {
            AppError::Validation(format!(
                "Cannot remove {} from state without an explicit `removed` claim or live not-found evidence; create a new plan before applying",
                id.human(),
            ))
        })
    }

    pub(crate) fn validate<S>(&self, effects: &[Effect<S>]) -> Result<(), AppError> {
        for effect in effects {
            if let Effect::Remove { id } = effect {
                self.authority(id)?;
            }
        }
        Ok(())
    }

    pub(crate) fn apply_to<S>(
        &self,
        state: &mut StateFile,
        effects: &[Effect<S>],
    ) -> Result<(), AppError> {
        for effect in effects {
            if let Effect::Remove { id } = effect {
                match self.authority(id)? {
                    RemovalAuthority::ConfirmedMissing(evidence) => {
                        retire_confirmed_missing(state, evidence)?;
                    }
                    RemovalAuthority::AlreadyRemoved
                        if state
                            .find_resource_for_id(id.as_inner())
                            .is_some_and(|row| row.has_current_instance()) =>
                    {
                        return Err(AppError::Validation(format!(
                            "Cannot skip saved removal for {}: the persisted current instance changed; create a new plan before applying",
                            id.human(),
                        )));
                    }
                    RemovalAuthority::Explicit
                    | RemovalAuthority::RecordedInSavedPlan(_)
                    | RemovalAuthority::AlreadyRemoved => {}
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn persist<S>(
        &self,
        state: Option<&mut StateFile>,
        writer: &MidRunStateWriter,
        resources: &[ResolvedResource<S>],
        schemas: &SchemaRegistry,
        cancel: &carina_core::shutdown::ShutdownToken,
    ) -> Result<(), AppError> {
        if self.missing.is_empty() {
            return Ok(());
        }
        if cancel.phase() != carina_core::shutdown::ShutdownPhase::Running {
            return Err(AppError::Interrupted);
        }
        let state = state.ok_or_else(|| {
            AppError::Validation(
                "Cannot retire a missing resource without persisted state".to_owned(),
            )
        })?;
        self.missing
            .persist(state, writer, schemas, |id| {
                resources
                    .iter()
                    .find(|resource| &resource.id == id)
                    .map(|resource| &resource.directives)
            })
            .await
    }
}

/// Absence in a saved snapshot identifies intent for display/replay only.
/// This rendering grants no authority to change persisted state.
pub(crate) fn format_missing_removal_reasons<S>(
    effects: &[Effect<S>],
    current: &HashMap<ResourceId, Current>,
) -> String {
    let mut output = String::new();
    for effect in effects {
        if let Effect::Remove { id } = effect
            && matches!(current.get(id.as_inner()), Some(Current::Absent(_)))
        {
            writeln!(output, "  {}: resource no longer exists", id.human()).unwrap();
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use carina_provider_mock::{ConfiguredBuiltinMock, MockBehavior, MockScope};
    use carina_state::{PreparedRows, ResolvedRemovedClaims, ResourceState};

    fn state() -> StateFile {
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("test.resource", "r", "mock", "r-id").unwrap(),
            )
            .unwrap();
        state
    }

    fn target(state: &StateFile) -> RefreshTarget {
        let row = &state.resources()[0];
        let id = row.id().into_inner();
        PreparedRows::from_state(Some(state), &ResolvedRemovedClaims::resolve(&[], None))
            .refreshable
            .current(&id)
            .unwrap()
            .read_target()
            .unwrap()
    }

    fn provider(behavior: MockBehavior) -> impl HostProvider {
        crate::provider_text_fixtures::boundary(Box::new(
            ConfiguredBuiltinMock::new(behavior, MockScope::memory())
                .create_provider()
                .into_inner_for_test(),
        ))
    }

    #[test]
    fn retired_row_protection_resolves_configured_or_persisted_directives() {
        let mut schemas = SchemaRegistry::new();
        schemas
            .insert_provider_witness("mock", &carina_provider_mock::builtin_schema_witness())
            .unwrap();
        let id =
            ResourceId::with_provider_identity("mock", "test.default_prevent_destroy", "r", None);
        for (persisted, configured, expected) in [
            (None, None, true),
            (Some(true), None, true),
            (Some(false), None, false),
            (None, Some(Directives::default()), true),
            (Some(false), Some(Directives::default()), true),
            (
                None,
                Some(Directives::default().with_prevent_destroy(false)),
                false,
            ),
            (
                Some(true),
                Some(Directives::default().with_prevent_destroy(false)),
                false,
            ),
            (
                Some(false),
                Some(Directives::default().with_prevent_destroy(true)),
                true,
            ),
        ] {
            let mut row =
                ResourceState::try_applied("test.default_prevent_destroy", "r", "mock", "r-id")
                    .unwrap();
            if let Some(prevent_destroy) = persisted {
                let mut directives = row.directives().clone();
                directives.set_prevent_destroy(prevent_destroy);
                row.update_directives(directives);
            }
            let mut state = StateFile::new();
            state.upsert_resource(row).unwrap();
            assert_eq!(
                retired_row_was_protected(&state, &id, configured.as_ref(), &schemas),
                expected,
                "persisted: {persisted:?}, configured: {configured:?}"
            );
        }
    }

    #[tokio::test]
    async fn missing_read_without_persisted_row_cannot_mint_evidence() {
        let state = state();
        let provider = provider(MockBehavior::default());
        let read = read_managed_observation(&provider, &target(&state), None)
            .await
            .unwrap();
        assert!(!read.value.exists);
        assert!(read.not_found.is_none());
    }

    #[tokio::test]
    async fn deposed_absence_evidence_checks_row_key_identifier_and_route() {
        for behavior in [
            MockBehavior::default(),
            MockBehavior {
                read_not_found_error_for: Some(carina_provider_mock::ResourceSelector::Any),
                ..MockBehavior::default()
            },
        ] {
            let mut original = state();
            let mut row = original.resources()[0].clone();
            for key in ["old", "sibling"] {
                row.deposed
                    .push(carina_state::DeposedInstance::from_persisted_json(
                        serde_json::from_value(serde_json::json!(key)).unwrap(),
                        format!("{key}-id"),
                        None,
                        [],
                        Default::default(),
                    ));
            }
            original.upsert_resource(row).unwrap();
            let rows = PreparedRows::from_state(
                Some(&original),
                &ResolvedRemovedClaims::resolve(&[], None),
            );
            let target = rows.refreshable.deposed_targets(&original).next().unwrap();
            let provider = provider(behavior);
            let evidence = read_deposed_observation(&provider, &target, &original)
                .await
                .unwrap()
                .not_found
                .unwrap();
            for change in ["identifier", "route"] {
                let mut changed = StateFile::new();
                let mut row = original.resources()[0].clone();
                if change == "identifier" {
                    row.deposed[0].identifier = "replacement-id".into();
                } else {
                    row.deposed[0].provider_instance = Some("other".into());
                }
                changed.upsert_resource(row).unwrap();
                let before = serde_json::to_value(&changed).unwrap();
                assert!(retire_confirmed_deposed(&mut changed, &evidence).is_err());
                assert_eq!(serde_json::to_value(&changed).unwrap(), before);
            }
            let mut other_key = StateFile::new();
            let mut row = original.resources()[0].clone();
            row.deposed[0].key = serde_json::from_value(serde_json::json!("new-key")).unwrap();
            other_key.upsert_resource(row).unwrap();
            assert!(!retire_confirmed_deposed(&mut other_key, &evidence).unwrap());
            assert_eq!(other_key.resources()[0].deposed.len(), 2);
            let mut other_row = StateFile::new();
            let mut row =
                ResourceState::try_applied("test.resource", "other", "mock", "r-id").unwrap();
            row.deposed = original.resources()[0].deposed.clone();
            other_row.upsert_resource(row).unwrap();
            assert!(!retire_confirmed_deposed(&mut other_row, &evidence).unwrap());
            assert_eq!(other_row.resources()[0].deposed.len(), 2);
            assert!(retire_confirmed_missing(&mut original.clone(), &evidence).is_err());
            let mut retired = original.clone();
            assert!(retire_confirmed_deposed(&mut retired, &evidence).unwrap());
            assert!(!retire_confirmed_deposed(&mut retired, &evidence).unwrap());
            assert_eq!(
                retired.resources()[0].identifier(),
                original.resources()[0].identifier()
            );
            assert_eq!(retired.resources()[0].deposed.len(), 1);
            assert_eq!(retired.resources()[0].deposed[0].identifier, "sibling-id");
        }
    }

    #[tokio::test]
    async fn recovery_absence_evidence_checks_unchanged_current_at_every_writeback() {
        for behavior in [
            MockBehavior::default(),
            MockBehavior {
                read_not_found_error_for: Some(carina_provider_mock::ResourceSelector::Any),
                ..MockBehavior::default()
            },
        ] {
            let mut original = state();
            let mut row = original.resources()[0].clone();
            row.deposed
                .push(carina_state::DeposedInstance::from_persisted_json(
                    serde_json::from_value(serde_json::json!("old")).unwrap(),
                    "old-id".into(),
                    None,
                    [],
                    Default::default(),
                ));
            original.upsert_resource(row).unwrap();
            let other_id = ResourceId::with_provider_identity("mock", "test.resource", "z", None);
            original
                .upsert_resource(
                    ResourceState::try_applied("test.resource", "z", "mock", "z-id").unwrap(),
                )
                .unwrap();
            let provider = provider(behavior);
            let target = target(&original);
            let read = read_managed_resource(&provider, target.id(), target.identifier())
                .await
                .unwrap();
            let mut result: carina_core::executor::ExecutionResult =
                carina_core::executor::ExecutionResult::empty();
            result.managed_current.insert(
                target.id().clone(),
                Current::from_snapshot(read.clone().into_state()),
            );
            result.recovery_reads.insert(target.id().clone(), read);
            let other_read = read_managed_resource(
                &provider,
                &other_id,
                &AppliedIdentifier::new("z-id").unwrap(),
            )
            .await
            .unwrap();
            result.recovery_reads.insert(other_id.clone(), other_read);
            let written = carina_core::resource::Resource::with_provider(
                "mock",
                "test.resource",
                "written",
                None,
            );
            let written_state =
                carina_core::resource::State::<carina_core::resource::NoPlaceholder>::existing(
                    written.id.clone(),
                    HashMap::new(),
                )
                .with_identifier("written-id");
            result.applied_states.insert(
                written.id.clone(),
                carina_core::executor::Applied::Complete {
                    state: written_state.to_snapshot(),
                    request: carina_core::executor::AcceptedRequest::from_create_permit_for_test(
                        &carina_core::test_utils::prepared_write::create_permit(&written),
                    ),
                },
            );
            let written = ResolvedResource::collect_resolved([written])
                .unwrap()
                .remove(0);
            let mut plan = carina_core::plan::Plan::new();
            plan.add(Effect::Create(written.clone()));
            let inputs =
                crate::commands::shared::state_writeback::ApplyStateSaveInputs::new_for_test(
                    vec![written.clone()],
                    plan,
                    SchemaRegistry::new(),
                    None,
                    ApplyStateRemovals::new(
                        ResolvedRemovedClaims::resolve(&[], None),
                        Default::default(),
                    ),
                )
                .with_recovery_state(Some(&original));
            for change in ["identifier", "route", "attributes"] {
                let mut changed = original.clone();
                let mut row = changed.resources()[0].clone();
                if change == "identifier" {
                    row =
                        ResourceState::try_applied("test.resource", "r", "mock", "new-id").unwrap();
                } else if change == "route" {
                    row = row.with_provider_instance_for_test(Some("other".into()));
                } else {
                    row = row.with_attribute("name", serde_json::json!("changed"));
                }
                changed.upsert_resource(row).unwrap();
                let expected_row = serde_json::to_value(
                    changed.find_resource("mock", "test.resource", "r").unwrap(),
                )
                .unwrap();
                assert!(changed.find_resource_for_id(&written.id).is_none());
                for save in ["checkpoint", "final save"] {
                    let writeback = inputs
                        .build_state(
                            changed.clone(),
                            &carina_core::test_utils::execution_checkpoint(result.clone()),
                        )
                        .unwrap_or_else(|error| panic!("{save} must keep writing: {error}"));
                    let saved = writeback.state();
                    assert_eq!(
                        serde_json::to_value(
                            saved.find_resource("mock", "test.resource", "r").unwrap()
                        )
                        .unwrap(),
                        expected_row,
                        "{save} must preserve the changed row for {change}",
                    );
                    assert_eq!(
                        saved
                            .find_resource_for_id(&written.id)
                            .unwrap()
                            .identifier()
                            .unwrap()
                            .as_str(),
                        "written-id",
                        "{save} must persist completed provider writes",
                    );
                    assert!(saved.find_resource_for_id(&other_id).is_none());
                    let expected = vec![SkippedRetirement {
                        id: target.id().clone(),
                        reason: RetirementSkipReason::CurrentInstanceChanged,
                    }];
                    assert_eq!(writeback.skipped_retirements(), expected, "{save}");
                    let missing = MissingStateRetirements::from_recovery(
                        [
                            &result.recovery_reads[target.id()],
                            &result.recovery_reads[&other_id],
                        ],
                        Some(&original),
                    );
                    assert_eq!(missing.retire_in(&mut changed.clone()), expected);
                    assert_eq!(
                        expected[0].to_string(),
                        "Kept mock.test.resource r in state: it was not found after the failed operation, but its state row changed since that read",
                    );
                }
            }
            let checkpoint = inputs
                .build_state(
                    original.clone(),
                    &carina_core::test_utils::execution_checkpoint(result.clone()),
                )
                .unwrap();
            let final_state = inputs
                .build_state(
                    original,
                    &carina_core::test_utils::execution_checkpoint(result.clone()),
                )
                .unwrap();
            let repeated = inputs
                .build_state(
                    checkpoint.state().clone(),
                    &carina_core::test_utils::execution_checkpoint(result.clone()),
                )
                .unwrap();
            for writeback in [checkpoint, final_state, repeated] {
                assert!(!writeback.state().resources()[0].has_current_instance());
                assert_eq!(
                    writeback.state().resources()[0].deposed[0].identifier,
                    "old-id"
                );
                assert!(writeback.skipped_retirements().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn finalize_apply_returns_stale_recovery_warning_after_saving_changed_row() {
        use std::sync::Arc;

        use crate::commands::apply::finalize_apply;
        use crate::commands::shared::finalize::StatePersistence;
        use crate::commands::shared::incremental_state_saver::FinalStateBase;
        use crate::commands::shared::lock_heartbeat::StateLock;
        use crate::commands::shared::state_writeback::{ApplyStateSaveInputs, FinalizeApplyInput};

        for behavior in [
            MockBehavior::default(),
            MockBehavior {
                read_not_found_error_for: Some(carina_provider_mock::ResourceSelector::Any),
                ..MockBehavior::default()
            },
        ] {
            let original = state();
            let target = target(&original);
            let provider = provider(behavior);
            let read = read_managed_resource(&provider, target.id(), target.identifier())
                .await
                .unwrap();
            assert!(read.is_absent());
            let mut result: carina_core::executor::ExecutionResult =
                carina_core::executor::ExecutionResult::empty();
            result.managed_current.insert(
                target.id().clone(),
                Current::from_snapshot(read.clone().into_state()),
            );
            result.recovery_reads.insert(target.id().clone(), read);
            let inputs = Arc::new(
                ApplyStateSaveInputs::new_for_test(
                    Vec::new(),
                    carina_core::plan::Plan::new(),
                    SchemaRegistry::new(),
                    None,
                    ApplyStateRemovals::new(
                        ResolvedRemovedClaims::resolve(&[], None),
                        Default::default(),
                    ),
                )
                .with_recovery_state(Some(&original)),
            );
            for change in ["identifier", "route", "attributes"] {
                let mut changed = original.clone();
                let mut row = changed.resources()[0].clone();
                match change {
                    "identifier" => {
                        row = ResourceState::try_applied("test.resource", "r", "mock", "new-id")
                            .unwrap();
                    }
                    "route" => row = row.with_provider_instance_for_test(Some("other".into())),
                    _ => row = row.with_attribute("name", serde_json::json!("changed")),
                }
                let expected_row = serde_json::to_value(&row).unwrap();
                changed.upsert_resource(row).unwrap();

                let directory = tempfile::tempdir().unwrap();
                let state_path = directory.path().join("carina.state.json");
                let backend = carina_state::local_backend_for_test(&state_path);
                let lock = StateLock::disabled_for_test();
                let (skipped_exports, warnings) = finalize_apply(
                    crate::output_style::ColorMode::Plain,
                    FinalizeApplyInput {
                        result: &carina_core::test_utils::execution_checkpoint(result.clone()),
                        state_base: FinalStateBase::for_test(Some(changed)),
                        state_save_inputs: Arc::clone(&inputs),
                        export_resolution_inputs: None,
                        backend: backend.as_ref(),
                        lock: lock.as_ref(),
                        wait_aliases: &[],
                        pre_resolve_compositions: &[],
                    },
                    StatePersistence::Normal,
                )
                .await
                .expect("stale recovery evidence must not prevent the final save");

                assert!(skipped_exports.is_empty());
                assert_eq!(
                    warnings,
                    vec![SkippedRetirement {
                        id: target.id().clone(),
                        reason: RetirementSkipReason::CurrentInstanceChanged,
                    }]
                );
                assert_eq!(
                    warnings[0].to_string(),
                    "Kept mock.test.resource r in state: it was not found after the failed operation, but its state row changed since that read"
                );
                let saved = backend
                    .read_state()
                    .await
                    .unwrap()
                    .expect("final state must exist on disk");
                assert_eq!(saved.resources().len(), 1);
                assert_eq!(
                    serde_json::to_value(&saved.resources()[0]).unwrap(),
                    expected_row
                );
                assert_eq!(saved.serial, original.serial + 1);
            }
        }
    }

    #[tokio::test]
    async fn both_not_found_answers_mint_evidence_only_for_matching_current_instances() {
        for behavior in [
            MockBehavior::default(),
            MockBehavior {
                read_not_found_error_for: Some(carina_provider_mock::ResourceSelector::Any),
                ..MockBehavior::default()
            },
        ] {
            let state = state();
            let target = target(&state);
            let provider = provider(behavior);
            let read = read_managed_observation(&provider, &target, Some(&state))
                .await
                .unwrap();
            assert!(!read.value.exists);
            assert!(read.not_found.is_some());
            for (identifier, route) in [("other-id", None), ("r-id", Some("other"))] {
                let mut different = StateFile::new();
                let row = ResourceState::try_applied("test.resource", "r", "mock", identifier)
                    .unwrap()
                    .with_provider_instance_for_test(route.map(str::to_owned));
                different.upsert_resource(row).unwrap();
                let read = read_managed_observation(&provider, &target, Some(&different))
                    .await
                    .unwrap();
                assert!(!read.value.exists);
                assert!(read.not_found.is_none());
            }
            for persisted in [None, Some(&StateFile::new())] {
                let read = read_managed_observation(&provider, &target, persisted)
                    .await
                    .unwrap();
                assert!(!read.value.exists);
                assert!(read.not_found.is_none());
            }
        }
    }

    #[tokio::test]
    async fn failed_read_returns_no_retirement_evidence() {
        let state = state();
        let before = serde_json::to_value(&state).unwrap();
        let provider = provider(MockBehavior {
            read_fail_for: Some(carina_provider_mock::ResourceSelector::Any),
            ..MockBehavior::default()
        });
        let result = read_managed_observation(&provider, &target(&state), Some(&state)).await;
        assert!(matches!(result, Err(HostError::ApiError(_))));
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
    }

    #[test]
    fn automatic_remove_without_live_evidence_is_rejected_before_execution() {
        let mut state = state();
        let before = serde_json::to_value(&state).unwrap();
        let mut plan: carina_core::plan::Plan = carina_core::plan::Plan::new();
        plan.add(Effect::Remove {
            id: ResolvedResourceId::with_provider_identity("mock", "test.resource", "r", None),
        });
        let no_evidence = || {
            ApplyStateRemovals::new(
                ResolvedRemovedClaims::resolve(&[], None),
                MissingStateRetirements::default(),
            )
        };
        let error = crate::commands::shared::state_writeback::ApplyStateSaveInputs::new(
            vec![],
            plan.clone(),
            carina_core::schema::SchemaRegistry::new(),
            None,
            no_evidence(),
            &carina_core::provider::ProviderRouter::new(),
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
        assert!(no_evidence().apply_to(&mut state, plan.effects()).is_err());
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
    }

    #[test]
    fn already_removed_saved_effect_is_a_noop_and_cannot_retire_current() {
        let id = ResolvedResourceId::with_provider_identity("mock", "test.resource", "r", None);
        let mut plan: carina_core::plan::Plan = carina_core::plan::Plan::new();
        plan.add(Effect::Remove { id: id.clone() });
        let removals = ApplyStateRemovals::new(
            ResolvedRemovedClaims::resolve(&[], None),
            MissingStateRetirements::default(),
        )
        .with_already_removed([id]);
        assert_eq!(
            super::super::effect_execution::execute_state_only_effects(
                crate::output_style::ColorMode::Plain,
                plan.effects(),
                &removals,
            )
            .unwrap(),
            0,
        );
        let mut absent = StateFile::new();
        removals.apply_to(&mut absent, plan.effects()).unwrap();
        assert!(absent.resources().is_empty());
        let mut current = state();
        let before = serde_json::to_value(&current).unwrap();
        assert!(removals.apply_to(&mut current, plan.effects()).is_err());
        assert_eq!(serde_json::to_value(&current).unwrap(), before);
    }

    #[tokio::test]
    async fn missing_retirements_are_ordered_by_routed_id_and_replace_evidence() {
        let provider = provider(MockBehavior::default());
        let mut missing = MissingStateRetirements::default();
        for (identity, route, identifier) in [
            ("r", Some("west"), "old-id"),
            ("a", None, "a-id"),
            ("r", None, "r-id"),
            ("r", Some("east"), "east-id"),
            ("r", Some("west"), "new-id"),
        ] {
            let mut state = StateFile::new();
            let row = ResourceState::try_applied("test.resource", identity, "mock", identifier)
                .unwrap()
                .with_provider_instance_for_test(route.map(str::to_owned));
            state.upsert_resource(row).unwrap();
            missing.record(
                read_managed_observation(&provider, &target(&state), Some(&state))
                    .await
                    .unwrap()
                    .not_found,
            );
        }
        assert_eq!(
            missing
                .ids()
                .map(|id| (id.identity_str().to_owned(), id.provider_instance.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("a".into(), None),
                ("r".into(), None),
                ("r".into(), Some("east".into())),
                ("r".into(), Some("west".into()))
            ],
        );
        let west =
            ResourceId::with_provider_identity("mock", "test.resource", "r", Some("west".into()));
        assert_eq!(missing.get(&west).unwrap().identifier.as_str(), "new-id");
    }

    #[tokio::test]
    async fn missing_retirement_rejects_a_replacement_or_changed_route() {
        let state = state();
        let provider = provider(MockBehavior::default());
        let evidence = read_managed_observation(&provider, &target(&state), Some(&state))
            .await
            .unwrap()
            .not_found
            .unwrap();
        for (identifier, route) in [("replacement-id", None), ("r-id", Some("alias".to_owned()))] {
            let mut next = StateFile::new();
            let row = ResourceState::try_applied("test.resource", "r", "mock", identifier)
                .unwrap()
                .with_provider_instance_for_test(route);
            next.upsert_resource(row).unwrap();
            let before = serde_json::to_value(&next).unwrap();
            assert!(retire_confirmed_missing(&mut next, &evidence).is_err());
            assert_eq!(serde_json::to_value(&next).unwrap(), before);
        }
        let mut next = state.clone();
        let mut changed = next.resources()[0].clone();
        changed.set_persisted_attribute("name", serde_json::json!("replacement"));
        next.upsert_resource(changed).unwrap();
        assert!(retire_confirmed_missing(&mut next, &evidence).is_err());
        let mut next = state;
        assert!(retire_confirmed_missing(&mut next, &evidence).unwrap());
        assert!(!retire_confirmed_missing(&mut next, &evidence).unwrap());
    }

    #[tokio::test]
    async fn missing_orphan_becoming_final_desired_has_no_removal() {
        let state = state();
        let provider = provider(MockBehavior::default());
        let id = ResolvedResourceId::with_provider_identity("mock", "test.resource", "r", None);
        let loaded =
            PreparedRows::from_state(Some(&state), &ResolvedRemovedClaims::resolve(&[], None))
                .refreshable
                .build_orphans(&HashSet::new())
                .into_iter()
                .next()
                .unwrap()
                .1;
        let observed = crate::wiring::observe_loaded_orphan_with_retry(
            &provider,
            loaded,
            Some(&state),
            &carina_core::schema::SchemaRegistry::new(),
        )
        .await
        .unwrap();
        let orphans = Orphans::from([(id.clone(), observed.value)]);
        let mut missing = MissingStateRetirements::default();
        missing.record(observed.not_found);
        for configured in [false, true] {
            let desired = if configured {
                [id.clone()].into()
            } else {
                HashSet::new()
            };
            let mut plan = carina_core::plan::Plan::new();
            missing.add_orphan_effects(&mut plan, &orphans, &desired);
            assert_eq!(plan.effects().len(), usize::from(!configured));
        }
    }

    #[tokio::test]
    async fn missing_retirement_survives_checkpoint_and_final_rebuild_with_deposed() {
        let mut state = state();
        let mut row = state.resources()[0].clone();
        row.deposed
            .push(carina_state::DeposedInstance::from_persisted_json(
                serde_json::from_value(serde_json::json!("old")).unwrap(),
                "old-id".to_owned(),
                None,
                std::collections::BTreeMap::new(),
                Default::default(),
            ));
        state.upsert_resource(row).unwrap();
        let provider = provider(MockBehavior::default());
        let mut missing = MissingStateRetirements::default();
        missing.record(
            read_managed_observation(&provider, &target(&state), Some(&state))
                .await
                .unwrap()
                .not_found,
        );
        let mut plan: carina_core::plan::Plan = carina_core::plan::Plan::new();
        plan.add(Effect::Remove {
            id: missing.ids().next().unwrap(),
        });
        let inputs = crate::commands::shared::state_writeback::ApplyStateSaveInputs::new_for_test(
            vec![],
            plan,
            carina_core::schema::SchemaRegistry::new(),
            None,
            ApplyStateRemovals::new(ResolvedRemovedClaims::resolve(&[], None), missing),
        );
        let result = carina_core::executor::ExecutionResult::empty();
        let checkpoint = inputs
            .build_state(
                state.clone(),
                &carina_core::test_utils::execution_checkpoint(result.clone()),
            )
            .unwrap()
            .into_state();
        let final_state = inputs
            .build_state(
                state,
                &carina_core::test_utils::execution_checkpoint(result.clone()),
            )
            .unwrap()
            .into_state();
        let repeated = inputs
            .build_state(
                checkpoint.clone(),
                &carina_core::test_utils::execution_checkpoint(result.clone()),
            )
            .unwrap()
            .into_state();
        for state in [checkpoint, final_state, repeated] {
            assert_eq!(state.resources().len(), 1);
            let row = &state.resources()[0];
            assert!(!row.has_current_instance());
            assert_eq!(row.deposed.len(), 1);
            assert_eq!(row.deposed[0].identifier, "old-id");
        }
    }
}
