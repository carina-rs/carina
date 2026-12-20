//! Live managed-read evidence and current-instance retirement.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;

use carina_core::differ::Orphans;
use carina_core::effect::Effect;
use carina_core::managed_read::read_managed_resource;
use carina_core::planning_state::{StateOnlyEffect, StatePlanEdits};
use carina_core::provider::{HostError, HostProvider};
use carina_core::resource::{
    Current, Directives, ResolvedResource, ResolvedResourceId, ResourceId, SnapshotState,
};
use carina_core::schema::{SchemaKind, SchemaRegistry};
use carina_state::{RefreshTarget, ResolvedRemovedClaims, StateFile};

use super::incremental_state_saver::MidRunStateWriter;
use crate::commands::apply::saved_plan::RecordedSavedPlanRemoval;
use crate::error::AppError;

/// A live not-found observation bound to one persisted current instance.
/// Neither saved observations nor partial-read markers can construct it.
///
/// ```compile_fail,E0451
/// use carina_cli::wiring::ConfirmedNotFound;
/// fn forge(target: carina_state::RefreshTarget) -> ConfirmedNotFound {
///     ConfirmedNotFound { target, current: serde_json::Value::Null }
/// }
/// ```
///
/// ```compile_fail,E0277
/// use carina_cli::wiring::ConfirmedNotFound;
/// let _: ConfirmedNotFound = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Clone)]
pub struct ConfirmedNotFound {
    target: RefreshTarget,
    current: serde_json::Value,
}

pub(crate) struct ManagedRefreshRead<T = SnapshotState> {
    pub value: T,
    pub not_found: Option<ConfirmedNotFound>,
}

impl<T> ManagedRefreshRead<T> {
    pub(crate) fn map<U>(self, map: impl FnOnce(T) -> U) -> ManagedRefreshRead<U> {
        ManagedRefreshRead {
            value: map(self.value),
            not_found: self.not_found,
        }
    }
}

/// Bind the shared live-read classification to a persisted current instance.
/// Only this boundary mints retirement evidence; deposed reads use the core
/// reader directly and cannot mint current-instance evidence.
pub(crate) async fn read_managed_observation(
    provider: &dyn HostProvider,
    target: &RefreshTarget,
    state_file: Option<&StateFile>,
) -> Result<ManagedRefreshRead, HostError> {
    let observation = read_managed_resource(provider, target.id(), target.identifier()).await?;
    let not_found = if observation.is_absent() {
        state_file
            .and_then(|state| state.find_resource_for_id(target.id()))
            .filter(|row| row.identifier() == Some(target.identifier()))
            .map(|row| ConfirmedNotFound {
                target: target.clone(),
                current: serde_json::to_value(row.current())
                    .expect("persisted current instance serializes"),
            })
    } else {
        None
    };
    Ok(ManagedRefreshRead {
        value: observation.into_state(),
        not_found,
    })
}

/// Retire exactly the current instance observed missing, preserving deposed
/// generations. Repeated checkpoint/final writeback is idempotent.
pub(crate) fn retire_confirmed_missing(
    state: &mut StateFile,
    evidence: &ConfirmedNotFound,
) -> Result<bool, AppError> {
    let id = evidence.target.id();
    let identity = id
        .identity_str()
        .expect("persisted read target has an identity");
    let Some(row) = state.find_resource(&id.provider, &id.resource_type, identity) else {
        return Ok(false);
    };
    if !row.has_current_instance() {
        return Ok(false);
    }
    if row.directives.provider_instance != id.provider_instance
        || row.identifier() != Some(evidence.target.identifier())
        || serde_json::to_value(row.current()).expect("persisted current instance serializes")
            != evidence.current
    {
        return Err(AppError::Validation(format!(
            "Cannot retire {} from state: the persisted current instance changed; create a new plan before applying",
            id.human(),
        )));
    }
    state.remove_resource(&id.provider, &id.resource_type, identity);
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
        .map(|row| (&row.directives).into());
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
            let id = ResolvedResourceId::try_new(evidence.target.id().clone())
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
                    let target = evidence.target.id();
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
                let id = evidence.target.id();
                retired.push((
                    id,
                    retired_row_was_protected(state, id, configured_directives(id), schemas),
                ));
            }
        }
        if !retired.is_empty() {
            writer.write_state(&mut next).await?;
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
            already_removed: HashSet::new(),
        }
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
        let id = ResourceId::with_provider_identity(
            &row.provider,
            &row.resource_type,
            row.identity.clone(),
            row.directives.provider_instance.clone(),
        );
        PreparedRows::from_state(Some(state), &ResolvedRemovedClaims::resolve(&[], None))
            .refreshable
            .current(&id)
            .unwrap()
            .read_target()
            .unwrap()
    }

    fn provider(behavior: MockBehavior) -> impl HostProvider {
        crate::provider_text_fixtures::boundary(Box::new(
            ConfiguredBuiltinMock::new(behavior, MockScope::memory()).create_provider(),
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
                row.directives.set_prevent_destroy(prevent_destroy);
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
                let mut row =
                    ResourceState::try_applied("test.resource", "r", "mock", identifier).unwrap();
                row.directives.provider_instance = route.map(str::to_owned);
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
            let mut row =
                ResourceState::try_applied("test.resource", identity, "mock", identifier).unwrap();
            row.directives.provider_instance = route.map(str::to_owned);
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
        assert_eq!(
            missing.get(&west).unwrap().target.identifier().as_str(),
            "new-id"
        );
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
            let mut row =
                ResourceState::try_applied("test.resource", "r", "mock", identifier).unwrap();
            row.directives.provider_instance = route;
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
        let checkpoint = inputs.build_state(state.clone(), &result).unwrap();
        let final_state = inputs.build_state(state, &result).unwrap();
        let repeated = inputs.build_state(checkpoint.clone(), &result).unwrap();
        for state in [checkpoint, final_state, repeated] {
            assert_eq!(state.resources().len(), 1);
            let row = &state.resources()[0];
            assert!(!row.has_current_instance());
            assert_eq!(row.deposed.len(), 1);
            assert_eq!(row.deposed[0].identifier, "old-id");
        }
    }
}
