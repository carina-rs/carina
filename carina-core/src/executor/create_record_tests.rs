//! #4814 contracts for executor-owned records and acknowledged state writes.
use super::*;
use crate::executor::{ExecutionCheckpoint, ExecutionWriteback};
use crate::state_document::StateWritten;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::{Semaphore, mpsc};

#[tokio::test]
async fn missing_one_create_record_does_not_reject_a_written_sibling_record() {
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let missing = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("missing", &[]),
        ))
        .unwrap();
    let written = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("written", &[]),
        ))
        .unwrap();
    let record = written.slot().record().clone();
    let (sink, mut receiver) = checkpoint_channel();
    accumulator.publish_if_dirty(&sink);
    let checkpoint = receiver.recv().await.unwrap();
    let document = crate::test_utils::CreateRecordTestDocument::new(vec![(
        record.id().clone(),
        crate::state_document::CurrentInstance::CreateOutcomeUnknown { unknown: record },
    )]);
    assert!(
        checkpoint
            .commit(&document, None, |_| {
                std::future::ready(Ok::<_, std::io::Error>(StateWritten))
            })
            .await
            .is_err()
    );
    assert!(missing.wait().await.is_err());
    assert!(written.wait().await.is_ok());
}

#[tokio::test]
async fn fresh_create_results_retain_their_own_slot_record() {
    for fixture in [
        None,
        Some(ClassifiedCreateFixture::OutcomeUnknown),
        Some(ClassifiedCreateFixture::IdentifierReported),
        Some(ClassifiedCreateFixture::InFlight),
    ] {
        let resource = make_resource("recorded", &[]);
        let provider = MockProvider::new();
        if let Some(fixture) = fixture {
            provider.push_classified_create(fixture);
        } else {
            provider.push_create(Ok(ok_state(&resource.id)));
        }
        let (mut accumulator, _) =
            ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
        let waiting = accumulator
            .record_create(crate::test_utils::prepared_write::create_permit(&resource))
            .unwrap();
        let original = waiting.slot().record().clone();
        accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
        let recorded = waiting.wait().await.unwrap();
        let outcome = recorded
            .dispatch(&crate::provider::ProviderBoundary::fixture(&provider))
            .await;
        let retained = match outcome {
            Ok(completed) => match completed.request.kind() {
                AcceptedRequestKind::Create(CreateProvenance::Fresh(record)) => record.clone(),
                other => panic!("fresh create must retain its record: {other:?}"),
            },
            Err(failure) => match failure.into_kind() {
                crate::provider::HostCreateFailureKind::OutcomeUnknown { unknown, .. } => {
                    Arc::new(unknown)
                }
                crate::provider::HostCreateFailureKind::IdentifierReported {
                    identified, ..
                } => match identified.writeback().provenance() {
                    CreateProvenance::Fresh(record) => record.clone(),
                    CreateProvenance::Resumed => panic!("fresh observation cannot be resumed"),
                },
                crate::provider::HostCreateFailureKind::InFlight { pending, .. } => match pending
                    .persistence()
                {
                    crate::provider::InFlightPersistence::Fresh(fresh) => match fresh
                        .writeback()
                        .provenance()
                    {
                        CreateProvenance::Fresh(record) => record.clone(),
                        CreateProvenance::Resumed => panic!("fresh continuation cannot be resumed"),
                    },
                    crate::provider::InFlightPersistence::Persisted => {
                        panic!("fresh continuation cannot be persisted")
                    }
                },
                other => panic!("unexpected create outcome: {other:?}"),
            },
        };
        assert_eq!(retained.as_ref(), &original);
        assert_eq!(
            serde_json::to_value(retained.as_ref()).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
    }
}

#[tokio::test]
async fn import_answer_for_another_id_records_a_failed_import() {
    let effect: Effect = Effect::Import {
        id: resolved(make_resource("expected", &[])).resolved_id(),
        identifier: Value::Concrete(ConcreteValue::String("import-id".into())),
    };
    let mut plan = Plan::new();
    plan.add(effect.clone());
    let provider = MockProvider::new();
    provider.push_read(Ok(ok_state(&make_resource("other", &[]).id)));
    let result = execute_lifecycle_fixture(&provider, &plan, HashMap::new()).await;
    assert_eq!(result.failure_count(), 1);
    assert_eq!(result.success_count, 0);
    assert!(result.applied_states.is_empty());
    assert!(
        result.failures()[0]
            .kind()
            .to_string()
            .contains("provider returned import outcome for")
    );
    assert_eq!(
        result.failures()[0].endpoint().unwrap().resource_id(),
        effect.resource_id()
    );
}

#[derive(Clone, Copy)]
enum SlotProviderOutcome {
    Hold,
    NotCreatedOnDrop,
    UnknownOnDrop,
    Failure,
}

#[derive(Default)]
struct TerminalObserver(Mutex<Vec<TerminalEvent>>);

struct TerminalEvent {
    resource_id: String,
    is_wait: bool,
    completed: usize,
    total: usize,
    duration: Option<std::time::Duration>,
}

impl ExecutionObserver for TerminalObserver {
    fn on_event(&self, event: &ExecutionEvent<'_>) {
        let (effect, progress, duration) = match event {
            ExecutionEvent::EffectSucceeded {
                effect,
                progress,
                duration,
                ..
            }
            | ExecutionEvent::EffectPartiallySucceeded {
                effect,
                progress,
                duration,
                ..
            }
            | ExecutionEvent::EffectFailed {
                effect,
                progress,
                duration,
                ..
            } => (effect, progress, Some(duration.get())),
            ExecutionEvent::EffectSkipped {
                effect, progress, ..
            }
            | ExecutionEvent::EffectInterrupted { effect, progress } => (effect, progress, None),
            _ => return,
        };
        self.0.lock().unwrap().push(TerminalEvent {
            resource_id: effect.resource_id().to_string(),
            is_wait: effect.is_wait(),
            completed: progress.completed(),
            total: progress.total(),
            duration,
        });
    }
}

#[tokio::test(start_paused = true)]
async fn create_duration_excludes_record_write_acknowledgement() {
    let provider = DelayedCountingProvider::new(std::time::Duration::from_secs(3));
    let plan = create_independent_create_plan(["timed"]);
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let (sink, mut receiver) = checkpoint_channel();
    let observer = TerminalObserver::default();
    let execution = execute_plan(
        &provider,
        input(&checked, &TEST_SCHEMAS, &configs, sink),
        &observer,
        uncancelled_shutdown(),
    );
    tokio::pin!(execution);
    let checkpoint = next_checkpoint(execution.as_mut(), &mut receiver).await;
    assert!(futures::poll!(execution.as_mut()).is_pending());
    tokio::time::advance(std::time::Duration::from_secs(100)).await;
    assert!(provider.started_names().is_empty());
    crate::test_utils::acknowledge_checkpoint(&checkpoint).unwrap();
    assert!(matches!(execution.await, ExecutionOutcome::Completed(_)));
    let events = observer.0.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].duration, Some(std::time::Duration::from_secs(3)));
}

#[tokio::test(start_paused = true)]
async fn apply_data_source_duration_includes_retry_and_excludes_second_instance_wait() {
    use std::time::Duration;

    for instance_wait in [Duration::ZERO, Duration::from_secs(100)] {
        let provider = MockProvider::new();
        let mut data_source = DataSource::with_provider("test", "Lookup", "roles", None);
        data_source.binding = Some(absolute_binding("roles"));
        provider.push_read(Err(ProviderError::api_error("try again")
            .with_retryability(crate::provider_text::Retryability::Transient)));
        provider.push_read(Ok(State::existing(data_source.id.clone(), HashMap::new())));
        provider.push_read_timing(Duration::from_secs(2), Duration::ZERO);
        provider.push_read_timing(Duration::from_secs(3), instance_wait);

        let mut plan = Plan::new();
        plan.add(Effect::Read {
            resource: resolved_data_source(data_source.clone()),
        });
        let checked = checked_fixture_plan(&plan);
        let configs = crate::test_utils::resolved_provider_configs(&[]);
        let mut execution_input = input(
            &checked,
            &TEST_SCHEMAS,
            &configs,
            ExecutionCheckpointSink::noop(),
        );
        execution_input.data_source_values = executable_deferred_data_source_values(&[data_source]);
        let observer = TerminalObserver::default();
        let began = tokio::time::Instant::now();
        let result = completed_result(
            execute_plan(
                &provider,
                execution_input,
                &observer,
                uncancelled_shutdown(),
            )
            .await,
        );

        assert_eq!(result.failure_count(), 0);
        assert_eq!(result.success_count, 1);
        assert_eq!(provider.captured_data_source_reads().len(), 2);
        // Both calls (2s + 3s) and the first retry backoff (1s) are measured.
        assert_eq!(began.elapsed(), Duration::from_secs(6) + instance_wait);
        let events = observer.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].duration, Some(Duration::from_secs(6)));
    }
}

#[tokio::test(start_paused = true)]
async fn wait_duration_includes_poll_intervals_and_instance_wait_until_condition_met() {
    use crate::wait::predicate::{AttrPath, WaitPredicate};
    use std::time::Duration;

    let provider = MockProvider::new();
    let target = make_resource("target", &[]);
    let consumer = make_resource("consumer", &["ready"]);
    let mut resources = resolved_fixture_resources_with_wait(
        vec![target.clone(), consumer.clone()],
        "ready",
        "target",
    );
    let mut plan = Plan::new();
    plan.add(Effect::Create(resources.remove(0)));
    plan.add(Effect::Wait {
        id: ResolvedResourceId::with_identity("__wait", "ready"),
        target_id: managed_wait_target(target.id.clone()),
        until: WaitPredicate::equals(
            AttrPath::single("ready"),
            serde_json::from_value::<crate::wait::WaitRhs>(serde_json::json!({"Bool": true}))
                .unwrap(),
        )
        .unwrap(),
        until_surface: "target.ready == true".into(),
        timeout: Duration::from_secs(300),
        interval: Duration::from_secs(5),
        explicit_dependencies: Default::default(),
    });
    plan.add(Effect::Create(resources.remove(0)));
    provider.push_create(Ok(ok_state(&target.id)));
    provider.push_create(Ok(ok_state(&consumer.id)));
    for ready in [false, true] {
        let mut state = ok_state(&target.id);
        state.attributes.insert(
            "ready".into(),
            Value::Concrete(ConcreteValue::Bool(ready)).to_snapshot(),
        );
        provider.push_read(Ok(state));
    }
    provider.push_read_timing(Duration::from_secs(2), Duration::ZERO);
    provider.push_read_timing(Duration::from_secs(3), Duration::from_secs(100));
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let observer = TerminalObserver::default();
    let result = completed_result(
        execute_plan(
            &provider,
            input(
                &checked,
                &TEST_SCHEMAS,
                &configs,
                ExecutionCheckpointSink::noop(),
            ),
            &observer,
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.failure_count(), 0);
    assert_eq!(result.success_count, 3);
    let reads = provider
        .calls()
        .iter()
        .filter(|(operation, _)| operation == "read")
        .count();
    assert_eq!(reads, 2);
    let events = observer.0.lock().unwrap();
    let wait = events.iter().find(|event| event.is_wait).unwrap();
    // Waiting spans both reads, the 5s poll interval, and the 100s instance queue.
    assert_eq!(wait.duration, Some(Duration::from_secs(110)));
}

#[tokio::test(start_paused = true)]
async fn terminal_counters_follow_completion_order_including_failure_and_skip() {
    use std::time::Duration;
    let provider = DelayedCountingProvider::new(Duration::from_secs(100))
        .with_delay("fast", Duration::from_secs(1))
        .with_delay("failed", Duration::from_secs(2))
        .with_failure("failed");
    let plan = create_plan_from_fixture_resources(vec![
        make_resource("slow", &[]),
        make_resource("fast", &[]),
        make_resource("failed", &[]),
        make_resource("skipped", &["failed"]),
    ]);
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let observer = TerminalObserver::default();
    let result = completed_result(
        execute_plan(
            &provider,
            input(
                &checked,
                &TEST_SCHEMAS,
                &configs,
                ExecutionCheckpointSink::noop(),
            ),
            &observer,
            uncancelled_shutdown(),
        )
        .await,
    );
    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (2, 1, 1)
    );
    let events = observer.0.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .map(|e| e.resource_id.as_str())
            .collect::<Vec<_>>(),
        ["test.fast", "test.failed", "test.skipped", "test.slow"]
    );
    assert_eq!(
        events
            .iter()
            .map(|e| (e.completed, e.total))
            .collect::<Vec<_>>(),
        [(1, 4), (2, 4), (3, 4), (4, 4)]
    );
}

#[tokio::test(start_paused = true)]
async fn interrupted_counters_follow_emission_order_after_out_of_order_completion() {
    use std::time::Duration;
    let provider = DelayedCountingProvider::new(Duration::from_secs(100))
        .with_delay("fast", Duration::from_secs(1));
    let plan = create_independent_create_plan(["slow", "fast", "other"]);
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let observer = TerminalObserver::default();
    let (trigger, shutdown) = shutdown_channel();
    let (outcome, ()) = tokio::join!(
        execute_plan(
            &provider,
            input(
                &checked,
                &TEST_SCHEMAS,
                &configs,
                ExecutionCheckpointSink::noop()
            ),
            &observer,
            shutdown
        ),
        async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            trigger.prioritize_cleanup();
        },
    );
    let ExecutionOutcome::Cancelled(writeback) = outcome else {
        panic!("expected cancellation")
    };
    assert_eq!(writeback.result().interrupted_count, 2);
    let events = observer.0.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .map(|e| e.resource_id.as_str())
            .collect::<Vec<_>>(),
        ["test.fast", "test.slow", "test.other"]
    );
    assert_eq!(
        events
            .iter()
            .map(|e| (e.completed, e.total))
            .collect::<Vec<_>>(),
        [(1, 3), (2, 3), (3, 3)]
    );
}

#[tokio::test(start_paused = true)]
async fn cancelled_skip_is_numbered_after_out_of_order_completions() {
    use std::time::Duration;
    let provider = DelayedCountingProvider::new(Duration::from_secs(100))
        .with_delay("fast", Duration::from_secs(1));
    let plan = create_plan_from_fixture_resources(vec![
        make_resource("slow", &[]),
        make_resource("fast", &[]),
        make_resource("skipped", &["slow"]),
    ]);
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let observer = TerminalObserver::default();
    let (trigger, shutdown) = shutdown_channel();
    let (outcome, ()) = tokio::join!(
        execute_plan(
            &provider,
            input(
                &checked,
                &TEST_SCHEMAS,
                &configs,
                ExecutionCheckpointSink::noop()
            ),
            &observer,
            shutdown
        ),
        async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            trigger.request_graceful_shutdown();
        },
    );
    let ExecutionOutcome::Cancelled(writeback) = outcome else {
        panic!("expected cancellation")
    };
    assert_eq!(writeback.result().success_count, 2);
    assert_eq!(writeback.result().skip_count, 1);
    let events = observer.0.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .map(|e| e.resource_id.as_str())
            .collect::<Vec<_>>(),
        ["test.fast", "test.slow", "test.skipped"]
    );
    assert_eq!(
        events
            .iter()
            .map(|e| (e.completed, e.total))
            .collect::<Vec<_>>(),
        [(1, 3), (2, 3), (3, 3)]
    );
}

#[test]
fn resume_authority_requires_a_complete_decoded_in_flight_row() {
    use crate::provider::{ResumableCreate, StateRowInFlightCreate};
    use crate::state_document::{CurrentInstance, StateRowId};
    let id = ResourceId::with_provider_identity("mock", "test", "resumable", None);
    let pending = persisted_unissued_create_for_executor(&id);
    let row = serde_json::json!({
        "provider": "mock", "resource_type": "test", "identity": "resumable",
        "current": serde_json::to_value(CurrentInstance::CreateInFlight { pending }).unwrap()
    });
    let bare = serde_json::from_value::<StateRowInFlightCreate>(row.clone())
        .unwrap()
        .into_inner();
    assert!(
        ResumableCreate::from_loaded(&bare).is_none(),
        "a bare continuation cannot be scheduled"
    );
    let token = StateRowId::for_test(ResolvedResourceId::new(id.clone()));
    assert!(
        token.id().as_inner() == bare.id() && ResumableCreate::from_loaded(&bare).is_none(),
        "a row token alone cannot relabel a bare pending value as a loaded continuation"
    );
    let document = serde_json::json!({
        "version": crate::state_document::CURRENT_STATE_VERSION,
        "exports_version": crate::state_document::CURRENT_EXPORTS_VERSION,
        "serial": 1, "lineage": "resume-fixture", "carina_version": "test",
        "resources": [row]
    });
    let loaded =
        crate::state_document::decode_state_document(&serde_json::to_vec(&document).unwrap())
            .unwrap();
    let token = loaded.loaded_rows().get(&id).unwrap();
    let current = loaded.resources()[0].current();
    let CurrentInstance::CreateInFlight { pending } = current else {
        panic!("fixture must load an in-flight create");
    };
    assert!(ResumableCreate::from_loaded(pending).is_some());
    assert_eq!(token.id().as_inner(), pending.id());
    assert_eq!(
        serde_json::to_value(current).unwrap(),
        document["resources"][0]["current"]
    );
}

struct SlotObservingProvider {
    slot: Arc<super::super::checkpoint::CreateSlot>,
    outcome: SlotProviderOutcome,
}

impl Provider for SlotObservingProvider {
    fn name(&self) -> &str {
        "slot-observer"
    }
    fn read(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        Box::pin(async { panic!("slot fixture does not read") })
    }
    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { panic!("slot fixture has no data sources") })
    }
    fn create(
        &self,
        _id: &ResourceId,
        _request: CreateRequest,
        attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        assert!(
            self.slot.is_dispatched(),
            "dispatch must update the slot before entering the provider"
        );
        Box::pin(async move {
            match self.outcome {
                SlotProviderOutcome::Failure => {
                    Err(attempt
                        .not_created(ProviderError::api_error("slot fixture rejected create")))
                }
                SlotProviderOutcome::Hold => {
                    let result = std::future::pending().await;
                    drop(attempt);
                    result
                }
                SlotProviderOutcome::NotCreatedOnDrop | SlotProviderOutcome::UnknownOnDrop => {
                    let call = attempt.start_guest_call();
                    if matches!(self.outcome, SlotProviderOutcome::UnknownOnDrop) {
                        call.egress_recorder().begin_request().dispatched();
                    }
                    let result = std::future::pending().await;
                    drop(call);
                    result
                }
            }
        })
    }
    fn resume_create(
        &self,
        _request: crate::provider::ResumeCreateRequest,
    ) -> BoxFuture<'_, Result<crate::provider::ResumeOutcome, crate::provider::ResumeFailure>> {
        Box::pin(async { panic!("slot fixture does not resume creates") })
    }
    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        Box::pin(async { panic!("slot fixture does not update") })
    }
    fn delete(
        &self,
        _attempt: crate::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { panic!("slot fixture does not delete") })
    }
}

async fn abandon_slot_fixture(outcome: SlotProviderOutcome, keep_record: bool) {
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let pending = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("slot", &[]),
        ))
        .expect("fixture create entry must be vacant");
    let slot = Arc::clone(pending.slot());
    let original = slot.record().clone();
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    let recorded = pending.wait().await.unwrap();
    let provider = SlotObservingProvider {
        slot: Arc::clone(&slot),
        outcome,
    };
    let boundary = crate::provider::ProviderBoundary::fixture(&provider);
    let mut create = Box::pin(recorded.dispatch(&boundary));
    assert!(futures::poll!(create.as_mut()).is_pending());
    assert!(slot.is_dispatched());
    accumulator.insert_unpublished(original.id().clone(), Applied::CreateEnded);
    assert!(
        matches!(accumulator.applied_states().get(original.id()), Some(Applied::CreateOutcomeUnknown(record)) if record == &original)
    );
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    drop(create);
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    assert_eq!(
        accumulator.applied_states().contains_key(original.id()),
        keep_record
    );
    let result = accumulator.finish(&ExecutionCheckpointSink::noop());
    if keep_record {
        assert_eq!(unknown(&result, original.id()), &original);
    } else {
        assert!(!result.applied_states.contains_key(original.id()));
    }
}

#[tokio::test(start_paused = true)]
async fn dispatch_marks_slot_before_provider_entry_and_abandonment_keeps_unanswered_create() {
    abandon_slot_fixture(SlotProviderOutcome::Hold, true).await;
}

#[tokio::test(start_paused = true)]
async fn not_created_cancellation_settles_slot_and_removes_record() {
    abandon_slot_fixture(SlotProviderOutcome::NotCreatedOnDrop, false).await;
}

#[tokio::test(start_paused = true)]
async fn outcome_unknown_cancellation_keeps_original_slot_record() {
    abandon_slot_fixture(SlotProviderOutcome::UnknownOnDrop, true).await;
}

#[tokio::test(start_paused = true)]
async fn duplicate_create_record_preserves_the_original_slot_and_waiter() {
    let (sink, mut receiver) = checkpoint_channel();
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let resource = make_resource("duplicate", &[]);
    let first = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(&resource))
        .expect("first create owns the vacant entry");
    let slot = Arc::clone(first.slot());
    let original = slot.record().clone();
    accumulator.publish_if_dirty(&sink);
    let checkpoint = receiver.recv().await.unwrap();
    let error = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(&resource))
        .err()
        .expect("a second create for the same ID must be rejected");
    assert!(error.to_string().contains(&resource.id.to_string()));
    let Some(super::super::checkpoint::AccumulatedApplied::Create(entry)) =
        accumulator.applied_states.get(&resource.id)
    else {
        panic!("duplicate registration must preserve the original entry");
    };
    assert!(Arc::ptr_eq(&entry.slot, &slot));
    assert!(
        matches!(accumulator.applied_states().get(&resource.id), Some(Applied::CreateOutcomeUnknown(record)) if record == &original)
    );
    accumulator.publish_if_dirty(&sink);
    assert!(
        receiver.try_recv().is_err(),
        "a rejected registration must not dirty the result"
    );
    crate::test_utils::acknowledge_checkpoint(&checkpoint).unwrap();
    let recorded = first
        .wait()
        .await
        .expect("the original waiter must still be acknowledged");
    assert_eq!(recorded.target(), &resource.id);
    drop(recorded);
    assert!(accumulator.finish(&sink).applied_states.is_empty());
}

#[test]
fn create_record_cannot_replace_an_existing_applied_outcome() {
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let resource = make_resource("imported", &[]);
    let existing =
        State::existing(resource.id.clone(), HashMap::new()).with_identifier("imported-id");
    accumulator.insert_unpublished(resource.id.clone(), Applied::Imported(existing));
    let result =
        accumulator.record_create(crate::test_utils::prepared_write::create_permit(&resource));
    assert!(
        result.is_err(),
        "an occupied entry must never be silently overwritten"
    );
    let result = accumulator.finish(&ExecutionCheckpointSink::noop());
    assert!(
        matches!(result.applied_states.get(&resource.id), Some(Applied::Imported(state)) if state.identifier.as_deref() == Some("imported-id"))
    );
}

#[test]
fn publishing_after_handle_drop_removes_only_its_own_create_record() {
    let (sink, mut receiver) = checkpoint_channel();
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let first = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("first", &[]),
        ))
        .expect("fixture create entry must be vacant");
    let first_id = first.slot().record().id().clone();
    let second = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("second", &[]),
        ))
        .expect("fixture create entry must be vacant");
    let second_id = second.slot().record().id().clone();
    accumulator.publish_if_dirty(&sink);
    let initial = receiver
        .try_recv()
        .expect("both create records were published");
    assert!(initial.applied_states.contains_key(&first_id));
    assert!(initial.applied_states.contains_key(&second_id));
    drop(first);
    accumulator.publish_if_dirty(&sink);
    let withdrawn = receiver
        .try_recv()
        .expect("withdrawal must dirty and publish the checkpoint");
    assert!(!withdrawn.applied_states.contains_key(&first_id));
    assert!(withdrawn.applied_states.contains_key(&second_id));
    assert!(!accumulator.applied_states().contains_key(&first_id));
    assert!(accumulator.applied_states().contains_key(&second_id));
    drop(second);
    let result = accumulator.finish(&sink);
    assert!(result.applied_states.is_empty());
    assert!(
        receiver
            .try_recv()
            .expect("finish must publish the final withdrawal")
            .applied_states
            .is_empty()
    );
}

#[test]
fn dropping_record_waiter_withdraws_record_without_sending() {
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let pending = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("withdrawn", &[]),
        ))
        .expect("fixture create entry must be vacant");
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    drop(pending);
    let result = accumulator.finish(&ExecutionCheckpointSink::noop());
    assert!(result.applied_states.is_empty());
}

#[tokio::test(start_paused = true)]
async fn finish_reconciles_a_recorded_create_dropped_before_dispatch() {
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let pending = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("recorded-withdrawal", &[]),
        ))
        .expect("fixture create entry must be vacant");
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    let recorded = pending.wait().await.unwrap();
    drop(recorded);
    let result = accumulator.finish(&ExecutionCheckpointSink::noop());
    assert!(result.applied_states.is_empty());
}

#[test]
fn unrelated_applied_outcome_cannot_remove_an_unsettled_create_record() {
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let pending = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("unsettled", &[]),
        ))
        .expect("fixture create entry must be vacant");
    let original = pending.slot().record().clone();
    accumulator.insert_unpublished(original.id().clone(), Applied::CreateEnded);
    let states = accumulator.applied_states();
    assert!(
        matches!(states.get(original.id()), Some(Applied::CreateOutcomeUnknown(record)) if record == &original)
    );
    drop(pending);
    let result = accumulator.finish(&ExecutionCheckpointSink::noop());
    assert!(result.applied_states.is_empty());
}

#[tokio::test(start_paused = true)]
async fn dropping_an_unpolled_dispatch_future_withdraws_the_unsent_record() {
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let pending = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("unpolled", &[]),
        ))
        .expect("fixture create entry is vacant");
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    let recorded = pending.wait().await.unwrap();
    let provider = MockProvider::new();
    let boundary = crate::provider::ProviderBoundary::fixture(&provider);
    let dispatch = recorded.dispatch(&boundary);
    drop(dispatch);
    assert!(provider.calls().is_empty());
    assert!(
        accumulator
            .finish(&ExecutionCheckpointSink::noop())
            .applied_states
            .is_empty()
    );
}

#[tokio::test(start_paused = true)]
async fn provider_failure_settles_slot_before_basic_result_processing() {
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let pending = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("failure", &[]),
        ))
        .expect("fixture create entry must be vacant");
    let slot = Arc::clone(pending.slot());
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    let provider = SlotObservingProvider {
        slot: Arc::clone(&slot),
        outcome: SlotProviderOutcome::Failure,
    };
    let boundary = crate::provider::ProviderBoundary::fixture(&provider);
    assert!(
        pending
            .wait()
            .await
            .unwrap()
            .dispatch(&boundary)
            .await
            .is_err()
    );
    assert!(slot.is_settled());
    accumulator.publish_if_dirty(&ExecutionCheckpointSink::noop());
    assert!(accumulator.applied_states().is_empty());
}

fn input<'a>(
    plan: &'a crate::input_rules::InputCheckedPlan,
    schemas: &'a SchemaRegistry,
    configs: &'a ResolvedProviderConfigs,
    checkpoint_sink: ExecutionCheckpointSink,
) -> ExecutionInput<'a> {
    ExecutionInput {
        observation_state: std::sync::Arc::new(crate::value::ObservationState::empty_for_test()),
        plan,
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: configs,
        factories: &[],
        schemas,
        parallelism: NonZeroUsize::new(4).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink,
    }
}

fn checkpoint_channel() -> (
    ExecutionCheckpointSink,
    mpsc::UnboundedReceiver<Arc<ExecutionCheckpoint>>,
) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let sink = ExecutionCheckpointSink::new(move |checkpoint: Arc<ExecutionCheckpoint>| {
        assert!(
            sender.send(checkpoint).is_ok(),
            "checkpoint receiver closed"
        );
    });
    (sink, receiver)
}

async fn next_checkpoint(
    execution: Pin<&mut impl Future<Output = ExecutionOutcome>>,
    receiver: &mut mpsc::UnboundedReceiver<Arc<ExecutionCheckpoint>>,
) -> Arc<ExecutionCheckpoint> {
    tokio::select! {
        biased;
        checkpoint = receiver.recv() => checkpoint.expect("executor checkpoint"),
        _ = execution => panic!("executor ended before the required create-record checkpoint"),
    }
}

fn completed_writeback(outcome: ExecutionOutcome) -> ExecutionWriteback {
    match outcome {
        ExecutionOutcome::Completed(writeback) => writeback,
        ExecutionOutcome::Cancelled(_) => panic!("execution unexpectedly cancelled"),
    }
}

fn unknown<'a>(result: &'a ExecutionResult, id: &ResourceId) -> &'a UnknownCreateOutcome {
    match result.applied_states.get(id) {
        Some(Applied::CreateOutcomeUnknown(record)) => record,
        entry => panic!("{id} must retain its outstanding create record, got {entry:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn create_record_write_failure_fails_all_waiters_without_dispatch() {
    let provider = MockProvider::new();
    // No provider responses are installed: an accidental dispatch is a fixture failure.
    let plan = create_independent_create_plan(["one", "two", "three"]);
    let ids: Vec<_> = plan
        .effects()
        .iter()
        .map(|effect| effect.resource_id().clone())
        .collect();
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let (sink, mut receiver) = checkpoint_channel();
    let observer = MockObserver::new();
    let execution = execute_plan(
        &provider,
        input(&checked, &TEST_SCHEMAS, &configs, sink),
        &observer,
        ShutdownToken::running(),
    );
    tokio::pin!(execution);

    let mut retained = Vec::new();
    let failed = loop {
        let checkpoint = next_checkpoint(execution.as_mut(), &mut receiver).await;
        if ids.iter().all(|id| {
            matches!(
                checkpoint.result().applied_states.get(id),
                Some(Applied::CreateOutcomeUnknown(_))
            )
        }) {
            break checkpoint;
        }
        retained.push(checkpoint);
    };
    assert!(
        provider.calls().is_empty(),
        "none of the waiting creates may be sent"
    );
    let document = crate::test_utils::CreateRecordTestDocument::from_checkpoint(&failed);
    let expected_document = &document;
    let error = failed
        .commit(&document, None, |document| {
            assert!(std::ptr::eq(document, expected_document));
            std::future::ready(Err::<StateWritten, _>(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "record checkpoint is unwritable",
            )))
        })
        .await
        .expect_err("a failed write must not produce a written-document witness");
    assert_eq!(error.to_string(), "create record write failed");

    let outcome = tokio::time::timeout(Duration::from_secs(5), execution.as_mut())
        .await
        .expect("one failed write must release every create waiting on it");
    let final_checkpoint: ExecutionCheckpoint = completed_writeback(outcome).finish();
    let result = final_checkpoint.result();
    assert_eq!(
        (result.success_count, result.failure_count()),
        (0, ids.len())
    );
    assert!(provider.calls().is_empty());
    assert!(
        result.applied_states.is_empty(),
        "failed writes must remove unsent records"
    );
    let events = observer.events();
    for id in &ids {
        assert!(
            !events.contains(&format!("started:{id}")),
            "a failed record write must not start its unsent create: {events:?}"
        );
        let failure_prefix = format!("failed:{id}:");
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with(&failure_prefix))
                .count(),
            1,
            "each unsent create must report its write failure once: {events:?}"
        );
    }
    for failure in result.failures() {
        // RecordedFailure uses this same rendering for CLI create progress.
        let rendered = failure.to_string();
        assert_eq!(
            rendered.matches("create record write failed").count(),
            1,
            "{rendered}"
        );
        assert_eq!(
            rendered.matches("record checkpoint is unwritable").count(),
            1,
            "{rendered}"
        );
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(failure.kind());
        let mut found_original = false;
        while let Some(error) = cause {
            if let Some(original) = error.downcast_ref::<std::io::Error>() {
                assert_eq!(original.kind(), std::io::ErrorKind::PermissionDenied);
                assert_eq!(original.to_string(), "record checkpoint is unwritable");
                found_original = true;
            }
            cause = error.source();
        }
        assert!(
            found_original,
            "the write error must survive as a typed source: {failure:?}"
        );
    }
    drop(retained);
    let mut last = failed;
    while let Ok(checkpoint) = receiver.try_recv() {
        last = checkpoint;
    }
    assert!(
        last.result().applied_states.is_empty(),
        "the removal must be checkpointed"
    );
}

#[tokio::test(start_paused = true)]
async fn create_record_waiter_is_woken_after_covered_mutations_are_confirmed() {
    struct CheckSavedOnWake(MutationLog);
    impl futures::task::ArcWake for CheckSavedOnWake {
        fn wake_by_ref(waker: &Arc<Self>) {
            assert!(
                waker.0.unsaved().is_empty(),
                "the earlier change must be confirmed before the create waiter wakes"
            );
        }
    }

    let log = MutationLog::default();
    log.append(MutationOperation::Update, make_resource("earlier", &[]).id)
        .answered();
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    accumulator.settle(&log);
    let waiting = accumulator
        .record_create(crate::test_utils::prepared_write::create_permit(
            &make_resource("waiting", &[]),
        ))
        .unwrap();
    let (sink, mut receiver) = checkpoint_channel();
    accumulator.publish_if_dirty(&sink);
    let checkpoint = receiver.recv().await.unwrap();
    let document = crate::test_utils::CreateRecordTestDocument::from_checkpoint(&checkpoint);
    let waker = futures::task::waker(Arc::new(CheckSavedOnWake(log.clone())));
    let waiting = waiting.wait();
    tokio::pin!(waiting);
    assert!(
        waiting
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending()
    );
    assert_eq!(log.unsaved().len(), 1);
    checkpoint
        .commit(&document, checkpoint.mutation_mark(), |_| {
            std::future::ready(Ok::<_, std::io::Error>(StateWritten))
        })
        .await
        .unwrap();
    assert!(waiting.await.is_ok());
    assert!(log.unsaved().is_empty());
}

#[tokio::test(start_paused = true)]
async fn create_record_commit_acknowledges_only_after_immutable_document_write() {
    let (sink, mut receiver) = checkpoint_channel();
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let permit = crate::test_utils::prepared_write::create_permit(&make_resource("waiting", &[]));
    let id = permit.target().clone();
    let waiting = accumulator
        .record_create(permit)
        .expect("fixture create entry must be vacant");
    accumulator.publish_if_dirty(&sink);
    let checkpoint = receiver.recv().await.unwrap();
    let document = crate::test_utils::CreateRecordTestDocument::from_checkpoint(&checkpoint);
    let expected_document = &document;
    let write_started = std::cell::Cell::new(false);
    let release_write = Semaphore::new(0);
    let commit = checkpoint.commit(&document, None, |document| {
        assert!(std::ptr::eq(document, expected_document));
        write_started.set(true);
        async {
            release_write.acquire().await.unwrap().forget();
            Ok::<_, std::io::Error>(StateWritten)
        }
    });
    let waiting = waiting.wait();
    tokio::pin!(commit, waiting);
    assert!(futures::poll!(commit.as_mut()).is_pending());
    assert!(write_started.get());
    assert!(
        futures::poll!(waiting.as_mut()).is_pending(),
        "a pending write cannot mint the dispatch proof"
    );

    release_write.add_permits(1);
    commit
        .await
        .expect("the same immutable document was written");
    let recorded = waiting
        .await
        .expect("the completed write acknowledges the record");
    assert_eq!(recorded.target(), &id);
}

async fn interrupt_record_wait(cleanup_priority: bool) -> (ResourceId, Vec<String>) {
    let provider = MockProvider::new();
    let plan = create_independent_create_plan(["waiting"]);
    let id = plan.effects()[0].resource_id().clone();
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let (sink, mut receiver) = checkpoint_channel();
    let observer = MockObserver::new();
    let (trigger, shutdown) = shutdown_channel();
    let execution = execute_plan(
        &provider,
        input(&checked, &TEST_SCHEMAS, &configs, sink),
        &observer,
        shutdown,
    );
    tokio::pin!(execution);
    let pending = next_checkpoint(execution.as_mut(), &mut receiver).await;
    unknown(pending.result(), &id);
    assert!(provider.calls().is_empty());
    if cleanup_priority {
        trigger.prioritize_cleanup();
    } else {
        trigger.request_graceful_shutdown();
    }
    let outcome = execution.as_mut().await;
    let ExecutionOutcome::Cancelled(writeback) = outcome else {
        panic!("interrupt while awaiting durability must cancel execution")
    };
    let final_checkpoint: ExecutionCheckpoint = writeback.finish();
    let result = final_checkpoint.result();
    assert_eq!(result.success_count, 0);
    assert!(
        !result.applied_states.contains_key(&id),
        "an unsent create leaves no row"
    );
    // A write may settle after cancellation. Its late acknowledgement cannot send.
    crate::test_utils::acknowledge_checkpoint(pending.as_ref())
        .expect("simulated state write contains its record rows");
    assert!(provider.calls().is_empty());
    let mut last = pending;
    while let Ok(checkpoint) = receiver.try_recv() {
        last = checkpoint;
    }
    assert!(
        !last.result().applied_states.contains_key(&id),
        "the final snapshot must remove the record"
    );
    (id, observer.events())
}

#[tokio::test(start_paused = true)]
async fn interrupted_create_record_wait_emits_one_skip_without_starting() {
    let (id, events) = interrupt_record_wait(false).await;
    assert!(
        !events.contains(&format!("started:{id}")),
        "a create interrupted before its record write must not emit EffectStarted: {events:?}"
    );
    let skip_prefix = format!("skipped:{id}:");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with(&skip_prefix))
            .count(),
        1,
        "the unsent create must emit exactly one EffectSkipped: {events:?}"
    );
    assert!(
        events.contains(&format!("skipped:{id}:cancelled")),
        "{events:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn graceful_interrupt_during_create_record_write_removes_unsent_record() {
    let _ = interrupt_record_wait(false).await;
}

#[tokio::test(start_paused = true)]
async fn cleanup_interrupt_during_create_record_write_removes_unsent_record() {
    let _ = interrupt_record_wait(true).await;
}

struct ForImportProvider {
    release_creates: Semaphore,
    calls: Mutex<Vec<(String, ResourceId)>>,
}

impl Provider for ForImportProvider {
    fn name(&self) -> &str {
        "create-record-for-import"
    }

    fn read(
        &self,
        id: &ResourceId,
        identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        self.calls.lock().unwrap().push(("read".into(), id.clone()));
        let state = AppliedState::new(id.clone(), identifier.as_str(), HashMap::new()).unwrap();
        Box::pin(async move { Ok(ReadOutcome::found(state)) })
    }

    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { panic!("fixture has no data sources") })
    }

    fn create(
        &self,
        id: &ResourceId,
        _request: CreateRequest,
        _attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        self.calls
            .lock()
            .unwrap()
            .push(("create".into(), id.clone()));
        let id = id.clone();
        Box::pin(async move {
            let state = if id.identity_str() == Some("cert") {
                cert_state_for_deferred_replace_deadlock(&id)
            } else {
                self.release_creates.acquire().await.unwrap().forget();
                ok_state(&id)
            };
            Ok(crate::provider::CreateOutcome::fixture_success(
                applied_state_for_test(state),
            ))
        })
    }

    fn resume_create(
        &self,
        _request: crate::provider::ResumeCreateRequest,
    ) -> BoxFuture<'_, Result<crate::provider::ResumeOutcome, crate::provider::ResumeFailure>> {
        Box::pin(async { panic!("fixture does not resume creates") })
    }

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        Box::pin(async { panic!("fixture does not update") })
    }

    fn delete(
        &self,
        _attempt: crate::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { panic!("fixture does not delete") })
    }
}

#[tokio::test(start_paused = true)]
async fn every_concurrent_and_for_import_checkpoint_contains_outstanding_create_records() {
    let provider = ForImportProvider {
        release_creates: Semaphore::new(0),
        calls: Mutex::new(Vec::new()),
    };
    let managed_resource = |binding: &'static str| -> Resource {
        Resource::with_provider("mock", "test", binding, None).with_root_binding(binding)
    };
    let held = managed_resource("held");
    let other = managed_resource("other");
    let cert = managed_resource("cert");
    let held_id = held.id.clone();
    let other_id = other.id.clone();
    let imported_id =
        ResolvedResourceId::with_provider_identity("mock", "test", "validation_records[0]", None);
    // Deferred imports require managed row addresses, including a provider.
    // An empty provider leaves the import outside the loop and creates a child.
    let template = validation_deferred_for_expression();
    let mut body = template.template_resource().as_resource().clone();
    body.id.provider = "mock".to_owned();
    let template = crate::parser::DeferredForExpression::new(
        template.file().map(str::to_owned),
        template.line(),
        template.header.clone(),
        template.target().clone(),
        template.iterable.clone(),
        template.binding.clone(),
        body,
    );
    let mut plan = create_plan_from_fixture_resources(vec![held, other, cert.clone()]);
    plan.add(Effect::DeferredCreate(
        crate::test_support::compiled_loop_with_producers(Box::new(template), vec![cert]),
    ));
    plan.add(Effect::Import {
        id: imported_id.clone(),
        identifier: Value::Concrete(ConcreteValue::String("existing-id".into())),
    });
    let mut schemas = TEST_SCHEMAS.clone();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional("value", PatternAttributeType::string()).build(),
            )
            .validate()
            .unwrap(),
    );
    let checked = crate::input_rules::FinalizedPlan::new(plan)
        .check_inputs(&schemas, &HashMap::new())
        .expect("managed for-import fixture must admit its creates");
    assert!(
        matches!(
            checked.deferred_child_ops().collect::<Vec<_>>().as_slice(),
            [crate::effect::DeferredChildOp::Import { id, .. }] if id == &imported_id
        ),
        "the runtime loop must own the import before execution"
    );
    assert!(
        !checked
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Import { .. })),
        "the import must execute inside the loop, not after the executor"
    );
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let (sink, mut receiver) = checkpoint_channel();
    let observer = MockObserver::new();
    let execution = execute_plan(
        &provider,
        input(&checked, &schemas, &configs, sink),
        &observer,
        ShutdownToken::running(),
    );
    tokio::pin!(execution);
    let mut outstanding = HashMap::<ResourceId, UnknownCreateOutcome>::new();
    let mut snapshots_with_records = 0;
    loop {
        let checkpoint = next_checkpoint(execution.as_mut(), &mut receiver).await;
        let result = checkpoint.result();
        for id in [&held_id, &other_id] {
            if let Some(previous) = outstanding.get(id) {
                assert_eq!(
                    unknown(result, id),
                    previous,
                    "a later publisher lost or changed {id}'s record"
                );
            } else if let Some(Applied::CreateOutcomeUnknown(record)) =
                result.applied_states.get(id)
            {
                outstanding.insert(id.clone(), record.clone());
            }
        }
        if !outstanding.is_empty() {
            snapshots_with_records += 1;
        }
        crate::test_utils::acknowledge_checkpoint(checkpoint.as_ref())
            .expect("simulated state write contains its record rows");
        if matches!(
            result.applied_states.get(imported_id.as_inner()),
            Some(Applied::Imported(_))
        ) {
            assert_eq!(
                outstanding.len(),
                2,
                "both independent creates must still be unanswered"
            );
            assert!(
                result
                    .runtime_synthesized_resources
                    .iter()
                    .any(|resource| resource.id == *imported_id)
            );
            break;
        }
    }
    assert!(
        snapshots_with_records >= 2,
        "the invariant must span later publications"
    );
    let calls = provider.calls.lock().unwrap().clone();
    assert!(calls.contains(&("read".into(), imported_id.as_inner().clone())));
    assert!(
        !calls.contains(&("create".into(), imported_id.as_inner().clone())),
        "the for child is imported"
    );

    provider.release_creates.add_permits(2);
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                biased;
                checkpoint = receiver.recv() => {
                    let checkpoint = checkpoint.expect("checkpoint while executor is alive");
                    #[allow(clippy::iter_over_hash_type)] // Commutative: each outstanding record must survive unchanged.
                    for (id, previous) in &outstanding {
                        match checkpoint.result().applied_states.get(id) {
                            Some(Applied::CreateOutcomeUnknown(record)) => assert_eq!(record, previous),
                            Some(Applied::Complete { .. }) => {},
                            entry => panic!("outstanding record disappeared before completion: {id}: {entry:?}"),
                        }
                    }
                    crate::test_utils::acknowledge_checkpoint(checkpoint.as_ref()).expect("simulated state write contains its record rows");
                }
                outcome = execution.as_mut() => break outcome,
            }
        }
    }).await.expect("released creates must finish");
    let final_checkpoint: ExecutionCheckpoint = completed_writeback(outcome).finish();
    let result = final_checkpoint.result();
    assert_eq!((result.success_count, result.failure_count()), (4, 0));
    assert!(matches!(
        result.applied_states.get(imported_id.as_inner()),
        Some(Applied::Imported(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn runtime_delete_first_record_keeps_child_definition_replacement_and_all_deletes() {
    let (template, bindings, _, child) =
        anonymous_deferred_collision_fixture_with_attribute(r#"identity_input = "authored-new""#);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.Child")
            .with_conflicting_replacement()
            .with_unique_name_attribute("identity_input")
            .attribute(
                PatternAttributeSchema::optional("identity_input", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .validate()
            .unwrap(),
    );
    let id = child.id.clone();
    let generation = crate::resource::DeposedKey::new_unique();
    let old = State::existing(
        id.clone(),
        HashMap::from([(
            "identity_input".into(),
            crate::resource::SnapshotValue::Concrete(crate::resource::ConcreteValue::String(
                "stable".into(),
            )),
        )]),
    )
    .with_identifier("old-child");
    let mut plan = Plan::new();
    for (generation, identifier) in [
        (EffectGeneration::Current, "old-child"),
        (
            EffectGeneration::Deposed(generation.clone()),
            "deposed-child",
        ),
    ] {
        plan.add(Effect::Delete {
            id: ResolvedResourceId::new(id.clone()),
            identifier: fixture_applied_identifier(identifier),
            generation,
            directives: Directives::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
    }
    plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
        Box::new(template),
    )));
    let imported = resolved(make_resource("external", &[]));
    plan.add(Effect::Import {
        id: imported.resolved_id(),
        identifier: Value::Concrete(ConcreteValue::String("external-id".into())),
    });
    let failed_import = resolved(make_resource("failed-import", &[]));
    plan.add(Effect::Import {
        id: failed_import.resolved_id(),
        identifier: Value::Concrete(ConcreteValue::String("missing-id".into())),
    });
    let checked = plan
        .clone()
        .admit(&schemas)
        .unwrap()
        .check_inputs(&schemas, &HashMap::new())
        .unwrap();
    let provider = MockProvider::new();
    provider.push_delete(Ok(()));
    provider.push_delete(Ok(()));
    provider.push_classified_create(ClassifiedCreateFixture::OutcomeUnknown);
    provider.push_read(Ok(ok_state(&imported.id)));
    provider.push_read(Err(ProviderError::not_found("import failed")));
    // Finish imports after the replacement's pre-send record has been published.
    provider.push_read_timing(Duration::from_secs(1), Duration::ZERO);
    provider.push_read_timing(Duration::from_secs(1), Duration::ZERO);
    let expected_deletes = HashSet::from([
        DeletedInstanceKey::current(id.clone(), "old-child"),
        DeletedInstanceKey::new(
            id.clone(),
            EffectGeneration::Deposed(generation),
            "deposed-child",
        ),
    ]);
    let (sink, mut receiver) = checkpoint_channel();
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let mut execution_input = input(&checked, &schemas, &configs, sink);
    execution_input.bindings = bindings;
    execution_input
        .managed_current
        .insert(id.clone(), Current::from_snapshot(old));
    let observer = MockObserver::new();
    let execution = execute_plan(
        &provider,
        execution_input,
        &observer,
        ShutdownToken::running(),
    );
    tokio::pin!(execution);
    let mut record_seen = None;
    let mut import_snapshots = 0;
    let mut count_import_outcomes = |result: &ExecutionResult| {
        let import_outcomes = usize::from(result.applied_states.contains_key(&imported.id))
            + usize::from(result.failures().iter().any(|failure| {
                failure
                    .endpoint()
                    .is_some_and(|endpoint| endpoint.resource_id() == &failed_import.id)
            }));
        if import_outcomes > import_snapshots {
            assert!(
                matches!(
                    result.applied_states.get(&id),
                    Some(Applied::CreateOutcomeUnknown(_))
                ),
                "imports must retain the outstanding create record"
            );
            assert_eq!(
                import_outcomes,
                import_snapshots + 1,
                "each import outcome must publish its cumulative result"
            );
            import_snapshots = import_outcomes;
        }
    };
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                biased;
                checkpoint = receiver.recv() => {
                    let checkpoint = checkpoint.unwrap();
                    let result = checkpoint.result();
                    if let Some(Applied::CreateOutcomeUnknown(record)) = result.applied_states.get(&id) {
                        if let Some(previous) = &record_seen {
                            assert_eq!(record, previous, "the provider's unknown reply must preserve the pre-send record");
                        } else {
                            assert!(!provider.calls().iter().any(|(operation, _)| operation == "create"));
                            record_seen = Some(record.clone());
                        }
                        assert!(result.runtime_synthesized_resources.iter().any(|resource| resource.id == id), "S2 must accompany the record");
                        let replacement = result.replacement_writeback.iter().find(|replacement| replacement.target().as_inner() == &id).expect("S3 must accompany the record");
                        assert!(replacement.old_instances().iter().any(|old| old.identifier.as_str() == "old-child"));
                        assert_eq!(result.successfully_deleted, expected_deletes, "S4 includes current and deposed deletes");
                    } else {
                        assert!(record_seen.is_none(), "an unknown reply must not drop its record");
                    }
                    count_import_outcomes(result);
                    crate::test_utils::acknowledge_checkpoint(checkpoint.as_ref()).expect("simulated state write contains its record rows");
                }
                outcome = execution.as_mut() => break outcome,
            }
        }
    }).await.expect("runtime replacement must finish after write acknowledgements");
    let writeback = completed_writeback(outcome);
    let record = record_seen.expect("the prepared runtime child must publish a pre-send record");
    assert_eq!(unknown(writeback.result(), &id), &record);

    let final_checkpoint: ExecutionCheckpoint = writeback.finish();
    let result = final_checkpoint.result();
    while let Ok(checkpoint) = receiver.try_recv() {
        let saved = checkpoint.result();
        assert_eq!(unknown(saved, &id), &record);
        assert!(
            saved
                .runtime_synthesized_resources
                .iter()
                .any(|resource| resource.id == id)
        );
        assert!(
            saved
                .replacement_writeback
                .iter()
                .any(|replacement| replacement.target().as_inner() == &id)
        );
        assert_eq!(saved.successfully_deleted, expected_deletes);
        count_import_outcomes(saved);
        crate::test_utils::acknowledge_checkpoint(checkpoint.as_ref())
            .expect("simulated state write contains its record rows");
    }
    assert_eq!(
        import_snapshots, 2,
        "both import outcomes must publish the same cumulative result"
    );
    assert_eq!(unknown(result, &id), &record);
    assert_eq!(result.failure_count(), 2);
}

#[derive(Clone, Copy)]
enum WrittenRecord {
    Missing,
    DifferentStartedAt,
    Applied,
}

async fn reject_mismatched_written_record(written: WrittenRecord) {
    let provider = MockProvider::new();
    let plan = create_independent_create_plan(["waiting"]);
    let id = plan.effects()[0].resource_id().clone();
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let (sink, mut receiver) = checkpoint_channel();
    let observer = MockObserver::new();
    let execution = execute_plan(
        &provider,
        input(&checked, &TEST_SCHEMAS, &configs, sink),
        &observer,
        ShutdownToken::running(),
    );
    tokio::pin!(execution);
    let checkpoint = next_checkpoint(execution.as_mut(), &mut receiver).await;
    let record = unknown(checkpoint.result(), &id);
    assert!(provider.calls().is_empty());
    let rows = match written {
        WrittenRecord::Missing => Vec::new(),
        WrittenRecord::DifferentStartedAt => {
            let unknown = serde_json::from_value::<crate::provider::StateRowUnknownCreateOutcome>(
                serde_json::json!({
                    "provider": &id.provider,
                    "resource_type": &id.resource_type,
                    "identity": id.identity(),
                    "directives": { "provider_instance": &id.provider_instance },
                    "prefixes": record.prefixes(),
                    "current": {
                        "kind": "create_outcome_unknown",
                        "started_at": "2000-01-01T00:00:00Z",
                        "issued_names": record.issued_names(),
                    },
                }),
            )
            .unwrap()
            .into_inner();
            vec![(
                id.clone(),
                crate::state_document::CurrentInstance::CreateOutcomeUnknown { unknown },
            )]
        }
        WrittenRecord::Applied => vec![(
            id.clone(),
            crate::state_document::CurrentInstance::Applied {
                identifier: AppliedIdentifier::new("already-created").unwrap(),
                attributes: crate::provider::PersistedAttributes::default(),
                write_only_attributes: Vec::new(),
                nested_write_only: Default::default(),
                partial_read: None,
            },
        )],
    };
    let document = crate::test_utils::CreateRecordTestDocument::new(rows);
    let error = checkpoint
        .commit(&document, None, |_| {
            std::future::ready(Ok::<_, std::io::Error>(StateWritten))
        })
        .await
        .expect_err("written state is missing this record identity");
    assert!(error.to_string().contains("record"));
    let outcome = execution.as_mut().await;
    let final_checkpoint = completed_writeback(outcome).finish();
    assert_eq!(
        (
            final_checkpoint.success_count,
            final_checkpoint.failure_count()
        ),
        (0, 1)
    );
    assert!(provider.calls().is_empty());
    assert!(!final_checkpoint.applied_states.contains_key(&id));
}

#[tokio::test(start_paused = true)]
async fn missing_built_create_record_rejects_acknowledgement_and_prevents_dispatch() {
    reject_mismatched_written_record(WrittenRecord::Missing).await;
}

#[tokio::test(start_paused = true)]
async fn different_started_at_rejects_acknowledgement_and_prevents_dispatch() {
    reject_mismatched_written_record(WrittenRecord::DifferentStartedAt).await;
}

#[tokio::test(start_paused = true)]
async fn applied_row_cannot_acknowledge_a_create_record() {
    reject_mismatched_written_record(WrittenRecord::Applied).await;
}

#[tokio::test(start_paused = true)]
async fn superseded_checkpoint_waiters_are_acknowledged_by_the_newer_write() {
    let (sink, mut receiver) = checkpoint_channel();
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let first = crate::test_utils::prepared_write::create_permit(&make_resource("one", &[]));
    let first_id = first.target().clone();
    let first_wait = accumulator
        .record_create(first)
        .expect("fixture create entry must be vacant");
    accumulator.publish_if_dirty(&sink);
    let older = receiver.recv().await.unwrap();
    let second = crate::test_utils::prepared_write::create_permit(&make_resource("two", &[]));
    let second_id = second.target().clone();
    let second_wait = accumulator
        .record_create(second)
        .expect("fixture create entry must be vacant");
    accumulator.publish_if_dirty(&sink);
    let newer = receiver.recv().await.unwrap();
    drop(older);
    unknown(newer.result(), &first_id);
    unknown(newer.result(), &second_id);
    crate::test_utils::acknowledge_checkpoint(&newer).unwrap();
    assert_eq!(first_wait.wait().await.unwrap().target(), &first_id);
    assert_eq!(second_wait.wait().await.unwrap().target(), &second_id);
}

#[tokio::test(start_paused = true)]
async fn dropping_unwritten_checkpoints_rejects_every_record_waiter() {
    let (sink, mut receiver) = checkpoint_channel();
    let (mut accumulator, _) = ExecutionAccumulator::<ModuleSource>::new(ExecutionResult::empty());
    let one = crate::test_utils::prepared_write::create_permit(&make_resource("one", &[]));
    let two = crate::test_utils::prepared_write::create_permit(&make_resource("two", &[]));
    let first = accumulator
        .record_create(one)
        .expect("fixture create entry must be vacant");
    let second = accumulator
        .record_create(two)
        .expect("fixture create entry must be vacant");
    accumulator.publish_if_dirty(&sink);
    drop(receiver.recv().await.unwrap());
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        (first.wait().await, second.wait().await)
    })
    .await
    .expect("dropping the last checkpoint must reject its waits");
    assert!(outcome.0.is_err());
    assert!(outcome.1.is_err());
}
