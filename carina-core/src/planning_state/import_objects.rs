use super::ProviderObject;
use crate::effect::{Effect, EffectGeneration, UnresolvedSavedEffect};
use crate::plan::{ImportDeleteReason, Plan, PlanError, PlanErrorKind, UnresolvedSavedPlan};
use crate::provider::AppliedIdentifier;
use crate::resource::{ResolvedResourceId, SecretDiagnosticError, Value};
use std::collections::HashMap;

pub(super) enum ObjectEffect<'a> {
    Live(&'a Effect),
    Saved(&'a UnresolvedSavedEffect),
}

pub(super) struct PlannedDelete<'a> {
    pub id: &'a ResolvedResourceId,
    pub identifier: &'a AppliedIdentifier,
    pub generation: &'a EffectGeneration,
    reason: ImportDeleteReason,
}

/// Every provider delete, including delete halves absorbed by deferred replacements.
/// Both effect enums are exhaustive here so adding a delete carrier requires review.
pub(super) fn plan_deletes<'a>(
    effects: impl IntoIterator<Item = ObjectEffect<'a>>,
) -> impl Iterator<Item = PlannedDelete<'a>> {
    let mut creates = Vec::new();
    let deletes: Vec<_> = effects
        .into_iter()
        .flat_map(|effect| {
            use ObjectEffect::{Live, Saved};
            let (single, absorbed): (_, &[crate::effect::DeferredReplaceDelete]) = match effect {
                Live(Effect::Delete {
                    id,
                    identifier,
                    generation,
                    ..
                })
                | Saved(UnresolvedSavedEffect::Delete {
                    id,
                    identifier,
                    generation,
                    ..
                }) => (Some((id, identifier, generation, false)), &[]),
                Live(Effect::DeferredReplace(payload)) => (None, &payload.deletes),
                Saved(UnresolvedSavedEffect::DeferredReplace(payload)) => (None, payload.deletes()),
                Live(Effect::Create(resource) | Effect::ResumeCreate { resource, .. }) => {
                    creates.push(resource.resolved_id());
                    (None, &[])
                }
                Saved(
                    UnresolvedSavedEffect::Create(resource)
                    | UnresolvedSavedEffect::ResumeCreate { resource, .. },
                ) => {
                    creates.push(ResolvedResourceId::new(resource.id().clone()));
                    (None, &[])
                }
                Live(
                    Effect::Read { .. }
                    | Effect::Update { .. }
                    | Effect::Import { .. }
                    | Effect::Remove { .. }
                    | Effect::Move(_)
                    | Effect::ReleaseListKeys { .. }
                    | Effect::Wait { .. }
                    | Effect::DeferredCreate(_),
                )
                | Saved(
                    UnresolvedSavedEffect::Read { .. }
                    | UnresolvedSavedEffect::Update { .. }
                    | UnresolvedSavedEffect::Import { .. }
                    | UnresolvedSavedEffect::Remove { .. }
                    | UnresolvedSavedEffect::Move(_)
                    | UnresolvedSavedEffect::ReleaseListKeys { .. }
                    | UnresolvedSavedEffect::Wait { .. }
                    | UnresolvedSavedEffect::DeferredCreate(_),
                ) => (None, &[]),
            };
            single.into_iter().chain(
                absorbed
                    .iter()
                    .map(|delete| (&delete.id, &delete.identifier, &delete.generation, true)),
            )
        })
        .collect();
    deletes
        .into_iter()
        .map(move |(id, identifier, generation, absorbed)| {
            let reason = match generation {
                EffectGeneration::Deposed(_) => ImportDeleteReason::OldGeneration,
                EffectGeneration::Current
                    if absorbed
                        || creates
                            .iter()
                            .any(|create| crate::replacement::same_state_row(create, id)) =>
                {
                    ImportDeleteReason::Replaced
                }
                EffectGeneration::Current => ImportDeleteReason::NoLongerInConfiguration,
            };
            PlannedDelete {
                id,
                identifier,
                generation,
                reason,
            }
        })
}

/// Compare provider objects, never addresses. Only imports that survived state-block
/// no-op handling enter this check; unresolved identifiers retain their existing policy.
fn import_delete_errors<'a>(
    imports: impl IntoIterator<Item = (&'a ResolvedResourceId, Value)>,
    deletes: impl IntoIterator<Item = PlannedDelete<'a>>,
) -> Vec<PlanError> {
    let mut objects = HashMap::new();
    for delete in deletes {
        objects
            .entry(ProviderObject::from_recorded(
                delete.id,
                delete.identifier.clone(),
            ))
            .or_insert(delete);
    }
    imports
        .into_iter()
        .filter_map(|(target, value)| {
            let known = value
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .ok()?
                .into_classification()
                .into_known()
                .ok()?;
            let known = crate::effect::resolve_import_identifier(&known).ok()?;
            let identifier = crate::effect::applied_import_identifier(&known).ok()?;
            let delete = objects.get(&ProviderObject::from_recorded(target, identifier.clone()))?;
            let identifier = if crate::value::contains_secret(&value)
                || value.contains_diagnostic_sensitive_string()
            {
                SecretDiagnosticError::InsideSecret
            } else {
                SecretDiagnosticError::Public(identifier)
            };
            Some(PlanError::new(
                target.as_inner().clone(),
                PlanErrorKind::ImportObjectDeleted {
                    identifier,
                    owner: Box::new(delete.id.clone()),
                    reason: delete.reason,
                },
            ))
        })
        .collect()
}

pub(crate) fn validate_plan_import_objects(plan: &mut Plan) {
    let errors = import_delete_errors(
        plan.import_identifiers()
            .map(|(id, value)| (id, value.clone())),
        plan_deletes(plan.effects().iter().map(ObjectEffect::Live)),
    );
    for error in errors {
        plan.add_error(error);
    }
}

pub(super) fn saved_import_delete_errors(plan: &UnresolvedSavedPlan) -> Vec<PlanError> {
    import_delete_errors(
        plan.import_identifiers()
            .filter_map(|(id, value)| value.to_value_at("import.id").ok().map(|value| (id, value))),
        plan_deletes(plan.effects().iter().map(ObjectEffect::Saved)),
    )
}
