use super::*;

#[test]
fn anonymous_move_to_rejects_another_provider_instance() {
    for row_instance in [Some("second"), None] {
        let row = anonymous_state_entry(
            &SchemaRegistry::new(),
            "mock",
            "test.resource",
            "old",
            None,
            row_instance,
            std::iter::empty::<(&str, Value)>(),
        );
        for destination_instance in [Some("second"), Some("third"), None] {
            let destination = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "b",
                destination_instance.map(str::to_owned),
            );
            let result = row.move_to(destination.clone());
            if row_instance == destination_instance {
                let movement = result.unwrap();
                assert_eq!(movement.from(), row.origin_id());
                assert_eq!(movement.to(), &destination);
                assert_eq!(movement.to().provider_instance(), row.provider_instance());
            } else {
                let error = result.expect_err("move_to must reject a mismatched instance");
                let AnonymousIdentifierReconciliationError::ProviderInstanceMismatch { from, to } =
                    error
                else {
                    panic!("expected typed instance mismatch, got {error}");
                };
                assert_eq!(&*from, row.projected_id());
                assert_eq!(*to, destination);
            }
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
        other_foreign.origin_id = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "mock_test_resource_22222222",
            Some("second".into()),
        );
        other_foreign.projected_id = other_foreign.origin_id.clone();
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
