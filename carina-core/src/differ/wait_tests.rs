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
                plan.add(Effect::Move(crate::effect::MoveEdge::for_test(
                    ResolvedResourceId::with_provider_identity(
                        "mock",
                        "test.resource",
                        "old_cert",
                        None,
                    ),
                    cert.resolved_id(),
                    None,
                )))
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
            .any(|effect| matches!(effect, Effect::Move(_))),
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
        WaitDependencyChange::Move => plan.add(Effect::Move(crate::effect::MoveEdge::for_test(
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "old_v", None),
            v.resolved_id(),
            None,
        ))),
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
                        crate::resource::PersistedDestroyDependencies::decode_persisted(
                            [v.resolved_id()].into_iter().collect(),
                        )
                        .map(crate::resource::StateDestroyDependencies::without_recorded_kinds)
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
    block_deletes_on_prior_consumer_updates(
        &mut plan,
        &HashMap::new(),
        std::slice::from_ref(&wait),
        &std::iter::empty().collect(),
    );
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
        PersistedDestroyDependencies, StateDependencyKind as Kind, StateDestroyDependencies,
    };
    use PriorConsumerUpdateBlock::{
        DependencyRemoved, PriorNotRecorded, PriorValue, PriorValueNowThroughWait,
    };

    #[derive(Debug)]
    enum DesiredDependency {
        Direct,
        ThroughWait,
        Absent,
    }
    use DesiredDependency::{Absent, Direct, ThroughWait};

    let target = ResolvedResourceId::with_provider_identity("mock", "test.resource", "v", None);
    let consumer = ResolvedResourceId::with_provider_identity("mock", "test.resource", "e", None);
    let through_wait = || PriorValueNowThroughWait {
        waits: [crate::resource::absolute_binding_address_for_test("ready")]
            .into_iter()
            .collect(),
    };
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = crate::parser::parse(
        "let v = mock.test.resource {}\nlet r = mock.test.resource { status = 'ready' }\nlet ready = wait r { until = r.status == 'ready' depends_on = [v] }",
        &context,
    )
    .unwrap()
    .into_expanded(&SchemaRegistry::new(), &context)
    .unwrap();
    let graph = crate::resolved_graph::resolve_expanded_graph(parsed.clone().into()).unwrap();
    let wait = graph
        .resolve_wait_binding(&parsed.wait_bindings[0])
        .unwrap();
    // Prior value kind, prior explicit depends_on, desired dependency, expected block.
    for (kind, explicit, desired, expected) in [
        (None, false, Direct, None),
        (None, false, ThroughWait, None),
        (None, false, Absent, None),
        (None, true, Direct, None),
        (None, true, ThroughWait, None),
        (None, true, Absent, Some(DependencyRemoved)),
        (Some(Kind::Value), false, Direct, None),
        (Some(Kind::Value), false, ThroughWait, Some(through_wait())),
        (Some(Kind::Value), false, Absent, Some(PriorValue)),
        (Some(Kind::Value), true, Direct, None),
        (Some(Kind::Value), true, ThroughWait, Some(through_wait())),
        (Some(Kind::Value), true, Absent, Some(PriorValue)),
        (Some(Kind::NotRecorded), false, Direct, None),
        (
            Some(Kind::NotRecorded),
            false,
            ThroughWait,
            Some(PriorNotRecorded),
        ),
        (
            Some(Kind::NotRecorded),
            false,
            Absent,
            Some(DependencyRemoved),
        ),
        (Some(Kind::NotRecorded), true, Direct, None),
        (
            Some(Kind::NotRecorded),
            true,
            ThroughWait,
            Some(PriorNotRecorded),
        ),
        (
            Some(Kind::NotRecorded),
            true,
            Absent,
            Some(DependencyRemoved),
        ),
        (Some(Kind::OrderOnlyThroughWait), false, Direct, None),
        (Some(Kind::OrderOnlyThroughWait), false, ThroughWait, None),
        (
            Some(Kind::OrderOnlyThroughWait),
            false,
            Absent,
            Some(DependencyRemoved),
        ),
        (Some(Kind::OrderOnlyThroughWait), true, Direct, None),
        (Some(Kind::OrderOnlyThroughWait), true, ThroughWait, None),
        (
            Some(Kind::OrderOnlyThroughWait),
            true,
            Absent,
            Some(DependencyRemoved),
        ),
    ] {
        let (mut plan, _, _) = wait_dependency_plan(
            WaitDependencyChange::Replace,
            WaitReaderChange::UpdateWithoutPriorDependency,
        );
        for effect in plan.effects_mut() {
            if let Effect::Update { from, to, .. } = effect {
                if let Some(kind) = kind {
                    from.dependency_bindings =
                        StateDestroyDependencies::from_graph_projection([target.clone()], kind)
                            .into();
                }
                let status = match desired {
                    Direct => Some(Value::root_resource_ref("v", "status", vec![])),
                    ThroughWait => None,
                    Absent => Some(Value::Concrete(ConcreteValue::String("literal".into()))),
                };
                if let Some(status) = status {
                    *to = ResolvedResource::collect_resolved([
                        Resource::with_provider("mock", "test.resource", "v", None)
                            .with_root_binding("v"),
                        Resource::with_provider("mock", "test.resource", "e", None)
                            .with_root_binding("e")
                            .with_attribute("status", status),
                    ])
                    .unwrap()
                    .remove(1);
                }
            }
        }
        let prior_directives = if explicit {
            HashMap::from([(
                consumer.clone().into_inner(),
                PersistedDirectives::from_resolved(
                    &Directives::default(),
                    PersistedDestroyDependencies::from_test_dependencies([target.clone()]),
                ),
            )])
        } else {
            HashMap::new()
        };
        block_deletes_on_prior_consumer_updates(
            &mut plan,
            &prior_directives,
            std::slice::from_ref(&wait),
            &std::iter::empty().collect(),
        );
        assert_eq!(
            plan.prior_consumer_update_blocks
                .get(&(target.clone(), consumer.clone()))
                .cloned(),
            expected,
            "kind={kind:?}, explicit={explicit}, desired={desired:?}"
        );
        let blocked = plan.effects().iter().any(|effect| {
            matches!(effect,
            Effect::Delete { blocked_by_updates, .. }
                if blocked_by_updates.contains(&consumer))
        });
        assert_eq!(
            blocked,
            expected.is_some(),
            "kind={kind:?}, explicit={explicit}, desired={desired:?}"
        );
    }
}

#[test]
fn prior_consumers_block_deposed_deletes_even_with_the_same_desired_address() {
    use crate::resource::{DeposedKey, StateDependencyKind as Kind, StateDestroyDependencies};

    let resources = ResolvedResource::collect_resolved([
        Resource::with_provider("mock", "test.resource", "a", None).with_root_binding("a"),
        Resource::with_provider("mock", "test.resource", "d", None)
            .with_root_binding("d")
            .with_attribute(
                "comment",
                Value::root_resource_ref("a", "identifier", vec![]),
            ),
    ])
    .unwrap();
    let (target, consumer) = (&resources[0], &resources[1]);
    for generation in [
        EffectGeneration::Current,
        EffectGeneration::Deposed(DeposedKey::new_unique()),
    ] {
        use PriorConsumerUpdateBlock::{DependencyRemoved, PriorValue};
        for (kind, explicit, expected) in [
            (Some(Kind::Value), false, Some(PriorValue)),
            (Some(Kind::Value), true, Some(PriorValue)),
            (Some(Kind::NotRecorded), false, Some(DependencyRemoved)),
            (Some(Kind::NotRecorded), true, Some(DependencyRemoved)),
            (None, true, Some(DependencyRemoved)),
            (
                Some(Kind::OrderOnlyThroughWait),
                false,
                Some(DependencyRemoved),
            ),
            (
                Some(Kind::OrderOnlyThroughWait),
                true,
                Some(DependencyRemoved),
            ),
            (None, false, None),
        ] {
            let mut prior = State::existing(consumer.id.clone(), []).with_identifier("d-id");
            if let Some(kind) = kind {
                prior.dependency_bindings =
                    StateDestroyDependencies::from_graph_projection([target.resolved_id()], kind)
                        .into();
            }
            let mut plan = Plan::new();
            plan.add(Effect::Delete {
                id: target.resolved_id(),
                identifier: crate::effect::fixture_applied_identifier("a-old"),
                generation: generation.clone(),
                directives: Directives::default(),
                binding: target.binding.clone(),
                dependencies: Default::default(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            });
            plan.add(Effect::Update {
                from: Box::new(prior),
                identifier: crate::effect::fixture_applied_identifier("d-id"),
                to: consumer.clone(),
                changed_attributes: vec!["comment".into()],
            });
            let directives = if explicit {
                HashMap::from([(
                    consumer.id.clone(),
                    PersistedDirectives::from_resolved(
                        &Directives::default(),
                        StateDestroyDependencies::from_graph_projection(
                            [target.resolved_id()],
                            Kind::Value,
                        )
                        .to_persisted(),
                    ),
                )])
            } else {
                HashMap::new()
            };
            block_deletes_on_prior_consumer_updates(
                &mut plan,
                &directives,
                &[],
                &std::iter::empty().collect(),
            );
            let expected = expected.filter(|_| !generation.is_current());
            let Effect::Delete {
                blocked_by_updates, ..
            } = &plan.effects()[0]
            else {
                unreachable!()
            };
            assert_eq!(
                blocked_by_updates.contains(&consumer.resolved_id()),
                expected.is_some()
            );
            assert_eq!(
                plan.prior_consumer_update_blocks
                    .get(&(target.resolved_id(), consumer.resolved_id()))
                    .cloned(),
                expected
            );
            let deps = plan
                .dependency_analysis_for_test([target.resolved_id()].iter())
                .unwrap()
                .into_deps_of();
            assert_eq!(deps[&0].contains(&1), expected.is_some());
            assert!(!(deps[&0].contains(&1) && deps[&1].contains(&0)));
        }
    }
}

#[test]
fn wait_depends_on_prior_value_and_not_recorded_keep_consumer_block() {
    for (reader, expected_cause) in [
        (
            WaitReaderChange::UpdateWithValuePrior,
            PriorConsumerUpdateBlock::PriorValueNowThroughWait {
                waits: [crate::resource::absolute_binding_address_for_test("ready")]
                    .into_iter()
                    .collect(),
            },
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

#[test]
fn prior_consumer_delete_blockers_are_invariant_under_moves() {
    use crate::effect::MoveEdge;
    use crate::resource::{DeposedKey, StateDependencyKind as Kind, StateDestroyDependencies};

    for instance in [None, Some("west")] {
        let id = |name| {
            ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                name,
                instance.map(str::to_owned),
            )
        };
        let (source, target, consumer) = (id("a"), id("m"), id("d"));
        let edge = MoveEdge::for_test(
            ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "a",
                Some("east".into()),
            ),
            ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "m",
                Some("east".into()),
            ),
            None,
        );
        let projection = MoveProjection::from(std::slice::from_ref(&edge));
        let no_moves: MoveProjection = std::iter::empty().collect();
        for generation in [
            EffectGeneration::Current,
            EffectGeneration::Deposed(DeposedKey::new_unique()),
        ] {
            for desired_keeps_target in [false, true] {
                for explicit in [false, true] {
                    for kind in [
                        None,
                        Some(Kind::Value),
                        Some(Kind::OrderOnlyThroughWait),
                        Some(Kind::NotRecorded),
                    ] {
                        let desired = ResolvedResource::from_resolved_parts(
                            Resource::from_id(consumer.as_inner().clone())
                                .with_dependency_phase(()),
                            if desired_keeps_target {
                                [target.clone()].into_iter().collect()
                            } else {
                                Default::default()
                            },
                            Default::default(),
                        )
                        .with_persisted_destroy_dependencies(
                            if desired_keeps_target {
                                StateDestroyDependencies::from_graph_projection(
                                    [target.clone()],
                                    Kind::Value,
                                )
                            } else {
                                Default::default()
                            },
                            Default::default(),
                        );
                        let mut results = Vec::new();
                        for renamed in [false, true] {
                            let recorded_target = if renamed { &source } else { &target };
                            let delete_id = if renamed && !generation.is_current() {
                                &source
                            } else {
                                &target
                            };
                            let mut prior = State::existing(consumer.as_inner().clone(), [])
                                .with_identifier("d-id");
                            if let Some(kind) = kind {
                                prior.dependency_bindings =
                                    StateDestroyDependencies::from_graph_projection(
                                        [recorded_target.clone()],
                                        kind,
                                    )
                                    .into();
                            }
                            let directives = if explicit {
                                HashMap::from([(
                                    consumer.as_inner().clone(),
                                    PersistedDirectives::from_resolved(
                                        &Directives::default(),
                                        StateDestroyDependencies::from_graph_projection(
                                            [recorded_target.clone()],
                                            Kind::Value,
                                        )
                                        .to_persisted(),
                                    ),
                                )])
                            } else {
                                HashMap::new()
                            };
                            let mut plan = Plan::new();
                            plan.add(Effect::Delete {
                                id: delete_id.clone(),
                                identifier: crate::effect::fixture_applied_identifier("a-old"),
                                generation: generation.clone(),
                                directives: Default::default(),
                                binding: None,
                                dependencies: Default::default(),
                                explicit_dependencies: Default::default(),
                                blocked_by_updates: Default::default(),
                            });
                            plan.add(Effect::Update {
                                from: Box::new(prior),
                                identifier: crate::effect::fixture_applied_identifier("d-id"),
                                to: desired.clone(),
                                changed_attributes: vec!["comment".into()],
                            });
                            block_deletes_on_prior_consumer_updates(
                                &mut plan,
                                &directives,
                                &[],
                                if renamed { &projection } else { &no_moves },
                            );
                            let Effect::Delete {
                                id,
                                blocked_by_updates,
                                ..
                            } = &plan.effects()[0]
                            else {
                                unreachable!()
                            };
                            assert_eq!(id, delete_id);
                            let cause = plan
                                .prior_consumer_update_blocks
                                .get(&(delete_id.clone(), consumer.clone()))
                                .cloned();
                            assert_eq!(blocked_by_updates.contains(&consumer), cause.is_some());
                            results.push((blocked_by_updates.clone(), cause));
                        }
                        let expected = if (generation.is_current() && desired_keeps_target)
                            || (kind.is_none() && !explicit)
                        {
                            None
                        } else if kind == Some(Kind::Value) {
                            Some(PriorConsumerUpdateBlock::PriorValue)
                        } else {
                            Some(PriorConsumerUpdateBlock::DependencyRemoved)
                        };
                        assert_eq!(results[0].1, expected);
                        assert_eq!(
                            results[0], results[1],
                            "instance={instance:?}, generation={generation:?}, keeps={desired_keeps_target}, explicit={explicit}, kind={kind:?}"
                        );
                    }
                }
            }
        }
    }
}
