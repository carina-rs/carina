use super::*;
use crate::data_source_value::{DataSourceValue, DataSourceValues};
use crate::schema::{PatternAttributeSchema, PatternAttributeType, PatternResourceSchema};

enum WaitFixture {
    MovedCompletedRead,
    MovedDeferredRead,
    UnavailableSecret,
}

fn finish_wait_fixture(fixture: WaitFixture) -> Plan {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.resource")
            .attribute(
                PatternAttributeSchema::optional("status", PatternAttributeType::string()).build(),
            )
            .validate()
            .unwrap(),
    );
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = crate::parser::parse(
        r#"let cert = mock.test.resource { status = "ready" }
let cert_issued = wait cert { until = cert.status == "ready" }
let lookup = read mock.iam.Roles { name_regex = cert_issued.identifier }
"#,
        &context,
    )
    .unwrap()
    .into_expanded(&schemas, &context)
    .unwrap();
    let graph = crate::resolved_graph::resolve_expanded_graph(parsed.clone().into()).unwrap();
    let cert = graph
        .resolve_resource(parsed.resources[0].clone(), &schemas)
        .unwrap();
    let lookup = graph
        .resolve_data_source(parsed.data_sources[0].clone())
        .unwrap();
    let wait = graph
        .resolve_wait_binding(&parsed.wait_bindings[0])
        .unwrap();
    let (schemas, provider) =
        crate::provider::comparison_fixture_for_test(&schemas, std::iter::once(&cert.id));
    let values =
        DataSourceValues::from_data_sources(&parsed.data_sources, |source| match fixture {
            WaitFixture::MovedDeferredRead => DataSourceValue::deferred_to_apply(Vec::new()),
            WaitFixture::MovedCompletedRead | WaitFixture::UnavailableSecret => {
                DataSourceValue::read(State::existing(source.id.clone(), []))
            }
        });
    let observed = Value::Concrete(ConcreteValue::String("ready".into()));
    let status = match fixture {
        WaitFixture::UnavailableSecret => crate::value::redact_secrets_in_value(&Value::Deferred(
            crate::resource::DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(observed),
            ),
        ))
        .unwrap(),
        WaitFixture::MovedCompletedRead | WaitFixture::MovedDeferredRead => observed.to_snapshot(),
    };
    let state =
        State::existing(cert.id.clone(), [("status".into(), status)]).with_identifier("cert-id");
    let current_states = crate::resource::into_plan_input_current_map(
        HashMap::from([(cert.id.clone(), Current::from_snapshot(state))]),
        &schemas,
        std::slice::from_ref(cert.as_inner()),
    );
    let mut plan = Plan::new();
    plan.add(Effect::Read { resource: lookup });
    let pending = PendingWaitPlan {
        plan,
        wait_bindings: vec![wait],
        apply_inputs: values.apply_graph_inputs(),
        current_states,
        known_bindings: HashMap::new(),
    };
    pending
        .finish(&schemas, &provider, |plan| match fixture {
            WaitFixture::MovedCompletedRead | WaitFixture::MovedDeferredRead => {
                plan.add(Effect::Move {
                    from: ResolvedResourceId::with_provider_identity(
                        "mock",
                        "test.resource",
                        "old_cert",
                        None,
                    ),
                    to: cert.resolved_id(),
                    origin: None,
                })
            }
            WaitFixture::UnavailableSecret => {}
        })
        .unwrap()
        .0
}

#[test]
fn wait_omitted_for_moved_target_with_completed_reader() {
    let plan = finish_wait_fixture(WaitFixture::MovedCompletedRead);
    assert!(
        !plan.has_errors(),
        "a state-only move must not reject a completed wait reader: {plan:?}"
    );
    assert!(!plan.effects().iter().any(Effect::is_wait), "{plan:?}");
    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Move { .. })),
        "{plan:?}"
    );
}

#[test]
fn satisfied_wait_elided_for_moved_target_with_deferred_reader() {
    let plan = finish_wait_fixture(WaitFixture::MovedDeferredRead);
    assert!(!plan.has_errors(), "{plan:?}");
    assert!(
        !plan.effects().iter().any(Effect::is_wait),
        "a satisfied wait on a moved-only target has no work: {plan:?}"
    );
    assert_eq!(plan.satisfied_waits().len(), 1, "{plan:?}");
}

#[test]
fn unavailable_wait_secret_is_the_only_plan_error() {
    let plan = finish_wait_fixture(WaitFixture::UnavailableSecret);
    assert!(
        matches!(
            plan.errors(),
            [PlanError {
                kind: PlanErrorKind::UnavailableSecret(_),
                ..
            }]
        ),
        "wait evaluation must report only its typed secret error: {:?}",
        plan.errors()
    );
}
