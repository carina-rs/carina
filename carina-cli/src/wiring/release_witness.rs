//! Final desired input preparation owns the CLI's state-release capability.
//!
//! The private field has no production constructor outside this module. The
//! pipeline below is the only place that wraps final plan values.
use super::*;
use carina_core::differ::{CascadeSource, ComparisonContext, ReferenceEquality};
use carina_core::provider::PersistedAttributes;
use carina_core::validation::admission::final_input::FinalDesiredValues;
use carina_state::{ResourceState, ResourceStateEncodingError, ResourceStateWrite};

pub(crate) struct ReleaseWitness {
    release_values: FinalDesiredValues,
}

impl ReleaseWitness {
    #[cfg(test)]
    pub(crate) fn for_test(
        resources: impl IntoIterator<Item = (ResourceId, IndexMap<String, Value>)>,
    ) -> Self {
        Self {
            release_values: FinalDesiredValues::for_test(resources),
        }
    }
}

/// The single CLI-to-state adapter that can unwrap a final desired capability.
/// Its contents are borrowed only for the immediately following state write.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_resource_state<S: Clone, R: ReferenceEquality>(
    resource: &ResolvedResource<S>,
    source: ResourceStateWrite<'_>,
    existing: Option<&ResourceState>,
    targets: carina_state::DependencyTargetRows<'_>,
    schema: Option<&carina_core::schema::CompiledResourceSchema>,
    desired: Option<&ReleaseWitness>,
    preferred_hashes: Option<&PersistedAttributes>,
    comparison: &ComparisonContext<'_, R>,
) -> Result<ResourceState, ResourceStateEncodingError> {
    ResourceState::from_write_with_final_desired(
        resource,
        source,
        existing,
        targets,
        schema,
        desired.map(|witness| &witness.release_values),
        preferred_hashes,
        comparison,
    )
}

/// Shared final input preparation, without configuration/state name admission.
/// Refresh consumes only this phase and cannot obtain an executable plan owner.
async fn with_final_inputs<'a, M: PostExpansionPreparationMode, E, O>(
    input: PostExpansionPlanInput<'a, E, impl ChildrenSettledFor<M>>,
    finish: impl for<'session> AsyncFnOnce(
        FinalPreparation<'a, E>,
        &'session dyn carina_core::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<O, AppError>,
) -> Result<O, AppError> {
    let (context, expansion, environment, mut warnings) = input.into_parts();
    let mut provider_warnings = Vec::new();
    let final_environment = environment.clone();
    let outcome = crate::wiring::settle_type_checks_buffered(
        carina_core::validation::deferred_types::TypeCheckSession::run_async(
            context.provider_context(),
            async |session| {
                let PostExpansionPlanEnvironment {
                    data_sources,
                    provider,
                    normalizer,
                    provider_configs,
                    remote_bindings,
                    state_file,
                    state_block_claims,
                    resolved_state_block_targets,
                    preparation_errors,
                    missing_retirements: _,
                } = environment;
                let PostExpansionPlanView { data, children } = expansion;
                children.consume();
                let PostExpansionPlanData {
                    type_warnings,
                    mut reference_preparation,
                    expanded_resources,
                    sorted_resources,
                    mut addressed,
                    mut data_source_values,
                    wait_aliases,
                    residual_deferred_for,
                    deferred_create_targets,
                } = data;
                if let Some(warnings) = warnings.as_mut() {
                    warnings.provider.extend(type_warnings);
                } else {
                    M::warning_policy().publish(|| {
                        for warning in type_warnings {
                            crate::commands::validate::print_provider_type_warning(&warning);
                        }
                    });
                }
                // awscc#251 (follow-up to #3055): data sources do not flow through
                // `into_plan_input_current_map`, so lift them explicitly at this seam.
                lift_data_source_value_enum_leaves(
                    &mut data_source_values,
                    data_sources,
                    context.schemas(),
                );

                let managed_stability = derive_managed_binding_stability(
                    expanded_resources.parsed(),
                    &sorted_resources,
                    ManagedBindingStabilityContext {
                        managed_current: &addressed.managed_current,
                        data_source_values: &data_source_values,
                        schemas: context.schemas(),
                        saved_attrs: &addressed.saved_attrs,
                        prev_explicit: &addressed.prev_explicit,
                        remote_bindings,
                        wait_aliases: &wait_aliases,
                        provider,
                        reference_preparation: &mut reference_preparation,
                        session,
                    },
                )
                .await?;
                let pre_apply_current = carina_core::resource::into_plan_input_current_map(
                    addressed.managed_current.clone(),
                    context.schemas(),
                    &sorted_resources,
                );
                let (mut resolved_views, authored_views) =
                    ResolvedResourceViews::build_pair_with_stability(
                        expanded_resources.as_pair(),
                        LivePreApplyInputs {
                            managed: &[],
                            compositions: &expanded_resources.parsed().compositions,
                            managed_current: &pre_apply_current,
                            data_source_values: &data_source_values,
                            remote_bindings: remote_bindings.as_admitted(),
                            wait_aliases: &wait_aliases,
                        },
                        &managed_stability,
                        session,
                    )?;
                // Resolve completed read inputs while retaining structural inputs for
                // deferred and blocked reads in the plan and saved plan.
                let mut data_sources_for_plan = prepare_data_sources_for_plan(
                    &data_source_values,
                    resolved_views.bindings(),
                    session,
                )?;
                let constraint_origin_resources = resolved_views
                    .paired_unresolved_resources_with_binding_sources(&authored_views);
                let mut compositions = expanded_resources.parsed().compositions.clone();
                let module_gate =
                    carina_core::executor::ModuleConstraintGate::from_live_compositions(
                        &compositions,
                    );
                let wait_bindings = expanded_resources.parsed().wait_bindings.clone();
                let preparation = if let Some(errors) = preparation_errors {
                    Err(PlanPreparationError::Plan(errors))
                } else {
                    PlanPreprocessor::new(normalizer, context)
                        .prepare(
                            &mut resolved_views,
                            &constraint_origin_resources,
                            &module_gate,
                            &mut addressed.managed_current,
                            &mut data_source_values,
                            &mut addressed.orphans,
                            provider_configs,
                            &mut data_sources_for_plan,
                            data_sources,
                        )
                        .await
                };
                match preparation {
                    Ok(()) => {}
                    Err(error) => {
                        let errors = match error {
                            PlanPreparationError::Plan(errors) => errors,
                            PlanPreparationError::Provider(error) => {
                                return Err(AppError::Provider(error));
                            }
                            PlanPreparationError::ModuleConstraint(error) => {
                                return Err(AppError::ModuleConstraint(error));
                            }
                            error @ PlanPreparationError::Knowledge { .. } => {
                                return Err(error.into());
                            }
                        };
                        let mut plan = Plan::new();
                        for error in errors.as_slice().iter().cloned() {
                            plan.add_error(error);
                        }
                        let moved_origins = addressed
                            .moved_pairs
                            .iter()
                            .map(|edge| {
                                (edge.to().as_inner().clone(), edge.from().as_inner().clone())
                            })
                            .collect();
                        let artifacts = PostExpansionArtifacts {
                            expanded_resources: PostExpansionConfiguration::for_diagnostics(
                                expanded_resources.into_configuration(),
                            ),
                            residual_deferred_for,
                            compositions,
                            data_sources: data_sources_for_plan,
                            managed_current: into_all_prior_states(
                                addressed.orphans,
                                addressed.managed_current,
                            ),
                            data_source_values,
                            moved_origins,
                            prev_explicit: addressed.prev_explicit,
                            wait_aliases,
                            resolved_wait_bindings: Vec::new(),
                        };
                        return finish(
                            FinalPreparation::Diagnostics(Box::new(PostExpansionDiagnostics::new(
                                artifacts,
                                Box::new(plan),
                                errors,
                            ))),
                            session,
                        )
                        .await;
                    }
                };

                // Anonymous identities that depend on normalized ResourceRefs become
                // concrete only here. State transfer and collision validation therefore
                // share this same addressed-state owner.
                let resolved_desired_addresses = reconcile_late_anonymous_identities(
                    context,
                    LateAnonymousIdentityInputs {
                        resources: &mut resolved_views,
                        deferred_for: expanded_resources.parsed().deferred_for_expressions(),
                        addressed: &mut addressed,
                        data_sources: &data_sources_for_plan,
                        state_file: state_file.as_ref(),
                        state_block_claims,
                        providers: provider_configs,
                        comparison_provider: provider,
                    },
                )?;
                validate_plan_time_state_block_collisions(
                    &resolved_desired_addresses,
                    &addressed.moved_pairs,
                    resolved_state_block_targets,
                    state_file,
                )?;
                let configured_missing_ids = final_environment
                    .missing_retirements
                    .map(|missing| {
                        missing
                            .ids()
                            .filter(|id| resolved_desired_addresses.can_produce(id))
                            .collect::<HashSet<_>>()
                    })
                    .unwrap_or_default();
                let resolved_desired_ids = resolved_desired_addresses.into_concrete_ids();

                let configuration = expanded_resources
                    .into_plan_configuration(&resolved_views, &data_source_values);
                let graph = resolve_post_expansion_graph(configuration, state_file.as_ref())?;
                let (expanded_resources, expanded_graph) = graph.into_parts();
                compositions = expanded_resources.parsed().compositions.clone();
                let deferred_create_targets =
                    deferred_create_targets.resolve_graph(&expanded_graph, context.schemas())?;

                let reconciled_provider_states = provider_states_for(
                    &addressed.managed_current,
                    &addressed.orphans,
                    resolved_views.resources(),
                );
                let reconciled_input_current = carina_core::resource::into_plan_input_current_map(
                    reconciled_provider_states,
                    context.schemas(),
                    resolved_views.resources(),
                );
                let stability_resources = resolved_views
                    .resources()
                    .iter()
                    .cloned()
                    .map(|resource| expanded_graph.resolve_resource(resource, context.schemas()))
                    .collect::<Result<Vec<_>, _>>()?;
                let managed_stability = reference_preparation
                    .stability(
                        &stability_resources,
                        &reconciled_input_current,
                        context.schemas(),
                        &addressed.saved_attrs,
                        &addressed.prev_explicit,
                        provider,
                    )
                    .await?
                    .value;
                resolved_views.rebuild_bindings_after_identity_reconciliation_with_stability(
                    RebuildBindingsInputs {
                        compositions: &compositions,
                        managed_current: &reconciled_input_current,
                        data_source_values: &data_source_values,
                        remote_bindings,
                        wait_aliases: &wait_aliases,
                    },
                    &managed_stability,
                );

                // Update ordering looks directives up only for Update effects. Orphan
                // directives stay paired with their typed orphan state for Delete effects.
                let directives_map = addressed
                    .projected_state(state_file.as_ref())
                    .build_directives();
                let paired_unresolved_resources = resolved_views
                    .paired_unresolved_resources_with_binding_sources(&authored_views);
                let resolved_resources = resolved_views
                    .resources()
                    .iter()
                    .cloned()
                    .zip(paired_unresolved_resources.iter().cloned())
                    .map(|(evaluated, authored)| {
                        expanded_graph.resolve_resource_with_dependency_source(
                            evaluated,
                            authored,
                            context.schemas(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let cascade_sources = resolved_views
                    .resources()
                    .iter()
                    .zip(paired_unresolved_resources.iter().cloned())
                    .map(|(canonical, authored)| {
                        CascadeSource::new(canonical, authored, &expanded_graph, context.schemas())
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let authored_data_sources = data_source_values
                    .data_sources()
                    .iter()
                    .map(|source| (&source.id, source))
                    .collect::<HashMap<_, _>>();
                let resolved_data_sources_for_plan = data_sources_for_plan
                    .iter()
                    .cloned()
                    .map(|data_source| {
                        let authored = plan_reads::configured_source_for_read(
                            &authored_data_sources,
                            &data_source.id,
                        )?;
                        Ok(expanded_graph.resolve_data_source_with_dependency_source(
                            data_source,
                            authored.clone(),
                        )?)
                    })
                    .collect::<Result<Vec<_>, AppError>>()?;
                let resolved_wait_bindings = wait_bindings
                    .iter()
                    .map(|wait| expanded_graph.resolve_wait_binding(wait))
                    .collect::<Result<Vec<_>, _>>()?;
                let parsed = expanded_resources.parsed();

                let plan_input_current = carina_core::resource::into_plan_input_current_map(
                    addressed.managed_current.clone(),
                    context.schemas(),
                    resolved_views.resources(),
                );
                let outcome_unknown_import_replacements = outcome_unknown_import_replacements(
                    &parsed.state_blocks,
                    state_file,
                    resolved_views.resources(),
                    parsed.deferred_for_expressions(),
                );
                let final_inputs =
                    carina_core::validation::admission::final_input::FinalPlanInputs::admit(
                        resolved_resources,
                        resolved_data_sources_for_plan,
                        context.schemas(),
                        resolved_views.bindings(),
                        session,
                    )?;
                finish(
                    FinalPreparation::Prepared(Box::new(PreparedFinalInputs {
                        context,
                        environment: final_environment,
                        final_inputs,
                        reference_preparation,
                        expanded_resources,
                        addressed,
                        resolved_views,
                        authored_views,
                        paired_unresolved_resources,
                        cascade_sources,
                        deferred_create_targets,
                        data_source_values,
                        data_sources_for_plan,
                        compositions,
                        residual_deferred_for,
                        wait_aliases,
                        resolved_wait_bindings,
                        plan_input_current,
                        directives_map,
                        outcome_unknown_import_replacements,
                        resolved_desired_ids,
                        configured_missing_ids,
                    })),
                    session,
                )
                .await
            },
        )
        .await,
        AppError::Validation,
        M::warning_policy(),
        warnings.as_ref().map(|_| &mut provider_warnings),
    );
    if let Some(warnings) = warnings {
        warnings.provider.extend(provider_warnings);
    }
    outcome
}

struct PreparedFinalInputs<'a, E> {
    context: &'a WiringContext,
    environment: PostExpansionPlanEnvironment<'a>,
    final_inputs: carina_core::validation::admission::final_input::FinalPlanInputs,
    reference_preparation: carina_core::references::ReferencePreparation,
    expanded_resources: PostExpansionConfiguration<E>,
    addressed: AddressedState,
    resolved_views: ResolvedResourceViews,
    authored_views: ResolvedResourceViews,
    paired_unresolved_resources: Vec<Resource>,
    cascade_sources: Vec<CascadeSource>,
    deferred_create_targets: carina_core::differ::ResolvedDeferredCreateTargets,
    data_source_values: DataSourceValues,
    data_sources_for_plan: Vec<DataSource>,
    compositions: Vec<LiveComposition>,
    residual_deferred_for: carina_core::parser::ResolvedDeferredForExpressions,
    wait_aliases: Vec<WaitAliasSpec>,
    resolved_wait_bindings: Vec<carina_core::wait::ResolvedWaitBinding>,
    plan_input_current: HashMap<ResourceId, carina_core::resource::PlanInputCurrent>,
    directives_map: HashMap<ResourceId, carina_core::resource::PersistedDirectives>,
    outcome_unknown_import_replacements:
        HashSet<carina_core::effect::OutcomeUnknownImportReplacement>,
    resolved_desired_ids: HashSet<ResolvedResourceId>,
    configured_missing_ids: HashSet<ResolvedResourceId>,
}

enum FinalPreparation<'a, E> {
    Prepared(Box<PreparedFinalInputs<'a, E>>),
    Diagnostics(Box<PostExpansionDiagnostics<PostExpansionConfiguration<E>>>),
}

/// Only plan/apply modes can cross name admission and construct a plan.
pub(super) async fn prepare_post_expansion_plan<M: PostExpansionMode, E>(
    input: PostExpansionPlanInput<'_, E, impl ChildrenSettledFor<M>>,
    row_request: RowRequest,
) -> Result<PostExpansionOutcome<M, PostExpansionConfiguration<E>>, AppError> {
    with_final_inputs::<M, E, _>(input, async |preparation, session| {
        let prepared = match preparation {
            FinalPreparation::Prepared(prepared) => prepared,
            FinalPreparation::Diagnostics(diagnostics) => {
                return Ok(PostExpansionOutcome::Diagnostics(*diagnostics));
            }
        };
        let PreparedFinalInputs {
            context,
            environment,
            final_inputs,
            mut reference_preparation,
            expanded_resources,
            addressed,
            mut resolved_views,
            authored_views,
            paired_unresolved_resources,
            cascade_sources,
            deferred_create_targets,
            data_source_values,
            data_sources_for_plan,
            compositions,
            residual_deferred_for,
            wait_aliases,
            resolved_wait_bindings,
            plan_input_current,
            directives_map,
            outcome_unknown_import_replacements,
            resolved_desired_ids,
            configured_missing_ids,
        } = *prepared;
        let PostExpansionPlanEnvironment {
            provider,
            provider_configs,
            state_file,
            state_block_claims,
            resolved_state_block_targets,
            missing_retirements,
            ..
        } = environment;
        let parsed = expanded_resources.parsed();
        let admitted_state_blocks = admit_state_block_effects(
            &parsed.state_blocks,
            resolved_views.resources(),
            parsed.deferred_for_expressions(),
            &addressed.moved_pairs,
            state_file,
        )?;
        let (final_inputs, name_override_cleanup) =
            carina_core::name_override::NameOverrideAdmitted::admit(
                final_inputs,
                &addressed.projected_state(state_file.as_ref()),
            )
            .map_err(AppError::from)?;
        let dependents = CascadeDependents::new(
            &cascade_sources,
            deferred_create_targets,
            &data_source_values,
        );
        let other_instance_matches = detect_other_instance_matches(AnonymousMoveDetectionInputs {
            ctx: context,
            comparison: provider,
            resources: resolved_views.resources(),
            data_sources: &data_sources_for_plan,
            providers: provider_configs,
            state_file: state_file.as_ref(),
            moved_pairs: &addressed.moved_pairs,
            state_block_claims,
        })?;
        let prepared = reference_preparation
            .plan_with_cascades(
                &final_inputs,
                &dependents,
                provider,
                PlanPriorStates::new(&plan_input_current, &addressed.orphans),
                &directives_map,
                context.schemas(),
                &addressed.saved_attrs,
                &addressed.prev_explicit,
                &resolved_wait_bindings,
                &outcome_unknown_import_replacements,
                &other_instance_matches,
            )
            .await?;
        let final_desired = prepare_post_expansion_inputs(final_inputs.inputs(), &prepared);
        let mut state_block_result = Ok(());
        let plan = prepared
            .value
            .try_finish(resolved_desired_ids.iter(), |plan| {
                if let Some(missing) = missing_retirements {
                    missing.add_orphan_effects(plan, &addressed.orphans, &configured_missing_ids);
                }
                add_deposed_delete_effects(plan, state_file, &addressed.moved_pairs);
                plan.block_deletes_on_prior_consumer_updates(
                    &directives_map,
                    &resolved_wait_bindings,
                    &carina_core::effect::MoveProjection::from(&addressed.moved_pairs),
                );
                resolved_views.apply_plan_stability(&plan_input_current, plan, context.schemas());

                // State blocks run after differ/deposed identifier errors so `removed`
                // remains the explicit recovery that can suppress those diagnostics.
                state_block_result = add_state_block_effects(
                    plan,
                    &admitted_state_blocks,
                    state_file,
                    resolved_views.resources(),
                    StateBlockEvaluationContext {
                        removed: &resolved_state_block_targets.removed_from,
                        bindings: resolved_views.bindings(),
                        session,
                    },
                );
            })?;
        state_block_result?;

        let moved_origins = addressed
            .moved_pairs
            .iter()
            .map(|edge| (edge.to().as_inner().clone(), edge.from().as_inner().clone()))
            .collect();
        let prev_explicit = addressed.prev_explicit;
        let managed_current = into_all_prior_states(addressed.orphans, addressed.managed_current);
        let input_sources = resolved_views
            .resources()
            .iter()
            .zip(paired_unresolved_resources.iter().cloned())
            .map(|(canonical, authored)| UnresolvedResource::paired(canonical, authored))
            .collect::<Vec<_>>();
        let input_types = carina_core::input_rules::InputTypeContext::for_plan(
            &input_sources,
            &data_sources_for_plan,
            carina_core::input_rules::InputCompositions::Live(&compositions),
            &wait_aliases,
            provider_configs,
            context.schemas(),
            plan.effects().iter().map(|effect| effect.resource_id()),
        )?
        .with_provider_context(context.provider_context());
        let reader_saved_attrs = state_file
            .as_ref()
            .map(|state| state.build_saved_attrs())
            .unwrap_or_default()
            .lift(context.schemas());
        let readers = carina_core::live_readers::LiveReaders::new(
            &state_file
                .as_ref()
                .map(|state| state.planning_rows())
                .unwrap_or_default(),
            managed_current
                .iter()
                .filter_map(|(id, current)| match current {
                    Current::Present(present) => Some((id, present.state())),
                    Current::Absent(_)
                    | Current::CreateInFlight(_)
                    | Current::CreateOutcomeUnknown(_)
                    | Current::MissingIdentifier(_) => None,
                }),
            missing_retirements
                .into_iter()
                .flat_map(MissingStateRetirements::confirmed_missing_readers),
            final_inputs.inputs().resources(),
            &input_sources,
            &reader_saved_attrs,
            context.schemas(),
            &plan,
        );
        let outcome = prepare_plan_outcome(
            plan,
            prepared.references,
            &mut reference_preparation,
            row_request,
            &managed_current,
            &data_source_values,
            state_file,
            context.schemas(),
            &input_types,
            &readers,
            &prev_explicit,
            provider,
        )
        .await?;
        let artifacts = PostExpansionArtifacts {
            expanded_resources,
            residual_deferred_for,
            compositions,
            data_sources: data_sources_for_plan,
            managed_current,
            data_source_values,
            moved_origins,
            prev_explicit,
            wait_aliases,
            resolved_wait_bindings,
        };
        let plan = match outcome {
            PlanOutcome::Planned(plan) => plan,
            PlanOutcome::Diagnostics(DiagnosticPlan { plan, errors }) => {
                return Ok(PostExpansionOutcome::Diagnostics(
                    PostExpansionDiagnostics::new(artifacts, plan, errors),
                ));
            }
        };
        let resources = M::build_resources(PostExpansionResourceInputs {
            resource_views: &resolved_views,
            unresolved_resource_views: &authored_views,
            resolved: final_inputs.into_inputs().into_resources(),
            name_override_cleanup,
            final_desired,
            paired_unresolved: paired_unresolved_resources,
        });

        Ok(PostExpansionOutcome::Planned(PostExpansionPlan {
            plan,
            artifacts,
            resources,
        }))
    })
    .await
}

/// Refresh prepares comparison evidence for state hashing without E2 admission
/// or lifecycle planning. It never obtains an admitted name owner or cleanup set.
pub(super) async fn prepare_refresh_desired<E>(
    input: PostExpansionPlanInput<'_, E, impl ChildrenSettledFor<RefreshDesiredMode>>,
) -> Result<ReleaseWitness, AppError> {
    with_final_inputs::<RefreshDesiredMode, E, _>(input, async |preparation, _session| {
        let prepared = match preparation {
            FinalPreparation::Prepared(prepared) => prepared,
            FinalPreparation::Diagnostics(_) => {
                return Err(AppError::Validation(
                    "Final desired inputs unavailable for state refresh".into(),
                ));
            }
        };
        let PreparedFinalInputs {
            final_inputs,
            mut reference_preparation,
            plan_input_current,
            addressed,
            context,
            environment,
            ..
        } = *prepared;
        let comparison = reference_preparation
            .stability(
                final_inputs.resources(),
                &plan_input_current,
                context.schemas(),
                &addressed.saved_attrs,
                &addressed.prev_explicit,
                environment.provider,
            )
            .await?;
        Ok(prepare_post_expansion_inputs(&final_inputs, &comparison))
    })
    .await
}

/// The sole release transition requires validated final inputs and completed
/// comparison evidence. Both planning and read-only refresh must cross it.
fn prepare_post_expansion_inputs<T>(
    inputs: &carina_core::validation::admission::final_input::FinalPlanInputs,
    comparison: &carina_core::references::PreparedComparison<T>,
) -> ReleaseWitness {
    ReleaseWitness {
        release_values: inputs.desired_values(&comparison.references),
    }
}

#[cfg(test)]
mod tests;
