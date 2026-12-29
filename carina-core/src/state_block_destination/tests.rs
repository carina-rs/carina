use super::*;
use crate::parser::{DeferredForTarget, ExpandedParsedFile, ForBinding, ProviderContext};
use crate::resource::{ConcreteValue, ResourceIdentity, absolute_binding_address_for_test};

fn address(name: &str) -> StateBlockAddress {
    StateBlockAddress::new("mock", "test.resource", ResourceIdentity::new(name))
}

fn expanded(source: &str, file: &str) -> ExpandedParsedFile {
    let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    crate::parser::parse_file(source, std::path::Path::new(file), &context)
        .unwrap()
        .into_expanded(&crate::schema::SchemaRegistry::new(), &context)
        .unwrap()
}

fn bound_template(binding: &str, instance: Option<&str>) -> DeferredForExpression {
    DeferredForExpression::new(
        Some("main.crn".into()),
        1,
        "for (_, x) in producer.items".into(),
        DeferredForTarget::bound(absolute_binding_address_for_test(binding)).unwrap(),
        Value::Concrete(ConcreteValue::List(Vec::new())),
        ForBinding::Indexed("_".into(), "x".into()),
        Resource::with_provider(
            "mock",
            "test.resource",
            "template",
            instance.map(str::to_owned),
        ),
    )
}

#[test]
fn declared_destination_inherits_named_instance_and_matches_system_identity() {
    let mut resource: Resource =
        Resource::with_provider("mock", "test.resource", "child.new", Some("second".into()));
    resource.attributes.insert(
        "name".into(),
        Value::Concrete(ConcreteValue::String("attribute-name".into())),
    );
    let declaration = classify_destination(
        &address("child.new"),
        std::slice::from_ref(&resource),
        &[] as &[DeferredForExpression],
    );
    assert_eq!(
        declaration,
        DestinationDeclaration::Declared(ResolvedResourceId::new(resource.id.clone()))
    );
    assert_eq!(
        classify_destination(
            &address("attribute-name"),
            &[resource],
            &[] as &[DeferredForExpression]
        ),
        DestinationDeclaration::Undeclared,
    );
}

#[test]
fn direct_deferred_children_use_template_instance_including_modules() {
    for binding in ["rs", "child.rs"] {
        let template = bound_template(binding, Some("second"));
        for child in [format!("{binding}[0]"), format!("{binding}.a")] {
            let declaration = classify_destination(
                &address(&child),
                &[] as &[Resource],
                std::slice::from_ref(&template),
            );
            assert_eq!(
                declaration,
                DestinationDeclaration::DeferredChild(ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    ResourceIdentity::new(child),
                    Some("second".into())
                ))
            );
        }
        for missing in [
            "new".to_owned(),
            format!("{binding}[0].nested"),
            format!("{binding}.a.nested"),
        ] {
            assert_eq!(
                classify_destination(
                    &address(&missing),
                    &[] as &[Resource],
                    std::slice::from_ref(&template)
                ),
                DestinationDeclaration::Undeclared,
            );
        }
        assert_eq!(
            classify_destination(
                &StateBlockAddress::new(
                    "other",
                    "test.resource",
                    ResourceIdentity::new(format!("{binding}[0]")),
                ),
                &[] as &[Resource],
                &[template]
            ),
            DestinationDeclaration::Undeclared,
        );
    }
}

#[test]
fn deferred_destination_views_accept_both_dependency_phases() {
    let residual = bound_template("residual", Some("first"));
    let compiled = bound_template("compiled", Some("second")).into_compiled();
    let templates = [
        DeferredDestinationTemplate::from(&residual),
        DeferredDestinationTemplate::from(&compiled),
    ];
    for (child, instance) in [("residual[0]", "first"), ("compiled[0]", "second")] {
        assert_eq!(
            classify_exact_address(&address(child), &[] as &[Resource], &templates),
            DestinationDeclaration::DeferredChild(ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                ResourceIdentity::new(child),
                Some(instance.into()),
            )),
        );
    }
}

#[test]
fn pending_identity_defers_only_possible_anonymous_addresses_of_the_same_type() {
    let resource: Resource = Resource::pending_with_provider("mock", "test.resource", None);
    for name in [
        "mock_test_resource_01234567",
        "mock_test_resource_0123456789abcdef",
    ] {
        assert_eq!(
            classify_destination(
                &address(name),
                std::slice::from_ref(&resource),
                &[] as &[DeferredForExpression]
            ),
            DestinationDeclaration::Undetermined(UndeterminedReason::PendingIdentity),
        );
    }
    for missing in [
        address("new"),
        address("typo[0]"),
        address("foo_deadbeef"),
        address("nomodule.mock_test_resource_deadbeef"),
        address("child.mock_test_resource_0123456789abcdef"),
        StateBlockAddress::new("mock", "other", "mock_other_01234567"),
    ] {
        assert_eq!(
            classify_destination(
                &missing,
                std::slice::from_ref(&resource),
                &[] as &[DeferredForExpression]
            ),
            DestinationDeclaration::Undeclared,
        );
    }
}

#[test]
fn unbound_deferred_loop_defers_only_possible_anonymous_addresses() {
    let parsed = expanded(
        "let producer = mock.test.deferred_source { name = 'producer' }\nfor (_, x) in producer.items { mock.test.resource { name = x } }",
        "main.crn",
    );
    for name in [
        "mock_test_resource_01234567",
        "mock_test_resource_0123456789abcdef",
    ] {
        assert_eq!(
            classify_destination(
                &address(name),
                &parsed.resources,
                parsed.deferred_for_expressions()
            ),
            DestinationDeclaration::Undetermined(UndeterminedReason::UnboundDeferredLoop),
        );
    }
    for name in [
        "new",
        "typo[0]",
        "foo_deadbeef",
        "nomodule.mock_test_resource_deadbeef",
        "child.mock_test_resource_0123456789abcdef",
    ] {
        assert_eq!(
            classify_destination(
                &address(name),
                &parsed.resources,
                parsed.deferred_for_expressions()
            ),
            DestinationDeclaration::Undeclared,
        );
    }
}

#[test]
fn placeholder_and_plan_value_stages_share_classification() {
    let template = bound_template("rs", Some("second"));
    let resource: Resource<ModuleSource, crate::resource::ParserPlaceholder> =
        Resource::with_provider("mock", "test.resource", "new", Some("second".into()));
    assert!(matches!(
        classify_destination(&address("new"), &[resource], &[template]),
        DestinationDeclaration::Declared(id) if id.provider_instance() == Some("second"),
    ));
}

#[test]
fn checker_reports_all_missing_destinations_and_address_only_duplicates_with_locations() {
    let first = expanded(
        "import { to = mock.test.resource 'new' id = 'same' }",
        "first.crn",
    );
    let second = expanded(
        "import { to = mock.test.resource 'new' id = 'same' }\nmoved { from = mock.test.resource 'old' to = mock.test.resource 'missing' }",
        "second.crn",
    );
    let blocks = first
        .state_blocks
        .into_iter()
        .chain(second.state_blocks)
        .collect::<Vec<_>>();
    let errors = check_state_block_destinations(
        &blocks,
        &[] as &[Resource],
        &[] as &[DeferredForExpression],
    );
    assert_eq!(errors.len(), 4);
    let duplicate = errors
        .iter()
        .find(|error| matches!(error, StateBlockDestinationError::Duplicate { .. }))
        .unwrap();
    let locations = duplicate.locations().collect::<Vec<_>>();
    assert_eq!(
        locations[0].file().path(),
        std::path::Path::new("first.crn")
    );
    assert_eq!(
        locations[1].file().path(),
        std::path::Path::new("second.crn")
    );
    assert_eq!(locations[0].span().start_column(), 15);
    assert_eq!(locations[1].span().start_column(), 15);
}

#[test]
fn legacy_destination_has_no_additional_undeclared_error() {
    let parsed = expanded(
        "moved { from = mock.test.resource 'old' to = mock.test.resource '_for0[0]' }",
        "moved.crn",
    );
    assert!(
        check_state_block_destinations(
            &parsed.state_blocks,
            &parsed.resources,
            parsed.deferred_for_expressions()
        )
        .is_empty()
    );
}

fn no_moves() -> ResolvedMovePairs {
    ResolvedMovePairs::from_addressed_moves(crate::effect::AddressedMoves::preserve_addresses(&[]))
}

#[test]
fn admission_rejects_unknown_anonymous_destination_before_effect_construction() {
    for block in [
        "moved { from = mock.test.resource 'old' to = mock.test.resource 'mock_test_resource_01234567' }",
        "import { to = mock.test.resource 'mock_test_resource_01234567' id = 'existing' }",
    ] {
        let parsed = expanded(
            &format!(
                "let producer = mock.test.deferred_source {{ name = 'producer' }}\nfor (_, x) in producer.items {{ mock.test.resource {{ name = x }} }}\n{block}"
            ),
            "main.crn",
        );
        let Err(error) = AdmittedStateBlockEffects::admit(
            &parsed.state_blocks,
            &parsed.resources,
            parsed.deferred_for_expressions(),
            &no_moves(),
            |_| true,
            |_, _| true,
        ) else {
            panic!("an unbound deferred loop cannot authorize an anonymous destination");
        };
        assert!(matches!(
            error,
            StateBlockAdmissionError::Undetermined {
                reason: UndeterminedReason::UnboundDeferredLoop,
                ..
            }
        ));
        let message = error.to_string();
        for text in [
            "cannot be confirmed before apply",
            "`let`",
            "`name[index]`",
            "once the list is known",
        ] {
            assert!(message.contains(text), "{message}");
        }
    }
}

#[test]
fn deferred_import_is_admitted_on_template_instance() {
    let blocks = [StateBlock::Import {
        to: address("child.rs[0]"),
        to_location: None,
        id: Value::Concrete(ConcreteValue::String("existing".into())),
    }];
    let admitted = AdmittedStateBlockEffects::admit(
        &blocks,
        &[] as &[Resource],
        &[bound_template("child.rs", Some("second"))],
        &no_moves(),
        |_| false,
        |_, _| true,
    )
    .unwrap();
    assert_eq!(
        admitted.imports().next().unwrap().0.provider_instance(),
        Some("second")
    );
}

#[test]
fn deferred_move_cannot_switch_provider_instance() {
    let blocks = [StateBlock::Moved {
        addresses: crate::parser::MovedAddresses::for_test("mock", "test.resource", "old", "rs[0]"),
    }];
    let from =
        crate::state_document::StateRowId::for_test(ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "old",
            Some("first".into()),
        ));
    let pairs = ResolvedMovePairs::from_addressed_moves(
        crate::effect::AddressedMoves::resolve(
            &blocks,
            |_| None,
            |_| Ok::<_, ResolvedMoveMismatch>(Some(&from)),
        )
        .unwrap(),
    );
    let Err(error) = AdmittedStateBlockEffects::admit(
        &blocks,
        &[] as &[Resource],
        &[bound_template("rs", Some("second"))],
        &pairs,
        |_| true,
        |_, _| false,
    ) else {
        panic!("a deferred move cannot change provider instance");
    };
    assert!(
        matches!(error, StateBlockAdmissionError::Move(ResolvedMoveMismatch::ProviderInstance { from, to, .. }) if from.provider_instance() == Some("first") && to.provider_instance() == Some("second"))
    );
}

#[test]
fn automatic_moves_are_admitted_from_the_desired_resource() {
    let desired: Resource =
        Resource::with_provider("mock", "test.resource", "new", Some("second".into()));
    let from = ResolvedResourceId::with_provider_identity(
        "mock",
        "test.resource",
        "old",
        Some("second".into()),
    );
    let target = ResolvedResourceId::new(desired.id.clone());
    let mut plan: crate::plan::Plan = crate::plan::Plan::new();
    plan.add(Effect::Move(MoveEdge::for_test(from, target.clone(), None)));
    let pairs = ResolvedMovePairs::from_saved_plan(plan.move_effects());
    let admitted =
        AdmittedStateBlockEffects::admit(&[], &[desired], &[], &pairs, |_| false, |_, _| false)
            .unwrap();
    let effects = admitted
        .move_effects_with_origin(|_| None)
        .collect::<Vec<_>>();
    assert!(matches!(effects.as_slice(), [Effect::Move(edge)] if edge.to() == &target));
}

const PREVIOUS_MODULE: &str = "m_1111111111111111";
const CURRENT_MODULE: &str = "m_2222222222222222";

fn module_resource(prefix: &str, local: &str, bound: bool, nested: bool) -> Resource {
    use crate::resource::{CompositionCall, CompositionCallPath, ModuleInstanceScope};
    let binding = bound.then_some(prefix);
    let mut scope = ModuleInstanceScope::for_call("m", binding, prefix);
    if nested {
        scope = scope.with_child(&ModuleInstanceScope::for_call(
            "inner",
            Some("child"),
            "child",
        ));
    }
    Resource::with_provider(
        "mock",
        "test.resource",
        ResourceIdentity::new(format!("{prefix}.{local}")),
        Some("second".into()),
    )
    .with_module_source(ModuleSource::expanded_module(
        "m",
        prefix,
        scope,
        CompositionCallPath::direct(CompositionCall {
            id: crate::parser::ModuleCallId::test_dummy_in("call.crn"),
            module_name: "m".into(),
            binding: binding.map(absolute_binding_address_for_test),
            instance: prefix.into(),
            module_source: Some("./mod".into()),
            module_directory: None,
            loop_origin: None,
        }),
    ))
}

#[test]
fn anonymous_module_prefix_edit_defers_only_currently_declared_children() {
    for local in ["extra", "ren", "child.ren"] {
        let resource = module_resource(CURRENT_MODULE, local, false, local.starts_with("child."));
        let current = address(&format!("{CURRENT_MODULE}.{local}"));
        assert_eq!(
            classify_destination(
                &address(&format!("{PREVIOUS_MODULE}.{local}")),
                std::slice::from_ref(&resource),
                &[] as &[DeferredForExpression],
            ),
            DestinationDeclaration::Undetermined(UndeterminedReason::AnonymousModuleInstance {
                destinations: vec![current.clone()],
            }),
        );
        assert_eq!(
            classify_destination(
                &current,
                std::slice::from_ref(&resource),
                &[] as &[DeferredForExpression]
            ),
            DestinationDeclaration::Declared(ResolvedResourceId::new(resource.id.clone())),
        );
        for missing in ["typo", "child.typo"] {
            assert_eq!(
                classify_destination(
                    &address(&format!("{PREVIOUS_MODULE}.{missing}")),
                    std::slice::from_ref(&resource),
                    &[] as &[DeferredForExpression],
                ),
                DestinationDeclaration::Undeclared,
            );
        }
        let reconciled =
            module_resource(PREVIOUS_MODULE, local, false, local.starts_with("child."));
        assert_eq!(
            classify_destination(
                &address(&format!("{PREVIOUS_MODULE}.{local}")),
                std::slice::from_ref(&reconciled),
                &[] as &[DeferredForExpression],
            ),
            DestinationDeclaration::Declared(ResolvedResourceId::new(reconciled.id.clone())),
        );
    }
}

#[test]
fn anonymous_module_destination_guidance_lists_current_addresses_without_admitting_effects() {
    let resources = [
        module_resource("m_3333333333333333", "ren", false, false),
        module_resource(CURRENT_MODULE, "ren", false, false),
    ];
    let target = address(&format!("{PREVIOUS_MODULE}.ren"));
    let blocks = [StateBlock::Import {
        to: target.clone(),
        to_location: None,
        id: Value::Concrete(ConcreteValue::String("existing".into())),
    }];
    assert_eq!(
        classify_destination(&target, &resources, &[] as &[DeferredForExpression]),
        DestinationDeclaration::Undetermined(UndeterminedReason::AnonymousModuleInstance {
            destinations: vec![
                address(&format!("{CURRENT_MODULE}.ren")),
                address("m_3333333333333333.ren")
            ],
        }),
    );
    let Err(error) = AdmittedStateBlockEffects::admit(
        &blocks,
        &resources,
        &[],
        &no_moves(),
        |_| false,
        |_, _| true,
    ) else {
        panic!("a different module prefix cannot authorize an import");
    };
    let message = error.to_string();
    for fragment in [
        "module instance is now addressed as",
        "m_2222222222222222.ren",
        "m_3333333333333333.ren",
        "as the destination",
    ] {
        assert!(message.contains(fragment), "{message}");
    }
    assert!(
        !message.contains("cannot be confirmed before apply"),
        "{message}"
    );
}

#[test]
fn applied_anonymous_module_move_defers_validation_but_emits_no_effect_without_a_source() {
    let resources = [module_resource(CURRENT_MODULE, "ren", false, false)];
    let blocks = [StateBlock::Moved {
        addresses: crate::parser::MovedAddresses::for_test(
            "mock",
            "test.resource",
            ResourceIdentity::new(format!("{PREVIOUS_MODULE}.new")),
            ResourceIdentity::new(format!("{PREVIOUS_MODULE}.ren")),
        ),
    }];
    assert!(
        check_state_block_destinations(&blocks, &resources, &[] as &[DeferredForExpression])
            .is_empty()
    );
    let admitted = AdmittedStateBlockEffects::admit(
        &blocks,
        &resources,
        &[],
        &no_moves(),
        |_| false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(admitted.move_effects_with_origin(|_| None).count(), 0);
}

#[test]
fn synthetic_looking_bound_calls_and_root_bindings_are_not_anonymous_modules() {
    let bound = module_resource("m_5ed0a43f43d0027a", "new", true, false);
    let root: Resource =
        Resource::with_provider("mock", "test.resource", "foo_5ed0a43f43d0027a", None);
    let resources = [bound, root];
    for target in [
        "m_1111111111111111.new",
        "foo_1111111111111111",
        "foo_1111111111111111.new",
    ] {
        assert_eq!(
            classify_destination(
                &address(target),
                &resources,
                &[] as &[DeferredForExpression]
            ),
            DestinationDeclaration::Undeclared
        );
    }
    let resource = module_resource(CURRENT_MODULE, "new", false, false);
    assert_eq!(
        classify_destination(
            &address("other_1111111111111111.new"),
            &[resource],
            &[] as &[DeferredForExpression]
        ),
        DestinationDeclaration::Undeclared
    );
}

#[test]
fn anonymous_module_prefix_edit_matches_deferred_children_using_recorded_outer_scope() {
    for nested in [false, true] {
        let local = if nested { "child.rs" } else { "rs" };
        for bound in [false, true] {
            let template: DeferredForExpression<ModuleSource, NoPlaceholder, NoPlaceholder> =
                DeferredForExpression::new(
                    Some("mod/main.crn".into()),
                    1,
                    "for (_, x) in producer.items".into(),
                    DeferredForTarget::bound(absolute_binding_address_for_test(format!(
                        "{CURRENT_MODULE}.{local}"
                    )))
                    .unwrap(),
                    Value::Concrete(ConcreteValue::List(Vec::new())),
                    ForBinding::Indexed("_".into(), "x".into()),
                    module_resource(CURRENT_MODULE, local, bound, nested),
                );
            for child in ["[0]", ".a"] {
                let current = address(&format!("{CURRENT_MODULE}.{local}{child}"));
                assert_eq!(
                    classify_destination(
                        &address(&format!("{PREVIOUS_MODULE}.{local}{child}")),
                        &[] as &[Resource],
                        std::slice::from_ref(&template)
                    ),
                    if bound {
                        DestinationDeclaration::Undeclared
                    } else {
                        DestinationDeclaration::Undetermined(
                            UndeterminedReason::AnonymousModuleInstance {
                                destinations: vec![current.clone()],
                            },
                        )
                    },
                );
                assert!(
                    matches!(classify_destination(&current, &[] as &[Resource], std::slice::from_ref(&template)), DestinationDeclaration::DeferredChild(id) if id.provider_instance() == Some("second"))
                );
            }
            assert_eq!(
                classify_destination(
                    &address(&format!("{PREVIOUS_MODULE}.{local}[0].typo")),
                    &[] as &[Resource],
                    &[template]
                ),
                DestinationDeclaration::Undeclared
            );
        }
    }
}

#[test]
fn anonymous_module_deferred_destination_uses_the_remapped_call_path() {
    let resource = rematched_resource(CURRENT_MODULE, PREVIOUS_MODULE, "rs", false);
    let module = resource
        .module_source
        .as_ref()
        .unwrap()
        .module_call()
        .unwrap();
    assert_eq!(
        module.unbound_outer_instance(),
        Some(("m", PREVIOUS_MODULE)),
    );
    assert_eq!(
        module.configured_unbound_outer_instance(),
        Some(CURRENT_MODULE)
    );
    let template: DeferredForExpression<ModuleSource, NoPlaceholder, NoPlaceholder> =
        DeferredForExpression::new(
            Some("mod/main.crn".into()),
            1,
            "for (_, x) in producer.items".into(),
            DeferredForTarget::bound(absolute_binding_address_for_test(format!(
                "{PREVIOUS_MODULE}.rs"
            )))
            .unwrap(),
            Value::Concrete(ConcreteValue::List(Vec::new())),
            ForBinding::Indexed("_".into(), "x".into()),
            resource,
        );
    assert_eq!(
        classify_destination(
            &address(&format!("{CURRENT_MODULE}.rs[0]")),
            &[] as &[Resource],
            &[template]
        ),
        DestinationDeclaration::Undetermined(UndeterminedReason::AnonymousModuleInstance {
            destinations: vec![address(&format!("{PREVIOUS_MODULE}.rs[0]"))],
        }),
    );
}

#[test]
fn inactive_state_blocks_still_reject_undeclared_destinations() {
    for block in [
        StateBlock::Moved {
            addresses: crate::parser::MovedAddresses::for_test(
                "mock",
                "test.resource",
                "absent",
                "missing",
            ),
        },
        StateBlock::Import {
            to: address("missing"),
            to_location: None,
            id: Value::Concrete(ConcreteValue::String("existing".into())),
        },
    ] {
        let Err(StateBlockAdmissionError::Destination(error)) = AdmittedStateBlockEffects::admit(
            &[block],
            &[] as &[Resource],
            &[],
            &no_moves(),
            |_| false,
            |_, _| false,
        ) else {
            panic!("an inactive block with an undeclared destination must fail admission");
        };
        assert!(
            matches!(*error, StateBlockDestinationError::Undeclared { address: ref target, .. } if target == &address("missing"))
        );
    }
}

#[test]
fn inactive_undetermined_import_does_not_authorize_an_effect() {
    let resources = [module_resource(CURRENT_MODULE, "new", false, false)];
    let blocks = [StateBlock::Import {
        to: address(&format!("{PREVIOUS_MODULE}.new")),
        to_location: None,
        id: Value::Concrete(ConcreteValue::String("existing".into())),
    }];
    let admitted = AdmittedStateBlockEffects::admit(
        &blocks,
        &resources,
        &[],
        &no_moves(),
        |_| false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(admitted.imports().count(), 0);
    assert_eq!(admitted.move_effects_with_origin(|_| None).count(), 0);
}

#[test]
fn anonymous_uncertainty_matches_the_generated_stem_and_module_scope() {
    let parsed = expanded(
        "let producer = mock.test.deferred_source { name = 'p' }\nfor (_, x) in producer.items { mock.test.resource { name = x } }",
        "main.crn",
    );
    let original = &parsed.deferred_for_expressions()[0];
    for module in [None, Some("child")] {
        let source = module
            .and_then(|instance| module_resource(instance, "template", true, false).module_source);
        let mut pending: Resource = Resource::pending_with_provider("mock", "test.resource", None);
        pending.module_source = source.clone();
        let mut resource = original.template_resource().as_resource().clone();
        resource.module_source = source;
        let template = DeferredForExpression::new(
            original.file().map(str::to_owned),
            original.line(),
            original.header.clone(),
            original.target().clone(),
            original.iterable.clone(),
            original.binding.clone(),
            resource,
        );
        let scope = module.map_or(String::new(), |instance| format!("{instance}."));
        let correct = address(&format!("{scope}mock_test_resource_deadbeef"));
        assert_eq!(
            classify_destination(
                &correct,
                std::slice::from_ref(&pending),
                &[] as &[DeferredForExpression]
            ),
            DestinationDeclaration::Undetermined(UndeterminedReason::PendingIdentity)
        );
        assert_eq!(
            classify_destination(
                &correct,
                &[] as &[Resource],
                std::slice::from_ref(&template)
            ),
            DestinationDeclaration::Undetermined(UndeterminedReason::UnboundDeferredLoop)
        );
        for missing in [
            "foo_deadbeef".to_owned(),
            "nomodule.mock_test_resource_deadbeef".to_owned(),
            format!("{scope}foo_deadbeef"),
            if module.is_some() {
                "mock_test_resource_deadbeef".to_owned()
            } else {
                "child.mock_test_resource_deadbeef".to_owned()
            },
        ] {
            assert_eq!(
                classify_destination(
                    &address(&missing),
                    std::slice::from_ref(&pending),
                    &[] as &[DeferredForExpression]
                ),
                DestinationDeclaration::Undeclared,
                "pending: {missing}"
            );
            assert_eq!(
                classify_destination(
                    &address(&missing),
                    &[] as &[Resource],
                    std::slice::from_ref(&template)
                ),
                DestinationDeclaration::Undeclared,
                "deferred: {missing}"
            );
        }
    }
}

fn anonymous_module_loop_template(bound: bool) -> DeferredForExpression {
    let parsed = expanded(
        "let producer = mock.test.deferred_source { name = 'p' }\nfor (_, x) in producer.items { mock.test.resource { name = x } }",
        "mod/main.crn",
    );
    let original = &parsed.deferred_for_expressions()[0];
    let mut resource = original.template_resource().as_resource().clone();
    resource.module_source =
        module_resource(CURRENT_MODULE, "template", false, false).module_source;
    let target = if bound {
        DeferredForTarget::bound(absolute_binding_address_for_test(format!(
            "{CURRENT_MODULE}.rs"
        )))
        .unwrap()
    } else {
        original.target().clone()
    };
    DeferredForExpression::new(
        original.file().map(str::to_owned),
        original.line(),
        original.header.clone(),
        target,
        original.iterable.clone(),
        original.binding.clone(),
        resource,
    )
}

#[test]
fn old_module_hash_reclassifies_each_exact_declaration_kind() {
    let mut pending = module_resource(CURRENT_MODULE, "pending", false, false);
    pending.id = ResourceId::pending_with_provider("mock", "test.resource", Some("second".into()));
    let cases = [
        (
            vec![module_resource(CURRENT_MODULE, "new", false, false)],
            vec![],
            "new",
            UndeterminedReason::AnonymousModuleInstance {
                destinations: vec![address(&format!("{CURRENT_MODULE}.new"))],
            },
        ),
        (
            vec![],
            vec![anonymous_module_loop_template(true)],
            "rs[0]",
            UndeterminedReason::AnonymousModuleInstance {
                destinations: vec![address(&format!("{CURRENT_MODULE}.rs[0]"))],
            },
        ),
        (
            vec![],
            vec![anonymous_module_loop_template(false)],
            "mock_test_resource_deadbeef",
            UndeterminedReason::UnboundDeferredLoop,
        ),
        (
            vec![pending],
            vec![],
            "mock_test_resource_deadbeef",
            UndeterminedReason::PendingIdentity,
        ),
    ];
    for (resources, templates, rest, reason) in cases {
        let declaration = classify_destination(
            &address(&format!("{PREVIOUS_MODULE}.{rest}")),
            &resources,
            &templates,
        );
        assert!(declaration.admissible_id().is_none());
        assert_eq!(
            declaration,
            DestinationDeclaration::Undetermined(reason),
            "{rest}"
        );
        for missing in [
            format!("other_1111111111111111.{rest}"),
            format!("{PREVIOUS_MODULE}.typo"),
            format!("{PREVIOUS_MODULE}.foo_deadbeef"),
        ] {
            assert_eq!(
                classify_destination(&address(&missing), &resources, &templates),
                DestinationDeclaration::Undeclared,
                "{missing}"
            );
        }
    }
}

#[test]
fn reclassified_module_destinations_take_precedence_over_uncertainty() {
    let mut pending = module_resource(CURRENT_MODULE, "pending", false, false);
    pending.id = ResourceId::pending_with_provider("mock", "test.resource", None);
    let resources = [
        pending,
        module_resource(
            "m_3333333333333333",
            "mock_test_resource_deadbeef",
            false,
            false,
        ),
        module_resource("m_3333333333333333", "extra", false, false),
    ];
    assert_eq!(
        classify_destination(
            &address(&format!("{PREVIOUS_MODULE}.mock_test_resource_deadbeef")),
            &resources,
            &[anonymous_module_loop_template(false)]
        ),
        DestinationDeclaration::Undetermined(UndeterminedReason::AnonymousModuleInstance {
            destinations: vec![address("m_3333333333333333.mock_test_resource_deadbeef")],
        }),
    );
}

fn suggestion_id(name: &str, instance: &str) -> ResolvedResourceId {
    ResolvedResourceId::with_provider_identity(
        "mock",
        "test.resource",
        ResourceIdentity::new(name),
        Some(instance.into()),
    )
}

fn rematched_resource(current: &str, recorded: &str, local: &str, nested: bool) -> Resource {
    let mut resource = module_resource(current, local, false, nested);
    resource
        .id
        .set_identity(ResourceIdentity::new(format!("{recorded}.{local}")));
    let module = resource
        .module_source
        .as_ref()
        .unwrap()
        .module_call()
        .unwrap();
    resource.module_source = Some(ModuleSource::expanded_module(
        module.name(),
        recorded,
        module.identity_scope().remap_prefix(current, recorded),
        module.module_call_path().clone(),
    ));
    resource
        .module_source
        .as_mut()
        .unwrap()
        .map_absolute_bindings(&mut |binding| {
            binding
                .remap_instance_prefix(current, recorded)
                .unwrap_or_else(|| binding.clone())
        });
    let module = resource
        .module_source
        .as_ref()
        .unwrap()
        .module_call()
        .unwrap();
    assert_eq!(module.configured_unbound_outer_instance(), Some(current));
    resource.module_source = Some(ModuleSource::expanded_module(
        module.name(),
        module.instance(),
        module.identity_scope().clone(),
        module.module_call_path().clone(),
    ));
    resource
}

fn concrete_replacements(
    rows: impl IntoIterator<Item = ResolvedResourceId>,
) -> ConcreteReplacementRows {
    let mut plan = crate::plan::Plan::new();
    for id in rows {
        let create_idx = plan.effects().len();
        plan.add(Effect::Create(crate::resource::ResolvedResource::from_id(
            id.clone(),
        )));
        let delete_idx = plan.effects().len();
        plan.add(Effect::Delete {
            id,
            identifier: crate::effect::fixture_applied_identifier("old"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        plan.replace_display_mut()
            .push(crate::plan::ReplaceDisplayMetadata {
                create_idx,
                delete_idx,
                create_before_destroy: false,
                changed_create_only: crate::effect::ChangedCreateOnly::new(vec!["name".into()])
                    .unwrap(),
                cascade_ref_hints: Vec::new(),
                previous_attributes: Default::default(),
            });
    }
    ConcreteReplacementRows::from_plan(&plan)
}

#[test]
fn destinations_follow_each_matching_declaration_in_a_shared_recorded_instance() {
    let current2 = "m_3333333333333333";
    for reversed in [false, true] {
        let mut resources = Vec::new();
        let mut originals = Vec::new();
        let mut pairs = Vec::new();
        let mut rows = Vec::new();
        let mut expected = Vec::new();
        for (current, suffix) in [(CURRENT_MODULE, "a"), (current2, "b")] {
            let id = |prefix, local: &str| {
                suggestion_id(&format!("{prefix}.{local}_{suffix}"), "second")
            };
            pairs.push((id(PREVIOUS_MODULE, "first"), id(PREVIOUS_MODULE, "second")));
            rows.push(id(PREVIOUS_MODULE, "stay"));
            for local in ["second", "stay"] {
                let local = format!("{local}_{suffix}");
                resources.push(rematched_resource(current, PREVIOUS_MODULE, &local, false));
                originals.push(module_resource(current, &local, false, false));
            }
            expected.push(format!("{current}.second_{suffix}"));
        }
        if reversed {
            resources.reverse();
        }
        let suggestions =
            suggest_live_moves(&pairs, &resources, &[], rows, &concrete_replacements([]));
        assert_eq!(
            suggestions
                .pairs
                .iter()
                .map(|movement| movement.as_ref().unwrap().to().address().name_str())
                .collect::<Vec<_>>(),
            expected,
            "reversed={reversed}"
        );
        let [instance] = suggestions.instances.as_slice() else {
            panic!("one recorded instance")
        };
        assert!(instance.omitted_replaced.is_empty());
        assert_eq!(
            instance
                .companions
                .iter()
                .map(|group| group.current_instance())
                .collect::<Vec<_>>(),
            [CURRENT_MODULE, current2]
        );
        for (group, suffix) in instance.companions.iter().zip(["a", "b"]) {
            let [movement] = group.moves() else {
                panic!("one companion per configured call")
            };
            assert_eq!(
                movement.to().address().name_str(),
                format!("{}.stay_{suffix}", group.current_instance())
            );
        }
        for movement in suggestions
            .pairs
            .iter()
            .flatten()
            .chain(instance.companions.iter().flat_map(|group| group.moves()))
        {
            assert!(
                classify_destination(
                    movement.to().address(),
                    &originals,
                    &[] as &[DeferredForExpression]
                )
                .admissible_id()
                .is_some(),
                "reversed={reversed}: {movement:?}"
            );
        }
    }
}

#[test]
fn deferred_destinations_require_matching_templates_to_agree() {
    for (current2, ambiguous) in [(CURRENT_MODULE, false), ("m_3333333333333333", true)] {
        for reversed in [false, true] {
            let resources = [rematched_resource(
                CURRENT_MODULE,
                PREVIOUS_MODULE,
                "second",
                false,
            )];
            let mut templates: [DeferredForExpression<ModuleSource, NoPlaceholder, NoPlaceholder>;
                2] = [CURRENT_MODULE, current2].map(|current| {
                DeferredForExpression::new(
                    Some("mod/main.crn".into()),
                    1,
                    "for x in producer.items".into(),
                    DeferredForTarget::bound(absolute_binding_address_for_test(format!(
                        "{PREVIOUS_MODULE}.rs"
                    )))
                    .unwrap(),
                    Value::Concrete(ConcreteValue::List(Vec::new())),
                    ForBinding::Indexed("_".into(), "x".into()),
                    rematched_resource(current, PREVIOUS_MODULE, "rs", false),
                )
            });
            if reversed {
                templates.reverse();
            }
            let views = templates
                .iter()
                .map(DeferredDestinationTemplate::from)
                .collect::<Vec<_>>();
            let id = |local| suggestion_id(&format!("{PREVIOUS_MODULE}.{local}"), "second");
            let suggestions = suggest_live_moves(
                &[(id("first"), id("second")), (id("old_loop"), id("rs[2]"))],
                &resources,
                &views,
                [id("rs[1]"), id("rs[0]")],
                &concrete_replacements([]),
            );
            let [instance] = suggestions.instances.as_slice() else {
                panic!("one recorded instance")
            };
            assert_eq!(
                suggestions.pairs[1].is_none(),
                ambiguous,
                "reversed={reversed}"
            );
            if ambiguous {
                assert!(instance.companions.is_empty(), "reversed={reversed}");
                assert_eq!(instance.omitted_replaced, [id("rs[0]"), id("rs[1]")]);
            } else {
                assert!(instance.omitted_replaced.is_empty());
                let [group] = instance.companions.as_slice() else {
                    panic!("one configured instance")
                };
                assert_eq!(
                    group
                        .moves()
                        .iter()
                        .map(|movement| movement.to().address().name_str())
                        .collect::<Vec<_>>(),
                    [
                        format!("{CURRENT_MODULE}.rs[0]"),
                        format!("{CURRENT_MODULE}.rs[1]")
                    ]
                );
            }
        }
    }
}

#[test]
fn suggested_moves_share_destination_classification_and_preserve_pair_order() {
    let old2 = "m_3333333333333333";
    let current2 = "m_4444444444444444";
    for (label, claimed, nested, two_instances, deferred_only) in [
        ("claimed", true, false, false, false),
        ("unclaimed", false, false, false, false),
        ("nested", true, true, false, false),
        ("two instances", true, false, true, false),
        ("deferred template claims", true, false, false, true),
    ] {
        let rest = if nested { "child.second" } else { "second" };
        let mut resources = Vec::new();
        let mut originals = Vec::new();
        let mut templates = Vec::new();
        let mut original_templates = Vec::new();
        let mut pairs = Vec::new();
        let mut rows = Vec::new();
        let mut expected_pairs = Vec::new();
        let mut expected_companions = Vec::new();
        let instances = if two_instances {
            vec![(old2, current2), (PREVIOUS_MODULE, CURRENT_MODULE)]
        } else {
            vec![(PREVIOUS_MODULE, CURRENT_MODULE)]
        };
        for (old, current) in &instances {
            let from = if claimed {
                format!("{old}.first")
            } else {
                "root".into()
            };
            let to = if deferred_only {
                format!("{old}.rs[1]")
            } else {
                format!("{old}.{rest}")
            };
            pairs.push((suggestion_id(&from, "second"), suggestion_id(&to, "second")));
            rows.push(suggestion_id(&from, "second"));
            expected_pairs.push(if claimed {
                if deferred_only {
                    format!("{current}.rs[1]")
                } else {
                    format!("{current}.{rest}")
                }
            } else {
                to
            });
            for local in if deferred_only {
                vec![]
            } else {
                vec![rest, "stay", "known.p", "new", "first"]
            } {
                let original = module_resource(current, local, false, nested);
                originals.push(original);
                resources.push(rematched_resource(current, old, local, nested));
            }
            for prefix in [*old, *current] {
                let resource = rematched_resource(current, prefix, "rs", nested);
                let template: DeferredForExpression<ModuleSource, NoPlaceholder, NoPlaceholder> =
                    DeferredForExpression::new(
                        Some("mod/main.crn".into()),
                        1,
                        "for (_, x) in producer.items".into(),
                        DeferredForTarget::bound(absolute_binding_address_for_test(format!(
                            "{prefix}.rs"
                        )))
                        .unwrap(),
                        Value::Concrete(ConcreteValue::List(Vec::new())),
                        ForBinding::Indexed("_".into(), "x".into()),
                        resource,
                    );
                if prefix == *old {
                    templates.push(template);
                } else {
                    original_templates.push(template);
                }
            }
            let declared = if deferred_only {
                vec!["rs[0]"]
            } else {
                vec!["stay", "known.p", "rs[0]"]
            };
            for local in declared {
                rows.push(suggestion_id(&format!("{old}.{local}"), "second"));
                if claimed {
                    expected_companions
                        .push((format!("{old}.{local}"), format!("{current}.{local}")));
                }
            }
            for (local, instance) in [
                ("gone", "second"),
                ("stay", "wrong"),
                ("rs[2]", "wrong"),
                ("rs[0].typo", "second"),
            ] {
                rows.push(suggestion_id(&format!("{old}.{local}"), instance));
            }
        }
        rows.reverse();
        let template_views = templates
            .iter()
            .map(DeferredDestinationTemplate::from)
            .collect::<Vec<_>>();
        let suggestions = suggest_live_moves(
            &pairs,
            &resources,
            &template_views,
            rows,
            &concrete_replacements([]),
        );
        assert_eq!(
            suggestions
                .pairs
                .iter()
                .flatten()
                .map(|suggestion| suggestion.to().address().name_str())
                .collect::<Vec<_>>(),
            expected_pairs,
            "{label}"
        );
        let mut actual_companions = suggestions
            .instances
            .iter()
            .flat_map(|instance| &instance.companions)
            .flat_map(|group| group.moves())
            .map(|suggestion| {
                (
                    suggestion.from().identity_str().to_owned(),
                    suggestion.to().address().name_str().to_owned(),
                )
            })
            .collect::<Vec<_>>();
        expected_companions.sort();
        actual_companions.sort();
        assert_eq!(actual_companions, expected_companions, "{label}");
        assert_eq!(
            suggestions.instances.len(),
            if claimed { instances.len() } else { 0 }
        );
        let sorted = suggest_live_moves(
            &pairs,
            &resources,
            &template_views,
            {
                let mut rows = pairs
                    .iter()
                    .map(|(from, _)| from.clone())
                    .collect::<Vec<_>>();
                for (from, _) in &expected_companions {
                    rows.push(suggestion_id(from, "second"));
                }
                rows
            },
            &concrete_replacements([]),
        );
        assert_eq!(suggestions, sorted, "{label}: deterministic row ordering");
        let only_pairs = suggest_live_moves(
            &pairs,
            &resources,
            &template_views,
            pairs.iter().map(|(from, _)| from.clone()),
            &concrete_replacements([]),
        );
        assert!(only_pairs.instances.is_empty(), "{label}");
        assert_eq!(only_pairs.pairs, suggestions.pairs);
        if claimed {
            for suggestion in suggestions.pairs.iter().flatten().chain(
                suggestions
                    .instances
                    .iter()
                    .flat_map(|instance| &instance.companions)
                    .flat_map(|group| group.moves()),
            ) {
                let declaration = classify_destination(
                    suggestion.to().address(),
                    &originals,
                    &original_templates,
                );
                assert!(
                    declaration.admissible_id().is_some(),
                    "{label}: {suggestion:?}"
                );
                assert_eq!(
                    declaration.admissible_id().unwrap().provider_instance(),
                    suggestion.from().provider_instance()
                );
            }
        }
    }
}

#[test]
fn replaced_declared_rows_are_reported_without_companion_moves() {
    let row = |local| suggestion_id(&format!("{PREVIOUS_MODULE}.{local}"), "second");
    for keep in [false, true] {
        let resources = ["second", "stay", "stay2", "keep"]
            .map(|local| rematched_resource(CURRENT_MODULE, PREVIOUS_MODULE, local, false));
        let pairs = [(row("first"), row("second"))];
        let wrong_route = suggestion_id(&format!("{PREVIOUS_MODULE}.stay"), "wrong");
        let replaced = concrete_replacements([
            row("stay2"),
            row("stay"),
            row("removed"),
            wrong_route.clone(),
        ]);
        let mut rows = vec![row("stay2"), row("removed"), row("first"), row("stay")];
        rows.push(wrong_route);
        if keep {
            rows.push(row("keep"));
        }
        let suggestions = suggest_live_moves(&pairs, &resources, &[], rows.clone(), &replaced);
        let [group] = suggestions.instances.as_slice() else {
            panic!("expected one instance group")
        };
        assert_eq!(group.omitted_replaced(), &[row("stay"), row("stay2")]);
        assert_eq!(
            group
                .companions
                .iter()
                .flat_map(|group| group.moves())
                .map(|movement| movement.from().clone())
                .collect::<Vec<_>>(),
            if keep { vec![row("keep")] } else { vec![] }
        );
        rows.reverse();
        assert_eq!(
            suggestions,
            suggest_live_moves(&pairs, &resources, &[], rows, &replaced)
        );
    }
}

#[test]
fn saved_move_suggestions_require_a_non_synthetic_source_prefix() {
    for (from, to, allowed) in [
        ("old", "new", true),
        ("i.first", "i.second", true),
        ("m_bad.first", "m_bad.second", true),
        ("m_1111111111111111", "new", true),
        (
            "m_1111111111111111.first",
            "m_1111111111111111.second",
            false,
        ),
        ("m_1111111111111111.child.first", "new", false),
    ] {
        let suggestion = SuggestedMove::from_saved_pairs(&[(
            suggestion_id(from, "second"),
            suggestion_id(to, "second"),
        )])
        .pop()
        .unwrap();
        assert_eq!(suggestion.is_some(), allowed, "{from}");
        if let Some(suggestion) = suggestion {
            assert_eq!(suggestion.to().address(), &address(to));
        }
    }
}

#[test]
fn saved_move_destinations_account_for_every_source_instance() {
    let pair = |from: &str, to: &str| (suggestion_id(from, "second"), suggestion_id(to, "second"));
    let outside = pair("outside", &format!("{PREVIOUS_MODULE}.child.inside"));
    let pairs = [
        outside.clone(),
        pair(&format!("{PREVIOUS_MODULE}.first"), "second"),
        pair("other", &format!("{CURRENT_MODULE}.inside")),
    ];
    let suggestions = SuggestedMove::from_saved_pairs(&pairs);
    assert_eq!(
        suggestions.iter().map(Option::is_some).collect::<Vec<_>>(),
        [false, false, true]
    );
    assert_eq!(suggestions[2].as_ref().unwrap().from(), &pairs[2].0);
    assert_eq!(
        suggestions[2].as_ref().unwrap().to().address(),
        &address(&format!("{CURRENT_MODULE}.inside"))
    );
    assert!(SuggestedMove::from_saved_pairs(&[outside])[0].is_some());
}
