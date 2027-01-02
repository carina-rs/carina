use super::*;
use crate::provider::Provider;
#[path = "admission_resolution_tests.rs"]
mod admission_resolution_tests;
#[path = "create_record_tests.rs"]
mod create_record_tests;
#[path = "deferred_child_tests.rs"]
mod deferred_child_tests;
#[path = "import_tests.rs"]
mod import_tests;
#[path = "input_discharge_tests.rs"]
mod input_discharge_tests;
use crate::schema::{
    PatternAttributeSchema, PatternAttributeType, PatternResourceSchema, PatternStructField,
};

macro_rules! unexpected_resume_create {
    () => {
        fn resume_create(
            &self,
            _request: crate::provider::ResumeCreateRequest,
        ) -> BoxFuture<'_, Result<crate::provider::ResumeOutcome, crate::provider::ResumeFailure>> {
            Box::pin(async { panic!("unexpected resume_create") })
        }
    };
}
use crate::data_source_value::{DataSourceValue, DataSourceValues, ExecutableDataSourceValues};
use crate::effect::{
    DeferredReplaceDelete, DeletedInstanceKey, EffectGeneration, NonEmptyDeletes, ReleasedListKey,
    ReleasedListKeys,
};
use crate::plan::Plan;

pub(super) fn checked_fixture_plan(plan: &Plan) -> crate::input_rules::InputCheckedPlan {
    crate::input_rules::FinalizedPlan::new(plan.clone())
        .check_inputs(&COEXISTING_TEST_SCHEMAS, &HashMap::new())
        .expect("fixture plan admits creation")
}

use crate::provider::{
    AppliedIdentifier, AppliedState, BoxFuture, CreateRequest, NoopNormalizer, ProviderError,
    ProviderReadyDataSource, ProviderResult, ReadOutcome, ReadRequest, UpdateRequest,
    fixture_applied_identifier, fixture_read_outcome, fixture_read_outcome_for_identifier,
};
use crate::resource::ResolvedResourceId;
use crate::resource::{
    AbsoluteBindingAddress, ExpandedAccessPath as AccessPath,
    ExpandedConcreteValue as ConcreteValue, ExpandedDataSource as DataSource,
    ExpandedDeferredValue as DeferredValue, ExpandedDirectives as Directives,
    ExpandedResource as Resource, ExpandedValue as Value, LoopSlot, ModuleSource, PathSegment,
    RelativeBindingName, ResolvedDataSource, ResolvedResource, ResourceIdentity, RootScope,
};
use crate::value::SerializationError;
use parallel::build_dependency_levels;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::shutdown::ShutdownToken;

#[test]
fn secret_origin_4275_round2_reported_error_keeps_safe_outer_context() {
    use crate::resource::InsideSecret;
    let error = ReportedError::new(SerializationError::UnresolvedResourceRef {
        path: "private_producer.private_attr".into(),
        context: crate::value::SerializationContext::WasmBoundary,
    })
    .with_public_context(PublicReportContext::SecretAttribute {
        attribute: "password".into(),
    })
    .inside_secret();
    let rendered = render_error_chain(error.as_error());
    assert!(
        rendered.contains("Attribute 'password': invalid value inside secret(...)"),
        "{rendered}"
    );
    assert!(
        rendered.contains(crate::resource::INSIDE_SECRET_MESSAGE),
        "{rendered}"
    );
    assert!(!rendered.contains("private_"), "{rendered}");
    assert!(!format!("{error:?}").contains("private_"));
}
use crate::shutdown::testing::{TestShutdownTrigger as ShutdownTrigger, shutdown_channel};

fn uncancelled_shutdown() -> ShutdownToken {
    ShutdownToken::running()
}

fn test_resolved_id(resource_type: &str, identity: &str) -> crate::resource::ResolvedResourceId {
    crate::resource::ResolvedResourceId::with_identity(
        resource_type.to_string(),
        ResourceIdentity::try_from(identity.to_string()).expect("test identity must be non-empty"),
    )
}

fn absolute_binding(binding: &str) -> AbsoluteBindingAddress {
    RootScope::new().resolve(RelativeBindingName::new(binding))
}

#[test]
fn executor_test_fixtures_do_not_use_raw_cancellation_tokens() {
    let retired_type = ["tokio_util::sync::", "CancellationToken"].concat();
    assert!(
        !include_str!("tests.rs").contains(&retired_type),
        "executor fixtures must exercise the full ShutdownToken state machine"
    );
}

fn resolved(resource: Resource) -> ResolvedResource {
    ResolvedResource::new(resource.with_dependency_phase(()))
}

fn resolved_fixture_graph(
    managed: &[Resource],
    data_sources: &[DataSource],
) -> (Vec<ResolvedResource>, Vec<ResolvedDataSource>) {
    resolved_fixture_graph_with_parsed(
        crate::parser::ExpandedParsedFile::default(),
        managed,
        data_sources,
    )
}

fn resolved_fixture_graph_with_parsed(
    parsed: crate::parser::ExpandedParsedFile,
    managed: &[Resource],
    data_sources: &[DataSource],
) -> (Vec<ResolvedResource>, Vec<ResolvedDataSource>) {
    let index = crate::resolved_graph::resolve_expanded_graph({
        let mut configuration = parsed;
        configuration.resources = (managed).to_vec();
        configuration.data_sources = (data_sources).to_vec();
        configuration.into()
    })
    .expect("executor fixture graph must resolve");
    let managed = managed
        .iter()
        .cloned()
        .map(|resource| index.resolve_resource(resource, &SchemaRegistry::new()))
        .collect::<Result<Vec<_>, _>>()
        .expect("executor fixture resources must resolve");
    let data_sources = data_sources
        .iter()
        .cloned()
        .map(|data_source| index.resolve_data_source(data_source))
        .collect::<Result<Vec<_>, _>>()
        .expect("executor fixture data sources must resolve");
    (managed, data_sources)
}

fn managed_wait_target(id: ResourceId) -> crate::wait::ManagedWaitTarget {
    crate::wait::ManagedWaitTarget::new(&ResolvedResource::from_id(
        crate::resource::ResolvedResourceId::new(id),
    ))
}

fn resolved_data_source(resource: DataSource) -> ResolvedDataSource {
    ResolvedDataSource::new(resource.with_dependency_phase(()))
}

fn test_data_source_values<P: crate::resource::StateValueLeaf>(
    data_sources: &[DataSource],
    states: &HashMap<ResourceId, crate::resource::State<P>>,
) -> DataSourceValues {
    DataSourceValues::from_data_sources(data_sources, |data_source| {
        states.get(&data_source.id).map_or_else(
            || DataSourceValue::deferred_to_apply(Vec::new()),
            |state| DataSourceValue::read(state.to_snapshot()),
        )
    })
}

fn executable_data_source_values<P: crate::resource::StateValueLeaf>(
    data_sources: &[DataSource],
    states: &HashMap<ResourceId, crate::resource::State<P>>,
) -> ExecutableDataSourceValues {
    test_data_source_values(data_sources, states)
        .into_executable()
        .expect("test data-source values must be executable")
}

fn executable_deferred_data_source_values(
    data_sources: &[DataSource],
) -> ExecutableDataSourceValues {
    DataSourceValues::from_data_sources(data_sources, |data_source| {
        DataSourceValue::deferred_to_apply(unresolved_data_source_inputs(data_source))
    })
    .into_executable()
    .expect("deferred test data-source values must be executable")
}

fn create_effect(resource: Resource) -> Effect {
    Effect::Create(resolved(resource))
}

fn create_plan_from_fixture_resources(resources: Vec<Resource>) -> Plan {
    let resources = resolved_fixture_resources(resources);
    let mut plan = Plan::new();
    for resource in resources {
        plan.add(Effect::Create(resource));
    }
    plan
}

fn resolved_fixture_resources(resources: Vec<Resource>) -> Vec<ResolvedResource> {
    let (resources, data_sources) = resolved_fixture_graph(&resources, &[]);
    assert!(data_sources.is_empty());
    resources
}

fn resolved_fixture_resources_with_wait(
    resources: Vec<Resource>,
    wait_binding: &str,
    target_binding: &str,
) -> Vec<ResolvedResource> {
    let mut parsed = crate::parser::ExpandedParsedFile::default();
    parsed.wait_bindings.push(crate::parser::WaitBinding {
        binding: absolute_binding(wait_binding),
        target: absolute_binding(target_binding),
        until_raw: format!("{target_binding}.ready == true"),
        until_predicate: crate::parser::UntilPredicateAst {
            root: absolute_binding(target_binding),
            attribute_segments: vec!["ready".to_string()],
            rhs: (Value::Concrete(ConcreteValue::Bool(true)))
                .try_into()
                .unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    });
    let (resources, data_sources) = resolved_fixture_graph_with_parsed(parsed, &resources, &[]);
    assert!(data_sources.is_empty());
    resources
}

fn for_value_access(fields: &[&str]) -> crate::resource::Value<LoopSlot, AbsoluteBindingAddress> {
    fields.iter().fold(
        crate::resource::Value::Deferred(crate::resource::DeferredValue::Placeholder(
            LoopSlot::Value,
        )),
        |base, field| {
            crate::resource::apply_postfix_access(
                base,
                PathSegment::Field {
                    name: (*field).to_string(),
                },
                0,
                crate::resource::AccessMissPolicy::Error,
            )
            .unwrap()
        },
    )
}

fn validation_deferred_for_expression() -> crate::parser::ExpandedDeferredForExpression {
    let mut template_resource: crate::resource::Resource<
        ModuleSource,
        LoopSlot,
        AbsoluteBindingAddress,
    > = crate::resource::Resource::new("test", "validation_records");
    template_resource.binding = Some(absolute_binding("validation_records"));
    template_resource
        .dependencies
        .value_bindings
        .insert(absolute_binding("cert"));
    template_resource.set_attr("name", for_value_access(&["resource_record", "name"]));
    template_resource.set_attr("value", for_value_access(&["resource_record", "value"]));

    crate::parser::DeferredForExpression::new(
        Some("main.crn".to_string()),
        1,
        "for (_, opt) in cert.domain_validation_options".to_string(),
        crate::parser::DeferredForTarget::bound(
            crate::resource::absolute_binding_address_for_test("validation_records"),
        )
        .expect("fixture binding is valid"),
        Value::root_resource_ref("cert", "domain_validation_options", Vec::new()),
        crate::parser::ForBinding::Indexed("_".into(), "opt".to_string()),
        template_resource,
    )
}

fn coexisting_validation_deferred_for_expression() -> crate::parser::ExpandedDeferredForExpression {
    let mut template = validation_deferred_for_expression();
    template.template_directives_mut().create_before_destroy =
        crate::resource::LoopDirective::Resolved(true);
    template
}
static COEXISTING_TEST_SCHEMAS: LazyLock<SchemaRegistry> = LazyLock::new(|| {
    let mut registry = SchemaRegistry::new();
    registry.insert(
        "",
        PatternResourceSchema::new("test")
            .with_coexisting_replacement()
            .attribute(
                PatternAttributeSchema::optional("computed", PatternAttributeType::string())
                    .build(),
            )
            .validate()
            .unwrap(),
    );
    registry
});

fn anonymous_deferred_collision_fixture() -> (
    crate::parser::ExpandedDeferredForExpression,
    ResolvedBindings,
    SchemaRegistry,
    Resource,
) {
    anonymous_deferred_collision_fixture_with_attribute("identity_input = value")
}

fn anonymous_deferred_collision_fixture_with_attribute(
    attribute: &str,
) -> (
    crate::parser::ExpandedDeferredForExpression,
    ResolvedBindings,
    SchemaRegistry,
    Resource,
) {
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            let parsed = crate::parser::parse_file(
                &format!("let upstream = upstream_state {{ source = '../upstream' }}\nfor value in upstream.values {{ mock.test.Child {{ {attribute} }} }}\n"),
                std::path::Path::new("main.crn"),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .expect("unbound deferred loop parses");
            let parsed = crate::validation::deferred_types::with_session_for_test(
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                |session| {
                    crate::module_resolver::resolve_modules_providerless(
                        crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                        &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                        session,
                        crate::upstream_exports::UpstreamTypeSource::Unavailable,
                    )
                    .map_err(Box::new)
                },
            )
            .map_err(|error| *error)
            .expect("deferred fixture crosses the module-resolution seam")
            .into_expanded(
                &crate::schema::SchemaRegistry::new(),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .expect("deferred-loop fixture contains no parser placeholders");
            let raw_template = parsed.deferred_for_expressions()[0].clone();
            let graph = crate::resolved_graph::resolve_expanded_graph(parsed.into())
                .expect("fixture upstream graph");
            let (template, dependencies) = graph
                .compile_deferred_for(raw_template.clone(), &crate::schema::SchemaRegistry::new())
                .expect("fixture loop dependency projection");
            let mut bindings = ResolvedBindings::default();
            bindings.set_with_completeness(
                "upstream",
                HashMap::from([(
                    "values".to_string(),
                    Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                        ConcreteValue::String("stable".into()),
                    )])),
                )]),
                crate::binding_index::BindingValueSource::Upstream,
                crate::binding_index::BindingCompleteness::Complete,
            );
            let schema = PatternResourceSchema::new("test.Child").attribute(
                PatternAttributeSchema::optional("identity_input", PatternAttributeType::string())
                    .create_only()
                    .build(),
            );
            let mut schemas = SchemaRegistry::new();
            schemas.insert(
                "mock",
                schema.validate().expect("schema fixture must be valid"),
            );
            let children = deferred_dispatch::materialize_deferred_create(
                &template,
                &dependencies,
                &bindings,
                &deferred_dispatch::DeferredIdentityInputs {
                    type_checks: session,
                    provider_configs: &[],
                    factories: &[],
                    schemas: &schemas,
                },
            )
            .expect("fixture child materializes");
            let [child] = children.as_slice() else {
                panic!("fixture must produce one child");
            };
            let mut unresolved_child = Resource::from_id(child.id.clone());
            unresolved_child.attributes = child.attributes.clone();
            unresolved_child.binding = child.binding.clone();
            unresolved_child.prefixes = child.prefixes.clone();

            (raw_template, bindings, schemas, unresolved_child)
        },
    )
}

#[test]
fn exported_plan_scheduler_edges_match_the_real_executor_scheduler() {
    fn origins(resources: &[Resource]) -> HashMap<ResolvedResourceId, UnresolvedResource> {
        resources
            .iter()
            .map(|resource| {
                (
                    ResolvedResourceId::new(resource.id.clone()),
                    UnresolvedResource::from_pre_resolve(resource.clone()),
                )
            })
            .collect()
    }

    fn assert_matches_executor(
        case: &str,
        effects: Vec<Effect>,
        unresolved: HashMap<ResolvedResourceId, UnresolvedResource>,
        expected: BTreeSet<(PlanSchedulerEndpoint, PlanSchedulerEndpoint)>,
    ) -> BTreeSet<(PlanSchedulerEndpoint, PlanSchedulerEndpoint)> {
        let borrowed: HashMap<_, _> = unresolved
            .iter()
            .map(|(id, resource)| (id.clone(), resource))
            .collect();
        let mut plan = Plan::new();
        for effect in effects {
            plan.add(effect);
        }
        plan.prepare_replacements(&COEXISTING_TEST_SCHEMAS).unwrap();
        let actual = build_plan_scheduler_dependency_edges(
            &plan
                .admit(&COEXISTING_TEST_SCHEMAS)
                .unwrap()
                .schedule(&Default::default()),
            &borrowed,
            &crate::effect::deps::ApplyGraphInputs::before_reads(),
        );

        assert_eq!(actual, expected, "scheduler-edge export drifted for {case}");
        actual
    }

    fn primary(effect_index: usize) -> PlanSchedulerEndpoint {
        PlanSchedulerEndpoint {
            effect_index,
            phase: PlanSchedulerPhase::Primary,
        }
    }

    fn teardown(effect_index: usize) -> PlanSchedulerEndpoint {
        PlanSchedulerEndpoint {
            effect_index,
            phase: PlanSchedulerPhase::DeferredReplaceTeardown,
        }
    }

    let a = make_resource("plain_a", &[]);
    let b = make_resource("plain_b", &["plain_a"]);
    let c = make_resource("plain_c", &["plain_b"]);
    let plain_origins = origins(&[a.clone(), b.clone(), c.clone()]);
    let mut plain_resources = resolved_fixture_resources(vec![a, b, c.clone()]);
    let resolved_a = plain_resources.remove(0);
    let resolved_b = plain_resources.remove(0);
    let resolved_c = plain_resources.remove(0);
    assert_matches_executor(
        "plain create/update/delete chain",
        vec![
            Effect::Create(resolved_a),
            Effect::Update {
                from: Box::new(State::existing(resolved_b.id.clone(), HashMap::new())),
                identifier: crate::effect::fixture_applied_identifier("plain-b"),
                to: resolved_b,
                changed_attributes: vec!["value".to_string()],
            },
            Effect::Delete {
                id: crate::resource::ResolvedResourceId::new(c.id.clone()),
                identifier: crate::effect::fixture_applied_identifier("plain-c"),
                generation: EffectGeneration::Current,
                directives: Directives::default(),
                binding: c.binding.clone(),
                dependencies: resolved_c.state_value_destroy_dependencies().clone().into(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            },
        ],
        plain_origins,
        BTreeSet::from([(primary(0), primary(1))]),
    );

    let mut replacement = make_resource("replacement", &[]);
    replacement.directives.create_before_destroy = true;
    assert_matches_executor(
        "replacement pair",
        vec![
            create_effect(replacement.clone()),
            Effect::Delete {
                id: crate::resource::ResolvedResourceId::new(replacement.id.clone()),
                identifier: crate::effect::fixture_applied_identifier("replacement-old"),
                generation: EffectGeneration::Current,
                directives: Directives::default(),
                binding: replacement.binding.clone(),
                dependencies: Default::default(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            },
        ],
        origins(std::slice::from_ref(&replacement)),
        BTreeSet::from([(primary(0), primary(1))]),
    );

    let cert = make_resource("cert", &[]);
    let deferred_replace_edges = assert_matches_executor(
        "DeferredReplace with absorbed deletes",
        vec![
            create_effect(cert.clone()),
            Effect::DeferredReplace(Box::new(crate::test_support::compiled_replace(
                NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                    generation: crate::effect::EffectGeneration::Current,
                    previous_attributes: Default::default(),
                    id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                        "test",
                        "validation_records[0]",
                    )),
                    identifier: crate::effect::fixture_applied_identifier("validation-old"),
                    directives: Directives::default(),
                    binding: Some(absolute_binding("validation_records[0]")),
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                }])
                .expect("fixture has one delete"),
                Box::new(validation_deferred_for_expression()),
            ))),
        ],
        origins(std::slice::from_ref(&cert)),
        BTreeSet::from([(primary(0), primary(1)), (primary(1), teardown(1))]),
    );
    assert!(
        deferred_replace_edges.contains(&(primary(1), teardown(1))),
        "DeferredReplace primary phase must precede its absorbed-delete teardown phase"
    );

    use crate::wait::predicate::{AttrPath, WaitPredicate};
    let wait_target = make_resource("wait_target", &[]);
    let mut wait_consumer = make_resource("wait_consumer", &["wait_ready"]);
    wait_consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("wait_ready"));
    let wait_origins = origins(&[wait_target.clone(), wait_consumer.clone()]);
    let mut wait_resources = resolved_fixture_resources_with_wait(
        vec![wait_target.clone(), wait_consumer],
        "wait_ready",
        "wait_target",
    );
    let resolved_wait_target = wait_resources.remove(0);
    let resolved_wait_consumer = wait_resources.remove(0);
    assert_matches_executor(
        "wait",
        vec![
            Effect::Create(resolved_wait_target),
            Effect::Wait {
                id: ResolvedResourceId::with_identity("__wait", "wait_ready"),
                target_id: managed_wait_target(wait_target.id.clone()),
                until: WaitPredicate::equals(
                    AttrPath::single("status"),
                    serde_json::from_value::<crate::wait::WaitRhs>(
                        serde_json::json!({"String": "'ready'"}),
                    )
                    .unwrap(),
                )
                .unwrap(),
                until_surface: "wait_target.status == ready".to_string(),
                timeout: std::time::Duration::from_secs(60),
                interval: std::time::Duration::from_secs(1),
                explicit_dependencies: Default::default(),
            },
            Effect::Create(resolved_wait_consumer),
        ],
        wait_origins,
        // The consumer also depends on the wait's target (carina#4705).
        BTreeSet::from([
            (primary(0), primary(1)),
            (primary(0), primary(2)),
            (primary(1), primary(2)),
        ]),
    );
}

// -----------------------------------------------------------------------
// Mock Provider
// -----------------------------------------------------------------------

struct MockProvider {
    create_results: Mutex<Vec<ProviderResult<crate::provider::CreateOutcome>>>,
    classified_create_results: Mutex<Vec<ClassifiedCreateFixture>>,
    resume_results: Mutex<Vec<ResumeFixture>>,
    delete_results: Mutex<Vec<ProviderResult<()>>>,
    update_results: Mutex<Vec<ProviderResult<crate::provider::UpdateOutcome>>>,
    read_results: Mutex<Vec<ProviderResult<State>>>,
    read_timings: Mutex<Vec<ReadTiming>>,
    /// Records calls in order: ("create"|"resend"|"delete"|"update"|"read", resource_id_string)
    call_log: Arc<Mutex<Vec<(String, String)>>>,
    /// Resources passed in to `create()` in call order — lets a test
    /// assert that the executor handed the provider a fully-resolved
    /// resource (no remaining `Value::Deferred(ResourceRef)` etc.).
    create_resources: Arc<Mutex<Vec<crate::resource::ProviderResource>>>,
    /// `UpdateRequest`s passed in to `update()` in call order — lets a
    /// test assert the patch carries re-normalized attribute values.
    update_requests: Arc<Mutex<Vec<UpdateRequest>>>,
    /// Data sources passed to `read_data_source()` in call order.
    data_source_reads: Arc<Mutex<Vec<crate::resource::ProviderDataSource>>>,
}

#[derive(Default)]
struct ReadTiming {
    provider_time: Duration,
    instance_wait: Duration,
}

impl ReadTiming {
    async fn elapse(self) {
        if !self.instance_wait.is_zero() {
            crate::provider_call_time::while_waiting_for_instance(tokio::time::sleep(
                self.instance_wait,
            ))
            .await;
        }
        if !self.provider_time.is_zero() {
            tokio::time::sleep(self.provider_time).await;
        }
    }
}

fn delete_schedule_chain() -> crate::plan::AdmittedPlan {
    let mut plan = Plan::new();
    for (name, dependency) in [
        ("leaf", Some("middle")),
        ("middle", Some("root")),
        ("root", None),
    ] {
        plan.add(Effect::Delete {
            id: ResolvedResourceId::with_identity("test.resource", name),
            identifier: fixture_applied_identifier(format!("{name}-provider-id")),
            generation: EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding(name)),
            dependencies: crate::resource::StateDestroyDependencies::from_test_dependencies(
                dependency.map(|name| ResolvedResourceId::with_identity("test.resource", name)),
            )
            .into(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
    }
    plan.admit(&crate::schema::SchemaRegistry::new()).unwrap()
}

#[tokio::test]
async fn scheduler_delete_marks_only_calls_completed_through_their_receipts() {
    let schemas = crate::schema::SchemaRegistry::new();
    let plan = delete_schedule_chain();
    let mut scheduler = DeleteScheduler::for_test(&plan, &[], &Default::default()).unwrap();
    let provider = MockProvider::new();
    provider.push_delete(Err(ProviderError::api_error("retry this delete")));
    provider.push_delete(Ok(()));
    provider.push_delete(Err(ProviderError::api_error("final delete failure")));
    let provider = crate::provider::ProviderBoundary::fixture(&provider);

    let Some(DeleteRelease::Ready(delete)) = scheduler.release(0).unwrap() else {
        panic!("leaf ready");
    };
    assert!(scheduler.settled_mark(&provider).is_none());
    let (result, completion) = delete.dispatch(&provider, &schemas).await;
    assert!(result.is_err());
    assert!(scheduler.settled_mark(&provider).is_none());
    scheduler.retry(completion).unwrap();
    assert!(
        scheduler.settled_mark(&provider).is_none(),
        "a pending retry has not completed its released delete"
    );

    let Some(DeleteRelease::Ready(delete)) = scheduler.release(0).unwrap() else {
        panic!("retry ready");
    };
    let (result, completion) = delete.dispatch(&provider, &schemas).await;
    result.unwrap();
    assert!(scheduler.settled_mark(&provider).is_none());
    scheduler.complete(completion).unwrap();
    let covered = scheduler.settled_mark(&provider).unwrap();
    assert_eq!(provider.mutation_log().unsaved().len(), 2);
    covered.confirm(&crate::state_document::StateWritten);
    assert!(provider.mutation_log().unsaved().is_empty());

    let Some(DeleteRelease::Ready(delete)) = scheduler.release(1).unwrap() else {
        panic!("middle ready");
    };
    let (result, completion) = delete.dispatch(&provider, &schemas).await;
    assert!(result.is_err());
    assert!(scheduler.settled_mark(&provider).is_none());
    covered.confirm(&crate::state_document::StateWritten);
    assert_eq!(provider.mutation_log().unsaved().len(), 1);
    scheduler.complete(completion).unwrap();
    scheduler
        .settled_mark(&provider)
        .expect("every released delete completed, including the failed attempt")
        .confirm(&crate::state_document::StateWritten);
    assert!(provider.mutation_log().unsaved().is_empty());
}

#[tokio::test]
async fn scheduler_delete_retry_keeps_ancestors_blocked() {
    let schemas = crate::schema::SchemaRegistry::new();
    let plan = delete_schedule_chain();
    let mut scheduler = DeleteScheduler::for_test(&plan, &[], &Default::default()).unwrap();
    let provider = MockProvider::new();
    provider.push_delete(Err(ProviderError::api_error("DependencyViolation")
        .with_retryability(crate::provider_text::Retryability::DependencyBlocked)));
    for _ in 0..3 {
        provider.push_delete(Ok(()));
    }

    let Some(DeleteRelease::Ready(delete)) = scheduler.release(0).unwrap() else {
        panic!("leaf ready")
    };
    let (result, completion) = delete
        .dispatch(
            &crate::provider::ProviderBoundary::fixture(&provider),
            &schemas,
        )
        .await;
    assert!(result.is_err());
    assert!(scheduler.release(1).unwrap().is_none());
    assert!(
        scheduler.release(0).unwrap().is_none(),
        "failed attempt awaits retry decision"
    );
    scheduler.retry(completion).unwrap();
    assert!(
        scheduler.release(1).unwrap().is_none(),
        "retry does not complete the leaf"
    );
    for index in 0..3 {
        let Some(DeleteRelease::Ready(delete)) = scheduler.release(index).unwrap() else {
            panic!("next delete ready")
        };
        let (result, completion) = delete
            .dispatch(
                &crate::provider::ProviderBoundary::fixture(&provider),
                &schemas,
            )
            .await;
        result.unwrap();
        scheduler.complete(completion).unwrap();
    }
    assert_eq!(
        provider.calls(),
        ["leaf", "leaf", "middle", "root"]
            .map(|name| ("delete".to_owned(), format!("test.resource.{name}")))
    );
}

#[tokio::test]
async fn scheduler_delete_failure_skips_ancestors_without_dispatch() {
    let schemas = crate::schema::SchemaRegistry::new();
    let plan = delete_schedule_chain();
    let mut scheduler = DeleteScheduler::for_test(&plan, &[], &Default::default()).unwrap();
    let provider = MockProvider::new();
    provider.push_delete(Err(ProviderError::api_error("delete failed")));
    let Some(DeleteRelease::Ready(delete)) = scheduler.release(0).unwrap() else {
        panic!("leaf ready")
    };
    let (result, completion) = delete
        .dispatch(
            &crate::provider::ProviderBoundary::fixture(&provider),
            &schemas,
        )
        .await;
    assert!(result.is_err());
    scheduler.complete(completion).unwrap();
    let releases = scheduler.release_ready(1..3, 2).unwrap();
    assert_eq!(
        releases.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
        [1, 2]
    );
    for (index, release) in releases {
        assert!(
            matches!(release, DeleteRelease::Blocked { dependency: 0 }),
            "retain the original failed descendant in skip diagnostics, including same-pass skips"
        );
        assert!(scheduler.release(index).unwrap().is_none());
    }
    assert_eq!(
        provider.calls(),
        vec![("delete".to_owned(), "test.resource.leaf".to_owned())]
    );
}

#[test]
fn delete_attempt_retains_exact_target_identifier_and_directives() {
    let id = ResourceId::with_provider_identity(
        "test",
        "resource",
        "logical-name",
        Some("alias".into()),
    );
    let identifier = fixture_applied_identifier("physical-id");
    let permit = delete_permit_for_test(
        id.clone(),
        identifier.clone(),
        Directives::default().with_force_delete(true),
    );
    let attempt =
        crate::provider::DeleteAttempt::new(permit, &crate::schema::SchemaRegistry::new());
    assert_eq!(attempt.id(), &id);
    assert_eq!(attempt.identifier(), &identifier);
    assert!(attempt.request().directives().force_delete());
}

#[tokio::test]
async fn scheduler_delete_rejects_foreign_completion_without_changing_readiness() {
    let schemas = crate::schema::SchemaRegistry::new();
    let plan = delete_schedule_chain();
    let mut first = DeleteScheduler::for_test(&plan, &[], &Default::default()).unwrap();
    let mut second = DeleteScheduler::for_test(&plan, &[], &Default::default()).unwrap();
    let provider = MockProvider::new();
    provider.push_delete(Err(ProviderError::api_error("first delete failed")));
    provider.push_delete(Ok(()));
    let Some(DeleteRelease::Ready(first_delete)) = first.release(0).unwrap() else {
        panic!("first leaf ready");
    };
    let Some(DeleteRelease::Ready(second_delete)) = second.release(0).unwrap() else {
        panic!("second leaf ready");
    };
    let (_, foreign) = first_delete
        .dispatch(
            &crate::provider::ProviderBoundary::fixture(&provider),
            &schemas,
        )
        .await;
    let (result, own) = second_delete
        .dispatch(
            &crate::provider::ProviderBoundary::fixture(&provider),
            &schemas,
        )
        .await;
    result.unwrap();
    assert!(matches!(
        second.complete(foreign),
        Err(DeleteScheduleError::ForeignCompletion)
    ));
    assert!(second.release(0).unwrap().is_none());
    assert!(second.release(1).unwrap().is_none());
    second.complete(own).unwrap();
    assert!(matches!(
        second.release(1).unwrap(),
        Some(DeleteRelease::Ready(_))
    ));
}

#[tokio::test]
async fn scheduler_delete_rejects_retry_of_successful_attempt() {
    let schemas = crate::schema::SchemaRegistry::new();
    let plan = delete_schedule_chain();
    let mut scheduler = DeleteScheduler::for_test(&plan, &[], &Default::default()).unwrap();
    let provider = MockProvider::new();
    provider.push_delete(Ok(()));
    let Some(DeleteRelease::Ready(delete)) = scheduler.release(0).unwrap() else {
        panic!("leaf ready");
    };
    let (result, completion) = delete
        .dispatch(
            &crate::provider::ProviderBoundary::fixture(&provider),
            &schemas,
        )
        .await;
    result.unwrap();
    assert!(matches!(
        scheduler.retry(completion),
        Err(DeleteScheduleError::RetrySucceeded { index: 0 })
    ));
    assert!(scheduler.release(0).unwrap().is_none());
    assert!(scheduler.release(1).unwrap().is_none());
}

#[test]
fn delete_scheduler_rejects_non_delete_effects() {
    let mut plan = Plan::new();
    plan.add(Effect::Remove {
        id: ResolvedResourceId::with_identity("test.resource", "removed"),
    });
    let plan = plan.admit(&crate::schema::SchemaRegistry::new()).unwrap();
    assert!(matches!(
        DeleteScheduler::for_test(&plan, &[], &Default::default()),
        Err(DeleteScheduleError::NonDelete { index: 0 })
    ));
}

enum ClassifiedCreateFixture {
    OutcomeUnknown,
    IdentifierReported,
    IdentifierReportedNotFound,
    IdentifierReportedReadFailed,
    InFlight,
}

enum ResumeFixture {
    Resent,
    Resumed,
    ScheduledResent,
    Partial,
    IdentifierReportedFound,
    IdentifierReportedNotFound,
    IdentifierReportedReadFailed,
    Preserved,
    NoResource,
    ResentInFlight,
    ResentInFlightWithInvalidSent,
}

impl MockProvider {
    fn new() -> Self {
        Self {
            create_results: Mutex::new(Vec::new()),
            classified_create_results: Mutex::new(Vec::new()),
            resume_results: Mutex::new(Vec::new()),
            delete_results: Mutex::new(Vec::new()),
            update_results: Mutex::new(Vec::new()),
            read_results: Mutex::new(Vec::new()),
            read_timings: Mutex::new(Vec::new()),
            call_log: Arc::new(Mutex::new(Vec::new())),
            create_resources: Arc::new(Mutex::new(Vec::new())),
            update_requests: Arc::new(Mutex::new(Vec::new())),
            data_source_reads: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn push_create(&self, result: ProviderResult<State>) {
        self.create_results
            .lock()
            .unwrap()
            .push(result.map(|state| {
                crate::provider::CreateOutcome::fixture_success(applied_state_for_test(state))
            }));
    }

    fn push_create_outcome(&self, result: ProviderResult<crate::provider::CreateOutcome>) {
        self.create_results.lock().unwrap().push(result);
    }

    fn push_classified_create(&self, result: ClassifiedCreateFixture) {
        self.classified_create_results.lock().unwrap().push(result);
    }

    fn push_resume(&self, result: ResumeFixture) {
        self.resume_results.lock().unwrap().push(result);
    }

    fn push_delete(&self, result: ProviderResult<()>) {
        self.delete_results.lock().unwrap().push(result);
    }

    fn push_update(&self, result: ProviderResult<State>) {
        self.update_results.lock().unwrap().push(
            result.map(|state| {
                crate::provider::UpdateOutcome::success(applied_state_for_test(state))
            }),
        );
    }

    fn push_read(&self, result: ProviderResult<State>) {
        self.read_results.lock().unwrap().push(result);
    }

    fn push_read_timing(&self, provider_time: Duration, instance_wait: Duration) {
        self.read_timings.lock().unwrap().push(ReadTiming {
            provider_time,
            instance_wait,
        });
    }

    fn next_read_timing(&self) -> ReadTiming {
        let mut timings = self.read_timings.lock().unwrap();
        if timings.is_empty() {
            ReadTiming::default()
        } else {
            timings.remove(0)
        }
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.call_log.lock().unwrap().clone()
    }

    fn captured_create_resources(&self) -> Vec<crate::resource::ProviderResource> {
        self.create_resources.lock().unwrap().clone()
    }

    fn captured_update_requests(&self) -> Vec<UpdateRequest> {
        self.update_requests.lock().unwrap().clone()
    }

    fn captured_data_source_reads(&self) -> Vec<crate::resource::ProviderDataSource> {
        self.data_source_reads.lock().unwrap().clone()
    }
}

fn applied_state_for_test(state: State) -> AppliedState {
    assert!(
        state.exists,
        "mutation fixtures must describe an existing resource"
    );
    let identifier = state
        .identifier
        .expect("mutation fixtures must carry a provider identifier");
    AppliedState::from_snapshot_parts(
        state.id,
        AppliedIdentifier::new(identifier).expect("mutation fixture identifier must be non-empty"),
        state.attributes,
    )
}

impl Provider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }

    fn read(
        &self,
        id: &ResourceId,
        identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        let id_str = id.to_string();
        self.call_log
            .lock()
            .unwrap()
            .push(("read".to_string(), id_str));
        let result = self.read_results.lock().unwrap().remove(0);
        let identifier = identifier.clone();
        let timing = self.next_read_timing();
        Box::pin(async move {
            timing.elapse().await;
            result.map(|state| fixture_read_outcome_for_identifier(state, &identifier))
        })
    }

    fn read_data_source(
        &self,
        resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        self.data_source_reads
            .lock()
            .unwrap()
            .push(resource.as_data_source().clone());
        self.call_log
            .lock()
            .unwrap()
            .push(("read".to_string(), resource.id.to_string()));
        let result = self.read_results.lock().unwrap().remove(0);
        let timing = self.next_read_timing();
        Box::pin(async move {
            timing.elapse().await;
            result.map(crate::test_support::available_state)
        })
    }

    fn create(
        &self,
        id: &ResourceId,
        request: CreateRequest,
        attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        let id_str = id.to_string();
        self.call_log
            .lock()
            .unwrap()
            .push(("create".to_string(), id_str));
        self.create_resources
            .lock()
            .unwrap()
            .push(request.resource().as_resource().clone());
        let classified = {
            let mut results = self.classified_create_results.lock().unwrap();
            (!results.is_empty()).then(|| results.remove(0))
        };
        if let Some(classified) = classified {
            let id = id.clone();
            return Box::pin(async move {
                match classified {
                    ClassifiedCreateFixture::OutcomeUnknown => Err(attempt.outcome_unknown(
                        crate::provider::EgressSent::for_test(),
                        ProviderError::internal("create outcome is unknown"),
                    )),
                    ClassifiedCreateFixture::IdentifierReported => {
                        let identifier = AppliedIdentifier::new("created-id")
                            .expect("fixture identifier is non-empty");
                        let observed = AppliedState::from_identifier(
                            id.clone(),
                            identifier.clone(),
                            HashMap::from([(
                                "id".to_string(),
                                Value::Concrete(ConcreteValue::String("created-id".into())),
                            )]),
                        );
                        Err(attempt
                            .issued(identifier, crate::provider::Sent::AllRequestAttributes)
                            .identifier_reported(
                                crate::provider::Observation::Read(ReadOutcome::found(observed)),
                                ProviderError::api_error("post-create fixture failed"),
                            ))
                    }
                    ClassifiedCreateFixture::IdentifierReportedNotFound => {
                        let identifier = AppliedIdentifier::new("created-id")
                            .expect("fixture identifier is non-empty");
                        Err(attempt
                            .issued(identifier, crate::provider::Sent::AllRequestAttributes)
                            .identifier_reported(
                                crate::provider::Observation::Read(ReadOutcome::not_found(id)),
                                ProviderError::api_error("post-create fixture failed"),
                            ))
                    }
                    ClassifiedCreateFixture::IdentifierReportedReadFailed => {
                        let identifier = AppliedIdentifier::new("created-id")
                            .expect("fixture identifier is non-empty");
                        Err(attempt
                            .issued(identifier, crate::provider::Sent::AllRequestAttributes)
                            .identifier_reported(
                                crate::provider::Observation::ReadFailed(ProviderError::api_error(
                                    "read-back access denied",
                                )),
                                ProviderError::api_error("post-create fixture failed"),
                            ))
                    }
                    ClassifiedCreateFixture::InFlight => {
                        let pending = attempt.pending(
                            crate::provider::PendingToken::new("fixture-create-token"),
                            crate::provider::Sent::AllRequestAttributes,
                            1,
                        );
                        Err(crate::provider::InFlightCreate::from_pending(pending)
                            .into_create_failure(ProviderError::timeout(
                                "create fixture remains in flight",
                            )))
                    }
                }
            });
        }
        let result = self.create_results.lock().unwrap().remove(0);
        Box::pin(async move { result.map_err(|error| attempt.not_created(error)) })
    }

    fn resume_create(
        &self,
        request: crate::provider::ResumeCreateRequest,
    ) -> BoxFuture<'_, Result<crate::provider::ResumeOutcome, crate::provider::ResumeFailure>> {
        let call_log = Arc::clone(&self.call_log);
        let create_resources = Arc::clone(&self.create_resources);
        let result = {
            let mut results = self.resume_results.lock().unwrap();
            (!results.is_empty()).then(|| results.remove(0))
        };
        Box::pin(async move {
            let valid_pending_sent = matches!(result, Some(ResumeFixture::ResentInFlight));
            match result.expect("unexpected resume_create") {
                ResumeFixture::Resent => {
                    let id = request.id().clone();
                    let (resume, create) = request.into_parts();
                    let crate::provider::Resume::Unissued(attempt) = resume else {
                        return Err(resume.preserve(ProviderError::internal(
                            "resent fixture requires an unissued continuation",
                        )));
                    };
                    call_log
                        .lock()
                        .unwrap()
                        .push(("create".into(), id.to_string()));
                    create_resources
                        .lock()
                        .unwrap()
                        .push(create.resource().as_resource().clone());
                    Ok(attempt
                        .resend()
                        .issued(
                            AppliedIdentifier::new("resent-id").unwrap(),
                            crate::provider::Sent::AllRequestAttributes,
                        )
                        .succeeded(create.resource().as_resource().resolved_attributes()))
                }
                ResumeFixture::ScheduledResent => {
                    let (resume, _) = request.into_parts();
                    let crate::provider::Resume::Unissued(attempt) = resume else {
                        panic!("resend fixture requires an identifier-less continuation");
                    };
                    self.call_log
                        .lock()
                        .unwrap()
                        .push(("resend".into(), attempt.id().to_string()));
                    Ok(attempt
                        .resend()
                        .issued(
                            AppliedIdentifier::new("resent-id").unwrap(),
                            crate::provider::Sent::AllRequestAttributes,
                        )
                        .succeeded(HashMap::new()))
                }
                ResumeFixture::Resumed => {
                    let (resume, _create_request) = request.into_parts();
                    let crate::provider::Resume::Issued(resumed) = resume else {
                        return Err(resume.preserve(ProviderError::internal(
                            "resumed fixture requires an issued continuation",
                        )));
                    };
                    let id = resumed.id().clone();
                    let identifier = resumed.identifier().clone();
                    let identifier_value = identifier.as_str().into();
                    let observed = AppliedState::from_identifier(
                        id,
                        identifier,
                        HashMap::from([(
                            "id".to_string(),
                            Value::Concrete(ConcreteValue::String(identifier_value)),
                        )]),
                    );
                    Ok(resumed.completed(observed))
                }
                ResumeFixture::Partial => {
                    let (resume, _create_request) = request.into_parts();
                    let crate::provider::Resume::Issued(resumed) = resume else {
                        return Err(resume.preserve(ProviderError::internal(
                            "partial fixture requires an issued continuation",
                        )));
                    };
                    let identifier = resumed.identifier().as_str().to_string();
                    Ok(resumed.partial(
                        HashMap::from([(
                            "id".to_string(),
                            crate::resource::Value::Concrete(
                                crate::resource::ConcreteValue::String(identifier.into()),
                            ),
                        )]),
                        crate::provider::PartialReadDiagnostic::new(
                            crate::provider_text::ProviderDiagnostic::message(
                                "resumed read-back is incomplete".into(),
                            ),
                            (vec!["computed".into()])
                                .try_into()
                                .expect("nonempty partial attributes"),
                        ),
                    ))
                }
                ResumeFixture::IdentifierReportedFound => {
                    let (resume, _create_request) = request.into_parts();
                    let crate::provider::Resume::Issued(resumed) = resume else {
                        return Err(resume.preserve(ProviderError::internal(
                            "identifier-reported-found fixture requires an issued continuation",
                        )));
                    };
                    let id = resumed.id().clone();
                    let identifier = resumed.identifier().clone();
                    let observed = AppliedState::from_identifier(
                        id,
                        identifier,
                        HashMap::from([(
                            "id".to_string(),
                            Value::Concrete(ConcreteValue::String("created-id".into())),
                        )]),
                    );
                    Err(resumed.identifier_reported(
                        crate::provider::Observation::Read(ReadOutcome::found(observed)),
                        ProviderError::api_error("resumed create fixture failed"),
                    ))
                }
                ResumeFixture::IdentifierReportedNotFound => {
                    let (resume, _create_request) = request.into_parts();
                    let crate::provider::Resume::Issued(resumed) = resume else {
                        return Err(resume.preserve(ProviderError::internal(
                            "identifier-reported-not-found fixture requires an issued continuation",
                        )));
                    };
                    let id = resumed.id().clone();
                    Err(resumed.identifier_reported(
                        crate::provider::Observation::Read(ReadOutcome::not_found(id)),
                        ProviderError::api_error("resumed create fixture failed"),
                    ))
                }
                ResumeFixture::IdentifierReportedReadFailed => {
                    let (resume, _create_request) = request.into_parts();
                    let crate::provider::Resume::Issued(resumed) = resume else {
                        return Err(resume.preserve(ProviderError::internal(
                            "identifier-reported-read-failed fixture requires an issued continuation",
                        )));
                    };
                    Err(resumed.identifier_reported(
                        crate::provider::Observation::ReadFailed(ProviderError::api_error(
                            "resumed read-back access denied",
                        )),
                        ProviderError::api_error("resumed create fixture failed"),
                    ))
                }
                ResumeFixture::Preserved => {
                    let (resume, _create_request) = request.into_parts();
                    Err(resume.preserve(ProviderError::api_error(
                        "resume window has passed; later applies will not resume it",
                    )))
                }
                ResumeFixture::NoResource => {
                    let (resume, _create_request) = request.into_parts();
                    Err(resume.no_resource(ProviderError::not_found("recorded create ended")))
                }
                ResumeFixture::ResentInFlight | ResumeFixture::ResentInFlightWithInvalidSent => {
                    let sent = if valid_pending_sent {
                        crate::provider::Sent::AllRequestAttributes
                    } else {
                        crate::provider::Sent::only(["outside_request"])
                    };
                    let (resume, _create_request) = request.into_parts();
                    let attempt = match resume {
                        crate::provider::Resume::Unissued(attempt) => attempt.resend(),
                        crate::provider::Resume::Issued(resumed) => {
                            return Err(resumed.preserve(ProviderError::internal(
                                "invalid-sent fixture requires an unissued continuation",
                            )));
                        }
                    };
                    let pending = attempt.pending(
                        crate::provider::PendingToken::new("resent-token"),
                        sent,
                        1,
                    );
                    Err(pending.preserve(ProviderError::timeout("resent create is pending")))
                }
            }
        })
    }

    fn update(
        &self,
        id: &ResourceId,
        _identifier: &crate::provider::AppliedIdentifier,
        request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        let id_str = id.to_string();
        self.call_log
            .lock()
            .unwrap()
            .push(("update".to_string(), id_str));
        self.update_requests.lock().unwrap().push(request);
        let result = self.update_results.lock().unwrap().remove(0);
        Box::pin(async move { result })
    }

    fn delete(&self, attempt: crate::provider::DeleteAttempt) -> BoxFuture<'_, ProviderResult<()>> {
        let id = attempt.id();
        let id_str = id.to_string();
        self.call_log
            .lock()
            .unwrap()
            .push(("delete".to_string(), id_str));
        let result = self.delete_results.lock().unwrap().remove(0);
        Box::pin(async move { result })
    }
}

fn call_position(calls: &[(String, String)], op: &str, id: &str) -> usize {
    calls
        .iter()
        .position(|(call_op, call_id)| call_op == op && call_id == id)
        .unwrap_or_else(|| panic!("expected {op} call for {id}; calls: {calls:?}"))
}

// -----------------------------------------------------------------------
// Mock Observer
// -----------------------------------------------------------------------

struct MockObserver {
    events: Mutex<Vec<String>>,
}

fn format_execution_event(event: &ExecutionEvent<'_>) -> String {
    match event {
        ExecutionEvent::Waiting {
            effect,
            pending_dependencies,
        } => {
            format!(
                "waiting:{}:[{}]",
                effect.resource_id(),
                pending_dependencies.join(",")
            )
        }
        ExecutionEvent::ImportReading { id, identifier } => {
            format!("import_reading:{id}:{identifier}")
        }
        ExecutionEvent::EffectStarted { effect, start: _ } => {
            format!("started:{}", effect.resource_id())
        }
        ExecutionEvent::EffectInterrupted { effect, progress } => {
            format!(
                "interrupted:{}:{}/{}",
                effect.resource_id(),
                progress.completed(),
                progress.total()
            )
        }
        ExecutionEvent::EffectSucceeded { effect, .. } => {
            format!("succeeded:{}", effect.resource_id())
        }
        ExecutionEvent::EffectPartiallySucceeded { effect, .. } => {
            format!("partial:{}", effect.resource_id())
        }
        ExecutionEvent::EffectFailed {
            effect, failure, ..
        } => {
            format!("failed:{}:{}", effect.resource_id(), failure)
        }
        ExecutionEvent::EffectSkipped { effect, reason, .. } => {
            format!("skipped:{}:{}", effect.resource_id(), reason)
        }
        ExecutionEvent::WaitPolling {
            effect: _,
            observation,
            elapsed: _,
        } => {
            format!(
                "wait_polling:{}:{}",
                observation.binding(),
                observation.target_id()
            )
        }
        ExecutionEvent::CascadeUpdateSucceeded { id } => {
            format!("cascade_ok:{}", id)
        }
        ExecutionEvent::CascadeUpdateFailed { id, error } => {
            format!("cascade_fail:{}:{}", id, error)
        }
        ExecutionEvent::RefreshStarted => "refresh_started".to_string(),
        ExecutionEvent::RefreshSucceeded { id } => {
            format!("refresh_ok:{}", id)
        }
        ExecutionEvent::RefreshFailed { id, error } => {
            format!("refresh_fail:{}:{}", id, error)
        }
        ExecutionEvent::ModuleConstraintFailed { failure } => {
            format!("module_constraint_failed:{failure}")
        }
    }
}

impl MockObserver {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

fn effect_failure_event<'a>(events: &'a [String], id: &ResourceId) -> &'a str {
    let prefix = format!("failed:{id}:");
    events
        .iter()
        .find(|event| event.starts_with(&prefix))
        .unwrap_or_else(|| panic!("missing EffectFailed event for {id}: {events:?}"))
}

impl ExecutionObserver for MockObserver {
    fn on_event(&self, event: &ExecutionEvent) {
        self.events
            .lock()
            .unwrap()
            .push(format_execution_event(event));
    }
}

fn completed_result(outcome: ExecutionOutcome) -> ExecutionResult {
    match outcome {
        ExecutionOutcome::Completed(result) => result.into_result_for_test(),
        ExecutionOutcome::Cancelled(result) => panic!(
            "uncancelled execution returned Cancelled: success={}, failure={}, skip={}",
            result.result().success_count,
            result.result().failure_count(),
            result.result().skip_count
        ),
    }
}

fn resource_with_attr(value: Value) -> Resource {
    let mut resource = Resource::new("test", "resolved-resource-test");
    resource.set_attr("attr", value);
    resource
}

#[test]
fn resolved_resource_constructor_rejects_resource_ref() {
    let value = Value::Deferred(DeferredValue::ResourceRef {
        path: AccessPath::root("cert", "domain_validation_options"),
    });

    let err = basic::resolved_resource(resource_with_attr(value))
        .expect_err("resource refs must not construct a ResolvedResource");

    assert!(
        matches!(err, SerializationError::UnresolvedResourceRef { .. }),
        "expected UnresolvedResourceRef, got {err:?}"
    );
}

#[test]
fn resolved_resource_constructor_rejects_nested_deferred() {
    let mut map = indexmap::IndexMap::new();
    map.insert(
        "secret".to_string(),
        Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Deferred(
                DeferredValue::ResourceRef {
                    path: AccessPath::root("cert", "domain_validation_options"),
                },
            )),
        )),
    );
    let nested = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
        ConcreteValue::Map(map),
    )]));

    let err = basic::resolved_resource(resource_with_attr(nested))
        .expect_err("nested deferred values must not construct a ResolvedResource");

    assert!(
        matches!(
            err,
            SerializationError::InsideSecret {
                kind: crate::value::SecretSerializationErrorKind::UnresolvedResourceRef,
            }
        ),
        "expected protected UnresolvedResourceRef, got {err:?}"
    );
    for rendered in [err.to_string(), format!("{err:?}")] {
        assert!(!rendered.contains("cert"), "{rendered}");
        assert!(
            !rendered.contains("domain_validation_options"),
            "{rendered}"
        );
    }
}

// -----------------------------------------------------------------------
// Mock Normalizer
// -----------------------------------------------------------------------

/// Rewrites any string `"raw_dsl"` to `"CANONICAL"`, recursing into
/// Map / List containers. Models a real provider normalizer that
/// canonicalizes a DSL spelling nested under a struct field (the
/// aws#315 IAM-policy `version`/`effect` shape). Used to prove the
/// apply path re-runs `normalize_desired` after reference
/// re-resolution (carina#3060).
struct CanonicalizingNormalizer;

fn canonicalize_value(v: &Value) -> Option<Value> {
    match v {
        Value::Concrete(ConcreteValue::String(s)) if s == "raw_dsl" => {
            Some(crate::resource::Value::Concrete(
                crate::resource::ConcreteValue::String("CANONICAL".into()),
            ))
        }
        crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(m)) => {
            let mut out = m.clone();
            let mut changed = false;
            for (k, val) in m {
                if let Some(nv) = canonicalize_value(val) {
                    out.insert(k.clone(), nv);
                    changed = true;
                }
            }
            changed.then_some(Value::Concrete(ConcreteValue::Map(out)))
        }
        crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(items)) => {
            let mut out = items.clone();
            let mut changed = false;
            for (i, item) in items.iter().enumerate() {
                if let Some(nv) = canonicalize_value(item) {
                    out[i] = nv;
                    changed = true;
                }
            }
            changed.then_some(Value::Concrete(ConcreteValue::List(out)))
        }
        _ => None,
    }
}

impl crate::provider::ProviderNormalizer for CanonicalizingNormalizer {
    fn normalize_desired<'a>(
        &'a self,
        resources: &'a mut [crate::resource::ProviderResource],
    ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
        Box::pin(async move {
            for r in resources.iter_mut() {
                let keys: Vec<String> = r.attributes.keys().cloned().collect();
                for k in keys {
                    if let Some(v) = r.get_attr(&k)
                        && let Some(nv) = canonicalize_value(v)
                    {
                        r.set_attr(k, nv);
                    }
                }
            }
            Ok(())
        })
    }

    fn normalize_state<'a>(
        &'a self,
        _current_states: &'a mut crate::provider::StateTransformMap,
    ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
        crate::provider::ready_noop()
    }

    fn hydrate_read_state<'a>(
        &'a self,
        _current_states: &'a mut crate::provider::StateTransformMap,
        _saved_attrs: &'a crate::provider::SavedAttrs,
    ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
        crate::provider::ready_noop()
    }
}

struct SecretListToScalarNormalizer;

impl crate::provider::ProviderNormalizer for SecretListToScalarNormalizer {
    fn normalize_desired<'a>(
        &'a self,
        resources: &'a mut [crate::resource::ProviderResource],
    ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
        Box::pin(async move {
            for resource in resources {
                if let Some(crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(
                    items,
                ))) = resource.get_attr("master_password")
                    && let Some(crate::resource::Value::Concrete(
                        crate::resource::ConcreteValue::String(first),
                    )) = items.first()
                {
                    resource.set_attr(
                        "master_password",
                        Value::Concrete(ConcreteValue::String(first.clone())),
                    );
                }
            }
            Ok(())
        })
    }

    fn normalize_state<'a>(
        &'a self,
        _current_states: &'a mut crate::provider::StateTransformMap,
    ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
        crate::provider::ready_noop()
    }

    fn hydrate_read_state<'a>(
        &'a self,
        _current_states: &'a mut crate::provider::StateTransformMap,
        _saved_attrs: &'a crate::provider::SavedAttrs,
    ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
        crate::provider::ready_noop()
    }
}

// -----------------------------------------------------------------------
// Mock ProviderFactory + shared test fixtures
// -----------------------------------------------------------------------

use crate::provider::ProviderFactory;
use crate::schema::SchemaRegistry;
use std::sync::LazyLock;

/// Minimal matching schema registry shared by tests that don't exercise the
/// canonicalize stage. `'static` so it can back `&` in `ExecutionInput`.
static TEST_SCHEMAS: LazyLock<SchemaRegistry> = LazyLock::new(|| {
    let mut registry = SchemaRegistry::new();
    registry.insert(
        "",
        (PatternResourceSchema::new("test").attribute(
            PatternAttributeSchema::optional("computed", PatternAttributeType::string()).build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    registry.insert(
        "test",
        PatternResourceSchema::new("Lookup")
            .as_data_source()
            .validate()
            .unwrap(),
    );
    registry
});

static DEFAULT_TAG_SCHEMAS: LazyLock<SchemaRegistry> = LazyLock::new(|| {
    let mut registry = SchemaRegistry::new();
    registry.insert(
        "test",
        (PatternResourceSchema::new("test").attribute(
            PatternAttributeSchema::optional(
                "tags",
                PatternAttributeType::map(PatternAttributeType::string()),
            )
            .build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    registry.insert(
        "test",
        PatternResourceSchema::new("test")
            .as_data_source()
            .validate()
            .unwrap(),
    );
    registry
});

/// Registry whose `test`-provider `sg` resource declares `subject` as
/// `Union[String, list(String)]` (the `string_or_list_of_strings`
/// shape), so the apply-path canonicalize stage (#2481/#2511) has a
/// schema to act on. carina#3063: this stage is plan pipeline stage 1
/// and must also be re-applied at apply time.
static CANON_SCHEMAS: LazyLock<SchemaRegistry> = LazyLock::new(|| {
    let mut reg = SchemaRegistry::new();
    let schema = PatternResourceSchema::new("sg").attribute(
        PatternAttributeSchema::optional(
            "subject",
            PatternAttributeType::union(vec![
                PatternAttributeType::string(),
                PatternAttributeType::list(PatternAttributeType::string()),
            ]),
        )
        .build(),
    );
    reg.insert(
        "test",
        schema.validate().expect("schema fixture must be valid"),
    );
    reg
});

static AUGMENT_COMPARISON_SCHEMAS: LazyLock<SchemaRegistry> = LazyLock::new(|| {
    use crate::schema::enum_identity;

    let mut reg = SchemaRegistry::new();
    let schema = PatternResourceSchema::new("a")
        .attribute(
            PatternAttributeSchema::optional("description", PatternAttributeType::string()).build(),
        )
        .attribute(PatternAttributeSchema::optional("size", PatternAttributeType::float()).build())
        .attribute(
            PatternAttributeSchema::optional(
                "items",
                PatternAttributeType::list(PatternAttributeType::string()),
            )
            .build(),
        )
        .attribute(
            PatternAttributeSchema::optional(
                "options",
                PatternAttributeType::struct_(
                    "Options",
                    vec![
                        PatternStructField::optional("enabled", PatternAttributeType::bool())
                            .build(),
                        PatternStructField::optional("label", PatternAttributeType::string())
                            .build(),
                    ],
                ),
            )
            .build(),
        )
        .attribute(
            PatternAttributeSchema::optional(
                "mode",
                PatternAttributeType::enum_(
                    enum_identity("Mode", Some("test")),
                    Some(vec!["AES256".to_string(), "aws:kms".to_string()]),
                    Vec::new(),
                    Some(crate::schema::legacy_validator(|_| Ok(()))),
                    None,
                ),
            )
            .build(),
        )
        .attribute(
            PatternAttributeSchema::optional("write_only_token", PatternAttributeType::string())
                .write_only()
                .build(),
        )
        .attribute(
            PatternAttributeSchema::optional(
                "create_only_write_only_token",
                PatternAttributeType::string(),
            )
            .write_only()
            .create_only()
            .build(),
        )
        .attribute(
            PatternAttributeSchema::optional(
                "master_password",
                PatternAttributeType::union(vec![
                    PatternAttributeType::string(),
                    PatternAttributeType::list(PatternAttributeType::string()),
                ]),
            )
            .build(),
        );
    reg.insert(
        "test",
        schema.validate().expect("schema fixture must be valid"),
    );
    reg
});

/// Factory with a modern enum schema. Schema resolution retains the
/// `CanonicalEnum("all")` API spelling without a provider-owned alias table.
struct AliasFactory;

fn alias_resource_schema<R: crate::schema::PatternForm>() -> crate::schema::PatternResourceSchema<R>
{
    use crate::schema::enum_identity;

    PatternResourceSchema::new("sg").attribute(
        PatternAttributeSchema::optional(
            "ip_protocol",
            PatternAttributeType::enum_(
                enum_identity("IpProtocol", Some("test.ec2.SecurityGroup")),
                Some(vec!["all".to_string(), "tcp".to_string()]),
                Vec::new(),
                None,
                None,
            ),
        )
        .build(),
    )
}

static ALIAS_SCHEMAS: LazyLock<SchemaRegistry> = LazyLock::new(|| {
    let mut registry = SchemaRegistry::new();
    registry.insert(
        "test",
        (alias_resource_schema())
            .validate()
            .expect("schema fixture must be valid"),
    );
    registry
});

impl ProviderFactory for AliasFactory {
    fn name(&self) -> &str {
        "test"
    }
    fn display_name(&self) -> &str {
        "Test"
    }

    fn validate_config(
        &self,
        _attributes: &crate::provider::CanonicalProviderConfigAttributes,
        _session: &crate::provider::ProviderValidationInputs,
    ) -> crate::provider::ProviderResult<()> {
        Ok(())
    }
    fn create_provider(
        &self,
        _config: &crate::provider::ProviderSession,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UnboundProvider>> {
        unreachable!("test factory does not create providers")
    }
    fn schema_witness(&self) -> crate::schema::ValidatedProviderSchemaWitness {
        crate::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<crate::schema::ValidatedResourceSchema> {
        vec![
            alias_resource_schema()
                .validate()
                .expect("alias schema must be valid"),
        ]
    }
}

// -----------------------------------------------------------------------
// Helper functions
// -----------------------------------------------------------------------

fn make_resource(binding: &str, deps: &[&str]) -> Resource {
    let mut r = Resource::new(
        "test",
        crate::resource::ResourceIdentity::try_from(binding.to_string()).unwrap(),
    );
    r.binding = Some(absolute_binding(binding));
    for dep in deps {
        r.set_attr(
            format!("ref_{}", dep),
            Value::root_resource_ref(dep.to_string(), "id".to_string(), vec![]),
        );
    }
    // Save dependency bindings as metadata (normally done by resolver)
    if !deps.is_empty() {
        r.dependencies.value_bindings = deps.iter().map(|dep| absolute_binding(dep)).collect();
    }
    r
}

fn ok_state(id: &ResourceId) -> State {
    // The `id` attribute mirrors what a real provider's read-back
    // publishes after Create — without it, dependents created via
    // `make_resource(name, &["dep"])` (which writes `ref_dep =
    // ResourceRef(dep, "id")`) cannot resolve their references and
    // post-#3032 the executor rejects them at the apply seam.
    let mut attrs = HashMap::new();
    attrs.insert(
        "id".to_string(),
        Value::Concrete(ConcreteValue::String("id-123".into())),
    );
    State::existing(id.clone(), crate::test_support::snapshot_attributes(attrs))
        .with_identifier("id-123")
}

fn empty_execution_result() -> ExecutionResult {
    ExecutionResult::empty()
}

#[test]
fn carried_metadata_require_dispatch_evidence_and_map_retained_addresses() {
    use crate::resource::{StateDependencyKind as Kind, StateDestroyDependencies};
    let id = |name: &'static str| {
        ResolvedResourceId::with_provider_identity("mock", "test.resource", name, None)
    };
    let (a, b, n, d, old_d) = (id("a"), id("b"), id("n"), id("d"), id("old_d"));
    let recorded = StateDestroyDependencies::from_graph_projection([a.clone()], Kind::NotRecorded);
    let desired = StateDestroyDependencies::from_graph_projection([n.clone()], Kind::Value);
    let desired_prefixes = BTreeMap::from([("name".into(), "q-".into())]);
    let evidenced_prefixes = BTreeMap::from([("name".into(), "q-observed-".into())]);
    for mutation in [false, true] {
        for sent in [false, true] {
            let mut result = empty_execution_result();
            let mut plan = Plan::new();
            for (from, to) in [(&a, &b), (&old_d, &d)] {
                plan.add(Effect::Move(crate::effect::MoveEdge::for_test(
                    from.clone(),
                    to.clone(),
                    None,
                )));
            }
            let state = State::existing(d.as_inner().clone(), []).with_identifier("d-id");
            result.applied_states.insert(
                d.as_inner().clone(),
                Applied::Moved {
                    state: state.clone(),
                    from: old_d.clone(),
                },
            );
            if mutation {
                plan.add(Effect::Update {
                    from: Box::new(state),
                    identifier: fixture_applied_identifier("d-id"),
                    to: ResolvedResource::from_id(d.clone()),
                    changed_attributes: vec!["comment".into()],
                });
            }
            if sent {
                result.sent_updates.insert(d.as_inner().clone());
            }
            let evidence = result.carried_metadata(&plan, d.as_inner());
            let values = evidence.value_dependencies(&recorded, &desired);
            let explicit =
                evidence.explicit_dependencies(&recorded.to_persisted(), &desired.to_persisted());
            assert_eq!(values.contains(&b), mutation);
            assert_eq!(values.contains(&n), !mutation || sent);
            assert!(!values.contains(&a));
            assert_eq!(values.to_persisted(), explicit);
            assert_eq!(
                evidence.prefixes(&desired_prefixes, &evidenced_prefixes),
                if !mutation {
                    desired_prefixes.clone()
                } else {
                    evidenced_prefixes.clone()
                }
            );
        }
    }
}

#[test]
fn carried_metadata_keep_recorded_edges_for_deferred_child_moves() {
    use crate::resource::{StateDependencyKind as Kind, StateDestroyDependencies};

    let child = ResolvedResourceId::with_identity("test", "validation_records[0]");
    let mut payload =
        crate::test_support::compiled_loop(Box::new(validation_deferred_for_expression()));
    payload.takeovers.push(crate::effect::DeferredChildOp::Move(
        crate::effect::MoveEdge::for_test(
            ResolvedResourceId::with_identity("test", "old"),
            child.clone(),
            None,
        ),
    ));
    let mut plan = Plan::new();
    plan.add(Effect::DeferredCreate(payload));
    let recorded = StateDestroyDependencies::from_graph_projection(
        [ResolvedResourceId::with_identity("test", "a")],
        Kind::Value,
    );
    let desired = StateDestroyDependencies::from_graph_projection(
        [ResolvedResourceId::with_identity("test", "n")],
        Kind::Value,
    );
    for sent in [false, true] {
        let mut result = empty_execution_result();
        if sent {
            result.sent_updates.insert(child.as_inner().clone());
        }
        let evidence = result.carried_metadata(&plan, child.as_inner());
        let mut expected = recorded.clone();
        if sent {
            expected.extend_projected(&desired);
        }
        assert_eq!(evidence.value_dependencies(&recorded, &desired), expected);
        assert_eq!(
            evidence.explicit_dependencies(&recorded.to_persisted(), &desired.to_persisted()),
            expected.to_persisted()
        );
    }
}

#[test]
fn carried_metadata_keep_recorded_addresses_when_move_mapping_is_invalid() {
    use crate::resource::{StateDependencyKind as Kind, StateDestroyDependencies};

    let old = ResolvedResourceId::with_provider_identity("mock", "test.resource", "old", None);
    let desired_target =
        ResolvedResourceId::with_provider_identity("mock", "test.resource", "desired", None);
    let recorded =
        StateDestroyDependencies::from_graph_projection([old.clone()], Kind::NotRecorded);
    let desired = StateDestroyDependencies::from_graph_projection([desired_target], Kind::Value);
    for policy in [CarriedPolicy::NotSent, CarriedPolicy::SentUpdate] {
        let dependencies = CarriedMetadata {
            policy,
            projection: [crate::effect::MoveEdge::for_test(
                old.clone(),
                ResolvedResourceId::with_provider_identity("", "__wait", "invalid", None),
                None,
            )
            .authority()]
            .into_iter()
            .collect(),
        };
        let mut expected = recorded.clone();
        if matches!(policy, CarriedPolicy::SentUpdate) {
            expected.extend_projected(&desired);
        }
        assert_eq!(
            dependencies.value_dependencies(&recorded, &desired),
            expected
        );
        assert_eq!(
            dependencies.explicit_dependencies(&recorded.to_persisted(), &desired.to_persisted()),
            expected.to_persisted()
        );
    }
}

#[test]
fn carried_metadata_use_desired_edges_for_a_deposed_delete_only_row() {
    use crate::resource::{DeposedKey, StateDependencyKind as Kind, StateDestroyDependencies};

    let id = |name: &'static str| {
        ResolvedResourceId::with_provider_identity("mock", "test.resource", name, None)
    };
    let (row, old, desired_target) = (id("row"), id("old"), id("desired"));
    let recorded = StateDestroyDependencies::from_graph_projection([old], Kind::NotRecorded);
    let desired = StateDestroyDependencies::from_graph_projection([desired_target], Kind::Value);
    let mut plan = Plan::new();
    plan.add(Effect::Delete {
        id: row.clone(),
        identifier: fixture_applied_identifier("old-generation-id"),
        generation: crate::effect::EffectGeneration::Deposed(DeposedKey::new_unique()),
        directives: Default::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });

    let dependencies = empty_execution_result().carried_metadata(&plan, row.as_inner());
    assert_eq!(
        dependencies.value_dependencies(&recorded, &desired),
        desired
    );
    assert_eq!(
        dependencies.explicit_dependencies(&recorded.to_persisted(), &desired.to_persisted()),
        desired.to_persisted()
    );
}

#[test]
fn sent_updates_are_checkpointed_without_other_accumulator_changes() {
    let (mut accumulator, _) = ExecutionAccumulator::new(empty_execution_result());
    let id = ResourceId::with_identity("test", "update");
    let sent_updates = accumulator.sent_updates.clone();
    let snapshots = Arc::new(Mutex::new(Vec::new()));
    let published = snapshots.clone();
    let sink = ExecutionCheckpointSink::new(move |checkpoint| {
        published.lock().unwrap().push(checkpoint);
    });

    sent_updates.lock().unwrap().insert(id.clone());
    accumulator.publish_if_dirty(&sink);
    accumulator.publish_if_dirty(&sink);
    assert_eq!(snapshots.lock().unwrap().len(), 1);
    assert!(snapshots.lock().unwrap()[0].sent_updates.contains(&id));
    assert!(accumulator.finish(&sink).sent_updates.contains(&id));
}

fn provider_config_with_default_tags(
    tags: indexmap::IndexMap<String, Value>,
) -> crate::parser::ExpandedProviderConfig {
    crate::parser::ProviderConfig {
        name: "test".to_string(),
        attributes: Default::default(),
        default_tags: (tags).try_into().unwrap(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    }
}

fn create_independent_create_plan<const N: usize>(names: [&str; N]) -> Plan {
    let mut plan = Plan::new();
    for name in names {
        plan.add(create_effect(make_resource(name, &[])));
    }
    plan
}

struct DelayedCountingProvider {
    default_delay: std::time::Duration,
    delays: HashMap<String, std::time::Duration>,
    failures: HashSet<String>,
    guest_egress: HashSet<String>,
    started: Arc<Mutex<Vec<String>>>,
}

impl DelayedCountingProvider {
    fn new(default_delay: std::time::Duration) -> Self {
        Self {
            default_delay,
            delays: HashMap::new(),
            failures: HashSet::new(),
            guest_egress: HashSet::new(),
            started: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn with_delay(mut self, name: &str, delay: std::time::Duration) -> Self {
        self.delays.insert(name.to_string(), delay);
        self
    }

    fn with_guest_egress(mut self, name: &str) -> Self {
        self.guest_egress.insert(name.to_string());
        self
    }

    fn with_failure(mut self, name: &str) -> Self {
        self.failures.insert(name.to_string());
        self
    }

    fn started_names(&self) -> Vec<String> {
        self.started.lock().unwrap().clone()
    }

    fn delay_for(&self, id: &ResourceId) -> std::time::Duration {
        self.delays
            .get(id.identity_str().expect("resolved identity"))
            .copied()
            .unwrap_or(self.default_delay)
    }
}

impl Provider for DelayedCountingProvider {
    fn name(&self) -> &str {
        "delayed-counting"
    }

    fn read(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        Box::pin(async { Err(ProviderError::internal("read not used")) })
    }

    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
    }

    fn create(
        &self,
        id: &ResourceId,
        _request: CreateRequest,
        attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        let id = id.clone();
        let delay = self.delay_for(&id);
        let fails = self
            .failures
            .contains(id.identity_str().expect("resolved identity"));
        let guest_egress = self
            .guest_egress
            .contains(id.identity_str().expect("resolved identity"));
        let started = self.started.clone();
        Box::pin(async move {
            started
                .lock()
                .unwrap()
                .push(id.identity_str().expect("resolved identity").to_string());
            if fails {
                tokio::time::sleep(delay).await;
                return Err(attempt.not_created(ProviderError::api_error("create rejected")));
            }
            let guest_call = guest_egress.then(|| {
                let call = attempt.start_guest_call();
                call.egress_recorder().begin_request().dispatched();
                call
            });
            tokio::time::sleep(delay).await;
            if let Some(call) = guest_call {
                let decoded = call
                    .finish()
                    .decode((), |()| Ok(()))
                    .await
                    .expect("fixture guest return decodes");
                let (_attempt, ()) = decoded.into_parts();
            }
            Ok(crate::provider::CreateOutcome::fixture_success(
                applied_state_for_test(ok_state(&id)),
            ))
        })
    }

    unexpected_resume_create!();

    fn update(
        &self,
        id: &ResourceId,
        _identifier: &crate::provider::AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        let id = id.clone();
        let started = self.started.clone();
        Box::pin(async move {
            started.lock().unwrap().push(format!(
                "update:{}",
                id.identity_str().expect("resolved identity")
            ));
            let mut attrs = HashMap::new();
            attrs.insert(
                "finalized".to_string(),
                Value::Concrete(ConcreteValue::Bool(true)),
            );
            Ok(crate::provider::UpdateOutcome::success(
                AppliedState::new(id, "finalized-id", attrs)
                    .expect("fixture identifier is non-empty"),
            ))
        })
    }

    fn delete(&self, attempt: crate::provider::DeleteAttempt) -> BoxFuture<'_, ProviderResult<()>> {
        let id = attempt.id();
        let id = id.clone();
        let started = self.started.clone();
        Box::pin(async move {
            started.lock().unwrap().push(format!(
                "delete:{}",
                id.identity_str().expect("resolved identity")
            ));
            Ok(())
        })
    }
}

struct PendingWaitProvider {
    reads: AtomicUsize,
}

impl PendingWaitProvider {
    fn new() -> Self {
        Self {
            reads: AtomicUsize::new(0),
        }
    }

    fn read_count(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }
}

impl Provider for PendingWaitProvider {
    fn name(&self) -> &str {
        "pending-wait"
    }

    fn read(
        &self,
        id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let id = id.clone();
        Box::pin(async move {
            let mut attrs = HashMap::new();
            attrs.insert(
                "status".to_string(),
                Value::Concrete(ConcreteValue::String("PENDING".into())),
            );
            Ok(fixture_read_outcome(
                State::existing(id, crate::test_support::snapshot_attributes(attrs))
                    .with_identifier("pending-id"),
            ))
        })
    }

    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
    }

    fn create(
        &self,
        id: &ResourceId,
        _request: CreateRequest,
        _attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        let id = id.clone();
        Box::pin(async move {
            Ok(crate::provider::CreateOutcome::fixture_success(
                applied_state_for_test(ok_state(&id)),
            ))
        })
    }

    unexpected_resume_create!();

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &crate::provider::AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        Box::pin(async { Err(ProviderError::internal("update not used")) })
    }

    fn delete(
        &self,
        _attempt: crate::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { Err(ProviderError::internal("delete not used")) })
    }
}

struct CancelsAfterSuccesses {
    successes: AtomicUsize,
    threshold: usize,
    trigger: ShutdownTrigger,
    token: ShutdownToken,
}

impl CancelsAfterSuccesses {
    fn new(threshold: usize) -> Self {
        let (trigger, token) = shutdown_channel();
        Self {
            successes: AtomicUsize::new(0),
            threshold,
            trigger,
            token,
        }
    }

    fn token(&self) -> ShutdownToken {
        self.token.clone()
    }
}

impl ExecutionObserver for CancelsAfterSuccesses {
    fn on_event(&self, event: &ExecutionEvent) {
        if matches!(event, ExecutionEvent::EffectSucceeded { .. }) {
            let successes = self.successes.fetch_add(1, Ordering::Relaxed) + 1;
            if successes >= self.threshold {
                self.trigger.request_graceful_shutdown();
            }
        }
    }
}

struct CancelsWhenStarted {
    name: String,
    trigger: ShutdownTrigger,
    token: ShutdownToken,
    cleanup_priority: bool,
    events: Mutex<Vec<String>>,
}

impl CancelsWhenStarted {
    fn new(name: &str) -> Self {
        let (trigger, token) = shutdown_channel();
        Self {
            name: name.to_string(),
            trigger,
            token,
            cleanup_priority: false,
            events: Mutex::new(Vec::new()),
        }
    }

    fn with_cleanup_priority(name: &str) -> Self {
        let (trigger, token) = shutdown_channel();
        Self {
            name: name.to_string(),
            trigger,
            token,
            cleanup_priority: true,
            events: Mutex::new(Vec::new()),
        }
    }

    fn token(&self) -> ShutdownToken {
        self.token.clone()
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

struct CancelsWhenWaitStarted {
    binding: String,
    trigger: ShutdownTrigger,
    token: ShutdownToken,
}

impl CancelsWhenWaitStarted {
    fn new(binding: &str) -> Self {
        let (trigger, token) = shutdown_channel();
        Self {
            binding: binding.to_string(),
            trigger,
            token,
        }
    }

    fn token(&self) -> ShutdownToken {
        self.token.clone()
    }
}

impl ExecutionObserver for CancelsWhenWaitStarted {
    fn on_event(&self, event: &ExecutionEvent) {
        if let ExecutionEvent::EffectStarted {
            effect: Effect::Wait { id, .. },
            start: _,
        } = event
            && id.identity_str() == self.binding
        {
            self.trigger.request_graceful_shutdown();
        }
    }
}

struct RecordingCancelsWhenWaitStarted {
    binding: String,
    trigger: ShutdownTrigger,
    token: ShutdownToken,
    events: Mutex<Vec<String>>,
}

impl RecordingCancelsWhenWaitStarted {
    fn new(binding: &str) -> Self {
        let (trigger, token) = shutdown_channel();
        Self {
            binding: binding.to_string(),
            trigger,
            token,
            events: Mutex::new(Vec::new()),
        }
    }

    fn token(&self) -> ShutdownToken {
        self.token.clone()
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

impl ExecutionObserver for RecordingCancelsWhenWaitStarted {
    fn on_event(&self, event: &ExecutionEvent) {
        self.events
            .lock()
            .unwrap()
            .push(format_execution_event(event));
        if let ExecutionEvent::EffectStarted {
            effect: Effect::Wait { id, .. },
            start: _,
        } = event
            && id.identity_str() == self.binding
        {
            self.trigger.request_graceful_shutdown();
        }
    }
}

impl ExecutionObserver for CancelsWhenStarted {
    fn on_event(&self, event: &ExecutionEvent) {
        self.events
            .lock()
            .unwrap()
            .push(format_execution_event(event));
        if let ExecutionEvent::EffectStarted { effect, start: _ } = event
            && effect
                .resource_id()
                .identity_str()
                .expect("resolved identity")
                == self.name
        {
            if self.cleanup_priority {
                self.trigger.prioritize_cleanup();
            } else {
                self.trigger.request_graceful_shutdown();
            }
        }
    }
}

struct PendingRefreshProvider;

impl Provider for PendingRefreshProvider {
    fn name(&self) -> &str {
        "pending-refresh"
    }

    fn read(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        Box::pin(std::future::pending())
    }

    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
    }

    fn create(
        &self,
        _id: &ResourceId,
        _request: CreateRequest,
        attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        Box::pin(
            async move { Err(attempt.not_created(ProviderError::internal("create not used"))) },
        )
    }

    unexpected_resume_create!();

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &crate::provider::AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        Box::pin(async { Err(ProviderError::api_error("update failed")) })
    }

    fn delete(
        &self,
        _attempt: crate::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { Err(ProviderError::internal("delete not used")) })
    }
}

struct PrioritizeCleanupOnRefresh {
    trigger: ShutdownTrigger,
}

impl ExecutionObserver for PrioritizeCleanupOnRefresh {
    fn on_event(&self, event: &ExecutionEvent) {
        if matches!(event, ExecutionEvent::RefreshStarted) {
            self.trigger.prioritize_cleanup();
        }
    }
}

struct ControlledReadyCreateProvider {
    ready: Arc<std::sync::atomic::AtomicBool>,
    started: Arc<Notify>,
    waker: Arc<Mutex<Option<std::task::Waker>>>,
}

struct CheckpointBlockingProvider {
    release_second: Notify,
    release_third: Notify,
}

impl Provider for CheckpointBlockingProvider {
    fn name(&self) -> &str {
        "checkpoint-blocking"
    }

    fn read(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        Box::pin(async { Err(ProviderError::internal("read not used")) })
    }

    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
    }

    fn create(
        &self,
        id: &ResourceId,
        _request: CreateRequest,
        _attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        let id = id.clone();
        Box::pin(async move {
            if id.identity_str() == Some("second") {
                self.release_second.notified().await;
            } else if id.identity_str() == Some("third") {
                self.release_third.notified().await;
            }
            Ok(crate::provider::CreateOutcome::fixture_success(
                applied_state_for_test(ok_state(&id)),
            ))
        })
    }

    unexpected_resume_create!();

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        Box::pin(async { Err(ProviderError::internal("update not used")) })
    }

    fn delete(
        &self,
        _attempt: crate::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { Err(ProviderError::internal("delete not used")) })
    }
}

impl ControlledReadyCreateProvider {
    fn new() -> Self {
        Self {
            ready: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            started: Arc::new(Notify::new()),
            waker: Arc::new(Mutex::new(None)),
        }
    }

    fn complete(&self) {
        self.ready.store(true, Ordering::SeqCst);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }
}

impl Provider for ControlledReadyCreateProvider {
    fn name(&self) -> &str {
        "controlled-ready-create"
    }

    fn read(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        Box::pin(async { Err(ProviderError::internal("read not used")) })
    }

    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
    }

    fn create(
        &self,
        id: &ResourceId,
        _request: CreateRequest,
        _attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        let id = id.clone();
        let ready = Arc::clone(&self.ready);
        let started = Arc::clone(&self.started);
        let waker = Arc::clone(&self.waker);
        Box::pin(std::future::poll_fn(move |cx| {
            started.notify_one();
            if ready.load(Ordering::SeqCst) {
                std::task::Poll::Ready(Ok(crate::provider::CreateOutcome::fixture_success(
                    applied_state_for_test(ok_state(&id)),
                )))
            } else {
                *waker.lock().unwrap() = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        }))
    }

    unexpected_resume_create!();

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &crate::provider::AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        Box::pin(async { Err(ProviderError::internal("update not used")) })
    }

    fn delete(
        &self,
        _attempt: crate::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { Err(ProviderError::internal("delete not used")) })
    }
}

// -----------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------

#[test]
fn execution_outcome_completed_and_cancelled_are_matchable() {
    let completed = ExecutionOutcome::Completed(crate::test_utils::execution_writeback(
        empty_execution_result(),
    ));
    let cancelled = ExecutionOutcome::Cancelled(crate::test_utils::execution_writeback(
        empty_execution_result(),
    ));

    match completed {
        ExecutionOutcome::Completed(result) => {
            let result = crate::test_utils::execution_result(result);
            assert_eq!(result.success_count, 0);
            assert!(result.applied_states.is_empty());
        }
        ExecutionOutcome::Cancelled(_) => panic!("completed outcome changed variant"),
    }

    match cancelled {
        ExecutionOutcome::Cancelled(result) => {
            let result = crate::test_utils::execution_result(result);
            assert_eq!(result.failure_count(), 0);
            assert!(result.successfully_deleted.is_empty());
        }
        ExecutionOutcome::Completed(_) => panic!("cancelled outcome changed variant"),
    }
}

#[tokio::test]
async fn unsettled_loaded_type_check_blocks_create_dispatch() {
    let provider = MockProvider::new();
    let resource = make_resource("one", &[]);
    let rid = resource.id.clone();
    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    provider.push_create(Ok(ok_state(&rid)));
    let catalog = crate::parser::LoadedProviderContext::empty_for_test();
    let observer = MockObserver::new();
    let (schemas, comparison_provider) = crate::provider::comparison_fixture_for_test(
        &TEST_SCHEMAS,
        plan.effects().iter().map(Effect::resource_id),
    );
    let checks = crate::validation::deferred_types::TypeCheckSession::run_async(
        &catalog,
        async |type_checks| {
            type_checks.record(
                &crate::parser::TypeExpr::String,
                crate::validation::deferred_types::ProviderTypeCheckSite::directory_scoped(
                    "pending runtime check",
                ),
            );
            let input = ExecutionInput {
                observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
                provider_context: catalog.as_provider_context().clone(),
                plan: &checked_fixture_plan(&plan),
                provider_check_inputs: ProviderCheckInputs::Authored,
                compositions: &[],
                bindings: ResolvedBindings::default(),
                managed_current: HashMap::new(),
                data_source_values: ExecutableDataSourceValues::empty(),
                normalizer: &NoopNormalizer,
                provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
                factories: &[],
                schemas: &schemas,
                parallelism: crate::executor::TEST_UNCAPPED,
                precompleted_success_count: 0,
                checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
            };
            execute_runtime_plan(
                &crate::provider::ProviderBoundary::fixture(&provider),
                &comparison_provider,
                input.in_session(type_checks),
                &observer,
                uncancelled_shutdown(),
            )
            .await
        },
    )
    .await;
    let outcome = publish_execution_checks(checks);
    let ExecutionOutcome::Completed(result) = outcome else {
        panic!("uncancelled execution")
    };
    let result = crate::test_utils::execution_result(result);
    assert_eq!(result.failure_count(), 1);
    assert!(
        provider.calls().is_empty(),
        "an unsettled check must block create dispatch"
    );
    assert_eq!(result.success_count, 0);
}

#[tokio::test]
async fn execute_plan_returns_completed_when_not_cancelled() {
    let provider = MockProvider::new();
    let resource = make_resource("one", &[]);
    let rid = resource.id.clone();

    let mut plan = Plan::new();
    plan.add(create_effect(resource));

    provider.push_create(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let cancel = uncancelled_shutdown();

    let outcome = execute_plan(&provider, input, &observer, cancel).await;

    match outcome {
        ExecutionOutcome::Completed(result) => {
            let result = crate::test_utils::execution_result(result);
            assert_eq!(result.failure_count(), 0);
            assert_eq!(result.success_count, 1);
        }
        ExecutionOutcome::Cancelled(_) => panic!("uncancelled execution returned Cancelled"),
    }
}

#[tokio::test]
async fn checkpoint_sink_receives_each_completed_effect_before_execution_ends() {
    let provider = CheckpointBlockingProvider {
        release_second: Notify::new(),
        release_third: Notify::new(),
    };
    let first = make_resource("first", &[]);
    let first_id = first.id.clone();
    let second = make_resource("second", &[]);
    let second_id = second.id.clone();
    let third = make_resource("third", &[]);
    let third_id = third.id.clone();
    let plan = create_independent_create_plan(["first", "second", "third"]);
    let (checkpoint_tx, mut checkpoint_rx) = tokio::sync::mpsc::unbounded_channel();
    let last_success = AtomicUsize::new(0);
    let checkpoint_sink = ExecutionCheckpointSink::new(move |snapshot| {
        crate::test_utils::acknowledge_checkpoint(snapshot.as_ref())
            .expect("fixture state write contains its create records");

        if snapshot.success_count
            <= last_success.fetch_max(snapshot.success_count, Ordering::SeqCst)
        {
            return;
        }
        checkpoint_tx
            .send(snapshot)
            .expect("checkpoint receiver must remain alive");
    });
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink,
    };
    let observer = MockObserver::new();
    let execution = execute_plan(&provider, input, &observer, uncancelled_shutdown());
    tokio::pin!(execution);

    let first_snapshot = tokio::select! {
        snapshot = checkpoint_rx.recv() => snapshot.expect("first checkpoint"),
        _ = &mut execution => panic!("execution ended before publishing the first checkpoint"),
    };
    assert_eq!(first_snapshot.success_count, 1);
    assert!(first_snapshot.applied_states.contains_key(&first_id));
    assert!(!matches!(
        first_snapshot.applied_states.get(&second_id),
        Some(Applied::Complete { .. })
    ));

    provider.release_second.notify_one();
    let second_snapshot = tokio::select! {
        biased;
        snapshot = checkpoint_rx.recv() => snapshot.expect("second checkpoint"),
        _ = &mut execution => panic!("execution ended before publishing the second checkpoint"),
    };
    assert_eq!(second_snapshot.success_count, 2);
    assert!(second_snapshot.applied_states.contains_key(&first_id));
    assert!(second_snapshot.applied_states.contains_key(&second_id));
    assert!(!matches!(
        second_snapshot.applied_states.get(&third_id),
        Some(Applied::Complete { .. })
    ));

    provider.release_third.notify_one();
    assert!(matches!(execution.await, ExecutionOutcome::Completed(_)));
    let third_snapshot = checkpoint_rx.recv().await.expect("third checkpoint");
    assert_eq!(third_snapshot.success_count, 3);
    assert!(third_snapshot.applied_states.contains_key(&third_id));
}

#[tokio::test]
async fn precompleted_state_only_result_is_checkpointed_before_provider_completion() {
    let provider = ControlledReadyCreateProvider::new();
    let resource = make_resource("provider-blocked", &[]);
    let resource_id = resource.id.clone();
    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    let (checkpoint_tx, mut checkpoint_rx) = tokio::sync::mpsc::unbounded_channel();
    let last_success = AtomicUsize::new(0);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 1,
        checkpoint_sink: ExecutionCheckpointSink::new(move |snapshot| {
            crate::test_utils::acknowledge_checkpoint(snapshot.as_ref())
                .expect("fixture state write contains its create records");

            if snapshot.success_count
                <= last_success.fetch_max(snapshot.success_count, Ordering::SeqCst)
            {
                return;
            }
            checkpoint_tx
                .send(snapshot)
                .expect("checkpoint receiver must remain alive");
        }),
    };
    let observer = MockObserver::new();
    let execution = execute_plan(&provider, input, &observer, uncancelled_shutdown());
    tokio::pin!(execution);

    let state_only_snapshot = tokio::select! {
        snapshot = checkpoint_rx.recv() => snapshot.expect("state-only checkpoint"),
        _ = &mut execution => panic!("provider-blocked execution ended unexpectedly"),
    };
    assert_eq!(state_only_snapshot.success_count, 1);
    assert!(state_only_snapshot.applied_states.is_empty());

    provider.complete();
    assert!(matches!(execution.await, ExecutionOutcome::Completed(_)));
    let provider_snapshot = checkpoint_rx.recv().await.expect("provider checkpoint");
    assert_eq!(provider_snapshot.success_count, 2);
    assert!(provider_snapshot.applied_states.contains_key(&resource_id));
}

fn persisted_create_for_executor(id: &ResourceId) -> crate::provider::InFlightCreate {
    let pending = crate::provider::CreateAttempt::new(id.clone())
        .0
        .issued(
            AppliedIdentifier::new("created-id").expect("fixture identifier must be non-empty"),
            crate::provider::Sent::AllRequestAttributes,
        )
        .pending(
            crate::provider::PendingToken::new("persisted-create-token"),
            1,
        );
    pending.persist(
        crate::provider::PersistedAttributes::default(),
        crate::provider::PersistedAttributes::default(),
    )
}

fn persisted_unissued_create_for_executor(id: &ResourceId) -> crate::provider::InFlightCreate {
    let pending = crate::provider::CreateAttempt::new(id.clone()).0.pending(
        crate::provider::PendingToken::new("persisted-create-token"),
        crate::provider::Sent::AllRequestAttributes,
        1,
    );
    pending.persist(
        crate::provider::PersistedAttributes::default(),
        crate::provider::PersistedAttributes::default(),
    )
}

async fn execute_lifecycle_fixture(
    provider: &MockProvider,
    plan: &Plan,
    managed_current: HashMap<ResourceId, Current>,
) -> ExecutionResult {
    execute_lifecycle_fixture_with_observer(provider, plan, managed_current, &MockObserver::new())
        .await
}

async fn execute_lifecycle_fixture_with_observer(
    provider: &MockProvider,
    plan: &Plan,
    managed_current: HashMap<ResourceId, Current>,
    observer: &MockObserver,
) -> ExecutionResult {
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current,
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &COEXISTING_TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    completed_result(execute_plan(provider, input, observer, uncancelled_shutdown()).await)
}

#[tokio::test]
async fn create_success_publishes_complete() {
    let provider = MockProvider::new();
    let source = make_resource("source", &[]);
    let dependent = make_resource("dependent", &["source"]);
    let source_id = source.id.clone();
    let dependent_id = dependent.id.clone();
    let plan = create_plan_from_fixture_resources(vec![source, dependent]);
    provider.push_create(Ok(ok_state(&source_id)));
    provider.push_create(Ok(ok_state(&dependent_id)));

    let result = execute_lifecycle_fixture(&provider, &plan, HashMap::new()).await;

    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (2, 0, 0)
    );
    assert!(matches!(
        result.applied_states.get(&source_id),
        Some(Applied::Complete { .. })
    ));
    assert!(matches!(
        result.applied_states.get(&dependent_id),
        Some(Applied::Complete { .. })
    ));
}

#[tokio::test]
async fn dependency_cycle_records_members_and_emits_failure_events() {
    let provider = MockProvider::new();
    let first = make_resource("cycle_first", &["cycle_second"]);
    let second = make_resource("cycle_second", &["cycle_first"]);
    let first_id = first.id.clone();
    let second_id = second.id.clone();
    let plan = create_plan_from_fixture_resources(vec![first, second]);
    let observer = MockObserver::new();

    let result =
        execute_lifecycle_fixture_with_observer(&provider, &plan, HashMap::new(), &observer).await;

    assert_eq!(result.failure_count(), 2);
    assert_eq!(
        result
            .failures()
            .iter()
            .filter(|failure| matches!(failure.kind(), EffectFailureKind::DependencyCycle { .. }))
            .count(),
        1,
    );
    assert!(result.failures().iter().all(|failure| {
        let cycle = match failure.kind() {
            EffectFailureKind::DependencyCycle { cycle }
            | EffectFailureKind::BlockedByDependencyCycle { cycle } => cycle,
            _ => return false,
        };
        let members = cycle
            .members()
            .iter()
            .map(|member| member.resource_id())
            .collect::<HashSet<_>>();
        members == HashSet::from([&first_id, &second_id])
    }));
    let events = observer.events();
    let cycle = effect_failure_event(&events, &first_id);
    assert!(cycle.contains("dependency cycle"), "event: {cycle}");
    assert!(cycle.contains(&first_id.to_string()), "event: {cycle}");
    assert!(cycle.contains(&second_id.to_string()), "event: {cycle}");
    let blocked = effect_failure_event(&events, &second_id);
    assert!(
        blocked.contains(&format!(
            "blocked by the dependency cycle containing create {first_id}"
        )),
        "event: {blocked}"
    );
    assert!(
        !blocked.contains('{'),
        "blocked events must not repeat the cycle: {blocked}"
    );
}

#[test]
fn independent_dependency_cycles_have_unambiguous_blocked_references() {
    let effects = [
        create_effect(make_resource("a", &["b"])),
        create_effect(make_resource("b", &["a"])),
        create_effect(make_resource("c", &["d"])),
        create_effect(make_resource("d", &["c"])),
        create_effect(make_resource("e", &["c"])),
    ];
    let deps = HashMap::from([
        (0, BTreeSet::from([1])),
        (1, BTreeSet::from([0])),
        (2, BTreeSet::from([3])),
        (3, BTreeSet::from([2])),
        (4, BTreeSet::from([2])),
    ]);
    let failures = classify_stalled_effects(
        &effects,
        &deps,
        &HashSet::from([0, 1, 2, 3, 4]),
        &HashSet::new(),
    );
    assert_eq!(
        failures
            .iter()
            .filter(|(_, kind)| matches!(kind, EffectFailureKind::DependencyCycle { .. }))
            .count(),
        2
    );
    for (idx, first) in [(1, 0), (3, 2), (4, 2)] {
        let kind = &failures.iter().find(|(index, _)| *index == idx).unwrap().1;
        let message = kind.to_string();
        assert_eq!(
            message,
            format!(
                "blocked by the dependency cycle containing {}",
                EffectEndpoint::from_effect(&effects[first])
            )
        );
        assert!(
            !message.contains('{'),
            "blocked references must not repeat members: {message}"
        );
    }
}

#[test]
fn stalled_acyclic_graph_reports_unsatisfied_dependencies_without_inventing_cycle() {
    let effects = [
        create_effect(make_resource("stuck", &[])),
        create_effect(make_resource("not_completed", &[])),
    ];
    let failures = classify_stalled_effects(
        &effects,
        &HashMap::from([(0, BTreeSet::from([1]))]),
        &HashSet::from([0]),
        &HashSet::new(),
    );
    assert_eq!(failures.len(), 1);
    let rendered = failures[0].1.to_string();
    assert!(!rendered.contains("cycle"), "acyclic graph: {rendered}");
    assert!(
        rendered.contains("no progress") && rendered.contains("not_completed"),
        "unsatisfied dependency must be named: {rendered}"
    );
}

#[test]
fn completed_dependency_does_not_attribute_an_unrelated_cycle_to_stuck_effect() {
    let effects = ["cycle_a", "cycle_b", "stuck", "external", "completed"]
        .map(|name| create_effect(make_resource(name, &[])));
    let failures = classify_stalled_effects(
        &effects,
        &HashMap::from([
            (0, BTreeSet::from([1])),
            (1, BTreeSet::from([0])),
            (2, BTreeSet::from([3, 4])),
            (4, BTreeSet::from([0])),
        ]),
        &HashSet::from([0, 1, 2]),
        &HashSet::from([4]),
    );
    let failure = &failures.iter().find(|(idx, _)| *idx == 2).unwrap().1;
    assert!(
        matches!(failure, EffectFailureKind::NoProgress { .. }),
        "completed dependencies cannot block: {failure:?}"
    );
    let reason = failure.to_string();
    assert!(
        reason.contains("external") && !reason.contains("completed") && !reason.contains("cycle_a"),
        "{reason}"
    );
}

#[test]
fn dependency_cycle_display_does_not_claim_index_order_is_an_edge_path() {
    let effects = [
        create_effect(make_resource("first", &[])),
        create_effect(make_resource("second", &[])),
        create_effect(make_resource("third", &[])),
    ];
    let failures = classify_stalled_effects(
        &effects,
        &HashMap::from([
            (0, BTreeSet::from([2])),
            (2, BTreeSet::from([1])),
            (1, BTreeSet::from([0])),
        ]),
        &HashSet::from([0, 1, 2]),
        &HashSet::new(),
    );
    let rendered = failures[0].1.to_string();
    assert!(
        !rendered.contains("first -> create test.second"),
        "index order is not a path: {rendered}"
    );
    assert!(
        rendered.contains("first") && rendered.contains("second") && rendered.contains("third")
    );
}

#[test]
fn effect_failure_display_includes_the_complete_typed_source_chain() {
    let effect = create_effect(make_resource("failed", &[]));
    let failure = EffectFailure::new(
        &effect,
        EffectFailureKind::execution_with_context(
            "outer context",
            std::io::Error::other("root detail"),
        ),
    );
    let rendered = failure.to_string();
    assert!(
        rendered.contains("outer context") && rendered.contains("root detail"),
        "{rendered}"
    );
}

#[test]
fn preparation_provider_failure_preserves_the_original_source_chain() {
    let effect = create_effect(make_resource("preparation", &[]));
    let error = ProviderPreparationError::from(
        ProviderError::internal_caused_by(
            "normalization failed",
            std::io::Error::other("normalizer root detail"),
        )
        .with_secrets(&crate::provider_text::RedactionSet::for_test(&[])),
    );
    let failure = EffectFailure::new(&effect, EffectFailureKind::execution(error));
    assert!(
        failure.to_string().contains("normalizer root detail"),
        "{failure}"
    );
}

#[test]
fn recording_failure_reports_the_retained_typed_reason() {
    let effect = create_effect(make_resource("reported", &[]));
    let observer = MockObserver::new();
    let mut result = empty_execution_result();
    result.failure_sink().record(
        &observer,
        FailureReport::Effect {
            effect: &effect,
            kind: EffectFailureKind::execution_with_context(
                "context",
                std::io::Error::other("root detail"),
            ),
            context: FailureEventContext {
                recovery: None,
                duration: crate::provider_call_time::ProviderCallTime::for_test(Duration::ZERO),
                progress: &ProgressInfo::for_test(1, 1),
            },
        },
    );
    assert_eq!(result.failure_count(), 1);
    let events = observer.events();
    assert!(effect_failure_event(&events, effect.resource_id()).contains("root detail"));
}

#[tokio::test]
async fn unresolved_serialization_failure_keeps_its_typed_error() {
    let mut resource = make_resource("unknown", &[]);
    resource.set_attr(
        "value",
        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            crate::resource::PendingReRead::not_found(),
        ))),
    );
    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    let provider = MockProvider::new();
    let result = execute_lifecycle_fixture(&provider, &plan, HashMap::new()).await;
    let EffectFailureKind::Execution { error } = result.failures()[0].kind() else {
        panic!("expected a resolution failure");
    };
    assert!(
        error.as_error().is::<crate::value::SerializationError>(),
        "typed serialization error was flattened: {error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn resume_create_publishes_no_create_record_and_never_waits_for_a_record_write() {
    let provider = MockProvider::new();
    provider.push_resume(ResumeFixture::Resumed);
    let source = resolved(make_resource("source", &[]));
    let id = source.id.clone();
    let pending = persisted_create_for_executor(&id);
    let mut plan = Plan::new();
    plan.add_resume_create(source, pending.started_at().clone());
    let checked = checked_fixture_plan(&plan);
    let configs = crate::test_utils::resolved_provider_configs(&[]);
    let checkpoints: Arc<Mutex<Vec<Arc<ExecutionCheckpoint>>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&checkpoints);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked,
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::from([(id.clone(), Current::CreateInFlight(pending))]),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &configs,
        factories: &[],
        schemas: &COEXISTING_TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::new(move |checkpoint| {
            // Retain every checkpoint without committing it: a record wait cannot settle.
            captured.lock().unwrap().push(checkpoint);
        }),
    };
    let observer = MockObserver::new();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        execute_plan(&provider, input, &observer, uncancelled_shutdown()),
    )
    .await
    .expect("resuming an in-flight create must finish without any record-write acknowledgement");
    let result = completed_result(outcome);
    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (1, 0, 0)
    );
    assert!(matches!(
        result.applied_states.get(&id),
        Some(Applied::Observed(_))
    ));
    assert!(
        provider.resume_results.lock().unwrap().is_empty(),
        "the existing continuation must be resumed"
    );
    assert!(
        provider.create_resources.lock().unwrap().is_empty(),
        "resume must not dispatch an initial create"
    );

    let checkpoints = checkpoints.lock().unwrap();
    assert!(!checkpoints.is_empty(), "resume must publish its result");
    for checkpoint in checkpoints.iter() {
        assert!(
            !matches!(
                checkpoint.applied_states.get(&id),
                Some(Applied::CreateOutcomeUnknown(_))
            ),
            "resuming an in-flight create must never publish a fresh create record"
        );
        assert!(
            !matches!(
                checkpoint.managed_current.get(&id),
                Some(Current::CreateOutcomeUnknown(_))
            ),
            "the resumed state row must not become an outcome-unknown record"
        );
    }
}

#[tokio::test]
async fn resume_resumed_publishes_observed() {
    let provider = MockProvider::new();
    let source = make_resource("source", &[]);
    let dependent = make_resource("dependent", &["source"]);
    let source_id = source.id.clone();
    let dependent_id = dependent.id.clone();
    let pending = persisted_create_for_executor(&source_id);
    let started_at = pending.started_at().clone();
    let mut resources = resolved_fixture_resources(vec![source, dependent]);
    let source = resources.remove(0);
    let dependent = resources.remove(0);
    let mut plan = Plan::new();
    plan.add_resume_create(source, started_at);
    plan.add(Effect::Create(dependent));
    provider.push_resume(ResumeFixture::Resumed);
    provider.push_create(Ok(ok_state(&dependent_id)));

    let result = execute_lifecycle_fixture(
        &provider,
        &plan,
        HashMap::from([(source_id.clone(), Current::CreateInFlight(pending))]),
    )
    .await;

    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (2, 0, 0)
    );
    let Some(Applied::Observed(created)) = result.applied_states.get(&source_id) else {
        panic!("completed resume did not write an observed create")
    };
    assert!(matches!(
        created.observation(),
        crate::provider::CreateObservation::Observed(_)
    ));
    assert!(matches!(
        result.applied_states.get(&dependent_id),
        Some(Applied::Complete { .. })
    ));
}

#[tokio::test]
async fn identifierless_conflicting_resume_deletes_old_generation_before_resend() {
    // Regression for #4303: an identifier-less continuation can resend its Create request.
    // A Conflicting replacement must delete its old generation before that resend.
    let provider = MockProvider::new();
    provider.push_resume(ResumeFixture::ScheduledResent);
    provider.push_delete(Ok(()));
    let target = resolved(make_resource("source", &[]));
    let id = target.id.clone();
    let pending = persisted_unissued_create_for_executor(&id);
    let mut plan = Plan::new();
    plan.add_resume_create(target.clone(), pending.started_at().clone());
    plan.add(Effect::Delete {
        id: target.resolved_id(),
        identifier: AppliedIdentifier::new("old-id").unwrap(),
        generation: EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
        directives: Default::default(),
        binding: target.binding.clone(),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: [target.resolved_id()].into_iter().collect(),
    });
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test")
            .with_conflicting_replacement()
            .validate()
            .unwrap(),
    );
    let plan = plan
        .admit(&schemas)
        .unwrap()
        .check_inputs(&schemas, &HashMap::new())
        .unwrap();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &plan,
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::from([(id.clone(), Current::CreateInFlight(pending))]),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::noop(),
    };
    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );
    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (2, 0, 0),
        "the resend and old-generation delete must both complete"
    );
    let calls = provider.calls();
    assert!(
        call_position(&calls, "delete", &id.to_string())
            < call_position(&calls, "resend", &id.to_string()),
        "a resend-capable Conflicting continuation must delete its old generation first: {calls:?}"
    );
}

#[tokio::test]
async fn identifierless_resume_delete_failure_blocks_resend() {
    let provider = MockProvider::new();
    provider.push_delete(Err(ProviderError::api_error(
        "old generation is still live",
    )));
    let target = resolved(make_resource("source", &[]));
    let id = target.id.clone();
    let pending = persisted_unissued_create_for_executor(&id);
    let mut plan = Plan::new();
    plan.add_resume_create(target.clone(), pending.started_at().clone());
    plan.add(Effect::Delete {
        id: target.resolved_id(),
        identifier: AppliedIdentifier::new("old-id").unwrap(),
        generation: EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
        directives: Default::default(),
        binding: target.binding.clone(),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: [target.resolved_id()].into_iter().collect(),
    });
    let result = execute_lifecycle_fixture(
        &provider,
        &plan,
        HashMap::from([(id.clone(), Current::CreateInFlight(pending))]),
    )
    .await;
    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (0, 1, 1)
    );
    assert_eq!(provider.calls(), vec![("delete".into(), id.to_string())]);
    assert!(matches!(
        result.managed_current.get(&id),
        Some(Current::CreateInFlight(_))
    ));
}

#[tokio::test]
async fn resumed_partial_success_reports_once_and_preserves_partial_binding() {
    let provider = MockProvider::new();
    let source = make_resource("source", &[]);
    let dependent = make_resource("dependent", &["source"]);
    let source_id = source.id.clone();
    let dependent_id = dependent.id.clone();
    let pending = persisted_create_for_executor(&source_id);
    let mut resources = resolved_fixture_resources(vec![source, dependent]);
    let source = resources.remove(0);
    let dependent = resources.remove(0);
    let mut plan = Plan::new();
    plan.add_resume_create(source, pending.started_at().clone());
    plan.add(Effect::Create(dependent));
    provider.push_resume(ResumeFixture::Partial);
    provider.push_create(Ok(ok_state(&dependent_id)));
    let observer = MockObserver::new();

    let result = execute_lifecycle_fixture_with_observer(
        &provider,
        &plan,
        HashMap::from([(source_id.clone(), Current::CreateInFlight(pending))]),
        &observer,
    )
    .await;

    assert_eq!(
        (
            result.success_count,
            result.partial_count,
            result.failure_count(),
            result.skip_count
        ),
        (1, 1, 0, 0)
    );
    let events = observer.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| **event == format!("partial:{source_id}"))
            .count(),
        1,
        "the resumed partial result must emit exactly one partial terminal event: {events:?}",
    );
    assert!(
        !events
            .iter()
            .any(|event| event == &format!("succeeded:{source_id}")
                || event.starts_with(&format!("failed:{source_id}:")))
    );
    let Some(Applied::Observed(created)) = result.applied_states.get(&source_id) else {
        panic!("partial resume must retain its observed create")
    };
    assert!(matches!(
        created.sent(),
        crate::provider::SentRecord::Persisted(_)
    ));
    assert!(created.observed_state().partial_read.is_some());
    assert!(result.applied_states.contains_key(&dependent_id));
    assert_eq!(
        result.partial_diagnostics[0].1.reason(),
        "resumed read-back is incomplete"
    );
    assert!(matches!(
        result.bindings.completeness("source"),
        Some(crate::binding_index::BindingCompleteness::PartialReadBack(
            _
        ))
    ));
    assert!(
        result
            .bindings
            .attribute_value_is_definitive("source", "id")
    );
    assert!(
        !result
            .bindings
            .attribute_value_is_definitive("source", "computed")
    );
}

#[tokio::test]
async fn resume_writeback_retains_desired_secret_for_every_record() {
    for fixture in [
        ResumeFixture::Resumed,
        ResumeFixture::Partial,
        ResumeFixture::IdentifierReportedNotFound,
        ResumeFixture::ResentInFlight,
    ] {
        let provider = MockProvider::new();
        let source = make_resource("source", &[]).with_attribute(
            "computed",
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("resume-secret".into()),
                )),
            )),
        );
        let id = source.id.clone();
        let pending = if matches!(fixture, ResumeFixture::ResentInFlight) {
            persisted_unissued_create_for_executor(&id)
        } else {
            persisted_create_for_executor(&id)
        };
        let mut plan = Plan::new();
        plan.add_resume_create(
            resolved_fixture_resources(vec![source]).remove(0),
            pending.started_at().clone(),
        );
        provider.push_resume(fixture);
        let result = execute_lifecycle_fixture(
            &provider,
            &plan,
            HashMap::from([(id.clone(), Current::CreateInFlight(pending))]),
        )
        .await;
        let desired = match result
            .applied_states
            .get(&id)
            .expect("resume retained its record")
        {
            Applied::Observed(identified) => identified.resolved_desired_attributes(),
            Applied::CreateInFlight(pending) => {
                let crate::provider::InFlightPersistence::Fresh(fresh) = pending.persistence()
                else {
                    panic!("resent pending create must retain fresh writeback values");
                };
                fresh.resolved_desired_attributes()
            }
            other => panic!("unexpected resume writeback: {other:?}"),
        };
        assert!(
            desired
                .values()
                .get("computed")
                .is_some_and(crate::value::contains_secret)
        );
    }
}

#[tokio::test]
async fn resume_dispatch_validates_resent_sent_against_checked_request() {
    let provider = MockProvider::new();
    provider.push_resume(ResumeFixture::ResentInFlightWithInvalidSent);
    let resource = make_resource("source", &[]);
    let id = resource.id.clone();
    let pending = persisted_unissued_create_for_executor(&id);
    let bindings = ResolvedBindings::default();
    let module_gate = crate::executor::ModuleConstraintGate::from_live_compositions(&[]);
    crate::validation::deferred_types::with_session_for_test_async(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        async |type_checks| {
            let preparation = crate::executor::ProviderPreparationContext::for_test(
                &bindings,
                &module_gate,
                &[],
                &NoopNormalizer,
                &TEST_SCHEMAS,
                type_checks,
            );
            let request = crate::executor::prepare_create_request(resource, &preparation)
                .await
                .expect("fixture request passes provider preparation");
            let permit = crate::replacement::create_permit_for_test(request);
            let request = crate::provider::ResumeCreateRequest::new(
                crate::provider::ResumableCreate::for_test(pending),
                permit,
            )
            .expect("fixture continuation and request share a route");

            let failure = crate::executor::dispatch_resume_create(
                &crate::provider::ProviderBoundary::fixture(&provider),
                request,
            )
            .await
            .expect_err("resent pending fixture returns a classified failure");
            let crate::provider::ResumeFailureKind::InFlight { pending, error } =
                failure.into_kind()
            else {
                panic!("resent pending classification was not preserved");
            };
            assert_eq!(
                pending.sent(),
                crate::provider::SentRecord::Request(crate::provider::Sent::only(
                    Vec::<String>::new()
                ))
            );
            assert_eq!(
                error.detail().context(),
                "provider returned sent attributes outside the checked create request"
            );
            assert_eq!(
                error
                    .detail()
                    .cause()
                    .expect("boundary validation retains the typed provider cause")
                    .to_string(),
                "resent create is pending"
            );
        },
    )
    .await
}

#[tokio::test]
async fn create_not_created_skips_dependents_and_writes_nothing() {
    let provider = MockProvider::new();
    let source = make_resource("source", &[]);
    let dependent = make_resource("dependent", &["source"]);
    let source_id = source.id.clone();
    let dependent_id = dependent.id.clone();
    let plan = create_plan_from_fixture_resources(vec![source, dependent]);
    provider.push_create(Err(ProviderError::api_error("create rejected")));

    let result = execute_lifecycle_fixture(&provider, &plan, HashMap::new()).await;

    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (0, 1, 1)
    );
    assert!(!result.applied_states.contains_key(&source_id));
    assert!(!result.applied_states.contains_key(&dependent_id));
}

fn prepared_prefixed_create_for_unknown_outcome() -> (crate::replacement::CreatePermit, String) {
    let mut resource = make_resource("unknown", &[]);
    resource.prefixes.insert("name".into(), "a-".into());
    resource.prefixes.insert("unsent_name".into(), "b-".into());
    resource.set_attr(
        "name",
        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(
            crate::resource::PendingPrefixName::new("a-".into()),
        ))),
    );
    resource.set_attr(
        "sibling",
        Value::Concrete(ConcreteValue::String("secret sibling".into())).into_secret(),
    );
    let permit = crate::test_utils::prepared_write::create_permit(&resource);
    let Some(Value::Concrete(ConcreteValue::String(name))) = permit
        .prepared_write()
        .request()
        .resource()
        .get_attr("name")
    else {
        panic!("preparation must materialize the pending prefix name");
    };
    let name = name.expose_plaintext().to_string();
    assert!(name.starts_with("a-") && name.len() == 10, "{name}");
    (permit, name)
}

#[tokio::test]
async fn create_in_flight_persists_prepared_issued_names_without_caller_prefixes() {
    let provider = MockProvider::new();
    provider.push_classified_create(ClassifiedCreateFixture::InFlight);
    let (permit, sent_name) = prepared_prefixed_create_for_unknown_outcome();
    let captured = permit
        .prepared_write()
        .create_writeback()
        .issued_names()
        .clone();
    let boundary = crate::provider::ProviderBoundary::fixture(&provider);
    let (create, cancellation) =
        crate::test_utils::prepared_write::dispatch_create_outcome(&boundary, permit);

    let failure = create.await.expect_err("fixture returns a pending create");
    let crate::provider::HostCreateFailureKind::InFlight { pending, .. } = failure.into_kind()
    else {
        panic!("dispatch must retain the pending create");
    };
    let crate::provider::InFlightPersistence::Fresh(fresh) = pending.persistence() else {
        panic!("dispatched create must retain fresh prepared writeback");
    };
    assert_eq!(fresh.writeback().issued_names(), &captured);
    let persisted = fresh.persist(Default::default(), Default::default());
    assert_eq!(persisted.issued_names(), &captured);
    let crate::provider::IssuedNames::Recorded(names) = persisted.issued_names() else {
        panic!("prepared names must survive persistence");
    };
    assert_eq!(
        names.attributes().plain_string_values(),
        BTreeMap::from([("name".into(), sent_name)])
    );
    assert!(cancellation.drain().is_empty());
}

#[tokio::test]
async fn create_dispatch_outcome_unknown_records_prepared_issued_names() {
    let provider = MockProvider::new();
    provider.push_classified_create(ClassifiedCreateFixture::OutcomeUnknown);
    let (permit, sent_name) = prepared_prefixed_create_for_unknown_outcome();
    let captured = permit
        .prepared_write()
        .create_writeback()
        .issued_names()
        .clone();
    let id = permit.target().clone();
    let boundary = crate::provider::ProviderBoundary::fixture(&provider);
    let (create, cancellation) =
        crate::test_utils::prepared_write::dispatch_create_outcome(&boundary, permit);

    let failure = create
        .await
        .expect_err("fixture returns an unknown create outcome");
    let crate::provider::HostCreateFailureKind::OutcomeUnknown { unknown, .. } =
        failure.into_kind()
    else {
        panic!("dispatch must preserve the outcome-unknown classification");
    };
    assert_eq!(unknown.id(), &id);
    assert_eq!(unknown.issued_names(), &captured);
    let crate::provider::IssuedNames::Recorded(names) = unknown.issued_names() else {
        panic!("a prepared request must record its sent names");
    };
    assert_eq!(
        names.attributes().plain_string_values(),
        BTreeMap::from([("name".into(), sent_name.clone())])
    );
    let current = serde_json::to_value(
        crate::state_document::CurrentInstance::CreateOutcomeUnknown { unknown },
    )
    .unwrap();
    assert_eq!(
        current["issued_names"],
        serde_json::json!({"name": sent_name})
    );
    assert!(current.get("envelope").is_none());
    assert!(cancellation.drain().is_empty());
    let requests = provider.create_resources.lock().unwrap();
    assert!(
        matches!(requests[0].get_attr("name"), Some(Value::Concrete(ConcreteValue::String(name))) if name.expose_plaintext() == sent_name)
    );
}

#[tokio::test]
async fn cancelled_create_outcome_unknown_records_prepared_issued_names() {
    let provider = DelayedCountingProvider::new(std::time::Duration::from_secs(60))
        .with_guest_egress("unknown");
    let (permit, sent_name) = prepared_prefixed_create_for_unknown_outcome();
    let captured = permit
        .prepared_write()
        .create_writeback()
        .issued_names()
        .clone();
    let id = permit.target().clone();
    let boundary = crate::provider::ProviderBoundary::fixture(&provider);
    let (create, cancellation) =
        crate::test_utils::prepared_write::dispatch_create_outcome(&boundary, permit);
    let mut create = Box::pin(create);
    assert!(futures::poll!(create.as_mut()).is_pending());
    drop(create);

    let reports = cancellation.drain();
    let [(crate::provider::CancelledCreateReport::OutcomeUnknown, unknown)] = reports.as_slice()
    else {
        panic!("a cancelled call after egress must report one unknown create outcome");
    };
    assert_eq!(unknown.id(), &id);
    assert_eq!(unknown.issued_names(), &captured);
    let crate::provider::IssuedNames::Recorded(names) = unknown.issued_names() else {
        panic!("a cancelled prepared request must record its sent names");
    };
    assert_eq!(
        names.attributes().plain_string_values(),
        BTreeMap::from([("name".into(), sent_name.clone())])
    );
    let current = serde_json::to_value(
        crate::state_document::CurrentInstance::CreateOutcomeUnknown {
            unknown: unknown.clone(),
        },
    )
    .unwrap();
    assert_eq!(
        current["issued_names"],
        serde_json::json!({"name": sent_name})
    );
    assert!(current.get("envelope").is_none());
    assert_eq!(provider.started_names(), ["unknown"]);
}

#[tokio::test]
async fn create_before_destroy_outcome_unknown_records_replacement_create_state() {
    let provider = MockProvider::new();
    let mut source = make_resource("source", &[]);
    source.directives.create_before_destroy = true;
    let source_id = source.id.clone();
    let directives = Directives::default().with_create_before_destroy(true);
    let mut plan = Plan::new();
    plan.add(create_effect(source));
    plan.add(Effect::Delete {
        id: crate::resource::ResolvedResourceId::new(source_id.clone()),
        identifier: crate::effect::fixture_applied_identifier("old-id"),
        generation: EffectGeneration::Current,
        directives,
        binding: Some(absolute_binding("source")),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    provider.push_classified_create(ClassifiedCreateFixture::OutcomeUnknown);
    let old = State::existing(source_id.clone(), HashMap::new()).with_identifier("old-id");

    let result = execute_lifecycle_fixture(
        &provider,
        &plan,
        HashMap::from([(source_id.clone(), Current::from_snapshot(old))]),
    )
    .await;

    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (0, 1, 1)
    );
    let entry = result.applied_states.get(&source_id);
    assert!(
        matches!(entry, Some(Applied::CreateOutcomeUnknown(unknown)) if unknown.id() == &source_id),
        "{entry:?}"
    );
    assert_eq!(
        provider.calls(),
        vec![("create".to_string(), source_id.to_string())],
        "the failed CBD create must prevent deletion of the old generation"
    );
}

#[tokio::test]
async fn resume_no_resource_skips_dependents_and_marks_create_ended() {
    let provider = MockProvider::new();
    let source = make_resource("source", &[]);
    let dependent = make_resource("dependent", &["source"]);
    let source_id = source.id.clone();
    let dependent_id = dependent.id.clone();
    let pending = persisted_create_for_executor(&source_id);
    let mut resources = resolved_fixture_resources(vec![source, dependent]);
    let source = resources.remove(0);
    let dependent = resources.remove(0);
    let mut plan = Plan::new();
    plan.add_resume_create(source, pending.started_at().clone());
    plan.add(Effect::Create(dependent));
    provider.push_resume(ResumeFixture::NoResource);

    let result = execute_lifecycle_fixture(
        &provider,
        &plan,
        HashMap::from([(source_id.clone(), Current::CreateInFlight(pending))]),
    )
    .await;

    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (0, 1, 1)
    );
    assert!(matches!(
        result.applied_states.get(&source_id),
        Some(Applied::CreateEnded)
    ));
    assert!(!result.applied_states.contains_key(&dependent_id));
}

#[tokio::test]
async fn create_identified_records_observation() {
    let provider = MockProvider::new();
    let observer = MockObserver::new();
    let source = make_resource("source", &[]);
    let dependent = make_resource("dependent", &["source"]);
    let source_id = source.id.clone();
    let dependent_id = dependent.id.clone();
    let plan = create_plan_from_fixture_resources(vec![source, dependent]);
    provider.push_classified_create(ClassifiedCreateFixture::IdentifierReported);

    let result =
        execute_lifecycle_fixture_with_observer(&provider, &plan, HashMap::new(), &observer).await;

    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (0, 1, 1)
    );
    let Some(Applied::Observed(identified)) = result.applied_states.get(&source_id) else {
        panic!("identifier-reported failure did not retain an observed create")
    };
    assert_eq!(identified.identifier().as_str(), "created-id");
    assert!(!result.applied_states.contains_key(&dependent_id));
    let events = observer.events();
    assert_eq!(
        effect_failure_event(&events, &source_id),
        format!(
            "failed:{source_id}:post-create fixture failed\nresource created; recorded in state, the next apply completes it"
        )
    );
}

#[tokio::test]
async fn create_identified_not_found_reports_unobserved_and_records_identifier() {
    let provider = MockProvider::new();
    let observer = MockObserver::new();
    let mut source = make_resource("source", &[]);
    source.id.provider = "test".to_string();
    let source_id = source.id.clone();
    let mut plan = Plan::new();
    plan.add(create_effect(source));
    provider.push_classified_create(ClassifiedCreateFixture::IdentifierReportedNotFound);

    let result =
        execute_lifecycle_fixture_with_observer(&provider, &plan, HashMap::new(), &observer).await;

    let Some(Applied::Observed(identified)) = result.applied_states.get(&source_id) else {
        panic!("identifier-reported failure did not retain an observed create")
    };
    assert_eq!(identified.identifier().as_str(), "created-id");
    let events = observer.events();
    let failure = effect_failure_event(&events, &source_id);
    assert_eq!(
        failure,
        format!(
            "failed:{source_id}:post-create fixture failed\ntest reported identifier 'created-id' but the resource could not be observed; recorded in state so the next plan re-checks it\n  reason: provider read after create returned not found"
        )
    );
}

#[tokio::test]
async fn create_identified_read_failed_reports_unobserved_and_records_identifier() {
    let provider = MockProvider::new();
    let observer = MockObserver::new();
    let mut source = make_resource("source", &[]);
    source.id.provider = "test".to_string();
    let source_id = source.id.clone();
    let mut plan = Plan::new();
    plan.add(create_effect(source));
    provider.push_classified_create(ClassifiedCreateFixture::IdentifierReportedReadFailed);

    let result =
        execute_lifecycle_fixture_with_observer(&provider, &plan, HashMap::new(), &observer).await;

    let Some(Applied::Observed(identified)) = result.applied_states.get(&source_id) else {
        panic!("identifier-reported failure did not retain an observed create")
    };
    assert_eq!(identified.identifier().as_str(), "created-id");
    let events = observer.events();
    let failure = effect_failure_event(&events, &source_id);
    assert_eq!(
        failure,
        format!(
            "failed:{source_id}:post-create fixture failed\ntest reported identifier 'created-id' but the resource could not be observed; recorded in state so the next plan re-checks it\n  reason: read-back access denied"
        )
    );
}

#[tokio::test]
async fn resume_identified_found_reports_observed_note() {
    let provider = MockProvider::new();
    let observer = MockObserver::new();
    let mut source = make_resource("source", &[]);
    source.id.provider = "test".to_string();
    let source_id = source.id.clone();
    let pending = persisted_create_for_executor(&source_id);
    let mut plan = Plan::new();
    plan.add_resume_create(resolved(source), pending.started_at().clone());
    provider.push_resume(ResumeFixture::IdentifierReportedFound);

    let result = execute_lifecycle_fixture_with_observer(
        &provider,
        &plan,
        HashMap::from([(source_id.clone(), Current::CreateInFlight(pending))]),
        &observer,
    )
    .await;

    let Some(Applied::Observed(identified)) = result.applied_states.get(&source_id) else {
        panic!("resumed identifier-reported failure did not retain an observed create")
    };
    assert_eq!(identified.identifier().as_str(), "created-id");
    assert!(matches!(
        identified.observation(),
        crate::provider::CreateObservation::Observed(_)
    ));
    let events = observer.events();
    assert_eq!(
        effect_failure_event(&events, &source_id),
        format!(
            "failed:{source_id}:resumed create fixture failed\nresource created; recorded in state, the next apply completes it"
        )
    );
}

#[tokio::test]
async fn resume_identified_not_found_reports_unobserved_and_records_identifier() {
    let provider = MockProvider::new();
    let observer = MockObserver::new();
    let mut source = make_resource("source", &[]);
    source.id.provider = "test".to_string();
    let source_id = source.id.clone();
    let pending = persisted_create_for_executor(&source_id);
    let mut plan = Plan::new();
    plan.add_resume_create(resolved(source), pending.started_at().clone());
    provider.push_resume(ResumeFixture::IdentifierReportedNotFound);

    let result = execute_lifecycle_fixture_with_observer(
        &provider,
        &plan,
        HashMap::from([(source_id.clone(), Current::CreateInFlight(pending))]),
        &observer,
    )
    .await;

    let Some(Applied::Observed(identified)) = result.applied_states.get(&source_id) else {
        panic!("resumed identifier-reported failure did not retain an observed create")
    };
    assert_eq!(identified.identifier().as_str(), "created-id");
    let events = observer.events();
    let failure = effect_failure_event(&events, &source_id);
    assert_eq!(
        failure,
        format!(
            "failed:{source_id}:resumed create fixture failed\ntest reported identifier 'created-id' but the resource could not be observed; recorded in state so the next plan re-checks it\n  reason: provider read after create returned not found"
        )
    );
}

#[tokio::test]
async fn resume_identified_read_failed_reports_reason() {
    let provider = MockProvider::new();
    let observer = MockObserver::new();
    let mut source = make_resource("source", &[]);
    source.id.provider = "test".to_string();
    let source_id = source.id.clone();
    let pending = persisted_create_for_executor(&source_id);
    let mut plan = Plan::new();
    plan.add_resume_create(resolved(source), pending.started_at().clone());
    provider.push_resume(ResumeFixture::IdentifierReportedReadFailed);

    let result = execute_lifecycle_fixture_with_observer(
        &provider,
        &plan,
        HashMap::from([(source_id.clone(), Current::CreateInFlight(pending))]),
        &observer,
    )
    .await;

    let Some(Applied::Observed(identified)) = result.applied_states.get(&source_id) else {
        panic!("resumed identifier-reported failure did not retain an observed create")
    };
    assert_eq!(identified.identifier().as_str(), "created-id");
    let events = observer.events();
    assert_eq!(
        effect_failure_event(&events, &source_id),
        format!(
            "failed:{source_id}:resumed create fixture failed\ntest reported identifier 'created-id' but the resource could not be observed; recorded in state so the next plan re-checks it\n  reason: resumed read-back access denied"
        )
    );
}

#[tokio::test]
async fn preserved_resume_failure_does_not_promise_that_the_next_apply_resumes() {
    let provider = MockProvider::new();
    let mut source = make_resource("source", &[]);
    source.id.provider = "test".to_string();
    let source_id = source.id.clone();
    let pending = persisted_create_for_executor(&source_id);
    let mut plan = Plan::new();
    plan.add_resume_create(resolved(source), pending.started_at().clone());
    let mut current = pending.clone();

    for _ in 0..2 {
        let observer = MockObserver::new();
        provider.push_resume(ResumeFixture::Preserved);

        let result = execute_lifecycle_fixture_with_observer(
            &provider,
            &plan,
            HashMap::from([(source_id.clone(), Current::CreateInFlight(current))]),
            &observer,
        )
        .await;

        assert_eq!(
            (
                result.success_count,
                result.failure_count(),
                result.skip_count
            ),
            (0, 1, 0)
        );
        let events = observer.events();
        assert_eq!(
            effect_failure_event(&events, &source_id),
            format!(
                "failed:{source_id}:resume window has passed; later applies will not resume it\nunfinished create recorded in state; the next apply tries to resume it. If the error above says it cannot be resumed: 1) check whether the cloud resource that this create requested exists (in a replacement, the old one exists too; never import that one); 2) give the definition a new `let` name and update the references to it; 3) add removed {{ from = {resource_type} \"source\" }}, which also deletes any old generation left by an unfinished replacement; 4) if the requested resource exists, add import {{ to = {resource_type} \"<new address>\" id = \"…\" }}; 5) run plan, and if it would delete anything you still need, such as other children of the same loop or other calls of the same module, add `moved` blocks for them; 6) apply. Do not take the definition out instead: the plan can then delete existing resources that read it. See https://carina-rs.dev/guides/state-management/#recovering-from-an-unfinished-create",
                resource_type = source_id.display_type(),
            )
        );
        let Some(Applied::CreateInFlight(preserved)) = result.applied_states.get(&source_id) else {
            panic!("preserved resume failure did not retain its in-flight create")
        };
        assert!(matches!(
            preserved.persistence(),
            crate::provider::InFlightPersistence::Persisted
        ));
        assert_eq!(
            serde_json::to_value(preserved).unwrap(),
            serde_json::to_value(&pending).unwrap()
        );
        assert_eq!(preserved.prefixes(), pending.prefixes());
        current = preserved.clone();
    }
}

#[tokio::test]
async fn in_flight_failure_records_pending() {
    let provider = MockProvider::new();
    let observer = MockObserver::new();
    let source = make_resource("source", &[]);
    let dependent = make_resource("dependent", &["source"]);
    let source_id = source.id.clone();
    let dependent_id = dependent.id.clone();
    let plan = create_plan_from_fixture_resources(vec![source, dependent]);
    provider.push_classified_create(ClassifiedCreateFixture::InFlight);

    let result =
        execute_lifecycle_fixture_with_observer(&provider, &plan, HashMap::new(), &observer).await;

    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (0, 1, 1)
    );
    assert!(matches!(
        result.applied_states.get(&source_id),
        Some(Applied::CreateInFlight(_))
    ));
    assert!(!result.applied_states.contains_key(&dependent_id));
    let events = observer.events();
    assert_eq!(
        effect_failure_event(&events, &source_id),
        format!(
            "failed:{source_id}:create fixture remains in flight\nunfinished create recorded in state; the next apply tries to resume it. If the error above says it cannot be resumed: 1) check whether the cloud resource that this create requested exists (in a replacement, the old one exists too; never import that one); 2) give the definition a new `let` name and update the references to it; 3) add removed {{ from = {resource_type} \"source\" }}, which also deletes any old generation left by an unfinished replacement; 4) if the requested resource exists, add import {{ to = {resource_type} \"<new address>\" id = \"…\" }}; 5) run plan, and if it would delete anything you still need, such as other children of the same loop or other calls of the same module, add `moved` blocks for them; 6) apply. Do not take the definition out instead: the plan can then delete existing resources that read it. See https://carina-rs.dev/guides/state-management/#recovering-from-an-unfinished-create",
            resource_type = source_id.display_type(),
        )
    );
}

#[tokio::test]
async fn resume_resolution_failure_has_no_applied_entry() {
    let provider = MockProvider::new();
    let mut source = make_resource("source", &[]);
    source.set_attr(
        "unresolved",
        Value::root_resource_ref("missing".to_string(), "id".to_string(), vec![]),
    );
    let source_id = source.id.clone();
    let pending = persisted_create_for_executor(&source_id);
    let mut plan = Plan::new();
    plan.add_resume_create(resolved(source), pending.started_at().clone());

    let result = execute_lifecycle_fixture(
        &provider,
        &plan,
        HashMap::from([(source_id.clone(), Current::CreateInFlight(pending))]),
    )
    .await;

    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (0, 1, 0)
    );
    assert!(!result.applied_states.contains_key(&source_id));
}

#[tokio::test]
async fn skipped_or_cancelled_resume_has_no_applied_entry() {
    let provider = MockProvider::new();
    let failed = make_resource("failed", &[]);
    let resume = make_resource("resume", &["failed"]);
    let failed_id = failed.id.clone();
    let resume_id = resume.id.clone();
    let pending = persisted_create_for_executor(&resume_id);
    let mut resources = resolved_fixture_resources(vec![failed, resume]);
    let failed = resources.remove(0);
    let resume = resources.remove(0);
    let mut plan = Plan::new();
    plan.add(Effect::Create(failed));
    plan.add_resume_create(resume, pending.started_at().clone());
    provider.push_create(Err(ProviderError::api_error("dependency failed")));

    let result = execute_lifecycle_fixture(
        &provider,
        &plan,
        HashMap::from([(resume_id.clone(), Current::CreateInFlight(pending))]),
    )
    .await;

    assert_eq!(
        (
            result.success_count,
            result.failure_count(),
            result.skip_count
        ),
        (0, 1, 1)
    );
    assert!(!result.applied_states.contains_key(&failed_id));
    assert!(!result.applied_states.contains_key(&resume_id));
}

fn provider_boundary_constraint_schemas() -> SchemaRegistry {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("test")
            .attribute(
                PatternAttributeSchema::optional(
                    "target",
                    PatternAttributeType::refined_string(
                        None,
                        Some(crate::schema::PatternSpec::new(
                            "^good-",
                            crate::schema::PatternMatch::Substring {
                                reason: crate::schema::PatternReason::new(
                                    "Fixture deliberately validates only the prefix",
                                )
                                .unwrap(),
                            },
                        )),
                        None,
                        None,
                    ),
                )
                .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("token", PatternAttributeType::string())
                    .write_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "config",
                    PatternAttributeType::struct_(
                        "Config",
                        vec![
                            PatternStructField::optional("issuer", PatternAttributeType::string())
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
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    schemas
}

fn deferred_child_constraint_schemas() -> SchemaRegistry {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("test").attribute(
            PatternAttributeSchema::optional(
                "value",
                PatternAttributeType::refined_string(
                    None,
                    Some(crate::schema::PatternSpec::new(
                        "^good-",
                        crate::schema::PatternMatch::Substring {
                            reason: crate::schema::PatternReason::new(
                                "Fixture deliberately validates only the prefix",
                            )
                            .unwrap(),
                        },
                    )),
                    None,
                    None,
                ),
            )
            .build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    schemas
}

fn deferred_data_source_constraint_schemas() -> SchemaRegistry {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "test",
        (PatternResourceSchema::new("Lookup")
            .as_data_source()
            .attribute(
                PatternAttributeSchema::optional(
                    "filter",
                    PatternAttributeType::refined_string(
                        None,
                        Some(crate::schema::PatternSpec::new(
                            "^good-",
                            crate::schema::PatternMatch::Substring {
                                reason: crate::schema::PatternReason::new(
                                    "Fixture deliberately validates only the prefix",
                                )
                                .unwrap(),
                            },
                        )),
                        None,
                        None,
                    ),
                )
                .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    schemas
}

#[tokio::test]
async fn invalid_resolved_create_value_never_reaches_provider() {
    let provider = MockProvider::new();
    let mut resource = make_resource("invalid-create", &[]);
    resource.set_attr(
        "target",
        Value::Concrete(ConcreteValue::String("bad".into())),
    );
    let id = resource.id.clone();
    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    provider.push_create(Ok(ok_state(&id)));
    let schemas = provider_boundary_constraint_schemas();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 1);
    assert!(provider.calls().is_empty());
}

#[tokio::test]
async fn invalid_secret_create_value_is_masked_and_never_reaches_provider() {
    use crate::binding_index::BindingValueSource;

    let plaintext = "apply-time-plaintext";
    let provider = MockProvider::new();
    let mut resource = make_resource("invalid-secret-create", &[]);
    resource.set_attr(
        "target",
        Value::root_resource_ref("secret-source", "value", vec![]),
    );
    let id = resource.id.clone();
    let unresolved = HashMap::from([(
        ResolvedResourceId::new(id.clone()),
        UnresolvedResource::from_pre_resolve(resource.clone()),
    )]);
    let mut bindings = ResolvedBindings::default();
    bindings.set(
        "secret-source",
        HashMap::from([(
            "value".to_string(),
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String(plaintext.to_string().into()),
                )),
            )),
        )]),
        BindingValueSource::Managed,
    );
    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    provider.push_create(Ok(ok_state(&id)));
    let schemas = provider_boundary_constraint_schemas();
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &unresolved,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    let events = observer.events().join("\n");

    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 1);
    assert!(provider.calls().is_empty());
    assert!(events.contains("secret-reference"), "events: {events}");
    assert!(
        !events.contains(plaintext),
        "secret leaked in apply error: {events}"
    );
}

struct MustNotNormalizeInvalidValue;

impl crate::provider::ProviderNormalizer for MustNotNormalizeInvalidValue {
    fn normalize_desired<'a>(
        &'a self,
        _resources: &'a mut [crate::resource::ProviderResource],
    ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
        Box::pin(async { panic!("normalizer ran before the value-constraint gate") })
    }

    fn normalize_state<'a>(
        &'a self,
        _current_states: &'a mut crate::provider::StateTransformMap,
    ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
        crate::provider::ready_noop()
    }

    fn hydrate_read_state<'a>(
        &'a self,
        _current_states: &'a mut crate::provider::StateTransformMap,
        _saved_attrs: &'a crate::provider::SavedAttrs,
    ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
        crate::provider::ready_noop()
    }
}

#[tokio::test]
async fn invalid_resolved_value_is_rejected_before_provider_normalization() {
    let provider = MockProvider::new();
    let mut resource = make_resource("invalid-before-normalize", &[]);
    resource.set_attr(
        "target",
        Value::Concrete(ConcreteValue::String("bad".into())),
    );
    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    let schemas = provider_boundary_constraint_schemas();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &crate::provider::ConfiguredNormalizer::fixture(&MustNotNormalizeInvalidValue),
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 1);
    assert!(provider.calls().is_empty());
}

#[tokio::test]
async fn runtime_integer_arithmetic_failures_abort_before_dependent_provider_call() {
    use crate::binding_index::BindingValueSource;
    use crate::integer_arithmetic::{IntegerOp, IntegerOperatorSpan, evaluate_integer_values};

    for (name, lhs, op, published_rhs, expected) in [
        (
            "division-by-zero",
            120,
            IntegerOp::Divide,
            0,
            "integer division by zero",
        ),
        (
            "remainder-by-zero",
            120,
            IntegerOp::Remainder,
            0,
            "integer remainder by zero",
        ),
        (
            "division-overflow",
            i64::MIN,
            IntegerOp::Divide,
            -1,
            "integer arithmetic overflow",
        ),
        (
            "remainder-overflow",
            i64::MIN,
            IntegerOp::Remainder,
            -1,
            "integer arithmetic overflow",
        ),
    ] {
        let provider = MockProvider::new();
        let mut dependent = make_resource(name, &[]);
        dependent.set_attr(
            "target",
            evaluate_integer_values(
                Value::Concrete(ConcreteValue::Int(lhs)),
                op,
                Value::root_resource_ref("source", "value", vec![]),
                IntegerOperatorSpan::synthetic(),
            )
            .expect("resource arithmetic is structurally valid"),
        );
        let dependent_id = dependent.id.clone();
        let mut plan = Plan::new();
        plan.add(create_effect(dependent));
        // Leave a successful result queued so an accidental provider call is
        // observable without making the mock panic first.
        provider.push_create(Ok(ok_state(&dependent_id)));

        let mut bindings = ResolvedBindings::default();
        bindings.set(
            "source",
            HashMap::from([(
                "value".to_string(),
                Value::Concrete(ConcreteValue::Int(published_rhs)),
            )]),
            BindingValueSource::Managed,
        );
        let observer = MockObserver::new();
        let input = ExecutionInput {
            observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
            provider_context: crate::parser::ProviderContext::clone(
                &crate::parser::LoadedProviderContext::empty_for_test(),
            ),
            plan: &checked_fixture_plan(&plan),
            provider_check_inputs: ProviderCheckInputs::Authored,
            compositions: &[],
            bindings,
            managed_current: HashMap::new(),
            data_source_values: ExecutableDataSourceValues::empty(),
            normalizer: &NoopNormalizer,
            provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
            factories: &[],
            schemas: &TEST_SCHEMAS,
            parallelism: crate::executor::TEST_UNCAPPED,
            precompleted_success_count: 0,
            checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
        };

        let result = completed_result(
            execute_plan(&provider, input, &observer, uncancelled_shutdown()).await,
        );
        assert_eq!(result.success_count, 0, "{name}: {:?}", observer.events());
        assert_eq!(result.failure_count(), 1, "{name}: {:?}", observer.events());
        assert!(
            provider.calls().is_empty(),
            "{name}: arithmetic failure crossed the provider boundary"
        );
        assert!(
            observer
                .events()
                .iter()
                .any(|event| event.contains(expected)),
            "{name}: missing {expected:?} in {:?}",
            observer.events()
        );
    }
}

#[tokio::test]
async fn invalid_resolved_update_value_never_reaches_provider() {
    let provider = MockProvider::new();
    let mut resource = make_resource("invalid-update", &[]);
    resource.set_attr(
        "target",
        Value::Concrete(ConcreteValue::String("bad".into())),
    );
    let id = resource.id.clone();
    let from = State::existing(
        id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "target".to_string(),
            Value::Concrete(ConcreteValue::String("good-before".into())),
        )])),
    )
    .with_identifier("id-123");
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier(
            from.id.identity_display().to_string(),
        ),
        from: Box::new(from),
        to: resolved(resource),
        changed_attributes: vec!["target".to_string()],
    });
    provider.push_update(Ok(ok_state(&id)));
    let schemas = provider_boundary_constraint_schemas();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 1);
    assert!(provider.calls().is_empty());
    assert!(result.sent_updates.is_empty());
}

#[tokio::test]
async fn execute_plan_missing_update_schema_fails_before_provider_update() {
    crate::validation::deferred_types::with_session_for_test_async(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        async |session| {
            let provider = MockProvider::new();
            let mut resource =
                Resource::with_provider("missing", "missing.resource", "no-schema", None);
            resource.set_attr(
                "description",
                Value::Concrete(ConcreteValue::String("after".into())),
            );
            let id = resource.id.clone();
            let from = State::existing(
                id.clone(),
                crate::test_support::snapshot_attributes(HashMap::from([(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String("before".into())),
                )])),
            )
            .with_identifier("id-123");
            let mut plan = Plan::new();
            plan.add(Effect::Update {
                identifier: crate::effect::fixture_applied_identifier("id-123"),
                from: Box::new(from),
                to: resolved(resource),
                changed_attributes: vec!["description".to_string()],
            });
            provider.push_update(Ok(ok_state(&id)));
            let schemas = SchemaRegistry::new();
            let input = ExecutionInput {
                observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
                provider_context: crate::parser::ProviderContext::clone(
                    &crate::parser::LoadedProviderContext::empty_for_test(),
                ),
                plan: &checked_fixture_plan(&plan),
                provider_check_inputs: ProviderCheckInputs::Authored,
                compositions: &[],
                bindings: ResolvedBindings::default(),
                managed_current: HashMap::new(),
                data_source_values: ExecutableDataSourceValues::empty(),
                normalizer: &NoopNormalizer,
                provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
                factories: &[],
                schemas: &schemas,
                parallelism: crate::executor::TEST_UNCAPPED,
                precompleted_success_count: 0,
                checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
            };
            let observer = MockObserver::new();

            // Deliberately bypass the convenience fixture that supplies empty schemas:
            // this test verifies the production boundary rejects an absent schema.
            let comparison_provider = crate::provider::ProviderRouter::new();
            let result = completed_result(
                execute_runtime_plan(
                    &crate::provider::ProviderBoundary::fixture(&provider),
                    &comparison_provider,
                    input.in_session(session),
                    &observer,
                    uncancelled_shutdown(),
                )
                .await,
            );

            assert_eq!(result.success_count, 0);
            assert_eq!(result.failure_count(), 1);
            let events = observer.events();
            assert!(
                events.iter().any(|event| {
                    event.starts_with(&format!("failed:{id}:"))
                        && event.contains("no managed schema is registered")
                }),
                "missing schema must be reported through EffectFailed: {events:?}"
            );
            assert!(
                provider
                    .calls()
                    .iter()
                    .all(|(operation, _)| operation != "update"),
                "provider update must not run when the managed schema is missing"
            );
            assert!(provider.captured_update_requests().is_empty());
            assert!(result.sent_updates.is_empty());
        },
    )
    .await
}

#[tokio::test]
async fn valid_checked_values_preserve_create_payload_and_update_patch() {
    let provider = MockProvider::new();
    let mut created = make_resource("valid-create", &[]);
    let create_value = Value::Concrete(ConcreteValue::String("good-create".into()));
    created.set_attr("target", create_value.clone());
    let create_id = created.id.clone();

    let mut updated = make_resource("valid-update", &[]);
    let update_value = Value::Concrete(ConcreteValue::String("good-update".into()));
    updated.set_attr("target", update_value.clone());
    updated.set_attr(
        "token",
        Value::Concrete(ConcreteValue::String("unchanged-token".into())),
    );
    updated.set_attr(
        "config",
        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
            (
                "issuer".to_string(),
                Value::Concrete(ConcreteValue::String("https://issuer.example.com".into())),
            ),
            (
                "client_secret".to_string(),
                Value::Concrete(ConcreteValue::String("client-secret".into())),
            ),
        ]))),
    );
    updated.directives.ignore_changes = vec![crate::resource::ParsedIgnorePath::new(vec![
        crate::resource::ParsedIgnorePathSegment::Attribute("config".into()),
        crate::resource::ParsedIgnorePathSegment::Attribute("issuer".into()),
    ])];
    let update_id = updated.id.clone();
    let from = State::existing(
        update_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([
            (
                "target".to_string(),
                Value::Concrete(ConcreteValue::String("good-before".into())),
            ),
            (
                "obsolete".to_string(),
                Value::Concrete(ConcreteValue::String("remove-me".into())),
            ),
            (
                "token".to_string(),
                Value::Concrete(ConcreteValue::String("unchanged-token".into())),
            ),
            (
                "config".to_string(),
                Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                    "issuer".to_string(),
                    Value::Concrete(ConcreteValue::String("https://issuer.example.com".into())),
                )]))),
            ),
        ])),
    )
    .with_identifier("id-123");

    let schemas = provider_boundary_constraint_schemas();
    let updated = updated.with_dependency_phase(());
    let updated = ResolvedResource::resolve_with_schemas(updated, &schemas)
        .expect("fixture ignore paths resolve against the schema");
    let mut plan = Plan::new();
    plan.add(create_effect(created));
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier(
            from.id.identity_display().to_string(),
        ),
        from: Box::new(from),
        to: updated,
        changed_attributes: vec!["target".to_string(), "obsolete".to_string()],
    });
    provider.push_create(Ok(ok_state(&create_id)));
    provider.push_update(Ok(ok_state(&update_id)));
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.success_count, 2);
    assert_eq!(result.failure_count(), 0);
    crate::assert_differ_eq!(
        provider.captured_create_resources()[0].get_attr("target"),
        Some(&create_value)
    );
    let requests = provider.captured_update_requests();
    let target = requests[0]
        .patch()
        .ops
        .iter()
        .find(|op| op.key() == "target")
        .expect("valid target must remain in the update patch");
    crate::assert_differ_eq!(target.sent_value(), Some(&update_value));
    assert!(
        requests[0].patch().ops.iter().any(
            |op| matches!(op, crate::provider::PatchOp::Reassert { key, .. } if key == "token")
        )
    );
    assert!(
        requests[0].patch().ops.iter().any(
            |op| matches!(op, crate::provider::PatchOp::Reassert { key, .. } if key == "config")
        )
    );
    assert!(
        !requests[0].patch().ops.iter().any(
            |op| matches!(op, crate::provider::PatchOp::Replace { key, .. } if key == "config")
        )
    );
    let Some(Applied::Complete { request, .. }) = result.applied_states.get(&update_id) else {
        panic!("successful update must publish accepted-request provenance");
    };
    let AcceptedRequestKind::Update { sent, removed } = request.kind() else {
        panic!("update must publish update request provenance");
    };
    assert_eq!(
        sent.keys().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "config".to_string(),
            "target".to_string(),
            "token".to_string(),
        ])
    );
    assert_eq!(removed, &BTreeSet::from(["obsolete".to_string()]));
    assert_eq!(
        sent["config"].grafted_leaves(),
        &[crate::schema::LeafPath::from_segments([
            crate::schema::LeafPathSegment::StructField("issuer".into()),
        ]),]
    );
    assert!(sent["target"].grafted_leaves().is_empty());
    assert!(sent["token"].grafted_leaves().is_empty());
}

#[test]
fn accepted_request_keeps_grafted_leaves_on_each_sent_op() {
    let schemas = provider_boundary_constraint_schemas();
    for (changed_config, observed_config) in [(true, false), (true, true), (false, true)] {
        let text = |value: &str| Value::Concrete(ConcreteValue::String(value.into()));
        let mut desired = make_resource("grafted-sent-op", &[]);
        desired.set_attr("target", text("good-update"));
        desired.set_attr("token", text("fixture-secret-4570"));
        desired.set_attr(
            "config",
            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                ("issuer".into(), text("authored-issuer")),
                ("client_secret".into(), text("fixture-secret-4570")),
            ]))),
        );
        desired.directives.ignore_changes = vec![crate::resource::ParsedIgnorePath::new(vec![
            crate::resource::ParsedIgnorePathSegment::Attribute("config".into()),
            crate::resource::ParsedIgnorePathSegment::Attribute("issuer".into()),
        ])];
        let mut observed = HashMap::from([
            ("target".into(), text("good-before")),
            ("obsolete".into(), text("remove-me")),
        ]);
        if observed_config {
            observed.insert(
                "config".into(),
                Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                    "issuer".into(),
                    text("observed-issuer"),
                )]))),
            );
        }
        let from = State::existing(
            desired.id.clone(),
            crate::test_support::snapshot_attributes(observed),
        );
        let mut changed = vec!["obsolete".into(), "target".into()];
        if changed_config {
            changed.push("config".into());
        }
        let permit = crate::test_utils::prepared_write::update_permit_with_schemas(
            &desired,
            from,
            &changed.iter().map(String::as_str).collect::<Vec<_>>(),
            &schemas,
        );
        let request = permit.request();
        let op = request
            .patch()
            .ops
            .iter()
            .find(|op| op.key() == "config")
            .unwrap();
        match op {
            crate::provider::PatchOp::Add { .. } => {
                assert!(changed_config && !observed_config);
            }
            crate::provider::PatchOp::Replace { .. } => {
                assert!(changed_config && observed_config);
            }
            crate::provider::PatchOp::Reassert { .. } => assert!(!changed_config),
            crate::provider::PatchOp::Remove { .. } => panic!("config must be sent"),
        }
        let accepted = AcceptedRequest::from_update_permit_for_test(&permit);
        let AcceptedRequestKind::Update { sent, removed } = accepted.kind() else {
            panic!("expected accepted update");
        };
        assert_eq!(
            sent.keys().map(String::as_str).collect::<Vec<_>>(),
            ["config", "target", "token"]
        );
        assert_eq!(removed, &BTreeSet::from(["obsolete".into()]));
        assert_eq!(
            sent["config"].grafted_leaves(),
            &[crate::schema::LeafPath::from_segments([
                crate::schema::LeafPathSegment::StructField("issuer".into()),
            ])]
        );
        assert!(sent["target"].grafted_leaves().is_empty());
        assert!(sent["token"].grafted_leaves().is_empty());
    }
}

#[tokio::test]
async fn absent_entirely_write_only_struct_stays_reassert_during_apply_augmentation() {
    let provider = MockProvider::new();
    let mut updated = make_resource("entirely-write-only", &[]);
    updated.set_attr(
        "target",
        Value::Concrete(ConcreteValue::String("good-after".into())),
    );
    updated.set_attr(
        "creds",
        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
            "password".to_string(),
            Value::Concrete(ConcreteValue::String("client-secret".into())),
        )]))),
    );
    let id = updated.id.clone();
    let from = State::existing(
        id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "target".to_string(),
            Value::Concrete(ConcreteValue::String("good-before".into())),
        )])),
    )
    .with_identifier("id-123");
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("id-123"),
        from: Box::new(from),
        to: resolved(updated),
        changed_attributes: vec!["target".to_string()],
    });
    provider.push_update(Ok(ok_state(&id)));
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("test")
            .attribute(
                PatternAttributeSchema::optional(
                    "target",
                    PatternAttributeType::refined_string(
                        None,
                        Some(crate::schema::PatternSpec::new(
                            "^good-",
                            crate::schema::PatternMatch::Substring {
                                reason: crate::schema::PatternReason::new(
                                    "Fixture deliberately validates only the prefix",
                                )
                                .unwrap(),
                            },
                        )),
                        None,
                        None,
                    ),
                )
                .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "creds",
                    PatternAttributeType::struct_(
                        "Credentials",
                        vec![
                            PatternStructField::optional(
                                "password",
                                PatternAttributeType::string(),
                            )
                            .write_only()
                            .build(),
                        ],
                    ),
                )
                .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.failure_count(), 0);
    let requests = provider.captured_update_requests();
    assert!(
        requests[0].patch().ops.iter().any(
            |op| matches!(op, crate::provider::PatchOp::Reassert { key, .. } if key == "creds")
        )
    );
    assert!(
        !requests[0].patch().ops.iter().any(
            |op| matches!(op, crate::provider::PatchOp::Replace { key, .. } if key == "creds")
        )
    );
}

#[tokio::test]
async fn invalid_value_published_by_upstream_create_blocks_dependent_create() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};

    let provider = MockProvider::new();
    let producer = make_resource("producer", &[]);
    let producer_id = producer.id.clone();
    let mut consumer = make_resource("consumer", &[]);
    consumer.set_attr(
        "target",
        Value::root_resource_ref("producer", "value", vec![]),
    );
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("producer"));

    provider.push_create(Ok(State::existing(
        producer_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("bad".into())),
        )])),
    )
    .with_identifier("producer-id")));

    let plan = create_plan_from_fixture_resources(vec![producer.clone(), consumer.clone()]);
    let unresolved = HashMap::from([
        (
            ResolvedResourceId::new(producer.id.clone()),
            UnresolvedResource::from_pre_resolve(producer.clone()),
        ),
        (
            ResolvedResourceId::new(consumer.id.clone()),
            UnresolvedResource::from_pre_resolve(consumer.clone()),
        ),
    ]);
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs::<
        crate::resource::UnexpandedDependencyFields,
    > {
        managed: &[producer, consumer],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let schemas = provider_boundary_constraint_schemas();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &unresolved,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 1);
    assert_eq!(
        provider.calls(),
        vec![("create".to_string(), producer_id.to_string())]
    );
}

#[tokio::test]
async fn invalid_value_published_by_upstream_create_blocks_dependent_update() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};

    let provider = MockProvider::new();
    let producer = make_resource("producer-update", &[]);
    let producer_id = producer.id.clone();
    let mut unresolved_consumer = make_resource("consumer-update", &[]);
    unresolved_consumer.set_attr(
        "target",
        Value::root_resource_ref("producer-update", "value", vec![]),
    );
    unresolved_consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("producer-update"));
    let mut planned_consumer = unresolved_consumer.clone();
    planned_consumer.set_attr(
        "target",
        Value::Concrete(ConcreteValue::String("good-before".into())),
    );
    let consumer_id = planned_consumer.id.clone();
    let from = State::existing(
        consumer_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "target".to_string(),
            Value::Concrete(ConcreteValue::String("good-before".into())),
        )])),
    )
    .with_identifier("consumer-id");

    provider.push_create(Ok(State::existing(
        producer_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("bad".into())),
        )])),
    )
    .with_identifier("producer-id")));

    let mut resolved_resources =
        resolved_fixture_resources(vec![producer.clone(), planned_consumer.clone()]);
    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved_resources.remove(0)));
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier(
            from.id.identity_display().to_string(),
        ),
        from: Box::new(from),
        to: resolved_resources.remove(0),
        changed_attributes: vec!["target".to_string()],
    });
    let unresolved = HashMap::from([
        (
            ResolvedResourceId::new(producer.id.clone()),
            UnresolvedResource::from_pre_resolve(producer.clone()),
        ),
        (
            ResolvedResourceId::new(consumer_id),
            UnresolvedResource::from_pre_resolve(unresolved_consumer.clone()),
        ),
    ]);
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: &[producer, unresolved_consumer],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let schemas = provider_boundary_constraint_schemas();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &unresolved,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 1);
    assert_eq!(
        provider.calls(),
        vec![("create".to_string(), producer_id.to_string())]
    );
}

#[tokio::test]
async fn invalid_apply_time_value_blocks_deferred_dispatch_child() {
    let provider = MockProvider::new();
    let mut cert = Resource::new("test", "cert-constraint");
    cert.binding = Some(absolute_binding("cert"));
    let cert_id = cert.id.clone();
    provider.push_create(Ok(State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "domain_validation_options".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(indexmap::IndexMap::from([(
                    "resource_record".to_string(),
                    Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                        (
                            "name".to_string(),
                            Value::Concrete(ConcreteValue::String("good-name".into())),
                        ),
                        (
                            "value".to_string(),
                            Value::Concrete(ConcreteValue::String("bad".into())),
                        ),
                    ]))),
                )])),
            )])),
        )])),
    )
    .with_identifier("cert-id")));

    let mut plan = Plan::new();
    plan.add(create_effect(cert));
    plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
        Box::new(validation_deferred_for_expression()),
    )));
    let schemas = deferred_child_constraint_schemas();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 1);
    assert_eq!(
        provider.calls(),
        vec![("create".to_string(), cert_id.to_string())]
    );
}

#[tokio::test]
async fn invalid_deferred_data_source_input_never_reaches_provider() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};

    let provider = MockProvider::new();
    let upstream = make_resource("data-source-producer", &[]);
    let upstream_id = upstream.id.clone();
    let mut data_source = DataSource::with_provider("test", "Lookup", "lookup", None);
    data_source.binding = Some(absolute_binding("lookup"));
    data_source.attributes.insert(
        "filter".to_string(),
        Value::root_resource_ref("data-source-producer", "value", vec![]),
    );
    let data_source_id = data_source.id.clone();

    provider.push_create(Ok(State::existing(
        upstream_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("bad".into())),
        )])),
    )
    .with_identifier("producer-id")));
    provider.push_read(Ok(State::existing(data_source_id.clone(), HashMap::new())));

    let (mut managed, mut data_sources) = resolved_fixture_graph(
        std::slice::from_ref(&upstream),
        std::slice::from_ref(&data_source),
    );
    let mut plan = Plan::new();
    plan.add(Effect::Create(managed.remove(0)));
    plan.add(Effect::Read {
        resource: data_sources.remove(0),
    });
    let executable_data_source_values =
        executable_deferred_data_source_values(std::slice::from_ref(&data_source));
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: &[upstream],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &test_data_source_values::<crate::resource::SnapshotLeaf>(
            std::slice::from_ref(&data_source),
            &HashMap::new(),
        ),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let schemas = deferred_data_source_constraint_schemas();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: executable_data_source_values,
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 1);
    assert!(provider.captured_data_source_reads().is_empty());
    assert_eq!(
        provider.calls(),
        vec![("create".to_string(), upstream_id.to_string())]
    );
    let events = observer.events().join("\n");
    let leaf = "does not match required pattern /^good-/";
    assert!(events.contains(leaf), "missing constraint detail: {events}");
    assert_eq!(
        events.matches(leaf).count(),
        1,
        "constraint detail must appear exactly once: {events}"
    );
}

#[tokio::test]
async fn plan_normalized_apply_resolved_data_source_schema_violation_blocks_read() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};

    let provider = MockProvider::new();
    let upstream = make_resource("plan-data-source-producer", &[]);
    let upstream_id = upstream.id.clone();
    let mut data_source = DataSource::with_provider("test", "Lookup", "plan-lookup", None);
    data_source.binding = Some(absolute_binding("plan-lookup"));
    data_source.attributes.insert(
        "filter".to_string(),
        Value::root_resource_ref("plan-data-source-producer", "value", vec![]),
    );
    let data_source_id = data_source.id.clone();

    provider.push_create(Ok(State::existing(
        upstream_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("bad".into())),
        )])),
    )
    .with_identifier("producer-id")));
    provider.push_read(Ok(State::existing(data_source_id.clone(), HashMap::new())));

    let mut plan = Plan::new();
    plan.add(create_effect(upstream.clone()));
    plan.add(Effect::Read {
        resource: resolved_data_source(data_source.clone()),
    });
    let executable_data_source_values =
        executable_deferred_data_source_values(std::slice::from_ref(&data_source));
    let resource_origins = HashMap::from([(
        crate::resource::ResolvedResourceId::new(upstream.id.clone()),
        UnresolvedResource::from_pre_resolve(upstream.clone()),
    )]);
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: std::slice::from_ref(&upstream),
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &test_data_source_values::<crate::resource::SnapshotLeaf>(
            std::slice::from_ref(&data_source),
            &HashMap::new(),
        ),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let schemas = deferred_data_source_constraint_schemas();
    let data_source_origin = data_source.clone().into_value_snapshot();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &resource_origins,
            data_source_origins: std::slice::from_ref(&data_source_origin),
        },
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: executable_data_source_values,
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert!(
        provider.captured_data_source_reads().is_empty(),
        "schema-invalid apply-resolved data source reached the provider"
    );
    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 1);
    assert_eq!(
        provider.calls(),
        vec![("create".to_string(), upstream_id.to_string())]
    );
}

fn pending_module_composition(
    instance: &'static str,
    arguments: Vec<(&str, Value)>,
    constraints: Vec<crate::resource::PendingModuleConstraint>,
) -> crate::resource::LiveComposition {
    use crate::parser::TypeExpr;
    use crate::resource::{LiveComposition, LiveCompositionArgument, LiveCompositionSignature};

    LiveComposition {
        id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "_virtual", instance,
        )),
        signature: LiveCompositionSignature {
            arguments: arguments
                .into_iter()
                .map(|(name, value)| {
                    (
                        name.to_string(),
                        LiveCompositionArgument::from_value(
                            crate::resource::PublicValue::admit(value).unwrap(),
                            crate::validation::resolve_consumer_static_type_for_signature(
                                &TypeExpr::String,
                                &crate::parser::ProviderContext::new(
                                    crate::EnvironmentSnapshot::empty(),
                                ),
                            ),
                            crate::parser::ArgumentOrigin::Defaulted,
                        ),
                    )
                })
                .collect(),
            attributes: indexmap::IndexMap::new(),
            pending_constraints: constraints,
        },
        binding: Some(absolute_binding(instance)),
        dependency_bindings: Default::default(),
        module_name: "checked_module".to_string(),
        instance: instance.to_string(),
        call_path: Default::default(),
        quoted_string_attrs: HashSet::new(),
        declaration: Default::default(),
    }
}

fn module_not_bad_constraint(argument: &str) -> crate::resource::PendingModuleConstraint {
    use crate::parser::{CompareOp, ValidateExpr};
    use crate::resource::PendingModuleConstraint;

    PendingModuleConstraint::argument_validation(
        argument,
        0,
        ValidateExpr::Compare {
            lhs: Box::new(ValidateExpr::Var(argument.to_string())),
            op: CompareOp::Ne,
            rhs: Box::new(ValidateExpr::String(
                serde_json::from_value(serde_json::json!("'bad'")).unwrap(),
            )),
        },
        format!("{argument} must not be bad"),
    )
}

fn module_require_equal_constraint(
    left: &str,
    right: &str,
) -> crate::resource::PendingModuleConstraint {
    use crate::parser::{CompareOp, ValidateExpr};
    use crate::resource::PendingModuleConstraint;

    PendingModuleConstraint::require(
        0,
        ValidateExpr::Compare {
            lhs: Box::new(ValidateExpr::Var(left.to_string())),
            op: CompareOp::Eq,
            rhs: Box::new(ValidateExpr::Var(right.to_string())),
        },
        serde_json::from_value(serde_json::json!(format!(
            "'{left} and {right} must match'"
        )))
        .unwrap(),
    )
}

#[tokio::test]
async fn plan_normalized_apply_resolved_data_source_module_violation_blocks_read() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};
    use crate::resource::LiveCompositionAttribute;

    let provider = MockProvider::new();
    let upstream = make_resource("module-data-source-producer", &[]);
    let upstream_id = upstream.id.clone();
    let mut data_source = DataSource::with_provider("test", "Lookup", "module-lookup", None);
    data_source.binding = Some(absolute_binding("module-lookup"));
    data_source.attributes.insert(
        "filter".to_string(),
        Value::root_resource_ref("checked", "value", vec![]),
    );
    let data_source_id = data_source.id.clone();
    let mut composition = pending_module_composition(
        "root.checked",
        vec![(
            "value",
            Value::root_resource_ref("module-data-source-producer", "value", vec![]),
        )],
        vec![module_not_bad_constraint("value")],
    );
    composition.binding = Some(absolute_binding("checked"));
    composition.signature.attributes.insert(
        "value".to_string(),
        LiveCompositionAttribute::from_value(
            crate::resource::PublicValue::admit(Value::root_resource_ref(
                "module-data-source-producer",
                "value",
                vec![],
            ))
            .unwrap(),
            None,
        ),
    );

    provider.push_create(Ok(State::existing(
        upstream_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("bad".into())),
        )])),
    )
    .with_identifier("producer-id")));
    provider.push_read(Ok(State::existing(data_source_id.clone(), HashMap::new())));

    let (mut managed, mut data_sources) = resolved_fixture_graph_with_parsed(
        crate::parser::ExpandedParsedFile {
            compositions: vec![composition.clone()],
            ..Default::default()
        },
        std::slice::from_ref(&upstream),
        std::slice::from_ref(&data_source),
    );
    let mut plan = Plan::new();
    plan.add(Effect::Create(managed.remove(0)));
    plan.add(Effect::Read {
        resource: data_sources.remove(0),
    });
    let executable_data_source_values =
        executable_deferred_data_source_values(std::slice::from_ref(&data_source));
    let resource_origins = HashMap::from([(
        crate::resource::ResolvedResourceId::new(upstream.id.clone()),
        UnresolvedResource::from_pre_resolve(upstream.clone()),
    )]);
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: std::slice::from_ref(&upstream),
        compositions: std::slice::from_ref(&composition),
        managed_current: &HashMap::new(),
        data_source_values: &test_data_source_values::<crate::resource::SnapshotLeaf>(
            std::slice::from_ref(&data_source),
            &HashMap::new(),
        ),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let schemas = SchemaRegistry::new();
    let data_source_origin = data_source.clone().into_value_snapshot();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &resource_origins,
            data_source_origins: std::slice::from_ref(&data_source_origin),
        },
        compositions: std::slice::from_ref(&composition),
        bindings,
        managed_current: HashMap::new(),
        data_source_values: executable_data_source_values,
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert!(
        provider.captured_data_source_reads().is_empty(),
        "module-invalid apply-resolved data source reached the provider"
    );
    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 1);
    assert_eq!(
        provider.calls(),
        vec![("create".to_string(), upstream_id.to_string())]
    );
}

fn mark_module_resource(resource: &mut Resource, instance: &str) {
    resource.module_source = Some(crate::resource::ModuleSource::expanded_module(
        "checked_module",
        instance,
        crate::resource::ModuleInstanceScope::for_call("checked_module", Some(instance), instance),
        crate::resource::CompositionCallPath::direct(crate::resource::CompositionCall {
            id: crate::parser::ModuleCallId::test_dummy_in(format!("{instance}.crn")),
            module_name: "checked_module".to_string(),
            binding: Some(absolute_binding(instance)),
            instance: instance.to_string(),
            module_source: Some("./checked_module".to_string()),
            module_directory: None,
            loop_origin: None,
        }),
    ));
}

#[tokio::test]
async fn pending_module_validation_and_require_block_first_consuming_effect() {
    let provider = MockProvider::new();
    let producer = make_resource("module-producer", &[]);
    let producer_id = producer.id.clone();
    let mut consumer = make_resource("module-consumer", &[]);
    consumer.set_attr(
        "input",
        Value::root_resource_ref("module-producer", "value", vec![]),
    );
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("module-producer"));
    mark_module_resource(&mut consumer, "root.checked");
    let consumer_id = consumer.id.clone();
    let composition = pending_module_composition(
        "root.checked",
        vec![
            (
                "value",
                Value::root_resource_ref("module-producer", "value", vec![]),
            ),
            (
                "other",
                Value::root_resource_ref("module-producer", "other", vec![]),
            ),
        ],
        vec![
            module_not_bad_constraint("value"),
            module_require_equal_constraint("value", "other"),
        ],
    );

    provider.push_create(Ok(State::existing(
        producer_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([
            (
                "value".to_string(),
                Value::Concrete(ConcreteValue::String("bad".into())),
            ),
            (
                "other".to_string(),
                Value::Concrete(ConcreteValue::String("different".into())),
            ),
        ])),
    )
    .with_identifier("producer-id")));
    provider.push_create(Ok(ok_state(&consumer_id)));

    let plan = create_plan_from_fixture_resources(vec![producer, consumer]);
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 1);
    assert_eq!(
        provider.calls(),
        vec![("create".to_string(), producer_id.to_string())]
    );
    let events = observer.events().join("\n");
    for expected in [
        "checked_module",
        "root.checked",
        "value must not be bad",
        "value and other must match",
        "'bad'",
        "'different'",
    ] {
        assert!(events.contains(expected), "events: {events}");
    }
    assert!(!events.contains("Deferred("), "events: {events}");
    assert!(!events.contains("ResourceRef {"), "events: {events}");
}

#[tokio::test]
async fn nested_forwarded_module_constraint_blocks_provider_dispatch() {
    use crate::binding_index::BindingValueSource;

    let provider = MockProvider::new();
    let mut resource = make_resource("nested-module-consumer", &[]);
    mark_module_resource(&mut resource, "root.outer.inner");
    let id = resource.id.clone();
    provider.push_create(Ok(ok_state(&id)));

    let composition = pending_module_composition(
        "root.outer.inner",
        vec![(
            "value",
            Value::root_resource_ref("forwarded", "value", vec![]),
        )],
        vec![module_not_bad_constraint("value")],
    );
    let mut bindings = ResolvedBindings::default();
    bindings.set(
        "forwarded",
        HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("bad".into())),
        )]),
        BindingValueSource::Managed,
    );
    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1);
    assert!(provider.calls().is_empty());
    let events = observer.events().join("\n");
    assert!(events.contains("root.outer.inner"), "events: {events}");
    assert!(events.contains("value must not be bad"), "events: {events}");
}

#[tokio::test]
async fn outer_module_constraint_blocks_nested_inner_consumer_provider_dispatch() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};
    use crate::resource::LiveCompositionAttribute;

    let provider = MockProvider::new();
    let violating = Value::Concrete(ConcreteValue::String("bad".into()));
    let mut outer = pending_module_composition(
        "root.outer",
        vec![("value", violating.clone())],
        vec![module_not_bad_constraint("value")],
    );
    outer.binding = Some(absolute_binding("outer_call"));
    outer.signature.attributes.insert(
        "forwarded".to_string(),
        LiveCompositionAttribute::from_value(
            crate::resource::PublicValue::admit(violating).unwrap(),
            None,
        ),
    );

    let mut inner_resource = make_resource("nested-inner-consumer", &[]);
    inner_resource.set_attr(
        "input",
        Value::root_resource_ref("outer_call", "forwarded", vec![]),
    );
    mark_module_resource(&mut inner_resource, "root.outer.inner");
    let resource_id = inner_resource.id.clone();
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: std::slice::from_ref(&inner_resource),
        compositions: std::slice::from_ref(&outer),
        managed_current: &HashMap::new(),
        data_source_values: &DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    provider.push_create(Ok(ok_state(&resource_id)));
    let mut plan = Plan::new();
    plan.add(create_effect(inner_resource));
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&outer),
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert!(
        provider.calls().is_empty(),
        "the inner provider received the violating forwarded value: {:?}",
        provider.captured_create_resources()
    );
    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 1);
}

#[tokio::test]
async fn module_export_constraint_blocks_top_level_consumer_provider_dispatch() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};
    use crate::resource::LiveCompositionAttribute;

    let provider = MockProvider::new();
    let violating = Value::Concrete(ConcreteValue::String("bad".into()));
    let mut composition = pending_module_composition(
        "root.exporter",
        vec![("value", violating.clone())],
        vec![module_not_bad_constraint("value")],
    );
    composition.binding = Some(absolute_binding("exporter"));
    composition.signature.attributes.insert(
        "forwarded".to_string(),
        LiveCompositionAttribute::from_value(
            crate::resource::PublicValue::admit(violating).unwrap(),
            None,
        ),
    );

    let mut top_level = make_resource("top-level-consumer", &[]);
    top_level.set_attr(
        "input",
        Value::root_resource_ref("exporter", "forwarded", vec![]),
    );
    assert!(top_level.module_source.is_none());
    let resource_id = top_level.id.clone();
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: std::slice::from_ref(&top_level),
        compositions: std::slice::from_ref(&composition),
        managed_current: &HashMap::new(),
        data_source_values: &DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    provider.push_create(Ok(ok_state(&resource_id)));
    let mut plan = Plan::new();
    plan.add(create_effect(top_level));
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert!(
        provider.calls().is_empty(),
        "the top-level provider received the violating module export: {:?}",
        provider.captured_create_resources()
    );
    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 1);
}

#[tokio::test]
async fn repeated_module_violation_blocks_every_dispatch_but_reports_once() {
    let provider = MockProvider::new();
    let composition = pending_module_composition(
        "root.checked",
        vec![(
            "value",
            Value::Concrete(ConcreteValue::String("bad".into())),
        )],
        vec![module_not_bad_constraint("value")],
    );
    let mut first = make_resource("first-blocked-consumer", &[]);
    mark_module_resource(&mut first, "root.checked");
    let mut second = make_resource("second-blocked-consumer", &[]);
    mark_module_resource(&mut second, "root.checked");
    let mut plan = Plan::new();
    plan.add(create_effect(first));
    plan.add(create_effect(second));
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert!(provider.calls().is_empty());
    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 2);
    let events = observer.events().join("\n");
    assert_eq!(
        events.matches("value must not be bad").count(),
        1,
        "the authored violation should only be reported once: {events}"
    );
}

#[tokio::test]
async fn module_constraint_rechecks_after_binding_changes_in_same_apply() {
    use crate::binding_index::BindingValueSource;

    let provider = MockProvider::new();
    let mut first = make_resource("first-module-consumer", &[]);
    mark_module_resource(&mut first, "root.checked");
    let first_id = first.id.clone();
    let updater = make_resource("source", &["first-module-consumer"]);
    let updater_id = updater.id.clone();
    let mut second = make_resource("second-module-consumer", &[]);
    second.set_attr("input", Value::root_resource_ref("source", "value", vec![]));
    second
        .dependencies
        .value_bindings
        .insert(absolute_binding("source"));
    mark_module_resource(&mut second, "root.checked");
    let second_id = second.id.clone();

    let composition = pending_module_composition(
        "root.checked",
        vec![("value", Value::root_resource_ref("source", "value", vec![]))],
        vec![module_not_bad_constraint("value")],
    );
    let mut bindings = ResolvedBindings::default();
    bindings.set(
        "source",
        HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("good".into())),
        )]),
        BindingValueSource::Managed,
    );
    provider.push_create(Ok(ok_state(&first_id)));
    provider.push_create(Ok(State::existing(
        updater_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("bad".into())),
        )])),
    )
    .with_identifier("source-id")));
    provider.push_create(Ok(ok_state(&second_id)));

    let plan = create_plan_from_fixture_resources(vec![first, updater, second]);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.success_count, 2);
    assert_eq!(result.failure_count(), 1);
    assert_eq!(
        provider.calls(),
        vec![
            ("create".to_string(), first_id.to_string()),
            ("create".to_string(), updater_id.to_string()),
        ]
    );
}

#[tokio::test]
async fn unresolved_instance_constraint_waits_for_terminal_sweep() {
    let provider = MockProvider::new();
    let mut resource = make_resource("independent-module-resource", &[]);
    mark_module_resource(&mut resource, "root.checked");
    let resource_id = resource.id.clone();
    let composition = pending_module_composition(
        "root.checked",
        vec![(
            "value",
            Value::root_resource_ref("not-published", "value", vec![]),
        )],
        vec![module_not_bad_constraint("value")],
    );
    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    provider.push_create(Ok(ok_state(&resource_id)));
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 1);
    assert_eq!(
        provider.calls(),
        vec![("create".to_string(), resource_id.to_string())]
    );
    let events = observer.events().join("\n");
    assert!(
        events.contains("still unresolved at end of apply"),
        "events: {events}"
    );
}

#[tokio::test]
async fn unapplied_module_argument_reference_stays_pending_at_early_gate() {
    let provider = MockProvider::new();
    let mut early = make_resource("early-independent-consumer", &[]);
    mark_module_resource(&mut early, "root.checked");
    let early_id = early.id.clone();
    let producer = make_resource("future-producer", &[]);
    let producer_id = producer.id.clone();
    let composition = pending_module_composition(
        "root.checked",
        vec![(
            "value",
            Value::root_resource_ref("future-producer", "value", vec![]),
        )],
        vec![module_not_bad_constraint("value")],
    );

    provider.push_create(Ok(ok_state(&early_id)));
    provider.push_create(Ok(State::existing(
        producer_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("good".into())),
        )])),
    )
    .with_identifier("producer-id")));

    let mut plan = Plan::new();
    plan.add(create_effect(early));
    plan.add(create_effect(producer));
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 2);
    assert_eq!(result.failure_count(), 0);
    assert_eq!(
        provider.calls(),
        vec![
            ("create".to_string(), early_id.to_string()),
            ("create".to_string(), producer_id.to_string()),
        ]
    );
    let events = observer.events().join("\n");
    assert!(
        !events.contains("could not resolve argument"),
        "events: {events}"
    );
}

#[tokio::test]
async fn terminal_module_constraint_sweep_rejects_unconsumed_violation() {
    use crate::binding_index::BindingValueSource;

    let provider = MockProvider::new();
    let composition = pending_module_composition(
        "root.export_only",
        vec![(
            "value",
            Value::root_resource_ref("exported", "value", vec![]),
        )],
        vec![module_not_bad_constraint("value")],
    );
    let mut bindings = ResolvedBindings::default();
    bindings.set(
        "exported",
        HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("bad".into())),
        )]),
        BindingValueSource::Managed,
    );
    let plan = Plan::new();
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 1);
    let events = observer.events().join("\n");
    for expected in [
        "checked_module",
        "root.export_only",
        "value must not be bad",
        "'bad'",
    ] {
        assert!(events.contains(expected), "events: {events}");
    }
}

#[tokio::test]
async fn terminal_module_constraint_sweep_rejects_still_pending_input() {
    let provider = MockProvider::new();
    let composition = pending_module_composition(
        "root.unused",
        vec![(
            "value",
            Value::root_resource_ref("missing", "value", vec![]),
        )],
        vec![module_not_bad_constraint("value")],
    );
    let plan = Plan::new();
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1);
    let events = observer.events().join("\n");
    for expected in [
        "checked_module",
        "root.unused",
        "value must not be bad",
        "still unresolved",
        "missing.value",
    ] {
        assert!(events.contains(expected), "events: {events}");
    }
    assert!(!events.contains("ResourceRef {"), "events: {events}");
}

#[tokio::test]
async fn terminal_pending_constraint_is_silent_after_failed_and_skipped_effects() {
    let provider = MockProvider::new();
    let failed = make_resource("failed", &[]);
    let skipped = make_resource("skipped", &["failed"]);
    provider.push_create(Err(ProviderError::api_error("upstream create failed")));
    let composition = pending_module_composition(
        "root.unused",
        vec![(
            "value",
            Value::root_resource_ref("missing", "value", vec![]),
        )],
        vec![module_not_bad_constraint("value")],
    );
    let plan = create_plan_from_fixture_resources(vec![failed, skipped]);
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    let events = observer.events().join("\n");

    assert_eq!(result.failure_count(), 1, "events: {events}");
    assert_eq!(result.skip_count, 1, "events: {events}");
    assert!(
        events.contains("upstream create failed"),
        "events: {events}"
    );
    assert!(
        !events.contains("still unresolved at end of apply"),
        "the upstream failure already explains the pending input: {events}"
    );
    assert!(
        !events.contains("module_constraint_failed"),
        "pending constraint was double-counted: {events}"
    );
}

#[tokio::test]
async fn terminal_pending_constraint_is_silent_after_failure_without_skips() {
    let provider = MockProvider::new();
    let failed = make_resource("failed-without-dependent", &[]);
    provider.push_create(Err(ProviderError::api_error("standalone create failed")));
    let composition = pending_module_composition(
        "root.unused",
        vec![(
            "value",
            Value::root_resource_ref("missing", "value", vec![]),
        )],
        vec![module_not_bad_constraint("value")],
    );
    let mut plan = Plan::new();
    plan.add(create_effect(failed));
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: std::slice::from_ref(&composition),
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    let events = observer.events().join("\n");

    assert_eq!(result.failure_count(), 1, "events: {events}");
    assert_eq!(result.skip_count, 0, "events: {events}");
    assert!(
        events.contains("standalone create failed"),
        "events: {events}"
    );
    assert!(
        !events.contains("still unresolved at end of apply"),
        "the provider failure already explains the pending input: {events}"
    );
    assert!(
        !events.contains("module_constraint_failed"),
        "pending constraint was double-counted: {events}"
    );
}

#[tokio::test]
async fn terminal_pending_constraint_is_silent_after_skip_without_failure() {
    use crate::wait::predicate::{AttrPath, WaitPredicate};

    let provider = MockProvider::new();
    let target_id = ResourceId::with_identity("test", "wait-target");
    let target_origin = make_resource("wait-target", &[]);
    let resource_origins = HashMap::from([(
        ResolvedResourceId::new(target_origin.id.clone()),
        UnresolvedResource::from_pre_resolve(target_origin),
    )]);
    let pending_state = State::existing(
        target_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "status".to_string(),
            Value::Concrete(ConcreteValue::String("PENDING".into())),
        )])),
    )
    .with_identifier("target-id");
    provider.push_read(Ok(pending_state.clone()));
    let composition = pending_module_composition(
        "root.unused",
        vec![(
            "value",
            Value::root_resource_ref("missing", "value", vec![]),
        )],
        vec![module_not_bad_constraint("value")],
    );
    let mut plan = Plan::new();
    plan.add(Effect::Wait {
        id: ResolvedResourceId::with_identity("__wait", "target_ready"),
        target_id: managed_wait_target(target_id.clone()),
        until: WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<crate::wait::WaitRhs>(
                serde_json::json!({"String": "'READY'"}),
            )
            .unwrap(),
        )
        .unwrap(),
        until_surface: "wait-target.status == READY".to_string(),
        timeout: std::time::Duration::from_secs(60),
        interval: std::time::Duration::from_millis(1),
        explicit_dependencies: Default::default(),
    });
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &resource_origins,
            data_source_origins: &[],
        },
        compositions: std::slice::from_ref(&composition),
        bindings: ResolvedBindings::default(),
        managed_current: crate::resource::current_map_from_states(HashMap::from([(
            target_id,
            pending_state,
        )])),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    let events = observer.events().join("\n");

    assert_eq!(result.failure_count(), 0, "events: {events}");
    assert_eq!(result.skip_count, 1, "events: {events}");
    assert!(events.contains("no mutator remaining"), "events: {events}");
    assert!(
        !events.contains("still unresolved at end of apply"),
        "the skipped effect already explains the pending input: {events}"
    );
    assert!(
        !events.contains("module_constraint_failed"),
        "pending constraint was double-counted: {events}"
    );
}

#[test]
fn module_constraint_resolution_keeps_unavailable_secret_typed() {
    use crate::binding_index::{BindingCompleteness, BindingValueSource};
    use crate::parser::ValidateExpr;

    let hash = crate::value::redact_secrets_in_value(&Value::Deferred(DeferredValue::Secret(
        crate::resource::SecretPayload::from_observation(Value::Concrete(ConcreteValue::String(
            "private".into(),
        ))),
    )))
    .unwrap();
    let mut bindings = ResolvedBindings::default();
    bindings.set_historical_with_completeness(
        "history",
        std::collections::BTreeMap::from([("secret".into(), hash)]),
        BindingValueSource::Managed,
        BindingCompleteness::Complete,
    );
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            for bound in [false, true] {
                let reference = Value::root_resource_ref("history", "secret", vec![]);
                let mut constraint = module_not_bad_constraint("value");
                if bound {
                    let ValidateExpr::Compare { lhs, .. } = &mut constraint.expression else {
                        unreachable!("test comparison constraint");
                    };
                    **lhs = ValidateExpr::BoundArgument {
                        argument: "value".into(),
                        operand: "argument.value".into(),
                        value: reference.clone(),
                    };
                }
                let composition = pending_module_composition(
                    "root.checked",
                    vec![("value", reference)],
                    vec![constraint],
                );
                let gate = ModuleConstraintGate::from_live_compositions(std::slice::from_ref(
                    &composition,
                ));
                for result in [
                    gate.check(&bindings, session),
                    gate.finish(&bindings, true, session),
                ] {
                    let ModuleConstraintGateError::UnavailableSecret(error) = result.unwrap_err()
                    else {
                        panic!(
                            "unavailable secrets must not become evaluated constraint diagnostics"
                        );
                    };
                    assert_eq!(error.composition_id.as_ref(), composition.id.as_inner());
                    assert_eq!(error.error.path(), "history.secret");
                    let mut sink = FailureSink::default();
                    sink.record(
                        &MockObserver::new(),
                        FailureReport::ModuleConstraintResolution(error),
                    );
                    let EffectFailureKind::Execution { error } = sink.failures()[0].kind() else {
                        panic!(
                            "terminal constraint resolution failure must retain its typed error"
                        );
                    };
                    assert!(error.as_error().downcast_ref::<crate::module_resolver::ModuleConstraintResolutionError>().is_some());
                }
            }
        },
    );
}

#[test]
fn terminal_gate_still_reports_decidable_violations_when_pending_is_suppressed() {
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            let composition = pending_module_composition(
                "root.known",
                vec![(
                    "value",
                    Value::Concrete(ConcreteValue::String("bad".into())),
                )],
                vec![module_not_bad_constraint("value")],
            );
            let gate =
                ModuleConstraintGate::from_live_compositions(std::slice::from_ref(&composition));

            let error = gate
                .finish(&ResolvedBindings::default(), false, session)
                .expect_err("a known violation must not be suppressed with pending inputs");

            let ModuleConstraintGateError::Violations(violations) = &error else {
                panic!("expected an evaluated constraint violation: {error:?}");
            };
            assert_eq!(violations.failures().len(), 1);
            assert!(error.to_string().contains("value must not be bad"));
            assert!(!error.to_string().contains("still unresolved"));
        },
    )
}

#[tokio::test]
async fn execute_plan_with_pre_cancelled_token_returns_cancelled_at_t4_or_later() {
    let provider = MockProvider::new();
    let resource = make_resource("one", &[]);

    let mut plan = Plan::new();
    plan.add(create_effect(resource));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let (shutdown, cancel) = shutdown_channel();
    shutdown.request_graceful_shutdown();

    let outcome = execute_plan(&provider, input, &observer, cancel).await;

    match outcome {
        ExecutionOutcome::Cancelled(result) => {
            let result = crate::test_utils::execution_result(result);
            assert_eq!(result.success_count, 0);
            assert!(result.applied_states.is_empty());
            assert!(provider.calls().is_empty());
        }
        ExecutionOutcome::Completed(_) => panic!("pre-cancelled execution returned Completed"),
    }
}

#[tokio::test]
async fn cancelled_skip_batch_publishes_one_cumulative_checkpoint() {
    let provider = MockProvider::new();
    let plan = create_independent_create_plan(["one", "two", "three"]);
    let published_skip_counts = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&published_skip_counts);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::new(move |snapshot| {
            crate::test_utils::acknowledge_checkpoint(snapshot.as_ref())
                .expect("fixture state write contains its create records");

            recorded.lock().unwrap().push(snapshot.skip_count);
        }),
    };
    let (trigger, shutdown) = shutdown_channel();
    trigger.request_graceful_shutdown();

    let outcome = execute_plan(&provider, input, &MockObserver::new(), shutdown).await;

    let ExecutionOutcome::Cancelled(result) = outcome else {
        panic!("pre-cancelled execution must return Cancelled")
    };
    let result = crate::test_utils::execution_result(result);
    assert_eq!(result.skip_count, 3);
    assert_eq!(
        *published_skip_counts.lock().unwrap(),
        [3],
        "one loop batch must publish one cumulative snapshot"
    );
}

#[tokio::test]
async fn execute_plan_with_empty_plan_and_pre_cancelled_token_returns_completed() {
    let provider = MockProvider::new();
    let plan = Plan::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();
    let (shutdown, cancel) = shutdown_channel();
    shutdown.request_graceful_shutdown();

    let outcome = execute_plan(&provider, input, &observer, cancel).await;

    match outcome {
        ExecutionOutcome::Completed(result) => {
            let result = crate::test_utils::execution_result(result);
            assert_eq!(result.success_count, 0);
            assert_eq!(result.skip_count, 0);
        }
        ExecutionOutcome::Cancelled(_) => panic!("empty pre-cancelled plan returned Cancelled"),
    }
}

#[tokio::test(start_paused = true)]
async fn execute_plan_cancelled_after_three_completed_keeps_in_flight_and_drops_pending() {
    let provider = DelayedCountingProvider::new(std::time::Duration::from_millis(1));
    let observer = CancelsAfterSuccesses::new(3);
    let cancel = observer.token();
    let plan = create_independent_create_plan(["r1", "r2", "r3", "r4", "r5"]);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let outcome = execute_plan(&provider, input, &observer, cancel).await;

    let result = match outcome {
        ExecutionOutcome::Cancelled(result) => result.into_result_for_test(),
        ExecutionOutcome::Completed(_) => panic!("cancelled run returned Completed"),
    };
    assert_eq!(result.applied_states.len(), 3);
    assert_eq!(provider.started_names(), vec!["r1", "r2", "r3"]);
}

#[tokio::test]
async fn execute_plan_cancels_in_flight_wait_effect_promptly() {
    use crate::wait::predicate::{AttrPath, WaitPredicate};

    let provider = PendingWaitProvider::new();
    let observer = CancelsWhenWaitStarted::new("cert_ready");
    let cancel = observer.token();

    let cert = make_resource("cert", &[]);
    let cert_id = cert.id.clone();
    let mut dist = make_resource("dist", &[]);
    dist.set_attr(
        "ref_cert_ready".to_string(),
        Value::root_resource_ref("cert_ready".to_string(), "id".to_string(), vec![]),
    );
    dist.dependencies.value_bindings = [absolute_binding("cert_ready")].into_iter().collect();
    let mut plan = Plan::new();
    plan.add(create_effect(cert.clone()));
    plan.add(Effect::Wait {
        id: ResolvedResourceId::with_identity("__wait", "cert_ready"),
        target_id: managed_wait_target(cert_id),
        until: WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<crate::wait::WaitRhs>(
                serde_json::json!({"String": "'READY'"}),
            )
            .unwrap(),
        )
        .unwrap(),
        until_surface: "cert.status == READY".to_string(),
        timeout: std::time::Duration::from_secs(60),
        interval: std::time::Duration::from_secs(60),
        explicit_dependencies: Default::default(),
    });
    plan.add(create_effect(dist));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let outcome = execute_plan(&provider, input, &observer, cancel).await;

    let result = match outcome {
        ExecutionOutcome::Cancelled(result) => result.into_result_for_test(),
        ExecutionOutcome::Completed(_) => panic!("cancelled wait returned Completed"),
    };
    assert_eq!(result.success_count, 1, "the completed Create is preserved");
    assert_eq!(
        result.skip_count, 2,
        "the in-flight Wait and suppressed downstream Create are skipped"
    );
    assert!(
        provider.read_count() > 0,
        "wait should have polled at least once"
    );
}

#[tokio::test]
async fn execute_plan_cancelled_wait_emits_cancelled_skip_not_unsatisfiable() {
    use crate::wait::predicate::{AttrPath, WaitPredicate};

    let provider = PendingWaitProvider::new();
    let observer = RecordingCancelsWhenWaitStarted::new("cert_ready");
    let cancel = observer.token();

    let cert = make_resource("cert", &[]);
    let cert_id = cert.id.clone();
    let mut dist = make_resource("dist", &[]);
    dist.set_attr(
        "ref_cert_ready".to_string(),
        Value::root_resource_ref("cert_ready".to_string(), "id".to_string(), vec![]),
    );
    dist.dependencies.value_bindings = [absolute_binding("cert_ready")].into_iter().collect();

    let mut plan = Plan::new();
    plan.add(create_effect(cert.clone()));
    plan.add(Effect::Wait {
        id: ResolvedResourceId::with_identity("__wait", "cert_ready"),
        target_id: managed_wait_target(cert_id),
        until: WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<crate::wait::WaitRhs>(
                serde_json::json!({"String": "'READY'"}),
            )
            .unwrap(),
        )
        .unwrap(),
        until_surface: "cert.status == READY".to_string(),
        timeout: std::time::Duration::from_secs(60),
        interval: std::time::Duration::from_secs(60),
        explicit_dependencies: Default::default(),
    });
    plan.add(create_effect(dist));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let outcome = execute_plan(&provider, input, &observer, cancel).await;

    let result = match outcome {
        ExecutionOutcome::Cancelled(result) => result.into_result_for_test(),
        ExecutionOutcome::Completed(_) => panic!("cancelled wait returned Completed"),
    };
    let events = observer.events();
    assert!(
        events.iter().any(|event| event == "succeeded:test.cert"),
        "cert create should succeed before cancellation; events: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event == "skipped:test.cert:cancelled"),
        "in-flight Wait should be skipped as cancelled; events: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event == "skipped:test.dist:cancelled"),
        "downstream Create should be skipped as cancelled; events: {events:?}"
    );
    assert!(
        events.iter().all(|event| !event.contains("unsatisfiable")),
        "cancelled Wait must not be reported as unsatisfiable; events: {events:?}"
    );
    assert!(
        events
            .iter()
            .all(|event| !event.contains("dependency 'cert_ready' failed")),
        "cancelled Wait must not mark its binding failed; events: {events:?}"
    );
    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 0);
    assert_eq!(result.skip_count, 2);
}

#[tokio::test(start_paused = true)]
async fn execute_plan_cancelled_while_effect_in_flight_records_that_effect() {
    let provider = DelayedCountingProvider::new(std::time::Duration::ZERO)
        .with_delay("r2", std::time::Duration::from_millis(10));
    let observer = CancelsWhenStarted::new("r2");
    let cancel = observer.token();
    let plan = create_independent_create_plan(["r1", "r2", "r3"]);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let outcome = execute_plan(&provider, input, &observer, cancel).await;

    let result = match outcome {
        ExecutionOutcome::Cancelled(result) => result.into_result_for_test(),
        ExecutionOutcome::Completed(_) => panic!("cancelled run returned Completed"),
    };
    assert!(
        result
            .applied_states
            .contains_key(&ResourceId::with_identity("test", "r2"))
    );
    assert_eq!(provider.started_names(), vec!["r1", "r2"]);
}

#[tokio::test(start_paused = true)]
async fn execute_plan_cleanup_priority_abandons_in_flight_and_keeps_completed_effects() {
    let provider = DelayedCountingProvider::new(std::time::Duration::ZERO)
        .with_delay("r2", std::time::Duration::from_secs(60))
        .with_delay("r3", std::time::Duration::from_secs(60));
    let observer = CancelsWhenStarted::with_cleanup_priority("r3");
    let shutdown = observer.token();
    let plan = create_independent_create_plan(["r1", "r2", "r3"]);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(2).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let outcome = execute_plan(&provider, input, &observer, shutdown).await;
    let result = match outcome {
        ExecutionOutcome::Cancelled(result) => result.into_result_for_test(),
        ExecutionOutcome::Completed(_) => panic!("cleanup-priority run returned Completed"),
    };

    assert!(
        result
            .applied_states
            .contains_key(&ResourceId::with_identity("test", "r1")),
        "the effect completed before escalation must remain available for state writeback"
    );
    assert!(
        matches!(
            result
                .applied_states
                .get(&ResourceId::with_identity("test", "r2")),
            Some(Applied::CreateOutcomeUnknown(_))
        ),
        "the abandoned in-flight effect has no trustworthy completion result"
    );
    assert!(
        matches!(
            result
                .applied_states
                .get(&ResourceId::with_identity("test", "r3")),
            Some(Applied::CreateOutcomeUnknown(_))
        ),
        "the second abandoned in-flight effect has no trustworthy completion result"
    );
    assert_eq!(provider.started_names(), vec!["r1", "r2", "r3"]);
    assert_eq!(result.interrupted_count, 2);
    let interrupted: Vec<_> = observer
        .events()
        .into_iter()
        .filter(|event| event.starts_with("interrupted:"))
        .collect();
    assert_eq!(
        interrupted,
        ["interrupted:test.r2:2/3", "interrupted:test.r3:3/3"],
        "started, abandoned effects must be interrupted in effect-index order"
    );
}

#[tokio::test(start_paused = true)]
async fn cleanup_abandonment_preserves_sent_update_in_checkpoint_and_final_result() {
    let provider = YieldingUpdateProvider::pending();
    let observer = CancelsWhenStarted::with_cleanup_priority("target");
    let shutdown = observer.token();
    let resource = make_resource("target", &[]);
    let id = resource.id.clone();
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        from: Box::new(ok_state(&id)),
        identifier: fixture_applied_identifier("target-id"),
        to: resolved(resource),
        changed_attributes: vec!["comment".into()],
    });
    let snapshots = Arc::new(Mutex::new(Vec::new()));
    let published = snapshots.clone();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::new(move |checkpoint| {
            published.lock().unwrap().push(checkpoint);
        }),
    };

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        execute_plan(&provider, input, &observer, shutdown),
    )
    .await
    .expect("cleanup priority did not abandon the pending update");
    let result = match outcome {
        ExecutionOutcome::Cancelled(result) => result.into_result_for_test(),
        ExecutionOutcome::Completed(_) => panic!("cleanup-priority run returned Completed"),
    };

    assert_eq!(provider.max_active(), 1);
    assert_eq!(result.interrupted_count, 1);
    assert!(result.applied_states.is_empty());
    assert!(result.sent_updates.contains(&id));
    let snapshots = snapshots.lock().unwrap();
    assert!(snapshots.last().unwrap().sent_updates.contains(&id));
}

#[tokio::test(start_paused = true)]
async fn cleanup_abandonment_checkpoints_unknown_outcome_after_guest_egress() {
    let provider = DelayedCountingProvider::new(std::time::Duration::from_secs(60))
        .with_guest_egress("unknown");
    let observer = CancelsWhenStarted::with_cleanup_priority("unknown");
    let shutdown = observer.token();
    let plan = create_independent_create_plan(["unknown"]);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = match execute_plan(&provider, input, &observer, shutdown).await {
        ExecutionOutcome::Cancelled(result) => result.into_result_for_test(),
        ExecutionOutcome::Completed(_) => panic!("cleanup-priority run returned Completed"),
    };
    let id = ResourceId::with_identity("test", "unknown");
    assert!(matches!(
        result.applied_states.get(&id),
        Some(Applied::CreateOutcomeUnknown(unknown)) if unknown.id() == &id
    ));
    assert_eq!(result.interrupted_count, 1);
}

#[tokio::test]
async fn execute_plan_harvests_ready_effect_before_cleanup_priority() {
    let (trigger, shutdown) = shutdown_channel();
    let provider = ControlledReadyCreateProvider::new();
    let resource = make_resource("ready", &[]);
    let id = resource.id.clone();
    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let execution = execute_plan(&provider, input, &observer, shutdown);
    tokio::pin!(execution);
    tokio::select! {
        _ = provider.started.notified() => {}
        outcome = &mut execution => panic!("execution completed before the provider was released: {}", matches!(outcome, ExecutionOutcome::Completed(_))),
    }

    provider.complete();
    trigger.prioritize_cleanup();
    let outcome = execution.await;
    let result = match outcome {
        ExecutionOutcome::Cancelled(result) => result.into_result_for_test(),
        ExecutionOutcome::Completed(_) => panic!("cleanup-priority run returned Completed"),
    };

    assert_eq!(result.success_count, 1);
    assert!(
        result.applied_states.contains_key(&id),
        "a provider result that was already ready must be harvested before shutdown"
    );
}

#[tokio::test(start_paused = true)]
async fn execute_plan_cleanup_priority_abandons_a_pending_failure_refresh() {
    let provider = PendingRefreshProvider;
    let mut desired = make_resource("target", &[]);
    desired.set_attr("value", Value::Concrete(ConcreteValue::Int(2)));
    let id = desired.id.clone();
    let current = State::existing(
        id,
        crate::test_support::snapshot_attributes(HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::Int(1)),
        )])),
    )
    .with_identifier("target-id");
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("target-id"),
        from: Box::new(current),
        to: resolved(desired),
        changed_attributes: vec!["value".to_string()],
    });
    let (trigger, shutdown) = shutdown_channel();
    let observer = PrioritizeCleanupOnRefresh { trigger };
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        execute_plan(&provider, input, &observer, shutdown),
    )
    .await
    .expect("cleanup priority did not abandon the pending failure refresh");

    assert!(matches!(outcome, ExecutionOutcome::Cancelled(_)));
}

#[tokio::test(start_paused = true)]
async fn failed_update_with_pending_recovery_is_not_settled_by_the_next_checkpoint() {
    let mut desired = make_resource("target", &[]);
    desired.set_attr("value", Value::Concrete(ConcreteValue::Int(2)));
    let id = desired.id.clone();
    let current = State::existing(
        id,
        crate::test_support::snapshot_attributes(HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::Int(1)),
        )])),
    )
    .with_identifier("target-id");
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("target-id"),
        from: Box::new(current),
        to: resolved(desired),
        changed_attributes: vec!["value".to_string()],
    });
    let checked = checked_fixture_plan(&plan);
    let mut provider = crate::provider::ProviderBoundary::fixture(PendingRefreshProvider);
    provider.set_fixture_session(
        checked
            .provider_plan()
            .test_session("pending-refresh", None, None),
        &TEST_SCHEMAS,
    );
    let log = provider.mutation_log().clone();
    let checkpoint_log = log.clone();
    let checkpoints = Arc::new(AtomicUsize::new(0));
    let observed_checkpoints = Arc::clone(&checkpoints);
    let (trigger, shutdown) = shutdown_channel();
    let observer = PrioritizeCleanupOnRefresh { trigger };
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked,
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::new(move |checkpoint| {
            crate::test_utils::acknowledge_checkpoint(&checkpoint).unwrap();
            if checkpoint.failure_count() == 0 {
                return;
            }
            checkpoint
                .mutation_mark()
                .expect("initial settled mark")
                .confirm(&crate::state_document::StateWritten);
            let unsaved = checkpoint_log.unsaved();
            assert_eq!(
                unsaved.len(),
                1,
                "a pending recovery read cannot confirm the update"
            );
            assert_eq!(unsaved[0].operation, MutationOperation::Update);
            assert!(unsaved[0].answered);
            observed_checkpoints.fetch_add(1, Ordering::SeqCst);
        }),
    };

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        execute_live_plan_for_test(&provider, input, &observer, shutdown),
    )
    .await
    .expect("cleanup priority did not abandon the pending failure refresh");

    let ExecutionOutcome::Cancelled(owner) = outcome else {
        panic!("recovery read must be abandoned")
    };
    let final_checkpoint = owner.finish();
    assert!(checkpoints.load(Ordering::SeqCst) > 0);
    final_checkpoint
        .mutation_mark()
        .unwrap()
        .confirm(&crate::state_document::StateWritten);
    assert_eq!(
        log.unsaved().len(),
        1,
        "final writeback must retain the unsettled update"
    );
}

#[tokio::test]
async fn test_simple_create() {
    let provider = MockProvider::new();
    let resource = make_resource("a", &[]);
    let rid = resource.id.clone();

    let mut plan = Plan::new();
    plan.add(create_effect(resource));

    provider.push_create(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 0);
    assert!(
        observer
            .events()
            .iter()
            .any(|e| e.starts_with("succeeded:"))
    );
}

#[tokio::test]
async fn partial_create_records_state_and_diagnostic() {
    let provider = MockProvider::new();
    let resource = make_resource("a", &[]);
    let rid = resource.id.clone();
    let diagnostic = crate::provider::PartialReadDiagnostic::new(
        "mock partial create".into(),
        (vec!["computed".to_string()])
            .try_into()
            .expect("nonempty partial attributes"),
    );

    let mut plan = Plan::new();
    plan.add(create_effect(resource));

    provider.push_create_outcome(Ok(crate::provider::CreateOutcome::partial_success(
        applied_state_for_test(ok_state(&rid)),
        crate::provider_text::ProviderDiagnostic::message("mock partial create".into()),
        (vec!["computed".to_string()])
            .try_into()
            .expect("nonempty partial attributes"),
    )));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 0);
    assert_eq!(result.partial_count, 1);
    assert!(result.applied_states.contains_key(&rid));
    assert_eq!(result.partial_diagnostics, vec![(rid, diagnostic)]);
    assert!(observer.events().iter().any(|e| e.starts_with("partial:")));
}

/// carina#3060: the apply execution path must re-apply the provider
/// normalizer after reference re-resolution, before building the
/// provider request. Plan-time normalization is undone when the
/// executor rebuilds attributes from the (un-normalized) source, so
/// without a re-normalize the provider receives the raw DSL spelling.
///
/// This exercises the *apply path* (`execute_plan`), not
/// `normalize_desired` in isolation — the gap the prior
/// carina-provider-aws#316 unit test missed.
#[tokio::test]
async fn test_apply_renormalizes_after_resolution() {
    let provider = MockProvider::new();
    let mut resource = make_resource("a", &[]);
    // The DSL spelling a provider normalizer would canonicalize at
    // plan time. The executor must re-canonicalize it on the apply
    // path so the provider never sees `"raw_dsl"`.
    resource.set_attr(
        "marker",
        Value::Concrete(ConcreteValue::String("raw_dsl".into())),
    );
    let rid = resource.id.clone();

    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    provider.push_create(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &crate::provider::ConfiguredNormalizer::fixture(&CanonicalizingNormalizer),
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let captured = provider.captured_create_resources();
    assert_eq!(captured.len(), 1);
    crate::assert_differ_eq!(
        captured[0].get_attr("marker"),
        Some(&Value::Concrete(ConcreteValue::String("CANONICAL".into()))),
        "apply path must re-run normalize_desired so the provider \
         receives the canonical value, not the raw DSL spelling"
    );
}

/// Normalization does not widen a destination declaration. An unchanged
/// plan literal must still pass final membership when another slot resolves.
#[tokio::test]
async fn apply_gate_revalidates_plan_normalized_literal() {
    use crate::binding_index::BindingValueSource;

    let provider = MockProvider::new();
    let mut source = make_resource("normalized-literal", &[]);
    source.set_attr(
        "marker",
        Value::Concrete(ConcreteValue::String("raw_dsl".into())),
    );
    source.set_attr(
        "runtime",
        Value::root_resource_ref("runtime-value", "value", vec![]),
    );
    let id = source.id.clone();

    // This is the resource persisted in the plan after normalize_desired.
    let mut planned = source.clone();
    planned.set_attr(
        "marker",
        Value::Concrete(ConcreteValue::String("CANONICAL".into())),
    );

    let mut plan = Plan::new();
    plan.add(create_effect(planned));
    provider.push_create(Ok(ok_state(&id)));

    let unresolved = HashMap::from([(
        ResolvedResourceId::new(id.clone()),
        UnresolvedResource::from_pre_resolve(source),
    )]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("test")
            .attribute(
                PatternAttributeSchema::optional(
                    "marker",
                    PatternAttributeType::refined_string(
                        None,
                        Some(crate::schema::PatternSpec::new(
                            "^raw_dsl$".to_string(),
                            crate::schema::PatternMatch::Full,
                        )),
                        None,
                        None,
                    ),
                )
                .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("runtime", PatternAttributeType::string()).build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    let mut bindings = ResolvedBindings::default();
    bindings.set(
        "runtime-value",
        HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("known-at-apply".into())),
        )]),
        BindingValueSource::Managed,
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &unresolved,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &crate::provider::ConfiguredNormalizer::fixture(&CanonicalizingNormalizer),
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    let events = observer.events().join("\n");

    assert!(events.contains("provider normalization"), "{events}");
    assert_eq!(result.failure_count(), 1, "{events}");
    assert_eq!(result.success_count, 0);
    assert!(
        provider.calls().is_empty(),
        "invalid final literal reached dispatch"
    );
}

/// A plan-normalized effect is invalid executor input unless its authored
/// pre-normalization snapshot accompanies it. Treating a missing snapshot as
/// authored silently turns the apply gate back into a full check of normalized
/// values.
#[tokio::test]
async fn plan_normalized_resource_without_authored_origin_is_an_invariant_error() {
    let provider = MockProvider::new();
    let mut planned = make_resource("missing-origin", &[]);
    planned.set_attr(
        "marker",
        Value::Concrete(ConcreteValue::String("CANONICAL".into())),
    );
    let id = planned.id.clone();
    provider.push_create(Ok(ok_state(&id)));

    let mut plan = Plan::new();
    plan.add(create_effect(planned));

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("test").attribute(
            PatternAttributeSchema::optional(
                "marker",
                PatternAttributeType::refined_string(
                    None,
                    Some(crate::schema::PatternSpec::new(
                        "^raw_dsl$".to_string(),
                        crate::schema::PatternMatch::Full,
                    )),
                    None,
                    None,
                ),
            )
            .build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    let resource_origins = HashMap::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &resource_origins,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    let events = observer.events().join("\n");

    assert_eq!(result.failure_count(), 1);
    assert!(
        events.contains("missing authored value origin for plan-normalized resource"),
        "expected an executor invariant error, got: {events}"
    );
    assert!(provider.captured_create_resources().is_empty());
}

/// Saved plans carry canonical provider input plus the authored source used to
/// identify which attributes became known at apply. A literal canonicalized at
/// plan time must not be rechecked merely because a sibling reference resolves.
#[tokio::test]
async fn apply_gate_revalidates_plan_normalized_data_source_literal() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};

    let provider = MockProvider::new();
    let producer = make_resource("data-source-origin-producer", &[]);
    let producer_id = producer.id.clone();

    let mut authored = DataSource::with_provider("test", "Lookup", "origin-check", None);
    authored.binding = Some(absolute_binding("origin-check"));
    authored.set_attr(
        "marker",
        Value::Concrete(ConcreteValue::String("raw_dsl".into())),
    );
    authored.set_attr(
        "runtime",
        Value::root_resource_ref("data-source-origin-producer", "value", vec![]),
    );
    let data_source_id = authored.id.clone();

    let mut planned = authored.clone();
    planned.set_attr(
        "marker",
        Value::Concrete(ConcreteValue::String("CANONICAL".into())),
    );

    provider.push_create(Ok(State::existing(
        producer_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("known-at-apply".into())),
        )])),
    )
    .with_identifier("producer-id")));
    provider.push_read(Ok(
        State::existing(data_source_id.clone(), HashMap::new()).with_identifier("lookup-id")
    ));

    let (mut resolved_managed, mut resolved_data_sources) = resolved_fixture_graph(
        std::slice::from_ref(&producer),
        std::slice::from_ref(&planned),
    );
    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved_managed.remove(0)));
    plan.add(Effect::Read {
        resource: resolved_data_sources.remove(0),
    });

    let executable_data_source_values =
        executable_deferred_data_source_values(std::slice::from_ref(&authored));
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: std::slice::from_ref(&producer),
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &test_data_source_values::<crate::resource::SnapshotLeaf>(
            std::slice::from_ref(&authored),
            &HashMap::new(),
        ),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let resource_origins = HashMap::from([(
        ResolvedResourceId::new(producer_id.clone()),
        UnresolvedResource::from_pre_resolve(producer.clone()),
    )]);
    let data_source_origins = [authored];
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "test",
        (PatternResourceSchema::new("Lookup")
            .as_data_source()
            .attribute(
                PatternAttributeSchema::optional(
                    "marker",
                    PatternAttributeType::refined_string(
                        None,
                        Some(crate::schema::PatternSpec::new(
                            "^raw_dsl$".to_string(),
                            crate::schema::PatternMatch::Full,
                        )),
                        None,
                        None,
                    ),
                )
                .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("runtime", PatternAttributeType::string()).build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &resource_origins,
            data_source_origins: &data_source_origins
                .iter()
                .cloned()
                .map(DataSource::into_value_snapshot)
                .collect::<Vec<_>>(),
        },
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: executable_data_source_values,
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    let events = observer.events().join("\n");

    assert_eq!(result.failure_count(), 1, "{events}");
    assert_eq!(
        result.success_count, 1,
        "the valid producer remains recoverable: {events}"
    );
    assert!(provider.captured_data_source_reads().is_empty());
    assert!(events.contains("provider normalization"), "{events}");
}

/// carina#3063: the apply path must re-apply host schema canonicalization, not
/// just `normalize_desired`. Apply re-resolves from the authored source;
/// without this stage the provider would receive an unresolved identifier.
#[tokio::test]
async fn test_apply_reapplies_host_enum_canonicalization() {
    let provider = MockProvider::new();
    // `id.provider = "test"` so the per-resource factory lookup finds
    // `AliasFactory` (whose `name()` is `"test"`).
    let mut resource = Resource::with_provider("test", "sg", "a", None);
    resource.binding = Some(absolute_binding("a"));
    // Authored parser shape: a typed namespaced DSL enum identifier.
    resource.set_attr(
        "ip_protocol",
        Value::Concrete(ConcreteValue::enum_identifier(
            "test.ec2.SecurityGroup.IpProtocol.all",
        )),
    );
    let rid = resource.id.clone();

    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    provider.push_create(Ok(ok_state(&rid)));

    let factories: Vec<Box<dyn ProviderFactory>> = vec![Box::new(AliasFactory)];
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &factories,
        schemas: &ALIAS_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let captured = provider.captured_create_resources();
    assert_eq!(captured.len(), 1);
    assert!(
        matches!(
            captured[0].get_attr("ip_protocol"),
            Some(Value::Concrete(ConcreteValue::CanonicalEnum(canonical)))
                if canonical.identity().to_string() == "test.ec2.SecurityGroup.IpProtocol"
                    && canonical.api_value() == "all"
        ),
        "apply path must re-apply typed enum resolution"
    );
}

/// carina#3063, Update path: host enum canonicalization must be re-applied on
/// Update too, not just Create. The patch is built from the re-resolved `to`;
/// without the apply-path pass it would carry the unresolved DSL form.
#[tokio::test]
async fn test_apply_reapplies_host_enum_canonicalization_update_path() {
    let provider = MockProvider::new();
    let mut to_resource = Resource::with_provider("test", "sg", "a", None);
    to_resource.binding = Some(absolute_binding("a"));
    to_resource.set_attr(
        "ip_protocol",
        Value::Concrete(ConcreteValue::enum_identifier(
            "test.ec2.SecurityGroup.IpProtocol.all",
        )),
    );
    let rid = to_resource.id.clone();

    let mut from_attrs = HashMap::new();
    from_attrs.insert(
        "ip_protocol".to_string(),
        Value::Concrete(ConcreteValue::String("tcp".into())),
    );
    let from_state = State::existing(
        rid.clone(),
        crate::test_support::snapshot_attributes(from_attrs),
    )
    .with_identifier("id-123");

    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("id-123"),
        from: Box::new(from_state),
        to: resolved(to_resource),
        changed_attributes: vec!["ip_protocol".to_string()],
    });
    provider.push_update(Ok(ok_state(&rid)));

    let factories: Vec<Box<dyn ProviderFactory>> = vec![Box::new(AliasFactory)];
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &factories,
        schemas: &ALIAS_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let reqs = provider.captured_update_requests();
    assert_eq!(reqs.len(), 1);
    let op = reqs[0]
        .patch()
        .ops
        .iter()
        .find(|op| op.key() == "ip_protocol")
        .expect("patch must contain the changed `ip_protocol` attribute");
    assert!(
        matches!(
            op.sent_value(),
            Some(crate::resource::Value::Concrete(crate::resource::ConcreteValue::CanonicalEnum(canonical)))
                if canonical.identity().to_string() == "test.ec2.SecurityGroup.IpProtocol"
                    && canonical.api_value() == "all"
        ),
        "Update patch must carry the schema-resolved enum value"
    );
}

/// carina#3063, canonicalize stage (plan pipeline stage 1): the apply
/// path must also re-apply `canonicalize_resources_with_schemas`. With
/// a schema declaring `subject` as `Union[String, list(String)]`, a
/// scalar string must reach the provider canonicalized to a
/// single-element `StringList` — the same coercion the plan path does
/// (#2481/#2511), undone by apply-time re-resolution without this.
#[tokio::test]
async fn test_apply_reapplies_canonicalize_stage() {
    let provider = MockProvider::new();
    let mut resource = Resource::with_provider("test", "sg", "a", None);
    resource.binding = Some(absolute_binding("a"));
    resource.set_attr(
        "subject",
        Value::Concrete(ConcreteValue::String("repo:foo:*".into())),
    );
    let rid = resource.id.clone();

    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    provider.push_create(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &CANON_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let captured = provider.captured_create_resources();
    assert_eq!(captured.len(), 1);
    crate::assert_differ_eq!(
        captured[0].get_attr("subject"),
        Some(&Value::Concrete(ConcreteValue::StringList(vec![
            "repo:foo:*".into()
        ]))),
        "apply path must re-apply the canonicalize stage so a scalar in \
         a Union[String,list] field reaches the provider as StringList"
    );
}

/// carina#3060, Update path (the path closest to the aws#315 symptom —
/// `aws.s3.BucketPolicy` failed on *Update*, not Create). The
/// `UpdateRequest.patch` is built from the re-resolved `to`; without
/// the apply-path re-normalize the patch would carry the raw DSL
/// spelling and the provider would reject it (`MalformedPolicy`).
#[tokio::test]
async fn test_apply_renormalizes_update_path() {
    let provider = MockProvider::new();
    let mut to_resource = make_resource("a", &[]);
    to_resource.set_attr(
        "marker",
        Value::Concrete(ConcreteValue::String("raw_dsl".into())),
    );
    let rid = to_resource.id.clone();

    let mut from_attrs = HashMap::new();
    from_attrs.insert(
        "marker".to_string(),
        Value::Concrete(ConcreteValue::String("old".into())),
    );
    let from_state = State::existing(
        rid.clone(),
        crate::test_support::snapshot_attributes(from_attrs),
    )
    .with_identifier("id-123");

    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("id-123"),
        from: Box::new(from_state),
        to: resolved(to_resource),
        changed_attributes: vec!["marker".to_string()],
    });
    provider.push_update(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &crate::provider::ConfiguredNormalizer::fixture(&CanonicalizingNormalizer),
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let reqs = provider.captured_update_requests();
    assert_eq!(reqs.len(), 1);
    let marker_op = reqs[0]
        .patch()
        .ops
        .iter()
        .find(|op| op.key() == "marker")
        .expect("patch must contain the changed `marker` attribute");
    crate::assert_differ_eq!(
        marker_op.sent_value(),
        Some(&Value::Concrete(ConcreteValue::String("CANONICAL".into()))),
        "Update patch must carry the re-normalized value, not raw DSL"
    );
}

#[tokio::test]
async fn test_apply_update_patch_preserves_provider_default_tags() {
    let provider = MockProvider::new();
    let mut to_resource = Resource::with_provider("test", "test", "tagged", None);
    let rid = to_resource.id.clone();
    let mut desired_tags = indexmap::IndexMap::new();
    desired_tags.insert(
        "Name".to_string(),
        Value::Concrete(ConcreteValue::String("v1".into())),
    );
    to_resource.set_attr("tags", Value::Concrete(ConcreteValue::Map(desired_tags)));

    let mut current_tags = indexmap::IndexMap::new();
    current_tags.insert(
        "Name".to_string(),
        Value::Concrete(ConcreteValue::String("old".into())),
    );
    current_tags.insert(
        "ManagedBy".to_string(),
        Value::Concrete(ConcreteValue::String("carina".into())),
    );
    current_tags.insert(
        "Project".to_string(),
        Value::Concrete(ConcreteValue::String("issue-3480".into())),
    );
    let mut from_attrs = HashMap::new();
    from_attrs.insert(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(current_tags)),
    );
    let from_state = State::existing(
        rid.clone(),
        crate::test_support::snapshot_attributes(from_attrs),
    )
    .with_identifier("id-123");

    let mut default_tags = indexmap::IndexMap::new();
    default_tags.insert(
        "ManagedBy".to_string(),
        Value::Concrete(ConcreteValue::String("carina".into())),
    );
    default_tags.insert(
        "Project".to_string(),
        Value::Concrete(ConcreteValue::String("issue-3480".into())),
    );
    let provider_configs = vec![provider_config_with_default_tags(default_tags)];

    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("id-123"),
        from: Box::new(from_state),
        to: resolved(to_resource),
        changed_attributes: vec!["tags".to_string()],
    });
    provider.push_update(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&provider_configs),
        factories: &[],
        schemas: &DEFAULT_TAG_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let reqs = provider.captured_update_requests();
    assert_eq!(reqs.len(), 1);
    let tags_op = reqs[0]
        .patch()
        .ops
        .iter()
        .find(|op| op.key() == "tags")
        .expect("patch must contain the changed `tags` attribute");
    let Some(crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(tags))) =
        tags_op.sent_value()
    else {
        panic!(
            "expected tags Replace value to be a map, got {:?}",
            tags_op.sent_value()
        );
    };
    crate::assert_differ_eq!(
        tags.get("Name"),
        Some(&Value::Concrete(ConcreteValue::String("v1".into())))
    );
    crate::assert_differ_eq!(
        tags.get("ManagedBy"),
        Some(&Value::Concrete(ConcreteValue::String("carina".into())))
    );
    crate::assert_differ_eq!(
        tags.get("Project"),
        Some(&Value::Concrete(ConcreteValue::String("issue-3480".into())))
    );
}

#[tokio::test]
async fn wire_boundary_executor_never_dispatches_non_wire_desired_values() {
    for operation in ["create", "resume_create", "update", "read"] {
        let provider = MockProvider::new();
        let resource = Resource::with_provider("test", "test", "wire-boundary", None);
        let id = resource.id.clone();
        let invalid = Value::Concrete(ConcreteValue::Duration(std::time::Duration::from_secs(
            u64::MAX,
        )));
        let configs = [provider_config_with_default_tags(indexmap::IndexMap::from(
            [("unrelated".into(), invalid.clone())],
        ))];
        let mut plan = Plan::new();
        let mut managed_current = HashMap::new();
        let mut data_source_values = ExecutableDataSourceValues::empty();
        match operation {
            "create" => {
                plan.add(create_effect(resource));
                provider.push_create(Ok(ok_state(&id)));
            }
            "resume_create" => {
                let pending = persisted_unissued_create_for_executor(&id);
                plan.add(Effect::ResumeCreate {
                    resource: resolved(resource),
                    started_at: pending.started_at().clone(),
                });
                managed_current.insert(id.clone(), Current::CreateInFlight(pending));
                provider.push_resume(ResumeFixture::Resumed);
            }
            "update" => {
                plan.add(Effect::Update {
                    from: Box::new(ok_state(&id)),
                    identifier: crate::effect::fixture_applied_identifier("id-123"),
                    to: resolved(resource),
                    changed_attributes: vec!["name".into()],
                });
                provider.push_update(Ok(ok_state(&id)));
            }
            "read" => {
                let mut data = DataSource::with_provider("test", "test", "wire-boundary", None);
                data.attributes.insert("unread".into(), invalid);
                data_source_values =
                    executable_deferred_data_source_values(std::slice::from_ref(&data));
                plan.add(Effect::Read {
                    resource: resolved_data_source(data),
                });
                provider.push_read(Ok(ok_state(&id)));
            }
            _ => unreachable!(),
        }
        let input = ExecutionInput {
            observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
            provider_context: crate::parser::ProviderContext::clone(
                &crate::parser::LoadedProviderContext::empty_for_test(),
            ),
            plan: &checked_fixture_plan(&plan),
            provider_check_inputs: ProviderCheckInputs::Authored,
            compositions: &[],
            bindings: ResolvedBindings::default(),
            managed_current,
            data_source_values,
            normalizer: &NoopNormalizer,
            provider_configs: &crate::test_utils::resolved_provider_configs(&configs),
            factories: &[],
            schemas: &DEFAULT_TAG_SCHEMAS,
            parallelism: crate::executor::TEST_UNCAPPED,
            precompleted_success_count: 0,
            checkpoint_sink: ExecutionCheckpointSink::noop(),
        };
        let result = completed_result(
            execute_plan(
                &provider,
                input,
                &MockObserver::new(),
                uncancelled_shutdown(),
            )
            .await,
        );
        assert!(
            provider.calls().is_empty(),
            "{operation}: {:?}",
            provider.calls()
        );
        assert_eq!(result.failure_count(), 1, "{operation}");
        assert!(
            result.failures()[0]
                .to_string()
                .contains("duration in seconds does not fit"),
            "{operation}: {:?}",
            result.failures()
        );
    }
}

#[tokio::test]
async fn test_apply_effective_changed_uses_plan_time_comparison_semantics() {
    let provider = MockProvider::new();
    let mut to_resource = Resource::with_provider("test", "a", "a", None);
    to_resource.binding = Some(absolute_binding("a"));
    let rid = to_resource.id.clone();

    to_resource.set_attr(
        "description",
        Value::Concrete(ConcreteValue::String("new".into())),
    );
    to_resource.set_attr(
        "size",
        Value::Concrete(ConcreteValue::Float(crate::finite(1.0))),
    );
    to_resource.set_attr(
        "items",
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::String("authored".into()),
        )])),
    );
    let mut desired_options = indexmap::IndexMap::new();
    desired_options.insert(
        "label".to_string(),
        Value::Concrete(ConcreteValue::String("stable".into())),
    );
    to_resource.set_attr(
        "options",
        Value::Concrete(ConcreteValue::Map(desired_options)),
    );
    to_resource.set_attr(
        "mode",
        Value::Concrete(ConcreteValue::enum_identifier("test.Mode.AES256")),
    );

    let mut from_attrs = HashMap::new();
    from_attrs.insert(
        "description".to_string(),
        Value::Concrete(ConcreteValue::String("old".into())),
    );
    from_attrs.insert("size".to_string(), Value::Concrete(ConcreteValue::Int(1)));
    from_attrs.insert(
        "items".to_string(),
        Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("authored".into())),
            Value::Concrete(ConcreteValue::String("provider-default".into())),
        ])),
    );
    let mut current_options = indexmap::IndexMap::new();
    current_options.insert(
        "label".to_string(),
        Value::Concrete(ConcreteValue::String("stable".into())),
    );
    current_options.insert(
        "enabled".to_string(),
        Value::Concrete(ConcreteValue::Bool(false)),
    );
    from_attrs.insert(
        "options".to_string(),
        Value::Concrete(ConcreteValue::Map(current_options)),
    );
    from_attrs.insert(
        "mode".to_string(),
        Value::Concrete(ConcreteValue::String("AES256".into())),
    );
    let from_state = State::existing(
        rid.clone(),
        crate::test_support::snapshot_attributes(from_attrs),
    )
    .with_identifier("id-123");

    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("id-123"),
        from: Box::new(from_state),
        to: resolved(to_resource),
        changed_attributes: vec!["description".to_string()],
    });
    provider.push_update(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &AUGMENT_COMPARISON_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let reqs = provider.captured_update_requests();
    assert_eq!(reqs.len(), 1);
    let patched_keys: Vec<&str> = reqs[0]
        .patch()
        .ops
        .iter()
        .map(crate::provider::PatchOp::key)
        .collect();
    assert_eq!(patched_keys, vec!["description"]);
}

#[tokio::test]
async fn test_apply_effective_changed_includes_resource_ref_changed_during_resolution() {
    use crate::binding_index::BindingValueSource;

    let provider = MockProvider::new();
    let mut to_resource = Resource::with_provider("test", "a", "a", None);
    to_resource.binding = Some(absolute_binding("a"));
    let rid = to_resource.id.clone();
    to_resource.set_attr(
        "description",
        Value::root_resource_ref("dependency", "description", vec![]),
    );

    let mut from_attrs = HashMap::new();
    from_attrs.insert(
        "description".to_string(),
        Value::Concrete(ConcreteValue::String("old".into())),
    );
    let from_state = State::existing(
        rid.clone(),
        crate::test_support::snapshot_attributes(from_attrs),
    )
    .with_identifier("id-123");

    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("id-123"),
        from: Box::new(from_state),
        to: resolved(to_resource),
        changed_attributes: vec![],
    });
    provider.push_update(Ok(ok_state(&rid)));

    let mut bindings = ResolvedBindings::default();
    bindings.set(
        "dependency",
        HashMap::from([(
            "description".to_string(),
            Value::Concrete(ConcreteValue::String("new".into())),
        )]),
        BindingValueSource::Managed,
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &AUGMENT_COMPARISON_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let reqs = provider.captured_update_requests();
    assert_eq!(reqs.len(), 1);
    let description_op = reqs[0]
        .patch()
        .ops
        .iter()
        .find(|op| op.key() == "description")
        .expect("apply-time resolved ResourceRef must be added to the patch");
    crate::assert_differ_eq!(
        description_op.sent_value(),
        Some(&Value::Concrete(ConcreteValue::String("new".into())))
    );
}

#[tokio::test]
async fn test_apply_effective_changed_includes_updatable_and_skips_create_only_write_only() {
    let provider = MockProvider::new();
    let mut to_resource = Resource::with_provider("test", "a", "a", None);
    to_resource.binding = Some(absolute_binding("a"));
    let rid = to_resource.id.clone();

    to_resource.set_attr(
        "description",
        Value::Concrete(ConcreteValue::String("new".into())),
    );
    to_resource.set_attr(
        "_provider_only",
        Value::Concrete(ConcreteValue::String("metadata".into())),
    );
    to_resource.set_attr(
        "write_only_token",
        Value::Concrete(ConcreteValue::String("secret-token".into())),
    );
    to_resource.set_attr(
        "create_only_write_only_token",
        Value::Concrete(ConcreteValue::String("create-secret-token".into())),
    );

    let mut from_attrs = HashMap::new();
    from_attrs.insert(
        "description".to_string(),
        Value::Concrete(ConcreteValue::String("old".into())),
    );
    let from_state = State::existing(
        rid.clone(),
        crate::test_support::snapshot_attributes(from_attrs),
    )
    .with_identifier("id-123");

    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("id-123"),
        from: Box::new(from_state),
        to: resolved(to_resource),
        changed_attributes: vec!["description".to_string()],
    });
    provider.push_update(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &AUGMENT_COMPARISON_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let reqs = provider.captured_update_requests();
    assert_eq!(reqs.len(), 1);
    let patched_keys: Vec<&str> = reqs[0]
        .patch()
        .ops
        .iter()
        .map(crate::provider::PatchOp::key)
        .collect();
    // Literal attributes omitted by the plan are final; only values changed
    // by apply-time resolution are reconsidered. The ordinary write-only value
    // is reasserted, while the create-only write-only value remains excluded.
    assert_eq!(patched_keys, vec!["description", "write_only_token"]);
}

#[tokio::test]
async fn test_apply_effective_changed_skips_matching_unwrapped_secret_hash() {
    let provider = MockProvider::new();
    let mut to_resource = Resource::with_provider("test", "a", "a", None);
    to_resource.binding = Some(absolute_binding("a"));
    let rid = to_resource.id.clone();

    let secret_value = Value::Deferred(DeferredValue::Secret(
        crate::resource::SecretPayload::from_observation(Value::Concrete(ConcreteValue::String(
            "my-password".into(),
        ))),
    ));
    to_resource.set_attr("master_password", secret_value.clone());

    let hash_json = crate::value::value_to_json(&secret_value).expect("secret hash must serialize");
    let persisted_secret = crate::value::PersistedValue::from_serialized_json(hash_json)
        .expect("state hash must use the persisted structural format")
        .decode()
        .expect("structural secret decodes to a typed value");

    let mut from_attrs = HashMap::new();
    from_attrs.insert("master_password".to_string(), persisted_secret);
    let from_state = State::existing(rid.clone(), from_attrs).with_identifier("id-123");

    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("id-123"),
        from: Box::new(from_state),
        to: resolved(to_resource),
        changed_attributes: vec![],
    });
    provider.push_update(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &AUGMENT_COMPARISON_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let reqs = provider.captured_update_requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].patch().ops.is_empty());
}

#[tokio::test]
async fn test_apply_effective_changed_skips_secret_shape_divergence() {
    let provider = MockProvider::new();
    let mut to_resource = Resource::with_provider("test", "a", "a", None);
    to_resource.binding = Some(absolute_binding("a"));
    let rid = to_resource.id.clone();

    let secret_value = Value::Deferred(DeferredValue::Secret(
        crate::resource::SecretPayload::from_observation(Value::Concrete(ConcreteValue::String(
            "my-password".into(),
        ))),
    ));
    to_resource.set_attr(
        "master_password",
        Value::Concrete(ConcreteValue::List(vec![
            secret_value.clone(),
            secret_value.clone(),
        ])),
    );

    let hash_json = crate::value::value_to_json(&secret_value).expect("secret hash must serialize");
    let typed_hash = crate::value::PersistedValue::from_serialized_json(hash_json)
        .expect("structural secret must decode")
        .decode()
        .expect("structural secret is non-null");

    let mut from_attrs = HashMap::new();
    from_attrs.insert("master_password".to_string(), typed_hash);
    let from_state = State::existing(rid.clone(), from_attrs).with_identifier("id-123");

    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("id-123"),
        from: Box::new(from_state),
        to: resolved(to_resource),
        changed_attributes: vec![],
    });
    provider.push_update(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &crate::provider::ConfiguredNormalizer::fixture(&SecretListToScalarNormalizer),
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &AUGMENT_COMPARISON_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 1);

    let reqs = provider.captured_update_requests();
    assert_eq!(reqs.len(), 1);
    assert!(
        reqs[0].patch().ops.is_empty(),
        "shape-divergent secret comparison must fail closed instead of patching plaintext"
    );
}

/// carina#3060 acceptance, exact shape: a normalizable value nested
/// under a struct attribute *on a resource that also has a
/// ResourceRef*. This is the real aws#315 regression shape — the ref
/// forces `resolve_resource` to rebuild attributes from the
/// un-normalized source, so the nested `marker` would revert to
/// `"raw_dsl"` without the apply-path re-normalize. Exercises the real
/// `execute_plan` path (Create `a` → state → Create `b` resolves
/// `ref_a` from `a`'s post-create state).
#[tokio::test]
async fn test_apply_renormalizes_nested_value_under_ref_bearing_resource() {
    let provider = MockProvider::new();
    let ra = make_resource("a", &[]);
    let ra_id = ra.id.clone();

    // `b` depends on `a` (ResourceRef `ref_a`) AND carries a
    // normalizable value nested inside a Map attribute `config`.
    let mut rb = make_resource("b", &["a"]);
    let mut config = indexmap::IndexMap::new();
    config.insert(
        "marker".to_string(),
        Value::Concrete(ConcreteValue::String("raw_dsl".into())),
    );
    rb.set_attr("config", Value::Concrete(ConcreteValue::Map(config)));
    let rb_id = rb.id.clone();

    let plan = create_plan_from_fixture_resources(vec![ra, rb]);
    provider.push_create(Ok(ok_state(&ra_id)));
    provider.push_create(Ok(ok_state(&rb_id)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &crate::provider::ConfiguredNormalizer::fixture(&CanonicalizingNormalizer),
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 2, "both creates should succeed");

    let captured = provider.captured_create_resources();
    let b = captured
        .iter()
        .find(|r| r.id == rb_id)
        .expect("resource b must have been created");
    let Some(Value::Concrete(ConcreteValue::Map(cfg))) = b.get_attr("config") else {
        panic!("expected config Map on b, got {:?}", b.get_attr("config"));
    };
    crate::assert_differ_eq!(
        cfg.get("marker"),
        Some(&Value::Concrete(ConcreteValue::String("CANONICAL".into()))),
        "nested value under a ref-bearing resource must be \
         re-normalized at apply, not reverted to raw DSL"
    );
    // The ref itself must still have resolved correctly.
    crate::assert_differ_eq!(
        b.get_attr("ref_a"),
        Some(&Value::Concrete(ConcreteValue::String("id-123".into()))),
        "ResourceRef must resolve from a's post-create state"
    );
}

/// #3885: a value alias of a for-expanded address must already be a canonical
/// ResourceRef before execution. This drives authored source through parsing,
/// pre-apply resolution, and the real apply scheduler.
#[tokio::test]
async fn apply_resolves_field_access_through_aliased_for_expanded_address() {
    let provider = MockProvider::new();
    let mut parsed = crate::parser::parse(
        r#"
            let roles = for (_, n) in [0] {
                mock.test.Thing { name = "role" }
            }
            let r0 = roles[0]
            let consumer = mock.test.Thing { name = r0.identifier }
        "#,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("reference alias source parses");
    crate::parser::resolve_resource_refs(
        &mut parsed,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("pre-apply reference resolution succeeds");
    let parsed = crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            crate::module_resolver::resolve_modules_providerless(
                crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                session,
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("reference alias fixture crosses the module-resolution seam")
        },
    )
    .into_expanded(
        &crate::schema::SchemaRegistry::new(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("reference alias fixture contains no parser placeholders");

    let role = parsed
        .resources
        .iter()
        .find(|resource| {
            resource
                .binding
                .as_ref()
                .map(AbsoluteBindingAddress::as_str)
                == Some("roles[0]")
        })
        .expect("for-expanded role")
        .clone();
    let consumer = parsed
        .resources
        .iter()
        .find(|resource| {
            resource
                .binding
                .as_ref()
                .map(AbsoluteBindingAddress::as_str)
                == Some("consumer")
        })
        .expect("consumer")
        .clone();
    crate::assert_differ_eq!(
        consumer.get_attr("name"),
        Some(&Value::root_resource_ref("roles[0]", "identifier", vec![])),
        "alias access must be canonical before apply"
    );
    assert!(
        consumer
            .dependencies
            .value_bindings
            .contains(&absolute_binding("roles[0]"))
    );

    let mut role_attrs = HashMap::new();
    role_attrs.insert(
        "identifier".to_string(),
        Value::Concrete(ConcreteValue::String("role-0-id".into())),
    );
    provider.push_create(Ok(State::existing(
        role.id.clone(),
        crate::test_support::snapshot_attributes(role_attrs),
    )
    .with_identifier("role-0-id")));
    provider.push_create(Ok(ok_state(&consumer.id)));

    let plan = create_plan_from_fixture_resources(vec![role, consumer.clone()]);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );
    assert_eq!(result.success_count, 2);
    assert_eq!(result.failure_count(), 0);
    let created = provider.captured_create_resources();
    let applied_consumer = created
        .iter()
        .find(|resource| resource.id == consumer.id)
        .expect("consumer reached provider");
    crate::assert_differ_eq!(
        applied_consumer.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("role-0-id".into())))
    );
}

/// carina#3112 regression: the apply-path `renormalize` (carina#3060)
/// invokes `ProviderNormalizer::normalize_desired` from inside the
/// async apply execution loop, multiple times in sequence (once per
/// resource). The WASM normalizer host impl drives the async guest by
/// `.await`ing a `tokio::sync::Mutex<Store>` lock.
///
/// While the trait was *synchronous*, `WasmProviderNormalizer` bridged
/// sync→async with `block_in_place` + a nested
/// `Handle::current().block_on(async { store.lock().await })`. A
/// `tokio::sync::MutexGuard` from one nested `block_on` was not
/// released before the next nested `block_on` re-acquired the same
/// `Mutex` — a self-deadlock observed deterministically on the second
/// `normalize_desired` of an apply.
///
/// This test models that exact shape with a normalizer that acquires a
/// `tokio::sync::Mutex` *across an `.await`* inside `normalize_desired`,
/// driven through the real `execute_plan` apply path over two
/// resources (so `normalize_desired` runs twice in sequence). It only
/// compiles once `ProviderNormalizer` is async (the impl `.await`s),
/// and it only completes (rather than hanging) once the nested
/// `block_on` is gone — `#[tokio::test(flavor = "current_thread")]`
/// reproduces the single-runtime contention the real apply hits.
#[tokio::test(flavor = "current_thread")]
async fn test_async_normalizer_does_not_self_deadlock_on_apply_path() {
    use tokio::sync::Mutex as AsyncMutex;

    /// Holds an async `Mutex` and acquires it across an `.await` inside
    /// `normalize_desired` — the same lock-across-await shape the WASM
    /// store lock has. A nested `block_on` around this would deadlock
    /// the second time it runs.
    struct LockHoldingNormalizer {
        store: AsyncMutex<u32>,
    }

    impl crate::provider::ProviderNormalizer for LockHoldingNormalizer {
        fn normalize_desired<'a>(
            &'a self,
            resources: &'a mut [crate::resource::ProviderResource],
        ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
            Box::pin(async move {
                let mut guard = self.store.lock().await;
                *guard += 1;
                let n = *guard;
                drop(guard);
                for r in resources.iter_mut() {
                    r.set_attr(
                        "normalize_count",
                        Value::Concrete(ConcreteValue::String(n.to_string().into())),
                    );
                }
                Ok(())
            })
        }

        fn normalize_state<'a>(
            &'a self,
            _current_states: &'a mut crate::provider::StateTransformMap,
        ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
            crate::provider::ready_noop()
        }

        fn hydrate_read_state<'a>(
            &'a self,
            _current_states: &'a mut crate::provider::StateTransformMap,
            _saved_attrs: &'a crate::provider::SavedAttrs,
        ) -> crate::provider::BoxFuture<'a, crate::provider::ProviderResult<()>> {
            crate::provider::ready_noop()
        }
    }

    let provider = MockProvider::new();
    let ra = make_resource("a", &[]);
    let ra_id = ra.id.clone();
    // `b` carries a ResourceRef to `a`, forcing `resolve_resource` to
    // rebuild attributes — the exact path that runs `renormalize`.
    let rb = make_resource("b", &["a"]);
    let rb_id = rb.id.clone();

    let plan = create_plan_from_fixture_resources(vec![ra, rb]);
    provider.push_create(Ok(ok_state(&ra_id)));
    provider.push_create(Ok(ok_state(&rb_id)));

    let normalizer = LockHoldingNormalizer {
        store: AsyncMutex::new(0),
    };
    let mut schemas = TEST_SCHEMAS.clone();
    crate::test_utils::complete_fixture_schema(
        &mut schemas,
        &ra_id,
        crate::schema::SchemaKind::Resource,
        &indexmap::IndexMap::from([(
            "normalize_count".into(),
            Value::Concrete(ConcreteValue::String("0".into())),
        )]),
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &crate::provider::ConfiguredNormalizer::fixture(&normalizer),
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    // This guards the structural property the fix establishes: the
    // apply path drives a lock-across-await normalizer to completion
    // once per resource, in sequence, without re-acquiring the lock
    // before the prior guard dropped. The literal WASM self-deadlock
    // required the old *sync* trait + a nested `block_on` and can only
    // be reproduced with a real WASM guest (the issue's user-driven
    // real-infra smoke); this test cannot even express the old shape
    // because the trait is now async — that is the point.
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(
        result.success_count, 2,
        "both creates must complete — no self-deadlock acquiring the \
         normalizer's async lock a second time"
    );

    // Each resource's `normalize_desired` acquired the lock exactly
    // once and ran in sequence (counts 1 and 2), proving the futures
    // were driven to completion sequentially, not concurrently.
    let counts: std::collections::HashSet<String> = provider
        .captured_create_resources()
        .iter()
        .filter_map(|r| match r.get_attr("normalize_count") {
            Some(Value::Concrete(ConcreteValue::String(s))) => {
                Some(s.expose_plaintext().to_owned())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        counts,
        ["1".to_string(), "2".to_string()].into_iter().collect(),
        "normalize_desired must have run once per resource, in sequence"
    );
}

#[tokio::test]
async fn test_simple_delete() {
    let provider = MockProvider::new();
    let rid = ResourceId::with_identity("test", "a");

    let mut plan = Plan::new();
    plan.add(Effect::Delete {
        id: crate::resource::ResolvedResourceId::new(rid.clone()),
        identifier: crate::effect::fixture_applied_identifier("id-123"),
        generation: EffectGeneration::Current,
        directives: Directives::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });

    provider.push_delete(Ok(()));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 1);
    assert!(
        result
            .successfully_deleted
            .contains(&DeletedInstanceKey::current(rid.clone(), "id-123"))
    );
}

#[tokio::test]
async fn test_failed_effect_propagates_to_dependent() {
    let provider = MockProvider::new();
    let ra = make_resource("a", &[]);
    let rb = make_resource("b", &["a"]);
    let rc = make_resource("c", &["a"]);
    let rid_a = ra.id.clone();

    let mut resources = resolved_fixture_resources(vec![ra, rb, rc]);
    let mut plan = Plan::new();
    plan.add(Effect::Create(resources.remove(0)));
    plan.add(Effect::Create(resources.remove(0)));
    let to = resources.remove(0);
    plan.add(Effect::Update {
        from: Box::new(ok_state(&to.id)),
        identifier: fixture_applied_identifier("c-id"),
        to,
        changed_attributes: vec!["comment".into()],
    });

    // First create fails
    provider.push_create(Err(ProviderError::api_error("create failed")));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1);
    assert_eq!(result.skip_count, 2);
    assert!(result.sent_updates.is_empty());
    assert!(provider.captured_update_requests().is_empty());
    assert_eq!(
        provider.calls(),
        vec![("create".to_string(), rid_a.to_string())]
    );
    assert!(observer.events().iter().any(|e| e.contains("failed:")));
    assert!(
        observer
            .events()
            .iter()
            .any(|e| e.contains("skipped:") && e.contains("dependency 'a' failed"))
    );
}

#[tokio::test]
async fn test_observer_events_emitted_correctly() {
    let provider = MockProvider::new();
    let resource = make_resource("a", &[]);
    let rid = resource.id.clone();

    let mut plan = Plan::new();
    plan.add(create_effect(resource));

    provider.push_create(Ok(ok_state(&rid)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let _ =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    let events = observer.events();
    assert_eq!(events.len(), 2);
    assert!(events[0].starts_with("started:"));
    assert!(events[1].starts_with("succeeded:"));
}

#[tokio::test]
async fn test_read_effect_is_no_op() {
    let provider = MockProvider::new();
    let resource = DataSource::new("test", "data");

    let mut plan = Plan::new();
    plan.add(Effect::Read {
        resource: resolved_data_source(resource),
    });

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 0);
    assert!(provider.calls().is_empty());
}

#[tokio::test]
async fn release_list_keys_never_reaches_provider_executor() {
    let provider = MockProvider::new();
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
    let mut plan = Plan::new();
    plan.add(Effect::ReleaseListKeys {
        id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "test.KeyedSettings",
            "settings",
        )),
        attribute: "settings".to_string(),
        key_field,
        keys: ReleasedListKeys::try_new(vec![ReleasedListKey::new(
            "b",
            Value::Concrete(ConcreteValue::String("2".into())),
        )])
        .expect("release fixture has one key"),
    });

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result = completed_result(
        execute_plan(
            &provider,
            input,
            &MockObserver::new(),
            uncancelled_shutdown(),
        )
        .await,
    );

    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 0);
    assert!(provider.calls().is_empty());
}

#[tokio::test]
async fn test_independent_effects_run_in_parallel() {
    // vpc has no deps, subnet_a and subnet_b both depend on vpc.
    // Expected: vpc runs first (level 0), then subnet_a and subnet_b
    // run concurrently (level 1).
    let provider = MockProvider::new();
    let vpc = make_resource("vpc", &[]);
    let subnet_a = make_resource("subnet_a", &["vpc"]);
    let subnet_b = make_resource("subnet_b", &["vpc"]);
    let vpc_id = vpc.id.clone();
    let subnet_a_id = subnet_a.id.clone();
    let subnet_b_id = subnet_b.id.clone();

    let plan = create_plan_from_fixture_resources(vec![vpc, subnet_a, subnet_b]);

    provider.push_create(Ok(ok_state(&vpc_id)));
    provider.push_create(Ok(ok_state(&subnet_a_id)));
    provider.push_create(Ok(ok_state(&subnet_b_id)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 3);
    assert_eq!(result.failure_count(), 0);

    // vpc should be created first (level 0), before either subnet
    let calls = provider.calls();
    assert_eq!(calls[0], ("create".to_string(), vpc_id.to_string()));

    // Both subnets should be created (level 1), order may vary
    let remaining: HashSet<String> = calls[1..].iter().map(|(_, id)| id.clone()).collect();
    assert!(remaining.contains(&subnet_a_id.to_string()));
    assert!(remaining.contains(&subnet_b_id.to_string()));
}

#[tokio::test]
async fn test_parallel_failure_skips_dependents() {
    // vpc (level 0), subnet_a depends on vpc, subnet_b depends on vpc.
    // vpc succeeds. subnet_a fails. subnet_c depends on subnet_a => skipped.
    let provider = MockProvider::new();
    let vpc = make_resource("vpc", &[]);
    let subnet_a = make_resource("subnet_a", &["vpc"]);
    let subnet_b = make_resource("subnet_b", &["vpc"]);
    let subnet_c = make_resource("subnet_c", &["subnet_a"]);
    let vpc_id = vpc.id.clone();
    let _subnet_a_id = subnet_a.id.clone();
    let subnet_b_id = subnet_b.id.clone();

    let plan = create_plan_from_fixture_resources(vec![vpc, subnet_a, subnet_b, subnet_c]);

    provider.push_create(Ok(ok_state(&vpc_id)));
    // subnet_a fails, subnet_b succeeds
    provider.push_create(Err(ProviderError::api_error("create failed")));
    provider.push_create(Ok(ok_state(&subnet_b_id)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    // vpc + subnet_b succeed, subnet_a fails, subnet_c skipped
    assert_eq!(result.success_count, 2);
    assert_eq!(result.failure_count(), 1);
    assert_eq!(result.skip_count, 1);

    // Verify subnet_c was skipped due to subnet_a failure
    assert!(
        observer
            .events()
            .iter()
            .any(|e| e.contains("skipped:") && e.contains("dependency 'subnet_a' failed"))
    );
}

#[tokio::test]
async fn test_dependency_levels_sequential_chain() {
    // a -> b -> c: should be 3 levels, executed sequentially
    let provider = MockProvider::new();
    let a = make_resource("a", &[]);
    let b = make_resource("b", &["a"]);
    let c = make_resource("c", &["b"]);
    let a_id = a.id.clone();
    let b_id = b.id.clone();
    let c_id = c.id.clone();

    let plan = create_plan_from_fixture_resources(vec![a, b, c]);

    provider.push_create(Ok(ok_state(&a_id)));
    provider.push_create(Ok(ok_state(&b_id)));
    provider.push_create(Ok(ok_state(&c_id)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 3);

    // Calls should be in order: a, b, c
    let calls = provider.calls();
    assert_eq!(calls[0], ("create".to_string(), a_id.to_string()));
    assert_eq!(calls[1], ("create".to_string(), b_id.to_string()));
    assert_eq!(calls[2], ("create".to_string(), c_id.to_string()));
}

#[test]
fn test_build_dependency_levels() {
    // a (no deps), b depends on a, c depends on a, d depends on b and c
    let a = make_resource("a", &[]);
    let b = make_resource("b", &["a"]);
    let c = make_resource("c", &["a"]);
    let d = make_resource("d", &["b", "c"]);

    let plan = create_plan_from_fixture_resources(vec![a, b, c, d]);

    let levels = build_dependency_levels(plan.effects(), &HashMap::new());

    // Level 0: a (index 0)
    // Level 1: b (index 1), c (index 2)
    // Level 2: d (index 3)
    assert_eq!(levels.len(), 3);
    assert_eq!(levels[0], vec![0]);
    assert_eq!(levels[1], vec![1, 2]);
    assert_eq!(levels[2], vec![3]);
}

/// Regression test for #1078: route must depend on tgw_attach even when
/// resolve_refs_with_state partially resolves `tgw_attach.transit_gateway_id`
/// to `ResourceRef { binding: "tgw", attr: "id" }`.
///
/// Before the fix, the route and tgw_attach were placed at the same dependency
/// level and executed in parallel, causing an AWS API error.
#[test]
fn test_build_dependency_levels_transitive_ref_preserves_direct_dep() {
    // Simulate the resources as they appear in the effects after
    // resolve_refs_with_state: ResourceRef values are partially resolved,
    // but _dependency_bindings records the original direct dependencies.

    // tgw_attach depends on tgw, vpc, subnet
    let mut tgw_attach = Resource::new("ec2.transit_gateway_attachment", "tgw_attach");
    tgw_attach.binding = Some(absolute_binding("tgw_attach"));
    tgw_attach.dependencies.value_bindings = std::collections::BTreeSet::from([
        absolute_binding("tgw"),
        absolute_binding("vpc"),
        absolute_binding("subnet"),
    ]);

    // route depends on rt and tgw_attach (but after partial resolution,
    // transit_gateway_id points to ResourceRef { binding: "tgw" })
    let mut route = Resource::new("ec2.route", "my-route");
    route.set_attr(
        "transit_gateway_id".to_string(),
        Value::root_resource_ref("tgw".to_string(), "id".to_string(), vec![]),
    );
    route.dependencies.value_bindings =
        std::collections::BTreeSet::from([absolute_binding("rt"), absolute_binding("tgw_attach")]);

    // Other resources
    let mut vpc = Resource::new("ec2.Vpc", "vpc");
    vpc.binding = Some(absolute_binding("vpc"));

    let mut tgw = Resource::new("ec2.transit_gateway", "tgw");
    tgw.binding = Some(absolute_binding("tgw"));

    let mut subnet = Resource::new("ec2.Subnet", "subnet");
    subnet.binding = Some(absolute_binding("subnet"));
    subnet.dependencies.value_bindings =
        std::collections::BTreeSet::from([absolute_binding("vpc")]);

    let mut rt = Resource::new("ec2.RouteTable", "rt");
    rt.binding = Some(absolute_binding("rt"));
    rt.dependencies.value_bindings = std::collections::BTreeSet::from([absolute_binding("vpc")]);

    let plan = create_plan_from_fixture_resources(vec![vpc, tgw, subnet, tgw_attach, rt, route]);
    let levels = build_dependency_levels(plan.effects(), &HashMap::new());

    // Find the level of tgw_attach (idx 3) and route (idx 5)
    let tgw_attach_level = levels.iter().position(|group| group.contains(&3)).unwrap();
    let route_level = levels.iter().position(|group| group.contains(&5)).unwrap();

    assert!(
        route_level > tgw_attach_level,
        "route (level {}) must be at a higher level than tgw_attach (level {}). levels: {:?}",
        route_level,
        tgw_attach_level,
        levels
    );
}

/// Verify fine-grained scheduling: effect C (depends on A) starts before
/// effect B (independent, slow) completes.
///
/// Setup:
///   A (no deps, fast), B (no deps, slow), C (depends on A, fast)
///
/// B remains pending until C completes. A level-based scheduler would wait
/// for B before dispatching C; a fine-grained scheduler can dispatch C as
/// soon as A completes, then let B finish.
#[tokio::test(start_paused = true)]
async fn test_fine_grained_scheduling_starts_dependent_before_slow_peer_completes() {
    use std::time::Duration;

    // Keep B pending until C completes, without a sleep or scheduler race.
    struct GatedProvider {
        complete_c: Arc<tokio::sync::Notify>,
        call_log: Arc<Mutex<Vec<String>>>,
    }

    impl Provider for GatedProvider {
        fn name(&self) -> &str {
            "delayed"
        }

        fn read(
            &self,
            _id: &ResourceId,
            _identifier: &AppliedIdentifier,
            _request: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
            Box::pin(async { Err(ProviderError::internal("not implemented")) })
        }

        fn read_data_source(
            &self,
            _resource: &ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
            Box::pin(async { Err(ProviderError::internal("not implemented")) })
        }

        fn create(
            &self,
            id: &ResourceId,
            _request: CreateRequest,
            _attempt: crate::provider::CreateAttempt,
        ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>>
        {
            let id_clone = id.clone();
            let name = id.identity_str().expect("resolved identity").to_string();
            let complete_c = self.complete_c.clone();
            let log = self.call_log.clone();
            Box::pin(async move {
                if name == "b" {
                    complete_c.notified().await;
                }
                log.lock().unwrap().push(name.clone());
                if name == "c" {
                    complete_c.notify_one();
                }
                // Publish `id` so dependents created via
                // `make_resource(name, &["dep"])` resolve their
                // `ResourceRef(parent, "id")` (post-#3032 the executor
                // rejects unresolved refs at the apply seam).
                let mut attrs = HashMap::new();
                attrs.insert(
                    "id".to_string(),
                    Value::Concrete(ConcreteValue::String("id-123".into())),
                );
                Ok(crate::provider::CreateOutcome::fixture_success(
                    AppliedState::new(id_clone, "id-123", attrs)
                        .expect("fixture identifier is non-empty"),
                ))
            })
        }

        unexpected_resume_create!();

        fn update(
            &self,
            _id: &ResourceId,
            _identifier: &crate::provider::AppliedIdentifier,
            _request: UpdateRequest,
            _attempt: crate::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
            Box::pin(async { Err(ProviderError::internal("not implemented")) })
        }

        fn delete(
            &self,
            _attempt: crate::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            Box::pin(async { Err(ProviderError::internal("not implemented")) })
        }
    }

    let call_log = Arc::new(Mutex::new(Vec::new()));
    let provider = GatedProvider {
        complete_c: Arc::new(tokio::sync::Notify::new()),
        call_log: call_log.clone(),
    };

    let a = make_resource("a", &[]);
    let b = make_resource("b", &[]);
    let c = make_resource("c", &["a"]);

    let plan = create_plan_from_fixture_resources(vec![a, b, c]);

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    // With a paused clock this bounds a dependency deadlock, not execution speed.
    let outcome = tokio::time::timeout(
        Duration::from_secs(1),
        execute_plan(&provider, input, &observer, uncancelled_shutdown()),
    )
    .await
    .expect("C must be dispatched while B is waiting for C");
    let result = completed_result(outcome);

    assert_eq!(result.success_count, 3);
    assert_eq!(result.failure_count(), 0);

    let log = call_log.lock().unwrap();
    let c_index = log.iter().position(|name| name == "c").unwrap();
    let b_index = log.iter().position(|name| name == "b").unwrap();
    assert!(
        c_index < b_index,
        "C must complete before its gated peer B: {log:?}"
    );
}

struct YieldingUpdateProvider {
    change_unrelated_id: bool,
    pending: bool,
    active: Arc<std::sync::atomic::AtomicUsize>,
    max_active: Arc<std::sync::atomic::AtomicUsize>,
}

impl YieldingUpdateProvider {
    fn new() -> Self {
        Self {
            change_unrelated_id: false,
            pending: false,
            active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            max_active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn violates_unrelated_id() -> Self {
        Self {
            change_unrelated_id: true,
            pending: false,
            active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            max_active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn max_active(&self) -> usize {
        self.max_active.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn pending() -> Self {
        Self {
            pending: true,
            ..Self::new()
        }
    }
}

impl Provider for YieldingUpdateProvider {
    fn name(&self) -> &str {
        "yielding-update"
    }

    fn read(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        Box::pin(async { Err(ProviderError::internal("not implemented")) })
    }

    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { Err(ProviderError::internal("not implemented")) })
    }

    fn create(
        &self,
        _id: &ResourceId,
        _request: CreateRequest,
        attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        Box::pin(
            async move { Err(attempt.not_created(ProviderError::internal("not implemented"))) },
        )
    }

    unexpected_resume_create!();

    fn update(
        &self,
        id: &ResourceId,
        identifier: &crate::provider::AppliedIdentifier,
        request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        let id = id.clone();
        let identifier = identifier.clone();
        let change_unrelated_id = self.change_unrelated_id;
        let pending = self.pending;
        let active = self.active.clone();
        let max_active = self.max_active.clone();
        Box::pin(async move {
            let now_active = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            max_active.fetch_max(now_active, std::sync::atomic::Ordering::SeqCst);
            if pending {
                std::future::pending::<()>().await;
            }
            tokio::task::yield_now().await;
            active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);

            let mut attrs = request.from().attributes.clone();
            attrs.insert(
                "tags".to_string(),
                (Value::Concrete(ConcreteValue::String("new".into()))).to_snapshot(),
            );
            if change_unrelated_id && id.identity_str().expect("resolved identity") == "vpc" {
                attrs.insert(
                    "id".to_string(),
                    (Value::Concrete(ConcreteValue::String("provider-violated-id".into())))
                        .to_snapshot(),
                );
            }
            Ok(crate::provider::UpdateOutcome::success(
                AppliedState::from_snapshot_parts(id, identifier, attrs),
            ))
        })
    }

    fn delete(
        &self,
        _attempt: crate::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { Err(ProviderError::internal("not implemented")) })
    }
}

fn tag_update_resource(binding: &str, parent_ref: Option<&str>) -> Resource {
    let mut resource = Resource::new(
        "test",
        crate::resource::ResourceIdentity::try_from(binding.to_string()).unwrap(),
    );
    resource.binding = Some(absolute_binding(binding));
    resource.set_attr(
        "id",
        Value::Concrete(ConcreteValue::String(format!("{binding}-id").into())),
    );
    resource.set_attr("tags", Value::Concrete(ConcreteValue::String("new".into())));
    if let Some(parent) = parent_ref {
        resource.set_attr("vpc_id", Value::root_resource_ref(parent, "id", vec![]));
    }
    resource
}

fn tag_update_state(id: &ResourceId, binding: &str) -> State {
    State::existing(
        id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([
            (
                "id".to_string(),
                Value::Concrete(ConcreteValue::String(format!("{binding}-id").into())),
            ),
            (
                "tags".to_string(),
                Value::Concrete(ConcreteValue::String("old".into())),
            ),
        ])),
    )
    .with_identifier(format!("{binding}-id"))
}

async fn run_tag_sweep(parallelism: NonZeroUsize) -> usize {
    let mut resources = Vec::new();
    resources.push(tag_update_resource("vpc", None));
    for idx in 0..12 {
        resources.push(tag_update_resource(&format!("child{idx}"), Some("vpc")));
    }

    let resolved_resources = resolved_fixture_resources(resources.clone());
    let mut current_states = HashMap::new();
    let mut plan = Plan::new();
    for (resource, resolved) in resources.iter().zip(&resolved_resources) {
        let binding = resource.binding.as_ref().unwrap().as_str();
        let from = tag_update_state(&resource.id, binding);
        current_states.insert(resource.id.clone(), from.clone());
        plan.add(Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new(from),
            to: resolved.clone(),
            changed_attributes: vec!["tags".to_string()],
        });
    }

    let unresolved_resources: HashMap<crate::resource::ResolvedResourceId, UnresolvedResource> =
        resources
            .iter()
            .map(|resource| {
                (
                    crate::resource::ResolvedResourceId::new(resource.id.clone()),
                    UnresolvedResource::from_pre_resolve(resource.clone()),
                )
            })
            .collect();
    let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
        managed: &resources,
        compositions: &[],
        managed_current: &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        data_source_values: &DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    let provider = YieldingUpdateProvider::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &unresolved_resources,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings,
        managed_current: crate::resource::current_map_from_states(current_states),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 13);
    assert_eq!(result.failure_count(), 0);
    provider.max_active()
}

async fn run_provider_contract_case(unknown_read: bool) -> usize {
    let mut parent = tag_update_resource("vpc", None);
    let mut child = tag_update_resource("child", None);
    if unknown_read {
        child.dependencies.depends_on = crate::parser::UnexpandedDependencies::new_for_test(vec![
            crate::parser::UnexpandedDependencyOperand::BareBinding(absolute_binding("vpc")),
        ]);
    } else {
        child.set_attr("vpc_id", Value::root_resource_ref("vpc", "id", vec![]));
    }
    parent.binding = Some(absolute_binding("vpc"));
    child.binding = Some(absolute_binding("child"));
    let resources = vec![parent, child];

    let resolved_resources = resolved_fixture_resources(resources.clone());
    let mut current_states = HashMap::new();
    let mut plan = Plan::new();
    for (resource, resolved) in resources.iter().zip(&resolved_resources) {
        let binding = resource.binding.as_ref().unwrap().as_str();
        let from = tag_update_state(&resource.id, binding);
        current_states.insert(resource.id.clone(), from.clone());
        plan.add(Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new(from),
            to: resolved.clone(),
            changed_attributes: vec!["tags".to_string()],
        });
    }

    let unresolved_resources: HashMap<crate::resource::ResolvedResourceId, UnresolvedResource> =
        resources
            .iter()
            .map(|resource| {
                (
                    crate::resource::ResolvedResourceId::new(resource.id.clone()),
                    UnresolvedResource::from_pre_resolve(resource.clone()),
                )
            })
            .collect();
    let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
        managed: &resources,
        compositions: &[],
        managed_current: &crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        ),
        data_source_values: &DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    let provider = YieldingUpdateProvider::violates_unrelated_id();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &unresolved_resources,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings,
        managed_current: crate::resource::current_map_from_states(current_states),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(2).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 2);
    assert_eq!(result.failure_count(), 0);
    provider.max_active()
}

#[tokio::test]
async fn provider_contract_violation_does_not_relax_unknown_read_edges() {
    let max_active = run_provider_contract_case(true).await;
    assert_eq!(
        max_active, 1,
        "unknown reads must keep the child update serialized even if the provider mutates unrelated attrs",
    );
}

#[tokio::test]
async fn provider_contract_violation_known_disjoint_edge_still_relaxes_by_static_invariant() {
    let max_active = run_provider_contract_case(false).await;
    assert_eq!(
        max_active, 2,
        "known disjoint reads should relax by the static read/write invariant even under a violating mock provider",
    );
}

#[tokio::test]
async fn test_parallel_update_relaxation_with_cap_eight_finishes_in_two_rounds() {
    let max_active = run_tag_sweep(NonZeroUsize::new(8).unwrap()).await;
    assert!(
        max_active <= 8,
        "scheduler must not dispatch more than the cap, max_active={max_active}",
    );
    assert!(
        max_active > 1,
        "relaxed update edges should allow concurrent updates, max_active={max_active}",
    );
}

#[tokio::test]
async fn test_parallelism_one_keeps_update_sweep_serial() {
    let max_active = run_tag_sweep(NonZeroUsize::new(1).unwrap()).await;
    assert_eq!(max_active, 1);
}

#[tokio::test]
async fn test_waiting_events_emitted_for_dependent_effects() {
    // Setup: A has no deps, C depends on A.
    // C should get a Waiting event before A completes.
    let a = make_resource("a", &[]);
    let c = make_resource("c", &["a"]);

    let plan = create_plan_from_fixture_resources(vec![a, c]);

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let provider = MockProvider::new();
    // Push create results for both resources
    let a_id = ResourceId::with_identity("test", "a");
    let c_id = ResourceId::with_identity("test", "c");
    // Publish `id` in state.attributes so dependents resolve their
    // `ResourceRef(parent, "id")` refs (post-#3032 the executor
    // rejects unresolved refs at the apply seam).
    let id_attr = |val: &str| -> HashMap<String, Value> {
        let mut m = HashMap::new();
        m.insert(
            "id".to_string(),
            Value::Concrete(ConcreteValue::String(val.to_string().into())),
        );
        m
    };
    provider.push_create(Ok(State::existing(
        a_id,
        crate::test_support::snapshot_attributes(id_attr("id-a")),
    )
    .with_identifier("id-a")));
    provider.push_create(Ok(State::existing(
        c_id,
        crate::test_support::snapshot_attributes(id_attr("id-c")),
    )
    .with_identifier("id-c")));
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 2);

    let events = observer.events.lock().unwrap();
    // C should have a waiting event before it starts
    let waiting_events: Vec<_> = events
        .iter()
        .filter(|e| e.starts_with("waiting:"))
        .collect();
    assert!(
        !waiting_events.is_empty(),
        "Expected at least one waiting event, got events: {:?}",
        *events
    );
    // The waiting event for C should mention dependency "a"
    let c_waiting = waiting_events
        .iter()
        .find(|e| e.contains("test.c"))
        .expect("Expected a waiting event for resource C");
    assert!(
        c_waiting.contains("[a]"),
        "Waiting event should list 'a' as pending dependency, got: {}",
        c_waiting
    );
}

/// Regression test for #1195: Delete effects must respect reverse dependency ordering.
///
/// When deleting resources, children must be deleted before parents.
/// If subnet depends on vpc, the vpc delete must wait for subnet delete.
/// Before the fix, dependency analysis returned empty deps for deletes,
/// allowing parent and child deletes to run concurrently.
#[test]
fn test_build_dependency_levels_respects_delete_dependencies() {
    // Scenario: vpc (no deps), subnet (depends on vpc)
    // For creation: subnet depends on vpc → vpc first, then subnet
    // For deletion: vpc delete must wait for subnet delete → subnet first, then vpc
    let mut plan = Plan::new();
    plan.add(Effect::Delete {
        id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity("ec2.Vpc", "vpc")),
        identifier: crate::effect::fixture_applied_identifier("vpc-123"),
        generation: EffectGeneration::Current,
        directives: Directives::default(),
        binding: Some(absolute_binding("vpc")),
        dependencies: Default::default(), // vpc has no deps
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    plan.add(Effect::Delete {
        id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "ec2.Subnet",
            "subnet",
        )),
        identifier: crate::effect::fixture_applied_identifier("subnet-456"),
        generation: EffectGeneration::Current,
        directives: Directives::default(),
        binding: Some(absolute_binding("subnet")),
        dependencies: crate::test_support::persisted([test_resolved_id("ec2.Vpc", "vpc")]).into(), // subnet depends on vpc
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });

    let levels = build_dependency_levels(plan.effects(), &HashMap::new());

    // Find levels for each effect
    let vpc_level = levels.iter().position(|group| group.contains(&0)).unwrap();
    let subnet_level = levels.iter().position(|group| group.contains(&1)).unwrap();

    // vpc delete (idx 0) must be at a HIGHER level than subnet delete (idx 1)
    // because vpc must wait for subnet to be deleted first (reverse ordering)
    assert!(
        vpc_level > subnet_level,
        "vpc delete (level {}) must be at a higher level than subnet delete (level {}). \
         Delete ordering must be reversed: children deleted before parents. levels: {:?}",
        vpc_level,
        subnet_level,
        levels
    );
}

#[test]
fn orphan_delete_waits_for_update_that_previously_depended_on_it() {
    let consumer_id = ResourceId::with_identity("test.Consumer", "consumer");
    let orphan_id = ResourceId::with_identity("test.Dependency", "dependency");
    let desired = Resource::new("test.Consumer", "consumer")
        .with_root_binding("consumer")
        .with_attribute("version", Value::Concrete(ConcreteValue::Int(2)));
    let consumer_state = State::existing(
        consumer_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "version".to_string(),
            Value::Concrete(ConcreteValue::Int(1)),
        )])),
    )
    .with_identifier("consumer-id")
    .with_dependency_bindings(crate::test_support::persisted([ResolvedResourceId::new(
        orphan_id.clone(),
    )]));
    let orphan_state =
        State::existing(orphan_id.clone(), HashMap::new()).with_identifier("dependency-id");
    let current_states = HashMap::from([(consumer_id.clone(), consumer_state)]);
    let base_schemas = crate::schema::SchemaRegistry::new();
    let (schemas, comparison_provider) =
        crate::provider::comparison_fixture_for_test(&base_schemas, std::iter::once(&desired.id));
    let plan_input_states = crate::resource::into_plan_input_current_map_from_states(
        current_states,
        &schemas,
        std::slice::from_ref(&desired),
    );
    let desired = ResolvedResource::collect_resolved([desired]).unwrap();
    let orphans = crate::differ::Orphans::from(
        [crate::differ::Orphan::from_state(
            orphan_state,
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
    let plan = crate::differ::create_plan(
        &desired,
        &[],
        &comparison_provider,
        crate::differ::PlanPriorStates::new(&plan_input_states, &orphans),
        &HashMap::new(),
        &schemas,
        &crate::provider::RawSavedAttrs::default().lift(&schemas),
        &HashMap::new(),
        &[],
        &crate::references::prepare_empty_for_tests(),
    )
    .expect("test provider hints should succeed");

    let update_idx = plan
        .effects()
        .iter()
        .position(|effect| matches!(effect, Effect::Update { .. }))
        .expect("Consumer must be updated");
    let delete_idx = plan
        .effects()
        .iter()
        .position(|effect| effect.resource_id() == &orphan_id)
        .expect("Orphan dependency must be deleted");
    let Effect::Delete {
        blocked_by_updates, ..
    } = &plan.effects()[delete_idx]
    else {
        panic!("Expected orphan Delete");
    };
    assert_eq!(
        blocked_by_updates,
        &std::iter::once(test_resolved_id("test.Consumer", "consumer")).collect()
    );

    let levels = build_dependency_levels(plan.effects(), &HashMap::new());
    let update_level = levels
        .iter()
        .position(|level| level.contains(&update_idx))
        .unwrap();
    let delete_level = levels
        .iter()
        .position(|level| level.contains(&delete_idx))
        .unwrap();
    assert!(
        update_level < delete_level,
        "Consumer update must run before orphan delete; levels: {levels:?}"
    );
}

/// Characterization test for #1306: build_dependency_levels and dependency analysis
/// must produce consistent results. This test verifies that after refactoring
/// build_dependency_levels to reuse the same dependency analysis, the level assignments
/// remain the same.
#[test]
fn test_build_dependency_levels_consistent_with_dependency_map() {
    // a (no deps), b depends on a, c depends on a, d depends on b and c
    let a = make_resource("a", &[]);
    let b = make_resource("b", &["a"]);
    let c = make_resource("c", &["a"]);
    let d = make_resource("d", &["b", "c"]);

    let plan = create_plan_from_fixture_resources(vec![a, b, c, d]);

    let levels = build_dependency_levels(plan.effects(), &HashMap::new());
    let dep_map = plan
        .dependency_analysis_for_test(std::iter::empty())
        .expect("dependency analysis must resolve")
        .into_deps_of();

    // Verify levels are consistent with the dependency map:
    // For every effect, its level must be greater than all its dependencies' levels.
    #[allow(clippy::iter_over_hash_type)]
    // commutative: dependency-level assertions are independent per effect
    for (idx, deps) in &dep_map {
        let idx_level = levels.iter().position(|group| group.contains(idx)).unwrap();
        for dep in deps {
            let dep_level = levels.iter().position(|group| group.contains(dep)).unwrap();
            assert!(
                idx_level > dep_level,
                "Effect {} (level {}) must be at a higher level than dependency {} (level {})",
                idx,
                idx_level,
                dep,
                dep_level
            );
        }
    }

    // Verify the same structure as the existing test
    assert_eq!(levels.len(), 3);
    assert_eq!(levels[0], vec![0]);
    assert_eq!(levels[1], vec![1, 2]);
    assert_eq!(levels[2], vec![3]);
}

/// Characterization test for #1306: the executor must propagate binding
/// maps after an update effect.
#[tokio::test]
async fn test_update_effect_binding_map_propagation() {
    let provider = MockProvider::new();
    let ra_id = ResourceId::with_identity("test", "a");

    // Create initial state
    let from_state = State::existing(ra_id.clone(), HashMap::new()).with_identifier("id-original");
    let to_resource = make_resource("a", &[]);

    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("id-original"),
        from: Box::new(from_state),
        to: resolved(to_resource),
        changed_attributes: vec!["some_attr".to_string()],
    });

    let updated_state =
        State::existing(ra_id.clone(), HashMap::new()).with_identifier("id-updated");
    provider.push_update(Ok(updated_state));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 0);
    assert!(result.applied_states.contains_key(&ra_id));
    assert!(result.sent_updates.contains(&ra_id));
    assert!(matches!(
        result.carried_metadata(&plan, &ra_id).policy,
        CarriedPolicy::SentUpdate
    ));

    let events = observer.events();
    assert!(events.iter().any(|e| e.starts_with("started:")));
    assert!(events.iter().any(|e| e.starts_with("succeeded:")));
}

#[tokio::test]
async fn update_protocol_violation_preserves_identifier_for_recovery_refresh() {
    let provider = MockProvider::new();
    let id = ResourceId::with_identity("test", "update-recovery");
    let from = State::existing(id.clone(), HashMap::new()).with_identifier("stable-update-id");
    let to = make_resource("update-recovery", &[]);
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("stable-update-id"),
        from: Box::new(from.clone()),
        to: resolved(to),
        changed_attributes: vec!["some_attr".to_string()],
    });
    provider.push_update(Err(ProviderError::internal(
        "WASM provider update violated the read-back polling protocol",
    )));
    provider.push_read(Ok(State::existing(
        id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "recovered".to_string(),
            Value::Concrete(ConcreteValue::Bool(true)),
        )])),
    )));

    let snapshots = Arc::new(Mutex::new(Vec::new()));
    let published = Arc::clone(&snapshots);

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::from([(id.clone(), Current::from_snapshot(from))]),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::new(move |checkpoint| {
            published.lock().unwrap().push(checkpoint)
        }),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!((result.success_count, result.failure_count()), (0, 1));
    assert!(result.sent_updates.contains(&id));
    let snapshots = snapshots.lock().unwrap();
    assert!(
        snapshots
            .iter()
            .any(|checkpoint| checkpoint.sent_updates.contains(&id)
                && !checkpoint.applied_states.contains_key(&id)
                && checkpoint.failure_count() == 1)
    );
    assert!(matches!(
        result.failures()[0].kind(),
        EffectFailureKind::Provider { .. }
    ));
    assert!(
        effect_failure_event(&observer.events(), &id)
            .contains("WASM provider update violated the read-back polling protocol")
    );
    assert_eq!(
        provider.calls(),
        vec![
            ("update".to_string(), id.to_string()),
            ("read".to_string(), id.to_string()),
        ]
    );
    let Current::Present(recovered) = result
        .managed_current
        .get(&id)
        .expect("failed update must keep a recoverable current state")
    else {
        panic!("failed update recovery changed the current-state classification")
    };
    assert_eq!(recovered.identifier().as_str(), "stable-update-id");
    crate::assert_differ_eq!(
        recovered.state().attributes.get("recovered"),
        Some(&(Value::Concrete(ConcreteValue::Bool(true))).to_snapshot())
    );
}

#[tokio::test]
async fn failed_operation_refresh_classifies_both_absence_answers_and_keeps_read_failures() {
    let id = ResourceId::with_identity("test", "refresh-recovery");
    for (answer, failed) in [
        (Ok(State::not_found(id.clone())), false),
        (Err(ProviderError::not_found("missing")), false),
        (Err(ProviderError::api_error("denied")), true),
    ] {
        let provider = MockProvider::new();
        provider.push_read(answer);
        let prior = Current::from_snapshot(
            State::existing(id.clone(), HashMap::new()).with_identifier("r-id"),
        );
        let mut initial: ExecutionResult = ExecutionResult::empty();
        initial.managed_current.insert(id.clone(), prior.clone());
        let (mut accumulator, _) = ExecutionAccumulator::new(initial);
        let pending = HashMap::from([(id.clone(), fixture_applied_identifier("r-id"))]);
        let observer = MockObserver::new();
        basic::refresh_pending_states(
            &crate::provider::ProviderBoundary::fixture(&provider),
            &mut accumulator,
            &pending,
            &observer,
            &ExecutionCheckpointSink::noop(),
        )
        .await;
        let result = accumulator.finish(&ExecutionCheckpointSink::noop());
        assert_eq!(result.failed_refreshes.contains(&id), failed);
        if failed {
            assert!(result.recovery_reads.is_empty());
            crate::assert_differ_eq!(result.managed_current[&id], prior);
            assert!(
                observer
                    .events()
                    .iter()
                    .any(|event| event.contains("refresh_fail:"))
            );
        } else {
            assert!(matches!(result.managed_current[&id], Current::Absent(_)));
            let read = &result.recovery_reads[&id];
            assert!(read.is_absent());
            assert_eq!(read.id(), &id);
            assert_eq!(read.identifier().as_str(), "r-id");
            assert!(
                observer
                    .events()
                    .iter()
                    .any(|event| event.contains("refresh_ok:"))
            );
        }
        assert_eq!(provider.calls(), vec![("read".to_owned(), id.to_string())]);
    }
}

#[tokio::test]
async fn import_not_found_answers_use_shared_absence_failure() {
    let id = ResolvedResourceId::with_identity("test", "missing-import");
    for (answer, source) in [
        (Ok(State::not_found(id.as_inner().clone())), None),
        (
            Err(ProviderError::not_found("provider missing")),
            Some("provider missing"),
        ),
        (
            Err(ProviderError::api_error("provider denied")),
            Some("provider denied"),
        ),
    ] {
        let provider = MockProvider::new();
        provider.push_read(answer);
        let identifier = crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
            "missing-id".into(),
        ));
        let outcome = import::execute_import(
            &id,
            &identifier,
            &crate::provider::ProviderBoundary::fixture(&provider),
            &ShutdownToken::running(),
            |identifier| assert_eq!(identifier, "missing-id"),
        )
        .await;
        let import::ImportOutcome::Failed(error) = outcome else {
            panic!("a missing import must fail: {outcome:?}");
        };
        if let Some(source) = source {
            assert_eq!(error.to_string(), format!("Import failed for {id}"));
            let chain = render_error_chain(&error);
            assert!(chain.contains(source), "{chain}");
            assert!(matches!(error, EffectFailureKind::Provider { .. }));
        } else {
            assert_eq!(
                error.to_string(),
                format!("Import failed: resource {id} with id missing-id not found")
            );
        }
        assert_eq!(provider.calls(), vec![("read".to_owned(), id.to_string())]);
    }
}

/// Regression test for #1195: dependency analysis also respects delete dependencies.
#[test]
fn test_dependency_analysis_respects_delete_dependencies() {
    let mut plan = Plan::new();
    plan.add(Effect::Delete {
        id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity("ec2.Vpc", "vpc")),
        identifier: crate::effect::fixture_applied_identifier("vpc-123"),
        generation: EffectGeneration::Current,
        directives: Directives::default(),
        binding: Some(absolute_binding("vpc")),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    plan.add(Effect::Delete {
        id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "ec2.Subnet",
            "subnet",
        )),
        identifier: crate::effect::fixture_applied_identifier("subnet-456"),
        generation: EffectGeneration::Current,
        directives: Directives::default(),
        binding: Some(absolute_binding("subnet")),
        dependencies: crate::test_support::persisted([test_resolved_id("ec2.Vpc", "vpc")]).into(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });

    let deps = plan
        .dependency_analysis_for_test(std::iter::empty())
        .expect("dependency analysis must resolve")
        .into_deps_of();

    // vpc delete (idx 0) must depend on subnet delete (idx 1)
    // because subnet must be deleted before vpc (reverse dependency)
    assert!(
        deps[&0].contains(&1),
        "vpc delete should depend on subnet delete (reverse ordering). deps: {:?}",
        deps
    );
    // subnet delete (idx 1) should NOT depend on vpc delete (idx 0)
    assert!(
        !deps[&1].contains(&0),
        "subnet delete should not depend on vpc delete. deps: {:?}",
        deps
    );
}

/// Test that ResourceRef values in dependent resources are resolved using
/// state attributes from predecessor resources (binding_map propagation).
#[tokio::test]
async fn test_resource_ref_resolved_from_predecessor_state() {
    let provider = RecordingMockProvider::new();

    // VPC resource with binding "vpc"
    let mut vpc = Resource::new("test", "vpc");
    vpc.binding = Some(absolute_binding("vpc"));
    vpc.set_attr(
        "cidr_block",
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );
    let vpc_id = vpc.id.clone();

    // Subnet resource that references vpc.vpc_id
    let mut subnet = Resource::new("test", "subnet");
    subnet.set_attr(
        "vpc_id",
        Value::root_resource_ref("vpc".to_string(), "vpc_id".to_string(), vec![]),
    );
    subnet.set_attr(
        "cidr_block",
        Value::Concrete(ConcreteValue::String("10.0.1.0/24".into())),
    );
    subnet.dependencies.value_bindings =
        std::collections::BTreeSet::from([absolute_binding("vpc")]);
    let subnet_id = subnet.id.clone();

    let plan = create_plan_from_fixture_resources(vec![vpc, subnet]);

    // VPC create returns state with vpc_id
    let vpc_state = State::existing(
        vpc_id.clone(),
        vec![(
            "vpc_id".to_string(),
            Value::Concrete(ConcreteValue::String("vpc-12345".into())),
        )]
        .into_iter()
        .map(|(key, value)| (key, value.to_snapshot()))
        .collect::<std::collections::BTreeMap<_, _>>(),
    )
    .with_identifier("vpc-12345");
    provider.push_create(Ok(vpc_state));

    // Subnet create returns state
    let subnet_state = State::existing(
        subnet_id.clone(),
        vec![(
            "subnet_id".to_string(),
            Value::Concrete(ConcreteValue::String("subnet-67890".into())),
        )]
        .into_iter()
        .map(|(key, value)| (key, value.to_snapshot()))
        .collect::<std::collections::BTreeMap<_, _>>(),
    )
    .with_identifier("subnet-67890");
    provider.push_create(Ok(subnet_state));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 2, "Both resources should succeed");
    assert_eq!(result.failure_count(), 0, "No failures expected");

    // Check that the subnet received vpc_id = "vpc-12345" (resolved from state)
    let create_calls = provider.create_calls();
    assert_eq!(create_calls.len(), 2, "Should have 2 create calls");

    // First call should be VPC
    assert_eq!(create_calls[0].0, vpc_id.to_string());

    // Second call should be subnet with resolved vpc_id
    assert_eq!(create_calls[1].0, subnet_id.to_string());
    let subnet_attrs = &create_calls[1].1;
    crate::assert_differ_eq!(
        subnet_attrs.get("vpc_id"),
        Some(&Value::Concrete(ConcreteValue::String("vpc-12345".into()))),
        "Subnet's vpc_id should be resolved from VPC state, got: {:?}",
        subnet_attrs.get("vpc_id")
    );
}

/// A mock provider that records the resource attributes passed to create().
type CreateLog = Vec<(String, HashMap<String, Value>)>;

struct RecordingMockProvider {
    create_results: Mutex<Vec<ProviderResult<crate::provider::CreateOutcome>>>,
    /// Records: (resource_id_string, resolved_attributes)
    create_log: Arc<Mutex<CreateLog>>,
}

impl RecordingMockProvider {
    fn new() -> Self {
        Self {
            create_results: Mutex::new(Vec::new()),
            create_log: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn push_create(&self, result: ProviderResult<State>) {
        self.create_results
            .lock()
            .unwrap()
            .push(result.map(|state| {
                crate::provider::CreateOutcome::fixture_success(applied_state_for_test(state))
            }));
    }

    fn create_calls(&self) -> Vec<(String, HashMap<String, Value>)> {
        self.create_log.lock().unwrap().clone()
    }
}

impl Provider for RecordingMockProvider {
    fn name(&self) -> &str {
        "recording_mock"
    }

    fn read(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        Box::pin(async { Err(ProviderError::internal("not implemented")) })
    }

    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { Err(ProviderError::internal("not implemented")) })
    }

    fn create(
        &self,
        id: &ResourceId,
        request: CreateRequest,
        attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        let id_str = id.to_string();
        let attrs = request.resource().as_resource().resolved_attributes();
        self.create_log.lock().unwrap().push((id_str, attrs));
        let result = self.create_results.lock().unwrap().remove(0);
        Box::pin(async move { result.map_err(|error| attempt.not_created(error)) })
    }

    unexpected_resume_create!();

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &crate::provider::AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        Box::pin(async { Err(ProviderError::internal("not implemented")) })
    }

    fn delete(
        &self,
        _attempt: crate::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { Err(ProviderError::internal("not implemented")) })
    }
}

struct CascadeReplaceProvider {
    create_log: Arc<Mutex<CreateLog>>,
    call_log: Arc<Mutex<Vec<(String, String)>>>,
}

impl CascadeReplaceProvider {
    fn new() -> Self {
        Self {
            create_log: Arc::new(Mutex::new(Vec::new())),
            call_log: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn create_calls(&self) -> Vec<(String, HashMap<String, Value>)> {
        self.create_log.lock().unwrap().clone()
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.call_log.lock().unwrap().clone()
    }
}

impl Provider for CascadeReplaceProvider {
    fn name(&self) -> &str {
        "cascade_replace"
    }

    fn read(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        Box::pin(async { Err(ProviderError::internal("read not used")) })
    }

    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
    }

    fn create(
        &self,
        id: &ResourceId,
        request: CreateRequest,
        attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        let id = id.clone();
        let attrs = request.resource().as_resource().resolved_attributes();
        self.call_log
            .lock()
            .unwrap()
            .push(("create".to_string(), id.to_string()));
        self.create_log
            .lock()
            .unwrap()
            .push((id.to_string(), attrs.clone()));

        Box::pin(async move {
            if id.resource_type == "ec2.Vpc" {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                return Ok(crate::provider::CreateOutcome::fixture_success(
                    AppliedState::new(
                        id,
                        "vpc-new",
                        HashMap::from([(
                            "vpc_id".to_string(),
                            Value::Concrete(ConcreteValue::String("vpc-new".into())),
                        )]),
                    )
                    .expect("fixture identifier is non-empty"),
                ));
            }

            if id.resource_type == "ec2.Subnet" {
                return Ok(crate::provider::CreateOutcome::fixture_success(
                    AppliedState::new(
                        id,
                        "subnet-new",
                        HashMap::from([(
                            "subnet_id".to_string(),
                            Value::Concrete(ConcreteValue::String("subnet-new".into())),
                        )]),
                    )
                    .expect("fixture identifier is non-empty"),
                ));
            }

            Err(attempt.not_created(ProviderError::internal(format!("unexpected create {id}"))))
        })
    }

    unexpected_resume_create!();

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &crate::provider::AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        Box::pin(async { Err(ProviderError::internal("update not used")) })
    }

    fn delete(&self, attempt: crate::provider::DeleteAttempt) -> BoxFuture<'_, ProviderResult<()>> {
        let id = attempt.id();
        let id = id.clone();
        self.call_log
            .lock()
            .unwrap()
            .push(("delete".to_string(), id.to_string()));
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test(start_paused = true)]
async fn cascading_replacement_child_create_uses_new_parent_binding() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};
    use crate::differ::{CascadeDependents, DeferredCreateTargets, create_plan_with_cascades};
    use crate::schema::SchemaRegistry;

    fn string(value: &str) -> Value {
        Value::Concrete(ConcreteValue::String(value.to_string().into()))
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

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        (PatternResourceSchema::new("ec2.Vpc")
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
            .with_coexisting_replacement())
        .validate()
        .expect("schema fixture must be valid"),
    );
    schemas.insert(
        "",
        (PatternResourceSchema::new("ec2.Subnet")
            .attribute(
                PatternAttributeSchema::optional("vpc_id", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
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
            .attribute(
                PatternAttributeSchema::provider_populated(
                    "subnet_id",
                    PatternAttributeType::string(),
                )
                .build(),
            )
            .with_coexisting_replacement())
        .validate()
        .expect("schema fixture must be valid"),
    );

    let mut managed_vpc = Resource::new("ec2.Vpc", "vpc")
        .with_root_binding("vpc")
        .with_attribute("cidr_block", string("10.221.0.0/16"));
    managed_vpc.directives.create_before_destroy = true;
    let unresolved_vpc = managed_vpc.clone();

    let managed_subnet = Resource::new("ec2.Subnet", "subnet")
        .with_root_binding("subnet")
        .with_root_dependency_bindings(std::collections::BTreeSet::from(["vpc".to_string()]))
        .with_attribute("vpc_id", string("vpc-old"))
        .with_attribute("cidr_block", string("10.221.1.0/24"))
        .with_attribute("availability_zone", string("ap-northeast-1c"));
    let unresolved_subnet = Resource::new("ec2.Subnet", "subnet")
        .with_root_binding("subnet")
        .with_attribute("vpc_id", Value::root_resource_ref("vpc", "vpc_id", vec![]))
        .with_attribute("cidr_block", string("10.221.1.0/24"))
        .with_attribute("availability_zone", string("ap-northeast-1c"));

    let vpc_id = managed_vpc.id.clone();
    let subnet_id = managed_subnet.id.clone();
    let current_states = HashMap::from([
        (
            vpc_id.clone(),
            state(
                &vpc_id,
                &[
                    ("cidr_block", string("10.220.0.0/16")),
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
                    ("vpc_id", string("vpc-old")),
                    ("cidr_block", string("10.220.1.0/24")),
                    ("availability_zone", string("ap-northeast-1a")),
                ],
                "subnet-old",
            ),
        ),
    ]);
    let plan_input_states = crate::resource::into_plan_input_current_map_from_states(
        current_states.clone(),
        &schemas,
        &[managed_vpc.clone(), managed_subnet.clone()],
    );
    let managed_resources = vec![managed_vpc, managed_subnet];
    let authored_resources = vec![unresolved_vpc, unresolved_subnet];
    let unresolved_resources = authored_resources
        .iter()
        .cloned()
        .map(|resource| {
            (
                ResolvedResourceId::new(resource.id.clone()),
                UnresolvedResource::from_pre_resolve(resource),
            )
        })
        .collect::<HashMap<_, _>>();
    let unresolved = resolved_fixture_resources(authored_resources);
    let managed = resolved_fixture_resources(managed_resources.clone());
    let (schemas, comparison_provider) = crate::provider::comparison_fixture_for_test(
        &schemas,
        managed.iter().map(|resource| &resource.id),
    );
    let desired = crate::resource::plan_input_desired_resources(&managed, &schemas);
    let plan = create_plan_with_cascades(
        &desired,
        CascadeDependents::new(
            &crate::differ::CascadeSource::from_resolved_provenance(&unresolved),
            crate::test_support::resolved_targets(
                DeferredCreateTargets::partition_for_expansion(
                    crate::parser::ExpandedFile::<()>::default().into_deferred_for_expressions(),
                    &crate::binding_index::IterableBindings::from_upstream_only(Default::default()),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .1,
            ),
            &DataSourceValues::empty(),
        ),
        &[],
        &comparison_provider,
        crate::differ::PlanPriorStates::new(&plan_input_states, &crate::differ::Orphans::new()),
        &HashMap::new(),
        &schemas,
        &crate::provider::RawSavedAttrs::default().lift(&schemas),
        &HashMap::new(),
        &[],
        &std::collections::HashSet::new(),
        &crate::identifier::OtherInstanceMatches::empty(),
        &crate::references::prepare_empty_for_tests(),
    )
    .expect("test provider hints should succeed")
    .finish(std::iter::empty(), |_| {});
    assert_eq!(plan.replace_display_info().count(), 2);

    let deps = plan
        .dependency_analysis_for_test(unresolved_resources.keys())
        .expect("dependency analysis must resolve")
        .into_deps_of();
    let vpc_create_idx = plan
        .effects()
        .iter()
        .position(|effect| matches!(effect, Effect::Create(resource) if resource.id == vpc_id))
        .expect("plan should contain replacement VPC create");
    let subnet_create_idx = plan
        .effects()
        .iter()
        .position(|effect| matches!(effect, Effect::Create(resource) if resource.id == subnet_id))
        .expect("plan should contain replacement subnet create");
    assert!(
        deps[&subnet_create_idx].contains(&vpc_create_idx),
        "subnet create must depend on replacement VPC create; deps: {deps:?}; effects: {:?}",
        plan.effects()
    );
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: &managed_resources,
        compositions: &[],
        managed_current: &plan_input_states,
        data_source_values: &DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let provider = CascadeReplaceProvider::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &plan.check_inputs(&schemas, &HashMap::new()).unwrap(),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &unresolved_resources,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings,
        managed_current: crate::resource::current_map_from_states(current_states),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.failure_count(), 0, "events: {:?}", observer.events());

    let calls = provider.create_calls();
    let subnet_create = calls
        .iter()
        .find(|(id, _)| id == "ec2.Subnet.subnet")
        .unwrap_or_else(|| panic!("subnet create missing from calls: {calls:?}"));
    crate::assert_differ_eq!(
        subnet_create.1.get("vpc_id"),
        Some(&Value::Concrete(ConcreteValue::String("vpc-new".into()))),
        "subnet create must resolve vpc.vpc_id from the replacement VPC state; calls: {calls:?}"
    );

    let call_log = provider.calls();
    let vpc_create_pos = call_position(&call_log, "create", "ec2.Vpc.vpc");
    let subnet_create_pos = call_position(&call_log, "create", "ec2.Subnet.subnet");
    assert!(
        vpc_create_pos < subnet_create_pos,
        "replacement parent create must dispatch before dependent child create; calls: {call_log:?}"
    );
}

#[tokio::test]
async fn test_wait_effect_polls_then_unblocks_downstream() {
    use crate::wait::predicate::{AttrPath, WaitPredicate};

    let provider = MockProvider::new();

    // Plan: Create cert → Wait cert_issued (target = cert) → Create dist
    let cert = make_resource("cert", &[]);
    let cert_id = cert.id.clone();
    let mut dist = make_resource("dist", &[]);
    // `dist` references the wait binding so the scheduler links it.
    dist.set_attr(
        "ref_cert_issued".to_string(),
        Value::root_resource_ref("cert_issued".to_string(), "arn".to_string(), vec![]),
    );
    dist.dependencies.value_bindings = [absolute_binding("cert_issued")].into_iter().collect();
    let dist_id = dist.id.clone();

    let mut plan = Plan::new();
    plan.add(create_effect(cert.clone()));
    plan.add(Effect::Wait {
        id: ResolvedResourceId::with_identity("__wait", "cert_issued"),
        target_id: managed_wait_target(cert_id.clone()),
        until: WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<crate::wait::WaitRhs>(
                serde_json::json!({"String": "'ISSUED'"}),
            )
            .unwrap(),
        )
        .unwrap(),
        until_surface: "cert.status == ISSUED".to_string(),
        timeout: std::time::Duration::from_secs(60),
        interval: std::time::Duration::from_millis(1),
        explicit_dependencies: Default::default(),
    });
    plan.add(Effect::Create(
        resolved_fixture_resources_with_wait(vec![cert.clone(), dist], "cert_issued", "cert")
            .remove(1),
    ));

    // create cert → state with status PENDING (the Create result; the
    // wait polls via read for ISSUED).
    let mut create_attrs = HashMap::new();
    create_attrs.insert(
        "status".to_string(),
        Value::Concrete(ConcreteValue::String("PENDING_VALIDATION".into())),
    );
    provider.push_create(Ok(State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(create_attrs),
    )
    .with_identifier("acm-cert-id")));
    // wait reads: PENDING → PENDING → ISSUED
    let mut pending = HashMap::new();
    pending.insert(
        "status".to_string(),
        Value::Concrete(ConcreteValue::String("PENDING_VALIDATION".into())),
    );
    let mut issued = HashMap::new();
    issued.insert(
        "status".to_string(),
        Value::Concrete(ConcreteValue::String("ISSUED".into())),
    );
    issued.insert(
        "arn".to_string(),
        Value::Concrete(ConcreteValue::String("arn:aws:acm:...".into())),
    );
    provider.push_read(Ok(State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(pending.clone()),
    )));
    provider.push_read(Ok(State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(pending),
    )));
    provider.push_read(Ok(State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(issued),
    )));
    // create dist → succeeds
    provider.push_create(Ok(ok_state(&dist_id)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(
        result.success_count,
        3,
        "expected 3 successful effects (cert create + wait + dist create), got {} (events: {:?})",
        result.success_count,
        observer.events()
    );
    assert_eq!(result.failure_count(), 0);

    let calls = provider.calls();
    assert_eq!(calls[0], ("create".to_string(), cert_id.to_string()));
    // Three reads from the wait polling loop.
    assert_eq!(calls[1], ("read".to_string(), cert_id.to_string()));
    assert_eq!(calls[2], ("read".to_string(), cert_id.to_string()));
    assert_eq!(calls[3], ("read".to_string(), cert_id.to_string()));
    // dist create must follow the wait.
    assert_eq!(calls[4], ("create".to_string(), dist_id.to_string()));
}

/// carina#3061 — a downstream resource that references
/// `<wait_binding>.<attr>` **nested inside a Map attribute** (the real
/// `awscc.cloudfront.Distribution` shape:
/// `distribution_config.viewer_certificate.acm_certificate_arn =
/// cert_issued.certificate_arn`) must resolve to the wait target's
/// post-`until` attribute value at apply time.
///
/// The regression: `dependency_bindings` is populated by the real
/// resolver helper (`get_resource_value_ref_dependencies`), exactly as
/// the apply pipeline does — *not* hand-set as in
/// `test_wait_effect_polls_then_unblocks_downstream`. If the nested-map
/// `ResourceRef` to the wait binding does not produce a scheduler edge
/// to the `Effect::Wait`, the Distribution is dispatched before the
/// wait records `cert_issued`'s attributes and `assert_known_attribute`
/// rejects the still-`Deferred` ref with the self-contradicting
/// "add a `wait` block" error.
#[tokio::test]
async fn test_wait_downstream_nested_map_ref_resolves_at_apply() {
    use crate::wait::predicate::{AttrPath, WaitPredicate};

    let provider = MockProvider::new();

    let cert = make_resource("cert", &[]);
    let cert_id = cert.id.clone();

    // `dist` references the wait binding from *inside a nested Map*,
    // mirroring `viewer_certificate = { acm_certificate_arn =
    // cert_issued.certificate_arn }`.
    let mut dist = Resource::new("test", "dist");
    dist.binding = Some(absolute_binding("dist"));
    let mut viewer_certificate = indexmap::IndexMap::new();
    viewer_certificate.insert(
        "acm_certificate_arn".to_string(),
        Value::root_resource_ref(
            "cert_issued".to_string(),
            "certificate_arn".to_string(),
            vec![],
        ),
    );
    let mut distribution_config = indexmap::IndexMap::new();
    distribution_config.insert(
        "viewer_certificate".to_string(),
        Value::Concrete(ConcreteValue::Map(viewer_certificate)),
    );
    dist.set_attr(
        "distribution_config".to_string(),
        Value::Concrete(ConcreteValue::Map(distribution_config)),
    );
    // Populate dependency_bindings the way the real apply pipeline does
    // (resolver.rs:70 -> get_resource_value_ref_dependencies), instead
    // of hand-setting the set. This is the load-bearing difference from
    // the existing flat-ref test.
    dist.dependencies.value_bindings =
        crate::deps::get_resource_value_ref_dependencies(crate::parser::ResourceRef::<
            ModuleSource,
            crate::resource::NoPlaceholder,
        >::Resource(&dist))
        .into_iter()
        .collect();
    let dist_id = dist.id.clone();

    // Sanity: the resolver helper must have recovered the wait binding
    // from the *nested* ref. If this fails the scheduler can never link
    // the Distribution to the wait.
    assert!(
        dist.dependencies
            .value_bindings
            .contains(&absolute_binding("cert_issued")),
        "get_resource_value_ref_dependencies must recover the nested \
         `cert_issued` ref; got {:?}",
        dist.dependencies.value_bindings
    );

    let mut plan = Plan::new();
    plan.add(create_effect(cert.clone()));
    plan.add(Effect::Wait {
        id: ResolvedResourceId::with_identity("__wait", "cert_issued"),
        target_id: managed_wait_target(cert_id.clone()),
        until: WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<crate::wait::WaitRhs>(
                serde_json::json!({"String": "'ISSUED'"}),
            )
            .unwrap(),
        )
        .unwrap(),
        until_surface: "cert.status == ISSUED".to_string(),
        timeout: std::time::Duration::from_secs(60),
        interval: std::time::Duration::from_millis(1),
        explicit_dependencies: Default::default(),
    });
    plan.add(Effect::Create(
        resolved_fixture_resources_with_wait(vec![cert.clone(), dist], "cert_issued", "cert")
            .remove(1),
    ));

    // create cert → PENDING; wait polls read → PENDING → ISSUED+arn.
    let mut create_attrs = HashMap::new();
    create_attrs.insert(
        "status".to_string(),
        Value::Concrete(ConcreteValue::String("PENDING_VALIDATION".into())),
    );
    provider.push_create(Ok(State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(create_attrs),
    )
    .with_identifier("acm-cert-id")));
    let mut pending = HashMap::new();
    pending.insert(
        "status".to_string(),
        Value::Concrete(ConcreteValue::String("PENDING_VALIDATION".into())),
    );
    let mut issued = HashMap::new();
    issued.insert(
        "status".to_string(),
        Value::Concrete(ConcreteValue::String("ISSUED".into())),
    );
    issued.insert(
        "certificate_arn".to_string(),
        Value::Concrete(ConcreteValue::String(
            "arn:aws:acm:us-east-1:111:certificate/abc"
                .to_string()
                .into(),
        )),
    );
    provider.push_read(Ok(State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(pending),
    )));
    provider.push_read(Ok(State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(issued),
    )));
    provider.push_create(Ok(ok_state(&dist_id)));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(
        result.failure_count(),
        0,
        "no effect should fail; events: {:?}",
        observer.events()
    );
    assert_eq!(
        result.success_count,
        3,
        "cert create + wait + dist create must all succeed; events: {:?}",
        observer.events()
    );

    // The Distribution's create must have run after the wait and seen
    // the resolved `certificate_arn` nested in the Map.
    let calls = provider.calls();
    let dist_create_pos = calls
        .iter()
        .position(|(op, id)| op == "create" && id == &dist_id.to_string())
        .expect("dist create must have happened");
    let last_read_pos = calls
        .iter()
        .rposition(|(op, _)| op == "read")
        .expect("wait must have polled via read");
    assert!(
        dist_create_pos > last_read_pos,
        "dist create ({dist_create_pos}) must follow the wait's last \
         poll ({last_read_pos}); calls: {calls:?}"
    );
}

#[tokio::test]
async fn test_wait_state_writeback_skips_synthetic_wait_id() {
    use crate::wait::predicate::{AttrPath, WaitPredicate};

    let provider = MockProvider::new();
    let cert = make_resource("cert", &[]);
    let cert_id = cert.id.clone();

    let mut plan = Plan::new();
    plan.add(create_effect(cert.clone()));
    plan.add(Effect::Wait {
        id: ResolvedResourceId::with_identity("__wait", "cert_issued"),
        target_id: managed_wait_target(cert_id.clone()),
        until: WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<crate::wait::WaitRhs>(
                serde_json::json!({"String": "'ISSUED'"}),
            )
            .unwrap(),
        )
        .unwrap(),
        until_surface: "cert.status == ISSUED".to_string(),
        timeout: std::time::Duration::from_secs(60),
        interval: std::time::Duration::from_millis(1),
        explicit_dependencies: Default::default(),
    });

    let mut issued = HashMap::new();
    issued.insert(
        "status".to_string(),
        Value::Concrete(ConcreteValue::String("ISSUED".into())),
    );
    provider.push_create(Ok(State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(issued.clone()),
    )
    .with_identifier("acm-cert-id")));
    provider.push_read(Ok(State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(issued),
    )));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 2);
    // The wait's captured State is keyed under a synthetic `__wait`
    // ResourceId. This is what guarantees state writeback never sees
    // it as a real resource — `sorted_resources` (the writeback input)
    // does not contain `__wait` IDs.
    let synthetic = ResourceId::with_identity("__wait", "cert_issued");
    assert!(
        result.applied_states.contains_key(&synthetic),
        "wait should register its captured State under the __wait synthetic id"
    );
}

/// carina#3032 — when a chained `[idx].field` access cannot be
/// resolved at apply time (because the upstream resource did not
/// return the referenced attribute — e.g. ACM
/// `domain_validation_options` is populated asynchronously after
/// RequestCertificate), the executor must fail with an actionable
/// error that names the unresolved reference, **not** silently pass
/// the literal `ResourceRef` to the provider where it surfaces as
/// a generic "cannot serialize at WASM provider boundary" error.
///
/// Pre-fix: `resolve_ref_value` bails out on the missing
/// `domain_validation_options` key (resolver.rs:254 catch-all),
/// returns the original `ResourceRef` unchanged, the dependent's
/// `resource_records` reaches `Provider::create()` as
/// `Value::Concrete(List([Value::Deferred(ResourceRef { … })]))`,
/// and the WASM serializer's `core_to_wit_value` rejects it with
/// the unhelpful contract message.
///
/// carina#4601: a completed source missing the top-level attribute fails
/// resolution before provider dispatch. The diagnostic names that source and
/// suggests removing the reference or using a default, without a wait hint.
#[tokio::test]
async fn test_chained_index_then_field_missing_after_create_reports_absence_without_wait_hint() {
    use crate::resource::{AccessPath, ConcreteValue, PathSegment, Subscript};

    let provider = MockProvider::new();

    // The cert resource — no DSL attrs that reference DVO; the
    // attribute would be populated only by the create's read-back
    // state. Mirror the real ACM Certificate's user-facing shape.
    let cert = {
        let mut r = Resource::new("test", "cert");
        r.binding = Some(absolute_binding("cert"));
        r.set_attr(
            "domain_name",
            Value::Concrete(ConcreteValue::String("example.com".into())),
        );
        r
    };
    let cert_id = cert.id.clone();

    // The dependent resource mirrors the failing route53 RecordSet
    // attributes from the issue:
    //   resource_records = [cert.domain_validation_options[0].resource_record_value]
    let record = {
        let mut r = Resource::new("test", "record");
        r.binding = Some(absolute_binding("record"));
        r.dependencies.value_bindings = [absolute_binding("cert")].into_iter().collect();
        let value_path = AccessPath::root_with_segments(
            "cert",
            "domain_validation_options",
            vec![
                PathSegment::Subscript {
                    index: Subscript::Int { index: 0 },
                },
                PathSegment::Field {
                    name: "resource_record_value".to_string(),
                },
            ],
        );
        r.set_attr(
            "resource_records",
            Value::Concrete(ConcreteValue::List(vec![Value::Deferred(
                DeferredValue::ResourceRef { path: value_path },
            )])),
        );
        r
    };
    let record_id = record.id.clone();

    let plan = create_plan_from_fixture_resources(vec![cert, record]);

    // Mirror the AWS RequestCertificate read-back race: the DVO list
    // is populated asynchronously by ACM after RequestCertificate
    // returns, so the create read-back surfaces zero DVO entries
    // and the AWS provider's `read_acm_certificate` *omits* the
    // `domain_validation_options` key entirely
    // (carina-provider-aws::services::acm::certificate.rs:210
    // `if !dvs.is_empty()`).
    provider.push_create(Ok(
        State::existing(cert_id.clone(), HashMap::new()).with_identifier("acm-cert-id")
    ));
    // Reserve a create slot for the record in case the executor
    // attempts it before failing — pre-fix it would have, and the
    // mock would otherwise panic-on-empty-queue masking the actual
    // bug.
    provider.push_create(Ok(
        State::existing(record_id.clone(), HashMap::new()).with_identifier("rrset-id")
    ));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    // Cert succeeds; the record fails at apply-time resolution
    // *before* reaching the provider — no `create` call for the
    // record should be recorded.
    assert_eq!(result.success_count, 1, "events: {:?}", observer.events());
    assert_eq!(result.failure_count(), 1, "events: {:?}", observer.events());

    let captured = provider.captured_create_resources();
    assert!(
        captured.iter().all(|r| r.id != record_id),
        "record resource must NOT be passed to create (resolution \
         should fail upstream); captured: {:?}",
        captured.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
    );

    // The source completed without returning this output, so the diagnostic
    // must describe absence rather than suggest another wait block.
    let failed_event = observer
        .events()
        .iter()
        .find(|e| e.starts_with("failed:") && e.contains("record"))
        .cloned()
        .unwrap_or_else(|| {
            panic!(
                "expected a `failed:` event for the record resource; \
                 got events: {:?}",
                observer.events()
            )
        });
    assert!(
        failed_event.contains(
            "`cert.domain_validation_options` refers to an attribute that `cert` does not have: the provider did not return it. Remove the reference, or use `cert.domain_validation_options ?? <default>`."
        ),
        "error must identify the completed source's missing output: {failed_event}",
    );
    assert!(
        !failed_event.contains("wait"),
        "a completed source's missing attribute must not suggest waiting: {failed_event}",
    );
}

#[tokio::test]
async fn test_apply_rejects_wrong_shape_access_without_wait_guidance() {
    use crate::resource::{AccessPath, ConcreteValue, PathSegment, Subscript};

    let provider = MockProvider::new();
    let mut consumer = Resource::new("test", "consumer");
    consumer.binding = Some(absolute_binding("consumer"));
    consumer
        .dependencies
        .value_bindings
        .insert(absolute_binding("q"));
    consumer.set_attr(
        "name",
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root_with_segments(
                "q",
                "identifier",
                vec![PathSegment::Subscript {
                    index: Subscript::Int { index: 0 },
                }],
            ),
        }),
    );
    let consumer_id = consumer.id.clone();

    let mut data_source = DataSource::new("test", "q");
    data_source.binding = Some(absolute_binding("q"));
    let (mut resolved_managed, mut resolved_data_sources) = resolved_fixture_graph(
        std::slice::from_ref(&consumer),
        std::slice::from_ref(&data_source),
    );
    let mut plan = Plan::new();
    plan.add(Effect::Read {
        resource: resolved_data_sources.remove(0),
    });
    plan.add(Effect::Create(resolved_managed.remove(0)));
    // Keep a slot available so a regression that forwards the unresolved
    // value reaches the assertion below instead of panicking in the mock.
    provider.push_create(Ok(
        State::existing(consumer_id.clone(), HashMap::new()).with_identifier("consumer-id")
    ));

    let mut bindings = ResolvedBindings::default();
    bindings.set(
        "q",
        HashMap::from([(
            "identifier".to_string(),
            Value::Concrete(ConcreteValue::String("q-123".into())),
        )]),
        crate::binding_index::BindingValueSource::DataSource,
    );

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.success_count, 0, "events: {:?}", observer.events());
    assert_eq!(result.failure_count(), 1, "events: {:?}", observer.events());
    assert!(
        provider
            .captured_create_resources()
            .iter()
            .all(|resource| resource.id != consumer_id),
        "wrong-shape value must fail before the provider boundary"
    );
    let events = observer.events();
    let failure = events
        .iter()
        .find(|event| event.starts_with("failed:") && event.contains("consumer"))
        .expect("consumer failure event");
    assert!(
        failure.contains("cannot apply access [0] to string"),
        "unexpected apply error: {failure}"
    );
    assert!(
        !failure.contains("wait"),
        "wrong shape is permanent and must not suggest waiting: {failure}"
    );
}

/// Regression for carina#3046.
///
/// Companion to `test_chained_index_then_field_missing_after_create_reports_absence_without_wait_hint`
/// above: when the upstream's post-create state *does* publish the
/// chained-access attribute (the AWS ACM case where the provider's
/// `read_acm_certificate` returns `domain_validation_options` populated),
/// the downstream's chained reference
/// `cert.domain_validation_options[0].resource_record.name` must
/// resolve into a concrete value before the downstream's `create()`
/// is invoked. The provider must see a fully-resolved literal, not a
/// `Value::Deferred(ResourceRef)`.
///
/// Pre-fix (the bug this issue captures) the executor errored out
/// with the "has not been published yet" message even though the
/// value was structurally present in the upstream's binding map.
#[tokio::test]
async fn test_chained_index_then_nested_field_resolves_from_post_create_state() {
    use crate::resource::{AccessPath, ConcreteValue, PathSegment, Subscript};
    use indexmap::IndexMap;

    let provider = RecordingMockProvider::new();

    // Upstream: ACM Certificate. No DSL attrs that mention DVO; the
    // attribute appears only via the create's post-read state, exactly
    // as `carina-provider-aws::services::acm::certificate.rs::read_acm_certificate`
    // inserts it.
    let cert = {
        let mut r = Resource::new("test", "cert");
        r.binding = Some(absolute_binding("cert"));
        r.set_attr(
            "domain_name",
            Value::Concrete(ConcreteValue::String("example.com".into())),
        );
        r
    };
    let cert_id = cert.id.clone();

    // Downstream: route53 RecordSet referencing the cert's
    // chained-access path. Uses the post-aws#295 *nested* shape:
    // `resource_record` is a struct with `name`/`type`/`value`.
    let record = {
        let mut r = Resource::new("test", "record");
        r.binding = Some(absolute_binding("record"));
        r.dependencies.value_bindings = [absolute_binding("cert")].into_iter().collect();
        let chained_dvo = |leaf: &str| {
            AccessPath::root_with_segments(
                "cert",
                "domain_validation_options",
                vec![
                    PathSegment::Subscript {
                        index: Subscript::Int { index: 0 },
                    },
                    PathSegment::Field {
                        name: "resource_record".to_string(),
                    },
                    PathSegment::Field {
                        name: leaf.to_string(),
                    },
                ],
            )
        };
        let name_path = chained_dvo("name");
        let value_path = chained_dvo("value");
        r.set_attr(
            "name",
            Value::Deferred(DeferredValue::ResourceRef { path: name_path }),
        );
        r.set_attr(
            "resource_records",
            Value::Concrete(ConcreteValue::List(vec![Value::Deferred(
                DeferredValue::ResourceRef { path: value_path },
            )])),
        );
        r
    };
    let record_id = record.id.clone();

    let plan = create_plan_from_fixture_resources(vec![cert, record]);

    // Cert create returns post-read state with DVO populated. Shape
    // mirrors what `read_acm_certificate` inserts after aws#295.
    let mut rr: IndexMap<String, Value> = IndexMap::new();
    rr.insert(
        "name".to_string(),
        Value::Concrete(ConcreteValue::String("_abc.example.com.".into())),
    );
    rr.insert(
        "type".to_string(),
        Value::Concrete(ConcreteValue::String("CNAME".into())),
    );
    rr.insert(
        "value".to_string(),
        Value::Concrete(ConcreteValue::String("_xyz.acm-validations.aws.".into())),
    );
    let mut dvo_entry: IndexMap<String, Value> = IndexMap::new();
    dvo_entry.insert(
        "domain_name".to_string(),
        Value::Concrete(ConcreteValue::String("example.com".into())),
    );
    dvo_entry.insert(
        "resource_record".to_string(),
        Value::Concrete(ConcreteValue::Map(rr)),
    );
    let cert_state = State::existing(
        cert_id.clone(),
        vec![(
            "domain_validation_options".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(dvo_entry),
            )])),
        )]
        .into_iter()
        .map(|(key, value)| (key, value.to_snapshot()))
        .collect::<std::collections::BTreeMap<_, _>>(),
    )
    .with_identifier("acm-cert-id");
    provider.push_create(Ok(cert_state));

    let record_state =
        State::existing(record_id.clone(), HashMap::new()).with_identifier("rrset-id");
    provider.push_create(Ok(record_state));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(
        result.failure_count(),
        0,
        "no failures expected; events: {:?}",
        observer.events()
    );
    assert_eq!(
        result.success_count,
        2,
        "both cert and record must succeed; events: {:?}",
        observer.events()
    );

    // The downstream `create()` call must have received concrete
    // values resolved from the upstream's post-create state, not the
    // original `Value::Deferred(ResourceRef)`.
    let calls = provider.create_calls();
    assert_eq!(calls.len(), 2, "expected 2 create calls");
    assert_eq!(
        calls[0].0,
        cert_id.to_string(),
        "cert must be created before record (dependency order)",
    );
    let (record_call_id, record_attrs) = &calls[1];
    assert_eq!(record_call_id, &record_id.to_string());

    crate::assert_differ_eq!(
        record_attrs.get("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "_abc.example.com.".into()
        ))),
        "record's `name` must resolve from chained access; got: {:?}",
        record_attrs.get("name"),
    );

    let resource_records = record_attrs
        .get("resource_records")
        .expect("record must carry `resource_records` attribute");
    crate::assert_differ_eq!(
        resource_records,
        &Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::String("_xyz.acm-validations.aws.".into())
        )])),
        "`resource_records` list element must resolve from chained \
         access into the post-create state; got: {resource_records:?}",
    );
}

// -----------------------------------------------------------------------
// carina#3119: wait target identifier must be resolved at apply time from
// the just-created resource's state, not the plan-time value.
// -----------------------------------------------------------------------

/// Provider whose `read` only succeeds when handed the *correct* created
/// identifier; with `None` (or a wrong identifier) it returns not-found,
/// exactly like the real AWS ACM provider. It records every identifier
/// passed to `read` so the test can assert what the apply path threaded
/// through.
struct IdentifierAwareProvider {
    expected_identifier: String,
    /// State returned by `create` (carries the real identifier + the
    /// attribute the wait predicate checks).
    created_state: Mutex<Option<State>>,
    read_identifiers: Arc<Mutex<Vec<String>>>,
}

impl IdentifierAwareProvider {
    fn new(expected_identifier: &str, created_state: State) -> Self {
        Self {
            expected_identifier: expected_identifier.to_string(),
            created_state: Mutex::new(Some(created_state)),
            read_identifiers: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn read_identifiers(&self) -> Vec<String> {
        self.read_identifiers.lock().unwrap().clone()
    }
}

impl Provider for IdentifierAwareProvider {
    fn name(&self) -> &str {
        "identifier-aware"
    }

    fn read(
        &self,
        id: &ResourceId,
        identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        let owned = identifier.as_str().to_string();
        self.read_identifiers.lock().unwrap().push(owned.clone());
        let id = id.clone();
        let expected = self.expected_identifier.clone();
        let state = self.created_state.lock().unwrap().clone();
        Box::pin(async move {
            if owned == expected {
                state
                    .map(fixture_read_outcome)
                    .ok_or_else(|| ProviderError::api_error("no canned state for read"))
            } else {
                Err(ProviderError::not_found(format!(
                    "wait target {id} not found (deleted out-of-band?)"
                ))
                .for_resource(id))
            }
        })
    }

    fn read_data_source(
        &self,
        _resource: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
        Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
    }

    fn create(
        &self,
        _id: &ResourceId,
        _request: CreateRequest,
        attempt: crate::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>> {
        let state = self.created_state.lock().unwrap().clone();
        Box::pin(async move {
            state
                .map(|state| {
                    crate::provider::CreateOutcome::fixture_success(applied_state_for_test(state))
                })
                .ok_or_else(|| {
                    attempt.not_created(ProviderError::api_error("no canned create state"))
                })
        })
    }

    unexpected_resume_create!();

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &crate::provider::AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: crate::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
        Box::pin(async move { Err(ProviderError::api_error("update not expected")) })
    }

    fn delete(
        &self,
        _attempt: crate::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move { Ok(()) })
    }
}

/// Regression for carina#3119: a resource created *in the same apply run*
/// must be polled with the identifier from the just-completed Create's state
/// (held in `applied_states`), not poll `provider.read` with no
/// identifier.
///
/// This exercises the real apply path (`execute_plan`). The pre-existing
/// wait unit tests in `wait.rs` use a provider that ignores the
/// identifier, so they never caught this.
#[tokio::test]
async fn wait_resolves_target_identifier_from_just_created_state() {
    use crate::wait::predicate::{AttrPath, WaitPredicate};

    let mut cert = Resource::new("test", "cert");
    cert.binding = Some(absolute_binding("cert"));
    let cert_id = cert.id.clone();

    // Post-create state: the provider hands back the real identifier
    // (unknown at plan time) plus the attribute the wait predicate reads.
    let mut created_attrs = HashMap::new();
    created_attrs.insert(
        "status".to_string(),
        Value::Concrete(ConcreteValue::String("issued".into())),
    );
    let created_state = State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(created_attrs),
    )
    .with_identifier("cert-arn-real");

    let provider = IdentifierAwareProvider::new("cert-arn-real", created_state);

    let mut plan = Plan::new();
    plan.add(create_effect(cert.clone()));
    plan.add(Effect::Wait {
        id: ResolvedResourceId::with_identity("__wait", "cert_issued"),
        target_id: managed_wait_target(cert_id.clone()),
        until: WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<crate::wait::WaitRhs>(
                serde_json::json!({"String": "'issued'"}),
            )
            .unwrap(),
        )
        .unwrap(),
        until_surface: "cert.status == \"issued\"".to_string(),
        timeout: std::time::Duration::from_secs(5),
        interval: std::time::Duration::from_millis(10),
        explicit_dependencies: Default::default(),
    });

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(
        result.failure_count(),
        0,
        "wait must not fail; the just-created identifier should reach \
         provider.read. read identifiers seen: {:?}",
        provider.read_identifiers()
    );
    assert_eq!(result.success_count, 2, "both Create and Wait must succeed");
    assert!(
        provider
            .read_identifiers()
            .iter()
            .any(|identifier| identifier == "cert-arn-real"),
        "the wait read must be called with the created identifier \
         resolved from applied_states, not the plan-time None; got: {:?}",
        provider.read_identifiers()
    );
}

#[tokio::test]
async fn deferred_materialization_failure_retains_reason_in_result_and_event() {
    let provider = MockProvider::new();
    let mut plan = Plan::new();
    plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
        Box::new(validation_deferred_for_expression()),
    )));

    let cert = make_resource("cert", &[]);
    let origins = HashMap::from([(
        ResolvedResourceId::new(cert.id.clone()),
        UnresolvedResource::from_pre_resolve(cert),
    )]);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &origins,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1);
    let [failure] = result.failures() else {
        panic!(
            "expected one retained deferred failure: {:?}",
            result.failures()
        );
    };
    let EffectFailureKind::DeferredMaterialization { failure } = failure.kind() else {
        panic!("expected typed deferred materialization failure: {failure:?}");
    };
    assert!(matches!(
        failure.as_ref(),
        DeferredCreateFailure::IterableUnknown {
            file: Some(file),
            line: 1,
            binding,
            expression,
            incomplete_producers: _incomplete_producers,
            candidates: _candidates,
        } if file == "main.crn"
            && binding.bound_binding_address() == Some(&absolute_binding("validation_records"))
            && expression == "cert.domain_validation_options"
    ));
    assert!(
        observer.events().iter().any(|event| {
            event.contains("failed:test.validation_records")
                && event.contains("cert.domain_validation_options")
                && event.contains("cannot create the resources of `validation_records`")
                && event.contains("main.crn:1")
        }),
        "events: {:?}",
        observer.events(),
    );
}

#[tokio::test]
async fn apply_time_unbound_child_collision_with_another_desired_id_is_typed_error() {
    let (template, bindings, schemas, child) = anonymous_deferred_collision_fixture();
    let collision_id = child.id.clone();
    let provider = MockProvider::new();
    provider.push_create(Ok(
        State::existing(collision_id.clone(), HashMap::new()).with_identifier("first")
    ));
    provider.push_create(Ok(
        State::existing(collision_id.clone(), HashMap::new()).with_identifier("second")
    ));
    let mut plan = Plan::new();
    plan.add(create_effect(child));
    plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
        Box::new(template),
    )));
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1, "events: {:?}", observer.events());
    assert!(
        observer.events().iter().any(|event| {
            event.contains("anonymous")
                && event.contains("collid")
                && event.contains(collision_id.identity_str().unwrap_or_default())
        }),
        "expected a typed anonymous-id collision: {:?}",
        observer.events(),
    );
}

#[tokio::test]
async fn apply_time_unbound_child_collision_with_unabsorbed_state_row_is_typed_error() {
    let (template, bindings, schemas, child) = anonymous_deferred_collision_fixture();
    let collision_id = child.id.clone();
    let provider = MockProvider::new();
    provider.push_create(Ok(
        State::existing(collision_id.clone(), HashMap::new()).with_identifier("new")
    ));
    let mut plan = Plan::new();
    plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
        Box::new(template),
    )));
    let current = Current::from_snapshot(
        State::existing(collision_id.clone(), HashMap::new()).with_identifier("existing"),
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::from([(collision_id.clone(), current)]),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1, "events: {:?}", observer.events());
    assert!(
        observer.events().iter().any(|event| {
            event.contains("anonymous")
                && event.contains("collid")
                && event.contains(collision_id.identity_str().unwrap_or_default())
        }),
        "expected a typed state collision: {:?}",
        observer.events(),
    );
}

fn legacy_unbound_deferred_replace(
    template: crate::parser::ExpandedDeferredForExpression,
    legacy_id: &ResourceId,
) -> Effect {
    Effect::DeferredReplace(Box::new(crate::test_support::compiled_replace(
        NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
            generation: crate::effect::EffectGeneration::Current,
            previous_attributes: Default::default(),
            id: crate::resource::ResolvedResourceId::new(legacy_id.clone()),
            identifier: crate::effect::fixture_applied_identifier("existing"),
            directives: Directives::default(),
            binding: legacy_id.identity_str().map(absolute_binding),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        }])
        .expect("fixture has one delete"),
        Box::new(template),
    )))
}

#[tokio::test]
async fn unbound_deferred_replace_deletes_conflicting_legacy_rows_before_creating_children() {
    let (template, bindings, schemas, child) = anonymous_deferred_collision_fixture();
    let child_id = child.id.clone();
    let legacy_id = ResourceId::with_provider_identity("mock", "test.Child", "_values[0]", None);
    let provider = MockProvider::new();
    provider.push_delete(Ok(()));
    provider.push_create(Ok(
        State::existing(child_id.clone(), HashMap::new()).with_identifier("replacement")
    ));

    let mut plan = Plan::new();
    plan.add(legacy_unbound_deferred_replace(template, &legacy_id));
    let current = Current::from_snapshot(
        State::existing(legacy_id.clone(), HashMap::new()).with_identifier("existing"),
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::from([(legacy_id.clone(), current)]),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.failure_count(), 0, "events: {:?}", observer.events());

    let calls = provider.calls();
    assert!(
        call_position(&calls, "delete", &legacy_id.to_string())
            < call_position(&calls, "create", &child_id.to_string()),
        "Conflicting anonymous children must delete their legacy rows before creation; calls: {calls:?}",
    );
}

#[tokio::test]
async fn unbound_deferred_replace_keeps_legacy_rows_when_gate_fails() {
    let (template, _bindings, schemas, _child) = anonymous_deferred_collision_fixture();
    let legacy_id = ResourceId::with_provider_identity("mock", "test.Child", "_values[0]", None);
    let provider = MockProvider::new();
    let mut plan = Plan::new();
    plan.add(legacy_unbound_deferred_replace(template, &legacy_id));
    let current = Current::from_snapshot(
        State::existing(legacy_id.clone(), HashMap::new()).with_identifier("existing"),
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::from([(legacy_id.clone(), current)]),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1, "events: {:?}", observer.events());
    assert_eq!(result.skip_count, 1, "events: {:?}", observer.events());
    assert!(provider.calls().is_empty(), "calls: {:?}", provider.calls());
    assert!(
        result.managed_current.contains_key(&legacy_id),
        "the failed gate must leave the live legacy row intact"
    );
    let skipped = observer
        .events()
        .into_iter()
        .find(|event| event.starts_with("skipped:"))
        .expect("legacy delete must be skipped after the gate failure");
    assert!(skipped.contains("main.crn:2"), "event: {skipped}");
    assert!(!skipped.contains("_loop_"), "event: {skipped}");
}

#[tokio::test]
async fn completed_plain_anonymous_delete_releases_id_for_unbound_deferred_child() {
    let (template, bindings, schemas, child) = anonymous_deferred_collision_fixture();
    let child_id = child.id.clone();
    let provider = MockProvider::new();
    provider.push_delete(Ok(()));
    provider.push_create(Ok(
        State::existing(child_id.clone(), HashMap::new()).with_identifier("replacement")
    ));

    let mut plan = Plan::new();
    plan.add(Effect::Delete {
        id: crate::resource::ResolvedResourceId::new(child_id.clone()),
        identifier: crate::effect::fixture_applied_identifier("existing"),
        generation: EffectGeneration::Current,
        directives: Directives::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
        Box::new(template),
    )));
    let current = Current::from_snapshot(
        State::existing(child_id.clone(), HashMap::new()).with_identifier("existing"),
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::from([(child_id.clone(), current)]),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 0, "events: {:?}", observer.events());
    assert_eq!(result.success_count, 2, "events: {:?}", observer.events());
    let calls = provider.calls();
    assert!(
        call_position(&calls, "delete", &child_id.to_string())
            < call_position(&calls, "create", &child_id.to_string()),
        "the old anonymous row must be deleted before the same id is re-created; calls: {calls:?}",
    );
}

#[tokio::test]
async fn deferred_create_returns_error_when_iterable_attr_missing() {
    let mut cert = Resource::new("test", "cert_missing_attr");
    cert.binding = Some(absolute_binding("cert"));
    let cert_id = cert.id.clone();

    let provider = MockProvider::new();
    provider.push_create(Ok(
        State::existing(cert_id.clone(), HashMap::new()).with_identifier("cert-id")
    ));

    let mut plan = Plan::new();
    plan.add(create_effect(cert.clone()));
    plan.add(Effect::DeferredCreate(
        crate::test_support::compiled_loop_with_producers(
            Box::new(validation_deferred_for_expression()),
            vec![cert],
        ),
    ));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1);
    assert!(observer.events().iter().any(|event| {
        event.contains("failed:test.validation_records")
            && event.contains("domain_validation_options")
    }));
}

#[tokio::test]
async fn apply_time_deferred_create_emits_failed_on_shape_mismatch() {
    let mut cert = Resource::new("test", "cert_shape_mismatch");
    cert.binding = Some(absolute_binding("cert"));
    let cert_id = cert.id.clone();
    let cert_state = State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "domain_validation_options".to_string(),
            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::new())),
        )])),
    )
    .with_identifier("cert-id");

    let provider = MockProvider::new();
    provider.push_create(Ok(cert_state));

    let mut plan = Plan::new();
    plan.add(create_effect(cert.clone()));
    plan.add(Effect::DeferredCreate(
        crate::test_support::compiled_loop_with_producers(
            Box::new(validation_deferred_for_expression()),
            vec![cert],
        ),
    ));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1);
    assert!(observer.events().iter().any(|event| {
        event.contains("failed:test.validation_records")
            && event.contains("expected a list for")
            && event.contains("got map")
    }));
}

#[tokio::test]
async fn dispatch_deferred_replace_orders_matching_delete_after_materialized_create() {
    let cert_id = ResourceId::with_identity("test", "cert");
    let cert_state = State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "domain_validation_options".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(indexmap::IndexMap::from([(
                    "resource_record".to_string(),
                    Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                        (
                            "name".to_string(),
                            Value::Concrete(ConcreteValue::String("_name".into())),
                        ),
                        (
                            "value".to_string(),
                            Value::Concrete(ConcreteValue::String("_value".into())),
                        ),
                    ]))),
                )])),
            )])),
        )])),
    )
    .with_identifier("cert-id");
    let validation_id = ResourceId::with_identity("test", "validation_records[0]");
    let validation_state =
        State::existing(validation_id.clone(), HashMap::new()).with_identifier("new-validation");
    let provider = MockProvider::new();
    provider.push_create(Ok(cert_state));
    provider.push_create(Ok(validation_state));
    provider.push_delete(Ok(()));
    provider.push_delete(Ok(()));

    let mut cert = Resource::new("test", "cert");
    cert.binding = Some(absolute_binding("cert"));
    let mut plan = Plan::new();
    plan.add(create_effect(cert));
    plan.add(Effect::DeferredReplace(Box::new(
        crate::test_support::compiled_replace(
            NonEmptyDeletes::try_new(vec![
                DeferredReplaceDelete {
                    generation: crate::effect::EffectGeneration::Current,
                    previous_attributes: Default::default(),
                    id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                        "test",
                        "validation_records[0]",
                    )),
                    identifier: crate::effect::fixture_applied_identifier("old-validation-0"),
                    directives: Directives::default(),
                    binding: Some(absolute_binding("validation_records[0]")),
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                },
                DeferredReplaceDelete {
                    generation: crate::effect::EffectGeneration::Current,
                    previous_attributes: Default::default(),
                    id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                        "test",
                        "validation_records[1]",
                    )),
                    identifier: crate::effect::fixture_applied_identifier("old-validation-1"),
                    directives: Directives::default(),
                    binding: Some(absolute_binding("validation_records[1]")),
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                },
            ])
            .expect("fixture has deletes"),
            Box::new(coexisting_validation_deferred_for_expression()),
        ),
    )));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &COEXISTING_TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(
        result.failure_count(),
        0,
        "events: {:?}; calls: {:?}",
        observer.events(),
        provider.calls()
    );

    let calls = provider.calls();
    let create_validation_pos = call_position(&calls, "create", "test.validation_records[0]");
    let delete_validation_0_pos = call_position(&calls, "delete", "test.validation_records[0]");
    let delete_validation_1_pos = call_position(&calls, "delete", "test.validation_records[1]");

    assert!(
        create_validation_pos < delete_validation_0_pos,
        "matching DeferredReplace delete must wait for the materialized create; calls: {calls:?}"
    );
    assert_ne!(
        delete_validation_0_pos, delete_validation_1_pos,
        "both absorbed deletes must dispatch; calls: {calls:?}"
    );
}

#[tokio::test]
async fn dispatch_deferred_replace_skips_delete_when_materialized_create_fails() {
    let cert_id = ResourceId::with_identity("test", "cert");
    let cert_state = State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "domain_validation_options".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(indexmap::IndexMap::from([(
                    "resource_record".to_string(),
                    Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                        (
                            "name".to_string(),
                            Value::Concrete(ConcreteValue::String("_name".into())),
                        ),
                        (
                            "value".to_string(),
                            Value::Concrete(ConcreteValue::String("_value".into())),
                        ),
                    ]))),
                )])),
            )])),
        )])),
    )
    .with_identifier("cert-id");
    let provider = MockProvider::new();
    provider.push_create(Ok(cert_state));
    provider.push_create(Err(ProviderError::api_error("create failed")));

    let mut cert = Resource::new("test", "cert");
    cert.binding = Some(absolute_binding("cert"));
    let mut plan = Plan::new();
    plan.add(create_effect(cert));
    plan.add(Effect::DeferredReplace(Box::new(
        crate::test_support::compiled_replace(
            NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                generation: crate::effect::EffectGeneration::Current,
                previous_attributes: Default::default(),
                id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                    "test",
                    "validation_records[0]",
                )),
                identifier: crate::effect::fixture_applied_identifier("old-validation"),
                directives: Directives::default(),
                binding: Some(absolute_binding("validation_records[0]")),
                dependencies: Default::default(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            }])
            .expect("fixture has one delete"),
            Box::new(coexisting_validation_deferred_for_expression()),
        ),
    )));

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &COEXISTING_TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1);
    assert!(
        provider
            .calls()
            .iter()
            .any(|(op, id)| op == "create" && id == "test.validation_records[0]"),
        "test setup must dispatch the materialized create; calls: {:?}",
        provider.calls()
    );
    assert!(
        !provider
            .calls()
            .iter()
            .any(|(op, id)| op == "delete" && id == "test.validation_records[0]"),
        "old delete must not dispatch after materialized create failure; calls: {:?}",
        provider.calls()
    );
}

#[tokio::test(start_paused = true)]
async fn deferred_replace_delete_runs_in_flight_after_completed_sibling_wakes_normalizer() {
    #[derive(Clone)]
    struct LockOrderScenario {
        aws_normalize: Arc<AsyncMutex<()>>,
        awscc_shared: Arc<AsyncMutex<()>>,
        alb_waiting_for_awscc: Arc<Notify>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl LockOrderScenario {
        fn new() -> Self {
            Self {
                aws_normalize: Arc::new(AsyncMutex::new(())),
                awscc_shared: Arc::new(AsyncMutex::new(())),
                alb_waiting_for_awscc: Arc::new(Notify::new()),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn record(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[derive(Clone)]
    struct LockOrderNormalizer {
        scenario: LockOrderScenario,
    }

    impl crate::provider::ProviderNormalizer for LockOrderNormalizer {
        fn normalize_desired<'a>(
            &'a self,
            resources: &'a mut [crate::resource::ProviderResource],
        ) -> BoxFuture<'a, ProviderResult<()>> {
            Box::pin(async move {
                let is_alb = resources.iter().any(|resource| {
                    resource.id.identity_str().expect("resolved identity") == "alb"
                });
                {
                    let _aws = self.scenario.aws_normalize.lock().await;
                    tokio::task::yield_now().await;
                }
                if is_alb {
                    self.scenario.record("alb-normalize-wait-awscc");
                    self.scenario.alb_waiting_for_awscc.notify_one();
                }
                let _awscc = self.scenario.awscc_shared.lock().await;
                tokio::task::yield_now().await;
                Ok(())
            })
        }

        fn normalize_state<'a>(
            &'a self,
            _current_states: &'a mut crate::provider::StateTransformMap,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            crate::provider::ready_noop()
        }

        fn hydrate_read_state<'a>(
            &'a self,
            _current_states: &'a mut crate::provider::StateTransformMap,
            _saved_attrs: &'a crate::provider::SavedAttrs,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            crate::provider::ready_noop()
        }
    }

    #[derive(Clone)]
    struct LockOrderProvider {
        scenario: LockOrderScenario,
    }

    impl LockOrderProvider {
        async fn create_state(
            &self,
            id: &ResourceId,
        ) -> ProviderResult<crate::provider::CreateOutcome> {
            self.scenario.record(format!("create:{id}"));
            if id.identity_str().expect("resolved identity") == "cert" {
                let _provider_lock = self.scenario.awscc_shared.lock().await;
                self.scenario.alb_waiting_for_awscc.notified().await;
                return Ok(crate::provider::CreateOutcome::fixture_success(
                    applied_state_for_test(cert_state_for_deferred_replace_deadlock(id)),
                ));
            }

            if id.identity_str().expect("resolved identity") == "alb" {
                let _provider_lock = self.scenario.awscc_shared.lock().await;
                return Ok(crate::provider::CreateOutcome::fixture_success(
                    AppliedState::new(id.clone(), "alb-id", HashMap::new())
                        .expect("fixture identifier is non-empty"),
                ));
            }

            let identifier = format!("{}-id", id.identity_str().expect("resolved identity"));
            Ok(crate::provider::CreateOutcome::fixture_success(
                AppliedState::new(id.clone(), identifier, HashMap::new())
                    .expect("derived fixture identifier is non-empty"),
            ))
        }

        async fn delete_id(&self, id: &ResourceId) -> ProviderResult<()> {
            self.scenario.record(format!("delete:{id}"));
            let _provider_lock = self.scenario.awscc_shared.lock().await;
            Ok(())
        }
    }

    impl Provider for LockOrderProvider {
        fn name(&self) -> &str {
            "lock-order"
        }

        fn read(
            &self,
            id: &ResourceId,
            identifier: &AppliedIdentifier,
            _request: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
            let id = id.clone();
            let identifier = identifier.clone();
            Box::pin(async move {
                Ok(ReadOutcome::found(
                    AppliedState::new(id, identifier.into_inner(), HashMap::new())
                        .expect("typed read identifier is non-empty"),
                ))
            })
        }

        fn read_data_source(
            &self,
            _resource: &ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<crate::resource::State>> {
            Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
        }

        fn create(
            &self,
            id: &ResourceId,
            _request: CreateRequest,
            attempt: crate::provider::CreateAttempt,
        ) -> BoxFuture<'_, Result<crate::provider::CreateOutcome, crate::provider::CreateFailure>>
        {
            let id = id.clone();
            Box::pin(async move {
                self.create_state(&id)
                    .await
                    .map_err(|error| attempt.not_created(error))
            })
        }

        unexpected_resume_create!();

        fn update(
            &self,
            _id: &ResourceId,
            _identifier: &crate::provider::AppliedIdentifier,
            _request: UpdateRequest,
            _attempt: crate::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<crate::provider::UpdateOutcome>> {
            Box::pin(async { Err(ProviderError::internal("update not used")) })
        }

        fn delete(
            &self,
            attempt: crate::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            let id = attempt.id();
            let id = id.clone();
            Box::pin(async move { self.delete_id(&id).await })
        }
    }

    let scenario = LockOrderScenario::new();
    let provider = LockOrderProvider {
        scenario: scenario.clone(),
    };
    let normalizer = LockOrderNormalizer {
        scenario: scenario.clone(),
    };
    let mut plan = Plan::new();
    let cert = resource_with_binding("cert", "cert");
    let cert_id = cert.id.clone();
    let alb = resource_with_binding("alb", "alb");
    plan.add(create_effect(cert.clone()));
    plan.add(create_effect(alb.clone()));
    plan.add(Effect::DeferredReplace(Box::new(
        crate::test_support::compiled_replace(
            NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                generation: crate::effect::EffectGeneration::Current,
                previous_attributes: Default::default(),
                id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                    "test",
                    "validation_records[0]",
                )),
                identifier: crate::effect::fixture_applied_identifier("old-validation"),
                directives: Directives::default(),
                binding: Some(absolute_binding("validation_records[0]")),
                dependencies: crate::test_support::persisted([ResolvedResourceId::new(
                    cert_id.clone(),
                )])
                .into(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            }])
            .expect("fixture has one delete"),
            Box::new(validation_deferred_for_expression()),
        ),
    )));

    let unresolved = HashMap::from([
        (
            ResolvedResourceId::new(cert_id),
            UnresolvedResource::from_pre_resolve(cert.clone()),
        ),
        (
            ResolvedResourceId::new(alb.id.clone()),
            UnresolvedResource::from_pre_resolve(alb),
        ),
    ]);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &unresolved,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &crate::provider::ConfiguredNormalizer::fixture(&normalizer),
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: NonZeroUsize::new(2).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        execute_plan(&provider, input, &observer, uncancelled_shutdown()),
    )
    .await
    .expect("expanded DeferredReplace deletes must stay in in_flight");
    let result = completed_result(outcome);

    assert_eq!(result.failure_count(), 0);
    assert!(
        result
            .runtime_synthesized_resources
            .iter()
            .any(|resource| resource.id
                == ResourceId::with_identity("test", "validation_records[0]")),
        "deferred replace gate must synthesize the child create"
    );
    assert!(
        result
            .applied_states
            .contains_key(&ResourceId::with_identity("test", "validation_records[0]")),
        "post-state must include the synthesized child create"
    );
    assert!(
        scenario
            .calls()
            .iter()
            .any(|call| call == "delete:test.validation_records[0]"),
        "absorbed delete must run through the provider delete path"
    );
}

fn resource_with_binding(name: &'static str, binding: &str) -> Resource {
    let mut resource = Resource::new("test", name);
    resource.binding = Some(absolute_binding(binding));
    resource
}

fn cert_state_for_deferred_replace_deadlock(id: &ResourceId) -> State {
    State::existing(
        id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "domain_validation_options".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(indexmap::IndexMap::from([(
                    "resource_record".to_string(),
                    Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                        (
                            "name".to_string(),
                            Value::Concrete(ConcreteValue::String("_name".into())),
                        ),
                        (
                            "value".to_string(),
                            Value::Concrete(ConcreteValue::String("_value".into())),
                        ),
                    ]))),
                )])),
            )])),
        )])),
    )
    .with_identifier("cert-id")
}

// -----------------------------------------------------------------------
// carina#3252: a managed-resource attribute that references a
// `read aws.*` data source must resolve from the data source's
// pre-refreshed `DataSourceValue::Read` outcome at apply time. Pre-fix, the
// pre-apply binding view never merged the data source's `State.attributes`
// into its binding, so the executor's `assert_known_attribute` rejected
// the unresolved `ResourceRef` with the misleading "add a `wait` block"
// message that does not apply to data sources.
// -----------------------------------------------------------------------

/// End-to-end binding-view → executor wiring: a downstream managed
/// resource references `admin_access_roles.arns` (a `read aws.iam.Roles`
/// data source). The data source's read result lives in
/// its `DataSourceValue::Read` outcome. `ResolvedBindings::pre_apply_live` (the
/// only constructor real apply uses) must surface that read state on the
/// data source's binding so the executor's resolve step finds a concrete
/// value to hand to the provider.
///
/// Mirrors the production `carina apply` repro in carina#3252:
/// `assume_role_policy_document.statement[].principal.aws = admin_access_roles.arns`
/// on `carina-rs/infra@main`.
#[tokio::test]
async fn test_data_source_read_state_resolves_for_downstream_resource() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};
    use crate::resource::{AccessPath, ResourceId};

    // `RecordingMockProvider` captures the resolved attribute map the
    // executor handed to `create()`, so the test can assert what the
    // provider actually saw.
    let provider = RecordingMockProvider::new();

    // Data source: `let admin_access_roles = read aws.iam.Roles { ... }`.
    // The DSL attributes hold input filters only; the produced `arns`
    // list lives in its `Read` outcome. `with_provider` matches
    // the id shape real apply uses.
    let ds_id = ResourceId::with_provider_identity("aws", "iam.Roles", "admin_access_roles", None);
    let mut ds = DataSource::with_provider("aws", "iam.Roles", "admin_access_roles", None);
    ds.id = ds_id.clone();
    ds.binding = Some(absolute_binding("admin_access_roles"));
    ds.attributes.insert(
        "path_prefix".to_string(),
        Value::Concrete(ConcreteValue::String(
            "/aws-reserved/sso.amazonaws.com/".into(),
        )),
    );

    let arn_value = "arn:aws:iam::111111111111:role/aws-reserved/sso.amazonaws.com/AWSReservedSSO_AdministratorAccess_abcdef0123456789";
    let data_source_values =
        DataSourceValues::from_data_sources(std::slice::from_ref(&ds), |source| {
            DataSourceValue::read(State::existing(
                source.id.clone(),
                vec![(
                    "arns".to_string(),
                    Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                        ConcreteValue::String(arn_value.to_string().into()),
                    )])),
                )]
                .into_iter()
                .map(|(key, value)| (key, value.to_snapshot()))
                .collect::<std::collections::BTreeMap<_, _>>(),
            ))
        });

    // Downstream managed: `awscc.iam.Role rd.role`. Its
    // `assume_role_policy_document_arns` attr is a `ResourceRef` to
    // `admin_access_roles.arns`. (Modelled as a top-level attribute
    // for test concision; the production case nests it inside a
    // struct, but the resolve path is the same per-attribute one.)
    let role_id = ResourceId::with_provider_identity("awscc", "iam.Role", "rd.role", None);
    let role = {
        let mut r = Resource::with_provider("awscc", "iam.Role", "rd.role", None);
        r.id = role_id.clone();
        r.binding = Some(absolute_binding("role"));
        // No `dependency_bindings` — the executor's dependency-graph
        // path only registers managed-resource bindings into
        // `binding_to_idx` (data sources never become effects), so the
        // field isn't load-bearing here. The dependency is implicit:
        // the data source's `Read` outcome is populated
        // before the executor runs.
        r.set_attr(
            "assume_role_policy_document_arns",
            Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::root("admin_access_roles", "arns"),
            }),
        );
        r
    };

    let mut plan = Plan::new();
    plan.add(create_effect(role.clone()));

    let role_state =
        State::existing(role_id.clone(), HashMap::new()).with_identifier("rd.role-iam-id");
    provider.push_create(Ok(role_state));

    // Build bindings the way the real apply path does (carina#3248):
    // one typed constructor that lays managed resources, data sources, and
    // their observed values in one go.
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: &[role],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &data_source_values,
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "awscc",
        PatternResourceSchema::new("iam.Role")
            .attribute(
                PatternAttributeSchema::optional(
                    "assume_role_policy_document_arns",
                    PatternAttributeType::list(PatternAttributeType::string()),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: data_source_values.clone().into_executable().unwrap(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(
        result.failure_count(),
        0,
        "data-source ref must resolve; pre-fix this errored with \
         'has not been published yet' (carina#3252). events: {:?}",
        observer.events(),
    );
    assert_eq!(result.success_count, 1);
    crate::assert_differ_eq!(
        result.data_source_values.to_values(),
        data_source_values.into_value_snapshot(),
    );

    // The executor must have handed the provider a concrete
    // List<String> resolved from the data source's read state — not the
    // original `Value::Deferred(ResourceRef)`.
    let calls = provider.create_calls();
    assert_eq!(calls.len(), 1);
    let (_, role_attrs) = &calls[0];
    let resolved = role_attrs
        .get("assume_role_policy_document_arns")
        .expect("downstream attr must be present in the create call");
    crate::assert_differ_eq!(
        resolved,
        &Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::String(arn_value.to_string().into())
        )])),
        "the ResourceRef must resolve to the data source's read-state \
         `arns`; got {resolved:?}",
    );
}

/// carina#3666: a data-source read whose input depends on a value
/// produced by an earlier apply effect must execute during apply and
/// publish its read state before downstream consumers run.
#[tokio::test]
async fn test_apply_time_data_source_read_publishes_for_downstream_resource() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};
    use crate::resource::{AccessPath, PathSegment, ResourceId, State, Subscript};

    let provider = MockProvider::new();

    let upstream_id = ResourceId::with_provider_identity("test", "Upstream", "target", None);
    let mut upstream = Resource::with_provider("test", "Upstream", "target", None);
    upstream.id = upstream_id.clone();
    upstream.binding = Some(absolute_binding("target"));
    upstream.set_attr(
        "name",
        Value::Concrete(ConcreteValue::String("target".into())),
    );

    let ds_id = ResourceId::with_provider_identity("test", "Lookup", "roles", None);
    let mut data_source = DataSource::with_provider("test", "Lookup", "roles", None);
    data_source.id = ds_id.clone();
    data_source.binding = Some(absolute_binding("roles"));
    data_source.attributes.insert(
        "filter".to_string(),
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root("target", "generated"),
        }),
    );

    let consumer_id = ResourceId::with_provider_identity("test", "Consumer", "consumer", None);
    let mut consumer = Resource::with_provider("test", "Consumer", "consumer", None);
    consumer.id = consumer_id.clone();
    consumer.binding = Some(absolute_binding("consumer"));
    consumer.set_attr(
        "description",
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root_with_segments(
                "roles",
                "names",
                vec![PathSegment::Subscript {
                    index: Subscript::Int { index: 0 },
                }],
            ),
        }),
    );

    let upstream_state = State::existing(
        upstream_id.clone(),
        HashMap::from([(
            "generated".to_string(),
            Value::Concrete(ConcreteValue::String("target-generated".into())),
        )]),
    )
    .with_identifier("target-id");
    provider.push_create(Ok((upstream_state).to_snapshot()));

    let read_state = State::existing(
        ds_id.clone(),
        HashMap::from([(
            "names".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("target-generated".into()),
            )])),
        )]),
    )
    .with_identifier("roles-id");
    provider.push_read(Ok((read_state).to_snapshot()));

    let consumer_state =
        State::existing(consumer_id.clone(), HashMap::new()).with_identifier("consumer-id");
    provider.push_create(Ok(consumer_state));

    let (mut resolved_managed, mut resolved_data_sources) = resolved_fixture_graph(
        &[upstream.clone(), consumer.clone()],
        std::slice::from_ref(&data_source),
    );
    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved_managed.remove(0)));
    plan.add(Effect::Read {
        resource: resolved_data_sources.remove(0),
    });
    plan.add(Effect::Create(resolved_managed.remove(0)));

    let current_states: HashMap<ResourceId, State> = HashMap::new();
    let executable_data_source_values =
        executable_deferred_data_source_values(std::slice::from_ref(&data_source));
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: &[upstream, consumer],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &test_data_source_values(
            std::slice::from_ref(&data_source),
            &current_states,
        ),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: executable_data_source_values,
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(
        result.failure_count(),
        0,
        "apply-time read must publish before the consumer runs; events: {:?}",
        observer.events(),
    );
    assert_eq!(result.success_count, 3);
    let returned_values = result.data_source_values.to_values();
    assert_eq!(returned_values.iter().count(), 1);
    crate::assert_differ_eq!(
        returned_values
            .read_states()
            .find_map(|(id, state)| (id == &ds_id).then_some(state)),
        Some(&read_state.to_snapshot()),
    );
    assert!(returned_values.deferred_reads().next().is_none());

    let calls = provider.calls();
    let upstream_pos = call_position(&calls, "create", &upstream_id.to_string());
    let read_pos = call_position(&calls, "read", &ds_id.to_string());
    let consumer_pos = call_position(&calls, "create", &consumer_id.to_string());
    assert!(
        upstream_pos < read_pos && read_pos < consumer_pos,
        "expected upstream -> read -> consumer provider calls, got {calls:?}",
    );

    let read_requests = provider.captured_data_source_reads();
    assert_eq!(read_requests.len(), 1);
    crate::assert_differ_eq!(
        read_requests[0].get_attr("filter"),
        Some(&Value::Concrete(ConcreteValue::String(
            "target-generated".into()
        ))),
        "apply-time read input must resolve from the upstream create output",
    );

    let creates = provider.captured_create_resources();
    let consumer_create = creates
        .iter()
        .find(|resource| resource.id == consumer_id)
        .expect("consumer create request should be captured");
    crate::assert_differ_eq!(
        consumer_create.get_attr("description"),
        Some(&Value::Concrete(ConcreteValue::String(
            "target-generated".into()
        ))),
        "consumer input must resolve from the read output",
    );
}

#[tokio::test]
async fn test_apply_time_data_source_read_failure_skips_downstream_resource() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};
    use crate::resource::{AccessPath, PathSegment, ResourceId, State, Subscript};

    let provider = MockProvider::new();

    let upstream_id = ResourceId::with_provider_identity("test", "Upstream", "target", None);
    let mut upstream = Resource::with_provider("test", "Upstream", "target", None);
    upstream.id = upstream_id.clone();
    upstream.binding = Some(absolute_binding("target"));
    upstream.set_attr(
        "name",
        Value::Concrete(ConcreteValue::String("target".into())),
    );

    let ds_id = ResourceId::with_provider_identity("test", "Lookup", "roles", None);
    let mut data_source = DataSource::with_provider("test", "Lookup", "roles", None);
    data_source.id = ds_id.clone();
    data_source.binding = Some(absolute_binding("roles"));
    data_source.attributes.insert(
        "filter".to_string(),
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root("target", "generated"),
        }),
    );

    let consumer_id = ResourceId::with_provider_identity("test", "Consumer", "consumer", None);
    let mut consumer = Resource::with_provider("test", "Consumer", "consumer", None);
    consumer.id = consumer_id.clone();
    consumer.binding = Some(absolute_binding("consumer"));
    consumer.set_attr(
        "description",
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root_with_segments(
                "roles",
                "names",
                vec![PathSegment::Subscript {
                    index: Subscript::Int { index: 0 },
                }],
            ),
        }),
    );

    provider.push_create(Ok((State::existing(
        upstream_id.clone(),
        HashMap::from([(
            "generated".to_string(),
            Value::Concrete(ConcreteValue::String("target-generated".into())),
        )]),
    )
    .with_identifier("target-id"))
    .to_snapshot()));
    provider.push_read(Err(ProviderError::api_error("lookup failed")));

    let (mut resolved_managed, mut resolved_data_sources) = resolved_fixture_graph(
        &[upstream.clone(), consumer.clone()],
        std::slice::from_ref(&data_source),
    );
    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved_managed.remove(0)));
    plan.add(Effect::Read {
        resource: resolved_data_sources.remove(0),
    });
    plan.add(Effect::Create(resolved_managed.remove(0)));

    let current_states: HashMap<ResourceId, State> = HashMap::new();
    let executable_data_source_values =
        executable_deferred_data_source_values(std::slice::from_ref(&data_source));
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: &[upstream, consumer],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &test_data_source_values(
            std::slice::from_ref(&data_source),
            &current_states,
        ),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    let initial_values = executable_data_source_values.to_values();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: executable_data_source_values,
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.success_count, 1);
    assert_eq!(result.failure_count(), 1);
    assert_eq!(result.skip_count, 1);
    crate::assert_differ_eq!(result.data_source_values.to_values(), initial_values);
    let events = observer.events();
    assert!(
        events.iter().any(|event| {
            event.contains(&format!("failed:{ds_id}"))
                && event.contains("data source read failed")
                && event.contains("lookup failed")
        }),
        "read failure must be surfaced clearly; events: {events:?}",
    );
    assert!(
        events
            .iter()
            .any(|event| event.contains(&format!("skipped:{consumer_id}"))),
        "consumer must be skipped after read failure; events: {events:?}",
    );
    assert!(
        provider
            .captured_create_resources()
            .iter()
            .all(|resource| resource.id != consumer_id),
        "consumer create must not run after the read fails",
    );
}

#[tokio::test]
async fn test_apply_time_data_source_read_retries_transient_errors() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};
    use crate::resource::ResourceId;

    let provider = MockProvider::new();
    let ds_id = ResourceId::with_provider_identity("test", "Lookup", "roles", None);
    let mut data_source = DataSource::with_provider("test", "Lookup", "roles", None);
    data_source.id = ds_id.clone();
    data_source.binding = Some(absolute_binding("roles"));
    data_source.set_attr(
        "filter".to_string(),
        Value::Concrete(ConcreteValue::String("literal".into())),
    );

    provider.push_read(Err(ProviderError::api_error("ThrottlingException")
        .with_retryability(crate::provider_text::Retryability::Transient)));
    provider.push_read(Err(ProviderError::api_error("Rate exceeded")
        .with_retryability(crate::provider_text::Retryability::Transient)));
    provider.push_read(Ok(
        State::existing(ds_id.clone(), HashMap::new()).with_identifier("roles-id")
    ));

    let mut plan = Plan::new();
    plan.add(Effect::Read {
        resource: resolved_data_source(data_source.clone()),
    });

    let executable_data_source_values =
        executable_deferred_data_source_values(std::slice::from_ref(&data_source));
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: &[] as &[Resource],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &test_data_source_values::<crate::resource::SnapshotLeaf>(
            std::slice::from_ref(&data_source),
            &HashMap::new(),
        ),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: executable_data_source_values,
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 0);
    assert_eq!(result.success_count, 1);
    assert_eq!(
        provider.captured_data_source_reads().len(),
        3,
        "apply-time reads must use the same retry policy as refresh reads"
    );
}

#[test]
fn transient_error_uses_typed_policy_despite_display_truncation() {
    for marker in ["ThrottlingException", "Rate exceeded"] {
        let mut wire = ProviderError::api_error("request failed")
            .with_retryability(crate::provider_text::Retryability::Transient)
            .to_wire();
        wire.message = format!("{} {marker}", "x".repeat(9 * 1024));
        let error = ProviderError::from_wire(wire).into_host_for_test();

        assert!(!error.to_string().contains(marker));
        assert!(error.is_transient(), "typed retry policy lost for {marker}");
    }
}

#[tokio::test]
async fn test_pre_apply_data_source_read_remains_noop_in_executor() {
    use crate::binding_index::{LivePreApplyInputs, ResolvedBindings};
    use crate::resource::{AccessPath, PathSegment, ResourceId, State, Subscript};

    let provider = MockProvider::new();

    let ds_id = ResourceId::with_provider_identity("test", "Lookup", "roles", None);
    let mut data_source = DataSource::with_provider("test", "Lookup", "roles", None);
    data_source.id = ds_id.clone();
    data_source.binding = Some(absolute_binding("roles"));
    data_source.attributes.insert(
        "filter".to_string(),
        Value::Concrete(ConcreteValue::String("literal".into())),
    );

    let consumer_id = ResourceId::with_provider_identity("test", "Consumer", "consumer", None);
    let mut consumer = Resource::with_provider("test", "Consumer", "consumer", None);
    consumer.id = consumer_id.clone();
    consumer.binding = Some(absolute_binding("consumer"));
    consumer.set_attr(
        "description",
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root_with_segments(
                "roles",
                "names",
                vec![PathSegment::Subscript {
                    index: Subscript::Int { index: 0 },
                }],
            ),
        }),
    );

    let mut current_states: HashMap<ResourceId, State> = HashMap::new();
    current_states.insert(
        ds_id.clone(),
        State::existing(
            ds_id.clone(),
            HashMap::from([(
                "names".to_string(),
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::String("literal-result".into()),
                )])),
            )]),
        ),
    );
    provider.push_create(Ok(
        State::existing(consumer_id.clone(), HashMap::new()).with_identifier("consumer-id")
    ));

    let mut plan = Plan::new();
    plan.add(Effect::Read {
        resource: resolved_data_source(data_source.clone()),
    });
    plan.add(create_effect(consumer.clone()));

    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: &[consumer],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &test_data_source_values(
            std::slice::from_ref(&data_source),
            &current_states,
        ),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: executable_data_source_values(
            std::slice::from_ref(&data_source),
            &current_states,
        ),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 0, "events: {:?}", observer.events());
    assert_eq!(result.success_count, 1);
    assert_eq!(
        provider.captured_data_source_reads().len(),
        0,
        "pre-apply reads are already refreshed and must not be double-read by the executor",
    );
    let calls = provider.calls();
    assert!(
        calls.iter().all(|(op, _)| op != "read"),
        "executor should only create the consumer, got {calls:?}",
    );
}

#[tokio::test]
async fn deferred_create_reports_iterable_reference_when_binding_missing() {
    let provider = MockProvider::new();
    let mut plan = Plan::new();
    plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
        Box::new(validation_deferred_for_expression()),
    )));
    let deferred_id = plan.effects()[0].resource_id().to_string();

    let producer = Resource::new("test", "cert").with_root_binding("cert");
    let origins = HashMap::from([(
        ResolvedResourceId::new(producer.id.clone()),
        UnresolvedResource::from_pre_resolve(producer),
    )]);
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &origins,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &TEST_SCHEMAS,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);

    assert_eq!(result.failure_count(), 1);
    assert!(
        observer.events().iter().any(|event| {
            event.contains(&format!("failed:{deferred_id}"))
                && event.contains("cert.domain_validation_options")
        }),
        "events: {:?}",
        observer.events(),
    );
}

async fn conflicting_deferred_case(
    fail_delete: bool,
    fail_expansion: bool,
    map: bool,
) -> (ExecutionResult, Vec<(String, String)>) {
    let cert_id = ResourceId::with_identity("test", "cert");
    let mut cert_state = State::existing(
        cert_id.clone(),
        crate::test_support::snapshot_attributes(HashMap::from([(
            "domain_validation_options".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(indexmap::IndexMap::from([(
                    "resource_record".to_string(),
                    Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                        (
                            "name".to_string(),
                            Value::Concrete(ConcreteValue::String("_name".into())),
                        ),
                        (
                            "value".to_string(),
                            Value::Concrete(ConcreteValue::String("_value".into())),
                        ),
                    ]))),
                )])),
            )])),
        )])),
    )
    .with_identifier("cert-id");
    if map {
        let crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(mut options)) =
            cert_state
                .attributes
                .remove("domain_validation_options")
                .unwrap()
        else {
            unreachable!()
        };
        cert_state.attributes.insert(
            "domain_validation_options".into(),
            crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(
                indexmap::IndexMap::from([("stable".into(), options.remove(0))]),
            )),
        );
    }
    let validation_id = ResourceId::with_identity(
        "test",
        if map {
            "validation_records.stable"
        } else {
            "validation_records[0]"
        },
    );
    let validation_state =
        State::existing(validation_id.clone(), HashMap::new()).with_identifier("new-validation");
    let provider = MockProvider::new();
    if fail_expansion {
        cert_state.attributes.clear();
    }
    provider.push_create(Ok(cert_state));
    provider.push_create(Ok(validation_state));
    provider
        .push_read(Ok(State::existing(validation_id.clone(), HashMap::new())
            .with_identifier("old-validation-0")));
    provider.push_delete(if fail_delete {
        Err(ProviderError::api_error("old child delete failed"))
    } else {
        Ok(())
    });
    provider.push_delete(Ok(()));
    provider.push_delete(Ok(()));

    let mut cert = Resource::new("test", "cert");
    cert.binding = Some(absolute_binding("cert"));
    let mut plan = Plan::new();
    plan.add(create_effect(cert));
    plan.add(Effect::DeferredReplace(Box::new(
        crate::test_support::compiled_replace(
            NonEmptyDeletes::try_new(vec![
                DeferredReplaceDelete {
                    generation: crate::effect::EffectGeneration::Current,
                    previous_attributes: Default::default(),
                    id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                        "test",
                        "validation_records[0]",
                    )),
                    identifier: crate::effect::fixture_applied_identifier("old-validation-0"),
                    directives: Directives::default(),
                    binding: Some(absolute_binding("validation_records[0]")),
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                },
                DeferredReplaceDelete {
                    generation: crate::effect::EffectGeneration::Current,
                    previous_attributes: Default::default(),
                    id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                        "test",
                        "validation_records[1]",
                    )),
                    identifier: crate::effect::fixture_applied_identifier("old-validation-1"),
                    directives: Directives::default(),
                    binding: Some(absolute_binding("validation_records[1]")),
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                },
            ])
            .expect("fixture has deletes"),
            Box::new(validation_deferred_for_expression()),
        ),
    )));

    if map {
        for effect in plan.effects_mut() {
            if let Effect::DeferredReplace(payload) = effect {
                let template = validation_deferred_for_expression();
                let mapped = crate::parser::DeferredForExpression::new(
                    Some("main.crn".into()),
                    1,
                    "for _, opt in cert.domain_validation_options".into(),
                    template.target().clone(),
                    template.iterable.clone(),
                    crate::parser::ForBinding::Map("_".into(), "opt".into()),
                    template.template_resource().as_resource().clone(),
                );
                let mut old = payload.deletes[0].clone();
                old.id = ResolvedResourceId::new(validation_id.clone());
                old.binding = Some(absolute_binding("validation_records.stable"));
                **payload = crate::test_support::compiled_replace(
                    NonEmptyDeletes::try_new(vec![old]).unwrap(),
                    Box::new(mapped),
                );
            }
        }
    }
    if fail_delete {
        for effect in plan.effects_mut() {
            if let Effect::DeferredReplace(payload) = effect {
                payload.unadmitted_request_mut().deletes =
                    NonEmptyDeletes::try_new(vec![payload.deletes[0].clone()]).unwrap();
            }
        }
    }
    // A top-level historical generation must obey the same expansion, admission,
    // and failed-delete barriers as the current generation absorbed above.
    plan.add(Effect::Delete {
        id: ResolvedResourceId::new(validation_id.clone()),
        identifier: crate::effect::fixture_applied_identifier("deposed-validation"),
        generation: EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
        directives: Default::default(),
        binding: Some(absolute_binding(if map {
            "validation_records.stable"
        } else {
            "validation_records[0]"
        })),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        PatternResourceSchema::new("test")
            .with_conflicting_replacement()
            .validate()
            .unwrap(),
    );
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &plan
            .clone()
            .admit(&schemas)
            .unwrap()
            .check_inputs(&schemas, &HashMap::new())
            .unwrap(),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    (result, provider.calls())
}

#[tokio::test]
async fn issue_4283_conflicting_deferred_child_is_delete_first() {
    let (result, calls) = conflicting_deferred_case(false, false, false).await;
    assert_eq!(result.failure_count(), 0, "calls: {calls:?}");
    assert!(
        call_position(&calls, "delete", "test.validation_records[0]")
            < call_position(&calls, "create", "test.validation_records[0]"),
        "calls: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(op, id)| op == "delete" && id == "test.validation_records[1]"),
        "a removed iteration remains an ordinary delete: {calls:?}"
    );
}

#[tokio::test]
async fn issue_4283_failed_old_delete_blocks_conflicting_child_create() {
    let (result, calls) = conflicting_deferred_case(true, false, false).await;
    assert_eq!(result.failure_count(), 1, "calls: {calls:?}");
    assert!(
        calls
            .iter()
            .any(|(op, id)| op == "delete" && id == "test.validation_records[0]")
    );
    assert!(
        !calls
            .iter()
            .any(|(op, id)| op == "create" && id == "test.validation_records[0]")
    );
}

#[tokio::test]
async fn issue_4283_failed_expansion_preserves_absorbed_old_children() {
    let (result, calls) = conflicting_deferred_case(false, true, false).await;
    assert_eq!(result.failure_count(), 1, "calls: {calls:?}");
    assert!(
        calls
            .iter()
            .all(|(_, id)| !id.starts_with("test.validation_records[")),
        "calls: {calls:?}"
    );
}

#[tokio::test]
async fn issue_4283_conflicting_map_child_is_delete_first() {
    let (result, calls) = conflicting_deferred_case(false, false, true).await;
    assert_eq!(result.failure_count(), 0, "calls: {calls:?}");
    assert!(
        call_position(&calls, "delete", "test.validation_records.stable")
            < call_position(&calls, "create", "test.validation_records.stable"),
        "calls: {calls:?}"
    );
}

#[test]
fn issue_4283_deferred_prior_snapshot_redacts_secrets() {
    let old = DeferredReplaceDelete {
        generation: crate::effect::EffectGeneration::Current,
        id: test_resolved_id("test", "validation_records[0]"),
        identifier: crate::effect::fixture_applied_identifier("old-child"),
        directives: Default::default(),
        binding: Some(absolute_binding("validation_records[0]")),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
        previous_attributes: std::collections::BTreeMap::from([(
            "secret".into(),
            crate::resource::SnapshotValue::Deferred(crate::resource::DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(
                    crate::resource::SnapshotValue::Concrete(
                        crate::resource::ConcreteValue::String("OLD_CHILD_SECRET_PLAINTEXT".into()),
                    ),
                ),
            )),
        )]),
    };
    let effect = Effect::DeferredReplace(Box::new(crate::test_support::compiled_replace(
        NonEmptyDeletes::try_new(vec![old]).unwrap(),
        Box::new(validation_deferred_for_expression()),
    )));
    let redacted = crate::value::redact_secrets_in_effect(&effect).unwrap();
    let json = serde_json::to_string(&redacted).unwrap();
    assert!(
        !json.contains("OLD_CHILD_SECRET_PLAINTEXT"),
        "historical child snapshots must not leak into saved plans"
    );
    let Effect::DeferredReplace(payload) = redacted else {
        unreachable!()
    };
    assert!(
        payload.deletes[0]
            .previous_attributes
            .values()
            .any(crate::value::contains_redacted_secret)
    );
}

#[test]
fn issue_4283_deferred_prior_snapshot_uses_persisted_secret_shape() {
    let id = test_resolved_id("test", "validation_records[0]");
    let secret: crate::resource::SnapshotValue =
        crate::resource::Value::Deferred(crate::resource::DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(crate::resource::Value::Concrete(
                crate::resource::ConcreteValue::String("OLD_CHILD_SECRET_PLAINTEXT".into()),
            )),
        ));
    let guide = crate::value::redact_secrets_in_state(&State::existing(
        id.as_inner().clone(),
        HashMap::from([("secret".into(), secret)]),
    ))
    .unwrap();
    let old = DeferredReplaceDelete {
        generation: crate::effect::EffectGeneration::Current,
        id: id.clone(),
        identifier: crate::effect::fixture_applied_identifier("old-child"),
        directives: Default::default(),
        binding: Some(absolute_binding("validation_records[0]")),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
        previous_attributes: std::collections::BTreeMap::from([(
            "secret".into(),
            crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
                "OLD_CHILD_SECRET_PLAINTEXT".into(),
            )),
        )]),
    };
    let mut plan = Plan::new();
    plan.add(Effect::DeferredReplace(Box::new(
        crate::test_support::compiled_replace(
            NonEmptyDeletes::try_new(vec![old]).unwrap(),
            Box::new(validation_deferred_for_expression()),
        ),
    )));
    let redacted = crate::value::redact_secrets_in_plan_with_desired_and_historical(
        &plan,
        &HashMap::<
            ResourceId,
            crate::resource::Resource<
                ModuleSource,
                crate::resource::SnapshotLeaf,
                AbsoluteBindingAddress,
                (),
            >,
        >::new(),
        &HashMap::from([(id.into_inner(), guide)]),
    )
    .unwrap();
    let Effect::DeferredReplace(payload) = &redacted.effects()[0] else {
        unreachable!()
    };
    assert!(
        payload.deletes[0]
            .previous_attributes
            .values()
            .any(crate::value::contains_redacted_secret)
    );
    assert!(
        !serde_json::to_string(&redacted)
            .unwrap()
            .contains("OLD_CHILD_SECRET_PLAINTEXT")
    );
}

#[tokio::test]
async fn fresh_conflicting_deferred_children_allow_cbd_with_unrelated_anonymous_deletes() {
    for generation in [
        EffectGeneration::Current,
        EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
    ] {
        let (mut template, bindings, schemas, child) = anonymous_deferred_collision_fixture();
        template.template_directives_mut().create_before_destroy =
            crate::resource::LoopDirective::Resolved(true);
        let old_id = ResolvedResourceId::with_provider_identity(
            child.id.provider.clone(),
            child.id.resource_type.clone(),
            "unrelated",
            child.id.provider_instance.clone(),
        );
        let mut plan = Plan::new();
        plan.add_delete(DeferredReplaceDelete {
            id: old_id.clone(),
            identifier: crate::effect::fixture_applied_identifier("unrelated-old"),
            generation,
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
            previous_attributes: Default::default(),
        });
        plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
            Box::new(template),
        )));
        let plan = plan
            .admit(&schemas)
            .expect("an unrelated anonymous Delete does not make a fresh child a replacement");
        let provider = MockProvider::new();
        provider.push_delete(Ok(()));
        provider.push_create(Ok(
            State::existing(child.id.clone(), HashMap::new()).with_identifier("fresh-child")
        ));
        let input = ExecutionInput {
            observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
            provider_context: crate::parser::LoadedProviderContext::empty_for_test()
                .as_provider_context()
                .clone(),
            plan: &plan
                .clone()
                .check_inputs(&schemas, &HashMap::new())
                .unwrap(),
            provider_check_inputs: ProviderCheckInputs::Authored,
            compositions: &[],
            bindings,
            managed_current: HashMap::new(),
            data_source_values: ExecutableDataSourceValues::empty(),
            normalizer: &NoopNormalizer,
            provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
            factories: &[],
            schemas: &schemas,
            parallelism: NonZeroUsize::new(1).unwrap(),
            precompleted_success_count: 0,
            checkpoint_sink: ExecutionCheckpointSink::noop(),
        };
        let observer = MockObserver::new();
        let result = completed_result(
            execute_plan(&provider, input, &observer, uncancelled_shutdown()).await,
        );
        assert_eq!(result.failure_count(), 0, "events: {:?}", observer.events());
        assert_eq!(result.success_count, 2);
        assert!(result.replacement_writeback.is_empty());
        let calls = provider.calls();
        assert_eq!(calls.len(), 2, "calls: {calls:?}");
        assert!(calls.contains(&("delete".into(), old_id.to_string())));
        assert!(calls.contains(&("create".into(), child.id.to_string())));
    }
}

#[tokio::test]
async fn review_4283_anonymous_delete_waits_for_forbidden_cbd_admission() {
    forbidden_anonymous_deferred_admission(false).await;
}

async fn forbidden_anonymous_deferred_admission(deposed: bool) {
    let (mut template, bindings, schemas, child) = anonymous_deferred_collision_fixture();
    template.template_directives_mut().create_before_destroy =
        crate::resource::LoopDirective::Resolved(true);
    let child_id = child.id.clone();
    let mut plan = Plan::new();
    let old = DeferredReplaceDelete {
        id: ResolvedResourceId::new(child_id.clone()),
        identifier: crate::effect::fixture_applied_identifier("existing"),
        generation: EffectGeneration::Current,
        directives: Directives::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
        previous_attributes: Default::default(),
    };
    plan.add_delete(old.clone());
    if deposed {
        plan.add_delete(DeferredReplaceDelete {
            generation: EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
            identifier: crate::effect::fixture_applied_identifier("old-deposed"),
            ..old
        });
    }
    plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
        Box::new(template),
    )));
    let plan = plan
        .admit(&schemas)
        .expect("an anonymous replacement is only confirmed after expansion");
    let provider = MockProvider::new();
    provider.push_delete(Ok(()));
    provider.push_delete(Ok(()));
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::LoadedProviderContext::empty_for_test()
            .as_provider_context()
            .clone(),
        plan: &plan
            .clone()
            .check_inputs(&schemas, &HashMap::new())
            .unwrap(),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.failure_count(), 1, "events: {:?}", observer.events());
    assert!(result.successfully_deleted.is_empty());
    assert!(
        provider.calls().is_empty(),
        "runtime admission must preserve every old generation"
    );
}

#[tokio::test]
async fn review5_4283_unbound_loop_after_read_does_not_block_unrelated_replacement() {
    let (mut template, _, mut schemas, child) = anonymous_deferred_collision_fixture();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.Lookup")
            .as_data_source()
            .validate()
            .unwrap(),
    );
    template.iterable = Value::root_resource_ref("lookup", "values", Vec::new());
    let parent = Resource::with_provider("mock", "test.Child", "producer", None)
        .with_root_binding("producer")
        .with_attribute(
            "identity_input",
            Value::Concrete(ConcreteValue::String("static".into())),
        );
    let parent_id = parent.id.clone();
    let mut data_source = DataSource::with_provider("mock", "test.Lookup", "lookup", None);
    data_source.binding = Some(absolute_binding("lookup"));
    data_source.attributes.insert(
        "filter".into(),
        Value::root_resource_ref("producer", "identity_input", Vec::new()),
    );
    let graph = crate::resolved_graph::resolve_expanded_graph(
        crate::parser::ExpandedParsedFile {
            resources: vec![parent.clone()],
            data_sources: vec![data_source.clone()],
            ..Default::default()
        }
        .into(),
    )
    .unwrap();
    let (template, dependencies) = graph
        .compile_deferred_for(template, &crate::schema::SchemaRegistry::new())
        .unwrap();
    let mut plan = Plan::new();
    plan.add_delete(DeferredReplaceDelete {
        generation: EffectGeneration::Current,
        previous_attributes: std::collections::BTreeMap::new(),
        id: ResolvedResourceId::new(parent_id.clone()),
        identifier: crate::effect::fixture_applied_identifier("old-producer"),
        directives: Default::default(),
        binding: parent.binding.clone(),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    plan.add(Effect::Create(
        graph.resolve_resource(parent, &schemas).unwrap(),
    ));
    plan.add(Effect::Read {
        resource: graph.resolve_data_source(data_source.clone()).unwrap(),
    });
    plan.add(Effect::DeferredCreate(
        crate::effect::DeferredCreatePayload::new(Box::new(template), dependencies),
    ));
    let provider = MockProvider::new();
    provider.push_delete(Ok(()));
    provider.push_create(Ok(
        crate::resource::State::<crate::resource::NoPlaceholder>::existing(
            parent_id.clone(),
            HashMap::from([(
                "identity_input".into(),
                Value::Concrete(ConcreteValue::String("static".into())),
            )]),
        )
        .with_identifier("new-producer")
        .to_snapshot(),
    ));
    provider.push_read(Ok(
        crate::resource::State::<crate::resource::NoPlaceholder>::existing(
            data_source.id.clone(),
            HashMap::from([(
                "values".into(),
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::String("stable".into()),
                )])),
            )]),
        )
        .with_identifier("lookup")
        .to_snapshot(),
    ));
    provider.push_create(Ok(
        State::existing(child.id.clone(), HashMap::new()).with_identifier("child")
    ));
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::LoadedProviderContext::empty_for_test()
            .as_provider_context()
            .clone(),
        plan: &plan
            .clone()
            .admit(&schemas)
            .unwrap()
            .check_inputs(&schemas, &HashMap::new())
            .unwrap(),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: ResolvedBindings::default(),
        managed_current: HashMap::from([(
            parent_id.clone(),
            Current::from_snapshot(
                State::existing(parent_id.clone(), HashMap::new()).with_identifier("old-producer"),
            ),
        )]),
        data_source_values: executable_deferred_data_source_values(std::slice::from_ref(
            &data_source,
        )),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(2).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();
    // wall-clock-ok: Bounds executor hangs while provider calls establish the actual operation order.
    let result = completed_result(
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            execute_plan(&provider, input, &observer, uncancelled_shutdown()),
        )
        .await
        .expect("the read/deferred graph must finish"),
    );
    assert_eq!(result.failure_count(), 0, "events: {:?}", observer.events());
    assert_eq!(result.success_count, 4);
    let calls = provider.calls();
    assert!(
        call_position(&calls, "delete", &parent_id.to_string())
            < call_position(&calls, "create", &parent_id.to_string())
    );
    assert!(
        call_position(&calls, "create", &parent_id.to_string())
            < call_position(&calls, "read", &data_source.id.to_string())
    );
    assert!(
        call_position(&calls, "read", &data_source.id.to_string())
            < call_position(&calls, "create", &child.id.to_string())
    );
}

#[tokio::test]
async fn review4_4283_deposed_delete_waits_for_forbidden_deferred_admission() {
    forbidden_anonymous_deferred_admission(true).await;
}

#[tokio::test]
async fn review4_4283_deposed_delete_waits_for_admitted_deferred_create_first() {
    deposed_deferred_admission(true, true, false).await;
}

#[tokio::test]
async fn review4_4283_bound_deposed_deletes_wait_for_both_deferred_gate_variants() {
    for coexisting in [false, true] {
        for absorbed in [false, true] {
            deposed_deferred_admission(coexisting, absorbed, true).await;
        }
    }
}

async fn deposed_deferred_admission(coexisting: bool, absorbed: bool, bound: bool) {
    let (mut template, bindings, mut schemas, child) = if bound {
        let mut bindings = ResolvedBindings::default();
        let state =
            cert_state_for_deferred_replace_deadlock(&ResourceId::with_identity("test", "cert"));
        bindings.set_with_completeness(
            "cert",
            state
                .attributes
                .into_iter()
                .map(|(key, value)| (key, value.to_value_at("fixture").unwrap()))
                .collect::<std::collections::BTreeMap<_, _>>(),
            crate::binding_index::BindingValueSource::Upstream,
            crate::binding_index::BindingCompleteness::Complete,
        );
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "",
            PatternResourceSchema::new("test")
                .with_conflicting_replacement()
                .validate()
                .unwrap(),
        );
        (
            validation_deferred_for_expression(),
            bindings,
            schemas,
            Resource::new("test", "validation_records[0]")
                .with_root_binding("validation_records[0]"),
        )
    } else {
        anonymous_deferred_collision_fixture()
    };
    template.template_directives_mut().create_before_destroy =
        crate::resource::LoopDirective::Resolved(true);
    if coexisting {
        schemas.insert(
            &child.id.provider,
            PatternResourceSchema::new(child.id.resource_type.clone())
                .attribute(
                    PatternAttributeSchema::optional(
                        "identity_input",
                        PatternAttributeType::string(),
                    )
                    .create_only()
                    .build(),
                )
                .with_coexisting_replacement()
                .validate()
                .unwrap(),
        );
    }
    let child_id = child.id.clone();
    let old = DeferredReplaceDelete {
        generation: EffectGeneration::Current,
        id: ResolvedResourceId::new(child_id.clone()),
        identifier: crate::effect::fixture_applied_identifier("old-current"),
        directives: Default::default(),
        binding: child.binding.clone(),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
        previous_attributes: std::collections::BTreeMap::new(),
    };
    let mut deposed = old.clone();
    deposed.generation = EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique());
    deposed.identifier = crate::effect::fixture_applied_identifier("old-deposed");
    let mut plan = Plan::new();
    plan.add(deposed.to_delete_effect());
    let compiled = if bound {
        let configuration = crate::parser::ExpandedParsedFile {
            upstream_states: vec![crate::parser::UpstreamState {
                binding: absolute_binding("cert"),
                source: "../cert".into(),
            }],
            ..Default::default()
        };
        let graph = crate::resolved_graph::resolve_expanded_graph(configuration.into()).unwrap();
        let (template, dependencies) = graph
            .compile_deferred_for(template, &crate::schema::SchemaRegistry::new())
            .unwrap();
        crate::effect::DeferredCreatePayload::new(Box::new(template), dependencies)
    } else {
        crate::test_support::compiled_loop(Box::new(template))
    };
    if absorbed {
        plan.add(Effect::DeferredReplace(Box::new(
            crate::effect::DeferredReplacePayload::new(
                NonEmptyDeletes::try_new(vec![old]).unwrap(),
                compiled.template,
                compiled.dependency_template,
            ),
        )));
    } else {
        plan.add(old.to_delete_effect());
        plan.add(Effect::DeferredCreate(compiled));
    }
    let plan = match plan.admit(&schemas) {
        Ok(plan) => {
            assert!(
                coexisting,
                "known Conflicting replacements must fail admission"
            );
            plan
        }
        Err(error) => {
            assert!(
                !coexisting,
                "a Coexisting child must pass admission: {error:?}"
            );
            let crate::plan::PlanAdmissionError::Replacement(error) = error else {
                panic!("expected replacement admission failure, got {error:?}");
            };
            assert!(matches!(
                error.cause,
                crate::plan::CreateBeforeDestroyError::ReplacementCannotCoexist(_)
            ));
            return;
        }
    };
    let provider = MockProvider::new();
    provider.push_delete(Ok(()));
    provider.push_delete(Ok(()));
    provider.push_create(Ok(
        State::existing(child_id.clone(), HashMap::new()).with_identifier("new-child")
    ));
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &plan
            .clone()
            .check_inputs(&schemas, &HashMap::new())
            .unwrap(),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    let calls = provider.calls();
    assert_eq!(result.failure_count(), 0, "events: {:?}", observer.events());
    assert_eq!(calls.len(), 3, "calls: {calls:?}");
    assert_eq!(
        calls[0],
        ("create".into(), child_id.to_string()),
        "every old generation must wait for the admitted Create: {calls:?}"
    );
    assert_eq!(result.replacement_writeback[0].old_instances().len(), 2);
}

#[test]
fn review_4283_deferred_requirements_apply_to_one_concrete_sibling() {
    let mut bindings = ResolvedBindings::default();
    let option = |name: &str| {
        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
            "resource_record".into(),
            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                (
                    "name".into(),
                    Value::Concrete(ConcreteValue::String(name.into())),
                ),
                (
                    "value".into(),
                    Value::Concrete(ConcreteValue::String("value".into())),
                ),
            ]))),
        )])))
    };
    bindings.set_with_completeness(
        "cert",
        HashMap::from([(
            "domain_validation_options".into(),
            Value::Concrete(ConcreteValue::List(vec![option("first"), option("second")])),
        )]),
        crate::binding_index::BindingValueSource::Upstream,
        crate::binding_index::BindingCompleteness::Complete,
    );
    let old = |index: usize| DeferredReplaceDelete {
        generation: crate::effect::EffectGeneration::Current,
        id: test_resolved_id("test", &format!("validation_records[{index}]")),
        identifier: crate::effect::fixture_applied_identifier(format!("old-{index}")),
        directives: Default::default(),
        binding: Some(absolute_binding(&format!("validation_records[{index}]"))),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
        previous_attributes: Default::default(),
    };
    let first = old(0).id;
    let configuration = crate::parser::ExpandedParsedFile {
        upstream_states: vec![crate::parser::UpstreamState {
            binding: absolute_binding("cert"),
            source: std::path::PathBuf::from("../cert"),
        }],
        ..Default::default()
    };
    let graph = crate::resolved_graph::resolve_expanded_graph(configuration.into()).unwrap();
    let (template, dependencies) = graph
        .compile_deferred_for(
            validation_deferred_for_expression(),
            &crate::schema::SchemaRegistry::new(),
        )
        .unwrap();
    let deferred = Effect::DeferredReplace(Box::new(crate::effect::DeferredReplacePayload::new(
        NonEmptyDeletes::try_new(vec![old(0), old(1)]).unwrap(),
        Box::new(template),
        dependencies,
    )));
    let consumer = ResolvedResource::from_resolved_parts(
        Resource::new("test", "consumer")
            .with_root_binding("consumer")
            .with_dependency_phase(()),
        std::iter::once(first).collect(),
        Default::default(),
    );
    let admitted = crate::replacement::AdmittedReplacementEffects::resolve(
        &[deferred, Effect::Create(consumer)],
        &COEXISTING_TEST_SCHEMAS,
        |_| std::collections::BTreeMap::new(),
    )
    .unwrap();
    let effects = admitted.effects();
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            let saved_effects: Vec<Effect<crate::resource::SavedModuleSource>> =
                admitted.effects().iter().cloned().map(Into::into).collect();
            let (existing, _, _) = crate::replacement::AdmittedReplacementEffects::resolve(
                &saved_effects,
                &COEXISTING_TEST_SCHEMAS,
                |_| std::collections::BTreeMap::new(),
            )
            .unwrap()
            .expand_deferred_replacements();
            let ctx = deferred_dispatch::PureMetaCtx {
                existing: &existing,
                ordinary_old: &[],
                requirements: &HashMap::new(),
                identity_inputs: deferred_dispatch::DeferredIdentityInputs {
                    provider_configs: &[],
                    type_checks: session,
                    factories: &[],
                    schemas: &COEXISTING_TEST_SCHEMAS,
                },
            };
            let saved: Effect<crate::resource::SavedModuleSource> = effects[0].clone().into();
            let decoded: Effect<crate::resource::SavedModuleSource> =
                serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
            for gate in [&saved, &decoded] {
                let scheduler::PureMetaOutcome::Materialized(materialized) =
                    scheduler::try_dispatch_pure_meta(gate, &bindings, &ctx)
                else {
                    panic!("children must materialize");
                };
                let materialized = materialized.admitted;
                let children = &materialized.effects()[existing.effects().len()..];
                assert_eq!(children.len(), 2);
                let graph = materialized
                    .dependency_analysis_for_test(std::iter::empty())
                    .unwrap();
                for (index, effect) in children.iter().enumerate() {
                    let Effect::Create(child) = effect else {
                        panic!("expected a materialized child Create");
                    };
                    assert!(!child.directives.create_before_destroy);
                    let create = existing.effects().len() + index;
                    let delete = materialized.effects().iter().position(|effect| {
                        matches!(effect, Effect::Delete { id, .. } if **id == child.id)
                    }).unwrap();
                    let (after, before) = if index == 0 {
                        (delete, create)
                    } else {
                        (create, delete)
                    };
                    assert!(
                        graph.deps_of(after).unwrap().contains(&before),
                        "only iteration 0 must be promoted to create-first"
                    );
                    assert!(!graph.deps_of(before).unwrap().contains(&after));
                }
            }
        },
    );
}

#[test]
fn review_4283_redacted_deferred_debug_drops_preview_snapshots() {
    let old = DeferredReplaceDelete {
        generation: crate::effect::EffectGeneration::Current,
        id: test_resolved_id("test", "validation_records[0]"),
        identifier: crate::effect::fixture_applied_identifier("old-child"),
        directives: Default::default(),
        binding: Some(absolute_binding("validation_records[0]")),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
        previous_attributes: std::collections::BTreeMap::from([(
            "secret".into(),
            crate::resource::SnapshotValue::Concrete(crate::resource::ConcreteValue::String(
                "REVIEW_DEFERRED_SECRET_PLAINTEXT".into(),
            )),
        )]),
    };
    let id = old.id.as_inner().clone();
    let guide = crate::value::redact_secrets_in_state(&State::existing(
        id.clone(),
        HashMap::from([(
            "secret".into(),
            crate::resource::SnapshotValue::Deferred(crate::resource::DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(
                    crate::resource::SnapshotValue::Concrete(
                        crate::resource::ConcreteValue::String(
                            "REVIEW_DEFERRED_SECRET_PLAINTEXT".into(),
                        ),
                    ),
                ),
            )),
        )]),
    ))
    .unwrap();
    let effect = Effect::DeferredReplace(Box::new(crate::test_support::compiled_replace(
        NonEmptyDeletes::try_new(vec![old]).unwrap(),
        Box::new(validation_deferred_for_expression()),
    )));
    let mut plan = Plan::new();
    plan.add(effect);
    let redacted = crate::value::redact_secrets_in_plan_with_desired_and_historical(
        &plan,
        &HashMap::<
            ResourceId,
            crate::resource::Resource<ModuleSource, crate::resource::SnapshotLeaf>,
        >::new(),
        &HashMap::from([(id, guide)]),
    )
    .unwrap();
    assert!(
        !serde_json::to_string(&redacted)
            .unwrap()
            .contains("REVIEW_DEFERRED_SECRET_PLAINTEXT")
    );
    assert!(
        !format!("{redacted:?}").contains("REVIEW_DEFERRED_SECRET_PLAINTEXT"),
        "redacted deferred Debug retained a plaintext preview snapshot"
    );
}

#[tokio::test]
async fn review_4283_runtime_authored_name_reaches_checkpoints() {
    let (mut template, bindings, _, child) =
        anonymous_deferred_collision_fixture_with_attribute(r#"identity_input = "authored-new""#);
    template.template_directives_mut().create_before_destroy =
        crate::resource::LoopDirective::Resolved(true);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.Child")
            .attribute(
                PatternAttributeSchema::optional("identity_input", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .with_unique_name_attribute("identity_input")
            .validate()
            .unwrap(),
    );
    let child_id = child.id.clone();
    let provider = MockProvider::new();
    provider.push_delete(Ok(()));
    provider.push_create(Ok(
        State::existing(child_id.clone(), HashMap::new()).with_identifier("new-child")
    ));
    let mut plan = Plan::new();
    plan.add(Effect::Delete {
        id: ResolvedResourceId::new(child_id.clone()),
        identifier: crate::effect::fixture_applied_identifier("old-child"),
        generation: EffectGeneration::Current,
        directives: Directives::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
        Box::new(template),
    )));
    let snapshots = Arc::new(Mutex::new(Vec::new()));
    let published = Arc::clone(&snapshots);
    let old = State::existing(
        child_id.clone(),
        HashMap::from([(
            "identity_input".into(),
            crate::resource::SnapshotValue::Concrete(crate::resource::ConcreteValue::String(
                "stable".into(),
            )),
        )]),
    )
    .with_identifier("old-child");
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &plan
            .clone()
            .admit(&schemas)
            .unwrap()
            .check_inputs(&schemas, &HashMap::new())
            .unwrap(),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings,
        managed_current: HashMap::from([(child_id.clone(), Current::from_snapshot(old))]),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::new(move |result| {
            crate::test_utils::acknowledge_checkpoint(result.as_ref())
                .expect("fixture state write contains its create records");

            published.lock().unwrap().push(result)
        }),
    };
    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(result.failure_count(), 0, "events: {:?}", observer.events());
    let creates = provider.captured_create_resources();
    let Some(Value::Concrete(ConcreteValue::String(created_name))) =
        creates[0].get_attr("identity_input")
    else {
        panic!("create must have a concrete authored name");
    };
    assert_eq!(created_name.expose_plaintext(), "authored-new");
    assert_ne!(created_name.expose_plaintext(), "stable");
    let snapshots = snapshots.lock().unwrap();
    let checkpoint = snapshots
        .iter()
        .find(|snapshot| {
            matches!(
                snapshot.applied_states.get(&child_id),
                Some(Applied::Complete { .. })
            )
        })
        .expect("created child must be checkpointed");
    for saved in [&result, checkpoint] {
        let Applied::Complete { request, .. } = &saved.applied_states[&child_id] else {
            panic!("created child must retain accepted request provenance");
        };
        let Some(crate::resource::SnapshotValue::Concrete(crate::resource::ConcreteValue::String(
            recorded_name,
        ))) = request
            .resolved_desired_attributes()
            .values()
            .get("identity_input")
        else {
            panic!("checkpoint must retain the concrete name sent to the provider");
        };
        assert_eq!(
            recorded_name.expose_plaintext(),
            created_name.expose_plaintext()
        );
        let replacement = saved
            .replacement_writeback
            .iter()
            .find(|replacement| replacement.target().as_inner() == &child_id)
            .expect("checkpoint and final result retain the admitted association");
        assert_eq!(replacement.old_instances()[0].id.as_inner(), &child_id);
        assert_eq!(
            replacement.old_instances()[0].identifier.as_str(),
            "old-child"
        );
    }

    let calls = provider.calls();
    assert!(
        call_position(&calls, "create", &child_id.to_string())
            < call_position(&calls, "delete", &child_id.to_string()),
        "authored Attribute replacement should be create-first: {calls:?}"
    );
}

#[tokio::test]
async fn review2_4283_deferred_reversed_history_resolves_combined_graph() {
    deferred_reversed_history(true).await;
}

#[tokio::test]
async fn review2_4283_deferred_reversed_history_rejects_conflicting_combined_graph() {
    deferred_reversed_history(false).await;
}

async fn deferred_reversed_history(coexisting_child: bool) {
    let mut parent = Resource::new("test", "cert").with_root_binding("cert");
    parent.directives.create_before_destroy = true;
    let parent_id = parent.id.clone();
    let child_id = test_resolved_id("test.Child", "validation_records[0]");
    let mut schemas = COEXISTING_TEST_SCHEMAS.clone();
    let schema = PatternResourceSchema::new("test.Child");
    schemas.insert(
        "",
        if coexisting_child {
            schema.with_coexisting_replacement()
        } else {
            schema.with_conflicting_replacement()
        }
        .validate()
        .unwrap(),
    );
    let mut resource =
        crate::resource::Resource::<ModuleSource, LoopSlot, AbsoluteBindingAddress>::new(
            "test.Child",
            "validation_records",
        );
    resource.binding = Some(absolute_binding("validation_records"));
    resource
        .dependencies
        .value_bindings
        .insert(absolute_binding("cert"));
    resource.set_attr("name", for_value_access(&["resource_record", "name"]));
    resource.set_attr("value", for_value_access(&["resource_record", "value"]));
    let template = crate::parser::DeferredForExpression::new(
        None,
        1,
        "for (_, opt) in cert.domain_validation_options".into(),
        crate::parser::DeferredForTarget::bound(absolute_binding("validation_records")).unwrap(),
        Value::root_resource_ref("cert", "domain_validation_options", Vec::new()),
        crate::parser::ForBinding::Indexed("_".into(), "opt".into()),
        resource,
    );
    let gate = Effect::DeferredReplace(Box::new(crate::test_support::compiled_replace(
        NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
            generation: crate::effect::EffectGeneration::Current,
            id: child_id.clone(),
            identifier: crate::effect::fixture_applied_identifier("old-child"),
            directives: Default::default(),
            binding: Some(absolute_binding("validation_records[0]")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
            previous_attributes: Default::default(),
        }])
        .unwrap(),
        Box::new(template),
    )));
    let mut plan = Plan::new();
    plan.add(create_effect(parent));
    plan.add(Effect::Delete {
        id: ResolvedResourceId::new(parent_id.clone()),
        identifier: crate::effect::fixture_applied_identifier("old-parent"),
        generation: EffectGeneration::Current,
        directives: Default::default(),
        binding: Some(absolute_binding("cert")),
        dependencies: crate::test_support::persisted([child_id.clone()]).into(),
        explicit_dependencies: std::iter::once(child_id.clone()).collect(),
        blocked_by_updates: std::iter::once(ResolvedResourceId::new(gate.resource_id().clone()))
            .collect(),
    });
    plan.add(gate);
    let plan = match plan.admit(&schemas) {
        Ok(plan) => {
            assert!(
                coexisting_child,
                "a known Conflicting cycle must fail preflight"
            );
            plan
        }
        Err(error) => {
            assert!(
                !coexisting_child,
                "a Coexisting cycle must be admitted: {error:?}"
            );
            let crate::plan::PlanAdmissionError::Replacement(error) = error else {
                panic!("expected replacement admission failure, got {error:?}");
            };
            assert!(matches!(
                error.cause,
                crate::plan::CreateBeforeDestroyError::ReplacementCannotCoexist(_)
            ));
            assert_eq!(
                error.required_by,
                Some(
                    crate::replacement::Dependent::new(ResolvedResourceId::new(parent_id.clone()))
                        .into()
                )
            );
            return;
        }
    };
    let provider = MockProvider::new();
    provider.push_create(Ok(cert_state_for_deferred_replace_deadlock(&parent_id)));
    provider.push_create(Ok(State::existing(
        child_id.as_inner().clone(),
        HashMap::new(),
    )
    .with_identifier("new-child")));
    provider.push_delete(Ok(()));
    provider.push_delete(Ok(()));
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &plan
            .clone()
            .check_inputs(&schemas, &HashMap::new())
            .unwrap(),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: Default::default(),
        managed_current: Default::default(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::noop(),
    };
    let observer = MockObserver::new();
    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    assert_eq!(
        result.failure_count(),
        0,
        "combined admission must promote the child: {:?}",
        observer.events()
    );
    assert_eq!(result.success_count, 4);
    let calls = provider.calls();
    assert!(
        call_position(&calls, "create", &child_id.to_string())
            < call_position(&calls, "delete", &child_id.to_string()),
        "historical inversion requires child coexistence: {calls:?}"
    );
}

#[test]
fn review6_4283_historical_secret_rehydration_preserves_approval_order() {
    for create_first in [false, true] {
        let id = test_resolved_id("test", "validation_records[0]");
        let verified = State::existing(
            id.as_inner().clone(),
            HashMap::from([(
                "secret".into(),
                crate::resource::SnapshotValue::Deferred(crate::resource::DeferredValue::Secret(
                    crate::resource::SecretPayload::from_observation(
                        crate::resource::SnapshotValue::Concrete(
                            crate::resource::ConcreteValue::String("historical-secret".into()),
                        ),
                    ),
                )),
            )]),
        );
        let guide = crate::value::redact_secrets_in_state(&verified).unwrap();
        let template = if create_first {
            coexisting_validation_deferred_for_expression()
        } else {
            validation_deferred_for_expression()
        };
        let mut plan = Plan::new();
        plan.add(Effect::DeferredReplace(Box::new(
            crate::test_support::compiled_replace(
                NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                    generation: EffectGeneration::Current,
                    id: id.clone(),
                    identifier: crate::effect::fixture_applied_identifier("old-child"),
                    directives: Default::default(),
                    binding: Some(absolute_binding("validation_records[0]")),
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                    previous_attributes: guide.attributes.clone(),
                }])
                .unwrap(),
                Box::new(template),
            ),
        )));
        plan.prepare_replacements(&COEXISTING_TEST_SCHEMAS).unwrap();
        let restored = crate::value::rehydrate_plan_historical_secrets_from_verified_states(
            &plan,
            &HashMap::from([(id.as_inner().clone(), guide)]),
            &HashMap::from([(id.as_inner().clone(), verified.clone())]),
        )
        .unwrap();
        // Restoration produces a draft. The display boundary accepts only
        // the capability returned by admission of that final draft.
        let restored = restored.admit(&COEXISTING_TEST_SCHEMAS).unwrap();
        let Effect::DeferredReplace(payload) = &restored.effects()[0] else {
            panic!("historical restoration changed the deferred endpoint");
        };
        crate::assert_differ_eq!(payload.deletes[0].previous_attributes, verified.attributes);
        assert_eq!(
            payload.display_glyph(),
            if create_first { "+/-" } else { "-/+" },
            "approval must retain the checked replacement order after historical restoration"
        );
    }
}

#[test]
fn review2_4283_secret_wrapped_deferred_history_uses_shared_hashes() {
    use crate::resource::{SnapshotLeaf, SnapshotValue};
    let id = test_resolved_id("test", "validation_records[0]");
    let previous = std::collections::BTreeMap::from([(
        "secret".into(),
        SnapshotValue::Deferred(crate::resource::DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(SnapshotValue::Concrete(
                crate::resource::ConcreteValue::String("old-secret".into()),
            )),
        )),
    )]);
    let verified = State::existing(id.as_inner().clone(), previous.clone());
    let guide = crate::value::redact_secrets_in_state(&verified).unwrap();
    let mut plan = Plan::new();
    plan.add(Effect::DeferredReplace(Box::new(
        crate::test_support::compiled_replace(
            NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                generation: crate::effect::EffectGeneration::Current,
                id: id.clone(),
                identifier: crate::effect::fixture_applied_identifier("old-child"),
                directives: Default::default(),
                binding: Some(absolute_binding("validation_records[0]")),
                dependencies: Default::default(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
                previous_attributes: previous,
            }])
            .unwrap(),
            Box::new(validation_deferred_for_expression()),
        ),
    )));
    let redacted = crate::value::redact_secrets_in_plan_with_desired_and_historical(
        &plan,
        &HashMap::<ResourceId, crate::resource::Resource<ModuleSource, SnapshotLeaf>>::new(),
        &HashMap::from([(id.as_inner().clone(), guide.clone())]),
    )
    .unwrap();
    let restored = crate::value::rehydrate_plan_historical_secrets_from_verified_states(
        &redacted,
        &HashMap::from([(id.as_inner().clone(), guide)]),
        &HashMap::from([(id.as_inner().clone(), verified)]),
    );
    assert!(
        restored.is_ok(),
        "historical rehydration must use the shared salt: {restored:?}"
    );
}

#[test]
fn review2_4283_secret_wrapped_update_history_uses_shared_hashes() {
    let id = ResourceId::with_identity("test", "updated");
    let old = State::existing(
        id.clone(),
        HashMap::from([(
            "secret".into(),
            crate::resource::SnapshotValue::Deferred(crate::resource::DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(
                    crate::resource::SnapshotValue::Concrete(
                        crate::resource::ConcreteValue::String("historical-secret".into()),
                    ),
                ),
            )),
        )]),
    );
    let guide = crate::value::redact_secrets_in_state(&old).unwrap();
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        from: Box::new(old.clone()),
        identifier: crate::effect::fixture_applied_identifier("existing"),
        to: resolved(Resource::new("test", "updated")),
        changed_attributes: vec!["secret".into()],
    });
    let redacted = crate::value::redact_secrets_in_plan_with_desired_and_historical(
        &plan,
        &HashMap::<
            ResourceId,
            crate::resource::Resource<ModuleSource, crate::resource::SnapshotLeaf>,
        >::new(),
        &HashMap::from([(id.clone(), guide.clone())]),
    )
    .unwrap();
    let restored = crate::value::rehydrate_plan_historical_secrets_from_verified_states(
        &redacted,
        &HashMap::from([(id.clone(), guide)]),
        &HashMap::from([(id, old)]),
    );
    assert!(
        restored.is_ok(),
        "shared historical guide was applied after hashing: {restored:?}"
    );
}

#[test]
fn review2_context_error_drops_untyped_secret_context() {
    use crate::resource::InsideSecret;
    let error = ReportedError::context(
        "private-context-value",
        SerializationError::UnresolvedResourceRef {
            path: "private-path".into(),
            context: crate::value::SerializationContext::WasmBoundary,
        },
    )
    .inside_secret();
    assert!(!render_error_chain(error.as_error()).contains("private-"));
}

#[tokio::test]
async fn plan_normalized_secret_reference_keeps_apply_constraint_checks() {
    use crate::binding_index::BindingValueSource;

    let plaintext = "apply-time-plaintext";
    let provider = MockProvider::new();
    let mut resource = make_resource("invalid-secret-create", &[]);
    resource.set_attr(
        "target",
        Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::root_resource_ref(
                "secret-source",
                "value",
                vec![],
            )),
        )),
    );
    let id = resource.id.clone();
    let unresolved = HashMap::from([(
        ResolvedResourceId::new(id.clone()),
        UnresolvedResource::from_pre_resolve(resource.clone()),
    )]);
    let mut bindings = ResolvedBindings::default();
    bindings.set(
        "secret-source",
        HashMap::from([(
            "value".to_string(),
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String(plaintext.to_string().into()),
                )),
            )),
        )]),
        BindingValueSource::Managed,
    );
    let mut plan = Plan::new();
    plan.add(create_effect(resource));
    provider.push_create(Ok(ok_state(&id)));
    let schemas = provider_boundary_constraint_schemas();
    let observer = MockObserver::new();
    let input = ExecutionInput {
        observation_state: Arc::new(crate::value::ObservationState::empty_for_test()),
        provider_context: crate::parser::ProviderContext::clone(
            &crate::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: &checked_fixture_plan(&plan),
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &unresolved,
            data_source_origins: &[],
        },
        compositions: &[],
        bindings,
        managed_current: HashMap::new(),
        data_source_values: ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &crate::test_utils::resolved_provider_configs(&[]),
        factories: &[],
        schemas: &schemas,
        parallelism: crate::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: crate::executor::ExecutionCheckpointSink::noop(),
    };

    let result =
        completed_result(execute_plan(&provider, input, &observer, uncancelled_shutdown()).await);
    let events = observer.events().join("\n");

    assert_eq!(result.success_count, 0);
    assert_eq!(result.failure_count(), 1);
    assert!(provider.calls().is_empty());
    assert!(events.contains("secret-reference"), "events: {events}");
    assert!(
        !events.contains(plaintext),
        "secret leaked in apply error: {events}"
    );
}

#[test]
fn retry_policy_inherits_transient_causes_and_respects_explicit_overrides() {
    use crate::provider_text::Retryability;
    let cause = ProviderError::api_error_caused_by(
        "read failed",
        std::io::Error::other("transport failure"),
    )
    .with_retryability(Retryability::Transient);
    let error = ProviderError::internal_caused_by("read-back failed", cause).into_host_for_test();
    assert!(error.is_transient());
    assert!(
        !error
            .clone()
            .with_retryability(Retryability::DependencyBlocked)
            .is_transient()
    );
    for marker in [
        "ThrottlingException",
        "Rate exceeded",
        "DependencyViolation",
    ] {
        for unclassified in [
            ProviderError::api_error(marker),
            ProviderError::api_error_caused_by("partially applied", std::io::Error::other(marker)),
            ProviderError::api_error("rejected").with_code(marker),
        ] {
            assert!(!unclassified.into_host_for_test().is_transient());
        }
    }
    assert!(
        !error
            .with_retryability(Retryability::Unclassified)
            .is_transient()
    );
    assert!(
        !ProviderError::timeout("deadline")
            .into_host_for_test()
            .is_transient()
    );
}
