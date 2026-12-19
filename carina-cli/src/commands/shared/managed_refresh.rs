//! Live managed-read evidence and current-instance retirement.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::time::Duration;

use carina_core::differ::Orphans;
use carina_core::effect::Effect;
use carina_core::planning_state::{StateOnlyEffect, StatePlanEdits};
use carina_core::provider::{HostError, HostProvider, ReadOutcome, ReadRequest};
use carina_core::resource::{Current, ResolvedResourceId, ResourceId, SnapshotState};
use carina_state::{RefreshTarget, StateFile};

use super::incremental_state_saver::MidRunStateWriter;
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

#[derive(Clone, Copy)]
pub(crate) enum ManagedReadPolicy {
    Direct,
    Retry,
}

/// Preserve direct-read error handling and the retry path's canonical
/// not-found normalization. Only this provider-read boundary mints evidence.
pub(crate) async fn read_managed_observation(
    provider: &dyn HostProvider,
    target: &RefreshTarget,
    state_file: Option<&StateFile>,
    policy: ManagedReadPolicy,
) -> Result<ManagedRefreshRead, HostError> {
    let max_retries = match policy {
        ManagedReadPolicy::Direct => 0,
        ManagedReadPolicy::Retry => 3,
    };
    for attempt in 0..=max_retries {
        let outcome = match provider
            .read(target.id(), target.identifier(), ReadRequest)
            .await
        {
            Ok(outcome) => outcome,
            Err(HostError::NotFound(_)) if matches!(policy, ManagedReadPolicy::Retry) => {
                ReadOutcome::not_found(target.id().clone())
            }
            Err(error) if attempt < max_retries && error.is_transient() => {
                let delay = Duration::from_secs(1 << attempt);
                eprintln!(
                    "  Transient error reading {}, retrying in {}s...",
                    target.id(),
                    delay.as_secs()
                );
                tokio::time::sleep(delay).await;
                continue;
            }
            Err(error) => return Err(error),
        };
        let not_found = match &outcome {
            ReadOutcome::NotFound { .. } => state_file
                .and_then(|state| state.find_resource_for_id(target.id()))
                .filter(|row| row.identifier() == Some(target.identifier()))
                .map(|row| ConfirmedNotFound {
                    target: target.clone(),
                    current: serde_json::to_value(row.current())
                        .expect("persisted current instance serializes"),
                }),
            ReadOutcome::Found { .. } => None,
        };
        return Ok(ManagedRefreshRead {
            value: outcome.into_state(),
            not_found,
        });
    }
    unreachable!()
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

#[derive(Clone, Default)]
pub(crate) struct MissingStateRetirements(Vec<ConfirmedNotFound>);

impl MissingStateRetirements {
    pub(crate) fn record(&mut self, evidence: Option<ConfirmedNotFound>) {
        if let Some(evidence) = evidence {
            self.0.retain(|old| old.target.id() != evidence.target.id());
            self.0.push(evidence);
            self.0.sort_by(|left, right| {
                (
                    left.target.id().to_string(),
                    &left.target.id().provider_instance,
                )
                    .cmp(&(
                        right.target.id().to_string(),
                        &right.target.id().provider_instance,
                    ))
            });
        }
    }

    pub(crate) fn get(&self, id: &ResourceId) -> Option<&ConfirmedNotFound> {
        self.0.iter().find(|evidence| evidence.target.id() == id)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = ResolvedResourceId> + '_ {
        self.0.iter().map(|evidence| {
            ResolvedResourceId::try_new(evidence.target.id().clone())
                .expect("persisted read target has a resolved identity")
        })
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
                .filter(|evidence| {
                    let target = evidence.target.id();
                    effects.iter().any(
                        |effect| matches!(effect, Effect::Remove { id } if id.as_inner() == target),
                    )
                })
                .cloned()
                .collect(),
        )
    }

    pub(crate) fn apply_to(&self, state: &mut StateFile) -> Result<(), AppError> {
        for evidence in &self.0 {
            retire_confirmed_missing(state, evidence)?;
        }
        Ok(())
    }

    /// Use the command's existing locked writer before provider mutations, so
    /// an immediate failure cannot leave an already completed removal unsaved.
    pub(crate) async fn persist(
        &self,
        state: &mut StateFile,
        writer: &MidRunStateWriter,
    ) -> Result<(), AppError> {
        let mut next = state.clone();
        let mut retired = Vec::new();
        for evidence in &self.0 {
            if retire_confirmed_missing(&mut next, evidence)? {
                retired.push(evidence.target.id());
            }
        }
        if !retired.is_empty() {
            writer.write_state(&mut next).await?;
            *state = next;
            for id in retired {
                println!(
                    "Removed {} from state: resource no longer exists",
                    id.human()
                );
            }
        }
        Ok(())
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
    use carina_provider_mock::{ConfiguredBuiltinMock, MockBehavior, MockScope, ResourceSelector};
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
        let id = ResourceId::with_provider_identity("mock", "test.resource", "r", None);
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

    #[tokio::test]
    async fn missing_read_without_persisted_row_cannot_mint_evidence() {
        let state = state();
        let provider = provider(MockBehavior::default());
        let read =
            read_managed_observation(&provider, &target(&state), None, ManagedReadPolicy::Retry)
                .await
                .unwrap();
        assert!(!read.value.exists);
        assert!(read.not_found.is_none());
    }

    #[tokio::test]
    async fn missing_read_error_preserves_persisted_partial_markers() {
        use carina_core::resource::{PartialReadMarker, PendingReRead};
        for pending in [
            PendingReRead::not_found(),
            PendingReRead::read_failed("denied"),
        ] {
            let mut state = state();
            let marker = PartialReadMarker::new(pending, ["computed".to_owned()].into()).unwrap();
            let mut encoded = serde_json::to_value(&state).unwrap();
            encoded["resources"][0]["current"]["partial_read"] =
                serde_json::to_value(marker).unwrap();
            state = carina_state::load_state_bytes(&serde_json::to_vec(&encoded).unwrap()).unwrap();
            let before = serde_json::to_value(&state).unwrap();
            let provider = provider(MockBehavior {
                read_fail_for: Some(ResourceSelector::Any),
                ..Default::default()
            });
            assert!(
                read_managed_observation(
                    &provider,
                    &target(&state),
                    Some(&state),
                    ManagedReadPolicy::Retry
                )
                .await
                .is_err()
            );
            let missing = MissingStateRetirements::default();
            let mut plan: carina_core::plan::Plan = carina_core::plan::Plan::new();
            let id = ResolvedResourceId::with_provider_identity("mock", "test.resource", "r", None);
            // Persisted not-found/read-failed markers cannot supply a Remove.
            assert!(missing.get(id.as_inner()).is_none());
            plan.add(Effect::Remove { id });
            assert!(missing.for_effects(plan.effects()).is_empty());
            missing.apply_to(&mut state).unwrap();
            assert_eq!(serde_json::to_value(&state).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn missing_retirement_rejects_a_replacement_or_changed_route() {
        let state = state();
        let provider = provider(MockBehavior::default());
        let evidence = read_managed_observation(
            &provider,
            &target(&state),
            Some(&state),
            ManagedReadPolicy::Retry,
        )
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
            read_managed_observation(
                &provider,
                &target(&state),
                Some(&state),
                ManagedReadPolicy::Retry,
            )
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
        )
        .with_missing_retirements(missing);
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
