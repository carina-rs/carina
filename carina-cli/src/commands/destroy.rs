#[cfg(test)]
use carina_core::config_loader::get_base_dir;
#[cfg(test)]
use carina_core::resource::ResolvedResource;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
#[cfg(test)]
use std::time::Duration;

use crate::output_style::Colorize;
use futures::stream::{FuturesUnordered, StreamExt};

#[cfg(test)]
use carina_core::config_loader::load_configuration_with_config;
use carina_core::data_source_value::DataSourceValues;
use carina_core::effect::Effect;
#[cfg(test)]
use carina_core::effect::EffectGeneration;
use carina_core::executor::{
    DeleteRelease, DeleteScheduleError, DeleteScheduler, EffectFailure, EffectFailureKind,
    ExecutionEvent, ExecutionObserver, FailureEventContext, FailureReport, FailureSink,
    ProgressCounter, classify_stalled_effects as classify_destroy_stall,
};
use carina_core::plan::Plan;
#[cfg(test)]
use carina_core::plan::PlanError;
use carina_core::provider::{HostError, HostProvider};
use carina_core::provider_call_time::{ProviderCallTime, measure};
#[cfg(test)]
use carina_core::resource::{ConcreteValue, State, Value};
use carina_core::resource::{
    Current, PreventDestroySource, ResolvedResourceId, Resource, ResourceId,
};
use carina_core::schema::SchemaKind;
#[cfg(test)]
use carina_core::shutdown::testing::TestShutdownTrigger;
use carina_core::shutdown::{
    CleanupInterrupted, LoopShutdownPhase, LoopStep, ShutdownPhase, ShutdownToken,
};
use carina_state::StateBackend;
#[cfg(test)]
use carina_state::StateFile;

use carina_core::parser::ProviderContext;

use super::{DriftCommand, verify_for_mutation};
use crate::DetailLevel;
use crate::commands::plan::collect_historical_display_attributes;
use crate::commands::plan::load_and_resolve_read_only_provider_configs;
use crate::commands::shared::finalize::{
    FinalizationContext, LockCommandOutcome, StatePersistence, finalize_after_execute,
    finish_lock_command,
};
use crate::commands::shared::incremental_state_saver::{
    FinalStateBase, IncrementalStateSaver, StateSaverWrites,
};
use crate::commands::shared::lock_heartbeat::{
    HeartbeatOutcome, StateLock, StateLockMode, StateLockRef, with_lock_heartbeat,
};
use crate::commands::shared::managed_refresh::{
    ApplyStateRemovals, ManagedRefreshRead, MissingStateRetirements, format_missing_removal_reasons,
};
use crate::commands::shared::plan_errors::render_plan_errors;
use crate::commands::shared::progress::{
    FailedOutcome, NonFailureOutcome, ProgressBackend, ProgressGuard, ProgressSink, RefreshPhase,
    format_duration, format_progress,
};
use crate::commands::shared::retry::is_retryable_delete_error;
use crate::commands::shared::state_writeback::{
    DestroyCompletion, DestroyStateWrite, DestroyedInstance, PlannedDeletes,
    apply_destroy_to_state, build_orphan_resource,
};
use crate::commands::state::map_lock_error;
use crate::cursor::CursorReveal;
use crate::display::{format_destroy_plan_with_delete_instances, format_effect};
use crate::error::{AppError, DestroyDependencyAnalysisError};
use crate::wiring::{
    ProviderLoad, ValidatedConfig, get_read_only_provider_with_ctx,
    observe_loaded_orphan_with_retry, observe_loaded_resource_with_retry,
};

struct DestroyInFlight<'a, F> {
    idx: usize,
    progress: Option<ProgressGuard<'a, usize>>,
    future: Pin<Box<F>>,
}

impl<'a, F> DestroyInFlight<'a, F> {
    fn new(idx: usize, progress: ProgressGuard<'a, usize>, future: F) -> Self {
        Self {
            idx,
            progress: Some(progress),
            future: Box::pin(future),
        }
    }

    fn into_progress(mut self) -> (usize, ProgressGuard<'a, usize>) {
        (
            self.idx,
            self.progress
                .take()
                .expect("in-flight destroy effect must own progress"),
        )
    }
}

impl<'a, F: Future> Future for DestroyInFlight<'a, F> {
    type Output = (usize, ProgressGuard<'a, usize>, F::Output);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this.future.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(output) => Poll::Ready((
                this.idx,
                this.progress
                    .take()
                    .expect("completed destroy effect must own progress"),
                output,
            )),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_destroy(
    runtime: &crate::runtime::CommandRuntime,
    path: &Path,
    auto_approve: bool,
    lock: bool,
    refresh: bool,
    force: bool,
    parallelism: NonZeroUsize,
    provider_context: &ProviderContext,
    cancel: ShutdownToken,
) -> Result<(), AppError> {
    run_destroy_using(
        runtime,
        path,
        auto_approve,
        lock,
        refresh,
        force,
        parallelism,
        provider_context,
        cancel,
        async |selection, shutdown| selection.resolve(shutdown).await,
    )
    .await
}

// Keep configuration verification and lock handling in the command path while
// allowing in-process tests to supply storage without opening a cloud client.
#[allow(clippy::too_many_arguments)]
async fn run_destroy_using(
    runtime: &crate::runtime::CommandRuntime,
    path: &Path,
    auto_approve: bool,
    lock: bool,
    refresh: bool,
    force: bool,
    parallelism: NonZeroUsize,
    provider_context: &ProviderContext,
    cancel: ShutdownToken,
    resolve_backend: impl AsyncFnOnce(
        &carina_state::VerifiedMutationBackendSelection,
        &ShutdownToken,
    )
        -> carina_state::BackendResult<carina_state::PublishedBackend>,
) -> Result<(), AppError> {
    let project = carina_core::paths::ResolvedPath::new(path)
        .map_err(|error| AppError::Config(error.to_string()))?;
    let base_dir = &project;
    let color_mode = runtime.color_mode();
    let (providers, loaded) = ProviderLoad::load_configuration(
        runtime,
        base_dir,
        provider_context,
        &mut crate::commands::human_provider_notices(runtime.color_mode()),
    )?;
    let duplicate_declarations = loaded.duplicate_declarations;
    let parsed = loaded.parsed;

    super::apply::symlink_retarget_test_barrier("CARINA_TEST_DESTROY_CONFIG_HANDSHAKE_DIR").await;

    let validated_config =
        providers.validate_read_only_config(parsed, base_dir, &duplicate_declarations)?;

    let verified_backend = verify_for_mutation(
        base_dir,
        path,
        validated_config.resources().backend.as_ref(),
        DriftCommand::Destroy,
    )?;

    // Don't exit early when resources are empty -- orphaned resources in the
    // state file may still need to be destroyed.

    // Check for backend configuration - use local backend by default
    let backend = resolve_backend(&verified_backend, &cancel)
        .await
        .map_err(AppError::Backend)?;

    let section = cancel.enter_cleanup_section()?;

    // Acquire lock (unless --lock=false)
    let state_lock = if lock {
        println!("{}", "Acquiring state lock...".cyan(color_mode));
        let li = backend
            .acquire_lock("destroy", section)
            .await
            .map_err(|error| map_lock_error(error, path))?;
        println!("  {} Lock acquired", "✓".green(color_mode));
        StateLock::Held(li)
    } else {
        println!(
            "{}",
            "Warning: State locking is disabled. This is unsafe if others might run commands against the same state."
                .yellow(color_mode)
                .bold(color_mode)
        );
        StateLock::disabled_by_cli_flag(section)
    };

    let outcome = run_destroy_locked_owned(
        validated_config,
        auto_approve,
        backend.clone(),
        state_lock,
        refresh,
        force,
        base_dir,
        provider_context,
        parallelism,
        cancel.clone(),
    )
    .await;
    finish_lock_command(
        color_mode,
        FinalizationContext::new(&backend, path),
        outcome,
    )
    .await?;

    Ok(())
}

/// Exercise the production destroy refresh/execution path with native factories.
#[cfg(any(test, feature = "test-utils"))]
pub async fn run_destroy_with_factories_for_test(
    runtime: &crate::runtime::CommandRuntime,
    path: &Path,
    factories: Vec<crate::wiring::LoadedProviderFactory>,
) -> Result<(), AppError> {
    let project = carina_core::paths::ResolvedPath::new(path).unwrap();
    let context = ProviderContext::new(runtime.environment().clone());
    let (providers, loaded) = ProviderLoad::load_configuration_using(
        runtime,
        &project,
        &context,
        move |runtime, providers, _| {
            Ok(ProviderLoad::for_test_loading(
                runtime, factories, providers,
            ))
        },
    )?;
    let validated = providers.validate_read_only_config(
        loaded.parsed,
        &project,
        &loaded.duplicate_declarations,
    )?;
    let backend: Arc<dyn StateBackend> =
        crate::commands::local_backend_for_test(path.join("carina.state.json")).into();
    let cancel = ShutdownToken::running();
    let backend = carina_state::PublishedBackend::for_test(backend, &cancel);
    let outcome = run_destroy_locked_owned(
        validated,
        true,
        backend.clone(),
        StateLock::disabled_by_cli_flag(carina_core::shutdown::testing::cleanup_section()),
        true,
        false,
        &project,
        &context,
        crate::DEFAULT_PARALLELISM,
        cancel.clone(),
    )
    .await;
    finish_lock_command(
        runtime.color_mode(),
        FinalizationContext::new(&backend, path),
        outcome,
    )
    .await
}

enum DestroyAfterHeartbeat {
    Done,
    Executed(Box<DestroyExecuted>),
}

struct DestroyExecuted {
    state_base: FinalStateBase,
    destroyed_instances: Vec<DestroyedInstance>,
    planned: PlannedDeletes,
    success_count: usize,
    removed_count: usize,
    failures: FailureSink,
    skip_count: usize,
    unknown_count: usize,
    cancelled: bool,
    schedule_error: Option<DeleteScheduleError>,
}

/// Every deferred retry owns the provider failure that made it necessary.
/// The number of failed attempts cannot outlive its reportable cause.
struct DeleteRetryFailure {
    attempts: usize,
    last_error: HostError,
}

enum DeleteRetryStop {
    NoProgress,
    LimitReached,
    Cancelled,
    NotRetryable,
}

impl DeleteRetryFailure {
    fn stopped(self, reason: DeleteRetryStop) -> EffectFailureKind {
        let context = match reason {
            DeleteRetryStop::NoProgress if self.attempts == 1 => {
                "failed (no retry possible: no other deletes can make progress)".into()
            }
            DeleteRetryStop::NoProgress => format!(
                "failed after {} attempts (no further retry possible: no other deletes can make progress)",
                self.attempts
            ),
            DeleteRetryStop::LimitReached => {
                format!("retries exhausted after {} attempts", self.attempts)
            }
            DeleteRetryStop::Cancelled => format!(
                "destroy cancelled before retry after {} failed attempt{}",
                self.attempts,
                if self.attempts == 1 { "" } else { "s" }
            ),
            DeleteRetryStop::NotRetryable => format!(
                "delete failed after {} attempts (last error is not retryable)",
                self.attempts
            ),
        };
        EffectFailureKind::provider_with_context(context, self.last_error)
    }
}

fn record_destroy_failure<S>(
    failures: &mut FailureSink,
    effect: &Effect<S>,
    kind: EffectFailureKind,
    render: impl FnOnce(&EffectFailure) + Send,
) {
    struct Renderer<F>(std::sync::Mutex<Option<F>>);
    impl<S, F: FnOnce(&EffectFailure) + Send> ExecutionObserver<S> for Renderer<F> {
        fn on_event(&self, event: &ExecutionEvent<'_, S>) {
            if let ExecutionEvent::EffectFailed { failure, .. } = event {
                self.0
                    .lock()
                    .expect("destroy failure observer poisoned")
                    .take()
                    .expect("one failure event")(failure);
            }
        }
    }
    ProgressCounter::new(0).emit_without_number(|progress| {
        failures.record(
            &Renderer(std::sync::Mutex::new(Some(render))),
            FailureReport::Effect {
                effect,
                kind,
                context: FailureEventContext {
                    recovery: None,
                    duration: ProviderCallTime::not_called(),
                    progress,
                },
            },
        );
    });
}

fn destroy_execution_error(
    success_count: usize,
    failures: &[EffectFailure],
    skip_count: usize,
    unknown_count: usize,
) -> AppError {
    crate::error::ExecutionFailureReport::new(
        format_destroy_failure_summary(success_count, failures.len(), skip_count, unknown_count),
        failures,
    )
    .into()
}

struct DestroyedInstances {
    instances: Vec<DestroyedInstance>,
    publisher: tokio::sync::watch::Sender<Option<Arc<Vec<DestroyedInstance>>>>,
}

impl DestroyedInstances {
    fn new(publisher: tokio::sync::watch::Sender<Option<Arc<Vec<DestroyedInstance>>>>) -> Self {
        Self {
            instances: Vec::new(),
            publisher,
        }
    }

    fn record(&mut self, destroyed: DestroyedInstance) {
        self.instances.push(destroyed);
        // ponytail: this clones the cumulative destroyed-instance list once
        // per completion; use delta checkpoints if very large plans make that
        // remaining ceiling material.
        self.publisher
            .send_replace(Some(Arc::new(self.instances.clone())));
    }

    fn into_instances(self) -> Vec<DestroyedInstance> {
        self.instances
    }
}

fn record_destroyed_before_completion(
    destroyed: &mut DestroyedInstances,
    instance: DestroyedInstance,
    complete: impl FnOnce() -> Result<(), DeleteScheduleError>,
) -> Result<(), DeleteScheduleError> {
    destroyed.record(instance);
    complete()
}

#[allow(clippy::too_many_arguments)]
async fn run_destroy_locked_owned(
    mut validated_config: ValidatedConfig<carina_core::parser::ExpandedInferredFile>,
    auto_approve: bool,
    backend: carina_state::PublishedBackend,
    lock: StateLock,
    refresh: bool,
    force: bool,
    base_dir: &carina_core::paths::ResolvedPath,
    provider_context: &ProviderContext,
    parallelism: NonZeroUsize,
    cancel: ShutdownToken,
) -> LockCommandOutcome<Result<(), AppError>> {
    let color_mode = validated_config.context().runtime().color_mode();
    let runtime = validated_config.context().runtime().clone();
    let mut state_file = match carina_state::ObservationStateAuthority::load(backend.as_ref())
        .await
        .map(|(file, authority)| authority.bind(file))
        .map_err(AppError::Backend)
    {
        Ok(state) => state,
        Err(error) => {
            return LockCommandOutcome::Kept {
                result: Err(error),
                lock,
            };
        }
    };
    if let Err(error) = crate::commands::apply::prune_legacy_data_source_rows_persist_if_changed(
        backend.as_ref(),
        lock.as_ref(),
        &mut state_file,
        &validated_config.resources().data_sources,
    )
    .await
    {
        return LockCommandOutcome::Kept {
            result: Err(error),
            lock,
        };
    }
    let heartbeat = with_lock_heartbeat(
        backend.shared_backend(),
        lock,
        cancel,
        async |cancel, mid_run_writer| {
    let state_blocks = validated_config.reconcile_for_destroy(&state_file)?;
    let state_block_claims = &state_blocks.claims;
    let (ctx, parsed) = validated_config.context_and_resources();

    let provider_inputs = load_and_resolve_read_only_provider_configs(&runtime,
        parsed,
        base_dir,
        &ctx.provider_context().with_runtime(provider_context),
        ctx.schemas(),
ctx.credential_catalog(),
    )
    .await?;

    // Select the initialized provider before address reconciliation so every
    // create-only comparison validates the owning provider route.
    let provider = get_read_only_provider_with_ctx(ctx,
provider_inputs.configs(),
ProgressSink::Human,
validated_config.provider_plan())
    .await?;

    // Collect all resources (managed + orphans) before sorting.
    // We use the unsorted list for state reads, then sort once at the end.
    let detected_resources = crate::wiring::DeferredForExpansionPrelude::new_for_state_refresh(
        parsed,
        &state_blocks.targets.removed_from,
        &state_file,
        ctx.schemas(),
    )?
    .detect_moves_for_read_only(
        ctx,
        &provider,
        &parsed.data_sources,
        provider_inputs.configs(),
        &parsed.providers,
        state_block_claims,
    )?;
    let moved_pairs = crate::wiring::resolve_moved_pairs(
        ctx,
        parsed,
        detected_resources.sorted_resources(),
        &parsed.data_sources,
        &state_file,
    )?;
    let expansion_prelude = detected_resources.into_destroy_prelude(&moved_pairs);
    let prepared_rows = expansion_prelude.prepared_rows().clone();
    let mut all_resources = expansion_prelude.sorted_resources().to_vec();
    let configured_directives: HashMap<_, _> = all_resources
        .iter()
        .map(|resource| (resource.id.clone(), resource.directives.clone()))
        .collect();

    if !refresh {
        eprintln!(
            "{}",
            "Warning: using cached managed-resource state (--refresh=false). The plan may not reflect actual managed infrastructure.".yellow(color_mode)
        );
    }

    // Build managed current state -- either from the provider or the state file.
    let mut managed_current: HashMap<ResourceId, Current> = HashMap::new();
    let mut orphans = carina_core::differ::Orphans::new();
    let mut missing_retirements = MissingStateRetirements::default();

    if refresh {
        let progress_backend = ProgressBackend::new(color_mode, ProgressSink::Human);
        let refresh_phase = RefreshPhase::start(&progress_backend);

        // Read states for managed resources concurrently using identifier
        // from state. carina#3181: `all_resources` is sourced from
        // `parsed.resources`, which is managed-only — data sources and
        // composition resources are not destroyed and never enter this list.
        let resources: Vec<&Resource> = all_resources.iter().collect();
        let provider_ref = &provider;
        let persisted_state = state_file.as_ref();
        let schemas = ctx.schemas();
        let mut refresh_cancelled = false;
        let mut resource_iter = resources.into_iter();
        let mut refresh_in_flight = FuturesUnordered::new();
        let cleanup_loop = cancel.cleanup_aware_loop();
        loop {
            let cleanup_wait = match cleanup_loop.step() {
                LoopStep::Continue(wait) => wait,
                LoopStep::Abandon => {
                    refresh_cancelled = true;
                    break;
                }
            };
            match cleanup_wait.phase() {
                LoopShutdownPhase::Running => {}
                LoopShutdownPhase::Graceful => refresh_cancelled = true,
            }

            while !refresh_cancelled && refresh_in_flight.len() < 5 {
                let Some(resource) = resource_iter.next() else {
                    break;
                };
                let Some(loaded) = prepared_rows.refreshable.current(&resource.id) else {
                    managed_current.insert(resource.id.clone(), Current::absent(resource.id.clone()));
                    continue;
                };
                let progress = refresh_phase.begin(&resource.id);
                refresh_in_flight.push(async move {
                    let current = observe_loaded_resource_with_retry(
                        provider_ref,
                        loaded,
                        persisted_state,
                        schemas,
                    )
                    .await
                    .map_err(AppError::Provider)?;
                    progress.finish(current.duration);
                    Ok((resource.id.clone(), current))
                });
            }

            if refresh_in_flight.is_empty() {
                break;
            }

            let draining = refresh_cancelled;
            #[cfg(test)]
            let next_in_flight = async {
                if draining {
                    crate::commands::shared::cancellation_test_support::observe_refresh_drain_wait(
                        &runtime,
                        &cancel,
                    )
                    .await;
                }
                refresh_in_flight.next().await
            };
            #[cfg(not(test))]
            let next_in_flight = refresh_in_flight.next();
            // A ready provider result is harvested before cleanup priority. If
            // refresh is already cancelled, the short-circuit below discards it.
            let next = cleanup_wait.until_cleanup_priority(next_in_flight);
            tokio::pin!(next);
            let next = if draining {
                next.await
            } else {
                tokio::select! {
                    biased;
                    next = &mut next => next,
                    _ = cancel.cancelled() => {
                        refresh_cancelled = true;
                        continue;
                    }
                }
            };
            let result: Result<(ResourceId, ManagedRefreshRead<Current>), AppError> = match next {
                CleanupInterrupted::Completed(Some(result)) => result,
                CleanupInterrupted::Completed(None) => break,
                CleanupInterrupted::Abandoned => {
                    refresh_cancelled = true;
                    break;
                }
            };

            if refresh_cancelled {
                continue;
            }
            let (id, observed) = result?;
            missing_retirements.record(observed.not_found);
            managed_current.insert(id, observed.value);
        }
        drop(refresh_in_flight);
        drop(resource_iter);
        if refresh_cancelled {
            return Err(AppError::Interrupted);
        }

        // Include orphaned resources (in state but not in .crn).
        // Refresh each orphan concurrently via provider.read() to verify it still exists.
        if let Some(sf) = persisted_state {
            let desired_ids: HashSet<ResourceId> =
                all_resources.iter().map(|r| r.id.clone()).collect();
            let loaded_orphans = prepared_rows.refreshable.build_orphans(&desired_ids);
            let orphan_entries: Vec<_> = loaded_orphans.into_iter().collect();
            let mut refresh_cancelled = false;
            let mut orphan_iter = orphan_entries.into_iter();
            let mut orphan_in_flight = FuturesUnordered::new();
            let cleanup_loop = cancel.cleanup_aware_loop();
            loop {
                let cleanup_wait = match cleanup_loop.step() {
                    LoopStep::Continue(wait) => wait,
                    LoopStep::Abandon => {
                        refresh_cancelled = true;
                        break;
                    }
                };
                match cleanup_wait.phase() {
                    LoopShutdownPhase::Running => {}
                    LoopShutdownPhase::Graceful => refresh_cancelled = true,
                }

                while !refresh_cancelled && orphan_in_flight.len() < 5 {
                    let Some((id, orphan)) = orphan_iter.next() else {
                        break;
                    };
                    let progress = refresh_phase.begin(&id);
                    orphan_in_flight.push(async move {
                        let refreshed = observe_loaded_orphan_with_retry(
                            provider_ref,
                            orphan,
                            persisted_state,
                            schemas,
                        )
                        .await
                        .map_err(AppError::Provider)?;
                        progress.finish(refreshed.duration);
                        Ok((id, refreshed))
                    });
                }

                if orphan_in_flight.is_empty() {
                    break;
                }

                let draining = refresh_cancelled;
                #[cfg(test)]
                let next_in_flight = async {
                    if draining {
                        crate::commands::shared::cancellation_test_support::observe_refresh_drain_wait(
                        &runtime,
                            &cancel,
                        )
                        .await;
                    }
                    orphan_in_flight.next().await
                };
                #[cfg(not(test))]
                let next_in_flight = orphan_in_flight.next();
                // A ready provider result is harvested before cleanup priority. If
                // refresh is already cancelled, the short-circuit below discards it.
                let next = cleanup_wait.until_cleanup_priority(next_in_flight);
                tokio::pin!(next);
                let next = if draining {
                    next.await
                } else {
                    tokio::select! {
                        biased;
                        next = &mut next => next,
                        _ = cancel.cancelled() => {
                            refresh_cancelled = true;
                            continue;
                        }
                    }
                };
                let result: Result<(ResolvedResourceId, ManagedRefreshRead<carina_core::differ::Orphan>), AppError> = match next {
                    CleanupInterrupted::Completed(Some(result)) => result,
                    CleanupInterrupted::Completed(None) => break,
                    CleanupInterrupted::Abandoned => {
                        refresh_cancelled = true;
                        break;
                    }
                };

                if refresh_cancelled {
                    continue;
                }
                let (id, observed) = result?;
                missing_retirements.record(observed.not_found);
                let loaded = observed.value;
                orphans.insert(id.clone(), loaded.clone());
                let current = loaded.into_current();
                let exists = match &current {
                    Current::Absent(_state) => false,
                    Current::Present(_present) => true,
                    Current::CreateInFlight(_pending) => true,
                    Current::CreateOutcomeUnknown(_unknown) => true,
                    Current::MissingIdentifier(_state) => true,
                };
                if exists {
                    let orphan_resource = build_orphan_resource(sf, &id);
                    all_resources.push(orphan_resource);
                }
                managed_current.insert(id.into_inner(), current);
            }
            if refresh_cancelled {
                return Err(AppError::Interrupted);
            }
        }

        let already_refreshed = managed_current.keys().cloned().collect();
        for id in orphans.keys() {
            managed_current.remove(id);
        }
        if cancel.phase() != carina_core::shutdown::ShutdownPhase::Running {
            return Err(AppError::Interrupted);
        }
        let sorted_resources = expansion_prelude.sorted_resources().to_vec();
        let parts = expansion_prelude.preserve_addresses(
            crate::wiring::PreserveDeferredForExpansionInputs {
                managed_current, orphans, already_refreshed,
            }
        ).seal(DataSourceValues::empty()).into_parts();
        all_resources = crate::wiring::resources_at_destroy_addresses(sorted_resources, &moved_pairs);
        let crate::wiring::AddressedStateParts { managed_current: expanded_current, orphans, .. } = parts.addressed.into_parts();
        if let Some(state) = state_file.as_ref() {
            all_resources.extend(orphans.resolved_keys().map(|id| build_orphan_resource(state, id)));
        }
        managed_current = carina_core::differ::into_all_prior_states(orphans, expanded_current);
    } else if let Some(sf) = state_file.as_ref() {
        // --refresh=false: build states from state file without AWS calls.
        // carina#3181: `all_resources` is managed-only.
        for resource in &all_resources {
            let current = prepared_rows.refreshable.current(&resource.id).map(|row| row.into_current()).unwrap_or_else(|| Current::absent(resource.id.clone()));
            managed_current.insert(resource.id.clone(), current);
        }

        // Include orphaned resources (in state but not in .crn)
        let desired_ids: HashSet<ResourceId> = all_resources.iter().map(|r| r.id.clone()).collect();
        for (id, loaded) in prepared_rows.refreshable.build_orphans(&desired_ids) {
            let current = loaded.into_orphan().into_current();
            let orphan_resource = build_orphan_resource(sf, &id);
            all_resources.push(orphan_resource);
            managed_current.insert(id.into_inner(), current);
        }
    }

    let validated_config = validated_config.resolve_graph(state_file.as_ref())?;
    let (ctx, destroy_graph) = validated_config.context_and_resources();
    let parsed = destroy_graph.configuration();
    for wait in &parsed.wait_bindings {
        destroy_graph.resolve_wait_binding(wait)?;
    }

    // Collect resources that exist and will be destroyed.
    let mut prevent_destroy_resources: Vec<(&Resource, PreventDestroySource)> = Vec::new();
    let mut resources_to_destroy: Vec<&Resource> = all_resources
        .iter()
        .filter(|r| {
            // carina#3181: `all_resources` is managed-only — data
            // sources and compositions never enter the destroy set.
            let exists = managed_current
                .get(&r.id)
                .is_some_and(|current| match current {
                    Current::Absent(_state) => false,
                    Current::Present(_present) => true,
                    Current::CreateInFlight(_pending) => true,
                    Current::CreateOutcomeUnknown(_unknown) => true,
                    Current::MissingIdentifier(_state) => true,
                });
            if !exists {
                return false;
            }

            // Resolve authored and schema-default protection unless --force.
            if !force {
                let resolved_directives = ctx
                    .schemas()
                    .resolve_directives(&r.id, SchemaKind::Resource, &r.directives);
                let prevent_destroy_source = resolved_directives.prevent_destroy_source();
                if let Some(source) = prevent_destroy_source {
                    prevent_destroy_resources.push((r, source));
                    return false;
                }
            }

            true
        })
        .collect();
    resources_to_destroy.sort_by(|left, right| {
        let left_key = left
            .binding
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| left.id.identity_display().to_string());
        let right_key = right
            .binding
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| right.id.identity_display().to_string());
        left_key.cmp(&right_key)
    });

    // A read keyed by the exact persisted row address may canonicalize its
    // identifier. The planning copy preserves the persisted routing instance;
    // observations under other keys cannot retarget the row.
    let rows = state_file.as_ref().map(|state| state.planning_rows_after_refresh(&managed_current)).unwrap_or_default();
    let execution_plan = match carina_core::planning_state::DestroyPlan::from_state(
        &resources_to_destroy, &managed_current, &rows, destroy_graph,
        ctx.schemas(),
    ) {
        Ok(plan) => plan,
        Err(carina_core::planning_state::DestroyPlanError::State(errors)) => {
            return Err(render_plan_errors(color_mode, &errors, &base_dir.source_label()));
        }
        Err(carina_core::planning_state::DestroyPlanError::Graph(error)) => return Err(error.into()),
        Err(carina_core::planning_state::DestroyPlanError::Admission(error)) => return Err(error.into()),
        Err(error @ carina_core::planning_state::DestroyPlanError::IdentifierMismatch { .. }) => return Err(error.into()),
    };
    let planned = PlannedDeletes::of(&execution_plan);
    let delete_effects = execution_plan.plan().effects();
    let mut delete_scheduler = DeleteScheduler::for_destroy(&execution_plan)
        .map_err(|error| match error {
            DeleteScheduleError::Dependencies(error) => AppError::from(DestroyDependencyAnalysisError::new(error)),
            error => AppError::from(error),
        })?;
    let delete_count = delete_effects.len();
    let deletion_deps = delete_scheduler.dependencies();
    let delete_depths = compute_delete_depths(delete_count, deletion_deps);
    let resource_names: Vec<String> = delete_effects
        .iter()
        .map(|effect| {
            effect
                .binding_address()
                .map(|binding| binding.to_string())
                .unwrap_or_else(|| effect.resource_id().identity_display().to_string())
        })
        .collect();
    let display_order = topological_delete_order(
        delete_count,
        deletion_deps,
        &delete_depths,
        &resource_names,
    )
    .map_err(AppError::Config)?;

    if delete_effects.is_empty()
        && prepared_rows.removed.is_empty()
        && missing_retirements.is_empty()
        && prevent_destroy_resources.is_empty()
    {
        if !state_file.as_ref().is_some_and(|state| {
            state.resources().is_empty() && !state.exports.is_empty()
        }) {
            println!("{}", "No resources to destroy.".green(color_mode));
            return Ok(DestroyAfterHeartbeat::Done);
        }
        match cancel.phase() {
            ShutdownPhase::Running => {}
            ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
                return Err(AppError::Interrupted);
            }
        }
        println!(
            "{}",
            "No resources to destroy. Clearing exports left in state.".green(color_mode)
        );
        let writes = StateSaverWrites::<Vec<DestroyedInstance>>::snapshots(
            state_file.into_file().expect("state with exports must exist"),
            mid_run_writer,
            |state, _| Ok(state),
        );
        let scoped =
            IncrementalStateSaver::scope(writes, &cancel, |_handle| async { Vec::new() }).await;
        let (destroyed_instances, state_base) = scoped.into_parts();
        return Ok(DestroyAfterHeartbeat::Executed(Box::new(DestroyExecuted {
            state_base,
            destroyed_instances,
            planned,
            success_count: 0,
            removed_count: 0,
            failures: FailureSink::default(),
            skip_count: 0,
            unknown_count: 0,
            cancelled: false,
            schedule_error: None,
        })));
    }

    // Build a Plan from the delete effects for tree display
    let mut destroy_plan = Plan::new();
    for id in missing_retirements.ids() {
        destroy_plan.add(Effect::Remove { id });
    }
    for id in prepared_rows.removed.ids() {
        destroy_plan.add(Effect::Remove { id: id.clone() });
    }
    for idx in &display_order {
        destroy_plan.add(delete_effects[*idx].clone());
    }
    destroy_plan.record_unresolved_delete_ordering_analysis(delete_scheduler.analysis());
    ApplyStateRemovals::new(
        state_blocks.targets.removed_from.clone(),
        missing_retirements.clone(),
    )
    .validate(destroy_plan.effects())?;
    let destroy_plan = destroy_plan.admit(ctx.schemas())?;
    let historical_display =
        collect_historical_display_attributes(&destroy_plan, &managed_current, &state_file)?;

    // Display destroy plan as a dependency tree
    print!(
        "{}",
        format_destroy_plan_with_delete_instances(color_mode,
            &destroy_plan,
            DetailLevel::Full,
            &historical_display,
            &provider,
        )?
    );

    // Show prevent_destroy resources
    if !prevent_destroy_resources.is_empty() {
        println!();
        println!(
            "{}",
            "Error: the following resources are protected from destruction:"
                .red(color_mode)
                .bold(color_mode)
        );
        let failure_progress = ProgressBackend::<()>::new(color_mode, ProgressSink::Human);
        for (resource, _source) in &prevent_destroy_resources {
            failure_progress.failed_line(FailedOutcome::summary(resource.id.to_string()));
        }
        println!();
        if prevent_destroy_resources
            .iter()
            .any(|(_resource, source)| *source == PreventDestroySource::ExplicitDirective)
        {
            println!(
                "{}",
                "At least one resource has `prevent_destroy = true`.".yellow(color_mode)
            );
        }
        if prevent_destroy_resources
            .iter()
            .any(|(_resource, source)| *source == PreventDestroySource::SchemaDefault)
        {
            println!(
                "{}",
                "A resource type is protected from destruction by default; to allow it, write `directives { prevent_destroy = false }`."
                    .yellow(color_mode)
            );
        }
        println!("{}", "Use --force to override destruction protection.".yellow(color_mode));
    }

    println!();
    let counts = destroy_plan_counts(
        delete_effects.len(),
        prevent_destroy_resources.len(),
    );
    let removed_count = missing_retirements.ids().count();
    let mut summary = format!("Plan: {} to destroy", counts.to_destroy.to_string().red(color_mode));
    if removed_count > 0 {
        summary.push_str(&format!(", {} to remove from state", removed_count.to_string().yellow(color_mode)));
    }
    if counts.guarded > 0 {
        summary.push_str(&format!(", {} protected", counts.guarded.to_string().yellow(color_mode)));
    }
    println!("{summary}.");
    println!();
    let missing_removal_reasons = format_missing_removal_reasons(destroy_plan.effects(), &managed_current);
    if !missing_removal_reasons.is_empty() {
        print!("{missing_removal_reasons}");
        println!();
    }

    // If there are prevent_destroy resources, refuse to proceed
    if !prevent_destroy_resources.is_empty() {
        return Err(AppError::Validation(format!(
            "{} resource(s) are protected from destruction. Use --force to override.",
            prevent_destroy_resources.len()
        )));
    }

    if should_skip_destroy_execution(delete_effects.len() + prepared_rows.removed.ids().count() + missing_retirements.ids().count()) {
        println!(
            "{}",
            "All resources are protected. Nothing to destroy.".yellow(color_mode)
        );
        return Ok(DestroyAfterHeartbeat::Done);
    }

    // Confirmation prompt
    if !auto_approve {
        println!(
            "{}",
            "Do you really want to destroy all resources?"
                .yellow(color_mode)
                .bold(color_mode)
        );
        println!(
            "  {}",
            "This action cannot be undone. Type 'yes' to confirm.".yellow(color_mode)
        );
        // The cursor is hidden command-wide (#3158); reveal it for this
        // irreversible-destroy confirmation so the user does not type
        // blind, and re-hide on scope exit.
        let mut input = String::new();
        {
            let _reveal = CursorReveal::new(ctx.runtime().cursor());
            print!("\n  Enter a value: ");
            std::io::Write::flush(&mut std::io::stdout()).map_err(|e| e.to_string())?;

            std::io::stdin()
                .read_line(&mut input)
                .map_err(|e| e.to_string())?;
        }

        if input.trim() != "yes" {
            println!();
            println!("{}", "Destroy cancelled.".yellow(color_mode));
            return Ok(DestroyAfterHeartbeat::Done);
        }
        println!();
    }

    match cancel.phase() {
        carina_core::shutdown::ShutdownPhase::Running => {}
        _ => return Err(AppError::Interrupted),
    }
    if !prepared_rows.removed.is_empty() {
        mid_run_writer.write_removals(
            state_file.as_mut().expect("removed rows came from persisted state"),
            &prepared_rows.removed,
        ).await?;
        if delete_effects.is_empty() {
            println!("Removed {} resource(s) from state.", prepared_rows.removed.ids().count());
        }
    }

    if !missing_retirements.is_empty() {
        missing_retirements.persist(
            state_file.as_mut().expect("retirement came from persisted state"),
            &mid_run_writer,
            ctx.schemas(),
            |id| configured_directives.get(id),
        ).await?;
    }

    if !delete_effects.is_empty() {
        println!("{}", "Destroying resources...".red(color_mode).bold(color_mode));
        println!();
    }

    let progress = ProgressBackend::new(color_mode, ProgressSink::Human);

    let mut success_count = 0;
    let mut failures = FailureSink::default();
    let mut skip_count = 0;
    let mut unknown_count = 0;
    let writes = StateSaverWrites::snapshots(
        state_file.into_file().unwrap_or_default(),
        mid_run_writer,
        |mut state, checkpoint: &Vec<DestroyedInstance>| {
            apply_destroy_to_state(
                &mut state,
                checkpoint,
                DestroyStateWrite::Checkpoint,
            );
            Ok(state)
        },
    );
    let scoped = IncrementalStateSaver::scope(writes, &cancel, |handle| async {
    let mut destroyed_instances = DestroyedInstances::new(handle.into_publisher());
    let mut cancelled = false;

    let completed_counter = ProgressCounter::new(delete_effects.len());

    // Pre-compute binding and effect for each resource by index
    let resource_info: Vec<(String, Effect)> = delete_effects
        .iter()
        .map(|effect| {
            let binding = effect
                .binding_address()
                .map(|binding| binding.to_string())
                .unwrap_or_else(|| {
                    let id = effect.resource_id();
                    format!("{}:{}", id.resource_type, id.identity_display())
                });
            (binding, effect.clone())
        })
        .collect();

    // Track completed and dispatched indices
    let mut completed_indices: HashSet<usize> = HashSet::new();
    let mut dispatched: HashSet<usize> = HashSet::new();
    let all_indices = display_order.clone();

    // Retain the last provider cause as well as the failed-attempt count.
    let max_retries: usize = 3;
    // A pending retry owns both its provider cause and its completion receipt.
    // After release, retain the prior cause until the next result is known,
    // including cancellation between scheduler release and provider dispatch.
    let mut pending_retries: HashMap<usize, (DeleteRetryFailure, carina_core::executor::DeleteCompletion)> = HashMap::new();
    let mut active_retries = HashMap::new();
    // Indices waiting for at least one other effect to complete before retrying.
    // They are moved back to the ready pool when `in_flight.next()` returns.
    let mut retry_pending: HashSet<usize> = HashSet::new();

    let mut in_flight = FuturesUnordered::new();
    let cleanup_loop = cancel.cleanup_aware_loop();

    let schedule_result = async {
    'destroy: loop {
        let undispatched_at_loop_start = all_indices
            .iter()
            .filter(|&&idx| !dispatched.contains(&idx))
            .count();
        let cleanup_wait = match cleanup_loop.step() {
            LoopStep::Continue(wait) => wait,
            LoopStep::Abandon => {
                cancelled = true;
                break 'destroy;
            }
        };
        match cleanup_wait.phase() {
            LoopShutdownPhase::Graceful
                if !cancelled && (undispatched_at_loop_start > 0 || !in_flight.is_empty()) =>
            {
                cancelled = true;
            }
            LoopShutdownPhase::Running | LoopShutdownPhase::Graceful => {}
        }

        if !cancelled {
            // Only the shared scheduler can release delete authority. The CLI
            // retains display priority and its provider-retry gate.
            let capacity = parallelism.get().saturating_sub(in_flight.len());
            let candidates: Vec<_> = all_indices.iter().copied()
                .filter(|idx| !dispatched.contains(idx) && !retry_pending.contains(idx)).collect();
            if capacity > 0 {
                for &idx in &candidates {
                    if let Some((failure, completion)) = pending_retries.remove(&idx) {
                        let retry_result = delete_scheduler.retry(completion);
                        active_retries.insert(idx, failure);
                        retry_result?;
                    }
                }
            }
            let newly_ready = delete_scheduler.release_ready(candidates, capacity)?;

            // Process newly ready resources
            for (idx, release) in newly_ready {
                match cancel.phase() {
                    ShutdownPhase::Running => {}
                    ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
                        cancelled = true;
                        break;
                    }
                }

                dispatched.insert(idx);

                let (_binding, effect) = &resource_info[idx];

                let scheduled_delete = match release {
                    DeleteRelease::Ready(delete) => delete,
                    DeleteRelease::Blocked { dependency: failed_dep_idx } => {
                        let failed_dep = &resource_info[failed_dep_idx].0;
                        emit_destroy_outcome_summary(
                            color_mode,
                            &completed_counter,
                            effect,
                            format!("- skipped (dependent {failed_dep} failed)"),
                            |summary| progress.outcome_line(NonFailureOutcome::skipped(summary)),
                        );
                        skip_count += 1;
                        completed_indices.insert(idx);
                        continue;
                    }
                };

                let active_progress = progress.start_indexed(idx, format_effect(effect));

                // Spawn the deletion as a concurrent future
                let Effect::Delete {
                    id,
                    generation,
                    ..
                } = effect
                else {
                    unreachable!("destroy dispatch only contains delete effects");
                };
                let resource_id = id.clone();
                let generation = generation.clone();

                let provider_ref = &provider;
                let schemas = ctx.schemas();
                let result_runtime = &runtime;
                let result_shutdown = &cancel;
                let delete = async move {
                    let ((delete_result, completion), duration) =
                        dispatch_timed_delete(scheduled_delete, provider_ref, schemas).await;
                    observe_destroy_result_ready_for_tests(result_runtime, result_shutdown).await;
                    (resource_id, generation, duration, delete_result, completion)
                };
                in_flight.push(DestroyInFlight::new(idx, active_progress, delete));
            }
        }

        // If nothing is in flight, we're done (or stuck)
        if in_flight.is_empty() {
            if cancelled {
                // The shared cancellation drain below distinguishes retained
                // provider failures from work that never ran.
                break;
            }
            let remaining: Vec<usize> = all_indices
                .iter()
                .filter(|idx| !dispatched.contains(idx) && !completed_indices.contains(idx))
                .copied()
                .collect();
            if remaining.is_empty() {
                break;
            }
            // No other deletion can unblock these retries. Report their last
            // provider causes first; the next iteration skips their dependent
            // deletes instead of misdiagnosing attempted work as undispatched.
            let mut exhausted_retries = false;
            for &idx in &remaining {
                if let Some((retry, completion)) = pending_retries.remove(&idx) {
                    let (_, effect) = &resource_info[idx];
                    record_destroy_failure(
                        &mut failures,
                        effect,
                        retry.stopped(DeleteRetryStop::NoProgress),
                        |failure| {
                            emit_destroy_outcome_summary(color_mode,
                                &completed_counter,
                                effect,
                                format!("- {failure}"),
                                |summary| progress.failed_line(FailedOutcome::summary(summary)),
                            );
                        },
                    );
                    dispatched.insert(idx);
                    completed_indices.insert(idx);
                    retry_pending.remove(&idx);
                    exhausted_retries = true;
                    delete_scheduler.complete(completion)?;
                }
            }
            if exhausted_retries {
                continue 'destroy;
            }
            // Non-retry cycle: retain one shared cycle and attribute every
            // remaining effect to it instead of silently counting failures.
            let effects = resource_info.iter().map(|(_, effect)| effect.clone()).collect::<Vec<_>>();
            for (idx, kind) in classify_destroy_stall(&effects, delete_scheduler.dependencies(), &remaining.into_iter().collect(), &completed_indices) {
                let (_, effect) = &resource_info[idx];
                record_destroy_failure(&mut failures, effect, kind, |failure| {
                    emit_destroy_outcome_summary(color_mode,
                        &completed_counter,
                        effect,
                        format!("- {failure}"),
                        |summary| progress.failed_line(FailedOutcome::summary(summary)),
                    );
                });
                dispatched.insert(idx);
                completed_indices.insert(idx);
            }
            break;
        }

        // Wait for the next deletion to complete. A ready provider result is
        // harvested before cleanup priority, matching the scheduler contract.
        let next = {
            let next = cleanup_wait.until_cleanup_priority(in_flight.next());
            tokio::pin!(next);
            if cancelled {
                Some(next.await)
            } else {
                tokio::select! {
                    biased;
                    next = &mut next => Some(next),
                    _ = cancel.cancelled() => None,
                }
            }
        };
        let Some(next) = next else {
            cancelled = true;
            continue;
        };
        let (
            finished_idx,
            active_progress,
            (resource_id, generation, duration, delete_result, completion),
        ) = match next {
            CleanupInterrupted::Completed(Some(finished)) => finished,
            CleanupInterrupted::Completed(None) => break 'destroy,
            CleanupInterrupted::Abandoned => {
                cancelled = true;
                break 'destroy;
            }
        };
        completed_indices.insert(finished_idx);

        // An effect completed — release all retry-pending indices so they
        // become eligible in the next iteration's ready-check.
        retry_pending.clear();

        let effect = &resource_info[finished_idx].1;

        match delete_result {
            Ok(()) => {
                active_retries.remove(&finished_idx);
                let timing = format!("took {}", format_duration(duration.get())).dimmed(color_mode);
                emit_destroy_outcome_summary(color_mode,
                    &completed_counter,
                    effect,
                    timing,
                    |summary| active_progress.finish(NonFailureOutcome::success(summary)),
                );
                success_count += 1;
                observe_destroy_success_for_tests(&runtime, success_count, &resource_id, &cancel);
                let destroyed = DestroyedInstance {
                    id: resource_id,
                    generation,
                };
                record_destroyed_before_completion(&mut destroyed_instances, destroyed, || delete_scheduler.complete(completion))?;
            }
            Err(e) => {
                let retries = active_retries.remove(&finished_idx).map_or(0, |retry| retry.attempts);
                let retryable = is_retryable_delete_error(&e);
                let has_pending_or_in_flight = !in_flight.is_empty()
                    || all_indices
                        .iter()
                        .any(|idx| !dispatched.contains(idx) && !completed_indices.contains(idx));
                if retryable
                    && retries < max_retries
                    && has_pending_or_in_flight
                {
                    let retry_num = retries + 1;
                    pending_retries.insert(finished_idx, (DeleteRetryFailure { attempts: retry_num, last_error: e }, completion));
                    completed_indices.remove(&finished_idx);
                    dispatched.remove(&finished_idx);
                    retry_pending.insert(finished_idx);
                    let outcome = NonFailureOutcome::retrying(format!(
                        "{} - dependency violation, will retry ({}/{})",
                        format_effect(effect),
                        retry_num,
                        max_retries
                    ));
                    active_progress.finish(outcome);
                } else {
                    let kind = if retries > 0 {
                        let reason = if !retryable {
                            DeleteRetryStop::NotRetryable
                        } else if retries >= max_retries {
                            DeleteRetryStop::LimitReached
                        } else {
                            DeleteRetryStop::NoProgress
                        };
                        DeleteRetryFailure { attempts: retries + 1, last_error: e }.stopped(reason)
                    } else {
                        EffectFailureKind::provider(e)
                    };
                    let timing = format!("took {}", format_duration(duration.get())).dimmed(color_mode);
                    record_destroy_failure(
                        &mut failures,
                        effect,
                        kind,
                        |failure| {
                            emit_destroy_outcome_summary(color_mode,
                                &completed_counter,
                                effect,
                                timing,
                                |summary| active_progress.finish_failed(FailedOutcome::new(
                                    summary,
                                    [failure.to_string()],
                                )),
                            );
                        },
                    );
                    delete_scheduler.complete(completion)?;
                }
            }
        }
    }

        Ok::<(), DeleteScheduleError>(())
    }.await;
    if schedule_result.is_err() { cancelled = true; }

    // Both graceful cancellation and cleanup priority may leave failed deletes
    // waiting for retry. Report those causes before classifying untouched work
    // as skipped. In-flight retries still have an unknown latest outcome.
    if cancelled {
        for &idx in &all_indices {
            if dispatched.contains(&idx) || completed_indices.contains(&idx) {
                continue;
            }
            if let Some(retry) = pending_retries.remove(&idx).map(|(retry, _completion)| retry)
                .or_else(|| active_retries.remove(&idx)) {
                let effect = &resource_info[idx].1;
                record_destroy_failure(
                    &mut failures,
                    effect,
                    retry.stopped(DeleteRetryStop::Cancelled),
                    |failure| {
                        emit_destroy_outcome_summary(color_mode,
                            &completed_counter,
                            effect,
                            "- failed (destroy cancelled before retry)",
                            |summary| progress.failed_line(FailedOutcome::new(
                                summary,
                                [failure.to_string()],
                            )),
                        );
                    },
                );
                dispatched.insert(idx);
                completed_indices.insert(idx);
            }
        }
    }

    // Cleanup-priority abandonment can exit before the normal cancellation
    // drain gets another loop iteration. Finish both active spinners and
    // never-dispatched resources before their backend is dropped.
    let mut active_progress: HashMap<_, _> = in_flight
        .into_iter()
        .map(DestroyInFlight::into_progress)
        .collect();
    if all_indices
        .iter()
        .any(|idx| !completed_indices.contains(idx))
    {
        cancelled = true;
        let interrupted = finish_interrupted_destroy_outcomes(
            &progress,
            &mut active_progress,
            &all_indices,
            &completed_indices,
            &dispatched,
            |idx, outcome, emit| {
                let effect = &resource_info[idx].1;
                let detail = match outcome {
                    InterruptedDestroyOutcome::Skipped => "- skipped (destroy cancelled)",
                    InterruptedDestroyOutcome::Unknown => "- interrupted (outcome unknown)",
                };
                emit_destroy_outcome_summary(color_mode,
                    &completed_counter,
                    effect,
                    detail,
                    |summary| emit(match outcome {
                        InterruptedDestroyOutcome::Skipped => NonFailureOutcome::skipped(summary),
                        InterruptedDestroyOutcome::Unknown => NonFailureOutcome::unknown(summary),
                    }),
                );
            },
        );
        skip_count += interrupted.skipped;
        unknown_count += interrupted.unknown;
    }
    (destroyed_instances.into_instances(), cancelled, schedule_result.err())
        },
    ).await;
    let ((destroyed_instances, cancelled, schedule_error), state_base) = scoped.into_parts();

    Ok(DestroyAfterHeartbeat::Executed(Box::new(DestroyExecuted {
        state_base,
        destroyed_instances,
        planned,
        success_count,
        removed_count,
        failures,
        skip_count,
        unknown_count,
        cancelled,
        schedule_error,
    })))
        },
    )
    .await;
    let (heartbeat_result, lock) = match heartbeat {
        HeartbeatOutcome::Kept { result, lock } => (result, lock),
        HeartbeatOutcome::Lost {
            result: _result,
            lost,
        } => {
            return LockCommandOutcome::Lost(AppError::StateLockLost {
                error: lost.into_error(),
            });
        }
    };

    let project_dir = base_dir.source_label();
    let op_result = async {
        match heartbeat_result? {
            DestroyAfterHeartbeat::Done => Ok(()),
            DestroyAfterHeartbeat::Executed(context) => {
                let DestroyExecuted {
                    state_base,
                    destroyed_instances,
                    planned,
                    success_count,
                    removed_count,
                    failures,
                    skip_count,
                    unknown_count,
                    cancelled,
                    schedule_error,
                } = *context;
                let failure_count = failures.failures().len();
                if cancelled && destroyed_instances.is_empty() && schedule_error.is_none() {
                    println!();
                    println!(
                        "{}",
                        format_destroy_interrupted_summary(
                            success_count,
                            failure_count,
                            skip_count,
                            unknown_count,
                        )
                        .yellow(color_mode)
                        .bold(color_mode)
                    );
                    let (_, saver_error) = state_base.into_parts();
                    return crate::error::StateRecordingFailures::finish(
                        Vec::new(),
                        std::iter::once(AppError::Interrupted)
                            .chain(saver_error)
                            .collect(),
                        &project_dir,
                    );
                }

                println!();
                println!("{}", "Saving state...".cyan(color_mode));

                let finalize_result = finalize_after_execute(
                    FinalizationContext::new(&backend, &project_dir),
                    |persistence| {
                        finalize_destroy(
                            color_mode,
                            FinalizeDestroyInput {
                                backend: backend.as_ref(),
                                lock: lock.as_ref(),
                                state_base,
                                destroyed_instances: &destroyed_instances,
                                planned,
                                shutdown: backend.shutdown(),
                            },
                            persistence,
                            &project_dir,
                        )
                    },
                    cancelled && schedule_error.is_none(),
                )
                .await;

                let mut final_errors = Vec::new();
                if let Err(error) = finalize_result {
                    final_errors.push(error);
                }
                if let Some(error) = schedule_error {
                    if failure_count > 0 || skip_count > 0 || unknown_count > 0 {
                        println!(
                            "{}",
                            destroy_execution_error(
                                success_count,
                                failures.failures(),
                                skip_count,
                                unknown_count
                            )
                        );
                    }
                    final_errors.push(AppError::DeleteSchedule(error));
                }
                if !final_errors.is_empty() {
                    if cancelled {
                        println!();
                        println!(
                            "{}",
                            format_destroy_interrupted_summary(
                                success_count,
                                failure_count,
                                skip_count,
                                unknown_count
                            )
                            .yellow(color_mode)
                            .bold(color_mode)
                        );
                    }
                    crate::error::StateRecordingFailures::finish(
                        Vec::new(),
                        final_errors,
                        &project_dir,
                    )?;
                }

                println!();
                if failure_count == 0 && skip_count == 0 && unknown_count == 0 {
                    let removed_summary = if removed_count > 0 {
                        format!(", {removed_count} removed from state")
                    } else {
                        String::new()
                    };
                    println!(
                        "{}",
                        format!(
                            "Destroy complete! {} resources destroyed{removed_summary}.",
                            success_count
                        )
                        .green(color_mode)
                        .bold(color_mode)
                    );
                    Ok(())
                } else {
                    Err(destroy_execution_error(
                        success_count,
                        failures.failures(),
                        skip_count,
                        unknown_count,
                    ))
                }
            }
        }
    }
    .await;

    LockCommandOutcome::Kept {
        result: op_result,
        lock,
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_destroy_locked(
    runtime: &crate::runtime::CommandRuntime,
    color_mode: crate::output_style::ColorMode,
    parsed: carina_core::parser::InferredFile,
    auto_approve: bool,
    backend: Arc<dyn StateBackend>,
    lock: StateLock,
    refresh: bool,
    force: bool,
    base_dir: &carina_core::paths::ResolvedPath,
    provider_context: &ProviderContext,
    parallelism: NonZeroUsize,
    cancel: ShutdownToken,
) -> Result<(), AppError> {
    let backend = carina_state::PublishedBackend::for_test(backend, &cancel);
    let providers = match ProviderLoad::load(
        runtime,
        &parsed.providers,
        base_dir,
        &mut crate::commands::human_provider_notices(runtime.color_mode()),
    ) {
        Ok(providers) => providers,
        Err(error) => {
            return finish_lock_command(
                color_mode,
                FinalizationContext::new(&backend, &base_dir.source_label()),
                LockCommandOutcome::Kept {
                    result: Err(error),
                    lock,
                },
            )
            .await;
        }
    };
    let parsed = carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed);
    let validated_config = match providers.validate_read_only_config(parsed, base_dir, &[]) {
        Ok(validated_config) => validated_config,
        Err(error) => {
            return finish_lock_command(
                color_mode,
                FinalizationContext::new(&backend, &base_dir.source_label()),
                LockCommandOutcome::Kept {
                    result: Err(error),
                    lock,
                },
            )
            .await;
        }
    };
    let outcome = run_destroy_locked_owned(
        validated_config,
        auto_approve,
        backend.clone(),
        lock,
        refresh,
        force,
        base_dir,
        provider_context,
        parallelism,
        cancel.clone(),
    )
    .await;
    finish_lock_command(
        color_mode,
        FinalizationContext::new(&backend, &base_dir.source_label()),
        outcome,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_destroy_locked_with_ctx(
    validated_config: ValidatedConfig<carina_core::parser::ExpandedInferredFile>,
    auto_approve: bool,
    backend: Arc<dyn StateBackend>,
    lock: StateLock,
    refresh: bool,
    force: bool,
    base_dir: &carina_core::paths::ResolvedPath,
    provider_context: &ProviderContext,
    parallelism: NonZeroUsize,
    cancel: ShutdownToken,
) -> Result<(), AppError> {
    let backend = carina_state::PublishedBackend::for_test(backend, &cancel);
    let color_mode = validated_config.context().runtime().color_mode();
    let outcome = run_destroy_locked_owned(
        validated_config,
        auto_approve,
        backend.clone(),
        lock,
        refresh,
        force,
        base_dir,
        provider_context,
        parallelism,
        cancel.clone(),
    )
    .await;
    finish_lock_command(
        color_mode,
        FinalizationContext::new(&backend, &base_dir.source_label()),
        outcome,
    )
    .await
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct DestroyReadyResultBarrier {
    reached: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
    shutdown: ShutdownToken,
}

#[cfg(test)]
impl DestroyReadyResultBarrier {
    fn new(shutdown: ShutdownToken) -> Self {
        Self {
            reached: std::sync::Arc::new(tokio::sync::Notify::new()),
            release: std::sync::Arc::new(tokio::sync::Notify::new()),
            shutdown,
        }
    }

    pub(crate) async fn reached(&self) {
        self.reached.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

#[cfg(test)]
pub(crate) struct DestroySuccessCancelHook {
    threshold: usize,
    trigger: TestShutdownTrigger,
    shutdown: ShutdownToken,
}

#[cfg(test)]
pub(crate) fn set_destroy_success_cancel_after(
    runtime: &crate::runtime::CommandRuntime,
    threshold: usize,
    trigger: TestShutdownTrigger,
    shutdown: ShutdownToken,
) {
    *runtime
        .test_hooks()
        .destroy_success
        .lock()
        .expect("destroy success cancel hook lock") = Some(DestroySuccessCancelHook {
        threshold,
        trigger,
        shutdown,
    });
}

#[cfg(test)]
pub(crate) fn install_destroy_ready_result_barrier(
    runtime: &crate::runtime::CommandRuntime,
    shutdown: ShutdownToken,
) -> DestroyReadyResultBarrier {
    let barrier = DestroyReadyResultBarrier::new(shutdown);
    *runtime
        .test_hooks()
        .destroy_ready
        .lock()
        .expect("destroy ready result barrier lock") = Some(barrier.clone());
    barrier
}

#[cfg(test)]
pub(crate) async fn observe_destroy_result_ready_for_tests(
    runtime: &crate::runtime::CommandRuntime,
    shutdown: &ShutdownToken,
) {
    let barrier = {
        let mut barrier = runtime
            .test_hooks()
            .destroy_ready
            .lock()
            .expect("destroy ready result barrier lock");
        if barrier.as_ref().is_some_and(|barrier| {
            carina_core::shutdown::testing::same_shutdown_channel(&barrier.shutdown, shutdown)
        }) {
            barrier.take()
        } else {
            None
        }
    };
    if let Some(barrier) = barrier {
        barrier.reached.notify_one();
        barrier.release.notified().await;
    }
}

#[cfg(not(test))]
async fn observe_destroy_result_ready_for_tests(
    _runtime: &crate::runtime::CommandRuntime,
    _shutdown: &ShutdownToken,
) {
}

#[cfg(test)]
pub(crate) fn observe_destroy_success_for_tests(
    runtime: &crate::runtime::CommandRuntime,
    success_count: usize,
    _resource_id: &ResourceId,
    cancel: &ShutdownToken,
) {
    if let Some(hook) = runtime
        .test_hooks()
        .destroy_success
        .lock()
        .expect("destroy success cancel hook lock")
        .as_ref()
        && carina_core::shutdown::testing::same_shutdown_channel(&hook.shutdown, cancel)
        && success_count == hook.threshold
    {
        hook.trigger.request_graceful_shutdown();
    }
}

#[cfg(not(test))]
fn observe_destroy_success_for_tests(
    _runtime: &crate::runtime::CommandRuntime,
    _success_count: usize,
    _resource_id: &ResourceId,
    _cancel: &ShutdownToken,
) {
}

#[cfg(test)]
fn build_destroy_delete_effects(
    resources: &[ResolvedResource],
    current: &HashMap<ResourceId, Current>,
    state: Option<&StateFile>,
) -> (Vec<Effect>, Vec<PlanError>) {
    // Legacy unit fixtures supply current observations separately. Assemble
    // their authoritative rows here, without exposing a production bypass.
    let mut source = state.cloned().unwrap_or_default();
    for resource in resources {
        let stored = source.find_resource_for_id(&resource.id).cloned();
        let mut row = match current.get(&resource.id) {
            Some(Current::Present(present)) => carina_state::ResourceState::try_applied(
                resource.id.resource_type.clone(),
                resource.identity().clone(),
                resource.id.provider.clone(),
                present.identifier().as_str(),
            )
            .unwrap(),
            _ => carina_state::ResourceState::new(
                resource.id.resource_type.clone(),
                resource.identity().clone(),
                resource.id.provider.clone(),
            ),
        };
        if let Some(stored) = stored {
            row.update_directives(stored.directives().clone());
            row.deposed = stored.deposed;
            row.dependency_bindings = stored.dependency_bindings;
        }
        row = row.with_provider_instance_for_test(resource.id.provider_instance.clone());
        row.binding = resource.binding.clone();
        source.upsert_resource(row).unwrap();
    }
    let rows = source.planning_rows();
    carina_core::planning_state::build_destroy_delete_effects(resources, current, &rows)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DestroyPlanCounts {
    to_destroy: usize,
    guarded: usize,
}

fn destroy_plan_counts(
    delete_effect_count: usize,
    prevent_destroy_count: usize,
) -> DestroyPlanCounts {
    DestroyPlanCounts {
        to_destroy: delete_effect_count,
        guarded: prevent_destroy_count,
    }
}

fn should_skip_destroy_execution(delete_effect_count: usize) -> bool {
    delete_effect_count == 0
}

fn format_destroy_interrupted_summary(
    success_count: usize,
    failure_count: usize,
    skip_count: usize,
    unknown_count: usize,
) -> String {
    format!(
        "Destroy interrupted. {success_count} succeeded, {failure_count} failed, \
         {skip_count} skipped, {unknown_count} outcome{} unknown.",
        if unknown_count == 1 { "" } else { "s" }
    )
}

fn format_destroy_failure_summary(
    success_count: usize,
    failure_count: usize,
    skip_count: usize,
    unknown_count: usize,
) -> String {
    if unknown_count == 0 {
        return format!(
            "Destroy failed. {success_count} succeeded, {failure_count} failed, \
             {skip_count} skipped."
        );
    }
    format!(
        "Destroy failed. {success_count} succeeded, {failure_count} failed, \
         {skip_count} skipped, {unknown_count} outcome{} unknown.",
        if unknown_count == 1 { "" } else { "s" }
    )
}

async fn dispatch_timed_delete(
    delete: carina_core::executor::ScheduledDelete,
    provider: &dyn HostProvider,
    schemas: &carina_core::schema::SchemaRegistry,
) -> (
    (
        Result<(), HostError>,
        carina_core::executor::DeleteCompletion,
    ),
    ProviderCallTime,
) {
    // Each retry measures only its own delete attempt, matching apply.
    measure(delete.dispatch(provider, schemas)).await
}

fn emit_destroy_outcome_summary(
    color_mode: crate::output_style::ColorMode,
    completed_counter: &ProgressCounter,
    effect: &Effect,
    detail: impl std::fmt::Display,
    emit: impl FnOnce(String),
) {
    completed_counter.emit_terminal(|progress| {
        let counter = format_progress(progress).dimmed(color_mode);
        emit(format!("{} {} {}", format_effect(effect), detail, counter));
    });
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InterruptedDestroyOutcome {
    Skipped,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct InterruptedDestroyCounts {
    skipped: usize,
    unknown: usize,
}

fn finish_interrupted_destroy_outcomes(
    progress: &ProgressBackend<usize>,
    active_progress: &mut HashMap<usize, ProgressGuard<'_, usize>>,
    all_indices: &[usize],
    completed_indices: &HashSet<usize>,
    dispatched: &HashSet<usize>,
    mut emit_outcome: impl FnMut(usize, InterruptedDestroyOutcome, &mut dyn FnMut(NonFailureOutcome)),
) -> InterruptedDestroyCounts {
    let mut counts = InterruptedDestroyCounts::default();
    for &idx in all_indices {
        if completed_indices.contains(&idx) {
            continue;
        }
        let kind = if dispatched.contains(&idx) {
            counts.unknown += 1;
            InterruptedDestroyOutcome::Unknown
        } else {
            counts.skipped += 1;
            InterruptedDestroyOutcome::Skipped
        };
        emit_outcome(idx, kind, &mut |outcome| {
            if kind == InterruptedDestroyOutcome::Unknown {
                active_progress
                    .remove(&idx)
                    .expect("dispatched destroy effect must own progress")
                    .finish(outcome);
            } else {
                progress.outcome_line(outcome);
            }
        });
    }
    assert!(
        active_progress.is_empty(),
        "every in-flight destroy effect must receive an interrupted outcome"
    );
    counts
}

fn topological_delete_order(
    delete_count: usize,
    deletion_deps: &HashMap<usize, BTreeSet<usize>>,
    depths: &[usize],
    names: &[String],
) -> Result<Vec<usize>, String> {
    let mut emitted = HashSet::new();
    let mut order = Vec::with_capacity(delete_count);

    while order.len() < delete_count {
        let ready = (0..delete_count)
            .filter(|idx| {
                !emitted.contains(idx)
                    && deletion_deps
                        .get(idx)
                        .is_none_or(|deps| deps.iter().all(|dep| emitted.contains(dep)))
            })
            .max_by(|left, right| {
                depths[*left]
                    .cmp(&depths[*right])
                    .then_with(|| names[*right].cmp(&names[*left]))
                    .then_with(|| right.cmp(left))
            });

        let Some(idx) = ready else {
            return Err(format!(
                "Circular dependency detected: {}",
                cycle_path(delete_count, deletion_deps, names)
            ));
        };

        emitted.insert(idx);
        order.push(idx);
    }

    Ok(order)
}

fn compute_delete_depths(
    delete_count: usize,
    deletion_deps: &HashMap<usize, BTreeSet<usize>>,
) -> Vec<usize> {
    let mut create_parents: HashMap<usize, BTreeSet<usize>> = HashMap::new();
    #[allow(clippy::iter_over_hash_type)]
    // keyed rebuild: reverse dependency sets union duplicate edges idempotently
    for (&parent, children) in deletion_deps {
        for &child in children {
            create_parents.entry(child).or_default().insert(parent);
        }
    }

    let mut memo = HashMap::new();
    (0..delete_count)
        .map(|idx| compute_delete_depth(idx, &create_parents, &mut memo, &mut HashSet::new()))
        .collect()
}

fn compute_delete_depth(
    idx: usize,
    create_parents: &HashMap<usize, BTreeSet<usize>>,
    memo: &mut HashMap<usize, usize>,
    visiting: &mut HashSet<usize>,
) -> usize {
    if let Some(depth) = memo.get(&idx) {
        return *depth;
    }
    if !visiting.insert(idx) {
        return 0;
    }
    let depth = create_parents
        .get(&idx)
        .map(|parents| {
            parents
                .iter()
                .map(|parent| compute_delete_depth(*parent, create_parents, memo, visiting) + 1)
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    visiting.remove(&idx);
    memo.insert(idx, depth);
    depth
}

fn cycle_path(
    delete_count: usize,
    deletion_deps: &HashMap<usize, BTreeSet<usize>>,
    names: &[String],
) -> String {
    fn dfs(
        idx: usize,
        deletion_deps: &HashMap<usize, BTreeSet<usize>>,
        visiting: &mut Vec<usize>,
        visited: &mut HashSet<usize>,
    ) -> Option<Vec<usize>> {
        if let Some(pos) = visiting.iter().position(|node| *node == idx) {
            let mut path = visiting[pos..].to_vec();
            path.push(idx);
            return Some(path);
        }
        if !visited.insert(idx) {
            return None;
        }
        visiting.push(idx);
        if let Some(deps) = deletion_deps.get(&idx) {
            let mut sorted: Vec<_> = deps.iter().copied().collect();
            sorted.sort_unstable();
            for dep in sorted {
                if let Some(path) = dfs(dep, deletion_deps, visiting, visited) {
                    return Some(path);
                }
            }
        }
        visiting.pop();
        None
    }

    let mut visited = HashSet::new();
    for idx in 0..delete_count {
        if let Some(path) = dfs(idx, deletion_deps, &mut Vec::new(), &mut visited) {
            return path
                .into_iter()
                .map(|idx| names.get(idx).cloned().unwrap_or_else(|| idx.to_string()))
                .collect::<Vec<_>>()
                .join(" -> ");
        }
    }
    "<unknown>".to_string()
}

pub(crate) struct FinalizeDestroyInput<'a> {
    pub backend: &'a dyn StateBackend,
    pub lock: StateLockRef<'a>,
    pub state_base: FinalStateBase,
    pub destroyed_instances: &'a [DestroyedInstance],
    pub planned: PlannedDeletes,
    pub shutdown: &'a ShutdownToken,
}

pub(crate) async fn finalize_destroy(
    color_mode: crate::output_style::ColorMode,
    input: FinalizeDestroyInput<'_>,
    persistence: StatePersistence<'_>,
    project_dir: &Path,
) -> Result<(), AppError> {
    let (mut state, saver_error) = input.state_base.into_parts();

    let completion =
        DestroyCompletion::judge(input.planned, input.destroyed_instances, input.shutdown);
    apply_destroy_to_state(
        &mut state,
        input.destroyed_instances,
        DestroyStateWrite::Final(completion),
    );

    let written = match input.lock.mode() {
        StateLockMode::Held(lock) => {
            crate::commands::apply::save_state_locked_after_execute(
                input.backend,
                lock,
                &mut state,
                persistence,
            )
            .await
        }
        StateLockMode::Disabled(disabled) => {
            crate::commands::apply::save_state_unlocked_after_execute(
                input.backend,
                disabled,
                &mut state,
                persistence,
            )
            .await
        }
    };
    if written.is_ok() {
        println!(
            "  {} State saved (serial: {})",
            "✓".green(color_mode),
            state.serial
        );
    }
    crate::error::StateRecordingFailures::finish(
        Vec::new(),
        written.err().into_iter().chain(saver_error).collect(),
        project_dir,
    )
}

#[cfg(test)]
mod tests {
    use crate::provider_text_fixtures::BindProviderText;
    use carina_core::provider::HostError as ProviderError;
    use carina_core::shutdown::testing::shutdown_channel;

    use super::*;
    use crate::provider_upstream_test_support::{
        ProviderConfigCaptureFactory, provider_default_tags_local_resource_fixture,
        provider_default_tags_missing_upstream_fixture, provider_upstream_fixture,
    };
    use crate::test_support::resolved;
    use std::sync::{Arc, Mutex};

    fn absolute_binding(name: &str) -> carina_core::resource::AbsoluteBindingAddress {
        crate::absolute_binding_for_test(name)
    }

    #[path = "cancellation_fixture.rs"]
    mod cancellation_fixture;

    use cancellation_fixture::DestroyCancellationFixture;

    #[tokio::test(start_paused = true)]
    async fn parallel_delete_timings_exclude_queue_and_render_delay() {
        use crate::test_support::serial_provider::SerialProvider;
        use carina_core::executor::{DeleteRelease, DeleteScheduler};
        use carina_core::provider::AppliedIdentifier;
        use carina_core::schema::SchemaRegistry;
        use std::time::Duration;

        let provider = crate::provider_text_fixtures::boundary(Box::new(SerialProvider::default()));
        let schemas = SchemaRegistry::new();
        let mut plan = Plan::new();
        for name in ["first", "second"] {
            plan.add(Effect::Delete {
                id: ResolvedResourceId::new(ResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    name,
                    None,
                )),
                identifier: AppliedIdentifier::new(name).unwrap(),
                generation: EffectGeneration::Current,
                directives: Default::default(),
                binding: None,
                dependencies: Default::default(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            });
        }
        let plan = plan.admit(&schemas).unwrap();
        let mut scheduler = DeleteScheduler::for_test(&plan, &[], &Default::default()).unwrap();
        let calls = FuturesUnordered::new();
        for index in 0..2 {
            let Some(DeleteRelease::Ready(delete)) = scheduler.release(index).unwrap() else {
                panic!("delete ready")
            };
            calls.push(dispatch_timed_delete(delete, &provider, &schemas));
        }
        let results: Vec<_> = calls.collect().await;
        tokio::time::sleep(Duration::from_secs(100)).await;
        assert_eq!(results.len(), 2);
        for ((result, completion), duration) in results {
            result.unwrap();
            scheduler.complete(completion).unwrap();
            assert_eq!(duration.get(), Duration::from_secs(3));
            assert_eq!(format_duration(duration.get()), "3.0s");
        }
    }

    #[tokio::test]
    async fn destroy_dispatches_only_scheduler_released_deletes() {
        use carina_core::executor::{DeleteRelease, DeleteScheduler};
        use carina_core::provider::AppliedIdentifier;
        use carina_core::schema::SchemaRegistry;
        use carina_provider_mock::{
            ConfiguredBuiltinMock, MockBehavior, MockObservations, MockScope,
        };

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("deletes.log");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                observations: MockObservations {
                    delete_log: Some(log.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
            MockScope::memory(),
        )
        .create_provider()
        .into_inner_for_test();
        let parent = ResolvedResourceId::try_new(ResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "parent",
            None,
        ))
        .unwrap();
        let child = ResolvedResourceId::try_new(ResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "child",
            None,
        ))
        .unwrap();
        let mut plan = Plan::new();
        for (id, dependencies) in [
            (parent.clone(), Default::default()),
            (
                child.clone(),
                carina_core::resource::StateDestroyDependencies::from_test_dependencies(
                    std::iter::once(parent),
                ),
            ),
        ] {
            plan.add(Effect::Delete {
                identifier: AppliedIdentifier::new(id.identity_str()).unwrap(),
                id,
                generation: EffectGeneration::Current,
                directives: Default::default(),
                binding: None,
                dependencies: dependencies.into(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            });
        }
        let schemas = SchemaRegistry::new();
        let plan = plan.admit(&schemas).unwrap();
        let mut scheduler = DeleteScheduler::for_test(&plan, &[], &Default::default()).unwrap();
        assert!(
            scheduler.release(0).unwrap().is_none(),
            "parent must wait for child"
        );
        let Some(DeleteRelease::Ready(child_delete)) = scheduler.release(1).unwrap() else {
            panic!("scheduler must release the leaf first");
        };
        assert!(
            scheduler.release(1).unwrap().is_none(),
            "one permit per attempt"
        );
        assert!(
            scheduler.release(0).unwrap().is_none(),
            "dispatch alone is not completion"
        );
        let provider = crate::provider_text_fixtures::boundary(Box::new(provider));
        let (result, completion) = child_delete.dispatch(&provider, &schemas).await;
        result.unwrap();
        assert!(
            scheduler.release(0).unwrap().is_none(),
            "completion must be recorded"
        );
        scheduler.complete(completion).unwrap();
        let Some(DeleteRelease::Ready(parent_delete)) = scheduler.release(0).unwrap() else {
            panic!("completed leaf must release its parent");
        };
        let (result, completion) = parent_delete.dispatch(&provider, &schemas).await;
        result.unwrap();
        scheduler.complete(completion).unwrap();
        assert!(scheduler.release(0).unwrap().is_none());
        assert_eq!(
            std::fs::read_to_string(log).unwrap(),
            "test.resource.child\ntest.resource.parent\n"
        );
    }

    #[test]
    fn destroy_stall_matches_apply_scc_and_no_progress_classification() {
        let effects = ["first", "second", "blocked", "external"].map(|name| {
            Effect::Create(carina_core::resource::ResolvedResource::new(
                (carina_core::resource::Resource::new("test.resource", name)).into_value_snapshot(),
            ))
        });
        for (dependencies, remaining) in [
            (
                HashMap::from([
                    (0, BTreeSet::from([1])),
                    (1, BTreeSet::from([0])),
                    (2, BTreeSet::from([0])),
                ]),
                HashSet::from([0, 1, 2]),
            ),
            (
                HashMap::from([(2, BTreeSet::from([3]))]),
                HashSet::from([2]),
            ),
        ] {
            let completed = HashSet::new();
            let apply = carina_core::executor::classify_stalled_effects(
                &effects,
                &dependencies,
                &remaining,
                &completed,
            );
            let destroy = classify_destroy_stall(&effects, &dependencies, &remaining, &completed);
            let render = |failures: Vec<(usize, EffectFailureKind)>| {
                failures
                    .into_iter()
                    .map(|(idx, kind)| (idx, format!("{kind:?}")))
                    .collect::<Vec<_>>()
            };
            assert_eq!(render(destroy), render(apply));
        }
    }

    #[test]
    fn delete_retry_no_progress_does_not_claim_unattempted_retries_were_exhausted() {
        for attempts in [1, 2] {
            let effect: Effect = Effect::Create(carina_core::resource::ResolvedResource::new(
                (Resource::new("test.resource", "blocked")).into_value_snapshot(),
            ));
            let failure = EffectFailure::new(
                &effect,
                DeleteRetryFailure {
                    attempts,
                    last_error: ProviderError::api_error("DependencyViolation: eni-distinctive")
                        .with_retryability(
                            carina_core::provider_text::Retryability::DependencyBlocked,
                        ),
                }
                .stopped(DeleteRetryStop::NoProgress),
            );
            let rendered = failure.to_string();
            assert!(!rendered.contains("retries exhausted"), "{rendered}");
            assert!(
                rendered.contains("no other deletes can make progress"),
                "{rendered}"
            );
            assert!(rendered.contains("eni-distinctive"), "{rendered}");
        }
    }

    #[test]
    fn exhausted_delete_retry_retains_typed_provider_source_in_final_report() {
        let effect: Effect = Effect::Delete {
            id: ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "blocked",
                None,
            ),
            identifier: carina_core::provider::AppliedIdentifier::new("blocked-id").unwrap(),
            generation: EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding("blocked")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let mut sink = FailureSink::default();
        let mut streamed = String::new();
        let kind = DeleteRetryFailure {
            attempts: 2,
            last_error: carina_core::provider::ProviderError::internal_caused_by(
                "DependencyViolation",
                std::io::Error::other("blocking ENI eni-distinctive"),
            )
            .with_retryability(carina_core::provider_text::Retryability::DependencyBlocked)
            .into_host_for_test(),
        }
        .stopped(DeleteRetryStop::NoProgress);
        record_destroy_failure(&mut sink, &effect, kind, |failure| {
            streamed = failure.to_string();
        });
        assert!(
            streamed.contains("blocking ENI eni-distinctive"),
            "{streamed}"
        );
        let AppError::ExecutionFailed(report) = destroy_execution_error(0, sink.failures(), 0, 0)
        else {
            panic!("destroy final report must retain typed failures");
        };
        let EffectFailureKind::Provider { error, .. } = report.failures()[0].kind() else {
            panic!("retry exhaustion must stay a provider failure");
        };
        assert!(error.as_error().source().unwrap().is::<ProviderError>());
        assert!(
            report.failures()[0]
                .to_string()
                .contains("blocking ENI eni-distinctive")
        );
        assert!(
            report
                .to_string()
                .contains("delete mock.test.resource.blocked: provider error")
        );
        assert!(!report.to_string().contains("blocking ENI eni-distinctive"));
    }

    #[test]
    fn destroy_final_error_retains_failed_endpoint_and_source() {
        let effect: Effect = Effect::Create(carina_core::resource::ResolvedResource::new(
            (carina_core::resource::Resource::new("test.resource", "failed")).into_value_snapshot(),
        ));
        let failure = EffectFailure::new(
            &effect,
            EffectFailureKind::provider_with_context(
                "delete context",
                std::io::Error::other("root detail"),
            ),
        );
        let error = destroy_execution_error(0, &[failure], 0, 0);
        let rendered = error.to_string();
        assert!(
            rendered.contains("create test.resource.failed: provider error")
                && !rendered.contains("root detail"),
            "{rendered}"
        );
        let AppError::ExecutionFailed(report) = error else {
            panic!("destroy failures must remain typed");
        };
        assert_eq!(report.failures().len(), 1);
        assert!(report.failures()[0].to_string().contains("root detail"));
    }

    #[derive(Clone, Default)]
    struct SharedProgressWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for SharedProgressWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn interrupted_destroy_finishes_in_flight_and_undispatched_outcomes() {
        let output = SharedProgressWriter::default();
        let progress =
            ProgressBackend::plain(crate::output_style::ColorMode::Plain, output.clone());
        let mut active_progress =
            HashMap::from([(0, progress.start_indexed(0, "Delete in-flight"))]);
        let completed = HashSet::from([2]);
        let dispatched = HashSet::from([0]);

        let counts = finish_interrupted_destroy_outcomes(
            &progress,
            &mut active_progress,
            &[0, 1, 2],
            &completed,
            &dispatched,
            |idx, outcome, emit| {
                emit(match outcome {
                    InterruptedDestroyOutcome::Unknown => NonFailureOutcome::unknown(format!(
                        "Delete resource-{idx} - interrupted (outcome unknown)"
                    )),
                    InterruptedDestroyOutcome::Skipped => NonFailureOutcome::skipped(format!(
                        "Delete resource-{idx} - skipped (destroy cancelled)"
                    )),
                })
            },
        );

        assert_eq!(
            counts,
            InterruptedDestroyCounts {
                skipped: 1,
                unknown: 1,
            }
        );
        assert_eq!(
            String::from_utf8(output.0.lock().unwrap().clone()).unwrap(),
            concat!(
                "  ? Delete resource-0 - interrupted (outcome unknown)\n",
                "  ⊘ Delete resource-1 - skipped (destroy cancelled)\n",
            )
        );
    }

    #[test]
    #[should_panic(expected = "dispatched destroy effect must own progress")]
    fn interrupted_destroy_requires_progress_for_dispatched_effect() {
        let output = SharedProgressWriter::default();
        let progress = ProgressBackend::plain(crate::output_style::ColorMode::Plain, output);
        let mut active_progress = HashMap::new();

        finish_interrupted_destroy_outcomes(
            &progress,
            &mut active_progress,
            &[0],
            &HashSet::new(),
            &HashSet::from([0]),
            |idx, outcome, emit| {
                emit(match outcome {
                    InterruptedDestroyOutcome::Unknown => NonFailureOutcome::unknown(format!(
                        "Delete resource-{idx} - interrupted (outcome unknown)"
                    )),
                    InterruptedDestroyOutcome::Skipped => unreachable!(),
                })
            },
        );
    }

    #[test]
    fn destroy_summaries_keep_unknown_outcomes_separate_from_skips() {
        assert_eq!(
            format_destroy_interrupted_summary(1, 2, 3, 1),
            "Destroy interrupted. 1 succeeded, 2 failed, 3 skipped, 1 outcome unknown."
        );
        assert_eq!(
            format_destroy_interrupted_summary(1, 2, 3, 2),
            "Destroy interrupted. 1 succeeded, 2 failed, 3 skipped, 2 outcomes unknown."
        );
        assert_eq!(
            format_destroy_failure_summary(1, 2, 3, 0),
            "Destroy failed. 1 succeeded, 2 failed, 3 skipped."
        );
    }

    #[tokio::test]
    async fn scheduling_error_after_successful_delete_still_persists_that_delete() {
        let directory = tempfile::tempdir().unwrap();
        let backend: Arc<dyn StateBackend> =
            crate::commands::local_backend_for_test(directory.path().join("state.json")).into();
        let lock = StateLock::disabled_for_test();
        let StateLockMode::Disabled(disabled) = lock.as_ref().mode() else {
            unreachable!()
        };
        let writer = crate::commands::shared::incremental_state_saver::MidRunStateWriter::unlocked(
            Arc::clone(&backend),
            disabled,
        );
        let mut state = StateFile::new();
        for identity in ["deleted", "kept"] {
            state
                .upsert_resource(
                    carina_state::ResourceState::try_applied(
                        "test.resource",
                        identity,
                        "mock",
                        identity,
                    )
                    .unwrap(),
                )
                .unwrap();
        }
        state.insert_export_json_for_test("surviving_export", serde_json::json!("value"));
        let exports = state.exports.clone();
        let planned =
            PlannedDeletes::for_test(["deleted", "kept"].map(|identity| DestroyedInstance {
                id: ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    identity,
                    None,
                ),
                generation: EffectGeneration::Current,
            }));
        let writes = StateSaverWrites::snapshots(
            state,
            writer,
            |mut state, deleted: &Vec<DestroyedInstance>| {
                apply_destroy_to_state(&mut state, deleted, DestroyStateWrite::Checkpoint);
                Ok(state)
            },
        );
        let scoped =
            IncrementalStateSaver::scope(writes, &ShutdownToken::running(), |handle| async {
                let mut destroyed = DestroyedInstances::new(handle.into_publisher());
                let error = record_destroyed_before_completion(
                    &mut destroyed,
                    DestroyedInstance {
                        id: ResolvedResourceId::with_provider_identity(
                            "mock",
                            "test.resource",
                            "deleted",
                            None,
                        ),
                        generation: EffectGeneration::Current,
                    },
                    || Err(DeleteScheduleError::ForeignCompletion),
                );
                (destroyed.into_instances(), error)
            })
            .await;
        let ((destroyed, schedule_result), state_base) = scoped.into_parts();
        assert!(matches!(
            schedule_result,
            Err(DeleteScheduleError::ForeignCompletion)
        ));
        finalize_destroy(
            crate::output_style::ColorMode::Plain,
            FinalizeDestroyInput {
                backend: backend.as_ref(),
                lock: lock.as_ref(),
                state_base,
                destroyed_instances: &destroyed,
                planned,
                shutdown: &ShutdownToken::running(),
            },
            StatePersistence::Normal,
            directory.path(),
        )
        .await
        .unwrap();
        let saved = backend.read_state().await.unwrap().unwrap();
        assert!(
            saved
                .find_resource("mock", "test.resource", "deleted")
                .is_none()
        );
        assert!(
            saved
                .find_resource("mock", "test.resource", "kept")
                .is_some()
        );
        assert_eq!(saved.exports, exports);
    }

    #[test]
    fn destroyed_instances_owner_publishes_snapshots_and_derives_final_view() {
        let first = DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("mock", "test.resource", "first", None),
            generation: EffectGeneration::Current,
        };
        let second = DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("mock", "test.resource", "second", None),
            generation: EffectGeneration::Current,
        };
        let (publisher, receiver) = tokio::sync::watch::channel(None);
        let mut completed = DestroyedInstances::new(publisher);

        completed.record(first.clone());
        let checkpoint = receiver
            .borrow()
            .clone()
            .expect("recording a destroy must publish its checkpoint");
        completed.record(second.clone());

        assert_eq!(checkpoint.len(), 1);
        assert_eq!(checkpoint[0].id, first.id);

        let final_instances = completed.into_instances();
        assert_eq!(final_instances.len(), 2);
        assert_eq!(final_instances[0].id, first.id);
        assert_eq!(final_instances[1].id, second.id);
    }

    fn expect_valid_destroy_effects(result: (Vec<Effect>, Vec<PlanError>)) -> Vec<Effect> {
        let (effects, errors) = result;
        assert!(
            errors.is_empty(),
            "unexpected destroy plan errors: {errors:?}"
        );
        effects
    }

    #[tokio::test]
    async fn destroy_resolves_provider_config_from_upstream_state_before_construction() {
        let (_temp, downstream, parsed) = provider_upstream_fixture();
        let parsed = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::module_resolver::resolve_modules_with_providerless_config(
                    carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed),
                    &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
                    session,
                    &carina_core::schema::SchemaRegistry::new(),
                    carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
                )
                .expect("test fixture crosses module resolution")
            },
        )
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("provider upstream fixture has no parser placeholders");
        let received_role_arn = Arc::new(Mutex::new(None));
        let provider_configs = parsed.providers.clone();
        let validated_config = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            parsed,
            vec![Box::new(ProviderConfigCaptureFactory {
                received_role_arn: Arc::clone(&received_role_arn),
            })],
            &provider_configs,
        );
        let mut state = StateFile::new();
        state
            .upsert_resource(
                carina_state::ResourceState::try_applied("thing", "orphan", "test", "orphan")
                    .expect("fixture identifier is non-empty"),
            )
            .unwrap();
        let state_path = downstream.join(carina_state::LocalBackend::DEFAULT_STATE_FILE);
        std::fs::write(
            &state_path,
            carina_core::utils::pretty_with_newline(&state).unwrap(),
        )
        .unwrap();
        let backend = crate::commands::local_backend_for_test(state_path);

        run_destroy_locked_with_ctx(
            validated_config,
            true,
            std::sync::Arc::from(backend),
            StateLock::disabled_for_test(),
            false,
            true,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            NonZeroUsize::new(1).unwrap(),
            ShutdownToken::running(),
        )
        .await
        .expect("destroy must construct the provider from resolved upstream attributes");

        carina_core::assert_differ_eq!(
            *received_role_arn.lock().unwrap(),
            Some(Value::Concrete(ConcreteValue::String(
                "arn:aws:iam::123456789012:role/upstream".into()
            )))
        );
    }

    #[tokio::test]
    async fn destroy_provider_resolution_ignores_unrelated_missing_upstream_state() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let (_temp, downstream, _) = provider_upstream_fixture();
        let unrelated = downstream.parent().unwrap().join("unrelated");
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(
            unrelated.join("main.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .unwrap();
        std::fs::write(
            downstream.join("unrelated.crn"),
            "let unrelated = upstream_state { source = '../unrelated' }\n",
        )
        .unwrap();
        let parsed = load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
        )
        .unwrap()
        .parsed
        .into_parsed();

        let backend =
            crate::commands::local_backend_for_test(downstream.join("missing-local-state.json"));
        run_destroy_locked(
            &crate::test_support::TestCommandRuntime::new(),
            color_mode,
            parsed,
            true,
            std::sync::Arc::from(backend),
            StateLock::disabled_for_test(),
            false,
            true,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            NonZeroUsize::new(1).unwrap(),
            ShutdownToken::running(),
        )
        .await
        .expect("destroy must not load an upstream unused by provider configuration");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn destroy_helper_releases_passed_lock_when_provider_load_hard_fails() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let project = tempfile::tempdir().unwrap();
        let source = format!(
            "file://{}",
            project.path().join("missing-provider.wasm").display()
        )
        .parse()
        .unwrap();
        let provider_config = carina_core::parser::ProviderConfig {
            name: "mock".to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: Some(source),
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        };
        let mut parsed = carina_core::parser::InferredFile::default();
        parsed.providers = vec![provider_config.clone(), provider_config];
        let state_path = project.path().join("state.json");
        let lock_path = state_path.with_extension("lock");
        let backend: Arc<dyn StateBackend> =
            Arc::from(crate::commands::local_backend_for_test(state_path));
        let lock = backend
            .acquire_lock("destroy", carina_core::shutdown::testing::cleanup_section())
            .await
            .unwrap();
        assert!(lock_path.exists(), "fixture must hold the lock");

        let error = run_destroy_locked(
            &crate::test_support::TestCommandRuntime::new(),
            color_mode,
            parsed,
            true,
            Arc::clone(&backend),
            StateLock::held(lock),
            false,
            true,
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            NonZeroUsize::new(1).unwrap(),
            ShutdownToken::running(),
        )
        .await
        .expect_err("duplicate sourced providers must hard-fail loading");

        assert!(
            error.to_string().contains("declared more than once"),
            "unexpected loader error: {error}"
        );
        assert!(!lock_path.exists(), "load failure must release the lock");
    }

    #[tokio::test]
    async fn destroy_provider_resolution_reports_referenced_missing_upstream_state() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let (_temp, downstream, parsed) = provider_upstream_fixture();
        std::fs::remove_file(
            downstream
                .parent()
                .unwrap()
                .join("upstream")
                .join(carina_state::LocalBackend::DEFAULT_STATE_FILE),
        )
        .unwrap();
        let backend =
            crate::commands::local_backend_for_test(downstream.join("missing-local-state.json"));

        let error = match run_destroy_locked(
            &crate::test_support::TestCommandRuntime::new(),
            color_mode,
            parsed,
            true,
            std::sync::Arc::from(backend),
            StateLock::disabled_for_test(),
            false,
            true,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            NonZeroUsize::new(1).unwrap(),
            ShutdownToken::running(),
        )
        .await
        {
            Ok(_) => panic!("destroy must fail when provider-referenced state is missing"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(message.contains("upstream_state 'mgmt'"), "{message}");
        assert!(message.contains("no state found"), "{message}");
        assert!(
            message.contains("required by provider 'test' attribute 'role_arn'"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn destroy_allows_default_tags_referencing_local_computed_attributes() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let (_temp, base_dir, parsed) = provider_default_tags_local_resource_fixture();
        let backend = crate::commands::local_backend_for_test(base_dir.join("state.json"));

        run_destroy_locked(
            &crate::test_support::TestCommandRuntime::new(),
            color_mode,
            parsed,
            true,
            std::sync::Arc::from(backend),
            StateLock::disabled_for_test(),
            false,
            true,
            &carina_core::paths::ResolvedPath::new(&base_dir).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            NonZeroUsize::new(1).unwrap(),
            ShutdownToken::running(),
        )
        .await
        .expect("destroy must defer provider default tags until resource normalization");
    }

    #[tokio::test]
    async fn destroy_ignores_missing_upstream_referenced_only_by_default_tags() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let (_temp, base_dir, parsed) = provider_default_tags_missing_upstream_fixture();
        let backend = crate::commands::local_backend_for_test(base_dir.join("state.json"));

        run_destroy_locked(
            &crate::test_support::TestCommandRuntime::new(),
            color_mode,
            parsed,
            true,
            std::sync::Arc::from(backend),
            StateLock::disabled_for_test(),
            false,
            true,
            &carina_core::paths::ResolvedPath::new(&base_dir).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            NonZeroUsize::new(1).unwrap(),
            ShutdownToken::running(),
        )
        .await
        .expect("destroy must not load upstream state used only by default tags");
    }

    #[test]
    fn destroy_parallelism_default_is_eight() {
        assert_eq!(crate::DEFAULT_PARALLELISM.get(), 8);
    }

    #[test]
    fn topological_delete_order_reports_cycles() {
        let deletion_deps = HashMap::from([(0, BTreeSet::from([1])), (1, BTreeSet::from([0]))]);
        let depths = compute_delete_depths(2, &deletion_deps);
        let names = vec!["a".to_string(), "b".to_string()];

        let err = topological_delete_order(2, &deletion_deps, &depths, &names).unwrap_err();

        assert_eq!(err, "Circular dependency detected: a -> b -> a");
    }

    #[test]
    fn topological_delete_order_uses_depth_tie_break_for_igw_nat_case() {
        let names = vec![
            "vpc".to_string(),
            "igw".to_string(),
            "subnet".to_string(),
            "eip".to_string(),
            "nat_gw".to_string(),
            "rt".to_string(),
            "route".to_string(),
        ];
        let deletion_deps = HashMap::from([
            (0, BTreeSet::from([1, 2, 5])),
            (1, BTreeSet::new()),
            (2, BTreeSet::from([4])),
            (3, BTreeSet::from([4])),
            (4, BTreeSet::from([6])),
            (5, BTreeSet::from([6])),
            (6, BTreeSet::new()),
        ]);
        let depths = compute_delete_depths(names.len(), &deletion_deps);

        let order = topological_delete_order(names.len(), &deletion_deps, &depths, &names)
            .expect("fixture is acyclic");

        let route_pos = order.iter().position(|idx| names[*idx] == "route").unwrap();
        let nat_pos = order
            .iter()
            .position(|idx| names[*idx] == "nat_gw")
            .unwrap();
        let igw_pos = order.iter().position(|idx| names[*idx] == "igw").unwrap();

        assert!(
            route_pos < igw_pos,
            "route must be destroyed before igw; order: {:?}",
            order.iter().map(|idx| &names[*idx]).collect::<Vec<_>>()
        );
        assert!(
            nat_pos < igw_pos,
            "nat_gw must be destroyed before igw; order: {:?}",
            order.iter().map(|idx| &names[*idx]).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn state_bucket_matching_state_row_is_destroyed_in_both_refresh_modes() {
        use carina_provider_mock::{MockBehavior, MockObservations, MockScope};
        use carina_state::{DeposedInstance, DeposedKey};
        for refresh in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let delete_log = dir.path().join("deletes.log");
            let mock_state = dir.path().join("mock-state.json");
            std::fs::write(
                &mock_state,
                serde_json::to_vec(&serde_json::json!({
                    "version": 3,
                    "states": {
                    "backend-state-bucket": { "bucket": "backend-state-bucket" },
                    "old-state-bucket": { "bucket": "old-state-bucket" }
                }
                }))
                .unwrap(),
            )
            .unwrap();
            let runtime = crate::test_support::TestCommandRuntime::with_mock(
                MockBehavior {
                    observations: MockObservations {
                        delete_log: Some(delete_log.clone()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                MockScope::file(mock_state).unwrap(),
            );
            std::fs::write(dir.path().join("main.crn"), "provider mock {}\n").unwrap();
            let backend_source =
                "backend s3 { bucket = 'backend-state-bucket' key = 'state.json' }\n";
            std::fs::write(dir.path().join("backend.crn"), backend_source).unwrap();
            let project = carina_core::paths::ResolvedPath::new(dir.path()).unwrap();
            let backend_config = crate::test_support::parsed_fixture(backend_source)
                .backend
                .unwrap();
            carina_state::BackendLock::for_config(Some(&backend_config))
                .unwrap()
                .save(&project)
                .unwrap();
            // Keep the state backend local so deleting this ordinary resource cannot
            // invalidate the test's persistence store.
            let backend: Arc<dyn StateBackend> =
                crate::commands::local_backend_for_test(dir.path().join("state.json")).into();
            let mut row = carina_state::ResourceState::try_applied(
                "s3.Bucket",
                "state",
                "mock",
                "backend-state-bucket",
            )
            .unwrap();
            row.set_persisted_attribute("bucket", serde_json::json!("backend-state-bucket"));
            row.deposed.push(DeposedInstance::from_persisted_json(
                DeposedKey::new_unique(),
                "old-state-bucket".into(),
                None,
                HashMap::from([("bucket".into(), serde_json::json!("old-state-bucket"))]),
                Default::default(),
            ));
            let mut state = StateFile::new();
            state.upsert_resource(row).unwrap();
            backend
                .write_state(&state, &carina_core::shutdown::testing::cleanup_section())
                .await
                .unwrap();
            let (_trigger, shutdown) = carina_core::shutdown::testing::shutdown_channel();
            run_destroy_using(
                &runtime,
                dir.path(),
                true,
                true,
                refresh,
                false,
                NonZeroUsize::new(1).unwrap(),
                &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
                shutdown,
                async |_, shutdown| {
                    Ok(carina_state::PublishedBackend::for_test(
                        backend.clone(),
                        shutdown,
                    ))
                },
            )
            .await
            .unwrap();
            let deletes = std::fs::read_to_string(&delete_log)
                .expect("matching bucket must reach provider delete");
            assert_eq!(deletes, "s3.Bucket.state\ns3.Bucket.state\n");
            let state = backend.read_state().await.unwrap().unwrap();
            assert!(state.find_resource("mock", "s3.Bucket", "state").is_none());
        }
    }

    #[tokio::test]
    async fn removal_only_destroy_clears_exports_and_releases_lock() {
        let fixture = DestroyCancellationFixture::new().with_orphaned_resources(["retired"]);
        std::fs::write(
            fixture.config_path().join("removed.crn"),
            "removed { from = mock.test.resource 'retired' }\n",
        )
        .unwrap();
        assert!(!fixture.read_state().await.exports.is_empty());

        run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            true,
            true,
            true,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            fixture.cancel_token(),
        )
        .await
        .expect("removal-only destroy must complete");

        let state = fixture.read_state().await;
        assert!(state.resources().is_empty(), "removed row must leave state");
        assert!(state.exports.is_empty(), "destroy must clear stale exports");
        assert!(!fixture.lock_path().exists(), "lock must be released");
    }

    #[tokio::test]
    async fn run_destroy_without_resources_or_exports_leaves_state_unchanged() {
        let fixture = DestroyCancellationFixture::new().with_existing_resources([]);
        let mut state = fixture.read_state().await;
        state.exports.clear();
        let before = carina_core::utils::pretty_with_newline_bytes(&state).unwrap();
        std::fs::write(fixture.state_path(), &before).unwrap();

        run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            false,
            true,
            false,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            fixture.cancel_token(),
        )
        .await
        .expect("destroy without resources or exports must succeed");

        assert_eq!(std::fs::read(fixture.state_path()).unwrap(), before);
        assert!(!fixture.lock_path().exists(), "lock must be released");
    }

    #[tokio::test]
    async fn run_destroy_without_state_does_not_create_state() {
        let fixture = DestroyCancellationFixture::new().with_existing_resources([]);
        std::fs::remove_file(fixture.state_path()).unwrap();

        run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            false,
            true,
            false,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            fixture.cancel_token(),
        )
        .await
        .expect("destroy without state must succeed");

        assert!(!fixture.state_path().exists(), "state must not be created");
        assert!(!fixture.lock_path().exists(), "lock must be released");
    }

    #[tokio::test]
    async fn run_destroy_cancelled_without_resources_keeps_exports_and_state_bytes() {
        let fixture = DestroyCancellationFixture::new().with_existing_resources([]);
        let before = std::fs::read(fixture.state_path()).unwrap();
        fixture.request_graceful_shutdown();

        let error = run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            false,
            true,
            false,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            fixture.cancel_token(),
        )
        .await
        .unwrap_err();

        assert!(matches!(error, AppError::Interrupted));
        assert_eq!(std::fs::read(fixture.state_path()).unwrap(), before);
        assert!(!fixture.lock_path().exists(), "lock must be released");
    }

    #[tokio::test]
    async fn run_destroy_cancelled_after_partial_execution_persists_deletions_and_releases_lock() {
        let fixture = DestroyCancellationFixture::new()
            .with_existing_resources(["first", "second"])
            .cancel_after_successes(1);
        let token = fixture.cancel_token();
        let loads_before = fixture.runtime().provider_load_count();

        let err = run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            true,
            true,
            false,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            token,
        )
        .await
        .unwrap_err();

        assert!(
            matches!(err, AppError::Interrupted),
            "expected Interrupted, got {err:?}"
        );
        assert_eq!(
            fixture.runtime().provider_load_count() - loads_before,
            1,
            "destroy must load providers once"
        );
        let state = fixture.read_state().await;
        assert!(fixture.state_path().exists());
        assert!(
            state
                .find_resource("mock", "test.resource", "first")
                .is_none(),
            "first must be deleted from state"
        );
        assert!(
            state
                .find_resource("mock", "test.resource", "second")
                .is_some(),
            "second must remain in state"
        );
        assert!(!fixture.lock_path().exists(), "lock file must be released");
        assert_eq!(state.resources().len(), 1);
        assert!(state.serial >= 1, "state must be written");
        assert_eq!(
            state.exports["surviving_export"].as_json(),
            &serde_json::json!("value"),
            "exports must be preserved on partial destroy"
        );
    }

    #[tokio::test]
    async fn run_destroy_cancelled_after_last_delete_persists_deletion_and_keeps_exports() {
        let fixture = DestroyCancellationFixture::new()
            .with_existing_resources(["last"])
            .cancel_after_successes(1);

        let err = run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            true,
            true,
            false,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            fixture.cancel_token(),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, AppError::Interrupted));
        let state = fixture.read_state().await;
        assert!(state.resources().is_empty(), "delete must persist");
        assert_eq!(
            state.exports["surviving_export"].as_json(),
            &serde_json::json!("value"),
            "interruption must preserve exports"
        );
        assert!(!fixture.lock_path().exists(), "lock must be released");
    }

    #[tokio::test]
    async fn run_destroy_cancelled_during_last_delete_persists_deletion_and_keeps_exports() {
        let fixture = DestroyCancellationFixture::new()
            .with_existing_resources(["slow"])
            .with_blocked_delete("slow");

        let destroy = run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            true,
            true,
            false,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            fixture.cancel_token(),
        );
        tokio::pin!(destroy);
        tokio::select! {
            () = fixture.wait_for_blocked_delete() => {}
            result = &mut destroy => panic!("destroy returned before the blocking delete started: {result:?}"),
        }
        assert!(fixture.lock_path().exists(), "fixture must hold the lock");
        fixture.request_graceful_shutdown();
        assert!(
            futures::poll!(&mut destroy).is_pending(),
            "graceful shutdown must wait for the in-flight delete"
        );
        fixture.release_blocked_delete();
        let err = destroy.await.unwrap_err();

        assert!(
            matches!(err, AppError::Interrupted),
            "expected Interrupted, got {err:?}"
        );
        let state = fixture.read_state().await;
        assert!(
            state.resources().is_empty(),
            "the completed delete must persist"
        );
        assert_eq!(
            state.exports["surviving_export"].as_json(),
            &serde_json::json!("value"),
            "interruption must preserve exports even after the last delete"
        );
        assert!(!fixture.lock_path().exists(), "lock must be released");

        run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            false,
            true,
            false,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            fixture.fresh_cancel_token(),
        )
        .await
        .expect("retry must clear exports without a confirmation prompt");

        let finished = fixture.read_state().await;
        assert!(finished.resources().is_empty());
        assert!(finished.exports.is_empty());
        assert!(finished.serial > state.serial, "retry must save state");
        assert!(!fixture.lock_path().exists(), "retry must release the lock");
    }

    #[tokio::test]
    async fn destroy_reports_heartbeat_lock_loss_instead_of_user_interrupt() {
        let fixture = DestroyCancellationFixture::new()
            .with_existing_resources(["slow"])
            .with_blocked_delete("slow");
        let loaded = load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(fixture.config_path()).unwrap(),
            fixture.provider_context(),
            &carina_core::schema::SchemaRegistry::new(),
        )
        .expect("fixture must load");
        let parsed = loaded.parsed;
        let base_dir =
            carina_core::paths::ResolvedPath::new(get_base_dir(fixture.config_path())).unwrap();
        let providers = ProviderLoad::load(
            fixture.runtime(),
            &parsed.providers,
            &base_dir,
            &mut crate::commands::human_provider_notices(fixture.runtime().color_mode()),
        )
        .expect("mock provider must load");
        let validated_config = providers
            .validate_read_only_config(parsed, &base_dir, &loaded.duplicate_declarations)
            .expect("fixture must validate");
        let lock =
            carina_state::HeldLock::for_test_with_timeout("destroy", Duration::from_millis(15));
        let backend = fixture.lock_loss_backend_handle();

        let destroy = run_destroy_locked_with_ctx(
            validated_config,
            true,
            backend.clone(),
            StateLock::held(lock),
            false,
            false,
            &base_dir,
            fixture.provider_context(),
            NonZeroUsize::new(1).unwrap(),
            fixture.cancel_token(),
        );
        tokio::pin!(destroy);
        tokio::select! {
            () = fixture.wait_for_blocked_delete() => {},
            outcome = &mut destroy => panic!("destroy returned before the mock delete blocked: {outcome:?}"),
        }
        backend.provider_is_blocked();
        backend.wait_for_renewal_failure().await;
        fixture.release_blocked_delete();
        let error = destroy
            .await
            .expect_err("heartbeat lock loss must fail destroy");

        assert!(matches!(error, AppError::StateLockLost { .. }));
        assert!(error.to_string().contains("state may be behind the cloud"));
        assert_eq!(backend.locked_writes(), 0, "lost lock must not save state");
        assert_eq!(backend.releases(), 0, "lost lock must not be released");
    }

    #[tokio::test]
    async fn destroy_managed_refresh_cleanup_priority_abandons_in_flight_read_and_releases_lock() {
        let fixture = DestroyCancellationFixture::new()
            .with_existing_resources(["managed"])
            .with_blocked_read("managed")
            .with_refresh_drain_barrier();
        let shutdown = fixture.cancel_token();

        let destroy = run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            true,
            true,
            true,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            shutdown,
        );
        tokio::pin!(destroy);
        tokio::select! {
            () = fixture.wait_for_blocked_read() => {}
            result = &mut destroy => {
                panic!("destroy returned before the managed refresh read blocked: {result:?}");
            }
        }
        assert!(fixture.lock_path().exists(), "fixture must hold the lock");
        fixture.request_graceful_shutdown();
        tokio::select! {
            () = fixture.wait_for_refresh_drain() => {}
            result = &mut destroy => {
                panic!("destroy returned before the managed refresh entered its drain wait: {result:?}");
            }
        }
        fixture.prioritize_cleanup_and_release_refresh_drain();
        // wall-clock-ok: bounds cleanup-priority abandonment of a mock read held for 60s.
        let err = tokio::time::timeout(std::time::Duration::from_secs(1), destroy)
            .await
            .expect("cleanup priority must abandon the in-flight read")
            .unwrap_err();

        assert!(matches!(err, AppError::Interrupted));
        assert_eq!(
            fixture.read_outcome(),
            "abandoned\n",
            "the in-flight managed refresh read must be dropped before producing a result"
        );
        let state = fixture.read_state().await;
        assert_eq!(state.serial, 0, "abandoned refresh must not save");
        assert!(
            state
                .find_resource("mock", "test.resource", "managed")
                .is_some(),
            "an abandoned refresh must preserve the persisted resource"
        );
        assert!(!fixture.lock_path().exists(), "lock must be released");
    }

    #[tokio::test]
    async fn destroy_orphan_refresh_cleanup_priority_abandons_in_flight_read_and_releases_lock() {
        let fixture = DestroyCancellationFixture::new()
            .with_orphaned_resources(["orphan"])
            .with_blocked_read("orphan")
            .with_refresh_drain_barrier();
        let shutdown = fixture.cancel_token();

        let destroy = run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            true,
            true,
            true,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            shutdown,
        );
        tokio::pin!(destroy);
        tokio::select! {
            () = fixture.wait_for_blocked_read() => {}
            result = &mut destroy => {
                panic!("destroy returned before the orphan refresh read blocked: {result:?}");
            }
        }
        assert!(fixture.lock_path().exists(), "fixture must hold the lock");
        fixture.request_graceful_shutdown();
        tokio::select! {
            () = fixture.wait_for_refresh_drain() => {}
            result = &mut destroy => {
                panic!("destroy returned before the orphan refresh entered its drain wait: {result:?}");
            }
        }
        fixture.prioritize_cleanup_and_release_refresh_drain();
        // wall-clock-ok: bounds cleanup-priority abandonment of a mock read held for 60s.
        let err = tokio::time::timeout(std::time::Duration::from_secs(1), destroy)
            .await
            .expect("cleanup priority must abandon the in-flight read")
            .unwrap_err();

        assert!(matches!(err, AppError::Interrupted));
        assert_eq!(
            fixture.read_outcome(),
            "abandoned\n",
            "the in-flight orphan refresh read must be dropped before producing a result"
        );
        let state = fixture.read_state().await;
        assert_eq!(state.serial, 0, "abandoned refresh must not save");
        assert!(
            state
                .find_resource("mock", "test.resource", "orphan")
                .is_some(),
            "an abandoned refresh must preserve the persisted orphan"
        );
        assert!(!fixture.lock_path().exists(), "lock must be released");
    }

    #[tokio::test]
    async fn destroy_cancelled_without_deletions_does_not_write_state() {
        let fixture = DestroyCancellationFixture::new()
            .with_existing_resources(["blocked"])
            .with_blocked_delete("blocked");
        let before = serde_json::to_value(fixture.read_state().await).unwrap();
        let destroy = run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            true,
            true,
            false,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            fixture.cancel_token(),
        );
        tokio::pin!(destroy);
        tokio::select! {
            () = fixture.wait_for_blocked_delete() => {}
            result = &mut destroy => panic!("destroy returned before the blocking delete started: {result:?}"),
        }
        fixture.prioritize_cleanup();
        let error = destroy.await.unwrap_err();
        assert!(matches!(error, AppError::Interrupted));
        assert_eq!(
            serde_json::to_value(fixture.read_state().await).unwrap(),
            before
        );
        assert!(
            !fixture.lock_path().exists(),
            "cleanup must release the lock"
        );
    }

    #[tokio::test]
    async fn destroy_cleanup_priority_persists_completed_deletion_and_releases_lock() {
        let fixture = DestroyCancellationFixture::new()
            .with_existing_resources(["z_blocked", "a_completed"])
            .with_blocked_delete("z_blocked");
        let shutdown = fixture.cancel_token();

        let destroy = run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            true,
            true,
            false,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            shutdown,
        );
        tokio::pin!(destroy);
        tokio::select! {
            () = fixture.wait_for_blocked_delete() => {}
            result = &mut destroy => panic!("destroy returned before the blocking delete started: {result:?}"),
        }
        fixture.prioritize_cleanup();
        let err = destroy.await.unwrap_err();

        assert!(matches!(err, AppError::Interrupted));
        let state = fixture.read_state().await;
        assert!(
            state
                .find_resource("mock", "test.resource", "a_completed")
                .is_none(),
            "the deletion folded before cleanup priority must be flushed"
        );
        assert!(
            state
                .find_resource("mock", "test.resource", "z_blocked")
                .is_some(),
            "the abandoned deletion must remain in state"
        );
        assert!(
            !fixture.lock_path().exists(),
            "cleanup must release the lock"
        );
    }

    #[tokio::test]
    async fn destroy_harvests_ready_deletion_before_cleanup_priority() {
        let fixture = DestroyCancellationFixture::new()
            .with_existing_resources(["ready"])
            .with_delete_result_barrier();
        let shutdown = fixture.cancel_token();

        let destroy = run_destroy(
            fixture.runtime(),
            fixture.config_path(),
            true,
            true,
            false,
            false,
            NonZeroUsize::new(1).unwrap(),
            fixture.provider_context(),
            shutdown,
        );
        tokio::pin!(destroy);

        tokio::select! {
            () = fixture.wait_for_delete_result() => {}
            result = &mut destroy => {
                panic!("destroy returned before its provider result was released: {result:?}");
            }
        }

        fixture.release_delete_result_and_prioritize_cleanup();
        let err = destroy.await.unwrap_err();

        assert!(matches!(err, AppError::Interrupted));
        let state = fixture.read_state().await;
        assert!(
            state
                .find_resource("mock", "test.resource", "ready")
                .is_none(),
            "a deletion result that was already ready must be harvested before shutdown"
        );
        assert!(!fixture.lock_path().exists(), "lock must be released");
    }

    #[test]
    fn is_retryable_uses_typed_dependency_class() {
        let err = ProviderError::api_error(
            "DependencyViolation: Network vpc-xxx has some mapped public address(es)",
        )
        .with_retryability(carina_core::provider_text::Retryability::DependencyBlocked);
        assert!(is_retryable_delete_error(&err));
    }

    #[test]
    fn is_retryable_inherits_typed_dependency_cause() {
        let cause = ProviderError::api_error("resource has a dependent object")
            .with_retryability(carina_core::provider_text::Retryability::DependencyBlocked);
        let err = ProviderError::api_error_caused_by("delete waits", cause);
        assert!(is_retryable_delete_error(&err));
    }

    #[test]
    fn is_retryable_returns_false_for_generic_error() {
        let err = ProviderError::api_error("AccessDenied: not authorized");
        assert!(!is_retryable_delete_error(&err));
    }

    #[test]
    fn is_retryable_returns_false_for_timeout() {
        let err = ProviderError::timeout("DependencyViolation: something")
            .with_retryability(carina_core::provider_text::Retryability::DependencyBlocked);
        assert!(!is_retryable_delete_error(&err));
    }

    #[test]
    fn build_destroy_delete_effects_includes_current_and_deposed_instances() {
        use carina_state::{DeposedInstance, DeposedKey, ResourceState};
        use std::collections::HashMap;

        let mut resource =
            Resource::with_provider("awscc", "ec2.Vpc", "main", Some("current".to_string()));
        resource.binding = Some(absolute_binding("main"));
        let current_states = HashMap::from([(
            resource.id.clone(),
            Current::from_state(
                State::<carina_core::resource::NoPlaceholder>::existing(
                    resource.id.clone(),
                    HashMap::new(),
                )
                .with_identifier("vpc-new"),
            ),
        )]);
        let deposed_key = DeposedKey::new_unique();
        let mut row = ResourceState::new("ec2.Vpc", "main", "awscc");
        row.binding = Some(absolute_binding("main"));
        row.deposed.push(DeposedInstance::from_persisted_json(
            deposed_key.clone(),
            "vpc-old".to_string(),
            Some("deposed".to_string()),
            HashMap::new(),
            carina_core::resource::StateDestroyDependencies::from_test_dependencies([
                ResolvedResourceId::with_provider_identity("awscc", "ec2.Subnet", "subnet", None),
            ]),
        ));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let resolved_resource = resolved(resource.clone());
        let effects = expect_valid_destroy_effects(build_destroy_delete_effects(
            &[resolved_resource],
            &current_states,
            Some(&state_file),
        ));

        assert_eq!(effects.len(), 2);
        assert!(matches!(
            &effects[0],
            Effect::Delete {
                identifier,
                generation: EffectGeneration::Current,
                ..
            } if identifier.as_str() == "vpc-new"
        ));
        assert!(matches!(
            &effects[1],
            Effect::Delete {
                id,
                identifier,
                generation: EffectGeneration::Deposed(key),
                dependencies,
                ..
            } if id.as_inner().provider_instance.as_deref() == Some("deposed")
                && identifier.as_str() == "vpc-old"
                && key == &deposed_key
                && **dependencies == crate::test_support::persisted([ResolvedResourceId::with_provider_identity("awscc", "ec2.Subnet", "subnet", None)])
        ));
    }

    #[test]
    fn destroy_delete_uses_identifier_carried_by_present_current() {
        let resource = Resource::with_provider("mock", "test.Widget", "current", None);
        let state = State::<carina_core::resource::NoPlaceholder>::existing(
            resource.id.clone(),
            HashMap::new(),
        );
        let identifier = crate::fixture_applied_identifier("typed-provider-id");
        let current_states = HashMap::from([(
            resource.id.clone(),
            carina_core::resource::fixture_present_current(state, identifier),
        )]);

        let resolved_resource = resolved(resource.clone());
        let effects = expect_valid_destroy_effects(build_destroy_delete_effects(
            &[resolved_resource],
            &current_states,
            None,
        ));

        let [
            Effect::Delete {
                id,
                identifier,
                generation,
                directives,
                binding,
                dependencies,
                explicit_dependencies,
                blocked_by_updates,
            },
        ] = effects.as_slice()
        else {
            panic!("expected one Delete effect, got: {effects:?}");
        };
        assert_eq!(id.as_inner(), &resource.id);
        assert_eq!(identifier.as_str(), "typed-provider-id");
        assert_eq!(generation, &EffectGeneration::Current);
        assert_eq!(directives, &resource.directives);
        assert_eq!(binding, &resource.binding);
        assert!(dependencies.is_empty());
        assert!(explicit_dependencies.is_empty());
        assert!(blocked_by_updates.is_empty());
    }

    #[test]
    fn destroy_plan_rejects_identifier_less_row_loaded_from_state_json() {
        let resource = Resource::with_provider("mock", "test.Widget", "broken", None);
        let state_file = carina_state::load_state(
            &serde_json::json!({
                "version": carina_state::StateFile::CURRENT_VERSION,
                "exports_version": carina_state::PublishedExports::CURRENT_VERSION,
                "serial": 1,
                "lineage": "destroy-loader-test",
                "carina_version": env!("CARGO_PKG_VERSION"),
                "resources": [{
                    "provider": "mock",
                    "resource_type": "test.Widget",
                    "identity": "broken",
                    "current": {
                        "kind": "missing_identifier",
                        "attributes": {},
                        "nested_write_only": {}
                    }
                }],
                "exports": {}
            })
            .to_string(),
        )
        .expect("malformed legacy row must remain loadable");
        let loaded = state_file.build_state_for_resource(&resource.id);
        assert!(matches!(&loaded, Current::MissingIdentifier(_state)));
        let current_states = HashMap::from([(resource.id.clone(), loaded)]);

        let resolved_resource = resolved(resource.clone());
        let (effects, errors) =
            build_destroy_delete_effects(&[resolved_resource], &current_states, None);
        assert!(effects.is_empty());
        let error = errors
            .first()
            .expect("destroy must reject a broken state row before provider dispatch");

        assert_eq!(
            error.kind,
            carina_core::plan::PlanErrorKind::MissingProviderIdentifier
        );
        let message = error
            .display_with_project_dir(std::path::Path::new("."))
            .to_string();
        assert!(message.contains(&resource.id.to_string()), "{message}");
        assert!(message.contains("`removed` block"), "{message}");
        assert!(message.contains("`import` block"), "{message}");
    }

    #[test]
    fn destroy_rejects_in_flight_current() {
        use carina_core::provider::Sent;

        let first = Resource::with_provider("mock", "test.Widget", "first", None);
        let second = Resource::with_provider("mock", "test.Widget", "second", None);
        let first_pending = crate::fixture_in_flight_create(
            &first.id,
            "opaque-token",
            None,
            Sent::AllRequestAttributes,
        );
        let second_pending = crate::fixture_in_flight_create(
            &second.id,
            "other-opaque-token",
            None,
            Sent::AllRequestAttributes,
        );
        let current_states = HashMap::from([
            (first.id.clone(), Current::create_in_flight(first_pending)),
            (second.id.clone(), Current::create_in_flight(second_pending)),
        ]);

        let resolved_resources = [resolved(first.clone()), resolved(second.clone())];
        let (effects, errors) =
            build_destroy_delete_effects(&resolved_resources, &current_states, None);

        assert!(effects.is_empty());
        assert_eq!(errors.len(), 2);
        for (error, expected_id) in errors.iter().zip([&first.id, &second.id]) {
            assert_eq!(&error.resource_id, expected_id);
            assert_eq!(
                error.kind,
                carina_core::plan::PlanErrorKind::DestroyCreateInFlight
            );
            let message = error
                .display_with_project_dir(std::path::Path::new("."))
                .to_string();
            assert!(message.contains(&expected_id.to_string()), "{message}");
            assert!(message.contains("run apply first"), "{message}");
        }
    }

    #[test]
    fn destroy_rejects_create_outcome_unknown_with_resolution_hint() {
        let resource = resolved(Resource::with_provider(
            "mock",
            "test.Widget",
            "unknown",
            None,
        ));
        let unknown = crate::fixture_unknown_create_outcome(
            &resource.id,
            carina_core::provider::ProviderError::api_error("guest trapped"),
        );
        let current_states = HashMap::from([(
            resource.id.clone(),
            Current::create_outcome_unknown(unknown),
        )]);

        let (effects, errors) = build_destroy_delete_effects(&[resource], &current_states, None);

        assert!(effects.is_empty());
        assert!(matches!(
            errors.as_slice(),
            [carina_core::plan::PlanError {
                kind: carina_core::plan::PlanErrorKind::CreateOutcomeUnknown(_),
                ..
            }]
        ));
        let message = errors[0]
            .display_with_project_dir(std::path::Path::new("."))
            .to_string();
        assert!(message.contains("the create may have reached the cloud"));
        assert!(message.contains("carina state forget mock.test.Widget unknown"));
    }

    #[test]
    fn orphan_destroy_uses_row_binding_and_depends_on_for_delete_ordering() {
        use carina_state::ResourceState;

        let mut parent = ResourceState::try_applied("test.Parent", "parent", "mock", "parent-123")
            .expect("fixture identifier is non-empty");
        parent.binding = Some(absolute_binding("parent"));
        let mut child = ResourceState::try_applied("test.Child", "child", "mock", "child-123")
            .expect("fixture identifier is non-empty");
        child.binding = Some(absolute_binding("child"));
        let parent_id =
            ResolvedResourceId::with_provider_identity("mock", "test.Parent", "parent", None);
        let network_id =
            ResolvedResourceId::with_provider_identity("mock", "test.Network", "network", None);
        let mut directives = child.directives().clone();
        directives.depends_on = crate::test_support::persisted([parent_id.clone()]).to_persisted();
        child.update_directives(directives);
        child.dependency_bindings = crate::test_support::persisted([network_id.clone()]);

        let mut state_file = StateFile::new();
        state_file.upsert_resource(parent).unwrap();
        state_file.upsert_resource(child).unwrap();
        let orphan_entries = state_file.build_orphans(&HashSet::new());
        let mut resources = orphan_entries
            .iter()
            .map(|(id, _loaded)| {
                resolved(build_orphan_resource(
                    &state_file,
                    &ResolvedResourceId::try_new(id.clone())
                        .expect("test orphan id must be resolved"),
                ))
            })
            .collect::<Vec<_>>();
        resources.sort_by_key(|resource| resource.binding.clone());
        let current_states = orphan_entries
            .into_iter()
            .map(|(id, loaded)| (id, loaded.current().clone()))
            .collect();
        let effects = expect_valid_destroy_effects(build_destroy_delete_effects(
            &resources,
            &current_states,
            Some(&state_file),
        ));
        let child_binding = absolute_binding("child");
        let child_delete = effects
            .iter()
            .find(|effect| effect.binding_address().as_deref() == Some(&child_binding))
            .expect("child orphan must produce a Delete");
        assert!(matches!(
            child_delete,
            Effect::Delete {
                dependencies,
                explicit_dependencies,
                ..
            } if **dependencies == crate::test_support::persisted([network_id, parent_id.clone()]) && explicit_dependencies == &std::iter::once(parent_id).collect()
        ));

        let mut plan = Plan::new();
        for effect in &effects {
            plan.add(effect.clone());
        }
        let admitted = plan
            .admit(&carina_core::schema::SchemaRegistry::new())
            .unwrap();
        let scheduler = DeleteScheduler::for_test(&admitted, &[], &Default::default())
            .expect("destroy dependency analysis must resolve");
        let deletion_deps = scheduler.dependencies();
        let depths = compute_delete_depths(effects.len(), deletion_deps);
        let names = effects
            .iter()
            .map(|effect| effect.binding_address().unwrap().to_string())
            .collect::<Vec<_>>();
        let order = topological_delete_order(effects.len(), deletion_deps, &depths, &names)
            .expect("orphan dependency graph must be acyclic");
        assert_eq!(
            order
                .into_iter()
                .map(|index| names[index].as_str())
                .collect::<Vec<_>>(),
            vec!["child", "parent"]
        );
    }

    #[test]
    fn build_destroy_delete_effects_keeps_deposed_generations_for_prevent_destroy_rows() {
        use carina_state::{DeposedInstance, DeposedKey, ResourceState};
        use std::collections::HashMap;

        let mut row = ResourceState::new("ec2.Vpc", "main", "awscc");
        row.binding = Some(absolute_binding("main"));
        {
            let mut directives = row.directives().clone();
            directives.set_prevent_destroy(true);
            row.update_directives(directives);
        }
        let deposed_key = DeposedKey::new_unique();
        row.deposed.push(DeposedInstance::from_persisted_json(
            deposed_key.clone(),
            "vpc-old".to_string(),
            None,
            HashMap::new(),
            Default::default(),
        ));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let effects = expect_valid_destroy_effects(build_destroy_delete_effects(
            &[],
            &HashMap::new(),
            Some(&state_file),
        ));

        assert_eq!(effects.len(), 1);
        assert!(matches!(
            &effects[0],
            Effect::Delete {
                identifier,
                generation: EffectGeneration::Deposed(key),
                ..
            } if identifier.as_str() == "vpc-old" && key == &deposed_key
        ));
    }

    #[test]
    fn deposed_only_destroy_work_prevents_all_protected_short_circuit() {
        use carina_state::{DeposedInstance, DeposedKey, ResourceState};
        use std::collections::HashMap;

        let mut row = ResourceState::new("ec2.Vpc", "main", "awscc");
        row.deposed.push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            "vpc-old".to_string(),
            None,
            HashMap::new(),
            Default::default(),
        ));
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let effects = expect_valid_destroy_effects(build_destroy_delete_effects(
            &[],
            &HashMap::new(),
            Some(&state_file),
        ));

        assert_eq!(effects.len(), 1);
        assert!(
            !should_skip_destroy_execution(effects.len()),
            "deposed-only destroy work must still execute"
        );
    }

    #[test]
    fn destroy_summary_count_uses_actual_delete_effects() {
        let counts = destroy_plan_counts(2, 1);

        assert_eq!(
            counts,
            DestroyPlanCounts {
                to_destroy: 2,
                guarded: 1
            }
        );
    }

    #[test]
    fn apply_destroy_to_state_removes_resources_and_clears_exports() {
        // Regression test for #1983: destroy must clear stale exports because
        // they reference attributes of resources that no longer exist.
        use carina_state::ResourceState;

        let mut state = carina_state::StateFile::new();
        state
            .upsert_resource(ResourceState::new("ec2.Vpc", "main", "awscc"))
            .expect("test state setup must be valid");
        state.insert_export_json_for_test("vpc_id", serde_json::json!("vpc-12345"));

        let destroyed = vec![DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None),
            generation: EffectGeneration::Current,
        }];
        let planned = PlannedDeletes::for_test([DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None),
            generation: EffectGeneration::Current,
        }]);
        let (_trigger, shutdown) = shutdown_channel();
        let completion = DestroyCompletion::judge(planned, &destroyed, &shutdown);
        apply_destroy_to_state(&mut state, &destroyed, DestroyStateWrite::Final(completion));

        assert!(state.resources().is_empty(), "resource should be removed");
        assert!(state.exports.is_empty(), "exports should be cleared");
    }

    #[test]
    fn destroy_final_with_fewer_successes_than_planned_keeps_exports() {
        let mut state = StateFile::new();
        for name in ["first", "second"] {
            state
                .upsert_resource(carina_state::ResourceState::new("ec2.Vpc", name, "awscc"))
                .unwrap();
        }
        state.insert_export_json_for_test("vpc_id", serde_json::json!("vpc-12345"));
        let exports = state.exports.clone();
        let destroyed = [DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "first", None),
            generation: EffectGeneration::Current,
        }];
        let planned = PlannedDeletes::for_test([
            DestroyedInstance {
                id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "first", None),
                generation: EffectGeneration::Current,
            },
            DestroyedInstance {
                id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "second", None),
                generation: EffectGeneration::Current,
            },
        ]);
        let (_trigger, shutdown) = shutdown_channel();
        let completion = DestroyCompletion::judge(planned, &destroyed, &shutdown);

        apply_destroy_to_state(&mut state, &destroyed, DestroyStateWrite::Final(completion));

        assert!(state.find_resource("awscc", "ec2.Vpc", "first").is_none());
        assert!(state.find_resource("awscc", "ec2.Vpc", "second").is_some());
        assert_eq!(state.exports, exports);
    }

    #[test]
    fn destroy_final_with_one_instance_recorded_twice_keeps_exports() {
        let mut state = StateFile::new();
        for name in ["first", "second"] {
            state
                .upsert_resource(carina_state::ResourceState::new("ec2.Vpc", name, "awscc"))
                .unwrap();
        }
        state.insert_export_json_for_test("vpc_id", serde_json::json!("vpc-12345"));
        let exports = state.exports.clone();
        let instance = DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "first", None),
            generation: EffectGeneration::Current,
        };
        let destroyed = [instance.clone(), instance];
        let planned = PlannedDeletes::for_test([
            DestroyedInstance {
                id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "first", None),
                generation: EffectGeneration::Current,
            },
            DestroyedInstance {
                id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "second", None),
                generation: EffectGeneration::Current,
            },
        ]);
        let (_trigger, shutdown) = shutdown_channel();
        let completion = DestroyCompletion::judge(planned, &destroyed, &shutdown);

        apply_destroy_to_state(&mut state, &destroyed, DestroyStateWrite::Final(completion));

        assert!(state.find_resource("awscc", "ec2.Vpc", "first").is_none());
        assert!(state.find_resource("awscc", "ec2.Vpc", "second").is_some());
        assert_eq!(state.exports, exports);
    }

    #[test]
    fn destroy_final_cancelled_with_all_successes_keeps_exports() {
        let mut state = StateFile::new();
        state
            .upsert_resource(carina_state::ResourceState::new("ec2.Vpc", "main", "awscc"))
            .unwrap();
        state.insert_export_json_for_test("vpc_id", serde_json::json!("vpc-12345"));
        let exports = state.exports.clone();
        let destroyed = [DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None),
            generation: EffectGeneration::Current,
        }];
        let planned = PlannedDeletes::for_test([DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None),
            generation: EffectGeneration::Current,
        }]);
        let (trigger, shutdown) = shutdown_channel();
        trigger.request_graceful_shutdown();
        let completion = DestroyCompletion::judge(planned, &destroyed, &shutdown);

        apply_destroy_to_state(&mut state, &destroyed, DestroyStateWrite::Final(completion));

        assert!(state.resources().is_empty());
        assert_eq!(state.exports, exports);
    }

    #[test]
    fn destroy_final_without_planned_deletes_clears_exports() {
        let mut state = StateFile::new();
        state.insert_export_json_for_test("vpc_id", serde_json::json!("vpc-12345"));
        let (_trigger, shutdown) = shutdown_channel();
        let completion = DestroyCompletion::judge(PlannedDeletes::for_test([]), &[], &shutdown);

        apply_destroy_to_state(&mut state, &[], DestroyStateWrite::Final(completion));

        assert!(state.exports.is_empty());
    }

    #[test]
    fn destroy_checkpoint_keeps_exports_until_the_final_save() {
        use carina_state::ResourceState;

        let mut state = carina_state::StateFile::new();
        for name in ["first", "second"] {
            state
                .upsert_resource(ResourceState::new("ec2.Vpc", name, "awscc"))
                .expect("test state setup must be valid");
        }
        state.insert_export_json_for_test("vpc_id", serde_json::json!("vpc-12345"));
        let destroyed = [DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "first", None),
            generation: EffectGeneration::Current,
        }];

        apply_destroy_to_state(&mut state, &destroyed, DestroyStateWrite::Checkpoint);

        assert!(
            state.find_resource("awscc", "ec2.Vpc", "first").is_none(),
            "the completed delete must be durable"
        );
        assert!(
            state.find_resource("awscc", "ec2.Vpc", "second").is_some(),
            "unfinished deletes must retain their rows"
        );
        assert_eq!(
            state
                .exports
                .get("vpc_id")
                .and_then(|value| serde_json::to_value(value).ok()),
            Some(serde_json::json!("vpc-12345")),
            "mid-run checkpoints must not wipe exports"
        );
    }

    #[test]
    fn apply_destroy_to_state_preserves_deposed_generations() {
        use carina_state::{DeposedInstance, DeposedKey, ResourceState};
        use std::collections::HashMap;

        let mut state = carina_state::StateFile::new();
        let mut resource = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-new")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", serde_json::json!("10.1.0.0/16"));
        resource.deposed.push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            "vpc-old".to_string(),
            None,
            HashMap::from([("cidr_block".to_string(), serde_json::json!("10.0.0.0/16"))]),
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Network",
                "network",
                None,
            )]),
        ));
        state
            .upsert_resource(resource)
            .expect("test state setup must be valid");
        state.insert_export_json_for_test("vpc_id", serde_json::json!("vpc-new"));

        let destroyed = vec![DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None),
            generation: EffectGeneration::Current,
        }];
        let planned = PlannedDeletes::for_test([DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None),
            generation: EffectGeneration::Current,
        }]);
        let (_trigger, shutdown) = shutdown_channel();
        let completion = DestroyCompletion::judge(planned, &destroyed, &shutdown);
        apply_destroy_to_state(&mut state, &destroyed, DestroyStateWrite::Final(completion));

        let retained = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .expect("row with deposed generations should be retained");
        assert_eq!(retained.identifier(), None);
        assert!(retained.persisted_attributes().is_none());
        assert_eq!(retained.deposed.len(), 1);
        assert_eq!(retained.deposed[0].identifier, "vpc-old");
        assert!(state.exports.is_empty(), "exports should be cleared");
    }

    #[test]
    fn apply_destroy_to_state_removes_only_successful_deposed_generation() {
        use carina_state::{DeposedInstance, DeposedKey, ResourceState};
        use std::collections::HashMap;

        let removed_key = DeposedKey::new_unique();
        let retained_key = DeposedKey::new_unique();
        let mut state = carina_state::StateFile::new();
        let mut resource = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-new")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", serde_json::json!("10.1.0.0/16"));
        resource.deposed.push(DeposedInstance::from_persisted_json(
            removed_key.clone(),
            "vpc-old".to_string(),
            None,
            HashMap::from([("cidr_block".to_string(), serde_json::json!("10.0.0.0/16"))]),
            carina_core::resource::StateDestroyDependencies::from_test_dependencies([
                ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "network", None),
            ]),
        ));
        resource.deposed.push(DeposedInstance::from_persisted_json(
            retained_key.clone(),
            "vpc-older".to_string(),
            None,
            HashMap::from([("cidr_block".to_string(), serde_json::json!("10.2.0.0/16"))]),
            carina_core::resource::StateDestroyDependencies::from_test_dependencies([
                ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "network", None),
            ]),
        ));
        state
            .upsert_resource(resource)
            .expect("test state setup must be valid");

        let destroyed = vec![DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None),
            generation: EffectGeneration::Deposed(removed_key.clone()),
        }];
        let planned = PlannedDeletes::for_test([DestroyedInstance {
            id: ResolvedResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None),
            generation: EffectGeneration::Deposed(removed_key),
        }]);
        let (_trigger, shutdown) = shutdown_channel();
        let completion = DestroyCompletion::judge(planned, &destroyed, &shutdown);
        apply_destroy_to_state(&mut state, &destroyed, DestroyStateWrite::Final(completion));

        let retained = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .expect("current row should remain after deposed-only destroy result");
        assert_eq!(
            retained.identifier().map(ToString::to_string).as_deref(),
            Some("vpc-new")
        );
        assert_eq!(retained.deposed.len(), 1);
        assert_eq!(retained.deposed[0].key, retained_key);
        assert_eq!(retained.deposed[0].identifier, "vpc-older");
    }

    #[test]
    fn apply_destroy_to_state_removes_row_after_current_and_deposed_successes() {
        use carina_state::{DeposedInstance, DeposedKey, ResourceState};
        use std::collections::HashMap;

        let deposed_key = DeposedKey::new_unique();
        let mut state = carina_state::StateFile::new();
        let mut resource = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-new")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", serde_json::json!("10.1.0.0/16"));
        resource.deposed.push(DeposedInstance::from_persisted_json(
            deposed_key.clone(),
            "vpc-old".to_string(),
            None,
            HashMap::from([("cidr_block".to_string(), serde_json::json!("10.0.0.0/16"))]),
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Network",
                "network",
                None,
            )]),
        ));
        state
            .upsert_resource(resource)
            .expect("test state setup must be valid");

        let id = ResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None);
        let destroyed = vec![
            DestroyedInstance {
                id: ResolvedResourceId::new(id.clone()),
                generation: EffectGeneration::Current,
            },
            DestroyedInstance {
                id: ResolvedResourceId::new(id.clone()),
                generation: EffectGeneration::Deposed(deposed_key.clone()),
            },
        ];
        let planned = PlannedDeletes::for_test([
            DestroyedInstance {
                id: ResolvedResourceId::new(id.clone()),
                generation: EffectGeneration::Current,
            },
            DestroyedInstance {
                id: ResolvedResourceId::new(id),
                generation: EffectGeneration::Deposed(deposed_key),
            },
        ]);
        let (_trigger, shutdown) = shutdown_channel();
        let completion = DestroyCompletion::judge(planned, &destroyed, &shutdown);
        apply_destroy_to_state(&mut state, &destroyed, DestroyStateWrite::Final(completion));

        assert!(
            state.find_resource("awscc", "ec2.Vpc", "main").is_none(),
            "row should drop only after both current and deposed generations are removed"
        );
    }
}
