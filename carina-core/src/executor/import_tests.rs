use super::*;

fn input<'a>(
    plan: &'a crate::input_rules::InputCheckedPlan,
    configs: &'a ResolvedProviderConfigs,
    managed: &[Resource],
) -> ExecutionInput<'a> {
    ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan,
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed,
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        }),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: configs,
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::noop(),
    }
}

fn import(resource: &Resource, identifier: &str) -> Effect {
    Effect::Import {
        id: resolved(resource.clone()).resolved_id(),
        identifier: Value::Concrete(ConcreteValue::String(identifier.into())),
    }
}

fn wait_for(resource: &Resource) -> Effect {
    Effect::Wait {
        id: ResolvedResourceId::with_identity("__wait", "ready"),
        target_id: managed_wait_target(resource.id.clone()),
        until: crate::wait::predicate::WaitPredicate::equals(
            crate::wait::predicate::AttrPath::single("ready"),
            serde_json::from_value::<crate::wait::WaitRhs>(serde_json::json!({"Bool": true}))
                .unwrap(),
        )
        .unwrap(),
        until_surface: "n.ready == true".into(),
        timeout: Duration::from_secs(5),
        interval: Duration::from_millis(1),
        explicit_dependencies: Default::default(),
    }
}

#[tokio::test]
async fn deferred_import_identifier_fails_without_a_provider_read() {
    let resource = make_resource("n", &[]);
    let mut plan = Plan::new();
    plan.add(Effect::Import {
        id: resolved(resource).resolved_id(),
        identifier: Value::Deferred(DeferredValue::Interpolation(vec![
            crate::resource::InterpolationPart::Expr(Value::Deferred(DeferredValue::Unknown(
                crate::resource::ApplyTimeUnknown::PendingReRead(
                    crate::resource::PendingReRead::not_found(),
                ),
            ))),
            crate::resource::InterpolationPart::Literal("|registry.example|NS".into()),
        ])),
    });
    let provider = MockProvider::new();
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let result = completed_result(
        execute_plan(
            &provider,
            input(&checked, &configs, &[]),
            &NoopExecutionObserver,
            uncancelled_shutdown(),
        )
        .await,
    );

    assert!(provider.calls().is_empty());
    assert_eq!((result.success_count, result.failure_count()), (0, 1));
    let EffectFailureKind::Execution { error } = result.failures()[0].kind() else {
        panic!("deferred import must retain its typed cause")
    };
    assert!(error.as_error().source().is_some());
}

#[tokio::test]
async fn import_does_not_resolve_an_identifier_from_an_earlier_publication() {
    let producer = make_resource("producer", &[]);
    let target = make_resource("n", &[]);
    let mut plan = Plan::new();
    plan.add(import(&producer, "producer-id"));
    plan.add(Effect::Import {
        id: resolved(target).resolved_id(),
        identifier: Value::Deferred(DeferredValue::Interpolation(vec![
            crate::resource::InterpolationPart::Expr(Value::root_resource_ref(
                "producer",
                "id",
                vec![],
            )),
            crate::resource::InterpolationPart::Literal("|registry.example|NS".into()),
        ])),
    });
    let provider = MockProvider::new();
    provider.push_read(Ok(ok_state(&producer.id)));
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let mut input = input(&checked, &configs, std::slice::from_ref(&producer));
    input.parallelism = NonZeroUsize::new(1).unwrap();
    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &NoopExecutionObserver,
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(provider.calls(), [("read".into(), producer.id.to_string())]);
    assert!(result.bindings.get("producer").unwrap().contains_key("id"));
    assert_eq!((result.success_count, result.failure_count()), (1, 1));
    assert!(
        render_error_chain(result.failures()[0].kind())
            .contains("import identifier did not resolve")
    );
}

#[tokio::test(start_paused = true)]
async fn concrete_import_publishes_one_complete_checkpoint() {
    let resource = make_resource("n", &[]);
    let mut plan = Plan::new();
    plan.add(import(&resource, "concrete-id"));
    let provider = MockProvider::new();
    let mut state = ok_state(&resource.id);
    state.identifier = None;
    provider.push_read(Ok(state));
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let checkpoints = Arc::new(Mutex::new(Vec::new()));
    let mut input = input(&checked, &configs, std::slice::from_ref(&resource));
    input.checkpoint_sink = ExecutionCheckpointSink::new({
        let checkpoints = Arc::clone(&checkpoints);
        move |checkpoint| checkpoints.lock().unwrap().push(checkpoint)
    });
    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(provider.calls(), [("read".into(), resource.id.to_string())]);
    assert_eq!((result.success_count, result.failure_count()), (1, 0));
    assert!(result.managed_current.is_empty());
    let checkpoints = checkpoints.lock().unwrap();
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].success_count, 1);
    let Some(Applied::Imported(state)) = checkpoints[0].applied_states.get(&resource.id) else {
        panic!("import checkpoint must contain the imported state")
    };
    assert_eq!(state.identifier.as_deref(), Some("concrete-id"));
    assert!(checkpoints[0].bindings.get("n").unwrap().contains_key("id"));
    assert!(
        observer
            .events()
            .contains(&format!("import_reading:{}:concrete-id", resource.id))
    );
    assert!(
        observer
            .events()
            .contains(&format!("succeeded:{}", resource.id))
    );
}

#[tokio::test(start_paused = true)]
async fn import_failures_report_their_position_in_the_scheduler_total() {
    struct ProgressRecorder(Mutex<Vec<(usize, usize)>>);
    impl ExecutionObserver for ProgressRecorder {
        fn on_event(&self, event: &ExecutionEvent<'_>) {
            if let ExecutionEvent::EffectFailed {
                progress, duration, ..
            } = event
            {
                assert_eq!(duration.get(), Duration::ZERO);
                self.0
                    .lock()
                    .unwrap()
                    .push((progress.completed(), progress.total()));
            }
        }
    }
    let provider = MockProvider::new();
    let mut plan = Plan::new();
    for (index, name) in ["one", "two", "three", "four", "five"]
        .into_iter()
        .enumerate()
    {
        let resource = make_resource(name, &[]);
        plan.add(import(&resource, name));
        provider.push_read(if index < 2 {
            Ok(ok_state(&resource.id))
        } else {
            Err(ProviderError::not_found("missing import"))
        });
    }
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let mut input = input(&checked, &configs, &[]);
    input.parallelism = NonZeroUsize::new(1).unwrap();
    let observer = ProgressRecorder(Mutex::new(Vec::new()));
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(*observer.0.lock().unwrap(), [(3, 5), (4, 5), (5, 5)]);
    assert_eq!((result.success_count, result.failure_count()), (2, 3));
}

#[tokio::test]
async fn import_publishes_before_its_reader_runs() {
    let imported = make_resource("n", &[]);
    let reader = make_resource("reader", &["n"]);
    let resources = resolved_fixture_resources(vec![imported.clone(), reader.clone()]);
    let mut plan = Plan::new();
    // Put the reader first so its dependency is what orders the provider calls.
    plan.add(Effect::Create(resources[1].clone()));
    plan.add(import(&imported, "existing-id"));
    let provider = MockProvider::new();
    provider.push_read(Ok(ok_state(&imported.id)));
    provider.push_create(Ok(ok_state(&reader.id)));
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let result = completed_result(
        execute_plan(
            &provider,
            input(&checked, &configs, &[imported]),
            &NoopExecutionObserver,
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(
        provider.calls(),
        [
            ("read".into(), resources[0].id.to_string()),
            ("create".into(), reader.id.to_string()),
        ]
    );
    assert_eq!((result.success_count, result.failure_count()), (2, 0));
    crate::assert_differ_eq!(
        provider.captured_create_resources()[0].attributes["ref_n"],
        Value::Concrete(ConcreteValue::String("id-123".into())),
    );
}

#[tokio::test]
async fn imported_wait_target_is_published_before_replacement_reader_preparation() {
    let imported = make_resource("n", &[]);
    let reader = make_resource("reader", &["ready"]);
    let resources =
        resolved_fixture_resources_with_wait(vec![imported.clone(), reader.clone()], "ready", "n");
    let mut plan = Plan::new();
    plan.add(Effect::Create(resources[1].clone()));
    plan.add(wait_for(&imported));
    plan.add(import(&imported, "existing-id"));
    plan.add(Effect::Delete {
        id: resources[1].resolved_id(),
        identifier: fixture_applied_identifier("old-reader"),
        generation: EffectGeneration::Current,
        directives: Default::default(),
        binding: reader.binding.clone(),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    plan.prepare_replacements(&COEXISTING_TEST_SCHEMAS).unwrap();
    let provider = MockProvider::new();
    let mut state = ok_state(&imported.id);
    state.attributes.insert(
        "ready".into(),
        crate::resource::SnapshotValue::Concrete(crate::resource::ConcreteValue::Bool(true)),
    );
    provider.push_read(Ok(state.clone()));
    provider.push_read(Ok(state));
    provider.push_delete(Ok(()));
    provider.push_create(Ok(ok_state(&reader.id)));
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let mut input = input(&checked, &configs, &[imported.clone(), reader.clone()]);
    input.schemas = &COEXISTING_TEST_SCHEMAS;
    input.managed_current.insert(
        reader.id.clone(),
        Current::from_snapshot(ok_state(&reader.id).with_identifier("old-reader")),
    );
    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &NoopExecutionObserver,
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(
        provider.calls(),
        [
            ("read".into(), imported.id.to_string()),
            ("read".into(), imported.id.to_string()),
            ("delete".into(), reader.id.to_string()),
            ("create".into(), reader.id.to_string()),
        ]
    );
    assert_eq!((result.success_count, result.failure_count()), (4, 0));
}

#[tokio::test]
async fn failed_import_skips_its_reader_and_wait_with_the_binding_label() {
    let imported = make_resource("n", &[]);
    let reader = make_resource("reader", &["n"]);
    let resources = resolved_fixture_resources(vec![imported.clone(), reader]);
    let mut plan = Plan::new();
    plan.add(Effect::Create(resources[1].clone()));
    plan.add(wait_for(&imported));
    plan.add(import(&imported, "missing-id"));
    let provider = MockProvider::new();
    provider.push_read(Err(ProviderError::not_found("import failed")));
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let observer = MockObserver::new();
    let result = completed_result(
        execute_plan(
            &provider,
            input(&checked, &configs, std::slice::from_ref(&imported)),
            &observer,
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(provider.calls(), [("read".into(), imported.id.to_string())]);
    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (0, 1, 2)
    );
    let skipped = observer
        .events()
        .into_iter()
        .filter(|event| event.starts_with("skipped:"))
        .collect::<Vec<_>>();
    assert_eq!(skipped.len(), 2);
    assert!(
        skipped
            .iter()
            .all(|event| event.contains("dependency 'n' failed")),
        "{skipped:?}"
    );
}

#[tokio::test]
async fn standalone_import_runs_after_an_unrelated_effect_fails() {
    let imported = make_resource("n", &[]);
    let unrelated = make_resource("unrelated", &[]);
    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved(unrelated.clone())));
    plan.add(import(&imported, "existing-id"));
    let provider = MockProvider::new();
    provider.push_create(Err(ProviderError::api_error("unrelated failure")));
    provider.push_read(Ok(ok_state(&imported.id)));
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let mut input = input(&checked, &configs, &[]);
    input.parallelism = NonZeroUsize::new(1).unwrap();
    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &NoopExecutionObserver,
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(
        provider.calls(),
        [
            ("create".into(), unrelated.id.to_string()),
            ("read".into(), imported.id.to_string()),
        ]
    );
    assert_eq!((result.success_count, result.failure_count()), (1, 1));
    assert!(matches!(
        result.applied_states.get(&imported.id),
        Some(Applied::Imported(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn standalone_import_in_flight_shutdown_records_only_completed_reads() {
    for cleanup in [false, true] {
        let imported = make_resource("n", &[]);
        let reader = make_resource("reader", &["n"]);
        let resources = resolved_fixture_resources(vec![imported.clone(), reader.clone()]);
        let mut plan = Plan::new();
        plan.add(Effect::Create(resources[1].clone()));
        plan.add(import(&imported, "existing-id"));
        let provider = MockProvider::new();
        provider.push_read(Ok(ok_state(&imported.id)));
        let read_duration = Duration::from_secs(10);
        provider.push_read_timing(read_duration, Duration::ZERO);
        let checked = checked_fixture_plan(&plan);
        let configs = crate::test_utils::resolved_provider_configs(&[]);
        let checkpoints = Arc::new(Mutex::new(Vec::new()));
        let mut input = input(&checked, &configs, std::slice::from_ref(&imported));
        input.checkpoint_sink = ExecutionCheckpointSink::new({
            let checkpoints = Arc::clone(&checkpoints);
            move |checkpoint| {
                crate::test_utils::acknowledge_checkpoint(checkpoint.as_ref())
                    .expect("fixture write contains create records");
                checkpoints.lock().unwrap().push(checkpoint);
            }
        });
        let observer = MockObserver::new();
        let (trigger, shutdown) = shutdown_channel();
        let mut execution = Box::pin(execute_plan(&provider, input, &observer, shutdown));
        assert!(futures::poll!(&mut execution).is_pending());
        assert_eq!(provider.calls(), [("read".into(), imported.id.to_string())]);
        assert!(checkpoints.lock().unwrap().is_empty());

        trigger.request_graceful_shutdown();
        assert!(futures::poll!(&mut execution).is_pending());
        if cleanup {
            trigger.prioritize_cleanup();
        } else {
            tokio::time::advance(read_duration).await;
        }
        let outcome = tokio::time::timeout(Duration::from_secs(1), execution)
            .await
            .expect("shutdown must drain or abandon the import read");
        let ExecutionOutcome::Cancelled(writeback) = outcome else {
            panic!("shutdown must cancel execution before the reader is dispatched");
        };
        let result = crate::test_utils::execution_result(writeback);
        assert_eq!(provider.calls(), [("read".into(), imported.id.to_string())]);
        assert_eq!(result.failure_count(), 0);
        assert_eq!(result.success_count, usize::from(!cleanup));
        assert_eq!(result.applied_states.len(), usize::from(!cleanup));
        assert_eq!(
            matches!(
                result.applied_states.get(&imported.id),
                Some(Applied::Imported(_))
            ),
            !cleanup
        );
        assert!(!result.applied_states.contains_key(&reader.id));
        let events = observer.events();
        assert!(
            !events.contains(&format!("started:{}", reader.id)),
            "{events:?}"
        );
        assert_eq!(
            events.contains(&format!("succeeded:{}", imported.id)),
            !cleanup
        );

        let checkpoints = checkpoints.lock().unwrap();
        assert!(!checkpoints.is_empty());
        for checkpoint in checkpoints.iter() {
            assert!(!checkpoint.applied_states.contains_key(&reader.id));
            if cleanup {
                assert!(checkpoint.applied_states.is_empty());
                assert_eq!(checkpoint.success_count, 0);
            }
        }
        assert_eq!(
            checkpoints.iter().any(|checkpoint| {
                matches!(
                    checkpoint.applied_states.get(&imported.id),
                    Some(Applied::Imported(_))
                )
            }),
            !cleanup,
            "only a gracefully completed import may be checkpointed"
        );
    }
}

#[tokio::test]
async fn independent_import_failure_does_not_block_a_successful_import() {
    let failed = make_resource("failed", &[]);
    let imported = make_resource("n", &[]);
    let mut plan = Plan::new();
    plan.add(import(&failed, "missing-id"));
    plan.add(import(&imported, "existing-id"));
    let provider = MockProvider::new();
    provider.push_read(Err(ProviderError::not_found("import failed")));
    provider.push_read(Ok(ok_state(&imported.id)));
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let result = completed_result(
        execute_plan(
            &provider,
            input(&checked, &configs, &[]),
            &NoopExecutionObserver,
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(provider.calls().len(), 2);
    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (1, 1, 0)
    );
    assert!(matches!(
        result.applied_states.get(&imported.id),
        Some(Applied::Imported(_))
    ));
    assert!(!result.applied_states.contains_key(&failed.id));
}
