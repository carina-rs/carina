use super::*;

fn context() -> WiringContext {
    WiringContext::new_for_test_with_additional_schemas(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[] as &[ExpandedProviderConfig],
        [
            (
                "mock".to_owned(),
                carina_core::schema::ResourceSchema::new("test.identity")
                    .attribute(
                        carina_core::schema::AttributeSchema::required(
                            "name",
                            carina_core::schema::AttributeType::string(),
                        )
                        .create_only()
                        .identity()
                        .build(),
                    )
                    .validate()
                    .unwrap(),
            ),
            (
                "mock".to_owned(),
                carina_core::schema::ResourceSchema::new("test.resource")
                    .attribute(
                        carina_core::schema::AttributeSchema::required(
                            "name",
                            carina_core::schema::AttributeType::string(),
                        )
                        .create_only()
                        .build(),
                    )
                    .validate()
                    .unwrap(),
            ),
        ],
    )
}

fn desired(resource_type: &str, name: &'static str, value: Value) -> Resource {
    Resource::with_provider("mock", resource_type, name, Some("east".to_owned()))
        .with_attribute("name", value)
}

fn row(resource_type: &str, name: &str, value: &str) -> ResourceState {
    ResourceState::try_applied(
        resource_type,
        test_identity(name),
        "mock",
        format!("{name}-id"),
    )
    .unwrap()
    .with_attribute("name", serde_json::json!(value))
}

fn string(value: &str) -> Value {
    Value::Concrete(ConcreteValue::String(value.into()))
}

#[test]
fn undecidable_identity_matches_do_not_hide_another_resources_protection() {
    let ctx = context();
    for failure in ["ambiguous", "unresolved", "override"] {
        for bad_first in [false, true] {
            let mut state = StateFile::new();
            let mut bad_row = row("test.identity", "legacy", "a");
            if failure == "override" {
                bad_row.name_overrides.insert(
                    "name".to_owned(),
                    carina_core::name_override::NameOverride {
                        temp_value: "a".to_owned(),
                        original_value: None,
                    },
                );
            }
            state.upsert_resource(bad_row).unwrap();
            if failure == "ambiguous" {
                state
                    .upsert_resource(row("test.identity", "another_legacy", "a"))
                    .unwrap();
            }
            state
                .upsert_resource(row("test.resource", "old", "good"))
                .unwrap();
            let bad = desired(
                "test.identity",
                "test_identity_1111111111111111",
                if failure == "unresolved" {
                    root_resource_ref("missing", "name")
                } else if failure == "override" {
                    string("authored")
                } else {
                    string("a")
                },
            );
            let good = desired(
                "test.resource",
                "test_resource_2222222222222222",
                string("good"),
            );
            let resources = if bad_first {
                vec![bad, good]
            } else {
                vec![good, bad]
            };
            let comparison = comparison_provider_for_resources(ctx.schemas(), &resources);
            let state = loaded_state_for_test(&state);
            let evidence = detect_other_instance_matches(AnonymousMoveDetectionInputs {
                ctx: &ctx,
                comparison: &comparison,
                resources: &resources,
                data_sources: &[],
                providers: &[],
                state_file: Some(&state),
                moved_pairs: &resolved_move_pairs_for_test([]),
                state_block_claims: &StateBlockClaims::empty(),
            })
            .unwrap();
            let old =
                ResolvedResourceId::with_provider_identity("mock", "test.resource", "old", None);
            assert!(
                evidence.get(&old).is_some(),
                "{failure}, bad_first={bad_first}"
            );
            let bad =
                ResolvedResourceId::with_provider_identity("mock", "test.identity", "legacy", None);
            assert!(
                evidence.get(&bad).is_none(),
                "{failure}, bad_first={bad_first}"
            );
        }
    }
}

#[test]
fn evidence_respects_real_moves_state_block_claims_and_all_desired_names() {
    let ctx = context();
    let resource = desired(
        "test.resource",
        "test_resource_1111111111111111",
        string("a"),
    );
    let old = ResolvedResourceId::with_provider_identity("mock", "test.resource", "old", None);
    let mut state = StateFile::new();
    state
        .upsert_resource(row("test.resource", "old", "a"))
        .unwrap();
    let state = loaded_state_for_test(&state);
    for exclusion in ["move", "from", "to", "declared"] {
        let mut resources = vec![resource.clone()];
        let mut from = HashSet::new();
        let mut to = HashSet::new();
        let mut moves = resolved_move_pairs_for_test([]);
        match exclusion {
            "move" => {
                moves = resolved_move_pairs_for_test([(
                    old.clone(),
                    ResolvedResourceId::with_provider_identity(
                        "mock",
                        "test.resource",
                        "carried",
                        None,
                    ),
                )])
            }
            "from" => {
                from.insert(StateBlockAddress::new("mock", "test.resource", "old"));
            }
            "to" => {
                to.insert(StateBlockAddress::new(
                    "mock",
                    "test.resource",
                    resource.id.identity().unwrap().clone(),
                ));
            }
            "declared" => resources.push(
                Resource::from_id(old.as_inner().clone())
                    .with_absolute_binding(absolute_binding("old")),
            ),
            _ => unreachable!(),
        }
        let comparison = comparison_provider_for_resources(ctx.schemas(), &resources);
        let evidence = detect_other_instance_matches(AnonymousMoveDetectionInputs {
            ctx: &ctx,
            comparison: &comparison,
            resources: &resources,
            data_sources: &[],
            providers: &[],
            state_file: Some(&state),
            moved_pairs: &moves,
            state_block_claims: &StateBlockClaims::new(from, to),
        })
        .unwrap();
        assert!(evidence.is_empty(), "{exclusion}");
    }
}

#[test]
fn evidence_propagates_provider_comparison_errors() {
    let ctx = context();
    let resources = [desired(
        "test.resource",
        "test_resource_1111111111111111",
        string("a"),
    )];
    let mut state = StateFile::new();
    state
        .upsert_resource(row("test.resource", "old", "a"))
        .unwrap();
    let state = loaded_state_for_test(&state);
    assert!(
        matches!(detect_other_instance_matches(AnonymousMoveDetectionInputs {
            ctx: &ctx,
            comparison: &ProviderRouter::new(),
            resources: &resources,
            data_sources: &[],
            providers: &[],
            state_file: Some(&state),
            moved_pairs: &resolved_move_pairs_for_test([]),
            state_block_claims: &StateBlockClaims::empty(),
        }), Err(AppError::AnonymousIdentifierReconciliation(error)) if matches!(*error, identifier::AnonymousIdentifierReconciliationError::Comparison(_)))
    );
}
