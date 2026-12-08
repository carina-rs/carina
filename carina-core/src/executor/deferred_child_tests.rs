use super::*;
use crate::executor::deferred_dispatch::{DeferredChildAction, pair_deferred_children};

fn managed_id(address: &str) -> ResolvedResourceId {
    ResolvedResourceId::with_provider_identity(
        "mock",
        "test",
        ResourceIdentity::new(address.to_owned()),
        None,
    )
}

fn takeover_template(binding: &str) -> crate::parser::ExpandedDeferredForExpression {
    let address = crate::resource::absolute_binding_address_for_test(binding);
    let mut body: crate::resource::Resource<ModuleSource, LoopSlot, AbsoluteBindingAddress> =
        crate::resource::Resource::with_provider(
            "mock",
            "test",
            ResourceIdentity::new(binding.to_owned()),
            None,
        );
    body.binding = Some(address.clone());
    body.dependencies
        .value_bindings
        .insert(absolute_binding("cert"));
    body.set_attr("name", for_value_access(&["resource_record", "name"]));
    body.set_attr("value", for_value_access(&["resource_record", "value"]));
    crate::parser::DeferredForExpression::new(
        None,
        1,
        "for (_, opt) in cert.domain_validation_options".into(),
        crate::parser::DeferredForTarget::bound(address).unwrap(),
        Value::root_resource_ref("cert", "domain_validation_options", vec![]),
        crate::parser::ForBinding::Indexed("_".into(), "opt".into()),
        body,
    )
}

fn managed_schemas() -> SchemaRegistry {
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
    schemas
}

fn fixture_gate() -> Effect {
    Effect::DeferredCreate(crate::test_support::compiled_loop(Box::new(
        takeover_template("validation_records"),
    )))
}

fn child(index: usize) -> ResolvedResource {
    resolved(Resource::with_provider(
        "mock",
        "test",
        ResourceIdentity::new(format!("validation_records[{index}]")),
        None,
    ))
}

fn state_operation(operation: DeferredChildOperation, target: ResolvedResourceId) -> Effect {
    match operation {
        DeferredChildOperation::Move => Effect::Move {
            from: managed_id("old"),
            to: target,
            origin: None,
        },
        DeferredChildOperation::Import => Effect::Import {
            id: target,
            identifier: Value::Concrete(ConcreteValue::String("existing-id".into())),
        },
    }
}

#[test]
fn deferred_child_pairing_selects_exactly_one_action_per_child() {
    let gate = fixture_gate();
    let owner = match &gate {
        Effect::DeferredCreate(payload) => payload.id(),
        _ => unreachable!(),
    };
    let effects = vec![
        gate.clone(),
        state_operation(DeferredChildOperation::Move, child(0).resolved_id()),
        state_operation(DeferredChildOperation::Import, child(1).resolved_id()),
        state_operation(DeferredChildOperation::Import, managed_id("unrelated")),
    ];
    let (actions, missing) = pair_deferred_children((0..3).map(child).collect(), owner, &effects);
    assert!(missing.is_empty());
    assert!(
        matches!(&actions[..], [DeferredChildAction::Move { resource: moved, .. }, DeferredChildAction::Import { resource: imported, .. }, DeferredChildAction::Create(created)]
        if moved.id == child(0).id && imported.id == child(1).id && created.id == child(2).id)
    );
    let mut plan = Plan::new();
    for effect in effects {
        plan.add(effect);
    }
    assert_eq!(
        plan.effects().len(),
        4,
        "display and wire retain declarations"
    );
    assert_eq!(
        plan.independent_effects().count(),
        2,
        "owned operations cannot execute independently"
    );
    let admitted = plan.admit(&managed_schemas()).unwrap();
    let (scheduled, _, _) = admitted.admitted_effects().expand_deferred_replacements();
    assert_eq!(
        scheduled.effects().len(),
        2,
        "the executable schedule contains no owned state-operation endpoint"
    );
    assert!(!scheduled.effects().iter().any(|effect| {
        matches!(effect, Effect::Move { .. })
            || matches!(effect, Effect::Import { id, .. } if id == &child(1).resolved_id())
    }));
}

#[test]
fn deferred_child_ownership_handles_value_keys_and_module_addresses() {
    for (binding, address) in [("rs", "rs[0]"), ("rs", "rs.a"), ("r.rs", "r.rs[0]")] {
        let gate = Effect::DeferredCreate(crate::test_support::compiled_loop(Box::new(
            takeover_template(binding),
        )));
        let target = managed_id(address);
        let effects = vec![
            gate,
            state_operation(DeferredChildOperation::Import, target.clone()),
        ];
        assert!(
            effects[1].deferred_child_owner(&effects).is_some(),
            "{address}"
        );
        let different_kind = state_operation(
            DeferredChildOperation::Import,
            ResolvedResourceId::with_provider_identity(
                "mock",
                "other",
                ResourceIdentity::new(address.to_owned()),
                None,
            ),
        );
        assert!(different_kind.deferred_child_owner(&effects).is_none());
        let different_instance = state_operation(
            DeferredChildOperation::Import,
            ResolvedResourceId::with_provider_identity(
                "mock",
                "test",
                ResourceIdentity::new(address.to_owned()),
                Some("other".into()),
            ),
        );
        assert!(different_instance.deferred_child_owner(&effects).is_none());
        let unrelated = state_operation(DeferredChildOperation::Move, managed_id("other[0]"));
        assert!(unrelated.deferred_child_owner(&effects).is_none());
    }
}

#[test]
fn missing_deferred_child_preserves_sibling_actions_and_reports_unapplied_operation() {
    for operation in [DeferredChildOperation::Move, DeferredChildOperation::Import] {
        let effects = vec![
            fixture_gate(),
            state_operation(operation, child(1).resolved_id()),
        ];
        let owner = effects[1].deferred_child_owner(&effects).unwrap();
        let (actions, missing) = pair_deferred_children(vec![child(0)], owner, &effects);
        assert!(
            matches!(&actions[..], [DeferredChildAction::Create(resource)] if resource.id == child(0).id)
        );
        assert!(
            matches!(&missing[..], [DeferredCreateFailure::MissingTarget { id, operation: actual }] if id == &child(1).id && *actual == operation)
        );
        let message = missing[0].to_string();
        assert!(
            message.contains("validation_records[1]")
                && message.contains(&operation.to_string())
                && message.contains("was not applied"),
            "{message}"
        );
    }
}

async fn execute_takeover_case(operation: DeferredChildOperation, missing: bool) {
    let cert = Resource::with_provider("mock", "test", "cert", None).with_root_binding("cert");
    let cert_id = cert.id.clone();
    let target = child(usize::from(missing));
    let existing =
        State::existing(target.id.clone(), HashMap::new()).with_identifier("existing-id");
    let provider = MockProvider::new();
    provider.push_create(Ok(cert_state_for_deferred_replace_deadlock(&cert.id)));
    if missing {
        provider.push_create(Ok(
            State::existing(child(0).id.clone(), HashMap::new()).with_identifier("created-id")
        ));
    } else if matches!(operation, DeferredChildOperation::Import) {
        provider.push_read(Ok(existing.clone()));
    }
    let mut plan = Plan::new();
    plan.add(create_effect(cert.clone()));
    plan.add(Effect::DeferredCreate(
        crate::test_support::compiled_loop_with_producers(
            Box::new(takeover_template("validation_records")),
            vec![cert],
        ),
    ));
    plan.add(state_operation(operation, target.resolved_id()));
    let current = match operation {
        DeferredChildOperation::Move => HashMap::from([(
            target.id.clone(),
            crate::resource::Current::from_snapshot(existing.clone()),
        )]),
        DeferredChildOperation::Import => HashMap::new(),
    };
    let snapshots = Arc::new(Mutex::new(Vec::new()));
    let observer = MockObserver::new();
    let schemas = managed_schemas();
    let checked = crate::input_rules::FinalizedPlan::new(plan.clone())
        .check_inputs(&schemas, &HashMap::new())
        .expect("managed takeover fixture plan");
    let input = ExecutionInput {
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked,
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: current,
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::new({
            let snapshots = Arc::clone(&snapshots);
            move |snapshot| snapshots.lock().unwrap().push(snapshot)
        }),
    };
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    let calls = provider.calls();
    assert!(
        !calls.contains(&("create".into(), target.id.to_string())),
        "{calls:?}"
    );
    if missing {
        assert_eq!(result.failure_count(), 1, "{:?}", observer.events());
        assert!(
            result.applied_states.contains_key(&child(0).id),
            "the sibling create survives the missing-target failure"
        );
        assert!(!calls.iter().any(|(op, _)| op == "read"));
        assert!(
            !result
                .runtime_synthesized_resources
                .iter()
                .any(|resource| resource.id == target.id)
        );
        assert!(
            snapshots
                .lock()
                .unwrap()
                .iter()
                .any(|snapshot| snapshot.applied_states.contains_key(&child(0).id))
        );
    } else {
        assert_eq!(result.failure_count(), 0, "{:?}", observer.events());
        assert_eq!(result.success_count, 2);
        assert!(
            result
                .runtime_synthesized_resources
                .iter()
                .any(|resource| resource.id == target.id)
        );
        if matches!(operation, DeferredChildOperation::Import) {
            assert!(
                matches!(result.applied_states.get(&target.id), Some(Applied::Imported(state)) if state.identifier.as_deref() == Some("existing-id"))
            );
            assert!(
                call_position(&calls, "create", &cert_id.to_string())
                    < call_position(&calls, "read", &target.id.to_string())
            );
        }
    }
}

#[tokio::test]
async fn deferred_child_move_is_owned_by_expansion() {
    execute_takeover_case(DeferredChildOperation::Move, false).await;
}

#[tokio::test]
async fn deferred_child_import_is_owned_by_expansion() {
    execute_takeover_case(DeferredChildOperation::Import, false).await;
}

#[tokio::test]
async fn missing_deferred_move_keeps_created_children_checkpointed() {
    execute_takeover_case(DeferredChildOperation::Move, true).await;
}

#[tokio::test]
async fn missing_deferred_import_does_not_dispatch_a_read() {
    execute_takeover_case(DeferredChildOperation::Import, true).await;
}
