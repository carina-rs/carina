//! Defer reads monotonically from the effects in a finished plan.

use std::collections::{HashMap, HashSet};

use carina_core::effect::Effect;
use carina_core::executor::unresolved_data_source_inputs;
use carina_core::parser::retained::ReadInputs;
use carina_core::plan::Plan;
use carina_core::resource::{ResolvedDataSource, ResolvedResourceId, ResourceId};
use carina_core::schema::SchemaKind;

use super::*;

#[derive(Debug, Default)]
pub(super) struct ReplacedByPlan(HashSet<ResolvedResourceId>);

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
                | Effect::Move(_)
                | Effect::Import { .. }
                | Effect::Remove { .. }
                | Effect::ResumeCreate { .. } => {}
                Effect::Create(resource) => {
                    creates.insert(resource.resolved_id());
                }
                Effect::Delete { id, generation, .. } => {
                    if generation.is_current() {
                        deletes.insert(id.clone());
                    }
                }
                Effect::DeferredReplace(payload) => {
                    replaced.0.extend(
                        payload
                            .deletes
                            .iter()
                            .filter(|old| old.generation.is_current())
                            .map(|old| old.id.clone()),
                    );
                }
            }
        }
        replaced.0.extend(creates.intersection(&deletes).cloned());
        replaced
    }

    /// The graph has resolved surviving references and folded inputs' retained
    /// provenance. Every attribute of a replaced resource counts.
    pub(super) fn inputs_depend_on_replaced_resource<S>(
        &self,
        resource: &ResolvedDataSource<S>,
    ) -> bool {
        resource
            .value_dependencies()
            .iter()
            .any(|id| self.0.contains(id))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DeferReason {
    ReplacedInput,
    InputThroughWaitWithWork,
    InputChangedByUpdate,
}

struct DeferralsByPlan {
    replaced: ReplacedByPlan,
    updated: HashSet<ResolvedResourceId>,
    waits_with_work: HashSet<ResolvedResourceId>,
}

impl DeferralsByPlan {
    fn from_plan(
        plan: &Plan,
        waits: &[carina_core::wait::ResolvedWaitBinding],
        current: &HashMap<ResourceId, carina_core::resource::PlanInputCurrent>,
        schemas: &SchemaRegistry,
    ) -> Self {
        let mut waits_with_work = HashSet::new();
        // A declaration can have work even when its only reader completed in
        // phase 2, so the provisional plan contains no Wait effect yet.
        for wait in waits {
            if !plan.effects().iter().any(|effect| {
                matches!(effect, Effect::Read { resource } if resource.value_dependencies().contains(wait.id.as_resolved()))
            }) {
                continue;
            }
            let target = wait.target_id.id();
            let schema = schemas.get(
                target.provider(),
                target.resource_type(),
                SchemaKind::Resource,
            );
            let Ok(until) = carina_core::wait::predicate::resolve_wait_predicate(
                &wait.until_predicate.root,
                &wait.until_predicate.attribute_segments,
                wait.until_predicate.rhs.clone(),
                schema.as_deref(),
            ) else {
                // The differ owns the located WaitPredicateInvalid error.
                continue;
            };
            let Ok(has_work) = carina_core::differ::wait_has_work(plan, current, wait, &until)
            else {
                // The differ owns the located UnavailableSecret error.
                continue;
            };
            if has_work {
                waits_with_work.insert(wait.id.as_resolved().clone());
            }
        }
        Self {
            replaced: ReplacedByPlan::from_plan(plan),
            updated: plan
                .effects()
                .iter()
                .filter_map(|effect| match effect {
                    Effect::Update { to, .. } => Some(to.resolved_id()),
                    _ => None,
                })
                .collect(),
            waits_with_work,
        }
    }

    fn input_is_updated<S>(&self, source: &ResolvedDataSource<S>) -> bool {
        source
            .value_dependencies()
            .iter()
            .any(|id| self.updated.contains(id))
    }

    fn reason<S>(
        &self,
        source: &ResolvedDataSource<S>,
        input_changed: bool,
    ) -> Option<DeferReason> {
        if self.replaced.inputs_depend_on_replaced_resource(source) {
            Some(DeferReason::ReplacedInput)
        } else if source
            .value_dependencies()
            .iter()
            .any(|id| self.waits_with_work.contains(id))
        {
            Some(DeferReason::InputThroughWaitWithWork)
        } else if input_changed && self.input_is_updated(source) {
            Some(DeferReason::InputChangedByUpdate)
        } else {
            None
        }
    }
}

fn inputs_differ(
    planned: &IndexMap<String, carina_core::resource::Value>,
    current: &IndexMap<String, carina_core::resource::Value>,
) -> bool {
    use carina_core::resource::{DifferEq, knowledge::KnowledgeContext};
    // Unknowns are different even when their syntax is identical. Comparing
    // canonical values also handles built-ins whose arguments changed while
    // their result did not (e.g. length("1") == length("2")).
    planned.values().chain(current.values()).any(|value| {
        !value
            .knowledge(&KnowledgeContext::validation())
            .is_ok_and(|proof| proof.into_classification().into_known().is_ok())
    }) || !planned.differ_eq(current)
}

#[derive(Debug, PartialEq, Eq)]
enum InputComparison {
    Same,
    Changed,
}

impl InputComparison {
    fn settle(
        id: &ResourceId,
        checks: carina_core::validation::deferred_types::ProviderTypeCheckResult<
            Result<Self, AppError>,
        >,
    ) -> Self {
        // Current-state evaluation is only evidence for deferral. Even errors
        // raised while settling its type checks mean the input may have changed.
        settle_type_checks_with_warning_policy(
            checks,
            AppError::Validation,
            DeferredForWarningPolicy::Suppress,
        )
        .unwrap_or_else(|_| {
            log::debug!(
                "Current-state input evaluation failed for read {}; treating input as changed",
                id
            );
            Self::Changed
        })
    }
}

fn compare_current_read_inputs(
    source: &DataSource,
    planned: &IndexMap<String, carina_core::resource::Value>,
    bindings: &ResolvedBindings,
    schemas: &SchemaRegistry,
    provider_context: &carina_core::parser::LoadedProviderContext,
) -> Result<InputComparison, AppError> {
    if matches!(
        source.authored_slots.read_inputs_before_folding(),
        ReadInputs::NotCaptured
    ) {
        return Ok(InputComparison::Changed);
    }
    let mut current = source.clone();
    // Retain schema-supplied inputs, and replace only authored expressions.
    // Canonical attribute names can differ from authored block aliases.
    let retained = current.attributes.keys().filter_map(|name| {
        current
            .authored_slots
            .read_input_before_folding(name)
            .map(|value| (name.clone(), value.clone()))
    });
    // Leftover placeholders violate an invariant; propagate them before the
    // evaluation session whose failures only indicate a possible input change.
    let retained: IndexMap<_, _> =
        carina_core::resource::into_expanded_value_map(retained, Some(&current.id))
            .map_err(AppError::LeftoverPlaceholder)?;
    current.attributes.extend(retained);
    Ok(InputComparison::settle(
        &source.id,
        carina_core::validation::deferred_types::TypeCheckSession::run(
            provider_context,
            |session| {
                carina_core::resolver::resolve_data_source_refs(
                    std::slice::from_mut(&mut current),
                    bindings,
                    session,
                )?;
                carina_core::value::canonicalize_data_sources_with_schemas(
                    std::slice::from_mut(&mut current),
                    schemas,
                )?;
                Ok(if inputs_differ(planned, &current.attributes) {
                    InputComparison::Changed
                } else {
                    InputComparison::Same
                })
            },
        ),
    ))
}

fn updated_read_inputs(
    plan: &Plan,
    deferrals: &DeferralsByPlan,
    values: &DataSourceValues,
    held_errors: &[(DataSource, AppError)],
    bindings: &ResolvedBindings,
    schemas: &SchemaRegistry,
    provider_context: &carina_core::parser::LoadedProviderContext,
) -> Result<HashSet<ResourceId>, AppError> {
    let sources = values
        .data_sources()
        .iter()
        .map(|source| (&source.id, source))
        .collect();
    let mut changed = HashSet::new();
    for effect in plan.effects() {
        let Effect::Read { resource } = effect else {
            continue;
        };
        if !deferrals.input_is_updated(resource) || deferrals.reason(resource, false).is_some() {
            continue;
        }
        let current = configured_source_for_read(&sources, &resource.id)?;
        let planned = held_errors
            .iter()
            .find(|(input, _)| input.id == resource.id)
            .map_or(&resource.attributes, |(input, _)| &input.attributes);
        if compare_current_read_inputs(current, planned, bindings, schemas, provider_context)?
            == InputComparison::Changed
        {
            changed.insert(resource.id.clone());
        }
    }
    Ok(changed)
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
) -> Result<ReleaseWitness, AppError> {
    release_witness::prepare_refresh_desired(PostExpansionPlanInput {
        context,
        expansion,
        environment,
        warnings: None,
    })
    .await
}

#[derive(Default)]
pub(crate) struct CandidateWarnings {
    pub(super) expansion: Vec<carina_core::parser::ParseWarning>,
    pub(super) provider: Vec<carina_core::parser::ParseWarning>,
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
        if (printed || !warnings.provider.is_empty())
            && let Some(refresh_phase) = refresh_phase
        {
            refresh_phase.note_external_line();
        }
        for warning in warnings.provider {
            crate::commands::validate::print_provider_type_warning(&warning);
        }
    }
}

pub(super) struct ReplacementReadPlan<M: PostExpansionMode, E> {
    pub(super) outcome: PostExpansionOutcome<M, PostExpansionConfiguration<E>>,
    #[cfg(test)]
    pub(super) passes: usize,
}

pub(super) fn configured_source_for_read<'a>(
    sources: &HashMap<&ResourceId, &'a DataSource>,
    id: &ResourceId,
) -> Result<&'a DataSource, AppError> {
    sources
        .get(id)
        .copied()
        .ok_or_else(|| AppError::MissingConfiguredDataSource {
            id: Box::new(id.clone()),
        })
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
    let managed = reconciled.0.sorted_resources.iter().collect::<Vec<_>>();
    let current = ManagedCurrentView::with_orphans(
        &reconciled.0.state.managed_current,
        &reconciled.0.state.orphans,
    );
    let resolved_reads = resolve_provisional_data_source_reads(
        &managed,
        &reconciled.0.state.orphans,
        reads.compositions,
        reads.data_sources,
        reads.remote_bindings.as_admitted(),
        &reconciled.0.wait_aliases,
        &reads.graph_metadata,
    )?;
    let existing = current
        .iter()
        .filter(|(id, current)| {
            id.identity_str().is_some() && !matches!(current, Current::Absent(_))
        })
        .map(|(id, _)| ResolvedResourceId::new(id.clone()))
        .collect();
    // Queries downstream of an eligible read can also be discarded when that
    // read defers. Hold their errors and retry notices under the same closure.
    let hold_errors_for = data_source_read_dependency_closure(&resolved_reads, &existing, false)
        .into_keys()
        .collect::<HashSet<_>>();
    let refresh_phase = reads.refresh_phase;
    let provider_context = reads.provider_context;
    let schemas = reads.schemas;
    let remote_bindings = reads.remote_bindings;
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
    let mut reasons: HashMap<ResourceId, DeferReason> = HashMap::new();
    // Pin the provisional classifier's terminal deferrals too. This is the
    // only phase-2 run: no finished-plan deferral retries provider I/O.
    pinned.extend(
        values
            .deferred_reads()
            .filter(|(id, _)| !held_errors.iter().any(|(input, _)| &input.id == *id))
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
        #[cfg(test)]
        {
            passes += 1;
        }
        let outcome = release_witness::prepare_post_expansion_plan::<M, E>(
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
        let input_current = if artifacts.resolved_wait_bindings.is_empty() {
            HashMap::new()
        } else {
            carina_core::resource::plan_input_current_map_from_refs(
                artifacts.managed_current.iter(),
                schemas,
                artifacts.expanded_resources.parsed().resources.iter(),
            )
        };
        let deferrals = DeferralsByPlan::from_plan(
            plan,
            &artifacts.resolved_wait_bindings,
            &input_current,
            schemas,
        );
        let changed = if deferrals.updated.is_empty() || values.data_sources().is_empty() {
            HashSet::new()
        } else {
            let current_input_bindings = data_source_current_bindings_from_refs(
                &artifacts
                    .expanded_resources
                    .parsed()
                    .resources
                    .iter()
                    .collect::<Vec<_>>(),
                &artifacts.compositions,
                Phase2DataSourceBindings::Outcomes(&values),
                ManagedCurrentView::with_orphans(
                    &artifacts.managed_current,
                    &reconciled.0.state.orphans,
                ),
                remote_bindings,
                schemas,
                &artifacts.wait_aliases,
            );
            updated_read_inputs(
                plan,
                &deferrals,
                &values,
                &held_errors,
                &current_input_bindings,
                schemas,
                provider_context,
            )?
        };
        let before = pinned.len();
        let source_by_id = values
            .data_sources()
            .iter()
            .map(|source| (&source.id, source))
            .collect::<HashMap<_, _>>();
        loop {
            let previous = pinned.len();
            for effect in plan.effects() {
                if let Effect::Read { resource } = effect {
                    let reason = deferrals
                        .reason(resource, changed.contains(&resource.id))
                        .or_else(|| {
                            resource
                                .value_dependencies()
                                .iter()
                                .filter_map(|id| reasons.get(id.as_inner()).copied())
                                .min()
                        });
                    let Some(reason) = reason else { continue };
                    reasons.entry(resource.id.clone()).or_insert_with(|| {
                        log::debug!("Deferring read {} to apply: {:?}", resource.id, reason);
                        reason
                    });
                    let source = configured_source_for_read(&source_by_id, &resource.id)?;
                    pinned
                        .entry(source.id.clone())
                        .or_insert_with(|| unresolved_data_source_inputs(source));
                }
            }
            if pinned.len() == previous {
                break;
            }
        }
        if pinned.len() == before {
            publish_retry_notices(&retry_notices, &pinned);
            warnings.expansion = artifacts.expanded_resources.parsed().warnings.clone();
            warnings.publish(M::warning_policy(), refresh_phase);
            if let Some((_, error)) = held_errors
                .into_iter()
                .find(|(input, _)| !pinned.contains_key(&input.id))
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
        ConcreteValue, DataSource, DeferredValue, InterpolationPart, ResolvedResource,
        ResolvedResourceId, State, Value,
    };

    fn managed(binding: &str) -> Resource {
        // Deliberately different from the binding: only the graph resolves it.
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

    fn text(value: &str) -> Value {
        Value::Concrete(ConcreteValue::String(value.into()))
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
        let graph = carina_core::resolved_graph::ExpandedBindingIndex::for_test_resources(
            std::slice::from_ref(target),
        )
        .unwrap();
        let source = graph.resolve_data_source(source.clone()).unwrap();
        replaced.inputs_depend_on_replaced_resource(&source)
    }

    #[test]
    fn current_input_bindings_use_state_without_a_desired_value_fallback() {
        let r = managed("r")
            .with_attribute("comment", text("2"))
            .with_attribute("other", text("desired-only"));
        let mut query =
            source(reference("r", "comment")).with_attribute("other", reference("r", "other"));
        let current = crate::managed_current_from_states(HashMap::from([(
            r.id.clone(),
            State::existing(r.id.clone(), [("comment".into(), text("1"))])
                .with_identifier("old-id"),
        )]));
        let bindings = data_source_current_bindings_from_refs(
            &[&r],
            &[],
            Phase2DataSourceBindings::Unread(std::slice::from_ref(&query)),
            ManagedCurrentView::base(&current),
            &LoadedUpstreamBindings::for_test(Default::default()),
            &SchemaRegistry::new(),
            &[],
        );
        carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                carina_core::resolver::resolve_data_source_refs(
                    std::slice::from_mut(&mut query),
                    &bindings,
                    session,
                )
            },
        )
        .unwrap();
        carina_core::assert_differ_eq!(query.attributes["name_regex"], text("1"));
        assert!(
            !unresolved_data_source_inputs(&query).is_empty(),
            "missing state must remain unknown despite the configured other value"
        );
    }

    #[test]
    fn not_captured_read_with_updated_input_defers() {
        let r = managed("r").with_attribute("comment", text("2"));
        let authored = source(reference("r", "comment"));
        let query = source(text("2"));
        assert!(matches!(
            query.authored_slots.read_inputs_before_folding(),
            ReadInputs::NotCaptured
        ));
        let graph = carina_core::resolved_graph::ExpandedBindingIndex::for_test_resources(
            std::slice::from_ref(&r),
        )
        .unwrap();
        let resolved_query = graph
            .resolve_data_source_with_dependency_source(query.clone(), authored)
            .unwrap();
        let plan = plan([
            update(&r, &["comment"]),
            Effect::Read {
                resource: resolved_query.clone(),
            },
        ]);
        let schemas = SchemaRegistry::new();
        let deferrals = DeferralsByPlan::from_plan(&plan, &[], &HashMap::new(), &schemas);
        let values = DataSourceValues::from_data_sources(std::slice::from_ref(&query), |query| {
            DataSourceValue::read(
                State::existing(query.id.clone(), HashMap::<String, Value>::new()).to_snapshot(),
            )
        });
        let current = crate::managed_current_from_states(HashMap::from([(
            r.id.clone(),
            State::existing(r.id.clone(), [("comment".into(), text("1"))])
                .with_identifier("old-id"),
        )]));
        let bindings = data_source_current_bindings_from_refs(
            &[&r],
            &[],
            Phase2DataSourceBindings::Outcomes(&values),
            ManagedCurrentView::base(&current),
            &LoadedUpstreamBindings::for_test(Default::default()),
            &schemas,
            &[],
        );
        let changed = updated_read_inputs(
            &plan,
            &deferrals,
            &values,
            &[],
            &bindings,
            &schemas,
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
        )
        .unwrap();
        assert_eq!(
            deferrals.reason(&resolved_query, changed.contains(&query.id)),
            Some(DeferReason::InputChangedByUpdate),
            "missing authored input must never make folded plan-time values compare equal"
        );
    }

    #[test]
    fn defer_reasons_classify_replacements_and_compare_updated_input_values() {
        let r = managed("r");
        let graph = carina_core::resolved_graph::ExpandedBindingIndex::for_test_resources(
            std::slice::from_ref(&r),
        )
        .unwrap();
        let query = graph
            .resolve_data_source(source(reference("r", "comment")))
            .unwrap();
        let replacement = DeferralsByPlan::from_plan(
            &plan([Effect::Create(resolved(&r)), old(&r).to_delete_effect()]),
            &[],
            &HashMap::new(),
            &SchemaRegistry::new(),
        );
        assert_eq!(
            replacement.reason(&query, false),
            Some(DeferReason::ReplacedInput)
        );
        // Even a tags-only Update is relevant when the evaluated input differs;
        // changed attribute names must never decide whether a read is deferred.
        for attributes in [&["comment"][..], &["tags"][..], &[][..]] {
            let updated = DeferralsByPlan::from_plan(
                &plan([update(&r, attributes)]),
                &[],
                &HashMap::new(),
                &SchemaRegistry::new(),
            );
            assert_eq!(
                updated.reason(&query, true),
                Some(DeferReason::InputChangedByUpdate)
            );
            assert_eq!(updated.reason(&query, false), None);
        }
        let unchanged =
            DeferralsByPlan::from_plan(&Plan::new(), &[], &HashMap::new(), &SchemaRegistry::new());
        assert_eq!(unchanged.reason(&query, true), None);
    }

    #[test]
    fn defer_reason_uses_wait_declaration_without_a_wait_effect() {
        use carina_core::resource::absolute_binding_address_for_test as binding;
        let r = managed("r");
        let query = source(reference("ready", "identifier"));
        let aliases = [WaitAliasSpec {
            binding: binding("ready"),
            target: binding("r"),
        }];
        let queries = resolve_provisional_data_source_reads(
            &[&r],
            &Default::default(),
            &[],
            &[query],
            &Default::default(),
            &aliases,
            &Default::default(),
        )
        .unwrap();
        let waits = [carina_core::wait::ResolvedWaitBinding {
            id: carina_core::resolved_graph::wait_scheduler_id(&binding("ready")),
            binding: binding("ready"),
            destroy_dependencies:
                carina_core::resource::StateDestroyDependencies::from_test_dependencies([resolved(
                    &r,
                )
                .resolved_id()]),
            target_id: carina_core::wait::ManagedWaitTarget::for_test(&resolved(&r)),
            until_raw: "r.comment == true".into(),
            until_predicate: carina_core::parser::UntilPredicateAst {
                root: binding("r"),
                attribute_segments: vec!["comment".into()],
                rhs: Value::Concrete(ConcreteValue::Bool(true))
                    .try_into()
                    .unwrap(),
            },
            timeout_secs: None,
            explicit_dependencies: Default::default(),
            line: 1,
        }];
        let current = crate::plan_input_current_from_states(
            HashMap::from([(
                r.id.clone(),
                State::existing(
                    r.id.clone(),
                    [("comment".into(), Value::Concrete(ConcreteValue::Bool(true)))],
                ),
            )]),
            &SchemaRegistry::new(),
            std::slice::from_ref(&r),
        );
        let work = DeferralsByPlan::from_plan(
            &plan([
                Effect::Read {
                    resource: queries[0].clone(),
                },
                update(&r, &["tags"]),
            ]),
            &waits,
            &current,
            &SchemaRegistry::new(),
        );
        assert_eq!(
            work.reason(&queries[0], false),
            Some(DeferReason::InputThroughWaitWithWork)
        );
        let read_plan = plan([Effect::Read {
            resource: queries[0].clone(),
        }]);
        let satisfied =
            DeferralsByPlan::from_plan(&read_plan, &waits, &current, &SchemaRegistry::new());
        assert_eq!(satisfied.reason(&queries[0], false), None);
        let missing =
            DeferralsByPlan::from_plan(&read_plan, &waits, &HashMap::new(), &SchemaRegistry::new());
        assert_eq!(
            missing.reason(&queries[0], false),
            Some(DeferReason::InputThroughWaitWithWork)
        );
    }

    #[test]
    fn unknown_input_on_either_side_is_different_even_with_identical_syntax() {
        let known = IndexMap::from([("name_regex".into(), text("1"))]);
        let unknown = IndexMap::from([("name_regex".into(), reference("r", "comment"))]);
        assert!(inputs_differ(&known, &unknown));
        assert!(inputs_differ(&unknown, &known));
        assert!(inputs_differ(&unknown, &unknown));
        assert!(!inputs_differ(&known, &known));
    }

    #[test]
    fn defer_reason_current_input_type_check_failure_counts_as_changed() {
        use carina_core::validation::deferred_types::{
            ProviderTypeCheckDiagnostic, TypeCheckSession,
        };

        let context = carina_core::parser::LoadedProviderContext::empty_for_test();
        let id = source(text("valid")).id;
        let checks = TypeCheckSession::run(&context, |session| {
            session.record_type(&carina_core::parser::TypeExpr::String, "current read input");
            Ok(InputComparison::Same)
        });
        assert!(matches!(
            checks.diagnostics(),
            [ProviderTypeCheckDiagnostic::UnsettledLoadedCheck(_)]
        ));
        assert_eq!(
            InputComparison::settle(&id, checks),
            InputComparison::Changed
        );

        // A failed comparison must not contaminate another read's type checks.
        let checks = TypeCheckSession::run(&context, |_| Ok(InputComparison::Same));
        assert_eq!(InputComparison::settle(&id, checks), InputComparison::Same);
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
    fn read_classification_closes_over_module_outputs_by_resolved_id() {
        use carina_core::resource::absolute_binding_address_for_test as absolute_binding;
        use carina_core::resource::{
            LiveComposition, LiveCompositionAttribute, LiveCompositionSignature, PublicValue,
        };
        let target = managed("r");
        let other = managed("other");
        let composition = |binding: &'static str, outputs: &[(&str, Value)]| LiveComposition {
            id: ResolvedResourceId::with_identity("_virtual", binding),
            signature: LiveCompositionSignature {
                arguments: Default::default(),
                attributes: outputs
                    .iter()
                    .map(|(name, value)| {
                        (
                            (*name).to_owned(),
                            LiveCompositionAttribute::from_value(
                                PublicValue::admit(value.clone()).unwrap(),
                                None,
                            ),
                        )
                    })
                    .collect(),
                pending_constraints: Vec::new(),
            },
            binding: Some(absolute_binding(binding)),
            dependency_bindings: Default::default(),
            module_name: "module".into(),
            instance: binding.into(),
            call_path: crate::test_composition_call_path(),
            quoted_string_attrs: Default::default(),
            declaration: Default::default(),
        };
        let compositions = [
            composition(
                "m",
                &[
                    ("rid", reference("r", "identifier")),
                    ("oid", reference("other", "identifier")),
                ],
            ),
            composition("n", &[("names", reference("q", "names"))]),
        ];
        let mut query = source(reference("m", "rid"));
        query.binding = Some(absolute_binding("q"));
        let mut downstream = source(reference("n", "names"));
        downstream.id = ResourceId::with_provider_identity("mock", "iam.Roles", "downstream", None);
        downstream.binding = Some(absolute_binding("downstream"));
        let mut unrelated = source(reference("m", "oid"));
        unrelated.id = ResourceId::with_provider_identity("mock", "iam.Roles", "unrelated", None);
        unrelated.binding = Some(absolute_binding("unrelated"));
        let queries = [downstream, query, unrelated];
        let pending: Resource = Resource::from_id(ResourceId::pending_with_provider(
            "mock",
            "test.resource",
            None,
        ));
        let managed = [&target, &other, &pending];
        let resolved = resolve_provisional_data_source_reads(
            &managed,
            &Default::default(),
            &compositions,
            &queries,
            &Default::default(),
            &[],
            &Default::default(),
        )
        .unwrap();
        let expected = queries[..2]
            .iter()
            .map(|query| query.id.clone())
            .collect::<HashSet<_>>();
        let selected = data_source_read_dependency_closure(
            &resolved,
            &HashSet::from([ResolvedResourceId::new(target.id.clone())]),
            false,
        );
        assert_eq!(selected.into_keys().collect::<HashSet<_>>(), expected);
        let current = crate::managed_current_from_states(HashMap::from([(
            other.id.clone(),
            State::existing(other.id.clone(), HashMap::new()),
        )]));
        let selected = classify_apply_time_data_source_reads(
            &resolved,
            &managed,
            ManagedCurrentView::base(&current),
        );
        assert_eq!(selected.into_keys().collect::<HashSet<_>>(), expected);
    }

    #[test]
    fn read_plan_inputs_resolve_completed_reads_and_keep_unfinished_inputs() {
        use carina_core::binding_index::ManagedBindingStability;
        use carina_core::resource::{
            LiveComposition, LiveCompositionAttribute, LiveCompositionSignature, PublicValue,
            absolute_binding_address_for_test as absolute_binding,
        };

        let text = |value: &str| Value::Concrete(ConcreteValue::String(value.into()));
        let managed = [managed("m.r").with_attribute("replacement_key", text("k2"))];
        let compositions = [LiveComposition {
            id: ResolvedResourceId::with_identity("_virtual", "m"),
            signature: LiveCompositionSignature {
                arguments: Default::default(),
                attributes: [
                    ("rk", reference("m.r", "replacement_key")),
                    ("rid", reference("m.r", "identifier")),
                ]
                .into_iter()
                .map(|(name, value)| {
                    (
                        name.to_owned(),
                        LiveCompositionAttribute::from_value(
                            PublicValue::admit(value).unwrap(),
                            None,
                        ),
                    )
                })
                .collect(),
                pending_constraints: Vec::new(),
            },
            binding: Some(absolute_binding("m")),
            dependency_bindings: Default::default(),
            module_name: "module".into(),
            instance: "m".into(),
            call_path: crate::test_composition_call_path(),
            quoted_string_attrs: Default::default(),
            declaration: Default::default(),
        }];
        let queries = [
            source(reference("m", "rk")).with_attribute("identifier", reference("m", "rid")),
            DataSource::with_provider("mock", "iam.Roles", "direct", None)
                .with_attribute("name_regex", reference("m.r", "replacement_key"))
                .with_attribute("identifier", reference("m.r", "identifier")),
        ];
        // An unfinished read must not consume a replacement's old identifier.
        let current = crate::plan_input_current_from_states(
            HashMap::from([(
                managed[0].id.clone(),
                State::existing(
                    managed[0].id.clone(),
                    HashMap::from([
                        ("replacement_key".into(), text("k1")),
                        ("identifier".into(), text("old-id")),
                    ]),
                )
                .with_identifier("old-id"),
            )]),
            &SchemaRegistry::new(),
            &managed,
        );
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.resources = managed.to_vec();
        parsed.compositions = compositions.to_vec();
        parsed.data_sources = queries.to_vec();
        let graph = carina_core::resolved_graph::resolve_expanded_graph(parsed.into()).unwrap();
        for outcome in 0..3 {
            let completed = outcome == 2;
            let values = DataSourceValues::from_data_sources(&queries, |query| match outcome {
                0 => DataSourceValue::deferred_to_apply(unresolved_data_source_inputs(query)),
                1 => DataSourceValue::blocked_by_plan_error(),
                _ => DataSourceValue::read(
                    State::existing(query.id.clone(), HashMap::<String, Value>::new())
                        .to_snapshot(),
                ),
            });
            // A completed refresh can be authoritative despite conservative plan stability.
            let bindings = ResolvedBindings::pre_apply_live_with_stability(
                LivePreApplyInputs {
                    managed: &managed,
                    compositions: &compositions,
                    managed_current: &current,
                    data_source_values: &values,
                    remote_bindings: &Default::default(),
                    wait_aliases: &[],
                },
                &HashMap::from([(managed[0].id.clone(), ManagedBindingStability::Unavailable)]),
            );
            let prepared = carina_core::validation::deferred_types::with_session_for_test(
                &carina_core::parser::LoadedProviderContext::empty_for_test(),
                |session| prepare_data_sources_for_plan(&values, &bindings, session),
            )
            .unwrap();
            for (prepared, authored) in prepared.into_iter().zip(&queries) {
                if completed {
                    carina_core::assert_differ_eq!(prepared.attributes["name_regex"], text("k2"));
                    carina_core::assert_differ_eq!(
                        prepared.attributes["identifier"],
                        text("old-id")
                    );
                } else {
                    carina_core::assert_differ_eq!(prepared.attributes, authored.attributes);
                }
                assert_eq!(
                    prepared.attributes.keys().collect::<Vec<_>>(),
                    authored.attributes.keys().collect::<Vec<_>>()
                );
                let resolved = graph
                    .resolve_data_source_with_dependency_source(prepared, authored.clone())
                    .unwrap();
                assert_eq!(
                    resolved.value_dependencies(),
                    &std::iter::once(ResolvedResourceId::new(managed[0].id.clone())).collect()
                );
            }
            carina_core::assert_differ_eq!(values.data_sources(), queries.as_slice());
        }
    }

    #[test]
    fn missing_configured_read_source_returns_typed_error() {
        let query = source(reference("r", "identifier"));
        let error = configured_source_for_read(&HashMap::new(), &query.id).unwrap_err();
        assert!(matches!(error, AppError::MissingConfiguredDataSource { id } if *id == query.id));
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
            plan([Effect::Move(carina_core::effect::MoveEdge::for_test(
                ResolvedResourceId::new(r.id.clone()),
                ResolvedResourceId::new(other.id.clone()),
                None,
            ))]),
            plan([Effect::Move(carina_core::effect::MoveEdge::for_test(
                ResolvedResourceId::new(other.id.clone()),
                ResolvedResourceId::new(r.id.clone()),
                None,
            ))]),
            plan([Effect::Import {
                id: ResolvedResourceId::new(r.id.clone()),
                identifier: Value::Concrete(ConcreteValue::String("old-id".into())),
            }]),
            plan([Effect::Remove {
                id: ResolvedResourceId::new(r.id.clone()),
            }]),
            plan([Effect::ResumeCreate {
                resource: resolved(&r),
                started_at: "2026-10-30T00:00:00Z".parse().unwrap(),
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
        let graph = carina_core::resolved_graph::ExpandedBindingIndex::for_test_resources(&desired)
            .unwrap();
        let query = graph
            .resolve_data_source(source(reference("r", "identifier")))
            .unwrap();
        for target in [&desired[0], &orphans[0]] {
            let replaced = ReplacedByPlan::from_plan(&plan([
                old(target).to_delete_effect(),
                Effect::Create(resolved(target)),
            ]));
            assert_eq!(
                replaced.inputs_depend_on_replaced_resource(&query),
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
        let (template, dependencies) = graph
            .compile_deferred_for(template, &carina_core::schema::SchemaRegistry::new())
            .unwrap();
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
            assert_eq!(
                changed
                    .0
                    .contains(&ResolvedResourceId::new(child.id.clone())),
                has_current_delete
            );
            assert_eq!(
                matches(
                    &changed,
                    &source(reference("children[0]", "identifier")),
                    &child
                ),
                has_current_delete,
            );
            assert!(
                !changed
                    .0
                    .contains(&ResolvedResourceId::new(deposed_child.id.clone()))
            );
            assert!(!matches(
                &changed,
                &source(reference("deposed_child", "identifier")),
                &deposed_child,
            ));
        }
    }
}
