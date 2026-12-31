use super::{create_plan_for_tests as create_plan, *};
type State = crate::resource::State;
use crate::schema::{
    PatternAttributeSchema, PatternAttributeType, PatternResourceSchema, PatternStructField,
};

use crate::resource::PersistedDirectives;
use indexmap::IndexMap;
use std::collections::{BTreeMap, HashSet};

use crate::explicit::{ExplicitFieldsView, ExplicitFieldsViewNode};
use crate::plan::{
    PlanErrorKind, PreventDestroyAction, PreventDestroySource, ReplacementCannotCoexistError,
    SchemaNotRegisteredError,
};
use crate::resource::{
    AbsoluteBindingAddress, ExpandedConcreteValue as ConcreteValue,
    ExpandedDirectives as Directives, ExpandedResource as Resource, ExpandedValue as Value,
    RelativeBindingName, ResolvedResourceId, RootScope,
};

fn absolute_binding(binding: &str) -> AbsoluteBindingAddress {
    RootScope::new().resolve(RelativeBindingName::new(binding))
}

fn diff_test<P: crate::resource::StateValueLeaf>(
    desired: &Resource,
    current: &crate::resource::State<P>,
    saved: Option<&BTreeMap<String, crate::resource::SnapshotValue>>,
    prev_explicit: Option<&ExplicitFieldsView>,
    schema: Option<&ResourceSchema>,
) -> Diff {
    super::diff_test(desired, current, saved, prev_explicit, schema)
}

fn existing_state(id: ResourceId, attributes: HashMap<String, Value>) -> State {
    let identifier = id
        .identity_str()
        .expect("fixture resource identity must be resolved")
        .to_string();
    State::existing(id, attributes).with_identifier(identifier)
}

fn resolved_id(id: &ResourceId) -> ResolvedResourceId {
    ResolvedResourceId::try_new(id.clone()).expect("test resource identity must be resolved")
}

fn string_wait_schemas(provider: &str) -> SchemaRegistry {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        provider,
        (PatternResourceSchema::new("acm.Certificate")
            .attribute(
                PatternAttributeSchema::optional("status", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional("domain_name", PatternAttributeType::string())
                    .build(),
            ))
        .validate()
        .expect("wait fixture schema must be valid"),
    );
    schemas
}

fn unknown_create_outcome(id: ResourceId) -> crate::provider::UnknownCreateOutcome {
    let failure = crate::provider::CreateAttempt::new(id).0.outcome_unknown(
        crate::provider::EgressSent::for_test(),
        crate::provider::ProviderError::api_error("guest trapped"),
    );
    let crate::provider::CreateFailureKind::OutcomeUnknown { unknown, .. } = failure.into_kind()
    else {
        panic!("the egress witness must mint an unknown outcome")
    };
    unknown
}

fn ignore_path(parts: &[&str]) -> crate::resource::ParsedIgnorePath {
    crate::resource::ParsedIgnorePath::new(
        parts
            .iter()
            .map(|part| crate::resource::ParsedIgnorePathSegment::Attribute((*part).to_string()))
            .collect(),
    )
}

fn plan_with_historical_secret(desired_secret: &str) -> crate::plan::Plan {
    let secret = |value: &str| {
        Value::Deferred(crate::resource::DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String(value.into()),
            )),
        ))
    };
    let desired = Resource::with_provider("mock", "Widget", "example", None)
        .with_attribute("password", secret(desired_secret));
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("Widget")
            .attribute(
                PatternAttributeSchema::optional("password", PatternAttributeType::string())
                    .build(),
            )
            .validate()
            .unwrap(),
    );
    let hash = crate::value::redact_secrets_in_value(&secret("old-password")).unwrap();
    let state = crate::resource::SnapshotState::existing(
        desired.id.clone(),
        HashMap::from([("password".into(), hash)]),
    )
    .with_identifier("widget-id");
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([(desired.id.clone(), Current::from_snapshot(state))]),
        &schemas,
        std::slice::from_ref(&desired),
    );
    create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    )
}

#[test]
fn plan_unchanged_secret_hash_produces_no_change() {
    let plan = plan_with_historical_secret("old-password");
    assert!(plan.errors().is_empty(), "{:?}", plan.errors());
    assert!(plan.effects().is_empty(), "{:?}", plan.effects());
}

#[test]
fn plan_changed_secret_hash_produces_update() {
    let plan = plan_with_historical_secret("new-password");
    assert!(plan.errors().is_empty(), "{:?}", plan.errors());
    assert!(
        matches!(plan.effects(), [Effect::Update { changed_attributes, .. }]
        if changed_attributes == &["password".to_string()])
    );
}

#[test]
fn plan_rejects_historical_hash_needed_by_ignored_readable_patch() {
    let mut desired = Resource::with_provider("mock", "Widget", "example", None).with_attribute(
        "config",
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            (
                "comment".into(),
                Value::Concrete(ConcreteValue::String("authored".into())),
            ),
            ("memory".into(), Value::Concrete(ConcreteValue::Int(2))),
        ]))),
    );
    desired.directives.ignore_changes = vec![ignore_path(&["config", "comment"])];
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "config",
                    PatternAttributeType::struct_(
                        "Config",
                        vec![
                            PatternStructField::optional("comment", PatternAttributeType::string())
                                .build(),
                            PatternStructField::optional("memory", PatternAttributeType::int())
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    let hash = crate::value::redact_secrets_in_value(&Value::Deferred(
        crate::resource::DeferredValue::Secret(crate::resource::SecretPayload::from_observation(
            Value::Concrete(ConcreteValue::String("old".into())),
        )),
    ))
    .unwrap();
    let state = crate::resource::SnapshotState::existing(
        desired.id.clone(),
        HashMap::from([(
            "config".into(),
            crate::resource::SnapshotValue::Concrete(crate::resource::ConcreteValue::Map(
                IndexMap::from([
                    ("comment".into(), hash),
                    (
                        "memory".into(),
                        crate::resource::SnapshotValue::Concrete(
                            crate::resource::ConcreteValue::Int(1),
                        ),
                    ),
                ]),
            )),
        )]),
    )
    .with_identifier("widget-id");
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([(desired.id.clone(), Current::from_snapshot(state))]),
        &schemas,
        std::slice::from_ref(&desired),
    );
    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );
    assert!(plan.effects().is_empty());
    assert!(matches!(plan.errors(), [crate::plan::PlanError {
        kind: PlanErrorKind::UnavailableSecret(error), ..
    }] if error.path().ends_with(".config.comment")));
}

#[test]
fn plan_records_readable_ignored_drift_without_an_update() {
    let mut desired = Resource::with_provider("mock", "Widget", "example", None).with_attribute(
        "comment",
        Value::Concrete(ConcreteValue::String("recorded".into())),
    );
    desired.directives.ignore_changes = vec![ignore_path(&["comment"])];
    let id = desired.id.clone();
    let schema = PatternResourceSchema::new("Widget").attribute(
        PatternAttributeSchema::optional("comment", PatternAttributeType::string()).build(),
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert("mock", schema.validate().expect("valid schema"));
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([(
            id.clone(),
            Current::from_state(existing_state(
                id.clone(),
                HashMap::from([(
                    "comment".to_string(),
                    Value::Concrete(ConcreteValue::String("external".into())),
                )]),
            )),
        )]),
        &schemas,
        std::slice::from_ref(&desired),
    );

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(plan.effects().is_empty());
    assert_eq!(plan.ignored_change_summaries().len(), 1);
    assert_eq!(plan.ignored_change_summaries()[0].resource_id(), &id);
    assert_eq!(plan.ignored_change_summaries()[0].count(), 1);
}

#[test]
fn plan_reports_typed_error_when_changed_parent_contains_ignored_write_only_leaf() {
    let config = |secret: Option<&str>, memory: i64| {
        let mut values = IndexMap::new();
        if let Some(secret) = secret {
            values.insert(
                "secret".to_string(),
                Value::Concrete(ConcreteValue::String(secret.into())),
            );
        }
        values.insert(
            "memory".to_string(),
            Value::Concrete(ConcreteValue::Int(memory)),
        );
        Value::Concrete(ConcreteValue::Map(values))
    };
    let mut desired = Resource::with_provider("mock", "Widget", "example", None)
        .with_attribute("config", config(Some("recorded"), 256));
    desired.directives.ignore_changes = vec![ignore_path(&["config", "secret"])];
    let id = desired.id.clone();
    let schema = PatternResourceSchema::new("Widget").attribute(
        PatternAttributeSchema::optional(
            "config",
            PatternAttributeType::struct_(
                "Config",
                vec![
                    PatternStructField::optional("secret", PatternAttributeType::string())
                        .write_only()
                        .build(),
                    PatternStructField::optional("memory", PatternAttributeType::int()).build(),
                ],
            ),
        )
        .build(),
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert("mock", schema.validate().expect("valid schema"));
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([(
            id.clone(),
            Current::from_state(existing_state(
                id.clone(),
                HashMap::from([("config".to_string(), config(None, 128))]),
            )),
        )]),
        &schemas,
        std::slice::from_ref(&desired),
    );

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(plan.effects().is_empty());
    assert!(matches!(
        &plan.errors()[0].kind,
        PlanErrorKind::IgnoredWriteOnlyValueUnavailable { attribute, path }
            if attribute == "config" && path == "config.secret"
    ));
}

#[test]
fn missing_identifier_current_produces_existing_plan_error() {
    let resource = Resource::new("test.resource", "managed");
    let id = resource.id.clone();
    let managed_current = HashMap::from([(
        id.clone(),
        crate::resource::Current::from_state(State::existing(id.clone(), HashMap::new())),
    )]);
    let plan_current = crate::resource::into_plan_input_current_map(
        managed_current,
        &SchemaRegistry::new(),
        std::slice::from_ref(&resource),
    );

    let plan = create_plan(
        &[resource],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &plan_current,
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert_eq!(plan.errors().len(), 1);
    assert_eq!(plan.errors()[0].resource_id, id);
    assert_eq!(
        plan.errors()[0].kind,
        PlanErrorKind::MissingProviderIdentifier
    );
}

#[test]
fn current_variant_determines_create_update_or_plan_error() {
    let desired = Resource::new("test.resource", "managed")
        .with_attribute("name", Value::Concrete(ConcreteValue::String("new".into())));
    let id = desired.id.clone();
    let make_plan = |current| {
        let current = crate::resource::into_plan_input_current_map(
            HashMap::from([(id.clone(), current)]),
            &SchemaRegistry::new(),
            std::slice::from_ref(&desired),
        );
        create_plan(
            std::slice::from_ref(&desired),
            &[],
            &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
            &current,
            &HashMap::new(),
            &SchemaRegistry::new(),
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &Orphans::new(),
            &[],
        )
    };

    let absent = make_plan(Current::absent(id.clone()));
    assert_eq!(absent.summary().create, 1);
    assert!(absent.errors().is_empty());

    let present = make_plan(Current::from_state(
        State::existing(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("old".into())),
            )]),
        )
        .with_identifier("provider-id"),
    ));
    assert_eq!(present.summary().update, 1);
    assert!(present.errors().is_empty());

    let missing_identifier = make_plan(Current::from_state(State::existing(
        id.clone(),
        HashMap::new(),
    )));
    assert!(missing_identifier.effects().is_empty());
    assert_eq!(missing_identifier.errors().len(), 1);
    assert_eq!(
        missing_identifier.errors()[0].kind,
        PlanErrorKind::MissingProviderIdentifier
    );
}

#[test]
fn desired_in_flight_plans_resume_never_create() {
    use crate::effect::Effect;
    use crate::provider::{CreateAttempt, PendingToken, Sent};

    let desired = Resource::new("test.resource", "managed");
    let id = desired.id.clone();
    let pending = CreateAttempt::new(id.clone())
        .0
        .pending(
            PendingToken::new("secret-provider-token"),
            Sent::AllRequestAttributes,
            1,
        )
        .persist(Default::default(), Default::default());
    let started_at = pending.started_at().clone();
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([(id.clone(), Current::create_in_flight(pending))]),
        &SchemaRegistry::new(),
        std::slice::from_ref(&desired),
    );

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(matches!(
        plan.effects(),
        [Effect::ResumeCreate { resource, started_at: effect_started_at }]
            if resource.id == id && effect_started_at == &started_at
    ));
    assert!(
        !plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Create(_)))
    );
}

#[test]
fn saved_resume_contains_no_token() {
    use crate::provider::{CreateAttempt, PendingToken, Sent};

    let desired = Resource::new("test.resource", "managed");
    let id = desired.id.clone();
    let pending = CreateAttempt::new(id.clone())
        .0
        .pending(
            PendingToken::new("must-not-enter-plan"),
            Sent::AllRequestAttributes,
            1,
        )
        .persist(Default::default(), Default::default());
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([(id, Current::create_in_flight(pending))]),
        &SchemaRegistry::new(),
        std::slice::from_ref(&desired),
    );
    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    let encoded = serde_json::to_string(&plan).expect("plan serializes");
    assert!(!encoded.contains("must-not-enter-plan"), "{encoded}");
}

#[test]
fn current_without_a_plan_time_declaration_is_judged_without_effects() {
    use crate::provider::{CreateAttempt, PendingToken, Sent};

    let id = ResourceId::with_identity("test.resource", "rs[0]");
    let pending = CreateAttempt::new(id.clone())
        .0
        .pending(PendingToken::new("opaque"), Sent::AllRequestAttributes, 1)
        .persist(Default::default(), Default::default());
    let unknown = unknown_create_outcome(id.clone());
    let unknown_error = crate::plan::PlanError::create_outcome_unknown(&unknown).kind;
    let cases = [
        (
            Current::create_in_flight(pending),
            Some(PlanErrorKind::CreateInFlightOrphan),
        ),
        (
            Current::create_outcome_unknown(unknown),
            Some(unknown_error),
        ),
        (
            Current::from_state(State::existing(id.clone(), HashMap::new())),
            Some(PlanErrorKind::MissingProviderIdentifier),
        ),
        (
            Current::from_state(existing_state(id.clone(), HashMap::new())),
            None,
        ),
        (Current::absent(id.clone()), None),
    ];
    let mut directives = PersistedDirectives::default();
    directives.set_prevent_destroy(true);
    let directives = HashMap::from([(id.clone(), directives)]);
    for (current, expected) in cases {
        let current = crate::resource::into_plan_input_current_map(
            HashMap::from([(id.clone(), current)]),
            &SchemaRegistry::new(),
            &[] as &[Resource],
        );
        let plan = create_plan(
            &[],
            &[],
            &crate::provider::ProviderRouter::new(),
            &current,
            &directives,
            &SchemaRegistry::new(),
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &Orphans::new(),
            &[],
        );
        assert!(plan.effects().is_empty(), "{plan:#?}");
        let expected = expected
            .into_iter()
            .map(|kind| crate::plan::PlanError::new(id.clone(), kind))
            .collect::<Vec<_>>();
        assert_eq!(plan.errors(), expected.as_slice());
    }
}

#[test]
fn pending_current_keys_are_all_judged_without_plan_time_declarations() {
    let first = ResourceId::pending("test.resource");
    let second = ResourceId::pending("test.resource");
    let absent = ResourceId::pending("test.resource");
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([
            (
                first.clone(),
                Current::from_state(State::existing(first.clone(), HashMap::new())),
            ),
            (
                second.clone(),
                Current::from_state(State::existing(second.clone(), HashMap::new())),
            ),
            (absent.clone(), Current::absent(absent)),
        ]),
        &SchemaRegistry::new(),
        &[] as &[Resource],
    );
    let plan = create_plan(
        &[],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );
    assert!(plan.effects().is_empty(), "{plan:#?}");
    assert_eq!(plan.errors().len(), 2, "{plan:#?}");
    assert!(
        plan.errors()
            .iter()
            .all(|error| error.kind == PlanErrorKind::MissingProviderIdentifier)
    );
    assert_eq!(
        plan.errors()
            .iter()
            .map(|error| &error.resource_id)
            .collect::<HashSet<_>>(),
        HashSet::from([&first, &second])
    );
}

#[test]
fn current_without_plan_time_declarations_is_ordered_after_declared_and_orphan_errors() {
    let id = |name: &str| {
        ResourceId::with_identity(
            "test.resource",
            crate::resource::ResourceIdentity::new(name),
        )
    };
    let desired = [
        Resource::new("test.resource", "declared_z"),
        Resource::new("test.resource", "declared_a"),
    ];
    let orphans = ["orphan_a", "orphan_z"]
        .into_iter()
        .map(|name| {
            let mut state = State::existing(id(name), HashMap::new());
            if name == "orphan_z" {
                state =
                    state.with_dependency_bindings(crate::test_support::persisted([resolved_id(
                        &id("orphan_a"),
                    )]));
            }
            (
                resolved_id(&state.id),
                Orphan::from_state(state, None, PersistedDirectives::default()),
            )
        })
        .collect::<Orphans>();
    let names = ["rs[2]", "declared_a", "rs[0]", "declared_z", "rs[1]"];
    let expected = [
        "declared_z",
        "declared_a",
        "orphan_z",
        "orphan_a",
        "rs[0]",
        "rs[1]",
        "rs[2]",
    ]
    .map(|name| crate::plan::PlanError::new(id(name), PlanErrorKind::MissingProviderIdentifier));
    for offset in 0..names.len() {
        let mut insertion_order = names;
        insertion_order.rotate_left(offset);
        let current = crate::resource::into_plan_input_current_map(
            insertion_order
                .into_iter()
                .map(|name| {
                    let id = id(name);
                    let current = Current::from_state(State::existing(id.clone(), HashMap::new()));
                    (id, current)
                })
                .collect(),
            &SchemaRegistry::new(),
            &desired,
        );
        let plan = create_plan(
            &desired,
            &[],
            &crate::provider::ProviderRouter::new(),
            &current,
            &HashMap::new(),
            &SchemaRegistry::new(),
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &orphans,
            &[],
        );
        assert!(plan.effects().is_empty(), "{plan:#?}");
        assert_eq!(plan.errors(), expected.as_slice(), "offset {offset}");
    }
}

#[test]
fn in_flight_orphan_is_create_in_flight_orphan_error() {
    use crate::provider::{CreateAttempt, PendingToken, Sent};

    let id = ResourceId::with_identity("test.resource", "orphan");
    let pending = CreateAttempt::new(id.clone())
        .0
        .pending(PendingToken::new("opaque"), Sent::AllRequestAttributes, 1)
        .persist(Default::default(), Default::default());
    let orphans = Orphans::from(
        [Orphan::create_in_flight(
            pending,
            Some(absolute_binding("orphan")),
            crate::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );
    let plan = create_plan(
        &[],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &orphans,
        &[],
    );

    assert!(plan.effects().is_empty());
    assert_eq!(plan.errors().len(), 1);
    assert_eq!(plan.errors()[0].resource_id, id);
    assert_eq!(plan.errors()[0].kind, PlanErrorKind::CreateInFlightOrphan);
}

#[test]
fn outcome_unknown_blocks_both_desired_create_and_orphan_cleanup() {
    let desired = Resource::with_provider("mock", "test.Resource", "managed", None);
    let desired_id = desired.id.clone();
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([(
            desired_id.clone(),
            Current::create_outcome_unknown(unknown_create_outcome(desired_id.clone())),
        )]),
        &SchemaRegistry::new(),
        std::slice::from_ref(&desired),
    );
    let desired_plan = create_plan(
        std::slice::from_ref(&desired),
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );
    assert!(desired_plan.effects().is_empty());
    assert_eq!(
        desired_plan.errors()[0].kind,
        crate::plan::PlanError::create_outcome_unknown(&unknown_create_outcome(desired_id.clone()))
            .kind
    );

    let orphan_id = ResourceId::with_provider_identity("mock", "test.Resource", "orphan", None);
    let orphans = Orphans::from(
        [Orphan::create_outcome_unknown(
            unknown_create_outcome(orphan_id.clone()),
            Some(absolute_binding("orphan")),
            crate::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );
    let orphan_plan = create_plan(
        &[],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &orphans,
        &[],
    );
    assert!(orphan_plan.effects().is_empty());
    assert_eq!(
        orphan_plan.errors()[0].kind,
        crate::plan::PlanError::create_outcome_unknown(&unknown_create_outcome(orphan_id)).kind
    );
}

#[test]
fn import_replacement_suppresses_only_the_matching_provider_instance() {
    let imported: Resource = Resource::with_provider(
        "mock",
        "test.Resource",
        "shared",
        Some("imported".to_string()),
    );
    let other: Resource =
        Resource::with_provider("mock", "test.Resource", "shared", Some("other".to_string()));
    let imported_id = imported.id.clone();
    let other_id = other.id.clone();
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([(
            imported_id.clone(),
            Current::create_outcome_unknown(unknown_create_outcome(imported_id.clone())),
        )]),
        &SchemaRegistry::new(),
        std::slice::from_ref(&imported),
    );
    let orphans = Orphans::from(
        [Orphan::create_outcome_unknown(
            unknown_create_outcome(other_id.clone()),
            Some(absolute_binding("shared")),
            crate::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );
    let managed = ResolvedResource::collect_resolved([imported]).unwrap();
    let (_import_effect, replacement) = Effect::import_replacing_outcome_unknown(
        ResolvedResourceId::new(imported_id.clone()),
        Value::Concrete(ConcreteValue::String("provider-id".into())),
    );
    let schemas = SchemaRegistry::new();
    let desired = crate::resource::plan_input_desired_resources(&managed, &schemas);

    let plan = create_plan_with_cascades(
        &desired,
        CascadeDependents::new(
            &crate::differ::CascadeSource::from_resolved_provenance(&managed),
            crate::test_support::resolved_targets(
                DeferredCreateTargets::partition_for_expansion(
                    crate::parser::ExpandedFile::<()>::default().into_deferred_for_expressions(),
                    &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .1,
            ),
            &crate::data_source_value::DataSourceValues::empty(),
        ),
        &[],
        &ProviderRouter::new(),
        PlanPriorStates::new(&current, &orphans),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &[],
        &HashSet::from([replacement]),
        &crate::identifier::OtherInstanceMatches::empty(),
        &crate::references::prepare_empty_for_tests(),
    )
    .unwrap()
    .finish(std::iter::empty(), |_| {});

    assert!(plan.effects().is_empty());
    assert_eq!(plan.errors().len(), 1);
    assert_eq!(plan.errors()[0].resource_id, other_id);
    assert!(matches!(
        plan.errors()[0].kind,
        PlanErrorKind::CreateOutcomeUnknown(_)
    ));
}

#[test]
fn changed_provider_instance_rejects_resume() {
    use crate::effect::Effect;
    use crate::provider::{CreateAttempt, PendingToken, Sent};

    let desired = Resource::with_provider(
        "mock",
        "test.resource",
        "managed",
        Some("new-route".to_string()),
    );
    let desired_id = desired.id.clone();
    let persisted_id = ResourceId::with_provider_identity(
        "mock",
        "test.resource",
        "managed",
        Some("issuing-route".to_string()),
    );
    let pending = CreateAttempt::new(persisted_id.clone())
        .0
        .pending(PendingToken::new("opaque"), Sent::AllRequestAttributes, 1)
        .persist(Default::default(), Default::default());
    let current = crate::resource::into_plan_input_current_map(
        HashMap::from([(desired_id.clone(), Current::create_in_flight(pending))]),
        &SchemaRegistry::new(),
        std::slice::from_ref(&desired),
    );

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(
        !plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Create(_) | Effect::ResumeCreate { .. })),
        "a routing mismatch must leave the persisted continuation untouched"
    );
    assert_eq!(plan.errors().len(), 1);
    assert_eq!(
        plan.errors()[0].kind,
        PlanErrorKind::ResumeCreateRoutingMismatch {
            persisted: persisted_id,
        }
    );
}

fn provider_ready<S: Clone, D: Clone + Default>(
    resource: crate::resource::Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
) -> crate::provider::ProviderReadyResource {
    let bindings = crate::binding_index::ResolvedBindings::default();
    let gate = crate::executor::ModuleConstraintGate::from_live_compositions(&[]);
    let schemas = crate::test_utils::preparation_schemas_with_attributes(
        &resource.id,
        crate::schema::SchemaKind::Resource,
        &resource.attributes,
    );
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |type_checks| {
            let context = crate::executor::ProviderPreparationContext::for_test(
                &bindings,
                &gate,
                &[],
                &crate::provider::NoopNormalizer,
                &schemas,
                type_checks,
            );
            futures::executor::block_on(crate::executor::prepare_provider_ready_resource(
                resource, &context,
            ))
            .expect("test resource should pass provider preparation")
        },
    )
}

/// Build a struct view whose leaf children record the
/// top-level keys previously authored by the user.
fn explicit_top_level(keys: &[&str]) -> ExplicitFieldsView {
    ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: keys
                .iter()
                .map(|k| ((*k).to_string(), ExplicitFieldsViewNode::Leaf))
                .collect(),
        },
    }
}

fn nested_create_only_schema() -> crate::schema::ResourceSchema {
    use crate::schema::ResourceSchema;

    use crate::schema::{AttributeSchema, AttributeType, StructField};

    ResourceSchema::new("example.Widget").attribute(
        AttributeSchema::required(
            "config",
            AttributeType::struct_(
                "Config",
                vec![
                    StructField::optional("immutable", AttributeType::string())
                        .create_only()
                        .build(),
                    StructField::required("mutable", AttributeType::string()).build(),
                ],
            ),
        )
        .build(),
    )
}

fn nested_config(mutable: &str, immutable: Option<&str>) -> Value {
    let mut fields = IndexMap::from([(
        "mutable".to_string(),
        Value::Concrete(ConcreteValue::String(mutable.into())),
    )]);
    if let Some(immutable) = immutable {
        fields.insert(
            "immutable".to_string(),
            Value::Concrete(ConcreteValue::String(immutable.into())),
        );
    }
    Value::Concrete(ConcreteValue::Map(fields))
}

fn nested_create_only_plan(
    desired_mutable: &str,
    current_mutable: &str,
    authored_immutable: bool,
) -> Plan {
    let desired = Resource::new("example.Widget", "widget")
        .with_attribute("config", nested_config(desired_mutable, None));
    let id = desired.id.clone();
    let schema = nested_create_only_schema();
    let mut registry = SchemaRegistry::new();
    registry.insert(
        "",
        schema
            .validate()
            .expect("nested create-only fixture schema must be valid"),
    );
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id.clone(),
            HashMap::from([(
                "config".to_string(),
                nested_config(current_mutable, Some("provider-or-authored")),
            )]),
        ),
    )]);
    let mut config_children =
        HashMap::from([("mutable".to_string(), ExplicitFieldsViewNode::Leaf)]);
    if authored_immutable {
        config_children.insert("immutable".to_string(), ExplicitFieldsViewNode::Leaf);
    }
    let prev_explicit = HashMap::from([(
        id,
        ExplicitFieldsView {
            node: ExplicitFieldsViewNode::Struct {
                children: HashMap::from([(
                    "config".to_string(),
                    ExplicitFieldsViewNode::Struct {
                        children: config_children,
                    },
                )]),
            },
        },
    )]);
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &registry,
        std::slice::from_ref(&desired),
    );

    create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &registry,
        &empty_lifted_saved_attrs(),
        &prev_explicit,
        &Orphans::new(),
        &[],
    )
}

#[test]
fn removing_authored_nested_create_only_field_plans_replacement() {
    let plan = nested_create_only_plan("same", "same", true);

    assert!(!plan.has_errors(), "unexpected errors: {:?}", plan.errors());
    assert_eq!(plan.summary().replace, 1, "unexpected plan: {plan:?}");
    assert_eq!(plan.summary().update, 0, "unexpected plan: {plan:?}");
}

#[test]
fn provider_filled_nested_create_only_field_does_not_replace() {
    let plan = nested_create_only_plan("new", "old", false);

    assert!(!plan.has_errors(), "unexpected errors: {:?}", plan.errors());
    assert_eq!(plan.summary().replace, 0, "unexpected plan: {plan:?}");
    assert_eq!(plan.summary().update, 1, "unexpected plan: {plan:?}");
}

fn plan_nested_create_only_with_authoring(
    schema: crate::schema::ResourceSchema,
    desired_config: Value,
    current_config: Value,
    authoring: ExplicitFieldsView,
) -> Plan {
    let desired =
        Resource::new("example.Widget", "widget").with_attribute("config", desired_config);
    let id = desired.id.clone();
    let mut registry = SchemaRegistry::new();
    registry.insert(
        "",
        schema.validate().expect("valid nested create-only schema"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(
            id.clone(),
            existing_state(
                id.clone(),
                HashMap::from([("config".to_string(), current_config)]),
            ),
        )]),
        &registry,
        std::slice::from_ref(&desired),
    );
    create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &registry,
        &empty_lifted_saved_attrs(),
        &HashMap::from([(id, authoring)]),
        &Orphans::new(),
        &[],
    )
}

#[test]
fn authored_empty_struct_removes_nested_create_only_only_with_authoring_evidence() {
    use crate::schema::ResourceSchema;

    use crate::schema::{AttributeSchema, AttributeType, StructField};

    for recorded in [true, false] {
        let schema = ResourceSchema::new("example.Widget").attribute(
            AttributeSchema::required(
                "config",
                AttributeType::struct_(
                    "Config",
                    vec![
                        StructField::optional("immutable", AttributeType::string())
                            .create_only()
                            .build(),
                    ],
                ),
            )
            .build(),
        );
        let current_config = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "immutable".to_string(),
            Value::Concrete(ConcreteValue::String("authored-or-provider".into())),
        )])));
        let authoring = if recorded {
            ExplicitFieldsView {
                node: ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([(
                        "config".to_string(),
                        ExplicitFieldsViewNode::Struct {
                            children: HashMap::from([(
                                "immutable".to_string(),
                                ExplicitFieldsViewNode::Leaf,
                            )]),
                        },
                    )]),
                },
            }
        } else {
            ExplicitFieldsView {
                node: ExplicitFieldsViewNode::Unrecorded,
            }
        };
        let plan = plan_nested_create_only_with_authoring(
            schema,
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            current_config,
            authoring,
        );

        assert!(!plan.has_errors(), "unexpected plan: {plan:?}");
        assert_eq!(plan.summary().replace, usize::from(recorded), "{plan:?}");
        assert_eq!(plan.summary().update, 0, "{plan:?}");
        if !recorded {
            assert!(
                plan.effects().is_empty(),
                "no authored removal is recorded: {plan:?}"
            );
        }
    }
}

#[test]
fn canonical_empty_nested_create_only_struct_does_not_replace_mutable_update() {
    use crate::schema::ResourceSchema;

    use crate::schema::{AttributeSchema, AttributeType, StructField};

    let schema = ResourceSchema::new("example.Widget").attribute(
        AttributeSchema::required(
            "config",
            AttributeType::struct_(
                "Config",
                vec![
                    StructField::optional(
                        "immutable",
                        AttributeType::struct_(
                            "Immutable",
                            vec![StructField::optional("key", AttributeType::string()).build()],
                        ),
                    )
                    .create_only()
                    .build(),
                    StructField::required("mutable", AttributeType::string()).build(),
                ],
            ),
        )
        .build(),
    );
    let desired_config = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        (
            "mutable".to_string(),
            Value::Concrete(ConcreteValue::String("new".into())),
        ),
        (
            "immutable".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
        ),
    ])));
    let current_config = nested_config("old", None);
    let authoring = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: HashMap::from([(
                "config".to_string(),
                ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([(
                        "mutable".to_string(),
                        ExplicitFieldsViewNode::Leaf,
                    )]),
                },
            )]),
        },
    };
    let plan =
        plan_nested_create_only_with_authoring(schema, desired_config, current_config, authoring);

    assert!(!plan.has_errors(), "unexpected plan: {plan:?}");
    assert_eq!(plan.summary().replace, 0, "{plan:?}");
    assert_eq!(plan.summary().update, 1, "{plan:?}");
}

struct HintProvider {
    hints: Vec<crate::wait::BindingPattern>,
}

impl crate::provider::Provider for HintProvider {
    fn name(&self) -> &str {
        "hint"
    }

    fn read(
        &self,
        _id: &ResourceId,
        _identifier: &crate::provider::AppliedIdentifier,
        _request: crate::provider::ReadRequest,
    ) -> crate::provider::BoxFuture<'_, crate::provider::ProviderResult<crate::provider::ReadOutcome>>
    {
        Box::pin(async { panic!("unexpected read") })
    }

    fn read_data_source(
        &self,
        _resource: &crate::provider::ProviderReadyDataSource,
    ) -> crate::provider::BoxFuture<'_, crate::provider::ProviderResult<State>> {
        Box::pin(async { panic!("unexpected read_data_source") })
    }

    fn create(
        &self,
        _id: &ResourceId,
        _request: crate::provider::CreateRequest,
        _attempt: crate::provider::CreateAttempt,
    ) -> crate::provider::BoxFuture<
        '_,
        Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>,
    > {
        Box::pin(async { panic!("unexpected create") })
    }

    fn resume_create(
        &self,
        _request: crate::provider::ResumeCreateRequest,
    ) -> crate::provider::BoxFuture<
        '_,
        Result<crate::provider::ResumeOutcome, crate::provider::ResumeFailure>,
    > {
        Box::pin(async { panic!("unexpected resume_create") })
    }

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &crate::provider::AppliedIdentifier,
        _request: crate::provider::UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> crate::provider::BoxFuture<
        '_,
        crate::provider::ProviderResult<crate::provider::UpdateOutcome>,
    > {
        Box::pin(async { panic!("unexpected update") })
    }

    fn delete(
        &self,
        _attempt: crate::provider::DeleteAttempt,
    ) -> crate::provider::BoxFuture<'_, crate::provider::ProviderResult<()>> {
        Box::pin(async { panic!("unexpected delete") })
    }

    fn satisfier_hint(
        &self,
        _target_id: &ResourceId,
        _attr_path: &crate::wait::predicate::AttrPath,
    ) -> crate::provider::ProviderResult<Vec<crate::wait::BindingPattern>> {
        Ok(self.hints.clone())
    }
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

#[test]
fn create_before_destroy_rejects_unchanged_plain_unique_name() {
    let mut resource = Resource::new("s3.Bucket", "my-bucket")
        .with_attribute(
            "bucket_name",
            Value::Concrete(ConcreteValue::String("my-bucket".into())),
        )
        .with_attribute(
            "object_lock_enabled",
            Value::Concrete(ConcreteValue::Bool(true)),
        );
    resource.directives.create_before_destroy = true;

    let resources = vec![resource];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "bucket_name".to_string(),
        Value::Concrete(ConcreteValue::String("my-bucket".into())),
    );
    attrs.insert(
        "object_lock_enabled".to_string(),
        Value::Concrete(ConcreteValue::Bool(false)),
    );
    current_states.insert(
        ResourceId::with_identity("s3.Bucket", "my-bucket"),
        existing_state(ResourceId::with_identity("s3.Bucket", "my-bucket"), attrs),
    );

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("s3.Bucket")
            .attribute(
                PatternAttributeSchema::optional("bucket_name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "object_lock_enabled",
                    PatternAttributeType::bool(),
                )
                .create_only()
                .build(),
            )
            .with_unique_name_attribute("bucket_name"))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(plan.effects().is_empty());
    assert_eq!(plan.errors().len(), 1);
    assert!(matches!(&plan.errors()[0].kind,
        PlanErrorKind::UnchangedUniqueName(cause) if cause.attribute == "bucket_name" && cause.value == "my-bucket"));
}

#[test]
fn create_before_destroy_rejects_unchanged_updateable_unique_name() {
    let mut resource = Resource::new("logs.LogGroup", "my-log-group")
        .with_attribute(
            "log_group_name".to_string(),
            Value::Concrete(ConcreteValue::String("my-log-group".into())),
        )
        .with_attribute(
            "kms_key_id",
            Value::Concrete(ConcreteValue::String("new-key".into())),
        );
    resource.directives.create_before_destroy = true;

    let resources = vec![resource];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "log_group_name".to_string(),
        Value::Concrete(ConcreteValue::String("my-log-group".into())),
    );
    attrs.insert(
        "kms_key_id".to_string(),
        Value::Concrete(ConcreteValue::String("old-key".into())),
    );
    current_states.insert(
        ResourceId::with_identity("logs.LogGroup", "my-log-group"),
        existing_state(
            ResourceId::with_identity("logs.LogGroup", "my-log-group"),
            attrs,
        ),
    );

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("logs.LogGroup")
            .attribute(
                // log_group_name is NOT create-only in this test (can be renamed)
                PatternAttributeSchema::optional("log_group_name", PatternAttributeType::string())
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("kms_key_id", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .with_unique_name_attribute("log_group_name"))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(plan.effects().is_empty());
    assert_eq!(plan.errors().len(), 1);
    assert!(matches!(&plan.errors()[0].kind,
        PlanErrorKind::UnchangedUniqueName(cause) if cause.attribute == "log_group_name" && cause.value == "my-log-group"));
}

#[test]
fn delete_first_preserves_plain_unique_name() {
    // Default directives (create_before_destroy = false)
    let resources = vec![
        Resource::new("s3.Bucket", "my-bucket")
            .with_attribute(
                "bucket_name",
                Value::Concrete(ConcreteValue::String("my-bucket".into())),
            )
            .with_attribute(
                "object_lock_enabled",
                Value::Concrete(ConcreteValue::Bool(true)),
            ),
    ];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "bucket_name".to_string(),
        Value::Concrete(ConcreteValue::String("my-bucket".into())),
    );
    attrs.insert(
        "object_lock_enabled".to_string(),
        Value::Concrete(ConcreteValue::Bool(false)),
    );
    current_states.insert(
        ResourceId::with_identity("s3.Bucket", "my-bucket"),
        existing_state(ResourceId::with_identity("s3.Bucket", "my-bucket"), attrs),
    );

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("s3.Bucket")
            .attribute(
                PatternAttributeSchema::optional("bucket_name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "object_lock_enabled",
                    PatternAttributeType::bool(),
                )
                .create_only()
                .build(),
            )
            .with_unique_name_attribute("bucket_name"))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(!plan.has_errors(), "{:?}", plan.errors());
    assert_eq!(plan.effects().len(), 2);
    let metadata =
        replacement_metadata(&plan, &ResourceId::with_identity("s3.Bucket", "my-bucket"));
    let Effect::Create(target) = &plan.effects()[metadata.create_idx] else {
        panic!("expected create");
    };
    crate::assert_differ_eq!(
        target.get_attr("bucket_name"),
        Some(&Value::Concrete(ConcreteValue::String("my-bucket".into())))
    );
    assert!(!metadata.create_before_destroy);
}

#[test]
fn create_before_destroy_admits_prefix_backed_unique_name() {
    let mut resource = Resource::new("s3.Bucket", "my-bucket")
        .with_attribute(
            "bucket_name",
            Value::Concrete(ConcreteValue::String("my-app-abc12345".into())),
        )
        .with_attribute(
            "object_lock_enabled",
            Value::Concrete(ConcreteValue::Bool(true)),
        );
    resource.directives.create_before_destroy = true;
    // Simulate that name_prefix was used
    resource
        .prefixes
        .insert("bucket_name".to_string(), "my-app-".to_string());

    let resources = vec![resource];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "bucket_name".to_string(),
        Value::Concrete(ConcreteValue::String("my-app-abc12345".into())),
    );
    attrs.insert(
        "object_lock_enabled".to_string(),
        Value::Concrete(ConcreteValue::Bool(false)),
    );
    current_states.insert(
        ResourceId::with_identity("s3.Bucket", "my-bucket"),
        existing_state(ResourceId::with_identity("s3.Bucket", "my-bucket"), attrs),
    );

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("s3.Bucket")
            .attribute(
                PatternAttributeSchema::optional("bucket_name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "object_lock_enabled",
                    PatternAttributeType::bool(),
                )
                .create_only()
                .build(),
            )
            .with_unique_name_attribute("bucket_name"))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(!plan.has_errors(), "{:?}", plan.errors());
    assert_eq!(plan.effects().len(), 2);
    let metadata =
        replacement_metadata(&plan, &ResourceId::with_identity("s3.Bucket", "my-bucket"));
    let Effect::Create(target) = &plan.effects()[metadata.create_idx] else {
        panic!("expected create");
    };
    assert!(matches!(target.get_attr("bucket_name"),
        Some(Value::Deferred(crate::resource::DeferredValue::Unknown(crate::resource::ApplyTimeUnknown::PendingPrefixName(pending))))
            if pending.prefix() == "my-app-"));
    assert!(metadata.create_before_destroy);
}

#[test]
fn create_before_destroy_without_unique_name_attribute_emits_plan_error() {
    let mut resource = Resource::new("ec2.Vpc", "my-vpc").with_attribute(
        "cidr_block",
        Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
    );
    resource.directives.create_before_destroy = true;

    let resources = vec![resource];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );
    current_states.insert(
        ResourceId::with_identity("ec2.Vpc", "my-vpc"),
        existing_state(ResourceId::with_identity("ec2.Vpc", "my-vpc"), attrs),
    );

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .with_conflicting_replacement())
        .validate()
        .expect("schema fixture must be valid"),
        // No unique_name_attribute set.
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(plan.effects().is_empty());
    assert!(plan.has_errors());
    assert_eq!(
        plan.errors()[0].resource_id,
        ResourceId::with_identity("ec2.Vpc", "my-vpc")
    );
    assert_eq!(
        &plan.errors()[0].kind,
        &PlanErrorKind::ReplacementCannotCoexist(ReplacementCannotCoexistError {
            resource_type: "ec2.Vpc".to_string(),
            resource_identity: "my-vpc".to_string(),
        })
    );
    assert_eq!(
        plan.errors()[0]
            .display_with_project_dir(std::path::Path::new("."))
            .to_string(),
        "ec2.Vpc.my-vpc: resource type 'ec2.Vpc' does not support create_before_destroy: the replacement cannot coexist with the original"
    );
}

#[test]
fn create_before_destroy_with_coexisting_replacement_preserves_authored_target() {
    let mut resource = Resource::new("ec2.Vpc", "my-vpc").with_attribute(
        "cidr_block",
        Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
    );
    resource.directives.create_before_destroy = true;

    let resources = vec![resource];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );
    current_states.insert(
        ResourceId::with_identity("ec2.Vpc", "my-vpc"),
        existing_state(ResourceId::with_identity("ec2.Vpc", "my-vpc"), attrs),
    );

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .with_coexisting_replacement())
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(!plan.has_errors(), "unexpected errors: {:?}", plan.errors());
    assert_eq!(plan.effects().len(), 2);
    let metadata = replacement_metadata(&plan, &ResourceId::with_identity("ec2.Vpc", "my-vpc"));
    assert!(metadata.create_before_destroy);
    assert!(
        metadata.create_idx < metadata.delete_idx,
        "create effect must be ordered before delete for CBD"
    );
    match &plan.effects()[metadata.create_idx] {
        Effect::Create(to) => crate::assert_differ_eq!(
            to.get_attr("cidr_block"),
            Some(&Value::Concrete(ConcreteValue::String(
                "10.1.0.0/16".into()
            )))
        ),
        other => panic!("Expected replacement Create, got {:?}", other),
    }
    assert!(matches!(
        &plan.effects()[metadata.delete_idx],
        Effect::Delete { .. }
    ));
}

#[test]
fn create_before_destroy_with_missing_schema_reports_schema_not_registered() {
    let resource = Resource::new("ec2.Vpc", "my-vpc");
    let from = existing_state(
        ResourceId::with_identity("ec2.Vpc", "my-vpc"),
        HashMap::new(),
    );
    let schemas = SchemaRegistry::new();

    let mut resource = resource;
    resource.directives.create_before_destroy = true;
    let old = crate::effect::DeferredReplaceDelete {
        generation: crate::effect::EffectGeneration::Current,
        id: ResolvedResourceId::new(from.id.clone()),
        identifier: crate::effect::fixture_applied_identifier("old"),
        directives: Default::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
        previous_attributes: from.to_snapshot().attributes,
    };
    let err = crate::replacement::resolve_replacement(
        crate::replacement::ReplacementRequest::new(
            ResolvedResource::collect_resolved([resource])
                .unwrap()
                .remove(0),
            crate::effect::NonEmptyDeletes::try_new(vec![old]).unwrap(),
        ),
        &schemas,
    )
    .unwrap_err();

    assert_eq!(
        PlanErrorKind::from(err),
        PlanErrorKind::SchemaNotRegistered(SchemaNotRegisteredError {
            resource_type: "ec2.Vpc".to_string(),
            resource_identity: "my-vpc".to_string(),
        })
    );
}

#[test]
fn create_before_destroy_preserves_changed_plain_unique_name() {
    // unique_name_attribute itself changed: old-bucket → new-bucket
    let mut resource = Resource::new("s3.Bucket", "my-bucket")
        .with_attribute(
            "bucket_name",
            Value::Concrete(ConcreteValue::String("new-bucket".into())),
        )
        .with_attribute(
            "object_lock_enabled",
            Value::Concrete(ConcreteValue::Bool(true)),
        );
    resource.directives.create_before_destroy = true;

    let resources = vec![resource];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "bucket_name".to_string(),
        Value::Concrete(ConcreteValue::String("old-bucket".into())),
    );
    attrs.insert(
        "object_lock_enabled".to_string(),
        Value::Concrete(ConcreteValue::Bool(true)),
    );
    current_states.insert(
        ResourceId::with_identity("s3.Bucket", "my-bucket"),
        existing_state(ResourceId::with_identity("s3.Bucket", "my-bucket"), attrs),
    );

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("s3.Bucket")
            .attribute(
                PatternAttributeSchema::optional("bucket_name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "object_lock_enabled",
                    PatternAttributeType::bool(),
                )
                .create_only()
                .build(),
            )
            .with_unique_name_attribute("bucket_name"))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(!plan.has_errors(), "{:?}", plan.errors());
    assert_eq!(plan.effects().len(), 2);
    let metadata =
        replacement_metadata(&plan, &ResourceId::with_identity("s3.Bucket", "my-bucket"));
    let Effect::Create(target) = &plan.effects()[metadata.create_idx] else {
        panic!("expected create");
    };
    crate::assert_differ_eq!(
        target.get_attr("bucket_name"),
        Some(&Value::Concrete(ConcreteValue::String("new-bucket".into())))
    );
    assert!(metadata.create_before_destroy);
}

#[test]
fn diff_detects_attribute_removal_with_prev_desired_keys() {
    // User previously had "region" and "tags" in .crn, now only has "region"
    let desired = Resource::new("s3.Bucket", "test").with_attribute(
        "region",
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );

    let mut current_attrs = HashMap::new();
    current_attrs.insert(
        "region".to_string(),
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );
    current_attrs.insert(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "Name".to_string(),
            Value::Concrete(ConcreteValue::String("test".into())),
        )]))),
    );
    let current = existing_state(
        ResourceId::with_identity("s3.Bucket", "test"),
        current_attrs,
    );

    // Previous desired state had both "region" and "tags"
    let prev_explicit = explicit_top_level(&["region", "tags"]);

    let result = diff_test(&desired, &current, None, Some(&prev_explicit), None);
    match result {
        Diff::Update {
            changed_attributes, ..
        } => {
            assert!(
                changed_attributes.contains(&"tags".to_string()),
                "Should detect 'tags' removal, got: {:?}",
                changed_attributes
            );
        }
        _ => panic!("Expected Update, got {:?}", result),
    }
}

#[test]
fn diff_ignores_attributes_not_in_prev_desired_keys() {
    // Current state has "arn" and "region" from provider, but user only ever
    // specified "region" — "arn" was never in prev_desired_keys
    let desired = Resource::new("s3.Bucket", "test");

    let mut current_attrs = HashMap::new();
    current_attrs.insert(
        "region".to_string(),
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );
    current_attrs.insert(
        "arn".to_string(),
        Value::Concrete(ConcreteValue::String("arn:aws:s3:::test".into())),
    );
    let current = existing_state(
        ResourceId::with_identity("s3.Bucket", "test"),
        current_attrs,
    );

    // User previously only specified "region", not "arn"
    let prev_explicit = explicit_top_level(&["region"]);

    let result = diff_test(&desired, &current, None, Some(&prev_explicit), None);
    match result {
        Diff::Update {
            changed_attributes, ..
        } => {
            assert!(
                changed_attributes.contains(&"region".to_string()),
                "Should detect 'region' removal"
            );
            assert!(
                !changed_attributes.contains(&"arn".to_string()),
                "Should NOT detect 'arn' removal since it was never in desired"
            );
        }
        _ => panic!("Expected Update, got {:?}", result),
    }
}

#[test]
fn server_default_struct_field_does_not_appear_in_diff() {
    // The user wrote `lifecycle_configuration { rules: [...] }` but did
    // NOT write `transition_default_minimum_object_size`. AWS returns
    // the latter in `current` as a server-side default. The differ must
    // project current through `prev_explicit` and skip the server-only
    // leaf — no `lifecycle_configuration` change should be reported.
    use indexmap::IndexMap;

    let mut desired_lc = IndexMap::new();
    desired_lc.insert(
        "rules".to_string(),
        Value::Concrete(ConcreteValue::List(vec![{
            let mut rule = IndexMap::new();
            rule.insert(
                "id".to_string(),
                Value::Concrete(ConcreteValue::String("expire".into())),
            );
            Value::Concrete(ConcreteValue::Map(rule))
        }])),
    );
    let desired = Resource::new("s3.Bucket", "test").with_attribute(
        "lifecycle_configuration",
        Value::Concrete(ConcreteValue::Map(desired_lc.clone())),
    );

    let mut current_lc = desired_lc;
    current_lc.insert(
        "transition_default_minimum_object_size".to_string(),
        Value::Concrete(ConcreteValue::String("all_storage_classes_128K".into())),
    );
    let mut current_attrs = HashMap::new();
    current_attrs.insert(
        "lifecycle_configuration".to_string(),
        Value::Concrete(ConcreteValue::Map(current_lc)),
    );
    let saved_attrs = current_attrs.clone();
    let current = existing_state(
        ResourceId::with_identity("s3.Bucket", "test"),
        current_attrs,
    );

    // prev_explicit reflects what the user wrote: lifecycle_configuration > rules
    let prev_explicit = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: std::collections::HashMap::from([(
                "lifecycle_configuration".to_string(),
                ExplicitFieldsViewNode::Struct {
                    children: std::collections::HashMap::from([(
                        "rules".to_string(),
                        ExplicitFieldsViewNode::List {
                            element: Box::new(ExplicitFieldsViewNode::Struct {
                                children: std::collections::HashMap::from([(
                                    "id".to_string(),
                                    ExplicitFieldsViewNode::Leaf,
                                )]),
                            }),
                        },
                    )]),
                },
            )]),
        },
    };

    let result = diff_test(
        &desired,
        &current,
        Some(&crate::test_support::snapshot_attributes(
            (saved_attrs).clone(),
        )),
        Some(&prev_explicit),
        None,
    );
    assert!(
        matches!(result, Diff::NoChange(_)),
        "Server-side default struct leaf must not surface in diff, got: {:?}",
        result
    );
}

#[test]
fn nested_authored_field_removal_produces_update_patch_without_removed_field() {
    let distribution_id =
        ResourceId::with_identity("awscc.cloudfront.Distribution", "distribution");
    let desired_config = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
        "enabled".to_string(),
        Value::Concrete(ConcreteValue::Bool(true)),
    )])));
    let desired = Resource::new("awscc.cloudfront.Distribution", "distribution")
        .with_attribute("distribution_config", desired_config);

    let current_config = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        (
            "enabled".to_string(),
            Value::Concrete(ConcreteValue::Bool(true)),
        ),
        (
            "web_acl_id".to_string(),
            Value::Concrete(ConcreteValue::String("arn:aws:wafv2:acl/test".into())),
        ),
    ])));
    let current_attrs = HashMap::from([("distribution_config".to_string(), current_config)]);
    let current = existing_state(distribution_id.clone(), current_attrs.clone());
    let saved_attrs = HashMap::from([(
        distribution_id,
        crate::test_support::snapshot_attributes(current_attrs),
    )]);
    let prev_explicit = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: HashMap::from([(
                "distribution_config".to_string(),
                ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([
                        ("enabled".to_string(), ExplicitFieldsViewNode::Leaf),
                        ("web_acl_id".to_string(), ExplicitFieldsViewNode::Leaf),
                    ]),
                },
            )]),
        },
    };

    let result = diff_test(
        &desired,
        &current,
        saved_attrs.get(&desired.id),
        Some(&prev_explicit),
        None,
    );
    let Diff::Update {
        from,
        to,
        changed_attributes,
        ..
    } = result
    else {
        panic!("Expected nested authored removal to produce Update");
    };

    assert_eq!(changed_attributes, vec!["distribution_config".to_string()]);
    let schema = crate::schema::CompiledResourceSchema::new("awscc.cloudfront.Distribution");
    let patch = crate::provider::build_update_patch(
        &changed_attributes,
        &provider_ready(to),
        &from,
        &schema,
    )
    .expect("fixture update patch is valid")
    .to_patch();
    assert_eq!(patch.ops.len(), 1);
    let crate::provider::PatchOp::Replace {
        value: Value::Concrete(ConcreteValue::Map(patch_config)),
        ..
    } = &patch.ops[0]
    else {
        panic!("Expected replacement value to be the desired distribution config");
    };
    assert!(
        !patch_config.contains_key("web_acl_id"),
        "Update patch must not merge the removed nested field back into the desired value"
    );
}

#[test]
fn saved_server_default_nested_field_not_authored_remains_no_change() {
    let bucket_id = ResourceId::with_identity("s3.Bucket", "test");
    let desired_config = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
        "rule".to_string(),
        Value::Concrete(ConcreteValue::String("expire".into())),
    )])));
    let desired = Resource::new("s3.Bucket", "test")
        .with_attribute("lifecycle_configuration", desired_config);

    let current_config = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        (
            "rule".to_string(),
            Value::Concrete(ConcreteValue::String("expire".into())),
        ),
        (
            "transition_default_minimum_object_size".to_string(),
            Value::Concrete(ConcreteValue::String("all_storage_classes_128K".into())),
        ),
    ])));
    let current_attrs = HashMap::from([("lifecycle_configuration".to_string(), current_config)]);
    let current = existing_state(bucket_id, current_attrs.clone());
    let prev_explicit = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: HashMap::from([(
                "lifecycle_configuration".to_string(),
                ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([("rule".to_string(), ExplicitFieldsViewNode::Leaf)]),
                },
            )]),
        },
    };

    let result = diff_test(
        &desired,
        &current,
        Some(&crate::test_support::snapshot_attributes(
            (current_attrs).clone(),
        )),
        Some(&prev_explicit),
        None,
    );

    assert!(
        matches!(result, Diff::NoChange(_)),
        "Saved server default absent from prior authoring must remain unmanaged, got {result:?}"
    );
}

#[test]
fn list_union_authoring_does_not_turn_provider_field_into_removal() {
    let resource_id = ResourceId::with_identity("example.Listener", "listener");
    let desired_rules = Value::Concrete(ConcreteValue::List(vec![
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("port".to_string(), Value::Concrete(ConcreteValue::Int(80))),
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("web".into())),
            ),
        ]))),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "port".to_string(),
            Value::Concrete(ConcreteValue::Int(443)),
        )]))),
    ]));
    let current_rules = Value::Concrete(ConcreteValue::List(vec![
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("port".to_string(), Value::Concrete(ConcreteValue::Int(80))),
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("web".into())),
            ),
        ]))),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("port".to_string(), Value::Concrete(ConcreteValue::Int(443))),
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("provider-default".into())),
            ),
        ]))),
    ]));
    let desired =
        Resource::new("example.Listener", "listener").with_attribute("rules", desired_rules);
    let current_attrs = HashMap::from([("rules".to_string(), current_rules)]);
    let current = existing_state(resource_id, current_attrs.clone());
    let prev_explicit = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: HashMap::from([(
                "rules".to_string(),
                ExplicitFieldsViewNode::List {
                    element: Box::new(ExplicitFieldsViewNode::Struct {
                        children: HashMap::from([
                            ("port".to_string(), ExplicitFieldsViewNode::Leaf),
                            ("description".to_string(), ExplicitFieldsViewNode::Leaf),
                        ]),
                    }),
                },
            )]),
        },
    };

    let result = diff_test(
        &desired,
        &current,
        Some(&crate::test_support::snapshot_attributes(
            (current_attrs).clone(),
        )),
        Some(&prev_explicit),
        None,
    );

    assert!(
        matches!(result, Diff::NoChange(_)),
        "List-union authoring must not unset a field populated on only one element, got {result:?}"
    );
}

#[test]
fn list_elements_authored_field_removal_produces_update_for_paired_element() {
    let resource_id = ResourceId::with_identity("example.Listener", "listener");
    let rule = |port, description: Option<&str>| {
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
    };
    let desired_rules = Value::Concrete(ConcreteValue::List(vec![rule(80, None), rule(443, None)]));
    let current_rules = Value::Concrete(ConcreteValue::List(vec![
        rule(443, Some("provider-default")),
        rule(80, Some("web")),
    ]));
    let desired =
        Resource::new("example.Listener", "listener").with_attribute("rules", desired_rules);
    let current_attrs = HashMap::from([("rules".to_string(), current_rules)]);
    let current = existing_state(resource_id, current_attrs.clone());
    let prev_explicit = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: HashMap::from([(
                "rules".to_string(),
                ExplicitFieldsViewNode::ListElements {
                    elements: vec![
                        ExplicitFieldsViewNode::Struct {
                            children: HashMap::from([(
                                "port".to_string(),
                                ExplicitFieldsViewNode::Leaf,
                            )]),
                        },
                        ExplicitFieldsViewNode::Struct {
                            children: HashMap::from([
                                ("port".to_string(), ExplicitFieldsViewNode::Leaf),
                                ("description".to_string(), ExplicitFieldsViewNode::Leaf),
                            ]),
                        },
                    ],
                },
            )]),
        },
    };

    let ExplicitFieldsViewNode::Struct { children } = &prev_explicit.node else {
        unreachable!();
    };
    let effective_desired = crate::resource::merge_with_saved(
        &(desired.attributes["rules"]).to_snapshot(),
        crate::resource::SavedValueViews::same(&(current_attrs["rules"]).to_snapshot()),
        &children["rules"],
        None,
        crate::schema::empty_defs_for_schema_walks(),
        &super::exact_comparison_context_for_tests(),
    );
    let crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(effective_rules)) =
        effective_desired
    else {
        panic!("expected effective desired rules list");
    };
    let crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(port_80)) =
        &effective_rules[0]
    else {
        panic!("expected port 80 map");
    };
    let crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(port_443)) =
        &effective_rules[1]
    else {
        panic!("expected port 443 map");
    };
    assert!(!port_80.contains_key("description"));
    crate::assert_differ_eq!(
        port_443.get("description"),
        Some(&Value::Concrete(ConcreteValue::String("provider-default".into())).to_snapshot())
    );

    let result = diff_test(
        &desired,
        &current,
        Some(&crate::test_support::snapshot_attributes(
            (current_attrs).clone(),
        )),
        Some(&prev_explicit),
        None,
    );

    let Diff::Update {
        changed_attributes, ..
    } = result
    else {
        panic!("Expected the paired authored-field removal to produce an Update");
    };
    assert_eq!(changed_attributes, vec!["rules".to_string()]);
}

#[test]
fn legacy_migrated_leaf_list_authoring_preserves_provider_nested_fields() {
    let resource_id = ResourceId::with_identity("example.Listener", "listener");
    let rule = |description: Option<&str>| {
        let mut fields =
            IndexMap::from([("port".to_string(), Value::Concrete(ConcreteValue::Int(80)))]);
        if let Some(description) = description {
            fields.insert(
                "description".to_string(),
                Value::Concrete(ConcreteValue::String(description.to_string().into())),
            );
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };
    let desired_rules = Value::Concrete(ConcreteValue::List(vec![rule(None), rule(None)]));
    let current_rules = Value::Concrete(ConcreteValue::List(vec![rule(Some("web")), rule(None)]));
    let desired = Resource::new("example.Listener", "listener")
        .with_attribute("rules", desired_rules.clone());
    let current_attrs = HashMap::from([("rules".to_string(), current_rules)]);
    let current = existing_state(resource_id, current_attrs.clone());
    let prev_explicit = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: HashMap::from([("rules".to_string(), ExplicitFieldsViewNode::Leaf)]),
        },
    };

    let result = diff_test(
        &desired,
        &current,
        Some(&crate::test_support::snapshot_attributes(
            (current_attrs).clone(),
        )),
        Some(&prev_explicit),
        None,
    );
    assert!(
        matches!(result, Diff::NoChange(_)),
        "legacy Leaf list authoring must retain provider-populated element fields, got {result:?}"
    );
}

#[test]
fn whole_value_list_authoring_compares_and_sends_the_full_desired_list() {
    let resource_id = ResourceId::with_identity("example.Listener", "listener");
    let rule = |description: Option<&str>| {
        let mut fields =
            IndexMap::from([("port".to_string(), Value::Concrete(ConcreteValue::Int(80)))]);
        if let Some(description) = description {
            fields.insert(
                "description".to_string(),
                Value::Concrete(ConcreteValue::String(description.to_string().into())),
            );
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };
    let desired_rules = Value::Concrete(ConcreteValue::List(vec![rule(None), rule(None)]));
    let current_rules = Value::Concrete(ConcreteValue::List(vec![rule(Some("web")), rule(None)]));
    let desired = Resource::new("example.Listener", "listener")
        .with_attribute("rules", desired_rules.clone());
    let current_attrs = HashMap::from([("rules".to_string(), current_rules)]);
    let current = existing_state(resource_id, current_attrs.clone());
    let authored = crate::explicit::build_from_resource(&desired);
    let pending = crate::explicit::PendingRemovals::try_new([vec![
        "rules".to_string(),
        "description".to_string(),
    ]])
    .unwrap();
    let prev_explicit = ExplicitFieldsView::new(&authored, Some(&pending));

    let result = diff_test(
        &desired,
        &current,
        Some(&crate::test_support::snapshot_attributes(
            (current_attrs).clone(),
        )),
        Some(&prev_explicit),
        None,
    );
    let Diff::Update {
        from,
        to,
        changed_attributes,
        ..
    } = result
    else {
        panic!("WholeList list authoring must compare the full list value");
    };
    assert_eq!(changed_attributes, vec!["rules".to_string()]);

    let schema = crate::schema::CompiledResourceSchema::new("example.Listener");
    let patch = crate::provider::build_update_patch(
        &changed_attributes,
        &provider_ready(to),
        &from,
        &schema,
    )
    .expect("fixture update patch is valid")
    .to_patch();
    assert_eq!(patch.ops.len(), 1);
    assert!(matches!(
        &patch.ops[0],
        crate::provider::PatchOp::Replace { value, .. } if crate::resource::DifferEq::differ_eq(&(value), &(&desired_rules))
    ));
}

#[test]
fn unchanged_dsl_after_writeback_pairs_raw_saved_list_without_phantom_removal() {
    let cfg = |with_timeout: bool| {
        let mut fields = IndexMap::from([(
            "retries".to_string(),
            Value::Concrete(ConcreteValue::Int(3)),
        )]);
        if with_timeout {
            fields.insert(
                "timeout".to_string(),
                Value::Concrete(ConcreteValue::Int(30)),
            );
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };
    let rule = |id: &str, with_description: bool, with_timeout: bool| {
        let mut fields = IndexMap::from([
            (
                "id".to_string(),
                Value::Concrete(ConcreteValue::String(id.to_string().into())),
            ),
            ("cfg".to_string(), cfg(with_timeout)),
        ]);
        if with_description {
            fields.insert(
                "desc".to_string(),
                Value::Concrete(ConcreteValue::String(String::new().into())),
            );
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };

    let authored = Resource::new("example.Listener", "listener").with_attribute(
        "rules",
        Value::Concrete(ConcreteValue::List(vec![
            rule("first", false, false),
            rule("second", true, false),
        ])),
    );
    let saved_attributes = std::collections::BTreeMap::from([(
        "rules".to_string(),
        Value::Concrete(ConcreteValue::List(vec![
            rule("first", false, true),
            rule("second", true, true),
            rule("server-default", true, true),
        ])),
    )]);
    let sent = crate::executor::AcceptedRequest::from_create_permit_for_test(
        &crate::test_utils::prepared_write::create_permit(&authored),
    );
    let sent_desired = sent.sent_desired_attributes();
    let prior = crate::explicit::build_from_resource_for_stored_values_after_send(
        &authored,
        None,
        &saved_attributes,
        &sent_desired,
        None,
        &super::exact_comparison_context_for_tests(),
    );
    let prior = prior.view();
    let ExplicitFieldsViewNode::Struct { children } = &prior.node else {
        panic!("expected resource-root Struct");
    };
    let ExplicitFieldsViewNode::ListElements { elements } = &children["rules"] else {
        panic!("expected stored-index-aligned ListElements");
    };
    assert_eq!(elements.len(), 3);
    assert!(matches!(elements[2], ExplicitFieldsViewNode::Unrecorded));

    let current = State::existing(authored.id.clone(), saved_attributes.clone())
        .with_identifier(authored.id.identity_display().to_string());
    let result = diff_test(
        &authored,
        &current,
        Some(&crate::test_support::snapshot_attributes(
            (saved_attributes).clone(),
        )),
        Some(&prior),
        None,
    );

    assert!(
        matches!(result, Diff::NoChange(_)),
        "unchanged DSL after aligned writeback must not remove a sibling provider default, got {result:?}"
    );
}

#[test]
fn migrated_leaf_authoring_for_map_preserves_provider_nested_fields() {
    let resource_id = ResourceId::with_identity("example.Service", "service");
    let desired_settings = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
        "mode".to_string(),
        Value::Concrete(ConcreteValue::String("active".into())),
    )])));
    let current_settings = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        (
            "mode".to_string(),
            Value::Concrete(ConcreteValue::String("active".into())),
        ),
        (
            "provider_default".to_string(),
            Value::Concrete(ConcreteValue::Bool(true)),
        ),
    ])));
    let desired =
        Resource::new("example.Service", "service").with_attribute("settings", desired_settings);
    let current_attrs = HashMap::from([("settings".to_string(), current_settings)]);
    let current = existing_state(resource_id, current_attrs.clone());
    let prev_explicit = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: HashMap::from([("settings".to_string(), ExplicitFieldsViewNode::Leaf)]),
        },
    };

    let result = diff_test(
        &desired,
        &current,
        Some(&crate::test_support::snapshot_attributes(
            (current_attrs).clone(),
        )),
        Some(&prev_explicit),
        None,
    );

    assert!(
        matches!(result, Diff::NoChange(_)),
        "Migrated Leaf authoring must retain nested provider fields, got {result:?}"
    );
}

#[test]
fn nested_reference_removal_updates_consumer_before_deleting_orphan() {
    let distribution_id =
        ResourceId::with_identity("awscc.cloudfront.Distribution", "distribution");
    let web_acl_id = ResourceId::with_identity("awscc.wafv2.WebACL", "web-acl");
    let desired_config = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
        "enabled".to_string(),
        Value::Concrete(ConcreteValue::Bool(true)),
    )])));
    let desired = Resource::new("awscc.cloudfront.Distribution", "distribution")
        .with_root_binding("distribution")
        .with_attribute("distribution_config", desired_config);

    let current_config = Value::Concrete(ConcreteValue::Map(IndexMap::from([
        (
            "enabled".to_string(),
            Value::Concrete(ConcreteValue::Bool(true)),
        ),
        (
            "web_acl_id".to_string(),
            Value::Concrete(ConcreteValue::String("arn:aws:wafv2:acl/test".into())),
        ),
    ])));
    let distribution_attrs = HashMap::from([("distribution_config".to_string(), current_config)]);
    let distribution_state = existing_state(distribution_id.clone(), distribution_attrs.clone())
        .with_dependency_bindings(crate::test_support::persisted([resolved_id(&web_acl_id)]));
    let web_acl_state = existing_state(web_acl_id.clone(), HashMap::new())
        .with_identifier("arn:aws:wafv2:acl/test");
    let current_states = HashMap::from([(distribution_id.clone(), distribution_state)]);
    let saved_attrs = crate::test_support::raw_saved_attrs(HashMap::from([(
        distribution_id.clone(),
        distribution_attrs,
    )]))
    .lift(&SchemaRegistry::new());
    let prev_explicit = HashMap::from([(
        distribution_id.clone(),
        ExplicitFieldsView {
            node: ExplicitFieldsViewNode::Struct {
                children: HashMap::from([(
                    "distribution_config".to_string(),
                    ExplicitFieldsViewNode::Struct {
                        children: HashMap::from([
                            ("enabled".to_string(), ExplicitFieldsViewNode::Leaf),
                            ("web_acl_id".to_string(), ExplicitFieldsViewNode::Leaf),
                        ]),
                    },
                )]),
            },
        },
    )]);
    let orphans = Orphans::from(
        [Orphan::from_state(
            web_acl_state,
            Some(absolute_binding("web_acl")),
            crate::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states,
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &SchemaRegistry::new(),
        &saved_attrs,
        &prev_explicit,
        &orphans,
        &[],
    );

    let update = plan
        .effects()
        .iter()
        .find(|effect| matches!(effect, Effect::Update { .. }))
        .expect("Distribution must be updated");
    let Effect::Update {
        from,
        identifier: _identifier,
        to,
        changed_attributes,
    } = update
    else {
        unreachable!();
    };
    assert_eq!(changed_attributes, &["distribution_config".to_string()]);
    let ready = provider_ready(to.as_resource().clone());
    let schema = crate::schema::CompiledResourceSchema::new("awscc.cloudfront.Distribution");
    let patch = crate::provider::build_update_patch(changed_attributes, &ready, from, &schema)
        .expect("fixture update patch is valid")
        .to_patch();
    let crate::provider::PatchOp::Replace {
        value: crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(patch_config)),
        ..
    } = &patch.ops[0]
    else {
        panic!("Expected distribution_config replacement value");
    };
    assert!(!patch_config.contains_key("web_acl_id"));

    let delete = plan
        .effects()
        .iter()
        .find(|effect| effect.resource_id() == &web_acl_id)
        .expect("WebACL must be deleted");
    let Effect::Delete {
        blocked_by_updates, ..
    } = delete
    else {
        panic!("Expected orphan WebACL Delete");
    };
    assert_eq!(
        blocked_by_updates,
        &std::iter::once(resolved_id(&distribution_id)).collect()
    );
}

#[test]
fn orphan_delete_uses_typed_binding_without_state_attribute() {
    let orphan_id = ResourceId::with_identity("example.Service", "removed-service");
    let network_id = ResolvedResourceId::with_identity("example.Network", "network-id");
    let orphan_state = existing_state(
        orphan_id.clone(),
        HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("removed-service".into())),
        )]),
    )
    .with_identifier("service-123")
    .with_dependency_bindings(crate::test_support::persisted([network_id.clone()]));
    assert!(
        orphan_state
            .attributes
            .keys()
            .all(|key| !key.starts_with('_')),
        "provider-facing state must not carry orphan metadata"
    );

    let orphans = Orphans::from(
        [Orphan::from_state(
            orphan_state,
            Some(absolute_binding("service")),
            crate::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let plan =
        create_plan(
            &[],
            &[],
            &crate::provider::ProviderRouter::new(),
            &crate::resource::into_plan_input_current_map_from_states::<
                crate::resource::NoPlaceholder,
            >(HashMap::new(), &crate::schema::SchemaRegistry::new(), &[]),
            &HashMap::new(),
            &SchemaRegistry::new(),
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &orphans,
            &[],
        );

    let delete = plan
        .effects()
        .iter()
        .find(|effect| effect.resource_id() == &orphan_id)
        .expect("orphan must produce a Delete effect");
    let Effect::Delete {
        binding,
        dependencies,
        ..
    } = delete
    else {
        panic!("expected orphan Delete, got {delete:?}");
    };
    assert_eq!(
        binding.as_ref().map(AbsoluteBindingAddress::as_str),
        Some("service")
    );
    assert_eq!(
        &**dependencies,
        &crate::test_support::persisted([network_id])
    );
}

#[test]
fn desired_resource_uses_same_id_orphan_as_its_current_state_without_explicit_promotion() {
    let id = ResourceId::with_identity("example.Service", "service");
    let desired = Resource::new("example.Service", "service")
        .with_attribute("name", Value::Concrete(ConcreteValue::String("new".into())));
    let orphan = Orphan::from_state(
        existing_state(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("old".into())),
            )]),
        )
        .with_identifier("service-123"),
        Some(absolute_binding("service")),
        crate::resource::PersistedDirectives::default(),
    );

    let plan =
        create_plan(
            &[desired],
            &[],
            &crate::provider::ProviderRouter::new(),
            &crate::resource::into_plan_input_current_map_from_states::<
                crate::resource::NoPlaceholder,
            >(HashMap::new(), &SchemaRegistry::new(), &[]),
            &HashMap::new(),
            &SchemaRegistry::new(),
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &Orphans::from([orphan].map(|orphan| {
                (
                    crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                    orphan,
                )
            })),
            &[],
        );

    assert_eq!(plan.effects().len(), 1, "plan was {plan:#?}");
    let Effect::Update {
        from,
        changed_attributes,
        ..
    } = &plan.effects()[0]
    else {
        panic!("expected an Update against the orphan state, got {plan:#?}");
    };
    assert_eq!(from.identifier.as_deref(), Some("service-123"));
    assert_eq!(changed_attributes, &["name".to_string()]);
}

#[test]
fn orphan_takeover_removes_source_and_rebinds_provider_state() {
    let old_id = ResourceId::with_identity("example.Service", "old");
    let new_id = ResourceId::with_identity("example.Service", "new");
    let orphan = Orphan::from_state(
        existing_state(old_id.clone(), HashMap::new()),
        Some(absolute_binding("service")),
        crate::resource::PersistedDirectives::default(),
    );
    let mut orphans: Orphans = [(ResolvedResourceId::new(old_id.clone()), orphan)]
        .into_iter()
        .collect();

    let move_effect: Effect = Effect::Move(crate::effect::MoveEdge::for_test(
        ResolvedResourceId::new(old_id.clone()),
        ResolvedResourceId::new(new_id.clone()),
        None,
    ));
    let authority = move_effect
        .move_authority()
        .expect("the fixture effect is a move");
    let current = orphans
        .take_rebound(&authority)
        .unwrap()
        .expect("source orphan exists");
    assert!(!orphans.contains_key(&old_id));
    assert!(orphans.is_empty());
    assert_eq!(current.id(), &new_id);
    let moved = match &current {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::CreateInFlight(_pending) => panic!("test fixture cannot be in flight"),
        Current::CreateOutcomeUnknown(_unknown) => {
            panic!("test fixture cannot have an unknown create outcome")
        }
        Current::MissingIdentifier(state) => state.state(),
    };
    assert_eq!(moved.id, new_id);
}

#[tokio::test]
async fn prior_state_transform_keeps_managed_and_data_source_key_spaces_separate() {
    let id = ResourceId::with_provider_identity("mock", "test.Lookup", "shared", None);
    let mut current_states = crate::resource::current_map_from_states(HashMap::from([(
        id.clone(),
        existing_state(id.clone(), HashMap::new()),
    )]));
    let mut data_source_states = HashMap::from([(
        id.clone(),
        crate::resource::SnapshotState::existing(id.clone(), HashMap::new()),
    )]);
    let mut orphans = Orphans::new();

    transform_prior_provider_states(
        &mut current_states,
        &mut data_source_states,
        &mut orphans,
        async |states| {
            for state in states.values_mut() {
                state.attributes.insert(
                    "managed_normalized".to_string(),
                    (Value::Concrete(ConcreteValue::Bool(true))).to_snapshot(),
                );
            }
            Ok::<(), crate::provider::HostError>(())
        },
        async |states| {
            for state in states.values_mut() {
                state.attributes.insert(
                    "data_source_normalized".to_string(),
                    (Value::Concrete(ConcreteValue::Bool(true))).to_snapshot(),
                );
            }
            Ok::<(), crate::provider::HostError>(())
        },
    )
    .await
    .expect("overlapping ids remain isolated across transform calls");

    let Current::Present(managed) = &current_states[&id] else {
        panic!("managed fixture must remain present");
    };
    crate::assert_differ_eq!(
        managed.state().attributes.get("managed_normalized"),
        Some(&(Value::Concrete(ConcreteValue::Bool(true))).to_snapshot())
    );
    assert!(
        !managed
            .state()
            .attributes
            .contains_key("data_source_normalized")
    );
    crate::assert_differ_eq!(
        data_source_states[&id]
            .attributes
            .get("data_source_normalized"),
        Some(&(Value::Concrete(ConcreteValue::Bool(true))).to_snapshot())
    );
    assert!(
        !data_source_states[&id]
            .attributes
            .contains_key("managed_normalized")
    );
}

#[tokio::test]
async fn prior_state_transform_rebuilds_managed_current_after_provider_transform() {
    let id = ResourceId::with_identity("example.Service", "current");
    let mut current_states = crate::resource::current_map_from_states(HashMap::from([(
        id.clone(),
        existing_state(id.clone(), HashMap::new()),
    )]));
    let mut orphans = Orphans::new();
    let mut data_source_states = HashMap::new();

    transform_prior_provider_states(
        &mut current_states,
        &mut data_source_states,
        &mut orphans,
        async |states| {
            states.get_mut(&id).unwrap().attributes.insert(
                "normalized".to_string(),
                (Value::Concrete(ConcreteValue::Bool(true))).to_snapshot(),
            );
            Ok::<(), crate::provider::HostError>(())
        },
        async |states| {
            assert!(states.is_empty());
            Ok::<(), crate::provider::HostError>(())
        },
    )
    .await
    .unwrap();

    let current = current_states
        .get(&id)
        .expect("managed current must be restored after the transform");
    let state = match current {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::CreateInFlight(_pending) => panic!("test fixture cannot be in flight"),
        Current::CreateOutcomeUnknown(_unknown) => {
            panic!("test fixture cannot have an unknown create outcome")
        }
        Current::MissingIdentifier(state) => state.state(),
    };
    crate::assert_differ_eq!(
        state.attributes.get("normalized"),
        Some(&(Value::Concrete(ConcreteValue::Bool(true))).to_snapshot())
    );
}

#[tokio::test]
async fn prior_state_transform_preserves_typed_managed_identifier() {
    let id = ResourceId::with_identity("example.Service", "current");
    let state = State::existing(id.clone(), HashMap::new());
    let identifier = crate::provider::fixture_applied_identifier("typed-provider-id");
    let mut current_states = HashMap::from([(
        id.clone(),
        crate::resource::fixture_present_current(state, identifier),
    )]);
    let mut orphans = Orphans::new();
    let mut data_source_states = HashMap::new();

    transform_prior_provider_states(
        &mut current_states,
        &mut data_source_states,
        &mut orphans,
        async |states| {
            states.get_mut(&id).unwrap().attributes.insert(
                "normalized".to_string(),
                (Value::Concrete(ConcreteValue::Bool(true))).to_snapshot(),
            );
            Ok::<(), crate::provider::HostError>(())
        },
        async |states| {
            assert!(states.is_empty());
            Ok::<(), crate::provider::HostError>(())
        },
    )
    .await
    .unwrap();

    let Current::Present(present) = &current_states[&id] else {
        panic!("normalization must retain the authoritative Present classification");
    };
    assert_eq!(present.identifier().as_str(), "typed-provider-id");
    crate::assert_differ_eq!(
        present.state().attributes.get("normalized"),
        Some(&(Value::Concrete(ConcreteValue::Bool(true))).to_snapshot())
    );
}

#[test]
fn orphan_delete_keeps_persisted_explicit_dependencies_without_binding_dependencies() {
    let orphan_id = ResourceId::with_identity("example.Service", "removed-service");
    let orphan_state =
        existing_state(orphan_id.clone(), HashMap::new()).with_identifier("service-123");
    let x = ResolvedResourceId::with_provider_identity("mock", "example.Dependency", "x", None);
    let directives = PersistedDirectives::from_resolved(
        &Directives::default(),
        crate::test_support::persisted([x.clone()]).to_persisted(),
    );
    let orphans = Orphans::from(
        [Orphan::from_state(
            orphan_state,
            Some(absolute_binding("service")),
            directives,
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let plan =
        create_plan(
            &[],
            &[],
            &crate::provider::ProviderRouter::new(),
            &crate::resource::into_plan_input_current_map_from_states::<
                crate::resource::NoPlaceholder,
            >(HashMap::new(), &SchemaRegistry::new(), &[]),
            &HashMap::new(),
            &SchemaRegistry::new(),
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &orphans,
            &[],
        );

    let delete = plan
        .effects()
        .iter()
        .find(|effect| effect.resource_id() == &orphan_id)
        .expect("orphan must produce a Delete effect");
    let Effect::Delete {
        dependencies,
        explicit_dependencies,
        ..
    } = delete
    else {
        panic!("expected orphan Delete, got {delete:?}");
    };
    assert_eq!(
        &**dependencies,
        &crate::test_support::persisted([x.clone()])
    );
    assert_eq!(explicit_dependencies, &std::iter::once(x.clone()).collect(),);
}

#[test]
fn replaced_producer_delete_waits_for_consumer_that_dropped_prior_reference() {
    let producer_id = ResourceId::with_identity("example.Producer", "producer-id");
    let consumer_id = ResourceId::with_identity("example.Consumer", "consumer-id");
    let producer = Resource::new("example.Producer", "producer-id")
        .with_root_binding("producer")
        .with_attribute(
            "replace_key",
            Value::Concrete(ConcreteValue::String("new".into())),
        );
    let consumer = Resource::new("example.Consumer", "consumer-id").with_root_binding("consumer");
    let producer_state = existing_state(
        producer_id.clone(),
        HashMap::from([(
            "replace_key".to_string(),
            Value::Concrete(ConcreteValue::String("old".into())),
        )]),
    )
    .with_identifier("producer-old");
    let consumer_state = existing_state(
        consumer_id.clone(),
        HashMap::from([(
            "producer_id".to_string(),
            Value::Concrete(ConcreteValue::String("producer-old".into())),
        )]),
    )
    .with_dependency_bindings(crate::test_support::persisted([resolved_id(&producer_id)]));
    let current_states = HashMap::from([
        (producer_id.clone(), producer_state),
        (consumer_id.clone(), consumer_state),
    ]);
    let prev_explicit =
        HashMap::from([(consumer_id.clone(), explicit_top_level(&["producer_id"]))]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("example.Producer").attribute(
            PatternAttributeSchema::optional("replace_key", PatternAttributeType::string())
                .create_only()
                .build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    schemas.insert(
        "",
        (PatternResourceSchema::new("example.Consumer").attribute(
            PatternAttributeSchema::optional("producer_id", PatternAttributeType::string())
                .removable()
                .build(),
        ))
        .validate()
        .expect("consumer schema fixture must be valid"),
    );

    let plan = create_plan(
        &[producer, consumer],
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states,
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &prev_explicit,
        &Orphans::new(),
        &[],
    );

    let delete = plan
        .effects()
        .iter()
        .find(|effect| matches!(effect, Effect::Delete { id, .. } if id.as_inner() == &producer_id))
        .expect("Replacement must contain the old producer Delete");
    let Effect::Delete {
        blocked_by_updates, ..
    } = delete
    else {
        unreachable!();
    };
    assert_eq!(
        blocked_by_updates,
        &std::iter::once(resolved_id(&consumer_id)).collect()
    );
}

#[test]
fn prior_consumer_edge_is_not_added_when_desired_still_depends_on_delete_binding() {
    let dependency_id = ResourceId::with_identity("example.Dependency", "dependency-id");
    let consumer_id = ResourceId::with_identity("example.Consumer", "consumer-id");
    let consumer = Resource::new("example.Consumer", "consumer-id")
        .with_root_binding("consumer")
        .with_attribute("version", Value::Concrete(ConcreteValue::Int(2)));
    let consumer_state = existing_state(
        consumer_id.clone(),
        HashMap::from([(
            "version".to_string(),
            Value::Concrete(ConcreteValue::Int(1)),
        )]),
    )
    .with_dependency_bindings(crate::test_support::persisted([resolved_id(
        &dependency_id,
    )]));
    let dependency_state =
        existing_state(dependency_id.clone(), HashMap::new()).with_identifier("dependency-old");
    let current_states = HashMap::from([(consumer_id, consumer_state)]);
    let orphans = Orphans::from(
        [Orphan::from_state(
            dependency_state,
            Some(absolute_binding("dependency")),
            crate::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let consumer = crate::resource::ResolvedResource::from_resolved_parts(
        consumer.into_value_snapshot(),
        std::iter::once(resolved_id(&dependency_id)).collect(),
        Default::default(),
    );
    let plan_input_current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &SchemaRegistry::new(),
        &[],
    );
    let plan = super::plan::create_plan_for_test(
        &[consumer],
        &[],
        &crate::provider::ProviderRouter::new(),
        crate::differ::PlanPriorStates::new(&plan_input_current, &orphans),
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &[],
    )
    .expect("resolved inverse-edge fixture plans");

    let delete = plan
        .effects()
        .iter()
        .find(|effect| effect.resource_id() == &dependency_id)
        .expect("Orphan dependency must be deleted");
    let Effect::Delete {
        blocked_by_updates, ..
    } = delete
    else {
        panic!("Expected orphan Delete");
    };
    assert!(
        blocked_by_updates.is_empty(),
        "The inverse pass must not add an edge while the desired consumer still depends on the binding"
    );
}

#[test]
fn orphan_delete_waits_for_consumer_update_from_prior_depends_on() {
    let dependency_id = ResourceId::with_identity("example.Dependency", "dependency-id");
    let consumer_id = ResourceId::with_identity("example.Consumer", "consumer-id");
    let consumer = Resource::new("example.Consumer", "consumer-id")
        .with_root_binding("consumer")
        .with_attribute("version", Value::Concrete(ConcreteValue::Int(2)));
    let consumer_state = existing_state(
        consumer_id.clone(),
        HashMap::from([(
            "version".to_string(),
            Value::Concrete(ConcreteValue::Int(1)),
        )]),
    );
    let dependency_state =
        existing_state(dependency_id.clone(), HashMap::new()).with_identifier("dependency-old");
    let current_states = HashMap::from([(consumer_id.clone(), consumer_state)]);
    let directives_map = HashMap::from([(
        consumer_id.clone(),
        PersistedDirectives::from_resolved(
            &Directives::default(),
            crate::test_support::persisted([resolved_id(&dependency_id)]).to_persisted(),
        ),
    )]);
    let orphans = Orphans::from(
        [Orphan::from_state(
            dependency_state,
            Some(absolute_binding("dependency")),
            crate::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let plan = create_plan(
        &[consumer],
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states,
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &directives_map,
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &orphans,
        &[],
    );

    let delete = plan
        .effects()
        .iter()
        .find(|effect| effect.resource_id() == &dependency_id)
        .expect("Orphan dependency must be deleted");
    let Effect::Delete {
        blocked_by_updates, ..
    } = delete
    else {
        panic!("Expected orphan Delete");
    };
    assert_eq!(
        blocked_by_updates,
        &std::iter::once(resolved_id(&consumer_id)).collect()
    );
}

#[test]
fn explicit_top_level_removal_still_detected() {
    // Regression guard: removing the *whole* attribute (top-level key
    // gone from desired but still authored in prev_explicit) must
    // still produce an Update. This is the existing "explicit unset"
    // mechanism; the projection logic must not regress it.
    let desired = Resource::new("s3.Bucket", "test");

    let mut current_attrs = HashMap::new();
    current_attrs.insert(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "Env".to_string(),
            Value::Concrete(ConcreteValue::String("prod".into())),
        )]))),
    );
    let current = existing_state(
        ResourceId::with_identity("s3.Bucket", "test"),
        current_attrs,
    );

    let prev_explicit = explicit_top_level(&["tags"]);
    let result = diff_test(&desired, &current, None, Some(&prev_explicit), None);

    match result {
        Diff::Update {
            changed_attributes, ..
        } => {
            assert!(
                changed_attributes.contains(&"tags".to_string()),
                "Removed top-level attr must still produce Update, got: {:?}",
                changed_attributes
            );
        }
        _ => panic!("Expected Update for explicit-unset, got {:?}", result),
    }
}

#[test]
fn plan_ignores_removed_required_struct_read_back_as_empty_map() {
    let desired = Resource::new("test.Widget", "example");
    let id = desired.id.clone();
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id.clone(),
            HashMap::from([(
                "archive_policy".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            )]),
        ),
    )]);
    let prev_explicit = HashMap::from([(id.clone(), explicit_top_level(&["archive_policy"]))]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "archive_policy",
                    PatternAttributeType::struct_(
                        "ArchivePolicy",
                        vec![
                            PatternStructField::required(
                                "retention_days",
                                PatternAttributeType::int(),
                            )
                            .build(),
                        ],
                    ),
                )
                .removable()
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );

    let state = match current[&id].current() {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::MissingIdentifier(state) => state.state(),
        Current::CreateInFlight(_) | Current::CreateOutcomeUnknown(_) => {
            panic!("fixture must carry provider state")
        }
    };
    assert!(!state.attributes.contains_key("archive_policy"));

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &prev_explicit,
        &Orphans::new(),
        &[],
    );

    assert!(
        plan.effects().is_empty(),
        "an empty required-field struct from state must canonicalize to absence"
    );
}

#[test]
fn plan_drops_unwritten_empty_all_optional_struct_from_state() {
    let desired = Resource::new("test.Widget", "example");
    let id = desired.id.clone();
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id.clone(),
            HashMap::from([(
                "config".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            )]),
        ),
    )]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "config",
                    PatternAttributeType::struct_(
                        "Config",
                        vec![
                            PatternStructField::optional("label", PatternAttributeType::string())
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );

    let state = match current[&id].current() {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::MissingIdentifier(state) => state.state(),
        Current::CreateInFlight(_) | Current::CreateOutcomeUnknown(_) => {
            panic!("fixture must carry provider state")
        }
    };
    assert!(!state.attributes.contains_key("config"));

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );
    assert!(plan.effects().is_empty());
}

#[test]
fn plan_canonicalizes_empty_nested_structs_loaded_from_saved_state() {
    let settings = |include_empty_config| {
        let mut fields = IndexMap::from([(
            "enabled".to_string(),
            Value::Concrete(ConcreteValue::Bool(true)),
        )]);
        if include_empty_config {
            fields.insert(
                "config".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            );
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };
    let desired =
        Resource::new("test.Widget", "example").with_attribute("settings", settings(false));
    let id = desired.id.clone();
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "settings",
                    PatternAttributeType::struct_(
                        "Settings",
                        vec![
                            PatternStructField::optional("enabled", PatternAttributeType::bool())
                                .build(),
                            PatternStructField::optional(
                                "config",
                                PatternAttributeType::struct_(
                                    "Config",
                                    vec![
                                        PatternStructField::optional(
                                            "label",
                                            PatternAttributeType::string(),
                                        )
                                        .build(),
                                    ],
                                ),
                            )
                            .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(
            id.clone(),
            existing_state(
                id.clone(),
                HashMap::from([("settings".to_string(), settings(false))]),
            ),
        )]),
        &schemas,
        std::slice::from_ref(&desired),
    );
    let saved = crate::test_support::raw_saved_attrs(HashMap::from([(
        id,
        HashMap::from([("settings".to_string(), settings(true))]),
    )]))
    .lift(&SchemaRegistry::new());

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &saved,
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(
        plan.effects().is_empty(),
        "saved values must enter comparison in the same canonical absence form as desired and current"
    );
}

#[test]
fn plan_treats_authored_empty_all_optional_struct_and_empty_state_as_equal() {
    let empty = || Value::Concrete(ConcreteValue::Map(IndexMap::new()));
    let desired = Resource::new("test.Widget", "example").with_attribute("config", empty());
    let id = desired.id.clone();
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(id.clone(), HashMap::from([("config".to_string(), empty())])),
    )]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "config",
                    PatternAttributeType::struct_(
                        "Config",
                        vec![
                            PatternStructField::optional("label", PatternAttributeType::string())
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::from([(id, explicit_top_level(&["config"]))]),
        &Orphans::new(),
        &[],
    );

    assert!(
        plan.effects().is_empty(),
        "desired empty struct must match state canonicalized to absence"
    );
}

#[test]
fn plan_converges_after_projection_empties_authored_top_level_struct() {
    let empty = || Value::Concrete(ConcreteValue::Map(IndexMap::new()));
    let desired = Resource::new("test.Widget", "example").with_attribute("config", empty());
    let id = desired.id.clone();
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id.clone(),
            HashMap::from([(
                "config".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "label".to_string(),
                    Value::Concrete(ConcreteValue::String("server-default".into())),
                )]))),
            )]),
        ),
    )]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "config",
                    PatternAttributeType::struct_(
                        "Config",
                        vec![
                            PatternStructField::optional("label", PatternAttributeType::string())
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );
    let prev_explicit = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: HashMap::from([(
                "config".to_string(),
                ExplicitFieldsViewNode::Struct {
                    children: HashMap::new(),
                },
            )]),
        },
    };

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::from([(id, prev_explicit)]),
        &Orphans::new(),
        &[],
    );

    assert!(
        plan.effects().is_empty(),
        "a projected server default that leaves an empty struct must converge"
    );
}

#[test]
fn plan_converges_after_projection_empties_authored_nested_struct() {
    let empty = || Value::Concrete(ConcreteValue::Map(IndexMap::new()));
    let settings = |config: Value| {
        Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("x".to_string(), Value::Concrete(ConcreteValue::Int(1))),
            ("config".to_string(), config),
        ])))
    };
    let desired =
        Resource::new("test.Widget", "example").with_attribute("settings", settings(empty()));
    let id = desired.id.clone();
    let server_config = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
        "label".to_string(),
        Value::Concrete(ConcreteValue::String("server-default".into())),
    )])));
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id.clone(),
            HashMap::from([("settings".to_string(), settings(server_config))]),
        ),
    )]);
    let config_type = PatternAttributeType::struct_(
        "Config",
        vec![PatternStructField::optional("label", PatternAttributeType::string()).build()],
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "settings",
                    PatternAttributeType::struct_(
                        "Settings",
                        vec![
                            PatternStructField::optional("x", PatternAttributeType::int()).build(),
                            PatternStructField::optional("config", config_type).build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );
    let prev_explicit = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: HashMap::from([(
                "settings".to_string(),
                ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([
                        ("x".to_string(), ExplicitFieldsViewNode::Leaf),
                        (
                            "config".to_string(),
                            ExplicitFieldsViewNode::Struct {
                                children: HashMap::new(),
                            },
                        ),
                    ]),
                },
            )]),
        },
    };

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::from([(id, prev_explicit)]),
        &Orphans::new(),
        &[],
    );

    assert!(
        plan.effects().is_empty(),
        "a nested projected server default that leaves an empty struct must converge"
    );
}

#[test]
fn plan_still_removes_projected_non_empty_authored_struct() {
    let desired = Resource::new("test.Widget", "example");
    let id = desired.id.clone();
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id.clone(),
            HashMap::from([(
                "config".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "label".to_string(),
                    Value::Concrete(ConcreteValue::String("authored".into())),
                )]))),
            )]),
        ),
    )]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "config",
                    PatternAttributeType::struct_(
                        "Config",
                        vec![
                            PatternStructField::optional("label", PatternAttributeType::string())
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );
    let prev_explicit = ExplicitFieldsView {
        node: ExplicitFieldsViewNode::Struct {
            children: HashMap::from([(
                "config".to_string(),
                ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([("label".to_string(), ExplicitFieldsViewNode::Leaf)]),
                },
            )]),
        },
    };

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::from([(id, prev_explicit)]),
        &Orphans::new(),
        &[],
    );

    let [
        Effect::Update {
            changed_attributes, ..
        },
    ] = plan.effects()
    else {
        panic!("removing an authored non-empty struct must update");
    };
    assert_eq!(changed_attributes, &["config".to_string()]);
}

#[test]
fn plan_canonicalizes_nested_ignored_empty_structs_before_comparison() {
    let empty = || Value::Concrete(ConcreteValue::Map(IndexMap::new()));
    let mut desired = Resource::new("test.Widget", "example").with_attribute(
        "settings",
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "cfg".to_string(),
            empty(),
        )]))),
    );
    desired.directives.ignore_changes = vec![ignore_path(&["settings", "cfg"])];
    let id = desired.id.clone();
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id.clone(),
            HashMap::from([("settings".to_string(), empty())]),
        ),
    )]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "settings",
                    PatternAttributeType::struct_(
                        "Settings",
                        vec![
                            PatternStructField::optional(
                                "cfg",
                                PatternAttributeType::struct_(
                                    "Config",
                                    vec![
                                        PatternStructField::optional(
                                            "label",
                                            PatternAttributeType::string(),
                                        )
                                        .build(),
                                    ],
                                ),
                            )
                            .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(
        plan.effects().is_empty(),
        "comparison canonicalization must remove the nested empty struct before ignore_changes"
    );
    assert!(plan.ignored_change_summaries().is_empty());
}

#[test]
fn plan_recanonicalizes_parent_after_ignored_missing_struct_leaf() {
    let settings = |label: Option<&str>| {
        let mut fields = IndexMap::from([(
            "keep".to_string(),
            Value::Concrete(ConcreteValue::String("a".into())),
        )]);
        if let Some(label) = label {
            fields.insert(
                "cfg".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "label".to_string(),
                    Value::Concrete(ConcreteValue::String(label.into())),
                )]))),
            );
        } else {
            fields.insert(
                "cfg".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            );
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };
    let mut desired = Resource::new("test.Widget", "example")
        .with_attribute("settings", settings(Some("configured")));
    desired.directives.ignore_changes = vec![ignore_path(&["settings", "cfg", "label"])];
    let id = desired.id.clone();
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id,
            HashMap::from([("settings".to_string(), settings(None))]),
        ),
    )]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "settings",
                    PatternAttributeType::struct_(
                        "Settings",
                        vec![
                            PatternStructField::optional("keep", PatternAttributeType::string())
                                .build(),
                            PatternStructField::optional(
                                "cfg",
                                PatternAttributeType::struct_(
                                    "Config",
                                    vec![
                                        PatternStructField::optional(
                                            "label",
                                            PatternAttributeType::string(),
                                        )
                                        .build(),
                                    ],
                                ),
                            )
                            .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(
        plan.effects().is_empty(),
        "removing an ignored missing leaf must not recreate a noncanonical empty struct"
    );
}

#[test]
fn plan_update_keeps_authored_empty_struct_in_provider_payload() {
    let empty = || Value::Concrete(ConcreteValue::Map(IndexMap::new()));
    let desired = Resource::new("test.Widget", "example").with_attribute("config", empty());
    let id = desired.id.clone();
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id.clone(),
            HashMap::from([(
                "config".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "label".to_string(),
                    Value::Concrete(ConcreteValue::String("configured".into())),
                )]))),
            )]),
        ),
    )]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "config",
                    PatternAttributeType::struct_(
                        "Config",
                        vec![
                            PatternStructField::optional("label", PatternAttributeType::string())
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::from([(id, explicit_top_level(&["config"]))]),
        &Orphans::new(),
        &[],
    );

    let [Effect::Update { to, .. }] = plan.effects() else {
        panic!("changing a non-empty struct to an authored empty struct must update");
    };
    crate::assert_differ_eq!(to.get_attr("config"), Some(&empty()));
}

#[test]
fn plan_updates_when_top_level_and_nested_zero_field_markers_disappear() {
    let empty = || Value::Concrete(ConcreteValue::Map(IndexMap::new()));
    let settings = |include_marker| {
        let mut fields = IndexMap::from([(
            "label".to_string(),
            Value::Concrete(ConcreteValue::String("configured".into())),
        )]);
        if include_marker {
            fields.insert("count".to_string(), empty());
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };
    let desired = Resource::new("test.Widget", "example")
        .with_attribute("count", empty())
        .with_attribute("settings", settings(true));
    let id = desired.id.clone();
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id.clone(),
            HashMap::from([("settings".to_string(), settings(false))]),
        ),
    )]);
    let marker = PatternAttributeType::struct_("Count", Vec::new());
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test.Widget")
            .attribute(PatternAttributeSchema::optional("count", marker.clone()).build())
            .attribute(
                PatternAttributeSchema::optional(
                    "settings",
                    PatternAttributeType::struct_(
                        "Settings",
                        vec![
                            PatternStructField::optional("label", PatternAttributeType::string())
                                .build(),
                            PatternStructField::optional("count", marker).build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );

    let plan = create_plan(
        &[desired],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    let [
        Effect::Update {
            changed_attributes, ..
        },
    ] = plan.effects()
    else {
        panic!(
            "missing markers must produce one Update, got {:#?}",
            plan.effects()
        );
    };
    assert!(changed_attributes.contains(&"count".to_string()));
    assert!(changed_attributes.contains(&"settings".to_string()));
}

#[test]
fn diff_no_change_without_prev_desired_keys() {
    // Without prev_desired_keys, removed attributes should NOT be detected
    let desired = Resource::new("s3.Bucket", "test").with_attribute(
        "region",
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );

    let mut current_attrs = HashMap::new();
    current_attrs.insert(
        "region".to_string(),
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );
    current_attrs.insert(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "Name".to_string(),
            Value::Concrete(ConcreteValue::String("test".into())),
        )]))),
    );
    let current = existing_state(
        ResourceId::with_identity("s3.Bucket", "test"),
        current_attrs,
    );

    let result = diff_test(&desired, &current, None, None, None);
    assert!(
        matches!(result, Diff::NoChange(_)),
        "Without prev_desired_keys, extra attributes in current should not trigger Update, got {:?}",
        result
    );
}

#[test]
fn create_plan_detects_attribute_removal() {
    // Resource in .crn has no "tags", but current state (from AWS) has tags.
    // prev_desired_keys indicates user previously had "region" and "tags".
    let resources = vec![Resource::new("s3.Bucket", "test").with_attribute(
        "region",
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    )];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "region".to_string(),
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );
    attrs.insert(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "Name".to_string(),
            Value::Concrete(ConcreteValue::String("test".into())),
        )]))),
    );
    current_states.insert(
        ResourceId::with_identity("s3.Bucket", "test"),
        existing_state(ResourceId::with_identity("s3.Bucket", "test"), attrs),
    );

    let mut prev_explicit = HashMap::new();
    prev_explicit.insert(
        ResourceId::with_identity("s3.Bucket", "test"),
        explicit_top_level(&["region", "tags"]),
    );

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("s3.Bucket")
            .attribute(
                PatternAttributeSchema::optional("region", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "tags",
                    PatternAttributeType::map(PatternAttributeType::string()),
                )
                .removable()
                .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &schemas,
            &resources,
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &prev_explicit,
        &Orphans::new(),
        &[],
    );

    assert_eq!(plan.effects().len(), 1);
    assert!(
        matches!(&plan.effects()[0], Effect::Update { .. }),
        "Expected Update effect for attribute removal, got {:?}",
        plan.effects()[0]
    );
}

#[test]
fn create_plan_filters_non_removable_attribute_removal() {
    // Removing a non-removable attribute rejects the update, even when a
    // removable attribute is removed in the same edit.
    let resources = vec![Resource::new("s3.Bucket", "test")];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "region".to_string(),
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );
    attrs.insert(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "Name".to_string(),
            Value::Concrete(ConcreteValue::String("test".into())),
        )]))),
    );
    current_states.insert(
        ResourceId::with_identity("s3.Bucket", "test"),
        existing_state(ResourceId::with_identity("s3.Bucket", "test"), attrs),
    );

    let mut prev_explicit = HashMap::new();
    prev_explicit.insert(
        ResourceId::with_identity("s3.Bucket", "test"),
        explicit_top_level(&["region", "tags"]),
    );

    // Schema: tags is auto-removable (optional, not create-only),
    // region is explicitly non-removable
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("s3.Bucket")
            .attribute(
                PatternAttributeSchema::optional("region", PatternAttributeType::string())
                    .non_removable()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "tags",
                    PatternAttributeType::map(PatternAttributeType::string()),
                )
                .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &prev_explicit,
        &Orphans::new(),
        &[],
    );

    assert_rejected_attribute_removal(&plan, "region", false);
}

#[test]
fn create_plan_skips_update_when_only_non_removable_removal() {
    // A removal on its own must be an error, not a successful empty plan.
    let resources = vec![Resource::new("s3.Bucket", "test").with_attribute(
        "bucket",
        Value::Concrete(ConcreteValue::String("my-bucket".into())),
    )];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "bucket".to_string(),
        Value::Concrete(ConcreteValue::String("my-bucket".into())),
    );
    attrs.insert(
        "region".to_string(),
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );
    current_states.insert(
        ResourceId::with_identity("s3.Bucket", "test"),
        existing_state(ResourceId::with_identity("s3.Bucket", "test"), attrs),
    );

    let mut prev_explicit = HashMap::new();
    prev_explicit.insert(
        ResourceId::with_identity("s3.Bucket", "test"),
        explicit_top_level(&["bucket", "region"]),
    );

    // Schema: region is explicitly non-removable, bucket is required
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("s3.Bucket")
            .attribute(
                PatternAttributeSchema::required("bucket", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional("region", PatternAttributeType::string())
                    .non_removable()
                    .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &prev_explicit,
        &Orphans::new(),
        &[],
    );

    assert_rejected_attribute_removal(&plan, "region", false);
}

fn assert_rejected_attribute_removal(plan: &crate::plan::Plan, attribute: &str, create_only: bool) {
    assert_eq!(plan.errors().len(), 1, "expected removal error: {plan:?}");
    assert!(
        plan.effects().is_empty(),
        "rejected update must not execute"
    );
    let PlanErrorKind::AttributeRemoval(error) = &plan.errors()[0].kind else {
        panic!(
            "expected typed attribute removal error: {:?}",
            plan.errors()
        );
    };
    let [removal] = error.removals() else {
        panic!("expected one rejected attribute: {error:?}");
    };
    assert_eq!(removal.attribute(), attribute);
    assert_eq!(
        removal.restriction(),
        if create_only {
            crate::plan::AttributeRemovalRestriction::CreateOnly
        } else {
            crate::plan::AttributeRemovalRestriction::NonRemovable
        },
    );
    let message = plan.errors()[0]
        .display_with_project_dir(std::path::Path::new("."))
        .to_string();
    assert!(message.contains(attribute), "{message}");
    assert!(message.contains("put the line back"), "{message}");
    assert_eq!(
        message.contains("must be replaced"),
        create_only,
        "{message}"
    );
}

struct AttributeRemovalFixture {
    desired: Resource,
    current: HashMap<ResourceId, PlanInputCurrent>,
    schemas: SchemaRegistry,
    previous: HashMap<ResourceId, ExplicitFieldsView>,
}

impl AttributeRemovalFixture {
    fn new(attribute: &str, authored: bool, replace: bool, update_comment: bool) -> Self {
        let string = |value: &str| Value::Concrete(ConcreteValue::String(value.into()));
        let mut desired = Resource::with_provider("mock", "test.resource", "r", None)
            .with_attribute("name", string(if replace { "r2" } else { "r" }));
        if update_comment {
            desired = desired.with_attribute("comment", string("new"));
        }
        let id = desired.id.clone();
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            PatternResourceSchema::new("test.resource")
                .attribute(
                    PatternAttributeSchema::required("name", PatternAttributeType::string())
                        .create_only()
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "replacement_key",
                        PatternAttributeType::string(),
                    )
                    .create_only()
                    .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "non_removable_value",
                        PatternAttributeType::string(),
                    )
                    .non_removable()
                    .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("comment", PatternAttributeType::string())
                        .build(),
                )
                .validate()
                .unwrap(),
        );
        let current = crate::resource::into_plan_input_current_map_from_states(
            HashMap::from([(
                id.clone(),
                existing_state(
                    id.clone(),
                    HashMap::from([
                        ("name".into(), string("r")),
                        (attribute.into(), string("a")),
                    ]),
                ),
            )]),
            &schemas,
            std::slice::from_ref(&desired),
        );
        let keys = if authored {
            vec!["name", attribute]
        } else {
            vec!["name"]
        };
        Self {
            desired,
            current,
            schemas,
            previous: HashMap::from([(id, explicit_top_level(&keys))]),
        }
    }

    fn plan(&self) -> crate::plan::Plan {
        create_plan(
            std::slice::from_ref(&self.desired),
            &[],
            &crate::provider::ProviderRouter::new(),
            &self.current,
            &HashMap::new(),
            &self.schemas,
            &empty_lifted_saved_attrs(),
            &self.previous,
            &Orphans::new(),
            &[],
        )
    }

    fn stability(&self) -> PlanComparisonResult<HashMap<ResourceId, ManagedBindingStability>> {
        let (schemas, provider) = crate::provider::comparison_fixture_for_test(
            &self.schemas,
            std::iter::once(&self.desired.id),
        );
        pre_graph_managed_binding_stability(
            std::slice::from_ref(&self.desired),
            &self.current,
            &schemas,
            &empty_lifted_saved_attrs(),
            &self.previous,
            &provider,
            &crate::references::prepare_empty_for_tests(),
        )
        .expect("fixture lifecycle must resolve")
    }
}

#[test]
fn create_plan_rejects_authored_create_only_removal() {
    for update_comment in [false, true] {
        let fixture = AttributeRemovalFixture::new("replacement_key", true, false, update_comment);
        let plan = fixture.plan();
        assert_rejected_attribute_removal(&plan, "replacement_key", true);
        assert_eq!(plan.errors()[0].resource_id, fixture.desired.id);
    }
}

#[test]
fn create_plan_reports_all_rejected_attribute_removals_for_one_resource() {
    for keys in [
        ["name", "replacement_key", "non_removable_value"],
        ["non_removable_value", "replacement_key", "name"],
    ] {
        let mut fixture = AttributeRemovalFixture::new("replacement_key", true, false, true);
        let string = |value: &str| Value::Concrete(ConcreteValue::String(value.into()));
        fixture.current = crate::resource::into_plan_input_current_map_from_states(
            HashMap::from([(
                fixture.desired.id.clone(),
                existing_state(
                    fixture.desired.id.clone(),
                    HashMap::from([
                        ("name".into(), string("r")),
                        ("replacement_key".into(), string("a")),
                        ("non_removable_value".into(), string("b")),
                    ]),
                ),
            )]),
            &fixture.schemas,
            std::slice::from_ref(&fixture.desired),
        );
        fixture
            .previous
            .insert(fixture.desired.id.clone(), explicit_top_level(&keys));
        let plan = fixture.plan();
        assert_eq!(plan.errors().len(), 1, "{plan:?}");
        assert!(plan.effects().is_empty(), "{plan:?}");
        let PlanErrorKind::AttributeRemoval(error) = &plan.errors()[0].kind else {
            panic!("expected one typed removal error: {plan:?}");
        };
        let removals: Vec<_> = error
            .removals()
            .iter()
            .map(|removal| (removal.attribute(), removal.restriction()))
            .collect();
        assert_eq!(
            removals,
            vec![
                (
                    "non_removable_value",
                    crate::plan::AttributeRemovalRestriction::NonRemovable,
                ),
                (
                    "replacement_key",
                    crate::plan::AttributeRemovalRestriction::CreateOnly,
                ),
            ],
        );
        let message = plan.errors()[0]
            .display_with_project_dir(std::path::Path::new("."))
            .to_string();
        assert_eq!(
            message,
            concat!(
                "mock.test.resource.r: cannot remove attributes: ",
                "'non_removable_value': it is non-removable; put the line back; ",
                "'replacement_key': it is create-only; put the line back, or the resource must be replaced",
            ),
        );
        assert_eq!(
            fixture.stability().unwrap().get(&fixture.desired.id),
            Some(&ManagedBindingStability::Unavailable),
        );
    }
}

#[test]
fn attribute_removal_error_json_requires_non_empty_sorted_rejections() {
    let fixture = AttributeRemovalFixture::new("replacement_key", true, false, false);
    assert!(crate::plan::AttributeRemovalError::new(&fixture.desired.id, Vec::new()).is_none());
    let mut encoded = serde_json::json!({
        "resource_id": fixture.desired.id,
        "removals": [
            { "attribute": "replacement_key", "restriction": "CreateOnly" },
            { "attribute": "non_removable_value", "restriction": "NonRemovable" },
        ],
    });
    let error: crate::plan::AttributeRemovalError =
        serde_json::from_value(encoded.clone()).unwrap();
    let canonical = serde_json::to_value(&error).unwrap();
    assert_eq!(
        canonical["removals"],
        serde_json::json!([
            { "attribute": "non_removable_value", "restriction": "NonRemovable" },
            { "attribute": "replacement_key", "restriction": "CreateOnly" },
        ]),
    );
    assert_eq!(
        serde_json::from_value::<crate::plan::AttributeRemovalError>(canonical).unwrap(),
        error,
    );

    encoded["removals"] = serde_json::json!([]);
    let error = serde_json::from_value::<crate::plan::AttributeRemovalError>(encoded).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("at least one rejected attribute"),
        "{error}",
    );
}

#[test]
fn create_plan_replaces_create_only_removal_declared_removable() {
    for replace in [false, true] {
        let mut fixture = AttributeRemovalFixture::new("replacement_key", true, replace, false);
        fixture.schemas.insert(
            "mock",
            PatternResourceSchema::new("test.resource")
                .attribute(
                    PatternAttributeSchema::required("name", PatternAttributeType::string())
                        .create_only()
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "replacement_key",
                        PatternAttributeType::string(),
                    )
                    .create_only()
                    .removable()
                    .build(),
                )
                .validate()
                .unwrap(),
        );
        let plan = fixture.plan();
        assert!(!plan.has_errors(), "expected a replacement, got {plan:?}");
        assert_eq!(plan.replace_display.len(), 1, "{plan:?}");
        assert_eq!(plan.effects().len(), 2, "{plan:?}");
        let forcing = &plan.replace_display[0].changed_create_only;
        assert!(forcing.contains("replacement_key"), "{forcing:?}");
        assert_eq!(forcing.contains("name"), replace, "{forcing:?}");
        assert_eq!(forcing.len(), if replace { 2 } else { 1 }, "{forcing:?}");
        assert_eq!(
            fixture
                .stability()
                .expect("removable omission must plan")
                .get(&fixture.desired.id),
            Some(&ManagedBindingStability::Unavailable),
        );
    }
}

#[test]
fn create_plan_keeps_provider_filled_unwritten_create_only_value() {
    let fixture = AttributeRemovalFixture::new("replacement_key", false, false, false);
    let plan = fixture.plan();
    assert!(!plan.has_errors(), "{plan:?}");
    assert!(plan.effects().is_empty(), "{plan:?}");
    assert_eq!(
        fixture.stability().unwrap().get(&fixture.desired.id),
        Some(&ManagedBindingStability::NoPlannedEffect),
    );
}

#[test]
fn create_plan_allows_create_only_removal_during_replacement() {
    let fixture = AttributeRemovalFixture::new("replacement_key", true, true, false);
    let plan = fixture.plan();
    assert!(!plan.has_errors(), "{plan:?}");
    assert_eq!(plan.replace_display.len(), 1, "{plan:?}");
    assert_eq!(plan.effects().len(), 2, "{plan:?}");
    assert_eq!(
        &*plan.replace_display[0].changed_create_only,
        &["name".to_string()]
    );
    assert!(
        plan.replace_display[0]
            .previous_attributes
            .contains_key("replacement_key")
    );
    assert_eq!(
        fixture.stability().unwrap().get(&fixture.desired.id),
        Some(&ManagedBindingStability::Unavailable),
    );
}

#[test]
fn create_plan_rejects_mutable_non_removable_removal() {
    let fixture = AttributeRemovalFixture::new("non_removable_value", true, false, true);
    assert_rejected_attribute_removal(&fixture.plan(), "non_removable_value", false);
}

#[test]
fn create_plan_updates_mutable_non_removable_value() {
    let mut fixture = AttributeRemovalFixture::new("non_removable_value", true, false, false);
    fixture.desired = fixture.desired.with_attribute(
        "non_removable_value",
        Value::Concrete(ConcreteValue::String("b".into())),
    );
    let plan = fixture.plan();
    assert!(!plan.has_errors(), "{plan:?}");
    assert!(
        matches!(plan.effects(), [Effect::Update { changed_attributes, .. }]
        if changed_attributes == &["non_removable_value".to_string()])
    );
}

#[test]
fn create_plan_applies_removable_attribute_removal() {
    let fixture = AttributeRemovalFixture::new("comment", true, false, false);
    let plan = fixture.plan();
    assert!(!plan.has_errors(), "{plan:?}");
    assert!(
        matches!(plan.effects(), [Effect::Update { changed_attributes, .. }]
        if changed_attributes == &["comment".to_string()])
    );
    assert!(
        matches!(fixture.stability().unwrap().get(&fixture.desired.id),
        Some(ManagedBindingStability::Updating { changed_attributes, .. })
        if changed_attributes == &HashSet::from(["comment".to_string()]))
    );
}

#[test]
fn diff_carries_rejected_authored_non_removable_removal() {
    for attribute in ["replacement_key", "non_removable_value"] {
        let fixture = AttributeRemovalFixture::new(attribute, true, false, true);
        let Current::Present(current) = fixture.current[&fixture.desired.id].current() else {
            panic!("fixture must have an applied resource");
        };
        let schema = fixture
            .schemas
            .get("mock", "test.resource", crate::schema::SchemaKind::Resource)
            .expect("fixture schema");
        let diff = diff_test(
            &fixture.desired,
            current.state(),
            None,
            fixture.previous.get(&fixture.desired.id),
            Some(schema.schema().as_schema()),
        );
        let Diff::RejectedAttributeRemoval(error) = diff else {
            panic!("low-level diff must retain the removal rejection: {diff:?}");
        };
        assert_eq!(error.resource_id(), &fixture.desired.id);
        let [removal] = error.removals() else {
            panic!("expected one rejected attribute: {error:?}");
        };
        assert_eq!(removal.attribute(), attribute);
        assert_eq!(
            removal.restriction(),
            if attribute == "replacement_key" {
                crate::plan::AttributeRemovalRestriction::CreateOnly
            } else {
                crate::plan::AttributeRemovalRestriction::NonRemovable
            },
        );
    }
}

#[test]
fn managed_binding_stability_defers_authored_non_removable_removal_to_plan() {
    for attribute in ["replacement_key", "non_removable_value"] {
        let fixture = AttributeRemovalFixture::new(attribute, true, false, true);
        assert_eq!(
            fixture
                .stability()
                .expect("plan generation must collect removal errors")
                .get(&fixture.desired.id),
            Some(&ManagedBindingStability::Unavailable),
        );
        let plan = fixture.plan();
        assert_rejected_attribute_removal(&plan, attribute, attribute == "replacement_key");
        let PlanErrorKind::AttributeRemoval(removal) = &plan.errors()[0].kind else {
            panic!("plan must retain the removal error type");
        };
        assert_eq!(removal.resource_id(), &fixture.desired.id);
        assert_eq!(removal.removals().len(), 1);
        assert_eq!(removal.removals()[0].attribute(), attribute);
        let message = removal.to_string();
        assert!(message.contains("r"), "{message}");
        assert!(message.contains(attribute), "{message}");
    }
}

#[test]
fn diff_includes_underscore_prefixed_attributes_in_removal_detection() {
    let desired = Resource::new("s3.Bucket", "test").with_attribute(
        "region",
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );

    let mut current_attrs = HashMap::new();
    current_attrs.insert(
        "region".to_string(),
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );
    current_attrs.insert(
        "_internal".to_string(),
        Value::Concrete(ConcreteValue::String("something".into())),
    );
    let current = existing_state(
        ResourceId::with_identity("s3.Bucket", "test"),
        current_attrs,
    );

    let prev_explicit = explicit_top_level(&["region", "_internal"]);

    let result = diff_test(&desired, &current, None, Some(&prev_explicit), None);
    let Diff::Update {
        changed_attributes, ..
    } = result
    else {
        panic!("underscore-prefixed provider attribute removal must produce Update");
    };
    assert_eq!(changed_attributes, vec!["_internal".to_string()]);
}

#[test]
fn prevent_destroy_blocks_delete_for_orphaned_resource() {
    // Orphaned resource (in state but removed from .crn) with prevent_destroy
    // should produce a PlanError instead of a Delete effect.

    let orphan_id = ResourceId::with_identity("ec2.Vpc", "my-vpc");
    let mut attrs = HashMap::new();
    attrs.insert(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );
    let orphans = Orphans::from(
        [Orphan::from_state(
            existing_state(orphan_id.clone(), attrs),
            None,
            crate::resource::PersistedDirectives::default().with_prevent_destroy(true),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let plan =
        create_plan(
            &[],
            &[],
            &crate::provider::ProviderRouter::new(),
            &crate::resource::into_plan_input_current_map_from_states::<
                crate::resource::NoPlaceholder,
            >(HashMap::new(), &crate::schema::SchemaRegistry::new(), &[]),
            &HashMap::new(),
            &SchemaRegistry::new(),
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &orphans,
            &[],
        );

    // Should have NO delete effects
    assert!(
        plan.effects().is_empty(),
        "Should not generate Delete effect for prevent_destroy resource, got {:?}",
        plan.effects()
    );

    // Should have an error
    assert!(plan.has_errors(), "Should have prevent_destroy error");
    assert_eq!(plan.errors().len(), 1);
    assert_eq!(
        &plan.errors()[0].kind,
        &PlanErrorKind::PreventDestroy {
            action: PreventDestroyAction::DeleteRemovedFromConfiguration,
            source: PreventDestroySource::ExplicitDirective,
        }
    );
    assert_eq!(
        plan.errors()[0].resource_id,
        ResourceId::with_identity("ec2.Vpc", "my-vpc")
    );
}

#[test]
fn schema_default_prevent_destroy_blocks_orphan_delete_when_schema_is_available() {
    let orphan_id = ResourceId::with_identity("ec2.Vpc", "my-vpc");
    let orphans = Orphans::from(
        [Orphan::from_state(
            existing_state(orphan_id.clone(), HashMap::new()),
            None,
            PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("ec2.Vpc")
            .default_prevent_destroy()
            .validate()
            .expect("schema fixture must validate"),
    );

    let plan =
        create_plan(
            &[],
            &[],
            &crate::provider::ProviderRouter::new(),
            &crate::resource::into_plan_input_current_map_from_states::<
                crate::resource::NoPlaceholder,
            >(HashMap::new(), &crate::schema::SchemaRegistry::new(), &[]),
            &HashMap::new(),
            &schemas,
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &orphans,
            &[],
        );

    assert!(plan.effects().is_empty());
    assert_eq!(
        plan.errors()[0].kind,
        PlanErrorKind::PreventDestroy {
            action: PreventDestroyAction::DeleteRemovedFromConfiguration,
            source: PreventDestroySource::SchemaDefault,
        }
    );
}

#[test]
fn unspecified_orphan_without_a_registered_schema_keeps_existing_delete_behavior() {
    let orphan_id = ResourceId::with_identity("retired.Type", "orphan");
    let orphans = Orphans::from(
        [Orphan::from_state(
            existing_state(orphan_id, HashMap::new()),
            None,
            PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let plan =
        create_plan(
            &[],
            &[],
            &crate::provider::ProviderRouter::new(),
            &crate::resource::into_plan_input_current_map_from_states::<
                crate::resource::NoPlaceholder,
            >(HashMap::new(), &crate::schema::SchemaRegistry::new(), &[]),
            &HashMap::new(),
            &SchemaRegistry::new(),
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &orphans,
            &[],
        );

    assert!(!plan.has_errors());
    assert!(matches!(plan.effects(), [Effect::Delete { .. }]));
}

#[test]
fn prevent_destroy_blocks_replace() {
    // Resource with prevent_destroy that has a create-only attribute change
    // (which would normally trigger a Replace)
    let mut resource = Resource::new("ec2.Vpc", "my-vpc").with_attribute(
        "cidr_block",
        Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
    );
    resource.directives.set_prevent_destroy(true);

    let resources = vec![resource];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );
    current_states.insert(
        ResourceId::with_identity("ec2.Vpc", "my-vpc"),
        existing_state(ResourceId::with_identity("ec2.Vpc", "my-vpc"), attrs),
    );

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("ec2.Vpc").attribute(
            PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                .create_only()
                .build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states,
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    // Should have NO replace effects
    assert!(
        plan.effects().is_empty(),
        "Should not generate Replace effect for prevent_destroy resource, got {:?}",
        plan.effects()
    );

    // Should have an error
    assert!(
        plan.has_errors(),
        "Should have prevent_destroy error for replace"
    );
    assert_eq!(plan.errors().len(), 1);
    assert_eq!(
        &plan.errors()[0].kind,
        &PlanErrorKind::PreventDestroy {
            action: PreventDestroyAction::Replace,
            source: PreventDestroySource::ExplicitDirective,
        }
    );
}

#[test]
fn schema_default_prevent_destroy_blocks_replace_and_explicit_false_allows_it() {
    let desired = Resource::new("ec2.Vpc", "my-vpc").with_attribute(
        "cidr_block",
        Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
    );
    let id = desired.id.clone();
    let current_states = HashMap::from([(
        id.clone(),
        existing_state(
            id,
            HashMap::from([(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            )]),
        ),
    )]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .default_prevent_destroy()
            .validate()
            .expect("schema fixture must validate"),
    );
    let current = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &crate::schema::SchemaRegistry::new(),
        &[],
    );

    let blocked = create_plan(
        std::slice::from_ref(&desired),
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );
    assert_eq!(
        blocked.errors()[0].kind,
        PlanErrorKind::PreventDestroy {
            action: PreventDestroyAction::Replace,
            source: PreventDestroySource::SchemaDefault,
        }
    );

    let mut opted_out = desired;
    opted_out.directives = Directives::default().with_prevent_destroy(false);
    let allowed = create_plan(
        &[opted_out],
        &[],
        &crate::provider::ProviderRouter::new(),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(!allowed.has_errors(), "{:?}", allowed.errors());
    assert!(
        allowed
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Delete { .. })),
        "explicit false must allow the replacement delete: {:?}",
        allowed.effects()
    );
}

#[test]
fn prevent_destroy_does_not_block_update() {
    // Resource with prevent_destroy that has a normal (non-create-only) attribute change
    // Updates don't destroy the resource, so they should be allowed
    let mut resource = Resource::new("s3.Bucket", "my-bucket").with_attribute(
        "versioning",
        Value::Concrete(ConcreteValue::String("Enabled".into())),
    );
    resource.directives.set_prevent_destroy(true);

    let resources = vec![resource];

    let mut current_states = HashMap::new();
    let mut attrs = HashMap::new();
    attrs.insert(
        "versioning".to_string(),
        Value::Concrete(ConcreteValue::String("Disabled".into())),
    );
    current_states.insert(
        ResourceId::with_identity("s3.Bucket", "my-bucket"),
        existing_state(ResourceId::with_identity("s3.Bucket", "my-bucket"), attrs),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    // Should generate an Update effect (not blocked)
    assert_eq!(plan.effects().len(), 1);
    assert!(
        matches!(&plan.effects()[0], Effect::Update { .. }),
        "Expected Update effect, got {:?}",
        plan.effects()[0]
    );

    // Should have NO errors
    assert!(
        !plan.has_errors(),
        "Should not have errors for Update with prevent_destroy"
    );
}

#[test]
fn prevent_destroy_does_not_block_create() {
    // Resource with prevent_destroy that doesn't exist yet
    // Creates don't destroy anything, so they should be allowed
    let mut resource = Resource::new("s3.Bucket", "my-bucket").with_attribute(
        "bucket",
        Value::Concrete(ConcreteValue::String("my-bucket".into())),
    );
    resource.directives.set_prevent_destroy(true);

    let resources = vec![resource];

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &HashMap::new(), // no current states (resource doesn't exist)
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    // Should generate a Create effect (not blocked)
    assert_eq!(plan.effects().len(), 1);
    assert!(
        matches!(&plan.effects()[0], Effect::Create(_)),
        "Expected Create effect, got {:?}",
        plan.effects()[0]
    );

    // Should have NO errors
    assert!(
        !plan.has_errors(),
        "Should not have errors for Create with prevent_destroy"
    );
}

#[test]
fn route53_union_non_enum_literal_reaches_plan_as_string() {
    use crate::schema::TypeIdentity;

    let hosted_zone = PatternAttributeType::enum_(
        TypeIdentity::new(
            Some("aws"),
            ["route53", "RecordSet", "AliasTarget"],
            "HostedZoneId",
        ),
        Some(vec!["Z2FDTNDATAQYW2".to_string()]),
        Vec::new(),
        None,
        None,
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "aws",
        (PatternResourceSchema::new("route53.RecordSet").attribute(
            PatternAttributeSchema::optional(
                "alias_target",
                PatternAttributeType::struct_(
                    "AliasTarget",
                    vec![
                        PatternStructField::optional(
                            "hosted_zone_id",
                            PatternAttributeType::union(vec![
                                hosted_zone,
                                PatternAttributeType::string(),
                            ]),
                        )
                        .build(),
                    ],
                ),
            )
            .build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    let literal = Value::Concrete(ConcreteValue::String("Z05136711ZXUHBDOA8D5O".into()));
    let mut resources = vec![
        Resource::with_provider("aws", "route53.RecordSet", "record", None).with_attribute(
            "alias_target",
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "hosted_zone_id".to_string(),
                literal.clone(),
            )]))),
        ),
    ];

    crate::value::canonicalize_resources_with_schemas(&mut resources, &schemas)
        .expect("the literal String arm must be selected before planning");
    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderRouter::new(),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[],
    );

    assert!(
        !plan.has_errors(),
        "unexpected plan errors: {:?}",
        plan.errors()
    );
    let Effect::Create(resource) = &plan.effects()[0] else {
        panic!("expected a Create effect, got {:?}", plan.effects()[0]);
    };
    let Some(Value::Concrete(ConcreteValue::Map(alias_target))) = resource.get_attr("alias_target")
    else {
        panic!("expected alias_target map in planned resource");
    };
    crate::assert_differ_eq!(alias_target.get("hosted_zone_id"), Some(&literal));
}

#[test]
fn without_prevent_destroy_delete_works_normally() {
    // Orphaned resource without prevent_destroy should still be deleted normally
    let orphan_id = ResourceId::with_identity("ec2.Vpc", "my-vpc");
    let mut attrs = HashMap::new();
    attrs.insert(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );
    let orphans = Orphans::from(
        [Orphan::from_state(
            existing_state(orphan_id, attrs),
            None,
            crate::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let plan =
        create_plan(
            &[],
            &[],
            &crate::provider::ProviderRouter::new(),
            &crate::resource::into_plan_input_current_map_from_states::<
                crate::resource::NoPlaceholder,
            >(HashMap::new(), &crate::schema::SchemaRegistry::new(), &[]),
            &HashMap::new(), // no directives (prevent_destroy is unspecified)
            &SchemaRegistry::new(),
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &orphans,
            &[],
        );

    // Should generate a Delete effect
    assert_eq!(plan.effects().len(), 1);
    assert!(
        matches!(&plan.effects()[0], Effect::Delete { .. }),
        "Expected Delete effect, got {:?}",
        plan.effects()[0]
    );

    // Should have NO errors
    assert!(!plan.has_errors());
}

#[test]
fn prevent_destroy_collects_multiple_errors() {
    // Two orphaned resources with prevent_destroy - both should generate errors
    let first_id = ResourceId::with_identity("ec2.Vpc", "vpc-1");
    let second_id = ResourceId::with_identity("ec2.Vpc", "vpc-2");
    let mut attrs1 = HashMap::new();
    attrs1.insert(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );
    let mut attrs2 = HashMap::new();
    attrs2.insert(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
    );
    let prevent_destroy =
        crate::resource::PersistedDirectives::default().with_prevent_destroy(true);
    let orphans = Orphans::from(
        [
            Orphan::from_state(
                existing_state(first_id, attrs1),
                None,
                prevent_destroy.clone(),
            ),
            Orphan::from_state(existing_state(second_id, attrs2), None, prevent_destroy),
        ]
        .map(|orphan| {
            (
                crate::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );

    let plan =
        create_plan(
            &[],
            &[],
            &crate::provider::ProviderRouter::new(),
            &crate::resource::into_plan_input_current_map_from_states::<
                crate::resource::NoPlaceholder,
            >(HashMap::new(), &crate::schema::SchemaRegistry::new(), &[]),
            &HashMap::new(),
            &SchemaRegistry::new(),
            &empty_lifted_saved_attrs(),
            &HashMap::new(),
            &orphans,
            &[],
        );

    assert!(plan.effects().is_empty());
    assert_eq!(
        plan.errors().len(),
        2,
        "Should collect errors for both resources"
    );
}

// carina#3181: the former `virtual_resources_are_skipped_in_plan` test
// is obsolete — `create_plan` now takes a `&[Resource]` /
// `&[DataSource]` pair, so a `LiveComposition` cannot be passed into the
// plan input at all. The "compositions produce no effect" invariant is now
// enforced by the type system rather than a runtime skip.

#[test]
fn wait_binding_lowers_to_wait_effect() {
    use crate::effect::Effect;
    use crate::parser::{UntilPredicateAst, WaitBinding};
    use crate::wait::predicate::{AttrPath, WaitPredicate};

    let cert = Resource::new("acm.Certificate", "cert").with_root_binding("cert");
    // A downstream consumer that references the wait binding and is
    // itself a pending change (Create) — carina#3101: the wait is
    // emitted only when it gates a real downstream change.
    let mut consumer = Resource::new("cloudfront.Distribution", "dist").with_root_binding("dist");
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("cert_issued"));
    let resources = vec![cert, consumer];

    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("cert"),
        until_raw: "cert.status == 'ready'".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["status".to_string()],
            rhs: serde_json::from_value(serde_json::json!({"String": "'ready'"})).unwrap(),
        },
        timeout_secs: Some(75 * 60),
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("acm.Certificate").attribute(
            PatternAttributeSchema::optional("status", PatternAttributeType::string()).build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    let wait_effect = plan
        .effects()
        .iter()
        .find(|e| e.is_wait())
        .expect("expected Wait effect");
    let Effect::Wait {
        id,
        target_id,
        until,
        until_surface,
        timeout,
        ..
    } = wait_effect
    else {
        unreachable!();
    };
    assert_eq!(id.identity_str(), "cert_issued");
    assert_eq!(target_id.id().identity_str(), "cert");
    assert_eq!(target_id.id().resource_type(), "acm.Certificate");
    assert_eq!(
        until,
        &WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<crate::wait::WaitRhs>(
                serde_json::json!({"String": "'ready'"})
            )
            .unwrap(),
        )
        .unwrap()
    );
    assert_eq!(*timeout, std::time::Duration::from_secs(75 * 60));
    assert_eq!(until_surface, "cert.status == 'ready'");
}

#[test]
fn wait_emitted_when_only_reader_is_a_data_source_read() {
    use crate::parser::{UntilPredicateAst, WaitBinding};
    use crate::resource::ExpandedDataSource;

    let cert = Resource::new("acm.Certificate", "cert").with_root_binding("cert");
    let mut lookup = ExpandedDataSource::new("iam.Roles", "lookup").with_attribute(
        "name_regex",
        Value::root_resource_ref("cert_issued", "identifier", Vec::new()),
    );
    lookup.binding = Some(absolute_binding("lookup"));
    lookup
        .dependencies
        .value_bindings
        .insert(absolute_binding("cert_issued"));
    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("cert"),
        until_raw: "cert.status == 'ready'".into(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["status".into()],
            rhs: serde_json::from_value(serde_json::json!({"String": "'ready'"})).unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };
    let plan = create_plan(
        &[cert],
        &[lookup],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &string_wait_schemas(""),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert!(!plan.has_errors(), "{plan:?}");
    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Read { .. }))
    );
    assert!(
        plan.effects().iter().any(|effect| matches!(
            effect,
            Effect::Wait { id, .. } if id.identity_str() == "cert_issued"
        )),
        "a data-source Read must retain its required Wait effect",
    );
    plan.dependency_analysis_for_test(std::iter::empty())
        .expect("a wait read only by a data source must have no unresolved required dependency");
}

fn completed_read_wait_plan(
    until_status: &str,
    current_domain: &str,
) -> (
    crate::input_rules::FinalizedPlan,
    crate::effect::deps::ApplyGraphInputs,
) {
    use crate::data_source_value::{DataSourceValue, DataSourceValues};

    let schemas = string_wait_schemas("mock");
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = crate::parser::parse(
        &format!(
            r#"let cert = mock.acm.Certificate {{ status = "ready"  domain_name = "example.test" }}
let cert_issued = wait cert {{ until = cert.status == "{until_status}" }}
let lookup = read mock.iam.Roles {{ name_regex = cert_issued.domain_name }}
"#
        ),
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
    let sources = parsed
        .data_sources
        .iter()
        .cloned()
        .map(|source| graph.resolve_data_source(source))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let waits = parsed
        .wait_bindings
        .iter()
        .map(|wait| graph.resolve_wait_binding(wait))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let values = DataSourceValues::from_data_sources(&parsed.data_sources, |source| {
        DataSourceValue::read(crate::resource::SnapshotState::existing(
            source.id.clone(),
            [],
        ))
    });
    let (schemas, provider) = crate::provider::comparison_fixture_for_test(
        &schemas,
        managed.iter().map(|resource| &resource.id),
    );
    let cert = &parsed.resources[0];
    let mut attributes = cert.attributes.clone();
    attributes.insert(
        "domain_name".into(),
        Value::Concrete(ConcreteValue::String(current_domain.into())),
    );
    let state = existing_state(cert.id.clone(), attributes.into_iter().collect());
    let current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(cert.id.clone(), state)]),
        &schemas,
        &[],
    );
    let desired = crate::resource::plan_input_desired_resources(&managed, &schemas);
    let cascade_sources = CascadeSource::from_resolved_provenance(&managed);
    let plan = create_plan_with_cascades(
        &desired,
        CascadeDependents::new(
            &cascade_sources,
            ResolvedDeferredCreateTargets::default(),
            &values,
        ),
        &sources,
        &provider,
        PlanPriorStates::new(&current, &Orphans::new()),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &waits,
        &HashSet::new(),
        &crate::identifier::OtherInstanceMatches::empty(),
        &crate::references::prepare_empty_for_tests(),
    )
    .unwrap()
    .finish(std::iter::empty(), |_| {});
    (plan, values.apply_graph_inputs())
}

#[test]
fn wait_omitted_when_only_reader_completed_during_plan() {
    let (plan, apply_inputs) = completed_read_wait_plan("ready", "example.test");
    assert!(!plan.has_errors(), "{plan:?}");
    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Read { .. }))
    );
    assert!(
        !plan.effects().iter().any(Effect::is_wait),
        "a read completed during plan must not retain its Wait effect",
    );
    assert!(plan.satisfied_waits().is_empty());
    plan.dependency_analysis(std::iter::empty(), &apply_inputs)
        .expect("an ordering-only completed read must not require an omitted wait");
}

#[test]
fn completed_wait_read_with_pending_wait_is_provisional() {
    for (until_status, current_domain) in [
        ("notyet", "example.test"),
        ("ready", "old.example.test"),
        ("notyet", "old.example.test"),
    ] {
        let (plan, _) = completed_read_wait_plan(until_status, current_domain);
        assert!(
            !plan.has_errors(),
            "the finished-plan read loop must defer this provisional read: {plan:?}"
        );
        assert!(!plan.effects().iter().any(Effect::is_wait));
    }
}

#[test]
fn unresolved_wait_enum_identifier_is_a_plan_error() {
    use crate::parser::{UntilPredicateAst, WaitBinding};

    let job = Resource::new("job.Job", "job").with_root_binding("job");
    let mut consumer = Resource::new("job.Consumer", "consumer").with_root_binding("consumer");
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("job_ready"));
    let wait = WaitBinding {
        binding: absolute_binding("job_ready"),
        target: absolute_binding("job"),
        until_raw: "job.state == ready".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("job"),
            attribute_segments: vec!["state".to_string()],
            rhs: (Value::Concrete(ConcreteValue::enum_identifier("ready")))
                .try_into()
                .unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("job.Job").attribute(
            PatternAttributeSchema::optional("state", PatternAttributeType::string()).build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    let plan = create_plan(
        &[job, consumer],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert!(plan.effects().iter().all(|effect| !effect.is_wait()));
    assert_eq!(plan.errors().len(), 1);
    assert_eq!(
        plan.errors()[0]
            .display_with_project_dir(std::path::Path::new("."))
            .to_string(),
        "job.Job.job: wait `job_ready`: cannot resolve `ready` as an enum value of `job.state`; quote it to compare as a string"
    );
}

#[test]
fn nested_wait_enum_resolves_and_matches_provider_state() {
    use crate::parser::{UntilPredicateAst, WaitBinding};
    use crate::schema::TypeIdentity;

    let cert =
        Resource::with_provider("aws", "acm.Certificate", "cert", None).with_root_binding("cert");
    let mut consumer = Resource::with_provider("aws", "consumer.Thing", "consumer", None)
        .with_root_binding("consumer");
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("cert_renewed"));
    let wait = WaitBinding {
        binding: absolute_binding("cert_renewed"),
        target: absolute_binding("cert"),
        until_raw:
            "cert.renewal_summary.renewal_status == aws.acm.Certificate.RenewalStatus.success"
                .to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["renewal_summary".to_string(), "renewal_status".to_string()],
            rhs: (Value::Concrete(ConcreteValue::enum_identifier(
                "aws.acm.Certificate.RenewalStatus.success",
            )))
            .try_into()
            .unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };
    let renewal_status = PatternAttributeType::enum_(
        TypeIdentity::new(Some("aws"), ["acm", "Certificate"], "RenewalStatus"),
        Some(vec!["SUCCESS".to_string()]),
        vec![("SUCCESS".to_string(), "success".to_string())],
        None,
        None,
    );
    let renewal_summary = PatternAttributeType::struct_(
        "RenewalSummary",
        vec![PatternStructField::optional("renewal_status", renewal_status).build()],
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "aws",
        (PatternResourceSchema::new("acm.Certificate").attribute(
            PatternAttributeSchema::optional("renewal_summary", renewal_summary).build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &[cert, consumer],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert!(
        plan.errors().is_empty(),
        "unexpected errors: {:?}",
        plan.errors()
    );
    let Effect::Wait { until, .. } = plan
        .effects()
        .iter()
        .find(|effect| effect.is_wait())
        .expect("nested wait should be emitted")
    else {
        unreachable!();
    };
    assert!(matches!(
        until.value(),
        Value::Concrete(ConcreteValue::CanonicalEnum(value))
            if value.api_value() == "SUCCESS"
    ));
    let observed = std::collections::BTreeMap::from([(
        "renewal_summary".to_string(),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "renewal_status".to_string(),
            Value::Concrete(ConcreteValue::String("SUCCESS".into())),
        )]))),
    )]);
    assert!(until.evaluate(&observed));
}

#[test]
fn quoted_wait_value_traverses_a_string_map_when_planning() {
    use crate::parser::{UntilPredicateAst, WaitBinding};

    let job = Resource::with_provider("test", "job.Job", "job", None).with_root_binding("job");
    let mut consumer = Resource::with_provider("test", "consumer.Thing", "consumer", None)
        .with_root_binding("consumer");
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("job_ready"));
    let wait = WaitBinding {
        binding: absolute_binding("job_ready"),
        target: absolute_binding("job"),
        until_raw: "job.labels.state == 'ready'".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("job"),
            attribute_segments: vec!["labels".into(), "state".into()],
            rhs: serde_json::from_value(serde_json::json!({"String": "'ready'"})).unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "test",
        (PatternResourceSchema::new("job.Job").attribute(
            PatternAttributeSchema::optional(
                "labels",
                PatternAttributeType::map(PatternAttributeType::string()),
            )
            .build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &[job, consumer],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert!(
        plan.errors().is_empty(),
        "unexpected errors: {:?}",
        plan.errors()
    );
    let Effect::Wait { until, .. } = plan
        .effects()
        .iter()
        .find(|effect| effect.is_wait())
        .expect("map-backed wait should be emitted")
    else {
        unreachable!();
    };
    let observed = std::collections::BTreeMap::from([(
        "labels".to_string(),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "state".to_string(),
            Value::Concrete(ConcreteValue::String("ready".into())),
        )]))),
    )]);
    assert!(until.evaluate(&observed));
}

#[test]
fn typed_enum_wait_value_traverses_an_enum_map_when_planning() {
    use crate::parser::{UntilPredicateAst, WaitBinding};
    use crate::schema::TypeIdentity;

    let job = Resource::with_provider("test", "job.Job", "job", None).with_root_binding("job");
    let mut consumer = Resource::with_provider("test", "consumer.Thing", "consumer", None)
        .with_root_binding("consumer");
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("job_ready"));
    let wait = WaitBinding {
        binding: absolute_binding("job_ready"),
        target: absolute_binding("job"),
        until_raw: "job.statuses.primary == test.job.Job.Status.ready".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("job"),
            attribute_segments: vec!["statuses".into(), "primary".into()],
            rhs: (Value::Concrete(ConcreteValue::enum_identifier("test.job.Job.Status.ready")))
                .try_into()
                .unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };
    let status = PatternAttributeType::enum_(
        TypeIdentity::new(Some("test"), ["job", "Job"], "Status"),
        Some(vec!["READY".to_string()]),
        vec![("READY".to_string(), "ready".to_string())],
        None,
        None,
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "test",
        (PatternResourceSchema::new("job.Job").attribute(
            PatternAttributeSchema::optional("statuses", PatternAttributeType::map(status)).build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &[job, consumer],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert!(
        plan.errors().is_empty(),
        "unexpected errors: {:?}",
        plan.errors()
    );
    let Effect::Wait { until, .. } = plan
        .effects()
        .iter()
        .find(|effect| effect.is_wait())
        .expect("map-backed enum wait should be emitted")
    else {
        unreachable!();
    };
    assert!(matches!(
        until.value(),
        Value::Concrete(ConcreteValue::CanonicalEnum(value))
            if value.api_value() == "READY"
    ));
    let observed = std::collections::BTreeMap::from([(
        "statuses".to_string(),
        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "primary".to_string(),
            Value::Concrete(ConcreteValue::String("READY".into())),
        )]))),
    )]);
    assert!(until.evaluate(&observed));
}

#[test]
fn nested_wait_resolution_error_matches_validation_message()
-> Result<(), crate::parser::AnalysisTreeError> {
    use crate::parser::{ProviderContext, UntilPredicateAst, WaitBinding, parse};
    use crate::schema::TypeIdentity;

    let renewal_status = PatternAttributeType::enum_(
        TypeIdentity::new(Some("aws"), ["acm", "Certificate"], "RenewalStatus"),
        Some(vec!["SUCCESS".to_string()]),
        vec![("SUCCESS".to_string(), "success".to_string())],
        None,
        None,
    );
    let renewal_summary = PatternAttributeType::struct_(
        "RenewalSummary",
        vec![PatternStructField::optional("renewal_status", renewal_status).build()],
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "aws",
        (PatternResourceSchema::new("acm.Certificate").attribute(
            PatternAttributeSchema::optional("renewal_summary", renewal_summary).build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    let source = r#"
let cert = aws.acm.Certificate {}
let renewed = wait cert {
    until = cert.renewal_summary.renewal_status == aws.acm.Certificate.RenewalStatus.bogus
}
"#;
    let parsed = parse(
        source,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("fixture must parse");
    let validation = crate::validation::wait::validate_wait_bindings(
        &crate::parser::AnalysisTree::try_from_file(&parsed)?,
        &schemas,
    );
    assert_eq!(validation.len(), 1);

    let cert =
        Resource::with_provider("aws", "acm.Certificate", "cert", None).with_root_binding("cert");
    let mut consumer = Resource::with_provider("aws", "consumer.Thing", "consumer", None)
        .with_root_binding("consumer");
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("renewed"));
    let wait = WaitBinding {
        binding: absolute_binding("renewed"),
        target: absolute_binding("cert"),
        until_raw: "cert.renewal_summary.renewal_status == aws.acm.Certificate.RenewalStatus.bogus"
            .to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["renewal_summary".to_string(), "renewal_status".to_string()],
            rhs: (Value::Concrete(ConcreteValue::enum_identifier(
                "aws.acm.Certificate.RenewalStatus.bogus",
            )))
            .try_into()
            .unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };
    let plan = create_plan(
        &[cert, consumer],
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert_eq!(plan.errors().len(), 1);
    assert_eq!(
        plan.errors()[0]
            .display_with_project_dir(std::path::Path::new("."))
            .to_string(),
        format!(
            "{}: {}",
            plan.errors()[0].resource_id,
            validation[0].message
        )
    );
    assert!(
        validation[0]
            .message
            .contains("cert.renewal_summary.renewal_status")
    );
    Ok(())
}

#[test]
fn data_source_wait_is_rejected_at_the_expanded_graph_boundary() {
    use crate::parser::{UntilPredicateAst, WaitBinding};
    use crate::resource::ExpandedDataSource as DataSource;

    let mut lookup = DataSource::with_provider("test", "lookup.Job", "lookup", None);
    lookup.binding = Some(absolute_binding("lookup"));
    let identity_collision =
        Resource::with_provider("test", "managed.Job", "lookup", None).with_root_binding("managed");
    let mut consumer = Resource::with_provider("test", "consumer.Thing", "consumer", None)
        .with_root_binding("consumer");
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("lookup_found"));
    let wait = WaitBinding {
        binding: absolute_binding("lookup_found"),
        target: absolute_binding("lookup"),
        until_raw: "lookup.status == test.lookup.Job.Status.found".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("lookup"),
            attribute_segments: vec!["status".to_string()],
            rhs: (Value::Concrete(ConcreteValue::enum_identifier(
                "test.lookup.Job.Status.found",
            )))
            .try_into()
            .unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };

    let resources = vec![identity_collision, consumer];
    let data_sources = vec![lookup];
    let mut parsed: crate::parser::ExpandedParsedFile = Default::default();
    parsed.wait_bindings.push(wait.clone());
    let error = crate::resolved_graph::resolve_expanded_graph({
        let mut configuration = parsed;
        configuration.resources = resources.clone();
        configuration.data_sources = data_sources.clone();
        configuration.into()
    })
    .expect_err("a data source cannot be a wait target");
    assert!(
        matches!(
            &error,
            crate::resolved_graph::ExpandedGraphResolutionError::DataSourceHandle {
                owner,
                reference,
            } if owner == "wait 'lookup_found'" && reference == "lookup"
        ),
        "expected a data-source target error, got: {error:?}"
    );
}

#[test]
fn create_plan_records_error_for_empty_predicate_attr_path() {
    use crate::parser::{UntilPredicateAst, WaitBinding};

    let cert = Resource::new("acm.Certificate", "cert").with_root_binding("cert");
    // The wait must gate a pending downstream change, otherwise
    // create_plan legitimately skips emitting or lowering the wait.
    let mut consumer = Resource::new("cloudfront.Distribution", "dist").with_root_binding("dist");
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("cert_issued"));
    let resources = vec![cert, consumer];

    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("cert"),
        until_raw: "cert == ISSUED".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: Vec::new(),
            rhs: serde_json::from_value(serde_json::json!({"String": "'ISSUED'"})).unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert!(
        plan.errors().iter().any(|err| {
            matches!(
                &err.kind,
                PlanErrorKind::WaitPredicateInvalid {
                    wait_binding,
                    reason,
                } if wait_binding == "cert_issued" && reason.contains("empty")
            )
        }),
        "expected invalid empty predicate attr path error, got {:?}",
        plan.errors()
    );
}

#[test]
fn wait_provider_satisfier_hint_augments_explicit_dependencies() {
    use crate::effect::Effect;
    use crate::wait::BindingPattern;

    let parsed = crate::parser::parse_and_resolve(
        r#"
        provider aws {
            region = "us-east-1"
        }

        let cert = aws.acm.Certificate {
            domain_name       = "example.com"
            validation_method = "DNS"
        }

        let validation_records = aws.route53.RecordSet {
            name = "_acme.example.com"
        }

        let cert_issued = wait cert {
            until = cert.status == "ISSUED"
        }

        let dist = aws.cloudfront.Distribution {
            cert_status = cert_issued.status
        }
        "#,
    )
    .expect("parsed file should be valid");
    let parsed = crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            crate::module_resolver::resolve_modules_providerless(
                crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                session,
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("plan fixture crosses the module-resolution seam")
        },
    )
    .into_expanded(
        &crate::schema::SchemaRegistry::new(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("plan fixture contains no parser placeholders");
    let provider = HintProvider {
        hints: vec![BindingPattern::Exact("validation_records".to_string())],
    };
    let schemas = string_wait_schemas("aws");

    let plan = create_plan(
        &parsed.resources,
        &parsed.data_sources,
        &crate::provider::ProviderBoundary::fixture(&provider),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &parsed.wait_bindings,
    );

    let Effect::Wait {
        explicit_dependencies,
        ..
    } = plan
        .effects()
        .iter()
        .find(|effect| effect.is_wait())
        .expect("wait should be emitted for changed downstream consumer")
    else {
        unreachable!();
    };
    assert!(
        explicit_dependencies.contains(&ResolvedResourceId::new(
            parsed
                .resources
                .iter()
                .find(|r| r
                    .binding
                    .as_ref()
                    .is_some_and(|b| b.as_str() == "validation_records"))
                .expect("hint target row")
                .id
                .clone()
        )),
        "provider satisfier hint should add validation_records; got {explicit_dependencies:?}"
    );
}

#[test]
fn wait_user_depends_on_conflict_with_provider_hint_deduplicates() {
    use crate::effect::Effect;
    use crate::parser::{UntilPredicateAst, WaitBinding};
    use crate::wait::BindingPattern;

    let cert = Resource::new("acm.Certificate", "cert").with_root_binding("cert");
    let dependency = Resource::new("route53.RecordSet", "record").with_root_binding("something");
    let mut consumer = Resource::new("cloudfront.Distribution", "dist").with_root_binding("dist");
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("cert_issued"));
    let resources = vec![cert, dependency, consumer];
    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("cert"),
        until_raw: "cert.status == ISSUED".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["status".to_string()],
            rhs: serde_json::from_value(serde_json::json!({"String": "'ISSUED'"})).unwrap(),
        },
        timeout_secs: None,
        depends_on: vec![absolute_binding("something")].into(),
        line: 1,
        declaration: Default::default(),
    };
    let provider = HintProvider {
        hints: vec![BindingPattern::Exact("something".to_string())],
    };
    let schemas = string_wait_schemas("");

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderBoundary::fixture(&provider),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    let Effect::Wait {
        explicit_dependencies,
        ..
    } = plan
        .effects()
        .iter()
        .find(|effect| effect.is_wait())
        .expect("wait should be emitted")
    else {
        unreachable!();
    };
    assert_eq!(explicit_dependencies.len(), 1);
    assert!(
        explicit_dependencies.contains(&ResolvedResourceId::new(
            resources
                .iter()
                .find(|r| r
                    .binding
                    .as_ref()
                    .is_some_and(|b| b.as_str() == "something"))
                .expect("hint target row")
                .id
                .clone()
        ))
    );
}

#[test]
fn wait_uses_schema_default_timeout_when_omitted() {
    use crate::effect::Effect;
    use crate::parser::{UntilPredicateAst, WaitBinding};

    let cert = Resource::new("acm.Certificate", "cert").with_root_binding("cert");
    // Downstream consumer with a pending change so the wait gates
    // something (carina#3101).
    let mut consumer = Resource::new("cloudfront.Distribution", "dist").with_root_binding("dist");
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("cert_issued"));
    let resources = vec![cert, consumer];

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("acm.Certificate")
            .attribute(
                PatternAttributeSchema::optional("status", PatternAttributeType::string()).build(),
            )
            .with_default_wait_timeout(std::time::Duration::from_secs(99))
            .with_default_wait_interval(std::time::Duration::from_secs(7)))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("cert"),
        until_raw: "cert.status == ISSUED".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["status".to_string()],
            rhs: serde_json::from_value(serde_json::json!({"String": "'ISSUED'"})).unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );
    let Effect::Wait {
        timeout, interval, ..
    } = plan
        .effects()
        .iter()
        .find(|e| e.is_wait())
        .expect("expected Wait effect")
    else {
        unreachable!();
    };
    assert_eq!(*timeout, std::time::Duration::from_secs(99));
    assert_eq!(*interval, std::time::Duration::from_secs(7));
}

#[test]
fn wait_with_unknown_target_is_rejected_at_the_expanded_graph_boundary() {
    use crate::parser::{UntilPredicateAst, WaitBinding};

    let resources: Vec<Resource> = vec![];

    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("nonexistent"),
        until_raw: "nonexistent.status == ISSUED".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("nonexistent"),
            attribute_segments: vec!["status".to_string()],
            // Target lookup must win over predicate sealing even when the
            // parser has correctly typed an unquoted RHS as an enum
            // identifier.
            rhs: Value::Concrete(ConcreteValue::enum_identifier("ISSUED"))
                .try_into()
                .unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };

    let mut parsed: crate::parser::ExpandedParsedFile = Default::default();
    parsed.wait_bindings.push(wait.clone());
    let error = crate::resolved_graph::resolve_expanded_graph({
        let mut configuration = parsed;
        configuration.resources = resources.clone();
        configuration.data_sources = Vec::new();
        configuration.into()
    })
    .expect_err("missing wait target must fail graph resolution");
    assert!(
        matches!(
            &error,
            crate::resolved_graph::ExpandedGraphResolutionError::MissingDependency {
                owner,
                reference,
            } if owner == "wait 'cert_issued'" && reference == "nonexistent"
        ),
        "error message should mention the missing target, got: {error}"
    );
}

/// carina#3101: a `wait` gates nothing when every downstream consumer
/// is unchanged — no `Effect::Wait` (no lone `> binding (until …)`
/// header on a 0-change plan, no apply-time poll). Mirrors the real
/// `carina-rs/infra registry/dev/registry` shape: cert (unchanged) +
/// distribution (unchanged) referencing `cert_issued`.
#[test]
fn wait_omitted_when_all_consumers_unchanged() {
    use crate::parser::{UntilPredicateAst, WaitBinding};

    let cert = Resource::new("acm.Certificate", "cert").with_root_binding("cert");
    let mut dist = Resource::new("cloudfront.Distribution", "dist").with_root_binding("dist");
    dist.dependencies
        .value_bindings
        .insert(absolute_binding("cert_issued"));
    let resources = vec![cert, dist];

    // Both resources already exist with identical state → NoChange,
    // so neither produces a mutating effect.
    let mut current_states = HashMap::new();
    current_states.insert(
        ResourceId::with_identity("acm.Certificate", "cert"),
        existing_state(
            ResourceId::with_identity("acm.Certificate", "cert"),
            HashMap::new(),
        ),
    );
    current_states.insert(
        ResourceId::with_identity("cloudfront.Distribution", "dist"),
        existing_state(
            ResourceId::with_identity("cloudfront.Distribution", "dist"),
            HashMap::new(),
        ),
    );

    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("cert"),
        until_raw: "cert.status == ISSUED".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["status".to_string()],
            rhs: serde_json::from_value(serde_json::json!({"String": "'ISSUED'"})).unwrap(),
        },
        timeout_secs: Some(60),
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        &HashMap::new(),
        &SchemaRegistry::new(),
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert!(
        !plan.effects().iter().any(|e| e.is_wait()),
        "carina#3101: no Effect::Wait when every consumer is unchanged; \
         effects were {:?}",
        plan.effects()
    );
    assert!(plan.satisfied_waits().is_empty());
}

fn wait_replacement_plan(consumer_key: &str, target_key: &str, status: &str) -> Plan {
    use crate::parser::{UntilPredicateAst, WaitBinding};

    let string = |value: &str| Value::Concrete(ConcreteValue::String(value.into()));
    let target = Resource::new("test", "r")
        .with_root_binding("r")
        .with_attribute("status", string(status))
        .with_attribute("replacement_key", string(target_key));
    let mut consumer = Resource::new("test", "consumer")
        .with_root_binding("consumer")
        .with_attribute("replacement_key", string(consumer_key));
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("ready"));
    let states = HashMap::from([
        (
            target.id.clone(),
            existing_state(
                target.id.clone(),
                HashMap::from([
                    ("status".into(), string(status)),
                    ("replacement_key".into(), string("old")),
                ]),
            ),
        ),
        (
            consumer.id.clone(),
            existing_state(
                consumer.id.clone(),
                HashMap::from([("replacement_key".into(), string("old"))]),
            ),
        ),
    ]);
    let resources = [target, consumer];
    let wait = WaitBinding {
        binding: absolute_binding("ready"),
        target: absolute_binding("r"),
        until_raw: "r.status == \"ready\"".into(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("r"),
            attribute_segments: vec!["status".into()],
            rhs: serde_json::from_value(serde_json::json!({"String": "\"ready\""})).unwrap(),
        },
        timeout_secs: Some(60),
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test")
            .attribute(
                PatternAttributeSchema::optional("status", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional("replacement_key", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .with_coexisting_replacement()
            .validate()
            .unwrap(),
    );
    let current =
        crate::resource::into_plan_input_current_map_from_states(states, &schemas, &resources);
    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &current,
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );
    assert!(plan.errors().is_empty(), "{plan:?}");
    plan
}

#[test]
fn wait_emitted_for_replaced_consumer_and_unsatisfied_unchanged_target() {
    let plan = wait_replacement_plan("new", "old", "pending");
    assert_eq!(plan.replace_display_info().count(), 1, "{plan:?}");
    assert!(plan.effects().iter().any(Effect::is_wait), "{plan:?}");
    assert!(plan.satisfied_waits().is_empty());
}

#[test]
fn wait_satisfaction_recorded_for_replaced_consumer_and_unchanged_target() {
    let plan = wait_replacement_plan("new", "old", "ready");
    assert_eq!(plan.replace_display_info().count(), 1, "{plan:?}");
    assert!(!plan.effects().iter().any(Effect::is_wait), "{plan:?}");
    assert_eq!(plan.satisfied_waits().len(), 1);
    assert_eq!(
        plan.satisfied_waits()[0].scheduler_id(),
        crate::resolved_graph::wait_scheduler_id(&absolute_binding("ready")).as_resolved()
    );
    let target = resolved_id(&ResourceId::with_identity("test", "r"));
    plan.dependency_analysis_for_test([&target]).unwrap();
}

#[test]
fn wait_emitted_for_replaced_target_and_consumer_despite_satisfied_cached_state() {
    let plan = wait_replacement_plan("new", "new", "ready");
    assert_eq!(plan.replace_display_info().count(), 2, "{plan:?}");
    assert!(plan.effects().iter().any(Effect::is_wait), "{plan:?}");
    assert!(plan.satisfied_waits().is_empty());
    let deps = plan
        .dependency_analysis_for_test(std::iter::empty())
        .unwrap()
        .into_deps_of();
    let target = plan
        .effects()
        .iter()
        .position(|effect| {
            matches!(effect, Effect::Create(resource) if resource.id == ResourceId::with_identity("test", "r"))
        })
        .unwrap();
    let replacement = plan
        .replace_display_info()
        .find(|replacement| replacement.create_idx == target)
        .expect("test.r replacement");
    assert!(replacement.create_before_destroy, "{plan:?}");
    let consumer = plan
        .effects()
        .iter()
        .position(|effect| {
            matches!(effect, Effect::Create(resource) if resource.id == ResourceId::with_identity("test", "consumer"))
        })
        .unwrap();
    let wait = plan.effects().iter().position(Effect::is_wait).unwrap();
    assert!(deps[&wait].contains(&target));
    assert!(deps[&consumer].contains(&wait));
}

#[test]
fn unchanged_consumer_neither_emits_wait_nor_records_satisfaction() {
    for status in ["ready", "pending"] {
        let plan = wait_replacement_plan("old", "old", status);
        assert!(plan.effects().is_empty(), "{plan:?}");
        assert!(plan.satisfied_waits().is_empty());
    }
}

/// carina#3101 counterpart (two-faced invariant, like carina#3085):
/// the wait IS emitted when a downstream consumer has a pending change
/// — the dependency-edge behavior (carina#3085 / carina#3061) must not
/// regress just because the no-op case is now suppressed.
#[test]
fn wait_emitted_when_a_consumer_has_a_pending_change() {
    use crate::effect::Effect;
    use crate::parser::{UntilPredicateAst, WaitBinding};

    let cert = Resource::new("acm.Certificate", "cert").with_root_binding("cert");
    // `dist` is new (absent from managed current state) → Create → mutating.
    let mut dist = Resource::new("cloudfront.Distribution", "dist").with_root_binding("dist");
    dist.dependencies
        .value_bindings
        .insert(absolute_binding("cert_issued"));
    let resources = vec![cert, dist];

    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("cert"),
        until_raw: "cert.status == ISSUED".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["status".to_string()],
            rhs: serde_json::from_value(serde_json::json!({"String": "'ISSUED'"})).unwrap(),
        },
        timeout_secs: Some(60),
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };
    let schemas = string_wait_schemas("");

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert!(
        plan.effects()
            .iter()
            .any(|e| matches!(e, Effect::Wait { id, .. } if id.identity_str() == "cert_issued")),
        "carina#3101: the wait must still be emitted when a consumer \
         has a pending change (carina#3085/#3061 not regressed); \
         effects were {:?}",
        plan.effects()
    );
}

/// carina#3358: an already-satisfied wait whose target is unchanged must
/// be elided even when a consumer has a pending change that merely
/// *references* the wait. The wait has no work to do — on `apply` its
/// `until` predicate is already true, so it would poll-and-return
/// immediately, contributing nothing. Mirrors the registry-dev stack:
/// cert (unchanged, already ISSUED) + a changed distribution that wires
/// in `web_acl_id` while still referencing `cert_issued`.
#[test]
fn wait_omitted_when_already_satisfied_and_target_unchanged() {
    use crate::parser::{UntilPredicateAst, WaitBinding};
    use crate::schema::TypeIdentity;

    // cert: exists with status == ISSUED and is unchanged (desired
    // matches state) → NoChange, no mutating effect on the target.
    let cert = Resource::with_provider("aws", "acm.Certificate", "cert", None)
        .with_root_binding("cert")
        .with_attribute(
            "status",
            Value::Concrete(ConcreteValue::String("ISSUED".into())),
        );
    // dist is new (absent from managed current state) → Create → mutating.
    // It references the wait binding, so the wait "gates a pending change".
    let mut dist = Resource::new("cloudfront.Distribution", "dist").with_root_binding("dist");
    dist.dependencies
        .value_bindings
        .insert(absolute_binding("cert_issued"));
    let resources = vec![cert, dist];

    let mut cert_state_attrs = HashMap::new();
    cert_state_attrs.insert(
        "status".to_string(),
        Value::Concrete(ConcreteValue::String("ISSUED".into())),
    );
    let mut current_states = HashMap::new();
    let cert_id = ResourceId::with_provider_identity("aws", "acm.Certificate", "cert", None);
    current_states.insert(
        cert_id.clone(),
        existing_state(cert_id, cert_state_attrs).with_identifier("arn:aws:acm:::certificate/abc"),
    );

    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("cert"),
        until_raw: "cert.status == aws.acm.Certificate.Status.issued".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["status".to_string()],
            rhs: (Value::Concrete(ConcreteValue::enum_identifier(
                "aws.acm.Certificate.Status.issued",
            )))
            .try_into()
            .unwrap(),
        },
        timeout_secs: Some(60),
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "aws",
        (PatternResourceSchema::new("acm.Certificate").attribute(
            PatternAttributeSchema::optional(
                "status",
                PatternAttributeType::enum_(
                    TypeIdentity::new(Some("aws"), ["acm", "Certificate"], "Status"),
                    Some(vec!["ISSUED".to_string()]),
                    vec![("ISSUED".to_string(), "issued".to_string())],
                    None,
                    None,
                ),
            )
            .build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &schemas,
            &resources,
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert!(
        !plan.effects().iter().any(|e| e.is_wait()),
        "carina#3358: an already-satisfied wait whose target is unchanged \
         must be elided even when a consumer has a pending change that \
         merely references it; effects were {:?}",
        plan.effects()
    );
    assert!(
        plan.errors().is_empty(),
        "the typed alias must resolve to canonical ISSUED: {:?}",
        plan.errors()
    );
}

/// carina#3358 counterpart: when the wait's target *is* changing in the
/// same plan, the cached state is stale — its post-apply attributes are
/// unknown, so the wait must still be emitted to re-poll on `apply`.
/// Here the target is new and has no current state entry.
#[test]
fn wait_emitted_when_target_is_changing_even_if_cached_state_satisfies() {
    use crate::effect::Effect;
    use crate::parser::{UntilPredicateAst, WaitBinding};

    // cert is new (absent from managed current state) → Create → mutating
    // target. Even though no cached state exists, the wait must poll
    // post-apply.
    let cert = Resource::new("acm.Certificate", "cert").with_root_binding("cert");
    let mut dist = Resource::new("cloudfront.Distribution", "dist").with_root_binding("dist");
    dist.dependencies
        .value_bindings
        .insert(absolute_binding("cert_issued"));
    let resources = vec![cert, dist];

    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("cert"),
        until_raw: "cert.status == ISSUED".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["status".to_string()],
            rhs: serde_json::from_value(serde_json::json!({"String": "'ISSUED'"})).unwrap(),
        },
        timeout_secs: Some(60),
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };
    let schemas = string_wait_schemas("");

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &HashMap::new(),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    assert!(
        plan.effects()
            .iter()
            .any(|e| matches!(e, Effect::Wait { id, .. } if id.identity_str() == "cert_issued")),
        "carina#3358: the wait must still be emitted when its target is \
         changing in this plan (cached state is stale); effects were {:?}",
        plan.effects()
    );
}

/// carina#3358: pins the existing-target + `target_is_mutating`
/// branch of `wait_has_work`. An existing target whose cached state
/// already satisfies the predicate, but which has a pending `Update` in
/// this plan, must still emit the wait: the cached `ISSUED` is stale
/// relative to the about-to-apply change, so the executor must re-poll.
/// Without this test the `target_is_mutating ||` half of the gate is
/// dead under the suite and could be silently dropped.
#[test]
fn wait_emitted_when_known_target_has_pending_update_even_if_cached_state_satisfies() {
    use crate::effect::Effect;
    use crate::parser::{UntilPredicateAst, WaitBinding};

    // cert EXISTS in state and its cached `status` already satisfies
    // the predicate, BUT it has a
    // pending Update (desired `domain_name` differs from state).
    let cert = Resource::new("acm.Certificate", "cert")
        .with_root_binding("cert")
        .with_attribute(
            "domain_name",
            Value::Concrete(ConcreteValue::String("new.example.com".into())),
        );
    let mut dist = Resource::new("cloudfront.Distribution", "dist").with_root_binding("dist");
    dist.dependencies
        .value_bindings
        .insert(absolute_binding("cert_issued"));
    let resources = vec![cert, dist];

    let mut cert_state_attrs = HashMap::new();
    cert_state_attrs.insert(
        "status".to_string(),
        Value::Concrete(ConcreteValue::String("ISSUED".into())),
    );
    cert_state_attrs.insert(
        "domain_name".to_string(),
        Value::Concrete(ConcreteValue::String("old.example.com".into())),
    );
    let mut current_states = HashMap::new();
    current_states.insert(
        ResourceId::with_identity("acm.Certificate", "cert"),
        existing_state(
            ResourceId::with_identity("acm.Certificate", "cert"),
            cert_state_attrs,
        )
        .with_identifier("arn:aws:acm:::certificate/abc"),
    );

    let wait = WaitBinding {
        binding: absolute_binding("cert_issued"),
        target: absolute_binding("cert"),
        until_raw: "cert.status == ISSUED".to_string(),
        until_predicate: UntilPredicateAst {
            root: absolute_binding("cert"),
            attribute_segments: vec!["status".to_string()],
            rhs: serde_json::from_value(serde_json::json!({"String": "'ISSUED'"})).unwrap(),
        },
        timeout_secs: Some(60),
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    };
    let schemas = string_wait_schemas("");

    let plan = create_plan(
        &resources,
        &[],
        &crate::provider::ProviderBoundary::fixture(&HintProvider { hints: Vec::new() }),
        &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &schemas,
            &resources,
        ),
        &HashMap::new(),
        &schemas,
        &empty_lifted_saved_attrs(),
        &HashMap::new(),
        &Orphans::new(),
        &[wait],
    );

    // Precondition: cert really has a pending Update, so this hits the
    // `target_is_mutating` arm for an existing state row and not the
    // `target_needs_wait` arm.
    assert!(
        plan.effects()
            .iter()
            .any(|e| matches!(e, Effect::Update { to, .. }
            if to.id == ResourceId::with_identity("acm.Certificate", "cert"))),
        "test precondition: cert must have a pending Update; effects were {:?}",
        plan.effects()
    );
    assert!(
        plan.effects()
            .iter()
            .any(|e| matches!(e, Effect::Wait { id, .. } if id.identity_str() == "cert_issued")),
        "carina#3358: the wait must still be emitted when an existing \
         (Known) target has a pending Update, even though its cached \
         state satisfies the predicate; effects were {:?}",
        plan.effects()
    );
}
