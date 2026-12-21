use super::*;
use serde_json::json;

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
                    None,
                    None,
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
