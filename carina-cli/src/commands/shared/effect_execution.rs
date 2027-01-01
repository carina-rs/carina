//! Helpers for executing import and state-only effects with user feedback.

use crate::output_style::Colorize;
use carina_core::effect::Effect;
use carina_core::executor::{
    ExecutionObserver, ExecutionWriteback, ImportOutcome, ProgressCounter, execute_import,
};
use carina_core::provider::HostProvider;
use carina_core::shutdown::ShutdownToken;

/// Execute import effects by reading the resource from the provider.
///
/// For each Import effect, calls provider.read() with the given identifier
/// to fetch the current state and stores the result in applied_states
/// so that finalize_apply can persist it.
pub(crate) async fn execute_import_effects<S: Clone>(
    color_mode: crate::output_style::ColorMode,
    plan: &carina_core::plan::AdmittedPlan<S>,
    provider: &dyn HostProvider,
    result: &mut ExecutionWriteback<S>,
    shutdown: &ShutdownToken,
    observer: &dyn ExecutionObserver<S>,
) {
    let completed_before_imports = result.result().success_count
        + result.result().failure_count()
        + result.result().partial_count
        + result.result().skip_count
        + result.result().interrupted_count;
    let imports = || plan.effects().iter().filter_map(Effect::as_import);
    let total = completed_before_imports + imports().count();
    let counter = ProgressCounter::with_completed(completed_before_imports, total);
    for import in imports() {
        let id = import.id();
        let outcome = execute_import(
            id,
            import.identifier(),
            provider,
            shutdown,
            |identifier_display| {
                println!(
                    "  {} Importing {} (id: {})...",
                    "<-".cyan(color_mode),
                    id,
                    identifier_display
                );
            },
        )
        .await;
        match &outcome {
            ImportOutcome::Imported(_) => println!("  {} Imported {}", "✓".green(color_mode), id),
            ImportOutcome::Interrupted => return,
            ImportOutcome::Failed(_) => {}
        }
        result.record_import_outcome(import, outcome, observer, &counter);
    }
}

/// Format a single state-only effect line for `apply` output.
///
/// Extracted so the rendering can be asserted without intercepting
/// stdout. carina#3332: the `Remove` arm previously led with a red
/// lowercase `x`, which is visually indistinguishable from the `✗`
/// failure indicator used elsewhere in the apply output. The leading
/// token here is now a neutral `~` and the operation name
/// (`removed-from-state`) carries the meaning, so a state-only
/// success line can never be misread as a failure.
fn format_state_only_effect_line<S>(
    color_mode: crate::output_style::ColorMode,
    effect: &Effect<S>,
) -> Option<String> {
    match effect {
        Effect::Remove { id } => Some(format!(
            "  {} removed-from-state {}",
            "~".yellow(color_mode),
            id
        )),
        Effect::Move(move_edge) => {
            let from = move_edge.from();
            let to = move_edge.to();
            Some(format!(
                "  {} Moving {} -> {}",
                "->".yellow(color_mode),
                from,
                to
            ))
        }
        Effect::ReleaseListKeys {
            id,
            attribute,
            keys,
            ..
        } => Some(format!(
            "  {} Released {} key{} from authored state for {}.{}",
            "!".yellow(color_mode),
            keys.len(),
            if keys.len() == 1 { "" } else { "s" },
            id,
            attribute,
        )),
        Effect::Read { .. }
        | Effect::Create(_)
        | Effect::ResumeCreate { .. }
        | Effect::Update { .. }
        | Effect::Delete { .. }
        | Effect::Import { .. }
        | Effect::Wait { .. }
        | Effect::DeferredCreate(_)
        | Effect::DeferredReplace(_) => None,
    }
}

/// Report state-only effects (remove, move, keyed-list release) and return
/// their success count.
///
/// State writeback applies these effects to every checkpoint and to the final
/// state; this function only emits their user-facing output.
pub(crate) fn execute_state_only_effects<S>(
    color_mode: crate::output_style::ColorMode,
    plan: &carina_core::plan::Plan<S>,
    removals: &super::managed_refresh::ApplyStateRemovals,
) -> Result<usize, crate::error::AppError> {
    let effects = plan.effects();
    removals.validate(effects)?;
    let mut completed = 0;
    for effect in effects {
        if let Effect::Remove { id } = effect {
            match removals.authority(id)? {
                super::managed_refresh::RemovalAuthority::ConfirmedMissing(_) => {
                    completed += 1;
                    continue;
                }
                super::managed_refresh::RemovalAuthority::AlreadyRemoved => {
                    println!("{}: already removed from state", id.human());
                    continue;
                }
                super::managed_refresh::RemovalAuthority::Explicit
                | super::managed_refresh::RemovalAuthority::RecordedInSavedPlan => {}
            }
        }
        if let Some(line) = format_state_only_effect_line(color_mode, effect) {
            println!("{}", line);
            completed += 1;
        }
    }
    for (id, key) in plan.standalone_abandoned_deposed_generations() {
        println!(
            "  {} {} {} {}",
            "~".yellow(color_mode),
            id.display_type().cyan(color_mode).bold(color_mode),
            id.identity_str().yellow(color_mode).bold(color_mode),
            carina_core::plan_tree::abandoned_deposed_note(key).dimmed(color_mode),
        );
        completed += 1;
    }
    Ok(completed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use carina_core::executor::{EffectFailureKind, ExecutionCheckpointSink, ExecutionResult};
    use carina_core::plan::Plan;
    use carina_core::provider::AppliedIdentifier;
    use carina_core::provider::{
        CreateRequest, Provider, ProviderError, ProviderResult, ReadRequest, UpdateRequest,
    };
    use carina_core::resource::{
        ApplyTimeUnknown, ConcreteValue, DeferredValue, InterpolationPart, ResourceId, State, Value,
    };
    use futures::future::BoxFuture;
    use std::sync::Mutex;

    fn empty_result() -> ExecutionResult {
        ExecutionResult::empty()
    }

    #[test]
    fn import_iteration_publishes_once_after_multiple_result_mutations() {
        let snapshots = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = ExecutionCheckpointSink::new({
            let snapshots = std::sync::Arc::clone(&snapshots);
            move |snapshot| snapshots.lock().unwrap().push(snapshot)
        });
        let mut result = carina_core::test_utils::execution_writeback(empty_result(), sink);
        let id = ResourceId::with_identity("test.resource", "imported");
        let effect: Effect = Effect::Import {
            id: carina_core::resource::ResolvedResourceId::new(id.clone()),
            identifier: Value::Concrete(ConcreteValue::String("import-id".into())),
        };
        let counter = ProgressCounter::new(2);
        result.record_import_outcome(
            effect.as_import().expect("import fixture"),
            ImportOutcome::Imported(
                State::existing(id.clone(), std::collections::BTreeMap::new())
                    .with_identifier("import-id"),
            ),
            &carina_core::executor::NoopExecutionObserver,
            &counter,
        );
        {
            let saved = snapshots.lock().unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].success_count, 1);
            assert!(saved[0].applied_states.contains_key(&id));
        }
        result.record_import_outcome(
            effect.as_import().expect("import fixture"),
            ImportOutcome::Failed(EffectFailureKind::message("fixture failure")),
            &carina_core::executor::NoopExecutionObserver,
            &counter,
        );
        let saved = snapshots.lock().unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[1].success_count, 1);
        assert_eq!(saved[1].failure_count(), 1);
        assert!(saved[1].applied_states.contains_key(&id));
    }

    /// Mock provider that records every `read` call so the test can
    /// assert apply *never* invokes the provider when the import
    /// identifier is still deferred.
    struct ReadRecorder {
        reads: Mutex<Vec<(ResourceId, String)>>,
    }

    impl ReadRecorder {
        fn new() -> Self {
            Self {
                reads: Mutex::new(Vec::new()),
            }
        }

        fn read_count(&self) -> usize {
            self.reads.lock().unwrap().len()
        }
    }

    impl Provider for ReadRecorder {
        fn name(&self) -> &str {
            "mock"
        }

        fn read(
            &self,
            id: &ResourceId,
            identifier: &AppliedIdentifier,
            _request: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ReadOutcome>> {
            self.reads
                .lock()
                .unwrap()
                .push((id.clone(), identifier.as_str().to_string()));
            let id = id.clone();
            Box::pin(async move { Ok(carina_core::provider::ReadOutcome::not_found(id)) })
        }

        fn read_data_source(
            &self,
            _resource: &carina_core::provider::ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<State>> {
            Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
        }

        fn create(
            &self,
            _id: &ResourceId,
            _request: CreateRequest,
            _attempt: carina_core::provider::CreateAttempt,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::CreateOutcome, carina_core::provider::CreateFailure>,
        > {
            unreachable!("import path must not call create")
        }

        fn resume_create(
            &self,
            _request: carina_core::provider::ResumeCreateRequest,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::ResumeOutcome, carina_core::provider::ResumeFailure>,
        > {
            unreachable!("import path must not call resume_create")
        }

        fn update(
            &self,
            _id: &ResourceId,
            _identifier: &carina_core::provider::AppliedIdentifier,
            _request: UpdateRequest,
            _attempt: carina_core::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UpdateOutcome>> {
            unreachable!("import path must not call update")
        }

        fn delete(
            &self,
            _attempt: carina_core::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            unreachable!("import path must not call delete")
        }
    }

    /// carina#3329: an `Effect::Import` whose `identifier` is still a
    /// `Value::Deferred(Interpolation)` at apply time MUST be rejected
    /// before reaching the provider. Pre-#3329 the identifier was a
    /// plain `String`, so a partially-substituted "|literal|literal"
    /// would be passed straight to `provider.read()` with no warning.
    /// The `Value`-typed field plus `resolve_import_identifier` now
    /// gates that path.
    #[tokio::test]
    async fn execute_import_effects_rejects_deferred_identifier_without_calling_provider() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let id = ResourceId::with_identity("aws.route53.RecordSet", "r");
        let deferred = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Expr(Value::Deferred(DeferredValue::Unknown(
                ApplyTimeUnknown::PendingReRead(carina_core::resource::PendingReRead::not_found()),
            ))),
            InterpolationPart::Literal("|registry-dev.carina-rs.dev|NS".into()),
        ]));

        let mut plan = Plan::new();
        plan.add(Effect::Import {
            id: carina_core::resource::ResolvedResourceId::new(id.clone()),
            identifier: deferred,
        });

        let recorder = ReadRecorder::new();

        let recorder = std::sync::Arc::new(recorder);
        let mut result = carina_core::test_utils::execution_writeback(
            empty_result(),
            ExecutionCheckpointSink::noop(),
        );
        execute_import_effects(
            color_mode,
            &plan
                .clone()
                .admit(&carina_core::schema::SchemaRegistry::new())
                .unwrap(),
            &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&recorder))),
            &mut result,
            &ShutdownToken::running(),
            &carina_core::executor::NoopExecutionObserver,
        )
        .await;

        assert_eq!(
            recorder.read_count(),
            0,
            "provider.read() must NOT be called when the import identifier \
             is still deferred — that is the regression #3329 is preventing"
        );
        assert_eq!(
            result.result().failure_count(),
            1,
            "the deferred import must count as a failure"
        );
        assert_eq!(result.result().success_count, 0);
        let failure = &result.result().failures()[0];
        let EffectFailureKind::Execution { error } = failure.kind() else {
            panic!("deferred import resolution must retain its typed cause");
        };
        assert!(
            error.as_error().source().is_some(),
            "import context must retain its resolution cause"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn import_failures_report_real_plan_position_and_total() {
        let color_mode = crate::output_style::ColorMode::Plain;
        struct ProgressRecorder(Mutex<Vec<(usize, usize)>>);
        impl ExecutionObserver for ProgressRecorder {
            fn on_event(&self, event: &carina_core::executor::ExecutionEvent<'_>) {
                if let carina_core::executor::ExecutionEvent::EffectFailed {
                    progress,
                    duration,
                    ..
                } = event
                {
                    assert_eq!(duration.get(), std::time::Duration::ZERO);
                    self.0
                        .lock()
                        .unwrap()
                        .push((progress.completed(), progress.total()));
                }
            }
        }
        let mut plan = Plan::new();
        for name in ["first", "second", "third"] {
            plan.add(Effect::Import {
                id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
                    "test.resource",
                    name,
                )),
                identifier: Value::Concrete(ConcreteValue::String(name.into())),
            });
        }
        let observer = ProgressRecorder(Mutex::new(Vec::new()));
        let mut result = empty_result();
        // These effects completed in the executor before the import phase.
        result.success_count = 2;
        let mut result =
            carina_core::test_utils::execution_writeback(result, ExecutionCheckpointSink::noop());
        execute_import_effects(
            color_mode,
            &plan
                .clone()
                .admit(&carina_core::schema::SchemaRegistry::new())
                .unwrap(),
            &crate::provider_text_fixtures::boundary(Box::new(
                crate::test_support::serial_provider::SerialProvider::default(),
            )),
            &mut result,
            &ShutdownToken::running(),
            &observer,
        )
        .await;
        assert_eq!(*observer.0.lock().unwrap(), [(3, 5), (4, 5), (5, 5)]);
        assert_eq!(result.result().failure_count(), 3);
    }

    /// A concrete-string identifier still flows through to the provider unchanged.
    #[tokio::test]
    async fn execute_import_effects_passes_concrete_identifier_through() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let id = ResourceId::with_identity("aws.s3.Bucket", "b");
        let mut plan = Plan::new();
        plan.add(Effect::Import {
            id: carina_core::resource::ResolvedResourceId::new(id.clone()),
            identifier: Value::Concrete(ConcreteValue::String("my-bucket".into())),
        });

        let recorder = ReadRecorder::new();

        let recorder = std::sync::Arc::new(recorder);
        let mut result = carina_core::test_utils::execution_writeback(
            empty_result(),
            ExecutionCheckpointSink::noop(),
        );
        execute_import_effects(
            color_mode,
            &plan
                .clone()
                .admit(&carina_core::schema::SchemaRegistry::new())
                .unwrap(),
            &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&recorder))),
            &mut result,
            &ShutdownToken::running(),
            &carina_core::executor::NoopExecutionObserver,
        )
        .await;

        let reads = recorder.reads.lock().unwrap();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].1, "my-bucket");
    }

    /// carina#3332: the state-only `Remove` line must not shape-collide
    /// with the `✗` failure indicator. The previous output led with a
    /// red lowercase `x`, which in monospace terminals reads as
    /// failure. The fix moves the meaning into a word
    /// (`removed-from-state`) and uses a non-cross leading token, so
    /// the rendered line contains no `x` / `✗` glyph at all.
    #[test]
    fn remove_effect_line_has_no_failure_shaped_glyph() {
        let color_mode = crate::output_style::ColorMode::Ansi;

        let id =
            ResourceId::with_identity("aws.route53.RecordSet", "aws_route53_record_set_7059de08");
        let line = format_state_only_effect_line(
            color_mode,
            &Effect::<carina_core::resource::ModuleSource>::Remove {
                id: carina_core::resource::ResolvedResourceId::new(id.clone()),
            },
        )
        .expect("Remove must render a line");

        // No literal `x` or `✗` anywhere — the leading token and the
        // word `removed-from-state` are both x-free.
        assert!(
            !line.contains('x'),
            "rendered Remove line must contain no lowercase `x` glyph \
             (it shape-collides with the failure indicator); got: {line:?}"
        );
        assert!(
            !line.contains('✗'),
            "rendered Remove line must contain no `✗`; got: {line:?}"
        );
        // The operation name and the id are both present in plain form
        // so the user can read what happened to which resource.
        assert!(
            line.contains("removed-from-state"),
            "rendered Remove line must name the operation; got: {line:?}"
        );
        assert!(
            line.contains(&id.to_string()),
            "rendered Remove line must include the resource id; got: {line:?}"
        );
    }

    /// The Move arm is out of scope for #3332 (its leading `->` does
    /// not collide with `✗`), so its rendering must stay byte-identical.
    /// This pins the format so a future sweep of state-only output
    /// does not change it by accident.
    #[test]
    fn move_effect_line_format_is_unchanged() {
        let color_mode = crate::output_style::ColorMode::Plain;

        let from = ResourceId::with_identity("aws.s3.Bucket", "old");
        let to = ResourceId::with_identity("aws.s3.Bucket", "new");
        let line = format_state_only_effect_line(
            color_mode,
            &Effect::<carina_core::resource::ModuleSource>::Move(
                carina_core::effect::MoveEdge::for_test(
                    carina_core::resource::ResolvedResourceId::new(from.clone()),
                    carina_core::resource::ResolvedResourceId::new(to.clone()),
                    None,
                ),
            ),
        )
        .expect("Move must render a line");

        assert_eq!(line, format!("  -> Moving {} -> {}", from, to));
    }
}
