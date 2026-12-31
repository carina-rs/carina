use super::*;

fn provider_type_registry() -> SchemaRegistry {
    let mut registry = SchemaRegistry::new();
    for (provider, resource_type) in [
        ("mock", "test.resource"),
        ("mock", "test.other"),
        ("other", "test.resource"),
    ] {
        registry.insert(
            provider,
            PatternResourceSchema::new(resource_type)
                .attribute(
                    PatternAttributeSchema::optional("name", PatternAttributeType::string())
                        .create_only()
                        .build(),
                )
                .validate()
                .unwrap(),
        );
    }
    registry
}

fn provider_type_row(
    registry: &SchemaRegistry,
    provider: &str,
    resource_type: &str,
    name: &str,
) -> AnonymousIdStateInfo {
    anonymous_state_entry(
        registry,
        provider,
        resource_type,
        name,
        None,
        None,
        [("name", concrete_string("thing"))],
    )
}

#[test]
fn reconcile_anonymous_candidates_require_same_provider_and_type() {
    let registry = provider_type_registry();
    let desired =
        Resource::with_provider("mock", "test.resource", "mock_test_resource_33333333", None)
            .with_attribute("name", concrete_string("thing"));
    let local = provider_type_row(
        &registry,
        "mock",
        "test.resource",
        "mock_test_resource_22222222",
    );
    for (provider, resource_type) in [("mock", "test.other"), ("other", "test.resource")] {
        let foreign = provider_type_row(
            &registry,
            provider,
            resource_type,
            "mock_test_resource_11111111",
        );
        let detect = |rows: Vec<AnonymousIdStateInfo>| {
            reconcile_anonymous_identifiers(
                std::slice::from_ref(&desired),
                &registry,
                &|_, _| rows.clone(),
                &|_| Vec::new(),
            )
        };
        assert!(
            detect(vec![foreign.clone()]).is_empty(),
            "{provider}.{resource_type}: foreign row was moved"
        );
        let moves = detect(vec![foreign, local.clone()]);
        assert_eq!(moves.len(), 1, "foreign row caused ambiguity");
        assert_eq!(moves[0].from(), local.origin_id());
    }
}

#[test]
fn rename_candidates_require_same_provider_and_type() {
    let registry = provider_type_registry();
    let desired = Resource::with_provider("mock", "test.resource", "b", None)
        .with_absolute_binding(absolute_binding("b"))
        .with_attribute("name", concrete_string("thing"));
    let local = provider_type_row(
        &registry,
        "mock",
        "test.resource",
        "mock_test_resource_22222222",
    );
    for (provider, resource_type) in [("mock", "test.other"), ("other", "test.resource")] {
        let foreign = provider_type_row(
            &registry,
            provider,
            resource_type,
            "mock_test_resource_11111111",
        );
        let detect = |rows: Vec<AnonymousIdStateInfo>| {
            detect_anonymous_to_named_renames_for_test(
                std::slice::from_ref(&desired),
                &registry,
                &|_, _| rows.clone(),
                &[],
                &|_| Vec::new(),
            )
        };
        assert!(
            detect(vec![foreign.clone()]).is_empty(),
            "{provider}.{resource_type}: foreign row was moved"
        );
        let moves = detect(vec![foreign, local.clone()]);
        assert_eq!(moves.len(), 1, "foreign row caused ambiguity");
        assert_eq!(&moves[0].0, local.origin_id());
    }
}

#[test]
fn legacy_loop_candidates_require_same_provider_and_type() {
    let registry = provider_type_registry();
    let mut resources = parse_loop_fixture(
        "for name in ['thing'] { mock.test.resource { name = name } }",
        "legacy.crn",
    );
    compute_anonymous_identifiers_for_test(&mut resources, &[], &registry, &|_| Vec::new())
        .unwrap();
    let (_, comparison_provider) = crate::provider::comparison_fixture_for_test(
        &registry,
        resources.iter().map(|resource| &resource.id),
    );
    let claims = StateBlockClaims::empty();
    let local = provider_type_row(&registry, "mock", "test.resource", "_for0[0]");
    for (provider, resource_type) in [("mock", "test.other"), ("other", "test.resource")] {
        let foreign = provider_type_row(&registry, provider, resource_type, "_for0[0]");
        let detect = |rows: Vec<AnonymousIdStateInfo>| {
            super::super::detect_legacy_loop_address_moves(
                &resources,
                IdentityEvaluationContext {
                    schemas: &registry,
                    provider_context: &crate::parser::ProviderContext::new(
                        crate::EnvironmentSnapshot::empty(),
                    ),
                    instance_matching: InstanceMatching::Same,
                },
                &comparison_provider,
                &|provider, resource_type| {
                    claims.screen_entries(
                        provider,
                        resource_type,
                        rows.clone(),
                        AnonymousIdStateInfo::name,
                    )
                },
                &|_| Vec::new(),
                &claims,
                &[],
            )
            .unwrap()
        };
        assert!(
            detect(vec![foreign.clone()]).is_empty(),
            "{provider}.{resource_type}: foreign row was moved"
        );
        let moves = detect(vec![foreign, local.clone()]);
        assert_eq!(moves.len(), 1, "foreign row caused ambiguity");
        assert_eq!(moves[0].from(), local.origin_id());
    }
}

#[test]
fn anonymous_move_to_preserves_destination_identity_verbatim() {
    use crate::effect::{AddressedMoves, ResolvedMovePairs};
    use crate::state_document::StateRowId;

    for instance in [None, Some("second")] {
        for has_prior_move in [false, true] {
            let origin = StateRowId::for_test(ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "old",
                instance.map(str::to_owned),
            ));
            let mut pairs =
                ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[]));
            if has_prior_move {
                let row = AnonymousIdStateInfo::try_without_comparable_attributes(&origin, &pairs)
                    .unwrap();
                pairs
                    .compose_forward(row.move_to("intermediate".into()))
                    .unwrap();
            }
            let row =
                AnonymousIdStateInfo::try_without_comparable_attributes(&origin, &pairs).unwrap();
            let destination = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                ResourceIdentity::new("rs['a[b]']"),
                instance.map(str::to_owned),
            );
            let movement = row.move_to(destination.identity().clone());
            assert_eq!(movement.to(), &destination);
            let edge = movement.clone().into_edge();
            assert_eq!(edge.from(), origin.id());
            assert_eq!(edge.to(), &destination);

            pairs.compose_forward(movement).unwrap();
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].from(), origin.id());
            assert_eq!(pairs[0].to(), &destination);
            assert_eq!(pairs.projection(&origin).to(), &destination);
        }
    }
}

#[test]
fn anonymous_move_to_uses_projected_row_provider_type_and_instance() {
    for row_instance in [Some("second"), None] {
        for projected_name in [None, Some("projected")] {
            let row = anonymous_state_entry(
                &SchemaRegistry::new(),
                "mock",
                "test.other",
                "old",
                projected_name,
                row_instance,
                std::iter::empty::<(&str, Value)>(),
            );
            let identity = ResourceIdentity::new("b");
            let movement = row.move_to(identity.clone());
            assert_eq!(movement.from(), row.origin_id());
            assert_eq!(movement.projected_from(), row.projected_id());
            assert_eq!(movement.to().provider(), "mock");
            assert_eq!(movement.to().resource_type(), "test.other");
            assert_eq!(movement.to().provider_instance(), row.provider_instance());
            assert_eq!(movement.to().identity(), &identity);
            assert_eq!(movement.from().provider_instance(), row_instance);
            assert_eq!(movement.projected_from().provider_instance(), row_instance);
            let edge = movement.into_edge();
            assert_eq!(edge.from(), row.origin_id());
            assert_eq!(edge.to().provider_instance(), row_instance);
            assert_eq!(edge.to().identity(), &identity);
        }
    }
}

#[test]
fn reconcile_anonymous_candidates_require_same_provider_instance() {
    for mode in ["identity", "full", "partial", "simhash"] {
        let mut registry = SchemaRegistry::new();
        let name = PatternAttributeSchema::optional("name", PatternAttributeType::string());
        let name = match mode {
            "identity" => name.create_only().identity().build(),
            "simhash" => name.build(),
            _ => name.create_only().build(),
        };
        registry.insert(
            "mock",
            PatternResourceSchema::new("test.resource")
                .attribute(name)
                .attribute(
                    PatternAttributeSchema::optional("other", PatternAttributeType::string())
                        .create_only()
                        .build(),
                )
                .validate()
                .unwrap(),
        );
        for instance in [Some("third"), None] {
            let mut desired = Resource::with_provider(
                "mock",
                "test.resource",
                "mock_test_resource_0000000000000000",
                instance.map(str::to_owned),
            );
            let mut attributes = Vec::new();
            if mode != "simhash" {
                desired.set_attr("name", concrete_string("thing"));
                attributes.push(("name", concrete_string("thing")));
            }
            if mode == "partial" {
                desired.set_attr("other", concrete_string("new"));
                attributes.push(("other", concrete_string("old")));
            }
            let row = |name, instance| {
                anonymous_state_entry(
                    &registry,
                    "mock",
                    "test.resource",
                    name,
                    None,
                    instance,
                    attributes.clone(),
                )
            };
            let foreign = row("mock_test_resource_0000000000000001", Some("second"));
            let moves = reconcile_anonymous_identifiers(
                std::slice::from_ref(&desired),
                &registry,
                &|_, _| vec![foreign.clone()],
                &|_| Vec::new(),
            );
            assert!(
                moves.is_empty(),
                "{mode}, {instance:?}: foreign row was moved"
            );

            let local = row("mock_test_resource_0000000000000002", instance);
            let moves = reconcile_anonymous_identifiers(
                &[desired],
                &registry,
                &|_, _| vec![foreign.clone(), local.clone()],
                &|_| Vec::new(),
            );
            assert_eq!(
                moves.len(),
                1,
                "{mode}, {instance:?}: foreign row caused ambiguity"
            );
            assert_eq!(moves[0].from(), local.origin_id());
            assert_eq!(moves[0].to().provider_instance(), instance);
        }
    }
}

#[test]
fn rename_candidates_require_same_provider_instance() {
    for configured in [true, false] {
        let registry = make_sso_instance_registry();
        for instance in [Some("third"), None] {
            let mut desired =
                Resource::with_provider("awscc", "sso.Instance", "b", instance.map(str::to_owned))
                    .with_absolute_binding(absolute_binding("b"));
            let mut attributes = Vec::new();
            if configured {
                desired.set_attr("name", concrete_string("thing"));
                attributes.push(("name", concrete_string("thing")));
            }
            let providers = CanonicalizedProviderConfigs::from_configs_for_test(Vec::new());
            let hash = compute_resource_simhash(&desired, &providers, &|_| Vec::new());
            let row = |prefix, instance| {
                anonymous_state_entry(
                    &registry,
                    "awscc",
                    "sso.Instance",
                    &format!("{prefix}_{hash:016x}"),
                    None,
                    instance,
                    attributes.clone(),
                )
            };
            let foreign = row("foreign", Some("second"));
            let moves = detect_anonymous_to_named_renames_for_test(
                std::slice::from_ref(&desired),
                &registry,
                &|_, _| vec![foreign.clone()],
                &[],
                &|_| Vec::new(),
            );
            assert!(
                moves.is_empty(),
                "configured={configured}, {instance:?}: foreign row was moved"
            );

            let local = row("local", instance);
            let moves = detect_anonymous_to_named_renames_for_test(
                &[desired],
                &registry,
                &|_, _| vec![foreign.clone(), local.clone()],
                &[],
                &|_| Vec::new(),
            );
            assert_eq!(
                moves.len(),
                1,
                "configured={configured}, {instance:?}: foreign row caused ambiguity"
            );
            assert_eq!(&moves[0].0, local.origin_id());
            assert_eq!(moves[0].1.provider_instance(), instance);
        }
    }
}

#[test]
fn legacy_loop_candidates_require_same_provider_instance() {
    for instance in [Some("third"), None] {
        let (desired, registry) = resolved_single_loop_resource(instance);
        let foreign = loop_state_entry(&registry, "_for0[0]", Some("second"), Some("stable"));
        let moves = detect_legacy_loop_moves_for_test(
            std::slice::from_ref(&desired),
            &registry,
            std::slice::from_ref(&foreign),
            &StateBlockClaims::empty(),
            &[],
        );
        assert!(moves.is_empty());
        let local = loop_state_entry(&registry, "_for0[0]", instance, Some("stable"));
        let moves = detect_legacy_loop_moves_for_test(
            &[desired],
            &registry,
            &[foreign, local.clone()],
            &StateBlockClaims::empty(),
            &[],
        );
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].from(), local.origin_id());
        assert_eq!(moves[0].to().provider_instance(), instance);
    }
}

#[test]
fn legacy_loop_foreign_instance_destination_is_still_occupied() {
    let (desired, registry) = resolved_single_loop_resource(Some("third"));
    let occupied = loop_state_entry(
        &registry,
        desired.id.identity_str().unwrap(),
        Some("second"),
        Some("stable"),
    );
    let source = loop_state_entry(&registry, "_for0[0]", Some("third"), Some("stable"));
    let moves = detect_legacy_loop_moves_for_test(
        &[desired],
        &registry,
        &[source, occupied],
        &StateBlockClaims::empty(),
        &[],
    );
    assert!(
        moves.is_empty(),
        "an occupied address cannot receive an automatic move"
    );
}

#[test]
fn reconcile_foreign_instance_rows_do_not_raise_identity_errors() {
    let registry = scalar_identity_registry();
    for instance in [Some("third"), None] {
        let mut desired = Resource::with_provider(
            "mock",
            "test.resource",
            "mock_test_resource_33333333",
            instance.map(str::to_owned),
        )
        .with_attribute("name", concrete_string("thing"));
        let mut foreign = anonymous_state_entry(
            &registry,
            "mock",
            "test.resource",
            "mock_test_resource_11111111",
            None,
            Some("second"),
            [("name", concrete_string("thing"))],
        );
        let mut other_foreign = foreign.clone();
        let other_id = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "mock_test_resource_22222222",
            Some("second".into()),
        );
        other_foreign.projection = MoveEdge::for_test(other_id.clone(), other_id, None);
        let result = try_reconcile_anonymous_identifiers(
            std::slice::from_ref(&desired),
            &registry,
            &|_, _| vec![foreign.clone(), other_foreign.clone()],
            &|_| Vec::new(),
        );
        assert!(
            result
                .expect("foreign rows cannot cause ambiguous identity")
                .is_empty()
        );

        desired.set_attr(
            "name",
            Value::root_resource_ref("missing", "name", Vec::new()),
        );
        let result = try_reconcile_anonymous_identifiers(
            std::slice::from_ref(&desired),
            &registry,
            &|_, _| vec![foreign.clone()],
            &|_| Vec::new(),
        );
        assert!(
            result
                .expect("foreign rows cannot cause unresolved identity")
                .is_empty()
        );

        desired.set_attr("name", concrete_string("thing"));
        foreign
            .identity_values
            .override_hidden_attributes
            .insert("name".into());
        foreign.identity_values.values.insert(
            IdentityPath::attribute("name"),
            StateIdentityValue::Uncomparable,
        );
        let result = try_reconcile_anonymous_identifiers(
            &[desired],
            &registry,
            &|_, _| vec![foreign.clone()],
            &|_| Vec::new(),
        );
        assert!(
            result
                .expect("foreign rows cannot cause unknown override identity")
                .is_empty()
        );
    }
}
