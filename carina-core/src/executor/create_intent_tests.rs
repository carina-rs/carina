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

struct IntentCheckpoint {
    snapshot: Arc<ExecutionResult>,
    written: HashSet<super::super::create_intent::CreateIntentId>,
}

impl std::ops::Deref for IntentCheckpoint {
    type Target = ExecutionResult;
    fn deref(&self) -> &Self::Target {
        &self.snapshot
    }
}

fn intent_checkpoint_channel() -> (
    CheckpointAcknowledger<crate::resource::ModuleSource>,
    ExecutionCheckpointSink,
    tokio::sync::mpsc::UnboundedReceiver<IntentCheckpoint>,
) {
    let (acknowledger, intents) = CheckpointAcknowledger::channel();
    let writer_intents = intents.clone();
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let sink = ExecutionCheckpointSink::with_intents(
        move |snapshot| {
            let (snapshot, written) = writer_intents.prepare(&snapshot);
            let _ = sender.send(IntentCheckpoint { snapshot, written });
        },
        intents,
    );
    (acknowledger, sink, receiver)
}

async fn assert_checkpoint_drops_removed_managed_current(import: bool) {
    let from = make_resource("from", &[]).id;
    let to = make_resource("to", &[]).id;
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let mut result = ExecutionResult::empty();
    result.managed_current.insert(
        from.clone(),
        Current::from_snapshot(
            State::existing(from.clone(), HashMap::new()).with_identifier("existing"),
        ),
    );
    sink.publish_for_test(&result);
    saver.next().await.unwrap().persist().await.unwrap();
    assert!(
        written.lock().unwrap()[0]
            .managed_current
            .contains_key(&from)
    );

    // A deferred Move removes its source address when it takes over the child.
    result.managed_current.remove(&from);
    result.managed_current.insert(
        to.clone(),
        Current::from_snapshot(
            State::existing(to.clone(), HashMap::new()).with_identifier("existing"),
        ),
    );
    sink.publish_for_test(&result);
    if import {
        sink.result_publisher().publish(&ExecutionResult::empty());
    }
    saver.next().await.unwrap().persist().await.unwrap();
    let written = written.lock().unwrap();
    assert!(
        !written[1].managed_current.contains_key(&from),
        "the prepared checkpoint resurrected a managed_current entry removed by the executor"
    );
    assert!(written[1].managed_current.contains_key(&to));
}

#[tokio::test]
async fn create_intent_executor_checkpoint_drops_removed_managed_current() {
    assert_checkpoint_drops_removed_managed_current(false).await;
}

#[tokio::test]
async fn create_intent_import_checkpoint_drops_removed_managed_current() {
    assert_checkpoint_drops_removed_managed_current(true).await;
}

#[tokio::test]
async fn create_intent_runtime_replacement_writeback_travels_with_intent() {
    let mut resource = make_resource("children.child", &[]);
    resource.directives.create_before_destroy = true;
    let old = DeferredReplaceDelete {
        id: ResolvedResourceId::new(resource.id.clone()),
        identifier: fixture_applied_identifier("old-child"),
        generation: EffectGeneration::Current,
        directives: Directives::default(),
        binding: resource.binding.clone(),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
        previous_attributes: Default::default(),
    };
    let mut plan = Plan::new();
    plan.add_delete(old.clone());
    let plan = plan.admit(&COEXISTING_TEST_SCHEMAS).unwrap();
    // Runtime admission pairs a newly materialized child with an ordinary
    // Delete that was already present in the plan.
    let combined = plan
        .admitted_effects()
        .with_materialized(
            vec![Effect::Create(resolved(resource.clone()))],
            vec![crate::replacement::ReplacementRequest::new(
                resolved(resource.clone()),
                NonEmptyDeletes::try_new(vec![old.clone()]).unwrap(),
            )],
            &COEXISTING_TEST_SCHEMAS,
        )
        .unwrap();
    let scheduled = plan
        .schedule(&HashMap::new())
        .with_materialized(combined.clone());
    let Some(crate::replacement::ScheduledBasicEffect::Create { create, .. }) =
        super::super::scheduler::release_basic_for_test(&scheduled, 1, &HashSet::new())
    else {
        panic!("the runtime child must be ready before its old instance is deleted");
    };
    let permit = crate::test_utils::prepared_write::create_permit(&resource);

    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let release_first = Arc::new(tokio::sync::Semaphore::new(0));
    let release = Arc::clone(&release_first);
    let mut write_count = 0;
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            write_count += 1;
            let first = write_count == 1;
            let release = Arc::clone(&release);
            let writes = Arc::clone(&writes);
            async move {
                if first {
                    release.acquire().await.unwrap().forget();
                }
                writes.lock().unwrap().push(snapshot);
                Ok::<_, std::io::Error>(())
            }
        });
    let mut result = ExecutionResult::empty();
    result.managed_current.insert(
        resource.id.clone(),
        Current::from_snapshot(
            State::existing(resource.id.clone(), HashMap::new()).with_identifier("old-child"),
        ),
    );
    let (mut accumulated, _) = ExecutionAccumulator::new(result);
    accumulated.mark_dirty();
    accumulated.publish_if_dirty(&sink);

    let barrier = {
        // Hold the saver's preceding write in flight while S_k is queued.
        let in_flight = saver.next().await.unwrap().persist();
        tokio::pin!(in_flight);
        assert!(futures::FutureExt::now_or_never(in_flight.as_mut()).is_none());
        accumulated.mark_dirty();
        accumulated.publish_if_dirty(&sink);

        // Match parallel.rs: admission records publishable metadata, then
        // materialization adds the child without publishing this accumulator yet.
        assert!(!accumulated.dirty);
        accumulated.record_replacement_metadata(&combined);
        assert!(accumulated.dirty);
        accumulated.mutate(|fields| {
            fields
                .runtime_synthesized_resources
                .push(resolved(resource.clone()));
        });
        let (barrier, pending) = sink.create_intent(permit.into_write());
        accumulated.insert_create_intent(pending);
        // Do not publish this newer accumulator before S_k is written.
        release_first.add_permits(1);
        in_flight.await.unwrap();
        barrier.authorize(create)
    };

    let shutdown = ShutdownToken::running();
    let wait = barrier.wait(&shutdown);
    tokio::pin!(wait);
    assert!(
        futures::FutureExt::now_or_never(wait.as_mut()).is_none(),
        "the preceding write did not contain this intent and must not release it"
    );
    saver.next().await.unwrap().persist().await.unwrap();
    let _durable = tokio::time::timeout(Duration::from_secs(3), wait)
        .await
        .expect("the acknowledged S_k write must release the child")
        .expect("the intent write succeeded");

    let written = written.lock().unwrap();
    assert_eq!(written.len(), 2);
    assert!(written[0].runtime_synthesized_resources.is_empty());
    assert!(written[0].replacement_writeback.is_empty());
    let acknowledged = &written[1];
    assert!(matches!(
        acknowledged.applied_states.get(&resource.id),
        Some(Applied::CreateOutcomeUnknown(_))
    ));
    assert_eq!(acknowledged.runtime_synthesized_resources.len(), 1);
    assert_eq!(
        acknowledged.runtime_synthesized_resources[0].id,
        resource.id
    );
    assert!(
        !acknowledged
            .successfully_deleted
            .contains(&old.instance_key())
    );
    assert_eq!(
        acknowledged.replacement_writeback.len(),
        1,
        "the acknowledged checkpoint released the child without its runtime ReplacementWriteback"
    );
    let replacement = &acknowledged.replacement_writeback[0];
    assert_eq!(replacement.target().as_inner(), &resource.id);
    assert_eq!(
        replacement.old_instances()[0].instance_key(),
        old.instance_key()
    );
}

fn runtime_intent_replacements(
    resources: &[Resource],
    old_identifier: &str,
) -> crate::replacement::AdmittedReplacementEffects<ModuleSource> {
    let mut plan = Plan::new();
    let mut replacements = Vec::new();
    for resource in resources {
        let old = DeferredReplaceDelete {
            id: ResolvedResourceId::new(resource.id.clone()),
            identifier: fixture_applied_identifier(old_identifier),
            generation: EffectGeneration::Current,
            directives: Directives::default(),
            binding: resource.binding.clone(),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
            previous_attributes: Default::default(),
        };
        plan.add_delete(old.clone());
        replacements.push(crate::replacement::ReplacementRequest::new(
            resolved(resource.clone()),
            NonEmptyDeletes::try_new(vec![old]).unwrap(),
        ));
    }
    plan.admit(&COEXISTING_TEST_SCHEMAS)
        .unwrap()
        .admitted_effects()
        .with_materialized(
            resources
                .iter()
                .map(|resource| Effect::Create(resolved(resource.clone())))
                .collect(),
            replacements,
            &COEXISTING_TEST_SCHEMAS,
        )
        .unwrap()
}

async fn assert_import_observes_replacement_metadata_only_change(finish: bool) {
    let mut resource = make_resource("child", &[]);
    resource.directives.create_before_destroy = true;
    let admitted = runtime_intent_replacements(std::slice::from_ref(&resource), "old-child");
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    accumulated.mark_dirty();
    accumulated.publish_if_dirty(&sink);
    saver.next().await.unwrap().persist().await.unwrap();

    // Admission is the only change since the preceding executor publication.
    accumulated.record_replacement_metadata(&admitted);
    if finish {
        let result = accumulated.finish(&sink);
        assert_eq!(result.replacement_writeback.len(), 1);
    } else {
        accumulated.publish_if_dirty(&sink);
    }
    // Coalesce away any queued executor snapshot with an import result.
    sink.result_publisher().publish(&ExecutionResult::empty());
    saver.next().await.unwrap().persist().await.unwrap();
    let written = written.lock().unwrap();
    assert_eq!(
        written[1].replacement_writeback.len(),
        1,
        "an import checkpoint lost the executor's replacement-metadata-only change"
    );
    assert_eq!(
        written[1].replacement_writeback[0].target().as_inner(),
        &resource.id
    );
}

#[tokio::test]
async fn create_intent_import_checkpoint_observes_replacement_metadata_only_change() {
    assert_import_observes_replacement_metadata_only_change(false).await;
}

#[tokio::test]
async fn create_intent_finish_publishes_replacement_metadata_only_change() {
    assert_import_observes_replacement_metadata_only_change(true).await;
}

async fn assert_finished_intent_preserves_snapshot_outcome(import: bool) {
    let resource = make_resource("child", &[]);
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    let (_barrier, pending) = sink.create_intent(permit.into_write());
    accumulated.insert_create_intent(pending);
    accumulated.insert_unpublished(resource.id.clone(), Applied::CreateEnded);
    // Model a later executor result for the same address after its create ends.
    let newer = State::existing(resource.id.clone(), HashMap::new()).with_identifier("newer");
    accumulated.insert_unpublished(resource.id.clone(), Applied::WaitSnapshot(newer));
    let snapshot = accumulated.finish(&sink);
    if import {
        sink.result_publisher().publish(&snapshot);
    }
    saver.next().await.unwrap().persist().await.unwrap();
    assert!(
        matches!(
            written.lock().unwrap()[0].applied_states.get(&resource.id),
            Some(Applied::WaitSnapshot(state)) if state.identifier.as_deref() == Some("newer")
        ),
        "a finished intent's recorded outcome overwrote the snapshot's later result"
    );
}

#[tokio::test]
async fn create_intent_finished_outcome_preserves_executor_snapshot_result() {
    assert_finished_intent_preserves_snapshot_outcome(false).await;
}

#[tokio::test]
async fn create_intent_finished_outcome_preserves_import_snapshot_result() {
    assert_finished_intent_preserves_snapshot_outcome(true).await;
}

#[tokio::test]
async fn create_intent_finished_outcome_replaces_its_stale_unknown_row() {
    let resource = make_resource("child", &[]);
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    let (_barrier, pending) = sink.create_intent(permit.into_write());
    accumulated.insert_create_intent(pending);
    accumulated.publish_if_dirty(&sink);
    let selected = saver.next().await.unwrap();
    accumulated.insert_unpublished(resource.id.clone(), Applied::CreateEnded);
    selected.persist().await.unwrap();
    assert!(matches!(
        written.lock().unwrap()[0].applied_states.get(&resource.id),
        Some(Applied::CreateEnded)
    ));
}

#[tokio::test]
async fn create_intent_finished_outcome_preserves_another_unknown_row_at_same_address() {
    let mut resource = make_resource("child", &[]);
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    let (_barrier, pending) = sink.create_intent(permit.into_write());
    accumulated.insert_create_intent(pending);
    accumulated.insert_unpublished(resource.id.clone(), Applied::CreateEnded);

    // A different issued name distinguishes this unknown row even when two
    // attempts have the same timestamp (which has only second precision).
    resource.prefixes.insert("name".into(), "other-".into());
    resource.set_attr(
        "name",
        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(
            crate::resource::PendingPrefixName::new("other-".into()),
        ))),
    );
    let other = crate::test_utils::prepared_write::create_permit(&resource);
    let unknown =
        crate::provider::UnknownCreateOutcome::from_prepared_create(other.prepared_write());
    let mut snapshot = ExecutionResult::empty();
    snapshot.applied_states.insert(
        resource.id.clone(),
        Applied::CreateOutcomeUnknown(unknown.clone()),
    );
    sink.publish_for_test(&snapshot);
    saver.next().await.unwrap().persist().await.unwrap();
    assert!(
        matches!(
            written.lock().unwrap()[0].applied_states.get(&resource.id),
            Some(Applied::CreateOutcomeUnknown(actual)) if actual == &unknown
        ),
        "a finished intent's outcome replaced another unknown create at the same address"
    );
}

#[tokio::test]
async fn create_intent_prerequisites_select_only_its_target_and_replace_stale_writeback() {
    let mut resource = make_resource("child", &[]);
    resource.directives.create_before_destroy = true;
    let mut unrelated = make_resource("unrelated", &[]);
    unrelated.directives.create_before_destroy = true;
    let old = runtime_intent_replacements(std::slice::from_ref(&resource), "stale-child");
    let current = runtime_intent_replacements(&[resource.clone(), unrelated.clone()], "old-child");
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    accumulated.record_replacement_metadata(&old);
    accumulated.mark_dirty();
    accumulated.publish_if_dirty(&sink);
    let selected = saver.next().await.unwrap();
    accumulated.record_replacement_metadata(&current);
    accumulated.mutate(|fields| {
        fields.runtime_synthesized_resources =
            vec![resolved(resource.clone()), resolved(unrelated)];
    });
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let (_barrier, pending) = sink.create_intent(permit.into_write());
    accumulated.insert_create_intent(pending);
    selected.persist().await.unwrap();
    {
        let written = written.lock().unwrap();
        let snapshot = &written[0];
        assert_eq!(snapshot.runtime_synthesized_resources.len(), 1);
        assert_eq!(snapshot.runtime_synthesized_resources[0].id, resource.id);
        assert_eq!(snapshot.replacement_writeback.len(), 1);
        let replacement = &snapshot.replacement_writeback[0];
        assert_eq!(replacement.target().as_inner(), &resource.id);
        assert_eq!(
            replacement.old_instances()[0].identifier.as_str(),
            "old-child"
        );
    }

    // Ending the intent drops its unpublished prerequisites; the latest
    // executor context still contains only the original stale association.
    accumulated.insert_unpublished(resource.id.clone(), Applied::CreateEnded);
    sink.result_publisher().publish(&ExecutionResult::empty());
    saver.next().await.unwrap().persist().await.unwrap();
    let written = written.lock().unwrap();
    assert!(written[1].runtime_synthesized_resources.is_empty());
    assert_eq!(written[1].replacement_writeback.len(), 1);
    assert_eq!(
        written[1].replacement_writeback[0].old_instances()[0]
            .identifier
            .as_str(),
        "stale-child"
    );
}

async fn assert_pending_child_survives_older_checkpoint(import: bool) {
    let resource = make_resource("child", &[]);
    let unrelated = make_resource("unrelated", &[]);
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    sink.publish_for_test(&ExecutionResult::empty());
    if import {
        sink.result_publisher().publish(&ExecutionResult::empty());
    }
    let selected = saver.next().await.unwrap();

    // Register a synthesized child before publishing its accumulator. Only the
    // child's metadata may accompany its intent into the already selected write.
    let mut result = ExecutionResult::empty();
    result.runtime_synthesized_resources =
        vec![resolved(resource.clone()), resolved(unrelated.clone())];
    result.managed_current.insert(
        unrelated.id.clone(),
        Current::from_snapshot(
            State::existing(unrelated.id.clone(), HashMap::new()).with_identifier("existing"),
        ),
    );
    let (mut accumulated, _) = ExecutionAccumulator::new(result);
    let (_barrier, pending) = sink.create_intent(permit.into_write());
    accumulated.insert_create_intent(pending);
    selected.persist().await.unwrap();
    {
        let written = written.lock().unwrap();
        assert!(written[0].managed_current.is_empty());
        assert_eq!(written[0].runtime_synthesized_resources.len(), 1);
        assert_eq!(written[0].runtime_synthesized_resources[0].id, resource.id);
        assert!(matches!(
            written[0].applied_states.get(&resource.id),
            Some(Applied::CreateOutcomeUnknown(_))
        ));
    }

    // Ending the intent drops its unpublished metadata even if an import write
    // replaces the executor's next publication.
    accumulated.insert_unpublished(resource.id.clone(), Applied::CreateEnded);
    sink.result_publisher().publish(&ExecutionResult::empty());
    saver.next().await.unwrap().persist().await.unwrap();
    let written = written.lock().unwrap();
    assert!(written[1].runtime_synthesized_resources.is_empty());
    assert!(matches!(
        written[1].applied_states.get(&resource.id),
        Some(Applied::CreateEnded)
    ));
}

#[tokio::test]
async fn create_intent_unpublished_child_survives_older_executor_checkpoint() {
    assert_pending_child_survives_older_checkpoint(false).await;
}

#[tokio::test]
async fn create_intent_unpublished_child_survives_older_import_checkpoint() {
    assert_pending_child_survives_older_checkpoint(true).await;
}

#[tokio::test]
async fn create_intent_executor_checkpoint_keeps_its_selected_metadata() {
    let id = make_resource("selected", &[]).id;
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let mut result = ExecutionResult::empty();
    result.managed_current.insert(
        id.clone(),
        Current::from_snapshot(
            State::existing(id.clone(), HashMap::new()).with_identifier("existing"),
        ),
    );
    sink.publish_for_test(&result);
    let selected = saver.next().await.unwrap();
    sink.publish_for_test(&ExecutionResult::empty());
    selected.persist().await.unwrap();
    assert!(written.lock().unwrap()[0].managed_current.contains_key(&id));
}

#[tokio::test]
async fn create_intent_result_checkpoint_without_executor_preserves_destroy_metadata() {
    let id = make_resource("destroyed", &[]).id;
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let mut result = ExecutionResult::empty();
    result
        .successfully_deleted
        .insert(DeletedInstanceKey::current(id, "existing"));
    sink.result_publisher().publish(&result);
    saver.next().await.unwrap().persist().await.unwrap();
    assert_eq!(
        written.lock().unwrap()[0].successfully_deleted,
        result.successfully_deleted
    );
}

#[tokio::test]
async fn create_intent_s1_registration_before_insertion_requires_its_own_written_snapshot() {
    let resource = make_resource("first", &[]);
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let scheduled = plan.schedule(&HashMap::new());
    let Some(crate::replacement::ScheduledBasicEffect::Create { create, .. }) =
        super::super::scheduler::release_basic_for_test(&scheduled, 0, &HashSet::new())
    else {
        panic!("S1: fixture create must be ready");
    };
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::clone(&written);
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let (barrier, pending) = sink.create_intent(permit.into_write());

    // Reserve the core-minted identity and register the barrier before inserting
    // its intent. A write selected before insertion cannot acknowledge it.
    let shutdown = ShutdownToken::running();
    let wait = barrier.authorize(create).wait(&shutdown);
    tokio::pin!(wait);
    assert!(
        futures::FutureExt::now_or_never(wait.as_mut()).is_none(),
        "S1: registration alone must leave the barrier pending"
    );

    sink.publish_for_test(&ExecutionResult::empty());
    saver.next().await.unwrap().persist().await.unwrap();
    assert!(
        !written.lock().unwrap()[0]
            .applied_states
            .contains_key(&resource.id),
        "S1: the first write must precede intent insertion"
    );
    assert!(
        futures::FutureExt::now_or_never(wait.as_mut()).is_none(),
        "S1: a write without the intent released the barrier registered before insertion"
    );

    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    accumulated.insert_create_intent(pending);
    accumulated.publish_if_dirty(&sink);
    assert!(
        futures::FutureExt::now_or_never(wait.as_mut()).is_none(),
        "S1: inserting and publishing the intent must still wait for its write"
    );
    saver.next().await.unwrap().persist().await.unwrap();
    assert!(
        matches!(
            written.lock().unwrap()[1].applied_states.get(&resource.id),
            Some(Applied::CreateOutcomeUnknown(_))
        ),
        "S1: the covering write must contain the intent"
    );
    tokio::time::timeout(Duration::from_secs(3), wait)
        .await
        .expect("S1: a write containing the intent must release the barrier within 3 seconds")
        .expect("S1: the intent's covering write must authorize the create");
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

    // An unrelated snapshot cannot acknowledge an unpublished intent.
    sink.publish_for_test(&ExecutionResult::empty());
    let unrelated = checkpoints.try_recv().unwrap();
    assert!(unrelated.applied_states.is_empty());

    let shutdown = ShutdownToken::running();
    let wait = barrier.authorize(create).wait(&shutdown);
    tokio::pin!(wait);
    acknowledger.written(&unrelated.written);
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

    acknowledger.written(&covering.written);
    wait.await
        .expect("the intent's own durable snapshot releases it");
}

#[tokio::test]
async fn create_intent_import_publication_includes_the_registered_intent() {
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
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let unrelated_publisher = sink.result_publisher();
    let (barrier, pending) = sink.create_intent(permit.into_write());
    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    accumulated.insert_create_intent(pending);
    accumulated.publish_if_dirty(&sink);
    // The writing side adds pending rows even when an import replaces the slot.
    unrelated_publisher.publish(&ExecutionResult::empty());
    let shutdown = ShutdownToken::running();
    let wait = barrier.authorize(create).wait(&shutdown);
    tokio::pin!(wait);
    assert!(futures::FutureExt::now_or_never(wait.as_mut()).is_none());
    saver.next().await.unwrap().persist().await.unwrap();
    assert!(matches!(
        written.lock().unwrap()[0].applied_states.get(&resource.id),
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
        futures::future::ready(Ok::<_, std::io::Error>(()))
    });
    let (other, mut other_saver) = ExecutionCheckpointSink::channel(|_: Arc<ExecutionResult>| {
        futures::future::ready(Ok::<_, std::io::Error>(()))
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
    acknowledger.written(&HashSet::new());
    tokio::select! {
        biased;
        _ = &mut execution => panic!("an unrelated written set released the create"),
        _ = tokio::task::yield_now() => {}
    }
    assert!(provider.started_names().is_empty());
    acknowledger.written(&snapshot.written);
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
    acknowledger.failed(Arc::new(std::io::Error::other(
        "injected intent write failure",
    )));
    acknowledger.written(&snapshot.written);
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
        let rendered = failure.to_string();
        assert!(rendered.contains("was not sent"));
        assert_eq!(
            rendered.matches("injected intent write failure").count(),
            1,
            "{rendered}"
        );
        let EffectFailureKind::Execution { error } = failure.kind() else {
            panic!("the apply failure must retain the intent error");
        };
        let error = error
            .as_error()
            .downcast_ref::<CreateIntentError>()
            .unwrap();
        assert!(std::error::Error::source(error).is_some());
        let CreateIntentError::NotRecorded { source, .. } = error else {
            panic!("the apply failure must retain the write cause");
        };
        assert!(source.as_ref().is::<std::io::Error>());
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
async fn create_intent_written_acknowledgement_survives_saver_drop() {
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
        _ = &mut execution => panic!("create completed before acknowledgement"),
    };
    acknowledger.written(&snapshot.written);
    drop(acknowledger);
    let result = completed_result(execution.await);
    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 0);
    assert_eq!(provider.started_names(), ["first"]);
}

#[tokio::test]
async fn create_intent_stale_written_set_cannot_release_a_new_attempt_at_the_same_address() {
    let resource = make_resource("first", &[]);
    let (acknowledger, sink, mut checkpoints) = intent_checkpoint_channel();
    let first = sink.publish_create_intent_for_test(
        crate::test_utils::prepared_write::create_permit(&resource),
    );
    let old = checkpoints.recv().await.unwrap();
    acknowledger.failed(Arc::new(std::io::Error::other("injected write failure")));
    first.await.unwrap_err();

    let next = sink.publish_create_intent_for_test(
        crate::test_utils::prepared_write::create_permit(&resource),
    );
    tokio::pin!(next);
    let new = checkpoints.recv().await.unwrap();
    assert!(old.written.is_disjoint(&new.written));
    acknowledger.written(&old.written);
    assert!(futures::FutureExt::now_or_never(next.as_mut()).is_none());
    acknowledger.written(&new.written);
    next.await
        .expect("only the new intent's identity releases its create");
}

#[tokio::test]
async fn create_intent_released_row_survives_later_import_until_executor_ends_it() {
    let resource = make_resource("first", &[]);
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let plan = checked_fixture_plan(&create_independent_create_plan(["first"]));
    let scheduled = plan.schedule(&HashMap::new());
    let Some(crate::replacement::ScheduledBasicEffect::Create { create, .. }) =
        super::super::scheduler::release_basic_for_test(&scheduled, 0, &HashSet::new())
    else {
        panic!("fixture create must be ready");
    };
    let written = Arc::new(Mutex::new(Vec::new()));
    let writes = written.clone();
    let (sink, mut saver) =
        ExecutionCheckpointSink::channel(move |snapshot: Arc<ExecutionResult>| {
            writes.lock().unwrap().push(snapshot);
            futures::future::ready(Ok::<_, std::io::Error>(()))
        });
    let publisher = sink.result_publisher();
    let (barrier, pending) = sink.create_intent(permit.into_write());
    let (mut accumulated, _) = ExecutionAccumulator::new(ExecutionResult::empty());
    accumulated.insert_create_intent(pending);
    accumulated.publish_if_dirty(&sink);
    saver.next().await.unwrap().persist().await.unwrap();
    let _receipt = barrier
        .authorize(create)
        .wait(&ShutdownToken::running())
        .await
        .unwrap();
    publisher.publish(&ExecutionResult::empty());
    saver.next().await.unwrap().persist().await.unwrap();
    assert!(matches!(
        written.lock().unwrap()[1].applied_states.get(&resource.id),
        Some(Applied::CreateOutcomeUnknown(_))
    ));

    // Coalesce away the executor's ended snapshot. The writer must still clear
    // the intent instead of reintroducing it from either the registry or queue.
    accumulated.insert_unpublished(resource.id.clone(), Applied::CreateEnded);
    accumulated.publish_if_dirty(&sink);
    publisher.publish(&ExecutionResult::empty());
    saver.next().await.unwrap().persist().await.unwrap();
    assert!(matches!(
        written.lock().unwrap()[2].applied_states.get(&resource.id),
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
    acknowledger.written(&snapshot.written);
    let result = completed_result(execution.await);
    let Some(Applied::CreateOutcomeUnknown(unknown)) = result.applied_states.values().next() else {
        panic!("expected unknown outcome");
    };
    assert_eq!(unknown.started_at(), intent.started_at());
    assert_eq!(unknown.issued_names(), intent.issued_names());
}
