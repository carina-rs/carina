use super::*;
use serde_json::json;

fn reject_unrelated_moved_create(kind: &str) {
    let mut current = json!({"kind": kind, "started_at": "2026-10-23T08:00:00Z"});
    if kind == "create_in_flight" {
        current["envelope"] =
            json!({"token": "pending", "identifier": "issued-id", "write_only": {}, "secrets": {}});
    }
    let row: ResourceState = serde_json::from_value(json!({
        "provider": "mock", "resource_type": "test.resource", "identity": "source",
        "directives": {"provider_instance": "source-route"}, "current": current,
    }))
    .unwrap();
    let effect: carina_core::effect::Effect =
        carina_core::effect::Effect::Move(carina_core::effect::MoveEdge::for_test(
            ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "unrelated",
                Some("source-route".into()),
            ),
            ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "destination",
                Some("source-route".into()),
            ),
            None,
        ));
    let result = row.moved(&effect.move_authority().unwrap());
    assert!(
        result.is_err(),
        "a mismatched persisted create move must be rejected: {result:?}"
    );
}

#[test]
fn move_authority_rejects_moved_create_in_flight() {
    reject_unrelated_moved_create("create_in_flight");
}

#[test]
fn move_authority_rejects_moved_create_outcome_unknown() {
    reject_unrelated_moved_create("create_outcome_unknown");
}

#[test]
fn provider_instance_prefix_reconciliation_selects_only_its_own_row() {
    let pending: ResourceState = serde_json::from_value(json!({
        "provider": "mock",
        "resource_type": "test.resource",
        "identity": "r",
        "prefixes": {"name": "shared-"},
        "current": {
            "kind": "create_in_flight",
            "envelope": {
                "token": "pending-default",
                "write_only": {},
                "secrets": {},
                "issued_names": {"name": "shared-issued-default"},
            },
            "started_at": "2026-10-23T08:00:00Z",
        },
    }))
    .unwrap();
    let applied: ResourceState = serde_json::from_value(json!({
        "provider": "mock",
        "resource_type": "test.resource",
        "identity": "r",
        "directives": {"provider_instance": "second"},
        "prefixes": {"name": "shared-"},
        "current": {
            "kind": "applied",
            "identifier": "second-id",
            "attributes": {"name": "shared-applied-second"},
            "nested_write_only": {},
        },
    }))
    .unwrap();
    // The persisted document currently rejects this duplicate unrouted address.
    // Construct the two-row working snapshot here to exercise the lookup itself.
    for rows in [
        vec![pending.clone(), applied.clone()],
        vec![applied, pending],
    ] {
        let state = StateFile {
            resources: rows,
            ..StateFile::new()
        };
        let mut resources: Vec<Resource> = [None, Some("second")]
            .into_iter()
            .map(|instance| {
                let mut resource = Resource::with_provider(
                    "mock",
                    "test.resource",
                    "r",
                    instance.map(str::to_owned),
                );
                resource.prefixes.insert("name".into(), "shared-".into());
                resource
            })
            .collect();

        let prefixes = state
            .prefix_reconciliation(&resources, std::iter::empty())
            .unwrap();
        carina_core::identifier::reconcile_prefixed_names(&mut resources, &prefixes);

        for (resource, expected) in resources
            .iter()
            .zip(["shared-issued-default", "shared-applied-second"])
        {
            assert!(
                matches!(resource.get_attr("name"), Some(Value::Concrete(ConcreteValue::String(name))) if name == expected),
                "provider_instance {:?}: expected {expected}, got {:?}",
                resource.id.provider_instance,
                resource.get_attr("name"),
            );
        }
    }
}

#[test]
fn provider_instance_prefix_reconciliation_overlay_uses_snapshot_full_id() {
    let rows = [None, Some("second")].map(|instance| {
        serde_json::from_value(json!({
            "provider": "mock", "resource_type": "test.resource", "identity": "r",
            "directives": {"provider_instance": instance},
            "prefixes": {"name": "shared-"},
            "current": {
                "kind": "applied", "identifier": "id",
                "attributes": {"name": "shared-persisted"}, "nested_write_only": {},
            },
        }))
        .unwrap()
    });
    let state = StateFile {
        resources: rows.into(),
        ..StateFile::new()
    };
    let mut resources: Vec<Resource> = [None, Some("second")]
        .into_iter()
        .map(|instance| {
            let mut resource =
                Resource::with_provider("mock", "test.resource", "r", instance.map(str::to_owned));
            resource.prefixes.insert("name".into(), "shared-".into());
            resource
        })
        .collect();
    let snapshots = resources
        .iter()
        .zip(["shared-refreshed-default", "shared-refreshed-second"])
        .map(|(resource, name)| {
            State::<carina_core::resource::NoPlaceholder>::existing(
                resource.id.clone(),
                HashMap::from([(
                    "name".into(),
                    Value::Concrete(ConcreteValue::String(name.into())),
                )]),
            )
            .to_snapshot()
        })
        .collect::<Vec<_>>();
    let prefixes = state
        .prefix_reconciliation(&resources, snapshots.iter().rev())
        .unwrap();
    carina_core::identifier::reconcile_prefixed_names(&mut resources, &prefixes);
    for (resource, expected) in resources
        .iter()
        .zip(["shared-refreshed-default", "shared-refreshed-second"])
    {
        assert!(
            matches!(resource.get_attr("name"), Some(Value::Concrete(ConcreteValue::String(name))) if name == expected)
        );
    }
}

#[test]
fn issued_names_create_row_witness_selects_address_and_keeps_recorded_prefixes() {
    for kind in ["create_in_flight", "create_outcome_unknown"] {
        let current = if kind == "create_in_flight" {
            json!({"kind": kind, "started_at": "2026-10-23T08:00:00Z", "envelope": {
                "token": "pending", "identifier": null, "write_only": {}, "secrets": {},
                "issued_names": {"name": "issued-second"},
            }})
        } else {
            json!({"kind": kind, "started_at": "2026-10-23T08:00:00Z", "issued_names": {"name": "issued-second"}})
        };
        let row: ResourceState = serde_json::from_value(json!({
            "provider": "mock", "resource_type": "test.resource", "identity": "r",
            "directives": {"provider_instance": "second"},
            "prefixes": {"name": "issued-"}, "current": current,
        }))
        .unwrap();
        let resources: Vec<ResolvedResource> = [None, Some("second")]
            .into_iter()
            .map(|instance| {
                let mut resource = Resource::with_provider(
                    "mock",
                    "test.resource",
                    "r",
                    instance.map(str::to_owned),
                );
                resource.prefixes.insert("name".into(), "changed-".into());
                ResolvedResource::collect_resolved([resource])
                    .unwrap()
                    .remove(0)
            })
            .collect();
        let index = CreateRowResources::new(resources.iter());
        let wrong_route = CreateRowResources::new([&resources[0]]);
        let comparison = carina_core::differ::exact_comparison_context_for_tests();
        let result = match row.current() {
            CurrentInstance::CreateInFlight { pending } => {
                assert!(matches!(
                    wrong_route.in_flight(pending),
                    Err(ResourceStateEncodingError::MissingCreateResource { .. })
                ));
                ResourceState::from_in_flight(
                    index.in_flight(pending).unwrap(),
                    None,
                    StateFile::new().dependency_target_rows(&SchemaRegistry::new()),
                    None,
                    None,
                    &CarriedMetadata::unchanged_for_test(),
                    &comparison,
                )
                .unwrap()
            }
            CurrentInstance::CreateOutcomeUnknown { unknown } => {
                assert!(matches!(
                    wrong_route.outcome_unknown(unknown),
                    Err(ResourceStateEncodingError::MissingCreateResource { .. })
                ));
                ResourceState::from_unknown_create_outcome(
                    index.outcome_unknown(unknown).unwrap(),
                    None,
                    StateFile::new().dependency_target_rows(&SchemaRegistry::new()),
                    None,
                    &comparison,
                )
            }
            _ => panic!("create fixture"),
        };
        assert_eq!(result.provider, "mock");
        assert_eq!(result.resource_type, "test.resource");
        assert_eq!(result.identity.as_str(), "r");
        assert_eq!(
            result.directives.provider_instance.as_deref(),
            Some("second")
        );
        assert_eq!(result.prefixes(), row.prefixes());
        assert_eq!(serde_json::to_value(result.current()).unwrap(), current);
    }
}

#[test]
fn issued_names_create_row_resources_reject_duplicate_ids_in_either_order() {
    let make = |value: &str| {
        let resource = Resource::with_provider("mock", "test.resource", "r", Some("second".into()))
            .with_attribute("name", Value::Concrete(ConcreteValue::String(value.into())));
        ResolvedResource::collect_resolved([resource])
            .unwrap()
            .remove(0)
    };
    let first = make("first");
    let second = make("second");
    for resources in [[&first, &second], [&second, &first], [&first, &first]] {
        let index = CreateRowResources::new(resources);
        let error = match index.get(&first.resolved_id()) {
            Ok(_) => panic!("duplicate ids must not silently replace desired metadata"),
            Err(ResourceStateEncodingError::DuplicateCreateResource(error)) => error,
            Err(error) => panic!("unexpected lookup failure: {error}"),
        };
        assert_eq!(*error.id, first.resolved_id());
        assert!(error.to_string().contains(&first.id.to_string()));
    }
}

#[test]
fn issued_names_directive_updates_preserve_row_and_record_provider_instance() {
    for kind in ["create_in_flight", "create_outcome_unknown"] {
        let mut current = json!({"kind": kind, "started_at": "2026-10-23T08:00:00Z"});
        if kind == "create_in_flight" {
            current["envelope"] = json!({"token": "pending", "identifier": null, "write_only": {}, "secrets": {},
                "issued_names": {"name": "issued-second"}});
        } else {
            current["issued_names"] = json!({"name": "issued-second"});
        }
        let mut row: ResourceState = serde_json::from_value(json!({
            "provider": "mock", "resource_type": "test.resource", "identity": "r",
            "directives": {"provider_instance": "second"},
            "prefixes": {"name": "issued-"}, "current": current,
        }))
        .unwrap();
        let id = row.id();
        let mut directives = PersistedDirectives::default();
        directives.force_delete = true;
        directives.create_before_destroy = true;
        directives.provider_instance = Some("wrong".into());
        row.update_directives(directives.clone());
        let mut state = StateFile::new();
        state.upsert_resource(row).unwrap();
        assert!(state.update_resource_directives(&id, directives));
        let row = state.find_resource_for_id(id.as_inner()).unwrap();
        assert_eq!(row.id(), id);
        assert!(row.directives().force_delete);
        assert!(row.directives().create_before_destroy);
        match row.current() {
            CurrentInstance::CreateInFlight { pending } => assert_eq!(pending.id(), id.as_inner()),
            CurrentInstance::CreateOutcomeUnknown { unknown } => {
                assert_eq!(unknown.id(), id.as_inner())
            }
            _ => panic!("create lifecycle must be retained"),
        }
        assert_eq!(serde_json::to_value(row.current()).unwrap(), current);
    }
}

#[test]
fn complete_resource_move_deposed_shell_preserves_provider_route() {
    let source: ResourceState = serde_json::from_value(json!({
        "provider": "mock", "resource_type": "test.resource", "identity": "source",
        "protected": true,
        "directives": {
            "provider_instance": "source-route", "force_delete": true,
            "create_before_destroy": true,
            "prevent_destroy": {"kind": "explicit", "value": true},
            "depends_on": [{"provider": "mock", "resource_type": "test.resource", "identity": "parent", "provider_instance": "parent-route"}],
        },
        "prefixes": {"name": "issued-"},
        "name_overrides": {"name": {"temp_value": "temporary", "original_value": "authored"}},
        "explicit": {"kind": "struct", "children": {"name": {"kind": "leaf"}}},
        "pending_removals": [["description"]],
        "binding": "source_binding",
        "dependency_bindings": [{"provider": "mock", "resource_type": "test.resource", "identity": "parent", "provider_instance": "parent-route", "kind": "Value"}],
        "current": {
            "kind": "create_in_flight", "started_at": "2026-10-23T08:00:00Z",
            "envelope": {
                "token": "pending", "identifier": null, "write_only": {}, "secrets": {},
                "issued_names": {"name": "issued-source"},
            },
        },
        "deposed": [{
            "key": "old-generation", "identifier": "old-id",
            "provider_instance": "source-route", "attributes": {},
            "dependency_bindings": [],
        }],
    }))
    .unwrap();
    let from = source.id();
    let to = ResolvedResourceId::with_provider_identity(
        "mock",
        "test.resource",
        "destination",
        Some("source-route".into()),
    );
    let other_instance = ResolvedResourceId::with_provider_identity(
        "mock",
        "test.resource",
        "destination",
        Some("destination-route".into()),
    );
    let effect: carina_core::effect::Effect = carina_core::effect::Effect::Move(
        carina_core::effect::MoveEdge::for_test(from.clone(), to.clone(), None),
    );
    let mut state = StateFile::new();
    state.upsert_resource(source.clone()).unwrap();
    assert!(state.find_resource_for_id(to.as_inner()).is_none());

    state
        .complete_resource_move(effect.move_authority().unwrap())
        .unwrap();

    let shell = state
        .find_resource_for_id(to.as_inner())
        .expect("deposed-only shell must use the full destination ID, including provider instance");
    assert_eq!(shell.id(), to);
    assert!(matches!(shell.current(), CurrentInstance::None));
    assert_eq!(
        serde_json::to_value(&shell.deposed).unwrap(),
        serde_json::to_value(&source.deposed).unwrap(),
    );
    assert_eq!(shell.prefixes(), source.prefixes());
    let mut expected = serde_json::to_value(&source).unwrap();
    expected["identity"] = json!("destination");
    expected["directives"]["provider_instance"] = json!("source-route");
    expected["current"] = json!({"kind": "none"});
    assert_eq!(serde_json::to_value(shell).unwrap(), expected);
    assert!(state.find_resource_for_id(from.as_inner()).is_none());
    assert!(
        state
            .find_resource_for_id(other_instance.as_inner())
            .is_none()
    );
    assert_eq!(state.resources().len(), 1);
}

#[test]
fn issued_names_canonicalization_and_moves_keep_record_with_its_row() {
    for kind in ["create_in_flight", "create_outcome_unknown"] {
        let mut current = json!({"kind": kind, "started_at": "2026-10-23T08:00:00Z"});
        if kind == "create_in_flight" {
            current["envelope"] = json!({"token": "pending", "identifier": null, "write_only": {}, "secrets": {},
                "issued_names": {"name": "issued-second"}});
        } else {
            current["issued_names"] = json!({"name": "issued-second"});
        }
        let mut document = serde_json::to_value(StateFile::new()).unwrap();
        document["resources"] = json!([{
            "provider": "mock", "resource_type": "test.resource", "identity": "items[\"key\"]",
            "directives": {"provider_instance": "second"},
            "prefixes": {"name": "issued-"}, "current": current,
        }]);
        let state = load_state(&document.to_string()).unwrap();
        let row = &state.resources()[0];
        assert_eq!(row.identity().as_str(), "items.key");
        let to = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "renamed",
            Some("second".into()),
        );
        let mut bound = row.clone();
        bound.bind_to_id(&ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "unrelated",
            Some("unrelated-route".into()),
        ));
        assert_eq!(
            serde_json::to_value(&bound).unwrap(),
            serde_json::to_value(row).unwrap(),
        );
        let effect: carina_core::effect::Effect = carina_core::effect::Effect::Move(
            carina_core::effect::MoveEdge::for_test(row.id(), to.clone(), None),
        );
        let moved = row
            .clone()
            .moved(&effect.move_authority().unwrap())
            .unwrap();
        for row in [row, &moved] {
            match row.current() {
                CurrentInstance::CreateInFlight { pending } => {
                    assert_eq!(pending.id(), row.id().as_inner())
                }
                CurrentInstance::CreateOutcomeUnknown { unknown } => {
                    assert_eq!(unknown.id(), row.id().as_inner())
                }
                _ => panic!("create lifecycle must be retained"),
            }
            assert_eq!(serde_json::to_value(row.current()).unwrap(), current);
            assert_eq!(
                row.prefixes(),
                &BTreeMap::from([("name".into(), "issued-".into())])
            );
        }
        assert_eq!(moved.id(), to);
        let mut next = state.clone();
        next.remove_resource_row(row.provider(), row.resource_type(), row.identity().as_str());
        next.upsert_resource(moved).unwrap();
        let reloaded = load_state(&serde_json::to_string(&next).unwrap()).unwrap();
        assert_eq!(reloaded.resources()[0].id(), to);
        assert_eq!(
            serde_json::to_value(reloaded.resources()[0].current()).unwrap(),
            current
        );
    }
}
