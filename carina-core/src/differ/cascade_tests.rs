use super::*;
use crate::schema::{PatternAttributeSchema, PatternAttributeType, PatternResourceSchema};
use std::ops::Deref;

use crate::resource::{ResolvedDependencies, ResolvedResourceId};
use std::collections::HashSet;

use crate::plan::{
    PlanErrorKind, PreventDestroyAction, PreventDestroySource, ReplacementCannotCoexistError,
};
use crate::resource::{
    ExpandedConcreteValue as ConcreteValue, ExpandedDeferredValue as DeferredValue,
    ExpandedResource as Resource, ExpandedValue as Value, ResourceIdentity,
    absolute_binding_address_for_test as absolute_binding,
};
use crate::schema::{AttributeSchema, AttributeType, ResourceSchema, StructField};
use indexmap::IndexMap;

fn string(value: &str) -> Value {
    Value::Concrete(ConcreteValue::String(value.to_string().into()))
}

fn ref_value(binding: &str, attribute: &str) -> Value {
    Value::root_resource_ref(binding.to_string(), attribute.to_string(), vec![])
}

fn state(id: &ResourceId, attrs: &[(&str, Value)], identifier: &str) -> State {
    State::existing(
        id.clone(),
        attrs
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .map(|(key, value)| (key, value.to_snapshot()))
            .collect::<std::collections::BTreeMap<_, _>>(),
    )
    .with_identifier(identifier)
}

pub(super) fn base_schemas(subnet_vpc_id_create_only: bool) -> SchemaRegistry {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::provider_populated(
                    "vpc_id",
                    PatternAttributeType::string(),
                )
                .build(),
            )
            .with_unique_name_attribute("name"))
        .validate()
        .expect("schema fixture must be valid"),
    );

    schemas.insert("", subnet_schema(subnet_vpc_id_create_only, false));
    schemas
}

fn subnet_schema(
    subnet_vpc_id_create_only: bool,
    default_prevent_destroy: bool,
) -> crate::schema::ValidatedResourceSchema {
    let vpc_id = if subnet_vpc_id_create_only {
        PatternAttributeSchema::required("vpc_id", PatternAttributeType::string())
            .create_only()
            .build()
    } else {
        PatternAttributeSchema::required("vpc_id", PatternAttributeType::string()).build()
    };
    let schema = PatternResourceSchema::new("ec2.Subnet")
        .attribute(
            PatternAttributeSchema::optional("name", PatternAttributeType::string())
                .create_only()
                .build(),
        )
        .attribute(vpc_id)
        .attribute(
            PatternAttributeSchema::required("cidr_block", PatternAttributeType::string()).build(),
        )
        .attribute(PatternAttributeSchema::optional("tags", PatternAttributeType::string()).build())
        .attribute(
            PatternAttributeSchema::optional("availability_zone", PatternAttributeType::string())
                .create_only()
                .build(),
        )
        .with_unique_name_attribute("name");
    let schema = if default_prevent_destroy {
        schema.default_prevent_destroy()
    } else {
        schema
    };
    schema.validate().expect("schema fixture must be valid")
}

pub(super) fn vpc_resources(create_before_destroy: bool) -> (Resource, Resource) {
    let mut unresolved = Resource::new("ec2.Vpc", "my-vpc")
        .with_root_binding("vpc")
        .with_attribute("name", string("vpc-main"))
        .with_attribute("cidr_block", string("10.1.0.0/16"));
    unresolved.directives.create_before_destroy = create_before_destroy;
    unresolved.prefixes.insert("name".into(), "vpc-".into());
    (unresolved.clone(), unresolved)
}

pub(super) fn subnet_resources(
    _vpc_ref_create_only: bool,
    independent_update: bool,
) -> (Resource, Resource) {
    let mut unresolved = Resource::new("ec2.Subnet", "my-subnet")
        .with_root_binding("subnet")
        .with_attribute("name", string("subnet-main"))
        .with_attribute("vpc_id", ref_value("vpc", "vpc_id"))
        .with_attribute("cidr_block", string("10.1.1.0/24"))
        .with_attribute(
            "tags",
            string(if independent_update {
                "new-tag"
            } else {
                "old-tag"
            }),
        )
        .with_attribute("availability_zone", string("us-east-1a"));
    let mut managed = Resource::new("ec2.Subnet", "my-subnet")
        .with_root_binding("subnet")
        .with_attribute("name", string("subnet-main"))
        .with_attribute("vpc_id", string("vpc-old"))
        .with_attribute("cidr_block", string("10.1.1.0/24"))
        .with_attribute(
            "tags",
            string(if independent_update {
                "new-tag"
            } else {
                "old-tag"
            }),
        )
        .with_attribute("availability_zone", string("us-east-1a"));
    managed.prefixes.insert("name".into(), "subnet-".into());
    unresolved.prefixes.insert("name".into(), "subnet-".into());
    (managed, unresolved)
}

fn plan_for(
    managed: Vec<Resource>,
    unresolved: Vec<Resource>,
    current_states: HashMap<ResourceId, State>,
    schemas: &SchemaRegistry,
) -> Plan {
    let resolve = |resources: Vec<Resource>| {
        let graph = crate::resolved_graph::ExpandedBindingIndex::for_test_resources(&resources)
            .expect("cascade test graph must resolve");
        resources
            .into_iter()
            .map(|resource| graph.resolve_resource(resource, schemas))
            .collect::<Result<Vec<_>, _>>()
            .expect("cascade test resources and ignore paths must resolve")
    };
    let unresolved = resolve(unresolved);
    let resolved = resolve(managed);
    plan_from_resolved_fixture(resolved, unresolved, current_states, schemas)
}

fn plan_from_resolved_fixture(
    resolved: Vec<ResolvedResource>,
    unresolved: Vec<ResolvedResource>,
    current_states: HashMap<ResourceId, State>,
    schemas: &SchemaRegistry,
) -> Plan {
    plan_from_resolved_fixture_with_explicit(
        resolved,
        unresolved,
        current_states,
        schemas,
        &HashMap::new(),
    )
}

fn plan_from_resolved_fixture_with_explicit(
    resolved: Vec<ResolvedResource>,
    unresolved: Vec<ResolvedResource>,
    current_states: HashMap<ResourceId, State>,
    schemas: &SchemaRegistry,
    prev_explicit: &HashMap<ResourceId, crate::explicit::ExplicitFieldsView>,
) -> Plan {
    let (schemas, provider) = crate::provider::comparison_fixture_for_test(
        schemas,
        resolved.iter().map(|resource| &resource.id),
    );
    let plan_input_states =
        crate::resource::into_plan_input_current_map_from_states(current_states, &schemas, &[]);
    let desired = crate::resource::plan_input_desired_resources(&resolved, &schemas);
    create_plan_with_cascades(
        &desired,
        CascadeDependents::new(
            &crate::differ::CascadeSource::from_resolved_provenance(&unresolved),
            ResolvedDeferredCreateTargets::default(),
            &crate::data_source_value::DataSourceValues::empty(),
        ),
        &[],
        &provider,
        crate::differ::PlanPriorStates::new(&plan_input_states, &crate::differ::Orphans::new()),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        prev_explicit,
        &[],
        &HashSet::new(),
        &crate::identifier::OtherInstanceMatches::empty(),
        &crate::references::prepare_empty_for_tests(),
    )
    .expect("test provider hints should succeed")
    .finish(std::iter::empty(), |_| {})
    .deref()
    .clone()
}

pub(super) fn standard_states() -> HashMap<ResourceId, State> {
    let vpc_id = ResourceId::with_identity("ec2.Vpc", "my-vpc");
    let subnet_id = ResourceId::with_identity("ec2.Subnet", "my-subnet");
    HashMap::from([
        (
            vpc_id.clone(),
            state(
                &vpc_id,
                &[
                    ("name", string("vpc-main")),
                    ("cidr_block", string("10.0.0.0/16")),
                    ("vpc_id", string("vpc-old")),
                ],
                "vpc-old",
            ),
        ),
        (
            subnet_id.clone(),
            state(
                &subnet_id,
                &[
                    ("name", string("subnet-main")),
                    ("vpc_id", string("vpc-old")),
                    ("cidr_block", string("10.1.1.0/24")),
                    ("tags", string("old-tag")),
                    ("availability_zone", string("us-east-1a")),
                ],
                "subnet-123",
            ),
        ),
    ])
}

fn nested_subnet_resources() -> (Resource, Resource, State, ResourceSchema) {
    let id = ResourceId::with_identity("ec2.NestedSubnet", "my-subnet");
    let network = |vpc_id: Value| {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("vpc_id".to_string(), vpc_id),
            ("cidr_block".to_string(), string("10.1.1.0/24")),
        ])))
    };
    let managed = Resource::new("ec2.NestedSubnet", "my-subnet")
        .with_absolute_binding(absolute_binding("subnet"))
        .with_attribute("name", string("subnet-main"))
        .with_attribute("network", network(string("vpc-old")));
    let unresolved = Resource::new("ec2.NestedSubnet", "my-subnet")
        .with_absolute_binding(absolute_binding("subnet"))
        .with_attribute("name", string("subnet-main"))
        .with_attribute("network", network(ref_value("vpc", "vpc_id")));
    let current = state(
        &id,
        &[
            ("name", string("subnet-main")),
            ("network", network(string("vpc-old"))),
        ],
        "subnet-123",
    );
    let schema = ResourceSchema::new("ec2.NestedSubnet")
        .attribute(
            AttributeSchema::optional("name", AttributeType::string())
                .create_only()
                .build(),
        )
        .attribute(
            AttributeSchema::required(
                "network",
                AttributeType::struct_(
                    "Network",
                    vec![
                        StructField::required("vpc_id", AttributeType::string())
                            .create_only()
                            .build(),
                        StructField::required("cidr_block", AttributeType::string()).build(),
                    ],
                ),
            )
            .build(),
        )
        .with_unique_name_attribute("name");
    (managed, unresolved, current, schema)
}

fn replacement_indices(plan: &Plan, id: &ResourceId) -> (usize, usize) {
    for metadata in &plan.replace_display {
        if plan.effects()[metadata.create_idx].resource_id() == id {
            return (metadata.create_idx, metadata.delete_idx);
        }
    }
    panic!(
        "replacement metadata for {id} not found: {:?}",
        plan.effects()
    );
}

fn replacement_metadata<'a>(
    plan: &'a Plan,
    id: &ResourceId,
) -> &'a crate::plan::ReplaceDisplayMetadata {
    plan.replace_display
        .iter()
        .find(|metadata| plan.effects()[metadata.create_idx].resource_id() == id)
        .unwrap_or_else(|| panic!("replacement metadata for {id} not found"))
}

fn update_for<'a>(plan: &'a Plan, id: &ResourceId) -> Option<&'a Effect> {
    plan.effects()
        .iter()
        .find(|effect| matches!(effect, Effect::Update { to, .. } if to.id == *id))
}

fn resolved_id(id: &ResourceId) -> ResolvedResourceId {
    ResolvedResourceId::try_new(id.clone()).expect("test resource identity must be resolved")
}

fn delete_blocked_by<'a>(plan: &'a Plan, id: &ResourceId) -> &'a ResolvedDependencies {
    let (_, delete_idx) = replacement_indices(plan, id);
    match &plan.effects()[delete_idx] {
        Effect::Delete {
            blocked_by_updates, ..
        } => blocked_by_updates,
        other => panic!("expected replacement delete for {id}, got {other:?}"),
    }
}

fn replaced_reader_plan(
    source_attribute: &str,
    new_comment: &str,
    new_reader: bool,
    named_reader: bool,
) -> (Plan, ResourceId) {
    let mut schemas = base_schemas(false);
    schemas.insert(
        "",
        PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("comment", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::provider_populated(
                    "vpc_id",
                    PatternAttributeType::string(),
                )
                .build(),
            )
            .with_unique_name_attribute("name")
            .validate()
            .unwrap(),
    );
    let (mut managed_vpc, mut authored_vpc) = vpc_resources(true);
    managed_vpc
        .attributes
        .insert("comment".into(), string(new_comment));
    authored_vpc
        .attributes
        .insert("comment".into(), string(new_comment));
    let (mut managed_reader, mut authored_reader) = subnet_resources(false, false);
    if !named_reader {
        managed_reader.binding = None;
        authored_reader.binding = None;
    }
    let reader_id = managed_reader.id.clone();
    let old_value = if source_attribute == "vpc_id" {
        "vpc-old"
    } else {
        "pa-"
    };
    managed_reader
        .attributes
        .insert("vpc_id".into(), string(old_value));
    authored_reader
        .attributes
        .insert("vpc_id".into(), ref_value("vpc", source_attribute));
    let mut states = standard_states();
    states
        .get_mut(&managed_vpc.id)
        .unwrap()
        .attributes
        .insert("comment".into(), string("pa-").to_snapshot());
    states
        .get_mut(&reader_id)
        .unwrap()
        .attributes
        .insert("vpc_id".into(), string(old_value).to_snapshot());
    if new_reader {
        states.remove(&reader_id);
    }
    (
        plan_for(
            vec![managed_vpc, managed_reader],
            vec![authored_vpc, authored_reader],
            states,
            &schemas,
        ),
        reader_id,
    )
}

#[test]
fn replaced_reader_known_unchanged_named_has_no_update() {
    let (plan, id) = replaced_reader_plan("comment", "pa-", false, true);
    assert!(update_for(&plan, &id).is_none(), "{:#?}", plan.effects());
}

#[test]
fn replaced_reader_known_unchanged_anonymous_has_no_update() {
    let (plan, id) = replaced_reader_plan("comment", "pa-", false, false);
    assert!(update_for(&plan, &id).is_none(), "{:#?}", plan.effects());
}

#[test]
fn replaced_reader_known_unchanged_map_ignores_outside_key() {
    use crate::explicit::{ExplicitFieldsView, ExplicitFieldsViewNode};

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Resource")
            .attribute(
                PatternAttributeSchema::required("name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("comment", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "tags",
                    PatternAttributeType::map(PatternAttributeType::string()),
                )
                .build(),
            )
            .with_unique_name_attribute("name")
            .validate()
            .expect("map reader schema must be valid"),
    );
    let tags =
        |value: Value| Value::Concrete(ConcreteValue::Map(IndexMap::from([("a".into(), value)])));
    let producer = Resource::new("test.Resource", "r")
        .with_root_binding("r")
        .with_attribute("name", string("r2"))
        .with_attribute("comment", string("c"));
    let reader = Resource::new("test.Resource", "e")
        .with_root_binding("e")
        .with_attribute("name", string("e"))
        .with_attribute("tags", tags(string("c")));
    let mut unresolved_reader = reader.clone();
    unresolved_reader.set_attr("tags", tags(ref_value("r", "comment")));
    let previous = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::from_desired(crate::explicit::build_from_resource(&reader)),
    };
    let observed_tags = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        ("a".into(), string("c")),
        ("outside".into(), string("1")),
    ])));
    let producer_id = producer.id.clone();
    let reader_id = reader.id.clone();
    let states = HashMap::from([
        (
            producer_id.clone(),
            state(
                &producer_id,
                &[("name", string("r1")), ("comment", string("c"))],
                "r1-id",
            ),
        ),
        (
            reader_id.clone(),
            state(
                &reader_id,
                &[("name", string("e")), ("tags", observed_tags)],
                "e-id",
            ),
        ),
    ]);
    let resolve = |resources: Vec<Resource>| {
        let graph = crate::resolved_graph::ExpandedBindingIndex::for_test_resources(&resources)
            .expect("map reader graph must resolve");
        resources
            .into_iter()
            .map(|resource| graph.resolve_resource(resource, &schemas))
            .collect::<Result<Vec<_>, _>>()
            .expect("map reader resources must resolve")
    };
    let plan = plan_from_resolved_fixture_with_explicit(
        resolve(vec![producer.clone(), reader]),
        resolve(vec![producer, unresolved_reader]),
        states,
        &schemas,
        &HashMap::from([(reader_id.clone(), previous)]),
    );

    assert!(plan.errors().is_empty(), "{:#?}", plan.errors());
    assert!(
        update_for(&plan, &reader_id).is_none(),
        "outside keys must not promote an unchanged map reader: {:#?}",
        plan.effects(),
    );
    replacement_indices(&plan, &producer_id);
    assert_eq!(plan.effects().len(), 2, "only the producer is replaced");
}

#[test]
fn replacement_reader_nested_create_only_removal_uses_prior_authoring() {
    use crate::explicit::ExplicitFieldsView;
    use crate::schema::PatternStructField;

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Resource")
            .attribute(
                PatternAttributeSchema::required("name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "config",
                    PatternAttributeType::struct_(
                        "Config",
                        vec![
                            PatternStructField::optional(
                                "immutable",
                                PatternAttributeType::string(),
                            )
                            .create_only()
                            .build(),
                            PatternStructField::optional("mutable", PatternAttributeType::string())
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .with_unique_name_attribute("name")
            .validate()
            .unwrap(),
    );
    let config = |mutable: &str, immutable: bool| {
        let mut fields = IndexMap::from([("mutable".into(), string(mutable))]);
        if immutable {
            fields.insert("immutable".into(), string("fixed"));
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };
    for authored_immutable in [false, true] {
        let producer = Resource::new("test.Resource", "r")
            .with_root_binding("r")
            .with_attribute("name", string("r2"))
            .with_attribute("config", config("new", false));
        let reader = Resource::new("test.Resource", "e")
            .with_root_binding("e")
            .with_attribute("name", string("e"))
            .with_attribute("config", config("old", true));
        let mut unresolved_reader = reader.clone();
        unresolved_reader.set_attr("config", ref_value("r", "config"));
        let mut previous = reader.clone();
        previous.set_attr("config", config("old", authored_immutable));
        let records = HashMap::from([(
            reader.id.clone(),
            ExplicitFieldsView::from_desired(crate::explicit::build_from_resource(&previous)),
        )]);
        let states = HashMap::from([
            (
                producer.id.clone(),
                state(&producer.id, &[("name", string("r1"))], "r-id"),
            ),
            (
                reader.id.clone(),
                state(
                    &reader.id,
                    &[("name", string("e")), ("config", config("old", true))],
                    "e-id",
                ),
            ),
        ]);
        let resolve = |resources: Vec<Resource>| {
            let graph = crate::resolved_graph::ExpandedBindingIndex::for_test_resources(&resources)
                .unwrap();
            resources
                .into_iter()
                .map(|resource| graph.resolve_resource(resource, &schemas).unwrap())
                .collect()
        };
        let reader_id = reader.id.clone();
        let plan = plan_from_resolved_fixture_with_explicit(
            resolve(vec![producer.clone(), reader]),
            resolve(vec![producer, unresolved_reader]),
            states,
            &schemas,
            &records,
        );
        assert!(plan.errors().is_empty(), "{:#?}", plan.errors());
        if authored_immutable {
            assert!(update_for(&plan, &reader_id).is_none());
            assert_eq!(
                replacement_metadata(&plan, &reader_id)
                    .changed_create_only
                    .deref(),
                &["config".to_string()],
            );
        } else {
            assert!(update_for(&plan, &reader_id).is_some(), "{plan:#?}");
            assert_eq!(plan.summary().replace, 1);
        }
    }
}

#[test]
fn replaced_reader_provider_decided_update_retains_reference() {
    let (plan, id) = replaced_reader_plan("vpc_id", "pa-", false, true);
    let Effect::Update {
        to,
        changed_attributes,
        ..
    } = update_for(&plan, &id).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(changed_attributes, &["vpc_id"]);
    crate::assert_differ_eq!(to.attributes["vpc_id"], ref_value("vpc", "vpc_id"));
}

#[test]
fn replaced_reader_changed_written_update_uses_new_value() {
    let (plan, id) = replaced_reader_plan("comment", "pb-", false, true);
    let Effect::Update {
        to,
        changed_attributes,
        ..
    } = update_for(&plan, &id).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(changed_attributes, &["vpc_id"]);
    crate::assert_differ_eq!(to.attributes["vpc_id"], string("pb-"));
}

#[test]
fn replaced_reader_new_provider_decided_create_retains_reference() {
    let (plan, id) = replaced_reader_plan("vpc_id", "pa-", true, true);
    let to = plan
        .effects()
        .iter()
        .find_map(|effect| match effect {
            Effect::Create(to) if to.id == id => Some(to),
            _ => None,
        })
        .unwrap();
    crate::assert_differ_eq!(to.attributes["vpc_id"], ref_value("vpc", "vpc_id"));
}

#[test]
fn replaced_reader_new_written_create_uses_known_value() {
    let (plan, id) = replaced_reader_plan("comment", "pb-", true, true);
    let to = plan
        .effects()
        .iter()
        .find_map(|effect| match effect {
            Effect::Create(to) if to.id == id => Some(to),
            _ => None,
        })
        .unwrap();
    crate::assert_differ_eq!(to.attributes["vpc_id"], string("pb-"));
}

#[test]
fn cascade_dependent_updates_adds_update_for_dependent() {
    let schemas = base_schemas(false);
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let (managed_subnet, unresolved_subnet) = subnet_resources(false, false);
    let vpc_id = managed_vpc.id.clone();
    let subnet_id = managed_subnet.id.clone();

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );

    let update = update_for(&plan, &subnet_id).expect("subnet update should be added");
    match update {
        Effect::Update {
            to,
            changed_attributes,
            ..
        } => {
            assert!(changed_attributes.contains(&"vpc_id".to_string()));
            assert!(matches!(
                to.get_attr("vpc_id"),
                Some(Value::Deferred(DeferredValue::ResourceRef { .. }))
            ));
        }
        other => panic!("expected subnet update, got {other:?}"),
    }

    assert!(delete_blocked_by(&plan, &vpc_id).contains(&resolved_id(&subnet_id)));
}

#[test]
fn cascade_reuses_existing_update_for_dependent() {
    let schemas = base_schemas(false);
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let (managed_subnet, unresolved_subnet) = subnet_resources(false, true);
    let vpc_id = managed_vpc.id.clone();
    let subnet_id = managed_subnet.id.clone();

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );

    let updates: Vec<_> = plan
        .effects()
        .iter()
        .filter(|effect| matches!(effect, Effect::Update { to, .. } if to.id == subnet_id))
        .collect();
    assert_eq!(updates.len(), 1);
    match updates[0] {
        Effect::Update {
            changed_attributes, ..
        } => {
            assert!(changed_attributes.contains(&"tags".to_string()));
            assert!(changed_attributes.contains(&"vpc_id".to_string()));
        }
        other => panic!("expected subnet update, got {other:?}"),
    }
    assert!(delete_blocked_by(&plan, &vpc_id).contains(&resolved_id(&subnet_id)));
}

#[test]
fn cascade_generates_replace_when_dependent_attribute_is_create_only() {
    let schemas = base_schemas(true);
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let (managed_subnet, unresolved_subnet) = subnet_resources(true, false);
    let vpc_id = managed_vpc.id.clone();
    let subnet_id = managed_subnet.id.clone();

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );

    assert_eq!(plan.replace_display.len(), 2);
    assert!(update_for(&plan, &subnet_id).is_none());
    assert!(delete_blocked_by(&plan, &vpc_id).contains(&resolved_id(&subnet_id)));

    let metadata = replacement_metadata(&plan, &subnet_id);
    assert!(metadata.changed_create_only.contains("vpc_id"));
    assert!(
        metadata
            .cascade_ref_hints
            .contains(&("vpc_id".to_string(), "vpc.vpc_id".to_string()))
    );
}

#[test]
fn cascade_generates_replace_when_nested_create_only_field_references_replaced_resource() {
    let mut schemas = base_schemas(false);
    let (managed_subnet, unresolved_subnet, subnet_state, subnet_schema) =
        nested_subnet_resources();
    schemas.insert(
        "",
        subnet_schema
            .validate()
            .expect("nested subnet schema fixture must be valid"),
    );
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let vpc_id = managed_vpc.id.clone();
    let subnet_id = managed_subnet.id.clone();
    let mut states = standard_states();
    states.remove(&ResourceId::with_identity("ec2.Subnet", "my-subnet"));
    states.insert(subnet_id.clone(), subnet_state);

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        states,
        &schemas,
    );

    assert!(update_for(&plan, &subnet_id).is_none());
    let metadata = replacement_metadata(&plan, &subnet_id);
    assert!(metadata.changed_create_only.contains("network"));
    assert!(
        metadata
            .cascade_ref_hints
            .contains(&("network".to_string(), "vpc.vpc_id".to_string()))
    );
    assert!(delete_blocked_by(&plan, &vpc_id).contains(&resolved_id(&subnet_id)));
}

fn ignore_path(parts: &[&str]) -> crate::resource::ParsedIgnorePath {
    crate::resource::ParsedIgnorePath::new(
        parts
            .iter()
            .map(|part| crate::resource::ParsedIgnorePathSegment::Attribute((*part).to_string()))
            .collect(),
    )
}

fn ignored_reader_plan(
    ignored_create_only: bool,
    other_reference: Option<&str>,
) -> (Plan, ResourceId, ResourceId) {
    let schemas = base_schemas(ignored_create_only);
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let (mut managed_subnet, mut unresolved_subnet) = subnet_resources(ignored_create_only, false);
    let vpc_id = managed_vpc.id.clone();
    let subnet_id = managed_subnet.id.clone();
    let mut states = standard_states();
    managed_subnet.directives.ignore_changes = vec![ignore_path(&["vpc_id"])];
    unresolved_subnet.directives.ignore_changes = managed_subnet.directives.ignore_changes.clone();
    if let Some(attribute) = other_reference {
        managed_subnet
            .attributes
            .insert(attribute.into(), string("vpc-old"));
        unresolved_subnet
            .attributes
            .insert(attribute.into(), ref_value("vpc", "vpc_id"));
        states
            .get_mut(&subnet_id)
            .unwrap()
            .attributes
            .insert(attribute.into(), string("vpc-old").to_snapshot());
    }
    (
        plan_for(
            vec![managed_vpc, managed_subnet],
            vec![unresolved_vpc, unresolved_subnet],
            states,
            &schemas,
        ),
        vpc_id,
        subnet_id,
    )
}

#[test]
fn cascade_wholly_ignored_create_only_reader_has_no_effect() {
    let (plan, vpc_id, _) = ignored_reader_plan(true, None);
    assert!(!plan.has_errors(), "{:?}", plan.errors());
    assert_eq!(plan.replace_display.len(), 1);
    assert!(
        plan.effects()
            .iter()
            .all(|effect| effect.resource_id() == &vpc_id)
    );
}

#[test]
fn cascade_wholly_ignored_updatable_reader_has_no_effect() {
    let (plan, vpc_id, _) = ignored_reader_plan(false, None);
    assert!(!plan.has_errors(), "{:?}", plan.errors());
    assert_eq!(plan.replace_display.len(), 1);
    assert!(
        plan.effects()
            .iter()
            .all(|effect| effect.resource_id() == &vpc_id)
    );
}

#[test]
fn cascade_update_lists_only_the_non_ignored_reading_attribute() {
    for ignored_create_only in [false, true] {
        let (plan, _, subnet_id) = ignored_reader_plan(ignored_create_only, Some("cidr_block"));
        assert!(!plan.has_errors(), "{:?}", plan.errors());
        assert_eq!(plan.replace_display.len(), 1);
        let Effect::Update {
            changed_attributes, ..
        } = update_for(&plan, &subnet_id).expect("non-ignored reader must update")
        else {
            unreachable!()
        };
        assert_eq!(changed_attributes, &["cidr_block".to_string()]);
    }
}

#[test]
fn cascade_replace_lists_only_the_non_ignored_create_only_reading_attribute() {
    for ignored_create_only in [false, true] {
        let (plan, _, subnet_id) =
            ignored_reader_plan(ignored_create_only, Some("availability_zone"));
        assert!(!plan.has_errors(), "{:?}", plan.errors());
        assert_eq!(plan.replace_display.len(), 2);
        assert!(update_for(&plan, &subnet_id).is_none());
        let metadata = replacement_metadata(&plan, &subnet_id);
        assert_eq!(
            metadata.changed_create_only.deref(),
            &["availability_zone".to_string()]
        );
        assert_eq!(
            metadata.cascade_ref_hints,
            [("availability_zone".to_string(), "vpc.vpc_id".to_string())]
        );
    }
}

fn ignored_struct_reader_plan(keep_reference: bool) -> (Plan, ResourceId, ResourceId) {
    let mut schemas = base_schemas(false);
    let (mut managed_subnet, mut unresolved_subnet, _, _) = nested_subnet_resources();
    schemas.insert(
        "",
        ResourceSchema::new("ec2.NestedSubnet")
            .attribute(
                AttributeSchema::optional("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    "network",
                    AttributeType::struct_(
                        "Network",
                        vec![
                            StructField::optional("vpc_id", AttributeType::string())
                                .create_only()
                                .build(),
                            StructField::optional("cidr_block", AttributeType::string()).build(),
                        ],
                    ),
                )
                .build(),
            )
            .with_unique_name_attribute("name")
            .validate()
            .unwrap(),
    );
    let network = |reference: Value| {
        let mut fields = IndexMap::from([("vpc_id".to_string(), reference.clone())]);
        if keep_reference {
            fields.insert("cidr_block".into(), reference);
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };
    managed_subnet
        .attributes
        .insert("network".into(), network(string("vpc-old")));
    unresolved_subnet
        .attributes
        .insert("network".into(), network(ref_value("vpc", "vpc_id")));
    managed_subnet.directives.ignore_changes = vec![ignore_path(&["network", "vpc_id"])];
    unresolved_subnet.directives.ignore_changes = managed_subnet.directives.ignore_changes.clone();
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let vpc_id = managed_vpc.id.clone();
    let subnet_id = managed_subnet.id.clone();
    let mut states = standard_states();
    states.remove(&ResourceId::with_identity("ec2.Subnet", "my-subnet"));
    states.insert(
        subnet_id.clone(),
        state(
            &subnet_id,
            &[
                ("name", string("subnet-main")),
                ("network", network(string("vpc-old"))),
            ],
            "subnet-123",
        ),
    );
    (
        plan_for(
            vec![managed_vpc, managed_subnet],
            vec![unresolved_vpc, unresolved_subnet],
            states,
            &schemas,
        ),
        vpc_id,
        subnet_id,
    )
}

#[test]
fn cascade_struct_with_only_an_ignored_leaf_has_no_effect() {
    let (plan, vpc_id, _) = ignored_struct_reader_plan(false);
    assert!(!plan.has_errors(), "{:?}", plan.errors());
    assert_eq!(plan.replace_display.len(), 1);
    assert!(
        plan.effects()
            .iter()
            .all(|effect| effect.resource_id() == &vpc_id)
    );
}

#[test]
fn cascade_partially_ignored_struct_with_another_reading_leaf_still_updates() {
    let (plan, _, subnet_id) = ignored_struct_reader_plan(true);
    assert!(!plan.has_errors(), "{:?}", plan.errors());
    assert_eq!(plan.replace_display.len(), 1);
    let Effect::Update {
        changed_attributes, ..
    } = update_for(&plan, &subnet_id).expect("non-ignored leaf must update")
    else {
        unreachable!()
    };
    assert_eq!(changed_attributes, &["network".to_string()]);
}

#[test]
fn cascade_replace_keeps_new_create_only_consumer_as_create() {
    let schemas = base_schemas(true);
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let (managed_subnet, unresolved_subnet) = subnet_resources(true, false);
    let vpc_id = managed_vpc.id.clone();
    let subnet_id = managed_subnet.id.clone();
    let mut states = standard_states();
    states.insert(subnet_id.clone(), State::not_found(subnet_id.clone()));

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        states,
        &schemas,
    );

    assert!(
        plan.errors().is_empty(),
        "unexpected errors: {:?}",
        plan.errors()
    );
    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Create(resource) if resource.id == subnet_id)),
        "the new consumer must remain a Create: {:?}",
        plan.effects(),
    );
    assert_eq!(plan.replace_display.len(), 1);
    assert_eq!(
        plan.effects()[replacement_metadata(&plan, &vpc_id).create_idx].resource_id(),
        &vpc_id,
    );
}

#[test]
fn cascade_merges_with_existing_replace_direct_change_plus_cascade() {
    let schemas = base_schemas(true);
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let (mut managed_subnet, mut unresolved_subnet) = subnet_resources(true, false);
    managed_subnet.set_attr("availability_zone", string("us-east-1b"));
    unresolved_subnet.set_attr("availability_zone", string("us-east-1b"));
    let subnet_id = managed_subnet.id.clone();

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );

    let metadata = replacement_metadata(&plan, &subnet_id);
    assert!(metadata.changed_create_only.contains("availability_zone"));
    assert!(metadata.changed_create_only.contains("vpc_id"));
    assert!(
        metadata
            .cascade_ref_hints
            .contains(&("vpc_id".to_string(), "vpc.vpc_id".to_string()))
    );
}

#[test]
fn cascade_upgrades_update_to_replace_when_ref_is_create_only() {
    let schemas = base_schemas(true);
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let (managed_subnet, unresolved_subnet) = subnet_resources(true, true);
    let subnet_id = managed_subnet.id.clone();

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );

    assert!(update_for(&plan, &subnet_id).is_none());
    assert!(
        replacement_metadata(&plan, &subnet_id)
            .changed_create_only
            .contains("vpc_id")
    );
}

#[test]
fn auto_detect_create_before_destroy_when_resource_has_dependents() {
    let schemas = base_schemas(false);
    let (managed_vpc, unresolved_vpc) = vpc_resources(false);
    let (managed_subnet, unresolved_subnet) = subnet_resources(false, false);
    let vpc_id = managed_vpc.id.clone();

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );

    let metadata = replacement_metadata(&plan, &vpc_id);
    assert!(metadata.create_before_destroy);

    let (mut managed_vpc, mut unresolved_vpc) = vpc_resources(false);
    managed_vpc.prefixes.remove("name");
    unresolved_vpc.prefixes.remove("name");
    let (managed_subnet, unresolved_subnet) = subnet_resources(false, false);
    let rejected = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );
    assert!(rejected.errors().iter().any(|error| error.resource_id == vpc_id && matches!(&error.kind,
        PlanErrorKind::CreateBeforeDestroyRequiredByDependent { cause: crate::plan::CreateBeforeDestroyError::UnchangedUniqueName(cause), .. }
            if cause.attribute == "name" && cause.value == "vpc-main")));
}

#[test]
fn cascade_prevent_destroy_blocks_promotion_to_replace() {
    let schemas = base_schemas(true);
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let (managed_subnet, mut unresolved_subnet) = subnet_resources(true, false);
    unresolved_subnet.directives.set_prevent_destroy(true);
    let subnet_id = managed_subnet.id.clone();

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );

    assert!(plan.has_errors());
    assert_eq!(plan.errors()[0].resource_id, subnet_id);
    assert_eq!(
        &plan.errors()[0].kind,
        &PlanErrorKind::PreventDestroy {
            action: PreventDestroyAction::CascadeReplace,
            source: PreventDestroySource::ExplicitDirective,
        }
    );
    assert!(
        plan.replace_display
            .iter()
            .all(|metadata| { plan.effects()[metadata.create_idx].resource_id() != &subnet_id })
    );
}

#[test]
fn issue_4677_consumer_protection_precedes_unique_name_admission() {
    let schemas = base_schemas(true);
    let (managed_vpc, mut unresolved_vpc) = vpc_resources(false);
    unresolved_vpc.prefixes.clear();
    let (managed_subnet, mut unresolved_subnet) = subnet_resources(true, false);
    unresolved_subnet.directives.set_prevent_destroy(true);
    let subnet_id = managed_subnet.id.clone();

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );

    assert_eq!(plan.errors().len(), 1, "{:?}", plan.errors());
    assert_eq!(plan.errors()[0].resource_id, subnet_id);
    assert_eq!(
        plan.errors()[0].kind,
        PlanErrorKind::PreventDestroy {
            action: PreventDestroyAction::CascadeReplace,
            source: PreventDestroySource::ExplicitDirective,
        }
    );
}

#[test]
fn cascade_replace_honors_schema_default_and_explicit_false_opt_out() {
    let mut schemas = base_schemas(true);
    schemas.insert("", subnet_schema(true, true));
    let (managed_vpc, unresolved_vpc) = vpc_resources(true);
    let (managed_subnet, unresolved_subnet) = subnet_resources(true, false);
    let subnet_id = managed_subnet.id.clone();

    let protected_plan = plan_for(
        vec![managed_vpc.clone(), managed_subnet.clone()],
        vec![unresolved_vpc.clone(), unresolved_subnet.clone()],
        standard_states(),
        &schemas,
    );
    assert_eq!(
        protected_plan.errors()[0].kind,
        PlanErrorKind::PreventDestroy {
            action: PreventDestroyAction::CascadeReplace,
            source: PreventDestroySource::SchemaDefault,
        }
    );
    assert!(
        protected_plan.replace_display.iter().all(|metadata| {
            protected_plan.effects()[metadata.create_idx].resource_id() != &subnet_id
        }),
        "schema-default protection must stop cascade promotion"
    );

    let mut opted_out_subnet = unresolved_subnet;
    opted_out_subnet.directives.set_prevent_destroy(false);
    let opted_out_plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, opted_out_subnet],
        standard_states(),
        &schemas,
    );
    assert!(
        opted_out_plan.errors().is_empty(),
        "literal false must permit the cascade replacement: {:?}",
        opted_out_plan.errors()
    );
    assert!(
        opted_out_plan.replace_display.iter().any(|metadata| {
            opted_out_plan.effects()[metadata.create_idx].resource_id() == &subnet_id
        }),
        "literal false must allow the dependent cascade replacement"
    );
}

#[test]
fn auto_promote_with_missing_unique_name_attribute_emits_plan_error() {
    let mut schemas = base_schemas(false);
    schemas.insert(
        "",
        (PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .create_only()
                    .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    let (managed_vpc, unresolved_vpc) = vpc_resources(false);
    let (managed_subnet, unresolved_subnet) = subnet_resources(false, false);
    let vpc_id = managed_vpc.id.clone();

    let plan = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );

    assert!(plan.has_errors());
    assert_eq!(plan.errors()[0].resource_id, vpc_id);
    assert_eq!(
        &plan.errors()[0].kind,
        &PlanErrorKind::CreateBeforeDestroyRequiredByDependent {
            dependents: crate::replacement::Dependent::new(ResolvedResourceId::with_identity(
                "ec2.Subnet",
                "my-subnet"
            ))
            .into(),
            cause: ReplacementCannotCoexistError {
                resource_type: "ec2.Vpc".to_string(),
                resource_identity: "vpc".to_string(),
            }
            .into(),
        }
    );
    assert_eq!(
        plan.errors()[0]
            .display_with_project_dir(std::path::Path::new("."))
            .to_string(),
        "ec2.Vpc.my-vpc: resource type 'ec2.Vpc' does not support create_before_destroy: the replacement cannot coexist with the original; create_before_destroy required by dependent `ec2.Subnet.my-subnet`"
    );
}

#[test]
fn chained_cbd_middle_binding_distinct_from_identity_auto_promoted() {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("test.Producer")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("shape", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::provider_populated(
                    "producer_id",
                    PatternAttributeType::string(),
                )
                .build(),
            )
            .with_unique_name_attribute("name"))
        .validate()
        .expect("schema fixture must be valid"),
    );
    schemas.insert(
        "",
        (PatternResourceSchema::new("test.Middle")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("a_id", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::provider_populated("b_id", PatternAttributeType::string())
                    .build(),
            )
            .with_unique_name_attribute("name"))
        .validate()
        .expect("schema fixture must be valid"),
    );
    schemas.insert(
        "",
        (PatternResourceSchema::new("test.Consumer")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("b_id", PatternAttributeType::string()).build(),
            )
            .with_unique_name_attribute("name"))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let mut producer = Resource::new("test.Producer", "producer")
        .with_root_binding("a")
        .with_attribute("name", string("producer"))
        .with_attribute("shape", string("new"));
    producer.directives.create_before_destroy = true;
    producer.prefixes.insert("name".into(), "producer".into());
    let unresolved_producer = producer.clone();

    let mut managed_middle = Resource::new("test.Middle", "anon-b")
        .with_root_binding("middle")
        .with_attribute("name", string("middle"))
        .with_attribute("a_id", string("a-old"));
    let mut unresolved_middle = Resource::new("test.Middle", "anon-b")
        .with_root_binding("middle")
        .with_attribute("name", string("middle"))
        .with_attribute("a_id", ref_value("a", "producer_id"));

    managed_middle
        .prefixes
        .insert("name".into(), "middle".into());
    unresolved_middle
        .prefixes
        .insert("name".into(), "middle".into());
    let managed_consumer = Resource::new("test.Consumer", "consumer")
        .with_root_binding("c")
        .with_attribute("name", string("consumer"))
        .with_attribute("b_id", string("b-old"));
    let unresolved_consumer = Resource::new("test.Consumer", "consumer")
        .with_root_binding("c")
        .with_attribute("name", string("consumer"))
        .with_attribute("b_id", ref_value("middle", "b_id"));

    let producer_id = producer.id.clone();
    let middle_id = managed_middle.id.clone();
    let consumer_id = managed_consumer.id.clone();
    let states = HashMap::from([
        (
            producer_id.clone(),
            state(
                &producer_id,
                &[
                    ("name", string("producer")),
                    ("shape", string("old")),
                    ("producer_id", string("a-old")),
                ],
                "a-old",
            ),
        ),
        (
            middle_id.clone(),
            state(
                &middle_id,
                &[
                    ("name", string("middle")),
                    ("a_id", string("a-old")),
                    ("b_id", string("b-old")),
                ],
                "b-old",
            ),
        ),
        (
            consumer_id.clone(),
            state(
                &consumer_id,
                &[("name", string("consumer")), ("b_id", string("b-old"))],
                "c-old",
            ),
        ),
    ]);

    let plan = plan_for(
        vec![producer, managed_middle, managed_consumer],
        vec![unresolved_producer, unresolved_middle, unresolved_consumer],
        states,
        &schemas,
    );

    assert_eq!(plan.replace_display.len(), 2);
    assert!(replacement_metadata(&plan, &middle_id).create_before_destroy);
    assert!(update_for(&plan, &consumer_id).is_some());
    assert!(
        delete_blocked_by(&plan, &producer_id).contains(&resolved_id(&middle_id)),
        "producer delete should wait for the middle replacement's resource identity"
    );
    assert!(
        delete_blocked_by(&plan, &middle_id).contains(&resolved_id(&consumer_id)),
        "middle delete should wait for downstream consumer update"
    );
}

const COLLIDING_BINDING: &str = "mock_test_replaceable_deadbeef";

struct BindingIdentityCollisionFixture {
    plan: Plan,
    unresolved: Vec<Resource>,
    anonymous_id: ResourceId,
    consumer_id: ResourceId,
}

fn binding_identity_collision_fixture() -> BindingIdentityCollisionFixture {
    let mut directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    directory.push("tests/fixtures/dependency_key_collision");
    let parsed = crate::config_loader::parse_directory(
        &crate::paths::ResolvedPath::new(&directory).unwrap(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("multi-file collision fixture parses");
    let parsed = crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            crate::module_resolver::resolve_modules_providerless(
                parsed,
                &crate::paths::ResolvedPath::new(&directory).unwrap(),
                session,
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("multi-file collision fixture crosses root expansion")
        },
    )
    .into_expanded(
        &crate::schema::SchemaRegistry::new(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("collision fixture contains no parser placeholders");
    let mut unresolved = parsed.resources;

    let anonymous = unresolved
        .iter_mut()
        .find(|resource| {
            resource.id.resource_type == "test.replaceable" && resource.binding.is_none()
        })
        .expect("fixture contains the anonymous replaceable resource");
    anonymous
        .id
        .set_identity(ResourceIdentity::new(COLLIDING_BINDING));
    let anonymous_id = anonymous.id.clone();

    let consumer_id = unresolved
        .iter()
        .find(|resource| {
            resource
                .binding
                .as_ref()
                .is_some_and(|binding| binding.as_str() == "consumer")
        })
        .expect("fixture contains the consumer binding")
        .id
        .clone();

    let mut managed = unresolved.clone();
    let managed_consumer = managed
        .iter_mut()
        .find(|resource| resource.id == consumer_id)
        .expect("managed fixture contains consumer");
    managed_consumer.set_attr("anchor_id", string("anchor-id"));

    let anchor_id = managed
        .iter()
        .find(|resource| {
            resource
                .binding
                .as_ref()
                .is_some_and(|binding| binding.as_str() == COLLIDING_BINDING)
        })
        .expect("fixture contains the colliding let binding")
        .id
        .clone();

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        (ResourceSchema::new("test.replaceable")
            .attribute(
                AttributeSchema::required("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::required("shape", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .with_unique_name_attribute("name"))
        .validate()
        .expect("replaceable fixture schema is valid"),
    );
    schemas.insert(
        "mock",
        ResourceSchema::new("test.anchor")
            .attribute(AttributeSchema::required("name", AttributeType::string()).build())
            .attribute(
                AttributeSchema::provider_populated("identifier", AttributeType::string()).build(),
            )
            .validate()
            .expect("anchor fixture schema is valid"),
    );
    schemas.insert(
        "mock",
        ResourceSchema::new("test.consumer")
            .attribute(AttributeSchema::required("name", AttributeType::string()).build())
            .attribute(AttributeSchema::required("anchor_id", AttributeType::string()).build())
            .attribute(AttributeSchema::required("note", AttributeType::string()).build())
            .validate()
            .expect("consumer fixture schema is valid"),
    );

    let states = HashMap::from([
        (
            anonymous_id.clone(),
            state(
                &anonymous_id,
                &[("name", string("anonymous")), ("shape", string("old"))],
                "anonymous-id",
            ),
        ),
        (
            anchor_id.clone(),
            state(&anchor_id, &[("name", string("anchor"))], "anchor-id"),
        ),
        (
            consumer_id.clone(),
            state(
                &consumer_id,
                &[
                    ("name", string("consumer")),
                    ("anchor_id", string("anchor-id")),
                    ("note", string("old")),
                ],
                "consumer-id",
            ),
        ),
    ]);

    let plan = plan_for(managed, unresolved.clone(), states, &schemas);
    BindingIdentityCollisionFixture {
        plan,
        unresolved,
        anonymous_id,
        consumer_id,
    }
}

#[test]
fn binding_spelling_collision_does_not_promote_anonymous_replace_to_cbd() {
    let fixture = binding_identity_collision_fixture();
    let metadata = replacement_metadata(&fixture.plan, &fixture.anonymous_id);

    assert!(
        !metadata.create_before_destroy,
        "a dependency on the typed let binding must not promote an unrelated anonymous identity"
    );
}

#[test]
fn binding_spelling_collision_does_not_link_apply_dag_to_anonymous_replace() {
    let fixture = binding_identity_collision_fixture();
    let anonymous_create = fixture
        .plan
        .effects()
        .iter()
        .position(|effect| {
            matches!(effect, Effect::Create(resource) if resource.id == fixture.anonymous_id)
        })
        .expect("fixture plan contains anonymous replacement create");
    let consumer_update = fixture
        .plan
        .effects()
        .iter()
        .position(
            |effect| matches!(effect, Effect::Update { to, .. } if to.id == fixture.consumer_id),
        )
        .expect("fixture plan contains consumer update");
    let unresolved: HashMap<ResolvedResourceId, _> = fixture
        .unresolved
        .into_iter()
        .map(|resource| {
            (
                crate::resource::ResolvedResourceId::new(resource.id.clone()),
                crate::effect::deps::UnresolvedResource::from_pre_resolve(resource),
            )
        })
        .collect();
    let analysis = fixture
        .plan
        .dependency_analysis_for_test(unresolved.keys())
        .expect("fixture dependency graph is valid");

    assert!(
        !analysis
            .deps_of(consumer_update)
            .expect("consumer has a dependency set")
            .contains(&anonymous_create),
        "the apply DAG must not resolve a binding through an equal-spelling resource identity"
    );
}

#[test]
fn deferred_for_dependent_promotes_replaced_producer_to_cbd_and_avoids_cycle() {
    use crate::parser::{DeferredForExpression, DeferredForTarget, ForBinding};
    use crate::resource::{LoopSlot, ModuleSource, ResolvedResource};

    let schemas = base_schemas(false);
    let (managed_vpc, unresolved_vpc) = vpc_resources(false);
    let vpc_id = managed_vpc.id.clone();
    let vpc_state = standard_states().remove(&vpc_id).unwrap();

    let child_id = ResourceId::with_identity("ec2.Subnet", "subnets.a");
    let child_state = state(
        &child_id,
        &[
            ("name", string("subnet-a")),
            ("vpc_id", string("vpc-old")),
            ("cidr_block", string("10.1.1.0/24")),
            ("availability_zone", string("us-east-1a")),
        ],
        "subnet-old",
    )
    .with_dependency_bindings(crate::test_support::persisted([ResolvedResourceId::new(
        vpc_id.clone(),
    )]));
    let orphans = Orphans::from(
        [Orphan::from_state(
            child_state,
            Some(absolute_binding("subnets.a")),
            crate::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let template_resource: crate::resource::Resource<
        ModuleSource,
        LoopSlot,
        crate::resource::AbsoluteBindingAddress,
    > = crate::resource::Resource::new("ec2.Subnet", "subnets")
        .with_absolute_binding(absolute_binding("subnets"));
    let deferred = DeferredForExpression::new(
        Some("main.crn".to_string()),
        2,
        "for _, subnet in vpc.subnets".to_string(),
        DeferredForTarget::bound(absolute_binding("subnets")).expect("fixture binding is valid"),
        ref_value("vpc", "subnets"),
        ForBinding::Map("_".to_string(), "subnet".to_string()),
        template_resource,
    );

    let managed = ResolvedResource::collect_resolved([managed_vpc])
        .expect("fixture source identity is resolved");
    let unresolved = ResolvedResource::collect_resolved([unresolved_vpc.clone()])
        .expect("fixture source identity is resolved");
    let (schemas, provider) = crate::provider::comparison_fixture_for_test(
        &schemas,
        managed.iter().map(|resource| &resource.id),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(vpc_id.clone(), vpc_state)]),
        &schemas,
        &[],
    );
    let desired = crate::resource::plan_input_desired_resources(&managed, &schemas);
    let plan = create_plan_with_cascades(
        &desired,
        CascadeDependents::new(
            &crate::differ::CascadeSource::from_resolved_provenance(&unresolved),
            resolve_cascade_targets(
                DeferredCreateTargets::partition_for_expansion(
                    crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                        deferred.clone(),
                    ]),
                    &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .1,
                &unresolved,
            ),
            &crate::data_source_value::DataSourceValues::empty(),
        ),
        &[],
        &provider,
        PlanPriorStates::new(&current, &orphans),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &[],
        &HashSet::new(),
        &crate::identifier::OtherInstanceMatches::empty(),
        &crate::references::prepare_empty_for_tests(),
    )
    .expect("test provider hints should succeed")
    .finish(std::iter::empty(), |_| {});

    let deferred_replace = plan
        .effects()
        .iter()
        .find_map(|effect| match effect {
            Effect::DeferredReplace(payload) => Some(payload),
            _ => None,
        })
        .expect("the planner must emit the deferred target it used for CBD promotion");
    crate::assert_differ_eq!(
        deferred_replace.template.as_ref(),
        &deferred
            .clone()
            .into_compiled(&crate::schema::SchemaRegistry::new())
            .unwrap()
    );
    assert_eq!(deferred_replace.deletes.len(), 1);
    assert_eq!(deferred_replace.deletes[0].id.as_inner(), &child_id);
    assert!(plan.effects().iter().all(|effect| !matches!(
        effect,
        Effect::Delete { id, .. } if id.as_inner() == &child_id
    )));

    assert!(
        replacement_metadata(&plan, &vpc_id).create_before_destroy,
        "a producer referenced by a deferred-for consumer must be promoted to CBD before replacement decomposition",
    );

    let unresolved_resources = HashMap::from([(
        ResolvedResourceId::new(vpc_id),
        crate::executor::UnresolvedResource::from_pre_resolve(unresolved_vpc),
    )]);
    let deps = plan
        .dependency_analysis_for_test(unresolved_resources.keys())
        .expect("all scheduler dependencies must resolve")
        .into_deps_of();
    let mut remaining = deps;
    let mut completed = std::collections::BTreeSet::new();
    loop {
        let ready = remaining
            .iter()
            .filter_map(|(idx, dependencies)| {
                dependencies
                    .iter()
                    .all(|dependency| completed.contains(dependency))
                    .then_some(*idx)
            })
            .collect::<Vec<_>>();
        if ready.is_empty() {
            break;
        }
        for idx in ready {
            remaining.remove(&idx);
            completed.insert(idx);
        }
    }
    assert!(
        remaining.is_empty(),
        "the planned deferred replacement graph must be acyclic; remaining={remaining:?}, effects={:?}",
        plan.effects(),
    );
}

#[test]
fn deferred_for_loop_locals_do_not_promote_colliding_top_level_producer() {
    use crate::parser::{DeferredForExpression, DeferredForTarget, ForBinding};
    use crate::resource::{LoopSlot, ModuleSource};
    for binding in [
        ForBinding::Indexed("_".into(), "vpc".into()),
        ForBinding::Indexed("vpc".into(), "value".into()),
        ForBinding::Map("key".into(), "vpc".into()),
    ] {
        let schemas = base_schemas(false);
        let (managed, unresolved) = vpc_resources(false);
        let id = managed.id.clone();
        let managed = ResolvedResource::collect_resolved([managed]).unwrap();
        let unresolved = ResolvedResource::collect_resolved([unresolved]).unwrap();
        let template: crate::resource::Resource<
            ModuleSource,
            LoopSlot,
            crate::resource::AbsoluteBindingAddress,
        > = crate::resource::Resource::new("ec2.Subnet", "subnets").with_attribute(
            "vpc_id",
            crate::resource::apply_postfix_access(
                crate::resource::Value::Deferred(crate::resource::DeferredValue::Placeholder(
                    match &binding {
                        ForBinding::Indexed(_, _) => LoopSlot::Index,
                        ForBinding::Simple(_) | ForBinding::Map(_, _) => LoopSlot::Value,
                    },
                )),
                crate::resource::PathSegment::Field {
                    name: "vpc_id".to_string(),
                },
                1,
                crate::resource::AccessMissPolicy::Error,
            )
            .expect("typed loop-local access"),
        );
        let deferred = DeferredForExpression::new(
            None,
            1,
            "for (_, vpc) in other.items".into(),
            DeferredForTarget::bound(absolute_binding("subnets")).unwrap(),
            ref_value("other", "items"),
            binding,
            template,
        );
        let (schemas, provider) = crate::provider::comparison_fixture_for_test(
            &schemas,
            managed.iter().map(|resource| &resource.id),
        );
        let current = crate::resource::into_plan_input_current_map_from_states(
            standard_states(),
            &schemas,
            &[],
        );
        let desired = crate::resource::plan_input_desired_resources(&managed, &schemas);
        let plan = create_plan_with_cascades(
            &desired,
            CascadeDependents::new(
                &crate::differ::CascadeSource::from_resolved_provenance(&unresolved),
                resolve_cascade_targets(
                    DeferredCreateTargets::partition_for_expansion(
                        crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                            deferred,
                        ]),
                        &crate::binding_index::IterableBindings::from_upstream_only(
                            Default::default(),
                        ),
                        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                    )
                    .1,
                    &unresolved,
                ),
                &crate::data_source_value::DataSourceValues::empty(),
            ),
            &[],
            &provider,
            PlanPriorStates::new(&current, &Orphans::new()),
            &HashMap::new(),
            &schemas,
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &[],
            &HashSet::new(),
            &crate::identifier::OtherInstanceMatches::empty(),
            &crate::references::prepare_empty_for_tests(),
        )
        .unwrap()
        .finish(std::iter::empty(), |_| {});
        assert!(
            !replacement_metadata(&plan, &id).create_before_destroy,
            "the loop-local vpc must not refer to the top-level producer"
        );
    }
}

fn deferred_create_cbd_plan(
    producer_binding: &str,
    target: crate::parser::DeferredForTarget,
    schemas: &SchemaRegistry,
) -> (Plan, ResourceId) {
    use crate::parser::{DeferredForExpression, ForBinding};
    use crate::resource::{LoopSlot, ModuleSource};

    let (managed, unresolved) = vpc_resources(false);
    let id = managed.id.clone();
    let managed = ResolvedResource::collect_resolved([
        managed.with_absolute_binding(absolute_binding(producer_binding))
    ])
    .unwrap();
    let unresolved = ResolvedResource::collect_resolved([
        unresolved.with_absolute_binding(absolute_binding(producer_binding))
    ])
    .unwrap();
    let template: crate::resource::Resource<
        ModuleSource,
        LoopSlot,
        crate::resource::AbsoluteBindingAddress,
    > = crate::resource::Resource::new("ec2.Subnet", "subnets");
    let deferred = DeferredForExpression::new(
        Some("main.crn".into()),
        2,
        format!("for (_, subnet) in {producer_binding}.subnets"),
        target,
        ref_value(producer_binding, "subnets"),
        ForBinding::Indexed("_".into(), "subnet".into()),
        template,
    );
    let (schemas, provider) = crate::provider::comparison_fixture_for_test(
        schemas,
        managed.iter().map(|resource| &resource.id),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(id.clone(), standard_states().remove(&id).unwrap())]),
        &schemas,
        &[],
    );
    let desired = crate::resource::plan_input_desired_resources(&managed, &schemas);
    let plan = create_plan_with_cascades(
        &desired,
        CascadeDependents::new(
            &crate::differ::CascadeSource::from_resolved_provenance(&unresolved),
            resolve_cascade_targets(
                DeferredCreateTargets::partition_for_expansion(
                    crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                        deferred,
                    ]),
                    &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .1,
                &unresolved,
            ),
            &crate::data_source_value::DataSourceValues::empty(),
        ),
        &[],
        &provider,
        PlanPriorStates::new(&current, &Orphans::new()),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &[],
        &HashSet::new(),
        &crate::identifier::OtherInstanceMatches::empty(),
        &crate::references::prepare_empty_for_tests(),
    )
    .unwrap()
    .finish(std::iter::empty(), |_| {});
    (plan.deref().clone(), id)
}

#[test]
fn planning_uses_retained_targets_for_both_cbd_and_deferred_effects() {
    let (plan, producer) = deferred_create_cbd_plan(
        "vpc",
        crate::parser::DeferredForTarget::bound(absolute_binding("same_retained_target")).unwrap(),
        &base_schemas(false),
    );
    assert!(replacement_metadata(&plan, &producer).create_before_destroy);
    let templates = plan
        .effects()
        .iter()
        .filter_map(|effect| match effect {
            Effect::DeferredCreate(payload) => Some(payload.template.as_ref()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        templates.len(),
        1,
        "the cascade input must also emit its target"
    );
    assert_eq!(
        templates[0].target().bound_binding(),
        Some("same_retained_target")
    );
    assert_eq!(
        templates[0].root_bindings(),
        [absolute_binding("vpc")].into()
    );
    assert_deferred_create_cbd_is_acyclic(&plan, &producer);
}

fn assert_deferred_create_cbd_is_acyclic(plan: &Plan, producer: &ResourceId) {
    assert!(!plan.has_errors(), "{:?}", plan.errors());
    assert!(replacement_metadata(plan, producer).create_before_destroy);
    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::DeferredCreate(_)))
    );
    assert!(
        !plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::DeferredReplace(_)))
    );
    let deps = plan
        .dependency_analysis_for_test(std::iter::empty::<&ResolvedResourceId>())
        .unwrap()
        .into_deps_of();
    let mut completed = std::collections::BTreeSet::new();
    loop {
        let ready = deps
            .iter()
            .filter_map(|(idx, waiting)| {
                (!completed.contains(idx) && waiting.is_subset(&completed)).then_some(*idx)
            })
            .collect::<Vec<_>>();
        if ready.is_empty() {
            break;
        }
        completed.extend(ready);
    }
    assert_eq!(completed.len(), deps.len(), "{deps:?}");
}

#[test]
fn unbound_deferred_for_promotes_replaced_producer_to_cbd() {
    let parsed = crate::parser::parse(
        "let vpc = ec2.Vpc { name = 'vpc' }\nfor subnet in vpc.subnets { ec2.Subnet { name = subnet } }",
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    ).unwrap().into_expanded(&crate::schema::SchemaRegistry::new(), &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())).unwrap();
    let target = parsed.deferred_for_expressions()[0].target().clone();
    assert!(matches!(
        target,
        crate::parser::DeferredForTarget::Unbound { .. }
    ));
    let (plan, id) = deferred_create_cbd_plan("vpc", target, &base_schemas(false));
    assert_deferred_create_cbd_is_acyclic(&plan, &id);
}

#[test]
fn module_scoped_deferred_for_promotes_its_prefixed_producer_to_cbd() {
    let (plan, id) = deferred_create_cbd_plan(
        "network.vpc",
        crate::parser::DeferredForTarget::bound(absolute_binding("network.subnets")).unwrap(),
        &base_schemas(false),
    );
    assert_deferred_create_cbd_is_acyclic(&plan, &id);
}

#[test]
fn deferred_create_without_prior_children_promotes_replaced_producer_to_cbd() {
    let (plan, id) = deferred_create_cbd_plan(
        "vpc",
        crate::parser::DeferredForTarget::bound(absolute_binding("subnets")).unwrap(),
        &base_schemas(false),
    );
    assert_deferred_create_cbd_is_acyclic(&plan, &id);
}

#[test]
fn impossible_cbd_promotion_names_deferred_and_managed_dependents() {
    let mut schemas = base_schemas(false);
    schemas.insert(
        "",
        PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .validate()
            .unwrap(),
    );
    let (deferred, _) = deferred_create_cbd_plan(
        "vpc",
        crate::parser::DeferredForTarget::bound(absolute_binding("subnets")).unwrap(),
        &schemas,
    );
    let (managed_vpc, unresolved_vpc) = vpc_resources(false);
    let (managed_subnet, unresolved_subnet) = subnet_resources(false, false);
    let managed = plan_for(
        vec![managed_vpc, managed_subnet],
        vec![unresolved_vpc, unresolved_subnet],
        standard_states(),
        &schemas,
    );
    for (plan, dependent) in [
        (&deferred, "ec2.Subnet.subnets[?]"),
        (&managed, "ec2.Subnet.my-subnet"),
    ] {
        assert_eq!(plan.errors().len(), 1, "{:?}", plan.errors());
        let message = plan.errors()[0]
            .display_with_project_dir(std::path::Path::new("."))
            .to_string();
        assert!(
            message.contains("cannot coexist with the original"),
            "{message}"
        );
        assert!(
            message.contains(&format!("required by dependent `{dependent}`")),
            "{message}"
        );
    }
}

#[test]
fn chained_cbd_anonymous_middle_node_auto_promoted() {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (ResourceSchema::new("test.Producer")
            .attribute(
                AttributeSchema::optional("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional("shape", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::provider_populated("producer_id", AttributeType::string()).build(),
            )
            .with_unique_name_attribute("name"))
        .validate()
        .expect("schema fixture must be valid"),
    );
    schemas.insert(
        "",
        (ResourceSchema::new("test.Middle")
            .attribute(
                AttributeSchema::optional("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional("a_id", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(AttributeSchema::provider_populated("b_id", AttributeType::string()).build())
            .with_unique_name_attribute("name"))
        .validate()
        .expect("schema fixture must be valid"),
    );
    schemas.insert(
        "",
        (ResourceSchema::new("test.Consumer")
            .attribute(
                AttributeSchema::optional("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(AttributeSchema::optional("b_id", AttributeType::string()).build())
            .with_unique_name_attribute("name"))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let mut producer = Resource::new("test.Producer", "producer")
        .with_root_binding("a")
        .with_attribute("name", string("producer"))
        .with_attribute("shape", string("new"));
    producer.directives.create_before_destroy = true;
    producer.prefixes.insert("name".into(), "producer".into());
    let unresolved_producer = producer.clone();

    let mut managed_middle = Resource::new("test.Middle", "anon-b")
        .with_attribute("name", string("middle"))
        .with_attribute("a_id", string("a-old"));
    let mut unresolved_middle = Resource::new("test.Middle", "anon-b")
        .with_attribute("name", string("middle"))
        .with_attribute("a_id", ref_value("a", "producer_id"));

    managed_middle
        .prefixes
        .insert("name".into(), "middle".into());
    unresolved_middle
        .prefixes
        .insert("name".into(), "middle".into());
    let managed_consumer = Resource::new("test.Consumer", "consumer")
        .with_root_binding("c")
        .with_attribute("name", string("consumer"))
        .with_attribute("b_id", string("b-old"));
    let unresolved_consumer = Resource::new("test.Consumer", "consumer")
        .with_root_binding("c")
        .with_attribute("name", string("consumer"))
        .with_attribute("b_id", ref_value("anon-b", "b_id"));

    let producer_id = producer.id.clone();
    let middle_id = managed_middle.id.clone();
    let consumer_id = managed_consumer.id.clone();
    let states = HashMap::from([
        (
            producer_id.clone(),
            state(
                &producer_id,
                &[
                    ("name", string("producer")),
                    ("shape", string("old")),
                    ("producer_id", string("a-old")),
                ],
                "a-old",
            ),
        ),
        (
            middle_id.clone(),
            state(
                &middle_id,
                &[
                    ("name", string("middle")),
                    ("a_id", string("a-old")),
                    ("b_id", string("b-old")),
                ],
                "b-old",
            ),
        ),
        (
            consumer_id.clone(),
            state(
                &consumer_id,
                &[("name", string("consumer")), ("b_id", string("b-old"))],
                "c-old",
            ),
        ),
    ]);

    // Anonymous rows cannot be referenced by authored code, so the graph needs
    // the synthetic `anon-b` binding in its test catalog. Planner payloads stay
    // anonymous and receive dependency IDs and consumer attribute provenance
    // from that graph.
    let unresolved = [unresolved_producer, unresolved_middle, unresolved_consumer];
    let mut catalog = unresolved.clone();
    catalog[1].binding = Some(absolute_binding("anon-b"));
    let graph = crate::resolved_graph::ExpandedBindingIndex::for_test_resources(&catalog)
        .expect("anonymous cascade fixture graph must resolve");
    let managed = [producer, managed_middle, managed_consumer]
        .into_iter()
        .zip(unresolved.iter().cloned())
        .map(|(resource, authored)| {
            graph.resolve_resource_with_dependency_source(resource, authored, &schemas)
        })
        .collect::<Result<Vec<_>, _>>()
        .expect("anonymous cascade payloads must retain authored dependencies");
    let unresolved = unresolved
        .into_iter()
        .map(|resource| graph.resolve_resource(resource, &schemas))
        .collect::<Result<Vec<_>, _>>()
        .expect("anonymous cascade operands must retain attribute provenance");
    assert!(managed[1].binding.is_none());
    assert!(unresolved[1].binding.is_none());
    let plan = plan_from_resolved_fixture(managed, unresolved, states, &schemas);

    assert_eq!(plan.replace_display.len(), 2);
    assert!(replacement_metadata(&plan, &middle_id).create_before_destroy);
    assert!(update_for(&plan, &consumer_id).is_some());
    assert!(
        delete_blocked_by(&plan, &producer_id).contains(&resolved_id(&middle_id)),
        "producer delete should wait for anonymous middle replacement"
    );
    assert!(
        delete_blocked_by(&plan, &middle_id).contains(&resolved_id(&consumer_id)),
        "anonymous middle delete should wait for downstream consumer update"
    );
}

fn resolve_cascade_targets(
    targets: DeferredCreateTargets,
    resources: &[ResolvedResource],
) -> ResolvedDeferredCreateTargets {
    let configuration = crate::parser::ExpandedParsedFile {
        resources: resources
            .iter()
            .map(|resource| resource.as_inner().clone().into_unexpanded_for_test())
            .collect(),
        upstream_states: vec![crate::parser::UpstreamState {
            binding: absolute_binding("other"),
            source: "../other".into(),
        }],
        ..Default::default()
    };
    let graph = crate::resolved_graph::resolve_expanded_graph(configuration.into())
        .expect("cascade producer graph");
    targets
        .resolve_graph(&graph, &crate::schema::SchemaRegistry::new())
        .expect("cascade loop dependencies")
}

#[test]
fn issue_4283_known_conflicting_child_cbd_rejected_before_parent_applies() {
    use crate::parser::{DeferredForExpression, DeferredForTarget, ForBinding};
    use crate::resource::{LoopSlot, ModuleSource, ResolvedResource};

    let mut schemas = base_schemas(false);
    schemas.insert(
        "",
        PatternResourceSchema::new("ec2.Subnet")
            .with_conflicting_replacement()
            .validate()
            .unwrap(),
    );
    let (managed_vpc, unresolved_vpc) = vpc_resources(false);
    let vpc_id = managed_vpc.id.clone();
    let vpc_state = standard_states().remove(&vpc_id).unwrap();

    let child_id = ResourceId::with_identity("ec2.Subnet", "subnets.a");
    let child_state = state(
        &child_id,
        &[
            ("name", string("subnet-a")),
            ("vpc_id", string("vpc-old")),
            ("cidr_block", string("10.1.1.0/24")),
            ("availability_zone", string("us-east-1a")),
        ],
        "subnet-old",
    )
    .with_dependency_bindings(crate::test_support::persisted([ResolvedResourceId::new(
        vpc_id.clone(),
    )]));
    let orphans = Orphans::from(
        [Orphan::from_state(
            child_state,
            Some(absolute_binding("subnets.a")),
            crate::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let template_resource: crate::resource::Resource<
        ModuleSource,
        LoopSlot,
        crate::resource::AbsoluteBindingAddress,
    > = crate::resource::Resource::new("ec2.Subnet", "subnets")
        .with_absolute_binding(absolute_binding("subnets"));
    let mut template_resource = template_resource;
    template_resource.directives.create_before_destroy =
        crate::resource::LoopDirective::Resolved(true);
    let deferred = DeferredForExpression::new(
        Some("main.crn".to_string()),
        2,
        "for _, subnet in vpc.subnets".to_string(),
        DeferredForTarget::bound(absolute_binding("subnets")).expect("fixture binding is valid"),
        ref_value("vpc", "subnets"),
        ForBinding::Map("_".to_string(), "subnet".to_string()),
        template_resource,
    );

    let managed = ResolvedResource::collect_resolved([managed_vpc])
        .expect("fixture source identity is resolved");
    let unresolved = ResolvedResource::collect_resolved([unresolved_vpc.clone()])
        .expect("fixture source identity is resolved");
    let (schemas, provider) = crate::provider::comparison_fixture_for_test(
        &schemas,
        managed.iter().map(|resource| &resource.id),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(vpc_id.clone(), vpc_state)]),
        &schemas,
        &[],
    );
    let desired = crate::resource::plan_input_desired_resources(&managed, &schemas);
    let plan = create_plan_with_cascades(
        &desired,
        CascadeDependents::new(
            &crate::differ::CascadeSource::from_resolved_provenance(&unresolved),
            resolve_cascade_targets(
                DeferredCreateTargets::partition_for_expansion(
                    crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                        deferred.clone(),
                    ]),
                    &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .1,
                &unresolved,
            ),
            &crate::data_source_value::DataSourceValues::empty(),
        ),
        &[],
        &provider,
        PlanPriorStates::new(&current, &orphans),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &[],
        &HashSet::new(),
        &crate::identifier::OtherInstanceMatches::empty(),
        &crate::references::prepare_empty_for_tests(),
    )
    .expect("test provider hints should succeed")
    .finish(std::iter::empty(), |_| {});

    assert!(
        plan.has_errors(),
        "a statically known Conflicting child CBD request must fail before any parent applies"
    );
    assert!(
        plan.errors()
            .iter()
            .any(|error| matches!(error.kind, PlanErrorKind::ReplacementCannotCoexist(_))),
        "errors: {:?}",
        plan.errors()
    );
}

#[test]
fn issue_4283_static_and_cascaded_conflicting_leaves_stay_delete_first() {
    for cascade in [false, true] {
        let mut schemas = base_schemas(cascade);
        schemas.insert(
            "",
            PatternResourceSchema::new("ec2.Subnet")
                .attribute(
                    PatternAttributeSchema::optional("vpc_id", PatternAttributeType::string())
                        .create_only()
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "availability_zone",
                        PatternAttributeType::string(),
                    )
                    .create_only()
                    .build(),
                )
                .with_conflicting_replacement()
                .validate()
                .unwrap(),
        );
        let (parent, parent_authored) = vpc_resources(true);
        let (mut child, mut child_authored) = subnet_resources(cascade, false);
        if !cascade {
            child.set_attr("availability_zone", string("us-east-1b"));
            child_authored.set_attr("availability_zone", string("us-east-1b"));
        }
        let id = child.id.clone();
        let plan = plan_for(
            vec![parent, child],
            vec![parent_authored, child_authored],
            standard_states(),
            &schemas,
        );
        assert!(!plan.has_errors(), "errors: {:?}", plan.errors());
        let replacement = replacement_metadata(&plan, &id);
        assert!(!replacement.create_before_destroy);
    }
}

#[test]
fn issue_4283_conflicting_cascaded_child_rejects_own_cbd_or_grandchild_requirement() {
    for explicit in [true, false] {
        let mut schemas = base_schemas(true);
        schemas.insert(
            "",
            PatternResourceSchema::new("ec2.Subnet")
                .attribute(
                    PatternAttributeSchema::optional("vpc_id", PatternAttributeType::string())
                        .create_only()
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::provider_populated(
                        "subnet_id",
                        PatternAttributeType::string(),
                    )
                    .build(),
                )
                .with_conflicting_replacement()
                .validate()
                .unwrap(),
        );
        schemas.insert(
            "",
            PatternResourceSchema::new("test.Consumer")
                .attribute(
                    PatternAttributeSchema::optional("subnet_id", PatternAttributeType::string())
                        .build(),
                )
                .validate()
                .unwrap(),
        );
        let (parent, parent_authored) = vpc_resources(true);
        let (mut child, mut child_authored) = subnet_resources(true, false);
        child.directives.create_before_destroy = explicit;
        child_authored.directives.create_before_destroy = explicit;
        let mut states = standard_states();
        states
            .get_mut(&child.id)
            .unwrap()
            .attributes
            .insert("subnet_id".into(), string("subnet-old").to_snapshot());
        let mut managed = vec![parent, child];
        let mut authored = vec![parent_authored, child_authored];
        if !explicit {
            let consumer = Resource::new("test.Consumer", "consumer")
                .with_root_binding("consumer")
                .with_attribute("subnet_id", string("subnet-old"));
            let desired = Resource::new("test.Consumer", "consumer")
                .with_root_binding("consumer")
                .with_attribute("subnet_id", ref_value("subnet", "subnet_id"));
            states.insert(
                consumer.id.clone(),
                state(
                    &consumer.id,
                    &[("subnet_id", string("subnet-old"))],
                    "consumer-id",
                ),
            );
            managed.push(consumer);
            authored.push(desired);
        }
        let plan = plan_for(managed, authored, states, &schemas);
        assert!(
            plan.has_errors(),
            "a Conflicting child's own create-first requirement must be rejected"
        );
        assert!(
            plan.errors().iter().any(|error| if explicit {
                matches!(error.kind, PlanErrorKind::ReplacementCannotCoexist(_))
            } else {
                matches!(
                    error.kind,
                    PlanErrorKind::CreateBeforeDestroyRequiredByDependent { .. }
                )
            }),
            "errors: {:?}",
            plan.errors()
        );
    }
}

#[test]
fn review_4283_reversed_dependencies_are_resolved_during_planning() {
    for conflicting in [false, true] {
        let a = Resource::new("test.Parent", "a")
            .with_root_binding("a")
            .with_attribute("version", string("new"));
        let b = Resource::new("test.Record", "b")
            .with_root_binding("b")
            .with_attribute("version", string("new"));
        let a_id = ResolvedResourceId::new(a.id.clone());
        let b_id = ResolvedResourceId::new(b.id.clone());
        let old_a = state(&a.id, &[("version", string("old"))], "old-a")
            .with_dependency_bindings(crate::test_support::persisted([b_id.clone()]));
        let old_b = state(&b.id, &[("version", string("old"))], "old-b");
        let a = ResolvedResource::new(a.with_dependency_phase(()));
        let b = ResolvedResource::from_resolved_parts(
            b.with_dependency_phase(()),
            Default::default(),
            std::iter::once(a_id.clone()).collect(),
        );
        let schema = |kind: &str| {
            PatternResourceSchema::new(kind).attribute(
                PatternAttributeSchema::required("version", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
        };
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "",
            schema("test.Parent")
                .with_coexisting_replacement()
                .validate()
                .unwrap(),
        );
        let child_schema = schema("test.Record");
        schemas.insert(
            "",
            if conflicting {
                child_schema.with_conflicting_replacement()
            } else {
                child_schema.with_coexisting_replacement()
            }
            .validate()
            .unwrap(),
        );
        let plan = plan_from_resolved_fixture(
            vec![a.clone(), b.clone()],
            vec![a, b],
            HashMap::from([(a_id.into_inner(), old_a), (b_id.as_inner().clone(), old_b)]),
            &schemas,
        );
        if conflicting {
            assert!(plan.errors().iter().any(|error| error.resource_id == *b_id.as_inner()
                && matches!(&error.kind, PlanErrorKind::CreateBeforeDestroyRequiredByDependent { dependents, .. } if dependents.iter().any(|dependent| dependent == &crate::replacement::Dependent::new(ResolvedResourceId::with_identity("test.Parent", "a"))))),
                "a reversed dependency must identify B and its old dependent A: {:?}", plan.errors());
        } else {
            assert!(!plan.has_errors(), "{:?}", plan.errors());
            assert!(
                replacement_metadata(&plan, b_id.as_inner()).create_before_destroy,
                "historical A -> B and new B -> A must promote B during planning"
            );
        }
    }
}

#[test]
fn issue_4418_promote_reports_all_resource_dependents_in_identity_order() {
    let mut schemas = base_schemas(false);
    schemas.insert(
        "",
        PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .with_conflicting_replacement()
            .validate()
            .unwrap(),
    );
    let (vpc, _) = vpc_resources(false);
    let child = |identity: &str, binding: &str| {
        Resource::new(
            "ec2.Subnet",
            crate::resource::ResourceIdentity::new(identity),
        )
        .with_root_binding(binding)
        .with_attribute("name", string("same-display-name"))
        .with_attribute("vpc_id", ref_value("vpc", "vpc_id"))
        .with_attribute("cidr_block", string("10.1.0.0/24"))
    };
    let resources = vec![
        vpc,
        child("z-child", "aaa_binding"),
        child("a-child", "zzz_binding"),
    ];
    let plan = plan_for(resources.clone(), resources, standard_states(), &schemas);
    let message = plan.errors()[0]
        .display_with_project_dir(std::path::Path::new("."))
        .to_string();
    println!("RESOURCE DEPENDENTS: {message}");
    assert!(message.ends_with("create_before_destroy required by dependents `ec2.Subnet.a-child`, `ec2.Subnet.z-child`"), "{message}");
}
