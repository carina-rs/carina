//! Match data-source dependencies against actual replacements in a finished plan.

use std::collections::{HashMap, HashSet};

use carina_core::effect::Effect;
use carina_core::executor::unresolved_data_source_inputs;
use carina_core::plan::Plan;
use carina_core::resource::{AbsoluteBindingAddress, DataSource, Resource, ResourceId};

use super::*;

#[derive(Debug, Default)]
pub(super) struct ReplacedByPlan(HashSet<ResourceId>);

impl ReplacedByPlan {
    /// The differ is the only authority for replacement, including cascades.
    /// Only create/current-generation delete pairs and current-generation
    /// `DeferredReplace` deletes are replacements. Pure creates use the
    /// existence classifier.
    pub(super) fn from_plan(plan: &Plan) -> Self {
        let mut replaced = Self::default();
        let mut creates = HashSet::new();
        let mut deletes = HashSet::new();
        for effect in plan.effects() {
            // Exhaustive so every new effect requires an explicit decision.
            match effect {
                Effect::Read { .. }
                | Effect::Wait { .. }
                | Effect::ReleaseListKeys { .. }
                | Effect::Update { .. }
                | Effect::DeferredCreate(_)
                | Effect::Move { .. }
                | Effect::Import { .. }
                | Effect::Remove { .. }
                | Effect::ResumeCreate { .. } => {}
                Effect::Create(resource) => {
                    creates.insert(resource.id.clone());
                }
                Effect::Delete { id, generation, .. } => {
                    if generation.is_current() {
                        deletes.insert(id.as_inner().clone());
                    }
                }
                Effect::DeferredReplace(payload) => {
                    replaced.0.extend(
                        payload
                            .deletes
                            .iter()
                            .filter(|old| old.generation.is_current())
                            .map(|old| old.id.as_inner().clone()),
                    );
                }
            }
        }
        replaced.0.extend(creates.intersection(&deletes).cloned());
        replaced
    }

    /// Resolve both surviving input references (including bare bindings) and
    /// folded inputs' recorded value bindings using the per-pass post-expansion
    /// managed binding index. Every attribute of a replaced resource counts.
    pub(super) fn inputs_depend_on_replaced_resource<S>(
        &self,
        resource: &DataSource<S>,
        managed_by_binding: &HashMap<&AbsoluteBindingAddress, &Resource>,
    ) -> bool {
        unresolved_data_source_inputs(resource).iter().any(|input| {
            input.any_binding_matches(|binding| {
                binding
                    .lookup_borrowed(managed_by_binding)
                    .is_some_and(|target| self.0.contains(&target.id))
            })
        }) || resource.dependencies.value_bindings.iter().any(|binding| {
            managed_by_binding
                .get(binding)
                .is_some_and(|target| self.0.contains(&target.id))
        })
    }
}

/// The final-plan entry accepts only this input. Its fields are private here:
/// plan/live apply can mint it only in `plan_with_replacement_reads`, after
/// phase 2, expansion and child settlement. Refresh has a mode-specific bridge;
/// the provider-less fixture bridge is compiled only for tests.
pub(super) struct PostExpansionPlanInput<'a, E, S> {
    context: &'a WiringContext,
    expansion: PostExpansionPlanView<E, S>,
    environment: PostExpansionPlanEnvironment<'a>,
    warnings: Option<&'a mut CandidateWarnings>,
}

impl<'a, E, S> PostExpansionPlanInput<'a, E, S> {
    pub(super) fn into_parts(
        self,
    ) -> (
        &'a WiringContext,
        PostExpansionPlanView<E, S>,
        PostExpansionPlanEnvironment<'a>,
        Option<&'a mut CandidateWarnings>,
    ) {
        (
            self.context,
            self.expansion,
            self.environment,
            self.warnings,
        )
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(super) fn for_fixture(
        context: &'a WiringContext,
        expansion: PostExpansionPlanView<E, S>,
        environment: PostExpansionPlanEnvironment<'a>,
    ) -> Self {
        Self {
            context,
            expansion,
            environment,
            warnings: None,
        }
    }
}

// This bridge cannot mint a plan/apply input: its result is consumed by the
// refresh-only preparation below rather than exposed as a generic constructor.
pub(super) async fn prepare_refresh_desired<E>(
    context: &WiringContext,
    expansion: PostExpansionPlanView<E, PlanChildrenSettled>,
    environment: PostExpansionPlanEnvironment<'_>,
) -> Result<PostExpansionOutcome<RefreshDesiredMode, PostExpansionConfiguration<E>>, AppError> {
    release_witness::prepare_post_expansion_inputs::<RefreshDesiredMode, E>(
        PostExpansionPlanInput {
            context,
            expansion,
            environment,
            warnings: None,
        },
        RowRequest::None,
    )
    .await
}

#[derive(Default)]
pub(crate) struct CandidateWarnings {
    pub(super) expansion: Vec<carina_core::parser::ParseWarning>,
    pub(super) provider: Vec<carina_core::parser::ParseWarning>,
    pub(super) legacy: Vec<u8>,
}

impl CandidateWarnings {
    fn publish(
        &mut self,
        policy: DeferredForWarningPolicy,
        refresh_phase: Option<&RefreshPhase<'_>>,
    ) {
        if policy != DeferredForWarningPolicy::Print {
            return;
        }
        let warnings = std::mem::take(self);
        let mut parsed = carina_core::parser::ExpandedParsedFile::default();
        parsed.warnings = warnings.expansion;
        let printed = parsed.print_warnings();
        if (printed || !warnings.provider.is_empty() || !warnings.legacy.is_empty())
            && let Some(refresh_phase) = refresh_phase
        {
            refresh_phase.note_external_line();
        }
        for warning in warnings.provider {
            crate::commands::validate::print_provider_type_warning(&warning);
        }
        use std::io::Write;
        let _ = std::io::stderr().lock().write_all(&warnings.legacy);
    }
}

pub(super) struct ReplacementReadPlan<M: PostExpansionMode, E> {
    pub(super) outcome: PostExpansionOutcome<M, PostExpansionConfiguration<E>>,
    #[cfg(test)]
    pub(super) passes: usize,
}

/// Desired resources take precedence over orphans that share their binding.
fn managed_binding_index<'a>(
    desired_resources: &'a [Resource],
    orphan_resources: &'a [Resource],
) -> HashMap<&'a AbsoluteBindingAddress, &'a Resource> {
    orphan_resources
        .iter()
        .chain(desired_resources.iter())
        .filter_map(|resource| resource.binding.as_ref().map(|binding| (binding, resource)))
        .collect()
}

fn publish_retry_notices(
    retry_notices: &std::sync::Mutex<Vec<(ResourceId, Duration)>>,
    pinned: &HashMap<ResourceId, Vec<UnresolvedDataSourceInput>>,
) {
    for (id, delay) in retry_notices
        .lock()
        .expect("phase-2 retry notice lock")
        .drain(..)
    {
        if !pinned.contains_key(&id) {
            eprintln!(
                "  Transient error reading {id}, retrying in {}s...",
                delay.as_secs()
            );
        }
    }
}

/// Ascending loop over *actual* differ output. Successful provisional reads
/// are reused, and deferred ids are pinned: no later pass performs phase-2 I/O.
/// Each expansion starts from the original canonical pair. Only child current
/// observations are cached, so discarded children never enter a later plan.
pub(super) async fn plan_with_replacement_reads<M, E, S, F, Fut>(
    context: &WiringContext,
    canonical: CanonicalResourcePair<E>,
    reconciled: ReconciledDeferredForExpansion,
    reads: AddressedDataSourceReadInputs<'_, '_>,
    mut environment: PostExpansionPlanEnvironment<'_>,
    row_request: RowRequest,
    settle_children: F,
) -> Result<ReplacementReadPlan<M, E>, AppError>
where
    M: PostExpansionMode,
    E: Clone,
    S: ChildrenSettledFor<M>,
    F: Fn(PostExpansionPlanView<E, ChildrenPending>) -> Fut,
    Fut: std::future::Future<Output = Result<PostExpansionPlanView<E, S>, AppError>>,
{
    let orphan_resources = data_source_orphan_resources(&reconciled.0);
    let managed_by_binding =
        managed_binding_index(&reconciled.0.sorted_resources, &orphan_resources);
    let current = ManagedCurrentView::with_orphans(
        &reconciled.0.state.managed_current,
        &reconciled.0.state.orphans,
    );
    let mut hold_errors_for = reads
        .data_sources
        .iter()
        .filter(|source| {
            get_data_source_dependencies(source).iter().any(|binding| {
                managed_by_binding
                    .get(binding)
                    .is_some_and(|target| !managed_resource_is_missing_from_state(target, current))
            })
        })
        .map(|source| (source.id.clone(), unresolved_data_source_inputs(source)))
        .collect::<HashMap<_, _>>();
    // Queries downstream of an eligible read can also be discarded when that
    // read defers. Hold their errors and retry notices under the same closure.
    propagate_deferred_data_source_chains(reads.data_sources, &mut hold_errors_for);
    let hold_errors_for = hold_errors_for.into_keys().collect::<HashSet<_>>();
    let refresh_phase = reads.refresh_phase;
    let retry_notices = std::sync::Mutex::new(Vec::new());
    let phase2 = read_addressed_data_sources_phase2(
        &reconciled.0,
        reads,
        Phase2ReadErrors::HoldForExistingManaged {
            eligible: &hold_errors_for,
            retry_notices: &retry_notices,
        },
    )
    .await?;
    environment.preparation_errors = phase2
        .module_constraint_error
        .map(module_constraint_plan_errors)
        .transpose()?
        .flatten();
    let mut values = phase2.values;
    let held_errors = phase2.held_errors;
    let mut pinned = HashMap::new();
    // Pin the provisional classifier's terminal deferrals too. This is the
    // only phase-2 run: neither these nor replacement deferrals are retried.
    pinned.extend(
        values
            .deferred_reads()
            .filter(|(id, _)| !held_errors.iter().any(|(held_id, _)| held_id == *id))
            .map(|(id, inputs)| (id.clone(), inputs.to_vec())),
    );
    let mut child_cache: HashMap<ResourceId, Current> = HashMap::new();
    #[cfg(test)]
    let mut passes = 0;
    loop {
        let mut warnings = CandidateWarnings {
            expansion: canonical.parsed().warnings.clone(),
            ..Default::default()
        };
        let prepared = ReconciledDeferredForExpansion(reconciled.0.clone(), reconciled.1.clone())
            .seal(values.clone());
        let mut pending = prepared
            .expand_for_plan(
                canonical.clone(),
                context,
                environment.remote_bindings,
                DeferredForWarningPolicy::Suppress,
                environment.provider,
                Some(&mut warnings),
            )
            .await
            .inspect_err(|_| {
                publish_retry_notices(&retry_notices, &pinned);
                warnings.publish(M::warning_policy(), refresh_phase);
            })?;
        let child_ids = pending
            .data
            .sorted_resources
            .iter()
            .filter(|resource| pending.children.new_child_ids.contains(&resource.id))
            .map(|resource| resource.id.clone())
            .collect::<Vec<_>>();
        for id in &child_ids {
            if let Some(current) = child_cache.get(id) {
                pending
                    .data
                    .addressed
                    .managed_current
                    .insert(id.clone(), current.clone());
                pending.children.refreshable_child_ids.0.remove(id);
            }
        }
        let settled = settle_children(pending).await.inspect_err(|_| {
            publish_retry_notices(&retry_notices, &pinned);
            warnings.publish(M::warning_policy(), refresh_phase);
        })?;
        for id in child_ids {
            if let Some(current) = settled.data.addressed.managed_current.get(&id) {
                child_cache.insert(id, current.clone());
            }
        }
        let managed = settled.data.sorted_resources.clone();
        let managed_by_binding = managed_binding_index(&managed, &orphan_resources);
        #[cfg(test)]
        {
            passes += 1;
        }
        let outcome = release_witness::prepare_post_expansion_inputs::<M, E>(
            PostExpansionPlanInput {
                context,
                expansion: settled,
                environment: environment.clone(),
                warnings: Some(&mut warnings),
            },
            row_request,
        )
        .await
        .inspect_err(|_| {
            publish_retry_notices(&retry_notices, &pinned);
            warnings.publish(M::warning_policy(), refresh_phase);
        })?;
        let (plan, artifacts): (&Plan, _) = match &outcome {
            PostExpansionOutcome::Planned(planned) => (planned.plan.checked(), &planned.artifacts),
            PostExpansionOutcome::Diagnostics(diagnostics) => {
                (diagnostics.plan.as_ref(), &diagnostics.artifacts)
            }
        };
        let replaced = ReplacedByPlan::from_plan(plan);
        let before = pinned.len();
        for source in values.data_sources() {
            if replaced.inputs_depend_on_replaced_resource(source, &managed_by_binding) {
                pinned
                    .entry(source.id.clone())
                    .or_insert_with(|| unresolved_data_source_inputs(source));
            }
        }
        propagate_deferred_data_source_chains(values.data_sources(), &mut pinned);
        if pinned.len() == before {
            publish_retry_notices(&retry_notices, &pinned);
            warnings.expansion = artifacts.expanded_resources.parsed().warnings.clone();
            warnings.publish(M::warning_policy(), refresh_phase);
            if let Some((_, error)) = held_errors
                .into_iter()
                .find(|(id, _)| !pinned.contains_key(id))
            {
                return Err(error);
            }
            return Ok(ReplacementReadPlan {
                outcome,
                #[cfg(test)]
                passes,
            });
        }
        // Rebuild from the configured sources, retaining their authored inputs
        // and dependency metadata exactly like existence-based deferral.
        values = DataSourceValues::from_data_sources(values.data_sources(), |source| {
            if let Some(inputs) = pinned.get(&source.id) {
                DataSourceValue::deferred_to_apply(inputs.clone())
            } else {
                values
                    .iter()
                    .find(|(original, _)| original.id == source.id)
                    .expect("total phase-2 outcomes")
                    .1
                    .clone()
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carina_core::effect::{DeferredReplaceDelete, EffectGeneration};
    use carina_core::resource::{
        ConcreteValue, DeferredValue, InterpolationPart, ResolvedResource, ResolvedResourceId,
        State, Value,
    };

    fn managed(binding: &str) -> Resource {
        // Deliberately different from the binding: matching must use the index.
        Resource::with_provider(
            "mock",
            "test.resource",
            carina_core::resource::ResourceIdentity::try_from(format!("address-{binding}"))
                .unwrap(),
            None,
        )
        .with_absolute_binding(carina_core::resource::absolute_binding_address_for_test(
            binding,
        ))
    }

    fn source(value: Value) -> DataSource {
        DataSource::with_provider("mock", "iam.Roles", "q", None)
            .with_attribute("name_regex", value)
    }

    fn reference(binding: &str, attribute: &str) -> Value {
        Value::resource_ref(binding, attribute, Vec::new()).resolve_root_for_test()
    }

    fn resolved(resource: &Resource) -> ResolvedResource {
        ResolvedResource::new(resource.clone().into_resolved_dependency_phase_for_test())
    }

    fn old(resource: &Resource) -> DeferredReplaceDelete {
        DeferredReplaceDelete {
            id: ResolvedResourceId::new(resource.id.clone()),
            identifier: crate::fixture_applied_identifier("old-id"),
            generation: EffectGeneration::Current,
            previous_attributes: Default::default(),
            directives: Default::default(),
            binding: resource.binding.clone(),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        }
    }

    fn update(resource: &Resource, attributes: &[&str]) -> Effect {
        Effect::Update {
            from: Box::new(State::existing(resource.id.clone(), [])),
            identifier: crate::fixture_applied_identifier("old-id"),
            to: resolved(resource),
            changed_attributes: attributes
                .iter()
                .map(|attribute| (*attribute).to_owned())
                .collect(),
        }
    }

    fn plan(effects: impl IntoIterator<Item = Effect>) -> Plan {
        let mut plan = Plan::new();
        for effect in effects {
            plan.add(effect);
        }
        plan
    }

    fn matches(replaced: &ReplacedByPlan, source: &DataSource, target: &Resource) -> bool {
        let by_binding = HashMap::from([(target.binding.as_ref().unwrap(), target)]);
        replaced.inputs_depend_on_replaced_resource(source, &by_binding)
    }

    #[test]
    fn replace_changes_every_attribute_in_either_effect_order() {
        let r = managed("r");
        for effects in [
            vec![old(&r).to_delete_effect(), Effect::Create(resolved(&r))],
            vec![Effect::Create(resolved(&r)), old(&r).to_delete_effect()],
        ] {
            let replaced = ReplacedByPlan::from_plan(&plan(effects));
            for attribute in ["identifier", "comment", "other"] {
                assert!(matches(&replaced, &source(reference("r", attribute)), &r));
            }
        }
    }

    #[test]
    fn replacement_matches_nested_interpolated_and_bare_references() {
        let r = managed("r");
        let replaced = ReplacedByPlan::from_plan(&plan([
            old(&r).to_delete_effect(),
            Effect::Create(resolved(&r)),
        ]));
        for value in [
            Value::resource_ref("r", "a", vec!["b".into(), "c".into()]).resolve_root_for_test(),
            Value::Deferred(DeferredValue::Interpolation(vec![
                InterpolationPart::Literal("^".into()),
                InterpolationPart::Expr(reference("r", "comment")),
                InterpolationPart::Literal("$".into()),
            ])),
            Value::Deferred(DeferredValue::BindingRef {
                binding: r.binding.clone().unwrap(),
            }),
        ] {
            assert!(matches(&replaced, &source(value), &r));
        }
    }

    #[test]
    fn folded_input_matches_recorded_replacement_dependency() {
        let r = managed("r");
        let mut query = source(Value::Concrete(ConcreteValue::String("k2".into())));
        query
            .dependencies
            .value_bindings
            .insert(r.binding.clone().unwrap());
        let replaced = ReplacedByPlan::from_plan(&plan([
            old(&r).to_delete_effect(),
            Effect::Create(resolved(&r)),
        ]));
        assert!(matches(&replaced, &query, &r));
        assert!(!matches(&ReplacedByPlan::default(), &query, &r));
    }

    #[test]
    fn cascade_replaced_resource_is_whole_resource() {
        let r = managed("r");
        let child = managed("child");
        let replaced = ReplacedByPlan::from_plan(&plan([
            old(&r).to_delete_effect(),
            Effect::Create(resolved(&r)),
            old(&child).to_delete_effect(),
            Effect::Create(resolved(&child)),
        ]));
        assert!(matches(
            &replaced,
            &source(reference("child", "identifier")),
            &child
        ));
    }

    #[test]
    fn non_replacement_effects_do_not_defer_reads() {
        let r = managed("r");
        let other = managed("other");
        let mut query = source(reference("r", "comment"));
        query
            .dependencies
            .value_bindings
            .insert(r.binding.clone().unwrap());
        for plan in [
            Plan::new(),
            plan([Effect::Create(resolved(&r))]),
            plan([old(&r).to_delete_effect()]),
            plan([update(&r, &["comment"])]),
            plan([update(&r, &[])]),
            plan([Effect::Move {
                from: ResolvedResourceId::new(r.id.clone()),
                to: ResolvedResourceId::new(other.id.clone()),
                origin: None,
            }]),
            plan([Effect::Move {
                from: ResolvedResourceId::new(other.id.clone()),
                to: ResolvedResourceId::new(r.id.clone()),
                origin: None,
            }]),
            plan([Effect::Import {
                id: ResolvedResourceId::new(r.id.clone()),
                identifier: Value::Concrete(ConcreteValue::String("old-id".into())),
            }]),
            plan([Effect::Remove {
                id: ResolvedResourceId::new(r.id.clone()),
            }]),
            plan([Effect::ResumeCreate {
                resource: resolved(&r),
                started_at: carina_core::provider::Timestamp::try_from("2026-10-30T00:00:00Z")
                    .unwrap(),
            }]),
        ] {
            let replaced = ReplacedByPlan::from_plan(&plan);
            assert!(replaced.0.is_empty());
            assert!(!matches(&replaced, &query, &r));
        }
    }

    #[test]
    fn replacement_reads_follow_desired_resource_when_orphan_shares_binding() {
        let desired = [managed("r")];
        let mut orphan = managed("r");
        orphan.id = managed("orphan").id;
        let orphans = [orphan];
        let by_binding = managed_binding_index(&desired, &orphans);
        let query = source(reference("r", "identifier"));
        for target in [&desired[0], &orphans[0]] {
            let replaced = ReplacedByPlan::from_plan(&plan([
                old(target).to_delete_effect(),
                Effect::Create(resolved(target)),
            ]));
            assert_eq!(
                replaced.inputs_depend_on_replaced_resource(&query, &by_binding),
                target.id == desired[0].id,
            );
        }
    }

    #[test]
    fn deferred_replace_changes_absorbed_children_but_deferred_create_uses_existence() {
        use carina_core::effect::{DeferredCreatePayload, DeferredReplacePayload, NonEmptyDeletes};
        use carina_core::parser::{
            DeferredForTarget, ExpandedDeferredForExpression, ExpandedParsedFile, ForBinding,
        };
        let r = managed("r");
        let child = Resource::with_provider("mock", "test.resource", "children[0]", None)
            .with_absolute_binding(carina_core::resource::absolute_binding_address_for_test(
                "children[0]",
            ));
        let deposed_child = managed("deposed_child");
        let mut deposed_delete = old(&deposed_child);
        deposed_delete.generation =
            EffectGeneration::Deposed(carina_core::resource::DeposedKey::new_unique());
        let template = ExpandedDeferredForExpression::new(
            None,
            1,
            "for (_, item) in r.items".to_owned(),
            DeferredForTarget::bound(carina_core::resource::absolute_binding_address_for_test(
                "children",
            ))
            .unwrap(),
            reference("r", "items"),
            ForBinding::Indexed("_".to_owned(), "item".to_owned()),
            Resource::with_provider("mock", "test.resource", "ignored", None),
        );
        let mut configuration = ExpandedParsedFile::default();
        configuration.resources = vec![r];
        let graph =
            carina_core::resolved_graph::resolve_expanded_graph(configuration.into()).unwrap();
        let (template, dependencies) = graph.compile_deferred_for(template).unwrap();
        let create = DeferredCreatePayload::new(Box::new(template.clone()), dependencies.clone());
        assert!(
            ReplacedByPlan::from_plan(&plan([Effect::DeferredCreate(create)]))
                .0
                .is_empty()
        );
        for deletes in [
            vec![deposed_delete.clone()],
            vec![old(&child), deposed_delete],
        ] {
            let has_current_delete = deletes.iter().any(|old| old.generation.is_current());
            let replace = DeferredReplacePayload::new(
                NonEmptyDeletes::try_new(deletes).unwrap(),
                Box::new(template.clone()),
                dependencies.clone(),
            );
            let changed =
                ReplacedByPlan::from_plan(&plan([Effect::DeferredReplace(Box::new(replace))]));
            assert_eq!(changed.0.contains(&child.id), has_current_delete);
            assert_eq!(
                matches(
                    &changed,
                    &source(reference("children[0]", "identifier")),
                    &child
                ),
                has_current_delete,
            );
            assert!(!changed.0.contains(&deposed_child.id));
            assert!(!matches(
                &changed,
                &source(reference("deposed_child", "identifier")),
                &deposed_child,
            ));
        }
    }
}
