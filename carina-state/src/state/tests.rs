use super::*;
use crate::provider_text_fixtures::*;
use carina_core::explicit::{ExplicitFields, PendingRemovals};
use carina_core::test_utils::prepared_write;
mod create_writeback_fixtures;
mod provider_text_secret_redaction;

#[test]
fn update_applied_identifier_changes_only_the_current_identifier_on_the_exact_route() {
    let mut row = ResourceState::try_applied("test.resource", "target", "mock", "old-id")
        .unwrap()
        .with_provider_instance_for_test(Some("west".into()))
        .with_attribute("comment", serde_json::json!("before"));
    row.deposed.push(DeposedInstance::from_persisted_json(
        DeposedKey::new_unique(),
        "older-id".into(),
        Some("west".into()),
        HashMap::new(),
        Default::default(),
    ));
    let id = row.id();
    let mut state = StateFile::new();
    state.upsert_resource(row.clone()).unwrap();
    let mut expected = serde_json::to_value(&state).unwrap();
    assert!(!state.update_applied_identifier(
        &ResolvedResourceId::with_provider_identity("mock", "test.resource", "target", None),
        AppliedIdentifier::new("new-id").unwrap(),
    ));
    assert_eq!(serde_json::to_value(&state).unwrap(), expected);
    assert!(state.update_applied_identifier(&id, AppliedIdentifier::new("new-id").unwrap()));
    expected["resources"][0]["current"]["identifier"] = serde_json::json!("new-id");
    assert_eq!(serde_json::to_value(&state).unwrap(), expected);

    row.current = CurrentInstance::None;
    state.upsert_resource(row).unwrap();
    let before = serde_json::to_value(&state).unwrap();
    assert!(!state.update_applied_identifier(&id, AppliedIdentifier::new("new-id").unwrap()));
    assert_eq!(serde_json::to_value(&state).unwrap(), before);
}

#[test]
fn state_load_row_tokens_follow_canonical_addresses_and_complete_ids() {
    let mut row = ResourceState::new("test.resource", "items[\"first\"]", "mock")
        .with_provider_instance_for_test(Some("west".into()));
    row.binding = Some(serde_json::from_value(serde_json::json!("items[\"first\"]")).unwrap());
    let mut fixture = StateFile::new();
    fixture.upsert_resource(row).unwrap();
    let mut loaded = load_state(&serde_json::to_string(&fixture).unwrap()).unwrap();
    let id = ResolvedResourceId::with_provider_identity(
        "mock",
        "test.resource",
        "items.first",
        Some("west".into()),
    );
    assert_eq!(
        loaded.loaded_row_id(id.as_inner()).unwrap().unwrap().id(),
        &id
    );
    assert_eq!(loaded.resources()[0].id(), id);
    let unrouted =
        ResolvedResourceId::with_provider_identity("mock", "test.resource", "items.first", None);
    assert!(loaded.loaded_row_id(unrouted.as_inner()).unwrap().is_none());
    loaded.remove_resource("mock", "test.resource", "items.first");
    assert!(loaded.loaded_row_id(id.as_inner()).unwrap().is_none());
    loaded
        .upsert_resource(ResourceState::new("test.resource", "items.first", "mock"))
        .unwrap();
    let error = loaded.loaded_row_id(unrouted.as_inner()).unwrap_err();
    assert_eq!(error.id(), &unrouted);
}

#[test]
fn state_load_row_tokens_do_not_change_serialized_json() {
    let mut fixture = StateFile::new();
    fixture
        .upsert_resource(
            ResourceState::try_applied("test.resource", "old", "mock", "provider-id")
                .unwrap()
                .with_provider_instance_for_test(Some("west".into())),
        )
        .unwrap();
    let json = serde_json::to_string(&fixture).unwrap();
    let loaded = load_state(&json).unwrap();
    assert!(
        loaded
            .loaded_row_id(fixture.resources()[0].id().as_inner())
            .unwrap()
            .is_some()
    );
    assert_eq!(serde_json::to_string(&loaded).unwrap(), json);
}

#[test]
fn state_load_row_tokens_reject_in_memory_and_single_row_decoding() {
    let mut state = StateFile::new();
    let row: ResourceState = serde_json::from_value(
        serde_json::to_value(ResourceState::new("test.resource", "old", "mock")).unwrap(),
    )
    .unwrap();
    let id = row.id();
    state.upsert_resource(row).unwrap();
    let error = state.loaded_row_id(id.as_inner()).unwrap_err();
    assert_eq!(error.id(), &id);
    assert!(error.to_string().contains("not read from a state document"));
}
fn wait_dependency_document(version: u32) -> serde_json::Value {
    let address = serde_json::json!({
        "provider": "mock", "resource_type": "test.resource", "identity": "v"
    });
    let mut dependency = address.clone();
    if version == 23 {
        dependency["kind"] = serde_json::json!("OrderOnlyThroughWait");
    }
    serde_json::json!({
        "version": version, "exports_version": 1, "serial": 1,
        "lineage": "wait-dependency-kinds", "carina_version": "test", "exports": {},
        "resources": [{
            "provider": "mock", "resource_type": "test.resource", "identity": "e",
            "current": {"kind": "applied", "identifier": "e-id", "attributes": {}, "nested_write_only": {}},
            "dependency_bindings": [dependency.clone()],
            "directives": {"depends_on": [address]},
            "deposed": [{"key": "old", "identifier": "old-e", "attributes": {}, "dependency_bindings": [dependency]}]
        }]
    })
}

#[test]
fn wait_dependency_state_v23_round_trip_records_kinds_only_for_value_bindings() {
    let document = wait_dependency_document(23);
    let state = load_state(&document.to_string()).unwrap();
    let encoded = serde_json::to_value(&state).unwrap();
    assert_eq!(encoded["version"], 23);
    for dependencies in [
        &encoded["resources"][0]["dependency_bindings"],
        &encoded["resources"][0]["deposed"][0]["dependency_bindings"],
    ] {
        assert_eq!(dependencies[0]["kind"], "OrderOnlyThroughWait");
    }
    assert_eq!(
        encoded["resources"][0]["directives"]["depends_on"],
        serde_json::json!([{
            "provider": "mock", "resource_type": "test.resource", "identity": "v"
        }])
    );
    assert_eq!(
        serde_json::to_value(load_state(&encoded.to_string()).unwrap()).unwrap(),
        encoded
    );
    for path in ["current", "deposed"] {
        let mut earlier_v23 = document.clone();
        let dependencies = match path {
            "current" => &mut earlier_v23["resources"][0]["dependency_bindings"],
            "deposed" => &mut earlier_v23["resources"][0]["deposed"][0]["dependency_bindings"],
            _ => unreachable!(),
        };
        dependencies[0].as_object_mut().unwrap().remove("kind");
        let state = load_state(&earlier_v23.to_string()).unwrap();
        let encoded = serde_json::to_value(&state).unwrap();
        let dependency = match path {
            "current" => &encoded["resources"][0]["dependency_bindings"][0],
            "deposed" => &encoded["resources"][0]["deposed"][0]["dependency_bindings"][0],
            _ => unreachable!(),
        };
        assert_eq!(dependency["kind"], "NotRecorded", "v23 {path}: {encoded:#}");

        for kind in [serde_json::json!("UnknownKind"), serde_json::Value::Null] {
            let mut invalid = document.clone();
            match path {
                "current" => invalid["resources"][0]["dependency_bindings"][0]["kind"] = kind,
                "deposed" => {
                    invalid["resources"][0]["deposed"][0]["dependency_bindings"][0]["kind"] = kind
                }
                _ => unreachable!(),
            }
            assert!(
                load_state(&invalid.to_string()).is_err(),
                "v23 {path}: {invalid:#}"
            );
        }
    }
}

#[test]
fn wait_dependency_state_v22_decodes_not_recorded_kinds_and_plain_directives() {
    let document = wait_dependency_document(22);
    let state = load_state(&document.to_string()).unwrap();
    let encoded = serde_json::to_value(&state).unwrap();
    assert_eq!(encoded["version"], 23);
    for dependencies in [
        &encoded["resources"][0]["dependency_bindings"],
        &encoded["resources"][0]["deposed"][0]["dependency_bindings"],
    ] {
        assert_eq!(dependencies[0]["kind"], "NotRecorded");
    }
    assert_eq!(
        encoded["resources"][0]["directives"]["depends_on"],
        document["resources"][0]["directives"]["depends_on"]
    );
}

#[test]
fn wait_dependency_state_v22_overwrites_stray_current_and_deposed_kinds() {
    let mut document = wait_dependency_document(22);
    document["resources"][0]["dependency_bindings"][0]["kind"] =
        serde_json::json!("OrderOnlyThroughWait");
    document["resources"][0]["deposed"][0]["dependency_bindings"][0]["kind"] =
        serde_json::json!("OrderOnlyThroughWait");

    let state = load_state(&document.to_string()).unwrap();
    let dependency = ResolvedResourceId::with_provider_identity("mock", "test.resource", "v", None);
    let row = &state.resources()[0];
    for dependencies in [
        &row.dependency_bindings,
        &row.deposed[0].dependency_bindings,
    ] {
        assert_eq!(
            dependencies.kind(&dependency),
            Some(carina_core::resource::StateDependencyKind::NotRecorded)
        );
    }
}

#[test]
fn wait_dependency_state_v22_overwrites_bogus_deposed_kind_before_decoding() {
    let mut document = wait_dependency_document(22);
    document["resources"][0]["deposed"][0]["dependency_bindings"][0]["kind"] =
        serde_json::json!("Bogus");

    let state = load_state(&document.to_string()).unwrap();
    let dependency = ResolvedResourceId::with_provider_identity("mock", "test.resource", "v", None);
    assert_eq!(
        state.resources()[0].deposed[0]
            .dependency_bindings
            .kind(&dependency),
        Some(carina_core::resource::StateDependencyKind::NotRecorded)
    );
}

#[test]
fn wait_dependency_state_v21_decodes_dependency_entries_as_not_recorded() {
    let document = wait_dependency_document(21);
    let state = load_state(&document.to_string()).unwrap();
    let dependency = ResolvedResourceId::with_provider_identity("mock", "test.resource", "v", None);
    let row = &state.resources()[0];
    for dependencies in [
        &row.dependency_bindings,
        &row.deposed[0].dependency_bindings,
    ] {
        assert_eq!(
            dependencies.kind(&dependency),
            Some(carina_core::resource::StateDependencyKind::NotRecorded)
        );
    }
}
use create_writeback_fixtures::{
    create_attempt_for_test, create_fixture_provider, create_request_for_test,
    dispatched_create_failure_for_test, ready_for_test, resumed_create_observation_for_test,
};

fn accepted_attributes_for_test(request: &AcceptedRequest) -> IndexMap<String, Value> {
    request
        .resolved_desired_attributes()
        .values()
        .iter()
        .map(|(key, value)| (key.clone(), value.to_value_at(key).unwrap()))
        .collect()
}

fn accepted_grafted_tags_update_for_test(
    resource: &ResolvedResource,
    state: &State,
    grafted: &[LeafPath],
) -> AcceptedRequest {
    use carina_core::resource::ParsedIgnorePathSegment;
    use carina_core::schema::{
        LeafPathSegment, PatternAttributeSchema, PatternAttributeType, PatternResourceSchema,
        PatternStructField,
    };

    fn value_type(value: &Value, path: &[LeafPathSegment]) -> PatternAttributeType {
        let Some((segment, rest)) = path.split_first() else {
            return carina_core::test_utils::fixture_value_type(value);
        };
        let Value::Concrete(ConcreteValue::Map(values)) = value else {
            panic!("grafted fixture path traverses an object");
        };
        match segment {
            LeafPathSegment::StructField(field) => PatternAttributeType::struct_(
                "GraftedStateFixture",
                values
                    .iter()
                    .map(|(key, value)| {
                        let ty = if key == field {
                            value_type(value, rest)
                        } else {
                            carina_core::test_utils::fixture_value_type(value)
                        };
                        PatternStructField::optional(key, ty).build()
                    })
                    .collect(),
            ),
            LeafPathSegment::MapKey(selected) => {
                let mut types = values
                    .iter()
                    .map(|(key, value)| {
                        if key == selected.expose_plaintext() {
                            value_type(value, rest)
                        } else {
                            carina_core::test_utils::fixture_value_type(value)
                        }
                    })
                    .collect::<Vec<_>>();
                let inner = if types.len() == 1 {
                    types.pop().unwrap()
                } else {
                    // Preserve heterogeneous provider lists instead of using
                    // the two-arm String/List canonicalization shorthand.
                    types.extend([PatternAttributeType::bool(), PatternAttributeType::int()]);
                    PatternAttributeType::union(types)
                };
                PatternAttributeType::map(inner)
            }
            LeafPathSegment::ListIndex(_) => panic!("authored ignore paths cannot index lists"),
        }
    }

    let mut desired = resource.as_resource().clone();
    desired.directives.ignore_changes = grafted
        .iter()
        .map(|path| {
            let mut segments = vec![ParsedIgnorePathSegment::Attribute("tags".into())];
            segments.extend(path.segments().iter().map(|segment| match segment {
                LeafPathSegment::StructField(name) => {
                    ParsedIgnorePathSegment::Attribute(name.clone())
                }
                LeafPathSegment::MapKey(key) => {
                    ParsedIgnorePathSegment::MapKey(key.expose_plaintext().into())
                }
                LeafPathSegment::ListIndex(index) => ParsedIgnorePathSegment::ListIndex(*index),
            }));
            serde_json::from_value(serde_json::json!({ "segments": segments })).unwrap()
        })
        .collect();
    let [path] = grafted else {
        panic!("fixture declares one grafted path");
    };
    let schema = PatternResourceSchema::new(&resource.id.resource_type)
        .attribute(
            PatternAttributeSchema::optional(
                "tags",
                value_type(&desired.attributes["tags"], path.segments()),
            )
            .build(),
        )
        .validate()
        .unwrap();
    let mut schemas = SchemaRegistry::new();
    schemas.insert(&resource.id.provider, schema);
    let from = state.to_snapshot();
    let request = AcceptedRequest::from_update_permit_for_test(
        &prepared_write::update_permit_with_schemas(&desired, from, &["tags"], &schemas),
    );
    let AcceptedRequestKind::Update { sent, .. } = request.kind() else {
        panic!("expected prepared update");
    };
    assert_eq!(sent["tags"].grafted_leaves(), grafted);
    request
}

fn desired_value_comparison_for_test(
    schema: Option<&ResourceSchema>,
) -> DesiredValueComparison<'_> {
    DesiredValueComparison { schema }
}

use carina_core::resource::Directives;
use carina_core::resource::{
    DeferredValue, PendingReRead, ReReadReason, ResolvedDependencies, SnapshotLeaf,
    absolute_binding_address_for_test,
};
use carina_core::schema::{
    PatternAttributeSchema, PatternAttributeType, PatternResourceSchema, PatternStructField,
};
use indexmap::IndexMap;
use std::collections::{BTreeSet, HashMap, HashSet};

fn moved_create_orphan_state(kind: &str) -> (StateFile, ResolvedResourceId, Current) {
    let mut current = serde_json::json!({
        "kind": kind,
        "started_at": "2026-10-23T08:00:00Z"
    });
    if kind == "create_in_flight" {
        current["envelope"] = serde_json::json!({
            "token": "opaque-token",
            "identifier": "issued-id",
            "write_only": {"password": "sent"},
            "secrets": {}
        });
    }
    let row: ResourceState = serde_json::from_value(serde_json::json!({
        "resource_type": "test.Resource",
        "identity": "payload-address",
        "provider": "mock",
        "current": current,
        "directives": {"provider_instance": "payload-route"}
    }))
    .unwrap();
    let id = ResolvedResourceId::with_provider_identity(
        "mock",
        "test.Resource",
        "row-address",
        Some("payload-route".to_owned()),
    );
    let effect: carina_core::effect::Effect = carina_core::effect::Effect::Move(
        carina_core::effect::MoveEdge::for_test(row.id(), id.clone(), None),
    );
    let row = row.moved(&effect.move_authority().unwrap()).unwrap();
    let decoded: ResourceState =
        serde_json::from_value(serde_json::to_value(&row).unwrap()).unwrap();
    let expected = match decoded.current() {
        CurrentInstance::CreateInFlight { pending } => Current::create_in_flight(pending.clone()),
        CurrentInstance::CreateOutcomeUnknown { unknown } => {
            Current::create_outcome_unknown(unknown.clone())
        }
        _ => panic!("expected persisted create continuation"),
    };
    let payload_id = match row.current() {
        CurrentInstance::CreateInFlight { pending } => pending.id(),
        CurrentInstance::CreateOutcomeUnknown { unknown } => unknown.id(),
        _ => panic!("expected in-memory create continuation"),
    };
    assert_eq!(payload_id, id.as_inner());
    let mut state = StateFile::new();
    state.upsert_resource(row).unwrap();
    (state, id, expected)
}

#[test]
fn issue_4491_cached_orphans_preserve_moved_create_row_address() {
    for kind in ["create_in_flight", "create_outcome_unknown"] {
        let (state, id, expected) = moved_create_orphan_state(kind);
        let orphans = state.build_orphans(&HashSet::new());
        let entries: Vec<_> = orphans.iter().collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, id.as_inner());
        carina_core::assert_differ_eq!(entries[0].1.current(), &expected);
    }
}

#[test]
fn issue_4491_prepared_orphans_preserve_moved_create_row_address() {
    use crate::{PreparedRows, ResolvedRemovedClaims};
    for kind in ["create_in_flight", "create_outcome_unknown"] {
        let (state, id, expected) = moved_create_orphan_state(kind);
        let prepared = PreparedRows::from_state(
            Some(&state),
            &ResolvedRemovedClaims::resolve(&[], Some(&state)),
        );
        let entries: Vec<_> = prepared
            .refreshable
            .build_orphans(&HashSet::new())
            .into_iter()
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(&entries[0].0, &id);
        carina_core::assert_differ_eq!(entries[0].1.current(), &expected);
    }
}

#[test]
fn round2_3_full_state_and_export_display_keep_main_namespace_error_text() {
    let mut state = serde_json::to_value(StateFile::new()).unwrap();
    state["exports"] = serde_json::json!({"value": {"$enum": {}}});
    let root_bytes = serde_json::to_vec(&state).unwrap();
    let state_error = load_state_bytes(&root_bytes).unwrap_err().to_string();
    let display_error = PublishedExports::from_state_bytes(&root_bytes)
        .unwrap_err()
        .to_string();
    state["exports"] = serde_json::json!({"value": {"private_member": [{"$enum": {}}]}});
    let nested_bytes = serde_json::to_vec(&state).unwrap();
    assert_eq!(
        load_state_bytes(&nested_bytes).unwrap_err().to_string(),
        state_error
    );
    assert_eq!(
        PublishedExports::from_state_bytes(&nested_bytes)
            .unwrap_err()
            .to_string(),
        display_error
    );
}

#[test]
fn destroy_keeps_an_undeleted_identifierless_orphan_as_an_ordering_target() {
    use carina_core::{executor::DeleteScheduler, planning_state::DestroyPlan};
    let kept_id = ResolvedResourceId::with_provider_identity("mock", "test.Bucket", "kept", None);
    let mut target =
        ResourceState::try_applied("test.Bucket", "target", "mock", "target-id").unwrap();
    target.dependency_bindings =
        StateDestroyDependencies::from_test_dependencies([kept_id.clone()]);
    let kept = ResourceState::from_provider_state(
        "test.Bucket",
        "kept",
        "mock",
        &SnapshotState::existing(kept_id.as_inner().clone(), HashMap::new()),
    )
    .unwrap();
    let mut state = StateFile::new();
    state.upsert_resource(target).unwrap();
    state.upsert_resource(kept).unwrap();
    let resource = Resource::with_provider("mock", "test.Bucket", "target", None);
    let current = HashMap::from([
        (
            resource.id.clone(),
            state.build_state_for_resource(&resource.id),
        ),
        (
            kept_id.as_inner().clone(),
            state.build_state_for_resource(kept_id.as_inner()),
        ),
    ]);
    let mut configuration = carina_core::parser::ExpandedInferredFile::default();
    configuration.resources.push(resource.clone());
    let graph = carina_core::resolved_graph::resolve_expanded_graph(configuration.into()).unwrap();
    let rows = state.planning_rows_after_refresh(&current);
    let plan = DestroyPlan::from_state(
        rows.iter()
            .map(carina_core::state_row_configuration::StateRowAddress::from_row)
            .filter(|id| id.as_resolved().as_inner() == &resource.id)
            .collect(),
        &current,
        &rows,
        &carina_core::state_row_configuration::StateRowConfiguration::resolve(
            &graph,
            &carina_core::effect::ResolvedMovePairs::from_addressed_moves(
                carina_core::effect::AddressedMoves::preserve_addresses(&[]),
            ),
            &rows
                .iter()
                .map(carina_core::state_row_configuration::StateRowAddress::from_row)
                .collect(),
            &SchemaRegistry::new(),
        )
        .unwrap(),
        &SchemaRegistry::new(),
    )
    .unwrap();
    let scheduler = DeleteScheduler::for_destroy(&plan).unwrap();
    assert!(
        scheduler.analysis().unresolved_delete_ordering().is_empty(),
        "main retains every undeleted current row, including an identifierless orphan"
    );
}

#[test]
fn destroy_refresh_projection_uses_the_stored_route_observation() {
    use carina_core::effect::{Effect, EffectGeneration};
    use carina_core::planning_state::DestroyPlan;
    let make_current = |route: &str, identifier: &str| {
        let id =
            ResourceId::with_provider_identity("mock", "test.Bucket", "stored", Some(route.into()));
        let state = SnapshotState::existing(id.clone(), HashMap::new()).with_identifier(identifier);
        (id, Current::from_snapshot(state))
    };
    let current = HashMap::from([
        make_current("east", "canonical-east"),
        make_current("west", "canonical-west"),
    ]);
    // Choose the second key so a routing-agnostic first match is always wrong,
    // regardless of the HashMap's random iteration order.
    let id = current.keys().nth(1).unwrap().clone();
    let Current::Present(expected) = &current[&id] else {
        unreachable!()
    };
    let mut row =
        ResourceState::try_applied("test.Bucket", "stored", "mock", "persisted-id").unwrap();
    row = row.with_provider_instance_for_test(id.provider_instance.clone());
    let mut state = StateFile::new();
    state.upsert_resource(row).unwrap();
    let before = serde_json::to_value(&state).unwrap();
    let resource = Resource::from_id(id.clone());
    let mut configuration = carina_core::parser::ExpandedInferredFile::default();
    configuration.resources.push(resource.clone());
    let graph = carina_core::resolved_graph::resolve_expanded_graph(configuration.into()).unwrap();
    let rows = state.planning_rows_after_refresh(&current);
    let plan = DestroyPlan::from_state(
        rows.iter()
            .map(carina_core::state_row_configuration::StateRowAddress::from_row)
            .filter(|id| id.as_resolved().as_inner() == &resource.id)
            .collect(),
        &current,
        &rows,
        &carina_core::state_row_configuration::StateRowConfiguration::resolve(
            &graph,
            &carina_core::effect::ResolvedMovePairs::from_addressed_moves(
                carina_core::effect::AddressedMoves::preserve_addresses(&[]),
            ),
            &rows
                .iter()
                .map(carina_core::state_row_configuration::StateRowAddress::from_row)
                .collect(),
            &SchemaRegistry::new(),
        )
        .unwrap(),
        &SchemaRegistry::new(),
    )
    .unwrap();
    assert!(matches!(plan.plan().effects(), [Effect::Delete {
        id: target, identifier, generation: EffectGeneration::Current, ..
    }] if target.as_inner() == &id && identifier == expected.identifier()));
    assert_eq!(
        serde_json::to_value(&state).unwrap(),
        before,
        "planning must not persist refresh or change serial"
    );
}

#[test]
fn destroy_refresh_projection_rejects_an_observation_from_another_instance() {
    use carina_core::planning_state::{DestroyPlan, DestroyPlanError};

    let mut row =
        ResourceState::try_applied("test.Bucket", "stored", "mock", "persisted-east").unwrap();
    row = row.with_provider_instance_for_test(Some("east".into()));
    let mut state = StateFile::new();
    state.upsert_resource(row).unwrap();
    let before = serde_json::to_value(&state).unwrap();
    let current = HashMap::from(["west", "north"].map(|instance| {
        let id = ResourceId::with_provider_identity(
            "mock",
            "test.Bucket",
            "stored",
            Some(instance.into()),
        );
        let observation = SnapshotState::existing(id.clone(), HashMap::new())
            .with_identifier(format!("canonical-{instance}"));
        (id, Current::from_snapshot(observation))
    }));
    // The old fallback always selects this entry, whatever the map's iteration order.
    let resource = Resource::from_id(current.keys().next().unwrap().clone());
    let mut configuration = carina_core::parser::ExpandedInferredFile::default();
    configuration.resources.push(resource.clone());
    let graph = carina_core::resolved_graph::resolve_expanded_graph(configuration.into()).unwrap();
    let rows = state.planning_rows_after_refresh(&current);
    let result = DestroyPlan::from_state(
        rows.iter()
            .map(carina_core::state_row_configuration::StateRowAddress::from_row)
            .collect(),
        &current,
        &rows,
        &carina_core::state_row_configuration::StateRowConfiguration::resolve(
            &graph,
            &carina_core::effect::ResolvedMovePairs::from_addressed_moves(
                carina_core::effect::AddressedMoves::preserve_addresses(&[]),
            ),
            &rows
                .iter()
                .map(carina_core::state_row_configuration::StateRowAddress::from_row)
                .collect(),
            &SchemaRegistry::new(),
        )
        .unwrap(),
        &SchemaRegistry::new(),
    );
    assert!(
        matches!(result, Err(DestroyPlanError::State(ref errors))
            if matches!(errors.as_slice(), [error]
                if error.kind == carina_core::plan::PlanErrorKind::MissingProviderIdentifier
                    && error.resource_id.provider_instance.as_deref() == Some("east"))),
        "another instance's observation must not replace the persisted target"
    );
    assert_eq!(serde_json::to_value(&state).unwrap(), before);
}

#[test]
fn destroy_refresh_projection_preserves_persisted_deposed_error_context() {
    let mut row =
        ResourceState::try_applied("test.Bucket", "stored", "mock", "persisted-id").unwrap();
    row.deposed.push(DeposedInstance::from_persisted_json(
        DeposedKey::new_unique(),
        String::new(),
        None,
        HashMap::new(),
        Default::default(),
    ));
    let state = StateFile::from_unchecked_resources_for_test(vec![row]);
    let id = ResourceId::with_provider_identity("mock", "test.Bucket", "stored", None);
    let current = HashMap::from([(
        id.clone(),
        Current::from_snapshot(
            SnapshotState::existing(id, HashMap::new()).with_identifier("canonical-id"),
        ),
    )]);
    let rows = state.planning_rows_after_refresh(&current);
    let (effects, errors) =
        carina_core::planning_state::deposed_delete_effects_for_row(&rows[0], &[]);
    assert!(effects.is_empty());
    assert!(
        matches!(&errors[..], [carina_core::plan::PlanError {
        kind: carina_core::plan::PlanErrorKind::MissingDeposedProviderIdentifier {
            current_identifier: Some(identifier), ..
        }, ..
    }] if identifier.as_str() == "persisted-id"),
        "refresh must preserve main's persisted-generation diagnostic context"
    );
}

fn published_exports_from_state(state: &StateFile) -> PublishedExports {
    let bytes = carina_core::utils::pretty_with_newline_bytes(state)
        .expect("test state must serialize with the state writer encoding");
    PublishedExports::from_state_bytes(&bytes).expect("serialized test exports must decode")
}

// Preserve the original decoder-fixture assertions while exercising admission
// before exposing their decoded maps to resolver fixtures.
trait PublishedFixtureBindings {
    fn build_remote_bindings(&self) -> std::collections::BTreeMap<String, Value>;
}
impl PublishedFixtureBindings for PublishedExports {
    fn build_remote_bindings(&self) -> std::collections::BTreeMap<String, Value> {
        let context =
            carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let admitted =
            carina_core::validation::deferred_types::with_session_for_test(&context, |session| {
                carina_core::upstream_exports::ResolvedUpstreamSource::for_test("upstream", None)
                    .decode_and_admit(
                        self.values()
                            .iter()
                            .map(|(key, value)| (key.clone(), value)),
                        session,
                    )
            })
            .expect("fixture published values pass admission");
        (*admitted).clone()
    }
}

fn persisted_prevent_destroy_json(directives: &PersistedDirectives) -> serde_json::Value {
    serde_json::to_value(directives)
        .expect("persisted directives must serialize")["prevent_destroy"]
        .clone()
}

fn exact_comparison_context() -> carina_core::differ::ObservationComparison<'static> {
    carina_core::differ::exact_comparison_context_for_tests()
}

#[test]
fn carried_reference_list_keeps_removal_provenance_across_alias_and_arn() {
    use carina_core::explicit::ExplicitFields;
    use carina_core::schema::{
        AttributeSchema, AttributeType, ResourceSchema, StructField, TypeIdentity,
    };
    let schema = ResourceSchema::new("keys.Resource")
        .attribute(
            AttributeSchema::optional(
                "rules",
                AttributeType::unordered_list(AttributeType::struct_(
                    "Rule",
                    vec![
                        StructField::optional(
                            "key",
                            AttributeType::reference(
                                TypeIdentity::new(Some("test"), ["keys", "Key"], "Reference"),
                                None,
                                None,
                            ),
                        )
                        .build(),
                        StructField::optional("removed", AttributeType::string()).build(),
                    ],
                )),
            )
            .build(),
        )
        .validate()
        .unwrap();
    let rules = |key: &str, removed: bool| {
        let mut fields = IndexMap::from([(
            "key".into(),
            Value::Concrete(ConcreteValue::String(key.into())),
        )]);
        if removed {
            fields.insert(
                "removed".into(),
                Value::Concrete(ConcreteValue::String("keep retrying".into())),
            );
        }
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(fields),
        )]))
    };
    let old = Resource::with_provider("test", "keys.Resource", "example", None)
        .with_attribute("rules", rules("alias/old", true));
    let before =
        State::existing(old.id.clone(), old.resolved_attributes()).with_identifier("id-123");
    let prior = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&old),
        &before,
        None,
        Some(schema.as_schema()),
        RowBasis::Imported,
        None,
    )
    .unwrap();
    for (desired_key, drifted) in [
        ("alias/old", false),
        ("alias/new", false),
        ("alias/old", true),
        ("alias/new", true),
    ] {
        let desired = Resource::with_provider("test", "keys.Resource", "example", None)
            .with_attribute("rules", rules(desired_key, false));
        let mut fresh = State::existing(
            old.id.clone(),
            HashMap::from([("rules".into(), rules("key/a", true))]),
        )
        .with_identifier("id-123");
        if drifted {
            let Value::Concrete(ConcreteValue::List(items)) =
                fresh.attributes.get_mut("rules").unwrap()
            else {
                unreachable!()
            };
            let Value::Concrete(ConcreteValue::Map(fields)) = &mut items[0] else {
                unreachable!()
            };
            fields.insert(
                "removed".into(),
                Value::Concrete(ConcreteValue::String("changed outside the plan".into())),
            );
        }
        let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
            &resolved(&desired),
            &fresh,
            Some(&prior),
            Some(schema.as_schema()),
            RowBasis::Carried,
            None,
        )
        .unwrap();
        let ExplicitFields::Struct { children } = row.stored_explicit.authored_for_assertion()
        else {
            panic!("resource authoring")
        };
        if row.stored_explicit.pending_for_assertion().is_some() {
            assert_pending_rules(&row, &[&["removed"]]);
        } else {
            let ExplicitFields::ListElements { elements } = &children["rules"] else {
                panic!("removal evidence lost for {desired_key}");
            };
            assert!(
                matches!(&elements[0], ExplicitFields::Struct { children } if children.contains_key("removed")),
                "{elements:?}"
            );
        }
    }
}

fn resource_state_from_provider_state_for_resource_and_schema_for_test<
    S: Clone,
    P: StateValueLeaf,
>(
    resource: &carina_core::resource::ResolvedResource<S>,
    state: &State<P>,
    existing: Option<&ResourceState>,
    schema: Option<&carina_core::schema::CompiledResourceSchema>,
    row_basis: RowBasis<'_>,
    preferred_hashes: Option<&PersistedAttributes>,
) -> Result<ResourceState, ResourceStateEncodingError> {
    let final_desired =
        FinalDesiredValues::for_test([(resource.id.clone(), resource.attributes.clone())]);
    ResourceState::from_provider_state_with_final_desired(
        resource,
        state,
        existing,
        schema,
        row_basis,
        Some(&final_desired),
        preferred_hashes,
        &exact_comparison_context(),
    )
}

fn resource_state_from_observation_for_test<S: Clone>(
    resource: &carina_core::resource::ResolvedResource<S>,
    identified: &carina_core::provider::HostIdentifiedCreate,
    existing: Option<&ResourceState>,
    schema: Option<&carina_core::schema::CompiledResourceSchema>,
    preferred_hashes: Option<&PersistedAttributes>,
) -> Result<ResourceState, ResourceStateEncodingError> {
    let final_desired =
        FinalDesiredValues::for_test([(resource.id.clone(), resource.attributes.clone())]);
    ResourceState::from_observation_with_final_desired(
        resource,
        identified,
        existing,
        schema,
        Some(&final_desired),
        preferred_hashes,
        &exact_comparison_context(),
    )
}

fn diff<P: StateValueLeaf>(
    desired: &carina_core::resource::ResolvedResource,
    current: &State<P>,
    saved_attrs: &carina_core::provider::LiftedSavedAttrs,
    prev_explicit: Option<&carina_core::explicit::ExplicitFieldsView>,
    schema: Option<&carina_core::schema::CompiledResourceSchema>,
) -> carina_core::differ::Diff {
    carina_core::differ::diff_for_test(
        desired,
        current,
        saved_attrs,
        prev_explicit,
        schema,
        &carina_core::references::prepare_empty_for_tests(),
    )
    .unwrap()
}

#[test]
fn current_state_preserves_all_three_prevent_destroy_states() {
    let row = |identity: &str, prevent_destroy: serde_json::Value| {
        serde_json::json!({
            "resource_type": "test.Resource",
            "identity": identity,
            "provider": "mock",
            "current": {
                "kind": "applied",
                "identifier": format!("provider-{identity}"),
                "attributes": {},
                "nested_write_only": {}
            },
            "directives": {"prevent_destroy": prevent_destroy}
        })
    };
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "current-tri-state",
        "carina_version": "test",
        "resources": [
            row("unspecified", serde_json::json!({"kind": "unspecified"})),
            row("explicit-false", serde_json::json!({"kind": "explicit", "value": false})),
            row("explicit-true", serde_json::json!({"kind": "explicit", "value": true}))
        ],
        "exports": {}
    });

    let state = load_state(&json.to_string()).expect("current tri-state directives must decode");

    let settings = state
        .resources()
        .iter()
        .map(|row| {
            (
                row.identity.as_str(),
                persisted_prevent_destroy_json(&row.directives),
            )
        })
        .collect::<HashMap<_, _>>();
    assert_eq!(
        settings["unspecified"],
        serde_json::json!({"kind": "unspecified"})
    );
    assert_eq!(
        settings["explicit-false"],
        serde_json::json!({"kind": "explicit", "value": false})
    );
    assert_eq!(
        settings["explicit-true"],
        serde_json::json!({"kind": "explicit", "value": true})
    );
    serde_json::to_value(&state).expect("current state must be writable");
}

#[test]
fn create_outcome_unknown_row_round_trips_without_identifier_or_token() {
    use carina_core::resource::Current;

    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "unknown-create",
        "carina_version": "test",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "unknown",
            "provider": "mock",
            "current": {
                "kind": "create_outcome_unknown",
                "started_at": "2026-10-23T08:00:00Z"
            },
            "directives": {"provider_instance": "issuing"},
            "binding": "unknown_binding",
            "deposed": [{
                "key": "00000000-0000-4000-8000-000000000001",
                "identifier": "old-id",
                "provider_instance": "old-route",
                "attributes": {},
                "dependency_bindings": []
            }]
        }],
        "exports": {}
    });
    let state = load_state(&json.to_string()).expect("current outcome-unknown state must load");
    let id = ResourceId::with_provider_identity(
        "mock",
        "test.Resource",
        "unknown",
        Some("issuing".into()),
    );

    let Current::CreateOutcomeUnknown(unknown) = state.build_state_for_resource(&id) else {
        panic!("the token-less protected row must retain its typed lifecycle state")
    };
    assert_eq!(unknown.id(), &id);
    assert_eq!(unknown.started_at().as_str(), "2026-10-23T08:00:00Z");
    let row = state
        .find_resource_for_id(&id)
        .expect("outcome-unknown row remains addressable");
    assert_eq!(row.identifier(), None);
    assert!(row.refreshable().is_none());
    assert_eq!(
        row.binding.as_ref().map(|binding| binding.as_str()),
        Some("unknown_binding")
    );
    assert_eq!(row.deposed.len(), 1);

    let encoded = serde_json::to_value(&state).expect("v23 state must serialize");
    assert_eq!(encoded["version"], serde_json::json!(23));
    assert_eq!(
        encoded["resources"][0]["current"],
        serde_json::json!({
            "kind": "create_outcome_unknown",
            "started_at": "2026-10-23T08:00:00Z"
        })
    );
    let reloaded =
        load_state(&encoded.to_string()).expect("serialized outcome-unknown row must reload");
    assert_eq!(
        serde_json::to_value(&state).unwrap(),
        serde_json::to_value(&reloaded).unwrap()
    );
}

#[test]
fn create_outcome_unknown_row_retains_recorded_issued_names() {
    let secret_name = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("secret-prefix-issued12".into()),
            )),
        )),
        None,
    )
    .unwrap();
    for issued_names in [
        serde_json::json!({}),
        serde_json::json!({"name": "a-804a0f92"}),
        serde_json::json!({"name": secret_name}),
    ] {
        let document = serde_json::json!({
            "version": StateFile::CURRENT_VERSION,
            "exports_version": PublishedExports::CURRENT_VERSION,
            "serial": 1,
            "lineage": "issued-names-unknown-create",
            "carina_version": "test",
            "resources": [{
                "resource_type": "test.resource",
                "identity": "r",
                "provider": "mock",
                "current": {
                    "kind": "create_outcome_unknown",
                    "started_at": "2026-12-20T00:00:00Z",
                    "issued_names": issued_names
                },
                "prefixes": {"name": "a-"}
            }],
            "exports": {}
        });
        let state = load_state(&document.to_string()).unwrap();
        let resource = Resource::with_provider("mock", "test.resource", "r", None);
        let Current::CreateOutcomeUnknown(unknown) = state.build_state_for_resource(&resource.id)
        else {
            panic!("loaded row must retain the unknown create outcome");
        };
        assert!(matches!(
            unknown.issued_names(),
            carina_core::provider::IssuedNames::Recorded(_)
        ));
        let resolved = resolved(&resource);
        let row = ResourceState::from_unknown_create_outcome(
            crate::CreateRowResources::new([&resolved])
                .outcome_unknown(&unknown)
                .unwrap(),
            Some(&state.resources()[0]),
            None,
            &exact_comparison_context(),
        );
        let current = serde_json::to_value(row.current()).unwrap();
        assert_eq!(current, document["resources"][0]["current"]);
        let encoded = serde_json::to_value(&state).unwrap();
        assert_eq!(encoded["resources"][0]["current"], current);
        let reloaded = load_state(&encoded.to_string()).unwrap();
        assert_eq!(serde_json::to_value(&reloaded).unwrap(), encoded);
    }
}

#[test]
fn create_outcome_unknown_row_rejects_identifier_and_token_fields() {
    let base = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "exclusive-unknown-create",
        "carina_version": "test",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "unknown",
            "provider": "mock",
            "current": {
                "kind": "create_outcome_unknown",
                "started_at": "2026-10-23T08:00:00Z"
            }
        }],
        "exports": {}
    });
    for forbidden in ["identifier", "token"] {
        let mut malformed = base.clone();
        malformed["resources"][0]["current"][forbidden] = serde_json::json!("forbidden");
        assert!(
            load_state(&malformed.to_string()).is_err(),
            "outcome-unknown current must reject {forbidden}"
        );
    }
}

#[test]
fn outcome_unknown_lookup_mints_the_only_forget_handle() {
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "forget-unknown-create",
        "carina_version": "test",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "unknown",
            "provider": "mock",
            "current": {
                "kind": "create_outcome_unknown",
                "started_at": "2026-10-23T08:00:00Z"
            }
        }],
        "exports": {}
    });
    let mut state = load_state(&json.to_string()).unwrap();
    let address = StateBlockAddress::new("mock", "test.Resource", "unknown");
    let id = ResourceId::with_provider_identity("mock", "test.Resource", "unknown", None);

    assert_eq!(
        state.import_target_disposition_for_id(&id),
        ImportTargetDisposition::ReplaceCreateOutcomeUnknown
    );
    let handle = state
        .find_outcome_unknown(&address)
        .expect("the protected row must mint a typed forget handle");
    let forgotten = StateFile::forget(handle);

    assert_eq!(forgotten.identity.as_str(), "unknown");
    assert!(
        state
            .find_resource_by_state_block_address(&address)
            .is_none()
    );
    assert_eq!(
        state.import_target_disposition_for_id(&id),
        ImportTargetDisposition::Vacant
    );
}

#[test]
fn outcome_unknown_forget_keeps_deposed_generations_in_a_shell() {
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "forget-unknown-create-with-deposed",
        "carina_version": "test",
        "resources": [
            {
                "resource_type": "test.Resource",
                "identity": "unknown",
                "provider": "mock",
                "current": {
                    "kind": "create_outcome_unknown",
                    "started_at": "2026-10-23T08:00:00Z"
                },
                "directives": { "provider_instance": "issuing" },
                "deposed": [{
                    "key": "00000000-0000-4000-8000-000000000001",
                    "identifier": "old-id",
                    "provider_instance": "old-route",
                    "attributes": {},
                    "dependency_bindings": [{
                        "provider": "mock", "resource_type": "test.Network", "identity": "network", "kind": "NotRecorded"
                    }]
                }]
            },
            {
                "resource_type": "test.Network",
                "identity": "network",
                "provider": "mock",
                "binding": "network",
                "current": {
                    "kind": "applied",
                    "identifier": "network-id",
                    "attributes": {},
                    "write_only_attributes": [],
                    "nested_write_only": {}
                }
            }
        ],
        "exports": {}
    });
    let mut state = load_state(&json.to_string()).unwrap();
    let address = StateBlockAddress::new("mock", "test.Resource", "unknown");
    let id = ResourceId::with_provider_identity(
        "mock",
        "test.Resource",
        "unknown",
        Some("issuing".to_string()),
    );

    let forgotten = StateFile::forget(
        state
            .find_outcome_unknown(&address)
            .expect("the protected row must mint a typed forget handle"),
    );

    assert!(matches!(
        forgotten.current(),
        CurrentInstance::CreateOutcomeUnknown { .. }
    ));
    let shell = state
        .find_resource_for_id(&id)
        .expect("forget must retain a shell for the deposed generation");
    assert!(matches!(shell.current(), CurrentInstance::None));
    assert_eq!(shell.deposed.len(), 1);
    assert_eq!(shell.deposed[0].identifier, "old-id");
    assert_eq!(
        shell.deposed[0].provider_instance.as_deref(),
        Some("old-route")
    );
    assert!(shell.deposed[0].dependency_bindings.contains(
        &ResolvedResourceId::with_provider_identity("mock", "test.Network", "network", None)
    ));
}

#[test]
fn outcome_unknown_lookup_rejects_normal_and_missing_rows_with_removed_hint() {
    let mut state = StateFile::new();
    state
        .upsert_resource(
            ResourceState::try_applied("test.Resource", "normal", "mock", "provider-id").unwrap(),
        )
        .unwrap();
    let normal = StateBlockAddress::new("mock", "test.Resource", "normal");
    let missing = StateBlockAddress::new("mock", "test.Resource", "missing");
    let normal_id = ResourceId::with_provider_identity("mock", "test.Resource", "normal", None);

    assert_eq!(
        state.import_target_disposition_for_id(&normal_id),
        ImportTargetDisposition::Occupied
    );
    let normal_error = state.find_outcome_unknown(&normal).unwrap_err();
    assert_eq!(
        normal_error.kind(),
        NotOutcomeUnknownKind::DifferentLifecycle
    );
    assert!(
        normal_error
            .display_with_project_dir(std::path::Path::new("infra/production project"))
            .to_string()
            .contains("`carina state forget mock.test.Resource normal 'infra/production project'`")
    );
    assert_eq!(
        normal_error.to_string(),
        "no state row at this address is a create whose outcome is unknown"
    );

    let missing_error = state.find_outcome_unknown(&missing).unwrap_err();
    assert_eq!(missing_error.kind(), NotOutcomeUnknownKind::Missing);
    assert!(
        missing_error
            .display_with_project_dir(std::path::Path::new("."))
            .to_string()
            .contains("removed { from = mock.test.Resource 'missing' }")
    );
    assert_eq!(
        missing_error.to_string(),
        "no state row exists at this address"
    );
}

#[test]
fn current_state_rejects_partial_read_marker_with_empty_missing_attributes() {
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "current-empty-partial-read-lineage",
        "carina_version": "test",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "example",
            "provider": "mock",
            "current": {
                "kind": "applied",
                "identifier": "cloud-id",
                "attributes": { "name": "example" },
                "nested_write_only": {},
                "partial_read": {
                    "pending": {
                        "reason": {
                            "kind": "incomplete",
                            "detail": "provider omitted every computed attribute"
                        }
                    },
                    "missing_attributes": []
                }
            }
        }],
        "exports": {}
    });

    let message = invalid_state_json_message(load_state(&json.to_string()));

    assert!(
        message.contains("partial-read marker must contain at least one missing attribute"),
        "unexpected state-load error: {message}",
    );
}

#[test]
fn restore_partial_read_markers_shrinks_and_clears_resolved_attributes() {
    let shrinking_id =
        ResourceId::with_provider_identity("mock", "test.Resource", "shrinking", None);
    let clearing_id = ResourceId::with_provider_identity("mock", "test.Resource", "clearing", None);
    let pending = PendingReRead::read_failed("temporary provider read failure");

    let mut shrinking_row =
        ResourceState::try_applied("test.Resource", "shrinking", "mock", "shrinking-id")
            .expect("fixture identifier is non-empty");
    shrinking_row.set_partial_read_for_test(PartialReadMarker::new(
        pending.clone(),
        BTreeSet::from(["resolved".to_string(), "still_missing".to_string()]),
    ));
    let mut clearing_row =
        ResourceState::try_applied("test.Resource", "clearing", "mock", "clearing-id")
            .expect("fixture identifier is non-empty");
    clearing_row.set_partial_read_for_test(PartialReadMarker::new(
        PendingReRead::not_found(),
        BTreeSet::from(["resolved".to_string()]),
    ));

    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(shrinking_row)
        .expect("shrinking fixture row is unique");
    state_file
        .upsert_resource(clearing_row)
        .expect("clearing fixture row is unique");

    let resolved_value: Value = Value::Concrete(ConcreteValue::String("now-known".into()));
    let mut refreshed = HashMap::from([
        (
            shrinking_id.clone(),
            State::existing(
                shrinking_id.clone(),
                HashMap::from([("resolved".to_string(), resolved_value.clone())]),
            )
            .with_identifier("shrinking-id"),
        ),
        (
            clearing_id.clone(),
            State::existing(
                clearing_id.clone(),
                HashMap::from([("resolved".to_string(), resolved_value)]),
            )
            .with_identifier("clearing-id"),
        ),
    ]);

    state_file.restore_partial_read_markers_in(refreshed.iter_mut());

    let marker = refreshed[&shrinking_id]
        .partial_read
        .as_ref()
        .expect("an unresolved attribute keeps the marker");
    assert_eq!(marker.pending(), &pending);
    assert_eq!(
        marker.missing_attributes(),
        &BTreeSet::from(["still_missing".to_string()])
    );
    assert!(
        refreshed[&clearing_id].partial_read.is_none(),
        "resolving every missing attribute must clear the marker"
    );
}

#[test]
fn current_applied_row_without_nested_write_only_is_rejected() {
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "current-missing-provenance-lineage",
        "carina_version": "current",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "example",
            "provider": "mock",
            "current": {
                "kind": "applied",
                "identifier": "cloud-id",
                "attributes": { "name": "example" }
            }
        }],
        "exports": {}
    });

    let error = load_state(&json.to_string())
        .expect_err("current state requires explicit nested write-only provenance");

    assert!(
        error.to_string().contains("nested_write_only"),
        "decode error must name the missing required field: {error}"
    );
}

#[test]
fn current_in_flight_row_has_stable_golden_serialization() {
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 4,
        "lineage": "golden-lineage",
        "carina_version": "test",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "pending",
            "provider": "mock",
            "current": {
                "kind": "create_in_flight",
                "envelope": {
                    "token": "opaque-token",
                    "identifier": null,
                    "write_only": {},
                    "secrets": {}
                },
                "started_at": "2026-10-23T08:00:00Z"
            }
        }],
        "exports": {}
    });
    let state = load_state(&json.to_string()).expect("golden current state must load");

    assert_eq!(
        serde_json::to_string(&state.resources()[0]).expect("current row serializes"),
        r#"{"resource_type":"test.Resource","identity":"pending","provider":"mock","current":{"kind":"create_in_flight","envelope":{"token":"opaque-token","identifier":null,"write_only":{},"secrets":{}},"started_at":"2026-10-23T08:00:00Z"},"protected":false,"directives":{"force_delete":false,"create_before_destroy":false,"prevent_destroy":{"kind":"unspecified"}},"prefixes":{},"binding":null,"dependency_bindings":[]}"#
    );
}

const LEGACY_SECRET_PREFIX: &str = "_secret:argon2:";

fn persisted_attributes_from_state_json(
    attributes: &HashMap<String, serde_json::Value>,
) -> PersistedAttributes {
    persisted_attributes_from_test_json(attributes.clone())
}

fn state_json_from_persisted_attributes(
    attributes: &PersistedAttributes,
) -> HashMap<String, serde_json::Value> {
    serde_json::from_value(
        serde_json::to_value(attributes).expect("persisted attributes are serializable"),
    )
    .expect("persisted attributes serialize as a JSON object")
}

fn persisted_json_attribute(
    attributes: &PersistedAttributes,
    key: &str,
) -> Option<serde_json::Value> {
    state_json_from_persisted_attributes(attributes).remove(key)
}

fn structural_legacy_secret(hash_hex: &str) -> serde_json::Value {
    serde_json::json!({
        carina_core::value::PERSISTED_SECRET_KEY:
            format!("argon2-legacy:73616c74:{hash_hex}"),
    })
}

fn structural_secret_digest(value: &serde_json::Value) -> &str {
    let object = value.as_object().expect("secret is a structural object");
    assert_eq!(object.len(), 1, "secret tag must have exactly one key");
    let digest = object
        .get(carina_core::value::PERSISTED_SECRET_KEY)
        .and_then(serde_json::Value::as_str)
        .expect("secret tag carries a digest");
    assert!(
        carina_core::resource::RedactedSecretHash::from_encoded_digest(digest).is_some(),
        "invalid secret digest",
    );
    digest
}

fn valid_legacy_marker_shaped_string(plaintext: &str) -> String {
    let secret: Value = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String(plaintext.into()),
        )),
    ));
    let encoded = PersistedValue::encode_provider_value(&secret, None)
        .expect("test secret must be persistable");
    format!(
        "_secret:{}",
        encoded
            .as_json()
            .as_object()
            .and_then(|tag| tag.get(carina_core::value::PERSISTED_SECRET_KEY))
            .and_then(serde_json::Value::as_str)
            .expect("structural test secret carries a digest")
    )
}

fn resolved(resource: &carina_core::resource::Resource) -> carina_core::resource::ResolvedResource {
    carina_core::resource::ResolvedResource::collect_resolved([resource.clone()])
        .expect("fixture graph resolves")
        .remove(0)
}

fn absolute_binding(name: &str) -> AbsoluteBindingAddress {
    absolute_binding_address_for_test(name)
}

fn absolute_bindings<const N: usize>(names: [&str; N]) -> StateDestroyDependencies {
    fixture_persisted_dependencies(names)
}

fn list_rule(port: i64, description: Option<&str>) -> Value {
    let mut fields = IndexMap::from([(
        "port".to_string(),
        Value::Concrete(ConcreteValue::Int(port)),
    )]);
    if let Some(description) = description {
        fields.insert(
            "description".to_string(),
            Value::Concrete(ConcreteValue::String(description.to_string().into())),
        );
    }
    Value::Concrete(ConcreteValue::Map(fields))
}

fn list_rule_with_tag(port: i64, description: Option<&str>, tag: Option<&str>) -> Value {
    let Value::Concrete(ConcreteValue::Map(mut fields)) = list_rule(port, description) else {
        unreachable!("list_rule always returns a map");
    };
    if let Some(tag) = tag {
        fields.insert(
            "tag".to_string(),
            Value::Concrete(ConcreteValue::String(tag.to_string().into())),
        );
    }
    Value::Concrete(ConcreteValue::Map(fields))
}

fn with_provider_status(mut rule: Value) -> Value {
    let Value::Concrete(ConcreteValue::Map(fields)) = &mut rule else {
        unreachable!("test rule is a map");
    };
    fields.insert(
        "provider_status".to_string(),
        Value::Concrete(ConcreteValue::String("ready".into())),
    );
    rule
}

fn carried_rules_fixture(
    applied_rules: Vec<Value>,
    desired_rules: Vec<Value>,
    fresh_rules: Vec<Value>,
) -> (Resource, State, ResourceState) {
    let applied = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(applied_rules.clone())),
        );
    let prior_provider = State::existing(
        applied.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(applied_rules)),
        )]),
    )
    .with_identifier("listener-id");
    let prior = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&applied),
        &prior_provider,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .expect("initial applied row");

    let desired = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute("rules", Value::Concrete(ConcreteValue::List(desired_rules)));
    let fresh = State::existing(
        desired.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(fresh_rules)),
        )]),
    )
    .with_identifier("listener-id");
    let carried = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &fresh,
        Some(&prior),
        None,
        RowBasis::Carried,
        None,
    )
    .expect("carried row");

    if carried.stored_explicit.pending_for_assertion().is_some() {
        let stored = carried.persisted_attributes().unwrap().to_values();
        assert_eq!(
            carried.stored_explicit.authored_for_assertion(),
            explicit::build_from_read_resource_for_stored_values(
                &desired,
                &stored,
                None,
                &exact_comparison_context()
            ),
            "whole-list retries retain exactly the normal desired-backed authoring"
        );
    }
    (desired, fresh, carried)
}

fn assert_explicit_struct_keys(explicit: &ExplicitFields, expected: &[&str]) {
    let ExplicitFields::Struct { children } = explicit else {
        panic!("expected Struct, got {explicit:?}");
    };
    assert_eq!(children.len(), expected.len());
    for key in expected {
        assert!(children.contains_key(*key), "missing authored key {key}");
    }
}

fn row_view(row: &ResourceState) -> ExplicitFieldsView {
    row.explicit_view()
}

fn pending_rules(paths: &[&[&str]]) -> Option<PendingRemovals> {
    PendingRemovals::try_new(paths.iter().map(|path| {
        std::iter::once("rules".to_string())
            .chain(path.iter().map(|segment| (*segment).to_string()))
            .collect()
    }))
}

fn assert_pending_rules(row: &ResourceState, paths: &[&[&str]]) {
    assert_eq!(
        row.stored_explicit.pending_for_assertion(),
        pending_rules(paths)
    );
    let ExplicitFields::Struct { children } = row.stored_explicit.authored_for_assertion() else {
        panic!("resource authoring");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!(
            "expected desired-backed authored list: {:?}",
            children["rules"]
        );
    };
    assert!(!elements.is_empty());
}

#[test]
fn test_state_file_new() {
    let state = StateFile::new();
    assert_eq!(
        serde_json::to_value(&state).unwrap()["version"],
        StateFile::CURRENT_VERSION
    );
    assert_eq!(StateFile::CURRENT_VERSION, 23);
    assert_eq!(state.serial, 0);
    assert!(!state.lineage.is_empty());
    assert!(state.resources.is_empty());
}

#[test]
fn v21_nested_whole_values_convert_to_leaf_and_resource_rooted_pending_removals() {
    let mut document = serde_json::to_value(StateFile::new()).unwrap();
    document["version"] = serde_json::json!(21);
    let mut row =
        serde_json::to_value(ResourceState::new("listener.Listener", "listener", "mock")).unwrap();
    row["explicit"] = serde_json::json!({
        "kind": "struct", "children": {
            "name": {"kind": "leaf"},
            "settings": {"kind": "struct", "children": {
                "rules": {"kind": "whole-value", "pending": [["description"], ["nested", "tag"]]}
            }},
            "listeners": {"kind": "list-elements", "elements": [
                {"kind": "struct", "children": {
                    "rules": {"kind": "whole-value", "pending": [["description"]]}
                }},
                {"kind": "unrecorded"}
            ]},
            "legacy": {"kind": "list", "element": {
                "kind": "struct", "children": {
                    "rules": {"kind": "whole-value", "pending": [["tag"]]}
                }
            }}
        }
    });
    document["resources"] = serde_json::json!([row]);
    let converted = load_state(&document.to_string()).expect("v21 converts on read");
    let encoded = serde_json::to_value(&converted).unwrap();
    assert_eq!(encoded["version"], 23);
    assert_eq!(
        encoded["resources"][0]["explicit"],
        serde_json::json!({
            "kind": "struct", "children": {
                "name": {"kind": "leaf"},
                "settings": {"kind": "struct", "children": {"rules": {"kind": "leaf"}}},
                "listeners": {"kind": "list-elements", "elements": [
                    {"kind": "struct", "children": {"rules": {"kind": "leaf"}}},
                    {"kind": "unrecorded"}
                ]},
                "legacy": {"kind": "list", "element": {
                    "kind": "struct", "children": {"rules": {"kind": "leaf"}}
                }}
            }
        })
    );
    assert_eq!(
        encoded["resources"][0]["pending_removals"],
        serde_json::json!([
            ["legacy", "rules", "tag"],
            ["listeners", "rules", "description"],
            ["settings", "rules", "description"],
            ["settings", "rules", "nested", "tag"]
        ])
    );
    assert_eq!(encoded["serial"], document["serial"]);
    assert_eq!(encoded["lineage"], document["lineage"]);
    let reloaded = load_state(&encoded.to_string()).unwrap();
    assert_eq!(serde_json::to_value(&reloaded).unwrap(), encoded);
}

#[test]
fn v22_authored_fields_and_pending_removals_round_trip_independently() {
    assert_authored_fields_round_trip(22);
}

#[test]
fn v23_authored_fields_and_pending_removals_round_trip_independently() {
    assert_authored_fields_round_trip(23);
}

fn assert_authored_fields_round_trip(input_version: u32) {
    let mut state = StateFile::new();
    let mut row = ResourceState::new("listener.Listener", "listener", "mock");
    row.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([(
                "rules".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![ExplicitFields::Struct {
                        children: HashMap::from([("port".to_string(), ExplicitFields::Leaf)]),
                    }],
                },
            )]),
        },
        row.stored_explicit.pending_for_assertion(),
    ));
    row.set_stored_explicit(stored_authoring_fixture(
        row.stored_explicit.authored_for_assertion(),
        pending_rules(&[&["description"]]),
    ));
    state.upsert_resource(row.clone()).unwrap();
    let encoded = serde_json::to_value(&state).unwrap();
    assert_eq!(encoded["version"], 23);
    assert_eq!(
        encoded["resources"][0]["pending_removals"],
        serde_json::json!([["rules", "description"]])
    );
    let mut input = encoded.clone();
    input["version"] = serde_json::json!(input_version);
    let reloaded = load_state(&input.to_string()).unwrap();
    assert_eq!(
        reloaded.resources()[0]
            .stored_explicit
            .authored_for_assertion(),
        row.stored_explicit.authored_for_assertion()
    );
    assert_eq!(
        reloaded.resources()[0]
            .stored_explicit
            .pending_for_assertion(),
        row.stored_explicit.pending_for_assertion()
    );
    assert_eq!(serde_json::to_value(reloaded).unwrap(), encoded);
    row.set_stored_explicit(stored_authoring_fixture(
        row.stored_explicit.authored_for_assertion(),
        None,
    ));
    assert!(
        serde_json::to_value(&row)
            .unwrap()
            .get("pending_removals")
            .is_none()
    );
}

#[test]
fn current_state_round_trip_keeps_user_and_provider_marker_strings_plain() {
    use carina_core::resource::{Resource, State as ProviderState};

    assert_eq!(StateFile::CURRENT_VERSION, 23);
    let marker = valid_legacy_marker_shaped_string("state-marker-collision");
    let plain = Value::Concrete(ConcreteValue::String(marker.clone().into()));
    let resource = Resource::with_provider("mock", "test.Resource", "main", None)
        .with_attribute("authored", plain.clone());
    let provider_state = ProviderState::existing(
        resource.id.clone(),
        HashMap::from([
            ("authored".to_string(), plain.clone()),
            ("provider_only".to_string(), plain.clone()),
        ]),
    )
    .with_identifier("provider-id");
    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .expect("marker-shaped plaintext is valid provider state");
    let mut state = StateFile::new();
    state.upsert_resource(row).expect("insert test row");

    let json = serde_json::to_string(&state).expect("serialize current state");
    let reloaded = load_state(&json).expect("reload current state");
    let loaded = match reloaded.build_state_for_resource(&resource.id) {
        Current::Present(present) => present.state().clone(),
        Current::Absent(state) => panic!("expected present state, got {state:?}"),
        Current::CreateInFlight(_pending) => panic!("fixture cannot be in flight"),
        Current::CreateOutcomeUnknown(_unknown) => {
            panic!("fixture cannot have an unknown create outcome")
        }
        Current::MissingIdentifier(state) => {
            panic!("expected valid provider identifier, got {state:?}")
        }
    };

    carina_core::assert_differ_eq!(
        loaded.attributes.get("authored"),
        Some(&plain.to_snapshot())
    );
    carina_core::assert_differ_eq!(
        loaded.attributes.get("provider_only"),
        Some(&plain.to_snapshot())
    );
    let raw: serde_json::Value = serde_json::from_str(&json).expect("state JSON");
    assert_eq!(
        raw["resources"][0]["current"]["attributes"]["authored"],
        marker
    );
    assert_eq!(
        raw["resources"][0]["current"]["attributes"]["provider_only"],
        marker
    );
}

#[test]
fn test_state_file_increment_serial() {
    let mut state = StateFile::new();
    assert_eq!(state.serial, 0);
    state.increment_serial();
    assert_eq!(state.serial, 1);
    state.increment_serial();
    assert_eq!(state.serial, 2);
}

#[test]
fn resource_state_identity_is_typed_and_serializes_as_a_plain_string() {
    let resource = ResourceState::new("s3.Bucket", "main", "aws");
    let identity: &ResourceIdentity = &resource.identity;

    assert_eq!(identity.as_str(), "main");
    assert_eq!(
        serde_json::to_value(&resource).expect("resource state must serialize")["identity"],
        serde_json::json!("main")
    );
}

#[test]
fn release_list_keys_only_demotes_matching_authoring_entries() {
    use carina_core::effect::{Effect, ReleasedListKey, ReleasedListKeys};

    let schema = PatternResourceSchema::new("test.KeyedSettings")
        .attribute(
            PatternAttributeSchema::optional(
                "settings",
                PatternAttributeType::list(PatternAttributeType::struct_(
                    "Setting",
                    vec![
                        PatternStructField::required("key", PatternAttributeType::string()).build(),
                        PatternStructField::required("value", PatternAttributeType::string())
                            .build(),
                    ],
                )),
            )
            .keyed_partial_update("key")
            .build(),
        )
        .validate()
        .expect("release fixture schema is valid");
    let key_field = schema
        .effective_attribute("settings")
        .and_then(|attribute| attribute.keyed_partial_update())
        .expect("release fixture has keyed semantics")
        .key_field()
        .clone();
    let stored = serde_json::json!([
        { "key": "a", "value": "1" },
        { "key": "b", "value": "2" },
        { "key": "service-default", "value": "on" }
    ]);
    let mut row =
        ResourceState::try_applied("test.KeyedSettings", "settings", "mock", "provider-id")
            .expect("fixture identifier is valid")
            .with_attribute("settings", stored.clone());
    let authored = || ExplicitFields::Struct {
        children: HashMap::from([
            ("key".to_string(), ExplicitFields::Leaf),
            ("value".to_string(), ExplicitFields::Leaf),
        ]),
    };
    row.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([(
                "settings".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![authored(), authored(), ExplicitFields::Unrecorded],
                },
            )]),
        },
        row.stored_explicit.pending_for_assertion(),
    ));
    let mut state = StateFile::new();
    state.upsert_resource(row).expect("insert release fixture");
    let effect: Effect = Effect::ReleaseListKeys {
        id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_provider_identity(
            "mock",
            "test.KeyedSettings",
            "settings",
            None,
        )),
        attribute: "settings".to_string(),
        key_field: key_field.clone(),
        keys: ReleasedListKeys::try_new(vec![ReleasedListKey::new(
            "b",
            Value::<carina_core::resource::NoPlaceholder>::Concrete(ConcreteValue::String(
                "2".into(),
            )),
        )])
        .expect("release fixture has one key"),
    };

    state
        .release_list_keys(
            effect.as_release_list_keys().expect("release capability"),
            &key_field,
        )
        .expect("release authoring metadata");

    let row = state
        .find_resource("mock", "test.KeyedSettings", "settings")
        .expect("released row remains in state");
    assert_eq!(
        persisted_json_attribute(
            row.persisted_attributes()
                .expect("released row keeps provider attributes"),
            "settings",
        ),
        Some(stored),
        "release must not change provider-observed list values",
    );
    let ExplicitFields::Struct { children } = row.stored_explicit.authored_for_assertion() else {
        panic!("released row authoring root must remain a struct");
    };
    let ExplicitFields::ListElements { elements } = &children["settings"] else {
        panic!("released list authoring must remain index-aligned");
    };
    assert!(matches!(elements[0], ExplicitFields::Struct { .. }));
    assert!(matches!(elements[1], ExplicitFields::Unrecorded));
    assert!(matches!(elements[2], ExplicitFields::Unrecorded));

    // A desired-backed refresh can drop the entire attribute before the
    // release effect is saved. Repeated releases must then be harmless.
    let mut row = row.clone();
    row.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::new(),
        },
        None,
    ));
    let before = serde_json::to_value(&row).unwrap();
    state.upsert_resource(row).expect("replace release fixture");
    for _ in 0..2 {
        state
            .release_list_keys(
                effect.as_release_list_keys().expect("release capability"),
                &key_field,
            )
            .expect("already released attribute must save successfully");
    }
    assert_eq!(
        serde_json::to_value(
            state
                .find_resource("mock", "test.KeyedSettings", "settings",)
                .unwrap()
        )
        .unwrap(),
        before
    );
}

#[test]
fn test_state_file_upsert_resource() {
    let mut state = StateFile::new();

    let resource1 = ResourceState::new("s3.Bucket", "my-bucket", "aws")
        .with_attribute("region".to_string(), serde_json::json!("ap-northeast-1"));

    state
        .upsert_resource(resource1)
        .expect("test state setup must be valid");
    assert_eq!(state.resources.len(), 1);

    // Update the same resource
    let resource2 = ResourceState::new("s3.Bucket", "my-bucket", "aws")
        .with_attribute("region".to_string(), serde_json::json!("us-west-2"));

    state
        .upsert_resource(resource2)
        .expect("test state setup must be valid");
    assert_eq!(state.resources.len(), 1);
    assert_eq!(
        persisted_json_attribute(
            state.resources[0]
                .persisted_attributes()
                .expect("fixture has persisted attributes"),
            "region",
        ),
        Some(serde_json::json!("us-west-2"))
    );
}

#[test]
fn upsert_resource_returns_error_for_duplicate_deposed_key() {
    let mut state = StateFile::new();
    let duplicate_key = DeposedKey::new_unique();
    let mut resource = ResourceState::new("ec2.Vpc", "main", "aws");
    resource.deposed = vec![
        DeposedInstance {
            key: duplicate_key.clone(),
            identifier: "vpc-old-a".to_string(),
            provider_instance: Some("west".to_string()),
            attributes: PersistedAttributes::default(),
            dependency_bindings: Default::default(),
        },
        DeposedInstance {
            key: duplicate_key,
            identifier: "vpc-old-b".to_string(),
            provider_instance: Some("east".to_string()),
            attributes: PersistedAttributes::default(),
            dependency_bindings: Default::default(),
        },
    ];

    let error = state
        .upsert_resource(resource)
        .expect_err("duplicate deposed keys must be rejected");

    assert!(
        matches!(error, BackendError::InvalidState(message) if message.contains("duplicate deposed generation key"))
    );
    assert!(state.resources().is_empty());
}

#[test]
fn upsert_deposed_generation_returns_error_when_key_and_identity_cross_generations() {
    let mut state = StateFile::new();
    let first_key = DeposedKey::new_unique();
    let second_key = DeposedKey::new_unique();
    let mut resource = ResourceState::new("ec2.Vpc", "main", "aws");
    resource.deposed = vec![
        DeposedInstance {
            key: first_key.clone(),
            identifier: "vpc-old-a".to_string(),
            provider_instance: Some("west".to_string()),
            attributes: PersistedAttributes::default(),
            dependency_bindings: Default::default(),
        },
        DeposedInstance {
            key: second_key,
            identifier: "vpc-old-b".to_string(),
            provider_instance: Some("east".to_string()),
            attributes: PersistedAttributes::default(),
            dependency_bindings: Default::default(),
        },
    ];
    state
        .upsert_resource(resource)
        .expect("setup generations are unique on both axes");

    let identity = ResourceIdentity::from("main");
    let error = state
        .upsert_deposed_generation(
            "aws",
            "ec2.Vpc",
            &identity,
            None,
            DeposedInstance {
                key: first_key,
                identifier: "vpc-old-b".to_string(),
                provider_instance: Some("east".to_string()),
                attributes: PersistedAttributes::default(),
                dependency_bindings: Default::default(),
            },
        )
        .expect_err("key and identity cannot select different generations");

    assert!(
        matches!(error, BackendError::InvalidState(message) if message.contains("match different existing generations"))
    );
    let row = state
        .find_resource("aws", "ec2.Vpc", "main")
        .expect("failed upsert must preserve the existing row");
    assert_eq!(row.deposed.len(), 2);
}

#[test]
fn upsert_resource_preserves_existing_deposed_generations() {
    let mut state = StateFile::new();
    let mut existing = ResourceState::try_applied("ec2.Vpc", "main", "aws", "vpc-old")
        .expect("fixture identifier is non-empty")
        .with_attribute("cidr_block", serde_json::json!("10.0.0.0/16"));
    let deposed_key = DeposedKey::new_unique();
    existing.deposed.push(DeposedInstance {
        key: deposed_key.clone(),
        identifier: "vpc-older".to_string(),
        provider_instance: Some("west".to_string()),
        attributes: persisted_attributes_from_state_json(&HashMap::from([(
            "cidr_block".to_string(),
            serde_json::json!("10.255.0.0/16"),
        )])),
        dependency_bindings: absolute_bindings(["igw"]),
    });
    state
        .upsert_resource(existing)
        .expect("test state setup must be valid");

    let incoming = ResourceState::try_applied("ec2.Vpc", "main", "aws", "vpc-new")
        .expect("fixture identifier is non-empty")
        .with_attribute("cidr_block", serde_json::json!("10.1.0.0/16"));
    state
        .upsert_resource(incoming)
        .expect("test state setup must be valid");

    let row = state
        .find_resource("aws", "ec2.Vpc", "main")
        .expect("resource should still exist");
    assert_eq!(
        row.identifier().map(AppliedIdentifier::as_str),
        Some("vpc-new")
    );
    assert_eq!(
        persisted_json_attribute(
            row.persisted_attributes()
                .expect("fixture has persisted attributes"),
            "cidr_block",
        ),
        Some(serde_json::json!("10.1.0.0/16"))
    );
    assert_eq!(row.deposed.len(), 1);
    assert_eq!(row.deposed[0].key, deposed_key);
    assert_eq!(row.deposed[0].identifier, "vpc-older");
    assert_eq!(row.deposed[0].provider_instance.as_deref(), Some("west"));
}

#[test]
fn upsert_resource_drops_deposed_generation_matching_current_identifier() {
    let mut state = StateFile::new();
    let retained_key = DeposedKey::new_unique();
    let mut existing = ResourceState::try_applied("ec2.Vpc", "main", "aws", "vpc-current")
        .expect("fixture identifier is non-empty")
        .with_attribute("cidr_block", serde_json::json!("10.0.0.0/16"));
    existing.deposed.push(DeposedInstance {
        key: DeposedKey::new_unique(),
        identifier: "vpc-reused".to_string(),
        provider_instance: Some("west".to_string()),
        attributes: persisted_attributes_from_state_json(&HashMap::from([(
            "cidr_block".to_string(),
            serde_json::json!("10.2.0.0/16"),
        )])),
        dependency_bindings: Default::default(),
    });
    existing.deposed.push(DeposedInstance {
        key: retained_key.clone(),
        identifier: "vpc-older".to_string(),
        provider_instance: Some("west".to_string()),
        attributes: persisted_attributes_from_state_json(&HashMap::from([(
            "cidr_block".to_string(),
            serde_json::json!("10.255.0.0/16"),
        )])),
        dependency_bindings: absolute_bindings(["igw"]),
    });
    state
        .upsert_resource(existing)
        .expect("test state setup must be valid");

    let mut incoming = ResourceState::try_applied("ec2.Vpc", "main", "aws", "vpc-reused")
        .expect("fixture identifier is non-empty")
        .with_attribute("cidr_block", serde_json::json!("10.2.0.0/16"));
    incoming = incoming.with_provider_instance_for_test(Some("west".to_string()));
    state
        .upsert_resource(incoming)
        .expect("test state setup must be valid");

    let row = state
        .find_resource("aws", "ec2.Vpc", "main")
        .expect("resource should still exist");
    assert_eq!(
        row.identifier().map(AppliedIdentifier::as_str),
        Some("vpc-reused")
    );
    assert_eq!(row.deposed.len(), 1);
    assert_eq!(row.deposed[0].key, retained_key);
    assert_eq!(row.deposed[0].identifier, "vpc-older");
}

#[test]
fn upsert_resource_keeps_deposed_generation_with_same_identifier_on_other_provider_instance() {
    let mut state = StateFile::new();
    let retained_key = DeposedKey::new_unique();
    let mut existing = ResourceState::try_applied("ec2.Vpc", "main", "aws", "vpc-current")
        .expect("fixture identifier is non-empty")
        .with_attribute("cidr_block", serde_json::json!("10.0.0.0/16"));
    existing.deposed.push(DeposedInstance {
        key: retained_key.clone(),
        identifier: "vpc-reused".to_string(),
        provider_instance: Some("west".to_string()),
        attributes: persisted_attributes_from_state_json(&HashMap::from([(
            "cidr_block".to_string(),
            serde_json::json!("10.2.0.0/16"),
        )])),
        dependency_bindings: Default::default(),
    });
    state
        .upsert_resource(existing)
        .expect("test state setup must be valid");

    let mut incoming = ResourceState::try_applied("ec2.Vpc", "main", "aws", "vpc-reused")
        .expect("fixture identifier is non-empty")
        .with_attribute("cidr_block", serde_json::json!("10.2.0.0/16"));
    incoming = incoming.with_provider_instance_for_test(Some("east".to_string()));
    state
        .upsert_resource(incoming)
        .expect("test state setup must be valid");

    let row = state
        .find_resource("aws", "ec2.Vpc", "main")
        .expect("resource should still exist");
    assert_eq!(
        row.identifier().map(AppliedIdentifier::as_str),
        Some("vpc-reused")
    );
    assert_eq!(row.directives.provider_instance.as_deref(), Some("east"));
    assert_eq!(row.deposed.len(), 1);
    assert_eq!(row.deposed[0].key, retained_key);
    assert_eq!(row.deposed[0].identifier, "vpc-reused");
    assert_eq!(row.deposed[0].provider_instance.as_deref(), Some("west"));
}

#[test]
fn test_state_file_remove_resource() {
    let mut state = StateFile::new();

    let resource = ResourceState::new("s3.Bucket", "my-bucket", "aws");
    state
        .upsert_resource(resource)
        .expect("test state setup must be valid");
    assert_eq!(state.resources.len(), 1);

    let removed = state.remove_resource("aws", "s3.Bucket", "my-bucket");
    assert!(removed.is_some());
    assert_eq!(state.resources.len(), 0);

    // Removing non-existent resource returns None
    let removed = state.remove_resource("aws", "s3.Bucket", "other-bucket");
    assert!(removed.is_none());
}

#[test]
fn remove_resource_clears_current_instance_and_keeps_deposed_generations() {
    let mut state = StateFile::new();
    let mut resource = ResourceState::try_applied("ec2.Vpc", "main", "aws", "vpc-new")
        .expect("fixture identifier is non-empty")
        .with_attribute("cidr_block", serde_json::json!("10.1.0.0/16"));
    resource.protected = true;
    resource.directives.create_before_destroy = true;
    resource = resource.with_provider_instance_for_test(Some("west".to_string()));
    resource = resource
        .into_writable()
        .unwrap()
        .with_prefixes_for_test(BTreeMap::from([("name".to_string(), "main-".to_string())]));
    resource.name_overrides.insert(
        "name".to_string(),
        NameOverride {
            temp_value: "main-cbd".to_string(),
            original_value: Some("main".to_string()),
        },
    );
    resource.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([("cidr_block".to_string(), ExplicitFields::Leaf)]),
        },
        resource.stored_explicit.pending_for_assertion(),
    ));
    resource.binding = Some(absolute_binding("vpc"));
    resource
        .dependency_bindings
        .extend_projected(&fixture_persisted_dependencies(["internet"]));
    resource.set_write_only_attributes_for_test(vec!["token".to_string()]);
    resource.set_partial_read_for_test(PartialReadMarker::new(
        PendingReRead::incomplete("partial"),
        BTreeSet::from(["token".to_string()]),
    ));
    resource.deposed.push(DeposedInstance {
        key: DeposedKey::new_unique(),
        identifier: "vpc-old".to_string(),
        provider_instance: Some("west".to_string()),
        attributes: persisted_attributes_from_state_json(&HashMap::from([(
            "cidr_block".to_string(),
            serde_json::json!("10.0.0.0/16"),
        )])),
        dependency_bindings: absolute_bindings(["network"]),
    });
    state
        .upsert_resource(resource)
        .expect("test state setup must be valid");

    let removed = state.remove_resource("aws", "ec2.Vpc", "main");

    assert_eq!(
        removed.and_then(|rs| rs.identifier().map(ToString::to_string)),
        Some("vpc-new".to_string())
    );
    let retained = state
        .find_resource("aws", "ec2.Vpc", "main")
        .expect("row with deposed generations should be retained");
    assert_eq!(retained.identifier(), None);
    assert!(retained.persisted_attributes().is_none());
    assert_eq!(retained.deposed.len(), 1);
    assert_eq!(retained.deposed[0].identifier, "vpc-old");
    assert_eq!(
        retained.deposed[0].provider_instance.as_deref(),
        Some("west")
    );
    assert!(!retained.protected);
    let expected_directives = PersistedDirectives::from_resolved(
        &carina_core::resource::Directives::default().with_provider_instance("west"),
        Default::default(),
    );
    assert_eq!(retained.directives, expected_directives);
    assert_eq!(
        StateFile::id_for_resource_state(retained),
        ResourceId::with_provider_identity("aws", "ec2.Vpc", "main", Some("west".to_string()))
    );
    assert!(retained.prefixes().is_empty());
    assert!(retained.name_overrides.is_empty());
    assert_eq!(
        retained.stored_explicit.authored_for_assertion(),
        ExplicitFields::default()
    );
    assert_eq!(retained.binding, None);
    assert!(retained.dependency_bindings.is_empty());
    assert!(retained.write_only_attributes().is_empty());
    assert_eq!(retained.partial_read(), None);
}

#[test]
fn test_resource_state_retains_legacy_protection_flag() {
    let resource = ResourceState::new("s3.Bucket", "archive-bucket", "aws").with_protected(true);
    assert!(resource.protected);
}

#[test]
fn test_state_file_serialization() {
    let mut state = StateFile::new();
    let resource = ResourceState::new("s3.Bucket", "my-bucket", "aws")
        .with_attribute("region".to_string(), serde_json::json!("ap-northeast-1"))
        .with_attribute("versioning".to_string(), serde_json::json!("Enabled"));

    state
        .upsert_resource(resource)
        .expect("test state setup must be valid");

    let json = serde_json::to_string_pretty(&state).unwrap();
    let deserialized = StateFile::from_json_str(&json).unwrap();

    assert_eq!(
        serde_json::to_value(&deserialized).unwrap()["version"],
        StateFile::CURRENT_VERSION
    );
    assert_eq!(deserialized.serial, state.serial);
    assert_eq!(deserialized.lineage, state.lineage);
    assert_eq!(deserialized.resources.len(), 1);
}

#[test]
fn test_resource_state_prefixes_serialization() {
    let mut resource = ResourceState::new("s3.Bucket", "test-bucket", "awscc").with_attribute(
        "bucket_name".to_string(),
        serde_json::json!("my-app-abcd1234"),
    );
    resource = resource
        .into_writable()
        .unwrap()
        .with_prefixes_for_test(BTreeMap::from([(
            "bucket_name".to_string(),
            "my-app-".to_string(),
        )]));

    let json = serde_json::to_string_pretty(&resource).unwrap();
    let deserialized: ResourceState = serde_json::from_str(&json).unwrap();

    assert_eq!(
        deserialized.prefixes().get("bucket_name"),
        Some(&"my-app-".to_string())
    );
}

#[test]
fn name_override_deserializes_legacy_bare_string_to_original_none() {
    let deserialized: NameOverride = serde_json::from_str(r#""foo""#).unwrap();

    assert_eq!(
        deserialized,
        NameOverride {
            temp_value: "foo".to_string(),
            original_value: None,
        }
    );
}

#[test]
fn name_override_deserializes_struct_form() {
    let original = NameOverride {
        temp_value: "foo-cbd".to_string(),
        original_value: Some("foo".to_string()),
    };

    let json = serde_json::to_string(&original).unwrap();
    let deserialized: NameOverride = serde_json::from_str(&json).unwrap();

    assert_eq!(deserialized, original);
}

#[test]
fn name_record_admission_rejects_the_recorded_original() {
    use carina_core::name_override::NameOverrideAdmitted;
    let mut resource: carina_core::resource::Resource =
        carina_core::resource::Resource::with_provider("mock", "test.resource", "r", None);
    let written: Option<&str> = Some("foo");
    if let Some(written) = written {
        resource.set_attr(
            "name",
            carina_core::resource::Value::Concrete(carina_core::resource::ConcreteValue::String(
                written.into(),
            )),
        );
    }
    let original: Option<&str> = Some("foo");
    let records = std::collections::HashMap::from([(
        resource.id.clone(),
        std::collections::HashMap::from([(
            "name".into(),
            NameOverride {
                temp_value: "foo-cbd".into(),
                original_value: original.map(str::to_owned),
            },
        )]),
    )]);
    let result = NameOverrideAdmitted::admit(vec![resource], &records);
    assert!(result.is_err());
}

#[test]
fn name_record_admission_admits_a_different_literal() {
    use carina_core::name_override::NameOverrideAdmitted;
    let mut resource: carina_core::resource::Resource =
        carina_core::resource::Resource::with_provider("mock", "test.resource", "r", None);
    let written: Option<&str> = Some("bar");
    if let Some(written) = written {
        resource.set_attr(
            "name",
            carina_core::resource::Value::Concrete(carina_core::resource::ConcreteValue::String(
                written.into(),
            )),
        );
    }
    let original: Option<&str> = Some("foo");
    let records = std::collections::HashMap::from([(
        resource.id.clone(),
        std::collections::HashMap::from([(
            "name".into(),
            NameOverride {
                temp_value: "foo-cbd".into(),
                original_value: original.map(str::to_owned),
            },
        )]),
    )]);
    let result = NameOverrideAdmitted::admit(vec![resource], &records);
    assert!(result.is_ok());
}

#[test]
fn name_record_admission_rejects_unknown_written_values() {
    use carina_core::name_override::NameOverrideAdmitted;
    let mut resource: carina_core::resource::Resource =
        carina_core::resource::Resource::with_provider("mock", "test.resource", "r", None);
    resource.set_attr(
        "name",
        carina_core::resource::Value::Deferred(carina_core::resource::DeferredValue::Unknown(
            carina_core::resource::ApplyTimeUnknown::PendingReRead(
                carina_core::resource::PendingReRead::not_found(),
            ),
        )),
    );
    let original: Option<&str> = Some("foo");
    let records = std::collections::HashMap::from([(
        resource.id.clone(),
        std::collections::HashMap::from([(
            "name".into(),
            NameOverride {
                temp_value: "foo-cbd".into(),
                original_value: original.map(str::to_owned),
            },
        )]),
    )]);
    let result = NameOverrideAdmitted::admit(vec![resource], &records);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("not known before apply")
    );
}

#[test]
fn name_record_admission_rejects_legacy_records() {
    use carina_core::name_override::NameOverrideAdmitted;
    let mut resource: carina_core::resource::Resource =
        carina_core::resource::Resource::with_provider("mock", "test.resource", "r", None);
    let written: Option<&str> = Some("foo-cbd");
    if let Some(written) = written {
        resource.set_attr(
            "name",
            carina_core::resource::Value::Concrete(carina_core::resource::ConcreteValue::String(
                written.into(),
            )),
        );
    }
    let original: Option<&str> = None;
    let records = std::collections::HashMap::from([(
        resource.id.clone(),
        std::collections::HashMap::from([(
            "name".into(),
            NameOverride {
                temp_value: "foo-cbd".into(),
                original_value: original.map(str::to_owned),
            },
        )]),
    )]);
    let result = NameOverrideAdmitted::admit(vec![resource], &records);
    assert!(result.is_err());
}

#[test]
fn test_build_state_for_resource_carries_typed_identifier() {
    use carina_core::resource::Resource;

    let mut state = StateFile::new();
    let rs = ResourceState::try_applied("s3.Bucket", "my-bucket", "awscc", "my-bucket-abcd1234")
        .expect("fixture identifier is non-empty");
    state
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let resource: Resource = Resource::with_provider("awscc", "s3.Bucket", "my-bucket", None);
    let loaded = state.build_state_for_resource(&resource.id);
    let Current::Present(present) = loaded else {
        panic!("state row must load as present");
    };
    assert_eq!(present.identifier().as_str(), "my-bucket-abcd1234");
}

#[test]
fn test_build_state_for_resource_distinguishes_absent_address() {
    use carina_core::resource::Resource;

    let state = StateFile::new();
    let resource: Resource = Resource::with_provider("awscc", "s3.Bucket", "my-bucket", None);
    assert!(matches!(
        state.build_state_for_resource(&resource.id),
        Current::Absent(_state)
    ));
}

#[test]
fn test_build_directives() {
    use carina_core::resource::ResourceId;

    let mut state = StateFile::new();
    let mut rs = ResourceState::new("s3.Bucket", "my-bucket", "awscc");
    rs.directives.force_delete = true;
    state
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let directives_map = state.build_directives();
    let id = ResourceId::with_provider_identity("awscc", "s3.Bucket", "my-bucket", None);
    assert!(directives_map.get(&id).unwrap().force_delete);
}

#[test]
fn test_build_saved_attrs() {
    use carina_core::resource::{ConcreteValue, ResourceId, Value};

    let mut state = StateFile::new();
    let rs = ResourceState::new("s3.Bucket", "my-bucket", "awscc")
        .with_attribute("region".to_string(), serde_json::json!("ap-northeast-1"));
    state
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let saved = state.build_saved_attrs();
    let id = ResourceId::with_provider_identity("awscc", "s3.Bucket", "my-bucket", None);
    let attrs = saved.get(&id).unwrap();
    carina_core::assert_differ_eq!(
        attrs.get("region"),
        Some(&Value::Concrete(ConcreteValue::String(
            "ap-northeast-1".into()
        )))
    );
}

#[test]
fn test_resource_state_serialization_with_binding_and_deps() {
    let json = r#"{
        "resource_type": "s3.Bucket",
        "name": "my-bucket",
        "provider": "aws",
        "current": {
            "kind": "missing_identifier",
            "attributes": {"region": "ap-northeast-1"},
            "nested_write_only": {}
        },
        "protected": false,
        "directives": {},
        "prefixes": {},
        "name_overrides": {},
        "desired_keys": [],
        "binding": "my_bucket",
        "dependency_bindings": [{"provider":"mock","resource_type":"test.Dependency","identity":"vpc","kind":"NotRecorded"},{"provider":"mock","resource_type":"test.Dependency","identity":"subnet","kind":"NotRecorded"}]
    }"#;

    let deserialized: ResourceState = serde_json::from_str(json).unwrap();
    assert_eq!(deserialized.identity.as_str(), "my-bucket");
    assert_eq!(deserialized.binding, Some(absolute_binding("my_bucket")));
    assert_eq!(
        deserialized.dependency_bindings,
        absolute_bindings(["vpc", "subnet"])
    );
}

#[test]
fn resource_state_optional_address_metadata_defaults_to_empty() {
    // Optional address metadata may be omitted on a current row.
    let json = r#"{
        "resource_type": "s3.Bucket",
        "name": "my-bucket",
        "provider": "aws",
        "current": {
            "kind": "missing_identifier",
            "attributes": {"region": "ap-northeast-1"},
            "nested_write_only": {}
        },
        "protected": false,
        "directives": {},
        "prefixes": {},
        "name_overrides": {},
        "desired_keys": []
    }"#;

    let deserialized: ResourceState = serde_json::from_str(json).unwrap();
    assert_eq!(deserialized.identity.as_str(), "my-bucket");
    assert_eq!(deserialized.binding, None);
    assert!(deserialized.dependency_bindings.is_empty());
    assert!(deserialized.write_only_attributes().is_empty());
}

#[test]
fn resource_state_name_overrides_accepts_bare_string() {
    let json = r#"{
        "resource_type": "s3.Bucket",
        "identity": "my-bucket",
        "provider": "aws",
        "current": {
            "kind": "missing_identifier",
            "attributes": {"bucket": "old-name"},
            "nested_write_only": {}
        },
        "protected": false,
        "directives": {},
        "prefixes": {},
        "name_overrides": {"bucket": "old-name-cbd"},
        "binding": "my_bucket",
        "dependency_bindings": []
    }"#;

    let deserialized: ResourceState = serde_json::from_str(json).unwrap();

    assert_eq!(
        deserialized.name_overrides.get("bucket"),
        Some(&NameOverride {
            temp_value: "old-name-cbd".to_string(),
            original_value: None,
        })
    );
}

#[test]
fn test_from_provider_state() {
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};

    let mut resource = Resource::with_provider("awscc", "s3.Bucket", "my-bucket", None);
    resource.directives.force_delete = true;
    resource
        .prefixes
        .insert("bucket_name".to_string(), "my-app-".to_string());

    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("my-bucket-abcd1234".to_string()),
        attributes: [(
            "region".to_string(),
            Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let existing = ResourceState::new("s3.Bucket", "my-bucket", "awscc").with_protected(true);

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();

    assert_eq!(
        rs.identifier().map(ToString::to_string),
        Some("my-bucket-abcd1234".to_string())
    );
    assert_eq!(
        persisted_json_attribute(
            rs.persisted_attributes()
                .expect("provider row has persisted attributes"),
            "region",
        ),
        Some(serde_json::json!("ap-northeast-1"))
    );
    assert!(rs.protected);
    assert!(rs.directives.force_delete);
    assert_eq!(
        rs.prefixes().get("bucket_name"),
        Some(&"my-app-".to_string())
    );
}

#[test]
fn test_from_provider_state_without_existing() {
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};

    let resource = Resource::with_provider("aws", "s3.Bucket", "test", None);
    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("test-id".to_string()),
        attributes: [(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("test".into())),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();
    assert!(!rs.protected);
    assert_eq!(
        rs.identifier().map(ToString::to_string),
        Some("test-id".to_string())
    );
}

#[test]
fn from_provider_state_aligns_reordered_nested_and_provider_added_list_elements() {
    let nested_group = |rules| {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("id".to_string(), Value::Concrete(ConcreteValue::Int(1))),
            (
                "rules".to_string(),
                Value::Concrete(ConcreteValue::List(rules)),
            ),
        ])))
    };
    let mut resource = Resource::with_provider("mock", "listener.Listener", "listener", None);
    resource.set_attr(
        "rules".to_string(),
        Value::Concrete(ConcreteValue::List(vec![
            list_rule(80, Some("web")),
            list_rule(443, None),
        ])),
    );
    resource.set_attr(
        "groups".to_string(),
        Value::Concrete(ConcreteValue::List(vec![nested_group(vec![
            list_rule(80, Some("web")),
            list_rule(443, None),
        ])])),
    );
    let provider_state = State::existing(
        resource.id.clone(),
        HashMap::from([
            (
                "rules".to_string(),
                Value::Concrete(ConcreteValue::List(vec![
                    list_rule(443, Some("provider-default")),
                    list_rule(22, Some("provider-added")),
                    list_rule(80, Some("web")),
                ])),
            ),
            (
                "groups".to_string(),
                Value::Concrete(ConcreteValue::List(vec![nested_group(vec![
                    list_rule(443, Some("provider-default")),
                    list_rule(80, Some("web")),
                ])])),
            ),
        ]),
    )
    .with_identifier("listener-id");

    let accepted =
        AcceptedRequest::from_create_permit_for_test(&prepared_write::create_permit(&resource));
    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Applied(&accepted),
        None,
    )
    .unwrap();

    let stored_rules_json = persisted_json_attribute(
        row.persisted_attributes()
            .expect("provider row has persisted attributes"),
        "rules",
    )
    .expect("stored rules attribute");
    let stored_rules = stored_rules_json.as_array().expect("stored rules");
    assert_eq!(stored_rules.len(), 3);
    assert_eq!(stored_rules[0]["port"], 443);
    assert_eq!(stored_rules[1]["port"], 22);
    assert_eq!(stored_rules[2]["port"], 80);
    let ExplicitFields::Struct { children } = row.stored_explicit.authored_for_assertion() else {
        panic!("expected resource-root Struct");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!("expected aligned rules ListElements");
    };
    assert_eq!(elements.len(), stored_rules.len());
    assert_explicit_struct_keys(&elements[0], &["port"]);
    assert_eq!(elements[1], ExplicitFields::Unrecorded);
    assert_explicit_struct_keys(&elements[2], &["port", "description"]);

    let ExplicitFields::ListElements { elements: groups } = &children["groups"] else {
        panic!("expected aligned groups ListElements");
    };
    let ExplicitFields::Struct {
        children: group_children,
    } = &groups[0]
    else {
        panic!("expected group Struct");
    };
    let ExplicitFields::ListElements {
        elements: nested_rules,
    } = &group_children["rules"]
    else {
        panic!("expected nested aligned ListElements");
    };
    assert_explicit_struct_keys(&nested_rules[0], &["port"]);
    assert_explicit_struct_keys(&nested_rules[1], &["port", "description"]);
}

#[test]
fn state_writeback_uses_explicit_basis_per_sent_top_level_attribute() {
    let desired_rules = vec![list_rule(80, Some("authored"))];
    let resource = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "description",
            Value::Concrete(ConcreteValue::String("before".into())),
        )
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(desired_rules.clone())),
        );
    let prior_provider = State::existing(
        resource.id.clone(),
        HashMap::from([
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("before".into())),
            ),
            (
                "rules".to_string(),
                Value::Concrete(ConcreteValue::List(vec![
                    desired_rules[0].clone(),
                    list_rule(443, Some("server-default")),
                ])),
            ),
        ]),
    )
    .with_identifier("listener-id");
    let prior = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &prior_provider,
        None,
        None,
        RowBasis::Applied(&AcceptedRequest::from_create_permit_for_test(
            &prepared_write::create_permit(&resource),
        )),
        None,
    )
    .expect("create writeback records the server default");

    let updated = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "description",
            Value::Concrete(ConcreteValue::String("after".into())),
        )
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(desired_rules.clone())),
        );
    let updated_provider = State::existing(
        updated.id.clone(),
        HashMap::from([
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("after".into())),
            ),
            (
                "rules".to_string(),
                Value::Concrete(ConcreteValue::List(vec![
                    desired_rules[0].clone(),
                    list_rule(443, Some("server-default")),
                    list_rule(22, Some("out-of-band")),
                ])),
            ),
        ]),
    )
    .with_identifier("listener-id");
    let update = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &updated,
        carina_core::resource::SnapshotState::existing(
            updated.id.clone(),
            std::collections::BTreeMap::new(),
        ),
        &["description"],
    ));
    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&updated),
        &updated_provider,
        Some(&prior),
        None,
        RowBasis::Applied(&update),
        None,
    )
    .expect("update writeback");

    let ExplicitFields::Struct { children } = row.stored_explicit.authored_for_assertion() else {
        panic!("expected resource-root Struct");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!("expected aligned rules ListElements");
    };
    assert_eq!(elements[1], ExplicitFields::Unrecorded);
    assert_eq!(
        elements[2],
        ExplicitFields::Leaf,
        "the unmatched element belongs to an unsent list attribute"
    );
}

#[test]
fn test_from_provider_state_repairs_unrecorded_from_desired_resource() {
    // carina#3280: a legacy `Unrecorded` row is repaired from the
    // authoritative desired resource. Provider-returned attributes are not
    // evidence that the user authored those keys.
    use carina_core::explicit::ExplicitFields;
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};

    let resource = Resource::with_provider("awscc", "sso.Assignment", "x", None);
    // The desired resource intentionally has no authored attributes.
    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("identifier".to_string()),
        attributes: [
            (
                "principal_type".to_string(),
                Value::Concrete(ConcreteValue::String("GROUP".into())),
            ),
            (
                "target_id".to_string(),
                Value::Concrete(ConcreteValue::String("123".into())),
            ),
        ]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let mut existing = ResourceState::new("sso.Assignment", "x", "awscc");
    existing.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Unrecorded,
        existing.stored_explicit.pending_for_assertion(),
    ));

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();

    assert_eq!(
        rs.stored_explicit.authored_for_assertion(),
        ExplicitFields::Struct {
            children: HashMap::new()
        },
        "the empty desired resource must replace Unrecorded without promoting provider keys"
    );
}

#[test]
fn test_from_provider_state_carry_prior_seeds_unrecorded_from_desired_without_provider_promotion() {
    use carina_core::differ::Diff;
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
    };

    let resource = Resource::with_provider("mock", "test.Resource", "main", None)
        .with_attribute("name", Value::Concrete(ConcreteValue::String("x".into())));
    let provider_state: carina_core::resource::State = State::existing(
        resource.id.clone(),
        HashMap::from([
            (
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("x".into())),
            ),
            (
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            ),
        ]),
    )
    .with_identifier("identifier");
    let mut existing = ResourceState::new("test.Resource", "main", "mock");
    existing.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Unrecorded,
        existing.stored_explicit.pending_for_assertion(),
    ));
    let schema = ResourceSchema::new("test.Resource")
        .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
        .attribute(
            AttributeSchema::optional("tags", AttributeType::map(AttributeType::string())).build(),
        );

    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        Some(&schema),
        RowBasis::Carried,
        None,
    )
    .unwrap();

    assert_eq!(
        row.stored_explicit.authored_for_assertion(),
        ExplicitFields::Struct {
            children: HashMap::from([("name".to_string(), ExplicitFields::Leaf)])
        },
        "an unknown prior record must be seeded only from desired keys"
    );

    let mut state = StateFile::new();
    state.upsert_resource(row).unwrap();
    let saved = state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    let stored = state.find_resource_for_id(&resource.id).unwrap();
    assert!(matches!(
        diff(
            &resolved(&resource),
            &provider_state,
            &saved,
            Some(&row_view(stored)),
            Some(&schema),
        ),
        Diff::NoChange(_)
    ));

    let removed_name = resolved(&Resource::with_provider(
        "mock",
        "test.Resource",
        "main",
        None,
    ));
    let Diff::Update {
        changed_attributes, ..
    } = diff(
        &removed_name,
        &provider_state,
        &saved,
        Some(&row_view(stored)),
        Some(&schema),
    )
    else {
        panic!("removing a desired key after repair must plan an update");
    };
    assert_eq!(changed_attributes, vec!["name".to_string()]);
}

#[test]
fn test_from_provider_state_carry_prior_without_prior_seeds_from_desired() {
    let resource = Resource::with_provider("mock", "test.Resource", "main", None)
        .with_attribute("name", Value::Concrete(ConcreteValue::String("x".into())));
    let provider_state: carina_core::resource::State = State::existing(
        resource.id.clone(),
        HashMap::from([
            (
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("x".into())),
            ),
            (
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            ),
        ]),
    )
    .with_identifier("identifier");

    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Carried,
        None,
    )
    .unwrap();

    assert_eq!(
        row.stored_explicit.authored_for_assertion(),
        ExplicitFields::Struct {
            children: HashMap::from([("name".to_string(), ExplicitFields::Leaf)])
        }
    );
}

#[test]
fn carried_without_existing_row_uses_read_basis_for_unmatched_list_elements() {
    let resource = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![list_rule(80, Some("authored"))])),
        );
    let provider_state = State::existing(
        resource.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(80, Some("authored")),
                list_rule(22, Some("out-of-band")),
            ])),
        )]),
    )
    .with_identifier("listener-id");

    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Carried,
        None,
    )
    .expect("carried row without prior state");

    let ExplicitFields::Struct { children } = row.stored_explicit.authored_for_assertion() else {
        panic!("expected resource-root Struct");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!("expected aligned rules ListElements");
    };
    assert_eq!(elements[1], ExplicitFields::Leaf);
}

#[test]
fn state_writer_accepted_remove_clears_authored_and_pending_returned_defaults() {
    for (key, returned) in [
        ("tags", Value::Concrete(ConcreteValue::Map(IndexMap::new()))),
        (
            "policy_document",
            Value::Concrete(ConcreteValue::String("default-policy".into())),
        ),
    ] {
        let authored = Resource::with_provider("mock", "test.Resource", "main", None)
            .with_attribute(key, returned.clone());
        let desired = Resource::with_provider("mock", "test.Resource", "main", None);
        let fresh = State::existing(
            desired.id.clone(),
            HashMap::from([(key.to_string(), returned)]),
        )
        .with_identifier("resource-id");
        let mut prior = resource_state_from_provider_state_for_resource_and_schema_for_test(
            &resolved(&authored),
            &fresh,
            None,
            None,
            RowBasis::Imported,
            None,
        )
        .unwrap();
        prior.set_stored_explicit(stored_authoring_fixture(
            prior.stored_explicit.authored_for_assertion(),
            PendingRemovals::try_new([
                vec![key.to_string()],
                vec![key.to_string(), "old_child".to_string()],
            ]),
        ));
        let accepted = AcceptedRequest::from_update_permit_for_test(
            &prepared_write::update_permit(&desired, fresh.to_snapshot(), &[key]),
        );
        let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
            &resolved(&desired),
            &fresh,
            Some(&prior),
            None,
            RowBasis::Applied(&accepted),
            None,
        )
        .unwrap();
        assert_explicit_struct_keys(&row.stored_explicit.authored_for_assertion(), &[]);
        assert!(row.stored_explicit.pending_for_assertion().is_none());
        let json = serde_json::to_value(&row).unwrap();
        assert!(json.get("pending_removals").is_none());
        assert!(json["explicit"]["children"].get(key).is_none());
        assert!(row.persisted_attributes().unwrap().contains_key(key));
    }
}

#[test]
fn state_writer_carried_struct_and_top_level_removals_survive_reload() {
    let settings = |description| {
        let mut fields = IndexMap::from([(
            "enabled".to_string(),
            Value::Concrete(ConcreteValue::Bool(true)),
        )]);
        if description {
            fields.insert(
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("old".into())),
            );
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };
    let authored = Resource::with_provider("mock", "test.Resource", "main", None)
        .with_attribute("settings", settings(true))
        .with_attribute("tags", Value::Concrete(ConcreteValue::Map(IndexMap::new())));
    let desired = Resource::with_provider("mock", "test.Resource", "main", None)
        .with_attribute("settings", settings(false));
    let fresh = State::existing(desired.id.clone(), authored.attributes.clone())
        .with_identifier("resource-id");
    let prior = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&authored),
        &fresh,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();
    let carried = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &fresh,
        Some(&prior),
        None,
        RowBasis::Carried,
        None,
    )
    .unwrap();
    let expected = serde_json::json!([["settings", "description"], ["tags"]]);
    let encoded = serde_json::to_value(&carried).unwrap();
    assert_eq!(encoded["pending_removals"], expected);
    assert_eq!(
        encoded["explicit"],
        serde_json::json!({"kind": "struct", "children": {
            "settings": {"kind": "struct", "children": {"enabled": {"kind": "leaf"}}}
        }})
    );
    let mut state = StateFile::new();
    state.upsert_resource(carried).unwrap();
    let loaded = load_state(&serde_json::to_string(&state).unwrap()).unwrap();
    let reloaded = loaded.find_resource_for_id(&desired.id).unwrap();
    let repeated = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &fresh,
        Some(reloaded),
        None,
        RowBasis::Carried,
        None,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(repeated.stored_explicit.pending_for_assertion()).unwrap(),
        expected
    );
    assert_eq!(
        repeated.stored_explicit.authored_for_assertion(),
        reloaded.stored_explicit.authored_for_assertion()
    );

    let gone = State::existing(desired.id.clone(), desired.attributes.clone())
        .with_identifier("resource-id");
    let converged = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &gone,
        Some(&repeated),
        None,
        RowBasis::Carried,
        None,
    )
    .unwrap();
    assert_eq!(
        converged.stored_explicit.authored_for_assertion(),
        repeated.stored_explicit.authored_for_assertion()
    );
    assert!(converged.stored_explicit.pending_for_assertion().is_none());
}

#[test]
fn state_writer_reauthored_paths_clear_pending_on_applied_and_carried_rows() {
    let desired = Resource::with_provider("mock", "test.Resource", "main", None)
        .with_attribute("settings", list_rule(80, Some("rewritten")))
        .with_attribute("tags", Value::Concrete(ConcreteValue::Map(IndexMap::new())));
    let fresh = State::existing(
        desired.id.clone(),
        HashMap::from([
            ("settings".to_string(), list_rule(80, Some("old"))),
            (
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            ),
        ]),
    )
    .with_identifier("resource-id");
    let mut prior = ResourceState::new("test.Resource", "main", "mock");
    prior.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::new(),
        },
        prior.stored_explicit.pending_for_assertion(),
    ));
    prior.set_stored_explicit(stored_authoring_fixture(
        prior.stored_explicit.authored_for_assertion(),
        PendingRemovals::try_new([
            vec!["settings".to_string(), "description".to_string()],
            vec!["tags".to_string()],
        ]),
    ));
    let accepted = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &desired,
        fresh.to_snapshot(),
        &["tags"],
    ));
    // Decision B authors settings.port when read and config are both 80, but
    // not when the read is 81. The matching empty tags map is authored on both
    // bases; description stays unauthored because "old" differs from "rewritten".
    for read_port in [80, 81] {
        let mut read = fresh.clone();
        read.attributes
            .insert("settings".to_string(), list_rule(read_port, Some("old")));
        for basis in [RowBasis::Applied(&accepted), RowBasis::Carried] {
            let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
                &resolved(&desired),
                &read,
                Some(&prior),
                None,
                basis,
                None,
            )
            .unwrap();
            assert!(row.stored_explicit.pending_for_assertion().is_none());
            let json = serde_json::to_value(&row).unwrap();
            assert_eq!(
                json["explicit"],
                if read_port == 80 {
                    serde_json::json!({"kind": "struct", "children": {
                        "settings": {"kind": "struct", "children": {
                            "port": {"kind": "leaf"}
                        }},
                        "tags": {"kind": "struct", "children": {}}
                    }})
                } else {
                    serde_json::json!({"kind": "struct", "children": {
                        "tags": {"kind": "struct", "children": {}}
                    }})
                }
            );
        }
    }
}

#[test]
fn state_writer_import_clears_prior_pending_removals() {
    let desired = Resource::with_provider("mock", "test.Resource", "main", None);
    let fresh: State = State::existing(
        desired.id.clone(),
        HashMap::from([(
            "tags".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
        )]),
    )
    .with_identifier("resource-id");
    let mut prior = ResourceState::new("test.Resource", "main", "mock");
    prior.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([("tags".to_string(), ExplicitFields::Leaf)]),
        },
        prior.stored_explicit.pending_for_assertion(),
    ));
    prior.set_stored_explicit(stored_authoring_fixture(
        prior.stored_explicit.authored_for_assertion(),
        PendingRemovals::try_new([vec!["tags".to_string()]]),
    ));
    let imported = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &fresh,
        Some(&prior),
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();
    assert_explicit_struct_keys(&imported.stored_explicit.authored_for_assertion(), &[]);
    assert!(imported.stored_explicit.pending_for_assertion().is_none());
}

#[test]
fn test_from_provider_state_carry_prior_records_partially_removed_authored_key_as_pending() {
    let resource = Resource::with_provider("mock", "test.Resource", "main", None).with_attribute(
        "name",
        Value::Concrete(ConcreteValue::String("kept".into())),
    );
    let provider_state: carina_core::resource::State = State::existing(
        resource.id.clone(),
        HashMap::from([
            (
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("kept".into())),
            ),
            (
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            ),
        ]),
    )
    .with_identifier("resource-id");
    let prior_explicit = ExplicitFields::Struct {
        children: HashMap::from([
            ("name".to_string(), ExplicitFields::Leaf),
            (
                "tags".to_string(),
                ExplicitFields::Struct {
                    children: HashMap::new(),
                },
            ),
        ]),
    };
    let mut existing = ResourceState::new("test.Resource", "main", "mock");
    existing.set_stored_explicit(stored_authoring_fixture(
        prior_explicit,
        existing.stored_explicit.pending_for_assertion(),
    ));

    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        None,
        RowBasis::Carried,
        None,
    )
    .unwrap();

    assert_explicit_struct_keys(&row.stored_explicit.authored_for_assertion(), &["name"]);
    assert_eq!(
        serde_json::to_value(row.stored_explicit.pending_for_assertion()).unwrap(),
        serde_json::json!([["tags"]]),
        "a failed partial removal must remain pending outside the authored record"
    );
}

#[test]
fn test_from_provider_state_carry_prior_records_removed_list_without_retaining_alignment() {
    let resource = Resource::with_provider("mock", "test.Resource", "main", None).with_attribute(
        "name",
        Value::Concrete(ConcreteValue::String("kept".into())),
    );
    let provider_state: carina_core::resource::State = State::existing(
        resource.id.clone(),
        HashMap::from([
            (
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("kept".into())),
            ),
            (
                "k".to_string(),
                Value::Concrete(ConcreteValue::List(vec![
                    Value::Concrete(ConcreteValue::Int(2)),
                    Value::Concrete(ConcreteValue::Int(1)),
                ])),
            ),
        ]),
    )
    .with_identifier("resource-id");
    let mut existing = ResourceState::new("test.Resource", "main", "mock");
    existing.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([
                ("name".to_string(), ExplicitFields::Leaf),
                (
                    "k".to_string(),
                    ExplicitFields::ListElements {
                        elements: vec![ExplicitFields::Leaf, ExplicitFields::Leaf],
                    },
                ),
            ]),
        },
        existing.stored_explicit.pending_for_assertion(),
    ));

    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        None,
        RowBasis::Carried,
        None,
    )
    .unwrap();

    assert_explicit_struct_keys(&row.stored_explicit.authored_for_assertion(), &["name"]);
    assert_eq!(
        serde_json::to_value(row.stored_explicit.pending_for_assertion()).unwrap(),
        serde_json::json!([["k"]]),
        "a removed list must not retain prior element alignment in explicit"
    );
}

#[test]
fn test_from_provider_state_carry_prior_drops_removed_key_absent_from_fresh_state() {
    let resource = Resource::with_provider("mock", "test.Resource", "main", None).with_attribute(
        "name",
        Value::Concrete(ConcreteValue::String("kept".into())),
    );
    let provider_state: carina_core::resource::State = State::existing(
        resource.id.clone(),
        HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("kept".into())),
        )]),
    )
    .with_identifier("resource-id");
    let mut existing = ResourceState::new("test.Resource", "main", "mock");
    existing.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([
                ("name".to_string(), ExplicitFields::Leaf),
                ("foo".to_string(), ExplicitFields::Leaf),
            ]),
        },
        existing.stored_explicit.pending_for_assertion(),
    ));

    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        None,
        RowBasis::Carried,
        None,
    )
    .unwrap();

    assert_eq!(
        row.stored_explicit.authored_for_assertion(),
        ExplicitFields::Struct {
            children: HashMap::from([("name".to_string(), ExplicitFields::Leaf)])
        },
        "a carried removal stops being pending once the provider no longer returns the key"
    );
}

#[test]
fn carried_top_level_unrecorded_child_still_plans_its_removal() {
    use carina_core::differ::Diff;

    let authored = Resource::with_provider("mock", "test.Resource", "main", None).with_attribute(
        "legacy",
        Value::Concrete(ConcreteValue::String("provider-value".into())),
    );
    let provider_state: carina_core::resource::State = State::existing(
        authored.id.clone(),
        HashMap::from([(
            "legacy".to_string(),
            Value::Concrete(ConcreteValue::String("provider-value".into())),
        )]),
    )
    .with_identifier("resource-id");
    let mut prior = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&authored),
        &provider_state,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .expect("prior row");
    prior.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([("legacy".to_string(), ExplicitFields::Unrecorded)]),
        },
        prior.stored_explicit.pending_for_assertion(),
    ));

    let desired = Resource::with_provider("mock", "test.Resource", "main", None);
    let carried = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &provider_state,
        Some(&prior),
        None,
        RowBasis::Carried,
        None,
    )
    .expect("carried row");
    let ExplicitFields::Struct { children } = carried.stored_explicit.authored_for_assertion()
    else {
        panic!("expected carried root Struct");
    };
    assert!(!children.contains_key("legacy"));
    assert_eq!(
        serde_json::to_value(carried.stored_explicit.pending_for_assertion()).unwrap(),
        serde_json::json!([["legacy"]])
    );

    let mut state = StateFile::new();
    state.upsert_resource(carried.clone()).unwrap();
    let saved = state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    assert!(matches!(
        diff(
            &resolved(&desired),
            &provider_state,
            &saved,
            Some(&row_view(&carried)),
            None,
        ),
        Diff::Update {
            ref changed_attributes,
            ..
        } if changed_attributes == &["legacy".to_string()]
    ));
}

#[test]
fn carried_list_pending_removal_transfers_across_unique_reorder() {
    use carina_core::differ::Diff;

    let (desired, fresh, carried) = carried_rules_fixture(
        vec![list_rule(80, Some("web")), list_rule(443, None)],
        vec![list_rule(443, None), list_rule(80, None)],
        vec![list_rule(443, None), list_rule(80, Some("web"))],
    );
    assert_pending_rules(&carried, &[&["description"]]);
    let explicit = carried.stored_explicit.authored_for_assertion();
    let view = row_view(&carried);
    let ExplicitFields::Struct { children } = &explicit else {
        panic!("expected carried root Struct");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!("a uniquely paired removal must retain aligned ListElements");
    };
    assert_explicit_struct_keys(&elements[0], &["port"]);
    assert_explicit_struct_keys(&elements[1], &["port"]);

    let mut state = StateFile::new();
    state.upsert_resource(carried).unwrap();
    let saved = state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    assert!(matches!(
        diff(
            &resolved(&desired),
            &fresh,
            &saved,
            Some(&view),
            None,
        ),
        Diff::Update {
            ref changed_attributes,
            ..
        } if changed_attributes == &["rules".to_string()]
    ));
}

#[test]
fn carried_unrecorded_secret_list_stays_opaque_without_element_identity() {
    let authored_rule = |port: i64, description: Option<&str>, token: &str| {
        let Value::Concrete(ConcreteValue::Map(mut fields)) = list_rule(port, description) else {
            unreachable!("list_rule always returns a map");
        };
        fields.insert(
            "token".to_string(),
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String(token.to_string().into()),
                )),
            )),
        );
        Value::Concrete(ConcreteValue::Map(fields))
    };
    let provider_rule = |port: i64, description: Option<&str>, token: &str| {
        let Value::Concrete(ConcreteValue::Map(mut fields)) = list_rule(port, description) else {
            unreachable!("list_rule always returns a map");
        };
        fields.insert(
            "token".to_string(),
            Value::Concrete(ConcreteValue::String(token.to_string().into())),
        );
        Value::Concrete(ConcreteValue::Map(fields))
    };

    let applied = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![
                authored_rule(80, Some("web"), "alpha"),
                authored_rule(443, None, "beta"),
            ])),
        );
    let prior_provider = State::existing(
        applied.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                provider_rule(80, Some("web"), "alpha"),
                provider_rule(443, None, "beta"),
            ])),
        )]),
    )
    .with_identifier("listener-id");
    let prior = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&applied),
        &prior_provider,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .expect("initial row with secret-bearing list elements");

    let desired = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![
                authored_rule(443, None, "beta"),
                authored_rule(80, None, "alpha"),
            ])),
        );
    let fresh = State::existing(
        desired.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                provider_rule(443, None, "beta"),
                provider_rule(80, Some("web"), "alpha"),
            ])),
        )]),
    )
    .with_identifier("listener-id");
    let carried = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &fresh,
        Some(&prior),
        None,
        RowBasis::Carried,
        None,
    )
    .expect("unrecorded list secrets remain protected");
    let rules = carried
        .persisted_attributes()
        .unwrap()
        .encoded_value("rules")
        .unwrap()
        .as_json();
    assert_eq!(rules.as_object().unwrap().len(), 1);
    assert!(rules[carina_core::value::PERSISTED_SECRET_KEY].is_string());
    let serialized = serde_json::to_string(&carried).unwrap();
    assert!(!serialized.contains("\"alpha\""));
    assert!(!serialized.contains("\"beta\""));
}

#[test]
fn carried_list_with_secret_field_still_pairs_by_ordinary_identity_fields() {
    use carina_core::schema::{
        PatternAttributeSchema as Attr, PatternAttributeType as Ty, PatternResourceSchema,
        PatternStructField as Field,
    };
    let schema = PatternResourceSchema::new("listener.Listener")
        .attribute(
            Attr::optional(
                "rules",
                Ty::list(Ty::struct_(
                    "Rule",
                    vec![
                        Field::required("port", Ty::int()).build(),
                        Field::optional("description", Ty::string()).build(),
                        Field::optional("token", Ty::string()).write_only().build(),
                    ],
                )),
            )
            .build(),
        )
        .validate()
        .expect("write-only list field schema validates");
    let mut schemas = SchemaRegistry::new();
    schemas.insert("mock", schema.clone());
    let authored_rule = |port: i64, description: Option<&str>, token: &str| {
        let Value::Concrete(ConcreteValue::Map(mut fields)) = list_rule(port, description) else {
            unreachable!("list_rule always returns a map");
        };
        fields.insert(
            "token".to_string(),
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String(token.to_string().into()),
                )),
            )),
        );
        Value::Concrete(ConcreteValue::Map(fields))
    };
    let applied = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![
                authored_rule(80, Some("web"), "alpha"),
                authored_rule(443, None, "beta"),
            ])),
        );
    let prior_provider = State::existing(
        applied.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(80, Some("web")),
                list_rule(443, None),
            ])),
        )]),
    )
    .with_identifier("listener-id");
    let accepted = AcceptedRequest::from_create_permit_for_test(
        &prepared_write::create_permit_with_schemas(&applied, &schemas),
    );
    let prior = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&applied),
        &prior_provider,
        None,
        Some(schema.as_schema()),
        RowBasis::Applied(&accepted),
        None,
    )
    .expect("initial row with secret-bearing list elements");
    let leaves = prior
        .nested_write_only()
        .get("rules")
        .expect("accepted token leaves are recorded");
    assert_eq!(leaves.len(), 2);
    assert!(
        leaves
            .iter()
            .all(|(_, value)| value.as_json()["$secret"].is_string())
    );
    let stored_rules = prior
        .persisted_attributes()
        .unwrap()
        .encoded_value("rules")
        .unwrap()
        .as_json()
        .as_array()
        .expect("accepted secret leaves stay inside the list");
    assert!(
        stored_rules
            .iter()
            .all(|rule| rule["token"]["$secret"].is_string())
    );

    let desired = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![
                authored_rule(443, None, "beta"),
                authored_rule(80, None, "alpha"),
            ])),
        );
    let fresh = State::existing(
        desired.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(443, None),
                list_rule(80, Some("web")),
            ])),
        )]),
    )
    .with_identifier("listener-id");
    let carried = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &fresh,
        Some(&prior),
        Some(schema.as_schema()),
        RowBasis::Carried,
        None,
    )
    .expect("secret hashes must not prevent ordinary unique pairing");
    let ExplicitFields::Struct { children } = carried.stored_explicit.authored_for_assertion()
    else {
        panic!("expected carried root Struct");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!("unique port identity should retain aligned ListElements");
    };
    assert_explicit_struct_keys(&elements[0], &["port", "token"]);
    assert_explicit_struct_keys(&elements[1], &["port", "token"]);
    assert_pending_rules(&carried, &[&["description"]]);
}

#[test]
fn carried_ambiguous_heterogeneous_removal_retries_the_whole_list() {
    use carina_core::differ::Diff;

    let applied_rules = vec![list_rule(80, Some("a")), list_rule(80, Some("b"))];
    let desired_rules = vec![list_rule(80, None), list_rule(80, Some("b"))];
    let (desired, fresh, carried) =
        carried_rules_fixture(applied_rules.clone(), desired_rules, applied_rules);
    assert_pending_rules(&carried, &[&["description"]]);

    let explicit = row_view(&carried);
    let mut state = StateFile::new();
    state.upsert_resource(carried).unwrap();
    let saved = state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    assert!(matches!(
        diff(
            &resolved(&desired),
            &fresh,
            &saved,
            Some(&explicit),
            None,
        ),
        Diff::Update {
            ref changed_attributes,
            ..
        } if changed_attributes == &["rules".to_string()]
    ));
}

#[test]
fn carried_list_pending_removal_with_duplicates_falls_back_to_whole_value() {
    let (_desired, _fresh, carried) = carried_rules_fixture(
        vec![list_rule(80, Some("web")), list_rule(80, None)],
        vec![list_rule(80, None), list_rule(80, None)],
        vec![list_rule(80, Some("web")), list_rule(80, None)],
    );
    assert_pending_rules(&carried, &[&["description"]]);

    let mut state = StateFile::new();
    state.upsert_resource(carried).unwrap();
    let encoded = serde_json::to_string(&state).expect("pending-removal state serializes");
    assert!(encoded.contains(r#""pending_removals":[["rules","description"]]"#));
    assert!(!encoded.contains("whole-value"));
    let reloaded = load_state(&encoded).expect("current pending-removal state reloads");
    assert_eq!(
        reloaded.resources()[0]
            .stored_explicit
            .authored_for_assertion(),
        state.resources()[0]
            .stored_explicit
            .authored_for_assertion()
    );
    assert_eq!(
        reloaded.resources()[0]
            .stored_explicit
            .pending_for_assertion(),
        state.resources()[0].stored_explicit.pending_for_assertion()
    );
}

#[test]
fn carried_converged_duplicate_elements_stay_aligned_across_refresh() {
    use carina_core::differ::Diff;

    let rules = vec![
        list_rule(80, Some("web")),
        list_rule(80, Some("web")),
        list_rule(80, None),
    ];
    let (desired, fresh, first_refresh) =
        carried_rules_fixture(rules.clone(), rules.clone(), rules);

    let assert_aligned = |row: &ResourceState| {
        assert!(
            row.stored_explicit.pending_for_assertion().is_none(),
            "a converged list must clear pending removals"
        );
        let ExplicitFields::Struct { children } = row.stored_explicit.authored_for_assertion()
        else {
            panic!("expected carried root Struct");
        };
        assert!(
            matches!(children["rules"], ExplicitFields::ListElements { .. }),
            "a converged duplicate list must not acquire pending removals: {:?}",
            children["rules"]
        );
    };
    assert_aligned(&first_refresh);

    // A stale pending removal from an earlier ambiguous removal must clear under
    // the same converged counts, even though the duplicate elements still
    // cannot be assigned identities.
    let mut stale_marker = first_refresh.clone();
    stale_marker.set_stored_explicit(stored_authoring_fixture(
        stale_marker.stored_explicit.authored_for_assertion(),
        pending_rules(&[&["description"]]),
    ));
    let marker_refresh = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &fresh,
        Some(&stale_marker),
        None,
        RowBasis::Carried,
        None,
    )
    .expect("converged authored counts should clear stale pending removals");
    assert_aligned(&marker_refresh);

    let second_refresh = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &fresh,
        Some(&marker_refresh),
        None,
        RowBasis::Carried,
        None,
    )
    .expect("a second refresh should remain converged");
    assert_aligned(&second_refresh);

    let mut state = StateFile::new();
    state.upsert_resource(second_refresh.clone()).unwrap();
    let saved = state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    assert!(matches!(
        diff(
            &resolved(&desired),
            &fresh,
            &saved,
            Some(&row_view(&second_refresh)),
            None,
        ),
        Diff::NoChange(_)
    ));
}

#[test]
fn carried_list_pending_removal_with_reorder_and_mutation_falls_back_to_whole_value() {
    let with_protocol = |mut rule: Value| {
        let Value::Concrete(ConcreteValue::Map(fields)) = &mut rule else {
            unreachable!("test rule is a map");
        };
        fields.insert(
            "protocol".to_string(),
            Value::Concrete(ConcreteValue::String("tcp".into())),
        );
        rule
    };
    let (_desired, _fresh, carried) = carried_rules_fixture(
        vec![
            with_protocol(list_rule(80, Some("web"))),
            with_protocol(list_rule(443, None)),
        ],
        vec![
            with_protocol(list_rule(8443, None)),
            with_protocol(list_rule(8080, None)),
        ],
        vec![
            with_protocol(list_rule(443, None)),
            with_protocol(list_rule(80, Some("web"))),
        ],
    );
    assert_pending_rules(&carried, &[&["description"]]);
}

#[test]
fn carried_whole_value_keeps_remaining_pending_removal_after_partial_success() {
    use carina_core::differ::Diff;

    let applied_rules = vec![
        list_rule_with_tag(80, Some("web"), None),
        list_rule_with_tag(80, None, Some("legacy")),
    ];
    let desired_rules = vec![
        list_rule_with_tag(80, None, None),
        list_rule_with_tag(80, None, None),
    ];
    let (desired, _fresh, first_carried) =
        carried_rules_fixture(applied_rules.clone(), desired_rules, applied_rules);
    assert_pending_rules(&first_carried, &[&["description"], &["tag"]]);

    // The description removal completed out of band, but the tag removal did
    // not. Clearing pending removals here would hide the remaining removal again.
    let partially_updated = State::existing(
        desired.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                list_rule_with_tag(80, None, None),
                list_rule_with_tag(80, None, Some("legacy")),
            ])),
        )]),
    )
    .with_identifier("listener-id");
    let carried = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &partially_updated,
        Some(&first_carried),
        None,
        RowBasis::Carried,
        None,
    )
    .expect("partial provider progress should remain carryable");
    assert_pending_rules(&carried, &[&["tag"]]);

    let explicit = row_view(&carried);
    let mut state = StateFile::new();
    state.upsert_resource(carried).unwrap();
    let saved = state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    assert!(matches!(
        diff(
            &resolved(&desired),
            &partially_updated,
            &saved,
            Some(&explicit),
            None,
        ),
        Diff::Update {
            ref changed_attributes,
            ..
        } if changed_attributes == &["rules".to_string()]
    ));
}

#[test]
fn carried_whole_value_clears_when_readded_field_has_a_unique_pair() {
    use carina_core::differ::Diff;
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
        CompiledStructField as StructField,
    };

    let authored_rules = vec![list_rule(80, Some("web")), list_rule(80, None)];
    let provider_rules: Vec<_> = authored_rules
        .iter()
        .cloned()
        .map(with_provider_status)
        .collect();
    let schema = ResourceSchema::new("listener.Listener").attribute(
        AttributeSchema::optional(
            "rules",
            AttributeType::list(AttributeType::struct_(
                "Rule",
                vec![
                    StructField::optional("port", AttributeType::int()).build(),
                    StructField::optional("description", AttributeType::string()).build(),
                    StructField::provider_populated("provider_status", AttributeType::string())
                        .build(),
                ],
            )),
        )
        .build(),
    );
    let applied = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(authored_rules.clone())),
        );
    let provider = State::existing(
        applied.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(provider_rules)),
        )]),
    )
    .with_identifier("listener-id");
    let prior = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&applied),
        &provider,
        None,
        Some(&schema),
        RowBasis::Imported,
        None,
    )
    .expect("initial applied row");
    let removed = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(80, None),
                list_rule(80, None),
            ])),
        );
    let marker = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&removed),
        &provider,
        Some(&prior),
        Some(&schema),
        RowBasis::Carried,
        None,
    )
    .expect("ambiguous removal should be carried");
    let ExplicitFields::Struct { children } = marker.stored_explicit.authored_for_assertion()
    else {
        panic!("expected carried root Struct");
    };
    assert_eq!(
        serde_json::to_value(&children["rules"]).unwrap(),
        serde_json::json!({
            "kind": "list-elements",
            "elements": [
                {"kind": "struct", "children": {"port": {"kind": "leaf"}}},
                {"kind": "struct", "children": {"port": {"kind": "leaf"}}}
            ]
        })
    );
    assert_eq!(
        serde_json::to_value(&marker).unwrap()["pending_removals"],
        serde_json::json!([["rules", "description"]])
    );

    // The fresh element that still has description now pairs uniquely to the
    // desired element that re-adds it. Decision B authors description on element
    // 0 because read and config are both "web", and clears the pending marker.
    let refreshed = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&applied),
        &provider,
        Some(&marker),
        Some(&schema),
        RowBasis::Carried,
        None,
    )
    .expect("re-added field should clear the pending removal on refresh");
    let ExplicitFields::Struct { children } = refreshed.stored_explicit.authored_for_assertion()
    else {
        panic!("expected refreshed root Struct");
    };
    assert_eq!(
        serde_json::to_value(&children["rules"]).unwrap(),
        serde_json::json!({
            "kind": "list-elements",
            "elements": [
                {"kind": "struct", "children": {
                    "port": {"kind": "leaf"},
                    "description": {"kind": "leaf"}
                }},
                {"kind": "struct", "children": {"port": {"kind": "leaf"}}}
            ]
        })
    );
    assert!(refreshed.stored_explicit.pending_for_assertion().is_none());

    // Decision B must not author description when the read differs from "web".
    let mut differing_read = provider.clone();
    differing_read.attributes.insert(
        "rules".to_string(),
        Value::Concrete(ConcreteValue::List(vec![
            with_provider_status(list_rule(80, Some("different"))),
            with_provider_status(list_rule(80, None)),
        ])),
    );
    let differing = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&applied),
        &differing_read,
        Some(&marker),
        Some(&schema),
        RowBasis::Carried,
        None,
    )
    .expect("a differing read should remain carryable");
    let ExplicitFields::Struct { children } = differing.stored_explicit.authored_for_assertion()
    else {
        panic!("expected differing read root Struct");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!("expected differing read list elements");
    };
    assert_explicit_struct_keys(&elements[0], &["port"]);
    assert_explicit_struct_keys(&elements[1], &["port"]);

    let explicit = row_view(&refreshed);
    let mut state = StateFile::new();
    state.upsert_resource(refreshed.clone()).unwrap();
    let saved = state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    assert!(matches!(
        diff(
            &resolved(&applied),
            &provider,
            &saved,
            Some(&explicit),
            Some(&schema),
        ),
        Diff::NoChange(_)
    ));

    let accepted =
        AcceptedRequest::from_create_permit_for_test(&prepared_write::create_permit(&applied));
    let applied_row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&applied),
        &provider,
        Some(&refreshed),
        Some(&schema),
        RowBasis::Applied(&accepted),
        None,
    )
    .expect("successful apply rebuilds the authoring record");
    let ExplicitFields::Struct { children } = applied_row.stored_explicit.authored_for_assertion()
    else {
        panic!("expected applied root Struct");
    };
    assert_eq!(
        serde_json::to_value(&children["rules"]).unwrap(),
        serde_json::json!({
            "kind": "list-elements",
            "elements": [
                {"kind": "struct", "children": {
                    "port": {"kind": "leaf"},
                    "description": {"kind": "leaf"}
                }},
                {"kind": "struct", "children": {"port": {"kind": "leaf"}}}
            ]
        })
    );
    assert!(
        applied_row
            .stored_explicit
            .pending_for_assertion()
            .is_none()
    );

    let mut state = StateFile::new();
    state.upsert_resource(applied_row.clone()).unwrap();
    let saved = state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    assert!(matches!(
        diff(
            &resolved(&applied),
            &provider,
            &saved,
            Some(&row_view(&applied_row)),
            Some(&schema),
        ),
        Diff::NoChange(_)
    ));
}

#[test]
fn carried_legacy_list_mixed_refresh_rebuilds_alignment_and_plans_clean() {
    use carina_core::differ::Diff;
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
        CompiledStructField as StructField,
    };

    let authored_rules = vec![list_rule(80, Some("web")), list_rule(443, None)];
    let provider_rules: Vec<_> = authored_rules
        .iter()
        .cloned()
        .map(with_provider_status)
        .collect();
    let schema = ResourceSchema::new("listener.Listener").attribute(
        AttributeSchema::optional(
            "rules",
            AttributeType::list(AttributeType::struct_(
                "Rule",
                vec![
                    StructField::optional("port", AttributeType::int()).build(),
                    StructField::optional("description", AttributeType::string()).build(),
                    // Deliberately not read-only: Whole-list comparison would expose this
                    // provider-populated field as a phantom removal.
                    StructField::optional("provider_status", AttributeType::string()).build(),
                ],
            )),
        )
        .build(),
    );
    let desired = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(authored_rules)),
        );
    let provider = State::existing(
        desired.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(provider_rules)),
        )]),
    )
    .with_identifier("listener-id");
    let mut prior = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &provider,
        None,
        Some(&schema),
        RowBasis::Imported,
        None,
    )
    .expect("initial row");
    prior.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([(
                "rules".to_string(),
                ExplicitFields::List {
                    element: Box::new(ExplicitFields::Struct {
                        children: HashMap::from([
                            ("port".to_string(), ExplicitFields::Leaf),
                            ("description".to_string(), ExplicitFields::Leaf),
                        ]),
                    }),
                },
            )]),
        },
        prior.stored_explicit.pending_for_assertion(),
    ));

    let refreshed = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &provider,
        Some(&prior),
        Some(&schema),
        RowBasis::Carried,
        None,
    )
    .expect("legacy row refresh");
    let ExplicitFields::Struct { children } = refreshed.stored_explicit.authored_for_assertion()
    else {
        panic!("expected refreshed root Struct");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!("a mixed list without a removal must upgrade to ListElements");
    };
    assert_explicit_struct_keys(&elements[0], &["port", "description"]);
    assert_explicit_struct_keys(&elements[1], &["port"]);

    let mut state = StateFile::new();
    state.upsert_resource(refreshed.clone()).unwrap();
    let saved = state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    assert!(matches!(
        diff(
            &resolved(&desired),
            &provider,
            &saved,
            Some(&row_view(&refreshed)),
            Some(&schema),
        ),
        Diff::NoChange(_)
    ));
}

#[test]
fn carried_list_without_pending_removal_keeps_rebuilt_alignment() {
    let (_desired, _fresh, carried) = carried_rules_fixture(
        vec![list_rule(80, Some("web")), list_rule(443, None)],
        vec![list_rule(80, Some("web")), list_rule(443, None)],
        vec![list_rule(443, None), list_rule(80, Some("web"))],
    );
    let ExplicitFields::Struct { children } = carried.stored_explicit.authored_for_assertion()
    else {
        panic!("expected carried root Struct");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!("a list without a pending removal must stay aligned");
    };
    assert_explicit_struct_keys(&elements[0], &["port"]);
    assert_explicit_struct_keys(&elements[1], &["port", "description"]);
}

#[test]
fn test_from_provider_state_records_empty_struct_for_fresh_empty_body_resource() {
    // An empty desired resource is an authoritative record that the user
    // authored no attributes, including for green-field writes and imports.
    use carina_core::explicit::ExplicitFields;
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};

    let resource = Resource::with_provider("aws", "sts.CallerIdentity", "caller", None);
    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("identifier".to_string()),
        attributes: [(
            "account_id".to_string(),
            Value::Concrete(ConcreteValue::String("123456789012".into())),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();

    assert_eq!(
        rs.stored_explicit.authored_for_assertion(),
        ExplicitFields::Struct {
            children: HashMap::new()
        },
        "first-apply empty-body resource must record an empty authored set"
    );
}

#[test]
fn test_from_provider_state_replaces_prior_authored_keys_after_all_attributes_are_deleted() {
    use carina_core::differ::Diff;
    use carina_core::explicit::ExplicitFields;
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
        CompiledResourceSchema as ResourceSchema,
    };

    let resource = Resource::with_provider("awscc", "ec2.InternetGateway", "igw", None);
    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("id".to_string()),
        attributes: [(
            "tags".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let mut existing = ResourceState::new("ec2.InternetGateway", "igw", "awscc");
    existing.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([(
                "tags".into(),
                ExplicitFields::Struct {
                    children: HashMap::new(),
                },
            )]),
        },
        existing.stored_explicit.pending_for_assertion(),
    ));
    let schema = ResourceSchema::new("ec2.InternetGateway").attribute(
        AttributeSchema::optional("tags", AttributeType::map(AttributeType::string())).build(),
    );

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        Some(&schema),
        RowBasis::Imported,
        None,
    )
    .unwrap();

    assert_eq!(
        rs.stored_explicit.authored_for_assertion(),
        ExplicitFields::Struct {
            children: HashMap::new()
        },
        "deleting all desired attributes must clear the prior authored keys"
    );

    let mut state = StateFile::new();
    state.upsert_resource(rs).unwrap();
    let encoded = serde_json::to_string(&state).expect("current state serializes");
    let reloaded = load_state(&encoded).expect("current state reloads");
    let reloaded_row = reloaded
        .find_resource_for_id(&resource.id)
        .expect("reloaded IGW row");
    assert_eq!(
        reloaded_row.stored_explicit.authored_for_assertion(),
        ExplicitFields::Struct {
            children: HashMap::new()
        },
        "a current-version empty authored set must round-trip without becoming Unrecorded"
    );

    let saved = reloaded
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    assert!(matches!(
        diff(
            &resolved(&resource),
            &provider_state,
            &saved,
            Some(&row_view(reloaded_row)),
            Some(&schema),
        ),
        Diff::NoChange(_)
    ));
    assert!(matches!(
        diff(
            &resolved(&resource),
            &provider_state,
            &saved,
            Some(&stored_authoring_fixture(ExplicitFields::Unrecorded.clone(), None).view()),
            Some(&schema),
        ),
        Diff::NoChange(_)
    ));
}

#[test]
fn test_from_provider_state_replaces_prior_top_level_list_when_resource_attrs_empty() {
    let resource = Resource::with_provider("mock", "test.Resource", "empty", None);
    let provider_state: carina_core::resource::State = State::existing(
        resource.id.clone(),
        HashMap::from([(
            "provider_value".to_string(),
            Value::Concrete(ConcreteValue::String("value".into())),
        )]),
    )
    .with_identifier("resource-id");
    let mut existing = ResourceState::new("test.Resource", "empty", "mock");
    let populated = ExplicitFields::ListElements {
        elements: vec![ExplicitFields::Struct {
            children: HashMap::from([("id".to_string(), ExplicitFields::Leaf)]),
        }],
    };
    existing.set_stored_explicit(stored_authoring_fixture(
        populated.clone(),
        existing.stored_explicit.pending_for_assertion(),
    ));

    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();

    assert_eq!(
        row.stored_explicit.authored_for_assertion(),
        ExplicitFields::Struct {
            children: HashMap::new(),
        }
    );
}

#[test]
fn bodyless_refresh_demotes_reordered_list_elements_and_merge_stays_conservative() {
    use carina_core::differ::Diff;

    let resource: Resource = Resource::with_provider("mock", "listener.Listener", "listener", None);
    let reordered_provider = State::existing(
        resource.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(443, Some("provider-default")),
                list_rule(80, Some("web")),
            ])),
        )]),
    )
    .with_identifier("listener-id");
    let mut existing = ResourceState::new("listener.Listener", "listener", "mock");
    existing.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([(
                "rules".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![
                        ExplicitFields::Struct {
                            children: HashMap::from([
                                ("port".to_string(), ExplicitFields::Leaf),
                                ("description".to_string(), ExplicitFields::Leaf),
                            ]),
                        },
                        ExplicitFields::Struct {
                            children: HashMap::from([("port".to_string(), ExplicitFields::Leaf)]),
                        },
                    ],
                },
            )]),
        },
        existing.stored_explicit.pending_for_assertion(),
    ));

    let row = existing
        .refreshable()
        .expect("an orphan row without an in-flight create can refresh")
        .refreshed_from_provider_state(&reordered_provider, None)
        .unwrap();
    let ExplicitFields::Struct { children } = row.stored_explicit.authored_for_assertion() else {
        panic!("expected preserved root Struct");
    };
    let ExplicitFields::List { element } = &children["rules"] else {
        panic!("reordered provider values must demote nested ListElements");
    };
    assert_explicit_struct_keys(element, &["port", "description"]);

    let mut state = StateFile::new();
    state.upsert_resource(row.clone()).unwrap();
    let saved = state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    let reauthored = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(80, None),
                list_rule(443, None),
            ])),
        );
    assert!(matches!(
        diff(
            &resolved(&reauthored),
            &reordered_provider,
            &saved,
            Some(&row_view(&row)),
            None,
        ),
        Diff::NoChange(_)
    ));
}

#[test]
fn bodyless_refresh_preserves_whole_value_without_guessing_alignment() {
    let resource: Resource = Resource::with_provider("mock", "listener.Listener", "listener", None);
    let provider = State::existing(
        resource.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(80, Some("web")),
                list_rule(80, None),
            ])),
        )]),
    )
    .with_identifier("listener-id");
    let mut existing = ResourceState::new("listener.Listener", "listener", "mock");
    existing.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([("rules".to_string(), ExplicitFields::Leaf)]),
        },
        existing.stored_explicit.pending_for_assertion(),
    ));

    existing.set_stored_explicit(stored_authoring_fixture(
        existing.stored_explicit.authored_for_assertion(),
        pending_rules(&[&["description"]]),
    ));
    let refreshed = existing
        .refreshable()
        .expect("orphan row is refreshable")
        .refreshed_from_provider_state(&provider, None)
        .expect("orphan refresh succeeds");

    assert_eq!(
        refreshed.stored_explicit.authored_for_assertion(),
        existing.stored_explicit.authored_for_assertion()
    );
    assert_eq!(
        refreshed.stored_explicit.pending_for_assertion(),
        existing.stored_explicit.pending_for_assertion()
    );
}

#[test]
fn test_from_provider_state_replaces_unrecorded_when_desired_and_state_attrs_are_empty() {
    // Even with no stored provider attributes, the empty desired resource is
    // authoritative and records an empty authored set.
    use carina_core::explicit::ExplicitFields;
    use carina_core::resource::{Resource, State as ProviderState};

    let resource = Resource::with_provider("awscc", "sso.Assignment", "x", None);
    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("id".to_string()),
        attributes: std::collections::BTreeMap::new(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let mut existing = ResourceState::new("sso.Assignment", "x", "awscc");
    existing.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Unrecorded,
        existing.stored_explicit.pending_for_assertion(),
    ));

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();

    assert_eq!(
        rs.stored_explicit.authored_for_assertion(),
        ExplicitFields::Struct {
            children: HashMap::new()
        }
    );
}

#[test]
fn test_multi_provider_resources_do_not_collide() {
    use carina_core::resource::Resource;

    let mut state = StateFile::new();

    // Store two resources with the same resource_type and name but different providers
    let aws_resource = ResourceState::try_applied("s3.Bucket", "main", "aws", "aws-bucket-id")
        .expect("fixture identifier is non-empty");
    let awscc_resource =
        ResourceState::try_applied("s3.Bucket", "main", "awscc", "awscc-bucket-id")
            .expect("fixture identifier is non-empty");

    state
        .upsert_resource(aws_resource)
        .expect("test state setup must be valid");
    state
        .upsert_resource(awscc_resource)
        .expect("test state setup must be valid");

    // Both should be stored independently
    assert_eq!(state.resources.len(), 2);

    // find_resource should return the correct one for each provider
    let found_aws = state.find_resource("aws", "s3.Bucket", "main").unwrap();
    assert_eq!(
        found_aws.identifier().map(ToString::to_string),
        Some("aws-bucket-id".to_string())
    );

    let found_awscc = state.find_resource("awscc", "s3.Bucket", "main").unwrap();
    assert_eq!(
        found_awscc.identifier().map(ToString::to_string),
        Some("awscc-bucket-id".to_string())
    );

    // Loaded identifiers remain provider-scoped.
    let aws_res: Resource = Resource::with_provider("aws", "s3.Bucket", "main", None);
    assert!(matches!(
        state.build_state_for_resource(&aws_res.id),
        Current::Present(ref present)
            if present.identifier().as_str() == "aws-bucket-id"
    ));

    let awscc_res: Resource = Resource::with_provider("awscc", "s3.Bucket", "main", None);
    assert!(matches!(
        state.build_state_for_resource(&awscc_res.id),
        Current::Present(ref present)
            if present.identifier().as_str() == "awscc-bucket-id"
    ));

    // Upsert should only update the matching provider's entry
    let updated_aws = ResourceState::try_applied("s3.Bucket", "main", "aws", "aws-bucket-id-v2")
        .expect("fixture identifier is non-empty");
    state
        .upsert_resource(updated_aws)
        .expect("test state setup must be valid");
    assert_eq!(state.resources.len(), 2);
    assert_eq!(
        state
            .find_resource("aws", "s3.Bucket", "main")
            .unwrap()
            .identifier()
            .map(ToString::to_string),
        Some("aws-bucket-id-v2".to_string())
    );
    assert_eq!(
        state
            .find_resource("awscc", "s3.Bucket", "main")
            .unwrap()
            .identifier()
            .map(ToString::to_string),
        Some("awscc-bucket-id".to_string())
    );

    // remove_resource should only remove the matching provider's entry
    let removed = state.remove_resource("aws", "s3.Bucket", "main");
    assert!(removed.is_some());
    assert_eq!(removed.unwrap().provider, "aws");
    assert_eq!(state.resources.len(), 1);

    // The awscc entry should still exist
    assert!(state.find_resource("awscc", "s3.Bucket", "main").is_some());
    assert!(state.find_resource("aws", "s3.Bucket", "main").is_none());
}

#[test]
fn state_block_address_lookup_ignores_provider_instance() {
    use carina_core::parser::StateBlockAddress;

    let mut state = StateFile::new();
    let mut resource = ResourceState::new("test.Resource", "target", "mock");
    resource = resource.with_provider_instance_for_test(Some("secondary".to_string()));
    state
        .upsert_resource(resource)
        .expect("test state setup must be valid");

    let address = StateBlockAddress::new("mock", "test.Resource", "target");
    assert!(
        state
            .find_resource_by_state_block_address(&address)
            .is_some()
    );

    let wrong_provider = StateBlockAddress::new("other", "test.Resource", "target");
    assert!(
        state
            .find_resource_by_state_block_address(&wrong_provider)
            .is_none()
    );
}

#[test]
fn directive_only_update_requires_the_exact_provider_route() {
    let mut state = StateFile::new();
    let mut resource = ResourceState::new("test.Resource", "target", "mock");
    resource = resource.with_provider_instance_for_test(Some("secondary".to_string()));
    state
        .upsert_resource(resource)
        .expect("test state setup must be valid");

    let default_id =
        ResolvedResourceId::with_provider_identity("mock", "test.Resource", "target", None);
    let mut desired = PersistedDirectives::default();
    desired.force_delete = true;
    assert!(
        !state.update_resource_directives(&default_id, desired.clone()),
        "a display-equal address on another route must not be rewritten"
    );

    let secondary_id = ResolvedResourceId::with_provider_identity(
        "mock",
        "test.Resource",
        "target",
        Some("secondary".to_string()),
    );
    desired.provider_instance = Some("secondary".to_string());
    assert!(state.update_resource_directives(&secondary_id, desired));
    assert!(
        state
            .find_resource_for_id(&secondary_id)
            .expect("secondary row")
            .directives
            .force_delete
    );
}

#[test]
fn test_build_directives_provider_scoped() {
    use carina_core::resource::ResourceId;

    let mut state = StateFile::new();
    let mut aws_rs = ResourceState::new("s3.Bucket", "main", "aws");
    aws_rs.directives.force_delete = true;
    let awscc_rs = ResourceState::new("s3.Bucket", "main", "awscc");

    state
        .upsert_resource(aws_rs)
        .expect("test state setup must be valid");
    state
        .upsert_resource(awscc_rs)
        .expect("test state setup must be valid");

    let directives_map = state.build_directives();
    let aws_id = ResourceId::with_provider_identity("aws", "s3.Bucket", "main", None);
    let awscc_id = ResourceId::with_provider_identity("awscc", "s3.Bucket", "main", None);

    assert!(directives_map.get(&aws_id).unwrap().force_delete);
    assert!(!directives_map.get(&awscc_id).unwrap().force_delete);
}

#[test]
fn test_build_saved_attrs_provider_scoped() {
    use carina_core::resource::{ConcreteValue, ResourceId, Value};

    let mut state = StateFile::new();
    let aws_rs = ResourceState::new("s3.Bucket", "main", "aws")
        .with_attribute("region".to_string(), serde_json::json!("us-east-1"));
    let awscc_rs = ResourceState::new("s3.Bucket", "main", "awscc")
        .with_attribute("region".to_string(), serde_json::json!("ap-northeast-1"));

    state
        .upsert_resource(aws_rs)
        .expect("test state setup must be valid");
    state
        .upsert_resource(awscc_rs)
        .expect("test state setup must be valid");

    let saved = state.build_saved_attrs();
    let aws_id = ResourceId::with_provider_identity("aws", "s3.Bucket", "main", None);
    let awscc_id = ResourceId::with_provider_identity("awscc", "s3.Bucket", "main", None);

    carina_core::assert_differ_eq!(
        saved.get(&aws_id).unwrap().get("region"),
        Some(&Value::Concrete(ConcreteValue::String("us-east-1".into())))
    );
    carina_core::assert_differ_eq!(
        saved.get(&awscc_id).unwrap().get("region"),
        Some(&Value::Concrete(ConcreteValue::String(
            "ap-northeast-1".into()
        )))
    );
}

#[test]
fn test_build_state_for_resource_existing() {
    use carina_core::resource::{ConcreteValue, Resource, Value};

    let mut state = StateFile::new();
    state
        .upsert_resource(
            ResourceState::try_applied("s3.Bucket", "my-bucket", "awscc", "my-bucket-id")
                .expect("fixture identifier is non-empty")
                .with_attribute("region".to_string(), serde_json::json!("ap-northeast-1")),
        )
        .expect("test state setup must be valid");

    let resource: Resource = Resource::with_provider("awscc", "s3.Bucket", "my-bucket", None);
    let result = match state.build_state_for_resource(&resource.id) {
        Current::Present(present) => present.state().clone(),
        Current::Absent(state) => panic!("expected present state, got {state:?}"),
        Current::CreateInFlight(_pending) => panic!("fixture cannot be in flight"),
        Current::CreateOutcomeUnknown(_unknown) => {
            panic!("fixture cannot have an unknown create outcome")
        }
        Current::MissingIdentifier(state) => {
            panic!("expected valid provider identifier, got {state:?}")
        }
    };

    assert!(result.exists);
    assert_eq!(result.identifier, Some("my-bucket-id".to_string()));
    carina_core::assert_differ_eq!(
        result.attributes.get("region"),
        Some(&Value::Concrete(ConcreteValue::String(
            "ap-northeast-1".into()
        )))
    );
}

#[test]
fn persisted_secret_hash_enters_plan_state_as_a_typed_placeholder() {
    use carina_core::resource::{DeferredValue, Resource, Value};

    let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let mut state = StateFile::new();
    state
        .upsert_resource(
            ResourceState::try_applied("test.resource", "old", "mock", "mock-id")
                .expect("fixture identifier is non-empty")
                .with_attribute("comment".to_string(), structural_legacy_secret(hash)),
        )
        .expect("test state setup must be valid");

    let resource: Resource = Resource::with_provider("mock", "test.resource", "old", None);
    let loaded = match state.build_state_for_resource(&resource.id) {
        Current::Present(present) => present.state().clone(),
        Current::Absent(state) => panic!("expected present state, got {state:?}"),
        Current::CreateInFlight(_pending) => panic!("fixture cannot be in flight"),
        Current::CreateOutcomeUnknown(_unknown) => {
            panic!("fixture cannot have an unknown create outcome")
        }
        Current::MissingIdentifier(state) => {
            panic!("expected valid provider identifier, got {state:?}")
        }
    };
    let saved_attrs = state.build_saved_attrs();

    for loaded in [
        loaded.attributes.get("comment"),
        saved_attrs
            .get(&resource.id)
            .and_then(|attributes| attributes.get("comment")),
    ] {
        match loaded {
            Some(Value::Deferred(DeferredValue::Placeholder(SnapshotLeaf::RedactedSecret {
                hash: loaded,
            }))) => {
                assert!(
                    loaded.encoded_digest().starts_with("argon2-legacy:"),
                    "state load must retain the typed explicit legacy digest",
                );
            }
            other => panic!("persisted secret hash lost its type at the state boundary: {other:?}"),
        }
    }
}

#[test]
fn persisted_attribute_maps_are_the_typed_value_decode_boundary() {
    use carina_core::resource::{DeferredValue, Value};

    let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let tag = structural_legacy_secret(hash);
    let row =
        ResourceState::new("test.resource", "main", "mock").with_attribute("token", tag.clone());
    let deposed = DeposedInstance {
        key: DeposedKey::new_unique(),
        identifier: "old-id".to_string(),
        provider_instance: None,
        attributes: persisted_attributes_from_state_json(&HashMap::from([(
            "token".to_string(),
            tag,
        )])),
        dependency_bindings: Default::default(),
    };

    for decoded in [
        row.persisted_attributes()
            .expect("fixture has persisted attributes")
            .to_values(),
        deposed.persisted_attributes().to_values(),
    ] {
        assert!(matches!(
            decoded.get("token"),
            Some(Value::Deferred(DeferredValue::Placeholder(SnapshotLeaf::RedactedSecret { hash: loaded })))
                if loaded.encoded_digest().starts_with("argon2-legacy:")
        ));
    }
}

#[test]
fn state_file_persisted_attribute_type_preserves_serialized_bytes() {
    let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let tag = structural_legacy_secret(hash);
    let mut row = ResourceState::try_applied("test.resource", "main", "mock", "current-id")
        .expect("fixture identifier is non-empty")
        .with_attribute("token", tag.clone());
    row.deposed.push(DeposedInstance {
        key: DeposedKey::new_unique(),
        identifier: "old-id".to_string(),
        provider_instance: None,
        attributes: persisted_attributes_from_state_json(&HashMap::from([(
            "token".to_string(),
            tag,
        )])),
        dependency_bindings: Default::default(),
    });

    let mut state = StateFile::new();
    state.lineage = "typed-persisted-attributes".to_string();
    state
        .upsert_resource(row)
        .expect("test state setup must be valid");
    let before = serde_json::to_vec(&state).expect("serialize initial state");
    let reloaded =
        StateFile::from_json_str(std::str::from_utf8(&before).expect("serialized state is UTF-8"))
            .expect("reload serialized state");

    let current: &PersistedAttributes = reloaded.resources()[0]
        .persisted_attributes()
        .expect("reloaded fixture has persisted attributes");
    let deposed: &PersistedAttributes = &reloaded.resources()[0].deposed[0].attributes;
    assert!(matches!(
        current.get("token"),
        Some(Value::Deferred(DeferredValue::Placeholder(
            SnapshotLeaf::RedactedSecret { .. }
        )))
    ));
    assert!(matches!(
        deposed.get("token"),
        Some(Value::Deferred(DeferredValue::Placeholder(
            SnapshotLeaf::RedactedSecret { .. }
        )))
    ));
    assert_eq!(
        serde_json::to_vec(&reloaded).expect("serialize reloaded state"),
        before,
        "changing the in-memory attribute type must not change state-file bytes",
    );
}

#[test]
fn test_build_state_for_resource_not_found() {
    let state = StateFile::new();
    let resource: carina_core::resource::Resource =
        carina_core::resource::Resource::with_provider("awscc", "s3.Bucket", "missing", None);
    let result = match state.build_state_for_resource(&resource.id) {
        Current::Absent(state) => state.into_state(),
        Current::Present(present) => {
            panic!("expected absent state, got {:?}", present.state())
        }
        Current::CreateInFlight(_pending) => panic!("fixture cannot be in flight"),
        Current::CreateOutcomeUnknown(_unknown) => {
            panic!("fixture cannot have an unknown create outcome")
        }
        Current::MissingIdentifier(state) => {
            panic!("expected absent state, got {state:?}")
        }
    };

    assert!(!result.exists);
    assert!(result.identifier.is_none());
    assert!(result.attributes.is_empty());
}

#[test]
fn current_loader_classifies_none_present_and_missing_without_flattening() {
    use carina_core::resource::Current;

    let absent_id = ResourceId::with_provider_identity("mock", "test.resource", "absent", None);
    let present_id = ResourceId::with_provider_identity("mock", "test.resource", "present", None);
    let missing_id = ResourceId::with_provider_identity("mock", "test.resource", "missing", None);
    let mut state = StateFile::new();
    state
        .upsert_resource(
            ResourceState::try_applied("test.resource", "present", "mock", "provider-present")
                .expect("fixture identifier is non-empty"),
        )
        .expect("present fixture row is valid");
    let mut missing_row = ResourceState::new("test.resource", "missing", "mock");
    missing_row.set_persisted_attribute("name", serde_json::json!("legacy-without-id"));
    state
        .upsert_resource(missing_row)
        .expect("identifier-less fixture row is valid current state");

    let absent = state.build_state_for_resource(&absent_id);
    let present = state.build_state_for_resource(&present_id);
    let missing = state.build_state_for_resource(&missing_id);

    assert!(matches!(absent, Current::Absent(ref state) if !state.state().exists));
    assert!(matches!(
        present,
        Current::Present(ref state) if state.identifier().as_ref() == "provider-present"
    ));
    assert!(matches!(missing, Current::MissingIdentifier(ref state) if state.state().exists));
}

#[test]
fn current_none_is_absent_even_when_address_metadata_is_retained() {
    use carina_core::resource::Current;

    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "exact-shell",
        "carina_version": "test",
        "resources": [
            {
                "resource_type": "test.Resource",
                "identity": "shell",
                "provider": "mock",
                "current": { "kind": "none" },
                "deposed": [{
                    "key": "00000000-0000-4000-8000-000000000001",
                    "identifier": "old",
                    "attributes": {},
                    "dependency_bindings": []
                }]
            },
            {
                "resource_type": "test.Resource",
                "identity": "malformed",
                "provider": "mock",
                "current": { "kind": "none" },
                "binding": "still_current",
                "deposed": [{
                    "key": "00000000-0000-4000-8000-000000000002",
                    "identifier": "old",
                    "attributes": {},
                    "dependency_bindings": []
                }]
            }
        ],
        "exports": {}
    });
    let state = load_state(&json.to_string()).expect("current state must load");
    let shell = ResourceId::with_provider_identity("mock", "test.Resource", "shell", None);
    let malformed = ResourceId::with_provider_identity("mock", "test.Resource", "malformed", None);

    assert!(matches!(
        state.build_state_for_resource(&shell),
        Current::Absent(ref absent) if !absent.state().exists
    ));
    assert!(matches!(
        state.build_state_for_resource(&malformed),
        Current::Absent(ref absent) if !absent.state().exists
    ));
}

#[test]
fn in_flight_state_keeps_the_persisted_provider_route() {
    use carina_core::resource::Current;

    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "persisted-route",
        "carina_version": "test",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "pending",
            "provider": "mock",
            "current": {
                "kind": "create_in_flight",
                "envelope": {
                    "token": "opaque-token",
                    "identifier": null,
                    "write_only": {},
                    "secrets": {}
                },
                "started_at": "2026-10-23T08:00:00Z"
            },
            "directives": { "provider_instance": "issuing" }
        }],
        "exports": {}
    });
    let state = load_state(&json.to_string()).expect("current state must load");
    let desired =
        ResourceId::with_provider_identity("mock", "test.Resource", "pending", Some("new".into()));

    let Current::CreateInFlight(pending) = state.build_state_for_resource(&desired) else {
        panic!("persisted in-flight row must remain visible across a route mismatch");
    };
    assert_eq!(pending.id().provider_instance.as_deref(), Some("issuing"));
}

#[test]
fn current_row_rejects_a_route_embedded_inside_an_in_flight_record() {
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "mismatched-persisted-route",
        "carina_version": "test",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "pending",
            "provider": "mock",
            "current": {
                "kind": "create_in_flight",
                "id": {
                    "provider": "mock",
                    "resource_type": "test.Resource",
                    "identity": "another-resource"
                },
                "envelope": {
                    "token": "opaque-token",
                    "identifier": null,
                    "write_only": {},
                    "secrets": {}
                },
                "started_at": "2026-10-23T08:00:00Z"
            }
        }],
        "exports": {}
    });

    assert!(
        load_state(&json.to_string()).is_err(),
        "the ID-less envelope must derive its route only from the containing state row"
    );
}

#[test]
fn current_row_rejects_token_plus_attributes_and_identifier_plus_token() {
    let base = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "exclusive-current",
        "carina_version": "test",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "pending",
            "provider": "mock",
            "current": {
                "kind": "create_in_flight",
                "envelope": {
                    "token": "opaque-token",
                    "identifier": null,
                    "write_only": {},
                    "secrets": {}
                },
                "started_at": "2026-10-23T08:00:00Z"
            }
        }],
        "exports": {}
    });

    let mut token_plus_attributes = base.clone();
    token_plus_attributes["resources"][0]["current"]["attributes"] =
        serde_json::json!({"name": "must-not-coexist"});
    assert!(
        load_state(&token_plus_attributes.to_string()).is_err(),
        "an in-flight current slot cannot also carry resource attributes"
    );

    let mut identifier_plus_token = base;
    identifier_plus_token["resources"][0]["current"]["identifier"] =
        serde_json::json!("applied-id");
    assert!(
        load_state(&identifier_plus_token.to_string()).is_err(),
        "an in-flight current slot cannot also carry an applied identifier"
    );
}

#[test]
fn in_flight_load_preserves_route_started_at_and_deposed_generations() {
    use carina_core::resource::Current;

    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "complete-in-flight-load",
        "carina_version": "test",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "pending",
            "provider": "mock",
            "current": {
                "kind": "create_in_flight",
                "envelope": {
                    "token": "opaque-token",
                    "identifier": "issued-id",
                    "write_only": {"password": "sent"},
                    "secrets": {}
                },
                "started_at": "2026-10-23T08:00:00Z"
            },
            "directives": {"provider_instance": "issuing"},
            "deposed": [{
                "key": "00000000-0000-4000-8000-000000000001",
                "identifier": "old-id",
                "provider_instance": "old-route",
                "attributes": {"name": "old"},
                "dependency_bindings": []
            }]
        }],
        "exports": {}
    });
    let state = load_state(&json.to_string()).expect("current in-flight state must load");
    let desired = ResourceId::with_provider_identity(
        "mock",
        "test.Resource",
        "pending",
        Some("issuing".into()),
    );
    let Current::CreateInFlight(pending) = state.build_state_for_resource(&desired) else {
        panic!("expected in-flight current");
    };

    assert_eq!(pending.id(), &desired);
    assert_eq!(pending.started_at().as_str(), "2026-10-23T08:00:00Z");
    assert_eq!(
        pending.identifier().map(|value| value.as_str()),
        Some("issued-id")
    );
    let row = state
        .find_resource_for_id(&desired)
        .expect("persisted row remains addressable");
    assert_eq!(row.deposed.len(), 1);
    assert_eq!(row.deposed[0].identifier, "old-id");
    assert_eq!(
        row.deposed[0].provider_instance.as_deref(),
        Some("old-route")
    );
}

#[test]
fn test_build_state_for_resource_without_identifier() {
    let mut state = StateFile::new();
    // Resource in state but without identifier (not yet created)
    state
        .upsert_resource(
            ResourceState::new("s3.Bucket", "pending", "awscc")
                .with_attribute("region".to_string(), serde_json::json!("us-east-1")),
        )
        .expect("test state setup must be valid");

    let resource: carina_core::resource::Resource =
        carina_core::resource::Resource::with_provider("awscc", "s3.Bucket", "pending", None);
    let result = state.build_state_for_resource(&resource.id);

    assert!(matches!(
        result,
        Current::MissingIdentifier(ref state)
            if state.state().exists && state.state().identifier.is_none()
    ));
}

#[test]
fn build_state_for_resource_does_not_hide_current_content_behind_deposed_generations() {
    let id = ResourceId::with_provider_identity("mock", "test.resource", "current", None);
    let mut row = ResourceState::new("test.resource", "current", "mock")
        .with_attribute("name", serde_json::json!("current"));
    row.binding = Some(absolute_binding("current"));
    row.deposed.push(DeposedInstance::from_persisted_json(
        DeposedKey::new_unique(),
        "old-id".to_string(),
        None,
        HashMap::new(),
        Default::default(),
    ));
    let mut state = StateFile::new();
    state
        .upsert_resource(row)
        .expect("test state setup must be valid");

    assert!(matches!(
        state.build_state_for_resource(&id),
        Current::MissingIdentifier(_state)
    ));
}

#[test]
fn removing_last_deposed_generation_retains_malformed_current_instance() {
    let identity = ResourceIdentity::from("current");
    let id = ResourceId::with_provider_identity("mock", "test.resource", identity.clone(), None);
    let key = DeposedKey::new_unique();
    let mut row = ResourceState::new("test.resource", identity, "mock")
        .with_attribute("name", serde_json::json!("current"));
    row.binding = Some(absolute_binding("current"));
    row.deposed.push(DeposedInstance::from_persisted_json(
        key.clone(),
        "old-id".to_string(),
        None,
        HashMap::new(),
        Default::default(),
    ));
    let mut state = StateFile::new();
    state
        .upsert_resource(row)
        .expect("test state setup must be valid");

    let removed = state.remove_deposed_generation("mock", "test.resource", "current", &key);

    assert!(removed.is_some());
    let retained = state
        .find_resource("mock", "test.resource", "current")
        .expect("malformed current instance must remain visible");
    assert!(retained.deposed.is_empty());
    assert!(matches!(
        state.build_state_for_resource(&id),
        Current::MissingIdentifier(_state)
    ));
}

#[test]
fn removing_last_deposed_generation_prunes_explicit_false_shell() {
    let key = DeposedKey::new_unique();
    let mut row = ResourceState::new("test.resource", "shell", "mock");
    row.directives.set_prevent_destroy(false);
    row.deposed.push(DeposedInstance::from_persisted_json(
        key.clone(),
        "old-id".to_string(),
        None,
        HashMap::new(),
        Default::default(),
    ));
    let mut state = StateFile::new();
    state
        .upsert_resource(row)
        .expect("test state setup must be valid");

    let removed = state.remove_deposed_generation("mock", "test.resource", "shell", &key);

    assert!(removed.is_some());
    assert!(
        state
            .find_resource("mock", "test.resource", "shell")
            .is_none(),
        "an explicit-false row with no current or deposed instance is still an empty shell"
    );
}

#[test]
fn removing_last_deposed_generation_retains_explicit_true_shell() {
    let key = DeposedKey::new_unique();
    let mut row = ResourceState::new("test.resource", "shell", "mock");
    row.directives.set_prevent_destroy(true);
    row.deposed.push(DeposedInstance::from_persisted_json(
        key.clone(),
        "old-id".to_string(),
        None,
        HashMap::new(),
        Default::default(),
    ));
    let mut state = StateFile::new();
    state
        .upsert_resource(row)
        .expect("test state setup must be valid");

    let removed = state.remove_deposed_generation("mock", "test.resource", "shell", &key);

    assert!(removed.is_some());
    assert!(
        state
            .find_resource("mock", "test.resource", "shell")
            .is_some(),
        "an explicit-true shell must retain the old non-default semantics"
    );
}

#[test]
fn test_from_provider_state_stores_binding_and_dependencies() {
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};

    let mut resource: Resource = Resource::with_provider("awscc", "ec2.Subnet", "my-subnet", None);
    resource.binding = Some(absolute_binding("my_subnet"));
    resource.set_attr(
        "vpc_id".to_string(),
        carina_core::resource::AuthoredValue::resource_ref("my_vpc", "vpc_id", vec![])
            .resolve_root_for_test()
            .into_expanded()
            .expect("resource reference contains no parser placeholder"),
    );

    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("subnet-123".to_string()),
        attributes: [(
            "vpc_id".to_string(),
            Value::Concrete(ConcreteValue::String("vpc-abc".into())),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &carina_core::test_utils::resolved_resource_from_parts(
            resource.clone().into_resolved_dependency_phase_for_test(),
            fixture_dependencies(["my_vpc"]),
            Default::default(),
        )
        .with_saved_destroy_dependencies(
            fixture_persisted_dependencies(["my_vpc"]).to_persisted(),
            Default::default(),
        ),
        &provider_state,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();
    assert_eq!(rs.binding, Some(absolute_binding("my_subnet")));
    assert_eq!(rs.dependency_bindings, absolute_bindings(["my_vpc"]));
}

#[test]
fn state_json_cannot_persist_ignore_changes_paths() {
    let runtime: Directives = serde_json::from_value(serde_json::json!({
        "prevent_destroy": {"kind": "explicit", "value": true},
        "ignore_changes": [{
            "segments": [{ "kind": "attribute", "value": "comment" }]
        }]
    }))
    .expect("runtime directives decode");
    assert_eq!(runtime.ignore_changes.len(), 1);

    let mut row = ResourceState::new("test.Widget", "example", "mock");
    row.update_directives(PersistedDirectives::from_resolved(
        &runtime,
        Default::default(),
    ));
    let encoded = serde_json::to_string(&row).expect("state row serializes");

    assert!(row.directives.explicitly_prevents_destroy());
    assert!(!encoded.contains("ignore_changes"), "{encoded}");
    assert!(!encoded.contains("comment"), "{encoded}");
}

#[test]
fn test_build_orphans_pairs_provider_state_with_typed_host_metadata() {
    use carina_core::resource::ResourceId;

    let mut state = StateFile::new();
    let mut rs = ResourceState::try_applied("ec2.Subnet", "orphan-subnet", "awscc", "subnet-123")
        .expect("fixture identifier is non-empty");
    rs.binding = Some(absolute_binding("my_subnet"));
    rs.dependency_bindings = absolute_bindings(["my_vpc"]);
    rs.directives.set_prevent_destroy(true);
    rs.directives.depends_on = fixture_persisted_dependencies(["security_group"]).to_persisted();
    state
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let desired_ids = std::collections::HashSet::new();
    let orphans = state.build_orphans(&desired_ids);

    let id = ResourceId::with_provider_identity("awscc", "ec2.Subnet", "orphan-subnet", None);
    let mut loaded = orphans.into_iter();
    let (loaded_id, loaded_orphan) = loaded.next().expect("orphan remains visible");
    assert_eq!(loaded_id, id);
    assert!(loaded.next().is_none());
    let orphan = loaded_orphan;
    let Current::Present(present) = orphan.current() else {
        panic!("expected valid orphan identifier: {orphan:?}");
    };
    assert_eq!(present.identifier().as_str(), "subnet-123");
    let orphan_state = match orphan.current() {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::CreateInFlight(_pending) => panic!("fixture cannot be in flight"),
        Current::CreateOutcomeUnknown(_unknown) => {
            panic!("fixture cannot have an unknown create outcome")
        }
        Current::MissingIdentifier(state) => state.state(),
    };
    assert!(orphan_state.exists);
    assert!(
        orphan_state
            .attributes
            .keys()
            .all(|key| !key.starts_with('_')),
        "provider-facing orphan state must not contain host metadata"
    );
    assert_eq!(orphan.binding(), Some("my_subnet"));
    assert!(orphan.directives().explicitly_prevents_destroy());
    assert_eq!(
        orphan.directives().depends_on,
        fixture_persisted_dependencies(["security_group"]).to_persisted()
    );
    assert_eq!(
        *orphan_state.dependency_bindings,
        absolute_bindings(["my_vpc"])
    );

    let fresh = carina_core::resource::State::existing(
        id.clone(),
        HashMap::from([(
            "cidr_block".to_string(),
            carina_core::resource::Value::Concrete(carina_core::resource::ConcreteValue::String(
                "10.0.1.0/24".into(),
            )),
        )]),
    )
    .with_identifier("subnet-123");
    let refreshed = orphan.with_refreshed_state(fresh);
    let refreshed_state = match refreshed.current() {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::CreateInFlight(_pending) => panic!("fixture cannot be in flight"),
        Current::CreateOutcomeUnknown(_unknown) => {
            panic!("fixture cannot have an unknown create outcome")
        }
        Current::MissingIdentifier(state) => state.state(),
    };
    assert_eq!(refreshed.binding(), Some("my_subnet"));
    assert_eq!(refreshed_state.id, id);
    assert!(refreshed.directives().explicitly_prevents_destroy());
    assert_eq!(
        refreshed.directives().depends_on,
        fixture_persisted_dependencies(["security_group"]).to_persisted()
    );
    assert_eq!(
        *refreshed_state.dependency_bindings,
        absolute_bindings(["my_vpc"])
    );
    assert!(refreshed_state.attributes.contains_key("cidr_block"));
}

#[test]
fn refreshing_loaded_orphan_to_absent_cannot_retain_an_identifier() {
    let id = ResourceId::with_provider_identity("mock", "test.Resource", "orphan", None);
    let mut state = StateFile::new();
    state
        .upsert_resource(
            ResourceState::try_applied("test.Resource", "orphan", "mock", "resource-123")
                .expect("fixture identifier is non-empty"),
        )
        .expect("test state setup must be valid");
    let (_id, loaded) = state
        .build_orphans(&HashSet::new())
        .into_iter()
        .next()
        .expect("orphan remains visible");

    let refreshed = loaded.with_refreshed_state(SnapshotState::not_found(id));
    match refreshed.current() {
        Current::Absent(state) => assert!(state.state().identifier.is_none()),
        Current::Present(present) => panic!(
            "an absent refreshed orphan retained identifier {:?}",
            present.identifier()
        ),
        Current::CreateInFlight(_pending) => panic!("fixture cannot be in flight"),
        Current::CreateOutcomeUnknown(_unknown) => {
            panic!("fixture cannot have an unknown create outcome")
        }
        Current::MissingIdentifier(state) => {
            panic!("an absent refreshed orphan remained existing: {state:?}")
        }
    }
}

#[test]
fn build_orphans_retains_row_without_identifier_as_typed_invalid_orphan() {
    let id = ResourceId::with_provider_identity("mock", "test.resource", "legacy", None);
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "missing-provider-identifier",
        "carina_version": "0.4.0",
        "resources": [{
            "resource_type": "test.resource",
            "identity": "legacy",
            "provider": "mock",
            "current": {
                "kind": "missing_identifier",
                "attributes": { "name": "legacy" },
                "nested_write_only": {}
            }
        }],
        "exports": {}
    });
    let state = load_state(&json.to_string()).expect("load state JSON");

    let loaded = state.build_orphans(&HashSet::new());

    let mut entries = loaded.iter();
    let (loaded_id, loaded_orphan) = entries.next().expect("invalid orphan remains visible");
    assert_eq!(loaded_id, &id);
    assert!(entries.next().is_none());
    let orphan = loaded_orphan;
    let state = match orphan.current() {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::CreateInFlight(_pending) => panic!("fixture cannot be in flight"),
        Current::CreateOutcomeUnknown(_unknown) => {
            panic!("fixture cannot have an unknown create outcome")
        }
        Current::MissingIdentifier(state) => state.state(),
    };
    assert!(state.exists);
    assert!(state.identifier.is_none());
}

#[test]
fn orphan_provider_refresh_demotes_aligned_list_explicit_tree() {
    let id = ResourceId::with_provider_identity("mock", "test.Resource", "orphan", None);
    let mut row = ResourceState::try_applied("test.Resource", "orphan", "mock", "resource-123")
        .expect("fixture identifier is non-empty");
    row.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::ListElements {
            elements: vec![ExplicitFields::Struct {
                children: HashMap::from([("name".to_string(), ExplicitFields::Leaf)]),
            }],
        },
        row.stored_explicit.pending_for_assertion(),
    ));
    let fresh: carina_core::resource::State = State::existing(
        id,
        HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("fresh".into())),
        )]),
    )
    .with_identifier("resource-123");

    let refreshed = row
        .refreshable()
        .unwrap()
        .refreshed_from_provider_state(&fresh, None)
        .unwrap();

    assert_eq!(
        refreshed.stored_explicit.authored_for_assertion(),
        ExplicitFields::List {
            element: Box::new(ExplicitFields::Struct {
                children: HashMap::from([("name".to_string(), ExplicitFields::Leaf)]),
            }),
        }
    );
}

#[test]
fn orphan_provider_refresh_never_promotes_provider_keys_into_authoring_metadata() {
    let id = ResourceId::with_provider_identity("mock", "test.Resource", "orphan", None);
    let fresh: carina_core::resource::State = State::existing(
        id,
        HashMap::from([(
            "tags".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
        )]),
    )
    .with_identifier("resource-123");

    let mut unrecorded =
        ResourceState::try_applied("test.Resource", "orphan", "mock", "resource-123")
            .expect("fixture identifier is non-empty");
    unrecorded.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Unrecorded,
        unrecorded.stored_explicit.pending_for_assertion(),
    ));
    let refreshed_unrecorded = unrecorded
        .refreshable()
        .unwrap()
        .refreshed_from_provider_state(&fresh, None)
        .unwrap();
    assert_eq!(
        refreshed_unrecorded
            .stored_explicit
            .authored_for_assertion(),
        ExplicitFields::Unrecorded
    );

    let mut recorded_empty =
        ResourceState::try_applied("test.Resource", "orphan", "mock", "resource-123")
            .expect("fixture identifier is non-empty");
    recorded_empty.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::new(),
        },
        recorded_empty.stored_explicit.pending_for_assertion(),
    ));
    let refreshed_recorded_empty = recorded_empty
        .refreshable()
        .unwrap()
        .refreshed_from_provider_state(&fresh, None)
        .unwrap();
    assert_eq!(
        refreshed_recorded_empty
            .stored_explicit
            .authored_for_assertion(),
        ExplicitFields::Struct {
            children: HashMap::new()
        }
    );
}

#[test]
fn current_structural_row_salted_legacy_secret_verifies() {
    use argon2::Argon2;

    let plaintext = "pre-v12-row-secret";
    let material = serde_json::to_vec(&serde_json::json!(plaintext)).expect("secret material");
    let salt = b"carina:mock.test.Resource:main:raw_legacy";
    let mut output = [0_u8; 32];
    Argon2::default()
        .hash_password_into(&material, salt, &mut output)
        .expect("hash legacy fixture");
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "current-row-salt-verification",
        "carina_version": "0.8.0",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "main",
            "provider": "mock",
            "current": {"kind": "applied", "identifier": "current-id", "nested_write_only": {},
            "attributes": {
                "raw_legacy": {"$secret": format!("argon2-legacy:{}:{}", hex::encode(salt), hex::encode(output))},
            }},
        }],
        "exports": {},
    });
    let state = load_state(&json.to_string()).expect("current structural legacy digest loads");
    let hash = state.resources()[0]
        .persisted_attributes()
        .expect("row has persisted attributes")
        .redacted_secret_hash("raw_legacy")
        .expect("raw legacy value remains typed");

    assert!(hash.verify(&material));
    assert!(
        serde_json::to_value(&state).expect("serialize current state")["resources"][0]["current"]
            ["attributes"]["raw_legacy"]
            .get("$secret")
            .is_some()
    );
}

#[test]
fn current_state_rejects_unknown_reserved_payloads_in_attributes_and_exports() {
    let base = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "reserved-payload-validation",
        "carina_version": "0.8.0",
        "resources": [],
        "exports": {},
    });
    let invalid = serde_json::json!({"$future": {}});

    let mut attribute_state = base.clone();
    attribute_state["resources"] = serde_json::json!([{
        "resource_type": "test.Resource",
        "identity": "main",
        "provider": "mock",
        "current": {
            "kind": "applied",
            "identifier": "current-id",
            "attributes": {"bad": invalid.clone()},
            "nested_write_only": {}
        },
    }]);

    let mut export_state = base;
    export_state["exports"] = serde_json::json!({"bad": invalid});

    for (state, expected) in [
        (attribute_state, "not valid persisted JSON"),
        (export_state, "host-reserved"),
    ] {
        let error =
            load_state(&state.to_string()).expect_err("unknown host payload must fail closed");
        assert!(
            error.to_string().contains(expected),
            "unexpected error: {error}"
        );
    }
}

#[test]
fn current_state_attribute_errors_include_the_attribute_and_reserved_payload_reason() {
    let mut state = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "attribute-error-detail",
        "carina_version": "test",
        "resources": [{
            "resource_type": "test.Resource",
            "identity": "main",
            "provider": "mock",
            "current": {
                "kind": "applied",
                "identifier": "current-id",
                "attributes": {"event_pattern": {"$foo": 1}},
                "nested_write_only": {}
            },
        }],
        "exports": {},
    });

    let message = invalid_state_json_message(load_state(&state.to_string()));
    assert!(
        message.contains("persisted attribute \"event_pattern\""),
        "{message}"
    );
    assert!(message.contains("host-reserved"), "{message}");
    assert!(message.contains("$foo"), "{message}");

    state["resources"][0]["current"]["attributes"] = serde_json::json!({});
    state["resources"][0]["deposed"] = serde_json::json!([{
        "key": "old-generation",
        "identifier": "old-id",
        "attributes": {
            "mode": {"$enum": {"identity": {"provider": "test"}, "api_value": "x"}}
        },
        "dependency_bindings": [],
    }]);
    let message = invalid_state_json_message(load_state(&state.to_string()));
    assert!(
        message.contains("persisted attribute \"mode\""),
        "{message}"
    );
    assert!(
        message.contains("malformed $enum persisted enum payload"),
        "{message}"
    );
}

#[test]
fn current_state_export_errors_include_the_export_name_and_payload_reason() {
    let state = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "export-error-detail",
        "carina_version": "test",
        "resources": [],
        "exports": {
            "broken_mode": {
                "$enum": {"identity": {"provider": "test"}, "api_value": "x"}
            }
        },
    });

    let message = invalid_state_message(load_state(&state.to_string()));
    assert!(
        message.contains("persisted export \"broken_mode\""),
        "{message}"
    );
    assert!(
        message.contains("malformed $enum persisted enum payload"),
        "{message}"
    );
}

#[test]
fn current_deposed_entries_round_trip() {
    use super::load_state;

    let json = r#"{
    "version": 23,
    "serial": 7,
    "lineage": "test-lineage",
    "carina_version": "0.4.0",
    "resources": [
        {
            "resource_type": "ec2.Vpc",
            "identity": "vpc",
            "provider": "awscc",
            "deposed": [
                {
                    "key": "deposed-1",
                    "identifier": "vpc-old",
                    "provider_instance": "west",
                    "attributes": {
                        "vpc_id": "vpc-old"
                    },
                    "dependency_bindings": [
                        {
                            "provider": "awscc",
                            "resource_type": "ec2.InternetGateway",
                            "identity": "igw",
                            "kind": "NotRecorded"
                        }
                    ]
                }
            ],
            "current": {
                "kind": "applied",
                "identifier": "vpc-new",
                "attributes": {
                    "vpc_id": "vpc-new"
                },
                "nested_write_only": {}
            }
        },
        {
            "resource_type": "ec2.InternetGateway",
            "identity": "igw",
            "provider": "awscc",
            "binding": "igw",
            "current": {
                "kind": "applied",
                "identifier": "igw-1",
                "attributes": {},
                "nested_write_only": {}
            }
        }
    ],
    "exports_version": 1
}"#;

    let state = load_state(json).expect("current state with deposed entries should load");
    let serialized = serde_json::to_value(&state).expect("state should serialize");
    let reloaded = StateFile::from_json_str(&serialized.to_string())
        .expect("serialized current state should reload");
    assert_eq!(
        serde_json::to_value(reloaded).expect("reloaded state should serialize"),
        serialized
    );
    let row = state
        .find_resource("awscc", "ec2.Vpc", "vpc")
        .expect("resource should exist");
    let row_json = serde_json::to_value(row).expect("resource state should serialize");
    assert_eq!(row_json["deposed"][0]["identifier"], "vpc-old");
    assert_eq!(row_json["deposed"][0]["provider_instance"], "west");
    assert_eq!(
        row_json["deposed"][0]["dependency_bindings"][0]["identity"],
        "igw"
    );
}

#[test]
fn v22_state_round_trips_enum_and_dollar_keys_in_current_and_deposed_attributes() {
    assert_enum_and_dollar_keys_round_trip(22);
}

#[test]
fn v23_state_round_trips_enum_and_dollar_keys_in_current_and_deposed_attributes() {
    assert_enum_and_dollar_keys_round_trip(23);
}

fn assert_enum_and_dollar_keys_round_trip(input_version: u32) {
    use carina_core::resource::EnumValueResolver;
    use carina_core::schema::{CompiledAttributeType as AttributeType, TypeIdentity};

    let encoded_tree = serde_json::json!({
        "nested": [{
            "mode": {"$enum": {
                "identity": {
                    "provider": "aws",
                    "segments": ["ec2", "Eip"],
                    "kind": "Domain"
                },
                "api_value": "vpc"
            }},
            "$$enum": "user enum key",
            "$$user": "one dollar",
            "$$$user": "two dollars"
        }]
    });
    let enum_type = AttributeType::enum_(
        TypeIdentity::new(Some("aws"), ["ec2", "Eip"], "Domain"),
        Some(vec!["vpc".to_string()]),
        Vec::new(),
        None,
        None,
    );
    let enum_value = EnumValueResolver::new(&enum_type)
        .resolve_state_text("vpc")
        .expect("fixture enum value resolves");
    let expected: SnapshotValue = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
        "nested".to_string(),
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(IndexMap::from([
                (
                    "mode".to_string(),
                    Value::Concrete(ConcreteValue::CanonicalEnum(enum_value)),
                ),
                (
                    "$enum".to_string(),
                    Value::Concrete(ConcreteValue::String("user enum key".into())),
                ),
                (
                    "$user".to_string(),
                    Value::Concrete(ConcreteValue::String("one dollar".into())),
                ),
                (
                    "$$user".to_string(),
                    Value::Concrete(ConcreteValue::String("two dollars".into())),
                ),
            ])),
        )])),
    )])));
    let json = serde_json::json!({
        "version": input_version,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "enum-and-dollar-key-round-trip",
        "carina_version": "test",
        "resources": [{
            "resource_type": "ec2.Eip",
            "identity": "main",
            "provider": "aws",
            "current": {
                "kind": "applied",
                "identifier": "current-id",
                "attributes": {"tree": encoded_tree},
                "nested_write_only": {}
            },
            "deposed": [{
                "key": "old-generation",
                "identifier": "old-id",
                "attributes": {"tree": encoded_tree},
                "dependency_bindings": []
            }]
        }],
        "exports": {}
    });

    let state = load_state(&json.to_string()).expect("readable attribute trees load");
    let serialized = serde_json::to_value(&state).expect("v23 state serializes");
    assert_eq!(serialized["version"], 23);
    assert_eq!(
        serialized["resources"][0]["current"]["attributes"]["tree"],
        encoded_tree
    );
    assert_eq!(
        serialized["resources"][0]["deposed"][0]["attributes"]["tree"],
        encoded_tree
    );
    let reloaded = load_state(&serialized.to_string()).expect("serialized v23 state reloads");
    for state in [&state, &reloaded] {
        let row = &state.resources()[0];
        for attributes in [
            row.persisted_attributes()
                .expect("current attributes exist"),
            row.deposed[0].persisted_attributes(),
        ] {
            carina_core::assert_differ_eq!(attributes.get("tree"), Some(expected.clone()));
        }
    }
    assert_eq!(
        serde_json::to_value(&reloaded).expect("reloaded v23 state serializes"),
        serialized
    );
}

#[test]
fn load_state_retains_identifier_none_rows_for_typed_classification() {
    use super::load_state;

    let json = r#"{
    "version": 23,
    "serial": 7,
    "lineage": "test-lineage",
    "carina_version": "0.4.0",
    "resources": [
        {
            "resource_type": "ec2.Vpc",
            "identity": "deposed_only",
            "provider": "awscc",
            "deposed": [
                {
                    "key": "deposed-1",
                    "identifier": "vpc-old",
                    "attributes": {
                        "vpc_id": "vpc-old"
                    },
                    "dependency_bindings": []
                }
            ],
            "current": {
                "kind": "none"
            }
        },
        {
            "resource_type": "ec2.Vpc",
            "identity": "empty_artifact",
            "provider": "awscc",
            "current": {
                "kind": "missing_identifier",
                "attributes": {},
                "nested_write_only": {}
            }
        }
    ],
    "exports_version": 1
}"#;

    let state = load_state(json).expect("current deposed-only row should load");
    assert!(
        state
            .find_resource("awscc", "ec2.Vpc", "deposed_only")
            .is_some(),
        "identifier=None row must survive while deposed entries remain"
    );
    assert!(matches!(
        state
            .find_resource("awscc", "ec2.Vpc", "deposed_only")
            .unwrap()
            .current(),
        CurrentInstance::None
    ));
    let invalid_id = ResourceId::with_provider_identity("awscc", "ec2.Vpc", "empty_artifact", None);
    assert!(
        state
            .find_resource("awscc", "ec2.Vpc", "empty_artifact")
            .is_some(),
        "an identifier-less managed row must survive loading so planning can fail closed"
    );
    assert!(matches!(
        state.build_state_for_resource(&invalid_id),
        Current::MissingIdentifier(_state)
    ));
}

#[test]
fn test_build_orphans_excludes_desired() {
    use carina_core::resource::ResourceId;

    let mut state = StateFile::new();
    let mut rs = ResourceState::try_applied("ec2.Subnet", "kept-subnet", "awscc", "subnet-456")
        .expect("fixture identifier is non-empty");
    rs.dependency_bindings = absolute_bindings(["my_vpc"]);
    state
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let id = ResourceId::with_provider_identity("awscc", "ec2.Subnet", "kept-subnet", None);
    let mut desired_ids = std::collections::HashSet::new();
    desired_ids.insert(id.clone());

    let orphans = state.build_orphans(&desired_ids);
    assert!(orphans.is_empty());
}

#[test]
fn test_load_state_current_version() {
    use super::load_state;

    let state = StateFile::new();
    let json = serde_json::to_string_pretty(&state).unwrap();
    let result = load_state(&json).unwrap();
    assert_eq!(result.lineage, state.lineage);
    assert_eq!(result.lineage, state.lineage);
}

fn persisted_resource(provider: &str, resource_type: &str, identity: &str) -> serde_json::Value {
    serde_json::json!({
        "resource_type": resource_type,
        "identity": identity,
        "provider": provider,
        "current": {
            "kind": "applied",
            "identifier": format!("{provider}-{resource_type}-{identity}"),
            "attributes": {},
            "nested_write_only": {}
        }
    })
}

fn state_json_with_resources(resources: Vec<serde_json::Value>) -> String {
    serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "duplicate-identity-test",
        "carina_version": "test",
        "resources": resources
    })
    .to_string()
}

#[test]
fn canonical_binding_error_preserves_the_typed_serde_source() {
    let terminal = serde_json::from_value::<AbsoluteBindingAddress>(serde_json::json!(""))
        .expect_err("empty persisted addresses are invalid");
    let detail = terminal.to_string();
    // A valid address cannot currently canonicalize to an empty one. Exercise
    // the production error mapper directly to guard that defensive path.
    let error = BackendError::invalid_canonical_binding(
        absolute_binding("app.children[\"key\"]"),
        terminal,
    )
    .with_state_read_location(
        &carina_core::paths::DisplayPath::new("/tmp/project/carina.state.json").unwrap(),
    );
    let source = std::error::Error::source(&error).expect("serde error must not be flattened");
    let source = source
        .downcast_ref::<serde_json::Error>()
        .expect("typed serde source");
    assert_eq!(source.classify(), serde_json::error::Category::Data);
    assert_eq!(source.to_string(), detail);
    assert!(error.to_string().contains("app.children"));
    assert!(error.to_string().contains("/tmp/project/carina.state.json"));
}

#[test]
fn state_json_wrapper_renders_serde_detail_without_rewording_it() {
    for (binding, detail) in [
        (
            serde_json::json!(""),
            "an absolute binding address cannot be empty",
        ),
        (serde_json::json!(true), "invalid type: boolean"),
    ] {
        let mut resource = persisted_resource("mock", "test.resource", "valid");
        resource["binding"] = binding;
        let json = state_json_with_resources(vec![resource]);
        let error = load_state(&json)
            .expect_err("invalid binding must fail to load")
            .with_state_read_location(
                &carina_core::paths::DisplayPath::new("/tmp/project/carina.state.json").unwrap(),
            );
        let message = error.to_string();
        assert!(
            message.contains(detail),
            "serde detail must be rendered: {message}"
        );
        assert!(
            message.contains("/tmp/project/carina.state.json"),
            "{message}"
        );
        assert!(
            message.contains("at JSON location resources[0].binding"),
            "{message}"
        );
        assert!(message.contains("corrupted or hand-edited"), "{message}");
        assert!(message.contains("restore it from a backup"), "{message}");
        let source = std::error::Error::source(&error).expect("typed serde source is retained");
        assert!(source.is::<serde_json::Error>(), "{source:?}");
    }
}

fn invalid_state_message(result: Result<StateFile, BackendError>) -> String {
    match result.expect_err("invalid state must be rejected") {
        BackendError::InvalidState(message) => message,
        BackendError::InvalidStateJson(error) => error.to_string(),
        other => panic!("expected InvalidState, got {other}"),
    }
}

fn invalid_state_json_message(result: Result<StateFile, BackendError>) -> String {
    let error = result.expect_err("invalid persisted JSON must be rejected");
    assert!(
        matches!(&error, BackendError::InvalidStateJson(_error)),
        "expected a typed JSON failure, got {error:?}"
    );
    let source = std::error::Error::source(&error).expect("serde cause must be retained");
    assert_eq!(
        source
            .downcast_ref::<serde_json::Error>()
            .expect("typed serde cause")
            .classify(),
        serde_json::error::Category::Data
    );
    let message = error.to_string();
    assert!(
        message.contains("at JSON location resources[0]"),
        "{message}"
    );
    message
}

#[test]
fn load_state_rejects_empty_identity_with_actionable_row_context() {
    let valid = persisted_resource("mock", "test.resource", "valid");
    let mut invalid = persisted_resource("mock", "test.resource", "");
    invalid["current"]["identifier"] = serde_json::json!("legacy-resource-123");
    let json = state_json_with_resources(vec![valid, invalid]);

    let error = load_state(&json).expect_err("empty identities must be rejected on load");
    let message = error.to_string();

    assert_eq!(
        message,
        "Invalid state file: resources[1] has an empty identity \
         (provider=\"mock\", resource_type=\"test.resource\", \
         identifier=\"legacy-resource-123\"). It was written by an older Carina version and is \
         rejected because an empty identity can no longer be matched to a resource. Back up the \
         state file, then remove this row. Run `carina plan`; the resource that owned it appears \
         as a create with its newly assigned identity. Put the row back with `identity` set to \
         that value (keep its `identifier` and attributes), or leave it removed if the resource \
         is no longer managed.\nCause: resource identity cannot be empty"
    );
    assert_eq!(
        message.matches("resource identity cannot be empty").count(),
        1,
        "{message}"
    );
    assert!(error.invalid_resource_identity().is_some());
    assert!(std::error::Error::source(&error).is_none());
}

#[test]
fn load_state_rejects_duplicate_resource_identity() {
    let resource = persisted_resource("aws", "ec2.Vpc", "network");
    let json = state_json_with_resources(vec![resource.clone(), resource]);

    let message = invalid_state_message(load_state(&json));

    assert!(message.contains("duplicate resource identity"), "{message}");
    assert!(message.contains("aws"), "{message}");
    assert!(message.contains("ec2.Vpc"), "{message}");
    assert!(message.contains("network"), "{message}");
}

#[test]
fn load_state_rejects_duplicate_resource_identity_across_provider_instances() {
    let mut west = persisted_resource("aws", "ec2.Vpc", "network");
    west["directives"] = serde_json::json!({ "provider_instance": "west" });
    let mut east = persisted_resource("aws", "ec2.Vpc", "network");
    east["directives"] = serde_json::json!({ "provider_instance": "east" });
    let json = state_json_with_resources(vec![west, east]);

    let message = invalid_state_message(load_state(&json));

    assert!(message.contains("duplicate resource identity"), "{message}");
    assert!(message.contains("network"), "{message}");
}

#[test]
fn load_state_accepts_resource_identities_differing_on_each_axis() {
    let json = state_json_with_resources(vec![
        persisted_resource("aws", "ec2.Vpc", "network"),
        persisted_resource("awscc", "ec2.Vpc", "network"),
        persisted_resource("aws", "ec2.Subnet", "network"),
        persisted_resource("aws", "ec2.Vpc", "other-network"),
    ]);

    let state =
        load_state(&json).expect("all three resource identity axes must participate in uniqueness");

    assert_eq!(state.resources.len(), 4);
}

#[test]
fn v22_state_rejects_destroy_dependencies_that_are_not_managed_rows() {
    assert_non_managed_dependencies_rejected(22);
}

#[test]
fn v23_state_rejects_destroy_dependencies_that_are_not_managed_rows() {
    assert_non_managed_dependencies_rejected(23);
}

fn assert_non_managed_dependencies_rejected(input_version: u32) {
    let invalid_dependencies = [
        (
            "synthetic wait",
            resolved_dependency("", "__wait", "ready", None),
        ),
        (
            "empty provider",
            resolved_dependency("", "test.Thing", "x", None),
        ),
    ];

    for (kind, dependency) in invalid_dependencies {
        let mut consumer = persisted_resource("mock", "test.Consumer", "consumer");
        let mut dependency = serde_json::to_value(&dependency).expect("encode dependency");
        if input_version == 23 {
            dependency["kind"] = serde_json::json!("Value");
        }
        consumer["dependency_bindings"] = serde_json::json!([dependency]);
        let mut json: serde_json::Value =
            serde_json::from_str(&state_json_with_resources(vec![consumer])).unwrap();
        json["version"] = serde_json::json!(input_version);

        let message = invalid_state_message(load_state(&json.to_string()));
        assert!(
            message.contains("dependency_bindings") && message.contains("not a managed state row"),
            "{kind} dependency must be rejected with row context: {message}",
        );
    }
}

fn deposed_generation(
    key: &str,
    identifier: &str,
    provider_instance: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "key": key,
        "identifier": identifier,
        "provider_instance": provider_instance,
        "attributes": {},
        "dependency_bindings": []
    })
}

fn resource_with_deposed(deposed: Vec<serde_json::Value>) -> serde_json::Value {
    let mut resource = persisted_resource("awscc", "ec2.Vpc", "network");
    resource["deposed"] = serde_json::Value::Array(deposed);
    resource
}

#[test]
fn load_state_rejects_duplicate_deposed_key() {
    let json = state_json_with_resources(vec![resource_with_deposed(vec![
        deposed_generation("generation-a", "vpc-old-a", Some("west")),
        deposed_generation("generation-a", "vpc-old-b", Some("east")),
    ])]);

    let message = invalid_state_message(load_state(&json));

    assert!(
        message.contains("duplicate deposed generation key"),
        "{message}"
    );
    assert!(message.contains("awscc"), "{message}");
    assert!(message.contains("ec2.Vpc"), "{message}");
    assert!(message.contains("network"), "{message}");
    assert!(message.contains("generation-a"), "{message}");
}

#[test]
fn load_state_rejects_duplicate_deposed_identifier_and_provider_instance() {
    let json = state_json_with_resources(vec![resource_with_deposed(vec![
        deposed_generation("generation-a", "vpc-old", Some("west")),
        deposed_generation("generation-b", "vpc-old", Some("west")),
    ])]);

    let message = invalid_state_message(load_state(&json));

    assert!(
        message.contains("duplicate deposed generation identity"),
        "{message}"
    );
    assert!(message.contains("awscc"), "{message}");
    assert!(message.contains("ec2.Vpc"), "{message}");
    assert!(message.contains("network"), "{message}");
    assert!(message.contains("vpc-old"), "{message}");
    assert!(message.contains("west"), "{message}");
}

#[test]
fn load_state_loads_legacy_name_alias_and_checks_it_for_duplicates() {
    let mut legacy = persisted_resource("aws", "s3.Bucket", "logs");
    let identity = legacy.as_object_mut().unwrap().remove("identity").unwrap();
    legacy["name"] = identity;
    let valid_json = state_json_with_resources(vec![legacy.clone()]);

    let state = load_state(&valid_json).expect("legacy name alias must remain readable");
    assert_eq!(state.resources[0].identity.as_str(), "logs");

    let duplicate_json =
        state_json_with_resources(vec![legacy, persisted_resource("aws", "s3.Bucket", "logs")]);
    let message = invalid_state_message(load_state(&duplicate_json));
    assert!(message.contains("duplicate resource identity"), "{message}");
    assert!(message.contains("logs"), "{message}");
}

#[test]
fn load_state_bytes_rejects_duplicate_resource_identity() {
    let resource = persisted_resource("aws", "ec2.Vpc", "network");
    let json = state_json_with_resources(vec![resource.clone(), resource]);

    let message = invalid_state_message(load_state_bytes(json.as_bytes()));

    assert!(message.contains("duplicate resource identity"), "{message}");
    assert!(message.contains("network"), "{message}");
}

#[test]
fn published_exports_ignore_future_state_version_and_resource_shape() {
    let found = StateFile::CURRENT_VERSION + 1;
    let json = serde_json::json!({
        "version": found,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "future-state",
        "carina_version": "future",
        "resources": [{ "shape_from_the_future": [true, 42] }],
        "exports": { "account_id": "123456789012" }
    });

    let exports = PublishedExports::from_state_bytes(json.to_string().as_bytes())
        .expect("supported exports must load independently of resource state");
    assert_eq!(
        exports
            .values()
            .get("account_id")
            .expect("fixture export exists")
            .decoded_json(),
        serde_json::json!("123456789012")
    );

    let error = load_state(&json.to_string())
        .expect_err("the full state path must retain its state-version gate");
    assert!(matches!(
        error,
        BackendError::StateVersionTooNew {
            found: actual_found,
            supported,
        } if actual_found == found && supported == StateFile::CURRENT_VERSION
    ));
}

#[test]
fn published_exports_reject_newer_exports_version() {
    let found = PublishedExports::CURRENT_VERSION + 1;
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION + 1,
        "exports_version": found,
        "resources": [{ "shape_from_the_future": true }],
        "exports": { "account_id": "123456789012" }
    });

    let error = PublishedExports::from_state_bytes(json.to_string().as_bytes())
        .expect_err("a newer exports encoding must be rejected");
    assert!(matches!(
        &error,
        BackendError::ExportsVersionTooNew {
            found: actual_found,
            supported,
        } if *actual_found == found && *supported == PublishedExports::CURRENT_VERSION
    ));
    assert!(error.to_string().contains("Please upgrade Carina"));
}

#[test]
fn published_exports_ignore_older_state_body_version() {
    let exports = PublishedExports::from_state_bytes(
        br#"{"version":20,"exports_version":1,"exports":{"account_id":"123456789012"}}"#,
    )
    .expect("supported exports load independently of the state body version");
    assert_eq!(
        exports.values()["account_id"].decoded_json(),
        serde_json::json!("123456789012")
    );
}

#[test]
fn published_exports_reject_missing_exports_version_regardless_of_state_body_version() {
    for version in [16, StateFile::CURRENT_VERSION] {
        let json = serde_json::json!({
            "version": version,
            "serial": 1,
            "lineage": "missing-exports-version",
            "carina_version": "test",
            "resources": [],
            "exports": { "account_id": "123456789012" }
        });

        let error = PublishedExports::from_state_bytes(json.to_string().as_bytes()).expect_err(
            "exports reads require exports_version regardless of the state body version",
        );
        let BackendError::InvalidState(message) = error else {
            panic!("body version {version}: expected InvalidState, got {error}");
        };
        assert_eq!(
            message, "Failed to parse state file: missing required top-level exports_version",
            "body version {version}"
        );
    }
}

#[test]
fn published_exports_reject_redacted_secret_from_current_state() {
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 1,
        "lineage": "invalid-secret-export",
        "carina_version": "current",
        "resources": [],
        "exports": {
            "redacted_secret": { "$secret": "redacted" }
        }
    });

    let error = PublishedExports::from_state_bytes(json.to_string().as_bytes())
        .expect_err("current exports must reject redacted secrets");
    let BackendError::InvalidState(message) = error else {
        panic!("expected invalid state error, got {error}");
    };
    assert!(
        message.contains("invalid host-reserved persisted JSON object with keys [\"$secret\"]"),
        "{message}"
    );
}

#[test]
fn full_state_and_published_exports_share_the_exports_version_gate() {
    for exports_version in [
        None,
        Some(PublishedExports::CURRENT_VERSION - 1),
        Some(PublishedExports::CURRENT_VERSION + 1),
    ] {
        let mut json = serde_json::json!({
            "version": StateFile::CURRENT_VERSION,
            "serial": 1,
            "lineage": "shared-exports-version-gate",
            "carina_version": "current",
            "resources": [],
            "exports": {}
        });
        if let Some(exports_version) = exports_version {
            json["exports_version"] = serde_json::json!(exports_version);
        }

        let full_state_error = load_state(&json.to_string())
            .expect_err("the full-state decoder must reject this exports version");
        let published_exports_error =
            PublishedExports::from_state_bytes(json.to_string().as_bytes())
                .expect_err("the exports-only decoder must reject this exports version");

        assert_eq!(
            full_state_error.to_string(),
            published_exports_error.to_string()
        );
    }
}

#[test]
fn state_file_serializes_current_exports_version_after_reload() {
    let state = StateFile::new();
    let encoded = serde_json::to_string(&state).expect("state serializes");
    let encoded_json: serde_json::Value =
        serde_json::from_str(&encoded).expect("serialized state is JSON");
    assert_eq!(
        encoded_json["exports_version"],
        PublishedExports::CURRENT_VERSION
    );

    let reloaded = load_state(&encoded).expect("written state reloads");
    assert_eq!(
        serde_json::to_value(reloaded).expect("reloaded state serializes")["exports_version"],
        PublishedExports::CURRENT_VERSION
    );
}

#[test]
fn persisted_exports_encoding_golden() {
    use carina_core::resource::EnumValueResolver;
    use carina_core::schema::{CompiledAttributeType as AttributeType, TypeIdentity};
    use std::collections::BTreeMap;

    fn encode(value: Value) -> serde_json::Value {
        serde_json::to_value(
            PersistedExportValue::encode(&value).expect("golden export value is persistable"),
        )
        .expect("persisted export serializes")
    }

    let enum_type = AttributeType::enum_(
        TypeIdentity::new(Some("aws"), ["ec2", "Eip"], "Domain"),
        Some(vec!["vpc".to_string()]),
        Vec::new(),
        None,
        None,
    );
    let enum_value = Value::Concrete(ConcreteValue::CanonicalEnum(
        EnumValueResolver::new(&enum_type)
            .resolve_state_text("vpc")
            .expect("golden enum value resolves"),
    ));
    let encoded = BTreeMap::from([
        ("bool", encode(Value::Concrete(ConcreteValue::Bool(true)))),
        ("canonical_enum", encode(enum_value)),
        (
            "list",
            encode(Value::Concrete(ConcreteValue::List(vec![
                Value::Concrete(ConcreteValue::String("item".into())),
                Value::Concrete(ConcreteValue::Int(2)),
            ]))),
        ),
        (
            "map",
            encode(Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "nested".to_string(),
                Value::Concrete(ConcreteValue::String("value".into())),
            )])))),
        ),
        ("number", encode(Value::Concrete(ConcreteValue::Int(42)))),
        (
            "string",
            encode(Value::Concrete(ConcreteValue::String("hello".into()))),
        ),
        (
            "user_dollar_key",
            encode(Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "$user".to_string(),
                Value::Concrete(ConcreteValue::Bool(true)),
            )])))),
        ),
    ]);

    let actual = serde_json::to_string_pretty(&encoded).expect("golden values serialize");
    let expected = r#"{
  "bool": true,
  "canonical_enum": {
    "$enum": {
      "api_value": "vpc",
      "identity": {
        "kind": "Domain",
        "provider": "aws",
        "segments": [
          "ec2",
          "Eip"
        ]
      }
    }
  },
  "list": [
    "item",
    2
  ],
  "map": {
    "nested": "value"
  },
  "number": 42,
  "string": "hello",
  "user_dollar_key": {
    "$$user": true
  }
}"#;

    assert_eq!(
        actual, expected,
        "if this encoding changed intentionally, bump the exports version"
    );
}

#[test]
fn state_load_rejects_duplicate_created_by_canonicalization() {
    let mut legacy = persisted_resource("awscc", "sso.Assignment", "placeholder");
    legacy["name"] = serde_json::json!("_accounts[\"registry_prod\"]");
    legacy.as_object_mut().unwrap().remove("identity");
    let current = persisted_resource("awscc", "sso.Assignment", "_accounts.registry_prod");
    let json = state_json_with_resources(vec![legacy, current]);

    let message = invalid_state_message(load_state(&json));

    assert!(message.contains("duplicate resource identity"), "{message}");
    assert!(message.contains("awscc"), "{message}");
    assert!(message.contains("sso.Assignment"), "{message}");
    assert!(message.contains("_accounts.registry_prod"), "{message}");
}

#[test]
fn test_load_state_future_version_returns_error() {
    use super::load_state;

    let found = StateFile::CURRENT_VERSION + 1;
    let json = format!(
        r#"{{
        "version": {found},
        "serial": 0,
        "lineage": "test-lineage",
        "carina_version": "0.1.0",
        "resources": []
    }}"#
    );

    let error = load_state(&json).expect_err("future state version must be rejected");
    assert!(
        matches!(
            &error,
            BackendError::StateVersionTooNew {
                found: actual_found,
                supported,
            } if *actual_found == found && *supported == StateFile::CURRENT_VERSION
        ),
        "future state versions must return the typed version-gate error"
    );
    assert_eq!(
        error.to_string(),
        format!(
            "State file version {found} is newer than supported version {}. Please upgrade Carina.",
            StateFile::CURRENT_VERSION
        )
    );
}

#[test]
fn state_versions_0_through_20_are_rejected_before_exports_or_rows() {
    for found in 0..=20 {
        for exports in [Some(serde_json::json!(1)), None] {
            let mut document = serde_json::json!({
                "version": found,
                "serial": 5,
                "lineage": "old-lineage",
                "carina_version": "0.0.1",
                "resources": []
            });
            if let Some(exports) = exports {
                document["exports_version"] = exports;
            }
            let error = load_state(&document.to_string())
                .expect_err("old state must be rejected at the version gate");
            assert!(
                matches!(error, BackendError::StateVersionTooOld { found: actual, supported: 21 } if actual == found)
            );
            assert_eq!(error.save_failure_kind(), crate::SaveFailureKind::Failed);
            let message = error.to_string();
            assert!(message.contains(&format!("version {found}")), "{message}");
            assert!(message.contains("supported version 21"), "{message}");
            assert!(message.contains("Rewrite this state with carina v0.15.0 (`apply` or `state refresh`), then retry."), "{message}");
        }
    }
    let malformed_rows = r#"{"version":20,"resources":[{"broken":true}]}"#;
    let error = load_state(malformed_rows).unwrap_err();
    assert!(error.to_string().contains("carina v0.15.0"));
}

#[test]
fn test_load_state_invalid_json_returns_error() {
    use super::load_state;

    let error = load_state("not valid json at all")
        .expect_err("an unreadable state header must fail JSON decoding");
    assert!(matches!(&error, BackendError::InvalidStateJson(_)));
    assert_eq!(
        error.to_string(),
        "Failed to parse state file: expected ident at line 1 column 2 at JSON location <root>. The state file is corrupted or hand-edited; restore it from a backup.",
        "the unreadable-header error must preserve the JSON parsing cause"
    );
}

#[test]
fn test_load_state_bytes_works() {
    use super::load_state_bytes;

    let state = StateFile::new();
    let json = serde_json::to_string_pretty(&state).unwrap();
    let result = load_state_bytes(json.as_bytes()).unwrap();
    assert_eq!(result.lineage, state.lineage);
}

#[test]
fn test_load_state_bytes_invalid_utf8() {
    use super::load_state_bytes;

    let bytes: &[u8] = &[0xff, 0xfe, 0xfd];
    let result = load_state_bytes(bytes);
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("UTF-8"), "error should mention UTF-8 issue");
}

// `state.resources` has been managed-only since #3181. Historical releases
// could persist transient data-source results here. The parser now supplies a
// typed data-source address at the load boundary, so cleanup can target that
// exact row without treating every identifier-less managed row as disposable.
#[test]
fn typed_data_source_cleanup_removes_historical_null_identifier_row() {
    use super::load_state;

    let json = r#"{
    "version": 23,
    "serial": 14,
    "lineage": "test-lineage",
    "carina_version": "0.4.0",
    "resources": [
        {
            "resource_type": "iam.Roles",
            "name": "admin_access_roles",
            "provider": "aws",
            "binding": "admin_access_roles",
            "current": {
                "kind": "missing_identifier",
                "attributes": {
                    "arns": [
                        "arn:aws:iam::1:role/OLD"
                    ]
                },
                "nested_write_only": {}
            }
        },
        {
            "resource_type": "s3.Bucket",
            "name": "log",
            "provider": "awscc",
            "current": {
                "kind": "applied",
                "identifier": "log-bucket",
                "attributes": {
                    "name": "log-bucket"
                },
                "nested_write_only": {}
            }
        }
    ],
    "exports_version": 1
}"#;

    let mut state = load_state(json).expect("read");
    let data_source: carina_core::resource::DataSource =
        carina_core::resource::DataSource::with_provider(
            "aws",
            "iam.Roles",
            "admin_access_roles",
            None,
        );
    assert_eq!(state.remove_legacy_data_source_rows(&[data_source]), 1);
    assert!(state.find_resource("awscc", "s3.Bucket", "log").is_some());
    assert!(
        state
            .find_resource("aws", "iam.Roles", "admin_access_roles")
            .is_none()
    );
}

#[test]
fn typed_data_source_cleanup_preserves_managed_row_with_identifier() {
    use super::load_state;

    let json = r#"{
    "version": 23,
    "serial": 14,
    "lineage": "test-lineage",
    "carina_version": "0.4.0",
    "resources": [
        {
            "resource_type": "shared.Type",
            "name": "shared",
            "provider": "test",
            "binding": "shared",
            "current": {
                "kind": "applied",
                "identifier": "provider-id",
                "attributes": {
                    "name": "old-managed-value"
                },
                "nested_write_only": {}
            }
        }
    ],
    "exports_version": 1
}"#;

    let mut state = load_state(json).expect("read");
    let data_source: carina_core::resource::DataSource =
        carina_core::resource::DataSource::with_provider("test", "shared.Type", "shared", None);

    assert_eq!(state.remove_legacy_data_source_rows(&[data_source]), 0);
    assert!(
        state
            .find_resource("test", "shared.Type", "shared")
            .is_some()
    );
}

#[test]
fn accepted_create_records_write_only_attributes() {
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
    };

    // Simulate a VPC resource with a write-only attribute (ipv4_netmask_length)
    let mut resource = Resource::with_provider("awscc", "ec2.Vpc", "my-vpc", None);
    resource.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );
    resource.set_attr(
        "ipv4_netmask_length".to_string(),
        Value::Concrete(ConcreteValue::Int(16)),
    );

    // Provider returns state without write-only attributes (API doesn't return them)
    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("vpc-123".to_string()),
        attributes: [(
            "cidr_block".to_string(),
            Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let schema = ResourceSchema::new("ec2.Vpc")
        .attribute(AttributeSchema::optional("cidr_block", AttributeType::string()).build())
        .attribute(
            AttributeSchema::optional("ipv4_netmask_length", AttributeType::int())
                .write_only()
                .build(),
        );
    let request =
        AcceptedRequest::from_create_permit_for_test(&prepared_write::create_permit(&resource));
    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        Some(&schema),
        RowBasis::Applied(&request),
        None,
    )
    .unwrap();

    // The write-only attribute should be persisted in state
    assert_eq!(
        persisted_json_attribute(
            rs.persisted_attributes()
                .expect("provider row has persisted attributes"),
            "ipv4_netmask_length",
        ),
        Some(serde_json::json!(16))
    );
    assert_eq!(rs.write_only_attributes(), ["ipv4_netmask_length"]);

    // The regular attribute should still be there
    assert_eq!(
        persisted_json_attribute(
            rs.persisted_attributes()
                .expect("provider row has persisted attributes"),
            "cidr_block",
        ),
        Some(serde_json::json!("10.0.0.0/16"))
    );
}

#[test]
fn desired_redacted_secret_is_rejected_consistently_when_provider_omits_attribute() {
    use carina_core::resource::{ConcreteValue, DeferredValue, Value};

    let historical = persisted_attributes_from_state_json(&HashMap::from([(
        "placeholder".to_string(),
        structural_legacy_secret(&"ab".repeat(32)),
    )]));
    let redacted = historical
        .get("placeholder")
        .expect("structural tag should decode to a redacted secret");
    let desired = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        (
            "a".to_string(),
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("x".into()),
                )),
            )),
        ),
        ("b".to_string(), redacted),
    ])));
    let error = desired
        .to_value_at("mock.test.Resource.main.settings")
        .expect_err("a historical hash cannot become an authored desired value");
    assert!(matches!(
        error,
        carina_core::resource::UnavailableSecretError { .. }
    ));
    assert_eq!(error.path(), "mock.test.Resource.main.settings.b");
}

#[test]
fn accepted_write_only_rejects_desired_redacted_secret() {
    use carina_core::resource::{ConcreteValue, DeferredValue, Value};

    let historical = persisted_attributes_from_state_json(&HashMap::from([(
        "placeholder".to_string(),
        structural_legacy_secret(&"ab".repeat(32)),
    )]));
    let redacted = historical
        .get("placeholder")
        .expect("structural tag should decode to a redacted secret");
    let desired = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        (
            "a".to_string(),
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("x".into()),
                )),
            )),
        ),
        ("b".to_string(), redacted),
    ])));
    let error = desired
        .to_value_at("mock.test.Resource.main.settings")
        .expect_err("a historical hash cannot become an authored desired value");
    assert!(matches!(
        error,
        carina_core::resource::UnavailableSecretError { .. }
    ));
    assert_eq!(error.path(), "mock.test.Resource.main.settings.b");
}

#[test]
fn accepted_create_does_not_record_write_only_attribute_absent_from_desired() {
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
    };

    // Resource without write-only attribute specified
    let mut resource = Resource::with_provider("awscc", "ec2.Vpc", "my-vpc", None);
    resource.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );

    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("vpc-123".to_string()),
        attributes: [(
            "cidr_block".to_string(),
            Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let schema = ResourceSchema::new("ec2.Vpc").attribute(
        AttributeSchema::optional("ipv4_netmask_length", AttributeType::int())
            .write_only()
            .build(),
    );
    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        Some(&schema),
        RowBasis::Applied(&AcceptedRequest::from_create_permit_for_test(
            &prepared_write::create_permit(&resource),
        )),
        None,
    )
    .unwrap();

    // Should NOT be in state since user didn't specify it
    assert!(
        !rs.persisted_attributes()
            .expect("provider row has persisted attributes")
            .contains_key("ipv4_netmask_length")
    );
    assert!(rs.write_only_attributes().is_empty());
}

#[test]
fn accepted_write_only_does_not_overwrite_protected_provider_value() {
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
    };

    // Resource with a write-only attribute
    let mut resource = Resource::with_provider("awscc", "ec2.Vpc", "my-vpc", None);
    resource.set_attr(
        "some_attr".to_string(),
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("desired".into()),
            )),
        )),
    );

    // Provider happens to return this attribute (unusual for write-only but possible)
    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("vpc-123".to_string()),
        attributes: [(
            "some_attr".to_string(),
            Value::Concrete(ConcreteValue::String("from-api".into())),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let schema = ResourceSchema::new("ec2.Vpc").attribute(
        AttributeSchema::optional("some_attr", AttributeType::string())
            .write_only()
            .build(),
    );
    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        Some(&schema),
        RowBasis::Applied(&AcceptedRequest::from_create_permit_for_test(
            &prepared_write::create_permit(&resource),
        )),
        None,
    )
    .unwrap();

    let stored = rs
        .persisted_attributes()
        .expect("provider row has persisted attributes")
        .redacted_secret_hash("some_attr")
        .expect("provider-returned secret value is protected");
    // The provider entry wins, but its value is still protected according to
    // the desired secret shape. Provenance overlay must not replace it with
    // the desired material or classify it as a host-carried value.
    let material = serde_json::to_vec(&serde_json::json!("from-api")).unwrap();
    assert!(stored.verify(material));
    // It remains marked write-only so a later read that omits it can carry the
    // accepted value instead of losing its provenance.
    assert_eq!(rs.write_only_attributes(), ["some_attr"]);
}

#[test]
fn test_write_only_attributes_serialization() {
    let mut rs = ResourceState::try_applied("ec2.Vpc", "my-vpc", "awscc", "vpc-123")
        .expect("fixture identifier is non-empty")
        .with_attribute("cidr_block".to_string(), serde_json::json!("10.0.0.0/16"))
        .with_attribute("ipv4_netmask_length".to_string(), serde_json::json!(16));
    rs.set_write_only_attributes_for_test(vec!["ipv4_netmask_length".to_string()]);

    let json = serde_json::to_string_pretty(&rs).unwrap();
    let deserialized: ResourceState = serde_json::from_str(&json).unwrap();

    assert_eq!(
        deserialized.write_only_attributes(),
        ["ipv4_netmask_length"]
    );
    assert_eq!(
        persisted_json_attribute(
            deserialized
                .persisted_attributes()
                .expect("deserialized row has persisted attributes"),
            "ipv4_netmask_length",
        ),
        Some(serde_json::json!(16))
    );
}

#[test]
fn test_write_only_attributes_omitted_when_empty() {
    let rs = ResourceState::new("s3.Bucket", "my-bucket", "awscc");
    let json = serde_json::to_string(&rs).unwrap();

    // write_only_attributes should not appear in JSON when empty
    assert!(
        !json.contains("write_only_attributes"),
        "write_only_attributes should be omitted when empty"
    );
}

#[test]
fn test_from_provider_state_secret_stored_as_hash() {
    use carina_core::resource::{
        ConcreteValue, DeferredValue, Resource, State as ProviderState, Value,
    };

    let mut resource = Resource::with_provider("awscc", "rds.db_instance", "my-db", None);
    resource.set_attr(
        "master_password".to_string(),
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("my-password".into()),
            )),
        )),
    );

    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("my-db-id".to_string()),
        // Provider returns the actual password (since secret was unwrapped before sending)
        attributes: [(
            "master_password".to_string(),
            Value::Concrete(ConcreteValue::String("my-password".into())),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();

    // State should store the hash, not the plain password
    let stored_json = persisted_json_attribute(
        rs.persisted_attributes()
            .expect("provider row has persisted attributes"),
        "master_password",
    )
    .expect("master_password should be stored");
    let stored = structural_secret_digest(&stored_json);
    assert!(
        !stored.contains("my-password"),
        "State should not contain the plain password"
    );
}

#[test]
fn applied_previous_secret_hash_authority_requires_known_public_desired() {
    use carina_core::resource::{
        ApplyTimeUnknown, AuthoredAccessPath, FunctionArgument, InterpolationPart,
    };

    let old = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String("old".into()),
        )),
    ));
    let previous_value = PersistedValue::encode_desired_value(&old, None).unwrap();
    let secret_attributes = IndexMap::from([(
        "computed".to_owned(),
        Value::Concrete(ConcreteValue::List(vec![old])),
    )]);
    assert_eq!(
        DesiredKey::from_attributes(&secret_attributes, "computed"),
        DesiredKey::NotKnownPublic,
        "a concrete container with a known Secret payload is not public"
    );
    let previous = PersistedAttributes::from_persisted_values(BTreeMap::from([(
        "computed".to_owned(),
        previous_value,
    )]))
    .unwrap();
    let provider_material = Value::Concrete(ConcreteValue::String("provider-current".into()));
    let provider_value = PersistedValue::encode_desired_value(&provider_material, None).unwrap();
    let reference = Value::Deferred(DeferredValue::ResourceRef {
        path: AuthoredAccessPath::with_fields("src", "tags", vec!["nested".into()])
            .resolve_root_for_test(),
    });
    let deferred = [
        ("reference", reference.clone()),
        (
            "binding",
            Value::Deferred(DeferredValue::BindingRef {
                binding: absolute_binding_address_for_test("src"),
            }),
        ),
        (
            "unknown",
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                PendingReRead::incomplete("pending".to_owned()),
            ))),
        ),
        (
            "call",
            Value::Deferred(DeferredValue::FunctionCall {
                name: carina_core::builtins::BuiltinFunction::lower,
                args: vec![FunctionArgument::from_value(
                    carina_core::resource::PublicValue::admit(reference.clone()).unwrap(),
                )],
                source_line: 1.into(),
            }),
        ),
        (
            "nested reference",
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "items".to_owned(),
                Value::Concrete(ConcreteValue::List(vec![reference])),
            )]))),
        ),
        (
            "literal interpolation remains deferred",
            Value::Deferred(DeferredValue::Interpolation(vec![
                InterpolationPart::Literal("public".into()),
            ])),
        ),
        (
            "literal coalesce remains deferred",
            Value::Deferred(DeferredValue::Coalesce {
                value: Box::new(Value::Concrete(ConcreteValue::String("public".into()))),
                default: Box::new(Value::Concrete(ConcreteValue::String("default".into()))),
            }),
        ),
    ];
    let public = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
        "items".to_owned(),
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::String("public".into()),
        )])),
    )])));
    let cases = [
        ("absent", None, true),
        (
            "resolved secret",
            Some(Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String(["resolved", "fixture"].join("-").into()),
                )),
            ))),
            true,
        ),
        ("known public tree", Some(public), false),
        (
            "plain literal",
            Some(Value::Concrete(ConcreteValue::String("public".into()))),
            false,
        ),
        (
            "empty list",
            Some(Value::Concrete(ConcreteValue::List(vec![]))),
            false,
        ),
        (
            "empty map",
            Some(Value::Concrete(ConcreteValue::Map(IndexMap::new()))),
            false,
        ),
    ]
    .into_iter()
    .chain(
        deferred
            .into_iter()
            .map(|(label, value)| (label, Some(value), true)),
    );
    for (label, desired, protected) in cases {
        let configured_list = matches!(
            desired.as_ref(),
            Some(Value::Concrete(
                ConcreteValue::List(_) | ConcreteValue::StringList(_)
            ))
        );
        let expected_desired_key = match desired.as_ref() {
            None => DesiredKey::Absent,
            Some(_) if protected => DesiredKey::NotKnownPublic,
            Some(_) => DesiredKey::KnownPublic,
        };
        let mut resource = Resource::with_provider("mock", "test.resource", "sink", None);
        if let Some(desired) = desired {
            resource = resource.with_attribute("computed", desired);
        }
        let mut source = Resource::with_provider("mock", "test.resource", "src", None);
        source.binding = Some(absolute_binding_address_for_test("src"));
        let resource = ResolvedResource::collect_resolved([source, resource])
            .expect("desired references resolve to the source resource")
            .remove(1);
        assert_eq!(
            DesiredKey::from_attributes(&resource.attributes, "computed"),
            expected_desired_key,
            "{label}: classify the entire desired value tree"
        );
        let preparation = prepared_write::try_update_permit(
            &resource,
            SnapshotState::existing(resource.id.clone(), BTreeMap::new()),
            &["computed"],
        );
        let unresolved = matches!(
            label,
            "reference"
                | "binding"
                | "unknown"
                | "call"
                | "nested reference"
                | "literal interpolation remains deferred"
                | "literal coalesce remains deferred"
        );
        let request = if unresolved {
            assert!(
                preparation.is_err(),
                "{label}: unresolved desired inputs cannot be accepted"
            );
            None
        } else {
            Some(AcceptedRequest::from_update_permit_for_test(
                &preparation.unwrap(),
            ))
        };
        let request_attributes = request.as_ref().map(accepted_attributes_for_test);
        let mut authorities = vec![
            (PreviousSecretHashAuthority::None, false),
            (
                PreviousSecretHashAuthority::AllPreviouslyHashedKeys(&previous),
                true,
            ),
        ];
        if let Some(request) = &request {
            authorities.push((
                PreviousSecretHashAuthority::AcceptedWrite {
                    previous: &previous,
                    request,
                    request_attributes: Cow::Borrowed(request_attributes.as_ref().unwrap()),
                    final_desired: None,
                },
                protected || configured_list,
            ));
        }
        let writeback_resource = if label == "resolved secret" {
            // Exercise previous-hash protection through the accepted request,
            // without the row's desired shape masking the provider value first.
            resolved(&Resource::from_id(resource.id.clone()))
        } else {
            resource.clone()
        };
        for (authority, protected) in authorities {
            assert_eq!(
                SelectedStateAttributes::decide_previous_secret_hash(
                    &authority,
                    "computed",
                    PreviousSecretHashInput::ProviderValue(Some(&provider_value)),
                    Some(desired_value_comparison_for_test(None)),
                ),
                if protected {
                    PreviousSecretHashDecision::Protect
                } else {
                    PreviousSecretHashDecision::Release
                },
                "{label}: previous-hash authority must match the desired classification"
            );
            let selected = SelectedStateAttributes {
                encoded: BTreeMap::from([("computed".to_owned(), provider_value.clone())]),
                write_only_keys: HashSet::new(),
                retained_write_only: HashSet::new(),
            }
            .protect_for_resource(
                &writeback_resource,
                authority,
                None,
                true,
                Some(desired_value_comparison_for_test(None)),
                &NestedWriteOnlyRecord::new(),
            )
            .expect("protect provider material");
            let stored = selected
                .encoded
                .get("computed")
                .expect("computed remains stored");
            if protected {
                let stored = stored.decode().expect("provider value decodes");
                assert!(
                    stored.secret_hash().is_some(),
                    "{label}: only accepted KnownPublic values release previous hashes"
                );
                assert!(
                    stored.verify_secret(&provider_material).unwrap(),
                    "{label}: hash describes current provider material"
                );
            } else {
                assert!(
                    stored == &provider_value,
                    "{label}: unprotected provider material remains public"
                );
            }
        }
    }
}

#[test]
fn previous_secret_hash_unsent_update_requires_provider_equality() {
    let attributes = IndexMap::from([(
        "computed".to_owned(),
        Value::Concrete(ConcreteValue::String("public".into())),
    )]);
    let old = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String("prior".into()),
        )),
    ));
    let previous = PersistedAttributes::from_persisted_values(BTreeMap::from([(
        "computed".into(),
        PersistedValue::encode_desired_value(&old, None).unwrap(),
    )]))
    .unwrap();
    let mut request_resource = Resource::with_provider("mock", "test.resource", "sink", None);
    request_resource.attributes = attributes.clone();
    request_resource.set_attr("other", Value::Concrete(ConcreteValue::Bool(true)));
    let request = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &request_resource,
        SnapshotState::existing(request_resource.id.clone(), BTreeMap::new()),
        &["other"],
    ));
    let request_attributes = accepted_attributes_for_test(&request);
    for (provider, expected) in [
        ("different", PreviousSecretHashDecision::Protect),
        ("public", PreviousSecretHashDecision::Release),
    ] {
        let provider = PersistedValue::encode_desired_value(
            &Value::Concrete(ConcreteValue::String(provider.into())),
            None,
        )
        .unwrap();
        assert_eq!(
            SelectedStateAttributes::decide_previous_secret_hash(
                &PreviousSecretHashAuthority::AcceptedWrite {
                    previous: &previous,
                    request: &request,
                    request_attributes: Cow::Borrowed(&request_attributes),
                    final_desired: Some(&FinalDesiredAttributes::for_test(attributes.clone())),
                },
                "computed",
                PreviousSecretHashInput::ProviderValue(Some(&provider)),
                Some(desired_value_comparison_for_test(None)),
            ),
            expected,
            "an unsent key has no accepted-write release witness",
        );
    }
}

fn previous_secret_hash_desired_secret_sibling_fixture(
    observed_retained: &str,
) -> (
    ResolvedResource,
    PersistedAttributes,
    SelectedStateAttributes,
) {
    let public = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let protected = |text: &str| {
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(public(text)),
        ))
    };
    let previous_tags = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        ("other".into(), protected("fixture-secret-4570-other")),
        ("retained".into(), protected("fixture-secret-4570")),
    ])));
    let previous = PersistedAttributes::from_persisted_values(BTreeMap::from([(
        "tags".into(),
        PersistedValue::encode_desired_value(&previous_tags, None).unwrap(),
    )]))
    .unwrap();
    let resource = resolved(
        &Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
            "tags",
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                ("other".into(), protected("fixture-secret-4570-other")),
                ("retained".into(), public("public")),
            ]))),
        ),
    );
    let observed = BTreeMap::from([(
        "tags".into(),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("other".into(), public("fixture-secret-4570-other")),
            ("retained".into(), public(observed_retained)),
        ]))),
    )]);
    let selected =
        SelectedStateAttributes::from_provider_values_lossy(&observed, None, &[]).unwrap();
    (resource, previous, selected)
}

fn assert_retained_leaf_beside_desired_secret_is_protected(
    selected: SelectedStateAttributes,
    previous: &PersistedAttributes,
    observed_retained: &str,
) {
    let attributes = selected.finish(NestedWriteOnlyRecord::new()).unwrap();
    let tags = attributes.encoded_value("tags").unwrap().as_json();
    let previous_tags = previous.encoded_value("tags").unwrap().as_json();
    assert!(
        tags["retained"][carina_core::value::PERSISTED_SECRET_KEY].is_string(),
        "an unsent leaf beside a desired secret must remain hashed"
    );
    if observed_retained == "fixture-secret-4570" {
        assert!(
            tags["retained"] == previous_tags["retained"],
            "unchanged observed material must reuse the previous leaf hash"
        );
    }
    assert!(
        tags["other"] == previous_tags["other"],
        "the desired secret sibling must keep its hash"
    );
    assert!(
        !serde_json::to_string(&attributes)
            .unwrap()
            .contains("fixture-secret-4570"),
        "written attributes must not contain secret plaintext"
    );
}

fn assert_protect_observation_retained_leaf_beside_desired_secret(has_final_desired: bool) {
    // Even an observed public leaf matching desired cannot release its hash
    // while the containing key still holds a desired secret.
    for observed_retained in ["fixture-secret-4570", "public"] {
        let (resource, previous, selected) =
            previous_secret_hash_desired_secret_sibling_fixture(observed_retained);
        let final_desired = FinalDesiredAttributes::for_test(resource.attributes.clone());
        let selected = selected
            .protect_observation(
                &resource,
                Some(&previous),
                has_final_desired.then_some(&final_desired),
                None,
                Some(desired_value_comparison_for_test(None)),
                &NestedWriteOnlyRecord::new(),
            )
            .unwrap();
        assert_retained_leaf_beside_desired_secret_is_protected(
            selected,
            &previous,
            observed_retained,
        );
    }
}

#[test]
fn protect_observation_retained_leaf_beside_desired_secret_with_final_desired_keeps_previous_secret_hash()
 {
    assert_protect_observation_retained_leaf_beside_desired_secret(true);
}

#[test]
fn protect_observation_retained_leaf_beside_desired_secret_without_final_desired_keeps_previous_secret_hash()
 {
    assert_protect_observation_retained_leaf_beside_desired_secret(false);
}

#[test]
fn previous_secret_hash_unsent_update_beside_desired_secret_keeps_retained_leaf() {
    for observed_retained in ["fixture-secret-4570", "public"] {
        for has_final_desired in [false, true] {
            let (resource, previous, selected) =
                previous_secret_hash_desired_secret_sibling_fixture(observed_retained);
            let final_desired = FinalDesiredAttributes::for_test(resource.attributes.clone());
            let desired = resource.as_resource().clone().with_attribute(
                "other_attribute",
                Value::Concrete(ConcreteValue::Bool(true)),
            );
            let request =
                AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
                    &desired,
                    SnapshotState::existing(resource.id.clone(), BTreeMap::new()),
                    &["other_attribute"],
                ));
            let request_attributes = accepted_attributes_for_test(&request);
            let selected = selected
                .protect_for_resource(
                    &resource,
                    PreviousSecretHashAuthority::AcceptedWrite {
                        previous: &previous,
                        request: &request,
                        request_attributes: Cow::Borrowed(&request_attributes),
                        final_desired: has_final_desired.then_some(&final_desired),
                    },
                    None,
                    true,
                    Some(desired_value_comparison_for_test(None)),
                    &NestedWriteOnlyRecord::new(),
                )
                .unwrap();
            assert_retained_leaf_beside_desired_secret_is_protected(
                selected,
                &previous,
                observed_retained,
            );
        }
    }
}

fn previous_secret_hash_sent_map_row() -> ResourceState {
    let public = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let protected = |text: &str| {
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(public(text)),
        ))
    };
    let previous_tags = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        ("retained".into(), protected("fixture-secret-4570")),
        ("other".into(), protected("fixture-secret-4570")),
        ("changing".into(), public("before")),
    ])));
    // The accepted map carries the observed ignored leaf alongside public writes.
    let sent_tags = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        ("retained".into(), public("fixture-secret-4570")),
        ("other".into(), public("public")),
        ("changing".into(), public("after")),
    ])));
    previous_secret_hash_grafted_map_row(
        previous_tags,
        sent_tags,
        vec![carina_core::schema::LeafPath::from_segments([
            carina_core::schema::LeafPathSegment::MapKey("retained".into()),
        ])],
    )
}

fn previous_secret_hash_grafted_map_row(
    previous_tags: Value,
    sent_tags: Value,
    grafted: Vec<carina_core::schema::LeafPath>,
) -> ResourceState {
    let previous_tags = PersistedValue::encode_desired_value(&previous_tags, None).unwrap();
    let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("tags", previous_tags.as_json().clone());
    let resource = resolved(
        &Resource::with_provider("mock", "test.resource", "sink", None)
            .with_attribute("tags", sent_tags.clone()),
    );
    let state: State = State::existing(
        resource.id.clone(),
        HashMap::from([("tags".into(), sent_tags)]),
    )
    .with_identifier("sink-id");
    let request = accepted_grafted_tags_update_for_test(&resource, &state, &grafted);
    ResourceState::from_provider_state_with_final_desired(
        &resource,
        &state,
        Some(&existing),
        None,
        RowBasis::Applied(&request),
        None,
        None,
        &exact_comparison_context(),
    )
    .unwrap()
}

#[test]
fn previous_secret_hash_grafted_leaf_in_sent_map_is_protected() {
    let row = previous_secret_hash_sent_map_row();
    let attributes = row.persisted_attributes().unwrap();
    let tags = attributes.encoded_value("tags").unwrap().as_json();
    assert!(
        tags["retained"][carina_core::value::PERSISTED_SECRET_KEY].is_string(),
        "grafted leaf must retain its previous secret hash"
    );
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains("fixture-secret-4570"),
        "written row must not contain ignored secret plaintext"
    );
    assert!(tags["changing"] == "after", "sent sibling remains public");
}

#[test]
fn previous_secret_hash_grafted_leaf_with_desired_secret_sibling_is_protected() {
    use carina_core::schema::{LeafPath, LeafPathSegment};

    let public = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let protected = |text: &str| {
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(public(text)),
        ))
    };
    let marker = "fixture-secret-4570";
    let previous_tags = PersistedValue::encode_desired_value(
        &Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("retained".into(), protected(marker)),
            ("released".into(), protected(marker)),
            ("changing".into(), public("before")),
        ]))),
        None,
    )
    .unwrap();
    let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("tags", previous_tags.as_json().clone());
    let resource = resolved(
        &Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
            "tags",
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                ("retained".into(), public("public")),
                ("other".into(), protected(marker)),
                ("released".into(), public("public")),
                ("changing".into(), public("after")),
            ]))),
        ),
    );
    let state: State = State::existing(
        resource.id.clone(),
        HashMap::from([(
            "tags".into(),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                ("retained".into(), public(marker)),
                ("other".into(), public(marker)),
                ("released".into(), public("public")),
                ("changing".into(), public("after")),
            ]))),
        )]),
    )
    .with_identifier("sink-id");
    let request = accepted_grafted_tags_update_for_test(
        &resource,
        &state,
        &[LeafPath::from_segments([LeafPathSegment::MapKey(
            "retained".into(),
        )])],
    );
    let row = ResourceState::from_provider_state_with_final_desired(
        &resource,
        &state,
        Some(&existing),
        None,
        RowBasis::Applied(&request),
        None,
        None,
        &exact_comparison_context(),
    )
    .unwrap();
    let attributes = row.persisted_attributes().unwrap();
    let tags = attributes.encoded_value("tags").unwrap().as_json();
    assert!(
        tags["retained"] == previous_tags.as_json()["retained"],
        "grafted leaf must keep its previous hash beside a desired secret"
    );
    assert!(
        tags["other"][carina_core::value::PERSISTED_SECRET_KEY].is_string(),
        "desired secret sibling must remain protected"
    );
    assert!(
        tags["released"] == "public" && tags["changing"] == "after",
        "public sent leaves must not inherit previous hash protection"
    );
    assert!(
        !serde_json::to_string(&row).unwrap().contains(marker),
        "written row must not contain secret plaintext"
    );
}

#[test]
fn previous_secret_hash_non_grafted_sibling_in_sent_map_is_released() {
    let row = previous_secret_hash_sent_map_row();
    let attributes = row.persisted_attributes().unwrap();
    let tags = attributes.encoded_value("tags").unwrap().as_json();
    assert!(
        tags["other"] == "public",
        "non-grafted leaf must be released"
    );
    assert!(tags["changing"] == "after", "sent sibling remains public");
}

#[test]
fn previous_secret_hash_grafted_nested_dollar_key_is_leaf_precise() {
    use carina_core::schema::{LeafPath, LeafPathSegment};
    let text = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let secret = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(text("fixture-secret-4570")),
    ));
    let nested = |retained, other| {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "nested".into(),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                ("$retained".into(), retained),
                ("other".into(), other),
            ]))),
        )])))
    };
    let row = previous_secret_hash_grafted_map_row(
        nested(secret.clone(), secret),
        nested(text("fixture-secret-4570"), text("public")),
        vec![LeafPath::from_segments([
            LeafPathSegment::StructField("nested".into()),
            LeafPathSegment::MapKey("$retained".into()),
        ])],
    );
    let attributes = row.persisted_attributes().unwrap();
    let tags = attributes.encoded_value("tags").unwrap().as_json();
    assert!(tags["nested"]["$$retained"][carina_core::value::PERSISTED_SECRET_KEY].is_string());
    assert!(tags["nested"]["other"] == "public");
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains("fixture-secret-4570"),
        "protected nested material must remain hashed"
    );
}

#[test]
fn previous_secret_hash_grafted_list_without_accepted_leaves_is_opaque() {
    use carina_core::schema::{LeafPath, LeafPathSegment};
    let text = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let secret = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(text("fixture-secret-4570")),
    ));
    let item = |anchor: &str, payload| {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("anchor".into(), text(anchor)),
            ("payload".into(), payload),
        ])))
    };
    let map = |retained, other| {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            (
                "retained".into(),
                Value::Concrete(ConcreteValue::List(retained)),
            ),
            ("other".into(), other),
        ])))
    };
    let anchored = vec![
        item("first", secret.clone()),
        item("second", text("visible")),
    ];
    let observed = vec![
        item("first", text("fixture-secret-4570")),
        item("second", text("visible")),
    ];
    for (label, previous, provider) in [
        ("matching anchors", anchored.clone(), observed.clone()),
        (
            "reordered anchors",
            anchored.clone(),
            observed.iter().rev().cloned().collect(),
        ),
        (
            "different lengths",
            anchored.clone(),
            vec![observed[0].clone()],
        ),
        (
            "changed anchor",
            anchored,
            vec![
                item("changed", text("fixture-secret-4570")),
                observed[1].clone(),
            ],
        ),
        (
            "scalar elements",
            vec![secret.clone(), text("visible")],
            vec![text("fixture-secret-4570"), text("visible")],
        ),
        (
            "no public anchors",
            vec![Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "payload".into(),
                secret.clone(),
            )])))],
            vec![Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "payload".into(),
                text("fixture-secret-4570"),
            )])))],
        ),
    ] {
        let row = previous_secret_hash_grafted_map_row(
            map(previous, secret.clone()),
            map(provider, text("public")),
            vec![LeafPath::from_segments([LeafPathSegment::MapKey(
                "retained".into(),
            )])],
        );
        let attributes = row.persisted_attributes().unwrap();
        let tags = attributes.encoded_value("tags").unwrap().as_json();
        assert!(
            tags["retained"][carina_core::value::PERSISTED_SECRET_KEY].is_string(),
            "{label}"
        );
        assert!(!serde_json::to_string(&row).unwrap().contains("\"visible\""));
        assert!(
            tags["other"] == "public",
            "public leaf outside the grafted list is released: {label}"
        );
        assert!(
            !serde_json::to_string(&row)
                .unwrap()
                .contains("fixture-secret-4570"),
            "list protection must not expose protected material: {label}"
        );
    }
}

#[test]
fn previous_secret_hash_grafted_leaf_under_opaque_ancestor_keeps_whole_hash() {
    use carina_core::schema::{LeafPath, LeafPathSegment};
    let text = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let map = |changing: &str| {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("retained".into(), text("fixture-secret-4570")),
            ("changing".into(), text(changing)),
        ])))
    };
    let row = previous_secret_hash_grafted_map_row(
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(map("before")),
        )),
        map("after"),
        vec![LeafPath::from_segments([LeafPathSegment::MapKey(
            "retained".into(),
        )])],
    );
    let attributes = row.persisted_attributes().unwrap();
    let tags = attributes.get("tags").unwrap();
    assert!(
        tags.secret_hash().is_some(),
        "an opaque ancestor cannot be narrowed to one leaf"
    );
    assert!(
        carina_core::value::format_value_user_facing(&tags) == "(secret)",
        "public members inside the hashed unit are masked too"
    );
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains("fixture-secret-4570"),
        "opaque protection must not expose protected material"
    );
}

#[test]
fn previous_secret_hash_opaque_ancestor_with_desired_secret_sibling_is_protected() {
    use carina_core::schema::{LeafPath, LeafPathSegment};

    let public = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let protected = |value: Value| {
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(value),
        ))
    };
    let map = |retained, other, changing: &str| {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("retained".into(), retained),
            ("other".into(), other),
            ("changing".into(), public(changing)),
        ])))
    };
    let marker = "fixture-secret-4570";
    for nested in [false, true] {
        let wrap = |value| {
            if nested {
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "nested".into(),
                    value,
                )])))
            } else {
                value
            }
        };
        let previous_tags = PersistedValue::encode_desired_value(
            &wrap(protected(map(
                public(marker),
                public("old-other"),
                "before",
            ))),
            None,
        )
        .unwrap();
        let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
            .unwrap()
            .with_attribute("tags", previous_tags.as_json().clone());
        let resource = resolved(
            &Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
                "tags",
                wrap(map(public("public"), protected(public(marker)), "after")),
            ),
        );
        let state: State = State::existing(
            resource.id.clone(),
            HashMap::from([(
                "tags".into(),
                wrap(map(public(marker), public(marker), "after")),
            )]),
        )
        .with_identifier("sink-id");
        let mut grafted = Vec::new();
        if nested {
            grafted.push(LeafPathSegment::MapKey("nested".into()));
        }
        grafted.push(LeafPathSegment::MapKey("retained".into()));
        let request = accepted_grafted_tags_update_for_test(
            &resource,
            &state,
            &[LeafPath::from_segments(grafted)],
        );
        let final_desired =
            FinalDesiredValues::for_test([(resource.id.clone(), resource.attributes.clone())]);
        for witness in [None, Some(&final_desired)] {
            let row = ResourceState::from_provider_state_with_final_desired(
                &resource,
                &state,
                Some(&existing),
                None,
                RowBasis::Applied(&request),
                witness,
                None,
                &exact_comparison_context(),
            )
            .expect("an accepted update with masked descendants must remain writable");
            assert!(
                row.persisted_attributes().unwrap().encoded_value("tags") == Some(&previous_tags),
                "an opaque ancestor must keep its whole hash when a descendant is already masked"
            );
            assert!(
                !serde_json::to_string(&row).unwrap().contains(marker),
                "written row must not contain secret plaintext"
            );
        }
    }
}

#[test]
fn previous_secret_hash_wholly_ignored_key_is_protected() {
    let public = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let previous = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(public("fixture-secret-4570")),
        )),
        None,
    )
    .unwrap();
    let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("computed", previous.as_json().clone());
    let resource = resolved(
        &Resource::with_provider("mock", "test.resource", "sink", None)
            .with_attribute("computed", public("public"))
            .with_attribute("other", public("after")),
    );
    let state: State = State::existing(
        resource.id.clone(),
        HashMap::from([
            ("computed".into(), public("fixture-secret-4570")),
            ("other".into(), public("after")),
        ]),
    )
    .with_identifier("sink-id");
    // A wholly ignored key is absent from the accepted patch.
    let request = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &resource,
        SnapshotState::existing(resource.id.clone(), BTreeMap::new()),
        &["other"],
    ));
    assert!(!request.sent_attributes().contains("computed"));
    let final_desired =
        FinalDesiredValues::for_test([(resource.id.clone(), resource.attributes.clone())]);
    for witness in [None, Some(&final_desired)] {
        let row = ResourceState::from_provider_state_with_final_desired(
            &resource,
            &state,
            Some(&existing),
            None,
            RowBasis::Applied(&request),
            witness,
            None,
            &exact_comparison_context(),
        )
        .unwrap();
        let attributes = row.persisted_attributes().unwrap();
        assert!(attributes.get("computed").unwrap().secret_hash().is_some());
        assert!(
            !serde_json::to_string(&row)
                .unwrap()
                .contains("fixture-secret-4570"),
            "unsent key must not expose its previous secret"
        );
    }
}

#[test]
fn previous_secret_hash_decision_matrix() {
    use carina_core::resource::{AuthoredAccessPath, FunctionArgument, InterpolationPart};
    let reference = Value::Deferred(DeferredValue::ResourceRef {
        path: AuthoredAccessPath::with_fields("src", "computed", vec![]).resolve_root_for_test(),
    });
    let call = Value::Deferred(DeferredValue::FunctionCall {
        name: carina_core::builtins::BuiltinFunction::lower,
        args: vec![FunctionArgument::from_value(
            carina_core::resource::PublicValue::admit(reference.clone()).unwrap(),
        )],
        source_line: 1.into(),
    });
    let secret = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String("prior".into()),
        )),
    ));
    let previous_value = PersistedValue::encode_desired_value(&secret, None).unwrap();
    let previous = PersistedAttributes::from_persisted_values(BTreeMap::from([(
        "computed".to_owned(),
        previous_value.clone(),
    )]))
    .unwrap();
    let plain = PersistedValue::encode_desired_value(
        &Value::Concrete(ConcreteValue::String("public".into())),
        None,
    )
    .unwrap();
    let retained_hash = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("public".into()),
            )),
        )),
        None,
    )
    .unwrap();
    let public_map = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
        "leaf".into(),
        Value::Concrete(ConcreteValue::String("public".into())),
    )])));
    let nested_previous = PersistedAttributes::from_persisted_values(BTreeMap::from([(
        "computed".to_owned(),
        PersistedValue::encode_desired_value(
            &Value::Concrete(ConcreteValue::Map(IndexMap::from([
                (
                    "hidden".into(),
                    Value::Deferred(DeferredValue::Secret(
                        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                            ConcreteValue::String("prior".into()),
                        )),
                    )),
                ),
                (
                    "public".into(),
                    Value::Concrete(ConcreteValue::String("public".into())),
                ),
            ]))),
            None,
        )
        .unwrap(),
    )]))
    .unwrap();
    let cases = [
        ("absent", None, Some(plain.clone()), false, false),
        (
            "known public equal",
            Some(Value::Concrete(ConcreteValue::String("public".into()))),
            Some(plain.clone()),
            true,
            true,
        ),
        (
            "known public different",
            Some(Value::Concrete(ConcreteValue::String("different".into()))),
            Some(plain.clone()),
            true,
            false,
        ),
        (
            "reference",
            Some(reference.clone()),
            Some(plain.clone()),
            false,
            false,
        ),
        (
            "retained call",
            Some(call.clone()),
            Some(plain.clone()),
            false,
            false,
        ),
        ("secret", Some(secret), Some(plain.clone()), false, false),
        (
            "map with reference leaf",
            Some(Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "leaf".into(),
                reference.clone(),
            )])))),
            Some(PersistedValue::encode_desired_value(&public_map, None).unwrap()),
            false,
            false,
        ),
        (
            "list with deferred interpolation",
            Some(Value::Concrete(ConcreteValue::List(vec![Value::Deferred(
                DeferredValue::Interpolation(vec![InterpolationPart::Literal("public".into())]),
            )]))),
            Some(
                PersistedValue::encode_desired_value(
                    &Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                        ConcreteValue::String("public".into()),
                    )])),
                    None,
                )
                .unwrap(),
            ),
            false,
            false,
        ),
        (
            "map with one secret leaf",
            Some(Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "leaf".into(),
                Value::Deferred(DeferredValue::Secret(
                    carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                        ConcreteValue::String("public".into()),
                    )),
                )),
            )])))),
            Some(PersistedValue::encode_desired_value(&public_map, None).unwrap()),
            false,
            false,
        ),
        (
            "whole public map equal",
            Some(public_map.clone()),
            Some(PersistedValue::encode_desired_value(&public_map, None).unwrap()),
            true,
            true,
        ),
        (
            "retained write-only hash has no plaintext",
            Some(Value::Concrete(ConcreteValue::String("public".into()))),
            Some(retained_hash),
            true,
            false,
        ),
        (
            "omitted public literal",
            Some(Value::Concrete(ConcreteValue::String("public".into()))),
            None,
            true,
            false,
        ),
        ("omitted reference", Some(reference), None, false, false),
        ("omitted call", Some(call), None, false, false),
    ];
    for previous in [&previous, &nested_previous] {
        for (label, desired, provider, applied_release, read_release) in &cases {
            let attributes = desired
                .clone()
                .into_iter()
                .map(|v| ("computed".to_owned(), v))
                .collect::<IndexMap<_, _>>();
            if *label == "list with deferred interpolation" {
                assert_eq!(
                    DesiredKey::from_attributes(&attributes, "computed"),
                    DesiredKey::NotKnownPublic
                );
            }
            let mut request_resource =
                Resource::with_provider("mock", "test.resource", "sink", None);
            request_resource.attributes = attributes.clone();
            let preparation = prepared_write::try_update_permit(
                &request_resource,
                SnapshotState::existing(request_resource.id.clone(), BTreeMap::new()),
                &["computed"],
            );
            let unresolved = matches!(
                *label,
                "reference"
                    | "retained call"
                    | "map with reference leaf"
                    | "list with deferred interpolation"
                    | "omitted reference"
                    | "omitted call"
            );
            let request = if unresolved {
                assert!(
                    preparation.is_err(),
                    "{label}: unresolved desired inputs cannot be accepted"
                );
                None
            } else {
                Some(AcceptedRequest::from_update_permit_for_test(
                    &preparation.unwrap(),
                ))
            };
            let request_attributes = request.as_ref().map(accepted_attributes_for_test);
            let final_desired = FinalDesiredAttributes::for_test(attributes.clone());
            for (basis, applied) in [("applied", true), ("carried", false), ("imported", false)] {
                let authority = if applied {
                    let Some(request) = request.as_ref() else {
                        continue;
                    };
                    PreviousSecretHashAuthority::AcceptedWrite {
                        previous,
                        request,
                        request_attributes: Cow::Borrowed(request_attributes.as_ref().unwrap()),
                        final_desired: Some(&final_desired),
                    }
                } else {
                    PreviousSecretHashAuthority::MatchingFinalDesiredValue {
                        previous,
                        desired: &final_desired,
                    }
                };
                let decision = SelectedStateAttributes::decide_previous_secret_hash(
                    &authority,
                    "computed",
                    PreviousSecretHashInput::ProviderValue(provider.as_ref()),
                    Some(desired_value_comparison_for_test(None)),
                );
                let release = if applied {
                    *applied_release
                } else {
                    *read_release
                };
                let expected = if release {
                    PreviousSecretHashDecision::Release
                } else {
                    PreviousSecretHashDecision::Protect
                };
                assert_eq!(decision, expected, "{basis}, {label}");
                assert_eq!(
                    SelectedStateAttributes::decide_previous_secret_hash(
                        &PreviousSecretHashAuthority::AllPreviouslyHashedKeys(previous),
                        "computed",
                        PreviousSecretHashInput::ProviderValue(provider.as_ref()),
                        Some(desired_value_comparison_for_test(None)),
                    ),
                    PreviousSecretHashDecision::Protect,
                    "a bare previous map never grants equality release",
                );
            }
        }
    }
}

#[test]
fn previous_secret_hash_carried_imported_release_uses_only_final_desired() {
    let resource = Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
        "computed",
        Value::Concrete(ConcreteValue::String("authored".into())),
    );
    let resource = resolved(&resource);
    let public = Value::Concrete(ConcreteValue::String("public".into()));
    let previous = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("prior".into()),
            )),
        )),
        None,
    )
    .unwrap();
    let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("computed", previous.as_json().clone());
    let state: State = State::existing(
        resource.id.clone(),
        HashMap::from([("computed".into(), public.clone())]),
    )
    .with_identifier("sink-id");
    let desired = FinalDesiredValues::for_test([(
        resource.id.clone(),
        IndexMap::from([("computed".into(), public.clone())]),
    )]);
    for basis in [RowBasis::Carried, RowBasis::Imported] {
        for witness in [None, Some(&desired)] {
            let row = ResourceState::from_provider_state_with_final_desired(
                &resource,
                &state,
                Some(&existing),
                None,
                basis,
                witness,
                None,
                &exact_comparison_context(),
            )
            .unwrap();
            let stored = row.persisted_attributes().unwrap().get("computed").unwrap();
            assert_eq!(
                stored.secret_hash().is_some(),
                witness.is_none(),
                "authored desired cannot grant equality release; final desired can"
            );
        }
    }
}

#[test]
fn previous_secret_hash_unsent_update_uses_final_plan_desired() {
    let resource = Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
        "computed",
        Value::Concrete(ConcreteValue::String("apply-normalized".into())),
    );
    let resource = resolved(&resource);
    let public = Value::Concrete(ConcreteValue::String("public".into()));
    let previous = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("prior".into()),
            )),
        )),
        None,
    )
    .unwrap();
    let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("computed", previous.as_json().clone());
    let state: State = State::existing(
        resource.id.clone(),
        HashMap::from([("computed".into(), public.clone())]),
    )
    .with_identifier("sink-id");
    let desired = FinalDesiredValues::for_test([(
        resource.id.clone(),
        IndexMap::from([("computed".into(), public)]),
    )]);
    let request_resource = resource
        .as_resource()
        .clone()
        .with_attribute("other", Value::Concrete(ConcreteValue::Bool(true)));
    let request = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &request_resource,
        SnapshotState::existing(resource.id.clone(), BTreeMap::new()),
        &["other"],
    ));
    let row = ResourceState::from_provider_state_with_final_desired(
        &resource,
        &state,
        Some(&existing),
        None,
        RowBasis::Applied(&request),
        Some(&desired),
        None,
        &exact_comparison_context(),
    )
    .unwrap();
    assert!(
        row.persisted_attributes()
            .unwrap()
            .get("computed")
            .unwrap()
            .secret_hash()
            .is_none(),
        "an unsent key uses final plan desired for equality, not an apply projection"
    );
}

#[test]
fn observation_previous_secret_hashes_without_final_desired_always_protect() {
    let resource = Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
        "computed",
        Value::Concrete(ConcreteValue::String("public".into())),
    );
    let previous_value = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("prior".into()),
            )),
        )),
        None,
    )
    .unwrap();
    let previous = PersistedAttributes::from_persisted_values(BTreeMap::from([(
        "computed".into(),
        previous_value,
    )]))
    .unwrap();
    let public = Value::Concrete(ConcreteValue::String("public".into()));
    let selected = SelectedStateAttributes {
        encoded: BTreeMap::from([(
            "computed".into(),
            PersistedValue::encode_desired_value(&public, None).unwrap(),
        )]),
        write_only_keys: HashSet::new(),
        retained_write_only: HashSet::new(),
    }
    .protect_observation(
        &resolved(&resource),
        Some(&previous),
        None,
        None,
        Some(desired_value_comparison_for_test(None)),
        &NestedWriteOnlyRecord::new(),
    )
    .unwrap();
    let stored = selected.encoded["computed"].decode().unwrap();
    assert!(stored.secret_hash().is_some());
    assert!(stored.verify_secret(&public).unwrap());
}

#[test]
fn previous_secret_hash_is_kept_when_provider_omits_reference_or_call() {
    use carina_core::resource::{AuthoredAccessPath, FunctionArgument};
    let reference = Value::Deferred(DeferredValue::ResourceRef {
        path: AuthoredAccessPath::with_fields("src", "computed", vec![]).resolve_root_for_test(),
    });
    let call = Value::Deferred(DeferredValue::FunctionCall {
        name: carina_core::builtins::BuiltinFunction::lower,
        args: vec![FunctionArgument::from_value(
            carina_core::resource::PublicValue::admit(reference.clone()).unwrap(),
        )],
        source_line: 1.into(),
    });
    let previous_value = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("prior".into()),
            )),
        )),
        None,
    )
    .unwrap();
    let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("computed", previous_value.as_json().clone());
    for desired in [reference, call] {
        let mut source = Resource::with_provider("mock", "test.resource", "src", None);
        source.binding = Some(absolute_binding_address_for_test("src"));
        let resource = Resource::with_provider("mock", "test.resource", "sink", None)
            .with_attribute("computed", desired);
        let resource = ResolvedResource::collect_resolved([source, resource])
            .unwrap()
            .remove(1);
        let provider: State =
            State::existing(resource.id.clone(), BTreeMap::new()).with_identifier("sink-id");
        for basis in [RowBasis::Carried, RowBasis::Imported] {
            let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
                &resource,
                &provider,
                Some(&existing),
                None,
                basis,
                None,
            )
            .unwrap();
            assert!(
                row.persisted_attributes()
                    .unwrap()
                    .encoded_value("computed")
                    == Some(&previous_value),
                "an omitted deferred key keeps the previous hash"
            );
        }
    }
}

#[test]
fn retained_write_only_previous_hash_cannot_prove_plaintext_equality() {
    let resource = Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
        "computed",
        Value::Concrete(ConcreteValue::String("public".into())),
    );
    let previous_value = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("public".into()),
            )),
        )),
        None,
    )
    .unwrap();
    let previous = PersistedAttributes::from_persisted_values(BTreeMap::from([(
        "computed".into(),
        previous_value.clone(),
    )]))
    .unwrap();
    let selected = SelectedStateAttributes {
        encoded: BTreeMap::from([("computed".into(), previous_value.clone())]),
        write_only_keys: HashSet::from(["computed".into()]),
        retained_write_only: HashSet::from(["computed".into()]),
    }
    .protect_for_resource(
        &resolved(&resource),
        PreviousSecretHashAuthority::MatchingFinalDesiredValue {
            previous: &previous,
            desired: &FinalDesiredAttributes::for_test(resource.attributes.clone()),
        },
        None,
        true,
        Some(desired_value_comparison_for_test(None)),
        &NestedWriteOnlyRecord::new(),
    )
    .unwrap();
    assert!(selected.encoded.get("computed") == Some(&previous_value));
}

async fn dropped_key_create_rows(secret: bool, nested: bool) -> [ResourceState; 3] {
    use carina_core::executor::{
        Applied, ExecutionCheckpointSink, ExecutionOutcome, LiveExecutionInput,
        NoopExecutionObserver, ProviderCheckInputs, execute_live_plan_for_test,
    };
    use carina_core::provider::{
        AppliedIdentifier, BoxFuture, Observation, PendingToken, ProviderError, ProviderNormalizer,
        ProviderResult, ReadOutcome, SavedAttrs, StateTransformMap, ready_noop,
    };
    use carina_core::resource::ProviderResource;

    struct DroppingNormalizer;
    impl ProviderNormalizer for DroppingNormalizer {
        fn normalize_desired<'a>(
            &'a self,
            resources: &'a mut [ProviderResource],
        ) -> BoxFuture<'a, ProviderResult<()>> {
            for resource in resources {
                resource.attributes.shift_remove("dropped");
            }
            ready_noop()
        }

        fn normalize_state<'a>(
            &'a self,
            _: &'a mut StateTransformMap,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            ready_noop()
        }

        fn hydrate_read_state<'a>(
            &'a self,
            _: &'a mut StateTransformMap,
            _: &'a SavedAttrs,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            ready_noop()
        }
    }

    let string = |value: &str| Value::Concrete(ConcreteValue::String(value.into()));
    let dropped = if nested {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "value".into(),
            string("consumed"),
        )])))
    } else {
        string("consumed")
    };
    let dropped = if secret {
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(dropped),
        ))
    } else {
        dropped
    };
    let dropped_type = if nested {
        PatternAttributeType::struct_(
            "Dropped",
            vec![
                PatternStructField::optional("value", PatternAttributeType::string())
                    .write_only()
                    .build(),
            ],
        )
    } else {
        PatternAttributeType::string()
    };
    let dropped_schema = PatternAttributeSchema::optional("dropped", dropped_type);
    let dropped_schema = if nested {
        dropped_schema
    } else {
        dropped_schema.write_only()
    };
    let resource = Resource::with_provider("mock", "test.resource", "dropped-key", None)
        .with_attribute("name", string("retained"))
        .with_attribute("dropped", dropped);
    let schema = PatternResourceSchema::new("test.resource")
        .attribute(PatternAttributeSchema::optional("name", PatternAttributeType::string()).build())
        .attribute(dropped_schema.build())
        .validate()
        .unwrap();
    let mut schemas = carina_core::schema::SchemaRegistry::new();
    schemas.insert("mock", schema.clone());
    let graph = carina_core::resolved_graph::ExpandedBindingIndex::for_test_resources(
        std::slice::from_ref(&resource),
    )
    .unwrap();
    let mut plan = carina_core::plan::Plan::new();
    plan.add(carina_core::effect::Effect::Create(
        graph.resolve_resource(resource.clone(), &schemas).unwrap(),
    ));
    let checked = carina_core::input_rules::finalize_plan_for_test(plan)
        .check_inputs(&schemas, &HashMap::new())
        .unwrap();
    let normalizer =
        crate::provider_text_fixtures::normalizer("mock", Box::new(DroppingNormalizer));
    let execute = async |provider: Box<dyn carina_core::provider::Provider>| {
        let boundary = crate::provider_text_fixtures::boundary(provider);
        let outcome = execute_live_plan_for_test(
            &boundary,
            LiveExecutionInput {
                plan: &checked,
                provider_check_inputs: ProviderCheckInputs::Authored,
                compositions: &[],
                bindings: Default::default(),
                managed_current: HashMap::new(),
                data_source_values:
                    carina_core::data_source_value::ExecutableDataSourceValues::empty(),
                normalizer: &normalizer,
                provider_configs: &carina_core::test_utils::resolved_provider_configs(&[]),
                provider_context: carina_core::parser::ProviderContext::clone(
                    &carina_core::parser::LoadedProviderContext::empty_for_test(),
                ),
                factories: &[],
                schemas: &schemas,
                parallelism: std::num::NonZeroUsize::new(1).unwrap(),
                precompleted_success_count: 0,
                checkpoint_sink: ExecutionCheckpointSink::noop(),
            },
            &NoopExecutionObserver,
            carina_core::shutdown::ShutdownToken::running(),
        )
        .await;
        let ExecutionOutcome::Completed(result) = outcome else {
            panic!("fixture execution must finish");
        };
        let mut result = carina_core::test_utils::execution_result(result);
        result
            .applied_states
            .remove(&resource.id)
            .expect("create must reach provider dispatch")
    };
    let completed_provider = create_fixture_provider("mock", |attempt| {
        Box::pin(std::future::ready(Ok(attempt
            .issued(
                AppliedIdentifier::new("normalized-id").unwrap(),
                Sent::AllRequestAttributes,
            )
            .succeeded(HashMap::from([(
                "name".into(),
                Value::Concrete(ConcreteValue::String("retained".into())),
            )])))))
    });
    let Applied::Complete {
        state: observed,
        request: accepted,
    } = execute(Box::new(completed_provider)).await
    else {
        panic!("fixture must complete its create");
    };
    assert!(
        accepted
            .resolved_desired_attributes()
            .values()
            .contains_key("dropped")
    );
    assert!(accepted.sent_attributes().contains("name"));
    assert!(!accepted.sent_attributes().contains("dropped"));
    // Row builders consume the normalized desired inputs, while the execution
    // receipt retains original values for writeback without treating them as sent.
    let mut transport = resource.clone();
    transport.attributes.shift_remove("dropped");
    let pending_provider = create_fixture_provider("mock", |attempt| {
        Box::pin(std::future::ready(Err(attempt
            .pending(
                PendingToken::new("normalized-token"),
                Sent::AllRequestAttributes,
                1,
            )
            .preserve(ProviderError::internal("create remains in flight")))))
    });
    let Applied::CreateInFlight(pending) = execute(Box::new(pending_provider)).await else {
        panic!("fixture must retain its continuation");
    };
    let observed_id = resource.id.clone();
    let identified_provider = create_fixture_provider("mock", move |attempt| {
        Box::pin(std::future::ready(Err(attempt
            .issued(
                AppliedIdentifier::new("normalized-id").unwrap(),
                Sent::AllRequestAttributes,
            )
            .identifier_reported(
                Observation::Read(ReadOutcome::not_found(observed_id.clone())),
                ProviderError::internal("create observation failed"),
            ))))
    });
    let Applied::Observed(identified) = execute(Box::new(identified_provider)).await else {
        panic!("fixture must retain its identifier");
    };
    let resource = graph.resolve_resource(transport, &schemas).unwrap();
    let in_flight = ResourceState::from_in_flight(
        crate::CreateRowResources::new([&resource])
            .in_flight(&pending)
            .unwrap(),
        None,
        Some(schema.as_schema()),
        None,
        &exact_comparison_context(),
    )
    .unwrap();
    let identified = ResourceState::from_observation(
        &resource,
        &identified,
        None,
        Some(schema.as_schema()),
        None,
        &exact_comparison_context(),
    )
    .unwrap();
    let applied = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resource,
        &observed,
        None,
        Some(schema.as_schema()),
        RowBasis::Applied(&accepted),
        None,
    )
    .unwrap();
    [in_flight, identified, applied]
}

#[tokio::test]
async fn create_rows_agree_on_sent_membership_after_normalizer_drops_attribute() {
    let mut failures = Vec::new();
    for secret in [false, true] {
        for nested in [false, true] {
            let [in_flight, identified, applied] = dropped_key_create_rows(secret, nested).await;
            assert_explicit_struct_keys(
                &applied.stored_explicit.authored_for_assertion(),
                &["name"],
            );
            assert_eq!(
                in_flight.stored_explicit.authored_for_assertion(),
                applied.stored_explicit.authored_for_assertion()
            );
            assert_eq!(
                identified.stored_explicit.authored_for_assertion(),
                applied.stored_explicit.authored_for_assertion()
            );
            // Inspect the serialized rows as well as authoring metadata. Report only
            // variant labels and selection names so failures never expose fixture values.
            let round_trip = |row: &ResourceState| {
                serde_json::from_value::<ResourceState>(serde_json::to_value(row).unwrap()).unwrap()
            };
            let in_flight = round_trip(&in_flight);
            let CurrentInstance::CreateInFlight { pending } = in_flight.current() else {
                panic!("in-flight row must retain its continuation");
            };
            let SentRecord::Persisted(envelope) = pending.sent() else {
                panic!("in-flight row must persist its sent envelope");
            };
            let variant = if secret { "secret" } else { "public" };
            let shape = if nested {
                "nested write-only"
            } else {
                "top-level write-only"
            };
            let mut check_absent = |present: bool, selection: &str| {
                if present {
                    failures.push(format!("{variant} {shape}: {selection}"));
                }
            };
            check_absent(
                envelope.write_only().contains_key("dropped"),
                "in-flight write_only",
            );
            check_absent(
                envelope.secrets().contains_key("dropped"),
                "in-flight secrets",
            );
            for (kind, row) in [("identified", identified), ("applied", applied)] {
                let row = round_trip(&row);
                // Applied nested secret objects can retain a protective hash;
                // accepted write-only provenance is checked separately below.
                if kind == "identified" || !(nested && secret) {
                    check_absent(
                        row.persisted_attributes().unwrap().contains_key("dropped"),
                        &format!("{kind} attributes"),
                    );
                }
                if secret && let Some(value) = row.persisted_attributes().unwrap().get("dropped") {
                    assert!(
                        value.secret_hash().is_some(),
                        "stored secret must remain hashed"
                    );
                }
                check_absent(
                    row.write_only_attributes()
                        .iter()
                        .any(|key| key == "dropped"),
                    &format!("{kind} write_only"),
                );
                check_absent(
                    row.nested_write_only().get("dropped").is_some(),
                    &format!("{kind} nested_write_only"),
                );
            }
        }
    }
    assert!(
        failures.is_empty(),
        "dropped request key was recorded in: {}",
        failures.join("; "),
    );
}

#[test]
fn in_flight_create_records_only_prepared_sent_prefix_names() {
    use carina_core::provider::{HostCreateFailureKind, IssuedNames, PendingToken, ProviderError};

    let string = |value: &str| Value::Concrete(ConcreteValue::String(value.into()));
    for (sent, has_prefixes, expected) in [
        (
            Sent::AllRequestAttributes,
            true,
            serde_json::json!({"name": "a-prepared12", "other_name": "b-prepared34"}),
        ),
        (
            Sent::only(["name", "sibling", "ordinary"]),
            true,
            serde_json::json!({"name": "a-prepared12"}),
        ),
        (Sent::only(["sibling"]), true, serde_json::json!({})),
        (
            Sent::only(Vec::<String>::new()),
            true,
            serde_json::json!({}),
        ),
        (Sent::AllRequestAttributes, false, serde_json::json!({})),
    ] {
        let mut resource = Resource::with_provider("mock", "test.resource", "issued-names", None)
            .with_attribute("name", string("a-prepared12"))
            .with_attribute("other_name", string("b-prepared34"))
            .with_attribute("ordinary", string("non-prefix-value"))
            .with_attribute(
                "sibling",
                Value::Deferred(DeferredValue::Secret(
                    carina_core::resource::SecretPayload::from_observation(string(
                        "secret sibling",
                    )),
                )),
            );
        if has_prefixes {
            resource.prefixes = BTreeMap::from([
                ("name".into(), "a-".into()),
                ("other_name".into(), "b-".into()),
            ]);
        }
        let prepared_prefixes = resource.prefixes.clone();
        let prepared = prepared_write::create_permit(&resource);
        let provider = create_fixture_provider("mock", move |attempt| {
            Box::pin(std::future::ready(Err(attempt
                .pending(PendingToken::new("issued-names-token"), sent.clone(), 1)
                .preserve(ProviderError::internal("create remains in flight")))))
        });
        let boundary = crate::provider_text_fixtures::boundary(Box::new(provider));
        let (create, _cancellation) =
            carina_core::test_utils::prepared_write::dispatch_create_outcome(&boundary, prepared);
        let Err(failure) = ready_for_test(create) else {
            panic!("fixture create must remain in flight");
        };
        let HostCreateFailureKind::InFlight { pending, .. } = failure.into_kind() else {
            panic!("fixture must retain a fresh create continuation");
        };

        let mut unpersisted = ResourceState::new("test.resource", "issued-names", "mock");
        unpersisted.current = CurrentInstance::CreateInFlight {
            pending: pending.clone(),
        };
        let mut selector = Resource::from_id(unpersisted.id().into_inner());
        selector.prefixes.insert("name".into(), "select-".into());
        let projected = StateFile::from_unchecked_resources_for_test(vec![unpersisted]);
        let error = match projected.prefix_reconciliation([&selector], std::iter::empty()) {
            Ok(_) => panic!("a fresh continuation cannot be projected before writeback"),
            Err(error) => error,
        };
        assert_eq!(error.resource_id.as_ref(), &selector.id);
        assert!(matches!(
            error.source,
            ResourceStateEncodingError::StateRowProjection(_)
        ));

        // The row's current desired values cannot replace what the prepared
        // request actually sent.
        resource.set_attr("name", string("a-not-sent"));
        resource.set_attr("other_name", string("b-not-sent"));
        for prefixes in [
            resource.prefixes.clone(),
            BTreeMap::new(),
            BTreeMap::from([
                ("ordinary".into(), "forged-".into()),
                ("sibling".into(), "forged-secret-".into()),
            ]),
        ] {
            // Caller-supplied prefix membership cannot remove issued names or
            // record a non-prefix attribute, even when it is a secret.
            resource.prefixes = prefixes;
            let row = ResourceState::from_in_flight(
                crate::CreateRowResources::new([&resolved(&resource)])
                    .in_flight(&pending)
                    .unwrap(),
                None,
                None,
                None,
                &exact_comparison_context(),
            )
            .unwrap();
            assert_eq!(row.prefixes(), &prepared_prefixes);
            let CurrentInstance::CreateInFlight { pending } = row.current() else {
                panic!("row must retain its create continuation");
            };
            assert!(matches!(pending.issued_names(), IssuedNames::Recorded(_)));
            let encoded = serde_json::to_value(&row).unwrap();
            assert_eq!(encoded["current"]["envelope"]["issued_names"], expected);
            assert!(!encoded.to_string().contains("secret sibling"));
            let reloaded: ResourceState = serde_json::from_value(encoded.clone()).unwrap();
            assert_eq!(serde_json::to_value(reloaded).unwrap(), encoded);
        }
    }
}

#[test]
fn in_flight_create_explicit_matches_applied_after_request_canonicalization() {
    use carina_core::provider::{HostCreateFailureKind, PendingToken, ProviderError};

    let string = |value: &str| Value::Concrete(ConcreteValue::String(value.into()));
    let password = string(&"metadata-fixture".repeat(2));
    let resource = Resource::with_provider("mock", "test.resource", "canonicalized", None)
        .with_attribute("name_prefix", string("generated-"))
        .with_attribute(
            "password",
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(password),
            )),
        );
    // Canonicalization consumes the authored companion, and provider defaults
    // introduce a request-only key. Preparation strips the secret wrapper from
    // the transport while retaining it in the prepared writeback.
    let mut request_resource = resource.clone();
    request_resource.attributes.shift_remove("name_prefix");
    request_resource.set_attr("name", string("generated-name"));
    request_resource.set_attr(
        "tags",
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "provider_default".into(),
            string("enabled"),
        )]))),
    );
    let schema = PatternResourceSchema::new("test.resource")
        .attribute(
            PatternAttributeSchema::optional("name_prefix", PatternAttributeType::string()).build(),
        )
        .attribute(PatternAttributeSchema::required("name", PatternAttributeType::string()).build())
        .attribute(
            PatternAttributeSchema::optional("password", PatternAttributeType::string()).build(),
        )
        .attribute(
            PatternAttributeSchema::optional(
                "tags",
                PatternAttributeType::map(PatternAttributeType::string()),
            )
            .build(),
        )
        .validate()
        .unwrap();
    let prepared = carina_core::replacement::create_permit_for_test(create_request_for_test(
        request_resource,
        schema.clone(),
    ));
    let accepted = AcceptedRequest::from_create_permit_for_test(&prepared);
    assert!(matches!(
        accepted
            .resolved_desired_attributes()
            .values()
            .get("password"),
        Some(Value::Deferred(DeferredValue::Secret(_)))
    ));
    assert!(!matches!(
        prepared.request().resource().attributes.get("password"),
        Some(Value::Deferred(DeferredValue::Secret(_)))
    ));
    let observed: State = State::existing(
        resource.id.clone(),
        prepared.request().resource().attributes.clone(),
    )
    .with_identifier("canonicalized-id");
    let provider = create_fixture_provider("mock", |attempt| {
        Box::pin(std::future::ready(Err(attempt
            .pending(
                PendingToken::new("canonicalized-token"),
                Sent::AllRequestAttributes,
                1,
            )
            .preserve(ProviderError::internal("create remains in flight")))))
    });
    let boundary = crate::provider_text_fixtures::boundary(Box::new(provider));
    let (create, _cancellation) =
        carina_core::test_utils::prepared_write::dispatch_create_outcome(&boundary, prepared);
    let Err(failure) = ready_for_test(create) else {
        panic!("fixture create must remain in flight")
    };
    let HostCreateFailureKind::InFlight { pending, .. } = failure.into_kind() else {
        panic!("fixture must retain a fresh create continuation")
    };
    let resource = resolved(&resource);
    let in_flight = ResourceState::from_in_flight(
        crate::CreateRowResources::new([&resource])
            .in_flight(&pending)
            .unwrap(),
        None,
        Some(schema.as_schema()),
        None,
        &exact_comparison_context(),
    )
    .unwrap();
    let applied = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resource,
        &observed,
        None,
        Some(schema.as_schema()),
        RowBasis::Applied(&accepted),
        None,
    )
    .unwrap();

    let ExplicitFields::Struct { children } = applied.stored_explicit.authored_for_assertion()
    else {
        panic!("applied create must record resource authoring")
    };
    assert!(
        children.contains_key("name_prefix"),
        "applied authoring retains the consumed key"
    );
    assert!(
        children.contains_key("tags"),
        "applied authoring includes the sent provider default"
    );
    assert_eq!(
        in_flight.stored_explicit.authored_for_assertion(),
        applied.stored_explicit.authored_for_assertion()
    );
    assert!(
        applied
            .persisted_attributes()
            .unwrap()
            .redacted_secret_hash("password")
            .is_some(),
        "applied writeback retains the prepared secret shape"
    );

    let CurrentInstance::CreateInFlight { pending } = in_flight.current() else {
        panic!("in-flight row must retain its continuation")
    };
    let InFlightPersistence::Persisted = pending.persistence() else {
        panic!("in-flight row must persist its sent envelope")
    };
    let SentRecord::Persisted(envelope) = pending.sent() else {
        panic!("persisted continuation must retain its sent envelope")
    };
    assert!(
        envelope
            .secrets()
            .get("password")
            .is_some_and(|value| value.secret_hash().is_some()),
        "authored secrecy must survive request canonicalization"
    );
}

#[test]
fn observation_previous_secret_hashes_release_only_equal_public_values() {
    use carina_core::provider::{
        AppliedIdentifier, AppliedState, CreateFailureKind, Observation, PendingToken,
        ProviderError, ReadOutcome,
    };

    // Observations cannot accept an accepted-write authority.
    type ObservationProtection = fn(
        SelectedStateAttributes,
        &ResolvedResource<()>,
        Option<&PersistedAttributes>,
        Option<&FinalDesiredAttributes>,
        Option<&PersistedAttributes>,
        Option<DesiredValueComparison<'_>>,
        &NestedWriteOnlyRecord,
    ) -> Result<SelectedStateAttributes, SerializationError>;
    const _: ObservationProtection = SelectedStateAttributes::protect_observation::<()>;

    let resource = Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
        "computed",
        Value::Concrete(ConcreteValue::String("public".into())),
    );
    let previous_value = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("prior".into()),
            )),
        )),
        None,
    )
    .unwrap();
    let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("computed", previous_value.as_json().clone());
    for (persisted, equal) in [(false, false), (false, true), (true, false), (true, true)] {
        let provider_value = if equal { "public" } else { "provider-current" };
        let identifier = AppliedIdentifier::new("sink-id").unwrap();
        let observed = || {
            AppliedState::new(
                resource.id.clone(),
                identifier.as_str(),
                HashMap::from([(
                    "computed".to_owned(),
                    Value::Concrete(ConcreteValue::String(provider_value.into())),
                )]),
            )
            .unwrap()
        };
        let identified = if persisted {
            let pending = create_attempt_for_test(resource.id.clone())
                .issued(identifier.clone(), Sent::AllRequestAttributes)
                .pending(PendingToken::new("pending"), 1)
                .persist(
                    PersistedAttributes::default(),
                    PersistedAttributes::default(),
                );
            resumed_create_observation_for_test(&resource, pending, observed(), None)
        } else {
            let failure = create_attempt_for_test(resource.id.clone())
                .issued(identifier.clone(), Sent::AllRequestAttributes)
                .identifier_reported(
                    Observation::Read(ReadOutcome::found(observed())),
                    ProviderError::internal("synthetic post-create finishing failure"),
                );
            match dispatched_create_failure_for_test(&resource, failure, None).into_kind() {
                CreateFailureKind::IdentifierReported { identified, .. } => identified,
                _ => panic!("fixture must produce an identifier-reported create"),
            }
        };
        let row = resource_state_from_observation_for_test(
            &resolved(&resource),
            &identified,
            Some(&existing),
            None,
            None,
        )
        .unwrap();
        let stored = row.persisted_attributes().unwrap().get("computed").unwrap();
        assert!(
            stored.secret_hash().is_some() != equal,
            "observation (persisted={persisted}, equal={equal}) releases only equal public values"
        );
        if equal {
            assert!(carina_core::resource::DifferEq::differ_eq(
                &(stored),
                &(Value::Concrete(ConcreteValue::String(provider_value.into())).to_snapshot())
            ));
        } else {
            assert!(
                stored
                    .verify_secret(&Value::Concrete(ConcreteValue::String(
                        provider_value.into()
                    )))
                    .unwrap()
            );
        }
    }
}

#[test]
fn from_provider_state_rehashes_previous_secret_hash_without_desired_secret() {
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};

    let resource = Resource::with_provider("awscc", "db.Instance", "main", None);
    let existing = ResourceState::try_applied("db.Instance", "main", "awscc", "db-old")
        .expect("fixture identifier is non-empty")
        .with_attribute("password", structural_legacy_secret(&"ab".repeat(32)));
    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("db-old".to_string()),
        attributes: [(
            "password".to_string(),
            Value::Concrete(ConcreteValue::String("plain-secret".into())),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        None,
        RowBasis::Imported,
        None,
    )
    .expect("provider state should serialize");
    let stored_json = persisted_json_attribute(
        rs.persisted_attributes()
            .expect("provider row has persisted attributes"),
        "password",
    )
    .expect("password should be stored");
    let stored = structural_secret_digest(&stored_json);

    assert!(stored.starts_with("$argon2id$"), "got {stored}");
    assert!(!stored.contains("plain-secret"));
}

#[test]
fn deposed_encoders_keep_opaque_previous_hash_above_masked_subtree() {
    use carina_core::resource::{ConcreteValue, Resource, SnapshotValue};
    let resource = resolved(&Resource::with_provider(
        "mock",
        "test.Resource",
        "old",
        None,
    ));
    let previous_json = HashMap::from([(
        "password".into(),
        structural_legacy_secret(&"ab".repeat(32)),
    )]);
    let previous = persisted_attributes_from_state_json(&previous_json);
    let opaque = previous.get("password").unwrap();
    let attributes = std::collections::BTreeMap::from([(
        "password".into(),
        SnapshotValue::Concrete(ConcreteValue::Map(IndexMap::from([(
            "nested".into(),
            opaque,
        )]))),
    )]);
    let deposed = DeposedInstance::from_persisted_json(
        DeposedKey::new_unique(),
        "old-id".into(),
        None,
        previous_json,
        StateDestroyDependencies::default(),
    );
    for result in [
        deposed.refreshed_attributes_for_resource_and_schema(&resource, None, &attributes),
        ResourceState::deposed_attributes_without_previous(
            &resource,
            None,
            &attributes,
            Some(&previous),
        ),
    ] {
        let stored = result.expect("an opaque previous hash must cover masked descendants");
        assert!(
            carina_core::resource::DifferEq::differ_eq(
                &(stored.as_persisted().get("password")),
                &(previous.get("password"))
            ),
            "both deposed writeback paths must retain the previous whole hash"
        );
    }
}

#[test]
fn lossy_state_json_rehashes_previous_secret_hash_without_desired_secret() {
    use carina_core::resource::{ConcreteValue, Resource, Value};

    let resource = Resource::with_provider("awscc", "db.Instance", "main", None);
    let attrs: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::from([(
        "password".to_string(),
        Value::Concrete(ConcreteValue::String("plain-secret".into())),
    )]);
    let existing = persisted_attributes_from_state_json(&HashMap::from([(
        "password".to_string(),
        structural_legacy_secret(&"ab".repeat(32)),
    )]));

    let stored = ResourceState::deposed_attributes_without_previous(
        &resolved(&resource),
        None,
        &attrs,
        Some(&existing),
    )
    .expect("deposed attributes must encode");
    let stored = state_json_from_persisted_attributes(stored.as_persisted());
    let password =
        structural_secret_digest(stored.get("password").expect("password remains stored"));

    assert!(password.starts_with("$argon2id$"), "got {password}");
    assert!(!password.contains("plain-secret"));
}

#[test]
fn with_attributes_from_state_reuses_matching_secret_digest() {
    use carina_core::resource::{ConcreteValue, DeferredValue, ResourceId, State, Value};

    let id = ResourceId::with_provider_identity("mock", "test.resource", "stable", None);
    let secret: Value = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String("stable-secret".into()),
        )),
    ));
    let provider_state = State::existing(id, HashMap::from([("comment".to_string(), secret)]));
    let first =
        ResourceState::from_provider_state("test.resource", "stable", "mock", &provider_state)
            .unwrap();
    let first_encoded = persisted_json_attribute(
        first
            .persisted_attributes()
            .expect("first row has persisted attributes"),
        "comment",
    )
    .expect("first encoded secret");

    let second = first
        .into_writable()
        .expect("fixture is not in flight")
        .with_attributes_from_state(&provider_state)
        .unwrap();
    let second_encoded = persisted_json_attribute(
        second
            .persisted_attributes()
            .expect("second row has persisted attributes"),
        "comment",
    )
    .expect("second encoded secret");

    assert_eq!(
        first_encoded, second_encoded,
        "unchanged secret encoding churned"
    );
}

#[test]
fn with_attributes_from_state_keeps_raw_legacy_shaped_text_plain() {
    use carina_core::resource::{ConcreteValue, ResourceId, State, Value};

    let id = ResourceId::with_provider_identity("mock", "test.resource", "plain", None);
    let marker = format!("{LEGACY_SECRET_PREFIX}{}", "ab".repeat(32));
    let provider_state: carina_core::resource::State = State::existing(
        id,
        HashMap::from([(
            "comment".to_string(),
            Value::Concrete(ConcreteValue::String(marker.clone().into())),
        )]),
    );

    let row = ResourceState::from_provider_state("test.resource", "plain", "mock", &provider_state)
        .expect("marker-shaped provider plaintext is ordinary text");
    assert_eq!(
        persisted_json_attribute(
            row.persisted_attributes()
                .expect("provider row has persisted attributes"),
            "comment",
        ),
        Some(serde_json::json!(marker)),
    );
}

#[test]
fn accepted_write_only_keeps_raw_legacy_shaped_text_plain() {
    use carina_core::resource::{ConcreteValue, Resource, State, Value};
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
    };

    let marker = format!("{LEGACY_SECRET_PREFIX}{}", "ab".repeat(32));
    let resource = Resource::with_provider("mock", "test.resource", "plain", None).with_attribute(
        "password",
        Value::Concrete(ConcreteValue::String(marker.clone().into())),
    );
    let schema = ResourceSchema::new("test.resource").attribute(
        AttributeSchema::optional("password", AttributeType::string())
            .write_only()
            .build(),
    );
    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &State::<carina_core::resource::NoPlaceholder>::existing(
            resource.id.clone(),
            HashMap::new(),
        )
        .with_identifier("plain-id"),
        None,
        Some(&schema),
        RowBasis::Applied(&AcceptedRequest::from_create_permit_for_test(
            &prepared_write::create_permit(&resource),
        )),
        None,
    )
    .expect("marker-shaped desired plaintext is ordinary text");
    assert_eq!(
        persisted_json_attribute(
            row.persisted_attributes()
                .expect("provider row has persisted attributes"),
            "password",
        ),
        Some(serde_json::json!(marker)),
    );
}

fn nested_write_only_state_fixture(
    secret: &str,
) -> (carina_core::resource::Resource, ResourceSchema) {
    use carina_core::resource::{ConcreteValue, DeferredValue, Resource, Value};
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
        CompiledStructField as StructField,
    };

    let config = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        (
            "issuer".to_string(),
            Value::Concrete(ConcreteValue::String("https://issuer.example.com".into())),
        ),
        (
            "client_secret".to_string(),
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String(secret.into()),
                )),
            )),
        ),
    ])));
    let resource = Resource::with_provider("mock", "test.Resource", "nested", None)
        .with_attribute("config", config);
    let schema = ResourceSchema::new("test.Resource").attribute(
        AttributeSchema::optional(
            "config",
            AttributeType::struct_(
                "Config",
                vec![
                    StructField::optional("issuer", AttributeType::string()).build(),
                    StructField::optional("client_secret", AttributeType::string())
                        .write_only()
                        .build(),
                ],
            ),
        )
        .build(),
    );
    (resource, schema)
}

fn accepted_list_state_fixture() -> (Resource, ResourceSchema, State) {
    use carina_core::schema::{
        CompiledAttributeSchema as Attr, CompiledAttributeType as Ty, CompiledStructField as Field,
    };
    let entry = |name: &str| {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "public".into(),
            Value::Concrete(ConcreteValue::String(name.into())),
        )])))
    };
    let mut private = entry("a");
    let Value::Concrete(ConcreteValue::Map(fields)) = &mut private else {
        unreachable!()
    };
    fields.insert(
        "client_secret".into(),
        Value::Deferred(carina_core::resource::DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("LIST_ACCEPTANCE_CANARY".into()),
            )),
        )),
    );
    let resource = Resource::with_provider("mock", "test.Resource", "list", None).with_attribute(
        "actions",
        Value::Concrete(ConcreteValue::List(vec![private, entry("b")])),
    );
    let schema = ResourceSchema::new("test.Resource").attribute(
        Attr::optional(
            "actions",
            Ty::list(Ty::struct_(
                "Action",
                vec![
                    Field::optional("public", Ty::string()).build(),
                    Field::optional("client_secret", Ty::string())
                        .write_only()
                        .build(),
                ],
            )),
        )
        .build(),
    );
    let observed = State::existing(
        resource.id.clone(),
        BTreeMap::from([(
            "actions".into(),
            Value::Concrete(ConcreteValue::List(vec![entry("a"), entry("b")])),
        )]),
    )
    .with_identifier("list-id");
    (resource, schema, observed)
}

fn accepted_list_row(
    resource: &Resource,
    schema: &ResourceSchema,
    observed: &State,
) -> ResourceState {
    let accepted = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        resource,
        observed.to_snapshot(),
        &["actions"],
    ));
    resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(resource),
        observed,
        None,
        Some(schema),
        RowBasis::Applied(&accepted),
        None,
    )
    .unwrap()
}

#[test]
fn deposed_accepted_list_row_is_unchanged_by_save_and_load() {
    let (resource, schema, observed) = accepted_list_state_fixture();
    let mut row = accepted_list_row(&resource, &schema, &observed);
    assert!(
        row.persisted_attributes()
            .unwrap()
            .encoded_value("actions")
            .unwrap()
            .as_json()
            .is_array()
    );
    let attributes = row
        .deposed_attributes_from_current_generation(&resolved(&resource), Some(&schema))
        .unwrap();
    row.deposed.push(DeposedInstance::from_persisted_attributes(
        DeposedKey::new_unique(),
        "old-list-id".into(),
        None,
        attributes,
        Default::default(),
    ));
    let mut state = StateFile::new();
    state.upsert_resource(row).unwrap();
    let before = serde_json::to_value(&state).unwrap();
    let reloaded = load_state(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(serde_json::to_value(reloaded).unwrap(), before);
    assert!(before["resources"][0]["deposed"][0]["attributes"]["actions"]["$secret"].is_string());
}

#[test]
fn unaccepted_list_leaf_returned_by_provider_is_masked_before_storage() {
    let (resource, schema, mut observed) = accepted_list_state_fixture();
    let Value::Concrete(ConcreteValue::List(actions)) =
        observed.attributes.get_mut("actions").unwrap()
    else {
        unreachable!()
    };
    let Value::Concrete(ConcreteValue::Map(fields)) = &mut actions[0] else {
        unreachable!()
    };
    fields.insert(
        "client_secret".into(),
        Value::Concrete(ConcreteValue::String("LIST_ACCEPTANCE_CANARY".into())),
    );
    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &observed,
        None,
        Some(&schema),
        RowBasis::Imported,
        None,
    )
    .unwrap();
    assert!(row.nested_write_only().is_empty());
    let encoded = serde_json::to_value(&row).unwrap();
    assert!(encoded["current"]["attributes"]["actions"]["$secret"].is_string());
    assert!(!encoded.to_string().contains("LIST_ACCEPTANCE_CANARY"));
}

#[test]
fn accepted_list_leaf_still_grafts_at_its_desired_index_after_reversed_read() {
    let (resource, schema, mut observed) = accepted_list_state_fixture();
    let previous = accepted_list_row(&resource, &schema, &observed);
    let hash = previous
        .persisted_attributes()
        .unwrap()
        .encoded_value("actions")
        .unwrap()
        .as_json()[0]["client_secret"]
        .clone();
    let Value::Concrete(ConcreteValue::List(actions)) =
        observed.attributes.get_mut("actions").unwrap()
    else {
        unreachable!()
    };
    actions.reverse();
    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &observed,
        Some(&previous),
        Some(&schema),
        RowBasis::Carried,
        None,
    )
    .unwrap();
    assert_eq!(
        row.persisted_attributes()
            .unwrap()
            .encoded_value("actions")
            .unwrap()
            .as_json(),
        &serde_json::json!([
            {"public": "b", "client_secret": hash}, {"public": "a"},
        ])
    );
    assert_eq!(row.nested_write_only(), previous.nested_write_only());
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains("LIST_ACCEPTANCE_CANARY")
    );
}

#[test]
fn nested_write_only_record_lifecycle_hashes_sent_secrets_and_clears_on_remove() {
    use carina_core::resource::State as ProviderState;

    let provider_state =
        |resource: &carina_core::resource::Resource| -> carina_core::resource::State {
            ProviderState::existing(
                resource.id.clone(),
                HashMap::from([(
                    "config".to_string(),
                    Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                        "issuer".to_string(),
                        Value::Concrete(ConcreteValue::String("https://issuer.example.com".into())),
                    )]))),
                )]),
            )
            .with_identifier("resource-id")
        };

    // Add: a sent attribute without prior leaf provenance establishes it.
    let (added_resource, schema) = nested_write_only_state_fixture("add-secret");
    let add = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &added_resource,
        carina_core::resource::SnapshotState::existing(
            added_resource.id.clone(),
            std::collections::BTreeMap::new(),
        ),
        &["config"],
    ));
    let added = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&added_resource),
        &provider_state(&added_resource),
        None,
        Some(&schema),
        RowBasis::Applied(&add),
        None,
    )
    .expect("sent nested write-only attribute records provenance");
    let added_leaves = added
        .nested_write_only()
        .get("config")
        .expect("config provenance exists");
    assert_eq!(added_leaves.len(), 1);
    assert!(
        added_leaves[0]
            .1
            .as_json()
            .get(carina_core::value::PERSISTED_SECRET_KEY)
            .is_some(),
        "nested secret must be stored as an opaque hash"
    );
    assert!(
        !serde_json::to_string(&added)
            .unwrap()
            .contains("add-secret")
    );

    // Prepared replacements arrive at state writeback as a sent key. A new
    // value rotates the recorded hash; repeating that value preserves it.
    let (replaced_resource, _) = nested_write_only_state_fixture("replace-secret");
    let replace = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &replaced_resource,
        carina_core::resource::SnapshotState::existing(
            replaced_resource.id.clone(),
            std::collections::BTreeMap::new(),
        ),
        &["config"],
    ));
    let replaced = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&replaced_resource),
        &provider_state(&replaced_resource),
        Some(&added),
        Some(&schema),
        RowBasis::Applied(&replace),
        None,
    )
    .expect("replace refreshes nested write-only provenance");
    assert_ne!(
        added.nested_write_only().get("config"),
        replaced.nested_write_only().get("config")
    );

    let reassert = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &replaced_resource,
        carina_core::resource::SnapshotState::existing(
            replaced_resource.id.clone(),
            std::collections::BTreeMap::new(),
        ),
        &["config"],
    ));
    let reasserted = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&replaced_resource),
        &provider_state(&replaced_resource),
        Some(&replaced),
        Some(&schema),
        RowBasis::Applied(&reassert),
        None,
    )
    .expect("reassert refreshes nested write-only provenance");
    assert_eq!(
        replaced.nested_write_only().get("config"),
        reasserted.nested_write_only().get("config")
    );

    let removed_resource =
        carina_core::resource::Resource::with_provider("mock", "test.Resource", "nested", None);
    let remove = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &removed_resource,
        provider_state(&replaced_resource).to_snapshot(),
        &["config"],
    ));
    let removed = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&removed_resource),
        &ProviderState::<carina_core::resource::NoPlaceholder>::existing(
            removed_resource.id.clone(),
            HashMap::new(),
        )
        .with_identifier("resource-id"),
        Some(&reasserted),
        Some(&schema),
        RowBasis::Applied(&remove),
        None,
    )
    .expect("remove clears nested write-only provenance");
    assert!(removed.nested_write_only().get("config").is_none());
}

#[test]
fn nested_write_only_record_hashes_leaf_under_secret_wrapped_struct() {
    use carina_core::resource::{ConcreteValue, DeferredValue, Resource, State, Value};
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
        CompiledStructField as StructField,
    };

    let config = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::Map(IndexMap::from([
                (
                    "issuer".to_string(),
                    Value::Concrete(ConcreteValue::String("https://issuer.example.com".into())),
                ),
                (
                    "client_secret".to_string(),
                    Value::Concrete(ConcreteValue::String("wrapped-secret".into())),
                ),
            ])),
        )),
    ));
    let resource = Resource::with_provider("mock", "test.Resource", "nested", None)
        .with_attribute("config", config);
    let schema = ResourceSchema::new("test.Resource").attribute(
        AttributeSchema::optional(
            "config",
            AttributeType::struct_(
                "Config",
                vec![
                    StructField::optional("issuer", AttributeType::string()).build(),
                    StructField::optional("client_secret", AttributeType::string())
                        .write_only()
                        .build(),
                ],
            ),
        )
        .build(),
    );
    let provider_state: carina_core::resource::State = State::existing(
        resource.id.clone(),
        HashMap::from([(
            "config".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "issuer".to_string(),
                Value::Concrete(ConcreteValue::String("https://issuer.example.com".into())),
            )]))),
        )]),
    )
    .with_identifier("resource-id");
    let accepted = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &resource,
        carina_core::resource::SnapshotState::existing(
            resource.id.clone(),
            std::collections::BTreeMap::new(),
        ),
        &["config"],
    ));

    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        Some(&schema),
        RowBasis::Applied(&accepted),
        None,
    )
    .expect("secret-wrapped nested write-only leaf is persistable");

    let leaves = row
        .nested_write_only()
        .get("config")
        .expect("config provenance exists");
    assert_eq!(leaves.len(), 1);
    assert!(
        leaves[0]
            .1
            .as_json()
            .get(carina_core::value::PERSISTED_SECRET_KEY)
            .is_some(),
        "the leaf inherited from a secret wrapper must be hashed"
    );
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains("wrapped-secret")
    );
}

#[test]
fn resumed_persisted_create_records_nested_write_only_sent_values() {
    use carina_core::provider::{
        AppliedIdentifier, AppliedState, PendingToken, PersistedAttributes, Sent,
    };

    let (resource, schema) = nested_write_only_state_fixture("resumed-secret");
    let identifier = AppliedIdentifier::new("resource-id").unwrap();
    let sent_config = PersistedValue::encode_desired_value(
        resource
            .attributes
            .get("config")
            .expect("fixture has a sent config"),
        None,
    )
    .unwrap();
    let sent_secrets = PersistedAttributes::from_persisted_values(HashMap::from([(
        "config".to_string(),
        sent_config,
    )]))
    .unwrap();
    let pending = create_attempt_for_test(resource.id.clone())
        .issued(identifier.clone(), Sent::AllRequestAttributes)
        .pending(PendingToken::new("resume-token"), 1)
        .persist(PersistedAttributes::default(), sent_secrets);
    let observed_state = AppliedState::new(
        resource.id.clone(),
        identifier.as_str(),
        HashMap::from([(
            "config".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "issuer".to_string(),
                Value::Concrete(ConcreteValue::String("https://issuer.example.com".into())),
            )]))),
        )]),
    )
    .unwrap();
    let request_schema = PatternResourceSchema::new("test.Resource")
        .attribute(
            PatternAttributeSchema::optional(
                "config",
                PatternAttributeType::map(PatternAttributeType::string()),
            )
            .build(),
        )
        .validate()
        .unwrap();
    let created = resumed_create_observation_for_test(
        &resource,
        pending,
        observed_state,
        Some(request_schema),
    );

    let row = resource_state_from_observation_for_test(
        &resolved(&resource),
        &created,
        None,
        Some(&schema),
        None,
    )
    .expect("resumed create observation must be persistable");

    let leaves = row
        .nested_write_only()
        .get("config")
        .expect("persisted sent envelope must establish nested provenance");
    assert_eq!(leaves.len(), 1);
    assert!(
        leaves[0]
            .1
            .as_json()
            .get(carina_core::value::PERSISTED_SECRET_KEY)
            .is_some(),
        "the resumed sent secret must remain hashed"
    );
}

#[test]
fn provider_text_partial_create_writeback_preserves_raw_missing_attribute_keys() {
    use carina_core::provider::{
        AppliedIdentifier, AppliedState, HostPartialReadDiagnostic as PartialReadDiagnostic,
        PendingToken, PersistedAttributes, Sent,
    };

    for key in ["computed\x1b[2J".to_string(), "x".repeat(9000)] {
        let resource = Resource::with_provider("mock", "test.Widget", "example", None);
        let identifier = AppliedIdentifier::new("persisted-id").unwrap();
        let pending = create_attempt_for_test(resource.id.clone())
            .issued(identifier.clone(), Sent::AllRequestAttributes)
            .pending(PendingToken::new("persisted-token"), 1)
            .persist(
                PersistedAttributes::default(),
                PersistedAttributes::default(),
            );
        let reason = format!("incomplete {key}");
        let diagnostic = PartialReadDiagnostic::new(
            reason.clone(),
            (vec![key.clone()])
                .try_into()
                .expect("nonempty partial attributes"),
        );
        assert_eq!(diagnostic.raw_reason(), reason);
        assert!(!diagnostic.reason().contains('\x1b'));
        assert!(diagnostic.reason().len() <= carina_core::provider_text::MAX_PROVIDER_TEXT_BYTES);
        let label = diagnostic.missing_attributes()[0].to_string();
        assert!(!label.contains('\x1b'));
        assert!(label.len() <= carina_core::provider_text::MAX_PROVIDER_TEXT_BYTES);
        assert_ne!(label, key);
        let created = resumed_create_observation_for_test(
            &resource,
            pending,
            AppliedState::new(resource.id.clone(), "persisted-id", HashMap::new()).unwrap(),
            None,
        )
        .with_partial_read_for_test(diagnostic);
        let row = resource_state_from_observation_for_test(
            &resolved(&resource),
            &created,
            None,
            None,
            None,
        )
        .unwrap();
        let row: ResourceState =
            serde_json::from_str(&serde_json::to_string(&row).unwrap()).unwrap();
        assert_eq!(
            row.partial_read().unwrap().missing_attributes(),
            &BTreeSet::from([key])
        );
        assert_eq!(
            row.partial_read().unwrap().pending(),
            &PendingReRead::incomplete(reason)
        );
    }
}

#[test]
fn resumed_partial_create_records_exact_missing_attributes() {
    use carina_core::provider::{
        AppliedIdentifier, AppliedState, HostPartialReadDiagnostic as PartialReadDiagnostic,
        PendingToken, PersistedAttributes, Sent, SentRecord,
    };

    let resource = Resource::with_provider("mock", "test.Widget", "example", None).with_attribute(
        "name",
        Value::Concrete(ConcreteValue::String("example".into())),
    );
    let identifier = AppliedIdentifier::new("persisted-id").unwrap();
    let pending = create_attempt_for_test(resource.id.clone())
        .issued(identifier.clone(), Sent::AllRequestAttributes)
        .pending(PendingToken::new("persisted-token"), 1)
        .persist(
            PersistedAttributes::default(),
            PersistedAttributes::default(),
        );
    let observed_state = AppliedState::new(
        resource.id.clone(),
        identifier.as_str(),
        HashMap::from([(
            "arn".to_string(),
            Value::Concrete(ConcreteValue::String("known-arn".into())),
        )]),
    )
    .unwrap();
    let diagnostic = PartialReadDiagnostic::new(
        "read-back remained incomplete".to_string(),
        (vec!["computed".to_string()])
            .try_into()
            .expect("nonempty partial attributes"),
    );
    let created = resumed_create_observation_for_test(&resource, pending, observed_state, None)
        .with_partial_read_for_test(diagnostic);

    let SentRecord::Persisted(envelope) = created.sent() else {
        panic!("resumed partial create must retain its persisted sent envelope")
    };
    assert_eq!(
        envelope.token().expose_for_provider_call(),
        "persisted-token"
    );
    let row =
        resource_state_from_observation_for_test(&resolved(&resource), &created, None, None, None)
            .expect("resumed partial create must be persistable");

    assert_eq!(
        row.identifier().map(AppliedIdentifier::as_str),
        Some("persisted-id")
    );
    assert_eq!(
        row.partial_read(),
        PartialReadMarker::new(
            PendingReRead::incomplete("read-back remained incomplete"),
            BTreeSet::from(["computed".to_string()]),
        )
        .as_ref()
    );
    carina_core::assert_differ_eq!(
        row.persisted_attributes()
            .expect("observed values are persisted")
            .to_values()
            .get("arn"),
        Some(&Value::Concrete(ConcreteValue::String("known-arn".into())))
    );
}

#[test]
fn unobserved_not_found_create_records_identifier_and_partial_read() {
    use carina_core::provider::{
        AppliedIdentifier, HostCreateFailureKind as CreateFailureKind,
        HostCreateObservation as CreateObservation, HostUnobservedReason as UnobservedReason,
        Observation, ProviderError, ReadOutcome, Sent,
    };

    let resource = Resource::with_provider("awscc", "logs.LogGroup", "logs", None).with_attribute(
        "log_group_name",
        Value::Concrete(ConcreteValue::String("application-logs".into())),
    );
    let identifier = AppliedIdentifier::new("application-logs").unwrap();
    let failure = create_attempt_for_test(resource.id.clone())
        .issued(identifier.clone(), Sent::only(Vec::<String>::new()))
        .identifier_reported(
            Observation::Read(ReadOutcome::not_found(resource.id.clone())),
            ProviderError::api_error("create access denied"),
        );
    let identified = match dispatched_create_failure_for_test(&resource, failure, None).into_kind()
    {
        CreateFailureKind::IdentifierReported {
            identified,
            error: _,
        } => identified,
        CreateFailureKind::NoResource(error) => {
            panic!("identifier-bearing failure became not_created: {error}")
        }
        CreateFailureKind::OutcomeUnknown { unknown, error } => panic!(
            "identifier-bearing failure became outcome unknown for {}: {error}",
            unknown.id()
        ),
        CreateFailureKind::InFlight { pending, error } => {
            panic!("identifier-bearing failure remained in flight {pending:?}: {error}")
        }
    };

    match identified.observation() {
        CreateObservation::Observed(state) => {
            panic!("not-found read-back became observed: {state:?}")
        }
        CreateObservation::Unobserved(reason) => match reason {
            UnobservedReason::NotFound => {}
            UnobservedReason::ReadFailed(error) => {
                panic!("not-found read-back became a read failure: {error}")
            }
        },
    }

    let row = resource_state_from_observation_for_test(
        &resolved(&resource),
        &identified,
        None,
        None,
        None,
    )
    .expect("unobserved create must remain persistable");

    assert_eq!(
        row.identifier().map(AppliedIdentifier::as_str),
        Some("application-logs")
    );
    assert_eq!(
        row.partial_read(),
        PartialReadMarker::new(
            PendingReRead::new(ReReadReason::NotFound),
            BTreeSet::from(["log_group_name".to_string()]),
        )
        .as_ref()
    );
}

#[test]
fn unobserved_read_failed_observation_records_identifier_and_provider_error_detail() {
    use carina_core::provider::{
        AppliedIdentifier, HostCreateFailureKind as CreateFailureKind, Observation, ProviderError,
        Sent,
    };

    let resource = Resource::with_provider("awscc", "logs.LogGroup", "logs", None).with_attribute(
        "log_group_name",
        Value::Concrete(ConcreteValue::String("application-logs".into())),
    );
    let identifier = AppliedIdentifier::new("application-logs").unwrap();
    let read_error = ProviderError::api_error("read-back access denied");
    let read_error_display = read_error.clone().into_host_for_test().to_string();
    let failure = create_attempt_for_test(resource.id.clone())
        .issued(identifier, Sent::only(Vec::<String>::new()))
        .identifier_reported(
            Observation::ReadFailed(read_error),
            ProviderError::api_error("create finishing failed"),
        );
    let identified = match dispatched_create_failure_for_test(&resource, failure, None).into_kind()
    {
        CreateFailureKind::IdentifierReported {
            identified,
            error: _,
        } => identified,
        CreateFailureKind::NoResource(error) => {
            panic!("identifier-bearing failure became not_created: {error}")
        }
        CreateFailureKind::OutcomeUnknown { unknown, error } => panic!(
            "identifier-bearing failure became outcome unknown for {}: {error}",
            unknown.id()
        ),
        CreateFailureKind::InFlight { pending, error } => {
            panic!("identifier-bearing failure remained in flight {pending:?}: {error}")
        }
    };

    let row = resource_state_from_observation_for_test(
        &resolved(&resource),
        &identified,
        None,
        None,
        None,
    )
    .expect("read-failed create must remain persistable");

    assert_eq!(
        row.identifier().map(AppliedIdentifier::as_str),
        Some("application-logs")
    );
    assert_eq!(
        row.partial_read().map(PartialReadMarker::pending),
        Some(&PendingReRead::new(ReReadReason::ReadFailed {
            detail: read_error_display.into(),
        }))
    );
}

#[test]
fn identified_create_records_nested_leaf_from_desired_under_ancestor_secret_wrappers() {
    use carina_core::provider::{
        AppliedIdentifier, AppliedState, HostCreateFailureKind as CreateFailureKind, Observation,
        PendingToken, PersistedAttributes, ProviderError, ReadOutcome, Sent,
    };
    use carina_core::resource::{ConcreteValue, DeferredValue, Resource, Value};

    let issuer = || Value::Concrete(ConcreteValue::String("https://issuer.example.com".into()));
    let action = |config| {
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(IndexMap::from([(
                "authenticate_oidc_config".to_string(),
                config,
            )])),
        )]))
    };
    let secret = |value: Value| {
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(value),
        ))
    };

    for (persisted_envelope, wrap_default_actions) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let desired_config = Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("issuer".to_string(), issuer()),
            (
                "client_secret".to_string(),
                Value::Concrete(ConcreteValue::String("accepted-secret".into())),
            ),
        ])));
        let desired_actions = if wrap_default_actions {
            secret(action(desired_config))
        } else {
            action(secret(desired_config))
        };
        let wrapper = if wrap_default_actions {
            "wrapped-actions"
        } else {
            "wrapped-config"
        };
        let identity = match (persisted_envelope, wrap_default_actions) {
            (false, false) => "request-wrapped-config",
            (false, true) => "request-wrapped-actions",
            (true, false) => "persisted-wrapped-config",
            (true, true) => "persisted-wrapped-actions",
        };
        let resource =
            Resource::with_provider("mock", "elasticloadbalancingv2.Listener", identity, None)
                .with_attribute("default_actions", desired_actions);
        let schema = PatternResourceSchema::new("elasticloadbalancingv2.Listener")
            .attribute(
                PatternAttributeSchema::optional(
                    "default_actions",
                    PatternAttributeType::list(PatternAttributeType::struct_(
                        "Action",
                        vec![
                            PatternStructField::optional(
                                "authenticate_oidc_config",
                                PatternAttributeType::struct_(
                                    "AuthenticateOidcConfig",
                                    vec![
                                        PatternStructField::optional(
                                            "issuer",
                                            PatternAttributeType::string(),
                                        )
                                        .build(),
                                        PatternStructField::optional(
                                            "client_secret",
                                            PatternAttributeType::string(),
                                        )
                                        .write_only()
                                        .build(),
                                    ],
                                ),
                            )
                            .build(),
                        ],
                    )),
                )
                .create_only()
                .build(),
            )
            .validate()
            .expect("test schema must be valid");
        let identifier = AppliedIdentifier::new(format!("{identity}-id")).unwrap();
        let observed_actions = action(Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "issuer".to_string(),
            issuer(),
        )]))));
        let observed_state = || {
            AppliedState::new(
                resource.id.clone(),
                identifier.as_str(),
                HashMap::from([("default_actions".to_string(), observed_actions.clone())]),
            )
            .unwrap()
        };
        let identified = if persisted_envelope {
            let sent_actions = PersistedValue::encode_desired_value(
                resource
                    .attributes
                    .get("default_actions")
                    .expect("fixture has sent default actions"),
                None,
            )
            .unwrap();
            let sent_secrets = PersistedAttributes::from_persisted_values(HashMap::from([(
                "default_actions".to_string(),
                sent_actions,
            )]))
            .unwrap();
            let pending = create_attempt_for_test(resource.id.clone())
                .issued(identifier.clone(), Sent::AllRequestAttributes)
                .pending(PendingToken::new(format!("resume-{wrapper}")), 1)
                .persist(PersistedAttributes::default(), sent_secrets);
            resumed_create_observation_for_test(
                &resource,
                pending,
                observed_state(),
                Some(schema.clone()),
            )
        } else {
            let failed = create_attempt_for_test(resource.id.clone())
                .issued(identifier.clone(), Sent::AllRequestAttributes)
                .identifier_reported(
                    Observation::Read(ReadOutcome::found(observed_state())),
                    ProviderError::internal("synthetic post-create finishing failure"),
                );
            match dispatched_create_failure_for_test(&resource, failed, Some(schema.clone()))
                .into_kind()
            {
                CreateFailureKind::IdentifierReported {
                    identified,
                    error: _error,
                } => identified,
                CreateFailureKind::NoResource(error) => {
                    panic!("expected an observed create, got not_created failure: {error}")
                }
                CreateFailureKind::OutcomeUnknown { unknown, error } => panic!(
                    "expected an observed create, got unknown outcome for {}: {error}",
                    unknown.id()
                ),
                CreateFailureKind::InFlight {
                    pending: _pending,
                    error,
                } => panic!("expected an observed create, got in-flight failure: {error}"),
            }
        };

        let row = resource_state_from_observation_for_test(
            &resolved(&resource),
            &identified,
            None,
            Some(schema.as_schema()),
            None,
        )
        .expect("observed create must be persistable");
        let leaves = row
            .nested_write_only()
            .get("default_actions")
            .expect("sent bearing attribute must have a provenance entry");
        assert_eq!(
            leaves.len(),
            1,
            "ancestor secret wrapper must not hide its write-only leaf"
        );
        assert!(
            leaves[0]
                .1
                .as_json()
                .get(carina_core::value::PERSISTED_SECRET_KEY)
                .is_some(),
            "the projected client secret must be hashed"
        );

        let stored = row
            .persisted_attributes()
            .unwrap()
            .encoded_value("default_actions")
            .unwrap()
            .as_json();
        assert_eq!(stored.as_object().unwrap().len(), 1);
        assert!(stored[carina_core::value::PERSISTED_SECRET_KEY].is_string());
        let serialized = serde_json::to_string(&row).unwrap();
        assert!(!serialized.contains("accepted-secret"));
        assert!(!serialized.contains("https://issuer.example.com"));
    }
}

#[test]
fn lossy_state_json_preserves_hydrated_secret_hash_without_double_hashing() {
    use carina_core::resource::Resource;

    let resource = Resource::with_provider("awscc", "db.Instance", "main", None);
    let previous = structural_legacy_secret(&"ab".repeat(32));
    let existing = persisted_attributes_from_state_json(&HashMap::from([(
        "password".to_string(),
        previous.clone(),
    )]));
    let upgraded = existing
        .encoded_value("password")
        .expect("legacy state marker is upgraded")
        .clone();
    let attrs = std::collections::BTreeMap::from([(
        "password".to_string(),
        existing
            .get("password")
            .expect("structural secret decodes to a typed value"),
    )]);

    let stored = ResourceState::deposed_attributes_without_previous(
        &resolved(&resource),
        None,
        &attrs,
        Some(&existing),
    )
    .expect("deposed attributes must encode");

    let stored = state_json_from_persisted_attributes(stored.as_persisted());
    assert_eq!(stored.get("password"), Some(upgraded.as_json()));
}

const LIST_RELEASE_SECRET: &str = "LIST_RELEASE_SECRET_4469_CANARY";
const LIST_RELEASE_SCALAR: &str = "LIST_RELEASE_SCALAR_4469_CANARY";

fn list_release_text(value: &str) -> Value {
    Value::Concrete(ConcreteValue::String(value.into()))
}

fn list_release_secret(value: &str) -> Value {
    Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(list_release_text(value)),
    ))
}

fn list_release_hash(value: &str) -> serde_json::Value {
    PersistedValue::encode_desired_value(&list_release_secret(value), None)
        .unwrap()
        .as_json()
        .clone()
}

fn list_release_legacy_row(attribute: &str, value: serde_json::Value) -> ResourceState {
    let mut row = serde_json::to_value(
        ResourceState::try_applied("test.resource", "sink", "mock", "sink-id").unwrap(),
    )
    .unwrap();
    row["current"]["attributes"][attribute] = value;
    let mut document = serde_json::to_value(StateFile::new()).unwrap();
    document["resources"] = serde_json::json!([row]);
    load_state(&document.to_string()).unwrap().resources()[0].clone()
}

fn list_release_accepted_update(
    resource: &Resource,
    observed: &State,
    schema: &carina_core::schema::ValidatedResourceSchema,
    changed: &[&str],
) -> AcceptedRequest {
    let mut schemas = SchemaRegistry::new();
    schemas.insert("mock", schema.clone());
    AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit_with_schemas(
        resource,
        observed.to_snapshot(),
        changed,
        &schemas,
    ))
}

fn list_release_writeback(
    resource: &Resource,
    observed: &State,
    previous: &ResourceState,
    schema: &carina_core::schema::ValidatedResourceSchema,
    basis: RowBasis<'_>,
) -> ResourceState {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(&resource.id.provider, schema.clone());
    let resolved = ResolvedResource::resolve_raw_fixture(resource.clone(), &schemas)
        .expect("fixture graph resolves with schema");
    resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved,
        observed,
        Some(previous),
        Some(schema.as_schema()),
        basis,
        None,
    )
    .unwrap()
}

fn list_release_actions_schema() -> carina_core::schema::ValidatedResourceSchema {
    PatternResourceSchema::new("test.resource")
        .attribute(
            PatternAttributeSchema::optional(
                "actions",
                PatternAttributeType::list(PatternAttributeType::struct_(
                    "Action",
                    vec![
                        PatternStructField::required("order", PatternAttributeType::int()).build(),
                        PatternStructField::required("type", PatternAttributeType::string())
                            .build(),
                        PatternStructField::optional("target", PatternAttributeType::string())
                            .build(),
                        PatternStructField::optional(
                            "oidc",
                            PatternAttributeType::struct_(
                                "Oidc",
                                vec![
                                    PatternStructField::required(
                                        "issuer",
                                        PatternAttributeType::string(),
                                    )
                                    .build(),
                                    PatternStructField::optional(
                                        "scope",
                                        PatternAttributeType::string(),
                                    )
                                    .build(),
                                    PatternStructField::optional(
                                        "client_secret",
                                        PatternAttributeType::string(),
                                    )
                                    .write_only()
                                    .build(),
                                ],
                            ),
                        )
                        .build(),
                    ],
                )),
            )
            .build(),
        )
        .validate()
        .unwrap()
}

fn list_release_actions(oidc: IndexMap<String, Value>, target: &str) -> Value {
    Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
        ConcreteValue::Map(IndexMap::from([
            ("order".into(), Value::Concrete(ConcreteValue::Int(1))),
            ("type".into(), list_release_text("oidc")),
            ("target".into(), list_release_text(target)),
            ("oidc".into(), Value::Concrete(ConcreteValue::Map(oidc))),
        ])),
    )]))
}

#[test]
fn whole_list_hash_survives_accepted_update_returning_dropped_secret_field() {
    let schema = list_release_actions_schema();
    let previous = list_release_legacy_row(
        "actions",
        serde_json::json!([{
            "order": 1, "type": "oidc", "target": "before",
            "oidc": {"issuer": "public", "scope": list_release_hash(LIST_RELEASE_SECRET)},
        }]),
    );
    assert!(
        previous
            .persisted_attributes()
            .unwrap()
            .get("actions")
            .unwrap()
            .secret_hash()
            .is_some()
    );
    let desired = list_release_actions(
        IndexMap::from([("issuer".into(), list_release_text("public"))]),
        "after",
    );
    let resource = Resource::with_provider("mock", "test.resource", "sink", None)
        .with_attribute("actions", desired);
    let provider = list_release_actions(
        IndexMap::from([
            ("issuer".into(), list_release_text("public")),
            ("scope".into(), list_release_text(LIST_RELEASE_SECRET)),
        ]),
        "after",
    );
    let observed = State::existing(
        resource.id.clone(),
        HashMap::from([("actions".into(), provider)]),
    )
    .with_identifier("sink-id");
    let request = list_release_accepted_update(&resource, &observed, &schema, &["actions"]);
    let row = list_release_writeback(
        &resource,
        &observed,
        &previous,
        &schema,
        RowBasis::Applied(&request),
    );
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains(LIST_RELEASE_SECRET)
    );
    assert!(
        row.persisted_attributes()
            .unwrap()
            .get("actions")
            .unwrap()
            .secret_hash()
            .is_some()
    );
}

fn list_release_config_schema(struct_root: bool) -> carina_core::schema::ValidatedResourceSchema {
    let entries = PatternAttributeType::list(PatternAttributeType::struct_(
        "Entry",
        vec![PatternStructField::required("target", PatternAttributeType::string()).build()],
    ));
    let config = if struct_root {
        PatternAttributeType::struct_(
            "Config",
            vec![
                PatternStructField::required("scalar", PatternAttributeType::string()).build(),
                PatternStructField::required("entries", entries).build(),
            ],
        )
    } else {
        PatternAttributeType::map(PatternAttributeType::union(vec![
            PatternAttributeType::string(),
            entries,
        ]))
    };
    PatternResourceSchema::new("test.resource")
        .attribute(PatternAttributeSchema::optional("config", config).build())
        .attribute(
            PatternAttributeSchema::optional("comment", PatternAttributeType::string()).build(),
        )
        .validate()
        .unwrap()
}

fn list_release_config(scalar: Value, target: &str) -> Value {
    Value::Concrete(ConcreteValue::Map(IndexMap::from([
        ("scalar".into(), scalar),
        (
            "entries".into(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(IndexMap::from([(
                    "target".into(),
                    list_release_text(target),
                )])),
            )])),
        ),
    ])))
}

#[test]
fn different_list_stays_protected_while_accepted_scalar_is_released() {
    for struct_root in [false, true] {
        let schema = list_release_config_schema(struct_root);
        let previous = list_release_legacy_row(
            "config",
            serde_json::json!({
                "scalar": list_release_hash(LIST_RELEASE_SCALAR),
                "entries": [{"target": list_release_hash(LIST_RELEASE_SECRET)}],
            }),
        );
        let resource = Resource::with_provider("mock", "test.resource", "sink", None)
            .with_attribute(
                "config",
                list_release_config(list_release_text("scalar-request"), "wanted"),
            );
        let observed = State::existing(
            resource.id.clone(),
            HashMap::from([(
                "config".into(),
                list_release_config(list_release_text("scalar-provider"), LIST_RELEASE_SECRET),
            )]),
        )
        .with_identifier("sink-id");
        let request = list_release_accepted_update(&resource, &observed, &schema, &["config"]);
        let row = list_release_writeback(
            &resource,
            &observed,
            &previous,
            &schema,
            RowBasis::Applied(&request),
        );
        let value = row
            .persisted_attributes()
            .unwrap()
            .encoded_value("config")
            .unwrap()
            .as_json();
        assert_eq!(value["scalar"], "scalar-provider");
        assert!(
            value["entries"]["$secret"].is_string(),
            "struct={struct_root}"
        );
        assert!(
            !serde_json::to_string(&row)
                .unwrap()
                .contains(LIST_RELEASE_SECRET)
        );
        assert!(
            !serde_json::to_string(&row)
                .unwrap()
                .contains(LIST_RELEASE_SCALAR)
        );
    }
}

#[test]
fn equal_list_releases_beside_desired_secret_scalar() {
    for struct_root in [false, true] {
        let schema = list_release_config_schema(struct_root);
        let previous = list_release_legacy_row(
            "config",
            serde_json::json!({
                "scalar": list_release_hash(LIST_RELEASE_SCALAR),
                "entries": [{"target": list_release_hash(LIST_RELEASE_SECRET)}],
            }),
        );
        let resource = Resource::with_provider("mock", "test.resource", "sink", None)
            .with_attribute(
                "config",
                list_release_config(list_release_secret(LIST_RELEASE_SCALAR), "public"),
            );
        let observed = State::existing(
            resource.id.clone(),
            HashMap::from([(
                "config".into(),
                list_release_config(list_release_text(LIST_RELEASE_SCALAR), "public"),
            )]),
        )
        .with_identifier("sink-id");
        let request = list_release_accepted_update(&resource, &observed, &schema, &["config"]);
        for (label, basis) in [
            ("applied", RowBasis::Applied(&request)),
            ("carried", RowBasis::Carried),
        ] {
            let row = list_release_writeback(&resource, &observed, &previous, &schema, basis);
            let value = row
                .persisted_attributes()
                .unwrap()
                .encoded_value("config")
                .unwrap()
                .as_json();
            assert!(value["scalar"]["$secret"].is_string());
            assert_eq!(
                value["entries"],
                serde_json::json!([{"target": "public"}]),
                "{label}: struct={struct_root}"
            );
            assert!(
                !serde_json::to_string(&row)
                    .unwrap()
                    .contains(LIST_RELEASE_SCALAR)
            );
            assert!(
                !serde_json::to_string(&row)
                    .unwrap()
                    .contains(LIST_RELEASE_SECRET)
            );
        }
    }
}

#[test]
fn whole_list_hash_survives_provider_plaintext_in_unconfigured_write_only_field() {
    let schema = list_release_actions_schema();
    let previous = list_release_legacy_row(
        "actions",
        serde_json::json!([{
            "order": 1, "type": "oidc", "target": "public",
            "oidc": {"issuer": "public", "client_secret": list_release_hash(LIST_RELEASE_SECRET)},
        }]),
    );
    assert!(previous.nested_write_only().is_empty());
    let resource = Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
        "actions",
        list_release_actions(
            IndexMap::from([("issuer".into(), list_release_text("public"))]),
            "public",
        ),
    );
    let provider = list_release_actions(
        IndexMap::from([
            ("issuer".into(), list_release_text("public")),
            (
                "client_secret".into(),
                list_release_text(LIST_RELEASE_SECRET),
            ),
        ]),
        "public",
    );
    let observed = State::existing(
        resource.id.clone(),
        HashMap::from([("actions".into(), provider)]),
    )
    .with_identifier("sink-id");
    let request = list_release_accepted_update(&resource, &observed, &schema, &["actions"]);
    let row = list_release_writeback(
        &resource,
        &observed,
        &previous,
        &schema,
        RowBasis::Applied(&request),
    );
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains(LIST_RELEASE_SECRET)
    );
    assert!(
        row.persisted_attributes()
            .unwrap()
            .get("actions")
            .unwrap()
            .secret_hash()
            .is_some()
    );
    assert!(
        row.nested_write_only()
            .get("actions")
            .is_none_or(|leaves| leaves.is_empty())
    );
}

#[test]
fn whole_list_hash_survives_unsent_ignored_attribute_update() {
    let schema = list_release_config_schema(true);
    let previous = list_release_legacy_row(
        "config",
        serde_json::json!({
            "scalar": "before", "entries": [{"target": list_release_hash(LIST_RELEASE_SECRET)}],
        }),
    );
    let mut resource = Resource::with_provider("mock", "test.resource", "sink", None)
        .with_attribute(
            "config",
            list_release_config(list_release_text("wanted"), "wanted"),
        )
        .with_attribute("comment", list_release_text("after"));
    resource.directives.ignore_changes = vec![
        serde_json::from_value(serde_json::json!({
            "segments": [{"kind": "attribute", "value": "config"}],
        }))
        .unwrap(),
    ];
    let observed = State::existing(
        resource.id.clone(),
        HashMap::from([
            (
                "config".into(),
                list_release_config(list_release_text("before"), LIST_RELEASE_SECRET),
            ),
            ("comment".into(), list_release_text("after")),
        ]),
    )
    .with_identifier("sink-id");
    let request = list_release_accepted_update(&resource, &observed, &schema, &["comment"]);
    let AcceptedRequestKind::Update { sent, .. } = request.kind() else {
        panic!("expected accepted update");
    };
    assert_eq!(
        sent.keys().map(String::as_str).collect::<Vec<_>>(),
        ["comment"]
    );
    let row = list_release_writeback(
        &resource,
        &observed,
        &previous,
        &schema,
        RowBasis::Applied(&request),
    );
    let value = row
        .persisted_attributes()
        .unwrap()
        .encoded_value("config")
        .unwrap()
        .as_json();
    assert!(value["entries"]["$secret"].is_string());
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains(LIST_RELEASE_SECRET)
    );
}

#[test]
fn whole_list_hash_survives_update_with_grafted_list_content() {
    let schema = list_release_config_schema(true);
    let previous = list_release_legacy_row(
        "config",
        serde_json::json!({
            "scalar": "before", "entries": [{"target": list_release_hash(LIST_RELEASE_SECRET)}],
        }),
    );
    let mut resource = Resource::with_provider("mock", "test.resource", "sink", None)
        .with_attribute(
            "config",
            list_release_config(list_release_text("after"), "wanted"),
        );
    resource.directives.ignore_changes = vec![
        serde_json::from_value(serde_json::json!({
            "segments": [
                {"kind": "attribute", "value": "config"},
                {"kind": "attribute", "value": "entries"},
            ],
        }))
        .unwrap(),
    ];
    let observed = State::existing(
        resource.id.clone(),
        HashMap::from([(
            "config".into(),
            list_release_config(list_release_text("after"), LIST_RELEASE_SECRET),
        )]),
    )
    .with_identifier("sink-id");
    let request = list_release_accepted_update(&resource, &observed, &schema, &["config"]);
    let AcceptedRequestKind::Update { sent, .. } = request.kind() else {
        panic!("expected accepted update");
    };
    assert_eq!(
        sent["config"].grafted_leaves(),
        &[LeafPath::from_segments([
            carina_core::schema::LeafPathSegment::StructField("entries".into()),
        ])]
    );
    let row = list_release_writeback(
        &resource,
        &observed,
        &previous,
        &schema,
        RowBasis::Applied(&request),
    );
    let value = row
        .persisted_attributes()
        .unwrap()
        .encoded_value("config")
        .unwrap()
        .as_json();
    assert_eq!(value["scalar"], "after");
    assert!(value["entries"]["$secret"].is_string());
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains(LIST_RELEASE_SECRET)
    );
}

#[test]
fn protected_list_uses_only_the_request_that_sent_it_or_the_final_witness() {
    let schema = list_release_config_schema(true);
    let previous = list_release_legacy_row(
        "config",
        serde_json::json!({
            "scalar": "stable", "entries": [{"target": list_release_hash(LIST_RELEASE_SECRET)}],
        }),
    );
    let planned = Resource::with_provider("mock", "test.resource", "sink", None)
        .with_attribute(
            "config",
            list_release_config(list_release_text("stable"), "plan"),
        )
        .with_attribute("comment", list_release_text("after"));
    let request_resource = Resource::with_provider("mock", "test.resource", "sink", None)
        .with_attribute(
            "config",
            list_release_config(list_release_text("stable"), "apply"),
        )
        .with_attribute("comment", list_release_text("after"));
    let observed = State::existing(
        planned.id.clone(),
        HashMap::from([
            (
                "config".into(),
                list_release_config(list_release_text("stable"), "apply"),
            ),
            ("comment".into(), list_release_text("after")),
        ]),
    )
    .with_identifier("sink-id");
    let sent = list_release_accepted_update(&request_resource, &observed, &schema, &["config"]);
    let unsent = list_release_accepted_update(&request_resource, &observed, &schema, &["comment"]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert("mock", schema.clone());
    let created = AcceptedRequest::from_create_permit_for_test(
        &prepared_write::create_permit_with_schemas(&request_resource, &schemas),
    );
    let final_desired =
        FinalDesiredValues::for_test([(planned.id.clone(), planned.attributes.clone())]);
    for (label, basis, witness, released) in [
        (
            "sent update",
            RowBasis::Applied(&sent),
            Some(&final_desired),
            true,
        ),
        (
            "sent without final witness",
            RowBasis::Applied(&sent),
            None,
            true,
        ),
        (
            "create",
            RowBasis::Applied(&created),
            Some(&final_desired),
            true,
        ),
        (
            "unsent update",
            RowBasis::Applied(&unsent),
            Some(&final_desired),
            false,
        ),
        ("carried", RowBasis::Carried, Some(&final_desired), false),
        ("imported", RowBasis::Imported, Some(&final_desired), false),
        ("no witness", RowBasis::Carried, None, false),
    ] {
        let row = ResourceState::from_provider_state_with_final_desired(
            &resolved(&planned),
            &observed,
            Some(&previous),
            Some(schema.as_schema()),
            basis,
            witness,
            None,
            &exact_comparison_context(),
        )
        .unwrap();
        let value = row
            .persisted_attributes()
            .unwrap()
            .encoded_value("config")
            .unwrap()
            .as_json();
        assert_eq!(value["entries"].is_array(), released, "{label}");
        assert_eq!(
            value["entries"]["$secret"].is_string(),
            !released,
            "{label}"
        );
        assert_eq!(value["scalar"], "stable");
        assert!(
            !serde_json::to_string(&row)
                .unwrap()
                .contains(LIST_RELEASE_SECRET)
        );
    }
}

#[test]
fn equal_protected_list_releases_beside_a_grafted_scalar_hash() {
    let schema = list_release_config_schema(true);
    let previous = list_release_legacy_row(
        "config",
        serde_json::json!({
            "scalar": list_release_hash(LIST_RELEASE_SCALAR),
            "entries": [{"target": list_release_hash(LIST_RELEASE_SECRET)}],
        }),
    );
    let mut resource = Resource::with_provider("mock", "test.resource", "sink", None)
        .with_attribute(
            "config",
            list_release_config(list_release_text("wanted"), "public"),
        );
    resource.directives.ignore_changes = vec![
        serde_json::from_value(serde_json::json!({
            "segments": [
                {"kind": "attribute", "value": "config"},
                {"kind": "attribute", "value": "scalar"},
            ],
        }))
        .unwrap(),
    ];
    let observed = State::existing(
        resource.id.clone(),
        HashMap::from([(
            "config".into(),
            list_release_config(list_release_text(LIST_RELEASE_SCALAR), "public"),
        )]),
    )
    .with_identifier("sink-id");
    let request = list_release_accepted_update(&resource, &observed, &schema, &["config"]);
    let AcceptedRequestKind::Update { sent, .. } = request.kind() else {
        panic!("expected accepted update");
    };
    assert_eq!(
        sent["config"].grafted_leaves(),
        &[LeafPath::from_segments([
            carina_core::schema::LeafPathSegment::StructField("scalar".into()),
        ])]
    );
    let row = list_release_writeback(
        &resource,
        &observed,
        &previous,
        &schema,
        RowBasis::Applied(&request),
    );
    let value = row
        .persisted_attributes()
        .unwrap()
        .encoded_value("config")
        .unwrap()
        .as_json();
    assert!(value["scalar"]["$secret"].is_string());
    assert_eq!(value["entries"], serde_json::json!([{"target": "public"}]));
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains(LIST_RELEASE_SCALAR)
    );
}

#[test]
fn provider_default_write_only_plaintext_cannot_release_a_protected_list() {
    let schema = PatternResourceSchema::new("test.resource")
        .attribute(
            PatternAttributeSchema::optional(
                "actions",
                PatternAttributeType::list(PatternAttributeType::struct_(
                    "Action",
                    vec![
                        PatternStructField::required("target", PatternAttributeType::string())
                            .build(),
                        PatternStructField::optional("token", PatternAttributeType::bool())
                            .write_only()
                            .build(),
                    ],
                )),
            )
            .build(),
        )
        .validate()
        .unwrap();
    let previous = list_release_legacy_row(
        "actions",
        serde_json::json!([
            {"target": list_release_hash(LIST_RELEASE_SECRET)},
        ]),
    );
    let action = |token| {
        let mut fields = IndexMap::from([("target".into(), list_release_text("public"))]);
        if token {
            fields.insert("token".into(), Value::Concrete(ConcreteValue::Bool(false)));
        }
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(fields),
        )]))
    };
    let resource = Resource::with_provider("mock", "test.resource", "sink", None)
        .with_attribute("actions", action(false));
    let observed = State::existing(
        resource.id.clone(),
        HashMap::from([("actions".into(), action(true))]),
    )
    .with_identifier("sink-id");
    let request = list_release_accepted_update(&resource, &observed, &schema, &["actions"]);
    let row = list_release_writeback(
        &resource,
        &observed,
        &previous,
        &schema,
        RowBasis::Applied(&request),
    );
    assert!(
        row.persisted_attributes()
            .unwrap()
            .get("actions")
            .unwrap()
            .secret_hash()
            .is_some()
    );
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains(LIST_RELEASE_SECRET)
    );
}

#[test]
fn protected_list_release_needs_configuration_evidence_for_provider_absence() {
    let schema = PatternResourceSchema::new("test.resource")
        .attribute(
            PatternAttributeSchema::optional(
                "actions",
                PatternAttributeType::list(PatternAttributeType::struct_(
                    "Action",
                    vec![
                        PatternStructField::optional("token", PatternAttributeType::string())
                            .write_only()
                            .build(),
                    ],
                )),
            )
            .build(),
        )
        .validate()
        .unwrap();
    let previous = PersistedAttributes::from_persisted_values([(
        "actions".to_owned(),
        PersistedValue::encode_desired_value(&list_release_secret(LIST_RELEASE_SECRET), None)
            .unwrap(),
    )])
    .unwrap();
    let desired = FinalDesiredAttributes::for_test(IndexMap::from([(
        "actions".to_owned(),
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(IndexMap::from([(
                "token".to_owned(),
                list_release_text("configured"),
            )])),
        )])),
    )]));
    let absent = FinalDesiredAttributes::for_test(IndexMap::new());
    for (authority, expected) in [
        (
            PreviousSecretHashAuthority::MatchingFinalDesiredValue {
                previous: &previous,
                desired: &desired,
            },
            PreviousSecretHashDecision::Release,
        ),
        (
            PreviousSecretHashAuthority::MatchingFinalDesiredValue {
                previous: &previous,
                desired: &absent,
            },
            PreviousSecretHashDecision::Protect,
        ),
        (
            PreviousSecretHashAuthority::AllPreviouslyHashedKeys(&previous),
            PreviousSecretHashDecision::Protect,
        ),
    ] {
        assert_eq!(
            SelectedStateAttributes::decide_previous_secret_hash(
                &authority,
                "actions",
                PreviousSecretHashInput::ProviderValue(None),
                Some(desired_value_comparison_for_test(Some(schema.as_schema()))),
            ),
            expected
        );
    }
}

#[test]
fn protected_list_hash_survives_missing_provider_value() {
    let schema = list_release_actions_schema();
    let previous = list_release_legacy_row(
        "actions",
        serde_json::json!([{
            "order": 1, "type": "oidc", "target": "public",
            "oidc": {"issuer": list_release_hash(LIST_RELEASE_SECRET)},
        }]),
    );
    let resource = Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
        "actions",
        list_release_actions(
            IndexMap::from([("issuer".into(), list_release_text("public"))]),
            "public",
        ),
    );
    let observed: State =
        State::existing(resource.id.clone(), HashMap::new()).with_identifier("sink-id");
    let request = list_release_accepted_update(&resource, &observed, &schema, &["actions"]);
    let row = list_release_writeback(
        &resource,
        &observed,
        &previous,
        &schema,
        RowBasis::Applied(&request),
    );
    assert!(
        row.persisted_attributes()
            .unwrap()
            .get("actions")
            .unwrap()
            .secret_hash()
            .is_some()
    );
    assert!(
        !serde_json::to_string(&row)
            .unwrap()
            .contains(LIST_RELEASE_SECRET)
    );
}

#[test]
fn from_provider_state_imported_demotion_releases_only_equal_public_value() {
    let resource = Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
        "computed",
        Value::Concrete(ConcreteValue::String("public".into())),
    );
    let old = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String("prior".into()),
        )),
    ));
    let previous_value = PersistedValue::encode_desired_value(&old, None).unwrap();
    let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("computed", previous_value.as_json().clone());
    for equal in [false, true] {
        let material = if equal { "public" } else { "provider-current" };
        let provider: State = State::existing(
            resource.id.clone(),
            HashMap::from([(
                "computed".into(),
                Value::Concrete(ConcreteValue::String(material.into())),
            )]),
        )
        .with_identifier("sink-id");
        let imported = resource_state_from_provider_state_for_resource_and_schema_for_test(
            &resolved(&resource),
            &provider,
            Some(&existing),
            None,
            RowBasis::Imported,
            None,
        )
        .unwrap();
        let stored = imported
            .persisted_attributes()
            .unwrap()
            .get("computed")
            .unwrap();
        assert!(
            stored.secret_hash().is_some() != equal,
            "Imported releases iff the public value is equal"
        );
        if equal {
            assert!(carina_core::resource::DifferEq::differ_eq(
                &(stored),
                &(Value::Concrete(ConcreteValue::String(material.into())).to_snapshot())
            ));
        } else {
            assert!(
                stored
                    .verify_secret(&Value::Concrete(ConcreteValue::String(material.into())))
                    .unwrap()
            );
        }
        let request = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
            &resource,
            carina_core::resource::SnapshotState::existing(
                resource.id.clone(),
                std::collections::BTreeMap::new(),
            ),
            &["computed"],
        ));
        let applied = resource_state_from_provider_state_for_resource_and_schema_for_test(
            &resolved(&resource),
            &provider,
            Some(&imported),
            None,
            RowBasis::Applied(&request),
            None,
        )
        .unwrap();
        assert!(
            carina_core::resource::DifferEq::differ_eq(
                &(applied
                    .persisted_attributes()
                    .unwrap()
                    .get("computed")
                    .unwrap()),
                &(Value::Concrete(ConcreteValue::String(material.into())).to_snapshot())
            ),
            "accepted public writes release even a different provider value"
        );
    }
}

#[test]
fn write_only_secret_to_plain_demotion_merges_plain_desired_value() {
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
    };

    let resource = Resource::with_provider("awscc", "db.Instance", "main", None).with_attribute(
        "password",
        Value::Concrete(ConcreteValue::String("plain-secret".into())),
    );
    let mut existing = ResourceState::try_applied("db.Instance", "main", "awscc", "db-old")
        .expect("fixture identifier is non-empty")
        .with_attribute("password", structural_legacy_secret(&"ab".repeat(32)));
    existing.set_write_only_attributes_for_test(vec!["password".to_string()]);
    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("db-old".to_string()),
        attributes: std::collections::BTreeMap::new(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let schema = ResourceSchema::new("db.Instance").attribute(
        AttributeSchema::optional("password", AttributeType::string())
            .write_only()
            .build(),
    );
    let request = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &resource,
        carina_core::resource::SnapshotState::existing(
            resource.id.clone(),
            std::collections::BTreeMap::new(),
        ),
        &["password"],
    ));
    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        Some(&existing),
        Some(&schema),
        RowBasis::Applied(&request),
        None,
    )
    .expect("provider state should serialize");

    assert_eq!(
        persisted_json_attribute(
            rs.persisted_attributes()
                .expect("provider row has persisted attributes"),
            "password",
        ),
        Some(serde_json::json!("plain-secret"))
    );
    assert_eq!(rs.write_only_attributes(), ["password"]);
}

#[test]
fn accepted_update_keeps_unsent_write_only_value_with_request_only_key() {
    use carina_core::resource::{ConcreteValue, Resource, State as ProviderState, Value};
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
    };

    let resource = Resource::with_provider("mock", "test.Resource", "main", None).with_attribute(
        "password",
        Value::Concrete(ConcreteValue::String("old".into())),
    );
    let mut existing = ResourceState::try_applied("test.Resource", "main", "mock", "resource-id")
        .expect("fixture identifier is non-empty")
        .with_attribute("password", serde_json::json!("old"));
    existing.set_write_only_attributes_for_test(vec!["password".to_string()]);
    let schema = ResourceSchema::new("test.Resource").attribute(
        AttributeSchema::optional("password", AttributeType::string())
            .write_only()
            .build(),
    );
    let request_resource = resource.clone().with_attribute(
        "apply_time_normalized_key",
        Value::Concrete(ConcreteValue::Bool(true)),
    );
    let request = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &request_resource,
        SnapshotState::existing(resource.id.clone(), BTreeMap::new()),
        &["apply_time_normalized_key"],
    ));

    let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &ProviderState::<carina_core::resource::NoPlaceholder>::existing(
            resource.id.clone(),
            HashMap::new(),
        )
        .with_identifier("resource-id"),
        Some(&existing),
        Some(&schema),
        RowBasis::Applied(&request),
        None,
    )
    .expect("non-write-only normalized patch keys must not fail state writeback");

    assert_eq!(
        persisted_json_attribute(
            row.persisted_attributes()
                .expect("row has persisted attributes"),
            "password",
        ),
        Some(serde_json::json!("old"))
    );
}

#[test]
fn orphan_refresh_without_schema_carries_recorded_write_only_value() {
    use carina_core::resource::{ResourceId, State as ProviderState};

    let id = ResourceId::with_provider_identity("mock", "test.Resource", "orphan", None);
    let mut existing = ResourceState::try_applied("test.Resource", "orphan", "mock", "resource-id")
        .expect("fixture identifier is non-empty")
        .with_attribute("password", serde_json::json!("old"));
    existing.set_write_only_attributes_for_test(vec!["password".to_string()]);
    let fresh: carina_core::resource::State =
        ProviderState::existing(id, HashMap::new()).with_identifier("resource-id");

    let refreshed = existing
        .refreshable()
        .expect("applied row can refresh")
        .refreshed_from_provider_state(&fresh, None)
        .expect("schema-less orphan refresh should write state");

    assert_eq!(
        persisted_json_attribute(
            refreshed
                .persisted_attributes()
                .expect("refreshed row has attributes"),
            "password",
        ),
        Some(serde_json::json!("old"))
    );
    assert_eq!(refreshed.write_only_attributes(), ["password"]);
}

#[test]
fn orphan_refresh_drops_provider_echoed_write_only_value_absent_from_previous() {
    use carina_core::resource::{ConcreteValue, ResourceId, State as ProviderState, Value};
    use carina_core::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
        CompiledResourceSchema as ResourceSchema,
    };

    let id = ResourceId::with_provider_identity("mock", "test.Resource", "orphan", None);
    let existing = ResourceState::try_applied("test.Resource", "orphan", "mock", "resource-id")
        .expect("fixture identifier is non-empty");
    let schema = ResourceSchema::new("test.Resource").attribute(
        AttributeSchema::optional("password", AttributeType::string())
            .write_only()
            .build(),
    );
    let fresh: carina_core::resource::State = ProviderState::existing(
        id,
        HashMap::from([(
            "password".to_string(),
            Value::Concrete(ConcreteValue::String("provider-plaintext".into())),
        )]),
    )
    .with_identifier("resource-id");

    let refreshed = existing
        .refreshable()
        .expect("applied row can refresh")
        .refreshed_from_provider_state(&fresh, Some(&schema))
        .expect("orphan refresh should write state");

    assert_eq!(
        persisted_json_attribute(
            refreshed
                .persisted_attributes()
                .expect("refreshed row has attributes"),
            "password",
        ),
        None
    );
    assert!(refreshed.write_only_attributes().is_empty());
}

#[test]
fn managed_refresh_infers_legacy_unlisted_write_only_values_from_schema() {
    use carina_core::resource::{ConcreteValue, ResourceId, State, Value};
    use carina_core::schema::SchemaRegistry;

    let id = ResourceId::with_provider_identity("mock", "test.resource", "main", None);
    let row = ResourceState::try_applied("test.resource", "main", "mock", "provider-id")
        .expect("fixture identifier is non-empty")
        .with_attribute("password", serde_json::json!("last-sent"));
    assert!(row.write_only_attributes().is_empty());
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(row)
        .expect("fixture row should be valid");
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.resource")
            .attribute(
                PatternAttributeSchema::optional("password", PatternAttributeType::string())
                    .write_only()
                    .build(),
            )
            .validate()
            .expect("test schema must be valid"),
    );

    let mut omitted =
        SnapshotState::existing(id.clone(), HashMap::new()).with_identifier("provider-id");
    state_file.restore_recorded_write_only_attributes_in_state(&mut omitted, &schemas);
    carina_core::assert_differ_eq!(
        omitted.attributes.get("password"),
        Some(&Value::Concrete(ConcreteValue::String("last-sent".into())))
    );

    let provider_value: SnapshotValue =
        Value::Concrete(ConcreteValue::String("provider-value".into()));
    let mut returned = State::existing(
        id,
        HashMap::from([("password".to_string(), provider_value.clone())]),
    )
    .with_identifier("provider-id");
    state_file.restore_recorded_write_only_attributes_in_state(&mut returned, &schemas);
    carina_core::assert_differ_eq!(returned.attributes.get("password"), Some(&provider_value));
}

#[test]
fn lossy_state_json_merges_previous_nested_secret_hash_per_leaf() {
    use carina_core::resource::{ConcreteValue, Resource, Value};
    use indexmap::IndexMap;

    let resource = Resource::with_provider("awscc", "ec2.Vpc", "main", None);
    let previous_tags = serde_json::json!({
        "Name": "old-name",
        "SecretTag": structural_legacy_secret(&"ab".repeat(32)),
    });
    let mut provider_tags: IndexMap<String, Value> = IndexMap::new();
    provider_tags.insert(
        "Name".to_string(),
        Value::Concrete(ConcreteValue::String("new-name".into())),
    );
    provider_tags.insert(
        "SecretTag".to_string(),
        Value::Concrete(ConcreteValue::String("plain-secret".into())),
    );
    let attrs = std::collections::BTreeMap::from([(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(provider_tags)),
    )]);
    let existing = persisted_attributes_from_state_json(&HashMap::from([(
        "tags".to_string(),
        previous_tags.clone(),
    )]));

    let stored = ResourceState::deposed_attributes_without_previous(
        &resolved(&resource),
        None,
        &attrs,
        Some(&existing),
    )
    .expect("deposed attributes must encode");
    let stored_json = state_json_from_persisted_attributes(stored.as_persisted());
    let stored_tags = stored_json
        .get("tags")
        .and_then(|value| value.as_object())
        .expect("tags should remain a map");
    let secret = structural_secret_digest(
        stored_tags
            .get("SecretTag")
            .expect("secret tag remains stored"),
    );

    assert_eq!(
        stored_tags.get("Name"),
        Some(&serde_json::json!("new-name"))
    );
    assert!(secret.starts_with("$argon2id$"), "got {secret}");
    assert!(!secret.contains("plain-secret"));

    let second_existing = persisted_attributes_from_state_json(&HashMap::from([(
        "tags".to_string(),
        stored_json["tags"].clone(),
    )]));
    let stored_again = ResourceState::deposed_attributes_without_previous(
        &resolved(&resource),
        None,
        &attrs,
        Some(&second_existing),
    )
    .expect("deposed attributes must encode");
    carina_core::assert_differ_eq!(
        stored_again.as_persisted().get("tags"),
        stored.as_persisted().get("tags")
    );
}

#[test]
fn lossy_state_json_drops_omitted_non_secret_sibling_but_keeps_missing_hash_leaf() {
    use carina_core::resource::{ConcreteValue, Resource, Value};
    use indexmap::IndexMap;

    let resource = Resource::with_provider("awscc", "ec2.Vpc", "main", None);
    let previous_tags = serde_json::json!({
        "Name": "old-name",
        "SecretTag": structural_legacy_secret(&"ab".repeat(32)),
    });
    let attrs: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::from([(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(IndexMap::new())),
    )]);
    let existing =
        persisted_attributes_from_state_json(&HashMap::from([("tags".to_string(), previous_tags)]));

    let stored = ResourceState::deposed_attributes_without_previous(
        &resolved(&resource),
        None,
        &attrs,
        Some(&existing),
    )
    .expect("deposed attributes must encode");
    let stored = state_json_from_persisted_attributes(stored.as_persisted());
    let stored_tags = stored
        .get("tags")
        .and_then(|value| value.as_object())
        .expect("tags should remain a map");
    let secret = structural_secret_digest(
        stored_tags
            .get("SecretTag")
            .expect("missing secret tag keeps the previous hash"),
    );

    assert!(!stored_tags.contains_key("Name"));
    assert!(secret.starts_with("argon2-legacy:"), "got {secret}");
}

#[test]
fn lossy_state_json_hashes_whole_array_when_secret_hash_alignment_is_untrusted() {
    use carina_core::resource::{ConcreteValue, Resource, Value};
    use indexmap::IndexMap;

    let resource = Resource::with_provider("awscc", "service.Widget", "main", None);
    let previous_items = serde_json::json!([
        {
            "Name": "one",
            "Token": structural_legacy_secret(&"ab".repeat(32)),
        },
        {
            "Name": "two",
            "Public": "kept",
        }
    ]);
    let mut first_provider_item: IndexMap<String, Value> = IndexMap::new();
    first_provider_item.insert(
        "Name".to_string(),
        Value::Concrete(ConcreteValue::String("two".into())),
    );
    first_provider_item.insert(
        "Public".to_string(),
        Value::Concrete(ConcreteValue::String("kept".into())),
    );
    let mut second_provider_item = IndexMap::new();
    second_provider_item.insert(
        "Name".to_string(),
        Value::Concrete(ConcreteValue::String("one".into())),
    );
    second_provider_item.insert(
        "Token".to_string(),
        Value::Concrete(ConcreteValue::String("plain-secret".into())),
    );
    let attrs = std::collections::BTreeMap::from([(
        "items".to_string(),
        Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::Map(first_provider_item)),
            Value::Concrete(ConcreteValue::Map(second_provider_item)),
        ])),
    )]);
    let existing = persisted_attributes_from_state_json(&HashMap::from([(
        "items".to_string(),
        previous_items,
    )]));

    let stored = ResourceState::deposed_attributes_without_previous(
        &resolved(&resource),
        None,
        &attrs,
        Some(&existing),
    )
    .expect("deposed attributes must encode");
    let stored = state_json_from_persisted_attributes(stored.as_persisted());
    let stored_items = structural_secret_digest(
        stored
            .get("items")
            .expect("untrusted array alignment hashes the whole array"),
    );

    assert!(stored_items.starts_with("$argon2id$"), "got {stored_items}");
    assert!(!stored_items.contains("plain-secret"));
}

#[test]
fn test_from_provider_state_secret_in_map_stored_as_hash() {
    use carina_core::resource::{
        ConcreteValue, DeferredValue, Resource, State as ProviderState, Value,
    };

    let mut resource = Resource::with_provider("awscc", "ec2.Vpc", "my-vpc", None);
    let mut tags_map = IndexMap::new();
    tags_map.insert(
        "Name".to_string(),
        Value::Concrete(ConcreteValue::String("test".into())),
    );
    tags_map.insert(
        "SecretTag".to_string(),
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("super-secret-value".into()),
            )),
        )),
    );
    resource.set_attr(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(tags_map)),
    );

    let mut state_tags: IndexMap<String, Value> = IndexMap::new();
    state_tags.insert(
        "Name".to_string(),
        Value::Concrete(ConcreteValue::String("test".into())),
    );
    state_tags.insert(
        "SecretTag".to_string(),
        Value::Concrete(ConcreteValue::String("super-secret-value".into())),
    );

    let provider_state = ProviderState {
        id: resource.id.clone(),
        identifier: Some("vpc-123".to_string()),
        attributes: [(
            "tags".to_string(),
            Value::Concrete(ConcreteValue::Map(state_tags)),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();

    // The tags map in state should have the hash for SecretTag
    let tags_json = persisted_json_attribute(
        rs.persisted_attributes()
            .expect("provider row has persisted attributes"),
        "tags",
    )
    .unwrap();
    let tags_obj = tags_json.as_object().unwrap();

    // Name should be plain
    assert_eq!(tags_obj.get("Name").unwrap().as_str().unwrap(), "test");

    // SecretTag should be stored as a hash, not the plain value
    let secret_stored = structural_secret_digest(tags_obj.get("SecretTag").unwrap());
    assert!(
        !secret_stored.contains("super-secret-value"),
        "State should not contain the plain secret value in map"
    );
}

#[test]
fn test_from_provider_state_secret_in_map_preserves_provider_extra_keys() {
    use carina_core::resource::{
        ConcreteValue, DeferredValue, Resource, State as ProviderState, Value,
    };

    // User specifies only SecretTag in tags
    let mut resource = Resource::with_provider("awscc", "ec2.Vpc", "my-vpc", None);
    let mut tags_map = IndexMap::new();
    tags_map.insert(
        "SecretTag".to_string(),
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("super-secret-value".into()),
            )),
        )),
    );
    resource.set_attr(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(tags_map)),
    );

    // Provider returns extra keys (e.g., CloudControl adds Name automatically)
    let mut state_tags: IndexMap<String, Value> = IndexMap::new();
    state_tags.insert(
        "Name".to_string(),
        Value::Concrete(ConcreteValue::String("test".into())),
    );
    state_tags.insert(
        "ExtraTag".to_string(),
        Value::Concrete(ConcreteValue::String("extra-value".into())),
    );
    state_tags.insert(
        "SecretTag".to_string(),
        Value::Concrete(ConcreteValue::String("super-secret-value".into())),
    );

    let provider_state = ProviderState {
        id: resource.id.clone(),
        identifier: Some("vpc-123".to_string()),
        attributes: [(
            "tags".to_string(),
            Value::Concrete(ConcreteValue::Map(state_tags)),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();

    let tags_json = persisted_json_attribute(
        rs.persisted_attributes()
            .expect("provider row has persisted attributes"),
        "tags",
    )
    .unwrap();
    let tags_obj = tags_json.as_object().unwrap();

    // Provider-only keys should be preserved from the provider state
    assert_eq!(tags_obj.get("Name").unwrap().as_str().unwrap(), "test");
    assert_eq!(
        tags_obj.get("ExtraTag").unwrap().as_str().unwrap(),
        "extra-value"
    );

    // SecretTag should be stored as a hash, not the plain value
    let secret_stored = structural_secret_digest(tags_obj.get("SecretTag").unwrap());
    assert!(
        !secret_stored.contains("super-secret-value"),
        "State should not contain the plain secret value in map"
    );
}

#[test]
fn unrecorded_secret_list_element_protects_the_whole_attribute() {
    use carina_core::resource::{
        ConcreteValue, DeferredValue, Resource, State as ProviderState, Value,
    };

    let mut resource = Resource::with_provider("awscc", "test.resource", "my-res", None);
    resource.set_attr(
        "values".to_string(),
        Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("public".into())),
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("secret-item".into()),
                )),
            )),
        ])),
    );

    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("res-123".to_string()),
        attributes: [(
            "values".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                Value::Concrete(ConcreteValue::String("public".into())),
                Value::Concrete(ConcreteValue::String("secret-item".into())),
            ])),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let rs = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();

    let values_json = persisted_json_attribute(
        rs.persisted_attributes()
            .expect("provider row has persisted attributes"),
        "values",
    )
    .unwrap();
    let secret_stored = structural_secret_digest(&values_json);
    assert!(secret_stored.starts_with("$argon2id$"));
    assert_eq!(values_json.as_object().unwrap().len(), 1);
    let serialized = serde_json::to_string(&rs).unwrap();
    assert!(!serialized.contains("public"));
    assert!(!serialized.contains("secret-item"));
}

#[test]
fn full_state_load_preserves_nested_null_exports_for_reapply() {
    let exports = serde_json::json!({
        "list": ["before", null, "after"],
        "object": {"id": null, "active": true},
        "absent": null,
    });
    let mut json = serde_json::to_value(StateFile::new()).unwrap();
    json["exports"] = exports.clone();
    let bytes = serde_json::to_vec(&json).unwrap();
    let loaded = load_state_bytes(&bytes)
        .expect("full-state loading must allow reapply to replace nested-null exports");
    assert_eq!(serde_json::to_value(&loaded.exports).unwrap(), exports);

    let displayed = PublishedExports::from_state_bytes(&bytes)
        .expect("export display must preserve encoded nulls");
    assert_eq!(serde_json::to_value(displayed.values()).unwrap(), exports);
    let published = PublishedExports::from_state_bytes(&bytes).unwrap();
    let context =
        carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    assert!(
        carina_core::validation::deferred_types::with_session_for_test(&context, |session| {
            carina_core::upstream_exports::ResolvedUpstreamSource::for_test("upstream", None)
                .decode_and_admit(
                    published
                        .values()
                        .iter()
                        .map(|(key, value)| (key.clone(), value)),
                    session,
                )
        })
        .is_err(),
        "installed remote exports must reject nested nulls when binding exports"
    );
}

#[test]
fn published_exports_reject_nested_list_null_instead_of_compacting_it() {
    assert_published_export_null_rejected(
        serde_json::json!(["before", null, "after"]),
        &["broken", "[1]"],
    );
}

#[test]
fn published_exports_reject_nested_object_null_instead_of_dropping_its_key() {
    assert_published_export_null_rejected(
        serde_json::json!({"id": null, "active": true}),
        &["broken", "id"],
    );
}

fn assert_published_export_null_rejected(value: serde_json::Value, error_path: &[&str]) {
    let mut state = serde_json::to_value(StateFile::new()).unwrap();
    state["exports"] = serde_json::json!({"valid": "keep", "broken": value});
    let bytes = serde_json::to_vec(&state).unwrap();
    let published = PublishedExports::from_state_bytes(&bytes).unwrap();
    let declarations = published
        .values()
        .keys()
        .map(|key| {
            (
                key.clone(),
                carina_core::upstream_exports::UpstreamExportEntry {
                    static_type: carina_core::upstream_exports::UpstreamExportType::InferenceNotRun,
                    value: None,
                },
            )
        })
        .collect();
    let context =
        carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let result =
        carina_core::validation::deferred_types::with_session_for_test(&context, |session| {
            carina_core::upstream_exports::ResolvedUpstreamSource::for_test(
                "upstream",
                Some(&declarations),
            )
            .decode_and_admit(
                published
                    .values()
                    .iter()
                    .map(|(key, value)| (key.clone(), value)),
                session,
            )
        });
    assert!(
        result.is_err(),
        "a present installed export containing null must fail admission instead of silently dropping data"
    );
    let error = result.unwrap_err();
    let mut messages = vec![error.to_string()];
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        messages.push(cause.to_string());
        source = cause.source();
    }
    let message = messages.join("\n");
    assert!(message.contains("upstream.broken"), "{message}");
    for fragment in error_path {
        assert!(
            message.contains(fragment),
            "decode error must retain export path {error_path:?}: {message}",
        );
    }
}

#[test]
fn published_exports_build_remote_bindings_returns_exports() {
    let mut state = StateFile::new();
    state.exports.insert(
        "account_id".to_string(),
        PersistedExportValue::encode(&Value::Concrete(ConcreteValue::String(
            "123456789012".into(),
        )))
        .expect("test export is persistable"),
    );
    let bindings = published_exports_from_state(&state).build_remote_bindings();
    carina_core::assert_differ_eq!(
        bindings.get("account_id"),
        Some(&Value::Concrete(ConcreteValue::String(
            "123456789012".into()
        )))
    );
}

#[test]
fn published_exports_build_remote_bindings_keeps_secret_shaped_export_strings_literal() {
    let marker = valid_legacy_marker_shaped_string("not-an-export-secret");
    let literal = Value::Concrete(ConcreteValue::String(marker.clone().into()));

    let mut state = StateFile::new();
    state.exports.insert(
        "literal_marker".to_string(),
        PersistedExportValue::encode(&literal).expect("literal export is persistable"),
    );

    carina_core::assert_differ_eq!(
        published_exports_from_state(&state)
            .build_remote_bindings()
            .get("literal_marker"),
        Some(&Value::Concrete(ConcreteValue::String(marker.into()))),
    );
}

#[test]
fn published_exports_build_remote_bindings_empty_when_no_exports() {
    let state = StateFile::new();
    let bindings = published_exports_from_state(&state).build_remote_bindings();
    assert!(bindings.is_empty());
}

#[test]
fn published_null_export_is_absent_for_coalesce_resolution() {
    let mut state = StateFile::new();
    state.exports.insert(
        "accounts".to_string(),
        serde_json::from_value(serde_json::Value::Null)
            .expect("JSON null is a valid absent persisted export"),
    );

    let remote = published_exports_from_state(&state).build_remote_bindings();
    assert!(
        !remote.contains_key("accounts"),
        "JSON null must be omitted from a successfully loaded export map",
    );

    let mut bindings = carina_core::binding_index::ResolvedBindings::default();
    bindings.set(
        "up",
        remote,
        carina_core::binding_index::BindingValueSource::Upstream,
    );
    let default = Value::Concrete(ConcreteValue::List(Vec::new()));
    let expression = Value::Deferred(DeferredValue::Coalesce {
        value: Box::new(
            carina_core::resource::AuthoredValue::resource_ref("up", "accounts", Vec::new())
                .resolve_root_for_test()
                .into_expanded()
                .expect("upstream reference contains no parser placeholder"),
        ),
        default: Box::new(default.clone()),
    });

    carina_core::assert_differ_eq!(
        carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| carina_core::resolver::resolve_required_ref_value_status(
                &expression,
                &bindings,
                session
            ),
        ),
        Ok(carina_core::resolver::ValueResolution::Present(default)),
    );
}

#[test]
fn published_exports_build_remote_bindings_ignores_resource_bindings() {
    let mut state = StateFile::new();
    // Add a resource with a binding — should NOT appear in remote bindings
    let mut resource = ResourceState::try_applied("ec2.Vpc", "vpc_123", "awscc", "vpc-123")
        .expect("fixture identifier is non-empty")
        .with_attribute("vpc_id", serde_json::Value::String("vpc-123".to_string()));
    resource.binding = Some(absolute_binding("vpc"));
    state
        .upsert_resource(resource)
        .expect("test state setup must be valid");
    let bindings = published_exports_from_state(&state).build_remote_bindings();
    assert!(
        bindings.is_empty(),
        "resource bindings should not be exposed"
    );
}

#[test]
fn load_state_canonicalizes_map_key_addresses() {
    let mut other = persisted_resource("mock", "test.Dependency", "other[\"a\"]");
    other["binding"] = serde_json::json!("other[\"a\"]");
    let mut env = persisted_resource("mock", "test.Dependency", "_envs[\"prod-east\"]");
    env["binding"] = serde_json::json!("_envs[\"prod-east\"]");
    let mut assignment =
        persisted_resource("awscc", "sso.Assignment", "_accounts[\"registry_prod\"]");
    assignment["binding"] = serde_json::json!("_accounts[\"registry_prod\"]");
    assignment["dependency_bindings"] = serde_json::json!([
        {"provider":"mock","resource_type":"test.Dependency","identity":"other[\"a\"]","kind":"Value"},
        {"provider":"mock","resource_type":"test.Dependency","identity":"_envs[\"prod-east\"]","kind":"Value"}
    ]);
    let state = load_state(&state_json_with_resources(vec![other, env, assignment])).unwrap();
    let row = state
        .resources
        .iter()
        .find(|row| row.resource_type == "sso.Assignment")
        .unwrap();
    assert_eq!(row.identity.as_str(), "_accounts.registry_prod");
    assert_eq!(
        row.binding.as_ref().map(AbsoluteBindingAddress::as_str),
        Some("_accounts.registry_prod")
    );
    let deps = row
        .dependency_bindings
        .iter()
        .map(ResolvedResourceId::identity_str)
        .collect::<Vec<_>>();
    assert!(deps.contains(&"other.a"));
    assert!(deps.contains(&"_envs['prod-east']"));
}

/// RFC #2371 #2385: state writeback rejects unresolved `Value` variants
/// surfaced from a buggy provider that returns a `Value::Deferred(DeferredValue::ResourceRef)`
/// in `state.attributes`. Provider-returned states must be concrete; a
/// resolver / provider bug produces a typed `UnresolvedResourceRef`
/// error rather than a debug-formatted string in state JSON.
#[test]
fn from_provider_state_rejects_resource_ref_in_provider_attributes() {
    use carina_core::resource::{DeferredValue, Resource, State as ProviderState, Value};

    let resource = Resource::with_provider("awscc", "s3.Bucket", "my-bucket", None);
    let provider_state: carina_core::resource::State = ProviderState {
        id: resource.id.clone(),
        identifier: Some("my-bucket".to_string()),
        attributes: [(
            "owner".to_string(),
            Value::Deferred(DeferredValue::ResourceRef {
                path: carina_core::resource::AuthoredAccessPath::with_fields(
                    "net",
                    "vpc",
                    vec!["vpc_id".into()],
                )
                .resolve_root_for_test(),
            }),
        )]
        .into_iter()
        .collect(),
        exists: true,
        dependency_bindings: Default::default(),

        partial_read: None,
    };

    let err = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&resource),
        &provider_state,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap_err();
    let rendered = err.to_string();
    assert!(
        rendered.contains("unresolved reference") && rendered.contains("net.vpc.vpc_id"),
        "expected UnresolvedResourceRef diagnostic in error, got: {err}"
    );
}

#[test]
fn current_state_writes_and_reads_full_explicit_tree() {
    // A current-version state file with a nested `explicit` tree
    // round-trips through serde without loss.
    let mut state = StateFile::new();
    // carina#3266: current managed rows carry an identifier from the provider's
    // applied result. Identifier-less historical data-source artifacts are
    // removed only at the typed configuration/state boundary, not by serde.
    let mut rs = ResourceState::try_applied("s3.Bucket", "my-bucket", "aws", "my-bucket")
        .expect("fixture identifier is non-empty");
    rs.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([(
                "lifecycle_configuration".into(),
                ExplicitFields::Struct {
                    children: HashMap::from([(
                        "rules".into(),
                        ExplicitFields::List {
                            element: Box::new(ExplicitFields::Struct {
                                children: HashMap::from([("id".into(), ExplicitFields::Leaf)]),
                            }),
                        },
                    )]),
                },
            )]),
        },
        rs.stored_explicit.pending_for_assertion(),
    ));
    state
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let json = serde_json::to_string(&state).expect("serialize");
    let back = load_state(&json).expect("read");
    assert_eq!(
        serde_json::to_value(&back).unwrap()["version"],
        StateFile::CURRENT_VERSION
    );
    assert_eq!(
        back.resources[0].stored_explicit.authored_for_assertion(),
        state.resources[0].stored_explicit.authored_for_assertion()
    );
}

#[test]
fn current_list_elements_state_round_trip_preserves_empty_and_populated_vectors() {
    let mut state = StateFile::new();
    let mut populated = ResourceState::try_applied("listener.Listener", "populated", "mock", "one")
        .expect("fixture identifier is non-empty");
    populated.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([(
                "rules".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![ExplicitFields::Leaf, ExplicitFields::Unrecorded],
                },
            )]),
        },
        populated.stored_explicit.pending_for_assertion(),
    ));
    let mut empty = ResourceState::try_applied("listener.Listener", "empty", "mock", "two")
        .expect("fixture identifier is non-empty");
    empty.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::ListElements {
            elements: Vec::new(),
        },
        empty.stored_explicit.pending_for_assertion(),
    ));
    state.upsert_resource(populated).unwrap();
    state.upsert_resource(empty).unwrap();

    let json = serde_json::to_string(&state).unwrap();
    assert!(json.contains(r#""kind":"list-elements""#));
    assert!(json.contains(r#""elements":[]"#));
    let back = load_state(&json).unwrap();

    assert_eq!(
        serde_json::to_value(&back).unwrap()["version"],
        StateFile::CURRENT_VERSION
    );
    assert_eq!(
        back.resources[0].stored_explicit.authored_for_assertion(),
        state.resources[0].stored_explicit.authored_for_assertion()
    );
    assert_eq!(
        back.resources[1].stored_explicit.authored_for_assertion(),
        state.resources[1].stored_explicit.authored_for_assertion()
    );
}

#[test]
fn conservative_list_authoring_round_trips_and_recovers_on_writeback() {
    use carina_core::differ::Diff;

    let json = r#"{
    "version": 23,
    "serial": 1,
    "lineage": "test-lineage",
    "carina_version": "0.4.0",
    "resources": [
        {
            "resource_type": "listener.Listener",
            "identity": "listener",
            "provider": "mock",
            "explicit": {
                "kind": "struct",
                "children": {
                    "rules": {
                        "kind": "list",
                        "element": {
                            "kind": "struct",
                            "children": {
                                "port": {
                                    "kind": "leaf"
                                },
                                "description": {
                                    "kind": "leaf"
                                }
                            }
                        }
                    }
                }
            },
            "current": {
                "kind": "applied",
                "identifier": "listener-id",
                "attributes": {
                    "rules": [
                        {
                            "port": 80,
                            "description": "web"
                        },
                        {
                            "port": 443,
                            "description": "provider-default"
                        }
                    ]
                },
                "nested_write_only": {}
            }
        }
    ],
    "exports_version": 1
}"#;
    let outcome = load_state(json).expect("current state retains conservative list authoring");
    let state = outcome;
    let row = state
        .find_resource("mock", "listener.Listener", "listener")
        .expect("legacy row");
    let legacy_explicit = row.stored_explicit.authored_for_assertion();
    let ExplicitFields::Struct { children } = &legacy_explicit else {
        panic!("expected legacy root Struct");
    };
    assert!(matches!(children["rules"], ExplicitFields::List { .. }));

    let serialized = serde_json::to_string(&state).unwrap();
    let round_tripped = load_state(&serialized).unwrap();
    assert_eq!(
        round_tripped.resources[0]
            .stored_explicit
            .authored_for_assertion(),
        legacy_explicit
    );

    let desired = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(80, None),
                list_rule(443, None),
            ])),
        );
    let current_attributes = HashMap::from([(
        "rules".to_string(),
        Value::Concrete(ConcreteValue::List(vec![
            list_rule(80, Some("web")),
            list_rule(443, Some("provider-default")),
        ])),
    )]);
    let current = State::existing(desired.id.clone(), current_attributes.clone())
        .with_identifier("listener-id");
    let persisted =
        PersistedAttributes::from_typed_persisted_wire_values(current.to_snapshot().attributes)
            .expect("fixture attributes are persistable");
    let saved = RawSavedAttrs::from_persisted(
        HashMap::from([(desired.id.clone(), persisted)]),
        HashMap::new(),
    )
    .lift(&carina_core::schema::SchemaRegistry::new());
    assert!(matches!(
        diff(
            &resolved(&desired),
            &current,
            &saved,
            Some(&stored_authoring_fixture(legacy_explicit.clone(), None).view()),
            None,
        ),
        Diff::NoChange(_)
    ));

    let accepted = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &desired,
        carina_core::resource::SnapshotState::existing(
            desired.id.clone(),
            std::collections::BTreeMap::new(),
        ),
        &["rules"],
    ));
    let rewritten = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&desired),
        &current,
        Some(row),
        None,
        RowBasis::Applied(&accepted),
        None,
    )
    .unwrap();
    let ExplicitFields::Struct { children } = rewritten.stored_explicit.authored_for_assertion()
    else {
        panic!("expected rewritten root Struct");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!("current writeback must replace conservative List with ListElements");
    };
    assert_eq!(elements.len(), 2);
    assert_explicit_struct_keys(&elements[0], &["port"]);
    assert_explicit_struct_keys(&elements[1], &["port"]);
}

#[test]
fn repeated_writeback_realigns_reordered_elements_and_plan_uses_first_row_alignment() {
    use carina_core::differ::Diff;

    let authored = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(80, Some("web")),
                list_rule(443, None),
            ])),
        );
    let first_provider = State::existing(
        authored.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(80, Some("web")),
                list_rule(443, Some("provider-default")),
            ])),
        )]),
    )
    .with_identifier("listener-id");
    let first_row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&authored),
        &first_provider,
        None,
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();
    let ExplicitFields::Struct {
        children: first_children,
    } = first_row.stored_explicit.authored_for_assertion()
    else {
        panic!("expected first root Struct");
    };
    let ExplicitFields::ListElements {
        elements: first_elements,
    } = &first_children["rules"]
    else {
        panic!("expected first aligned ListElements");
    };
    assert_explicit_struct_keys(&first_elements[0], &["port", "description"]);
    assert_explicit_struct_keys(&first_elements[1], &["port"]);

    let mut first_state = StateFile::new();
    first_state.upsert_resource(first_row.clone()).unwrap();
    let saved = first_state
        .build_saved_attrs()
        .lift(&carina_core::schema::SchemaRegistry::new());
    let removed = Resource::with_provider("mock", "listener.Listener", "listener", None)
        .with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(80, None),
                list_rule(443, None),
            ])),
        );
    let removal = diff(
        &resolved(&removed),
        &first_provider,
        &saved,
        Some(&row_view(&first_row)),
        None,
    );
    let Diff::Update {
        changed_attributes, ..
    } = removal
    else {
        panic!("removing the authored port 80 description must update rules");
    };
    assert_eq!(changed_attributes, vec!["rules".to_string()]);

    // This current view is exactly the effective merged list the plan must compare against: the
    // authored field is gone from port 80, while port 443 keeps its provider default. `NoChange`
    // here discriminates the saved index used for both per-element decisions.
    let expected_effective = State::existing(
        authored.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(80, None),
                list_rule(443, Some("provider-default")),
            ])),
        )]),
    )
    .with_identifier("listener-id");
    let Value::Concrete(ConcreteValue::List(expected_rules)) =
        &expected_effective.attributes["rules"]
    else {
        panic!("expected effective rules list");
    };
    let Value::Concrete(ConcreteValue::Map(port_80)) = &expected_rules[0] else {
        panic!("expected port 80 rule");
    };
    let Value::Concrete(ConcreteValue::Map(port_443)) = &expected_rules[1] else {
        panic!("expected port 443 rule");
    };
    assert!(!port_80.contains_key("description"));
    carina_core::assert_differ_eq!(
        port_443.get("description"),
        Some(&Value::Concrete(ConcreteValue::String(
            "provider-default".into()
        )))
    );
    assert!(matches!(
        diff(
            &resolved(&removed),
            &expected_effective,
            &saved,
            Some(&row_view(&first_row)),
            None,
        ),
        Diff::NoChange(_)
    ));

    let reordered_provider = State::existing(
        authored.id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                list_rule(443, Some("provider-default")),
                list_rule(80, Some("web")),
            ])),
        )]),
    )
    .with_identifier("listener-id");
    let second_row = resource_state_from_provider_state_for_resource_and_schema_for_test(
        &resolved(&authored),
        &reordered_provider,
        Some(&first_row),
        None,
        RowBasis::Imported,
        None,
    )
    .unwrap();
    let stored_json = persisted_json_attribute(
        second_row
            .persisted_attributes()
            .expect("provider row has persisted attributes"),
        "rules",
    )
    .expect("stored reordered rules attribute");
    let stored = stored_json.as_array().expect("stored reordered rules");
    assert_eq!(stored[0]["port"], 443);
    assert_eq!(stored[1]["port"], 80);
    let ExplicitFields::Struct { children } = second_row.stored_explicit.authored_for_assertion()
    else {
        panic!("expected root Struct");
    };
    let ExplicitFields::ListElements { elements } = &children["rules"] else {
        panic!("expected realigned ListElements");
    };
    assert_explicit_struct_keys(&elements[0], &["port"]);
    assert_explicit_struct_keys(&elements[1], &["port", "description"]);
}

#[test]
fn build_explicit_yields_per_resource_trees() {
    let mut state = StateFile::new();
    let mut rs = ResourceState::new("s3.Bucket", "my-bucket", "aws");
    rs.set_stored_explicit(stored_authoring_fixture(
        ExplicitFields::Struct {
            children: HashMap::from([("region".into(), ExplicitFields::Leaf)]),
        },
        rs.stored_explicit.pending_for_assertion(),
    ));
    state
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let map = state.build_explicit();
    let id = ResourceId::with_provider_identity("aws", "s3.Bucket", "my-bucket", None);
    assert!(map.contains_key(&id));
    assert_eq!(map[&id].has_root_child("region"), Some(true));
    assert_eq!(map[&id].has_root_child("missing"), Some(false));
}

#[test]
fn build_directives_keys_include_provider_instance() {
    // ResourceState carries `directives.provider_instance` through serde
    // (Phase 3a). The state→ResourceId reconstruction in build_directives
    // must propagate that binding name into the ResourceId so map lookups
    // by `ResourceId` match the freshly-parsed key. Without this, two
    // resources with the same kind/type/name but different instances
    // collide in `HashMap<ResourceId, _>` (Phase 3b-2a).
    use carina_core::resource::ResourceId;

    let mut state = StateFile::new();
    let mut rs = ResourceState::new("s3.Bucket", "shared-name", "aws");
    rs = rs.with_provider_instance_for_test(Some("us".to_string()));
    state
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let map = state.build_directives();
    let expected = ResourceId::with_provider_identity(
        "aws",
        "s3.Bucket",
        "shared-name",
        Some("us".to_string()),
    );
    assert!(
        map.contains_key(&expected),
        "build_directives must construct ResourceId with provider_instance, got keys: {:?}",
        map.keys().collect::<Vec<_>>()
    );
    // Without the instance, the legacy ResourceId must NOT match.
    let legacy = ResourceId::with_provider_identity("aws", "s3.Bucket", "shared-name", None);
    assert!(
        !map.contains_key(&legacy),
        "ResourceId without provider_instance must not match a Some(_) entry"
    );
}

#[test]
fn partial_read_marker_round_trips_through_state_json() {
    let mut state = StateFile::new();
    let mut rs = ResourceState::try_applied("test.resource", "r1", "mock", "mock-id")
        .expect("fixture identifier is non-empty");
    rs.set_partial_read_for_test(PartialReadMarker::new(
        PendingReRead::incomplete("mock partial create"),
        ["a".to_string(), "b".to_string()].into_iter().collect(),
    ));
    state
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let json = serde_json::to_string(&state).expect("serialize");
    let back = load_state(&json).expect("read");

    assert_eq!(
        back.resources[0].partial_read(),
        state.resources[0].partial_read()
    );
}

#[test]
fn missing_partial_read_field_defaults_to_none() {
    let json = r#"{
    "version": 23,
    "serial": 0,
    "lineage": "test-lineage",
    "carina_version": "0.4.0",
    "resources": [
        {
            "resource_type": "test.resource",
            "name": "r1",
            "provider": "mock",
            "protected": false,
            "directives": {},
            "prefixes": {},
            "name_overrides": {},
            "desired_keys": [],
            "explicit": {
                "kind": "struct",
                "children": {}
            },
            "binding": null,
            "dependency_bindings": [],
            "current": {
                "kind": "applied",
                "identifier": "mock-id",
                "attributes": {
                    "name": "r1"
                },
                "write_only_attributes": [],
                "nested_write_only": {}
            }
        }
    ],
    "exports_version": 1
}"#;

    let state = load_state(json).expect("read");

    assert_eq!(state.resources.len(), 1);
    assert_eq!(state.resources[0].partial_read(), None);
}

fn resolved_dependency(
    provider: &str,
    resource_type: &str,
    identity: &str,
    provider_instance: Option<&str>,
) -> ResolvedResourceId {
    ResolvedResourceId::new(ResourceId::with_provider_identity(
        provider.to_string(),
        resource_type.to_string(),
        ResourceIdentity::try_from(identity.to_string()).expect("fixture identity is non-empty"),
        provider_instance.map(str::to_string),
    ))
}

fn fixture_dependencies<const N: usize>(identities: [&str; N]) -> ResolvedDependencies {
    identities
        .into_iter()
        .map(|identity| resolved_dependency("mock", "test.Dependency", identity, None))
        .collect()
}

fn fixture_persisted_dependencies<const N: usize>(
    identities: [&str; N],
) -> StateDestroyDependencies {
    StateDestroyDependencies::from_test_dependencies(
        identities
            .into_iter()
            .map(|identity| resolved_dependency("mock", "test.Dependency", identity, None)),
    )
}

#[tokio::test]
async fn loaded_observation_authority_survives_an_omitted_mutable_file_view() {
    let temp = tempfile::tempdir().unwrap();
    let backend = crate::local_backend_for_test(temp.path().join("state.json"));
    let authored: Value = Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
        "original".into(),
        Value::Deferred(carina_core::resource::DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("authored".into()),
            )),
        )),
    )])));
    let persisted = PersistedValue::encode_provider_value(&authored, None).unwrap();
    let mut state = StateFile::new();
    state
        .upsert_resource(
            ResourceState::try_applied("test.Item", "item", "mock", "item-id")
                .unwrap()
                .with_attribute("payload", persisted.as_json().clone()),
        )
        .unwrap();
    backend
        .write_state(&state, &carina_core::shutdown::testing::cleanup_section())
        .await
        .unwrap();
    let (_, authority) = ObservationStateAuthority::load(backend.as_ref())
        .await
        .unwrap();
    let loaded = authority.bind(None);
    let observed: Value = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
        ConcreteValue::String("x".into()),
    )]));
    let id = ResourceId::with_provider_identity("mock", "test.Item", "item", None);
    let current = HashMap::from([(
        id.clone(),
        Current::from_state(
            State::existing(
                id.clone(),
                HashMap::from([("payload".into(), observed.clone())]),
            )
            .with_identifier("item-id"),
        ),
    )]);
    let plan = carina_core::plan::Plan::new();
    let products = loaded
        .authority()
        .protect(carina_core::value::ObservationInputs::Display {
            deleted: &std::collections::HashMap::new(),
            plan: &plan,
            current: &current,
        })
        .unwrap();
    let saved = products.managed_for(&id).unwrap().snapshot().unwrap();
    assert!(
        saved.attributes["payload"]
            .verify_secret(&observed)
            .unwrap()
    );
    assert!(saved.attributes["payload"].secret_hash().is_some());
}

#[tokio::test]
async fn current_observation_authority_loads_resolved_dependencies_and_plans_normally() {
    let secret: Value = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String("private".into()),
        )),
    ));
    let persisted = PersistedValue::encode_provider_value(&secret, None).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.json");
    let document = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 17,
        "lineage": "current-observation-lineage",
        "carina_version": "test",
        "exports": {},
        "resources": [{
            "provider": "mock", "resource_type": "test.Resource", "identity": "target",
            "binding": "target",
            "current": {
                "kind": "applied", "identifier": "target-id",
                "attributes": {}, "nested_write_only": {}
            }
        }, {
            "provider": "mock", "resource_type": "test.Resource",
            "identity": "items[\"west\"]", "binding": "consumer",
            "current": {
                "kind": "applied", "identifier": "consumer-id",
                "attributes": {"payload": persisted.as_json()}, "nested_write_only": {}
            },
            "dependency_bindings": [{"provider":"mock","resource_type":"test.Resource","identity":"target","kind":"NotRecorded"}],
            "directives": {"depends_on": [{"provider":"mock","resource_type":"test.Resource","identity":"target"}]},
            "deposed": [{
                "key": "old", "identifier": "old-id",
                "attributes": {"payload": persisted.as_json()},
                "dependency_bindings": [{"provider":"mock","resource_type":"test.Resource","identity":"target","kind":"NotRecorded"}]
            }]
        }]
    });
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let backend = crate::local_backend_for_test(path);
    let (loaded, authority) = ObservationStateAuthority::load(backend.as_ref())
        .await
        .unwrap();
    let state = loaded.unwrap();
    assert_eq!(state.serial, 17);
    assert_eq!(state.lineage, "current-observation-lineage");
    let id = ResourceId::with_provider_identity("mock", "test.Resource", "items.west", None);
    let row = state.find_resource_for_id(&id).unwrap();
    let target =
        ResolvedResourceId::with_provider_identity("mock", "test.Resource", "target", None);
    assert_eq!(
        row.dependency_bindings.iter().collect::<Vec<_>>(),
        [&target]
    );
    assert_eq!(
        row.directives.depends_on.iter().collect::<Vec<_>>(),
        [&target]
    );
    assert_eq!(
        row.deposed[0]
            .dependency_bindings
            .iter()
            .collect::<Vec<_>>(),
        [&target]
    );

    let desired = [
        Resource::with_provider("mock", "test.Resource", "target", None)
            .with_absolute_binding(absolute_binding("target")),
        Resource::with_provider("mock", "test.Resource", "items.west", None)
            .with_absolute_binding(absolute_binding("consumer"))
            .with_attribute("payload", secret.clone()),
    ];
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.Resource")
            .attribute(
                PatternAttributeSchema::optional("payload", PatternAttributeType::string()).build(),
            )
            .validate()
            .unwrap(),
    );
    let desired = desired.iter().map(resolved).collect::<Vec<_>>();
    let current = desired
        .iter()
        .map(|resource| {
            (
                resource.id.clone(),
                state.build_state_for_resource(&resource.id),
            )
        })
        .collect::<HashMap<_, _>>();
    let plan_inputs = carina_core::resource::into_plan_input_current_map::<
        carina_core::resource::ModuleSource,
        carina_core::resource::UnexpandedDependencyFields,
    >(current, &schemas, &[]);
    let plan = carina_core::differ::create_plan_for_test(
        &desired,
        &[],
        &carina_core::provider::ProviderRouter::new(),
        carina_core::differ::PlanPriorStates::new(
            &plan_inputs,
            &carina_core::differ::Orphans::new(),
        ),
        &state.build_directives(),
        &schemas,
        &state.build_saved_attrs().lift(&schemas),
        &state.build_explicit(),
        &[],
    )
    .unwrap();
    assert!(!plan.has_errors(), "current state: {:?}", plan.errors());
    assert!(!plan.has_mutations(), "current state: {:?}", plan.effects());

    let observed: Value = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
        ConcreteValue::String("observed-private".into()),
    )]));
    let current = HashMap::from([(
        id.clone(),
        Current::from_state(
            State::existing(
                id.clone(),
                HashMap::from([("payload".into(), observed.clone())]),
            )
            .with_identifier("consumer-id"),
        ),
    )]);
    let products = authority
        .protect(carina_core::value::ObservationInputs::Display {
            plan: &carina_core::plan::Plan::new(),
            current: &current,
            deleted: &HashMap::new(),
        })
        .unwrap();
    let snapshot = products.managed_for(&id).unwrap().snapshot().unwrap();
    assert!(
        snapshot.attributes["payload"]
            .verify_secret(&observed)
            .unwrap(),
        "current state must retain first-decoded secret evidence at the canonical identity"
    );
}

#[tokio::test]
async fn observation_load_reuses_first_decode_and_its_field_order() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.json");
    let document = serde_json::to_value(StateFile::new()).unwrap();
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let backend = crate::local_backend_for_test(path);
    let (loaded, authority) = ObservationStateAuthority::load(backend.as_ref())
        .await
        .unwrap();
    let state = loaded.unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &state.loaded_observation.as_ref().unwrap().state,
        &authority.state,
    ));
    let document = authority.state.as_ref().clone().into_document();
    assert!(std::sync::Arc::ptr_eq(
        state.wire_order.as_ref().unwrap(),
        &document.wire_order
    ));
}

#[tokio::test]
async fn observation_load_keeps_the_state_json_error_source() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.json");
    let document = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": "invalid", "lineage": "invalid-state", "carina_version": "test",
        "resources": [], "exports": {}
    });
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let backend = crate::local_backend_for_test(path);
    let error = ObservationStateAuthority::load(backend.as_ref())
        .await
        .unwrap_err();
    assert!(
        matches!(error, BackendError::InvalidStateJson(_)),
        "{error}"
    );
    assert!(
        error.to_string().contains("JSON location serial"),
        "{error}"
    );
    assert!(
        std::error::Error::source(&error)
            .unwrap()
            .is::<serde_json::Error>()
    );
}

#[test]
fn previous_secret_hash_omitted_public_value_keeps_root_and_nested_hashes() {
    let string = |raw: &str| Value::Concrete(ConcreteValue::String(raw.into()));
    let secret = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(string("prior")),
    ));
    let resource = resolved(
        &Resource::with_provider("mock", "test.resource", "sink", None)
            .with_attribute("computed", string("public")),
    );
    let provider: State =
        State::existing(resource.id.clone(), BTreeMap::new()).with_identifier("sink-id");
    let request_resource = resource
        .as_resource()
        .clone()
        .with_attribute("other", Value::Concrete(ConcreteValue::Bool(true)));
    let request = AcceptedRequest::from_update_permit_for_test(&prepared_write::update_permit(
        &request_resource,
        SnapshotState::existing(resource.id.clone(), BTreeMap::new()),
        &["other"],
    ));
    for previous in [
        secret.clone(),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("hidden".into(), secret),
            ("public".into(), string("public")),
        ]))),
    ] {
        let previous = PersistedValue::encode_desired_value(&previous, None).unwrap();
        let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
            .unwrap()
            .with_attribute("computed", previous.as_json().clone());
        for basis in [
            RowBasis::Carried,
            RowBasis::Imported,
            RowBasis::Applied(&request),
        ] {
            let row = resource_state_from_provider_state_for_resource_and_schema_for_test(
                &resource,
                &provider,
                Some(&existing),
                None,
                basis,
                None,
            )
            .unwrap();
            assert!(
                row.persisted_attributes()
                    .unwrap()
                    .encoded_value("computed")
                    == Some(&previous),
                "a missing provider value cannot prove equality to a public literal"
            );
        }
    }
}

#[test]
fn deposed_public_desired_cannot_release_previous_secret_hash() {
    let resource = resolved(
        &Resource::with_provider("mock", "test.resource", "sink", None).with_attribute(
            "computed",
            Value::Concrete(ConcreteValue::String("public".into())),
        ),
    );
    let old = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String("prior".into()),
        )),
    ));
    let previous = PersistedAttributes::from_persisted_values(BTreeMap::from([(
        "computed".into(),
        PersistedValue::encode_desired_value(&old, None).unwrap(),
    )]))
    .unwrap();
    let attributes: BTreeMap<String, Value> = BTreeMap::from([(
        "computed".into(),
        Value::Concrete(ConcreteValue::String("public".into())),
    )]);
    let stored = ResourceState::deposed_attributes_without_previous(
        &resource,
        None,
        &attributes,
        Some(&previous),
    )
    .unwrap();
    assert!(
        stored
            .as_persisted()
            .get("computed")
            .unwrap()
            .secret_hash()
            .is_some()
    );
}

#[test]
fn previous_secret_hash_carried_float_uses_fresh_plan_numeric_comparison() {
    let desired = Value::Concrete(ConcreteValue::Int(1));
    let resource = resolved(
        &Resource::with_provider("mock", "test.resource", "sink", None)
            .with_attribute("computed", desired.clone()),
    );
    let old = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(desired.clone()),
        )),
        None,
    )
    .unwrap();
    let previous = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("computed", old.as_json().clone());
    let schema = PatternResourceSchema::new("test.resource")
        .attribute(
            PatternAttributeSchema::optional("computed", PatternAttributeType::float()).build(),
        )
        .validate()
        .unwrap();
    let provider: State = State::existing(
        resource.id.clone(),
        HashMap::from([(
            "computed".into(),
            Value::Concrete(ConcreteValue::Float(1.0.try_into().unwrap())),
        )]),
    )
    .with_identifier("sink-id");
    let final_desired = FinalDesiredValues::for_test([(
        resource.id.clone(),
        IndexMap::from([("computed".into(), desired)]),
    )]);
    let row = ResourceState::from_provider_state_with_final_desired(
        &resource,
        &provider,
        Some(&previous),
        Some(schema.as_schema()),
        RowBasis::Carried,
        Some(&final_desired),
        None,
        &exact_comparison_context(),
    )
    .unwrap();
    assert!(
        row.persisted_attributes()
            .unwrap()
            .get("computed")
            .unwrap()
            .secret_hash()
            .is_none(),
        "the same typed Int/Float equality as a fresh plan must release the hash"
    );
}

#[test]
fn previous_secret_hash_release_follows_fresh_plan_comparison() {
    use PreviousSecretHashDecision::{Protect, Release};
    let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let list = |items: &[&str]| {
        Value::Concrete(ConcreteValue::List(
            items.iter().map(|text| string(text)).collect(),
        ))
    };
    let desired_map = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
        "name".into(),
        string("public"),
    )])));
    let provider_map = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        ("name".into(), string("public")),
        ("defaulted".into(), string("default")),
    ])));
    let map_type = PatternAttributeType::struct_(
        "Config",
        vec![
            PatternStructField::optional("name", PatternAttributeType::string()).build(),
            PatternStructField::optional("defaulted", PatternAttributeType::string()).build(),
        ],
    );
    let cases = [
        (
            "identical public string",
            string("public"),
            string("public"),
            Some(PatternAttributeType::string()),
            Release,
        ),
        (
            "genuinely different public string",
            string("public"),
            string("different"),
            Some(PatternAttributeType::string()),
            Protect,
        ),
        (
            "ordered reordered list",
            list(&["public", "other"]),
            list(&["other", "public"]),
            Some(PatternAttributeType::list(PatternAttributeType::string())),
            Protect,
        ),
        (
            "unordered reordered list",
            list(&["public", "other"]),
            list(&["other", "public"]),
            Some(PatternAttributeType::unordered_list(
                PatternAttributeType::string(),
            )),
            Release,
        ),
        // The differ's existing schemaless list comparison is an unordered multiset.
        (
            "schemaless reordered list",
            list(&["public", "other"]),
            list(&["other", "public"]),
            None,
            Release,
        ),
        (
            "Int for Float slot",
            Value::Concrete(ConcreteValue::Int(1)),
            Value::Concrete(ConcreteValue::Float(1.0.try_into().unwrap())),
            Some(PatternAttributeType::float()),
            Release,
        ),
        // Command-path measurements pin these two as unequal at the state seam.
        (
            "Duration versus persisted number",
            Value::Concrete(ConcreteValue::Duration(std::time::Duration::from_secs(60))),
            Value::Concrete(ConcreteValue::Int(60)),
            Some(PatternAttributeType::duration()),
            Protect,
        ),
        (
            "non-empty provider-defaulted field",
            desired_map,
            provider_map,
            Some(map_type),
            Protect,
        ),
    ];
    for (label, desired, material, attr_type, expected) in cases {
        let resource = resolved(
            &Resource::with_provider("mock", "test.resource", "sink", None)
                .with_attribute("computed", desired),
        );
        let schema = attr_type.map(|attr_type| {
            PatternResourceSchema::new("test.resource")
                .attribute(PatternAttributeSchema::optional("computed", attr_type).build())
                .validate()
                .unwrap()
        });
        let previous = PersistedValue::encode_desired_value(
            &Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(string("prior")),
            )),
            None,
        )
        .unwrap();
        let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
            .unwrap()
            .with_attribute("computed", previous.as_json().clone());
        let provider: State = State::existing(
            resource.id.clone(),
            HashMap::from([("computed".into(), material)]),
        )
        .with_identifier("sink-id");
        let desired =
            FinalDesiredValues::for_test([(resource.id.clone(), resource.attributes.clone())]);
        for basis in [RowBasis::Carried, RowBasis::Imported] {
            let row = ResourceState::from_provider_state_with_final_desired(
                &resource,
                &provider,
                Some(&existing),
                schema.as_ref().map(|schema| schema.as_schema()),
                basis,
                Some(&desired),
                None,
                &exact_comparison_context(),
            )
            .unwrap();
            let released = row
                .persisted_attributes()
                .unwrap()
                .get("computed")
                .unwrap()
                .secret_hash()
                .is_none();
            assert_eq!(
                released,
                expected == Release,
                "{label}, {basis:?}: release follows the fresh-plan comparison"
            );
        }
    }
}

#[test]
fn previous_secret_hash_release_empty_structs_follow_fresh_plan_comparison() {
    use PreviousSecretHashDecision::{Protect, Release};
    use carina_core::value::contains_redacted_secret;

    let marker = "fixture-empty-struct-secret-4925";
    let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let object = |key: &str, value| {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(key.into(), value)])))
    };
    let empty: Value = Value::Concrete(ConcreteValue::Map(IndexMap::new()));
    let nested_empty = object("nested", empty.clone());
    let empty_list = object("list", Value::Concrete(ConcreteValue::List(vec![])));
    let non_empty = object("nested", object("value", string("public")));
    let schema = PatternResourceSchema::new("test.resource")
        .attribute(
            PatternAttributeSchema::optional(
                "computed",
                PatternAttributeType::struct_(
                    "Config",
                    vec![
                        PatternStructField::optional(
                            "nested",
                            PatternAttributeType::struct_(
                                "Nested",
                                vec![
                                    PatternStructField::optional(
                                        "value",
                                        PatternAttributeType::string(),
                                    )
                                    .build(),
                                ],
                            ),
                        )
                        .build(),
                        PatternStructField::optional(
                            "list",
                            PatternAttributeType::list(PatternAttributeType::string()),
                        )
                        .build(),
                    ],
                ),
            )
            .build(),
        )
        .validate()
        .unwrap();
    let previous = PersistedValue::encode_desired_value(
        &object(
            "nested",
            object(
                "value",
                Value::Deferred(DeferredValue::Secret(
                    carina_core::resource::SecretPayload::from_observation(string(marker)),
                )),
            ),
        ),
        None,
    )
    .unwrap();
    let existing = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("computed", previous.as_json().clone());
    assert!(contains_redacted_secret(
        &existing
            .persisted_attributes()
            .unwrap()
            .get("computed")
            .unwrap()
    ));

    // Each row lists the provider value before the final desired value.
    let cases = [
        ("empty structs", empty.clone(), empty.clone(), Release),
        (
            "nested empty provider",
            nested_empty.clone(),
            empty.clone(),
            Release,
        ),
        ("nested empty desired", empty.clone(), nested_empty, Release),
        (
            "empty provider and desired empty list",
            empty.clone(),
            empty_list.clone(),
            Protect,
        ),
        (
            "provider empty list and empty desired",
            empty_list,
            empty.clone(),
            Protect,
        ),
        (
            "empty provider and non-empty desired",
            empty.clone(),
            non_empty.clone(),
            Protect,
        ),
        (
            "non-empty provider and empty desired",
            non_empty,
            empty,
            Protect,
        ),
    ];
    for (label, provider_value, desired_value, expected) in cases {
        let resource = resolved(
            &Resource::with_provider("mock", "test.resource", "sink", None)
                .with_attribute("computed", desired_value),
        );
        let desired =
            FinalDesiredValues::for_test([(resource.id.clone(), resource.attributes.clone())]);
        let provider_encoded =
            PersistedValue::encode_provider_value(&provider_value, None).unwrap();
        let authority = PreviousSecretHashAuthority::MatchingFinalDesiredValue {
            previous: existing.persisted_attributes().unwrap(),
            desired: desired.get(&resource.id).unwrap(),
        };
        let decision = SelectedStateAttributes::decide_previous_secret_hash(
            &authority,
            "computed",
            PreviousSecretHashInput::ProviderValue(Some(&provider_encoded)),
            Some(desired_value_comparison_for_test(Some(schema.as_schema()))),
        );
        assert_eq!(decision, expected, "{label}: canonical comparison decision");
        let provider: State = State::existing(
            resource.id.clone(),
            HashMap::from([("computed".into(), provider_value)]),
        )
        .with_identifier("sink-id");
        for basis in [RowBasis::Carried, RowBasis::Imported] {
            let row = ResourceState::from_provider_state_with_final_desired(
                &resource,
                &provider,
                Some(&existing),
                Some(schema.as_schema()),
                basis,
                Some(&desired),
                None,
                &exact_comparison_context(),
            )
            .unwrap();
            let written = row.persisted_attributes().unwrap().get("computed");
            assert_eq!(
                written.as_ref().is_some_and(contains_redacted_secret),
                expected == Protect,
                "{label}, {basis:?}: only Protect retains a hash inside the attribute",
            );
            assert!(
                !serde_json::to_string(&row).unwrap().contains(marker),
                "{label}, {basis:?}: written row must not contain secret plaintext",
            );
        }
    }
}

#[test]
fn current_state_round_trips_instance_variants() {
    let json = serde_json::json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": PublishedExports::CURRENT_VERSION,
        "serial": 4,
        "lineage": "test-lineage",
        "carina_version": "test",
        "resources": [
            {
                "resource_type": "test.Resource",
                "identity": "none",
                "provider": "mock",
                "current": { "kind": "none" },
                "deposed": [{
                    "key": "00000000-0000-4000-8000-000000000001",
                    "identifier": "old",
                    "attributes": {},
                    "dependency_bindings": []
                }]
            },
            {
                "resource_type": "test.Resource",
                "identity": "applied",
                "provider": "mock",
                "current": {
                    "kind": "applied",
                    "identifier": "cloud-id",
                    "attributes": { "name": "example" },
                    "write_only_attributes": ["password"],
                    "partial_read": null, "nested_write_only": {}
                }
            },
            {
                "resource_type": "test.Resource",
                "identity": "pending",
                "provider": "mock",
                "current": {
                    "kind": "create_in_flight",
                    "envelope": {
                        "token": "opaque-token",
                        "identifier": null,
                        "write_only": {},
                        "secrets": {}
                    },
                    "started_at": "2026-10-23T08:00:00Z"
                }
            },
            {
                "resource_type": "test.Resource",
                "identity": "missing",
                "provider": "mock",
                "current": {
                    "kind": "missing_identifier",
                    "attributes": { "name": "unknown-owner" }, "nested_write_only": {}
                }
            }
        ],
        "exports": {}
    });

    let state = load_state(&json.to_string()).expect("current state loads");
    assert!(matches!(
        state.resources()[0].current(),
        CurrentInstance::None
    ));
    assert!(matches!(
        state.resources()[1].current(),
        CurrentInstance::Applied { .. }
    ));
    assert!(matches!(
        state.resources()[2].current(),
        CurrentInstance::CreateInFlight { .. }
    ));
    assert!(matches!(
        state.resources()[3].current(),
        CurrentInstance::MissingIdentifier { .. }
    ));

    let encoded = serde_json::to_string(&state).expect("current state must serialize");
    let reloaded = load_state(&encoded).expect("serialized current state must reload");
    assert_eq!(
        serde_json::to_value(&state).unwrap(),
        serde_json::to_value(&reloaded).unwrap()
    );
}

#[test]
fn current_state_preserves_write_only_partial_and_deposed_fields() {
    let mut row = persisted_resource("mock", "test.Resource", "main");
    row["current"]["identifier"] = serde_json::json!("cloud-id");
    row["current"]["attributes"] = serde_json::json!({"name":"example", "password":"masked"});
    row["current"]["write_only_attributes"] = serde_json::json!(["password"]);
    row["current"]["partial_read"] = serde_json::json!({
        "pending": {"reason": {"kind":"incomplete", "detail":"provider read omitted status"}},
        "missing_attributes": ["status"]
    });
    row["directives"] = serde_json::json!({"depends_on":[{
        "provider":"mock", "resource_type":"test.Dependency", "identity":"upstream"
    }]});
    row["deposed"] = serde_json::json!([{
        "key":"00000000-0000-4000-8000-000000000002", "identifier":"old-id",
        "attributes":{"name":"old"}, "dependency_bindings":[]
    }]);
    let state = load_state(&state_json_with_resources(vec![row])).unwrap();
    let CurrentInstance::Applied {
        identifier,
        attributes,
        partial_read,
    } = state.resources()[0].current()
    else {
        panic!("current row must be applied")
    };
    let write_only_attributes = attributes.write_only_attributes();
    let nested_write_only = attributes.nested_write_only();
    assert_eq!(identifier.as_str(), "cloud-id");
    assert!(attributes.contains_key("password"));
    assert_eq!(write_only_attributes, &["password"]);
    assert!(nested_write_only.is_empty());
    assert!(partial_read.is_some());
    assert_eq!(state.resources()[0].deposed.len(), 1);
    assert_eq!(
        state.resources()[0].directives.depends_on,
        fixture_persisted_dependencies(["upstream"]).to_persisted()
    );
    let reloaded = load_state(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(state).unwrap(),
        serde_json::to_value(reloaded).unwrap()
    );
}

#[test]
fn previous_secret_hash_release_uses_prepared_final_comparison() {
    use carina_core::validation::admission::final_input::FinalPlanInputs;

    let desired = Value::Concrete(ConcreteValue::Int(1));
    let resource = resolved(
        &Resource::with_provider("mock", "test.resource", "sink", None)
            .with_attribute("computed", desired.clone()),
    );
    let schema = PatternResourceSchema::new("test.resource")
        .attribute(
            PatternAttributeSchema::optional("computed", PatternAttributeType::float()).build(),
        )
        .validate()
        .unwrap();
    let mut schemas = carina_core::schema::SchemaRegistry::new();
    schemas.insert("mock", schema.clone());
    let bindings = carina_core::binding_index::ResolvedBindings::default();
    let final_desired = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            // This production constructor attaches Some(resource, references),
            // unlike FinalDesiredValues::for_test's observation fallback.
            FinalPlanInputs::admit_for_test(
                vec![resource.clone()],
                vec![],
                &schemas,
                &bindings,
                session,
            )
            .unwrap()
            .desired_values(&carina_core::references::prepare_empty_for_tests())
        },
    );
    let old = PersistedValue::encode_desired_value(
        &Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(desired),
        )),
        None,
    )
    .unwrap();
    let previous = ResourceState::try_applied("test.resource", "sink", "mock", "sink-id")
        .unwrap()
        .with_attribute("computed", old.as_json().clone());
    for basis in [RowBasis::Carried, RowBasis::Imported] {
        for (number, protected) in [(1.0, false), (2.0, true)] {
            let provider: State = State::existing(
                resource.id.clone(),
                HashMap::from([(
                    "computed".into(),
                    Value::Concrete(ConcreteValue::Float(number.try_into().unwrap())),
                )]),
            )
            .with_identifier("sink-id");
            let row = ResourceState::from_provider_state_with_final_desired(
                &resource,
                &provider,
                Some(&previous),
                Some(schema.as_schema()),
                basis,
                Some(&final_desired),
                None,
                &exact_comparison_context(),
            )
            .unwrap();
            assert_eq!(
                row.persisted_attributes()
                    .unwrap()
                    .get("computed")
                    .unwrap()
                    .secret_hash()
                    .is_some(),
                protected,
                "prepared comparison must release typed equality and protect inequality"
            );
        }
    }
}

/// Inspect the wire encoding in assertions without exporting a raw-record API.
trait StoredAuthoringAssertions {
    fn authored_for_assertion(&self) -> carina_core::explicit::ExplicitFields;
    fn pending_for_assertion(&self) -> Option<carina_core::explicit::PendingRemovals>;
}

impl StoredAuthoringAssertions for carina_core::explicit::StoredExplicit {
    fn authored_for_assertion(&self) -> carina_core::explicit::ExplicitFields {
        let encoded = serde_json::to_value(self).unwrap();
        encoded
            .get("explicit")
            .cloned()
            .map(|value| serde_json::from_value(value).unwrap())
            .unwrap_or_default()
    }

    fn pending_for_assertion(&self) -> Option<carina_core::explicit::PendingRemovals> {
        let encoded = serde_json::to_value(self).unwrap();
        serde_json::from_value(encoded["pending_removals"].clone()).unwrap()
    }
}

fn stored_authoring_fixture(
    explicit: carina_core::explicit::ExplicitFields,
    pending_removals: Option<carina_core::explicit::PendingRemovals>,
) -> carina_core::explicit::StoredExplicit {
    let row: carina_core::state_document::DecodedResourceState =
        serde_json::from_value(serde_json::json!({
            "resource_type": "test.Resource",
            "identity": "fixture",
            "provider": "mock",
            "current": { "kind": "none" },
            "explicit": explicit,
            "pending_removals": pending_removals,
        }))
        .unwrap();
    row.stored_explicit
}

#[test]
fn name_record_admission_recognizes_prefix_before_unknown_destination() {
    use carina_core::{
        name_override::NameOverrideAdmitted,
        resource::{ConcreteValue, Resource, Value},
    };
    let mut resource: Resource = Resource::with_provider("mock", "test.resource", "r", None);
    resource.prefixes.insert("name".into(), "a-".into());
    // Prefix canonicalization owns a destination that is not known yet.
    resource.set_attr(
        "name",
        Value::Deferred(carina_core::resource::DeferredValue::ResourceRef {
            path: carina_core::resource::AccessPath::new("new", "identifier")
                .resolve_root_for_test(),
        }),
    );
    let records = std::collections::HashMap::from([(
        resource.id.clone(),
        std::collections::HashMap::from([(
            "name".into(),
            NameOverride {
                temp_value: "a-old".into(),
                original_value: Some("a".into()),
            },
        )]),
    )]);
    let (_, cleanup) = NameOverrideAdmitted::admit(vec![resource.clone()], &records).unwrap();
    assert!(!cleanup.is_empty());
    resource.set_attr("name", Value::Concrete(ConcreteValue::String("a".into())));
    // A prior concrete destination must not conceal the authored prefix either.
    assert!(NameOverrideAdmitted::admit(vec![resource.clone()], &records).is_ok());
    let mut legacy = records;
    legacy
        .get_mut(&resource.id)
        .unwrap()
        .get_mut("name")
        .unwrap()
        .original_value = None;
    assert!(NameOverrideAdmitted::admit(vec![resource], &legacy).is_err());
}
