//! CLI observer that formats execution events for the shared progress backend.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::output_style::Colorize;
use carina_core::executor::{ExecutionEvent, ExecutionObserver};
use carina_core::plan::Plan;
use carina_core::provider::HostPartialReadDiagnostic;
use carina_core::resource::ModuleSource;
use carina_core::wait::WaitObservation;

use crate::commands::shared::progress::{
    EffectProgressKey, FailedOutcome, NonFailureOutcome, ProgressBackend, ProgressSink,
    format_duration, format_progress,
};
use crate::display::format_effect;

/// Render the shared diagnostic details for a mutation whose follow-up read
/// only partially succeeded.
pub(crate) fn partial_read_detail_lines(diagnostic: &HostPartialReadDiagnostic) -> [String; 3] {
    let missing = if diagnostic.missing_attributes().is_empty() {
        "(none)".to_string()
    } else {
        diagnostic
            .missing_attributes()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    [
        format!("reason: {}", diagnostic.reason()),
        format!("missing attributes: {missing}"),
        "state recorded; re-run apply to complete the read".to_string(),
    ]
}

/// CLI observer that prints colored progress output.
pub(crate) struct CliObserver<S = ModuleSource> {
    progress: ProgressBackend<EffectProgressKey<S>>,
    project_dir: PathBuf,
    color_mode: crate::output_style::ColorMode,
}

impl<S> CliObserver<S> {
    /// Create a new observer using stderr's terminal state.
    pub(crate) fn new(
        color_mode: crate::output_style::ColorMode,
        _plan: &Plan<S>,
        project_dir: &Path,
    ) -> Self
    where
        S: 'static,
    {
        Self {
            progress: ProgressBackend::new(color_mode, ProgressSink::Human),
            project_dir: project_dir.to_path_buf(),
            color_mode,
        }
    }
}

impl<S> ExecutionObserver<S> for CliObserver<S> {
    fn on_event(&self, event: &ExecutionEvent<S>) {
        let color_mode = self.color_mode;
        handle_event(color_mode, &self.progress, event, &self.project_dir);
    }
}

fn handle_event<S>(
    color_mode: crate::output_style::ColorMode,
    progress_backend: &ProgressBackend<EffectProgressKey<S>>,
    event: &ExecutionEvent<S>,
    project_dir: &Path,
) {
    match event {
        ExecutionEvent::Waiting { .. } => {
            // Dynamic display: don't show waiting resources.
            // They will appear when they start executing.
        }
        ExecutionEvent::ImportReading { id, identifier } => {
            progress_backend.info_line(format!(
                "{} Importing {id} (id: {identifier})...",
                "<-".cyan(color_mode)
            ));
        }
        ExecutionEvent::EffectStarted { effect, start: _ } => {
            if matches!(
                effect,
                carina_core::effect::Effect::Import { .. } | carina_core::effect::Effect::Move(_)
            ) {
                return;
            }
            progress_backend.start_effect(EffectProgressKey::new(effect), format_effect(effect));
        }
        ExecutionEvent::EffectInterrupted { effect, progress } => {
            let key = EffectProgressKey::new(effect);
            let counter = format_progress(progress).dimmed(color_mode);
            let outcome = NonFailureOutcome::unknown(format!(
                "{} - interrupted (outcome unknown) {}",
                format_effect(effect),
                counter
            ));
            progress_backend.finish(key, outcome);
        }
        ExecutionEvent::EffectSucceeded {
            effect,
            duration,
            progress,
            ..
        } => {
            match effect {
                carina_core::effect::Effect::Move(move_edge) => {
                    let from = move_edge.from();
                    let to = move_edge.to();

                    progress_backend
                        .info_line(format!("{} Moving {from} -> {to}", "->".yellow(color_mode)));
                    return;
                }
                carina_core::effect::Effect::Import { id, .. } => {
                    progress_backend
                        .outcome_line(NonFailureOutcome::success(format!("Imported {id}")));
                    return;
                }
                _ => {}
            }
            let key = EffectProgressKey::new(effect);
            let timing = format!("took {}", format_duration(duration.get())).dimmed(color_mode);
            let counter = format_progress(progress).dimmed(color_mode);
            let outcome = NonFailureOutcome::success(format!(
                "{} {} {}",
                format_effect(effect),
                timing,
                counter
            ));
            progress_backend.finish(key, outcome);
        }
        ExecutionEvent::EffectPartiallySucceeded {
            effect,
            diagnostic,
            duration,
            progress,
            ..
        } => {
            let key = EffectProgressKey::new(effect);
            let timing = format!("took {}", format_duration(duration.get())).dimmed(color_mode);
            let counter = format_progress(progress).dimmed(color_mode);
            let [reason, missing, state_recorded] = partial_read_detail_lines(diagnostic);
            let outcome = NonFailureOutcome::partial(
                format!("{} (partial) {} {}", format_effect(effect), timing, counter),
                [reason, missing, state_recorded],
            );
            progress_backend.finish(key, outcome);
        }
        ExecutionEvent::EffectFailed {
            effect,
            failure,
            recovery,
            duration,
            progress,
        } => {
            let key = EffectProgressKey::new(effect);
            let timing = format!("took {}", format_duration(duration.get())).dimmed(color_mode);
            let counter = format_progress(progress).dimmed(color_mode);
            let mut details = vec![failure.to_string()];
            if let Some(recovery) = recovery {
                details.push(recovery.display_with_project_dir(project_dir).to_string());
            }
            let outcome = FailedOutcome::new(
                format!("{} {} {}", format_effect(effect), timing, counter),
                details,
            );
            progress_backend.finish_failed(key, outcome);
        }
        ExecutionEvent::EffectSkipped {
            effect,
            reason,
            progress,
        } => {
            let key = EffectProgressKey::new(effect);
            let counter = format_progress(progress).dimmed(color_mode);
            let outcome = NonFailureOutcome::skipped(format!(
                "{} - {} {}",
                format_effect(effect),
                reason,
                counter
            ));
            // Skipped effects may not have a spinner (they were never started).
            progress_backend.finish(key, outcome);
        }
        ExecutionEvent::WaitPolling {
            effect,
            observation,
            elapsed,
        } => {
            let key = EffectProgressKey::new(effect);
            progress_backend.in_flight_line(&key, format_wait_polling_line(observation, *elapsed));
        }
        ExecutionEvent::CascadeUpdateSucceeded { id } => {
            progress_backend
                .outcome_line(NonFailureOutcome::success(format!("Update {id} (cascade)")));
        }
        ExecutionEvent::CascadeUpdateFailed { id, error } => {
            progress_backend.failed_line(FailedOutcome::new(
                format!("Update {id} (cascade)"),
                [error.to_string()],
            ));
        }
        ExecutionEvent::RefreshStarted => {
            progress_backend.section_header(format!(
                "{}",
                "Refreshing uncertain resource states...".cyan(color_mode)
            ));
        }
        ExecutionEvent::RefreshSucceeded { id } => {
            progress_backend.outcome_line(NonFailureOutcome::success(format!("Refresh {id}")));
        }
        ExecutionEvent::RefreshFailed { id, error } => {
            progress_backend.info_line(format!(
                "{} Refresh {} - {}",
                "!".yellow(color_mode),
                id,
                carina_core::executor::render_error_chain(*error)
            ));
        }
        ExecutionEvent::ModuleConstraintFailed { failure } => {
            progress_backend.failed_line(FailedOutcome::new(
                "Module constraint",
                [failure.to_string()],
            ));
        }
    }
}

fn format_wait_polling_line(observation: &WaitObservation, elapsed: Duration) -> String {
    let observed = observation.format_progress_attribute();
    format!(
        "~ {}: waited {}, {}",
        observation.binding(),
        format_duration(elapsed),
        observed
    )
}

#[cfg(test)]
mod tests {
    use crate::provider_text_fixtures::*;
    use carina_core::provider::PartialReadDiagnostic;
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::commands::shared::progress::wait_for_output_contains;
    use carina_core::effect::Effect;
    use carina_core::effect::EffectGeneration;
    use carina_core::executor::ProgressInfo;
    use carina_core::resource::ResolvedResourceId;
    use carina_core::resource::{
        ApplyTimeUnknown, ConcreteValue, DeferredValue, ResolvedResource, Resource, ResourceId,
        Value,
    };
    use carina_core::wait::predicate::{AttrPath, WaitPredicate};
    use indexmap::IndexMap;
    use indicatif::ProgressDrawTarget;

    #[derive(Clone, Default)]
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn plain_output(color_mode: crate::output_style::ColorMode, event: &ExecutionEvent) -> String {
        plain_output_at(color_mode, event, Path::new("test-project"))
    }

    fn plain_output_at(
        color_mode: crate::output_style::ColorMode,
        event: &ExecutionEvent,
        project_dir: &Path,
    ) -> String {
        let output = SharedWriter::default();
        let backend = ProgressBackend::plain(color_mode, output.clone());
        handle_event(color_mode, &backend, event, project_dir);
        strip_ansi(&String::from_utf8(output.0.lock().unwrap().clone()).unwrap())
    }

    fn plain_failure_output_at(
        effect: &Effect,
        kind: carina_core::executor::EffectFailureKind,
        context: carina_core::executor::FailureEventContext<'_>,
        project_dir: &Path,
    ) -> String {
        let color_mode = crate::output_style::ColorMode::Plain;
        struct Renderer<'a> {
            backend: ProgressBackend<EffectProgressKey>,
            project_dir: &'a Path,
        }
        impl ExecutionObserver for Renderer<'_> {
            fn on_event(&self, event: &ExecutionEvent<'_>) {
                let color_mode = crate::output_style::ColorMode::Plain;
                handle_event(color_mode, &self.backend, event, self.project_dir);
            }
        }
        let output = SharedWriter::default();
        let observer = Renderer {
            backend: ProgressBackend::plain(color_mode, output.clone()),
            project_dir,
        };
        carina_core::executor::FailureSink::default().record(
            &observer,
            carina_core::executor::FailureReport::Effect {
                effect,
                kind,
                context,
            },
        );
        strip_ansi(&String::from_utf8(output.0.lock().unwrap().clone()).unwrap())
    }

    fn strip_ansi(input: &str) -> String {
        let mut output = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.next_if_eq(&'[').is_some() {
                for code in chars.by_ref() {
                    if code.is_ascii_alphabetic() || code == '~' {
                        break;
                    }
                }
            } else {
                output.push(ch);
            }
        }
        output
    }

    fn resolved(resource: Resource) -> ResolvedResource {
        ResolvedResource::new((resource).into_value_snapshot())
    }

    fn absolute_binding(name: &str) -> carina_core::resource::AbsoluteBindingAddress {
        carina_core::resource::absolute_binding_address_for_test(name)
    }

    #[test]
    fn deferred_child_import_progress_waits_for_the_read_identifier() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let output = SharedWriter::default();
        let backend = ProgressBackend::plain_with_interval(
            color_mode,
            output.clone(),
            Duration::from_secs(3_600),
        );
        let id = carina_core::resource::ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "rs[0]",
            None,
        );
        let effect: Effect = Effect::Import {
            id: id.clone(),
            identifier: carina_core::resource::AuthoredValue::resource_ref(
                "producer",
                "identifier",
                vec![],
            )
            .resolve_root_for_test()
            .into_expanded()
            .expect("observer fixture contains no parser placeholder"),
        };
        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::effect_started_for_test(&effect),
            Path::new("test-project"),
        );
        assert!(output.0.lock().unwrap().is_empty());
        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::ImportReading {
                id: &id,
                identifier: "resolved-id",
            },
            Path::new("test-project"),
        );
        assert_eq!(
            String::from_utf8(output.0.lock().unwrap().clone()).unwrap(),
            "  <- Importing mock.test.resource.rs[0] (id: resolved-id)...\n"
        );
        let observer = CliObserver {
            progress: backend,
            project_dir: Path::new("test-project").to_path_buf(),
            color_mode,
        };
        let counter = carina_core::executor::ProgressCounter::new(2);
        counter.emit_terminal(|progress| {
            observer.on_event(&ExecutionEvent::EffectSucceeded {
                effect: &effect,
                state: None,
                duration: carina_core::provider_call_time::ProviderCallTime::not_called(),
                progress,
            })
        });
        let mut failures = carina_core::executor::FailureSink::default();
        counter.emit_terminal(|progress| {
            failures.record(
                &observer,
                carina_core::executor::FailureReport::Effect {
                    effect: &effect,
                    kind: carina_core::executor::EffectFailureKind::message(
                        "fixture import failure",
                    ),
                    context: carina_core::executor::FailureEventContext {
                        recovery: None,
                        duration: carina_core::provider_call_time::ProviderCallTime::not_called(),
                        progress,
                    },
                },
            )
        });
        let rendered = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert!(
            rendered.contains("✓ Imported mock.test.resource.rs[0]"),
            "{rendered}"
        );
        assert!(rendered.contains('✗'), "{rendered}");
        assert!(rendered.contains("fixture import failure"), "{rendered}");
    }

    fn dummy_create_effect() -> Effect {
        Effect::Create(resolved(Resource::new("aws.s3.Bucket", "demo")))
    }

    fn dummy_wait_effect() -> Effect {
        let target = resolved(Resource::new("aws.acm.Certificate", "demo"));
        Effect::Wait {
            id: carina_core::resource::ResolvedResourceId::with_identity("__wait", "demo_ready"),
            target_id: carina_core::wait::ManagedWaitTarget::for_test(&target),
            until: equals_predicate(AttrPath::single("status"), "issued"),
            until_surface: "demo.status == issued".to_string(),
            timeout: Duration::from_secs(300),
            interval: Duration::from_secs(5),
            explicit_dependencies: Default::default(),
        }
    }

    fn dummy_delete_effect(generation: EffectGeneration) -> Effect {
        Effect::Delete {
            id: ResolvedResourceId::with_provider_identity("mock", "test.resource", "same", None),
            identifier: crate::fixture_applied_identifier("mock-id"),
            generation,
            directives: Default::default(),
            binding: Some(absolute_binding("same")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        }
    }

    fn wait_observation<'a>(
        predicate: &'a WaitPredicate,
        protected_observation: &'a carina_core::value::ProtectedObservation,
    ) -> WaitObservation<'a> {
        WaitObservation::new("demo_ready", predicate, protected_observation)
    }

    fn equals_predicate(attr: AttrPath, value: &str) -> WaitPredicate {
        WaitPredicate::equals(
            attr,
            serde_json::from_value::<carina_core::wait::WaitRhs>(
                serde_json::json!({"String": format!("'{value}'")}),
            )
            .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn wait_observed_attr_is_deterministic() {
        let target_id = ResourceId::with_identity("aws.test.Resource", "demo");
        let attrs = std::collections::BTreeMap::from([
            (
                "status".to_string(),
                Value::Concrete(ConcreteValue::String("pending".into())),
            ),
            (
                "arn".to_string(),
                Value::Concrete(ConcreteValue::String("arn:demo".into())),
            ),
        ]);
        let predicate = equals_predicate(AttrPath::single("missing"), "present");
        let protected_observation = crate::test_support::protected_observation(
            &carina_core::resource::SnapshotState::existing(target_id, attrs),
        );
        let observation = wait_observation(&predicate, &protected_observation);

        assert_eq!(observation.format_progress_attribute(), "arn=arn:demo");
    }

    #[test]
    fn wait_observed_attr_uses_predicate_attr_when_present() {
        let target_id = ResourceId::with_identity("aws.test.Resource", "demo");
        let status = AttrPath::single("status");
        let predicate = equals_predicate(status, "pending");
        let attrs = std::collections::BTreeMap::from([
            (
                "arn".to_string(),
                Value::Concrete(ConcreteValue::String("arn:demo".into())),
            ),
            (
                "status".to_string(),
                Value::Concrete(ConcreteValue::String("pending".into())),
            ),
        ]);
        let protected_observation = crate::test_support::protected_observation(
            &carina_core::resource::SnapshotState::existing(target_id, attrs),
        );
        let observation = wait_observation(&predicate, &protected_observation);

        assert_eq!(observation.format_progress_attribute(), "status=pending");
    }

    #[test]
    fn wait_observed_attr_formats_multi_segment_predicate_attr() {
        let target_id = ResourceId::with_identity("aws.test.Resource", "demo");
        let renewal_status =
            AttrPath::try_new(vec!["renewal_summary".into(), "renewal_status".into()]).unwrap();
        let predicate = equals_predicate(renewal_status, "PENDING");
        let attrs = std::collections::BTreeMap::from([(
            "renewal_summary".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "renewal_status".to_string(),
                Value::Concrete(ConcreteValue::String("PENDING".into())),
            )]))),
        )]);
        let protected_observation = crate::test_support::protected_observation(
            &carina_core::resource::SnapshotState::existing(target_id, attrs),
        );
        let observation = wait_observation(&predicate, &protected_observation);

        assert_eq!(
            observation.format_progress_attribute(),
            "renewal_summary.renewal_status=PENDING"
        );
    }

    #[test]
    fn wait_observed_attr_falls_back_to_sort_first_when_predicate_attr_missing() {
        let target_id = ResourceId::with_identity("aws.test.Resource", "demo");
        let xyz = AttrPath::single("xyz");
        let predicate = equals_predicate(xyz, "present");
        let attrs = std::collections::BTreeMap::from([
            (
                "status".to_string(),
                Value::Concrete(ConcreteValue::String("pending".into())),
            ),
            (
                "arn".to_string(),
                Value::Concrete(ConcreteValue::String("arn:demo".into())),
            ),
        ]);
        let protected_observation = crate::test_support::protected_observation(
            &carina_core::resource::SnapshotState::existing(target_id, attrs),
        );
        let observation = wait_observation(&predicate, &protected_observation);

        assert_eq!(observation.format_progress_attribute(), "arn=arn:demo");
    }

    #[test]
    fn wait_observed_attr_uses_display_formatting() {
        let target_id = ResourceId::with_identity("aws.test.Resource", "demo");
        let attrs = std::collections::BTreeMap::from([(
            "arn".to_string(),
            Value::Concrete(ConcreteValue::String(
                "arn:aws:acm:1:certificate/abc".into(),
            )),
        )]);
        let predicate = equals_predicate(AttrPath::single("missing"), "present");
        let protected_observation = crate::test_support::protected_observation(
            &carina_core::resource::SnapshotState::existing(target_id, attrs),
        );
        let observation = wait_observation(&predicate, &protected_observation);

        assert_eq!(
            observation.format_progress_attribute(),
            "arn=arn:aws:acm:1:certificate/abc"
        );
    }

    #[test]
    fn wait_observed_attr_handles_unknown_value() {
        let target_id = ResourceId::with_identity("aws.test.Resource", "demo");
        let attrs = std::collections::BTreeMap::from([(
            "status".to_string(),
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                carina_core::resource::PendingReRead::not_found(),
            ))),
        )]);
        let predicate = equals_predicate(AttrPath::single("missing"), "present");
        let protected_observation = crate::test_support::protected_observation(
            &carina_core::resource::SnapshotState::existing(target_id, attrs),
        );
        let observation = wait_observation(&predicate, &protected_observation);

        assert_eq!(
            observation.format_progress_attribute(),
            "status=(unknown until next refresh: resource was not found during read after apply)"
        );
    }

    #[test]
    fn plain_started_and_waiting_write_nothing_immediately() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let effect = dummy_create_effect();
        assert!(
            plain_output(
                color_mode,
                &ExecutionEvent::effect_started_for_test(&effect)
            )
            .is_empty()
        );
        assert!(
            plain_output(
                color_mode,
                &ExecutionEvent::Waiting {
                    effect: &effect,
                    pending_dependencies: vec!["x".into()],
                }
            )
            .is_empty()
        );
    }

    #[test]
    fn plain_observer_heartbeat_precedes_success_outcome() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let output = SharedWriter::default();
        let backend = ProgressBackend::plain_with_interval(
            color_mode,
            output.clone(),
            Duration::from_millis(10),
        );
        let effect = dummy_create_effect();
        let label = format_effect(&effect);

        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::effect_started_for_test(&effect),
            Path::new("test-project"),
        );
        wait_for_output_contains(&output.0, &format!("Still running: {label}"));

        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::EffectSucceeded {
                effect: &effect,
                state: None,
                duration: carina_core::provider_call_time::ProviderCallTime::for_test(
                    Duration::from_millis(123),
                ),
                progress: &ProgressInfo::for_test(1, 1),
            },
            Path::new("test-project"),
        );

        drop(backend);
        let rendered = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        let heartbeat = rendered.rfind(&format!("Still running: {label}")).unwrap();
        let outcome = rendered.find('✓').unwrap();
        assert!(
            heartbeat < outcome,
            "observer heartbeat must precede the outcome: {rendered:?}",
        );
    }

    #[test]
    fn plain_interrupted_finishes_effect_and_stops_heartbeats() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let output = SharedWriter::default();
        let backend = ProgressBackend::plain(color_mode, output.clone());
        let effect = dummy_create_effect();

        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::effect_started_for_test(&effect),
            Path::new("test-project"),
        );
        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::EffectInterrupted {
                effect: &effect,
                progress: &ProgressInfo::for_test(1, 3),
            },
            Path::new("test-project"),
        );

        assert_eq!(backend.active_count(), 0);
        let after_interrupted = output.0.lock().unwrap().clone();
        assert_eq!(
            String::from_utf8(after_interrupted.clone()).unwrap(),
            "  ? Create aws.s3.Bucket demo - interrupted (outcome unknown) 1/3\n"
        );

        backend.emit_heartbeats_at(std::time::Instant::now() + Duration::from_secs(3_600));
        assert_eq!(*output.0.lock().unwrap(), after_interrupted);
    }

    #[test]
    fn provider_text_wait_observer_escapes_keys_without_changing_selection() {
        let raw = "\x1b]52;c;ZXZpbA==\x07\x1b[2J";
        let target = ResourceId::with_identity("aws.acm.Certificate", "demo");
        let attrs = std::collections::BTreeMap::from([
            (
                raw.to_string(),
                Value::Concrete(ConcreteValue::String("observed".into())),
            ),
            (
                "A".to_string(),
                Value::Concrete(ConcreteValue::String("second".into())),
            ),
        ]);
        for predicate in [
            equals_predicate(AttrPath::single(raw), "issued"),
            equals_predicate(AttrPath::single("missing"), "issued"),
        ] {
            let protected_observation = crate::test_support::protected_observation(
                &carina_core::resource::SnapshotState::existing(target.clone(), attrs.clone()),
            );
            let observation = wait_observation(&predicate, &protected_observation);
            let line = format_wait_polling_line(&observation, Duration::from_secs(5));
            assert!(!line.contains(['\x1b', '\x07']));
            assert!(line.ends_with("\\u{1b}]52;c;ZXZpbA==\\u{7}\\u{1b}[2J=observed"));
        }
        assert!(attrs.contains_key(raw));
    }

    #[test]
    fn provider_text_wait_observer_escapes_provider_attribute_values() {
        let raw = "\x1b]52;c;ZXZpbA==\x07\x1b[2J";
        let target = ResourceId::with_identity("aws.acm.Certificate", "demo");
        let attrs = std::collections::BTreeMap::from([(
            "status".into(),
            Value::Concrete(ConcreteValue::String(raw.into())),
        )]);
        for predicate in [
            equals_predicate(AttrPath::single("status"), "issued"),
            equals_predicate(AttrPath::single("missing"), "issued"),
        ] {
            let protected_observation = crate::test_support::protected_observation(
                &carina_core::resource::SnapshotState::existing(target.clone(), attrs.clone()),
            );
            let observation = wait_observation(&predicate, &protected_observation);
            let line = format_wait_polling_line(&observation, Duration::from_secs(5));
            assert!(!line.contains(['\x1b', '\x07']));
            assert!(line.contains("status=\\u{1b}]52;c;ZXZpbA==\\u{7}\\u{1b}[2J"));
        }
    }

    #[test]
    fn wait_polling_resets_plain_generic_heartbeat_schedule() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let output = SharedWriter::default();
        let interval = Duration::from_secs(30);
        let backend = ProgressBackend::plain_with_interval(color_mode, output.clone(), interval);
        let effect = dummy_wait_effect();
        let key = EffectProgressKey::new(&effect);
        let target_id = ResourceId::with_identity("aws.acm.Certificate", "demo");
        let predicate = equals_predicate(AttrPath::single("status"), "issued");
        let attrs = std::collections::BTreeMap::from([(
            "status".to_string(),
            Value::Concrete(ConcreteValue::String("pending".into())),
        )]);
        let protected_observation = crate::test_support::protected_observation(
            &carina_core::resource::SnapshotState::existing(target_id, attrs),
        );
        let observation = wait_observation(&predicate, &protected_observation);

        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::effect_started_for_test(&effect),
            Path::new("test-project"),
        );
        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::WaitPolling {
                effect: &effect,
                observation,
                elapsed: Duration::from_secs(30),
            },
            Path::new("test-project"),
        );
        let before_generic_heartbeat = output.0.lock().unwrap().clone();
        let last_reported = backend.plain_last_reported(&key).unwrap();

        backend.emit_heartbeats_at(last_reported + interval - Duration::from_millis(1));

        assert_eq!(*output.0.lock().unwrap(), before_generic_heartbeat);
        assert!(
            String::from_utf8(before_generic_heartbeat)
                .unwrap()
                .contains("~ demo_ready: waited 30.0s, status=pending")
        );
    }

    #[test]
    fn plain_emits_one_line_per_succeeded() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let effect = dummy_create_effect();
        let output = plain_output(
            color_mode,
            &ExecutionEvent::EffectSucceeded {
                effect: &effect,
                state: None,
                duration: carina_core::provider_call_time::ProviderCallTime::for_test(
                    Duration::from_millis(123),
                ),
                progress: &ProgressInfo::for_test(1, 3),
            },
        );
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), 1);
        let line = lines[0];
        assert!(line.contains("✓"), "missing check mark: {line}");
        assert!(line.contains("Create"), "missing verb: {line}");
        assert!(line.contains("demo"), "missing resource name: {line}");
        assert!(line.contains("took"), "missing `took` label: {line}");
        assert!(line.contains("1/3"), "missing counter: {line}");
    }

    #[test]
    fn plain_partial_success_detail_lines_are_stable() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let effect = dummy_create_effect();
        let state = carina_core::resource::SnapshotState::not_found(ResourceId::with_identity(
            "aws.s3.Bucket",
            "demo",
        ));
        let diagnostic = carina_core::provider::PartialReadDiagnostic::new(
            carina_core::provider_text::ProviderDiagnostic::message(
                "provider read was incomplete".into(),
            ),
            (vec!["arn".to_string(), "versioning".to_string()])
                .try_into()
                .expect("nonempty partial attributes"),
        )
        .into_host_for_test();

        let output = plain_output(
            color_mode,
            &ExecutionEvent::EffectPartiallySucceeded {
                effect: &effect,
                state: &state,
                diagnostic: &diagnostic,
                duration: carina_core::provider_call_time::ProviderCallTime::for_test(
                    Duration::from_millis(123),
                ),
                progress: &ProgressInfo::for_test(1, 3),
            },
        );
        let lines: Vec<_> = output.lines().collect();

        assert_eq!(
            lines,
            [
                "  ⚠ Create aws.s3.Bucket demo (partial) took 0.1s 1/3",
                "      → reason: provider read was incomplete",
                "      → missing attributes: arn, versioning",
                "      → state recorded; re-run apply to complete the read",
            ]
        );
    }

    #[test]
    fn partial_read_detail_lines_render_none_for_empty_missing_attributes() {
        let diagnostic: carina_core::provider::HostPartialReadDiagnostic =
            serde_json::from_value::<PartialReadDiagnostic>(serde_json::json!({
                "reason": "provider returned no attributes",
                "missing_attributes": [],
            }))
            .expect("serialized diagnostic shape is valid")
            .into_host_for_test();

        assert_eq!(
            partial_read_detail_lines(&diagnostic),
            [
                "reason: provider returned no attributes",
                "missing attributes: (none)",
                "state recorded; re-run apply to complete the read",
            ]
        );
    }

    #[test]
    fn cycle_members_and_provider_chains_are_rendered_once_across_progress_and_summary() {
        let color_mode = crate::output_style::ColorMode::Plain;
        use carina_core::executor::{
            EffectFailureKind, FailureEventContext, FailureReport, FailureSink,
        };
        use std::collections::{HashMap, HashSet};

        struct Renderer(ProgressBackend<EffectProgressKey>);
        impl ExecutionObserver for Renderer {
            fn on_event(&self, event: &ExecutionEvent<'_>) {
                let color_mode = crate::output_style::ColorMode::Plain;
                handle_event(color_mode, &self.0, event, Path::new("project"));
            }
        }
        let effects: Vec<Effect> = ["blocked", "a", "b", "c", "provider"]
            .into_iter()
            .map(|name| {
                Effect::Create(ResolvedResource::new(
                    (Resource::new("test.resource", name)).into_value_snapshot(),
                ))
            })
            .collect();
        let deps = HashMap::from([
            (0, std::collections::BTreeSet::from([3])),
            (1, std::collections::BTreeSet::from([2])),
            (2, std::collections::BTreeSet::from([3])),
            (3, std::collections::BTreeSet::from([1])),
        ]);
        let output = SharedWriter::default();
        let observer = Renderer(ProgressBackend::plain(color_mode, output.clone()));
        let mut sink = FailureSink::default();
        let mut classified = carina_core::executor::classify_stalled_effects(
            &effects,
            &deps,
            &HashSet::from([0, 1, 2, 3]),
            &HashSet::new(),
        );
        classified.push((
            4,
            EffectFailureKind::provider_with_context(
                "delete failed",
                std::io::Error::other("distinctive provider root"),
            ),
        ));
        for (position, (idx, kind)) in classified.into_iter().enumerate() {
            sink.record(
                &observer,
                FailureReport::Effect {
                    effect: &effects[idx],
                    kind,
                    context: FailureEventContext {
                        recovery: None,
                        duration: carina_core::provider_call_time::ProviderCallTime::for_test(
                            Duration::ZERO,
                        ),
                        progress: &ProgressInfo::for_test(position + 1, effects.len()),
                    },
                },
            );
        }
        let streamed = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        let summary =
            crate::error::ExecutionFailureReport::new("Apply failed.".into(), sink.failures())
                .to_string();
        let stderr = format!("{streamed}Error: {summary}");
        let members = "{create test.resource.a, create test.resource.b, create test.resource.c}";
        assert_eq!(stderr.matches(members).count(), 1, "{stderr}");
        assert!(
            stderr.find(members).unwrap()
                < stderr
                    .find("blocked by the dependency cycle containing create test.resource.a")
                    .unwrap(),
            "{stderr}"
        );
        assert_eq!(
            stderr.matches("distinctive provider root").count(),
            1,
            "{stderr}"
        );
        assert!(
            summary.contains("create test.resource.provider: provider error"),
            "{summary}"
        );
        assert!(
            summary.contains("create test.resource.blocked: blocked by the dependency cycle containing create test.resource.a"),
            "{summary}"
        );
    }

    #[test]
    fn plain_failed_includes_error_on_second_line() {
        let effect = dummy_create_effect();
        let output = plain_failure_output_at(
            &effect,
            carina_core::executor::EffectFailureKind::message("boom"),
            carina_core::executor::FailureEventContext {
                recovery: None,
                duration: carina_core::provider_call_time::ProviderCallTime::for_test(
                    Duration::from_millis(50),
                ),
                progress: &ProgressInfo::for_test(2, 3),
            },
            Path::new("test-project"),
        );
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("✗"));
        assert!(
            lines[0].contains("took"),
            "missing `took` label: {}",
            lines[0]
        );
        assert!(lines[1].contains("boom"));
    }

    #[test]
    fn outcome_unknown_failure_uses_project_scoped_plan_recovery() {
        let effect = dummy_create_effect();
        let unknown = crate::fixture_unknown_create_outcome(
            effect.resource_id(),
            carina_core::provider::ProviderError::api_error("guest call timed out"),
        );
        let recovery = carina_core::plan::PlanError::create_outcome_unknown(&unknown);
        let output = plain_failure_output_at(
            &effect,
            carina_core::executor::EffectFailureKind::message("guest call timed out"),
            carina_core::executor::FailureEventContext {
                recovery: Some(&recovery),
                duration: carina_core::provider_call_time::ProviderCallTime::for_test(
                    Duration::from_millis(50),
                ),
                progress: &ProgressInfo::for_test(1, 1),
            },
            Path::new("infra/production project"),
        );

        assert!(output.contains("if it exists: import { to = aws.s3.Bucket \"demo\" id = \"…\" }"));
        assert!(output.contains(
            "if it doesn't: carina state forget aws.s3.Bucket demo 'infra/production project'"
        ));
    }

    #[test]
    fn refresh_started_uses_an_empty_line_and_column_zero_header() {
        let color_mode = crate::output_style::ColorMode::Plain;
        assert_eq!(
            plain_output(color_mode, &ExecutionEvent::RefreshStarted),
            "\nRefreshing uncertain resource states...\n",
        );
    }

    #[test]
    fn identical_effect_labels_keep_distinct_live_spinners() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let first = dummy_delete_effect(EffectGeneration::Deposed(
            carina_state::DeposedKey::new_unique(),
        ));
        let second = dummy_delete_effect(EffectGeneration::Deposed(
            carina_state::DeposedKey::new_unique(),
        ));
        assert_eq!(format_effect(&first), format_effect(&second));

        let backend = ProgressBackend::tty(
            color_mode,
            ProgressDrawTarget::hidden(),
            std::io::sink(),
            std::io::sink(),
        );
        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::effect_started_for_test(&first),
            Path::new("test-project"),
        );
        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::effect_started_for_test(&second),
            Path::new("test-project"),
        );

        assert_eq!(
            backend.active_count(),
            2,
            "equal display labels must not replace each other's spinner",
        );

        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::EffectSucceeded {
                effect: &first,
                state: None,
                duration: carina_core::provider_call_time::ProviderCallTime::for_test(
                    Duration::from_millis(1),
                ),
                progress: &ProgressInfo::for_test(1, 2),
            },
            Path::new("test-project"),
        );
        assert_eq!(
            backend.active_count(),
            1,
            "finishing one equal-looking effect must leave the other spinner active",
        );

        handle_event(
            color_mode,
            &backend,
            &ExecutionEvent::EffectSucceeded {
                effect: &second,
                state: None,
                duration: carina_core::provider_call_time::ProviderCallTime::for_test(
                    Duration::from_millis(1),
                ),
                progress: &ProgressInfo::for_test(2, 2),
            },
            Path::new("test-project"),
        );
        assert_eq!(backend.active_count(), 0);
    }

    #[test]
    fn plain_skipped_includes_reason() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let effect = dummy_create_effect();
        let output = plain_output(
            color_mode,
            &ExecutionEvent::EffectSkipped {
                effect: &effect,
                reason: "dependency 'x' failed",
                progress: &ProgressInfo::for_test(3, 3),
            },
        );
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("dependency 'x' failed"));
    }
}
