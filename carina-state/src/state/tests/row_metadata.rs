use super::*;

fn fixture(ignored: &str) -> (ResolvedResource, SchemaRegistry) {
    let config_type = |name| {
        PatternAttributeType::struct_(
            name,
            vec![
                PatternStructField::optional("issuer", PatternAttributeType::string()).build(),
                PatternStructField::optional("client_secret", PatternAttributeType::string())
                    .write_only()
                    .build(),
            ],
        )
    };
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.resource")
            .attribute(
                PatternAttributeSchema::optional("parent", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional("comment", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional("password", PatternAttributeType::string())
                    .write_only()
                    .build(),
            )
            .attribute(PatternAttributeSchema::optional("config", config_type("Config")).build())
            .attribute(
                PatternAttributeSchema::optional(
                    "configs",
                    PatternAttributeType::list(config_type("ConfigListEntry")),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    let context =
        carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let source = format!(
        "let n = mock.test.resource {{}}\nlet d = mock.test.resource {{ \
         parent = n.identifier comment = 'new' password = n.identifier \
         config = {{ issuer = 'new' client_secret = n.identifier }} \
         configs = [{{ issuer = 'new' }}, {{ client_secret = n.identifier }}] \
         directives {{ ignore_changes = [{ignored}] }} }}"
    );
    let parsed =
        carina_core::parser::parse_file(&source, std::path::Path::new("test.crn"), &context)
            .unwrap()
            .into_expanded(&schemas, &context)
            .unwrap();
    let graph = carina_core::resolved_graph::resolve_expanded_graph(parsed.clone().into()).unwrap();
    (
        graph
            .resolve_resource(parsed.resources[1].clone(), &schemas)
            .unwrap(),
        schemas,
    )
}

fn id(name: &'static str) -> ResolvedResourceId {
    ResolvedResourceId::with_provider_identity("mock", "test.resource", name, None)
}

fn target_state(identifier: &str) -> StateFile {
    let mut state = StateFile::new();
    state
        .upsert_resource(
            ResourceState::try_applied("test.resource", "a", "mock", identifier).unwrap(),
        )
        .unwrap();
    state
}

fn target_on_east_with_kept_default_object() -> StateFile {
    let mut state = target_state("new-a-id");
    let target = &mut state.resources[0];
    target.directives.provider_instance = Some("east".into());
    target.deposed.push(DeposedInstance::from_persisted_json(
        DeposedKey::new_unique(),
        "a-id".into(),
        None,
        HashMap::new(),
        StateDestroyDependencies::default(),
    ));
    state
}

fn written(attribute: &str, value: &str) -> ResourceState {
    ResourceState::try_applied("test.resource", "d", "mock", "d-id")
        .unwrap()
        .with_attribute(attribute, serde_json::json!(value))
}

fn resolve(
    basis: MetadataBasis<'_>,
    resource: &ResolvedResource,
    written: &ResourceState,
    targets: DependencyTargetRows<'_>,
    observed: bool,
) -> StateDestroyDependencies {
    let mut existing = written.clone();
    existing.dependency_bindings = StateDestroyDependencies::from_test_dependencies([id("a")]);
    resolve_row_metadata(
        basis,
        Some(&existing),
        resource,
        RowRead {
            attributes: &BTreeMap::new(),
            observed,
        },
        written,
        None,
        targets,
    )
    .dependency_bindings
}

#[test]
fn resumed_create_keeps_only_edges_whose_values_are_still_held() {
    let (resource, schemas) = fixture("");
    let targets = target_state("a-id");
    let metadata = CarriedMetadata::unchanged_for_test();
    for (value, kept) in [("a-id", true), ("n-id", false)] {
        let edges = resolve(
            MetadataBasis::ResumedCreate(&metadata),
            &resource,
            &written("parent", value),
            targets.dependency_target_rows(&schemas),
            true,
        );
        assert_eq!(edges.contains(&id("a")), kept, "{value}");
        assert!(edges.contains(&id("n")));
    }
}

#[test]
fn partial_or_failed_resume_read_keeps_the_old_edge() {
    let (resource, schemas) = fixture("");
    let targets = target_state("a-id");
    let metadata = CarriedMetadata::unchanged_for_test();
    let mut row = written("comment", "unrelated");
    let CurrentInstance::Applied { partial_read, .. } = &mut row.current else {
        unreachable!()
    };
    *partial_read = PartialReadMarker::new(
        PendingReRead::incomplete("missing parent"),
        BTreeSet::from(["parent".into()]),
    );
    let unobserved = written("parent", "n-id");
    for (row, observed) in [(&row, true), (&unobserved, false)] {
        let edges = resolve(
            MetadataBasis::ResumedCreate(&metadata),
            &resource,
            row,
            targets.dependency_target_rows(&schemas),
            observed,
        );
        assert!(edges.contains(&id("a")));
    }
}

#[test]
fn completed_or_unchanged_rows_release_equal_known_desired_leaves() {
    let (resource, schemas) = fixture("comment");
    let targets = target_state("new");
    let metadata = CarriedMetadata::unchanged_for_test();
    for updated in [false, true] {
        for (value, kept) in [("new", false), ("unrelated", false)] {
            // The non-ignored parent still matching is not a reason to retain.
            let row = written("parent", "new").with_attribute("comment", serde_json::json!(value));
            let basis = if updated {
                MetadataBasis::Updated(&metadata)
            } else {
                MetadataBasis::Carried(&metadata)
            };
            let edges = resolve(
                basis,
                &resource,
                &row,
                targets.dependency_target_rows(&schemas),
                true,
            );
            assert_eq!(edges.contains(&id("a")), kept, "updated={updated}, {value}");
        }
    }
}

#[test]
fn a_partial_read_of_an_unrelated_attribute_can_release_an_ignored_edge() {
    let (resource, schemas) = fixture("comment");
    let targets = target_state("a-id");
    let metadata = CarriedMetadata::unchanged_for_test();
    for (missing, kept) in [("comment", true), ("parent", false)] {
        let mut row = written("comment", "unrelated");
        let CurrentInstance::Applied { partial_read, .. } = &mut row.current else {
            unreachable!()
        };
        *partial_read = PartialReadMarker::new(
            PendingReRead::incomplete("partial"),
            BTreeSet::from([missing.into()]),
        );
        let edges = resolve(
            MetadataBasis::Updated(&metadata),
            &resource,
            &row,
            targets.dependency_target_rows(&schemas),
            true,
        );
        assert_eq!(edges.contains(&id("a")), kept);
    }
}

#[test]
fn ignored_write_only_values_use_the_last_sent_top_level_and_nested_leaves() {
    let (resource, schemas) = fixture("password, config.client_secret");
    let targets = target_state("a-id");
    let metadata = CarriedMetadata::unchanged_for_test();
    for nested in [false, true] {
        let mut row = written("parent", "n-id");
        let CurrentInstance::Applied {
            attributes,
            write_only_attributes,
            nested_write_only,
            ..
        } = &mut row.current
        else {
            unreachable!()
        };
        if nested {
            let desired = IndexMap::from([(
                "config".into(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "client_secret".into(),
                    Value::Concrete(ConcreteValue::String("a-id".into())),
                )]))),
            )]);
            nested_write_only
                .record_sent(
                    schemas
                        .get("mock", "test.resource", SchemaKind::Resource)
                        .unwrap()
                        .schema()
                        .as_schema(),
                    ["config"],
                    &desired,
                    None,
                )
                .unwrap();
        } else {
            *attributes = persisted_attributes_from_test_json([(
                "password".into(),
                serde_json::json!("a-id"),
            )]);
            write_only_attributes.push("password".into());
        }
        let edges = resolve(
            MetadataBasis::Updated(&metadata),
            &resource,
            &row,
            targets.dependency_target_rows(&schemas),
            true,
        );
        assert!(edges.contains(&id("a")), "nested={nested}");
    }
}

#[test]
fn a_nested_write_only_list_leaf_is_kept_when_earlier_elements_were_not_read() {
    let (resource, schemas) = fixture("configs");
    let targets = target_state("a-id");
    let metadata = CarriedMetadata::unchanged_for_test();
    let mut row = written("parent", "n-id");
    let CurrentInstance::Applied {
        nested_write_only, ..
    } = &mut row.current
    else {
        unreachable!()
    };
    let desired = IndexMap::from([(
        "configs".into(),
        Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "client_secret".into(),
                Value::Concrete(ConcreteValue::String("a-id".into())),
            )]))),
        ])),
    )]);
    nested_write_only
        .record_sent(
            schemas
                .get("mock", "test.resource", SchemaKind::Resource)
                .unwrap()
                .schema()
                .as_schema(),
            ["configs"],
            &desired,
            None,
        )
        .unwrap();
    let edges = resolve(
        MetadataBasis::Updated(&metadata),
        &resource,
        &row,
        targets.dependency_target_rows(&schemas),
        true,
    );
    assert!(edges.contains(&id("a")));
}

#[test]
fn a_secret_recorded_only_as_a_hash_does_not_hold_the_target() {
    let (resource, schemas) = fixture("password");
    let targets = target_state("a-id");
    let metadata = CarriedMetadata::unchanged_for_test();
    let secret: Value = Value::Deferred(carina_core::resource::DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String("a-id".into()),
        )),
    ));
    let hash = PersistedValue::encode_desired_value(&secret, None).unwrap();
    let row = written("parent", "n-id").with_attribute("password", hash.as_json().clone());
    let edges = resolve(
        MetadataBasis::Updated(&metadata),
        &resource,
        &row,
        targets.dependency_target_rows(&schemas),
        true,
    );
    assert!(!edges.contains(&id("a")));
}

#[test]
fn every_deposed_target_generation_can_keep_the_recorded_edge() {
    let (resource, schemas) = fixture("comment");
    let mut targets = target_state("new-a-id");
    targets.resources[0]
        .deposed
        .push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            "a-id".into(),
            Some("old-route".into()),
            HashMap::new(),
            StateDestroyDependencies::default(),
        ));
    let metadata = CarriedMetadata::unchanged_for_test();
    let edges = resolve(
        MetadataBasis::Updated(&metadata),
        &resource,
        &written("comment", "a-id"),
        targets.dependency_target_rows(&schemas),
        true,
    );
    assert!(edges.contains(&id("a")));
}

#[test]
fn a_kept_default_object_retains_its_recorded_instance_when_the_current_object_is_on_east() {
    let (resource, schemas) = fixture("comment");
    let targets = target_on_east_with_kept_default_object();
    let metadata = CarriedMetadata::unchanged_for_test();
    let east = ResolvedResourceId::with_provider_identity(
        "mock",
        "test.resource",
        "a",
        Some("east".into()),
    );
    for basis in [
        MetadataBasis::ResumedCreate(&metadata),
        MetadataBasis::Updated(&metadata),
        MetadataBasis::Carried(&metadata),
    ] {
        let edges = resolve(
            basis,
            &resource,
            &written("comment", "a-id"),
            targets.dependency_target_rows(&schemas),
            true,
        );
        assert!(edges.contains(&id("a")));
        assert!(!edges.contains(&east));
    }
}

#[test]
fn a_recorded_default_edge_is_dropped_when_no_generation_on_the_row_matches() {
    let (resource, schemas) = fixture("comment");
    let targets = target_on_east_with_kept_default_object();
    let metadata = CarriedMetadata::unchanged_for_test();
    for basis in [
        MetadataBasis::ResumedCreate(&metadata),
        MetadataBasis::Updated(&metadata),
        MetadataBasis::Carried(&metadata),
    ] {
        let edges = resolve(
            basis,
            &resource,
            &written("comment", "unrelated"),
            targets.dependency_target_rows(&schemas),
            true,
        );
        assert!(!edges.contains(&id("a")));
    }
}

#[test]
fn a_recorded_default_edge_is_dropped_when_the_target_row_is_gone() {
    let (resource, schemas) = fixture("comment");
    let mut targets = target_on_east_with_kept_default_object();
    targets.resources.clear();
    let metadata = CarriedMetadata::unchanged_for_test();
    for basis in [
        MetadataBasis::ResumedCreate(&metadata),
        MetadataBasis::Updated(&metadata),
        MetadataBasis::Carried(&metadata),
    ] {
        let edges = resolve(
            basis,
            &resource,
            &written("comment", "a-id"),
            targets.dependency_target_rows(&schemas),
            true,
        );
        assert!(!edges.contains(&id("a")));
    }
}

#[test]
fn retained_values_are_matched_at_the_recorded_address_before_mapping_a_move() {
    let (resource, schemas) = fixture("comment");
    let targets = target_state("a-id");
    let mut plan = carina_core::plan::Plan::new();
    plan.add(carina_core::effect::Effect::Move(
        carina_core::effect::MoveEdge::for_test(id("a"), id("aa"), None),
    ));
    let result: carina_core::executor::ExecutionResult =
        carina_core::executor::ExecutionResult::empty();
    let metadata = result.carried_metadata(&plan, &resource.id);
    for (value, kept) in [("a-id", true), ("unrelated", false)] {
        let edges = resolve(
            MetadataBasis::Updated(&metadata),
            &resource,
            &written("comment", value),
            targets.dependency_target_rows(&schemas),
            true,
        );
        assert!(!edges.contains(&id("a")));
        assert_eq!(edges.contains(&id("aa")), kept);
    }
}

#[test]
fn only_unreadable_existing_target_rows_keep_the_recorded_edge() {
    let (resource, schemas) = fixture("comment");
    let metadata = CarriedMetadata::unchanged_for_test();
    let mut unreadable = StateFile::new();
    unreadable
        .upsert_resource(ResourceState::new("test.resource", "a", "mock"))
        .unwrap();
    for (targets, kept) in [(StateFile::new(), false), (unreadable, true)] {
        let edges = resolve(
            MetadataBasis::Updated(&metadata),
            &resource,
            &written("comment", "unrelated"),
            targets.dependency_target_rows(&schemas),
            true,
        );
        assert_eq!(edges.contains(&id("a")), kept);
    }
}

#[test]
fn absent_targets_are_retired_in_all_three_retention_cases_even_without_a_complete_read() {
    let (resource, schemas) = fixture("comment");
    let targets = StateFile::new();
    let metadata = CarriedMetadata::unchanged_for_test();
    let complete = written("comment", "a-id");
    let mut partial = complete.clone();
    let CurrentInstance::Applied { partial_read, .. } = &mut partial.current else {
        unreachable!()
    };
    *partial_read = PartialReadMarker::new(
        PendingReRead::incomplete("missing comment"),
        BTreeSet::from(["comment".into()]),
    );
    for (row, observed) in [(&complete, true), (&complete, false), (&partial, true)] {
        for basis in [
            MetadataBasis::ResumedCreate(&metadata),
            MetadataBasis::Updated(&metadata),
            MetadataBasis::Carried(&metadata),
        ] {
            let edges = resolve(
                basis,
                &resource,
                row,
                targets.dependency_target_rows(&schemas),
                observed,
            );
            assert!(!edges.contains(&id("a")));
            // Desired edges survive even when the target has not been written.
            assert!(edges.contains(&id("n")));
        }
    }
    for sent in [false, true] {
        let metadata = CarriedMetadata::failed_write_for_test(sent);
        let edges = resolve(
            MetadataBasis::Carried(&metadata),
            &resource,
            &complete,
            targets.dependency_target_rows(&schemas),
            true,
        );
        assert!(edges.contains(&id("a")));
    }
    let edges = resolve(
        MetadataBasis::Refreshed(None),
        &resource,
        &complete,
        targets.dependency_target_rows(&schemas),
        true,
    );
    assert!(edges.contains(&id("a")));
}

#[test]
fn failed_or_skipped_writes_and_refresh_never_filter_by_values() {
    let (resource, schemas) = fixture("comment");
    let targets = target_state("a-id");
    for sent in [false, true] {
        let metadata = CarriedMetadata::failed_write_for_test(sent);
        for value in ["a-id", "unrelated"] {
            let edges = resolve(
                MetadataBasis::Carried(&metadata),
                &resource,
                &written("comment", value),
                targets.dependency_target_rows(&schemas),
                true,
            );
            assert!(edges.contains(&id("a")));
            assert_eq!(edges.contains(&id("n")), sent);
        }
    }
    let edges = resolve(
        MetadataBasis::Refreshed(None),
        &resource,
        &written("comment", "unrelated"),
        targets.dependency_target_rows(&schemas),
        true,
    );
    assert!(edges.contains(&id("a")));
}
