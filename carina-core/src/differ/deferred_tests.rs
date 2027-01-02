use super::*;
use crate::parser::parse;
use crate::resource::ResourceIdentity;
use crate::resource::absolute_binding_address_for_test as absolute_binding;

fn test_identity(value: &str) -> ResourceIdentity {
    ResourceIdentity::new(value)
}
fn fixture_applied_identifier(value: impl Into<String>) -> crate::provider::AppliedIdentifier {
    crate::provider::AppliedIdentifier::new(value).unwrap()
}

#[test]
fn wait_emitted_when_only_reader_is_a_deferred_create() {
    use crate::schema::{PatternAttributeSchema, PatternAttributeType, PatternResourceSchema};

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.resource")
            .attribute(
                PatternAttributeSchema::optional("comment", PatternAttributeType::string()).build(),
            )
            .validate()
            .unwrap(),
    );
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.deferred_source")
            .attribute(
                PatternAttributeSchema::provider_populated(
                    "generated_strings",
                    PatternAttributeType::list(PatternAttributeType::string()),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = parse(
        r#"let producer = mock.test.deferred_source { name = "p" }
let r = mock.test.resource { name = "a"  comment = "ready" }
let ready = wait r { until = r.comment == "ready" }
let rs = for x in producer.generated_strings {
  mock.test.resource { name = x  comment = ready.identifier }
}
"#,
        &context,
    )
    .unwrap()
    .into_expanded(&schemas, &context)
    .unwrap();
    let graph = crate::resolved_graph::resolve_expanded_graph(parsed.clone().into()).unwrap();
    let managed = parsed
        .resources
        .iter()
        .cloned()
        .map(|resource| graph.resolve_resource(resource, &schemas))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let waits = parsed
        .wait_bindings
        .iter()
        .map(|wait| graph.resolve_wait_binding(wait))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let targets = DeferredCreateTargets::partition_for_expansion(
        parsed.into_deferred_for_expressions(),
        &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
        &context,
    )
    .1
    .resolve_graph(&graph, &crate::schema::SchemaRegistry::new())
    .unwrap();
    let (schemas, provider) = crate::provider::comparison_fixture_for_test(
        &schemas,
        managed.iter().map(|resource| &resource.id),
    );
    let desired = plan_input_desired_resources(&managed, &schemas);
    let desired_ids: Vec<_> = managed
        .iter()
        .map(|resource| resource.resolved_id())
        .collect();
    let sources = CascadeSource::from_resolved_provenance(&managed);
    let plan = create_plan_with_cascades(
        &desired,
        CascadeDependents::new(
            &sources,
            targets,
            &crate::data_source_value::DataSourceValues::empty(),
        ),
        &[],
        &provider,
        PlanPriorStates::new(&HashMap::new(), &super::super::Orphans::new()),
        &HashMap::new(),
        &schemas,
        &super::super::empty_lifted_saved_attrs(),
        &HashMap::new(),
        &waits,
        &HashSet::new(),
        &crate::identifier::OtherInstanceMatches::empty(),
        &crate::references::prepare_empty_for_tests(),
    )
    .unwrap()
    .finish(desired_ids.iter(), |_| {});

    assert!(!plan.has_errors(), "{plan:?}");
    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::DeferredCreate(_)))
    );
    assert!(
        plan.effects().iter().any(|effect| matches!(
            effect,
            Effect::Wait { id, .. } if id.identity_str() == "ready"
        )),
        "a DeferredCreate must retain its required Wait effect",
    );
    plan.dependency_analysis_for_test(std::iter::empty())
        .expect(
            "a wait read only by a deferred create must have no unresolved required dependency",
        );
}

fn deferred_replace_test_template() -> crate::parser::DeferredForExpression {
    let template_resource =
        Resource::with_provider("aws", "route53.Record", "validation_records", None)
            .with_absolute_binding(absolute_binding("validation_records"));

    crate::parser::DeferredForExpression::new(
        Some("main.crn".to_string()),
        12,
        "for (_, opt) in cert.domain_validation_options".to_string(),
        crate::parser::DeferredForTarget::bound(absolute_binding("validation_records"))
            .expect("fixture binding is valid"),
        Value::root_resource_ref("cert", "domain_validation_options", Vec::new()),
        crate::parser::ForBinding::Indexed("_".into(), "opt".to_string()),
        template_resource,
    )
}

fn deferred_replace_test_target() -> DeferredForExpression {
    deferred_replace_test_template()
}

fn delete_effect_for_binding(binding: &str) -> Effect {
    Effect::Delete {
        id: ResolvedResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            test_identity(binding),
            None,
        ),
        identifier: fixture_applied_identifier(format!("{binding}-old-id")),
        generation: crate::effect::EffectGeneration::Current,
        directives: Directives::default(),
        binding: Some(absolute_binding(binding)),
        dependencies: crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
            "aws",
            "acm.Certificate",
            "cert",
            None,
        )])
        .into(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    }
}

#[test]
fn review5_4283_deferred_absorption_uses_the_recorded_generation_snapshot() {
    let current = crate::effect::DeferredReplaceDelete {
        generation: EffectGeneration::Current,
        previous_attributes: std::collections::BTreeMap::from([(
            "name".into(),
            crate::resource::SnapshotValue::Concrete(ConcreteValue::String("current-B".into())),
        )]),
        id: ResolvedResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            "validation_records[0]",
            None,
        ),
        identifier: fixture_applied_identifier("current"),
        directives: Default::default(),
        binding: Some(absolute_binding("validation_records[0]")),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    };
    let mut deposed = current.clone();
    deposed.generation = EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique());
    deposed.identifier = fixture_applied_identifier("deposed");
    deposed.previous_attributes.insert(
        "name".into(),
        crate::resource::SnapshotValue::Concrete(ConcreteValue::String("deposed-A".into())),
    );
    let mut plan = Plan::new();
    plan.add_delete(current.clone());
    plan.add_delete(deposed.clone());
    add_deferred_create_effects(
        &mut plan,
        crate::test_support::resolved_targets(
            DeferredCreateTargets::partition_for_expansion(
                crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                    deferred_replace_test_target(),
                ]),
                &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .1,
        ),
    );
    let Effect::DeferredReplace(payload) = &plan.effects()[1] else {
        panic!("current row should be absorbed while its deposed row stays independent");
    };
    crate::assert_differ_eq!(
        payload.deletes[0].previous_attributes,
        current.previous_attributes
    );
    crate::assert_differ_eq!(
        plan.previous_delete_attributes(&deposed.instance_key()),
        Some(deposed.previous_attributes)
    );
}

#[test]
fn deferred_create_targets_absorb_matching_orphan_deletes_into_deferred_replace() {
    let target = deferred_replace_test_target();
    let mut plan = Plan::new();
    plan.add(delete_effect_for_binding("validation_records[0]"));

    add_deferred_create_effects(
        &mut plan,
        crate::test_support::resolved_targets(
            DeferredCreateTargets::partition_for_expansion(
                crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                    target.clone()
                ]),
                &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .1,
        ),
    );

    let mut deferred_replaces = plan.effects().iter().filter_map(|effect| match effect {
        Effect::DeferredReplace(payload) => {
            Some((&payload.deletes, payload.id(), &payload.template))
        }
        _ => None,
    });
    let (deletes, id, template) = deferred_replaces
        .next()
        .expect("matching delete + deferred target must produce DeferredReplace");
    assert!(
        deferred_replaces.next().is_none(),
        "plan must contain exactly one DeferredReplace"
    );
    assert_eq!(id, target.deferred_effect_id());
    assert_eq!(
        template.root_bindings(),
        std::collections::BTreeSet::from([absolute_binding("cert")])
    );
    assert_eq!(
        template.target().bound_binding(),
        Some("validation_records")
    );
    assert_eq!(deletes.len(), 1);
    assert_eq!(
        deletes[0].id,
        ResourceId::with_provider_identity("aws", "route53.Record", "validation_records[0]", None)
    );
    assert_eq!(
        deletes[0].binding.as_ref().map(|binding| binding.as_str()),
        Some("validation_records[0]")
    );

    assert!(
        !plan.effects().iter().any(|effect| {
            matches!(
                effect,
                Effect::Delete {
                    binding: Some(binding),
                    ..
                } if binding.as_str() == "validation_records[0]"
            )
        }),
        "absorbed delete must not remain as a standalone Delete"
    );
    assert!(
        !plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::DeferredCreate(_))),
        "absorbed target must not also remain as DeferredCreate"
    );
}

fn unbound_deferred_test_target() -> DeferredForExpression {
    let parsed = parse(
        "let upstream = upstream_state { source = '../upstream' }\n\
         for value in upstream.accounts {\n\
           mock.test.Child { identity_input = value }\n\
         }\n",
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("unbound deferred loop parses")
    .into_expanded(
        &crate::schema::SchemaRegistry::new(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("unbound deferred-loop fixture has no parser placeholders");
    parsed.deferred_for_expressions()[0].clone()
}

fn delete_effect_for_unbound_child(
    identity: &str,
    binding: Option<&str>,
) -> (crate::resource::ResolvedResourceId, Effect) {
    let id = ResolvedResourceId::with_provider_identity(
        "mock",
        "test.Child",
        crate::resource::ResourceIdentity::try_from(identity.to_string())
            .expect("test identity is non-empty"),
        None,
    );
    let effect = Effect::Delete {
        id: id.clone(),
        identifier: fixture_applied_identifier("old-child"),
        generation: crate::effect::EffectGeneration::Current,
        directives: Directives::default(),
        binding: binding.map(absolute_binding),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    };
    (id, effect)
}

#[test]
fn unbound_deferred_create_absorbs_exact_legacy_current_delete() {
    let target = unbound_deferred_test_target();
    let (legacy_id, legacy_delete) =
        delete_effect_for_unbound_child("_accounts.alpha", Some("_accounts.alpha"));
    let mut plan = Plan::new();
    plan.add(legacy_delete);

    add_deferred_create_effects(
        &mut plan,
        crate::test_support::resolved_targets(
            DeferredCreateTargets::partition_for_expansion(
                crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([target]),
                &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .1,
        ),
    );

    let payload = plan
        .effects()
        .iter()
        .find_map(|effect| match effect {
            Effect::DeferredReplace(payload) => Some(payload),
            _ => None,
        })
        .expect("the exact legacy row must be owned by DeferredReplace");
    assert_eq!(payload.deletes.len(), 1);
    assert_eq!(payload.deletes[0].id, legacy_id);
    assert_eq!(
        payload.deletes[0]
            .binding
            .as_ref()
            .map(|binding| binding.as_str()),
        Some("_accounts.alpha")
    );
    assert!(
        plan.effects()
            .iter()
            .all(|effect| !matches!(effect, Effect::Delete { .. })),
        "the legacy delete must not race the runtime recreate",
    );
}

#[test]
fn unbound_deferred_create_keeps_unrelated_anonymous_delete_plain() {
    let target = unbound_deferred_test_target();
    let anonymous_id = ResolvedResourceId::with_provider_identity(
        "mock",
        "test.Child",
        "mock_test_child_deadbeef",
        None,
    );
    let (_, anonymous_delete) = delete_effect_for_unbound_child("mock_test_child_deadbeef", None);
    let mut plan = Plan::new();
    plan.add(anonymous_delete);

    add_deferred_create_effects(
        &mut plan,
        crate::test_support::resolved_targets(
            DeferredCreateTargets::partition_for_expansion(
                crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([target]),
                &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .1,
        ),
    );

    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::DeferredCreate(_))),
        "an unrelated anonymous row does not belong to this loop",
    );
    assert!(
        plan
        .effects()
        .iter()
            .any(|effect| matches!(effect, Effect::Delete { id, binding: None, .. } if id == &anonymous_id)),
        "the unrelated anonymous row must remain a standalone Delete",
    );
    assert!(
        plan.effects()
            .iter()
            .all(|effect| !matches!(effect, Effect::DeferredReplace(_))),
        "an unrelated anonymous row must not be absorbed",
    );
}

#[test]
fn deferred_create_targets_absorb_matching_map_key_orphan_deletes() {
    let target = deferred_replace_test_target();
    let mut plan = Plan::new();
    plan.add(delete_effect_for_binding("validation_records.alpha"));
    plan.add(delete_effect_for_binding(
        "validation_records['key with space']",
    ));
    plan.add(delete_effect_for_binding("validation_records['']"));

    add_deferred_create_effects(
        &mut plan,
        crate::test_support::resolved_targets(
            DeferredCreateTargets::partition_for_expansion(
                crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                    target.clone()
                ]),
                &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .1,
        ),
    );

    let payload = plan
        .effects()
        .iter()
        .find_map(|effect| match effect {
            Effect::DeferredReplace(payload) => Some(payload),
            _ => None,
        })
        .expect("map-key deletes must be paired with their deferred create");
    assert_eq!(payload.deletes.len(), 3);
    assert!(
        !plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Delete { .. })),
        "stable map-key children must not remain standalone cleanups beside runtime upserts",
    );
}

#[test]
fn review6_4283_deposed_only_deferred_create_preflights_conflicting_cbd() {
    deposed_only_deferred_preflight(true);
}

#[test]
fn review6_4283_deposed_only_deferred_create_preflights_dependent_requirement() {
    deposed_only_deferred_preflight(false);
}

fn deposed_only_deferred_preflight(explicit: bool) {
    let mut target = deferred_replace_test_target();
    target.template_directives_mut().create_before_destroy =
        crate::resource::LoopDirective::Resolved(explicit);
    let mut old = delete_effect_for_binding("validation_records[0]");
    let Effect::Delete { generation, .. } = &mut old else {
        unreachable!()
    };
    *generation = EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique());
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "aws",
        crate::schema::PatternResourceSchema::new("route53.Record")
            .with_conflicting_replacement()
            .validate()
            .unwrap(),
    );
    schemas.insert(
        "",
        crate::schema::PatternResourceSchema::new("test.Consumer")
            .validate()
            .unwrap(),
    );
    let old_id = ResolvedResourceId::new(old.resource_id().clone());
    let mut plan = Plan::new();
    plan.add(old);
    if !explicit {
        plan.add(Effect::Create(ResolvedResource::from_resolved_parts(
            Resource::new("test.Consumer", "consumer").into_value_snapshot(),
            std::iter::once(old_id).collect(),
            Default::default(),
        )));
    }
    let configuration = crate::parser::ExpandedParsedFile {
        resources: vec![
            Resource::with_provider("aws", "acm.Certificate", "cert", None)
                .with_root_binding("cert"),
        ],
        ..Default::default()
    };
    let graph = crate::resolved_graph::resolve_expanded_graph(configuration.into()).unwrap();
    let (template, dependencies) = graph
        .compile_deferred_for(target, &crate::schema::SchemaRegistry::new())
        .unwrap();
    plan.add(Effect::DeferredCreate(DeferredCreatePayload::new(
        Box::new(template),
        dependencies,
    )));
    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::DeferredCreate(_)))
    );
    let result = plan.prepare_replacements(&schemas);
    assert!(
        matches!(
            result,
            Err(crate::replacement::ReplacementAdmissionError {
                cause: CreateBeforeDestroyError::ReplacementCannotCoexist(_),
                ..
            })
        ),
        "a known Conflicting request must fail before its parent can apply: {result:?}"
    );
    let saved: crate::plan::UnresolvedSavedPlan =
        serde_json::from_value(serde_json::to_value(&plan).unwrap()).unwrap();
    assert!(matches!(
        saved
            .resolve_with_schemas(&schemas)
            .unwrap()
            .admit(&schemas)
            .map_err(|error| match error {
                crate::plan::PlanAdmissionError::Replacement(error) => error.cause,
                error => panic!("expected replacement admission failure, got {error:?}"),
            }),
        Err(CreateBeforeDestroyError::ReplacementCannotCoexist(_))
    ));
}

#[test]
fn deferred_create_targets_do_not_absorb_deposed_deletes() {
    let target = deferred_replace_test_target();
    let deposed_key = crate::resource::DeposedKey::new_unique();
    let mut deposed_delete = delete_effect_for_binding("validation_records[0]");
    if let Effect::Delete {
        generation,
        identifier,
        ..
    } = &mut deposed_delete
    {
        *generation = crate::effect::EffectGeneration::Deposed(deposed_key.clone());
        *identifier = fixture_applied_identifier("deposed-old-id");
    } else {
        unreachable!("helper builds Delete");
    }
    let mut plan = Plan::new();
    plan.add(deposed_delete);

    add_deferred_create_effects(
        &mut plan,
        crate::test_support::resolved_targets(
            DeferredCreateTargets::partition_for_expansion(
                crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                    target.clone()
                ]),
                &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .1,
        ),
    );

    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::DeferredCreate(_))),
        "deposed delete must not turn the deferred create into DeferredReplace"
    );
    assert!(
        !plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::DeferredReplace(_))),
        "deposed delete must not be absorbed into DeferredReplace"
    );
    assert!(
        plan.effects().iter().any(|effect| {
            matches!(
                effect,
                Effect::Delete {
                    binding: Some(binding),
                    generation: crate::effect::EffectGeneration::Deposed(key),
                    ..
                } if binding.as_str() == "validation_records[0]" && key == &deposed_key
            )
        }),
        "deposed delete must remain top-level so remove-deposed writeback can observe it"
    );
}

#[test]
fn deferred_create_targets_do_not_absorb_unrelated_orphan_deletes() {
    let target = deferred_replace_test_target();
    let mut plan = Plan::new();
    plan.add(delete_effect_for_binding("some_other_resource[0]"));

    add_deferred_create_effects(
        &mut plan,
        crate::test_support::resolved_targets(
            DeferredCreateTargets::partition_for_expansion(
                crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                    target.clone()
                ]),
                &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .1,
        ),
    );

    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::DeferredCreate(_))),
        "unmatched target must stay a plain DeferredCreate"
    );
    assert!(
        plan.effects().iter().any(|effect| {
            matches!(
                effect,
                Effect::Delete {
                    binding: Some(binding),
                    ..
                } if binding.as_str() == "some_other_resource[0]"
            )
        }),
        "unrelated orphan delete must stay a plain Delete"
    );
    assert!(
        !plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::DeferredReplace(_))),
        "unrelated delete must not be falsely absorbed"
    );
}

#[test]
fn issue_4418_promote_renders_deferred_effect_identity() {
    let producer = Resource::with_provider("aws", "acm.Certificate", "cert-identity", None)
        .with_root_binding("cert");
    let graph = crate::resolved_graph::resolve_expanded_graph(
        crate::parser::ExpandedParsedFile {
            resources: vec![producer.clone()],
            ..Default::default()
        }
        .into(),
    )
    .unwrap();
    let (template, dependencies) = graph
        .compile_deferred_for(
            deferred_replace_test_target(),
            &crate::schema::SchemaRegistry::new(),
        )
        .unwrap();
    let expected = template.deferred_effect_id().to_string();
    let producer = ResolvedResource::new(producer.into_value_snapshot());
    let id = producer.resolved_id();
    let old = crate::effect::DeferredReplaceDelete {
        id: id.clone(),
        generation: EffectGeneration::Current,
        identifier: fixture_applied_identifier("old-cert"),
        directives: Default::default(),
        binding: producer.binding.clone(),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
        previous_attributes: Default::default(),
    };
    let mut registry = SchemaRegistry::new();
    registry.insert(
        "aws",
        crate::schema::PatternResourceSchema::new("acm.Certificate")
            .with_conflicting_replacement()
            .validate()
            .unwrap(),
    );
    let replacement = resolve_replacement(
        ReplacementRequest::new(producer, NonEmptyDeletes::try_new(vec![old]).unwrap()),
        &registry,
    )
    .unwrap();
    let mut pending = HashMap::from([(
        id,
        ReplacementGroup {
            replacement,
            changed_create_only: ChangedCreateOnly::new(vec!["name".into()]).unwrap(),
            cascade_ref_hints: Vec::new(),
            consumer_updates: Default::default(),
        },
    )]);
    let dependents = CascadeDependents::new(
        &[],
        ResolvedDeferredCreateTargets(vec![CompiledDeferredCreate {
            template,
            dependencies,
        }]),
        &crate::data_source_value::DataSourceValues::empty(),
    );
    let mut plan = Plan::new();
    assert!(
        promote_referenced_replaces_to_cbd(&mut plan, &mut pending, &dependents, &registry)
            .is_break()
    );
    let message = plan.errors()[0]
        .display_with_project_dir(std::path::Path::new("."))
        .to_string();
    println!("DEFERRED DEPENDENT: {message}");
    assert!(
        message.ends_with(&format!(
            "create_before_destroy required by dependent `{expected}`"
        )),
        "{message}"
    );
}
