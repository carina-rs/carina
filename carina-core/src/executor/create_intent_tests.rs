use super::*;

static INTENT_PROVIDER_CONFIGS: std::sync::LazyLock<crate::parser::ResolvedProviderConfigs> =
    std::sync::LazyLock::new(|| crate::test_utils::resolved_provider_configs(&[]));

fn intent_fixture_input<'a>(
    plan: &'a crate::input_rules::InputCheckedPlan,
    sink: ExecutionCheckpointSink,
) -> ExecutionInput<'a> {
    ExecutionInput {
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan,
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &INTENT_PROVIDER_CONFIGS,
        factories: &[],
        schemas: &COEXISTING_TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(4).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: sink,
    }
}

fn intent_checkpoint_channel() -> (
    CheckpointAcknowledger,
    ExecutionCheckpointSink,
    tokio::sync::mpsc::UnboundedReceiver<Arc<ExecutionResult>>,
) {
    let (acknowledger, durability) = CheckpointAcknowledger::channel();
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let sink = ExecutionCheckpointSink::with_durability(
        move |snapshot| {
            let _ = sender.send(snapshot);
        },
        durability,
    );
    (acknowledger, sink, receiver)
}

#[tokio::test]
async fn create_intent_cancellation_at_effect_started_never_dispatches() {
    for cleanup_priority in [false, true] {
        let provider = DelayedCountingProvider::new(Duration::ZERO);
        let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
        let observer = if cleanup_priority {
            CancelsWhenStarted::with_cleanup_priority("first")
        } else {
            CancelsWhenStarted::new("first")
        };
        let outcome = execute_plan(
            &provider,
            intent_fixture_input(&plan, ExecutionCheckpointSink::noop()),
            &observer,
            observer.token(),
        )
        .await;
        let ExecutionOutcome::Cancelled(result) = outcome else {
            panic!("cancellation before send must cancel apply");
        };
        assert!(provider.started_names().is_empty());
        assert!(matches!(
            result.applied_states.values().next(),
            Some(Applied::CreateEnded)
        ));
        assert!(
            observer
                .events()
                .iter()
                .any(|event| event.starts_with("started:"))
        );
    }
}

#[tokio::test]
async fn create_intent_unrelated_publish_before_insertion_does_not_release_barrier() {
    let resource = make_resource("first", &[]);
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let managed = HashMap::new();
    let scheduled = plan.schedule(&managed);
    let Some(crate::replacement::ScheduledBasicEffect::Create { create, .. }) =
        super::super::scheduler::release_basic_for_test(&scheduled, 0, &HashSet::new())
    else {
        panic!("fixture create is ready");
    };
    let (acknowledger, sink, mut checkpoints) = intent_checkpoint_channel();
    let (barrier, pending) = sink.create_intent(permit.into_write());

    // Even an earlier executor generation cannot acquire an unpublished intent.
    sink.publish_for_test(&ExecutionResult::empty());
    let unrelated = checkpoints.try_recv().unwrap();
    assert!(unrelated.applied_states.is_empty());
    assert!(unrelated.checkpoint_generation() > CheckpointGeneration::default());

    let shutdown = ShutdownToken::running();
    let wait = barrier.authorize(create).wait(&shutdown);
    tokio::pin!(wait);
    acknowledger.durable(unrelated.checkpoint_generation());
    assert!(
        futures::FutureExt::now_or_never(wait.as_mut()).is_none(),
        "a durable snapshot without the intent released its unpublished barrier"
    );

    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    accumulated.insert_create_intent(pending);
    accumulated.publish_if_dirty(&sink);
    let covering = checkpoints.try_recv().unwrap();
    assert!(matches!(
        covering.applied_states.get(&resource.id),
        Some(Applied::CreateOutcomeUnknown(_))
    ));

    assert!(
        futures::FutureExt::now_or_never(wait.as_mut()).is_none(),
        "a durable snapshot without the intent released its barrier"
    );

    acknowledger.durable(covering.checkpoint_generation());
    wait.await
        .expect("the intent's own durable snapshot releases it");
}

#[tokio::test]
async fn create_intent_unrelated_publish_after_insertion_does_not_release_barrier() {
    let resource = make_resource("first", &[]);
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let scheduled = plan.schedule(&HashMap::new());
    let Some(crate::replacement::ScheduledBasicEffect::Create { create, .. }) =
        super::super::scheduler::release_basic_for_test(&scheduled, 0, &HashSet::new())
    else {
        panic!("fixture create is ready");
    };
    let written = Arc::new(std::sync::Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, ()>(()))
        });
    let unrelated_publisher = sink.result_publisher();
    let (barrier, pending) = sink.create_intent(permit.into_write());
    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    accumulated.insert_create_intent(pending);
    accumulated.publish_if_dirty(&sink);
    // State-only publications can coalesce the queue, but cannot advance
    // the executor's generation or its durability watermark.
    unrelated_publisher.publish(&ExecutionResult::empty());
    saver.next().await.unwrap().persist().await.unwrap();
    assert!(written.lock().unwrap()[0].applied_states.is_empty());
    let shutdown = ShutdownToken::running();
    let wait = barrier.authorize(create).wait(&shutdown);
    tokio::pin!(wait);
    assert!(
        futures::FutureExt::now_or_never(wait.as_mut()).is_none(),
        "a durable snapshot without the intent released its barrier after insertion"
    );
    accumulated.mark_dirty();
    accumulated.publish_if_dirty(&sink);
    saver.next().await.unwrap().persist().await.unwrap();
    assert!(matches!(
        written.lock().unwrap()[1].applied_states.get(&resource.id),
        Some(Applied::CreateOutcomeUnknown(_))
    ));
    wait.await.expect("covering snapshot releases the barrier");
}

#[tokio::test]
async fn create_intent_other_saver_cannot_acknowledge_its_barrier() {
    let resource = make_resource("first", &[]);
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let scheduled = plan.schedule(&HashMap::new());
    let Some(crate::replacement::ScheduledBasicEffect::Create { create, .. }) =
        super::super::scheduler::release_basic_for_test(&scheduled, 0, &HashSet::new())
    else {
        panic!("fixture create is ready");
    };
    let (sink, mut saver) = ExecutionCheckpointSink::channel(|_: Arc<ExecutionResult>| {
        futures::future::ready(Ok::<_, ()>(()))
    });
    let (other, mut other_saver) = ExecutionCheckpointSink::channel(|_: Arc<ExecutionResult>| {
        futures::future::ready(Ok::<_, ()>(()))
    });
    let (barrier, pending) = sink.create_intent(permit.into_write());
    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    accumulated.insert_create_intent(pending);
    accumulated.publish_if_dirty(&sink);
    other.publish_for_test(&ExecutionResult::empty());
    other_saver.next().await.unwrap().persist().await.unwrap();
    let shutdown = ShutdownToken::running();
    let wait = barrier.authorize(create).wait(&shutdown);
    tokio::pin!(wait);
    assert!(futures::FutureExt::now_or_never(wait.as_mut()).is_none());
    saver.next().await.unwrap().persist().await.unwrap();
    wait.await
        .expect("only the paired saver releases the barrier");
}

#[tokio::test]
async fn create_intent_cleanup_at_started_completion_cancels_apply() {
    let provider = DelayedCountingProvider::new(Duration::ZERO);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let observer = CancelsWhenStarted::with_cleanup_priority("first");
    let outcome = execute_plan(
        &provider,
        intent_fixture_input(&plan, ExecutionCheckpointSink::noop()),
        &observer,
        observer.token(),
    )
    .await;
    assert!(provider.started_names().is_empty());
    assert!(
        matches!(outcome, ExecutionOutcome::Cancelled(_)),
        "harvesting the last barrier completion during cleanup must cancel apply"
    );
}

async fn abandon_create_after_barrier(
    poll_dispatch: bool,
) -> (
    Vec<crate::provider::CancelledCreateReport>,
    Vec<String>,
    ResourceId,
) {
    let provider = DelayedCountingProvider::new(Duration::from_secs(60));
    let boundary = crate::provider::ProviderBoundary::fixture(&provider);
    let resource = make_resource("first", &[]);
    let id = resource.id.clone();
    let effect = Effect::Create(crate::resource::ResolvedResource::new(
        resource.clone().into_value_snapshot(),
    ));
    let durable =
        super::durable_create_for_test(crate::test_utils::prepared_write::create_permit(&resource));
    let observer = MockObserver::new();
    let mut in_flight = super::super::wait::WaitAwareInFlight::new();
    in_flight.push_non_wait(0, |mut start| async {
        start.track_create_intent(id.clone());
        let mut started = start.emit_started(
            &observer,
            &effect,
            ProgressInfo {
                completed: 1,
                total: 1,
            },
        );
        let (create, cancellation) = dispatch_create(&boundary, durable);
        started.track_create_cancellation(cancellation);
        tokio::pin!(create);
        if poll_dispatch {
            assert!(futures::FutureExt::now_or_never(create.as_mut()).is_none());
        }
        let _held_until_cleanup = (create, started);
        futures::future::pending::<(usize, ())>().await
    });
    assert!(
        futures::FutureExt::now_or_never(
            in_flight
                .check_terminal(0)
                .cancel_if_terminal()
                .next_completed()
        )
        .is_none()
    );
    let abandonment = in_flight.abandon(&observer);
    (abandonment.create_reports, provider.started_names(), id)
}

#[tokio::test]
async fn create_intent_cleanup_after_barrier_before_dispatch_poll_reports_not_created() {
    let (reports, started, id) = abandon_create_after_barrier(false).await;
    assert!(started.is_empty());
    assert!(
        matches!(
            reports.as_slice(),
            [crate::provider::CancelledCreateReport::NotCreated(unsent)] if unsent == &id
        ),
        "dropping an unpolled provider call must clear the durable intent: {reports:?}",
    );
}

#[tokio::test]
async fn create_intent_cleanup_after_provider_entry_without_report_keeps_intent_unknown() {
    let (reports, started, _) = abandon_create_after_barrier(true).await;
    assert_eq!(started, ["first"]);
    assert!(
        reports.is_empty(),
        "a silent entered provider cannot prove no create was sent"
    );
}

#[tokio::test]
async fn create_intent_waits_for_a_covering_successful_checkpoint() {
    let provider = DelayedCountingProvider::new(Duration::ZERO);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let (acknowledger, sink, mut checkpoints) = intent_checkpoint_channel();
    let observer = MockObserver::new();
    let execution = execute_plan(
        &provider,
        intent_fixture_input(&plan, sink),
        &observer,
        uncancelled_shutdown(),
    );
    tokio::pin!(execution);
    let snapshot = tokio::select! {
        snapshot = checkpoints.recv() => snapshot.unwrap(),
        _ = &mut execution => panic!("create completed without acknowledgement"),
    };
    assert_eq!(snapshot.applied_states.len(), 1);
    assert!(matches!(
        snapshot.applied_states.values().next(),
        Some(Applied::CreateOutcomeUnknown(_))
    ));
    acknowledger.durable(CheckpointGeneration::default());
    tokio::select! {
        biased;
        _ = &mut execution => panic!("an older durable generation released the create"),
        _ = tokio::task::yield_now() => {}
    }
    assert!(provider.started_names().is_empty());
    acknowledger.durable(snapshot.checkpoint_generation());
    let result = completed_result(execution.await);
    assert_eq!(result.success_count, 1);
    assert_eq!(provider.started_names(), ["first"]);
}

#[tokio::test]
async fn create_intent_first_write_failure_fails_all_waiters_despite_later_success() {
    let provider = DelayedCountingProvider::new(Duration::ZERO);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first", "second"]));
    let (acknowledger, sink, mut checkpoints) = intent_checkpoint_channel();
    let observer = MockObserver::new();
    let execution = execute_plan(
        &provider,
        intent_fixture_input(&plan, sink),
        &observer,
        uncancelled_shutdown(),
    );
    tokio::pin!(execution);
    let snapshot = loop {
        let snapshot = tokio::select! {
            snapshot = checkpoints.recv() => snapshot.unwrap(),
            _ = &mut execution => panic!("creates completed without acknowledgement"),
        };
        if snapshot.applied_states.len() == 2 {
            break snapshot;
        }
    };
    acknowledger.failed(snapshot.checkpoint_generation());
    acknowledger.durable(snapshot.checkpoint_generation());
    let result = completed_result(execution.await);
    assert!(provider.started_names().is_empty());
    assert_eq!(result.failure_count(), 2);
    assert!(
        result
            .applied_states
            .values()
            .all(|applied| matches!(applied, Applied::CreateEnded))
    );
    for failure in result.failures() {
        assert!(failure.kind().to_string().contains("was not sent"));
    }
}

#[tokio::test]
async fn create_intent_saver_stopping_fails_waiters_without_dispatch() {
    let provider = DelayedCountingProvider::new(Duration::ZERO);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let (acknowledger, sink, mut checkpoints) = intent_checkpoint_channel();
    let observer = MockObserver::new();
    let execution = execute_plan(
        &provider,
        intent_fixture_input(&plan, sink),
        &observer,
        uncancelled_shutdown(),
    );
    tokio::pin!(execution);
    tokio::select! {
        snapshot = checkpoints.recv() => { snapshot.unwrap(); },
        _ = &mut execution => panic!("create completed before saver stopped"),
    }
    drop(acknowledger);
    let result = completed_result(execution.await);
    assert!(provider.started_names().is_empty());
    assert_eq!(result.failure_count(), 1);
    assert!(matches!(
        result.applied_states.values().next(),
        Some(Applied::CreateEnded)
    ));
}

#[tokio::test]
async fn create_intent_shutdown_while_waiting_clears_intent_without_dispatch() {
    let provider = DelayedCountingProvider::new(Duration::ZERO);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let (_acknowledger, sink, mut checkpoints) = intent_checkpoint_channel();
    let (trigger, shutdown) = shutdown_channel();
    let observer = MockObserver::new();
    let execution = execute_plan(
        &provider,
        intent_fixture_input(&plan, sink),
        &observer,
        shutdown,
    );
    tokio::pin!(execution);
    tokio::select! {
        snapshot = checkpoints.recv() => { snapshot.unwrap(); },
        _ = &mut execution => panic!("create completed without acknowledgement"),
    }
    trigger.request_graceful_shutdown();
    let ExecutionOutcome::Cancelled(result) = execution.await else {
        panic!("shutdown must cancel apply");
    };
    assert!(provider.started_names().is_empty());
    assert!(matches!(
        result.applied_states.values().next(),
        Some(Applied::CreateEnded)
    ));
}

#[tokio::test]
async fn create_intent_cleanup_before_first_poll_clears_queued_intent() {
    let provider = DelayedCountingProvider::new(Duration::ZERO);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let (trigger, shutdown) = shutdown_channel();
    let sink = ExecutionCheckpointSink::new(move |snapshot| {
        if !snapshot.applied_states.is_empty() {
            trigger.prioritize_cleanup();
        }
    });
    let observer = MockObserver::new();
    let ExecutionOutcome::Cancelled(result) = execute_plan(
        &provider,
        intent_fixture_input(&plan, sink),
        &observer,
        shutdown,
    )
    .await
    else {
        panic!("cleanup must cancel apply");
    };
    assert!(provider.started_names().is_empty());
    assert!(matches!(
        result.applied_states.values().next(),
        Some(Applied::CreateEnded)
    ));
}

#[tokio::test]
async fn create_intent_unknown_outcome_keeps_the_recorded_timestamp_and_names() {
    let provider = MockProvider::new();
    provider.push_classified_create(ClassifiedCreateFixture::OutcomeUnknown);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let (acknowledger, sink, mut checkpoints) = intent_checkpoint_channel();
    let observer = MockObserver::new();
    let execution = execute_plan(
        &provider,
        intent_fixture_input(&plan, sink),
        &observer,
        uncancelled_shutdown(),
    );
    tokio::pin!(execution);
    let snapshot = tokio::select! {
        snapshot = checkpoints.recv() => snapshot.unwrap(),
        _ = &mut execution => panic!("create completed before intent was durable"),
    };
    let Some(Applied::CreateOutcomeUnknown(intent)) = snapshot.applied_states.values().next()
    else {
        panic!("expected intent");
    };
    acknowledger.durable(snapshot.checkpoint_generation());
    let result = completed_result(execution.await);
    let Some(Applied::CreateOutcomeUnknown(unknown)) = result.applied_states.values().next() else {
        panic!("expected unknown outcome");
    };
    assert_eq!(unknown.started_at(), intent.started_at());
    assert_eq!(unknown.issued_names(), intent.issued_names());
}
