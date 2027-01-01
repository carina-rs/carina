//! Dependency computation and parallel effect execution.

#[cfg(test)]
use crate::provider::Provider;
use crate::provider_call_time::{ProviderCallTime, measure};
#[cfg(test)]
use crate::resource::ResolvedResourceId;
use std::collections::{BTreeSet, HashMap, HashSet};
use tokio::time::Instant;

use crate::effect::Effect;
#[cfg(test)]
use crate::effect::deps::UnresolvedResource;
use crate::provider::{AppliedIdentifier, HostProvider, ProviderRouter};
use crate::resource::{ResourceId, ResourceIdentity};
use crate::shutdown::{CleanupInterrupted, LoopShutdownPhase, LoopStep, ShutdownToken};

use super::basic::{
    BasicEffectCompletion, BasicEffectCtx, ExecutionState, PreparedBasicRequest,
    count_actionable_effects, execute_basic_effect, prepare_basic_request, process_basic_result,
    refresh_pending_states, resolve_data_source,
};
use super::deferred_dispatch::{
    DeferredAnonymousIdentityGuard, DeferredChildAction, DeferredMaterialization, PureMetaCtx,
    execute_deferred_takeover,
};
use super::import::{ImportOutcome, execute_import_timed};
use super::input_discharge::ExecutionInputChecks;
use super::provider_ready::ProviderPreparationContext;
use super::replace::SingleEffectResult;
use super::scheduler::PreparationNodes;
use super::scheduler::{
    self, FailureView, PureMetaOutcome, SchedulerDeps, dependency_failed_reason,
    failure_display_name, try_dispatch_pure_meta, wait_dependency_failed_reason,
};
use super::wait::{
    SKIP_REASON_CANCELLED, WaitAwareInFlight, WaitEffectRef, WaitOutcome, WaitSignal,
    count_effectively_undispatched, resolve_wait_identifier, unsatisfiable_reason_message,
    wait_failure,
};
use super::{
    Applied, DependencyCycle, EffectEndpoint, EffectFailureKind, ExecutionAccumulator,
    ExecutionEvent, ExecutionObserver, ExecutionResult, FailureEventContext, ProgressCounter,
    RuntimeExecutionInput, record_effect_failure, unresolved_data_source_inputs,
};
#[cfg(test)]
use super::{ExecutionInput, ProviderCheckInputs};

pub(super) fn is_runtime_dispatchable<S: Clone>(
    effect: &Effect<S>,
    data_source_values: &crate::data_source_value::ExecutableDataSourceValues<S>,
) -> bool {
    is_deferred_read(effect, data_source_values)
        || (!matches!(effect, Effect::Read { .. })
            && (!effect.is_state_operation() || effect.is_scheduler_meta()))
}

pub(super) fn is_runtime_noop<S: Clone>(
    effect: &Effect<S>,
    data_source_values: &crate::data_source_value::ExecutableDataSourceValues<S>,
) -> bool {
    match effect {
        Effect::Read { .. } => !is_deferred_read(effect, data_source_values),
        Effect::Remove { .. } | Effect::Move(_) | Effect::ReleaseListKeys { .. } => true,
        Effect::Create(_)
        | Effect::ResumeCreate { .. }
        | Effect::Update { .. }
        | Effect::Import { .. }
        | Effect::Delete { .. }
        | Effect::Wait { .. }
        | Effect::DeferredCreate(_)
        | Effect::DeferredReplace(_) => false,
    }
}

fn count_runtime_effects<S: Clone>(
    effects: &[Effect<S>],
    data_source_values: &crate::data_source_value::ExecutableDataSourceValues<S>,
) -> usize {
    count_actionable_effects(effects)
        + effects
            .iter()
            .filter(|effect| is_deferred_read(effect, data_source_values))
            .count()
}

fn is_deferred_read<S: Clone>(
    effect: &Effect<S>,
    data_source_values: &crate::data_source_value::ExecutableDataSourceValues<S>,
) -> bool {
    matches!(effect, Effect::Read { resource } if data_source_values.deferred_read_slot(&resource.id).is_some())
}

fn format_unresolved_read_inputs(unresolved: &[super::UnresolvedDataSourceInput]) -> String {
    unresolved
        .iter()
        .map(|input| {
            let refs = input.diagnostic_references().join(", ");
            format!("{} -> {}", input.attribute, refs)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
pub(super) fn build_dependency_levels(
    effects: &[Effect],
    unresolved_resources: &HashMap<ResolvedResourceId, UnresolvedResource>,
) -> Vec<Vec<usize>> {
    let deps_of = crate::effect::deps::build_effect_dependency_analysis(
        effects,
        unresolved_resources.keys(),
        crate::effect::deps::ScheduleInputs::Apply(
            &crate::effect::deps::ApplyGraphInputs::before_reads(),
        ),
    )
    .expect("dependency analysis must resolve")
    .into_deps_of();

    // Assign levels: each effect's level is max(deps' levels) + 1, or 0 if no deps
    let mut levels: HashMap<usize, usize> = HashMap::new();
    let mut assigned = HashSet::new();

    // Iteratively assign levels (handle forward references)
    loop {
        let mut progress = false;
        for idx in 0..effects.len() {
            if assigned.contains(&idx) {
                continue;
            }
            let deps = &deps_of[&idx];
            if deps.iter().all(|d| assigned.contains(d)) {
                let level = deps.iter().map(|d| levels[d] + 1).max().unwrap_or(0);
                levels.insert(idx, level);
                assigned.insert(idx);
                progress = true;
            }
        }
        if !progress {
            // Remaining effects (cycles or Read) get assigned to level 0
            for idx in 0..effects.len() {
                if !assigned.contains(&idx) {
                    levels.insert(idx, 0);
                    assigned.insert(idx);
                }
            }
            break;
        }
        if assigned.len() == effects.len() {
            break;
        }
    }

    // Group by level
    let max_level = levels.values().copied().max().unwrap_or(0);
    let mut result: Vec<Vec<usize>> = vec![Vec::new(); max_level + 1];
    #[allow(clippy::iter_over_hash_type)]
    // sorted immediately after: test dependency levels sort effect indices within each group
    for (idx, &level) in &levels {
        result[level].push(*idx);
    }

    // Sort indices within each level for deterministic ordering
    for group in &mut result {
        group.sort();
    }

    result
}

pub(crate) fn dependency_cycle_components(
    deps_of: &HashMap<usize, BTreeSet<usize>>,
    remaining: &HashSet<usize>,
) -> Vec<Vec<usize>> {
    fn visit(
        node: usize,
        graph: &HashMap<usize, BTreeSet<usize>>,
        allowed: &HashSet<usize>,
        visited: &mut HashSet<usize>,
        order: &mut Vec<usize>,
    ) {
        let mut pending = vec![(node, false)];
        while let Some((node, exiting)) = pending.pop() {
            if exiting {
                order.push(node);
            } else if visited.insert(node) {
                pending.push((node, true));
                pending.extend(
                    graph
                        .get(&node)
                        .into_iter()
                        .flatten()
                        .rev()
                        .filter(|neighbor| allowed.contains(neighbor))
                        .map(|&neighbor| (neighbor, false)),
                );
            }
        }
    }

    fn collect(
        node: usize,
        reverse: &HashMap<usize, Vec<usize>>,
        visited: &mut HashSet<usize>,
        component: &mut Vec<usize>,
    ) {
        let mut pending = vec![node];
        while let Some(node) = pending.pop() {
            if visited.insert(node) {
                component.push(node);
                if let Some(neighbors) = reverse.get(&node) {
                    pending.extend(neighbors.iter().rev().copied());
                }
            }
        }
    }

    let mut order = Vec::new();
    let mut visited = HashSet::new();
    let mut nodes = remaining.iter().copied().collect::<Vec<_>>();
    nodes.sort_unstable();
    for node in nodes {
        visit(node, deps_of, remaining, &mut visited, &mut order);
    }

    let mut reverse: HashMap<usize, Vec<usize>> = HashMap::new();
    #[allow(clippy::iter_over_hash_type)]
    // sorted immediately after: reverse adjacency lists are sorted before SCC traversal
    for (&node, dependencies) in deps_of {
        if !remaining.contains(&node) {
            continue;
        }
        for &dependency in dependencies {
            if remaining.contains(&dependency) {
                reverse.entry(dependency).or_default().push(node);
            }
        }
    }
    #[allow(clippy::iter_over_hash_type)]
    // keyed rebuild: reverse adjacency lists are independently sorted
    for neighbors in reverse.values_mut() {
        neighbors.sort_unstable();
    }

    visited.clear();
    let mut cycles = Vec::new();
    for node in order.into_iter().rev() {
        if visited.contains(&node) {
            continue;
        }
        let mut component = Vec::new();
        collect(node, &reverse, &mut visited, &mut component);
        component.sort_unstable();
        let self_cycle = component.len() == 1
            && deps_of
                .get(&component[0])
                .is_some_and(|dependencies| dependencies.contains(&component[0]));
        if component.len() > 1 || self_cycle {
            cycles.push(component);
        }
    }
    cycles.sort_by_key(|component| component[0]);
    cycles
}

fn reachable_cycle(
    start: usize,
    deps_of: &HashMap<usize, BTreeSet<usize>>,
    cycles: &[(HashSet<usize>, std::sync::Arc<DependencyCycle>)],
    completed: &HashSet<usize>,
) -> Option<std::sync::Arc<DependencyCycle>> {
    let mut pending = vec![start];
    let mut visited = HashSet::new();
    while let Some(node) = pending.pop() {
        if completed.contains(&node) || !visited.insert(node) {
            continue;
        }
        if let Some((_, cycle)) = cycles.iter().find(|(members, _)| members.contains(&node)) {
            return Some(std::sync::Arc::clone(cycle));
        }
        if let Some(dependencies) = deps_of.get(&node) {
            let mut dependencies = dependencies.iter().copied().collect::<Vec<_>>();
            dependencies.sort_unstable_by(|left, right| right.cmp(left));
            pending.extend(dependencies);
        }
    }
    None
}

/// Classify a stalled scheduling graph for both apply and destroy drivers.
pub fn classify_stalled_effects<S>(
    effects: &[Effect<S>],
    deps_of: &HashMap<usize, BTreeSet<usize>>,
    remaining: &HashSet<usize>,
    completed: &HashSet<usize>,
) -> Vec<(usize, EffectFailureKind)> {
    let cycles = dependency_cycle_components(deps_of, remaining)
        .into_iter()
        .map(|indices| {
            let members = indices
                .iter()
                .map(|&idx| EffectEndpoint::from_effect(&effects[idx]))
                .collect();
            (
                indices.into_iter().collect::<HashSet<_>>(),
                std::sync::Arc::new(DependencyCycle::new(members)),
            )
        })
        .collect::<Vec<_>>();
    let mut indices = remaining.iter().copied().collect::<Vec<_>>();
    indices.sort_unstable();
    let mut failures = indices
        .into_iter()
        .map(|idx| {
            let Some(cycle) = reachable_cycle(idx, deps_of, &cycles, completed) else {
                let mut dependencies = deps_of
                    .get(&idx)
                    .into_iter()
                    .flatten()
                    .filter(|dependency| !completed.contains(dependency))
                    .copied()
                    .collect::<Vec<_>>();
                dependencies.sort_unstable();
                let waiting_on = dependencies
                    .into_iter()
                    .map(|index| match effects.get(index) {
                        Some(effect) => super::UnsatisfiedDependency::Effect(
                            EffectEndpoint::from_effect(effect),
                        ),
                        None => super::UnsatisfiedDependency::MissingEffect { index },
                    })
                    .collect();
                return (idx, EffectFailureKind::NoProgress { waiting_on });
            };
            let owns_cycle = cycles.iter().any(|(members, candidate)| {
                std::sync::Arc::ptr_eq(candidate, &cycle)
                    && members.iter().min().copied() == Some(idx)
            });
            let kind = if owns_cycle {
                EffectFailureKind::DependencyCycle { cycle }
            } else {
                EffectFailureKind::BlockedByDependencyCycle { cycle }
            };
            (idx, kind)
        })
        .collect::<Vec<_>>();
    // A blocked effect may precede the SCC owner in plan order. Render every
    // cycle once before emitting the short references to it.
    failures.sort_by_key(|(idx, kind)| {
        (
            !matches!(kind, EffectFailureKind::DependencyCycle { .. }),
            *idx,
        )
    });
    failures
}

pub(super) async fn execute_effects_sequential<
    S: Clone + crate::resource::AnonymousIdentityModuleSource,
>(
    provider: &dyn HostProvider,
    comparison_provider: &ProviderRouter,
    input: &mut RuntimeExecutionInput<'_, S>,
    observer: &dyn ExecutionObserver<S>,
    shutdown: &ShutdownToken,
) -> (ExecutionResult<S>, bool) {
    let result = ExecutionResult {
        success_count: input.precompleted_success_count,
        failures: super::FailureSink::default(),
        mutation_mark: None,
        partial_count: 0,
        partial_diagnostics: Vec::new(),
        skip_count: 0,
        interrupted_count: 0,
        applied_states: HashMap::new(),
        runtime_synthesized_resources: Vec::new(),
        replacement_writeback: Vec::new(),
        successfully_deleted: HashSet::new(),
        recovery_reads: HashMap::new(),
        managed_current: std::mem::take(&mut input.managed_current),
        data_source_values: input.data_source_values.clone(),
        bindings: std::mem::take(&mut input.bindings),
        failed_refreshes: HashSet::new(),
        sent_updates: HashSet::new(),
    };
    let (mut accumulated, wait_identifiers) = ExecutionAccumulator::new(result);
    if input.precompleted_success_count > 0 {
        accumulated.mark_dirty();
    }
    let mut pending_refreshes: HashMap<ResourceId, AppliedIdentifier> = HashMap::new();
    let mut runtime_authored_resource_ids: HashSet<ResourceId> = HashSet::new();
    let module_gate = input.compositions.module_constraint_gate();
    let type_checks = input.type_checks;

    let admitted = input.plan.schedule(&accumulated.result().managed_current);
    accumulated.record_replacement_metadata(&admitted);
    let (mut admitted, _, source_effect_indices) = admitted.expand_deferred_replacements();
    let mut effects = admitted.effects().to_vec();
    let mut materialization_requirements = crate::replacement::create_first_requirements(&effects);
    let progress = ProgressCounter::new(count_runtime_effects(&effects, &input.data_source_values));
    let mut input_checks = match ExecutionInputChecks::for_plan(
        std::mem::take(&mut input.input_checks),
        &admitted,
        &source_effect_indices,
    ) {
        Ok(checks) => checks,
        Err(error) => {
            accumulated.mutate(|result| {
                result.failures.record(
                    observer,
                    super::FailureReport::InputChecks(super::ReportedError::new(error)),
                )
            });
            return (accumulated.finish(&input.checkpoint_sink), false);
        }
    };
    let mut prepared_requests: HashMap<usize, PreparedBasicRequest> = HashMap::new();
    let mut prepared_cohorts: HashMap<usize, super::input_discharge::PreparedCohort<S>> =
        HashMap::new();
    let mut pending_missing_targets = HashMap::new();
    let mut attempted_takeovers = HashSet::new();
    let mut failed_takeover_gates = HashSet::new();

    let empty_resource_origins = HashMap::new();
    let resource_origins = input
        .provider_check_inputs
        .resource_origins()
        .unwrap_or(&empty_resource_origins);
    let mut desired_ids = resource_origins
        .keys()
        .map(|id| id.as_inner().clone())
        .collect::<HashSet<_>>();
    // Include desired identities from the executable schedule when checking
    // anonymous deferred children for collisions.
    for effect in &effects {
        if matches!(
            effect,
            Effect::Read { .. }
                | Effect::Create(_)
                | Effect::ResumeCreate { .. }
                | Effect::Update { .. }
                | Effect::Import { .. }
                | Effect::Move(_)
                | Effect::Wait { .. }
        ) {
            desired_ids.insert(effect.resource_id().clone());
        }
    }
    let current_ids = accumulated
        .result()
        .managed_current
        .keys()
        .cloned()
        .collect::<HashSet<_>>();
    let absorbed_current_ids = effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::DeferredReplace(payload)
                if matches!(
                    payload.template.target(),
                    crate::parser::DeferredForTarget::Unbound { .. }
                ) =>
            {
                Some(payload.deletes.iter())
            }
            _ => None,
        })
        .flatten()
        .map(|delete| delete.id.as_inner().clone())
        .collect();
    let mut anonymous_identity_guard =
        DeferredAnonymousIdentityGuard::new(desired_ids, current_ids, absorbed_current_ids);
    let SchedulerDeps {
        mut deps_of,
        unresolved: scheduler_dependency_errors,
        preparation,
    } = scheduler::build_scheduler_deps(
        &admitted,
        resource_origins.keys(),
        input.data_source_values.apply_graph_inputs(),
    );

    let mut preparation_nodes = PreparationNodes::install(&mut effects, &input_checks);
    preparation_nodes.dependencies(&preparation, &mut deps_of);

    // Build effect index -> binding name mapping for resolving dependency names
    let mut idx_to_binding: HashMap<usize, String> = effects
        .iter()
        .enumerate()
        .filter(|(idx, _)| preparation_nodes.write(*idx).is_none())
        .filter_map(|(idx, effect)| failure_display_name(effect).map(|b| (idx, b)))
        .collect();

    // Track which effect indices have completed (successfully or not)
    let mut completed_indices: HashSet<usize> = HashSet::new();
    // Track effect indices whose failure should poison direct scheduler dependents.
    let mut failed_indices: HashSet<usize> = HashSet::new();
    // Track which effect indices have been dispatched (spawned or skipped)
    let mut dispatched: HashSet<usize> = HashSet::new();

    for dependency in scheduler_dependency_errors {
        let idx = dependency.effect_index();
        progress.emit_terminal(|progress| {
            record_effect_failure(
                &mut accumulated,
                observer,
                &effects[idx],
                EffectFailureKind::MissingDependency {
                    identity: dependency.id().identity().clone(),
                },
                FailureEventContext {
                    recovery: None,
                    duration: ProviderCallTime::not_called(),
                    progress,
                },
            );
        });
        completed_indices.insert(idx);
        failed_indices.insert(idx);
        dispatched.insert(idx);
    }
    accumulated.publish_if_dirty(&input.checkpoint_sink);
    // All actionable effect indices (excluding Read and state operations)
    let mut actionable_indices: Vec<usize> = (0..effects.len())
        .filter(|&idx| is_runtime_dispatchable(&effects[idx], &input.data_source_values))
        .collect();

    // Mark pre-apply Read and plain state operation effects as completed
    // (they are no-ops in the executor).
    // DeferredCreate is state-only for progress/provider purposes, but it is a scheduler
    // dispatch point that materializes dynamic Create effects.
    for (idx, effect) in effects.iter().enumerate() {
        if is_runtime_noop(effect, &input.data_source_values) {
            completed_indices.insert(idx);
            dispatched.insert(idx);
        }
    }

    let mut in_flight: WaitAwareInFlight<'_, SingleEffectResult<'_, S>, S> =
        WaitAwareInFlight::new();
    let mut cancelled = false;
    let cleanup_loop = shutdown.cleanup_aware_loop();

    'execution: loop {
        if in_flight.is_empty() && pending_refreshes.is_empty() {
            accumulated.settle(provider.mutation_log());
        }
        let undispatched_at_loop_start = actionable_indices
            .iter()
            .filter(|&&idx| !dispatched.contains(&idx))
            .count();
        let cleanup_wait = match cleanup_loop.step() {
            LoopStep::Continue(wait) => wait,
            LoopStep::Abandon => {
                cancelled = true;
                break 'execution;
            }
        };
        match cleanup_wait.phase() {
            LoopShutdownPhase::Graceful
                if !cancelled && (undispatched_at_loop_start > 0 || !in_flight.is_empty()) =>
            {
                cancelled = true;
                in_flight.signal_in_flight_waits();
            }
            LoopShutdownPhase::Running | LoopShutdownPhase::Graceful => {}
        }

        // Find newly ready effects: all deps completed and not yet dispatched
        let mut newly_ready: Vec<usize> = Vec::new();
        if !cancelled {
            for &idx in &actionable_indices {
                if dispatched.contains(&idx) {
                    continue;
                }
                let deps = &deps_of[&idx];
                if deps.iter().all(|d| completed_indices.contains(d)) {
                    newly_ready.push(idx);
                }
            }
            // Sort for deterministic ordering
            newly_ready.sort();
        }

        // Emit Waiting events for effects that have unmet dependencies
        if !cancelled {
            for &idx in &actionable_indices {
                if dispatched.contains(&idx) || newly_ready.contains(&idx) {
                    continue;
                }
                let deps = &deps_of[&idx];
                let pending: Vec<String> = deps
                    .iter()
                    .filter(|d| !completed_indices.contains(d))
                    .filter_map(|d| idx_to_binding.get(d).cloned())
                    .collect();
                if !pending.is_empty() {
                    // Emit on every iteration to update the pending dependency list
                    observer.on_event(&ExecutionEvent::Waiting {
                        effect: &effects[idx],
                        pending_dependencies: pending,
                    });
                }
            }
        }

        let available = input.parallelism.get().saturating_sub(in_flight.len());
        newly_ready.truncate(available);

        // Process newly ready effects: skip those with failed deps, spawn the rest
        let mut completed_synchronous_dispatch = false;
        let mut failure_view = FailureView::new(&effects, &deps_of, &failed_indices);
        for idx in newly_ready {
            dispatched.insert(idx);
            let effect = effects[idx].clone();

            if let Some(write) = preparation_nodes.write(idx)
                && dispatched.contains(&write)
            {
                completed_indices.insert(idx);
                if failed_indices.contains(&write) {
                    failed_indices.insert(idx);
                    failure_view.record_failure(idx);
                }
                completed_synchronous_dispatch = true;
                continue;
            }

            if let Some(failed_dep) = failure_view.find_failed_dependency(idx) {
                let reason = if effect.is_wait() {
                    wait_dependency_failed_reason(&failed_dep)
                } else {
                    dependency_failed_reason(&failed_dep)
                };
                let emit = |progress: &super::ProgressInfo| {
                    observer.on_event(&ExecutionEvent::EffectSkipped {
                        effect: &effect,
                        reason: &reason,
                        progress,
                    });
                };
                if effect.is_scheduler_meta() {
                    progress.emit_without_number(emit);
                } else {
                    progress.emit_terminal(emit);
                }
                accumulated.mutate(|result| result.skip_count += 1);
                failed_indices.insert(idx);
                failure_view.record_failure(idx);
                completed_indices.insert(idx);
                if let Some(write) = preparation_nodes.write(idx) {
                    failed_indices.insert(write);
                    failure_view.record_failure(write);
                    completed_indices.insert(write);
                    dispatched.insert(write);
                }
                completed_synchronous_dispatch = true;
                continue;
            }

            let ready = preparation_nodes.schedule_index(idx).map(|source| {
                super::scheduler::release_ready_effect_mapped(
                    &admitted,
                    source,
                    idx,
                    &completed_indices,
                    &failure_view,
                )
                .expect("newly ready endpoints have completed prerequisites")
                .expect("dependency failure was handled above")
            });

            let ordinary_old = preparation_nodes
                .schedule_index(idx)
                .into_iter()
                .flat_map(|source| admitted.deferred_delete_candidates(source))
                .filter_map(|index| {
                    admitted.effects()[index].to_delete_payload(|instance| {
                        input
                            .plan
                            .previous_delete_attributes(instance)
                            .or_else(|| {
                                if !instance.generation().is_current() {
                                    return None;
                                }
                                accumulated
                                    .result()
                                    .managed_current
                                    .get(instance.id())
                                    .and_then(|current| match current {
                                        crate::resource::Current::Present(present)
                                            if present.identifier().as_str()
                                                == instance.identifier() =>
                                        {
                                            Some(present.state().to_snapshot().attributes)
                                        }
                                        _ => None,
                                    })
                            })
                            .unwrap_or_default()
                    })
                })
                .collect::<Vec<_>>();
            let dispatch_ctx = PureMetaCtx {
                existing: &admitted,
                ordinary_old: &ordinary_old,
                requirements: &materialization_requirements,
                identity_inputs: super::deferred_dispatch::DeferredIdentityInputs {
                    provider_configs: input.provider_configs.as_provider_configs(),
                    factories: input.factories,
                    schemas: input.schemas,
                    type_checks,
                },
            };
            let (meta, prepared) = if let Some(cohort) = prepared_cohorts.remove(&idx) {
                let (children, requests, _) = cohort.into_parts();
                let missing = pending_missing_targets.remove(&idx).unwrap_or_default();
                (
                    PureMetaOutcome::Materialized(DeferredMaterialization {
                        admitted: children,
                        takeovers: Vec::new(),
                        missing,
                    }),
                    Some(requests),
                )
            } else {
                (
                    try_dispatch_pure_meta(&effect, &accumulated.result().bindings, &dispatch_ctx),
                    None,
                )
            };
            let was_prepared = prepared.is_some();
            match meta {
                PureMetaOutcome::NotPureMeta => {}
                PureMetaOutcome::Failed(failure) => {
                    progress.emit_without_number(|progress| {
                        record_effect_failure(
                            &mut accumulated,
                            observer,
                            &effect,
                            EffectFailureKind::deferred(failure),
                            FailureEventContext {
                                recovery: None,
                                duration: ProviderCallTime::not_called(),
                                progress,
                            },
                        );
                    });
                    failed_indices.insert(idx);
                    completed_indices.insert(idx);
                    completed_synchronous_dispatch = true;
                    break;
                }
                PureMetaOutcome::Materialized(materialized) => {
                    let DeferredMaterialization {
                        admitted: combined,
                        takeovers,
                        missing,
                    } = materialized;
                    let child_offset = admitted.effects().len();
                    let template = match &effect {
                        Effect::DeferredCreate(payload) => payload.template.as_ref(),
                        Effect::DeferredReplace(payload) => payload.template.as_ref(),
                        _ => unreachable!("pure meta materialization has a deferred template"),
                    };
                    if !was_prepared
                        && let Err(error) =
                            anonymous_identity_guard.admit(template, &combined, child_offset)
                    {
                        progress.emit_without_number(|progress| {
                            record_effect_failure(
                                &mut accumulated,
                                observer,
                                &effect,
                                EffectFailureKind::deferred(error),
                                FailureEventContext {
                                    recovery: None,
                                    duration: ProviderCallTime::not_called(),
                                    progress,
                                },
                            );
                        });
                        failed_indices.insert(idx);
                        completed_indices.insert(idx);
                        completed_synchronous_dispatch = true;
                        break;
                    }
                    if let Some(takeover) = takeovers
                        .into_iter()
                        .find(|action| !attempted_takeovers.contains(&action.resource().id))
                    {
                        // Run reads through the ordinary in-flight queue. Re-enter
                        // expansion afterwards against the current admitted schedule,
                        // rather than retaining a stale copy while other gates expand.
                        let bindings = accumulated.result().bindings.clone();
                        let current = accumulated.result().managed_current.clone();
                        let progress = &progress;
                        progress.add_total(1);
                        in_flight.push_non_wait(idx, move |start| async move {
                            let mut started =
                                start.emit_started(observer, &takeover.effect(), progress);
                            let (outcome, duration) = execute_deferred_takeover(
                                &takeover,
                                &bindings,
                                &current,
                                provider,
                                shutdown,
                                type_checks,
                                |identifier| started.import_reading(identifier),
                            )
                            .await;
                            (
                                idx,
                                SingleEffectResult::Takeover {
                                    started,
                                    action: Box::new(takeover),
                                    outcome,
                                    duration,
                                },
                            )
                        });
                        continue;
                    }
                    if input_checks.needs_cohort_preparation(idx) {
                        pending_missing_targets.insert(idx, missing);
                        let deletes = combined
                            .input_replacement_sites()
                            .into_iter()
                            .filter(|(write, _, _)| *write >= child_offset)
                            .flat_map(|(_, deletes, _)| deletes)
                            .map(|delete| preparation_nodes.runtime_index(delete));
                        input_checks.bind_materialized_deletes(idx, deletes);
                        let check = input_checks.take_write(idx);
                        let snapshot = accumulated.result().bindings.clone();
                        let module_gate = &module_gate;
                        let configs = input.provider_configs;
                        let normalizer = input.normalizer;
                        let schemas = input.schemas;
                        in_flight.push_non_wait(idx, move |_start| async move {
                            let context = ProviderPreparationContext::new(
                                &snapshot,
                                module_gate,
                                configs,
                                normalizer,
                                schemas,
                                type_checks,
                            );
                            let outcome = match check {
                                Ok(check) => {
                                    super::input_discharge::prepare_cohort(
                                        check,
                                        combined,
                                        child_offset,
                                        &context,
                                    )
                                    .await
                                }
                                Err(failure) => Err(failure),
                            };
                            (idx, SingleEffectResult::Materialized { outcome })
                        });
                        continue;
                    }
                    drop(failure_view);
                    for failure in missing {
                        progress.emit_without_number(|progress| {
                            record_effect_failure(
                                &mut accumulated,
                                observer,
                                &effect,
                                EffectFailureKind::deferred(failure),
                                FailureEventContext {
                                    recovery: None,
                                    duration: ProviderCallTime::not_called(),
                                    progress,
                                },
                            );
                        });
                        failed_indices.insert(idx);
                    }
                    if failed_takeover_gates.remove(&idx) {
                        failed_indices.insert(idx);
                    }
                    accumulated.record_replacement_metadata(&combined);
                    if combined.effects().len() > child_offset {
                        progress.add_total(count_actionable_effects(
                            &combined.effects()[child_offset..],
                        ));
                        preparation_nodes.synchronize(&mut effects, &combined);
                        for index in child_offset..combined.effects().len() {
                            let child_idx = preparation_nodes.runtime_index(index);
                            let child = &effects[child_idx];
                            if let Effect::Create(resource) = child {
                                runtime_authored_resource_ids.insert(resource.id.clone());
                                accumulated.mutate(|result| {
                                    result.runtime_synthesized_resources.push(resource.clone())
                                });
                            }
                            if let Some(binding) = failure_display_name(child) {
                                idx_to_binding.insert(child_idx, binding);
                            }
                            actionable_indices.push(child_idx);
                        }
                        for (index, request) in prepared.unwrap_or_default() {
                            let child_idx = preparation_nodes.runtime_index(index);
                            input_checks.register_prepared_child(child_idx);
                            prepared_requests.insert(child_idx, request);
                        }
                        admitted = admitted.with_materialized(combined);
                        materialization_requirements =
                            crate::replacement::create_first_requirements(&effects);
                        let rebuilt = preparation_nodes.rebuild(
                            &effects,
                            &admitted,
                            resource_origins.keys(),
                            input.data_source_values.apply_graph_inputs(),
                        );
                        deps_of = rebuilt.deps_of;
                        for dependency in rebuilt.unresolved {
                            let failed_idx = dependency.effect_index();
                            if !dispatched.insert(failed_idx) {
                                continue;
                            }
                            progress.emit_terminal(|progress| {
                                record_effect_failure(
                                    &mut accumulated,
                                    observer,
                                    &effects[failed_idx],
                                    EffectFailureKind::MissingDependency {
                                        identity: dependency.id().identity().clone(),
                                    },
                                    FailureEventContext {
                                        recovery: None,
                                        duration: ProviderCallTime::not_called(),
                                        progress,
                                    },
                                );
                            });
                            completed_indices.insert(failed_idx);
                            failed_indices.insert(failed_idx);
                        }
                    }
                    completed_indices.insert(idx);
                    completed_synchronous_dispatch = true;
                    break;
                }
            }

            // Snapshot bindings for this effect's resolution.
            let binding_snapshot = accumulated.result().bindings.clone();
            let wait_identifiers = wait_identifiers.clone();
            let sent_updates = accumulated.sent_updates.clone();
            let provider_check_inputs = &input.provider_check_inputs;
            let runtime_authored = runtime_authored_resource_ids.contains(effect.resource_id());
            let module_gate = &module_gate;
            let normalizer = input.normalizer;
            let provider_configs = input.provider_configs;
            let schemas = input.schemas;
            let observation_plan = input.plan;
            let observation_state = &input.observation_state;
            let preparation_write = preparation_nodes.write(idx);
            let basic = ready.and_then(|ready| ready.into_basic());
            let authorized_delete = match &basic {
                Some(crate::replacement::ScheduledBasicEffect::Delete { permit, .. }) => {
                    input_checks.authorize_delete(idx, permit).map(Some)
                }
                _ => Ok(None),
            };
            let check = input_checks.take_write(preparation_write.unwrap_or(idx));
            let (basic, prepared_request) = match (basic, prepared_requests.remove(&idx)) {
                (
                    Some(crate::replacement::ScheduledBasicEffect::Create {
                        effect,
                        resource,
                        create,
                    }),
                    Some(PreparedBasicRequest::Create(write)),
                ) => {
                    let waiting = match accumulated.record_create(create.authorize(write)) {
                        Ok(waiting) => waiting,
                        Err(error) => {
                            progress.emit_terminal(|progress| {
                                record_effect_failure(
                                    &mut accumulated,
                                    observer,
                                    &effect,
                                    EffectFailureKind::execution(error),
                                    FailureEventContext {
                                        recovery: None,
                                        duration: ProviderCallTime::not_called(),
                                        progress,
                                    },
                                );
                            });
                            failed_indices.insert(idx);
                            failure_view.record_failure(idx);
                            completed_indices.insert(idx);
                            completed_synchronous_dispatch = true;
                            continue;
                        }
                    };
                    (
                        Some(crate::replacement::ScheduledBasicEffect::RecordingCreate {
                            effect,
                            resource,
                        }),
                        Some(PreparedBasicRequest::CreateRecording { waiting }),
                    )
                }
                (
                    Some(crate::replacement::ScheduledBasicEffect::Create {
                        effect, resource, ..
                    }),
                    Some(recording @ PreparedBasicRequest::CreateRecording { .. }),
                ) => (
                    Some(crate::replacement::ScheduledBasicEffect::RecordingCreate {
                        effect,
                        resource,
                    }),
                    Some(recording),
                ),
                pair => pair,
            };
            let progress_ref = &progress;
            let effect_for_future = effect.clone();
            let deferred_read_slot = match &effect_for_future {
                Effect::Read { resource } => {
                    input.data_source_values.deferred_read_slot(&resource.id)
                }
                _ => None,
            };
            let make_future = move |wait_cancel_rx: Option<
                tokio::sync::watch::Receiver<WaitSignal>,
            >,
                                    in_flight_start| async move {
                let preparation = ProviderPreparationContext::new(
                    &binding_snapshot,
                    module_gate,
                    provider_configs,
                    normalizer,
                    schemas,
                    type_checks,
                );
                let context = BasicEffectCtx {
                    shutdown,
                    provider,
                    comparison_provider,
                    provider_check_inputs,
                    observation_plan,
                    observation_state,
                    runtime_authored,
                    preparation: &preparation,
                    progress: progress_ref,
                    sent_updates: &sent_updates,
                };
                // Preparation and dispatch each retain a large provider state
                // machine. Store them separately on the heap so their frames
                // do not accumulate inside the scheduled operation.
                let prepare = Box::pin(async {
                    match prepared_request {
                        Some(prepared) => Ok(prepared),
                        None => match (authorized_delete, check) {
                            (Ok(delete), Ok(check)) => {
                                Box::pin(prepare_basic_request(
                                    &effect_for_future,
                                    &context,
                                    check,
                                    delete,
                                ))
                                .await
                            }
                            (Err(failure), _) | (_, Err(failure)) => Err(failure),
                        },
                    }
                });
                if let Some(write) = preparation_write {
                    return (
                        idx,
                        SingleEffectResult::Preparation {
                            write,
                            outcome: prepare.await,
                        },
                    );
                }
                let result = match basic {
                    Some(basic) => {
                        let (basic, prepared) = match (basic, prepare.await) {
                            (
                                crate::replacement::ScheduledBasicEffect::Create { create, .. },
                                Ok(PreparedBasicRequest::Create(write)),
                            ) => {
                                return (
                                    idx,
                                    SingleEffectResult::RecordCreate(create.authorize(write)),
                                );
                            }
                            pair => pair,
                        };
                        SingleEffectResult::Basic(Box::new(
                            Box::pin(execute_basic_effect(
                                basic,
                                prepared,
                                &context,
                                in_flight_start,
                                observer,
                            ))
                            .await,
                        ))
                    }
                    None => match &effect_for_future {
                        Effect::Create(_)
                        | Effect::ResumeCreate { .. }
                        | Effect::Update { .. }
                        | Effect::Delete { .. } => {
                            unreachable!("basic operations were narrowed by ready release")
                        }
                        Effect::Read { resource } => {
                            let Some(slot) = deferred_read_slot else {
                                return (idx, SingleEffectResult::ReadNoOp);
                            };
                            let mut duration = ProviderCallTime::not_called();
                            let started_effect = in_flight_start.emit_started(
                                observer,
                                &effect_for_future,
                                progress_ref,
                            );
                            let mut resolved = resource.as_inner().clone();
                            let outcome = {
                                let check_input =
                                    provider_check_inputs.data_source_input(resource.as_inner());
                                match resolve_data_source(check_input, &preparation) {
                                    Ok(resolved_input) => {
                                        resolved = resolved_input.value().clone();
                                        let resolved_secret_shapes =
                                            crate::resource::attrs_to_hashmap(
                                                &resolved_input.value().attributes,
                                            );
                                        let unresolved =
                                            unresolved_data_source_inputs(resolved_input.value());
                                        if unresolved.is_empty() {
                                            match super::provider_ready::prepare_provider_ready_data_source_after_resolution(
                                                resolved_input,
                                                &preparation,
                                            ) {
                                                Ok(ready) => {
                                                    let provider_values =
                                                        crate::resource::attrs_to_hashmap(
                                                            &ready.as_data_source().attributes,
                                                        );
                                                    let resolved_attrs = crate::binding_index::SecretPreservingAttributes::from_provider_values(
                                                        &resolved_secret_shapes,
                                                        &provider_values,
                                                    );
                                                    let (read, elapsed) = measure(super::read_data_source_with_retry(
                                                        provider, &ready,
                                                    )).await;
                                                    duration = elapsed;
                                                    read.map(|state| (resolved_attrs, state))
                                                    .map_err(|error| {
                                                        EffectFailureKind::provider_with_context(
                                                            format!(
                                                                "data source read failed for {}",
                                                                resolved.id
                                                            ),
                                                            error,
                                                        )
                                                    })
                                                }
                                                Err(error) => Err(
                                                    EffectFailureKind::execution_with_context(
                                                        format!(
                                                            "data source preparation failed for {}",
                                                            resolved.id
                                                        ),
                                                        error,
                                                    ),
                                                ),
                                            }
                                        } else {
                                            Err(EffectFailureKind::message(format!(
                                                "data source inputs for {} still contain \
                                                 unresolved references after dependencies \
                                                 completed: {}",
                                                resolved.id,
                                                format_unresolved_read_inputs(&unresolved)
                                            )))
                                        }
                                    }
                                    Err(error) => Err(EffectFailureKind::Execution {
                                        error: error.with_context(format!(
                                            "failed to resolve data source inputs for {}",
                                            resolved.id
                                        )),
                                    }),
                                }
                            };
                            SingleEffectResult::Read {
                                started: started_effect,
                                slot,
                                resource: Box::new(resolved),
                                outcome,
                                duration,
                            }
                        }
                        Effect::Import { id, identifier } => {
                            let mut started = in_flight_start.emit_started(
                                observer,
                                &effect_for_future,
                                progress_ref,
                            );
                            let (outcome, duration) =
                                execute_import_timed(id, identifier, provider, shutdown, |shown| {
                                    started.import_reading(shown)
                                })
                                .await;
                            SingleEffectResult::Import {
                                started,
                                outcome,
                                duration,
                            }
                        }
                        // State operations are handled separately during apply
                        Effect::Remove { .. }
                        | Effect::Move(_)
                        | Effect::ReleaseListKeys { .. } => SingleEffectResult::ReadNoOp,
                        Effect::DeferredCreate(_) => unreachable!(
                            "DeferredCreate is handled synchronously before provider dispatch"
                        ),
                        Effect::DeferredReplace(_) => unreachable!(
                            "DeferredReplace is handled synchronously before provider dispatch"
                        ),
                        Effect::Wait { .. } => {
                            let started = Instant::now();
                            let started_effect = in_flight_start.emit_started(
                                observer,
                                &effect_for_future,
                                progress_ref,
                            );
                            let wait = WaitEffectRef::from_effect(&effect_for_future)
                                .expect("Effect::Wait must produce a wait view");
                            let identifier_resolver = |target_id: &ResourceId| {
                                resolve_wait_identifier(&wait_identifiers, target_id)
                            };
                            let cleanup_loop = shutdown.cleanup_aware_loop();
                            let target_binding =
                                match binding_snapshot.source(wait.id().identity_str()) {
                                    Some(crate::binding_index::BindingValueSource::WaitAlias {
                                        target,
                                        source: _,
                                    }) => target.clone(),
                                    Some(
                                        crate::binding_index::BindingValueSource::Managed
                                        | crate::binding_index::BindingValueSource::DataSource
                                        | crate::binding_index::BindingValueSource::Composition
                                        | crate::binding_index::BindingValueSource::Upstream,
                                    )
                                    | None => wait.target().id().binding_address(),
                                };
                            let binding = wait.id().identity_str().to_string();
                            let outcome = super::wait::execute_wait_effect(
                                &cleanup_loop,
                                provider,
                                wait,
                                observation_plan,
                                observation_state,
                                &identifier_resolver,
                                wait_cancel_rx.expect("wait dispatch must have a cancel receiver"),
                                observer,
                            )
                            .await;
                            SingleEffectResult::Wait {
                                started: started_effect,
                                binding,
                                target_binding,
                                outcome,
                                duration: ProviderCallTime::wait_elapsed(started.elapsed()),
                            }
                        }
                    },
                };
                (idx, result)
            };

            if effect.is_wait() {
                in_flight.push_wait(idx, |cancel_rx, start| {
                    Box::pin(make_future(Some(cancel_rx), start))
                });
            } else {
                in_flight.push_non_wait(idx, |start| make_future(None, start));
            }
        }

        // Prepared creates have now entered the same cumulative result as the
        // preceding completions. Publish before polling their write waits.
        accumulated.publish_if_dirty(&input.checkpoint_sink);
        if completed_synchronous_dispatch {
            continue;
        }

        let count_undispatched = |dispatched: &HashSet<usize>, failed_indices: &HashSet<usize>| {
            let failure_view = FailureView::new(&effects, &deps_of, failed_indices);
            count_effectively_undispatched(&actionable_indices, dispatched, &failure_view)
        };
        in_flight
            .check_terminal(count_undispatched(&dispatched, &failed_indices))
            .cancel_if_terminal()
            .drop_without_awaiting();

        // If nothing is in flight, we're done (or stuck in a cycle)
        if in_flight.is_empty() {
            // Check for undispatched effects (would indicate a dependency cycle)
            let remaining = actionable_indices
                .iter()
                .filter(|idx| !dispatched.contains(idx))
                .count();
            if cancelled {
                for &idx in &actionable_indices {
                    if dispatched.contains(&idx) {
                        continue;
                    }
                    dispatched.insert(idx);
                    completed_indices.insert(idx);
                    if preparation_nodes.write(idx).is_some() {
                        continue;
                    }
                    progress.emit_terminal(|progress| {
                        observer.on_event(&ExecutionEvent::EffectSkipped {
                            effect: &effects[idx],
                            reason: SKIP_REASON_CANCELLED,
                            progress,
                        });
                    });
                    accumulated.mutate(|result| result.skip_count += 1);
                }
            } else if remaining > 0 {
                let remaining_indices = actionable_indices
                    .iter()
                    .filter(|idx| !dispatched.contains(idx))
                    .copied()
                    .collect::<HashSet<_>>();
                for (idx, kind) in classify_stalled_effects(
                    &effects,
                    &deps_of,
                    &remaining_indices,
                    &completed_indices,
                ) {
                    dispatched.insert(idx);
                    completed_indices.insert(idx);
                    if let Some(write) = preparation_nodes.write(idx) {
                        failed_indices.insert(idx);
                        if !dispatched.insert(write) {
                            continue;
                        }
                        completed_indices.insert(write);
                    }
                    progress.emit_terminal(|progress| {
                        record_effect_failure(
                            &mut accumulated,
                            observer,
                            &effects[idx],
                            kind,
                            FailureEventContext {
                                recovery: None,
                                duration: ProviderCallTime::not_called(),
                                progress,
                            },
                        );
                    });
                }
            }
            break;
        }

        // Wait for the next effect to complete. The completion branch stays
        // ahead of shutdown so a result that is already ready is harvested.
        let completion = {
            let next_completed = in_flight
                .check_terminal(count_undispatched(&dispatched, &failed_indices))
                .cancel_if_terminal()
                .next_completed();
            let completion = cleanup_wait.until_cleanup_priority(next_completed);
            tokio::pin!(completion);
            if cancelled {
                Some(completion.await)
            } else {
                tokio::select! {
                    biased;
                    completion = &mut completion => Some(completion),
                    _ = shutdown.cancelled() => None,
                }
            }
        };
        let Some(completion) = completion else {
            cancelled = true;
            in_flight.signal_in_flight_waits();
            continue;
        };
        let (finished_idx, effect_result) = match completion {
            CleanupInterrupted::Completed(Some(finished)) => finished,
            CleanupInterrupted::Completed(None) => break 'execution,
            CleanupInterrupted::Abandoned => {
                cancelled = true;
                break 'execution;
            }
        };
        completed_indices.insert(finished_idx);

        let mut fail_preparation = |preparation, write, failure| {
            failed_indices.extend([preparation, write]);
            completed_indices.extend([preparation, write]);
            dispatched.extend([preparation, write]);
            progress.emit_terminal(|progress| {
                record_effect_failure(
                    &mut accumulated,
                    observer,
                    &effects[write],
                    failure,
                    FailureEventContext {
                        recovery: None,
                        duration: ProviderCallTime::not_called(),
                        progress,
                    },
                );
            });
        };

        // Process the result and update shared state immediately
        match effect_result {
            SingleEffectResult::RecordCreate(permit) => match accumulated.record_create(permit) {
                Ok(waiting) => {
                    prepared_requests.insert(
                        finished_idx,
                        PreparedBasicRequest::CreateRecording { waiting },
                    );
                    dispatched.remove(&finished_idx);
                    completed_indices.remove(&finished_idx);
                }
                Err(error) => {
                    failed_indices.insert(finished_idx);
                    progress.emit_terminal(|progress| {
                        record_effect_failure(
                            &mut accumulated,
                            observer,
                            &effects[finished_idx],
                            EffectFailureKind::execution(error),
                            FailureEventContext {
                                recovery: None,
                                duration: ProviderCallTime::not_called(),
                                progress,
                            },
                        );
                    });
                }
            },
            SingleEffectResult::Preparation { write, outcome } => {
                match outcome.and_then(|prepared| {
                    input_checks.publish_receipts(prepared.delete_receipts())?;
                    Ok(prepared)
                }) {
                    Ok(prepared) => {
                        prepared_requests.insert(write, prepared);
                    }
                    Err(failure) => fail_preparation(finished_idx, write, failure),
                }
            }
            SingleEffectResult::Materialized { outcome } => match outcome.and_then(|mut cohort| {
                input_checks.publish_receipts(cohort.take_receipts())?;
                Ok(cohort)
            }) {
                Ok(cohort) => {
                    prepared_cohorts.insert(finished_idx, cohort);
                    // Re-enter the materialization handler only to append the
                    // already prepared cohort and rebuild scheduler edges.
                    dispatched.remove(&finished_idx);
                    completed_indices.remove(&finished_idx);
                }
                Err(failure) => fail_preparation(finished_idx, finished_idx, failure),
            },
            SingleEffectResult::Takeover {
                started,
                action,
                outcome,
                duration,
            } => {
                let resource = action.resource();
                attempted_takeovers.insert(resource.id.clone());
                match outcome {
                    Ok(Some(state)) => {
                        let attributes =
                            crate::binding_index::SecretPreservingAttributes::from_provider_values(
                                &resource.attributes,
                                &state.attributes,
                            );
                        accumulated.mutate(|result| {
                            result.success_count += 1;
                            result.bindings.record_applied(
                                resource.binding.as_ref().map(|binding| binding.as_str()),
                                &attributes,
                                &state,
                                crate::binding_index::BindingCompleteness::Complete,
                                crate::binding_index::BindingValueSource::Managed,
                                input.schemas,
                            );
                            if let DeferredChildAction::Move { edge, .. } = action.as_ref() {
                                result.managed_current.remove(edge.from().as_inner());
                            }
                            result.managed_current.insert(
                                resource.id.clone(),
                                crate::resource::Current::from_snapshot(state.clone()),
                            );
                            result.runtime_synthesized_resources.push(resource.clone());
                        });
                        let applied = match action.as_ref() {
                            DeferredChildAction::Import { .. } => Applied::Imported(state.clone()),
                            DeferredChildAction::Move { edge, .. } => Applied::Moved {
                                state: state.clone(),
                                from: edge.from().clone(),
                            },
                            DeferredChildAction::Create(_) => {
                                unreachable!("gate executes only takeovers")
                            }
                        };
                        accumulated.insert_published(resource.id.clone(), applied, &state);
                        started.succeeded(Some(&state), duration);
                    }
                    Err(failure) => {
                        started.failed(&mut accumulated, failure, duration);
                        failed_takeover_gates.insert(finished_idx);
                    }
                    Ok(None) => {
                        started.skipped(SKIP_REASON_CANCELLED);
                        accumulated.mutate(|result| result.skip_count += 1);
                        cancelled = true;
                    }
                }
                // The gate still owns its remaining actions and create children.
                dispatched.remove(&finished_idx);
                completed_indices.remove(&finished_idx);
            }
            SingleEffectResult::Import {
                started,
                outcome,
                duration,
            } => match outcome {
                ImportOutcome::Imported(state) => {
                    let Effect::Import { id, .. } = started.effect() else {
                        unreachable!("import completion must own an import effect")
                    };
                    accumulated.mutate(|result| {
                        result.success_count += 1;
                        result.bindings.record_imported(id, &state, input.schemas);
                    });
                    accumulated.insert_published(
                        id.as_inner().clone(),
                        Applied::Imported(state.clone()),
                        &state,
                    );
                    started.succeeded(Some(&state), duration);
                }
                ImportOutcome::Failed(failure) => {
                    started.failed(&mut accumulated, failure, duration);
                    failed_indices.insert(finished_idx);
                }
                ImportOutcome::Interrupted => {
                    started.skipped(SKIP_REASON_CANCELLED);
                    accumulated.mutate(|result| result.skip_count += 1);
                    failed_indices.insert(finished_idx);
                    cancelled = true;
                    in_flight.signal_in_flight_waits();
                }
            },
            SingleEffectResult::Basic(basic) => {
                let completion = process_basic_result(
                    *basic,
                    &mut ExecutionState {
                        schemas: input.schemas,
                        idx: finished_idx,
                        accumulator: &mut accumulated,
                        failed_indices: &mut failed_indices,
                        pending_refreshes: &mut pending_refreshes,
                    },
                );
                if completion == BasicEffectCompletion::Interrupted {
                    cancelled = true;
                    in_flight.signal_in_flight_waits();
                }
                if completion == BasicEffectCompletion::Deleted
                    && let Some(Effect::Delete {
                        id,
                        generation: crate::effect::EffectGeneration::Current,
                        binding: None,
                        ..
                    }) = effects.get(finished_idx)
                {
                    anonymous_identity_guard.release_completed_current_delete(id.as_inner());
                }
            }
            SingleEffectResult::ReadNoOp => {}
            SingleEffectResult::Read {
                started,
                slot,
                resource,
                outcome,
                duration,
            } => match outcome {
                Ok((resolved_attrs, state)) => {
                    started.succeeded(Some(&state), duration);
                    accumulated.mutate(|result| {
                        result.success_count += 1;
                        result
                            .bindings
                            .record_data_source_read(&resource, &resolved_attrs, &state);
                        result.data_source_values.record_read(slot, state.clone());
                    });
                    accumulated.insert_published(
                        resource.id.clone(),
                        crate::executor::Applied::DataSource(state.clone()),
                        &state,
                    );
                }
                Err(failure) => {
                    started.failed(&mut accumulated, failure, duration);
                    failed_indices.insert(finished_idx);
                }
            },
            SingleEffectResult::Wait {
                started,
                binding,
                target_binding,
                outcome,
                duration,
            } => match outcome {
                WaitOutcome::Satisfied { state } => {
                    // Register the captured target snapshot under the
                    // wait's *synthetic* ResourceId so the downstream
                    // resolution layer can deref `<binding>.<attr>` —
                    // and under the binding name in `bindings` so
                    // resolve_refs sees the same attribute map. Wait
                    // effects do not persist to the state file
                    // (handled by `state_writeback_should_skip`).
                    let synthetic =
                        ResourceId::with_identity("__wait", ResourceIdentity::new(binding.clone()));
                    match accumulated
                        .result()
                        .bindings
                        .secret_preserving_wait_snapshot(&target_binding, &state)
                    {
                        Ok((attrs, source)) => {
                            started.succeeded(Some(&state), duration);
                            accumulated.mutate(|result| {
                                result.success_count += 1;
                                result.bindings.record_applied(
                                    Some(&binding),
                                    &attrs,
                                    &state,
                                    crate::binding_index::BindingCompleteness::Complete,
                                    source,
                                    input.schemas,
                                );
                            });
                            accumulated.insert_published(
                                synthetic,
                                crate::executor::Applied::WaitSnapshot(state.clone()),
                                &state,
                            );
                        }
                        Err(error) => {
                            started.failed(
                                &mut accumulated,
                                EffectFailureKind::message(error),
                                duration,
                            );
                            failed_indices.insert(finished_idx);
                        }
                    }
                }
                WaitOutcome::Unsatisfiable(reason) => {
                    let detail = unsatisfiable_reason_message(&reason);
                    let reason = format!("unsatisfiable: {detail}");
                    started.skipped(&reason);
                    accumulated.mutate(|result| result.skip_count += 1);
                    failed_indices.insert(finished_idx);
                }
                WaitOutcome::Cancelled | WaitOutcome::Abandoned => {
                    started.skipped(SKIP_REASON_CANCELLED);
                    accumulated.mutate(|result| result.skip_count += 1);
                }
                outcome @ (WaitOutcome::Timeout { .. }
                | WaitOutcome::NotFound(_)
                | WaitOutcome::ReadFailed(_)
                | WaitOutcome::UnavailableSecret(_)) => {
                    let failure = wait_failure(outcome, effects[finished_idx].resource_id());
                    started.failed(&mut accumulated, failure, duration);
                    failed_indices.insert(finished_idx);
                }
            },
        }
        // Retain this completion until the next dispatch pass. An already
        // prepared successor can add its record before the same publication.
        in_flight
            .check_terminal(count_undispatched(&dispatched, &failed_indices))
            .cancel_if_terminal()
            .drop_without_awaiting();
    }

    // Cleanup-priority mode deliberately drops unresolved provider futures so
    // the caller can persist the results already folded into `applied_states`.
    // Every effect that reached EffectStarted receives a terminal event before
    // state persistence; queued but never-polled futures are omitted.
    // Every loop exit passes through this point, so the total includes both
    // cleanup abandonment and any release-mode fail-safe interruptions that
    // were emitted while processing a completed future.
    let had_in_flight = !in_flight.is_empty();
    let abandonment = in_flight.abandon(observer);
    if abandonment.interrupted_count > 0 {
        accumulated.mutate(|result| result.interrupted_count += abandonment.interrupted_count);
    }
    // Dropping every remaining handle withdraws only recorded, unsent creates.
    drop(prepared_requests);
    accumulated.publish_if_dirty(&input.checkpoint_sink);
    let refresh_cancelled = match cleanup_loop.step() {
        LoopStep::Abandon => true,
        LoopStep::Continue(cleanup_wait) => {
            let refresh = refresh_pending_states(
                provider,
                &mut accumulated,
                &pending_refreshes,
                observer,
                &input.checkpoint_sink,
            );
            match cleanup_wait.until_cleanup_priority(refresh).await {
                CleanupInterrupted::Completed(()) => false,
                CleanupInterrupted::Abandoned => true,
            }
        }
    };
    cancelled |= refresh_cancelled;
    if !refresh_cancelled && !had_in_flight && abandonment.interrupted_count == 0 {
        accumulated.settle(provider.mutation_log());
    }

    let report_unresolved_constraints =
        accumulated.result().failure_count() == 0 && accumulated.result().skip_count == 0;
    if !cancelled
        && let Err(error) = module_gate.finish(
            &accumulated.result().bindings,
            report_unresolved_constraints,
            type_checks,
        )
    {
        super::record_module_constraint_failure(&mut accumulated, observer, error);
    }
    let result = accumulated.finish(&input.checkpoint_sink);
    (result, cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::effect::deps::reads::{KnownReads, ReadsSet};
    use crate::effect::deps::{
        ScheduleInputs, WritesSet, build_effect_dependency_analysis as build_dependency_analysis,
        relax_update_update_edges,
    };
    use crate::plan::Plan;
    use crate::provider::{
        AppliedState, BoxFuture, CreateRequest, NoopNormalizer, ProviderError, ProviderResult,
        ReadRequest, UpdateRequest,
    };
    use crate::resource::{
        AbsoluteBindingAddress, ConcreteValue, Directives, ExpandedResource as Resource,
        LiveComposition, ResolvedResource, RootScope, State, Value,
    };
    use crate::schema::SchemaRegistry;
    use crate::wait::predicate::{AttrPath, WaitPredicate};
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn state_for(id: &ResourceId) -> State {
        State::existing(id.clone(), HashMap::new()).with_identifier("id")
    }

    fn absolute(name: &str) -> AbsoluteBindingAddress {
        RootScope::new().resolve(name.into())
    }

    fn unbound_deferred_template_in(file: &str) -> crate::parser::ExpandedDeferredForExpression {
        let parsed = crate::parser::parse_file(
            "let upstream = upstream_state { source = '../upstream' }\n\
             for value in upstream.accounts {\n\
               mock.test.Child { identity_input = value }\n\
             }\n",
            std::path::Path::new(file),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("unbound deferred fixture parses");
        let parsed = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                crate::module_resolver::resolve_modules_providerless(
                    crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                    &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                    session,
                    crate::upstream_exports::UpstreamTypeSource::Unavailable,
                )
                .map_err(Box::new)
            },
        )
        .map_err(|error| *error)
        .expect("deferred fixture crosses the module-resolution seam")
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred fixture crosses the placeholder boundary");
        parsed
            .into_deferred_for_expressions()
            .into_iter()
            .next()
            .expect("fixture contains one deferred loop")
    }

    #[test]
    fn review5_4283_bound_gate_recognizes_a_child_address_without_binding_metadata() {
        let template = crate::parser::DeferredForExpression::new(
            None,
            0,
            "for (_, value) in []".into(),
            crate::parser::DeferredForTarget::bound(absolute("children")).unwrap(),
            crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(Vec::new())),
            crate::parser::ForBinding::Indexed("_".into(), "value".into()),
            crate::resource::Resource::<crate::resource::ModuleSource, crate::resource::LoopSlot>::with_provider(
                "mock", "test.Child", "children", None,
            ),
        );
        let delete = |identity| Effect::Delete {
            id: crate::resource::ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Child",
                identity,
                None,
            ),
            identifier: crate::effect::fixture_applied_identifier("old-child"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Directives::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let effects = vec![
            delete("children[0]"),
            Effect::DeferredCreate(crate::test_support::compiled_loop(Box::new(template))),
            delete("unrelated"),
        ];
        let admitted = crate::replacement::AdmittedReplacementEffects::resolve(
            &effects,
            &SchemaRegistry::new(),
            |_| std::collections::BTreeMap::new(),
        )
        .unwrap();
        let deps_of = admitted
            .dependency_analysis_for_test(std::iter::empty())
            .unwrap()
            .into_deps_of();
        assert_eq!(deps_of[&0], BTreeSet::from([1]));
        assert!(
            deps_of[&2].is_empty(),
            "a bound gate cannot claim unrelated deletes with missing metadata"
        );
    }

    #[test]
    fn anonymous_delete_waits_for_all_same_kind_unbound_deferred_gates() {
        let deleted_id = crate::resource::ResolvedResourceId::with_provider_identity(
            "mock",
            "test.Child",
            "mock_test_child_deadbeef",
            None,
        );
        let effects = vec![
            Effect::Delete {
                id: deleted_id,
                identifier: crate::effect::fixture_applied_identifier("old-child"),
                generation: crate::effect::EffectGeneration::Current,
                directives: Directives::default(),
                binding: None,
                dependencies: Default::default(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            },
            Effect::DeferredCreate(crate::test_support::compiled_loop(Box::new(
                unbound_deferred_template_in("a.crn"),
            ))),
            Effect::DeferredCreate(crate::test_support::compiled_loop(Box::new(
                unbound_deferred_template_in("b.crn"),
            ))),
        ];
        let admitted = crate::replacement::AdmittedReplacementEffects::resolve(
            &effects,
            &SchemaRegistry::new(),
            |_| std::collections::BTreeMap::new(),
        )
        .unwrap();
        let deps_of = admitted
            .dependency_analysis_for_test(std::iter::empty())
            .unwrap()
            .into_deps_of();

        assert_eq!(deps_of.get(&0), Some(&BTreeSet::from([1, 2])));
        assert_eq!(deps_of.get(&1), Some(&BTreeSet::new()));
        assert_eq!(deps_of.get(&2), Some(&BTreeSet::new()));
    }

    fn fixture_id(binding: &str) -> crate::resource::ResolvedResourceId {
        crate::resource::ResolvedResourceId::with_identity(
            "test",
            ResourceIdentity::try_from(binding.to_string())
                .expect("test identity must be non-empty"),
        )
    }

    fn resolved(mut resource: Resource) -> ResolvedResource {
        let mut value_dependencies = crate::resource::ResolvedDependencies::default();
        let mut reads = crate::resource::ResolvedDependencyReads::default();
        for value in resource.attributes.values() {
            value.visit_resource_refs_for_diagnostics(&mut |reference, _| {
                let _: Result<(), std::convert::Infallible> = reference.check(|path| {
                    let id = fixture_id(path.binding());
                    value_dependencies.insert(id.clone());
                    reads.insert_known(id, path.attribute());
                    Ok(())
                });
            });
            value.visit_binding_refs_for_diagnostics(&mut |reference| {
                let _: Result<(), std::convert::Infallible> = reference.check(|binding| {
                    let id = fixture_id(binding.as_str());
                    value_dependencies.insert(id.clone());
                    reads.insert_unknown(id);
                    Ok(())
                });
            });
        }
        for binding in &resource.dependencies.value_bindings {
            let id = fixture_id(binding.as_str());
            value_dependencies.insert(id.clone());
            reads.ensure_unknown(id, crate::resource::DependencyRoute::Direct);
        }
        let explicit_dependencies = resource
            .dependencies
            .depends_on
            .iter()
            .map(|operand| match operand {
                crate::parser::UnexpandedDependencyOperand::Handle(handle) => {
                    fixture_id(handle.canonical_binding_name())
                }
                crate::parser::UnexpandedDependencyOperand::BareBinding(binding) => {
                    fixture_id(binding.as_str())
                }
                crate::parser::UnexpandedDependencyOperand::AttributeSelection {
                    binding,
                    attribute,
                } => fixture_id(&format!("{binding}.{attribute}")),
            })
            .collect();
        resource.dependencies.value_bindings.clear();
        resource.dependencies.depends_on = Default::default();
        ResolvedResource::from_resolved_parts_with_reads(
            resource.with_dependency_phase(()),
            value_dependencies,
            explicit_dependencies,
            reads,
        )
    }

    fn managed_wait_target(id: ResourceId) -> crate::wait::ManagedWaitTarget {
        crate::wait::ManagedWaitTarget::new(&ResolvedResource::from_id(
            crate::resource::ResolvedResourceId::new(id),
        ))
    }

    fn update_effect(binding: &'static str, reads: &[(&str, &str)], writes: &[&str]) -> Effect {
        let to = update_resource(binding, reads);
        let id = to.id.clone();
        Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("id"),
            from: Box::new((state_for(&id)).to_snapshot()),
            to: resolved(to),
            changed_attributes: writes.iter().map(|attr| (*attr).to_string()).collect(),
        }
    }

    fn update_resource(binding: &'static str, reads: &[(&str, &str)]) -> Resource {
        let mut to: Resource = Resource::new("test", binding);
        to.binding = Some(absolute(binding));
        for (dep, attr) in reads {
            to.set_attr(
                format!("{}_{}", dep, attr),
                Value::root_resource_ref(*dep, *attr, vec![]),
            );
        }
        to
    }

    struct TerminalWaitProvider {
        create_log: Mutex<Vec<String>>,
    }

    impl TerminalWaitProvider {
        fn new() -> Self {
            Self {
                create_log: Mutex::new(Vec::new()),
            }
        }
    }

    impl Provider for TerminalWaitProvider {
        fn name(&self) -> &str {
            "terminal-wait"
        }

        fn read(
            &self,
            id: &ResourceId,
            identifier: &AppliedIdentifier,
            _request: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<crate::provider::ReadOutcome>> {
            let mut attrs = HashMap::new();
            attrs.insert(
                "status".to_string(),
                Value::Concrete(ConcreteValue::String("PENDING_VALIDATION".into())),
            );
            let state = crate::provider::AppliedState::new(id.clone(), identifier.as_str(), attrs)
                .expect("typed read identifier is non-empty");
            Box::pin(async move { Ok(crate::provider::ReadOutcome::found(state)) })
        }

        fn read_data_source(
            &self,
            _resource: &crate::provider::ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<State>> {
            Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
        }

        fn create(
            &self,
            id: &ResourceId,
            _request: CreateRequest,
            attempt: crate::provider::CreateAttempt,
        ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>>
        {
            self.create_log
                .lock()
                .unwrap()
                .push(id.identity_str().expect("resolved identity").to_string());
            let id = id.clone();
            Box::pin(async move {
                if id.identity_str().expect("resolved identity") == "alb" {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    Err(attempt.not_created(ProviderError::api_error("alb create failed")))
                } else {
                    Ok(crate::provider::CreateOutcome::fixture_success(
                        AppliedState::new(id, "cert-id", HashMap::new())
                            .expect("fixture identifier is non-empty"),
                    ))
                }
            })
        }

        fn resume_create(
            &self,
            _request: crate::provider::ResumeCreateRequest,
        ) -> BoxFuture<'_, Result<crate::provider::ResumeOutcome, crate::provider::ResumeFailure>>
        {
            Box::pin(async { panic!("unexpected resume_create") })
        }

        fn update(
            &self,
            _id: &ResourceId,
            _identifier: &crate::provider::AppliedIdentifier,
            _request: UpdateRequest,
            _attempt: crate::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
            Box::pin(async { Err(ProviderError::internal("update not used")) })
        }

        fn delete(
            &self,
            _attempt: crate::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            Box::pin(async { Err(ProviderError::internal("delete not used")) })
        }
    }

    struct RecordingSkipObserver {
        skipped: Mutex<Vec<String>>,
        failures: Mutex<Vec<String>>,
    }

    impl RecordingSkipObserver {
        fn new() -> Self {
            Self {
                skipped: Mutex::new(Vec::new()),
                failures: Mutex::new(Vec::new()),
            }
        }

        fn skipped(&self) -> Vec<String> {
            self.skipped.lock().unwrap().clone()
        }

        fn failures(&self) -> Vec<String> {
            self.failures.lock().unwrap().clone()
        }
    }

    impl ExecutionObserver for RecordingSkipObserver {
        fn on_event(&self, event: &ExecutionEvent) {
            match event {
                ExecutionEvent::EffectSkipped { effect, reason, .. } => {
                    self.skipped
                        .lock()
                        .unwrap()
                        .push(format!("{}:{reason}", effect.resource_id()));
                }
                ExecutionEvent::EffectFailed {
                    effect, failure, ..
                } => {
                    self.failures.lock().unwrap().push(format!(
                        "{}:{}",
                        effect.resource_id(),
                        failure
                    ));
                }
                ExecutionEvent::Waiting { .. }
                | ExecutionEvent::ImportReading { .. }
                | ExecutionEvent::EffectStarted {
                    effect: _,
                    start: _,
                }
                | ExecutionEvent::EffectInterrupted {
                    effect: _,
                    progress: _,
                }
                | ExecutionEvent::EffectSucceeded { .. }
                | ExecutionEvent::EffectPartiallySucceeded { .. }
                | ExecutionEvent::WaitPolling {
                    effect: _,
                    observation: _,
                    elapsed: _,
                }
                | ExecutionEvent::CascadeUpdateSucceeded { .. }
                | ExecutionEvent::CascadeUpdateFailed { .. }
                | ExecutionEvent::RefreshStarted
                | ExecutionEvent::RefreshSucceeded { .. }
                | ExecutionEvent::RefreshFailed { .. }
                | ExecutionEvent::ModuleConstraintFailed { .. } => {}
            }
        }
    }

    fn dependency_after_relax(parent: Effect, child: Effect) -> BTreeSet<usize> {
        let effects = vec![parent, child];
        let unresolved: HashMap<ResolvedResourceId, UnresolvedResource> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Create(resource) | Effect::Update { to: resource, .. } => Some((
                    resource.resolved_id(),
                    UnresolvedResource::from_pre_resolve(Resource::from_id(resource.id.clone())),
                )),
                Effect::DeferredReplace(_) => None,
                _ => None,
            })
            .collect();
        let mut analysis = build_dependency_analysis(
            &effects,
            unresolved.keys(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve");
        relax_update_update_edges(&effects, &mut analysis);
        analysis.into_deps_of().remove(&1).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn wait_marked_unsatisfiable_when_only_waits_in_flight() {
        crate::validation::deferred_types::with_session_for_test_async(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            async |session| {
                let provider = TerminalWaitProvider::new();

                let mut cert: Resource = Resource::new("test", "cert");
                cert.binding = Some(absolute("cert"));
                let cert_id = cert.id.clone();

                let mut alb: Resource = Resource::new("test", "alb");
                alb.binding = Some(absolute("alb"));

                let mut plan = Plan::new();
                plan.add(Effect::Create(resolved(cert.clone())));
                plan.add(Effect::Wait {
                    id: ResolvedResourceId::with_identity("__wait", "cert_issued"),
                    target_id: managed_wait_target(cert_id.clone()),
                    until: WaitPredicate::equals(
                        AttrPath::single("status"),
                        serde_json::from_value::<crate::wait::WaitRhs>(
                            serde_json::json!({"String": "'ISSUED'"}),
                        )
                        .unwrap(),
                    )
                    .unwrap(),
                    until_surface: "cert.status == ISSUED".to_string(),
                    timeout: std::time::Duration::from_secs(60),
                    interval: std::time::Duration::from_millis(1),
                    explicit_dependencies: Default::default(),
                });
                plan.add(Effect::Create(resolved(alb.clone())));

                let unresolved = HashMap::from([
                    (
                        ResolvedResourceId::new(cert.id.clone()),
                        UnresolvedResource::from_pre_resolve(cert.clone()),
                    ),
                    (
                        ResolvedResourceId::new(alb.id.clone()),
                        UnresolvedResource::from_pre_resolve(alb.clone()),
                    ),
                ]);
                let (schemas, comparison_provider) = crate::provider::comparison_fixture_for_test(
                    &SchemaRegistry::new(),
                    plan.effects().iter().map(Effect::resource_id),
                );
                let checked_plan = crate::executor::tests::checked_fixture_plan(&plan);
                let provider_configs = crate::test_utils::resolved_provider_configs(&[]);
                let mut input: RuntimeExecutionInput = ExecutionInput {
                    observation_state: std::sync::Arc::new(
                        crate::value::ObservationState::empty_for_test(),
                    ),
                    provider_context: crate::parser::ProviderContext::clone(
                        &crate::parser::LoadedProviderContext::empty_for_test(),
                    ),
                    plan: &checked_plan,
                    provider_check_inputs: ProviderCheckInputs::PlanNormalized {
                        resource_origins: &unresolved,
                        data_source_origins: &[],
                    },
                    compositions: &[],
                    bindings: Default::default(),
                    managed_current: HashMap::new(),
                    data_source_values: crate::data_source_value::ExecutableDataSourceValues::empty(
                    ),
                    normalizer: &NoopNormalizer,
                    provider_configs: &provider_configs,
                    factories: &[],
                    schemas: &schemas,
                    parallelism: std::num::NonZeroUsize::new(2).unwrap(),
                    precompleted_success_count: 0,
                    checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
                }
                .in_session(session);
                let observer = RecordingSkipObserver::new();

                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    execute_effects_sequential(
                        &crate::provider::ProviderBoundary::fixture(&provider),
                        &comparison_provider,
                        &mut input,
                        &observer,
                        &ShutdownToken::running(),
                    ),
                )
                .await
                .expect("wait should be skipped as unsatisfiable instead of timing out");
                let (result, was_cancelled) = result;
                assert!(!was_cancelled);

                assert_eq!(result.failure_count(), 1, "alb create should fail");
                assert_eq!(
                    result.skip_count, 1,
                    "wait should be skipped when only waits remain in flight"
                );
                assert!(
                    observer
                        .failures()
                        .iter()
                        .any(|event| event.contains("alb")),
                    "test setup should fail alb create; failures: {:?}",
                    observer.failures()
                );
                assert!(
                    observer.skipped().iter().any(|event| {
                        event.contains("cert")
                            && event.to_ascii_lowercase().contains("unsatisfiable")
                    }),
                    "wait skip reason should contain unsatisfiable, skipped: {:?}",
                    observer.skipped()
                );
            },
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn wait_marked_unsatisfiable_when_failing_sibling_blocks_consumer_inside_wait_subtree() {
        crate::validation::deferred_types::with_session_for_test_async(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            async |session| {
                let provider = TerminalWaitProvider::new();

                let mut cert: Resource = Resource::new("test", "cert");
                cert.binding = Some(absolute("cert"));
                let cert_id = cert.id.clone();

                let mut alb: Resource = Resource::new("test", "alb");
                alb.binding = Some(absolute("alb"));

                let mut listener: Resource = Resource::new("test", "listener");
                listener.binding = Some(absolute("listener"));
                listener.set_attr(
                    "load_balancer_arn",
                    Value::root_resource_ref("alb", "load_balancer_arn", vec![]),
                );
                listener.set_attr(
                    "certificate_arn",
                    Value::root_resource_ref("cert_issued", "arn", vec![]),
                );

                let mut plan = Plan::new();
                plan.add(Effect::Create(resolved(cert.clone())));
                plan.add(Effect::Wait {
                    id: ResolvedResourceId::with_identity("__wait", "cert_issued"),
                    target_id: managed_wait_target(cert_id.clone()),
                    until: WaitPredicate::equals(
                        AttrPath::single("status"),
                        serde_json::from_value::<crate::wait::WaitRhs>(
                            serde_json::json!({"String": "'ISSUED'"}),
                        )
                        .unwrap(),
                    )
                    .unwrap(),
                    until_surface: "cert.status == ISSUED".to_string(),
                    timeout: std::time::Duration::from_secs(60),
                    interval: std::time::Duration::from_millis(1),
                    explicit_dependencies: Default::default(),
                });
                plan.add(Effect::Create(resolved(alb.clone())));
                let listener_origin = listener.clone();
                let configuration = crate::parser::ExpandedParsedFile {
                    resources: vec![cert.clone(), alb.clone(), listener.clone()],
                    wait_bindings: vec![crate::parser::WaitBinding {
                        binding: absolute("cert_issued"),
                        target: absolute("cert"),
                        until_raw: "cert.status == ISSUED".to_owned(),
                        until_predicate: crate::parser::UntilPredicateAst {
                            root: absolute("cert"),
                            attribute_segments: vec!["status".to_owned()],
                            rhs: serde_json::from_value(serde_json::json!({"String": "'ISSUED'"}))
                                .unwrap(),
                        },
                        timeout_secs: None,
                        depends_on: Default::default(),
                        line: 1,
                        declaration: Default::default(),
                    }],
                    ..Default::default()
                };
                let graph = crate::resolved_graph::resolve_expanded_graph(configuration.into())
                    .expect("wait fixture graph");
                plan.add(Effect::Create(
                    graph
                        .resolve_resource(listener, &SchemaRegistry::new())
                        .expect("listener dependencies"),
                ));

                let unresolved = HashMap::from([
                    (
                        ResolvedResourceId::new(cert.id.clone()),
                        UnresolvedResource::from_pre_resolve(cert.clone()),
                    ),
                    (
                        ResolvedResourceId::new(alb.id.clone()),
                        UnresolvedResource::from_pre_resolve(alb.clone()),
                    ),
                    (
                        ResolvedResourceId::new(listener_origin.id.clone()),
                        UnresolvedResource::from_pre_resolve(listener_origin.clone()),
                    ),
                ]);
                let deps = build_dependency_analysis(
                    plan.effects(),
                    unresolved.keys(),
                    ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
                )
                .expect("dependency analysis must resolve")
                .into_deps_of();
                assert!(
                    deps.get(&3).is_some_and(|listener_deps| {
                        listener_deps.contains(&1) && listener_deps.contains(&2)
                    }),
                    "listener should depend on both alb and cert_issued; deps: {deps:?}"
                );

                let (schemas, comparison_provider) = crate::provider::comparison_fixture_for_test(
                    &SchemaRegistry::new(),
                    plan.effects().iter().map(Effect::resource_id),
                );
                let checked_plan = crate::executor::tests::checked_fixture_plan(&plan);
                let provider_configs = crate::test_utils::resolved_provider_configs(&[]);
                let mut input: RuntimeExecutionInput = ExecutionInput {
                    observation_state: std::sync::Arc::new(
                        crate::value::ObservationState::empty_for_test(),
                    ),
                    provider_context: crate::parser::ProviderContext::clone(
                        &crate::parser::LoadedProviderContext::empty_for_test(),
                    ),
                    plan: &checked_plan,
                    provider_check_inputs: ProviderCheckInputs::PlanNormalized {
                        resource_origins: &unresolved,
                        data_source_origins: &[],
                    },
                    compositions: &[],
                    bindings: Default::default(),
                    managed_current: HashMap::new(),
                    data_source_values: crate::data_source_value::ExecutableDataSourceValues::empty(
                    ),
                    normalizer: &NoopNormalizer,
                    provider_configs: &provider_configs,
                    factories: &[],
                    schemas: &schemas,
                    parallelism: std::num::NonZeroUsize::new(2).unwrap(),
                    precompleted_success_count: 0,
                    checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
                }
                .in_session(session);
                let observer = RecordingSkipObserver::new();

                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    execute_effects_sequential(
                        &crate::provider::ProviderBoundary::fixture(&provider),
                        &comparison_provider,
                        &mut input,
                        &observer,
                        &ShutdownToken::running(),
                    ),
                )
                .await
                .expect("wait should be skipped as unsatisfiable instead of polling until timeout");
                let (result, was_cancelled) = result;
                assert!(!was_cancelled);

                assert!(
                    result.failure_count() >= 1,
                    "alb create should fail; failure_count: {}",
                    result.failure_count()
                );
                assert!(
                    result.skip_count >= 1,
                    "listener and cert_issued should be skipped; skip_count: {}",
                    result.skip_count
                );
                assert!(
                    observer.skipped().iter().any(|event| {
                        event.contains("cert")
                            && event.to_ascii_lowercase().contains("unsatisfiable")
                    }),
                    "wait skip reason should contain unsatisfiable, skipped: {:?}",
                    observer.skipped()
                );
            },
        )
        .await;
    }

    #[test]
    fn reads_set_merge_and_disjoint_keep_unknown_distinct_from_empty_known() {
        let known_id = ReadsSet::from_walker(KnownReads::from_attrs(&["id"]));
        let known_tags = ReadsSet::from_walker(KnownReads::from_attrs(&["tags"]));
        let merged = known_id.merge(known_tags);
        assert!(matches!(
            merged,
            ReadsSet::Known(attrs) if attrs.attrs() == &set(&["id", "tags"])
        ));

        let unknown =
            ReadsSet::from_walker(KnownReads::from_attrs(&["id"])).merge(ReadsSet::unknown());
        assert!(unknown.is_unknown());

        let update = update_effect("parent", &[], &["tags"]);
        let writes = WritesSet::from_update(&update).unwrap();
        assert!(ReadsSet::from_walker(KnownReads::from_attrs(&[])).disjoint(&writes));
        assert!(ReadsSet::from_walker(KnownReads::from_attrs(&["id"])).disjoint(&writes));
        assert!(!ReadsSet::from_walker(KnownReads::from_attrs(&["tags"])).disjoint(&writes));
        assert!(!ReadsSet::unknown().disjoint(&writes));
        assert!(
            WritesSet::from_update(&Effect::Create(resolved(Resource::new("test", "x")))).is_none()
        );
    }

    #[test]
    fn relax_update_update_edge_when_child_reads_disjoint_attribute() {
        let deps = dependency_after_relax(
            update_effect("parent", &[], &["tags"]),
            update_effect("child", &[("parent", "id")], &["tags"]),
        );
        assert!(!deps.contains(&0), "disjoint update edge should be relaxed");
    }

    #[test]
    fn keep_update_update_edge_when_child_reads_written_attribute() {
        let deps = dependency_after_relax(
            update_effect("parent", &[], &["tags"]),
            update_effect("child", &[("parent", "tags")], &["name"]),
        );
        assert!(deps.contains(&0), "overlapping read/write edge must remain");
    }

    #[test]
    fn keep_update_update_edge_for_bare_binding_unknown_read() {
        let parent = update_effect("parent", &[], &["cidr_block"]);
        let mut child = update_resource("child", &[]);
        child.set_attr(
            "whole_parent",
            Value::Deferred(crate::resource::DeferredValue::BindingRef {
                binding: absolute("parent"),
            }),
        );
        let child = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("id"),
            from: Box::new((state_for(&child.id)).to_snapshot()),
            to: resolved(child),
            changed_attributes: vec!["name".to_string()],
        };

        let deps = dependency_after_relax(parent, child);
        assert!(deps.contains(&0), "unknown bare-binding read must remain");
    }

    #[test]
    fn keep_update_update_edge_when_known_read_also_has_depends_on_unknown() {
        let parent = update_effect("parent", &[], &["tags"]);
        let mut child = match update_effect("child", &[("parent", "id")], &["name"]) {
            Effect::Update { to, .. } => to.into_inner().into_unexpanded_for_test(),
            _ => unreachable!(),
        };
        child.dependencies.depends_on = crate::parser::UnexpandedDependencies::new_for_test(vec![
            crate::parser::UnexpandedDependencyOperand::BareBinding(absolute("parent")),
        ]);
        let child = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("id"),
            from: Box::new((state_for(&child.id)).to_snapshot()),
            to: resolved(child),
            changed_attributes: vec!["name".to_string()],
        };

        let deps = dependency_after_relax(parent, child);
        assert!(
            deps.contains(&0),
            "depends_on must promote reads to unknown"
        );
    }

    #[test]
    fn dependency_bindings_only_path_escalates_to_unknown() {
        let parent = update_effect("parent", &[], &["tags"]);
        let mut child = match update_effect("child", &[], &["name"]) {
            Effect::Update { to, .. } => to.into_inner().into_unexpanded_for_test(),
            _ => unreachable!(),
        };
        child.dependencies.value_bindings.insert(absolute("parent"));
        let child_id = child.id.clone();
        let effects = vec![
            parent,
            Effect::Update {
                identifier: crate::effect::fixture_applied_identifier("id"),
                from: Box::new((state_for(&child_id)).to_snapshot()),
                to: resolved(child.clone()),
                changed_attributes: vec!["name".to_string()],
            },
        ];
        let unresolved = HashMap::from([
            (
                ResolvedResourceId::new(effects[0].resource_id().clone()),
                UnresolvedResource::from_pre_resolve(Resource::from_id(
                    effects[0].resource_id().clone(),
                )),
            ),
            (
                ResolvedResourceId::new(child_id),
                UnresolvedResource::from_pre_resolve(child),
            ),
        ]);

        let analysis = build_dependency_analysis(
            &effects,
            unresolved.keys(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve");
        assert!(
            analysis
                .reads_for_edge(1, 0)
                .is_some_and(ReadsSet::is_unknown),
            "dependency_bindings-only edge must be unknown"
        );

        let mut analysis = analysis;
        relax_update_update_edges(&effects, &mut analysis);
        assert!(
            analysis.into_deps_of()[&1].contains(&0),
            "unknown dependency_bindings edge must not be relaxed",
        );
    }

    #[test]
    fn create_parent_update_child_is_not_relaxed() {
        let mut parent: Resource = Resource::new("test", "parent");
        parent.binding = Some(absolute("parent"));
        let deps = dependency_after_relax(
            Effect::Create(resolved(parent)),
            update_effect("child", &[("parent", "id")], &["tags"]),
        );
        assert!(
            deps.contains(&0),
            "Create parent is outside relaxation scope"
        );
    }

    #[test]
    fn keep_update_update_edge_for_flattened_composition_unknown_read() {
        let parent = update_effect("parent", &[], &["tags"]);
        let mut child = match update_effect("child", &[], &["name"]) {
            Effect::Update { to, .. } => to.into_inner().into_unexpanded_for_test(),
            _ => unreachable!(),
        };
        child.set_attr(
            "forwarded",
            Value::root_resource_ref("module", "parent_id", vec![]),
        );

        let mut virt_attrs: indexmap::IndexMap<String, crate::resource::LiveCompositionAttribute> =
            indexmap::IndexMap::new();
        virt_attrs.insert(
            "parent_id".to_string(),
            crate::resource::LiveCompositionAttribute::from_value(
                crate::resource::PublicValue::admit(Value::root_resource_ref(
                    "parent",
                    "id",
                    vec![],
                ))
                .unwrap(),
                None,
            ),
        );
        let virt = LiveComposition {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_provider_identity(
                "_virtual", "_virtual", "module", None,
            )),
            signature: crate::resource::LiveCompositionSignature {
                arguments: indexmap::IndexMap::new(),
                attributes: virt_attrs,
                pending_constraints: Vec::new(),
            },
            binding: Some(absolute("module")),
            dependency_bindings: std::collections::BTreeSet::new(),
            module_name: "network".to_string(),
            instance: "module".to_string(),
            call_path: Default::default(),
            quoted_string_attrs: std::collections::HashSet::new(),
            declaration: Default::default(),
        };

        let child_id = child.id.clone();
        let configuration = crate::parser::ExpandedParsedFile {
            resources: vec![
                parent
                    .as_resource_ref()
                    .and_then(|resource| match resource {
                        crate::parser::ResourceRef::Resource(resource) => {
                            Some(resource.clone().into_unexpanded_for_test())
                        }
                        _ => None,
                    })
                    .expect("parent resource"),
                child.clone(),
            ],
            compositions: vec![virt],
            ..Default::default()
        };
        let graph = crate::resolved_graph::resolve_expanded_graph(configuration.into())
            .expect("composition fixture graph");
        let resolved_child = graph
            .resolve_resource(child.clone(), &SchemaRegistry::new())
            .expect("flattened dependency");
        let effects = vec![
            parent,
            Effect::Update {
                identifier: crate::effect::fixture_applied_identifier("id"),
                from: Box::new((state_for(&child_id)).to_snapshot()),
                to: resolved_child,
                changed_attributes: vec!["name".to_string()],
            },
        ];
        let unresolved = HashMap::from([(
            ResolvedResourceId::new(effects[0].resource_id().clone()),
            UnresolvedResource::from_pre_resolve(match &effects[0] {
                Effect::Update { to, .. } => to.as_inner().clone(),
                _ => unreachable!(),
            }),
        )]);
        let mut analysis = build_dependency_analysis(
            &effects,
            unresolved.keys(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve");
        relax_update_update_edges(&effects, &mut analysis);
        let deps_of = analysis.into_deps_of();

        assert!(
            deps_of[&1].contains(&0),
            "composition expansion must promote the edge to unknown and keep it",
        );
    }

    #[test]
    fn relax_update_update_edges_handles_empty_plan() {
        let effects: Vec<Effect> = Vec::new();
        let mut analysis = build_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve");
        relax_update_update_edges(&effects, &mut analysis);
        assert!(analysis.into_deps_of().is_empty());
    }

    #[test]
    fn relax_update_update_edges_handles_single_update_without_parent() {
        let effect = update_effect("only", &[], &["tags"]);
        let effects = vec![effect];
        let mut analysis = build_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve");
        relax_update_update_edges(&effects, &mut analysis);
        assert!(analysis.into_deps_of()[&0].is_empty());
    }

    #[test]
    fn relax_update_update_edges_ignores_parent_update_without_update_children() {
        let child = Resource::new("test", "child");
        let effects = vec![
            update_effect("parent", &[], &["tags"]),
            Effect::Create(resolved(child)),
        ];
        let mut analysis = build_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve");
        relax_update_update_edges(&effects, &mut analysis);
        assert!(analysis.into_deps_of()[&0].is_empty());
    }

    /// Mirror of #2543's phased-executor test for the unphased dependency map:
    /// composition module-attribute proxies must be transparently followed to the
    /// underlying resources their attributes reference.
    #[test]
    fn build_dependency_analysis_follows_virtual_module_binding() {
        let mut role: Resource =
            Resource::with_provider("awscc", "iam.Role", "bootstrap.role", None);
        role.binding = Some(absolute("bootstrap.role"));

        // carina#3181: composition resources are a distinct typestate.
        let mut virt_attrs: indexmap::IndexMap<String, crate::resource::LiveCompositionAttribute> =
            indexmap::IndexMap::new();
        virt_attrs.insert(
            "role_name".to_string(),
            crate::resource::LiveCompositionAttribute::from_value(
                crate::resource::PublicValue::admit(Value::root_resource_ref(
                    "bootstrap.role",
                    "role_name",
                    vec![],
                ))
                .unwrap(),
                None,
            ),
        );
        let virt = LiveComposition {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_provider_identity(
                "_virtual",
                "_virtual",
                "bootstrap",
                None,
            )),
            signature: crate::resource::LiveCompositionSignature {
                arguments: indexmap::IndexMap::new(),
                attributes: virt_attrs,
                pending_constraints: Vec::new(),
            },
            binding: Some(absolute("bootstrap")),
            dependency_bindings: std::collections::BTreeSet::new(),
            module_name: "github-oidc".to_string(),
            instance: "bootstrap".to_string(),
            call_path: Default::default(),
            quoted_string_attrs: std::collections::HashSet::new(),
            declaration: Default::default(),
        };

        let mut role_policy: Resource =
            Resource::with_provider("awscc", "iam.RolePolicy", "rp", None);
        role_policy.set_attr(
            "role_name",
            Value::root_resource_ref("bootstrap", "role_name", vec![]),
        );

        let resources = vec![role.clone(), role_policy.clone()];
        let mut parsed: crate::parser::ExpandedParsedFile = Default::default();
        parsed.compositions.push(virt.clone());
        let index = crate::resolved_graph::resolve_expanded_graph({
            let mut configuration = parsed;
            configuration.resources = resources.clone();
            configuration.data_sources = Vec::new();
            configuration.into()
        })
        .expect("composition references flatten at the expanded graph seam");
        let effects = resources
            .iter()
            .cloned()
            .map(|resource| {
                index
                    .resolve_resource(resource, &crate::schema::SchemaRegistry::new())
                    .map(Effect::Create)
            })
            .collect::<Result<Vec<_>, _>>()
            .expect("fixture resources resolve to typed dependencies");

        let mut unresolved: HashMap<ResolvedResourceId, UnresolvedResource> = HashMap::new();
        unresolved.insert(
            ResolvedResourceId::new(role.id.clone()),
            UnresolvedResource::from_pre_resolve(role.clone()),
        );
        unresolved.insert(
            ResolvedResourceId::new(role_policy.id.clone()),
            UnresolvedResource::from_pre_resolve(role_policy),
        );

        let deps_of = build_dependency_analysis(
            &effects,
            unresolved.keys(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert!(
            deps_of[&1].contains(&0),
            "RolePolicy (idx 1) must depend on Role (idx 0) via the bootstrap composition binding; got: {:?}",
            deps_of[&1],
        );
    }
}

#[cfg(test)]
mod review2_inventory_tests {
    use super::*;
    use crate::resource::{DeferredValue, Value};
    #[test]
    fn review2_f8_deferred_read_inventory_does_not_render_secret_binding_names() {
        let reference = Value::Deferred(DeferredValue::BindingRef {
            binding: crate::resource::RootScope::new().resolve("private_producer".into()),
        });
        let resource: crate::resource::DataSource =
            crate::resource::DataSource::with_provider("mock", "query", "read", None)
                .with_attribute(
                    "query",
                    Value::Deferred(DeferredValue::Secret(
                        crate::resource::SecretPayload::from_observation(reference),
                    )),
                );
        let inputs = super::super::unresolved_data_source_inputs(&resource);
        let rendered = format!("{} {inputs:?}", format_unresolved_read_inputs(&inputs));
        assert!(!rendered.contains("private_producer"), "{rendered}");
        assert_eq!(
            serde_json::to_value(&inputs[0]).unwrap()["bindings"][0],
            "private_producer"
        );
        let encoded = serde_json::to_value(&inputs).unwrap();
        let decoded: Vec<crate::data_source_value::UnresolvedDataSourceInput> =
            serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, inputs);
        assert!(
            !format!("{} {decoded:?}", format_unresolved_read_inputs(&decoded))
                .contains("private_producer")
        );
    }
}
