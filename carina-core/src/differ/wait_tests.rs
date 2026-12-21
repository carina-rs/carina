use super::*;
use crate::data_source_value::{DataSourceValue, DataSourceValues};
use crate::schema::{PatternAttributeSchema, PatternAttributeType, PatternResourceSchema};

enum WaitFixture {
    MovedCompletedRead,
    MovedDeferredRead,
    UnavailableSecret,
}

fn finish_wait_fixture(fixture: WaitFixture) -> Plan {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.resource")
            .attribute(
                PatternAttributeSchema::optional("status", PatternAttributeType::string()).build(),
            )
            .validate()
            .unwrap(),
    );
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = crate::parser::parse(
        r#"let cert = mock.test.resource { status = "ready" }
let cert_issued = wait cert { until = cert.status == "ready" }
let lookup = read mock.iam.Roles { name_regex = cert_issued.identifier }
"#,
        &context,
    )
    .unwrap()
    .into_expanded(&schemas, &context)
    .unwrap();
    let graph = crate::resolved_graph::resolve_expanded_graph(parsed.clone().into()).unwrap();
    let cert = graph
        .resolve_resource(parsed.resources[0].clone(), &schemas)
        .unwrap();
    let lookup = graph
        .resolve_data_source(parsed.data_sources[0].clone())
        .unwrap();
    let wait = graph
        .resolve_wait_binding(&parsed.wait_bindings[0])
        .unwrap();
    let (schemas, provider) =
        crate::provider::comparison_fixture_for_test(&schemas, std::iter::once(&cert.id));
    let values =
        DataSourceValues::from_data_sources(&parsed.data_sources, |source| match fixture {
            WaitFixture::MovedDeferredRead => DataSourceValue::deferred_to_apply(Vec::new()),
            WaitFixture::MovedCompletedRead | WaitFixture::UnavailableSecret => {
                DataSourceValue::read(State::existing(source.id.clone(), []))
            }
        });
    let observed = Value::Concrete(ConcreteValue::String("ready".into()));
    let status = match fixture {
        WaitFixture::UnavailableSecret => crate::value::redact_secrets_in_value(&Value::Deferred(
            crate::resource::DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(observed),
            ),
        ))
        .unwrap(),
        WaitFixture::MovedCompletedRead | WaitFixture::MovedDeferredRead => observed.to_snapshot(),
    };
    let state =
        State::existing(cert.id.clone(), [("status".into(), status)]).with_identifier("cert-id");
    let current_states = crate::resource::into_plan_input_current_map(
        HashMap::from([(cert.id.clone(), Current::from_snapshot(state))]),
        &schemas,
        std::slice::from_ref(cert.as_inner()),
    );
    let mut plan = Plan::new();
    plan.add(Effect::Read { resource: lookup });
    let pending = PendingWaitPlan {
        plan,
        wait_bindings: vec![wait],
        apply_inputs: values.apply_graph_inputs(),
        current_states,
        known_bindings: HashMap::new(),
    };
    pending
        .finish(&schemas, &provider, |plan| match fixture {
            WaitFixture::MovedCompletedRead | WaitFixture::MovedDeferredRead => {
                plan.add(Effect::Move {
                    from: ResolvedResourceId::with_provider_identity(
                        "mock",
                        "test.resource",
                        "old_cert",
                        None,
                    ),
                    to: cert.resolved_id(),
                    origin: None,
                })
            }
            WaitFixture::UnavailableSecret => {}
        })
        .unwrap()
        .0
}

#[test]
fn wait_omitted_for_moved_target_with_completed_reader() {
    let plan = finish_wait_fixture(WaitFixture::MovedCompletedRead);
    assert!(
        !plan.has_errors(),
        "a state-only move must not reject a completed wait reader: {plan:?}"
    );
    assert!(!plan.effects().iter().any(Effect::is_wait), "{plan:?}");
    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Move { .. })),
        "{plan:?}"
    );
}

#[test]
fn satisfied_wait_elided_for_moved_target_with_deferred_reader() {
    let plan = finish_wait_fixture(WaitFixture::MovedDeferredRead);
    assert!(!plan.has_errors(), "{plan:?}");
    assert!(
        !plan.effects().iter().any(Effect::is_wait),
        "a satisfied wait on a moved-only target has no work: {plan:?}"
    );
    assert_eq!(plan.satisfied_waits().len(), 1, "{plan:?}");
}

#[test]
fn unavailable_wait_secret_is_the_only_plan_error() {
    let plan = finish_wait_fixture(WaitFixture::UnavailableSecret);
    assert!(
        matches!(
            plan.errors(),
            [PlanError {
                kind: PlanErrorKind::UnavailableSecret(_),
                ..
            }]
        ),
        "wait evaluation must report only its typed secret error: {:?}",
        plan.errors()
    );
}

#[derive(Clone, Copy, Debug)]
enum WaitDependencyChange {
    Replace,
    CreateBeforeDestroy,
    Update,
    Move,
    DeferredReplace,
}

#[derive(Clone, Copy)]
enum WaitReaderChange {
    Unchanged,
    Create,
    CreateAndCompletedRead,
    Update,
    UpdateWithoutPriorDependency,
    UpdateAndCompletedRead,
    UpdateWithValuePrior,
    UpdateWithUnrecordedPrior,
}

fn wait_dependency_plan(
    change: WaitDependencyChange,
    reader: WaitReaderChange,
) -> (Plan, ApplyGraphInputs, Vec<ResolvedResourceId>) {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.resource")
            .with_coexisting_replacement()
            .attribute(
                PatternAttributeSchema::optional("status", PatternAttributeType::string()).build(),
            )
            .validate()
            .unwrap(),
    );
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = crate::parser::parse(
        r#"let v = mock.test.resource { status = "next" }
let r = mock.test.resource { status = "ready" }
let ready = wait r { until = r.status == "ready"  depends_on = [v] }
let e = mock.test.resource { status = ready.status }
let lookup = read mock.iam.Roles { name_regex = ready.identifier }
"#,
        &context,
    )
    .unwrap()
    .into_expanded(&schemas, &context)
    .unwrap();
    let graph = crate::resolved_graph::resolve_expanded_graph(parsed.clone().into()).unwrap();
    let resources: Vec<_> = parsed
        .resources
        .iter()
        .cloned()
        .map(|resource| graph.resolve_resource(resource, &schemas).unwrap())
        .collect();
    let v = &resources[0];
    let r = &resources[1];
    let mut wait = graph
        .resolve_wait_binding(&parsed.wait_bindings[0])
        .unwrap();
    let (schemas, provider) = crate::provider::comparison_fixture_for_test(
        &schemas,
        resources.iter().map(|resource| &resource.id),
    );
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([(
            r.id.clone(),
            Current::from_snapshot(
                State::existing(
                    r.id.clone(),
                    [(
                        "status".into(),
                        Value::Concrete(ConcreteValue::String("ready".into())).to_snapshot(),
                    )],
                )
                .with_identifier("r-id"),
            ),
        )]),
        &schemas,
        std::slice::from_ref(r.as_inner()),
    );
    let values = DataSourceValues::from_data_sources(&parsed.data_sources, |source| {
        DataSourceValue::read(State::existing(source.id.clone(), []))
    });
    let apply_inputs = values.apply_graph_inputs();
    let mut known_ids: Vec<_> = resources
        .iter()
        .map(ResolvedResource::resolved_id)
        .collect();
    let delete = DeferredReplaceDelete {
        id: v.resolved_id(),
        identifier: crate::provider::AppliedIdentifier::new("v-id").unwrap(),
        generation: EffectGeneration::Current,
        previous_attributes: Default::default(),
        directives: Default::default(),
        binding: v.binding.clone(),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    };
    let mut plan = Plan::new();
    match change {
        WaitDependencyChange::Replace | WaitDependencyChange::CreateBeforeDestroy => {
            let mut target = v.as_inner().clone();
            target.directives.create_before_destroy =
                matches!(change, WaitDependencyChange::CreateBeforeDestroy);
            plan.add_replacement(ReplacementGroup {
                replacement: resolve_replacement(
                    ReplacementRequest::new(
                        v.clone().replace_inner(target),
                        NonEmptyDeletes::try_new(vec![delete]).unwrap(),
                    ),
                    &schemas,
                )
                .unwrap(),
                changed_create_only: ChangedCreateOnly::new(vec!["status".into()]).unwrap(),
                cascade_ref_hints: Vec::new(),
                consumer_updates: Default::default(),
            });
        }
        WaitDependencyChange::Update => plan.add(Effect::Update {
            from: Box::new(State::existing(v.id.clone(), []).with_identifier("v-id")),
            identifier: crate::provider::AppliedIdentifier::new("v-id").unwrap(),
            to: v.clone(),
            changed_attributes: vec!["status".into()],
        }),
        WaitDependencyChange::Move => plan.add(Effect::Move {
            from: ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "old_v",
                None,
            ),
            to: v.resolved_id(),
            origin: None,
        }),
        WaitDependencyChange::DeferredReplace => {
            let template: crate::parser::DeferredForExpression =
                crate::parser::DeferredForExpression::new(
                    None,
                    1,
                    "for (_, item) in parent.items".into(),
                    crate::parser::DeferredForTarget::bound(
                        crate::resource::absolute_binding_address_for_test("children"),
                    )
                    .unwrap(),
                    Value::root_resource_ref("parent", "items", vec![]),
                    crate::parser::ForBinding::Indexed("_".into(), "item".into()),
                    Resource::with_provider("mock", "test.resource", "children", None)
                        .with_attribute(
                            "status",
                            Value::Deferred(crate::resource::DeferredValue::Placeholder(
                                crate::resource::LoopSlot::Value,
                            )),
                        ),
                );
            let DeferredCreatePayload {
                template,
                dependency_template,
                takeovers: _,
            } = crate::test_support::compiled_loop(Box::new(template));
            known_ids.extend(dependency_template.dependencies().iter().cloned());
            let effect = Effect::DeferredReplace(Box::new(DeferredReplacePayload::new(
                NonEmptyDeletes::try_new(vec![delete]).unwrap(),
                template,
                dependency_template,
            )));
            wait.explicit_dependencies = std::iter::once(effect.scheduler_id()).collect();
            plan.add(effect);
        }
    }
    match reader {
        WaitReaderChange::Unchanged => {}
        WaitReaderChange::Create | WaitReaderChange::CreateAndCompletedRead => {
            plan.add(Effect::Create(resources[2].clone()));
        }
        WaitReaderChange::Update
        | WaitReaderChange::UpdateWithoutPriorDependency
        | WaitReaderChange::UpdateAndCompletedRead
        | WaitReaderChange::UpdateWithValuePrior
        | WaitReaderChange::UpdateWithUnrecordedPrior => {
            let e = &resources[2];
            let mut previous = State::existing(e.id.clone(), []).with_identifier("e-id");
            if !matches!(reader, WaitReaderChange::UpdateWithoutPriorDependency) {
                let dependencies = match reader {
                    WaitReaderChange::UpdateWithValuePrior => {
                        crate::resource::StateDestroyDependencies::from_graph_projection(
                            [v.resolved_id()],
                            crate::resource::StateDependencyKind::Value,
                        )
                    }
                    WaitReaderChange::UpdateWithUnrecordedPrior => {
                        crate::resource::StateDestroyDependencies::decode_persisted(
                            [v.resolved_id()].into_iter().collect(),
                        )
                        .unwrap()
                    }
                    _ => e.state_value_destroy_dependencies().clone(),
                };
                previous = previous.with_dependency_bindings(dependencies);
            }
            plan.add(Effect::Update {
                from: Box::new(previous),
                identifier: crate::provider::AppliedIdentifier::new("e-id").unwrap(),
                to: e.clone(),
                changed_attributes: vec!["status".into()],
            });
        }
    }
    if matches!(
        reader,
        WaitReaderChange::CreateAndCompletedRead | WaitReaderChange::UpdateAndCompletedRead
    ) {
        plan.add(Effect::Read {
            resource: graph
                .resolve_data_source(parsed.data_sources[0].clone())
                .unwrap(),
        });
    }
    block_deletes_on_prior_consumer_updates(&mut plan, &HashMap::new());
    let plan = PendingWaitPlan {
        plan,
        wait_bindings: vec![wait],
        apply_inputs: apply_inputs.clone(),
        current_states: current,
        known_bindings: HashMap::new(),
    }
    .finish(&schemas, &provider, |_| {})
    .unwrap()
    .0;
    (plan, apply_inputs, known_ids)
}

fn assert_wait_depends_on_remote_change(change: WaitDependencyChange) {
    let (plan, timing, known) = wait_dependency_plan(change, WaitReaderChange::Create);
    assert!(!plan.has_errors(), "{change:?}: {plan:?}");
    let wait = plan
        .effects()
        .iter()
        .position(Effect::is_wait)
        .unwrap_or_else(|| {
            panic!("a remote depends_on change must rerun a gated wait ({change:?}): {plan:?}")
        });
    let dependency = plan.effects().iter().position(|effect| matches!(effect,
            Effect::Create(resource) | Effect::Update { to: resource, .. } if resource.identity_str() == "v"
        ) || matches!(effect, Effect::DeferredReplace(_))).unwrap();
    let reader = plan
        .effects()
        .iter()
        .position(
            |effect| matches!(effect, Effect::Create(resource) if resource.identity_str() == "e"),
        )
        .unwrap();
    let analysis = plan.dependency_analysis(known.iter(), &timing).unwrap();
    assert!(
        analysis.deps_of(wait).unwrap().contains(&dependency),
        "the wait must depend on the replacement create/update/expansion: {analysis:?}"
    );
    assert!(
        analysis.deps_of(reader).unwrap().contains(&wait),
        "the reader must depend on the wait: {analysis:?}"
    );
}

#[test]
fn wait_depends_on_replacement_reruns_satisfied_wait() {
    assert_wait_depends_on_remote_change(WaitDependencyChange::Replace);
}

#[test]
fn wait_depends_on_update_reruns_satisfied_wait() {
    assert_wait_depends_on_remote_change(WaitDependencyChange::Update);
}

#[test]
fn wait_depends_on_deferred_replacement_reruns_satisfied_wait() {
    assert_wait_depends_on_remote_change(WaitDependencyChange::DeferredReplace);
}

#[test]
fn wait_depends_on_changes_without_pending_reader_remain_omitted() {
    let (plan, _, _) =
        wait_dependency_plan(WaitDependencyChange::Replace, WaitReaderChange::Unchanged);
    assert!(!plan.has_errors(), "{plan:?}");
    assert!(
        !plan.effects().iter().any(Effect::is_wait),
        "#3101: {plan:?}"
    );
    assert!(plan.satisfied_waits().is_empty(), "{plan:?}");
}

#[test]
fn wait_depends_on_move_does_not_rerun_satisfied_wait() {
    let (plan, _, _) = wait_dependency_plan(WaitDependencyChange::Move, WaitReaderChange::Create);
    assert!(!plan.has_errors(), "{plan:?}");
    assert!(!plan.effects().iter().any(Effect::is_wait), "{plan:?}");
    assert_eq!(plan.satisfied_waits().len(), 1, "{plan:?}");
}

#[test]
fn wait_depends_on_work_with_completed_read_is_replanned_by_the_read_loop() {
    for (change, reader) in [
        (
            WaitDependencyChange::Update,
            WaitReaderChange::CreateAndCompletedRead,
        ),
        (
            WaitDependencyChange::Replace,
            WaitReaderChange::UpdateAndCompletedRead,
        ),
    ] {
        let (plan, _, _) = wait_dependency_plan(change, reader);
        assert!(!plan.has_errors(), "{plan:?}");
        assert!(plan.effects().iter().any(Effect::is_wait), "{plan:?}");
    }
}

#[test]
fn wait_depends_on_prior_order_only_consumer_uses_desired_destroy_closure() {
    let (plan, timing, known) =
        wait_dependency_plan(WaitDependencyChange::Replace, WaitReaderChange::Update);
    assert!(!plan.has_errors(), "{plan:?}");
    let index = |predicate: fn(&Effect) -> bool| plan.effects().iter().position(predicate).unwrap();
    let delete = index(|e| matches!(e, Effect::Delete { .. }));
    let create = index(|e| matches!(e, Effect::Create(r) if r.identity_str() == "v"));
    let wait = index(Effect::is_wait);
    let reader = index(|e| matches!(e, Effect::Update { to, .. } if to.identity_str() == "e"));
    let analysis = plan.dependency_analysis(known.iter(), &timing).unwrap();
    assert!(
        analysis.deps_of(create).unwrap().contains(&delete),
        "{analysis:?}"
    );
    assert!(
        analysis.deps_of(wait).unwrap().contains(&create),
        "{analysis:?}"
    );
    assert!(
        analysis.deps_of(reader).unwrap().contains(&wait),
        "{analysis:?}"
    );
    assert!(
        !analysis.deps_of(delete).unwrap().contains(&reader),
        "{analysis:?}"
    );
}

#[test]
fn wait_depends_on_prior_edges_are_classified_by_source() {
    use crate::resource::{
        PersistedDestroyDependencies, StateDependencyKind, StateDestroyDependencies,
    };

    let target = ResolvedResourceId::with_provider_identity("mock", "test.resource", "v", None);
    let consumer = ResolvedResourceId::with_provider_identity("mock", "test.resource", "e", None);
    for kind in [
        None,
        Some(StateDependencyKind::OrderOnlyThroughWait),
        Some(StateDependencyKind::Value),
        Some(StateDependencyKind::NotRecorded),
    ] {
        for explicit in [false, true] {
            for through_wait in [false, true] {
                let (mut plan, _, _) = wait_dependency_plan(
                    WaitDependencyChange::Replace,
                    WaitReaderChange::UpdateWithoutPriorDependency,
                );
                for effect in plan.effects_mut() {
                    if let Effect::Update { from, to, .. } = effect {
                        if let Some(kind) = kind {
                            from.dependency_bindings =
                                StateDestroyDependencies::from_graph_projection(
                                    [target.clone()],
                                    kind,
                                );
                        }
                        if !through_wait {
                            *to = ResolvedResource::collect_resolved([Resource::with_provider(
                                "mock",
                                "test.resource",
                                "e",
                                None,
                            )
                            .with_root_binding("e")
                            .with_attribute(
                                "status",
                                Value::Concrete(ConcreteValue::String("literal".into())),
                            )])
                            .unwrap()
                            .remove(0);
                        }
                    }
                }
                let prior_directives = if explicit {
                    HashMap::from([(
                        consumer.clone().into_inner(),
                        PersistedDirectives::from_resolved(
                            &Directives::default(),
                            PersistedDestroyDependencies::from_graph_projection([target.clone()]),
                        ),
                    )])
                } else {
                    HashMap::new()
                };
                block_deletes_on_prior_consumer_updates(&mut plan, &prior_directives);
                let expected = match kind {
                    Some(StateDependencyKind::Value) => Some(PriorConsumerUpdateBlock::PriorValue),
                    Some(StateDependencyKind::NotRecorded) if through_wait => {
                        Some(PriorConsumerUpdateBlock::PriorNotRecorded)
                    }
                    Some(StateDependencyKind::NotRecorded) => {
                        Some(PriorConsumerUpdateBlock::DependencyRemoved)
                    }
                    Some(StateDependencyKind::OrderOnlyThroughWait) | None
                        if !through_wait && (kind.is_some() || explicit) =>
                    {
                        Some(PriorConsumerUpdateBlock::DependencyRemoved)
                    }
                    _ => None,
                };
                assert_eq!(
                    plan.prior_consumer_update_blocks
                        .get(&(target.clone(), consumer.clone()))
                        .copied(),
                    expected,
                    "kind={kind:?}, explicit={explicit}, through_wait={through_wait}"
                );
                let blocked = plan.effects().iter().any(|effect| {
                    matches!(effect,
                    Effect::Delete { blocked_by_updates, .. }
                        if blocked_by_updates.contains(&consumer))
                });
                assert_eq!(
                    blocked,
                    expected.is_some(),
                    "kind={kind:?}, explicit={explicit}, through_wait={through_wait}"
                );
            }
        }
    }
}

#[test]
fn wait_depends_on_prior_value_and_not_recorded_keep_consumer_block() {
    for (reader, expected_cause) in [
        (
            WaitReaderChange::UpdateWithValuePrior,
            PriorConsumerUpdateBlock::PriorValue,
        ),
        (
            WaitReaderChange::UpdateWithUnrecordedPrior,
            PriorConsumerUpdateBlock::PriorNotRecorded,
        ),
    ] {
        let (plan, _, _) = wait_dependency_plan(WaitDependencyChange::Replace, reader);
        assert!(
            plan.effects().iter().any(|effect| matches!(effect,
            Effect::Delete { blocked_by_updates, .. } if !blocked_by_updates.is_empty())),
            "{plan:?}"
        );
        assert_eq!(
            plan.prior_consumer_update_blocks,
            BTreeMap::from([(
                (
                    ResolvedResourceId::with_provider_identity("mock", "test.resource", "v", None),
                    ResolvedResourceId::with_provider_identity("mock", "test.resource", "e", None),
                ),
                expected_cause,
            )]),
        );
    }
}

#[test]
fn wait_depends_on_create_before_destroy_with_prior_reader_update() {
    let (plan, timing, known) = wait_dependency_plan(
        WaitDependencyChange::CreateBeforeDestroy,
        WaitReaderChange::Update,
    );
    assert!(!plan.has_errors(), "{plan:?}");
    let index = |predicate: fn(&Effect) -> bool| plan.effects().iter().position(predicate).unwrap();
    let create = index(|effect| matches!(effect, Effect::Create(to) if to.identity_str() == "v"));
    let wait = index(Effect::is_wait);
    let reader =
        index(|effect| matches!(effect, Effect::Update { to, .. } if to.identity_str() == "e"));
    let delete = index(|effect| matches!(effect, Effect::Delete { .. }));
    let analysis = plan.dependency_analysis(known.iter(), &timing).unwrap();
    assert!(
        analysis.deps_of(wait).unwrap().contains(&create),
        "{analysis:?}"
    );
    assert!(
        analysis.deps_of(reader).unwrap().contains(&wait),
        "{analysis:?}"
    );
    assert!(
        analysis.deps_of(delete).unwrap().contains(&reader),
        "{analysis:?}"
    );
    assert!(
        !analysis.deps_of(create).unwrap().contains(&delete),
        "{analysis:?}"
    );
}

#[test]
fn wait_depends_on_delete_first_without_prior_reader_blocker_reruns() {
    let (plan, _, _) = wait_dependency_plan(
        WaitDependencyChange::Replace,
        WaitReaderChange::UpdateWithoutPriorDependency,
    );
    assert!(!plan.has_errors(), "{plan:?}");
    assert!(
        plan.effects().iter().any(Effect::is_wait),
        "a replacement and reader update alone do not constitute the cycle: {plan:?}"
    );
    assert!(plan.effects().iter().any(|effect| matches!(effect, Effect::Delete { blocked_by_updates, .. } if blocked_by_updates.is_empty())), "{plan:?}");
}
