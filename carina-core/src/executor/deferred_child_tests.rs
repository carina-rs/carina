use super::*;
use crate::binding_index::{BindingCompleteness, BindingValueSource};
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
    Effect::DeferredCreate(crate::test_support::compiled_loop_with_producers(
        Box::new(takeover_template("validation_records")),
        vec![Resource::with_provider("mock", "test", "cert", None).with_root_binding("cert")],
    ))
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
        DeferredChildOperation::Move => Effect::Move(crate::effect::MoveEdge::for_test(
            managed_id("old"),
            target,
            None,
        )),
        DeferredChildOperation::Import => Effect::Import {
            id: target,
            identifier: Value::Concrete(ConcreteValue::String("existing-id".into())),
        },
    }
}

#[test]
fn deferred_child_pairing_selects_exactly_one_action_per_child() {
    let gate = fixture_gate();
    let effects = vec![
        gate,
        state_operation(DeferredChildOperation::Move, child(0).resolved_id()),
        state_operation(DeferredChildOperation::Import, child(1).resolved_id()),
        state_operation(DeferredChildOperation::Import, managed_id("unrelated")),
    ];
    let mut plan = Plan::new();
    for effect in effects {
        plan.add(effect);
    }
    let admitted = plan.admit(&managed_schemas()).unwrap();
    assert_eq!(
        admitted.effects().len(),
        2,
        "owned operations must already be absent from the finished plan"
    );
    assert_eq!(admitted.summary().import, 2);
    assert_eq!(admitted.summary().moved, 1);
    let operations = admitted.deferred_child_ops().cloned().collect::<Vec<_>>();
    let (actions, missing) = pair_deferred_children((0..3).map(child).collect(), &operations);
    assert!(missing.is_empty());
    assert!(
        matches!(&actions[..], [DeferredChildAction::Move { resource: moved, .. }, DeferredChildAction::Import { resource: imported, .. }, DeferredChildAction::Create(created)]
        if moved.id == child(0).id && imported.id == child(1).id && created.id == child(2).id)
    );
    let (scheduled, _, _) = admitted.admitted_effects().expand_deferred_replacements();
    assert_eq!(
        scheduled.effects().len(),
        2,
        "the executable schedule contains no owned state-operation endpoint"
    );
    assert!(!scheduled.effects().iter().any(|effect| {
        matches!(effect, Effect::Move(_))
            || matches!(effect, Effect::Import { id, .. } if id == &child(1).resolved_id())
    }));
}

#[test]
fn deferred_child_ownership_handles_value_keys_and_module_addresses() {
    for (binding, address) in [
        ("rs", "rs[0]"),
        ("rs", "rs.a"),
        ("rs", "rs['a.b']"),
        ("r.rs", "r.rs[0]"),
        ("r.rs", "r.rs.a"),
        ("r.rs", "r.rs['a.b']"),
    ] {
        let gate = Effect::DeferredCreate(crate::test_support::compiled_loop(Box::new(
            takeover_template(binding),
        )));
        let target = managed_id(address);
        let mut plan = Plan::new();
        plan.add(gate);
        plan.add(state_operation(
            DeferredChildOperation::Import,
            target.clone(),
        ));
        let different_kind = state_operation(
            DeferredChildOperation::Import,
            ResolvedResourceId::with_provider_identity(
                "mock",
                "other",
                ResourceIdentity::new(address.to_owned()),
                None,
            ),
        );
        plan.add(different_kind);
        let different_instance = state_operation(
            DeferredChildOperation::Import,
            ResolvedResourceId::with_provider_identity(
                "mock",
                "test",
                ResourceIdentity::new(address.to_owned()),
                Some("other".into()),
            ),
        );
        plan.add(different_instance);
        let unrelated = state_operation(DeferredChildOperation::Move, managed_id("other[0]"));
        plan.add(unrelated);
        let admitted = plan.admit(&managed_schemas()).unwrap();
        assert_eq!(admitted.effects().len(), 4, "{address}");
        assert!(
            matches!(admitted.deferred_child_ops().collect::<Vec<_>>().as_slice(), [crate::effect::DeferredChildOp::Import { id, .. }] if id == &target)
        );
    }
}

#[test]
fn missing_deferred_child_preserves_sibling_actions_and_reports_unapplied_operation() {
    for operation in [DeferredChildOperation::Move, DeferredChildOperation::Import] {
        let effects = vec![
            fixture_gate(),
            state_operation(operation, child(1).resolved_id()),
        ];
        let mut plan = Plan::new();
        for effect in effects {
            plan.add(effect);
        }
        let admitted = plan.admit(&managed_schemas()).unwrap();
        let operations = admitted.deferred_child_ops().cloned().collect::<Vec<_>>();
        let (actions, missing) = pair_deferred_children(vec![child(0)], &operations);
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

#[test]
fn takeover_conflicts_keep_the_last_operation() {
    for (dropped, kept) in [
        (DeferredChildOperation::Import, DeferredChildOperation::Move),
        (DeferredChildOperation::Move, DeferredChildOperation::Import),
    ] {
        for produced in [true, false] {
            let mut plan = Plan::new();
            plan.add(fixture_gate());
            plan.add(state_operation(dropped, child(0).resolved_id()));
            plan.add(state_operation(kept, child(0).resolved_id()));
            let admitted = plan.admit(&managed_schemas()).unwrap();
            let operations = admitted.deferred_child_ops().cloned().collect::<Vec<_>>();
            let children = if produced { vec![child(0)] } else { vec![] };
            let (actions, failures) = pair_deferred_children(children, &operations);
            if produced {
                assert_eq!(actions.len(), 1);
                assert!(matches!(
                    (kept, &actions[0]),
                    (
                        DeferredChildOperation::Move,
                        DeferredChildAction::Move { .. }
                    ) | (
                        DeferredChildOperation::Import,
                        DeferredChildAction::Import { .. }
                    )
                ));
            } else {
                assert!(actions.is_empty());
            }
            let conflict = failures
                .iter()
                .find(|failure| !matches!(failure, DeferredCreateFailure::MissingTarget { .. }))
                .unwrap_or_else(|| {
                    panic!("duplicate takeovers must be a distinct typed failure: {failures:?}")
                });
            assert!(matches!(
                conflict,
                DeferredCreateFailure::ConflictingTakeover { id, kept: actual_kept, dropped: actual_dropped }
                    if id == &child(0).id && *actual_kept == kept && *actual_dropped == dropped
            ));
            let message = conflict.to_string();
            let article = match kept {
                DeferredChildOperation::Move => "a",
                DeferredChildOperation::Import => "an",
            };
            assert!(
                message.contains(&format!(
                    "child {} already has {article} {kept}",
                    child(0).id
                )),
                "{message}"
            );
            assert!(
                message.contains(&format!("{dropped} was not applied")),
                "{message}"
            );
            assert_eq!(failures.len(), if produced { 1 } else { 2 });
            assert_eq!(
                failures
                    .iter()
                    .filter(|failure| matches!(failure,
                        DeferredCreateFailure::MissingTarget { operation, .. } if *operation == kept
                    ))
                    .count(),
                usize::from(!produced),
            );
        }
    }
}

#[test]
fn deferred_child_plan_takeovers_round_trip_in_both_payloads() {
    use crate::effect::{DeferredReplaceDelete, DeferredReplacePayload, NonEmptyDeletes};
    for replace in [false, true] {
        let Effect::DeferredCreate(payload) = fixture_gate() else {
            unreachable!()
        };
        let gate = if replace {
            Effect::DeferredReplace(Box::new(DeferredReplacePayload::new(
                NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                    id: child(2).resolved_id(),
                    identifier: AppliedIdentifier::new("old-child").unwrap(),
                    generation: crate::effect::EffectGeneration::Current,
                    previous_attributes: Default::default(),
                    directives: Default::default(),
                    binding: Some(absolute_binding("validation_records[2]")),
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                }])
                .unwrap(),
                payload.template,
                payload.dependency_template,
            )))
        } else {
            Effect::DeferredCreate(payload)
        };
        let mut plan = Plan::new();
        plan.add(state_operation(
            DeferredChildOperation::Move,
            child(0).resolved_id(),
        ));
        plan.add(state_operation(
            DeferredChildOperation::Import,
            child(1).resolved_id(),
        ));
        plan.add(gate);
        let plan = plan.admit(&managed_schemas()).unwrap();
        assert_eq!(plan.effects().len(), 1);
        assert_eq!(plan.deferred_child_ops().count(), 2);
        assert_eq!(plan.mutation_count(), 3);
        let saved = crate::plan::SavedPlan::from(plan.to_snapshot());
        let wire = serde_json::to_value(&saved).unwrap();
        let variant = if replace {
            "DeferredReplace"
        } else {
            "DeferredCreate"
        };
        assert_eq!(
            wire["effects"][0][variant]["takeovers"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let decoded: crate::plan::UnresolvedSavedPlan =
            serde_json::from_value(wire.clone()).unwrap();
        assert!(
            decoded
                .move_authority(&managed_id("old"), &child(0).id)
                .is_some()
        );
        let loaded = decoded.resolve_with_schemas(&managed_schemas()).unwrap();
        assert_eq!(loaded.effects().len(), 1);
        assert_eq!(loaded.summary().moved, 1);
        assert_eq!(loaded.summary().import, 1);
        assert!(
            loaded
                .move_authority(&managed_id("old"), &child(0).id)
                .is_some()
        );
        assert_eq!(serde_json::to_value(&loaded).unwrap(), wire);
    }
}

#[test]
fn deferred_child_saved_plan_import_identifiers_are_redacted() {
    let mut plan = Plan::new();
    plan.add(fixture_gate());
    plan.add(Effect::Import {
        id: child(0).resolved_id(),
        identifier: Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("private-import-identifier".into()),
            )),
        )),
    });
    let plan = plan.admit(&managed_schemas()).unwrap();
    let redacted = crate::value::redact_secrets_in_plan(&plan).unwrap();
    assert!(redacted.contains_redacted_secret_placeholders());
    let wire = serde_json::to_string(&crate::plan::SavedPlan::from(redacted)).unwrap();
    assert!(!wire.contains("private-import-identifier"));
    let decoded: crate::plan::UnresolvedSavedPlan = serde_json::from_str(&wire).unwrap();
    assert!(decoded.contains_redacted_secret_placeholders());
}

#[tokio::test]
async fn deferred_child_import_reports_resolved_redacted_identifier_before_read() {
    crate::validation::deferred_types::with_session_for_test_async(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        async |type_checks| {
            for secret in [false, true] {
                let provider = MockProvider::new();
                let resource = child(0);
                provider.push_read(Ok(State::existing(resource.id.clone(), HashMap::new())
                    .with_identifier("private-id")));
                let value = Value::Concrete(ConcreteValue::String("private-id".into()));
                let value = if secret {
                    Value::Deferred(DeferredValue::Secret(
                        crate::resource::SecretPayload::from_observation(value),
                    ))
                } else {
                    value
                };
                let identifier = if secret {
                    value.clone()
                } else {
                    Value::root_resource_ref("producer", "identifier", vec![])
                };
                let mut bindings = ResolvedBindings::default();
                bindings.set_with_completeness(
                    "producer",
                    HashMap::from([("identifier".into(), value)]),
                    BindingValueSource::Managed,
                    BindingCompleteness::Complete,
                );
                let mut display = None;
                let result = deferred_dispatch::execute_deferred_takeover(
                    &DeferredChildAction::Import {
                        resource,
                        identifier,
                    },
                    &bindings,
                    &HashMap::new(),
                    &crate::provider::ProviderBoundary::fixture(&provider),
                    &ShutdownToken::running(),
                    type_checks,
                    |identifier| {
                        assert!(provider.calls().is_empty());
                        display = Some(identifier.to_owned());
                    },
                )
                .await
                .0
                .unwrap()
                .unwrap();
                assert_eq!(result.identifier.as_deref(), Some("private-id"));
                let display = display.unwrap();
                assert!(!display.contains("producer"));
                assert_eq!(display.contains("private-id"), !secret, "{display}");
            }
        },
    )
    .await;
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
        observation_state: std::sync::Arc::new(crate::value::ObservationState::empty_for_test()),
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
            move |snapshot| {
                crate::test_utils::acknowledge_checkpoint(snapshot.as_ref())
                    .expect("fixture write contains create records");
                snapshots.lock().unwrap().push(snapshot)
            }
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

#[tokio::test]
async fn deferred_child_import_failures_match_ordinary_import_diagnostics() {
    crate::validation::deferred_types::with_session_for_test_async(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        async |type_checks| {
            for (identifier, reads, expected) in [
                (
                    Value::Concrete(ConcreteValue::String("".into())),
                    0,
                    "invalid provider identifier. Set import.id to the non-empty identifier used by the provider.",
                ),
                (
                    Value::Concrete(ConcreteValue::Int(42)),
                    0,
                    "did not resolve to a concrete string",
                ),
                (
                    Value::Deferred(DeferredValue::Unknown(
                        crate::resource::ApplyTimeUnknown::PendingReRead(
                            crate::resource::PendingReRead::not_found(),
                        ),
                    )),
                    0,
                    "did not resolve to a concrete string",
                ),
                (
                    Value::Concrete(ConcreteValue::String("missing-id".into())),
                    2,
                    "with id missing-id not found",
                ),
                (
                    Value::Deferred(DeferredValue::Secret(
                        crate::resource::SecretPayload::from_observation(Value::Concrete(
                            ConcreteValue::String("private-id".into()),
                        )),
                    )),
                    2,
                    "not found",
                ),
            ] {
                let resource = child(0);
                let id = resource.resolved_id();
                let provider = MockProvider::new();
                for _ in 0..reads {
                    provider.push_read(Ok(State::not_found(resource.id.clone())));
                }
                let boundary = crate::provider::ProviderBoundary::fixture(&provider);
                let mut display = None;
                let ImportOutcome::Failed(ordinary) = execute_import(
                    &id,
                    &identifier,
                    &boundary,
                    &ShutdownToken::running(),
                    |identifier| display = Some(identifier.to_owned()),
                )
                .await else {
                    panic!("ordinary import must fail");
                };
                let deferred = deferred_dispatch::execute_deferred_takeover(
                    &DeferredChildAction::Import { resource, identifier },
                    &ResolvedBindings::default(),
                    &HashMap::new(),
                    &boundary,
                    &ShutdownToken::running(),
                    type_checks,
                    |_| {},
                )
                .await.0
                .unwrap_err();
                let rendered = render_error_chain(&ordinary);
                assert_eq!(rendered, render_error_chain(&deferred));
                assert!(rendered.contains(expected), "{rendered}");
                assert!(!rendered.contains("private-id"));
                assert!(!display.as_deref().unwrap_or_default().contains("private-id"));
                assert_eq!(provider.calls().len(), reads);
                assert_eq!(display.is_some(), reads > 0);
            }
        },
    )
    .await;
}

#[tokio::test]
async fn deferred_child_import_provider_failure_matches_ordinary_and_keeps_cause() {
    let provider = MockProvider::new();
    for _ in 0..2 {
        provider.push_read(Err(ProviderError::api_error("lookup failed")));
    }
    let resource = child(0);
    let id = resource.resolved_id();
    let identifier = Value::Concrete(ConcreteValue::String("existing-id".into()));
    let boundary = crate::provider::ProviderBoundary::fixture(&provider);
    let ImportOutcome::Failed(ordinary) = execute_import(
        &id,
        &identifier,
        &boundary,
        &ShutdownToken::running(),
        |_| {},
    )
    .await
    else {
        panic!("ordinary import must fail");
    };
    let deferred = crate::validation::deferred_types::with_session_for_test_async(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        async |type_checks| {
            deferred_dispatch::execute_deferred_takeover(
                &DeferredChildAction::Import {
                    resource,
                    identifier,
                },
                &ResolvedBindings::default(),
                &HashMap::new(),
                &boundary,
                &ShutdownToken::running(),
                type_checks,
                |_| {},
            )
            .await
            .0
            .unwrap_err()
        },
    )
    .await;
    assert_eq!(ordinary.to_string(), deferred.to_string());
    let EffectFailureKind::Provider { error, .. } = ordinary else {
        panic!("import must retain the provider failure kind");
    };
    assert!(error.as_error().source().is_some());
    assert_eq!(provider.calls().len(), 2);
}

#[tokio::test]
async fn import_returns_snapshot_and_reports_display_before_read() {
    let provider = MockProvider::new();
    let id = child(0).resolved_id();
    let state =
        State::existing(id.clone().into_inner(), HashMap::new()).with_identifier("existing-id");
    provider.push_read(Ok(state.clone()));
    let outcome = execute_import(
        &id,
        &Value::Concrete(ConcreteValue::String("existing-id".into())),
        &crate::provider::ProviderBoundary::fixture(&provider),
        &ShutdownToken::running(),
        |identifier| {
            assert_eq!(identifier, "existing-id");
            assert!(provider.calls().is_empty());
        },
    )
    .await;
    let ImportOutcome::Imported(imported) = outcome else {
        panic!("expected imported snapshot: {outcome:?}");
    };
    crate::assert_differ_eq!(imported, state);
    assert_eq!(provider.calls(), [("read".into(), id.to_string())]);
}

#[tokio::test]
async fn import_shutdown_prevents_dispatch_and_progress_output() {
    for cleanup in [false, true] {
        let provider = MockProvider::new();
        let (trigger, shutdown) = shutdown_channel();
        trigger.request_graceful_shutdown();
        if cleanup {
            trigger.prioritize_cleanup();
        }
        let outcome = execute_import(
            &child(0).resolved_id(),
            &Value::Concrete(ConcreteValue::String("existing-id".into())),
            &crate::provider::ProviderBoundary::fixture(&provider),
            &shutdown,
            |_| panic!("interrupted import must not emit progress"),
        )
        .await;
        assert!(matches!(outcome, ImportOutcome::Interrupted));
        assert!(provider.calls().is_empty());
    }
}

#[tokio::test]
async fn import_in_flight_read_drains_until_cleanup_priority() {
    let (trigger, shutdown) = shutdown_channel();
    let id = child(0).resolved_id();
    let identifier = Value::Concrete(ConcreteValue::String("existing-id".into()));
    let boundary = crate::provider::ProviderBoundary::fixture(&PendingRefreshProvider);
    let mut read = Box::pin(execute_import(
        &id,
        &identifier,
        &boundary,
        &shutdown,
        |_| {},
    ));
    assert!(futures::poll!(&mut read).is_pending());
    trigger.request_graceful_shutdown();
    assert!(futures::poll!(&mut read).is_pending());
    trigger.prioritize_cleanup();
    assert!(matches!(read.await, ImportOutcome::Interrupted));
}

#[tokio::test]
async fn deferred_takeover_import_shutdown_preserves_ownership_and_checkpoints() {
    let mut cert = cert_state_for_deferred_replace_deadlock(managed_id("cert").as_inner());
    let Some(crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(options))) =
        cert.attributes.get_mut("domain_validation_options")
    else {
        panic!("certificate fixture must have iterable options");
    };
    options.push(options[0].clone());
    let mut bindings = ResolvedBindings::default();
    bindings.set_with_completeness(
        "cert",
        cert.attributes
            .iter()
            .map(|(key, value)| (key.clone(), value.to_value_at("fixture").unwrap()))
            .collect::<HashMap<_, _>>(),
        BindingValueSource::Upstream,
        BindingCompleteness::Complete,
    );
    let old = State::existing(managed_id("old").into_inner(), HashMap::new())
        .with_identifier("moved-from-id");
    let imported = State::existing(managed_id("already_imported").into_inner(), HashMap::new())
        .with_identifier("managed-import-id");
    let current = [cert, old, imported]
        .into_iter()
        .map(|state| {
            (
                state.id.clone(),
                crate::resource::Current::from_snapshot(state),
            )
        })
        .collect::<HashMap<_, _>>();
    // The producer has completed before this execution; only the takeovers run.
    let graph = crate::resolved_graph::resolve_expanded_graph(
        crate::parser::ExpandedParsedFile {
            upstream_states: vec![crate::parser::UpstreamState {
                binding: absolute_binding("cert"),
                source: "upstream".into(),
            }],
            ..Default::default()
        }
        .into(),
    )
    .unwrap();
    let (template, dependencies) = graph
        .compile_deferred_for(
            takeover_template("validation_records"),
            &crate::schema::SchemaRegistry::new(),
        )
        .unwrap();
    let mut plan = Plan::new();
    plan.add(Effect::DeferredCreate(
        crate::effect::DeferredCreatePayload::new(Box::new(template), dependencies),
    ));
    plan.add(state_operation(
        DeferredChildOperation::Import,
        child(0).resolved_id(),
    ));
    plan.add(state_operation(
        DeferredChildOperation::Move,
        child(1).resolved_id(),
    ));
    let schemas = managed_schemas();
    let checked = crate::input_rules::FinalizedPlan::new(plan)
        .check_inputs(&schemas, &current)
        .expect("pending takeover fixture plan");
    let checkpoints = Arc::new(Mutex::new(Vec::new()));
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: std::sync::Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked,
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: current.clone(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::new({
            let checkpoints = Arc::clone(&checkpoints);
            move |snapshot| {
                crate::test_utils::acknowledge_checkpoint(snapshot.as_ref())
                    .expect("fixture write contains create records");
                checkpoints.lock().unwrap().push(snapshot)
            }
        }),
    };
    let (trigger, shutdown) = shutdown_channel();
    let mut execution = Box::pin(execute_plan(
        &PendingRefreshProvider,
        input,
        &observer,
        shutdown,
    ));
    assert!(
        futures::poll!(&mut execution).is_pending(),
        "{:?}",
        observer.events()
    );
    assert!(
        observer
            .events()
            .iter()
            .any(|event| event == &format!("import_reading:{}:existing-id", child(0).id)),
        "{:?}",
        observer.events()
    );
    trigger.request_graceful_shutdown();
    assert!(futures::poll!(&mut execution).is_pending());
    trigger.prioritize_cleanup();
    let ExecutionOutcome::Cancelled(result) = execution.await else {
        panic!("cleanup-priority takeover must be cancelled");
    };
    let result = crate::test_utils::execution_result(result);
    assert_eq!(result.failure_count(), 0, "{:?}", observer.events());
    assert_eq!(result.success_count, 0);
    assert!(result.applied_states.is_empty());
    assert!(result.runtime_synthesized_resources.is_empty());
    crate::assert_differ_eq!(result.managed_current, current);
    assert!(
        observer
            .events()
            .iter()
            .any(|event| event.starts_with(&format!("skipped:{}:", child(0).id))),
        "the interrupted read must return Ok(None): {:?}",
        observer.events()
    );
    let checkpoints = checkpoints.lock().unwrap();
    assert!(!checkpoints.is_empty());
    for checkpoint in checkpoints.iter() {
        assert!(checkpoint.applied_states.is_empty());
        assert!(checkpoint.runtime_synthesized_resources.is_empty());
        crate::assert_differ_eq!(checkpoint.managed_current, current);
    }
}
