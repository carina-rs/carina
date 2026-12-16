use crate::test_support::StoredAuthoringAssertions;
use carina_core::schema::{
    PatternAttributeSchema, PatternAttributeType, PatternResourceSchema, PatternStructField,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use indexmap::IndexMap;

use serde_json::json;

use carina_core::data_source_value::{
    DataSourceValue, DataSourceValues, ExecutableDataSourceValues,
};
use carina_core::effect::{
    DeferredReplaceDelete, Effect, NonEmptyDeletes, ReleasedListKey, ReleasedListKeys,
};
use carina_core::executor::{
    AcceptedRequest, Applied, ExecutionCheckpointSink, ExecutionEvent, ExecutionObserver,
    ExecutionOutcome, LiveExecutionInput, ProviderCheckInputs,
};
use carina_core::parser::{
    ExpandedProviderConfig, LoadedProviderContext, ParsedFile, ProviderConfig, ProviderContext,
};
use carina_core::plan::Plan;
use carina_core::provider::{
    AppliedIdentifier, AppliedState, BoxFuture, NoopNormalizer, ProviderError, ProviderResult,
    ReadOutcome, UpdateOutcome,
};
use carina_core::resource::{
    ApplyTimeUnknown, ConcreteValue, Current, DataSource, DeferredValue, Directives,
    ParsedIgnorePath, ResolvedDataSource, ResolvedResource, Resource, ResourceId,
    SavedModuleSource, State, Value, absolute_binding_address_for_test,
};
use carina_core::schema::SchemaRegistry;
use carina_core::value::PersistedValue;
use carina_state::{
    BackendError, DeposedInstance, DeposedKey, LockInfo, ResourceState, RowBasis, StateBackend,
    StateFile,
};

use crate::commands::apply::{
    ApplyResult, ApplyTarget, detect_drift_for_test, finalize_apply, refresh_pending_states,
    save_state_locked,
};
use crate::commands::plan::{
    CurrentStateEntry, MovedOrigins, PlanFile, PlanFileContents, RecordedProviderArtifact,
    ReloadedCurrentStateEntry, SavedDataSourceValue,
};
use crate::commands::shared::finalize::StatePersistence;
use crate::commands::shared::lock_heartbeat::StateLock;
use crate::commands::shared::state_writeback::{
    ApplyStateSave, ApplyStateSaveInputs, ExportResolutionInputs, FinalizeApplyInput,
    PostApplyStates, build_state_after_apply, queue_state_refresh,
};
use crate::commands::state::run_state_refresh_locked;
use crate::fixture_read_outcome;
use crate::wiring::{
    ProviderLoad, ValidatedConfig, WiringContext, compute_anonymous_identifiers,
    reconcile_prefixed_names, resolve_attr_prefixes, resolve_names, validate_resources,
};
use carina_core::parser::BackendConfig;
use carina_core::provider::{Provider, ProviderFactory};
use std::sync::Mutex;

fn resolved(resource: Resource) -> ResolvedResource {
    ResolvedResource::collect_resolved([resource])
        .expect("fixture identity resolves")
        .remove(0)
}

fn resolved_inner(
    resource: Resource,
) -> carina_core::resource::Resource<
    carina_core::resource::ModuleSource,
    carina_core::resource::NoPlaceholder,
    carina_core::resource::AbsoluteBindingAddress,
    (),
> {
    carina_core::resource::ResolvedResource::resolve_with_schemas(
        resource.into_value_snapshot(),
        &carina_core::schema::SchemaRegistry::new(),
    )
    .expect("fixture identity and directives resolve")
    .into_inner()
}

fn loaded_provider_context() -> LoadedProviderContext {
    LoadedProviderContext::empty_for_test()
}

fn absolute_binding(spelling: &str) -> carina_core::resource::AbsoluteBindingAddress {
    absolute_binding_address_for_test(spelling)
}

#[test]
fn saved_plan_version_is_54_for_current_state() {
    assert_eq!(PlanFile::CURRENT_VERSION, 54);
}

#[test]
fn skip_resource_validation_cannot_bypass_pending_bare_binding_uses() {
    let fixture = tempfile::tempdir().expect("pending binding fixture");
    std::fs::write(
        fixture.path().join("main.crn"),
        r#"let VPC = test.Source { name = "source" }
test.Target { resource_type = VPC }
"#,
    )
    .unwrap();
    let bootstrap_schemas = SchemaRegistry::new();
    let loaded = carina_core::config_loader::load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(fixture.path()).unwrap(),
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &bootstrap_schemas,
    )
    .expect("schema-independent bootstrap parse");

    let source_schema = PatternResourceSchema::new("Source")
        .attribute(PatternAttributeSchema::optional("name", PatternAttributeType::string()).build())
        .validate()
        .unwrap();
    let target_schema = PatternResourceSchema::new("Target")
        .attribute(
            PatternAttributeSchema::optional(
                "resource_type",
                PatternAttributeType::enum_(
                    carina_core::schema::enum_identity("ResourceType", Some("test.Target")),
                    Some(vec!["VPC".to_string()]),
                    vec![("VPC".to_string(), "vpc".to_string())],
                    None,
                    None,
                ),
            )
            .build(),
        )
        .validate()
        .unwrap();
    let providers = ProviderLoad::for_fixture_with_additional_schemas(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &loaded.parsed.providers,
        [
            ("test".to_string(), source_schema),
            ("test".to_string(), target_schema),
        ],
    );

    let error = providers
        .validate_evaluated_config(
            loaded.parsed,
            &carina_core::paths::ResolvedPath::new(fixture.path()).unwrap(),
            true,
            &[],
        )
        .expect_err("skip_resource_validation must not mint ValidationReady for a pending slot");
    let rendered = crate::error::format_error_with_source_chain(&error);
    assert!(
        rendered.contains(
            "`VPC` was interpreted as the `let` binding; if you meant the enum `ResourceType` value, write `test.Target.ResourceType.vpc`"
        ),
        "unexpected validation error: {rendered}",
    );
}

struct EvidenceTestFactory {
    name: String,
}

impl ProviderFactory for EvidenceTestFactory {
    fn name(&self) -> &str {
        &self.name
    }

    fn display_name(&self) -> &str {
        "saved-plan evidence test provider"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ProviderInitialization>> {
        Box::pin(async {
            Ok(
                carina_core::provider::InitializeOutcome::unavailable().with_provider(Box::new(
                    carina_provider_mock::ConfiguredBuiltinMock::new(
                        carina_provider_mock::MockBehavior::default(),
                        carina_provider_mock::MockScope::memory(),
                    )
                    .create_provider(),
                )),
            )
        })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            Default::default(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        Vec::new()
    }
}

fn provider_config_for_evidence_test(name: &str) -> ExpandedProviderConfig {
    ProviderConfig {
        name: name.to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: Some(format!("file:///{name}.wasm").parse().unwrap()),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    }
}

fn record_test_plan(contents: PlanFileContents, providers: &[&str]) -> PlanFile {
    let factories = providers
        .iter()
        .map(|provider| {
            Box::new(EvidenceTestFactory {
                name: (*provider).to_string(),
            }) as Box<dyn ProviderFactory>
        })
        .collect();
    let ctx = ValidatedConfig::from_factories_for_test_loading(
        &crate::test_support::TestCommandRuntime::new(),
        (),
        factories,
        &contents
            .provider_configs
            .as_provider_configs()
            .iter()
            .map(carina_core::parser::ProviderConfig::loading_projection)
            .collect::<Vec<_>>(),
    );
    contents
        .record_for_test(&ctx, Vec::new())
        .expect("test plan provider evidence must be valid")
}

fn final_state_save_inputs(sorted_resources: &[ResolvedResource]) -> Arc<ApplyStateSaveInputs> {
    Arc::new(ApplyStateSaveInputs::new_for_test(
        sorted_resources.to_vec(),
        Plan::new(),
        SchemaRegistry::new(),
        None,
    ))
}

fn complete_create<S, D>(
    state: State,
    desired: &carina_core::resource::Resource<
        S,
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
        D,
    >,
) -> Applied {
    Applied::Complete {
        state: state.to_snapshot(),
        request: AcceptedRequest::from_create_permit_for_test(
            &carina_core::test_utils::prepared_write::create_permit(desired),
        ),
    }
}

fn complete_update<S, D>(
    from: carina_core::resource::SnapshotState,
    state: State,
    changed: &[&str],
    desired: &carina_core::resource::Resource<
        S,
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
        D,
    >,
) -> Applied {
    Applied::Complete {
        state: state.to_snapshot(),
        request: AcceptedRequest::from_update_permit_for_test(
            &carina_core::test_utils::prepared_write::update_permit(desired, from, changed),
        ),
    }
}

fn resolved_data_source(resource: DataSource) -> ResolvedDataSource {
    ResolvedDataSource::collect_resolved([resource])
        .expect("fixture identity resolves")
        .remove(0)
}

fn checked_exports(
    params: &[carina_core::parser::ExpandedInferredExportParam],
) -> carina_core::validation::ExportsCheckedPreApply<carina_core::parser::ExpandedInferredExportParam>
{
    carina_core::validation::deferred_types::with_session_for_test(
        &loaded_provider_context(),
        |session| {
            carina_core::validation::check_export_values_pre_apply(
                params,
                &carina_core::binding_index::ResolvedBindings::default(),
                session,
                carina_core::parser::retained::ProjectedPhase::plan_context::<
                    carina_core::resource::NoPlaceholder,
                    carina_core::resource::AbsoluteBindingAddress,
                >(&carina_core::resource::knowledge::KnowledgeContext::plan(
                    &carina_core::binding_index::ResolvedBindings::default(),
                )),
            )
        },
    )
    .expect("test exports must pass the secret boundary")
}

fn fixture_unchecked_export_static_type() -> carina_core::static_type::ExportStaticType {
    carina_core::static_type::ExportStaticType::Inferred(
        carina_core::static_type::StaticType::Unchecked(
            carina_core::static_type::InferredUncheckedReason::NotInferable(
                carina_core::static_type::NotInferableReason::SchemaUnavailable {
                    binding: "test fixture".to_string(),
                },
            ),
        ),
    )
}

fn saved_provider_configs(
    configs: Vec<ExpandedProviderConfig>,
) -> carina_core::parser::SavedProviderConfigs {
    let mut parsed = carina_core::parser::ExpandedInferredFile::default();
    parsed.providers = configs;
    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            carina_core::parser::resolve_provider_attributes_with_remote(
                &parsed,
                &std::collections::BTreeMap::new(),
                session,
                &carina_core::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .expect("test provider configs must resolve");
    carina_core::parser::SavedProviderConfigs::from(&resolved)
}

struct TestProvider {
    read_results: HashMap<(String, String), Result<State, String>>,
    update_result: Option<AppliedState>,
}

impl TestProvider {
    fn with_read_state(id: &ResourceId, identifier: &str, state: State) -> Self {
        Self::with_read_result(id, identifier, Ok(state))
    }

    fn with_read_error(id: &ResourceId, identifier: &str, error: impl Into<String>) -> Self {
        Self::with_read_result(id, identifier, Err(error.into()))
    }

    fn with_read_result(id: &ResourceId, identifier: &str, result: Result<State, String>) -> Self {
        let mut read_results = HashMap::new();
        read_results.insert((id.to_string(), identifier.to_string()), result);
        Self {
            read_results,
            update_result: None,
        }
    }

    fn with_update_state(state: AppliedState) -> Self {
        Self {
            read_results: HashMap::new(),
            update_result: Some(state),
        }
    }
}

impl Provider for TestProvider {
    fn name(&self) -> &str {
        "test"
    }

    fn read(
        &self,
        id: &ResourceId,
        identifier: &AppliedIdentifier,
        _request: carina_core::provider::ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        let key = (id.to_string(), identifier.as_str().to_string());
        let result = self
            .read_results
            .get(&key)
            .cloned()
            .unwrap_or_else(|| panic!("missing read state for {:?}", key));
        Box::pin(async move {
            result
                .map(fixture_read_outcome)
                .map_err(ProviderError::internal)
        })
    }

    fn read_data_source(
        &self,
        _resource: &carina_core::provider::ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<State>> {
        Box::pin(async { Err(ProviderError::internal("unexpected read_data_source")) })
    }

    fn create(
        &self,
        _id: &ResourceId,
        _request: carina_core::provider::CreateRequest,
        attempt: carina_core::provider::CreateAttempt,
    ) -> BoxFuture<
        '_,
        Result<carina_core::provider::CreateOutcome, carina_core::provider::CreateFailure>,
    > {
        Box::pin(
            async move { Err(attempt.not_created(ProviderError::internal("unexpected create"))) },
        )
    }

    fn resume_create(
        &self,
        _request: carina_core::provider::ResumeCreateRequest,
    ) -> BoxFuture<
        '_,
        Result<carina_core::provider::ResumeOutcome, carina_core::provider::ResumeFailure>,
    > {
        Box::pin(async { panic!("unexpected resume_create") })
    }

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &carina_core::provider::AppliedIdentifier,
        _request: carina_core::provider::UpdateRequest,
        _attempt: carina_core::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UpdateOutcome>> {
        let state = self
            .update_result
            .clone()
            .expect("missing update state for test provider");
        Box::pin(async move { Ok(UpdateOutcome::success(state)) })
    }

    fn delete(
        &self,
        _attempt: carina_core::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { Err(ProviderError::internal("unexpected delete")) })
    }

    fn required_permissions(
        &self,
        _id: &ResourceId,
        _op: carina_core::effect::PlanOp,
    ) -> ProviderResult<Vec<String>> {
        Ok(Vec::new())
    }
}

struct NoopExecutionObserver;

impl ExecutionObserver for NoopExecutionObserver {
    fn on_event(&self, _event: &ExecutionEvent<'_>) {}
}

#[tokio::test]
async fn ignored_write_only_parent_is_not_in_sent_attributes_and_writeback_keeps_create_record() {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.resource")
            .attribute(
                PatternAttributeSchema::optional("comment", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional("password", PatternAttributeType::string())
                    .write_only()
                    .build(),
            )
            .validate()
            .expect("write-only fixture schema is valid"),
    );

    let ignored_password: ParsedIgnorePath = serde_json::from_value(serde_json::json!({
        "segments": [{ "kind": "attribute", "value": "password" }]
    }))
    .expect("valid ignored password path");
    let resource = |comment: &str| {
        let mut resource = Resource::with_provider("mock", "test.resource", "ignored", None)
            .with_attribute(
                "comment",
                Value::Concrete(ConcreteValue::String(comment.into())),
            )
            .with_attribute(
                "password",
                Value::Concrete(ConcreteValue::String("create-time".into())),
            );
        resource.directives.ignore_changes = vec![ignored_password.clone()];
        resource
    };

    let created =
        ResolvedResource::resolve_with_schemas(resource("before").into_value_snapshot(), &schemas)
            .expect("create resource resolves ignore_changes");
    let updated =
        ResolvedResource::resolve_with_schemas(resource("after").into_value_snapshot(), &schemas)
            .expect("update resource resolves ignore_changes");
    let id = updated.id.clone();
    let schema = schemas
        .get_for(updated.as_resource())
        .expect("fixture schema is registered")
        .schema()
        .as_schema();

    let create_request = AcceptedRequest::from_create_permit_for_test(
        &carina_core::test_utils::prepared_write::create_permit(&created),
    );
    let create_state = State::<carina_core::resource::NoPlaceholder>::existing(
        id.clone(),
        HashMap::from([(
            "comment".to_string(),
            Value::Concrete(ConcreteValue::String("before".into())),
        )]),
    )
    .with_identifier("provider-id");
    let created_row = ResourceState::from_provider_state_for_resource_and_schema(
        &created,
        &create_state,
        None,
        Some(schema),
        RowBasis::Applied(&create_request),
        None,
        &carina_core::differ::exact_comparison_context_for_tests(),
    )
    .expect("create-time row records the unobserved write-only value");
    let mut existing = StateFile::new();
    existing
        .upsert_resource(created_row)
        .expect("create-time row is valid");

    let from: State = State::<carina_core::resource::NoPlaceholder>::existing(
        id.clone(),
        HashMap::from([(
            "comment".to_string(),
            Value::Concrete(ConcreteValue::String("before".into())),
        )]),
    )
    .with_identifier("provider-id");
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        from: Box::new(from.to_snapshot()),
        identifier: AppliedIdentifier::new("provider-id").expect("non-empty identifier"),
        to: updated.clone(),
        changed_attributes: vec!["comment".to_string()],
    });
    let provider = TestProvider::with_update_state(
        AppliedState::new(
            id.clone(),
            "provider-id",
            HashMap::from([(
                "comment".to_string(),
                Value::Concrete(ConcreteValue::String("after".into())),
            )]),
        )
        .expect("non-empty applied identifier"),
    );
    let provider = std::sync::Arc::new(provider);
    let outcome = carina_core::executor::execute_live_plan_for_test(
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        LiveExecutionInput {
            provider_context: carina_core::parser::ProviderContext::clone(
                &carina_core::parser::LoadedProviderContext::empty_for_test(),
            ),
            plan: &crate::test_support::creation_fixture::checked(plan.clone(), &schemas),
            provider_check_inputs: ProviderCheckInputs::Authored,
            compositions: &[],
            bindings: Default::default(),
            managed_current: HashMap::new(),
            data_source_values: ExecutableDataSourceValues::empty(),
            normalizer: &NoopNormalizer,
            provider_configs: &carina_core::test_utils::resolved_provider_configs(&[]),
            factories: &[],
            schemas: &schemas,
            parallelism: std::num::NonZeroUsize::new(1).expect("one is non-zero"),
            precompleted_success_count: 0,
            checkpoint_sink: ExecutionCheckpointSink::noop(),
        },
        &NoopExecutionObserver,
        carina_core::shutdown::ShutdownToken::running(),
    )
    .await;
    let ExecutionOutcome::Completed(execution) = outcome else {
        panic!("uncancelled update must complete");
    };
    let Some(Applied::Complete { request, .. }) = execution.applied_states.get(&id) else {
        panic!("successful update must retain accepted-request evidence");
    };
    assert!(request.sent_attributes().contains("comment"));
    assert!(
        !request.sent_attributes().contains("password"),
        "an ignored write-only attribute omitted from the patch is not sent"
    );

    let saved = build_state_after_apply(
        ApplyStateSave {
            state_file: existing,
            sorted_resources: std::slice::from_ref(&updated),
            runtime_synthesized_resources: &[],
            managed_current: &HashMap::new(),
            applied_states: &execution.applied_states,
            plan: &crate::test_support::creation_fixture::checked(plan.clone(), &schemas),
            successfully_deleted: &HashSet::new(),
            failed_refreshes: &HashSet::new(),
            schemas: &schemas,
        },
        None,
    )
    .expect("accepted update writes state");
    let password = saved
        .find_resource_for_id(&id)
        .and_then(ResourceState::persisted_attributes)
        .and_then(|attributes| attributes.get("password"));
    carina_core::assert_differ_eq!(
        password,
        Some(Value::Concrete(ConcreteValue::String("create-time".into()))),
        "writeback must retain the last accepted create-time write-only value"
    );
}

#[tokio::test]
async fn refresh_pending_states_updates_saved_state_from_provider_read() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let resource = Resource::with_provider("aws", "s3.Bucket", "bucket", None);
    let id = resource.id.clone();
    let identifier = "bucket-123";

    let mut current_states = HashMap::from([(
        id.clone(),
        Current::from_state(
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([(
                    "status".to_string(),
                    Value::Concrete(ConcreteValue::String("before".into())),
                )]),
            )
            .with_identifier(identifier),
        ),
    )]);
    let provider = TestProvider::with_read_state(
        &id,
        identifier,
        State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "status".to_string(),
                Value::Concrete(ConcreteValue::String("after".into())),
            )]),
        )
        .with_identifier(identifier),
    );
    let provider = std::sync::Arc::new(provider);

    let mut pending_refreshes = HashMap::new();
    let pending_identifier =
        AppliedIdentifier::new(identifier).expect("fixture identifier is non-empty");
    queue_state_refresh(&mut pending_refreshes, &id, &pending_identifier);
    let failed_refreshes = refresh_pending_states(
        color_mode,
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        &mut current_states,
        &pending_refreshes,
    )
    .await;

    let mut existing_state = StateFile::new();
    existing_state
        .upsert_resource(
            ResourceState::try_applied("s3.Bucket", "bucket", "aws", identifier)
                .expect("fixture identifier is non-empty")
                .with_attribute("status", json!("before")),
        )
        .expect("test state setup must be valid");

    let saved = build_state_after_apply(
        ApplyStateSave {
            state_file: existing_state,
            sorted_resources: &[resolved(resource)],
            runtime_synthesized_resources: &[],
            managed_current: &current_states,
            applied_states: &HashMap::new(),
            plan: &Plan::new(),
            successfully_deleted: &HashSet::new(),
            failed_refreshes: &failed_refreshes,
            schemas: &SchemaRegistry::new(),
        },
        None,
    )
    .unwrap();

    let saved_resource = saved.find_resource("aws", "s3.Bucket", "bucket").unwrap();
    carina_core::assert_differ_eq!(
        saved_resource
            .persisted_attributes()
            .expect("saved resource has applied attributes")
            .get("status"),
        carina_core::value::json_to_dsl_value(&json!("after"))
            .unwrap()
            .map(|value| value.to_snapshot())
    );
}

#[tokio::test]
async fn refresh_pending_states_removes_not_found_resource_from_saved_state() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let resource = Resource::with_provider("aws", "s3.Bucket", "bucket", None);
    let id = resource.id.clone();
    let identifier = "bucket-123";

    let mut current_states = HashMap::from([(
        id.clone(),
        Current::from_state(
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([(
                    "status".to_string(),
                    Value::Concrete(ConcreteValue::String("before".into())),
                )]),
            )
            .with_identifier(identifier),
        ),
    )]);
    let provider = TestProvider::with_read_state(
        &id,
        identifier,
        State::<carina_core::resource::NoPlaceholder>::not_found(id.clone()),
    );
    let provider = std::sync::Arc::new(provider);

    let mut pending_refreshes = HashMap::new();
    let pending_identifier =
        AppliedIdentifier::new(identifier).expect("fixture identifier is non-empty");
    queue_state_refresh(&mut pending_refreshes, &id, &pending_identifier);
    let failed_refreshes = refresh_pending_states(
        color_mode,
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        &mut current_states,
        &pending_refreshes,
    )
    .await;

    let mut existing_state = StateFile::new();
    existing_state
        .upsert_resource(
            ResourceState::try_applied("s3.Bucket", "bucket", "aws", identifier)
                .expect("fixture identifier is non-empty")
                .with_attribute("status", json!("before")),
        )
        .expect("test state setup must be valid");

    let saved = build_state_after_apply(
        ApplyStateSave {
            state_file: existing_state,
            sorted_resources: &[resolved(resource)],
            runtime_synthesized_resources: &[],
            managed_current: &current_states,
            applied_states: &HashMap::new(),
            plan: &Plan::new(),
            successfully_deleted: &HashSet::new(),
            failed_refreshes: &failed_refreshes,
            schemas: &SchemaRegistry::new(),
        },
        None,
    )
    .unwrap();

    assert!(saved.find_resource("aws", "s3.Bucket", "bucket").is_none());
}

#[tokio::test]
async fn refresh_pending_states_does_not_overwrite_with_stale_snapshot_when_refresh_fails() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let resource = Resource::with_provider("aws", "s3.Bucket", "bucket", None);
    let id = resource.id.clone();
    let identifier = "bucket-123";

    let mut current_states = HashMap::from([(
        id.clone(),
        Current::from_state(
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([(
                    "status".to_string(),
                    Value::Concrete(ConcreteValue::String("stale-current".into())),
                )]),
            )
            .with_identifier(identifier),
        ),
    )]);
    let provider = TestProvider::with_read_error(&id, identifier, "read failed");
    let provider = std::sync::Arc::new(provider);

    let mut pending_refreshes = HashMap::new();
    let pending_identifier =
        AppliedIdentifier::new(identifier).expect("fixture identifier is non-empty");
    queue_state_refresh(&mut pending_refreshes, &id, &pending_identifier);
    let failed_refreshes = refresh_pending_states(
        color_mode,
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        &mut current_states,
        &pending_refreshes,
    )
    .await;

    let mut existing_state = StateFile::new();
    existing_state
        .upsert_resource(
            ResourceState::try_applied("s3.Bucket", "bucket", "aws", identifier)
                .expect("fixture identifier is non-empty")
                .with_attribute("status", json!("saved")),
        )
        .expect("test state setup must be valid");

    let saved = build_state_after_apply(
        ApplyStateSave {
            state_file: existing_state,
            sorted_resources: &[resolved(resource)],
            runtime_synthesized_resources: &[],
            managed_current: &current_states,
            applied_states: &HashMap::new(),
            plan: &Plan::new(),
            successfully_deleted: &HashSet::new(),
            failed_refreshes: &failed_refreshes,
            schemas: &SchemaRegistry::new(),
        },
        None,
    )
    .unwrap();

    let saved_resource = saved.find_resource("aws", "s3.Bucket", "bucket").unwrap();
    carina_core::assert_differ_eq!(
        saved_resource
            .persisted_attributes()
            .expect("saved resource has applied attributes")
            .get("status"),
        carina_core::value::json_to_dsl_value(&json!("saved"))
            .unwrap()
            .map(|value| value.to_snapshot())
    );
}

#[test]
fn plan_file_serde_round_trip() {
    use carina_core::plan::Plan;

    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved(
        Resource::with_provider("aws", "s3.Bucket", "my-bucket", None).with_attribute(
            "bucket",
            Value::Concrete(ConcreteValue::String("my-bucket".into())),
        ),
    )));
    plan.add(Effect::Delete {
        id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_provider_identity(
            "aws",
            "s3.Bucket",
            "old-bucket",
            None,
        )),
        identifier: crate::fixture_applied_identifier("old-bucket"),
        generation: carina_core::effect::EffectGeneration::Current,
        directives: Directives::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    let release_schema = PatternResourceSchema::new("test.SavedRelease")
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
        .expect("saved release fixture schema is valid");
    let key_field = release_schema
        .effective_attribute("settings")
        .and_then(|attribute| attribute.keyed_partial_update())
        .expect("saved release fixture has keyed semantics")
        .key_field()
        .clone();
    plan.add(Effect::ReleaseListKeys {
        id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_provider_identity(
            "aws",
            "s3.Bucket",
            "my-bucket",
            None,
        )),
        attribute: "settings".to_string(),
        key_field,
        keys: ReleasedListKeys::try_new(vec![ReleasedListKey::new(
            "stickiness.enabled",
            Value::<carina_core::resource::NoPlaceholder>::Concrete(ConcreteValue::String(
                "true".into(),
            )),
        )])
        .expect("saved release fixture has one key"),
    });

    let sorted_resources = vec![
        Resource::with_provider("aws", "s3.Bucket", "my-bucket", None).with_attribute(
            "bucket",
            Value::Concrete(ConcreteValue::String("my-bucket".into())),
        ),
    ];

    let data_source_id =
        ResourceId::with_provider_identity("aws", "sts.CallerIdentity", "caller", None);
    let absent_id = ResourceId::with_provider_identity("aws", "s3.Bucket", "absent-bucket", None);
    let present_id = ResourceId::with_provider_identity("aws", "s3.Bucket", "present-bucket", None);
    let missing_id = ResourceId::with_provider_identity("aws", "s3.Bucket", "missing-bucket", None);
    let current_states = vec![
        CurrentStateEntry::managed(
            absent_id.clone(),
            State::<carina_core::resource::NoPlaceholder>::not_found(absent_id.clone()),
        ),
        CurrentStateEntry::managed(
            present_id.clone(),
            State::<carina_core::resource::NoPlaceholder>::existing(
                present_id.clone(),
                HashMap::new(),
            )
            .with_identifier("present-provider-id"),
        ),
        CurrentStateEntry::managed(
            missing_id.clone(),
            State::<carina_core::resource::NoPlaceholder>::existing(
                missing_id.clone(),
                HashMap::new(),
            ),
        ),
    ];
    let data_source = DataSource::with_provider("aws", "sts.CallerIdentity", "caller", None);

    let plan_file = record_test_plan(
        PlanFileContents {
            version: PlanFile::CURRENT_VERSION,
            carina_version: "0.1.0".to_string(),
            timestamp: "2025-01-01T00:00:00Z".to_string(),
            source_path: carina_core::paths::PersistedPath::new("example.crn").unwrap(),
            source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
            state_lineage: Some("test-lineage".to_string()),
            state_serial: Some(1),
            provider_configs: saved_provider_configs(vec![ProviderConfig {
                name: "aws".to_string(),
                attributes: (IndexMap::<String, _>::from([(
                    "region".to_string(),
                    Value::Concrete(ConcreteValue::String("aws.Region.ap_northeast_1".into())),
                )]))
                .try_into()
                .unwrap(),
                default_tags: Default::default(),
                source: Some("file:///aws.wasm".parse().unwrap()),
                version: None,
                revision: None,
                unresolved_attributes: Default::default(),
                binding: None,
            }]),
            backend_config: Some(BackendConfig {
                backend_type: "s3".to_string(),
                attributes: (HashMap::<String, _>::from([
                    (
                        "bucket".to_string(),
                        Value::Concrete(ConcreteValue::String("my-state".into())),
                    ),
                    (
                        "key".to_string(),
                        Value::Concrete(ConcreteValue::String("prod/carina.state".into())),
                    ),
                ]))
                .try_into()
                .unwrap(),
                attribute_spans: Default::default(),
            })
            .into(),
            plan: plan.to_snapshot(),
            sorted_resources: sorted_resources
                .iter()
                .cloned()
                .map(resolved_inner)
                .map(|value| value.to_snapshot())
                .collect(),
            sorted_value_destroy_dependencies: vec![Default::default(); sorted_resources.len()],
            sorted_explicit_destroy_dependencies: vec![Default::default(); sorted_resources.len()],
            unresolved_resources: sorted_resources
                .into_iter()
                .map(Resource::into_value_snapshot)
                .map(|value| value.to_snapshot())
                .collect(),
            current_states,
            compositions: vec![],
            data_sources: (vec![data_source.into_value_snapshot()])
                .into_iter()
                .map(|value| value.to_snapshot())
                .collect(),
            data_source_origins: vec![],
            data_source_values: vec![SavedDataSourceValue {
                id: data_source_id.clone(),
                value: DataSourceValue::read(
                    (State::<carina_core::resource::NoPlaceholder>::existing(
                        data_source_id.clone(),
                        HashMap::new(),
                    ))
                    .to_snapshot(),
                ),
            }],
            upstream_snapshot: Default::default(),
            upstream_sources: Vec::new(),
            wait_bindings: vec![],
        },
        &["aws"],
    );

    let json = serde_json::to_string_pretty(&plan_file).unwrap();
    let mut wire: serde_json::Value = serde_json::from_str(&json).unwrap();
    let saved_module_source = serde_json::json!({
        "Module": { "name": "web_tier", "instance": "web" }
    });
    wire["plan"]["effects"][0]["Create"]["module_source"] = saved_module_source.clone();
    wire["sorted_resources"][0]["module_source"] = saved_module_source.clone();
    wire["unresolved_resources"][0]["module_source"] = saved_module_source.clone();
    wire["data_sources"][0]["module_source"] = saved_module_source.clone();
    assert_eq!(
        wire["version"],
        serde_json::json!(PlanFile::CURRENT_VERSION)
    );
    assert_eq!(wire["current_states"][0]["kind"], "managed");
    assert_eq!(wire["current_states"][0]["current"]["status"], "absent");
    assert_eq!(wire["current_states"][1]["kind"], "managed");
    assert_eq!(wire["current_states"][1]["current"]["status"], "present");
    assert_eq!(wire["current_states"][2]["kind"], "managed");
    assert_eq!(
        wire["current_states"][2]["current"]["status"],
        "missing_identifier"
    );
    assert_eq!(wire["current_states"].as_array().unwrap().len(), 3);
    assert_eq!(wire["data_source_values"][0]["value"]["kind"], "read");
    let mut invalid_present = wire.clone();
    invalid_present["current_states"][1]["current"]["state"]["identifier"] =
        serde_json::Value::Null;
    let error = serde_json::from_value::<PlanFile>(invalid_present)
        .expect_err("a present tag must not bypass provider-identifier validation");
    assert!(
        error
            .to_string()
            .contains("does not match classified state"),
        "{error}"
    );
    let deserialized: PlanFile = serde_json::from_value(wire).unwrap();

    assert_eq!(deserialized.version, PlanFile::CURRENT_VERSION);
    assert_eq!(deserialized.carina_version, "0.1.0");
    assert_eq!(
        deserialized.source_path,
        carina_core::paths::PersistedPath::new("example.crn").unwrap()
    );
    assert_eq!(deserialized.state_lineage, Some("test-lineage".to_string()));
    assert_eq!(deserialized.state_serial, Some(1));
    assert_eq!(deserialized.provider_configs.as_provider_configs().len(), 1);
    assert_eq!(
        deserialized.provider_configs.as_provider_configs()[0].name,
        "aws"
    );
    let carina_state::BackendConfigurationSource::Declared(backend) =
        deserialized.backend_config.selection_source()
    else {
        panic!("saved S3 backend must retain its declared origin")
    };
    assert_eq!(backend.backend_type, "s3");
    assert_eq!(deserialized.plan.effects().len(), 3);
    assert_eq!(deserialized.sorted_resources.len(), 1);
    assert_eq!(deserialized.unresolved_resources.len(), 1);
    assert_eq!(
        deserialized.sorted_resources[0].module_source,
        Some(SavedModuleSource::Module {
            name: "web_tier".to_string(),
            instance: "web".to_string(),
            scope_key: None,
            scope_description: None,
        }),
        "a decoded plan must keep module metadata attached to its saved resource",
    );
    let carina_core::effect::UnresolvedSavedEffect::Create(resource) =
        &deserialized.plan.effects()[0]
    else {
        panic!("fixture effect must remain a create");
    };
    assert_eq!(
        resource.as_resource().module_source,
        Some(SavedModuleSource::Module {
            name: "web_tier".to_string(),
            instance: "web".to_string(),
            scope_key: None,
            scope_description: None,
        }),
        "a decoded plan effect must retain its saved module-source type",
    );
    let carina_core::effect::UnresolvedSavedEffect::ReleaseListKeys {
        attribute,
        key_field,
        keys,
        ..
    } = &deserialized.plan.effects()[2]
    else {
        panic!("fixture release effect did not survive plan-file round-trip");
    };
    assert_eq!(attribute, "settings");
    assert_eq!(key_field.as_str(), "key");
    assert_eq!(keys[0].key(), "stickiness.enabled");
    let reserialized = serde_json::to_value(&deserialized).unwrap();
    assert_eq!(
        reserialized["plan"]["effects"][0]["Create"]["module_source"],
        saved_module_source
    );
    assert_eq!(
        reserialized["sorted_resources"][0]["module_source"],
        saved_module_source
    );
    assert_eq!(
        reserialized["unresolved_resources"][0]["module_source"],
        saved_module_source
    );
    assert_eq!(
        reserialized["data_sources"][0]["module_source"],
        saved_module_source
    );
    let reloaded = deserialized
        .decode_for_test()
        .reload_in_flight_from_locked_state(None)
        .expect("a plan without in-flight markers reloads");
    match reloaded.current_states() {
        [
            ReloadedCurrentStateEntry::Managed {
                id: loaded_absent_id,
                current: loaded_absent,
            },
            ReloadedCurrentStateEntry::Managed {
                id: loaded_present_id,
                current: loaded_present,
            },
            ReloadedCurrentStateEntry::Managed {
                id: loaded_missing_id,
                current: loaded_missing,
            },
        ] => {
            assert!(matches!(loaded_absent.as_ref(), Current::Absent(_absent)));
            let Current::Present(present) = loaded_present.as_ref() else {
                panic!("present fixture did not deserialize as Present");
            };
            assert!(matches!(
                loaded_missing.as_ref(),
                Current::MissingIdentifier(_missing)
            ));
            assert_eq!(loaded_absent_id, &absent_id);
            assert_eq!(loaded_present_id, &present_id);
            assert_eq!(present.identifier().as_str(), "present-provider-id");
            assert_eq!(loaded_missing_id, &missing_id);
        }
        entries => panic!("unexpected typed current-state entries: {entries:?}"),
    }
}

#[test]
#[ignore = "requires provider binary for schema-based prefix resolution"]
fn test_resolve_attr_prefixes_extracts_prefix_and_records_pending_name() {
    let mut resource = Resource::with_provider("awscc", "s3.Bucket", "test-bucket", None);
    resource.set_attr(
        "bucket_name_prefix".to_string(),
        Value::Concrete(ConcreteValue::String("my-app-".into())),
    );

    let mut resources = vec![resource];
    resolve_attr_prefixes(&mut resources).unwrap();

    // bucket_name_prefix should be removed
    assert!(!resources[0].attributes.contains_key("bucket_name_prefix"));

    assert!(matches!(resources[0].get_attr("bucket_name"),
        Some(Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(pending))))
            if pending.prefix() == "my-app-"));

    // prefixes map should have the entry
    assert_eq!(
        resources[0].prefixes.get("bucket_name"),
        Some(&"my-app-".to_string())
    );
}

#[test]
fn test_resolve_attr_prefixes_leaves_non_matching_prefix_alone() {
    // If base attr doesn't exist in schema, leave _prefix as-is
    let mut resource = Resource::with_provider("awscc", "s3.Bucket", "test-bucket", None);
    resource.set_attr(
        "nonexistent_attr_prefix".to_string(),
        Value::Concrete(ConcreteValue::String("some-value".into())),
    );

    let mut resources = vec![resource];
    resolve_attr_prefixes(&mut resources).unwrap();

    // nonexistent_attr_prefix should remain untouched
    assert!(
        resources[0]
            .attributes
            .contains_key("nonexistent_attr_prefix")
    );
    assert!(resources[0].prefixes.is_empty());
}

#[test]
#[ignore = "requires provider binary for schema-based prefix resolution"]
fn test_resolve_attr_prefixes_errors_when_both_prefix_and_attr_specified() {
    let mut resource = Resource::with_provider("awscc", "s3.Bucket", "test-bucket", None);
    resource.set_attr(
        "bucket_name_prefix".to_string(),
        Value::Concrete(ConcreteValue::String("my-app-".into())),
    );
    resource.set_attr(
        "bucket_name".to_string(),
        Value::Concrete(ConcreteValue::String("my-actual-bucket".into())),
    );

    let mut resources = vec![resource];
    let result = resolve_attr_prefixes(&mut resources);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("cannot specify both")
    );
}

#[test]
#[ignore = "requires provider binary for schema-based prefix resolution"]
fn test_resolve_attr_prefixes_errors_on_empty_prefix() {
    let mut resource = Resource::with_provider("awscc", "s3.Bucket", "test-bucket", None);
    resource.set_attr(
        "bucket_name_prefix".to_string(),
        Value::Concrete(ConcreteValue::String("".into())),
    );

    let mut resources = vec![resource];
    let result = resolve_attr_prefixes(&mut resources);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("cannot be empty"));
}

#[test]
#[ignore = "requires provider binary for schema-based name resolution"]
fn test_resolve_names_handles_block_name_before_prefix() {
    // resolve_names should first resolve block names, then resolve attr prefixes
    let mut resource = Resource::with_provider("awscc", "ec2.ipam", "test-ipam", None);
    resource.set_attr(
        "operating_region".to_string(),
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(
                vec![(
                    "region_name".to_string(),
                    Value::Concrete(ConcreteValue::String("us-east-1".into())),
                )]
                .into_iter()
                .collect(),
            ),
        )])),
    );

    let mut resources = vec![resource];
    resolve_names(&mut resources).unwrap();

    // operating_region should be renamed to operating_regions
    assert!(resources[0].attributes.contains_key("operating_regions"));
    assert!(!resources[0].attributes.contains_key("operating_region"));
}

#[test]
fn test_reconcile_prefixed_names_reuses_state_name_when_prefix_matches() {
    let mut resource = Resource::with_provider("awscc", "s3.Bucket", "test-bucket", None);
    resource
        .prefixes
        .insert("bucket_name".to_string(), "my-app-".to_string());
    resource.set_attr(
        "bucket_name".to_string(),
        serde_json::from_value(json!({"Unknown": {"PendingPrefixName": {"prefix": "my-app-"}}}))
            .expect("valid saved prefix intent"),
    );

    let mut state_file = StateFile::new();
    let mut rs = ResourceState::new("s3.Bucket", "test-bucket", "awscc");
    rs.set_persisted_attribute(
        "bucket_name".to_string(),
        serde_json::json!("my-app-existing1"),
    );
    rs.prefixes
        .insert("bucket_name".to_string(), "my-app-".to_string());
    state_file
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let mut resources = vec![resource];
    reconcile_prefixed_names(&mut resources, &Some(state_file));

    // Matching prefix provenance fixes the pending name to the existing value.
    carina_core::assert_differ_eq!(
        resources[0].get_attr("bucket_name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "my-app-existing1".into()
        )))
    );
}

#[test]
fn test_reconcile_prefixed_names_keeps_pending_when_prefix_changes() {
    let mut resource = Resource::with_provider("awscc", "s3.Bucket", "test-bucket", None);
    resource
        .prefixes
        .insert("bucket_name".to_string(), "new-prefix-".to_string());
    resource.set_attr(
        "bucket_name".to_string(),
        serde_json::from_value(
            json!({"Unknown": {"PendingPrefixName": {"prefix": "new-prefix-"}}}),
        )
        .expect("valid saved prefix intent"),
    );

    let mut state_file = StateFile::new();
    let mut rs = ResourceState::new("s3.Bucket", "test-bucket", "awscc");
    rs.set_persisted_attribute(
        "bucket_name".to_string(),
        serde_json::json!("old-prefix-existing1"),
    );
    rs.prefixes
        .insert("bucket_name".to_string(), "old-prefix-".to_string());
    state_file
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let mut resources = vec![resource];
    reconcile_prefixed_names(&mut resources, &Some(state_file));

    assert!(matches!(resources[0].get_attr("bucket_name"),
        Some(Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(pending))))
            if pending.prefix() == "new-prefix-"));
}

#[test]
fn test_reconcile_prefixed_names_keeps_pending_when_no_state() {
    let mut resource = Resource::with_provider("awscc", "s3.Bucket", "test-bucket", None);
    resource
        .prefixes
        .insert("bucket_name".to_string(), "my-app-".to_string());
    resource.set_attr(
        "bucket_name".to_string(),
        serde_json::from_value(json!({"Unknown": {"PendingPrefixName": {"prefix": "my-app-"}}}))
            .expect("valid saved prefix intent"),
    );

    let mut resources = vec![resource];
    reconcile_prefixed_names(&mut resources, &None);

    assert!(matches!(resources[0].get_attr("bucket_name"),
        Some(Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(pending))))
            if pending.prefix() == "my-app-"));
}

#[test]
fn test_detailed_exitcode_no_changes() {
    // An empty plan means no changes -- has_changes should be false
    let plan = Plan::new();
    let has_changes = plan.mutation_count() > 0;
    assert!(!has_changes);
}

#[test]
fn test_detailed_exitcode_with_changes() {
    // A plan with mutating effects means changes -- has_changes should be true
    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved(Resource::new("s3.Bucket", "test"))));
    let has_changes = plan.mutation_count() > 0;
    assert!(has_changes);
}

#[test]
fn test_detailed_exitcode_read_only_no_changes() {
    let mut plan = Plan::new();
    plan.add(Effect::Read {
        resource: resolved_data_source(DataSource::new("sts.caller_identity", "identity")),
    });
    let has_changes = plan.mutation_count() > 0;
    assert!(!has_changes);
}

#[test]
fn test_detailed_exitcode_wait_only_no_changes() {
    use std::time::Duration;

    use carina_core::wait::ManagedWaitTarget;
    use carina_core::wait::predicate::{AttrPath, WaitPredicate};

    let mut plan = Plan::new();
    plan.add(Effect::Wait {
        id: carina_core::resource::ResolvedResourceId::with_identity("__wait", "cert_issued"),
        target_id: ManagedWaitTarget::for_test(&resolved(Resource::new("acm.Certificate", "cert"))),
        until: WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<carina_core::wait::WaitRhs>(
                serde_json::json!({"String": "'ISSUED'"}),
            )
            .unwrap(),
        )
        .unwrap(),
        until_surface: "cert.status == ISSUED".to_string(),
        timeout: Duration::from_secs(60),
        interval: Duration::from_secs(5),
        explicit_dependencies: Default::default(),
    });

    let has_changes = plan.mutation_count() > 0;
    assert!(!has_changes);
}

fn make_awscc_provider(region_dsl: &str) -> ExpandedProviderConfig {
    let mut attrs = IndexMap::new();
    attrs.insert(
        "region".to_string(),
        Value::Concrete(ConcreteValue::String(region_dsl.to_string().into())),
    );
    ProviderConfig {
        name: "awscc".to_string(),
        attributes: (attrs).try_into().unwrap(),
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    }
}

#[test]
#[ignore = "requires provider binary for identity_attributes"]
fn test_anonymous_id_different_regions_produce_different_identifiers() {
    // Two anonymous ec2_vpc resources with same cidr_block but different provider regions
    let mut r1 = Resource::pending_with_provider("awscc", "ec2.Vpc", None);
    r1.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );

    let mut r2 = Resource::pending_with_provider("awscc", "ec2.Vpc", None);
    r2.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );

    // Use two different provider configs with different regions
    // Resources get identity from their provider, not from resource attributes
    let providers_east = vec![make_awscc_provider("awscc.Region.us_east_1")];
    let providers_west = vec![make_awscc_provider("awscc.Region.us_west_2")];

    let mut resources_east = vec![r1];
    compute_anonymous_identifiers(&mut resources_east, &providers_east).unwrap();

    let mut resources_west = vec![r2];
    compute_anonymous_identifiers(&mut resources_west, &providers_west).unwrap();

    // Both should have identifiers assigned
    assert!(
        !resources_east[0]
            .id
            .identity_str()
            .expect("resolved identity")
            .is_empty()
    );
    assert!(
        !resources_west[0]
            .id
            .identity_str()
            .expect("resolved identity")
            .is_empty()
    );
    // They must be different because providers have different regions
    assert_ne!(
        resources_east[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        resources_west[0]
            .id
            .identity_str()
            .expect("resolved identity")
    );
}

#[test]
#[ignore = "requires provider binary for identity_attributes"]
fn test_anonymous_id_same_region_same_create_only_collides() {
    // Two anonymous ec2_vpc resources with same cidr_block and same provider region -> collision
    let mut r1 = Resource::pending_with_provider("awscc", "ec2.Vpc", None);
    r1.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );

    let mut r2 = Resource::pending_with_provider("awscc", "ec2.Vpc", None);
    r2.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );

    let providers = vec![make_awscc_provider("awscc.Region.us_east_1")];
    let mut resources = vec![r1, r2];
    let result = compute_anonymous_identifiers(&mut resources, &providers);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("collision"));
}

#[test]
#[ignore = "requires provider binary for identity_attributes"]
fn test_anonymous_id_different_create_only_same_region_no_collision() {
    // Two anonymous ec2_vpc resources with different cidr_block in same provider region -> no collision
    let mut r1 = Resource::pending_with_provider("awscc", "ec2.Vpc", None);
    r1.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );

    let mut r2 = Resource::pending_with_provider("awscc", "ec2.Vpc", None);
    r2.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
    );

    let providers = vec![make_awscc_provider("awscc.Region.us_east_1")];
    let mut resources = vec![r1, r2];
    compute_anonymous_identifiers(&mut resources, &providers).unwrap();

    assert!(
        !resources[0]
            .id
            .identity_str()
            .expect("resolved identity")
            .is_empty()
    );
    assert!(
        !resources[1]
            .id
            .identity_str()
            .expect("resolved identity")
            .is_empty()
    );
    assert_ne!(
        resources[0].id.identity_str().expect("resolved identity"),
        resources[1].id.identity_str().expect("resolved identity")
    );
}

#[test]
fn test_anonymous_id_named_resources_are_skipped() {
    // Named resources should not be processed by compute_anonymous_identifiers
    let mut r1 = Resource::with_provider("awscc", "ec2.Vpc", "my_vpc", None);
    r1.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );

    let providers = vec![make_awscc_provider("awscc.Region.us_east_1")];
    let mut resources = vec![r1];
    compute_anonymous_identifiers(&mut resources, &providers).unwrap();

    // Name should remain unchanged
    assert_eq!(
        resources[0].id.identity_str().expect("resolved identity"),
        "my_vpc"
    );
}

#[test]
fn test_find_state_bucket_resource_matching_type() {
    let mut parsed = ParsedFile::default();
    parsed.resources = vec![
        Resource::with_provider("aws", "s3.Bucket", "my-bucket", None).with_attribute(
            "bucket",
            Value::Concrete(ConcreteValue::String("my-bucket".into())),
        ),
    ];

    // Matching resource type
    assert!(
        parsed
            .find_resource_by_attr("s3.Bucket", "bucket", "my-bucket")
            .is_some()
    );

    // Non-matching resource type
    assert!(
        parsed
            .find_resource_by_attr("gcs.bucket", "bucket", "my-bucket")
            .is_none()
    );

    // Non-matching bucket name
    assert!(
        parsed
            .find_resource_by_attr("s3.Bucket", "bucket", "other-bucket")
            .is_none()
    );
}

#[test]
#[ignore = "requires provider binary for resource type validation"]
fn validate_data_source_without_read_keyword_errors() {
    let resource = Resource::with_provider("aws", "sts.caller_identity", "identity", None);
    // read_only defaults to false, simulating missing `read` keyword
    let result = validate_resources(&[resource]);
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("data source"),
        "Error should mention 'data source': {}",
        err
    );
    assert!(
        err.contains("read"),
        "Error should mention 'read' keyword: {}",
        err
    );
}

// carina#3181: the former `validate_data_source_with_read_keyword_passes`
// test is obsolete — `validate_resources` takes `&[Resource]`, so a
// data source cannot be passed into the managed-resource validation path
// at all (the typestate split enforces this).

#[test]
#[ignore = "requires provider binary for resource type validation"]
fn validate_regular_resource_without_read_keyword_passes() {
    let resource = Resource::with_provider("aws", "s3.Bucket", "my-bucket", None)
        .with_attribute(
            "bucket",
            Value::Concrete(ConcreteValue::String("my-bucket".into())),
        )
        .with_attribute(
            "region",
            Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
        );
    let result = validate_resources(&[resource]);
    assert!(
        result.is_ok(),
        "Regular resource without read should pass: {:?}",
        result
    );
}

// carina#3181: the former `destroy_plan_excludes_data_sources` test is
// obsolete. The destroy path operates on `&[Resource]`, and data
// sources are a distinct typestate (`DataSource`) — they can no longer
// be mixed into the destroy candidate list, so "data sources are
// excluded from destroy" is enforced by the type system rather than a
// runtime `is_data_source()` filter.

/// Simulate the full plan-verify cycle for an anonymous S3 bucket with prefix.
///
/// This test reproduces the bug from issue #535 where after a successful apply,
/// running plan again shows the resource as needing to be created because the
/// anonymous resource identifier changes between runs.
#[test]
#[ignore = "requires provider binary for schema-based prefix resolution"]
fn test_plan_verify_idempotency_anonymous_resource_with_prefix() {
    // --- First run (apply) ---
    // 1. Parse: anonymous resource with bucket_name_prefix
    let mut resource_run1 = Resource::pending_with_provider("awscc", "s3.Bucket", None);
    resource_run1.set_attr(
        "bucket_name_prefix".to_string(),
        Value::Concrete(ConcreteValue::String("my-app-".into())),
    );

    let providers = vec![make_awscc_provider("awscc.Region.ap_northeast_1")];

    // 2. resolve_names (resolve_attr_prefixes)
    let mut resources_run1 = vec![resource_run1];
    resolve_names(&mut resources_run1).unwrap();

    // Verify prefix was resolved
    assert!(
        resources_run1[0].prefixes.contains_key("bucket_name"),
        "bucket_name should be in prefixes"
    );
    let run1_bucket_name = match resources_run1[0].get_attr("bucket_name") {
        Some(Value::Concrete(ConcreteValue::String(s))) => s.clone(),
        _ => panic!("bucket_name should be a string"),
    };
    assert!(
        run1_bucket_name.expose_plaintext().starts_with("my-app-"),
        "bucket_name should start with prefix"
    );

    // 3. compute_anonymous_identifiers
    compute_anonymous_identifiers(&mut resources_run1, &providers).unwrap();
    let run1_name = resources_run1[0]
        .id
        .identity_str()
        .unwrap_or("")
        .to_string();
    assert!(
        !run1_name.is_empty(),
        "Anonymous identifier should be assigned"
    );

    // 4. Simulate state after apply
    let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
        resources_run1[0].id.clone(),
        vec![(
            "bucket_name".to_string(),
            Value::Concrete(ConcreteValue::String(run1_bucket_name.clone())),
        )]
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>(),
    )
    .with_identifier("my-app-abcd1234");

    let resource_state = ResourceState::from_provider_state_for_resource_and_schema(
        &resolved(resources_run1[0].clone()),
        &applied_state,
        None,
        None,
        RowBasis::Applied(&AcceptedRequest::from_create_permit_for_test(
            &carina_core::test_utils::prepared_write::create_permit(&resources_run1[0]),
        )),
        None,
        &carina_core::differ::exact_comparison_context_for_tests(),
    )
    .unwrap();

    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(resource_state)
        .expect("test state setup must be valid");

    // --- Second run (plan-verify) ---
    // 1. Parse again: same anonymous resource with bucket_name_prefix
    let mut resource_run2 = Resource::pending_with_provider("awscc", "s3.Bucket", None);
    resource_run2.set_attr(
        "bucket_name_prefix".to_string(),
        Value::Concrete(ConcreteValue::String("my-app-".into())),
    );

    // 2. resolve_names (resolve_attr_prefixes) - generates NEW random suffix
    let mut resources_run2 = vec![resource_run2];
    resolve_names(&mut resources_run2).unwrap();

    // The random suffix is different on each run (highly probable with 8 hex chars)

    // 3. compute_anonymous_identifiers - should produce SAME identifier
    compute_anonymous_identifiers(&mut resources_run2, &providers).unwrap();
    let run2_name = resources_run2[0]
        .id
        .identity_str()
        .unwrap_or("")
        .to_string();

    assert_eq!(
        run1_name, run2_name,
        "Anonymous identifier should be stable across runs (prefix-based hash)"
    );

    // 4. reconcile_prefixed_names - should restore original bucket_name from state
    reconcile_prefixed_names(&mut resources_run2, &Some(state_file.clone()));

    let reconciled_bucket_name = match resources_run2[0].get_attr("bucket_name") {
        Some(Value::Concrete(ConcreteValue::String(s))) => s.clone(),
        _ => panic!("bucket_name should be a string after reconciliation"),
    };
    assert_eq!(
        reconciled_bucket_name, run1_bucket_name,
        "Prefix reconciliation should restore original bucket_name from state"
    );

    // 5. The typed state loader should find the resource identifier.
    let identifier = match state_file.build_state_for_resource(&resources_run2[0].id) {
        carina_core::resource::Current::Present(present) => {
            Some(present.identifier().as_str().to_owned())
        }
        carina_core::resource::Current::Absent(_state) => None,
        carina_core::resource::Current::MissingIdentifier(_state) => None,
        carina_core::resource::Current::CreateInFlight(_pending) => None,
        carina_core::resource::Current::CreateOutcomeUnknown(_unknown) => None,
    };
    assert_eq!(
        identifier,
        Some("my-app-abcd1234".to_string()),
        "Should find identifier in state for plan-verify (issue #535)"
    );
}

/// Simulate plan-verify for an anonymous IAM role with role_name_prefix and path.
/// This matches the exact failure case from issue #535.
#[test]
#[ignore = "requires provider binary for schema-based prefix resolution"]
fn test_plan_verify_idempotency_iam_role_with_prefix_and_path() {
    let providers = vec![make_awscc_provider("awscc.Region.ap_northeast_1")];

    // --- First run ---
    let mut resource_run1 = Resource::pending_with_provider("awscc", "iam.role", None);
    resource_run1.set_attr(
        "role_name_prefix".to_string(),
        Value::Concrete(ConcreteValue::String("carina-acc-test-".into())),
    );
    resource_run1.set_attr(
        "path".to_string(),
        Value::Concrete(ConcreteValue::String("/carina/acceptance-test/".into())),
    );
    resource_run1.set_attr(
        "assume_role_policy_document".to_string(),
        Value::Concrete(ConcreteValue::Map(
            vec![(
                "version".to_string(),
                Value::Concrete(ConcreteValue::String("2012-10-17".into())),
            )]
            .into_iter()
            .collect(),
        )),
    );

    let mut resources_run1 = vec![resource_run1];
    resolve_names(&mut resources_run1).unwrap();
    compute_anonymous_identifiers(&mut resources_run1, &providers).unwrap();
    let run1_name = resources_run1[0]
        .id
        .identity_str()
        .unwrap_or("")
        .to_string();

    // Simulate state after apply
    let run1_role_name = match resources_run1[0].get_attr("role_name") {
        Some(Value::Concrete(ConcreteValue::String(s))) => s.clone(),
        _ => panic!("role_name should be set after prefix resolution"),
    };
    let applied_state = State::<carina_core::resource::NoPlaceholder>::existing(
        resources_run1[0].id.clone(),
        vec![
            (
                "role_name".to_string(),
                Value::Concrete(ConcreteValue::String(run1_role_name.clone())),
            ),
            (
                "path".to_string(),
                Value::Concrete(ConcreteValue::String("/carina/acceptance-test/".into())),
            ),
        ]
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>(),
    )
    .with_identifier(run1_role_name.expose_plaintext());

    let resource_state = ResourceState::from_provider_state_for_resource_and_schema(
        &resolved(resources_run1[0].clone()),
        &applied_state,
        None,
        None,
        RowBasis::Applied(&AcceptedRequest::from_create_permit_for_test(
            &carina_core::test_utils::prepared_write::create_permit(&resources_run1[0]),
        )),
        None,
        &carina_core::differ::exact_comparison_context_for_tests(),
    )
    .unwrap();
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(resource_state)
        .expect("test state setup must be valid");

    // --- Second run ---
    let mut resource_run2 = Resource::pending_with_provider("awscc", "iam.role", None);
    resource_run2.set_attr(
        "role_name_prefix".to_string(),
        Value::Concrete(ConcreteValue::String("carina-acc-test-".into())),
    );
    resource_run2.set_attr(
        "path".to_string(),
        Value::Concrete(ConcreteValue::String("/carina/acceptance-test/".into())),
    );
    resource_run2.set_attr(
        "assume_role_policy_document".to_string(),
        Value::Concrete(ConcreteValue::Map(
            vec![(
                "version".to_string(),
                Value::Concrete(ConcreteValue::String("2012-10-17".into())),
            )]
            .into_iter()
            .collect(),
        )),
    );

    let mut resources_run2 = vec![resource_run2];
    resolve_names(&mut resources_run2).unwrap();
    compute_anonymous_identifiers(&mut resources_run2, &providers).unwrap();
    let run2_name = resources_run2[0]
        .id
        .identity_str()
        .unwrap_or("")
        .to_string();

    assert_eq!(
        run1_name, run2_name,
        "IAM role anonymous identifier should be stable across runs"
    );

    reconcile_prefixed_names(&mut resources_run2, &Some(state_file.clone()));

    let identifier = match state_file.build_state_for_resource(&resources_run2[0].id) {
        carina_core::resource::Current::Present(present) => {
            Some(present.identifier().as_str().to_owned())
        }
        carina_core::resource::Current::Absent(_state) => None,
        carina_core::resource::Current::MissingIdentifier(_state) => None,
        carina_core::resource::Current::CreateInFlight(_pending) => None,
        carina_core::resource::Current::CreateOutcomeUnknown(_unknown) => None,
    };
    assert!(
        identifier.is_some(),
        "Should find IAM role identifier in state for plan-verify (issue #535)"
    );
}

#[tokio::test]
async fn detect_drift_errors_when_resource_missing_from_planned_states() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let resource = Resource::with_provider("aws", "s3.Bucket", "my-bucket", None);
    let id = resource.id.clone();

    // Provider returns a non-existing state (identifier is None since no planned state)
    let provider = TestProvider::with_read_state(
        &id,
        "",
        State::<carina_core::resource::NoPlaceholder>::not_found(id.clone()),
    );
    let provider = std::sync::Arc::new(provider);

    // planned_states is empty - resource is missing
    let planned_states = Vec::new();

    let result = detect_drift_for_test(
        color_mode,
        &[resource],
        &planned_states,
        &MovedOrigins::from_plan(&Plan::new()),
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        None,
        &carina_core::schema::SchemaRegistry::new(),
        ApplyTarget::Project(std::path::Path::new(".")),
    )
    .await;

    assert!(
        result.is_err(),
        "Should return error when resource is missing from planned states"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("missing from planned states"),
        "Error message should mention missing planned states, got: {}",
        err
    );
}

#[tokio::test]
async fn detect_drift_returns_none_when_no_drift() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let resource = Resource::with_provider("aws", "s3.Bucket", "my-bucket", None);
    let id = resource.id.clone();
    let identifier = "my-bucket";

    let state = State::<carina_core::resource::NoPlaceholder>::existing(
        id.clone(),
        HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("my-bucket".into())),
        )]),
    )
    .with_identifier(identifier);

    let provider = TestProvider::with_read_state(&id, identifier, state.clone());

    let provider = std::sync::Arc::new(provider);
    let planned_states = vec![ReloadedCurrentStateEntry::managed(id.clone(), state)];

    let result = detect_drift_for_test(
        color_mode,
        &[resource],
        &planned_states,
        &MovedOrigins::from_plan(&Plan::new()),
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        None,
        &carina_core::schema::SchemaRegistry::new(),
        ApplyTarget::Project(std::path::Path::new(".")),
    )
    .await
    .expect("drift check succeeds");

    assert!(result.drift_messages().is_none(), "Should detect no drift");
}

#[tokio::test]
async fn detect_drift_treats_empty_non_marker_struct_and_absent_as_equal() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let resource = Resource::with_provider("mock", "test.Resource", "main", None);
    let id = resource.id.clone();
    let identifier = "provider-id";
    let empty_config = Value::Concrete(ConcreteValue::Map(IndexMap::new()));
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        (PatternResourceSchema::new("test.Resource").attribute(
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
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    for (planned_attributes, actual_attributes) in [
        (
            HashMap::from([("config".to_string(), empty_config.clone())]),
            HashMap::new(),
        ),
        (
            HashMap::new(),
            HashMap::from([("config".to_string(), empty_config.clone())]),
        ),
    ] {
        let planned =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), planned_attributes)
                .with_identifier(identifier);
        let actual =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), actual_attributes)
                .with_identifier(identifier);
        let provider = TestProvider::with_read_state(&id, identifier, actual);
        let provider = std::sync::Arc::new(provider);
        let planned_states = vec![ReloadedCurrentStateEntry::managed(id.clone(), planned)];

        let result = detect_drift_for_test(
            color_mode,
            std::slice::from_ref(&resource),
            &planned_states,
            &MovedOrigins::from_plan(&Plan::new()),
            &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
            None,
            &schemas,
            ApplyTarget::Project(std::path::Path::new(".")),
        )
        .await
        .expect("drift check succeeds");

        assert_eq!(result.drift_messages(), None);
    }
}

#[tokio::test]
async fn detect_drift_ignores_top_level_attribute_added_after_plan() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let ignored_comment: ParsedIgnorePath = serde_json::from_value(serde_json::json!({
        "segments": [{ "kind": "attribute", "value": "comment" }]
    }))
    .expect("valid ignored comment path");
    let mut resource = Resource::with_provider("mock", "test.Resource", "main", None)
        .with_attribute(
            "comment",
            Value::Concrete(ConcreteValue::String("configured".into())),
        );
    resource.directives.ignore_changes = vec![ignored_comment];
    let id = resource.id.clone();
    let identifier = "provider-id";
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.Resource")
            .attribute(
                PatternAttributeSchema::optional("comment", PatternAttributeType::string()).build(),
            )
            .validate()
            .expect("ignore_changes fixture schema must be valid"),
    );
    let planned =
        State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
            .with_identifier(identifier);
    let actual = State::<carina_core::resource::NoPlaceholder>::existing(
        id.clone(),
        HashMap::from([(
            "comment".to_string(),
            Value::Concrete(ConcreteValue::String("added-after-plan".into())),
        )]),
    )
    .with_identifier(identifier);
    let provider = TestProvider::with_read_state(&id, identifier, actual);
    let provider = std::sync::Arc::new(provider);

    let result = detect_drift_for_test(
        color_mode,
        &[resource],
        &[ReloadedCurrentStateEntry::managed(id, planned)],
        &MovedOrigins::from_plan(&Plan::new()),
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        None,
        &schemas,
        ApplyTarget::Project(std::path::Path::new(".")),
    )
    .await
    .expect("ignored added attribute drift check succeeds");

    assert_eq!(result.drift_messages(), None);
}

#[tokio::test]
async fn detect_drift_accepts_reference_form_equivalent_name_and_local_arn() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::provider::{ProviderRouter, ReferenceScope};
    use carina_core::schema::{
        ReferenceForm, ReferenceForms, ReferenceTemplate, TypeIdentity, ValidatedConfigSchema,
        ValidatedProviderSchemaWitness,
    };

    let identity = TypeIdentity::new(Some("aws"), ["lambda", "Function"], "Name");
    let schema = PatternResourceSchema::new("lambda.Permission").attribute(
        PatternAttributeSchema::optional(
            "function_name",
            PatternAttributeType::refined_string(Some(identity.clone()), None, None, None),
        )
        .build(),
    );
    let forms = ReferenceForms::from([(
        identity,
        ReferenceForm::Template {
            long: ReferenceTemplate::new(
                "arn:{partition}:lambda:{region}:{account}:function:{name}",
            )
            .expect("valid reference template"),
        },
    )]);
    let witness = ValidatedProviderSchemaWitness::new(
        vec![schema.validate().expect("valid schema")],
        ValidatedConfigSchema::default(),
        forms,
        Vec::new(),
    )
    .expect("valid provider schema witness");
    let mut schemas = SchemaRegistry::new();
    schemas
        .insert_provider_witness("aws", &witness)
        .expect("fixture owner has one validated witness");

    let resource = Resource::with_provider("aws", "lambda.Permission", "invoke", None);
    let id = resource.id.clone();
    let identifier = "permission-id";
    let planned = State::<carina_core::resource::NoPlaceholder>::existing(
        id.clone(),
        HashMap::from([(
            "function_name".to_string(),
            Value::Concrete(ConcreteValue::String("processor".into())),
        )]),
    )
    .with_identifier(identifier);
    let actual = State::<carina_core::resource::NoPlaceholder>::existing(
        id.clone(),
        HashMap::from([(
            "function_name".to_string(),
            Value::Concrete(ConcreteValue::String(
                "arn:aws:lambda:us-east-1:123456789012:function:processor".into(),
            )),
        )]),
    )
    .with_identifier(identifier);
    let mut provider = ProviderRouter::new();
    provider.add_provider(
        "aws".to_string(),
        crate::provider_text_fixtures::initialized_with_scope(
            Box::new(TestProvider::with_read_state(&id, identifier, actual)),
            ReferenceScope::available("aws", "us-east-1", "123456789012")
                .expect("fixture scope is valid"),
        ),
    );

    let result = crate::commands::apply::detect_drift(
        color_mode,
        &[resolved_inner(resource)],
        &Plan::new(),
        &[ReloadedCurrentStateEntry::managed(
            id.clone(),
            planned.clone(),
        )],
        &carina_state::PreparedRows::from_snapshots(
            [(
                carina_core::resource::ResolvedResourceId::new(id),
                Current::from_state(planned),
            )],
            &carina_state::ResolvedRemovedClaims::resolve(&[], None),
        )
        .refreshable,
        &MovedOrigins::from_plan(&Plan::new()),
        &provider,
        &provider,
        None,
        &crate::test_support::observation_authority_for_test(None),
        &schemas,
        ApplyTarget::Project(std::path::Path::new(".")),
    )
    .await
    .expect("reference-equivalent drift check succeeds");

    assert_eq!(result.drift_messages(), None);
}

#[tokio::test]
async fn detect_drift_restores_legacy_unlisted_write_only_secret_from_state_file() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let secret = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String("secret-value".into()),
        )),
    ));
    let persisted_secret = PersistedValue::encode_desired_value(&secret, None)
        .expect("secret is persistable")
        .as_json()
        .clone();
    let resource = Resource::with_provider("mock", "test.resource", "r1", None)
        .with_attribute("name", Value::Concrete(ConcreteValue::String("r1".into())))
        .with_attribute("password", secret);
    let id = resource.id.clone();
    let identifier = "provider-id";
    let row = ResourceState::try_applied("test.resource", "r1", "mock", identifier)
        .expect("fixture identifier is non-empty")
        .with_attribute("name", json!("r1"))
        .with_attribute("password", persisted_secret);
    assert!(
        row.write_only_attributes().is_empty(),
        "fixture must model a legacy-shaped row without write-only metadata"
    );
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(row)
        .expect("fixture row should be valid");
    let planned = match state_file.build_state_for_resource(&id) {
        Current::Present(present) => present.into_parts().0,
        other => panic!("fixture must load as present, got {other:?}"),
    };
    let provider = TestProvider::with_read_state(
        &id,
        identifier,
        State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("r1".into())),
            )]),
        )
        .with_identifier(identifier),
    );
    let provider = std::sync::Arc::new(provider);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        (PatternResourceSchema::new("test.resource")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional("password", PatternAttributeType::string())
                    .write_only()
                    .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let result = detect_drift_for_test(
        color_mode,
        &[resource],
        &[ReloadedCurrentStateEntry::managed(id.clone(), planned)],
        &MovedOrigins::from_plan(&Plan::new()),
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        Some(&state_file),
        &schemas,
        ApplyTarget::Project(std::path::Path::new(".")),
    )
    .await
    .expect("drift check succeeds");

    assert_eq!(result.drift_messages(), None);
}

#[tokio::test]
async fn detect_drift_uses_identifier_carried_by_present_current() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let resource = Resource::with_provider("aws", "s3.Bucket", "my-bucket", None);
    let id = resource.id.clone();
    let identifier =
        AppliedIdentifier::new("typed-provider-id").expect("fixture identifier is non-empty");
    let planned =
        State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new());
    let actual =
        State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
            .with_identifier("typed-provider-id");
    let provider = TestProvider::with_read_state(&id, "typed-provider-id", actual);
    let provider = std::sync::Arc::new(provider);
    let planned_states = vec![ReloadedCurrentStateEntry::managed_current(
        id.clone(),
        carina_core::resource::fixture_present_current(planned, identifier),
    )];

    let result = detect_drift_for_test(
        color_mode,
        &[resource],
        &planned_states,
        &MovedOrigins::from_plan(&Plan::new()),
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        None,
        &carina_core::schema::SchemaRegistry::new(),
        ApplyTarget::Project(std::path::Path::new(".")),
    )
    .await
    .expect("typed present identifier must drive the provider read");

    assert!(result.drift_messages().is_none());
}

#[tokio::test]
async fn detect_drift_returns_messages_when_drift_detected() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let resource = Resource::with_provider("aws", "s3.Bucket", "my-bucket", None);
    let id = resource.id.clone();
    let identifier = "my-bucket";

    let planned = State::<carina_core::resource::NoPlaceholder>::existing(
        id.clone(),
        HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("my-bucket".into())),
        )]),
    )
    .with_identifier(identifier);

    // Actual state has different attribute value
    let actual = State::<carina_core::resource::NoPlaceholder>::existing(
        id.clone(),
        HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("changed-bucket".into())),
        )]),
    )
    .with_identifier(identifier);

    let provider = TestProvider::with_read_state(&id, identifier, actual);

    let provider = std::sync::Arc::new(provider);
    let planned_states = vec![ReloadedCurrentStateEntry::managed(id.clone(), planned)];

    let result = detect_drift_for_test(
        color_mode,
        &[resource],
        &planned_states,
        &MovedOrigins::from_plan(&Plan::new()),
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        None,
        &carina_core::schema::SchemaRegistry::new(),
        ApplyTarget::Project(std::path::Path::new(".")),
    )
    .await
    .expect("drift check succeeds");

    assert!(result.drift_messages().is_some(), "Should detect drift");
    let msgs = result.drift_messages().unwrap();
    assert!(!msgs.is_empty(), "Should have drift messages");
}

/// Test that resources tracked in the state file but removed from the .crn config
/// produce a Delete effect in the plan.  This is the regression test for issue #844.
#[test]
fn orphaned_state_resource_produces_delete_effect() {
    use carina_core::differ::create_plan_for_test as create_plan;
    use std::collections::HashSet;

    // State file has two resources: "keep-bucket" and "removed-bucket"
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(
            ResourceState::try_applied("s3.Bucket", "keep-bucket", "aws", "keep-bucket")
                .expect("fixture identifier is non-empty")
                .with_attribute("bucket", json!("keep-bucket")),
        )
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(
            ResourceState::try_applied("s3.Bucket", "removed-bucket", "aws", "removed-bucket")
                .expect("fixture identifier is non-empty")
                .with_attribute("bucket", json!("removed-bucket")),
        )
        .expect("test state setup must be valid");

    // Config only has "keep-bucket" -- "removed-bucket" was deleted from .crn
    let desired = vec![
        Resource::with_provider("aws", "s3.Bucket", "keep-bucket", None).with_attribute(
            "bucket",
            Value::Concrete(ConcreteValue::String("keep-bucket".into())),
        ),
    ];

    let desired_ids: HashSet<ResourceId> = desired.iter().map(|r| r.id.clone()).collect();

    // Build managed current state from desired resources (simulates the provider read loop)
    let mut current_states: HashMap<ResourceId, State> = HashMap::new();
    for resource in &desired {
        current_states.insert(
            resource.id.clone(),
            State::<carina_core::resource::NoPlaceholder>::existing(
                resource.id.clone(),
                HashMap::from([(
                    "bucket".to_string(),
                    Value::Concrete(ConcreteValue::String("keep-bucket".into())),
                )]),
            )
            .with_identifier("keep-bucket"),
        );
    }

    // Orphans remain in their typed collection rather than being duplicated
    // into the desired-resource current-state map.
    let orphans = state_file.build_orphans(&desired_ids).into_plan_orphans();

    let directives_map = state_file.build_directives();
    let saved_attrs = state_file.build_saved_attrs().lift(&SchemaRegistry::new());
    let prev_explicit = state_file.build_explicit();

    let plan = create_plan(
        &ResolvedResource::collect_resolved(desired.clone()).unwrap(),
        &[],
        &carina_core::provider::ProviderRouter::new(),
        carina_core::differ::PlanPriorStates::new(
            &crate::plan_input_current_from_states::<
                carina_core::resource::UnexpandedDependencyFields,
            >(
                current_states.clone(),
                &carina_core::schema::SchemaRegistry::new(),
                &[],
            ),
            &orphans,
        ),
        &directives_map,
        &SchemaRegistry::new(),
        &saved_attrs,
        &prev_explicit,
        &[],
    )
    .expect("test provider hints should succeed");

    // The plan should contain a Delete effect for "removed-bucket"
    let delete_effects: Vec<_> = plan
        .effects()
        .iter()
        .filter(|e| matches!(e, Effect::Delete { .. }))
        .collect();

    assert_eq!(
        delete_effects.len(),
        1,
        "Should have exactly one Delete effect for the orphaned resource, got: {:?}",
        plan.effects()
    );

    match &delete_effects[0] {
        Effect::Delete { id, identifier, .. } => {
            assert_eq!(id.identity_str(), "removed-bucket");
            assert_eq!(identifier.as_str(), "removed-bucket");
        }
        _ => unreachable!(),
    }

    // The plan should NOT have any effects for "keep-bucket" (it's unchanged)
    let non_delete_effects: Vec<_> = plan
        .effects()
        .iter()
        .filter(|e| !matches!(e, Effect::Delete { .. }))
        .collect();
    assert!(
        non_delete_effects.is_empty(),
        "Should have no non-Delete effects for unchanged resource, got: {:?}",
        non_delete_effects
    );
}

/// A mock StateBackend that fails on write_state and tracks release_lock calls
struct MockBackend {
    write_state_fails: bool,
    lock_released: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl StateBackend for MockBackend {
    fn cleanup_budget(&self) -> carina_core::shutdown::CleanupBudget {
        carina_core::shutdown::CleanupBudget::TWO_SECOND
    }

    async fn read_state(&self) -> carina_state::BackendResult<Option<StateFile>> {
        Ok(Some(StateFile::new()))
    }
    async fn read_state_bytes(
        &self,
    ) -> carina_state::BackendResult<Option<carina_state::RawState>> {
        carina_state::RawState::from_state(&StateFile::new(), "mock backend state").map(Some)
    }
    async fn write_state(
        &self,
        _state: &StateFile,
        _section: &carina_core::shutdown::CleanupSection,
    ) -> carina_state::BackendResult<()> {
        if self.write_state_fails {
            Err(BackendError::Io("simulated write failure".to_string()))
        } else {
            Ok(())
        }
    }
    async fn acquire_lock(
        &self,
        operation: &str,
        section: carina_core::shutdown::CleanupSection,
    ) -> carina_state::BackendResult<carina_state::HeldLock> {
        Ok(carina_state::HeldLock::for_test_with_section(
            LockInfo::for_test(operation),
            section,
        ))
    }
    async fn release_lock(
        &self,
        _lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<()> {
        self.lock_released.store(true, Ordering::SeqCst);
        Ok(())
    }
    async fn renew_lock(
        &self,
        lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<carina_state::HeldLock> {
        Ok(lock.renewed_for_test())
    }
    async fn write_state_locked(
        &self,
        state: &carina_state::StateFile,
        _lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<()> {
        self.write_state(state, &carina_core::shutdown::testing::cleanup_section())
            .await
    }
    async fn force_unlock(&self, _lock_id: &str) -> carina_state::BackendResult<()> {
        Ok(())
    }
    async fn storage_readiness(
        &self,
    ) -> carina_state::BackendResult<carina_state::StorageReadiness> {
        Ok(carina_state::StorageReadiness::Ready)
    }
}

#[tokio::test]
async fn lock_released_on_write_state_failure() {
    let color_mode = crate::output_style::ColorMode::Plain;
    // Simulate the caller pattern: finalize_apply + always release lock
    let lock_released = Arc::new(AtomicBool::new(false));
    let backend = MockBackend {
        write_state_fails: true,
        lock_released: lock_released.clone(),
    };
    let state_lock = StateLock::Held(carina_state::HeldLock::for_test("apply"));
    let crate::commands::shared::lock_heartbeat::StateLockMode::Held(lock) =
        state_lock.as_ref().mode()
    else {
        panic!("test lock must be held");
    };

    let result = ApplyResult::empty();

    // This mirrors the pattern used in run_apply_locked / run_apply_from_plan_locked:
    // call finalize_apply (which may fail), then always release lock in the caller.
    let op_result = finalize_apply(
        color_mode,
        FinalizeApplyInput {
            result: &result,
            state_base: crate::commands::shared::incremental_state_saver::FinalStateBase::for_test(
                Some(StateFile::new()),
            ),
            state_save_inputs: final_state_save_inputs(&[]),
            export_resolution_inputs: Some(ExportResolutionInputs {
                remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                    Default::default(),
                ),
                export_params: &checked_exports(&[]),
                data_source_values: &DataSourceValues::empty(),
                resources: &[],
                provider_context: &loaded_provider_context(),
            }),
            backend: &backend,
            lock: state_lock.as_ref(),
            wait_aliases: &[],
            pre_resolve_compositions: &[],
        },
        StatePersistence::Normal,
    )
    .await;

    // Caller always releases the lock
    let _release = backend.release_lock(lock).await;

    assert!(
        op_result.is_err(),
        "finalize_apply should fail on write error"
    );
    assert!(
        lock_released.load(Ordering::SeqCst),
        "Lock should be released even when write_state fails"
    );
}

/// A mock StateBackend that tracks which write method was called and whether
/// renew_lock was invoked.
struct LockTrackingBackend {
    renew_lock_called: Arc<AtomicBool>,
    write_state_called: Arc<AtomicBool>,
    write_state_locked_called: Arc<AtomicBool>,
}

impl LockTrackingBackend {
    fn new() -> Self {
        Self {
            renew_lock_called: Arc::new(AtomicBool::new(false)),
            write_state_called: Arc::new(AtomicBool::new(false)),
            write_state_locked_called: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait::async_trait]
impl StateBackend for LockTrackingBackend {
    fn cleanup_budget(&self) -> carina_core::shutdown::CleanupBudget {
        carina_core::shutdown::CleanupBudget::TWO_SECOND
    }

    async fn read_state(&self) -> carina_state::BackendResult<Option<StateFile>> {
        Ok(Some(StateFile::new()))
    }
    async fn read_state_bytes(
        &self,
    ) -> carina_state::BackendResult<Option<carina_state::RawState>> {
        carina_state::RawState::from_state(&StateFile::new(), "lock tracking test state").map(Some)
    }
    async fn write_state(
        &self,
        _state: &StateFile,
        _section: &carina_core::shutdown::CleanupSection,
    ) -> carina_state::BackendResult<()> {
        self.write_state_called.store(true, Ordering::SeqCst);
        Ok(())
    }
    async fn acquire_lock(
        &self,
        operation: &str,
        section: carina_core::shutdown::CleanupSection,
    ) -> carina_state::BackendResult<carina_state::HeldLock> {
        Ok(carina_state::HeldLock::for_test_with_section(
            LockInfo::for_test(operation),
            section,
        ))
    }
    async fn release_lock(
        &self,
        _lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<()> {
        Ok(())
    }
    async fn renew_lock(
        &self,
        lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<carina_state::HeldLock> {
        self.renew_lock_called.store(true, Ordering::SeqCst);
        Ok(lock.renewed_for_test())
    }
    async fn write_state_locked(
        &self,
        _state: &carina_state::StateFile,
        _lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<()> {
        self.write_state_locked_called.store(true, Ordering::SeqCst);
        Ok(())
    }
    async fn force_unlock(&self, _lock_id: &str) -> carina_state::BackendResult<()> {
        Ok(())
    }
    async fn storage_readiness(
        &self,
    ) -> carina_state::BackendResult<carina_state::StorageReadiness> {
        Ok(carina_state::StorageReadiness::Ready)
    }
}

#[tokio::test]
async fn save_state_locked_calls_renew_lock_and_write_state_locked() {
    let backend = LockTrackingBackend::new();
    let lock = carina_state::HeldLock::for_test("apply");
    let mut state = StateFile::new();

    let result = save_state_locked(&backend, &lock, &mut state).await;
    assert!(result.is_ok(), "save_state_locked should succeed");

    assert!(
        backend.renew_lock_called.load(Ordering::SeqCst),
        "save_state_locked must call renew_lock before writing"
    );
    assert!(
        backend.write_state_locked_called.load(Ordering::SeqCst),
        "save_state_locked must call write_state_locked, not write_state"
    );
    assert!(
        !backend.write_state_called.load(Ordering::SeqCst),
        "save_state_locked must NOT call write_state (the unguarded version)"
    );
}

#[tokio::test]
async fn finalize_apply_uses_write_state_locked() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let backend = LockTrackingBackend::new();
    let lock = carina_state::HeldLock::for_test("apply");

    let result = ApplyResult::empty();

    let op_result = finalize_apply(
        color_mode,
        FinalizeApplyInput {
            result: &result,
            state_base: crate::commands::shared::incremental_state_saver::FinalStateBase::for_test(
                Some(StateFile::new()),
            ),
            state_save_inputs: final_state_save_inputs(&[]),
            export_resolution_inputs: Some(ExportResolutionInputs {
                remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                    Default::default(),
                ),
                export_params: &checked_exports(&[]),
                data_source_values: &DataSourceValues::empty(),
                resources: &[],
                provider_context: &loaded_provider_context(),
            }),
            backend: &backend,
            lock: crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
            wait_aliases: &[],
            pre_resolve_compositions: &[],
        },
        StatePersistence::Normal,
    )
    .await;

    assert!(op_result.is_ok(), "finalize_apply should succeed");
    assert!(
        backend.write_state_locked_called.load(Ordering::SeqCst),
        "finalize_apply must use write_state_locked"
    );
    assert!(
        !backend.write_state_called.load(Ordering::SeqCst),
        "finalize_apply must NOT use write_state (the unguarded version)"
    );
}

/// A mock StateBackend that returns a pre-configured state and captures writes.
struct RefreshTestBackend {
    initial_state: Option<StateFile>,
    written_state: Mutex<Option<StateFile>>,
}

impl RefreshTestBackend {
    fn new(state: StateFile) -> Self {
        Self {
            initial_state: Some(state),
            written_state: Mutex::new(None),
        }
    }

    fn get_written_state(&self) -> Option<StateFile> {
        self.written_state.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl StateBackend for RefreshTestBackend {
    fn cleanup_budget(&self) -> carina_core::shutdown::CleanupBudget {
        carina_core::shutdown::CleanupBudget::TWO_SECOND
    }

    async fn read_state(&self) -> carina_state::BackendResult<Option<StateFile>> {
        Ok(self.initial_state.clone())
    }
    async fn read_state_bytes(
        &self,
    ) -> carina_state::BackendResult<Option<carina_state::RawState>> {
        self.initial_state
            .as_ref()
            .map(|state| carina_state::RawState::from_state(state, "refresh test state"))
            .transpose()
    }
    async fn write_state(
        &self,
        state: &StateFile,
        _section: &carina_core::shutdown::CleanupSection,
    ) -> carina_state::BackendResult<()> {
        *self.written_state.lock().unwrap() = Some(state.clone());
        Ok(())
    }
    async fn acquire_lock(
        &self,
        operation: &str,
        section: carina_core::shutdown::CleanupSection,
    ) -> carina_state::BackendResult<carina_state::HeldLock> {
        Ok(carina_state::HeldLock::for_test_with_section(
            LockInfo::for_test(operation),
            section,
        ))
    }
    async fn release_lock(
        &self,
        _lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<()> {
        Ok(())
    }
    async fn renew_lock(
        &self,
        lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<carina_state::HeldLock> {
        Ok(lock.renewed_for_test())
    }
    async fn write_state_locked(
        &self,
        state: &carina_state::StateFile,
        _lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<()> {
        self.write_state(state, &carina_core::shutdown::testing::cleanup_section())
            .await
    }
    async fn force_unlock(&self, _lock_id: &str) -> carina_state::BackendResult<()> {
        Ok(())
    }
    async fn storage_readiness(
        &self,
    ) -> carina_state::BackendResult<carina_state::StorageReadiness> {
        Ok(carina_state::StorageReadiness::Ready)
    }
}

/// Regression test for #879: state refresh should handle orphaned resources
/// (resources in state but removed from config).
#[tokio::test]
async fn state_refresh_removes_orphaned_resource_deleted_externally() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    // State has two resources: "keep" (in config) and "orphan" (not in config).
    // The fixture uses the built-in mock provider's registered managed type so
    // every refreshed row has an owner schema.
    let mut state = StateFile::new();
    state
        .upsert_resource(
            ResourceState::try_applied("test.resource", "keep", "mock", "keep")
                .expect("fixture identifier is non-empty")
                .with_attribute("name", json!("keep")),
        )
        .expect("test state setup must be valid");
    state
        .upsert_resource(
            ResourceState::try_applied("test.resource", "orphan", "mock", "orphan")
                .expect("fixture identifier is non-empty")
                .with_attribute("name", json!("orphan")),
        )
        .expect("test state setup must be valid");

    let backend = RefreshTestBackend::new(state);

    // Config only has "keep" -- "orphan" was removed from .crn.
    let parsed =
        crate::test_support::inferred_fixture("let keep = mock.test.resource { name = 'keep' }\n");

    // MockProvider returns not_found for both resources (simulates external deletion)
    let lock = carina_state::HeldLock::for_test("state-refresh");
    let providers = ProviderLoad::load(
        &user_dirs,
        &parsed.providers,
        &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
        &mut crate::commands::human_provider_notices(user_dirs.color_mode()),
    )
    .unwrap();
    let validated_config = providers
        .validate_evaluated_config(
            carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed),
            &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
            true,
            &[],
        )
        .unwrap();
    let result = run_state_refresh_locked(
        validated_config,
        &backend,
        crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
        &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        carina_core::shutdown::ShutdownToken::running(),
    )
    .await;
    assert!(result.is_ok(), "refresh should succeed: {:?}", result);

    // Verify the written state
    let written = backend
        .get_written_state()
        .expect("state should be written");

    // "orphan" should have been removed from state since it was deleted externally
    // and the refresh should have visited it
    assert!(
        written
            .find_resource("mock", "test.resource", "orphan")
            .is_none(),
        "Orphaned resource should be removed from state after refresh (issue #879)"
    );
}

#[tokio::test]
async fn state_refresh_locked_reconciles_deposed_generation_deleted_externally() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let mut state = StateFile::new();
    let mut row = ResourceState::new("s3.Bucket", "deposed-bucket", "");
    row.deposed.push(DeposedInstance::from_persisted_json(
        DeposedKey::new_unique(),
        "old-bucket".to_string(),
        None,
        HashMap::from([("bucket".to_string(), json!("old-bucket"))]),
        Default::default(),
    ));
    state
        .upsert_resource(row)
        .expect("test state setup must be valid");

    let backend = RefreshTestBackend::new(state);
    let parsed = carina_core::parser::InferredFile::default();
    let lock = carina_state::HeldLock::for_test("state-refresh");
    let providers = ProviderLoad::load(
        &user_dirs,
        &parsed.providers,
        &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
        &mut crate::commands::human_provider_notices(user_dirs.color_mode()),
    )
    .unwrap();
    let validated_config = providers
        .validate_evaluated_config(
            carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed),
            &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
            true,
            &[],
        )
        .unwrap();

    let result = run_state_refresh_locked(
        validated_config,
        &backend,
        crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
        &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        carina_core::shutdown::ShutdownToken::running(),
    )
    .await;
    assert!(result.is_ok(), "refresh should succeed: {:?}", result);

    let written = backend
        .get_written_state()
        .expect("state should be written");
    assert!(
        written
            .find_resource("", "s3.Bucket", "deposed-bucket")
            .is_none(),
        "shell row should be removed after deposed generation is reconciled as gone"
    );
}

#[tokio::test]
async fn state_refresh_locked_updates_alive_deposed_generation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mock_state_path = tmp.path().join("mock-provider-state.json");
    std::fs::write(
        &mock_state_path,
        serde_json::json!({
            "version": 3,
            "states": {"old-bucket": {
                "bucket": "old-bucket",
                "status": "alive"
            }}
        })
        .to_string(),
    )
    .expect("mock provider state");
    let runtime = crate::test_support::TestCommandRuntime::with_mock(
        carina_provider_mock::MockBehavior::default(),
        carina_provider_mock::MockScope::file(std::path::PathBuf::from(&mock_state_path)).unwrap(),
    );

    let mut state = StateFile::new();
    let mut row = ResourceState::new("s3.Bucket", "alive-deposed-bucket", "");
    row.deposed.push(DeposedInstance::from_persisted_json(
        DeposedKey::new_unique(),
        "old-bucket".to_string(),
        None,
        HashMap::from([
            ("bucket".to_string(), json!("old-bucket")),
            ("status".to_string(), json!("stale")),
        ]),
        Default::default(),
    ));
    state
        .upsert_resource(row)
        .expect("test state setup must be valid");

    let backend = RefreshTestBackend::new(state);
    let parsed = carina_core::parser::InferredFile::default();
    let lock = carina_state::HeldLock::for_test("state-refresh");
    let providers = ProviderLoad::load(
        &runtime,
        &parsed.providers,
        &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
        &mut crate::commands::human_provider_notices(runtime.color_mode()),
    )
    .unwrap();
    let validated_config = providers
        .validate_evaluated_config(
            carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed),
            &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
            true,
            &[],
        )
        .unwrap();

    let result = run_state_refresh_locked(
        validated_config,
        &backend,
        crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
        &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        carina_core::shutdown::ShutdownToken::running(),
    )
    .await;

    assert!(result.is_ok(), "refresh should succeed: {:?}", result);
    let written = backend
        .get_written_state()
        .expect("state should be written");
    let row = written
        .find_resource("", "s3.Bucket", "alive-deposed-bucket")
        .expect("shell row should remain while the deposed generation is alive");
    assert_eq!(row.deposed.len(), 1);
    carina_core::assert_differ_eq!(
        row.deposed[0].persisted_attributes().get("status"),
        carina_core::value::json_to_dsl_value(&json!("alive"))
            .unwrap()
            .map(|value| value.to_snapshot())
    );
}

/// Test that save_state_unlocked uses write_state (not write_state_locked) and
/// does NOT call renew_lock.
#[tokio::test]
async fn save_state_unlocked_uses_write_state_without_lock() {
    use crate::commands::apply::save_state_unlocked;

    let backend = LockTrackingBackend::new();
    let mut state = StateFile::new();
    let state_lock = StateLock::disabled_for_test();
    let crate::commands::shared::lock_heartbeat::StateLockMode::Disabled(disabled) =
        state_lock.as_ref().mode()
    else {
        unreachable!("test lock must be disabled");
    };

    let result = save_state_unlocked(&backend, disabled, &mut state).await;
    assert!(result.is_ok(), "save_state_unlocked should succeed");

    assert!(
        backend.write_state_called.load(Ordering::SeqCst),
        "save_state_unlocked must call write_state"
    );
    assert!(
        !backend.renew_lock_called.load(Ordering::SeqCst),
        "save_state_unlocked must NOT call renew_lock"
    );
    assert!(
        !backend.write_state_locked_called.load(Ordering::SeqCst),
        "save_state_unlocked must NOT call write_state_locked"
    );
}

/// Test that finalize_apply with lock=None uses write_state (unlocked path).
#[tokio::test]
async fn finalize_apply_without_lock_uses_write_state() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let backend = LockTrackingBackend::new();
    let state_lock = StateLock::disabled_for_test();

    let result = ApplyResult::empty();

    let op_result = finalize_apply(
        color_mode,
        FinalizeApplyInput {
            result: &result,
            state_base: crate::commands::shared::incremental_state_saver::FinalStateBase::for_test(
                Some(StateFile::new()),
            ),
            state_save_inputs: final_state_save_inputs(&[]),
            export_resolution_inputs: Some(ExportResolutionInputs {
                remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                    Default::default(),
                ),
                export_params: &checked_exports(&[]),
                data_source_values: &DataSourceValues::empty(),
                resources: &[],
                provider_context: &loaded_provider_context(),
            }),
            backend: &backend,
            lock: state_lock.as_ref(),
            wait_aliases: &[],
            pre_resolve_compositions: &[],
        },
        StatePersistence::Normal,
    )
    .await;

    assert!(op_result.is_ok(), "finalize_apply should succeed");
    assert!(
        backend.write_state_called.load(Ordering::SeqCst),
        "finalize_apply without lock must use write_state"
    );
    assert!(
        !backend.write_state_locked_called.load(Ordering::SeqCst),
        "finalize_apply without lock must NOT use write_state_locked"
    );
    assert!(
        !backend.renew_lock_called.load(Ordering::SeqCst),
        "finalize_apply without lock must NOT call renew_lock"
    );
}

#[tokio::test]
async fn finalize_apply_resolves_exports_from_execution_result_data_sources() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::parser::ExpandedInferredExportParam as InferredExportParam;
    use carina_core::resource::AccessPath;

    let captured = Arc::new(Mutex::new(None));
    let backend = CapturingBackend {
        captured: captured.clone(),
    };
    let lock = carina_state::HeldLock::for_test("apply");

    let data_source_id = ResourceId::with_provider_identity("mock", "test.lookup", "lookup", None);
    let mut data_source = DataSource::with_provider("mock", "test.lookup", "lookup", None);
    data_source.binding = Some(absolute_binding("lookup"));
    let data_sources = vec![data_source];
    let data_source_state = State::<carina_core::resource::NoPlaceholder>::existing(
        data_source_id.clone(),
        HashMap::from([(
            "answer".to_string(),
            Value::Concrete(ConcreteValue::String("from-execution-result".into())),
        )]),
    );
    let result = {
        let mut result = ApplyResult::empty();
        result.success_count = 1;
        result.data_source_states =
            HashMap::from([(data_source_id, data_source_state.to_snapshot())]);
        result
    };
    let export_params = vec![InferredExportParam::for_test(
        "answer".to_string(),
        fixture_unchecked_export_static_type(),
        Some(Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::new("lookup", "answer").resolve_root_for_test(),
        })),
    )];
    let data_source_values = DataSourceValues::from_data_sources(&data_sources, |data_source| {
        DataSourceValue::read((result.data_source_states[&data_source.id].clone()).to_snapshot())
    });

    let _ = finalize_apply(
        color_mode,
        FinalizeApplyInput {
            result: &result,
            state_base: crate::commands::shared::incremental_state_saver::FinalStateBase::for_test(
                Some(StateFile::new()),
            ),
            state_save_inputs: final_state_save_inputs(&[]),
            export_resolution_inputs: Some(ExportResolutionInputs {
                remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                    Default::default(),
                ),
                export_params: &checked_exports(&export_params),
                data_source_values: &data_source_values,
                resources: &[],
                provider_context: &loaded_provider_context(),
            }),
            backend: &backend,
            lock: crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
            wait_aliases: &[],
            pre_resolve_compositions: &[],
        },
        StatePersistence::Normal,
    )
    .await
    .expect("finalize apply must save data-source-derived exports");

    let written = captured.lock().unwrap();
    let state = written.as_ref().expect("state should be written");
    assert_eq!(
        state
            .exports
            .get("answer")
            .map(carina_core::value::PersistedExportValue::as_json),
        Some(&serde_json::json!("from-execution-result"))
    );
}

/// Test that WiringContext activates the built-in mock catalog when the
/// provider is declared but no factory was loaded.
#[test]
fn wiring_context_constructs_factories_and_schemas_once() {
    let parsed = carina_core::parser::parse_file(
        "provider mock {}\n",
        std::path::Path::new("providers.crn"),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let ctx = WiringContext::new_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![],
        &parsed.providers,
    );

    assert!(ctx.factories().is_empty());
    assert_eq!(ctx.configuration_factories().len(), 1);
    assert_eq!(ctx.configuration_factories()[0].name(), "mock");
    assert!(
        ctx.schemas().has_managed("mock", "test.resource")
            && ctx.schemas().has_managed("mock", "compute.Instance")
            && ctx.schemas().has_data_source("mock", "iam.Roles"),
        "built-in mock schemas must be registered for a declared mock provider without a factory"
    );
    assert!(ctx.known_providers().contains("mock"));

    // Calling schemas() again should return the same data (cached, not rebuilt)
    let schemas_a = ctx.schemas();
    let schemas_b = ctx.schemas();
    assert_eq!(
        schemas_a.len(),
        schemas_b.len(),
        "Schemas should be consistent across calls"
    );
}

#[test]
fn wiring_context_activates_builtin_mock_for_implicit_fallback() {
    let ctx =
        WiringContext::new_for_test(&crate::test_support::TestCommandRuntime::new(), vec![], &[]);

    assert!(ctx.known_providers().contains("mock"));
    assert!(ctx.schemas().has_managed("mock", "test.resource"));
    assert!(ctx.schemas().has_data_source("mock", "iam.Roles"));
}

/// Issue #931: orphaned resources that no longer exist in infrastructure should not
/// produce a Delete effect. The plan path now calls `provider.read()`
/// for each orphan returned by `build_orphans()` and skips those that no longer
/// exist.
///
/// This test simulates the fixed code path:
/// 1. State file has "removed-bucket" (orphaned — not in .crn config)
/// 2. The provider returns not-found for "removed-bucket" (deleted externally)
/// 3. The refresh loop skips it, so managed current state has no entry for it
/// 4. Expected: no Delete effect should be generated
#[test]
fn orphaned_resource_deleted_externally_should_not_produce_delete_effect() {
    use carina_core::differ::create_plan_for_test as create_plan;

    // State file tracks "removed-bucket" with an identifier (implies it existed in infra)
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(
            ResourceState::try_applied("s3.Bucket", "removed-bucket", "aws", "removed-bucket")
                .expect("fixture identifier is non-empty")
                .with_attribute("bucket", json!("removed-bucket")),
        )
        .expect("test state setup must be valid");

    // No desired resources — "removed-bucket" was removed from .crn
    let desired: Vec<Resource> = vec![];
    let desired_ids: HashSet<ResourceId> = desired.iter().map(|r| r.id.clone()).collect();

    let current_states: HashMap<ResourceId, State> = HashMap::new();

    // Simulate provider refresh replacing only the provider-observed state
    // inside each typed orphan.
    let orphans = state_file.build_orphans(&desired_ids);
    let orphans = orphans
        .into_iter()
        .map(|(id, orphan)| {
            // Simulate provider.read() returning not-found for this identifier.
            // In the real code the typed orphan supplies `AppliedIdentifier`
            // and the provider returns `ReadOutcome::NotFound`.
            let refreshed = State::<carina_core::resource::NoPlaceholder>::not_found(id.clone());
            (
                carina_core::resource::ResolvedResourceId::new(id),
                orphan.with_refreshed_state(refreshed.to_snapshot()),
            )
        })
        .collect::<carina_state::LoadedOrphans>()
        .into_plan_orphans();

    let directives_map = state_file.build_directives();
    let saved_attrs = state_file.build_saved_attrs().lift(&SchemaRegistry::new());
    let prev_explicit = state_file.build_explicit();

    let plan = create_plan(
        &ResolvedResource::collect_resolved(desired.clone()).unwrap(),
        &[],
        &carina_core::provider::ProviderRouter::new(),
        carina_core::differ::PlanPriorStates::new(
            &crate::plan_input_current_from_states::<
                carina_core::resource::UnexpandedDependencyFields,
            >(
                current_states.clone(),
                &carina_core::schema::SchemaRegistry::new(),
                &[],
            ),
            &orphans,
        ),
        &directives_map,
        &SchemaRegistry::new(),
        &saved_attrs,
        &prev_explicit,
        &[],
    )
    .expect("test provider hints should succeed");

    let delete_effects: Vec<_> = plan
        .effects()
        .iter()
        .filter(|e| matches!(e, Effect::Delete { .. }))
        .collect();

    assert_eq!(
        delete_effects.len(),
        0,
        "Issue #931: orphaned resource deleted externally should NOT produce a Delete effect. \
         Got delete effects: {:?}",
        delete_effects
    );
}

/// Issue #950: --refresh=false should use cached state from state file
/// instead of calling provider.read().
///
/// This test simulates the refresh=false code path:
/// 1. State file has "my-bucket" with known attributes
/// 2. With refresh=false, managed current state is built from the state file
/// 3. No provider.read() calls are made
#[test]
fn refresh_false_uses_cached_state_from_state_file() {
    use carina_core::differ::create_plan_for_test as create_plan;

    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(
            ResourceState::try_applied("s3.Bucket", "my-bucket", "awscc", "my-bucket-id")
                .expect("fixture identifier is non-empty")
                .with_attribute("bucket_name", json!("my-bucket"))
                .with_attribute("region", json!("ap-northeast-1")),
        )
        .expect("test state setup must be valid");

    let mut resource = Resource::with_provider("awscc", "s3.Bucket", "my-bucket", None);
    resource.set_attr(
        "bucket_name".to_string(),
        Value::Concrete(ConcreteValue::String("my-bucket".into())),
    );
    resource.set_attr(
        "region".to_string(),
        Value::Concrete(ConcreteValue::String("ap-northeast-1".into())),
    );

    let desired = vec![resource];

    // Simulate refresh=false: build managed current state from the state file.
    let mut current_states: HashMap<ResourceId, Current> = HashMap::new();
    for res in &desired {
        let current = state_file.build_state_for_resource(&res.id);
        current_states.insert(res.id.clone(), current);
    }

    // Verify state was loaded from state file
    let id = ResourceId::with_provider_identity("awscc", "s3.Bucket", "my-bucket", None);
    let cached_state = current_states.get(&id).unwrap();
    let cached_state = match cached_state {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::MissingIdentifier(state) => state.state(),
        Current::CreateInFlight(pending) => {
            panic!("fixture unexpectedly loaded an in-flight create: {pending:?}")
        }
        Current::CreateOutcomeUnknown(unknown) => {
            panic!("fixture unexpectedly loaded an unknown create outcome: {unknown:?}")
        }
    };
    assert!(cached_state.exists, "State should exist from state file");
    assert_eq!(
        cached_state.identifier,
        Some("my-bucket-id".to_string()),
        "Identifier should come from state file"
    );
    carina_core::assert_differ_eq!(
        cached_state.attributes.get("bucket_name"),
        Some(&Value::Concrete(ConcreteValue::String("my-bucket".into()))),
        "Attributes should come from state file"
    );

    let directives_map = state_file.build_directives();
    let saved_attrs = state_file.build_saved_attrs().lift(&SchemaRegistry::new());
    let prev_explicit = state_file.build_explicit();

    let plan = create_plan(
        &ResolvedResource::collect_resolved(desired.clone()).unwrap(),
        &[],
        &carina_core::provider::ProviderRouter::new(),
        carina_core::differ::PlanPriorStates::new(
            &carina_core::resource::into_plan_input_current_map::<
                carina_core::resource::ModuleSource,
                carina_core::resource::UnexpandedDependencyFields,
            >(
                current_states.clone(),
                &carina_core::schema::SchemaRegistry::new(),
                &[] as &[Resource],
            ),
            &carina_core::differ::Orphans::new(),
        ),
        &directives_map,
        &SchemaRegistry::new(),
        &saved_attrs,
        &prev_explicit,
        &[],
    )
    .expect("test provider hints should succeed");

    // No changes expected since desired matches cached state
    assert_eq!(
        plan.mutation_count(),
        0,
        "No changes expected when desired state matches cached state"
    );
}

/// Issue #950: --refresh=false with orphaned resources should use state file data
/// directly without calling provider.read().
#[test]
fn refresh_false_includes_orphaned_resources_from_state_file() {
    use carina_core::differ::create_plan_for_test as create_plan;

    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(
            ResourceState::try_applied(
                "s3.Bucket",
                "orphaned-bucket",
                "awscc",
                "orphaned-bucket-id",
            )
            .expect("fixture identifier is non-empty")
            .with_attribute("bucket_name", json!("orphaned-bucket")),
        )
        .expect("test state setup must be valid");

    // No desired resources — the bucket was removed from .crn
    let desired: Vec<Resource> = vec![];
    let desired_ids: HashSet<ResourceId> = desired.iter().map(|r| r.id.clone()).collect();

    let current_states: HashMap<ResourceId, State> = HashMap::new();

    // Simulate refresh=false: the typed orphan state is the cached state-file
    // value and is not duplicated into the managed-current map.
    let orphans = state_file.build_orphans(&desired_ids).into_plan_orphans();

    let directives_map = state_file.build_directives();
    let saved_attrs = state_file.build_saved_attrs().lift(&SchemaRegistry::new());
    let prev_explicit = state_file.build_explicit();

    let plan = create_plan(
        &ResolvedResource::collect_resolved(desired.clone()).unwrap(),
        &[],
        &carina_core::provider::ProviderRouter::new(),
        carina_core::differ::PlanPriorStates::new(
            &crate::plan_input_current_from_states::<
                carina_core::resource::UnexpandedDependencyFields,
            >(
                current_states.clone(),
                &carina_core::schema::SchemaRegistry::new(),
                &[],
            ),
            &orphans,
        ),
        &directives_map,
        &SchemaRegistry::new(),
        &saved_attrs,
        &prev_explicit,
        &[],
    )
    .expect("test provider hints should succeed");

    // With refresh=false, orphaned resources are assumed to still exist,
    // so a Delete effect should be generated
    let delete_effects: Vec<_> = plan
        .effects()
        .iter()
        .filter(|e| matches!(e, Effect::Delete { .. }))
        .collect();

    assert_eq!(
        delete_effects.len(),
        1,
        "Issue #950: orphaned resource with refresh=false should produce Delete effect"
    );
}

/// Issue #950: --refresh=false without a state file should treat all resources as new.
#[test]
fn refresh_false_without_state_file_treats_resources_as_new() {
    use carina_core::differ::create_plan_for_test as create_plan;

    let mut resource = Resource::with_provider("awscc", "s3.Bucket", "new-bucket", None);
    resource.set_attr(
        "bucket_name".to_string(),
        Value::Concrete(ConcreteValue::String("new-bucket".into())),
    );

    let desired = vec![resource];

    // Simulate refresh=false with no state file
    let mut current_states: HashMap<ResourceId, State> = HashMap::new();
    for res in &desired {
        current_states.insert(
            res.id.clone(),
            State::<carina_core::resource::NoPlaceholder>::not_found(res.id.clone()),
        );
    }

    let plan = create_plan(
        &ResolvedResource::collect_resolved(desired.clone()).unwrap(),
        &[],
        &carina_core::provider::ProviderRouter::new(),
        carina_core::differ::PlanPriorStates::new(
            &crate::plan_input_current_from_states(
                current_states.clone(),
                &carina_core::schema::SchemaRegistry::new(),
                &[] as &[Resource],
            ),
            &carina_core::differ::Orphans::new(),
        ),
        &HashMap::new(),
        &SchemaRegistry::new(),
        &crate::empty_lifted_saved_attrs(),
        &HashMap::new(),
        &[],
    )
    .expect("test provider hints should succeed");

    let create_effects: Vec<_> = plan
        .effects()
        .iter()
        .filter(|e| matches!(e, Effect::Create { .. }))
        .collect();

    assert_eq!(
        create_effects.len(),
        1,
        "Without state file, all resources should be created"
    );
}

#[test]
fn import_effect_preserves_resource_metadata_in_state() {
    // Regression test: the Effect::Import arm in build_state_after_apply used to
    // overwrite the ResourceState with a bare ResourceState::new(), stripping
    // directives, prefixes, desired_keys, binding, and dependency_bindings.

    let mut resource = Resource::with_provider("awscc", "ec2.Vpc", "my-vpc", None).with_attribute(
        "cidr_block",
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );
    resource.binding = Some(absolute_binding("my_vpc_binding"));
    resource.directives.force_delete = true;
    resource
        .prefixes
        .insert("vpc_name".to_string(), "prod-".to_string());

    let id = resource.id.clone();
    let identifier = "vpc-0abc123";

    // Simulate the imported state returned by the provider read
    let imported_state: State = State::<carina_core::resource::NoPlaceholder>::existing(
        id.clone(),
        HashMap::from([(
            "cidr_block".to_string(),
            Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
        )]),
    )
    .with_identifier(identifier);

    let mut applied_states = HashMap::new();
    applied_states.insert(id.clone(), Applied::Imported(imported_state.to_snapshot()));

    // Build a plan with an Import effect
    let mut plan = Plan::new();
    plan.add(Effect::Import {
        id: carina_core::resource::ResolvedResourceId::new(id.clone()),
        identifier: Value::Concrete(ConcreteValue::String(identifier.to_string().into())),
    });

    let saved = build_state_after_apply(
        ApplyStateSave {
            state_file: StateFile::new(),
            sorted_resources: &[resolved(resource)],
            runtime_synthesized_resources: &[],
            managed_current: &HashMap::new(),
            applied_states: &applied_states,
            plan: &crate::test_support::creation_fixture::checked(
                plan.clone(),
                &SchemaRegistry::new(),
            ),
            successfully_deleted: &HashSet::new(),
            failed_refreshes: &HashSet::new(),
            schemas: &SchemaRegistry::new(),
        },
        None,
    )
    .unwrap();

    let saved_resource = saved.find_resource("awscc", "ec2.Vpc", "my-vpc").unwrap();

    // Metadata must survive the import
    assert!(
        saved_resource.directives.force_delete,
        "directives.force_delete should be preserved after import"
    );
    assert_eq!(
        saved_resource.prefixes.get("vpc_name"),
        Some(&"prod-".to_string()),
        "prefixes should be preserved after import"
    );
    let carina_core::explicit::ExplicitFields::Struct {
        children: explicit_children,
    } = &saved_resource
        .stored_explicit_for_test()
        .authored_for_assertion()
    else {
        panic!(
            "saved_resource.explicit must be Struct, got: {:?}",
            saved_resource
                .stored_explicit_for_test()
                .authored_for_assertion()
        );
    };
    assert!(
        explicit_children.contains_key("cidr_block"),
        "explicit children should be preserved after import"
    );
    assert_eq!(
        saved_resource.binding,
        Some(absolute_binding("my_vpc_binding")),
        "binding should be preserved after import"
    );
    assert_eq!(
        saved_resource.identifier().map(|value| value.as_str()),
        Some("vpc-0abc123"),
        "identifier should be preserved after import"
    );
}

#[test]
fn build_state_after_apply_persists_write_only_attributes() {
    // Set up a resource with a write-only attribute (ipv4_netmask_length)
    let mut resource = Resource::with_provider("awscc", "ec2.Vpc", "my-vpc", None);
    resource.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
    );
    resource.set_attr(
        "ipv4_netmask_length".to_string(),
        Value::Concrete(ConcreteValue::Int(16)),
    );

    let id = resource.id.clone();

    // Provider returns state WITHOUT the write-only attribute (API doesn't return it)
    let applied_states = HashMap::from([(
        id.clone(),
        complete_create(
            State {
                id: id.clone(),
                identifier: Some("vpc-123".to_string()),
                attributes: std::collections::BTreeMap::from([(
                    "cidr_block".to_string(),
                    Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
                )]),
                exists: true,
                dependency_bindings: Default::default(),
                partial_read: None,
            },
            &resource,
        ),
    )]);

    // Build schema with write-only attribute.
    // Schema keys include the provider prefix (e.g., "awscc.ec2.Vpc").
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "awscc",
        (PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "ipv4_netmask_length",
                    PatternAttributeType::int(),
                )
                .write_only()
                .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let saved = build_state_after_apply(
        ApplyStateSave {
            state_file: StateFile::new(),
            sorted_resources: &[resolved(resource)],
            runtime_synthesized_resources: &[],
            managed_current: &HashMap::new(),
            applied_states: &applied_states,
            plan: &Plan::new(),
            successfully_deleted: &HashSet::new(),
            failed_refreshes: &HashSet::new(),
            schemas: &schemas,
        },
        None,
    )
    .unwrap();

    let saved_resource = saved.find_resource("awscc", "ec2.Vpc", "my-vpc").unwrap();

    // The write-only attribute should be persisted from the desired resource
    carina_core::assert_differ_eq!(
        saved_resource
            .persisted_attributes()
            .expect("saved resource has applied attributes")
            .get("ipv4_netmask_length"),
        carina_core::value::json_to_dsl_value(&json!(16))
            .unwrap()
            .map(|value| value.to_snapshot()),
        "write-only attribute should be persisted in state"
    );
    assert_eq!(
        saved_resource.write_only_attributes(),
        ["ipv4_netmask_length"],
        "write-only attribute names should be recorded"
    );

    // The regular attribute should also be there
    carina_core::assert_differ_eq!(
        saved_resource
            .persisted_attributes()
            .expect("saved resource has applied attributes")
            .get("cidr_block"),
        carina_core::value::json_to_dsl_value(&json!("10.0.0.0/16"))
            .unwrap()
            .map(|value| value.to_snapshot())
    );
}

#[test]
fn write_only_canonical_enum_state_roundtrip_converges_without_diff() {
    use carina_core::differ::create_plan_for_test as create_plan;
    use carina_core::resource::EnumValueResolver;
    use carina_core::schema::TypeIdentity;

    let domain_type = PatternAttributeType::enum_(
        TypeIdentity::new(Some("aws"), ["ec2", "Eip"], "Domain"),
        Some(vec!["vpc".to_string(), "standard".to_string()]),
        Vec::new(),
        None,
        None,
    );
    let compiled = carina_core::schema::ValidatedConfigSchema::validate(
        std::collections::BTreeMap::from([("value".to_string(), domain_type.clone())]),
    )
    .unwrap();
    let domain = EnumValueResolver::new(&compiled.parts()["value"])
        .resolve_state_text("vpc")
        .unwrap();
    let mut resource = Resource::with_provider("aws", "ec2.Eip", "main", None);
    resource.set_attr(
        "domain".to_string(),
        Value::Concrete(ConcreteValue::CanonicalEnum(domain)),
    );
    let id = resource.id.clone();
    let applied_states = HashMap::from([(
        id.clone(),
        complete_create(
            State::<carina_core::resource::NoPlaceholder>::existing(
                id,
                HashMap::from([(
                    "allocation_id".to_string(),
                    Value::Concrete(ConcreteValue::String("eipalloc-123".into())),
                )]),
            ),
            &resource,
        ),
    )]);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "aws",
        (PatternResourceSchema::new("ec2.Eip")
            .attribute(
                PatternAttributeSchema::optional("allocation_id", PatternAttributeType::string())
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("domain", domain_type)
                    .write_only()
                    .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let saved = build_state_after_apply(
        ApplyStateSave {
            state_file: StateFile::new(),
            sorted_resources: &[resolved(resource.clone())],
            runtime_synthesized_resources: &[],
            managed_current: &HashMap::new(),
            applied_states: &applied_states,
            plan: &Plan::new(),
            successfully_deleted: &HashSet::new(),
            failed_refreshes: &HashSet::new(),
            schemas: &schemas,
        },
        None,
    )
    .unwrap();
    let reloaded = PostApplyStates::from_current_and_state(
        &HashMap::new(),
        &DataSourceValues::empty(),
        &saved,
    );

    let resources = [resource];
    let plan = create_plan(
        &ResolvedResource::collect_resolved(resources.iter().cloned()).unwrap(),
        &[],
        &carina_core::provider::ProviderRouter::new(),
        carina_core::differ::PlanPriorStates::new(
            &carina_core::resource::into_plan_input_current_map(
                reloaded.managed_current().clone(),
                &schemas,
                &resources,
            ),
            &carina_core::differ::Orphans::new(),
        ),
        &HashMap::new(),
        &schemas,
        &crate::empty_lifted_saved_attrs(),
        &HashMap::new(),
        &[],
    )
    .expect("test provider hints should succeed");
    assert!(
        plan.effects().is_empty(),
        "typed enum state JSON must reload as CanonicalEnum, got effects: {:?}",
        plan.effects()
    );
}

#[test]
fn build_state_after_apply_write_only_detects_value_change() {
    // Simulate: user changed ipv4_netmask_length from 16 to 24
    let mut resource = Resource::with_provider("awscc", "ec2.Vpc", "my-vpc", None);
    resource.set_attr(
        "cidr_block".to_string(),
        Value::Concrete(ConcreteValue::String("10.0.0.0/24".into())),
    );
    resource.set_attr(
        "ipv4_netmask_length".to_string(),
        Value::Concrete(ConcreteValue::Int(24)),
    );

    let id = resource.id.clone();

    // Provider returns updated state (after apply) without write-only attribute
    let applied_states = HashMap::from([(
        id.clone(),
        complete_update(
            carina_core::resource::SnapshotState::existing(
                resource.id.clone(),
                std::collections::BTreeMap::new(),
            ),
            State {
                id: id.clone(),
                identifier: Some("vpc-123".to_string()),
                attributes: std::collections::BTreeMap::from([(
                    "cidr_block".to_string(),
                    Value::Concrete(ConcreteValue::String("10.0.0.0/24".into())),
                )]),
                exists: true,
                dependency_bindings: Default::default(),
                partial_read: None,
            },
            &["cidr_block", "ipv4_netmask_length"],
            &resource,
        ),
    )]);

    // Previous state had old write-only value
    let mut existing_state = StateFile::new();
    let mut old_rs = ResourceState::try_applied("ec2.Vpc", "my-vpc", "awscc", "vpc-123")
        .expect("fixture identifier is non-empty")
        .with_attribute("cidr_block".to_string(), json!("10.0.0.0/16"))
        .with_attribute("ipv4_netmask_length".to_string(), json!(16));
    old_rs = crate::fixture_resource_state_metadata(
        old_rs,
        Some(vec!["ipv4_netmask_length".to_string()]),
        None,
    );
    existing_state
        .upsert_resource(old_rs)
        .expect("test state setup must be valid");

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "awscc",
        (PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "ipv4_netmask_length",
                    PatternAttributeType::int(),
                )
                .write_only()
                .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let saved = build_state_after_apply(
        ApplyStateSave {
            state_file: existing_state,
            sorted_resources: &[resolved(resource)],
            runtime_synthesized_resources: &[],
            managed_current: &HashMap::new(),
            applied_states: &applied_states,
            plan: &Plan::new(),
            successfully_deleted: &HashSet::new(),
            failed_refreshes: &HashSet::new(),
            schemas: &schemas,
        },
        None,
    )
    .unwrap();

    let saved_resource = saved.find_resource("awscc", "ec2.Vpc", "my-vpc").unwrap();

    // The write-only attribute should have the NEW value (24, not 16)
    carina_core::assert_differ_eq!(
        saved_resource
            .persisted_attributes()
            .expect("saved resource has applied attributes")
            .get("ipv4_netmask_length"),
        carina_core::value::json_to_dsl_value(&json!(24))
            .unwrap()
            .map(|value| value.to_snapshot()),
        "write-only attribute should reflect the updated desired value"
    );
}

#[test]
fn plan_file_serialization_redacts_secrets() {
    use carina_core::value::redact_secrets_in_resource;

    // Build a plan with secrets in resources, states, and effects
    let secret_password = Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(Value::Concrete(
            ConcreteValue::String("super-secret-pw".into()),
        )),
    ));

    let resource_with_secret = Resource::with_provider("awscc", "rds.db_instance", "my-db", None)
        .with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("my-db".into())),
        )
        .with_attribute("master_password", secret_password.clone());

    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved(resource_with_secret.clone())));

    let mut state_attrs = HashMap::new();
    state_attrs.insert(
        "name".to_string(),
        Value::Concrete(ConcreteValue::String("my-db".into())),
    );
    state_attrs.insert("master_password".to_string(), secret_password.clone());

    let state_with_secret = State::<carina_core::resource::NoPlaceholder>::existing(
        ResourceId::with_provider_identity("awscc", "rds.db_instance", "my-db", None),
        state_attrs,
    );

    // Redact before building PlanFile (same as production code does)
    let plan_file = record_test_plan(
        PlanFileContents {
            version: PlanFile::CURRENT_VERSION,
            carina_version: "0.1.0".to_string(),
            timestamp: "2025-01-01T00:00:00Z".to_string(),
            source_path: carina_core::paths::PersistedPath::new("example.crn").unwrap(),
            source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
            state_lineage: None,
            state_serial: None,
            provider_configs: saved_provider_configs(vec![provider_config_for_evidence_test(
                "awscc",
            )]),
            backend_config: crate::commands::plan::SavedBackendConfig::default(),
            plan: crate::test_support::creation_fixture::recorded_snapshot(&plan),
            sorted_resources: vec![
                redact_secrets_in_resource(&resolved_inner(resource_with_secret.clone())).unwrap(),
            ],
            sorted_value_destroy_dependencies: vec![Default::default()],
            sorted_explicit_destroy_dependencies: vec![Default::default()],
            unresolved_resources: vec![redact_secrets_in_resource(&resource_with_secret).unwrap()]
                .into_iter()
                .map(|resource| resource.into_value_snapshot())
                .collect(),
            compositions: vec![],
            data_sources: vec![],
            data_source_origins: vec![],
            data_source_values: vec![],
            current_states: vec![CurrentStateEntry::managed(
                ResourceId::with_provider_identity("awscc", "rds.db_instance", "my-db", None),
                crate::test_support::protected_observation(&state_with_secret.to_snapshot())
                    .snapshot()
                    .unwrap(),
            )],
            upstream_snapshot: Default::default(),
            upstream_sources: Vec::new(),
            wait_bindings: vec![],
        },
        &["awscc"],
    );

    let json = serde_json::to_string_pretty(&plan_file).unwrap();

    // The plaintext secret must never appear in the serialized output
    assert!(
        !json.contains("super-secret-pw"),
        "Plan file JSON must not contain plaintext secret value.\nJSON:\n{}",
        json
    );
    assert!(
        !json.contains("\"Int\": 42"),
        "Plan file JSON must not contain a secret arithmetic operand.\nJSON:\n{}",
        json
    );

    // The hash is carried only by the dedicated placeholder, never by an
    // ordinary string that could cross the provider boundary.
    assert!(
        json.contains("RedactedSecret") && json.contains("\"hash\""),
        "Plan file JSON should contain a typed secret placeholder.\nJSON:\n{}",
        json
    );

    // Non-secret values should still be present
    assert!(json.contains("my-db"));
}

#[test]
fn plan_file_serialization_rejects_pending_resource_identity() {
    let plan_file = record_test_plan(
        PlanFileContents {
            version: PlanFile::CURRENT_VERSION,
            carina_version: "test".to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            source_path: carina_core::paths::PersistedPath::new("main.crn").unwrap(),
            source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
            state_lineage: None,
            state_serial: None,
            provider_configs: saved_provider_configs(vec![provider_config_for_evidence_test(
                "mock",
            )]),
            backend_config: crate::commands::plan::SavedBackendConfig::default(),
            plan: carina_core::plan::SnapshotPlan::default(),
            sorted_resources: (vec![
                Resource::pending_with_provider("mock", "test.resource", None)
                    .into_resolved_dependency_phase_for_test(),
            ])
            .into_iter()
            .map(|value| value.to_snapshot())
            .collect(),
            sorted_value_destroy_dependencies: vec![Default::default()],
            sorted_explicit_destroy_dependencies: vec![Default::default()],
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: Vec::new(),
            data_source_origins: Vec::new(),
            data_source_values: Vec::new(),
            current_states: Vec::new(),
            upstream_snapshot: Default::default(),
            upstream_sources: Vec::new(),
            wait_bindings: Vec::new(),
        },
        &["mock"],
    );

    let error = serde_json::to_string(&plan_file)
        .expect_err("a saved plan must never persist a pending resource identity");
    assert!(
        error
            .to_string()
            .contains("pending resource identity cannot be serialized")
    );
}

#[test]
fn plan_file_validation_rejects_missing_resource_identity() {
    let plan_file = record_test_plan(
        PlanFileContents {
            version: PlanFile::CURRENT_VERSION,
            carina_version: "test".to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            source_path: carina_core::paths::PersistedPath::new("main.crn").unwrap(),
            source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
            state_lineage: None,
            state_serial: None,
            provider_configs: saved_provider_configs(vec![provider_config_for_evidence_test(
                "mock",
            )]),
            backend_config: crate::commands::plan::SavedBackendConfig::default(),
            plan: carina_core::plan::SnapshotPlan::default(),
            sorted_resources: (vec![resolved_inner(Resource::with_provider(
                "mock",
                "test.resource",
                "alpha",
                None,
            ))])
            .into_iter()
            .map(|value| value.to_snapshot())
            .collect(),
            sorted_value_destroy_dependencies: vec![Default::default()],
            sorted_explicit_destroy_dependencies: vec![Default::default()],
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: Vec::new(),
            data_source_origins: Vec::new(),
            data_source_values: Vec::new(),
            current_states: Vec::new(),
            upstream_snapshot: Default::default(),
            upstream_sources: Vec::new(),
            wait_bindings: Vec::new(),
        },
        &["mock"],
    );
    let mut json = serde_json::to_value(plan_file).unwrap();
    json["sorted_resources"][0]["id"]
        .as_object_mut()
        .unwrap()
        .remove("identity");

    let decoded: PlanFile = serde_json::from_value(json).unwrap();
    let error = decoded
        .validate_resource_identities()
        .expect_err("a saved plan must reject a missing resource identity");
    assert!(error.contains("sorted_resources[0]"), "got: {error}");
}

fn bound_deferred_template() -> carina_core::parser::DeferredForExpression {
    let parsed = carina_core::parser::parse_file(
        "let upstream = upstream_state { source = '../upstream' }\n\
         let children = for value in upstream.values {\n\
           mock.test.resource { name = value }\n\
         }\n",
        std::path::Path::new("main.crn"),
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("bound deferred loop parses");
    let parsed = parsed
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("bound deferred loop must contain only loop slots");
    let template = parsed.deferred_for_expressions()[0].clone();
    assert!(matches!(
        template.target(),
        carina_core::parser::DeferredForTarget::Bound(_)
    ));
    template
}

fn plan_file_with_deferred_effect(effect: Effect) -> PlanFile {
    let mut plan = Plan::new();
    plan.add(effect);
    record_test_plan(
        PlanFileContents {
            version: PlanFile::CURRENT_VERSION,
            carina_version: "test".to_string(),
            timestamp: "2026-10-30T00:00:00Z".to_string(),
            source_path: carina_core::paths::PersistedPath::new("main.crn").unwrap(),
            source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
            state_lineage: None,
            state_serial: None,
            provider_configs: saved_provider_configs(vec![provider_config_for_evidence_test(
                "mock",
            )]),
            backend_config: crate::commands::plan::SavedBackendConfig::default(),
            plan: plan.to_snapshot(),
            sorted_resources: Vec::new(),
            sorted_value_destroy_dependencies: Vec::new(),
            sorted_explicit_destroy_dependencies: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: Vec::new(),
            data_source_origins: Vec::new(),
            data_source_values: Vec::new(),
            current_states: Vec::new(),
            upstream_snapshot: Default::default(),
            upstream_sources: Vec::new(),
            wait_bindings: Vec::new(),
        },
        &["mock"],
    )
}

fn plan_file_with_bound_deferred_template() -> PlanFile {
    plan_file_with_deferred_effect(Effect::DeferredCreate(crate::test_support::compiled_loop(
        Box::new(bound_deferred_template()),
    )))
}

fn plan_file_with_bound_deferred_replace_template() -> PlanFile {
    let delete = DeferredReplaceDelete {
        generation: carina_core::effect::EffectGeneration::Current,
        previous_attributes: Default::default(),
        id: carina_core::resource::ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "children[0]",
            None,
        ),
        identifier: AppliedIdentifier::new("provider-id").expect("fixture identifier is non-empty"),
        directives: Directives::default(),
        binding: Some(absolute_binding("children[0]")),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    };
    plan_file_with_deferred_effect(Effect::DeferredReplace(Box::new(
        crate::test_support::compiled_replace(
            NonEmptyDeletes::try_new(vec![delete]).expect("fixture has one delete"),
            Box::new(bound_deferred_template()),
        ),
    )))
}

#[test]
fn plan_file_validation_accepts_matching_bound_deferred_template_identity() {
    plan_file_with_bound_deferred_template()
        .validate_resource_identities()
        .expect("the template address derived from the bound target must be valid");
}

#[test]
fn plan_file_managed_row_predicate_accepts_deferred_members() {
    let plan = plan_file_with_bound_deferred_template();
    for identity in [
        "children[0]",
        "children[12]",
        "children.prod",
        "children['prod-east']",
    ] {
        let id = carina_core::resource::ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            identity,
            None,
        );
        assert!(plan.is_managed_row(&id), "deferred member {id} is managed");
    }
    for (provider, resource_type, identity, instance) in [
        ("mock", "__wait", "children[0]", None),
        ("mock", "__composition", "children[0]", None),
        ("other", "test.resource", "children[0]", None),
        ("mock", "test.lookup", "children[0]", None),
        (
            "mock",
            "test.resource",
            "children[0]",
            Some("other".to_string()),
        ),
        ("mock", "test.resource", "children[?]", None),
        ("mock", "test.resource", "children", None),
        ("mock", "test.resource", "children_suffix[0]", None),
        ("mock", "test.resource", "children[0].nested", None),
    ] {
        let id = carina_core::resource::ResolvedResourceId::with_provider_identity(
            provider,
            resource_type,
            identity,
            instance,
        );
        assert!(!plan.is_managed_row(&id), "{id} is not a managed member");
    }
}

#[test]
fn plan_file_managed_row_predicate_rejects_data_source_with_legacy_state_entry() {
    let source = DataSource::with_provider("mock", "test.lookup", "lookup", None);
    let id = carina_core::resource::ResolvedResourceId::new(source.id.clone());
    let mut contents = plan_file_contents_with_unchanged_managed_wait_target();
    contents.current_states.push(CurrentStateEntry::managed(
        source.id.clone(),
        State::<carina_core::resource::NoPlaceholder>::not_found(source.id.clone()),
    ));
    contents.data_sources.push(source.into_value_snapshot());
    let plan = record_test_plan(contents, &["mock"]);

    assert!(
        !plan.is_managed_row(&id),
        "a legacy data-source state entry cannot mint managed dependency ownership",
    );
}

#[test]
fn plan_file_load_rejects_deferred_top_level_resource_type_mismatch() {
    let mut json = serde_json::to_value(plan_file_with_bound_deferred_template())
        .expect("serialize bound deferred template");
    json["plan"]["effects"][0]["DeferredCreate"]["template"]["resource_type"] = json!("other.x");
    let error = serde_json::from_value::<PlanFile>(json)
        .expect_err("display resource type must match the executable template")
        .to_string();
    assert!(
        error.contains("Invalid saved plan") && error.contains("resource_type"),
        "unexpected validation error: {error}",
    );
}

#[test]
fn plan_file_load_rejects_deferred_top_level_attributes() {
    let mut json = serde_json::to_value(plan_file_with_bound_deferred_template())
        .expect("serialize bound deferred template");
    json["plan"]["effects"][0]["DeferredCreate"]["template"]["attributes"] = json!([]);
    let error = serde_json::from_value::<PlanFile>(json)
        .expect_err("attributes must live only in the executable template resource")
        .to_string();
    assert!(error.contains("unknown field `attributes`"), "{error}");
}

#[test]
fn plan_file_load_rejects_indexed_bound_deferred_target() {
    let mut json = serde_json::to_value(plan_file_with_bound_deferred_template())
        .expect("serialize bound deferred template");
    json["plan"]["effects"][0]["DeferredCreate"]["template"]["target"]["binding"] =
        json!("children[0]");
    let error = serde_json::from_value::<PlanFile>(json)
        .expect_err("a deferred target cannot bind an already indexed address")
        .to_string();
    assert!(error.contains("cannot end in an index"), "{error}");
}

#[test]
fn plan_file_load_rejects_unknown_bound_deferred_target_field() {
    let mut json = serde_json::to_value(plan_file_with_bound_deferred_template())
        .expect("serialize bound deferred template");
    json["plan"]["effects"][0]["DeferredCreate"]["template"]["target"]["template"] = json!("x");
    let error = serde_json::from_value::<PlanFile>(json)
        .expect_err("unknown bound-target fields must fail at load")
        .to_string();
    assert!(error.contains("unknown field `template`"), "{error}");
}

#[test]
fn plan_file_load_reports_deferred_template_provider_type_mismatch_first() {
    for (field, tampered) in [("provider", "other"), ("resource_type", "other.x")] {
        let mut json = serde_json::to_value(plan_file_with_bound_deferred_template())
            .expect("serialize bound deferred template");
        json["plan"]["effects"][0]["DeferredCreate"]["template"]["template_resource"]["id"]
            [field] = json!(tampered);
        let error = serde_json::from_value::<PlanFile>(json)
            .expect_err("template provider/type must match its display projection")
            .to_string();
        assert!(
            error.contains("Invalid saved plan")
                && error.contains("template resource provider/type")
                && !error.contains("deferred effect"),
            "unexpected validation error for {field}: {error}",
        );
    }
}

#[test]
fn plan_file_validation_rejects_mismatched_bound_deferred_template_identity() {
    let mut json = serde_json::to_value(plan_file_with_bound_deferred_template())
        .expect("serialize bound deferred template");
    let other_target =
        carina_core::parser::BoundDeferredTarget::new(absolute_binding("other_children"))
            .expect("fixture binding is non-empty");
    json["plan"]["effects"][0]["DeferredCreate"]["template"]["template_resource"]["id"]["identity"] =
        json!(other_target.template_address().to_string());
    let error = serde_json::from_value::<PlanFile>(json)
        .expect_err("a template for a different binding must fail at the load seam")
        .to_string();
    assert!(
        error.contains("Invalid saved plan")
            && error.contains("template resource identity")
            && error.contains("does not match bound deferred target `children`"),
        "unexpected validation error: {error}",
    );
}

#[test]
fn plan_file_validation_rejects_mismatched_bound_deferred_template_binding() {
    let mut json = serde_json::to_value(plan_file_with_bound_deferred_template())
        .expect("serialize bound deferred template");
    json["plan"]["effects"][0]["DeferredCreate"]["template"]["template_resource"]["binding"] =
        json!("totally-else");
    let error = serde_json::from_value::<PlanFile>(json)
        .expect_err("a template binding that disagrees with its target must fail at load")
        .to_string();
    assert!(
        error.contains("Invalid saved plan")
            && error.contains("template resource binding")
            && error.contains("does not match bound deferred target `children`"),
        "unexpected validation error: {error}",
    );
}

#[test]
fn plan_file_validation_rejects_pending_bound_deferred_template_identity() {
    let mut json = serde_json::to_value(plan_file_with_bound_deferred_template())
        .expect("serialize valid bound template");
    assert_eq!(
        json["plan"]["effects"][0]["DeferredCreate"]["template"]["target"]["kind"],
        "bound"
    );
    json["plan"]["effects"][0]["DeferredCreate"]["template"]["template_resource"]["id"]
        .as_object_mut()
        .expect("template resource id")
        .remove("identity");

    let error = serde_json::from_value::<PlanFile>(json)
        .expect_err("bound deferred templates require an identity at the load seam")
        .to_string();

    assert!(
        error.contains("Invalid saved plan")
            && error.contains("does not match bound deferred target `children`")
            && error.contains("template resource identity"),
        "unexpected validation error: {error}",
    );
}

#[test]
fn plan_file_validation_rejects_resolved_unbound_deferred_template_identity() {
    let parsed = carina_core::parser::parse_file(
        "let upstream = upstream_state { source = '../upstream' }\n\
         for value in upstream.values {\n\
           mock.test.resource { name = value }\n\
         }\n",
        std::path::Path::new("main.crn"),
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("unbound deferred loop parses");
    let parsed = parsed
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("unbound deferred loop must contain only loop slots");
    let template = parsed.deferred_for_expressions()[0].clone();
    assert!(matches!(
        template.target(),
        carina_core::parser::DeferredForTarget::Unbound { .. }
    ));
    let plan_file = plan_file_with_deferred_effect(Effect::DeferredCreate(
        crate::test_support::compiled_loop(Box::new(template)),
    ));
    let mut json = serde_json::to_value(plan_file).expect("serialize valid unbound template");
    json["plan"]["effects"][0]["DeferredCreate"]["template"]["template_resource"]["id"]["identity"] =
        json!("incorrectly_resolved");
    let error = serde_json::from_value::<PlanFile>(json)
        .expect_err("unbound deferred templates require a pending identity at the load seam")
        .to_string();
    assert!(
        error.contains("Invalid saved plan")
            && error.contains("template resource identity")
            && error.contains("unbound deferred target")
            && error.contains("pending"),
        "unexpected validation error: {error}",
    );
}

#[test]
fn plan_file_validation_rejects_deferred_create_id_that_disagrees_with_target() {
    let mut json = serde_json::to_value(plan_file_with_bound_deferred_template())
        .expect("serialize bound deferred template");
    json["plan"]["effects"][0]["DeferredCreate"]["id"]["identity"] = json!("other");
    let error = serde_json::from_value::<PlanFile>(json)
        .expect_err("a deferred create id for another scheduler key must fail at load")
        .to_string();
    assert!(
        error.contains("Invalid saved plan")
            && error.contains("does not match deferred target scheduler key `children`"),
        "unexpected validation error: {error}",
    );
}

#[test]
fn plan_file_validation_rejects_deferred_replace_id_that_disagrees_with_target() {
    let mut json = serde_json::to_value(plan_file_with_bound_deferred_replace_template())
        .expect("serialize bound deferred replace template");
    json["plan"]["effects"][0]["DeferredReplace"]["id"]["identity"] = json!("other");
    let error = serde_json::from_value::<PlanFile>(json)
        .expect_err("a deferred replace id for another scheduler key must fail at load")
        .to_string();
    assert!(
        error.contains("Invalid saved plan")
            && error.contains("does not match deferred target scheduler key `children`"),
        "unexpected validation error: {error}",
    );
}

fn plan_file_contents_with_unchanged_managed_wait_target() -> PlanFileContents {
    use std::time::Duration;

    use carina_core::wait::ManagedWaitTarget;
    use carina_core::wait::predicate::{AttrPath, WaitPredicate};

    let managed_target = resolved(Resource::with_provider(
        "mock",
        "test.resource",
        "managed",
        None,
    ));
    let target_id = managed_target.resolved_id().as_inner().clone();
    let mut plan = Plan::new();
    plan.add(Effect::Wait {
        id: carina_core::resource::ResolvedResourceId::with_identity("__wait", "lookup_ready"),
        target_id: ManagedWaitTarget::for_test(&managed_target),
        until: WaitPredicate::equals(
            AttrPath::single("status"),
            serde_json::from_value::<carina_core::wait::WaitRhs>(
                serde_json::json!({"String": "'ready'"}),
            )
            .unwrap(),
        )
        .unwrap(),
        until_surface: "managed.status == \"ready\"".to_string(),
        timeout: Duration::from_secs(60),
        interval: Duration::from_secs(5),
        explicit_dependencies: Default::default(),
    });
    PlanFileContents {
        version: PlanFile::CURRENT_VERSION,
        carina_version: "test".to_string(),
        timestamp: "2026-01-01T00:00:00Z".to_string(),
        source_path: carina_core::paths::PersistedPath::new("main.crn").unwrap(),
        source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
        state_lineage: None,
        state_serial: None,
        provider_configs: saved_provider_configs(vec![provider_config_for_evidence_test("mock")]),
        backend_config: crate::commands::plan::SavedBackendConfig::default(),
        plan: plan.to_snapshot(),
        sorted_resources: (vec![managed_target.into_inner()])
            .into_iter()
            .map(|value| value.to_snapshot())
            .collect(),
        sorted_value_destroy_dependencies: vec![Default::default()],
        sorted_explicit_destroy_dependencies: vec![Default::default()],
        unresolved_resources: Vec::new(),
        compositions: Vec::new(),
        data_sources: Vec::new(),
        data_source_origins: Vec::new(),
        data_source_values: Vec::new(),
        current_states: vec![CurrentStateEntry::managed(
            target_id.clone(),
            State::<carina_core::resource::NoPlaceholder>::existing(target_id, HashMap::new())
                .with_identifier("managed-id"),
        )],
        upstream_snapshot: Default::default(),
        upstream_sources: Vec::new(),
        wait_bindings: Vec::new(),
    }
}

fn plan_file_with_unchanged_managed_wait_target() -> PlanFile {
    record_test_plan(
        plan_file_contents_with_unchanged_managed_wait_target(),
        &["mock"],
    )
}

fn replace_saved_wait_target(plan_file: PlanFile, target: &ResourceId) -> PlanFile {
    let mut json = serde_json::to_value(plan_file).unwrap();
    json["plan"]["effects"][0]["Wait"]["target_id"] = serde_json::to_value(target).unwrap();
    let schemas = json["schema_fingerprints"]["providers"]
        .as_object_mut()
        .expect("provider fingerprint inventory")
        .get_mut(&target.provider)
        .expect("target provider fingerprint")
        .get_mut("schemas")
        .and_then(serde_json::Value::as_array_mut)
        .expect("target provider schemas");
    let already_recorded = schemas.iter().any(|schema| {
        schema["kind"] == "resource" && schema["resource_type"] == target.resource_type.as_str()
    });
    if !already_recorded {
        schemas.push(serde_json::json!({
            "kind": "resource",
            "resource_type": target.resource_type.as_str(),
            "fingerprint": "absent"
        }));
    }
    serde_json::from_value(json)
        .expect("the transparent wait target should deserialize before load validation")
}

#[test]
fn plan_file_validation_rejects_wait_target_present_only_in_data_sources() {
    let mut data_source = DataSource::with_provider("mock", "test.lookup", "lookup", None);
    data_source.binding = Some(absolute_binding("lookup"));
    let mut contents = plan_file_contents_with_unchanged_managed_wait_target();
    contents
        .data_sources
        .push(data_source.clone().into_value_snapshot());
    contents.data_source_values.push(SavedDataSourceValue {
        id: data_source.id.clone(),
        value: DataSourceValue::deferred_to_apply(Vec::new()),
    });
    assert!(contents.data_source_origins.is_empty());

    let plan_file = record_test_plan(contents, &["mock"]);
    let decoded = replace_saved_wait_target(plan_file, &data_source.id);
    let error = decoded
        .validate_resource_identities()
        .expect_err("a saved plan must reject a wait targeting a data source");
    assert_eq!(
        error,
        format!(
            "Invalid saved plan: wait `lookup_ready` targets `{}`, which is not a managed resource in this plan",
            data_source.id
        )
    );
}

#[test]
fn plan_file_validation_rejects_wait_target_missing_from_managed_resources() {
    let unknown = ResourceId::with_provider_identity("mock", "test.resource", "unknown", None);
    let decoded =
        replace_saved_wait_target(plan_file_with_unchanged_managed_wait_target(), &unknown);

    let error = decoded
        .validate_resource_identities()
        .expect_err("a saved plan must reject an unknown wait target");
    assert_eq!(
        error,
        format!(
            "Invalid saved plan: wait `lookup_ready` targets `{unknown}`, which is not a managed resource in this plan"
        )
    );
}

#[test]
fn plan_file_validation_accepts_unchanged_managed_wait_target() {
    let encoded = serde_json::to_value(plan_file_with_unchanged_managed_wait_target()).unwrap();
    let decoded: PlanFile = serde_json::from_value(encoded).unwrap();

    decoded
        .validate_resource_identities()
        .expect("a wait-only plan may target an unchanged managed resource");
}

#[test]
fn plan_file_validation_rejects_blocked_data_source_without_plan_errors() {
    let mut data_source = DataSource::with_provider("mock", "iam.Roles", "roles", None);
    data_source.binding = Some(absolute_binding("roles"));
    let mut plan = Plan::new();
    plan.add(Effect::Read {
        resource: resolved_data_source(data_source.clone()),
    });
    let plan_file = record_test_plan(
        PlanFileContents {
            version: PlanFile::CURRENT_VERSION,
            carina_version: "test".to_string(),
            timestamp: "2026-10-28T00:00:00Z".to_string(),
            source_path: carina_core::paths::PersistedPath::new("main.crn").unwrap(),
            source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
            state_lineage: None,
            state_serial: None,
            provider_configs: saved_provider_configs(vec![provider_config_for_evidence_test(
                "mock",
            )]),
            backend_config: crate::commands::plan::SavedBackendConfig::default(),
            plan: plan.to_snapshot(),
            sorted_resources: Vec::new(),
            sorted_value_destroy_dependencies: Vec::new(),
            sorted_explicit_destroy_dependencies: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: (vec![data_source.clone().into_value_snapshot()])
                .into_iter()
                .map(|value| value.to_snapshot())
                .collect(),
            data_source_origins: Vec::new(),
            data_source_values: vec![SavedDataSourceValue {
                id: data_source.id,
                value: DataSourceValue::blocked_by_plan_error(),
            }],
            current_states: Vec::new(),
            upstream_snapshot: Default::default(),
            upstream_sources: Vec::new(),
            wait_bindings: Vec::new(),
        },
        &["mock"],
    );

    let error = plan_file
        .validate_resource_identities()
        .expect_err("a blocked outcome cannot enter execution without its plan error");
    assert!(
        error.contains("blocked_by_plan_error") && error.contains("no plan errors"),
        "got: {error}"
    );
}

#[test]
fn plan_file_decode_requires_data_source_values_field() {
    let mut encoded = serde_json::to_value(plan_file_with_unchanged_managed_wait_target()).unwrap();
    encoded
        .as_object_mut()
        .expect("saved plan object")
        .remove("data_source_values");

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("format 25 must require the total data-source outcome field");
    assert!(error.to_string().contains("data_source_values"), "{error}");
}

#[test]
fn plan_file_decode_requires_provider_artifacts_field() {
    let mut encoded = serde_json::to_value(plan_file_with_unchanged_managed_wait_target()).unwrap();
    encoded
        .as_object_mut()
        .expect("saved plan object")
        .remove("provider_artifacts");

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("format 26 must require provider artifact identities");
    assert!(error.to_string().contains("provider_artifacts"), "{error}");
}

#[test]
fn plan_file_decode_requires_schema_fingerprints_field() {
    let mut encoded = serde_json::to_value(plan_file_with_unchanged_managed_wait_target()).unwrap();
    encoded
        .as_object_mut()
        .expect("saved plan object")
        .remove("schema_fingerprints");

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("format 23 and later must require schema fingerprints");
    assert!(error.to_string().contains("schema_fingerprints"), "{error}");
}

fn encoded_plan_with_mock_provider_evidence() -> serde_json::Value {
    let mut encoded = serde_json::to_value(plan_file_with_unchanged_managed_wait_target()).unwrap();
    encoded["schema_fingerprints"] = serde_json::json!({
        "providers": {
            "mock": {
                "schemas": [{
                    "kind": "resource",
                    "resource_type": "test.resource",
                    "fingerprint": "absent"
                }]
            }
        }
    });
    encoded["provider_artifacts"] = serde_json::json!({
        "mock": {
            "kind": "wasm",
            "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "origin": { "kind": "file" }
        }
    });
    encoded
}

#[test]
fn plan_file_decode_accepts_base_mock_provider_evidence() {
    serde_json::from_value::<PlanFile>(encoded_plan_with_mock_provider_evidence())
        .expect("base provider evidence fixture must decode");
}

#[test]
fn saved_plan_json_decode_keeps_provider_evidence_error_typed() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    encoded["schema_fingerprints"]["providers"]["mock"]["schemas"] = json!([]);
    let bytes = serde_json::to_vec(&encoded).expect("encode invalid evidence");
    let error = PlanFile::decode_json(&bytes).expect_err("empty inventory is semantic failure");
    let crate::commands::plan::PlanFileDecodeError::ProviderEvidence(error) = error else {
        panic!("semantic evidence must not become a JSON error: {error:?}");
    };
    assert!(matches!(
        *error,
        crate::commands::plan::ProviderEvidenceError::EmptySchemaInventory { ref provider }
            if provider == "mock"
    ));
}

#[test]
fn saved_plan_json_decode_precedes_provider_evidence_validation() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    encoded["schema_fingerprints"]["providers"]["mock"]["schemas"] = json!([]);
    encoded["sorted_resources"][0]["binding"] = json!("");
    let bytes = serde_json::to_vec(&encoded).expect("encode malformed plan");
    let error = PlanFile::decode_json(&bytes).expect_err("structural decoding must fail first");
    let crate::commands::plan::PlanFileDecodeError::Json(error) = error else {
        panic!("malformed payload must precede semantic validation: {error:?}");
    };
    assert_eq!(error.json_path(), "sorted_resources[0].binding");
    assert_eq!(error.classify(), serde_json::error::Category::Data);
}

#[test]
fn saved_plan_json_decode_checks_end_before_provider_evidence_validation() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    encoded["schema_fingerprints"]["providers"]["mock"]["schemas"] = json!([]);
    let mut bytes = serde_json::to_vec(&encoded).expect("encode invalid evidence");
    bytes.extend_from_slice(b" true");

    let error = PlanFile::decode_json(&bytes).expect_err("trailing JSON must fail first");
    let crate::commands::plan::PlanFileDecodeError::Json(error) = error else {
        panic!("end-of-input must precede semantic validation: {error:?}");
    };
    assert_eq!(error.json_path(), ".");
    assert_eq!(error.classify(), serde_json::error::Category::Syntax);
}

#[test]
fn plan_file_decode_rejects_loop_placeholder_outside_template() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    encoded["sorted_resources"][0]["attributes"]["leaked"] =
        serde_json::json!({ "Unknown": "ForValue" });

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("a loop placeholder outside a deferred template must be rejected");

    assert!(
        error
            .to_string()
            .contains("for-loop placeholder is not allowed outside a deferred for-loop template"),
        "unexpected plan decode error: {error}"
    );
}

#[test]
fn plan_file_decode_rejects_empty_schema_fingerprints_for_referenced_provider() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    encoded["schema_fingerprints"]["providers"] = serde_json::json!({});

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("referenced provider schemas must be recorded");
    assert_eq!(
        error.to_string(),
        "invalid saved-plan provider evidence: schema_fingerprints is missing provider `mock`, managed type `test.resource`"
    );
}

#[test]
fn plan_file_decode_rejects_provider_with_empty_schema_inventory() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    encoded["schema_fingerprints"]["providers"]["mock"]["schemas"] = serde_json::json!([]);

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("a provider fingerprint entry must contain schemas");
    assert_eq!(
        error.to_string(),
        "invalid saved-plan provider evidence: schema_fingerprints provider `mock` has an empty schemas list"
    );
}

#[test]
fn plan_file_decode_rejects_missing_artifact_for_configured_provider() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    encoded["provider_artifacts"] = serde_json::json!({});

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("referenced providers must have artifact evidence");
    assert_eq!(
        error.to_string(),
        "invalid saved-plan provider evidence: provider_artifacts is missing expected provider `mock`"
    );
}

#[test]
fn plan_file_decode_rejects_artifact_for_unconfigured_provider() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    encoded["provider_artifacts"]["retired"] = serde_json::json!({ "kind": "built_in" });

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("artifact keys must exactly match configured provider kinds");
    assert_eq!(
        error.to_string(),
        "invalid saved-plan provider evidence: provider_artifacts contains unexpected provider `retired`"
    );
}

#[test]
fn plan_file_decode_rejects_wrong_artifact_kind_for_configured_provider() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    encoded["provider_artifacts"]["mock"] = serde_json::json!({ "kind": "built_in" });

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("artifact kind must match the configured provider implementation");
    assert_eq!(
        error.to_string(),
        "invalid saved-plan provider evidence: provider_artifacts records provider `mock` as built-in, expected wasm"
    );
}

#[test]
fn plan_file_decode_rejects_extra_schema_fingerprint() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    encoded["schema_fingerprints"]["providers"]["mock"]["schemas"]
        .as_array_mut()
        .expect("mock schema inventory")
        .push(serde_json::json!({
            "kind": "resource",
            "resource_type": "test.extra",
            "fingerprint": "absent"
        }));

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("unreferenced schema evidence must be rejected");
    assert_eq!(
        error.to_string(),
        "invalid saved-plan provider evidence: schema_fingerprints contains unreferenced provider `mock`, managed type `test.extra`"
    );
}

#[test]
fn plan_file_decode_rejects_duplicate_schema_fingerprint() {
    let mut encoded = encoded_plan_with_mock_provider_evidence();
    let duplicate = encoded["schema_fingerprints"]["providers"]["mock"]["schemas"][0].clone();
    encoded["schema_fingerprints"]["providers"]["mock"]["schemas"]
        .as_array_mut()
        .expect("mock schema inventory")
        .push(duplicate);

    let error = serde_json::from_value::<PlanFile>(encoded)
        .expect_err("duplicate schema evidence must be rejected");
    assert_eq!(
        error.to_string(),
        "invalid saved-plan provider evidence: duplicate schema fingerprint for provider `mock`, managed type `test.resource`"
    );
}

fn builtin_mock_provider_config() -> ExpandedProviderConfig {
    ProviderConfig {
        name: "mock".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    }
}

fn builtin_mock_recording_context() -> ValidatedConfig<()> {
    ValidatedConfig::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        (),
        Vec::new(),
        &[builtin_mock_provider_config()],
    )
}

#[test]
fn recorded_builtin_only_plan_round_trips_with_current_top_level_keys() {
    let mut contents = plan_file_contents_with_unchanged_managed_wait_target();
    contents.provider_configs = saved_provider_configs(vec![builtin_mock_provider_config()]);
    let recorded = contents
        .record_for_test(&builtin_mock_recording_context(), Vec::new())
        .expect("built-in provider evidence must record");
    assert_eq!(
        recorded.provider_artifacts().get("mock"),
        Some(&RecordedProviderArtifact::BuiltIn)
    );

    let encoded = serde_json::to_value(&recorded).expect("recorded plan serializes");
    assert_eq!(encoded["version"], PlanFile::CURRENT_VERSION);
    let actual_keys = encoded
        .as_object()
        .expect("saved plan is a top-level object")
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let expected_keys = BTreeSet::from([
        "backend_config",
        "carina_version",
        "compositions",
        "current_states",
        "data_source_origins",
        "data_source_values",
        "data_sources",
        "plan",
        "persisted_directive_changes",
        "provider_artifacts",
        "provider_configs",
        "provider_scopes",
        "schema_fingerprints",
        "sorted_explicit_destroy_dependencies",
        "sorted_resources",
        "source_identity",
        "sorted_value_destroy_dependencies",
        "source_path",
        "state_lineage",
        "state_serial",
        "timestamp",
        "unresolved_resources",
        "upstream_snapshot",
        "upstream_sources",
        "version",
        "wait_bindings",
    ]);
    assert_eq!(actual_keys, expected_keys);

    struct TopLevelKeys;

    impl<'de> serde::de::Visitor<'de> for TopLevelKeys {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a saved-plan object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut keys = Vec::new();
            while let Some(key) = map.next_key::<String>()? {
                keys.push(key);
                map.next_value::<serde::de::IgnoredAny>()?;
            }
            Ok(keys)
        }
    }

    let serialized = serde_json::to_vec(&recorded).expect("recorded plan serializes in order");
    let mut deserializer = serde_json::Deserializer::from_slice(&serialized);
    let actual_order =
        serde::de::Deserializer::deserialize_map(&mut deserializer, TopLevelKeys).unwrap();
    assert_eq!(
        actual_order,
        [
            "version",
            "carina_version",
            "timestamp",
            "source_path",
            "source_identity",
            "state_lineage",
            "state_serial",
            "provider_configs",
            "backend_config",
            "plan",
            "sorted_resources",
            "sorted_value_destroy_dependencies",
            "sorted_explicit_destroy_dependencies",
            "unresolved_resources",
            "compositions",
            "data_sources",
            "data_source_origins",
            "data_source_values",
            "current_states",
            "upstream_snapshot",
            "upstream_sources",
            "wait_bindings",
            "persisted_directive_changes",
            "schema_fingerprints",
            "provider_artifacts",
            "provider_scopes",
        ]
    );

    let decoded: PlanFile = serde_json::from_value(encoded).expect("recorded plan round-trips");
    assert_eq!(
        decoded.schema_fingerprints(),
        recorded.schema_fingerprints()
    );
    assert_eq!(decoded.provider_artifacts(), recorded.provider_artifacts());
}

#[test]
fn zero_referenced_provider_plan_round_trips() {
    let mut contents = plan_file_contents_with_unchanged_managed_wait_target();
    contents.provider_configs = saved_provider_configs(Vec::new());
    contents.plan = carina_core::plan::SnapshotPlan::default();
    contents.sorted_resources.clear();
    contents.current_states.clear();

    let recorded = contents
        .record_for_test(
            &ValidatedConfig::from_factories_for_test(
                &crate::test_support::TestCommandRuntime::new(),
                (),
                Vec::new(),
                &[],
            ),
            Vec::new(),
        )
        .expect("providerless evidence must record the built-in mock");
    assert!(recorded.schema_fingerprints().providers.is_empty());
    assert_eq!(
        recorded.provider_artifacts().get("mock"),
        Some(&RecordedProviderArtifact::BuiltIn),
        "the implicit built-in provider remains explicit artifact evidence"
    );

    let encoded = serde_json::to_value(&recorded).expect("zero-provider plan serializes");
    let decoded: PlanFile =
        serde_json::from_value(encoded).expect("zero-provider plan round-trips");
    assert_eq!(
        decoded.schema_fingerprints(),
        recorded.schema_fingerprints()
    );
    assert_eq!(decoded.provider_artifacts(), recorded.provider_artifacts());
}

#[test]
fn state_only_unloaded_provider_records_absent_schema_and_round_trips() {
    let retired = ResourceId::with_provider_identity("retired", "legacy.Widget", "gone", None);
    let mut contents = plan_file_contents_with_unchanged_managed_wait_target();
    contents.provider_configs = saved_provider_configs(Vec::new());
    contents.plan = carina_core::plan::SnapshotPlan::default();
    contents.plan.add(Effect::Remove {
        id: carina_core::resource::ResolvedResourceId::new(retired.clone()),
    });
    contents.sorted_resources.clear();
    contents.current_states = vec![CurrentStateEntry::managed(
        retired,
        State::<carina_core::resource::NoPlaceholder>::not_found(
            ResourceId::with_provider_identity("retired", "legacy.Widget", "gone", None),
        ),
    )];

    let ctx = ValidatedConfig::from_factories_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        (),
        Vec::new(),
        &[],
    );
    let recorded = contents
        .record_for_test(&ctx, Vec::new())
        .expect("a state-only type from an unloaded provider must record");

    assert_eq!(
        recorded.schema_fingerprints().providers["retired"].schemas[0].fingerprint,
        crate::commands::plan::TypeSchemaFingerprint::Absent
    );
    assert!(!recorded.provider_artifacts().contains_key("retired"));
    assert_eq!(
        recorded.provider_artifacts().get("mock"),
        Some(&RecordedProviderArtifact::BuiltIn)
    );

    let encoded = serde_json::to_vec(&recorded).expect("state-only plan serializes");
    let decoded: PlanFile =
        serde_json::from_slice(&encoded).expect("state-only plan evidence round-trips");
    assert_eq!(
        decoded.schema_fingerprints(),
        recorded.schema_fingerprints()
    );
    assert_eq!(decoded.provider_artifacts(), recorded.provider_artifacts());
}

#[test]
fn recording_invalid_provider_artifact_inventory_does_not_panic() {
    let configured = ExpandedProviderConfig {
        name: "aws".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: Some("file:///missing/aws.wasm".parse().unwrap()),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    };
    let mut contents = plan_file_contents_with_unchanged_managed_wait_target();
    contents.provider_configs = saved_provider_configs(vec![configured.clone()]);
    contents.plan = carina_core::plan::SnapshotPlan::default();
    contents.plan.add(Effect::Remove {
        id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_provider_identity(
            "aws",
            "legacy.Widget",
            "gone",
            None,
        )),
    });
    contents.sorted_resources.clear();
    contents.current_states.clear();

    let ctx = ValidatedConfig::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        (),
        Vec::new(),
        &[configured],
    );
    let error = contents
        .record_for_test(&ctx, Vec::new())
        .expect_err("a configured provider without a loaded artifact must be rejected");
    assert_eq!(
        error,
        crate::commands::plan::ProviderEvidenceError::MissingProviderArtifact {
            provider: "aws".to_string()
        }
    );
}

/// Backend that captures the state written to it.
struct CapturingBackend {
    captured: Arc<Mutex<Option<StateFile>>>,
}

#[async_trait::async_trait]
impl StateBackend for CapturingBackend {
    fn cleanup_budget(&self) -> carina_core::shutdown::CleanupBudget {
        carina_core::shutdown::CleanupBudget::TWO_SECOND
    }

    async fn read_state(&self) -> carina_state::BackendResult<Option<StateFile>> {
        Ok(Some(StateFile::new()))
    }
    async fn read_state_bytes(
        &self,
    ) -> carina_state::BackendResult<Option<carina_state::RawState>> {
        carina_state::RawState::from_state(&StateFile::new(), "capturing test state").map(Some)
    }
    async fn write_state(
        &self,
        state: &StateFile,
        _section: &carina_core::shutdown::CleanupSection,
    ) -> carina_state::BackendResult<()> {
        *self.captured.lock().unwrap() = Some(state.clone());
        Ok(())
    }
    async fn acquire_lock(
        &self,
        operation: &str,
        section: carina_core::shutdown::CleanupSection,
    ) -> carina_state::BackendResult<carina_state::HeldLock> {
        Ok(carina_state::HeldLock::for_test_with_section(
            LockInfo::for_test(operation),
            section,
        ))
    }
    async fn release_lock(
        &self,
        _lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<()> {
        Ok(())
    }
    async fn renew_lock(
        &self,
        lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<carina_state::HeldLock> {
        Ok(lock.renewed_for_test())
    }
    async fn write_state_locked(
        &self,
        state: &carina_state::StateFile,
        _lock: &carina_state::HeldLock,
    ) -> carina_state::BackendResult<()> {
        self.write_state(state, &carina_core::shutdown::testing::cleanup_section())
            .await
    }
    async fn force_unlock(&self, _lock_id: &str) -> carina_state::BackendResult<()> {
        Ok(())
    }
    async fn storage_readiness(
        &self,
    ) -> carina_state::BackendResult<carina_state::StorageReadiness> {
        Ok(carina_state::StorageReadiness::Ready)
    }
}

#[tokio::test]
async fn persist_exports_only_clears_state_exports_when_params_empty() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let captured = Arc::new(Mutex::new(None));
    let backend = CapturingBackend {
        captured: captured.clone(),
    };
    let lock = carina_state::HeldLock::for_test("apply");

    // Pre-existing state with stale exports
    let mut state_in = StateFile::new();
    state_in.insert_export_json_for_test("old", serde_json::json!("stale"));

    let result = crate::commands::apply::persist_exports_only(
        color_mode,
        &backend,
        crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
        Some(state_in),
        &[],
        &DataSourceValues::empty(),
        &[],
        &checked_exports(&[]),
        &carina_core::schema::SchemaRegistry::new(),
        &[],
        &std::collections::HashMap::new(),
        &loaded_provider_context(),
        &crate::commands::plan::LoadedUpstreamBindings::for_test(Default::default()),
    )
    .await;

    assert!(result.is_ok(), "persist_exports_only failed: {:?}", result);

    let written = captured.lock().unwrap();
    let state = written.as_ref().expect("state should be written");
    assert!(
        state.exports.is_empty(),
        "stale exports should be cleared when export_params is empty, got: {:?}",
        state.exports
    );
}

#[tokio::test]
async fn persist_exports_only_writes_state_with_new_exports() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::parser::ExpandedInferredExportParam as InferredExportParam;
    use carina_core::resource::{ConcreteValue, Value};

    let captured = Arc::new(Mutex::new(None));
    let backend = CapturingBackend {
        captured: captured.clone(),
    };
    let lock = carina_state::HeldLock::for_test("apply");

    let export_params = vec![InferredExportParam::for_test(
        "account_id",
        fixture_unchecked_export_static_type(),
        Some(Value::Concrete(ConcreteValue::String(
            "123456789012".into(),
        ))),
    )];

    let result = crate::commands::apply::persist_exports_only(
        color_mode,
        &backend,
        crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
        Some(StateFile::new()),
        &[],
        &DataSourceValues::empty(),
        &[],
        &checked_exports(&export_params),
        &carina_core::schema::SchemaRegistry::new(),
        &[],
        &std::collections::HashMap::new(),
        &loaded_provider_context(),
        &crate::commands::plan::LoadedUpstreamBindings::for_test(Default::default()),
    )
    .await;

    assert!(result.is_ok(), "persist_exports_only failed: {:?}", result);

    let written = captured.lock().unwrap();
    let state = written.as_ref().expect("state should be written");
    assert_eq!(state.exports.len(), 1);
    assert_eq!(
        state
            .exports
            .get("account_id")
            .map(carina_core::value::PersistedExportValue::as_json),
        Some(&serde_json::json!("123456789012"))
    );
}

#[tokio::test]
async fn persist_exports_only_saves_state_then_errors_for_unresolved_export() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::parser::ExpandedInferredExportParam as InferredExportParam;
    use carina_core::resource::AccessPath;

    let captured = Arc::new(Mutex::new(None));
    let backend = CapturingBackend {
        captured: captured.clone(),
    };
    let lock = carina_state::HeldLock::for_test("apply");
    let mut state_in = StateFile::new();
    state_in.insert_export_json_for_test("role_arn", serde_json::json!("prior-arn"));
    let export_params = vec![InferredExportParam::for_test(
        "role_arn".to_string(),
        fixture_unchecked_export_static_type(),
        Some(Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::new("role", "web_acl_arn").resolve_root_for_test(),
        })),
    )];

    let result = crate::commands::apply::persist_exports_only(
        color_mode,
        &backend,
        crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
        Some(state_in),
        &[],
        &DataSourceValues::empty(),
        &[],
        &checked_exports(&export_params),
        &carina_core::schema::SchemaRegistry::new(),
        &[],
        &HashMap::new(),
        &loaded_provider_context(),
        &crate::commands::plan::LoadedUpstreamBindings::for_test(Default::default()),
    )
    .await;

    assert!(
        result.is_err(),
        "an unresolved export must fail only after state persistence"
    );
    let written = captured.lock().unwrap();
    let state = written.as_ref().expect("state should be written");
    assert_eq!(state.serial, 1, "state save must happen before the error");
    assert_eq!(
        state
            .exports
            .get("role_arn")
            .map(carina_core::value::PersistedExportValue::as_json),
        Some(&serde_json::json!("prior-arn")),
        "a skipped export must preserve its prior persisted value",
    );
}

/// Regression test for #2932: when the user removes the entire
/// `exports {}` block (so `parsed.export_params` is empty) but the
/// plan has resource changes, `finalize_apply` must still drop
/// stale entries from `state.exports`. Previously a guard
/// `if !input.export_params.is_empty()` skipped the assignment,
/// so subsequent plans kept re-emitting the same `- exports`
/// removal lines and the state never converged.
#[tokio::test]
async fn finalize_apply_clears_state_exports_when_params_empty() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let captured = Arc::new(Mutex::new(None));
    let backend = CapturingBackend {
        captured: captured.clone(),
    };
    let lock = carina_state::HeldLock::for_test("apply");

    // Pre-existing state with exports left over from a previous
    // apply whose `exports {}` block has since been removed.
    let mut state_in = StateFile::new();
    state_in.insert_export_json_for_test(
        "zone_id".to_string(),
        serde_json::json!("Z0788351HTU0H3UKV38I"),
    );
    state_in.insert_export_json_for_test(
        "nameservers".to_string(),
        serde_json::json!(["ns-1572.awsdns-04.co.uk"]),
    );

    let result = ApplyResult::empty();

    let op_result = finalize_apply(
        color_mode,
        FinalizeApplyInput {
            result: &result,
            state_base: crate::commands::shared::incremental_state_saver::FinalStateBase::for_test(
                Some(state_in),
            ),
            state_save_inputs: final_state_save_inputs(&[]),
            export_resolution_inputs: Some(ExportResolutionInputs {
                remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                    Default::default(),
                ),
                export_params: &checked_exports(&[]),
                data_source_values: &DataSourceValues::empty(),
                resources: &[],
                provider_context: &loaded_provider_context(),
            }),
            backend: &backend,
            lock: crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
            wait_aliases: &[],
            pre_resolve_compositions: &[],
        },
        StatePersistence::Normal,
    )
    .await;

    assert!(op_result.is_ok(), "finalize_apply failed: {:?}", op_result);

    let written = captured.lock().unwrap();
    let state = written.as_ref().expect("state should be written");
    assert!(
        state.exports.is_empty(),
        "stale exports must be cleared when export_params is empty, got: {:?}",
        state.exports
    );
}

/// `apply --plan plan.json` does not parse the source `.crn`, so it
/// has no `export_params` to feed `finalize_apply` and passes `None`
/// instead. In that case `state.exports` must be **preserved** — the
/// previous source-driven apply already populated them, and clearing
/// here would silently drop the user's exports on every apply-from-plan
/// (regression of the #2932 fix). The next source-driven `carina
/// apply` reconciles them.
#[tokio::test]
async fn finalize_apply_preserves_state_exports_when_params_none() {
    let color_mode = crate::output_style::ColorMode::Plain;
    let captured = Arc::new(Mutex::new(None));
    let backend = CapturingBackend {
        captured: captured.clone(),
    };
    let lock = carina_state::HeldLock::for_test("apply");

    let mut state_in = StateFile::new();
    state_in.insert_export_json_for_test("vpc_id", serde_json::json!("vpc-0abc123"));

    let result = ApplyResult::empty();

    let op_result = finalize_apply(
        color_mode,
        FinalizeApplyInput {
            result: &result,
            state_base: crate::commands::shared::incremental_state_saver::FinalStateBase::for_test(
                Some(state_in),
            ),
            state_save_inputs: final_state_save_inputs(&[]),
            export_resolution_inputs: None,
            backend: &backend,
            lock: crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
            wait_aliases: &[],
            pre_resolve_compositions: &[],
        },
        StatePersistence::Normal,
    )
    .await;

    assert!(op_result.is_ok(), "finalize_apply failed: {:?}", op_result);

    let written = captured.lock().unwrap();
    let state = written.as_ref().expect("state should be written");
    assert_eq!(
        state
            .exports
            .get("vpc_id")
            .map(carina_core::value::PersistedExportValue::as_json),
        Some(&serde_json::json!("vpc-0abc123")),
        "state.exports must survive apply-from-plan (export_params: None), got: {:?}",
        state.exports
    );
}

#[tokio::test]
async fn finalize_apply_persists_successful_state_when_one_export_is_unresolved() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::parser::ExpandedInferredExportParam as InferredExportParam;
    use carina_core::resource::AccessPath;

    let captured = Arc::new(Mutex::new(None));
    let backend = CapturingBackend {
        captured: captured.clone(),
    };
    let lock = carina_state::HeldLock::for_test("apply");

    let mut resource_a = Resource::with_provider("mock", "test.resource", "a", None);
    resource_a.binding = Some(absolute_binding("a"));
    let mut resource_b = Resource::with_provider("mock", "test.resource", "b", None);
    resource_b.binding = Some(absolute_binding("b"));
    let sorted_resources = vec![resolved(resource_a.clone()), resolved(resource_b)];
    let export_resources = sorted_resources
        .iter()
        .map(|resource| resource.as_resource().clone())
        .collect::<Vec<_>>();

    let a_id = resource_a.id.clone();
    let mut a_attrs = HashMap::new();
    a_attrs.insert(
        "id".to_string(),
        Value::Concrete(ConcreteValue::String("a-id".into())),
    );
    let a_state = State::<carina_core::resource::NoPlaceholder>::existing(a_id.clone(), a_attrs)
        .with_identifier("a-id");
    let failed_effect = Effect::Create(resolved(resource_a.clone()));

    let result = {
        let mut result = ApplyResult::empty();
        result.success_count = 1;
        result.applied_states =
            HashMap::from([(a_id.clone(), complete_create(a_state.clone(), &resource_a))]);
        result.managed_current = HashMap::from([(a_id, Current::from_state(a_state))]);
        result.failure_sink().record(
            &carina_core::executor::NoopExecutionObserver,
            carina_core::executor::FailureReport::Effect {
                effect: &failed_effect,
                kind: carina_core::executor::EffectFailureKind::message("fixture failure"),
                context: carina_core::executor::FailureEventContext {
                    recovery: None,
                    duration: std::time::Duration::ZERO,
                    progress: carina_core::executor::ProgressInfo {
                        completed: 1,
                        total: 1,
                    },
                },
            },
        );
        result
    };

    let export_params = vec![
        InferredExportParam::for_test(
            "ax".to_string(),
            fixture_unchecked_export_static_type(),
            Some(Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::new("a", "id").resolve_root_for_test(),
            })),
        ),
        InferredExportParam::for_test(
            "bx".to_string(),
            fixture_unchecked_export_static_type(),
            Some(Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::new("b", "id").resolve_root_for_test(),
            })),
        ),
    ];

    let op_result = finalize_apply(
        color_mode,
        FinalizeApplyInput {
            result: &result,
            state_base: crate::commands::shared::incremental_state_saver::FinalStateBase::for_test(
                Some(StateFile::new()),
            ),
            state_save_inputs: final_state_save_inputs(&sorted_resources),
            export_resolution_inputs: Some(ExportResolutionInputs {
                remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                    Default::default(),
                ),
                export_params: &checked_exports(&export_params),
                data_source_values: &DataSourceValues::empty(),
                resources: &export_resources
                    .iter()
                    .cloned()
                    .map(Resource::into_value_snapshot)
                    .collect::<Vec<_>>(),
                provider_context: &loaded_provider_context(),
            }),
            backend: &backend,
            lock: crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
            wait_aliases: &[],
            pre_resolve_compositions: &[],
        },
        StatePersistence::Normal,
    )
    .await;

    let skipped =
        op_result.expect("unresolved export from failed resource must not abort state writeback");
    assert_eq!(
        skipped.len(),
        1,
        "the caller must receive the skipped-export summary after state save",
    );
    assert!(
        result.failure_count() > 0,
        "the modeled apply result must still represent a partial failure"
    );

    let written = captured.lock().unwrap();
    let state = written.as_ref().expect("state should be written");
    assert!(
        state.find_resource("mock", "test.resource", "a").is_some(),
        "successful resource A must be persisted"
    );
    assert!(
        state.find_resource("mock", "test.resource", "b").is_none(),
        "failed resource B must not be persisted"
    );
    assert_eq!(
        state
            .exports
            .get("ax")
            .map(carina_core::value::PersistedExportValue::as_json),
        Some(&serde_json::json!("a-id"))
    );
    assert!(
        !state.exports.contains_key("bx"),
        "unresolved export bx must be omitted"
    );
    assert_eq!(
        state.serial, 1,
        "writeback should advance serial after persisting partial apply state"
    );
}

#[tokio::test]
async fn finalize_apply_persists_resource_state_before_reporting_export_error() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::parser::{ExpandedInferredExportParam as InferredExportParam, TypeExpr};

    let captured = Arc::new(Mutex::new(None));
    let backend = CapturingBackend {
        captured: captured.clone(),
    };
    let lock = carina_state::HeldLock::for_test("apply");

    let mut resource = Resource::with_provider("mock", "test.resource", "created", None);
    resource.binding = Some(absolute_binding("created"));
    let sorted_resources = vec![resolved(resource.clone())];
    let export_resources = [resource.clone()];
    let resource_id = resource.id.clone();
    let state = State::<carina_core::resource::NoPlaceholder>::existing(
        resource_id.clone(),
        HashMap::from([(
            "name".to_string(),
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("created".into()),
                )),
            )),
        )]),
    )
    .with_identifier("created-id");
    let result = {
        let mut result = ApplyResult::empty();
        result.success_count = 1;
        result.applied_states = HashMap::from([(
            resource_id.clone(),
            complete_create(state.clone(), &resource),
        )]);
        result.managed_current = HashMap::from([(resource_id, Current::from_state(state))]);
        result
    };
    let export_params = vec![InferredExportParam::for_test(
        "broken".to_string(),
        carina_core::static_type::ExportStaticType::Inferred(
            carina_core::static_type::StaticType::Known(TypeExpr::String),
        ),
        Some(
            carina_core::resource::AuthoredValue::resource_ref("created", "name", Vec::new())
                .resolve_root_for_test()
                .into_expanded()
                .unwrap(),
        ),
    )];

    let error = finalize_apply(
        color_mode,
        FinalizeApplyInput {
            result: &result,
            state_base: crate::commands::shared::incremental_state_saver::FinalStateBase::for_test(
                Some(StateFile::new()),
            ),
            state_save_inputs: final_state_save_inputs(&sorted_resources),
            export_resolution_inputs: Some(ExportResolutionInputs {
                remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                    Default::default(),
                ),
                export_params: &checked_exports(&export_params),
                data_source_values: &DataSourceValues::empty(),
                resources: &export_resources
                    .iter()
                    .cloned()
                    .map(Resource::into_value_snapshot)
                    .collect::<Vec<_>>(),
                provider_context: &loaded_provider_context(),
            }),
            backend: &backend,
            lock: crate::commands::shared::lock_heartbeat::StateLock::Held(lock).as_ref(),
            wait_aliases: &[],
            pre_resolve_compositions: &[],
        },
        StatePersistence::Normal,
    )
    .await
    .expect_err("post-apply secret export must still be reported");
    assert!(error.to_string().contains("secret"), "{error}");

    let written = captured.lock().unwrap();
    let state = written
        .as_ref()
        .expect("successful resource state must be persisted despite the export error");
    assert!(
        state
            .find_resource("mock", "test.resource", "created")
            .is_some(),
        "created resource missing from persisted state: {state:#?}",
    );
}
