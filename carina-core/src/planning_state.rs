//! State projections used by core planning. These are state rows, never executable effects.
use crate::effect::deps::{DestroyWaitAlias, KeptDestroyTargets};
use crate::effect::{Effect, EffectGeneration, MoveEdge, MoveProjection};
use crate::plan::{AdmittedPlan, Plan, PlanError};
use crate::provider::AppliedIdentifier;
#[cfg(test)]
use crate::resource::Resource;
use crate::resource::{
    AbsoluteBindingAddress, Current, DeposedKey, ModuleSource, PersistedDirectives,
    ResolvedDependencies, ResolvedResourceId, ResourceId, SnapshotValue, StateDestroyDependencies,
};
use crate::row_protection::DeletableRow;
use crate::schema::SchemaRegistry;
use crate::state_row_configuration::{StateRowAddress, StateRowConfiguration};
use indexmap::IndexSet;
use std::collections::{BTreeMap, HashMap, HashSet};

mod import_objects;
pub(crate) use import_objects::validate_plan_import_objects;

/// Identity of a provider object, independent of its resource address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderObject {
    provider: String,
    resource_type: String,
    provider_instance: Option<String>,
    identifier: AppliedIdentifier,
}

impl ProviderObject {
    fn from_recorded(id: &ResolvedResourceId, identifier: AppliedIdentifier) -> Self {
        Self {
            provider: id.provider.clone(),
            resource_type: id.resource_type.clone(),
            provider_instance: id.provider_instance.clone(),
            identifier,
        }
    }
}

/// Immutable projection of a persisted resource row, including all old generations.
#[derive(Debug, Clone)]
pub struct PlanningStateRow {
    id: ResolvedResourceId,
    identifier: Option<AppliedIdentifier>,
    persisted_identifier: Option<AppliedIdentifier>,
    current_kind: PlanningCurrentKind,
    persisted_current_kind: PlanningCurrentKind,
    binding: Option<AbsoluteBindingAddress>,
    directives: PersistedDirectives,
    dependency_bindings: StateDestroyDependencies,
    deposed: Vec<PlanningDeposedRow>,
}

/// Lifecycle classification copied from the authoritative current state row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanningCurrentKind {
    None,
    Applied,
    MissingIdentifier,
    CreateInFlight,
    CreateOutcomeUnknown,
}

#[derive(Debug, Clone)]
pub struct PlanningDeposedRow {
    key: DeposedKey,
    identifier: String,
    provider_instance: Option<String>,
    dependency_bindings: StateDestroyDependencies,
    attributes: BTreeMap<String, SnapshotValue>,
}

/// Immutable state-row values supplied by the state owner for core planning.
/// The CLI is responsible for authenticating their source. Core derives write
/// targets and persisted ordering from these values, not parallel arguments.
#[derive(Debug, Clone, Default)]
pub struct PlanningStateRows(Vec<PlanningStateRow>);
impl std::ops::Deref for PlanningStateRows {
    type Target = [PlanningStateRow];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl FromIterator<PlanningStateRow> for PlanningStateRows {
    fn from_iter<T: IntoIterator<Item = PlanningStateRow>>(rows: T) -> Self {
        Self(rows.into_iter().collect())
    }
}

impl PlanningStateRows {
    /// Join refresh observations by exact persisted address, including instance.
    /// The matching observation supplies the current identifier; an unmatched row
    /// retains its persisted identifier. Observations never replace row addresses.
    pub fn with_current_observations(self, current: &HashMap<ResourceId, Current>) -> Self {
        self.0
            .into_iter()
            .map(|row| row.with_current_observation(current))
            .collect()
    }
}

impl PlanningStateRow {
    /// The exact persisted address, including its provider instance.
    pub fn resolved_id(&self) -> &ResolvedResourceId {
        &self.id
    }

    pub(crate) fn current_kind(&self) -> PlanningCurrentKind {
        self.current_kind
    }

    pub(crate) fn binding(&self) -> Option<&AbsoluteBindingAddress> {
        self.binding.as_ref()
    }

    pub(crate) fn directives(&self) -> &PersistedDirectives {
        &self.directives
    }

    pub(crate) fn dependency_bindings(&self) -> &StateDestroyDependencies {
        &self.dependency_bindings
    }

    /// Project typed persisted fields. Source authenticity is the state owner's responsibility.
    pub fn from_persisted(
        id: ResolvedResourceId,
        identifier: Option<AppliedIdentifier>,
        current_kind: PlanningCurrentKind,
        binding: Option<AbsoluteBindingAddress>,
        directives: PersistedDirectives,
        dependency_bindings: StateDestroyDependencies,
        deposed: Vec<PlanningDeposedRow>,
    ) -> Self {
        Self {
            id,
            persisted_identifier: identifier.clone(),
            identifier,
            current_kind,
            persisted_current_kind: current_kind,
            binding,
            directives,
            dependency_bindings,
            deposed,
        }
    }

    fn with_current_observation(mut self, current: &HashMap<ResourceId, Current>) -> Self {
        let identifier = match current.get(self.id.as_inner()) {
            Some(Current::Present(present)) => Some(present.identifier().clone()),
            Some(Current::Absent(_)) => None,
            _ => return self,
        };
        self.current_kind = if identifier.is_some() {
            PlanningCurrentKind::Applied
        } else {
            PlanningCurrentKind::None
        };
        self.identifier = identifier;
        self
    }
}

impl PlanningDeposedRow {
    pub fn from_persisted(
        key: DeposedKey,
        identifier: String,
        provider_instance: Option<String>,
        dependency_bindings: StateDestroyDependencies,
        attributes: BTreeMap<String, SnapshotValue>,
    ) -> Self {
        Self {
            key,
            identifier,
            provider_instance,
            dependency_bindings,
            attributes,
        }
    }
}

/// Destroy intent sealed by core from current state, persisted generations and its graph.
/// It has no raw-plan constructor, deserializer or mutable effect access.
pub struct DestroyPlan<S = ModuleSource> {
    pub(crate) admitted: AdmittedPlan<S>,
    pub(crate) aliases: Vec<DestroyWaitAlias>,
    pub(crate) kept_targets: KeptDestroyTargets,
}

/// Permitted persisted rows in destroy selection order.
///
/// ```compile_fail,E0277
/// use carina_core::{planning_state::DestroyTargets, resource::ResolvedResourceId};
/// fn select(declared: ResolvedResourceId) -> DestroyTargets {
///     [declared].into_iter().collect()
/// }
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::{planning_state::DestroyTargets, state_row_configuration::StateRowAddress};
/// fn bypass_judgement(row: StateRowAddress) -> DestroyTargets {
///     [row].into_iter().collect()
/// }
/// ```
pub struct DestroyTargets(IndexSet<DeletableRow>);

impl FromIterator<DeletableRow> for DestroyTargets {
    fn from_iter<T: IntoIterator<Item = DeletableRow>>(targets: T) -> Self {
        Self(targets.into_iter().collect())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DestroyPlanError {
    #[error(transparent)]
    Graph(#[from] crate::resolved_graph::ExpandedGraphResolutionError),
    #[error(transparent)]
    Admission(#[from] crate::plan::PlanAdmissionError),
    #[error("invalid destroy state")]
    State(Vec<PlanError>),
    #[error("refreshed identifier for {id} does not match its authoritative state row")]
    IdentifierMismatch { id: Box<ResolvedResourceId> },
}

impl DestroyPlan {
    /// Select exact persisted rows using configuration facts in the same address space.
    /// Refreshed identifiers must agree with the authoritative row projection.
    pub fn from_state(
        targets: DestroyTargets,
        current: &HashMap<ResourceId, Current>,
        rows: &PlanningStateRows,
        configuration: &StateRowConfiguration,
        schemas: &SchemaRegistry,
    ) -> Result<Self, DestroyPlanError> {
        for target in &targets.0 {
            let Some(row) = rows.iter().find(|row| target.matches_row(row)) else {
                continue;
            };
            if let Some(Current::Present(present)) = current.get(target.as_resolved().as_inner())
                && row.identifier.as_ref() != Some(present.identifier())
            {
                return Err(DestroyPlanError::IdentifierMismatch {
                    id: Box::new(row.id.clone()),
                });
            }
        }
        let destroyed_ids = targets
            .0
            .iter()
            .map(|permit| StateRowAddress::from_resolved(permit.as_resolved().clone()))
            .collect::<HashSet<_>>();
        let kept_targets = configuration.kept_targets(&destroyed_ids, rows);
        let plan = destroy_delete_effects(&targets, current, rows, configuration);
        if plan.has_errors() {
            return Err(DestroyPlanError::State(plan.errors().to_vec()));
        }
        let aliases = configuration.wait_aliases(plan.effects());
        Ok(Self {
            admitted: plan.admit_with_kept(
                schemas,
                &crate::live_readers::UsedObjects::default(),
                crate::delete_cycle::AdmissionPolicy::Destroy {
                    aliases: &aliases,
                    kept_targets: &kept_targets,
                },
            )?,
            aliases,
            kept_targets,
        })
    }
}

impl<S> DestroyPlan<S> {
    pub fn plan(&self) -> &AdmittedPlan<S> {
        &self.admitted
    }

    /// Seal a reordered display plan using this destroy's graph inputs and policy.
    pub fn admit_display_plan(
        &self,
        plan: Plan<S>,
        schemas: &SchemaRegistry,
    ) -> Result<AdmittedPlan<S>, crate::plan::PlanAdmissionError>
    where
        S: Clone,
    {
        plan.admit_with_kept(
            schemas,
            &crate::live_readers::UsedObjects::default(),
            crate::delete_cycle::AdmissionPolicy::Destroy {
                aliases: &self.aliases,
                kept_targets: &self.kept_targets,
            },
        )
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub fn build_destroy_delete_effects(
    targets: &DestroyTargets,
    managed_current: &HashMap<ResourceId, Current>,
    rows: &PlanningStateRows,
    configuration: &StateRowConfiguration,
) -> (Vec<Effect>, Vec<PlanError>) {
    let plan = destroy_delete_effects(targets, managed_current, rows, configuration);
    (plan.effects().to_vec(), plan.errors().to_vec())
}

fn destroy_delete_effects(
    targets: &DestroyTargets,
    managed_current: &HashMap<ResourceId, Current>,
    rows: &PlanningStateRows,
    configuration: &StateRowConfiguration,
) -> Plan {
    let mut plan = Plan::new();
    let mut errors = Vec::new();
    for target in &targets.0 {
        let id = target.as_resolved().as_inner();
        let Some(row) = rows.iter().find(|row| target.matches_row(row)) else {
            errors.push(PlanError::new(
                id.clone(),
                crate::plan::PlanErrorKind::MissingProviderIdentifier,
            ));
            continue;
        };
        let identifier = match managed_current.get(id) {
            Some(Current::Present(_)) => match &row.identifier {
                Some(identifier) => identifier.clone(),
                None => {
                    errors.push(PlanError::new(
                        id.clone(),
                        crate::plan::PlanErrorKind::MissingProviderIdentifier,
                    ));
                    continue;
                }
            },
            Some(Current::Absent(_state)) => {
                errors.push(PlanError::new(
                    id.clone(),
                    crate::plan::PlanErrorKind::MissingProviderIdentifier,
                ));
                continue;
            }
            Some(Current::MissingIdentifier(_state)) => {
                errors.push(PlanError::new(
                    id.clone(),
                    crate::plan::PlanErrorKind::MissingProviderIdentifier,
                ));
                continue;
            }
            Some(Current::CreateInFlight(_pending)) => {
                errors.push(PlanError::new(
                    id.clone(),
                    crate::plan::PlanErrorKind::DestroyCreateInFlight,
                ));
                continue;
            }
            Some(Current::CreateOutcomeUnknown(unknown)) => {
                errors.push(PlanError::create_outcome_unknown(unknown));
                continue;
            }
            None => {
                errors.push(PlanError::new(
                    id.clone(),
                    crate::plan::PlanErrorKind::MissingProviderIdentifier,
                ));
                continue;
            }
        };
        plan.add(configuration.delete_effect(target, row, identifier));
    }
    for error in errors {
        plan.add_error(error);
    }
    add_deposed_rows(&mut plan, rows, &[]);
    plan
}

#[derive(Debug, Default)]
pub struct DeposedPlanWork {
    pub deletes: Vec<crate::effect::DeferredReplaceDelete>,
    pub forgotten: Vec<(ResolvedResourceId, DeposedKey)>,
    pub errors: Vec<PlanError>,
}

impl PlanningStateRow {
    fn current_object(&self) -> Option<ProviderObject> {
        (self.persisted_current_kind == PlanningCurrentKind::Applied)
            .then(|| self.persisted_identifier.clone())
            .flatten()
            .map(|identifier| ProviderObject::from_recorded(&self.id, identifier))
    }
}

pub fn classify_deposed_generations(
    rows: &PlanningStateRows,
    moved_pairs: &[MoveEdge],
) -> DeposedPlanWork {
    let current_objects: HashSet<_> = rows
        .iter()
        .filter_map(PlanningStateRow::current_object)
        .collect();
    let projection = MoveProjection::from(moved_pairs);
    let mut work = DeposedPlanWork::default();
    for row in rows.iter() {
        let row_id = row.id.clone();
        let blocked_by_current_resume = if row.current_kind == PlanningCurrentKind::CreateInFlight {
            std::iter::once(projection.project(&row_id)).collect()
        } else {
            ResolvedDependencies::default()
        };
        for deposed in &row.deposed {
            let id = ResolvedResourceId::with_provider_identity(
                row.id.provider.clone(),
                row.id.resource_type.clone(),
                row.id.identity().clone(),
                deposed.provider_instance.clone(),
            );
            match PlanError::require_deposed_provider_identifier(
                id.as_inner(),
                &deposed.key,
                deposed.identifier.as_str(),
                row.persisted_identifier
                    .as_ref()
                    .map(AppliedIdentifier::as_str),
            ) {
                Ok(identifier)
                    if current_objects
                        .contains(&ProviderObject::from_recorded(&id, identifier.clone())) =>
                {
                    work.forgotten.push((id, deposed.key.clone()));
                }
                Ok(identifier) => work.deletes.push(crate::effect::DeferredReplaceDelete {
                    id,
                    identifier,
                    generation: EffectGeneration::Deposed(deposed.key.clone()),
                    directives: Default::default(),
                    binding: row.binding.clone(),
                    dependencies: deposed.dependency_bindings.clone().into(),
                    explicit_dependencies: ResolvedDependencies::default(),
                    blocked_by_updates: blocked_by_current_resume.clone(),
                    previous_attributes: deposed.attributes.clone(),
                }),
                Err(error) => work.errors.push(*error),
            }
        }
    }
    work
}

fn add_deposed_rows(plan: &mut Plan, rows: &PlanningStateRows, moved: &[MoveEdge]) {
    let DeposedPlanWork {
        deletes,
        forgotten,
        errors,
    } = classify_deposed_generations(rows, moved);
    for effect in deletes {
        plan.add_delete(effect);
    }
    for (id, key) in forgotten {
        plan.abandon_deposed_generation(id, key);
    }
    for error in errors {
        plan.add_error(error);
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "moved/rename pair from {} collides with a desired resource: applying this plan would both upsert and clean up the same resource id{}",
    .from.human(),
    self.advice()
)]
pub struct MoveSourceCollision {
    from: Box<ResolvedResourceId>,
    can_apply_without_new_definition: bool,
}

impl MoveSourceCollision {
    fn advice(&self) -> &'static str {
        if self.can_apply_without_new_definition {
            ". First apply the moved block without a definition of that resource; then remove the moved block, add the definition and apply again."
        } else {
            ""
        }
    }
}

/// Reject effective move sources also claimed by desired rows or deferred children.
pub fn validate_move_source_collisions<'a>(
    moves: impl IntoIterator<Item = crate::effect::MoveAuthority<'a>>,
    mut contains_concrete_row: impl FnMut(&ResolvedResourceId) -> bool,
    mut deferred_can_produce: impl FnMut(&ResolvedResourceId) -> bool,
) -> Result<(), MoveSourceCollision> {
    let moves: Vec<_> = moves.into_iter().collect();
    for movement in &moves {
        let from = ResolvedResourceId::new(movement.from().clone());
        let concrete = contains_concrete_row(&from);
        if concrete || deferred_can_produce(&from) {
            let can_apply_without_new_definition = concrete
                && !moves.iter().any(|other| {
                    crate::replacement::same_state_row(
                        &from,
                        &ResolvedResourceId::new(other.to().clone()),
                    )
                });
            return Err(MoveSourceCollision {
                from: Box::new(from),
                can_apply_without_new_definition,
            });
        }
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum SavedPlanObjectChange {
    #[error(transparent)]
    MoveSourceCollision(#[from] MoveSourceCollision),
    #[error("The saved plan imports into {target} the object of {owner}, which it also deletes")]
    ImportObjectDeleted {
        target: Box<ResourceId>,
        owner: Box<ResolvedResourceId>,
    },
    #[error(
        "The current object recorded for {id} has identifier {}, but the saved plan deletes identifier {}",
        crate::provider_text::quoted_provider_identifier(.recorded_identifier),
        crate::provider_text::quoted_provider_identifier(.planned_identifier),
    )]
    CurrentDeleteChanged {
        id: Box<ResolvedResourceId>,
        planned_identifier: AppliedIdentifier,
        recorded_identifier: AppliedIdentifier,
    },
    #[error(
        "State no longer records identifier {} as the current object of {id}",
        crate::provider_text::quoted_provider_identifier(.identifier),
    )]
    CurrentDeleteUnrecorded {
        id: Box<ResolvedResourceId>,
        identifier: AppliedIdentifier,
    },
    #[error(
        "The deposed generation `{key}` of {id} (identifier {}) is no longer recorded with the planned identifier and provider instance",
        crate::provider_text::quoted_provider_identifier(.identifier),
    )]
    DeposedDeleteChanged {
        id: Box<ResolvedResourceId>,
        key: DeposedKey,
        identifier: AppliedIdentifier,
    },
    #[error(
        "The object of {id} (identifier {}) is now managed by {owner}",
        crate::provider_text::quoted_provider_identifier(.identifier),
    )]
    DeleteOwned {
        id: Box<ResolvedResourceId>,
        identifier: AppliedIdentifier,
        owner: Box<ResolvedResourceId>,
    },
    #[error("The forgotten deposed generation `{key}` of {id} is no longer recorded as planned")]
    ForgottenGenerationChanged {
        id: Box<ResolvedResourceId>,
        key: DeposedKey,
    },
    #[error(
        "The deposed generation `{key}` of {id} (identifier {}) no longer has a current owner; forgetting it would lose the last record of the object",
        crate::provider_text::quoted_provider_identifier(.identifier),
    )]
    ForgottenOwnerGone {
        id: Box<ResolvedResourceId>,
        key: DeposedKey,
        identifier: AppliedIdentifier,
    },
}

/// Check saved delete and forget decisions against the original locked rows.
pub fn validate_saved_plan_objects(
    plan: &crate::plan::UnresolvedSavedPlan,
    rows: &PlanningStateRows,
) -> Result<(), SavedPlanObjectChange> {
    use crate::effect::UnresolvedSavedEffect;

    validate_move_source_collisions(
        plan.effects()
            .iter()
            .flat_map(|effect| effect.move_authorities())
            .filter(|movement| {
                let from = ResolvedResourceId::new(movement.from().clone());
                rows.iter()
                    .any(|row| crate::replacement::same_state_row(&row.id, &from))
            }),
        |id| {
            plan.effects().iter().any(|effect| match effect {
                UnresolvedSavedEffect::Create(resource)
                | UnresolvedSavedEffect::ResumeCreate { resource, .. }
                | UnresolvedSavedEffect::Update { to: resource, .. } => {
                    crate::replacement::same_state_row(
                        &ResolvedResourceId::new(resource.id().clone()),
                        id,
                    )
                }
                UnresolvedSavedEffect::Import { id: target, .. } => {
                    crate::replacement::same_state_row(target, id)
                }
                UnresolvedSavedEffect::Read { .. }
                | UnresolvedSavedEffect::Delete { .. }
                | UnresolvedSavedEffect::Remove { .. }
                | UnresolvedSavedEffect::Move(_)
                | UnresolvedSavedEffect::ReleaseListKeys { .. }
                | UnresolvedSavedEffect::Wait { .. }
                | UnresolvedSavedEffect::DeferredCreate(_)
                | UnresolvedSavedEffect::DeferredReplace(_) => false,
            })
        },
        |id| {
            plan.effects().iter().any(|effect| match effect {
                UnresolvedSavedEffect::DeferredCreate(payload) => {
                    payload.template().contains_managed_member(id)
                }
                UnresolvedSavedEffect::DeferredReplace(payload) => {
                    payload.template().contains_managed_member(id)
                }
                UnresolvedSavedEffect::Read { .. }
                | UnresolvedSavedEffect::Create(_)
                | UnresolvedSavedEffect::ResumeCreate { .. }
                | UnresolvedSavedEffect::Update { .. }
                | UnresolvedSavedEffect::Delete { .. }
                | UnresolvedSavedEffect::Import { .. }
                | UnresolvedSavedEffect::Remove { .. }
                | UnresolvedSavedEffect::Move(_)
                | UnresolvedSavedEffect::ReleaseListKeys { .. }
                | UnresolvedSavedEffect::Wait { .. } => false,
            })
        },
    )?;
    if let Some(error) = import_objects::saved_import_delete_errors(plan)
        .into_iter()
        .next()
    {
        let crate::plan::PlanErrorKind::ImportObjectDeleted { owner, .. } = error.kind else {
            unreachable!("the object comparison emits only import/delete conflicts")
        };
        return Err(SavedPlanObjectChange::ImportObjectDeleted {
            target: Box::new(error.resource_id),
            owner,
        });
    }

    let owners: Vec<_> = rows
        .iter()
        .filter_map(|row| row.current_object().map(|object| (row, object)))
        .collect();
    let recorded_generation = |id: &ResolvedResourceId, key: &DeposedKey| {
        rows.iter()
            .filter(|row| crate::replacement::same_state_row(&row.id, id))
            .flat_map(|row| &row.deposed)
            .find(|old| &old.key == key)
    };
    for delete in import_objects::plan_deletes(
        plan.effects()
            .iter()
            .map(import_objects::ObjectEffect::Saved),
    ) {
        let object = ProviderObject::from_recorded(delete.id, delete.identifier.clone());
        let move_source = plan
            .effects()
            .iter()
            .flat_map(|effect| effect.move_authorities())
            .find(|authority| authority.to() == delete.id.as_inner())
            .map(|authority| ResolvedResourceId::new(authority.from().clone()));
        let mut own_currents = owners.iter().filter(|(row, _)| {
            crate::replacement::same_state_row(&row.id, delete.id)
                || move_source
                    .as_ref()
                    .is_some_and(|source| crate::replacement::same_state_row(&row.id, source))
        });
        // If a live apply populated both the source and destination of a move,
        // neither row may hide a different current object in the other one.
        let recorded_current = own_currents
            .clone()
            .find(|(_, current)| current != &object)
            .or_else(|| own_currents.next());
        let owner = owners.iter().find(|(_, current)| current == &object);
        match (delete.generation, recorded_current, owner) {
            (EffectGeneration::Current, Some((row, current)), _) if current != &object => {
                Err(SavedPlanObjectChange::CurrentDeleteChanged {
                    id: Box::new(row.id.clone()),
                    planned_identifier: delete.identifier.clone(),
                    recorded_identifier: current.identifier.clone(),
                })
            }
            (EffectGeneration::Current, Some(_), _) => Ok(()),
            (EffectGeneration::Deposed(key), _, _)
                if !recorded_generation(delete.id, key).is_some_and(|old| {
                    old.identifier == delete.identifier.as_str()
                        && old.provider_instance == delete.id.provider_instance
                }) =>
            {
                Err(SavedPlanObjectChange::DeposedDeleteChanged {
                    id: Box::new(delete.id.clone()),
                    key: key.clone(),
                    identifier: delete.identifier.clone(),
                })
            }
            (_, _, Some((owner, _))) => Err(SavedPlanObjectChange::DeleteOwned {
                id: Box::new(delete.id.clone()),
                identifier: delete.identifier.clone(),
                owner: Box::new(owner.id.clone()),
            }),
            (EffectGeneration::Current, None, None) => {
                Err(SavedPlanObjectChange::CurrentDeleteUnrecorded {
                    id: Box::new(delete.id.clone()),
                    identifier: delete.identifier.clone(),
                })
            }
            (EffectGeneration::Deposed(_), _, None) => Ok(()),
        }?;
    }
    for (id, key) in plan.abandoned_deposed_generations() {
        let old = recorded_generation(id, key).ok_or_else(|| {
            SavedPlanObjectChange::ForgottenGenerationChanged {
                id: Box::new(id.clone()),
                key: key.clone(),
            }
        })?;
        if old.provider_instance != id.provider_instance {
            return Err(SavedPlanObjectChange::ForgottenGenerationChanged {
                id: Box::new(id.clone()),
                key: key.clone(),
            });
        }
        if let Ok(identifier) = AppliedIdentifier::new(old.identifier.as_str()) {
            let object = ProviderObject::from_recorded(id, identifier.clone());
            if !owners.iter().any(|(_, current)| current == &object)
                && !plan.effects().iter().any(|effect| {
                    matches!(effect, crate::effect::UnresolvedSavedEffect::Remove { id: removed }
                        if crate::replacement::same_state_row(removed, id))
                })
            {
                return Err(SavedPlanObjectChange::ForgottenOwnerGone {
                    id: Box::new(id.clone()),
                    key: key.clone(),
                    identifier,
                });
            }
        }
    }
    Ok(())
}

mod sealed {
    pub trait StatePlanEdits {}
    #[cfg(any(test, feature = "test-utils"))]
    impl StatePlanEdits for crate::plan::Plan {}
    impl StatePlanEdits for super::PlanFinalization<'_> {}
}

/// An ancillary operation that cannot dispatch a provider write.
pub struct StateOnlyEffect(Effect);
impl StateOnlyEffect {
    pub fn try_new(effect: Effect) -> Option<Self> {
        matches!(
            effect,
            Effect::Import { .. } | Effect::Remove { .. } | Effect::Move(_)
        )
        .then_some(Self(effect))
    }
}

/// State-only ancillary edits. Implementations cannot append a caller's write effect.
pub trait StatePlanEdits: sealed::StatePlanEdits {
    fn add_state_effect(&mut self, effect: StateOnlyEffect);
    fn add_error(&mut self, error: PlanError);
    fn retain(&mut self, keep: impl FnMut(&Effect) -> bool);
    fn retain_errors(&mut self, keep: impl FnMut(&PlanError) -> bool);
    fn suppress_current_deletes(&mut self, ids: &HashSet<ResourceId>);
    fn abandon_deposed_generation(&mut self, id: ResolvedResourceId, key: DeposedKey);
    fn add_deposed_rows(&mut self, rows: &PlanningStateRows, moved: &[MoveEdge]);
}

/// A finalization callback borrows this view; it cannot replace or mutate write targets.
pub struct PlanFinalization<'a> {
    pub(crate) plan: &'a mut Plan,
}
impl std::ops::Deref for PlanFinalization<'_> {
    type Target = Plan;
    fn deref(&self) -> &Plan {
        self.plan
    }
}
impl PlanFinalization<'_> {
    pub fn block_deletes_on_prior_consumer_updates(
        &mut self,
        prior: &HashMap<ResourceId, PersistedDirectives>,
        waits: &[crate::wait::ResolvedWaitBinding],
        projection: &MoveProjection,
    ) {
        crate::differ::block_deletes_on_prior_consumer_updates(self.plan, prior, waits, projection);
    }
}

impl StatePlanEdits for PlanFinalization<'_> {
    fn add_state_effect(&mut self, effect: StateOnlyEffect) {
        self.plan.add(effect.0);
    }
    fn add_error(&mut self, error: PlanError) {
        self.plan.add_error(error);
    }
    fn retain(&mut self, keep: impl FnMut(&Effect) -> bool) {
        self.plan.retain(keep);
    }
    fn retain_errors(&mut self, keep: impl FnMut(&PlanError) -> bool) {
        self.plan.retain_errors(keep);
    }
    fn suppress_current_deletes(&mut self, ids: &HashSet<ResourceId>) {
        self.plan.suppress_current_deletes(ids);
    }
    fn abandon_deposed_generation(&mut self, id: ResolvedResourceId, key: DeposedKey) {
        self.plan.abandon_deposed_generation(id, key);
    }
    fn add_deposed_rows(&mut self, rows: &PlanningStateRows, moved: &[MoveEdge]) {
        add_deposed_rows(self.plan, rows, moved);
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl StatePlanEdits for Plan {
    fn add_state_effect(&mut self, effect: StateOnlyEffect) {
        self.add(effect.0);
    }
    fn add_error(&mut self, error: PlanError) {
        self.add_error(error);
    }
    fn retain(&mut self, keep: impl FnMut(&Effect) -> bool) {
        self.retain(keep);
    }
    fn retain_errors(&mut self, keep: impl FnMut(&PlanError) -> bool) {
        self.retain_errors(keep);
    }
    fn suppress_current_deletes(&mut self, ids: &HashSet<ResourceId>) {
        self.suppress_current_deletes(ids);
    }
    fn abandon_deposed_generation(&mut self, id: ResolvedResourceId, key: DeposedKey) {
        self.abandon_deposed_generation(id, key);
    }
    fn add_deposed_rows(&mut self, rows: &PlanningStateRows, moved: &[MoveEdge]) {
        add_deposed_rows(self, rows, moved);
    }
}

#[cfg(test)]
#[path = "planning_state/object_tests.rs"]
mod object_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::row_protection::DeclaredProtections;
    use std::collections::BTreeSet;

    fn applied_rows(resource: &Resource) -> PlanningStateRows {
        PlanningStateRows(vec![PlanningStateRow {
            id: ResolvedResourceId::try_new(resource.id.clone()).unwrap(),
            identifier: Some(AppliedIdentifier::new("persisted-id").unwrap()),
            persisted_identifier: Some(AppliedIdentifier::new("persisted-id").unwrap()),
            current_kind: PlanningCurrentKind::Applied,
            persisted_current_kind: PlanningCurrentKind::Applied,
            binding: resource.binding.clone(),
            directives: Default::default(),
            dependency_bindings: Default::default(),
            deposed: Vec::new(),
        }])
    }

    #[test]
    fn repeated_destroy_target_yields_one_delete() {
        let resource = Resource::with_provider("mock", "test.Bucket", "stored", None);
        let id = ResolvedResourceId::try_new(resource.id.clone()).unwrap();
        let rows = applied_rows(&resource);
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedInferredFile {
                resources: vec![resource.clone()],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let state = crate::resource::SnapshotState::existing(resource.id.clone(), HashMap::new())
            .with_identifier("persisted-id");
        let plan = DestroyPlan::from_state(
            [
                DeclaredProtections::force_delete(rows[0].resolved_id()),
                DeclaredProtections::force_delete(rows[0].resolved_id()),
            ]
            .into_iter()
            .collect(),
            &HashMap::from([(resource.id.clone(), Current::from_snapshot(state))]),
            &rows,
            &StateRowConfiguration::resolve(
                &graph,
                &crate::effect::ResolvedMovePairs::from_addressed_moves(
                    crate::effect::AddressedMoves::preserve_addresses(&[]),
                ),
                &crate::identifier::OtherInstanceMatches::empty(),
                &rows.iter().map(StateRowAddress::from_row).collect(),
                &SchemaRegistry::new(),
            )
            .unwrap(),
            &SchemaRegistry::new(),
        )
        .unwrap();
        assert!(
            matches!(plan.plan().effects(), [Effect::Delete { id: target, .. }] if target == &id)
        );
    }

    #[test]
    fn destroy_rejects_current_identifier_different_from_authoritative_row() {
        let resource = Resource::with_provider("mock", "test.Bucket", "stored", None);
        let rows = applied_rows(&resource);
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedInferredFile {
                resources: vec![resource.clone()],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let state = crate::resource::SnapshotState::existing(resource.id.clone(), HashMap::new())
            .with_identifier("other-physical-id");
        let result = DestroyPlan::from_state(
            rows.iter()
                .map(|row| DeclaredProtections::force_delete(row.resolved_id()))
                .collect(),
            &HashMap::from([(resource.id.clone(), Current::from_snapshot(state))]),
            &rows,
            &StateRowConfiguration::resolve(
                &graph,
                &crate::effect::ResolvedMovePairs::from_addressed_moves(
                    crate::effect::AddressedMoves::preserve_addresses(&[]),
                ),
                &crate::identifier::OtherInstanceMatches::empty(),
                &rows.iter().map(StateRowAddress::from_row).collect(),
                &SchemaRegistry::new(),
            )
            .unwrap(),
            &SchemaRegistry::new(),
        );
        assert!(
            result.is_err(),
            "a genuine row must not authorize deleting a parallel current's other identifier"
        );
    }

    #[test]
    fn destroy_uses_graph_dependencies_instead_of_parallel_resource() {
        let mut resource = Resource::with_provider("mock", "test.Bucket", "stored", None);
        resource.binding = Some(crate::resource::absolute_binding_address_for_test("stored"));
        let rows = applied_rows(&resource);
        let mut configuration = crate::parser::ExpandedInferredFile::default();
        configuration.resources.push(resource.clone());
        configuration.resources.push(
            Resource::with_provider("mock", "test.Bucket", "kept", None).with_root_binding("kept"),
        );
        let graph = crate::resolved_graph::resolve_expanded_graph(configuration.into()).unwrap();
        resource.dependencies.depends_on =
            [crate::resource::absolute_binding_address_for_test("kept")]
                .into_iter()
                .collect();
        let state = crate::resource::SnapshotState::existing(resource.id.clone(), HashMap::new())
            .with_identifier("persisted-id");
        let plan = DestroyPlan::from_state(
            rows.iter()
                .map(|row| DeclaredProtections::force_delete(row.resolved_id()))
                .collect(),
            &HashMap::from([(resource.id.clone(), Current::from_snapshot(state))]),
            &rows,
            &StateRowConfiguration::resolve(
                &graph,
                &crate::effect::ResolvedMovePairs::from_addressed_moves(
                    crate::effect::AddressedMoves::preserve_addresses(&[]),
                ),
                &crate::identifier::OtherInstanceMatches::empty(),
                &rows.iter().map(StateRowAddress::from_row).collect(),
                &SchemaRegistry::new(),
            )
            .unwrap(),
            &SchemaRegistry::new(),
        )
        .unwrap();
        let [
            Effect::Delete {
                dependencies,
                explicit_dependencies,
                ..
            },
        ] = plan.plan().effects()
        else {
            panic!("expected one delete");
        };
        assert!(
            dependencies.is_empty(),
            "caller-authored ordering must not enter the core plan"
        );
        assert!(explicit_dependencies.is_empty());
        assert_eq!(
            plan.kept_targets,
            [ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Bucket",
                "kept",
                None,
            )]
            .into_iter()
            .collect(),
            "kept targets must come from the graph"
        );
    }

    #[test]
    fn destroy_requires_persisted_source_row() {
        let schemas = SchemaRegistry::new();
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedInferredFile::default().into(),
        )
        .unwrap();
        let resource = Resource::with_provider("mock", "test.Bucket", "chosen", None);
        let mut state =
            crate::resource::SnapshotState::existing(resource.id.clone(), HashMap::new());
        state.identifier = Some("caller-chosen-id".into());
        let current = HashMap::from([(resource.id.clone(), Current::from_snapshot(state))]);
        let result = DestroyPlan::from_state(
            applied_rows(&resource)
                .iter()
                .map(|row| DeclaredProtections::force_delete(row.resolved_id()))
                .collect(),
            &current,
            &Default::default(),
            &StateRowConfiguration::resolve(
                &graph,
                &crate::effect::ResolvedMovePairs::from_addressed_moves(
                    crate::effect::AddressedMoves::preserve_addresses(&[]),
                ),
                &crate::identifier::OtherInstanceMatches::empty(),
                &BTreeSet::new(),
                &SchemaRegistry::new(),
            )
            .unwrap(),
            &schemas,
        );
        assert!(
            matches!(result, Err(DestroyPlanError::State(_))),
            "refreshed values without an owned state row must not authorize deletion"
        );
    }
}
