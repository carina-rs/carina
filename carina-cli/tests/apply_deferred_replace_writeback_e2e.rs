use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use carina_cli::commands::plan::{CurrentStateEntry, PlanFile, PlanFileContents};
use carina_cli::wiring::{LoadedProviderFactory, ValidatedConfig};
use carina_core::effect::{
    DeferredReplaceDelete, DeferredReplacePayload, Effect, EffectGeneration, NonEmptyDeletes,
};
use carina_core::parser::{
    BackendConfig, DeferredForExpression, ForBinding, ProviderConfig, ProviderContext,
    SavedProviderConfigs,
};
use carina_core::plan::Plan;
use carina_core::provider::AppliedIdentifier;
use carina_core::resource::{
    AbsoluteBindingAddress, ConcreteValue, Directives, LoopSlot, NoPlaceholder,
    RelativeBindingName, ResolvedResource, Resource, ResourceId, State, Value,
};
use carina_state::{DeposedInstance, DeposedKey, ResourceState, StateFile, load_state};
use tempfile::TempDir;

fn resolved(resource: Resource) -> ResolvedResource {
    {
        let mut configuration = carina_core::parser::ExpandedParsedFile::default();
        let mut dependencies = resource.dependencies.value_bindings.clone();
        for value in resource.attributes.values() {
            dependencies.extend(value.root_bindings());
        }
        configuration.resources = dependencies
            .into_iter()
            .map(|binding| {
                Resource::with_provider(
                    "mock",
                    "test.resource",
                    carina_core::resource::ResourceIdentity::try_from(binding.as_str().to_owned())
                        .unwrap(),
                    None,
                )
                .with_absolute_binding(binding)
            })
            .collect();
        configuration.resources.push(resource.clone());
        let graph = carina_core::resolved_graph::resolve_expanded_graph(configuration.into())
            .expect("explicit fixture rows");
        graph
            .resolve_resource(resource, &carina_core::schema::SchemaRegistry::new())
            .expect("fixture dependency resolution")
    }
}

fn absolute_binding(name: &str) -> AbsoluteBindingAddress {
    carina_core::resource::absolute_binding_address_for_test(name)
}

fn mock_saved_provider_configs() -> SavedProviderConfigs {
    let mut parsed = carina_core::parser::ExpandedInferredFile::default();
    parsed.providers = vec![ProviderConfig {
        name: "mock".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    }];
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
    .expect("test provider config must resolve");
    SavedProviderConfigs::from(&resolved)
}

fn record_with_mock_provider(contents: PlanFileContents) -> PlanFile {
    let configs: [ProviderConfig; 1] = [ProviderConfig {
        name: "mock".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    }];
    let providers = ValidatedConfig::for_test(
        &carina_cli::test_support::TestCommandRuntime::new(),
        (),
        Vec::<LoadedProviderFactory>::new(),
        &configs,
    );
    contents
        .record_for_test(&providers, Vec::new())
        .expect("mock plan provider evidence must be valid")
}

struct Scenario {
    _tmp: TempDir,
    project: PathBuf,
    state_path: PathBuf,
    mock_state_path: PathBuf,
}

impl Scenario {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().to_path_buf();
        Self {
            state_path: project.join("carina.state.json"),
            mock_state_path: project.join("mock-provider-state.json"),
            project,
            _tmp: tmp,
        }
    }

    fn write_config(&self) {
        fs::write(
            self.project.join("main.crn"),
            r#"backend local { path = "carina.state.json" }
provider mock {}
"#,
        )
        .unwrap();
    }

    fn init(&self) {
        let output = carina(&self.project)
            .args(["init", "."])
            .output()
            .expect("failed to execute carina init");
        assert_success("carina init", &output);
    }

    fn seed_state(&self) -> StateFile {
        let mut state = StateFile::new();
        state.serial = 1;
        state
            .upsert_resource(
                ResourceState::try_applied(
                    "test.resource",
                    "validation_records[0]",
                    "mock",
                    "old-validation-id",
                )
                .expect("fixture identifier is non-empty")
                .with_attribute("name", serde_json::json!("old-validation-token")),
            )
            .expect("test state setup must be valid");
        fs::write(
            &self.state_path,
            carina_core::utils::pretty_with_newline(&state).unwrap(),
        )
        .unwrap();
        state
    }

    fn seed_mock_provider_state(&self) {
        let provider_state = serde_json::json!({"version": 3, "states": {
            "old-validation-id": {
                "name": "old-validation-token"
            }
        }});
        fs::write(
            &self.mock_state_path,
            carina_core::utils::pretty_with_newline(&provider_state).unwrap(),
        )
        .unwrap();
    }

    fn write_plan(&self, state: &StateFile) -> PathBuf {
        let plan_path = self.project.join("plan.json");
        let plan_file = deferred_replace_plan_file(&self.project, state);
        fs::write(
            &plan_path,
            carina_core::utils::pretty_with_newline(&plan_file).unwrap(),
        )
        .unwrap();
        plan_path
    }

    fn apply_plan(&self, plan_path: &Path) -> Output {
        carina(&self.project)
            .arg("apply")
            .arg(plan_path)
            .args(["--auto-approve", "--lock=false"])
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state_path)
            .output()
            .expect("failed to execute carina apply plan")
    }
}

fn carina(project: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    command
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE");
    command
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn mock_resource(name: &str, binding: &str) -> Resource {
    let mut resource = Resource::with_provider(
        "mock",
        "test.resource",
        carina_core::resource::ResourceIdentity::try_from(name.to_string()).unwrap(),
        None,
    );
    resource.binding = Some(absolute_binding(binding));
    resource
}

fn state_not_found(resource: &Resource) -> CurrentStateEntry {
    CurrentStateEntry::managed(
        resource.id.clone(),
        State::<NoPlaceholder>::not_found(resource.id.clone()),
    )
}

fn deferred_replace_plan_file(project: &Path, state: &StateFile) -> PlanFile {
    let mut cert = mock_resource("cert", "cert")
        .with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("new-cert".into())),
        )
        .with_attribute(
            "domain_validation_options",
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("new-validation-token".into()),
            )])),
        );
    cert.dependencies.value_bindings.clear();

    let lb = mock_resource("load_balancer", "lb")
        .with_attribute("name", Value::Concrete(ConcreteValue::String("lb".into())));
    let alias = mock_resource("alias_record", "alias").with_attribute(
        "name",
        Value::Concrete(ConcreteValue::String("alias".into())),
    );

    let template_resource: carina_core::resource::Resource<
        carina_core::resource::ModuleSource,
        LoopSlot,
        AbsoluteBindingAddress,
    > = carina_core::resource::Resource::with_provider(
        "mock",
        "test.resource",
        carina_core::resource::ResourceIdentity::try_from("validation_records".to_string())
            .unwrap(),
        None,
    )
    .with_absolute_binding(carina_core::resource::absolute_binding_address_for_test(
        "validation_records",
    ))
    .with_attribute(
        "name",
        Value::Concrete(ConcreteValue::String("new-validation-token".into())),
    );
    let template = DeferredForExpression::new(
        Some("main.crn".to_string()),
        1,
        "for (_, opt) in cert.domain_validation_options".to_string(),
        carina_core::parser::DeferredForTarget::bound(
            carina_core::resource::absolute_binding_address_for_test("validation_records"),
        )
        .expect("fixture binding is valid"),
        Value::<NoPlaceholder, RelativeBindingName>::resource_ref(
            "cert",
            "domain_validation_options",
            Vec::new(),
        )
        .resolve_root_for_test(),
        ForBinding::Indexed("_".into(), "opt".to_string()),
        template_resource,
    );

    let mut configuration = carina_core::parser::ExpandedParsedFile::default();
    configuration.resources = vec![cert.clone()];
    let graph = carina_core::resolved_graph::resolve_expanded_graph(configuration.into())
        .expect("deferred producer graph");
    let (template, dependency_template) = graph
        .compile_deferred_for(template, &carina_core::schema::SchemaRegistry::new())
        .expect("deferred dependencies");
    let validation_id =
        ResourceId::with_provider_identity("mock", "test.resource", "validation_records[0]", None);
    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved(lb.clone())));
    plan.add(Effect::Create(resolved(cert.clone())));

    plan.add(Effect::DeferredReplace(Box::new(
        DeferredReplacePayload::new(
            NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                generation: carina_core::effect::EffectGeneration::Current,
                previous_attributes: Default::default(),
                id: carina_core::resource::ResolvedResourceId::new(validation_id.clone()),
                identifier: AppliedIdentifier::new("old-validation-id")
                    .expect("fixture identifier is non-empty"),
                directives: Directives::default(),
                binding: Some(absolute_binding("validation_records[0]")),
                dependencies:
                    carina_core::resource::PersistedDestroyDependencies::decode_persisted(
                        [carina_core::resource::ResolvedResourceId::new(
                            cert.id.clone(),
                        )]
                        .into_iter()
                        .collect(),
                    )
                    .map(carina_core::resource::StateDestroyDependencies::without_recorded_kinds)
                    .unwrap()
                    .into(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            }])
            .expect("fixture has one delete"),
            Box::new(template),
            dependency_template,
        ),
    )));
    plan.add(Effect::Create(resolved(alias.clone())));

    let sorted_resources = vec![lb.clone(), cert.clone(), alias.clone()];
    let current_states = sorted_resources
        .iter()
        .map(state_not_found)
        .collect::<Vec<_>>();

    let contents = PlanFileContents {
        version: PlanFile::CURRENT_VERSION,
        carina_version: env!("CARGO_PKG_VERSION").to_string(),
        timestamp: "2026-06-25T00:00:00Z".to_string(),
        source_path: carina_core::paths::PersistedPath::new(project).unwrap(),
        source_identity: carina_core::paths::CanonicalPath::new(project).unwrap(),
        state_lineage: Some(state.lineage.clone()),
        state_serial: Some(state.serial),
        provider_configs: mock_saved_provider_configs(),
        backend_config: Some(BackendConfig {
            backend_type: "local".to_string(),
            attributes: (HashMap::<String, _>::from([(
                "path".to_string(),
                Value::Concrete(ConcreteValue::String("carina.state.json".into())),
            )]))
            .try_into()
            .unwrap(),
            attribute_spans: Default::default(),
        })
        .into(),
        plan: plan.to_snapshot(),
        sorted_resources: sorted_resources
            .iter()
            .cloned()
            .map(|resource| resolved(resource).into_inner())
            .map(|value| value.to_snapshot())
            .collect(),
        sorted_value_destroy_dependencies: sorted_resources
            .iter()
            .cloned()
            .map(|resource| {
                resolved(resource)
                    .persisted_value_destroy_dependencies()
                    .clone()
            })
            .collect(),
        sorted_explicit_destroy_dependencies: vec![Default::default(); sorted_resources.len()],
        unresolved_resources: sorted_resources
            .into_iter()
            .map(Resource::into_value_snapshot)
            .map(|value| value.to_snapshot())
            .collect(),
        compositions: vec![],
        data_sources: vec![],
        data_source_origins: vec![],
        data_source_values: vec![],
        current_states,
        upstream_snapshot: Default::default(),
        upstream_sources: vec![],
        wait_bindings: vec![],
    };
    record_with_mock_provider(contents)
}

#[test]
fn apply_saved_plan_deferred_replace_persists_new_child_and_siblings() {
    let scenario = Scenario::new();
    scenario.write_config();
    scenario.init();
    let state = scenario.seed_state();
    scenario.seed_mock_provider_state();
    let plan_path = scenario.write_plan(&state);

    let output = scenario.apply_plan(&plan_path);
    assert_success("carina apply plan", &output);

    let saved = load_state(&fs::read_to_string(&scenario.state_path).unwrap()).unwrap();
    let validation = saved
        .find_resource("mock", "test.resource", "validation_records[0]")
        .expect("new validation record state must be persisted");
    let identifier = validation.identifier().expect("replacement identifier");
    assert_ne!(identifier.as_str(), "old-validation-id");
    let provider: serde_json::Value =
        serde_json::from_slice(&fs::read(&scenario.mock_state_path).unwrap()).unwrap();
    assert!(provider["states"][identifier.as_str()].is_object());
    let mut identifiers = std::collections::BTreeSet::from([identifier.as_str()]);
    for name in ["load_balancer", "cert", "alias_record"] {
        let row = saved
            .find_resource("mock", "test.resource", name)
            .unwrap_or_else(|| panic!("sibling resource {name} must be persisted"));
        let identifier = row.identifier().expect("sibling provider identifier");
        assert!(provider["states"][identifier.as_str()].is_object());
        assert!(
            identifiers.insert(identifier.as_str()),
            "created objects must be distinct"
        );
    }
}

#[test]
fn apply_saved_plan_deposed_delete_renders_state_file_attributes() {
    let scenario = Scenario::new();
    scenario.write_config();
    scenario.init();

    let deposed_key = DeposedKey::new_unique();
    let mut state = StateFile::new();
    state.serial = 1;
    let mut row = ResourceState::try_applied("test.resource", "main", "mock", "main-current")
        .expect("fixture identifier is non-empty")
        .with_attribute("name", serde_json::json!("main-current"))
        .with_attribute("status", serde_json::json!("ACTIVE"));
    row.binding = Some(absolute_binding("main"));
    row.deposed.push(DeposedInstance::from_persisted_json(
        deposed_key.clone(),
        "main-old".to_string(),
        None,
        HashMap::from([
            ("name".to_string(), serde_json::json!("main-old")),
            ("status".to_string(), serde_json::json!("STALE")),
        ]),
        Default::default(),
    ));
    state
        .upsert_resource(row)
        .expect("test state setup must be valid");
    fs::write(
        &scenario.state_path,
        carina_core::utils::pretty_with_newline(&state).unwrap(),
    )
    .unwrap();
    fs::write(
        &scenario.mock_state_path,
        carina_core::utils::pretty_with_newline(&serde_json::json!({
            "version": 3,
            "states": {"main-current": {
                "name": "main-current",
                "status": "ACTIVE"
            }}
        }))
        .unwrap(),
    )
    .unwrap();

    let id = ResourceId::with_provider_identity("mock", "test.resource", "main", None);
    let mut plan = Plan::new();
    plan.add(Effect::Delete {
        id: carina_core::resource::ResolvedResourceId::new(id),
        identifier: AppliedIdentifier::new("main-old").expect("fixture identifier is non-empty"),
        generation: EffectGeneration::Deposed(deposed_key),
        directives: Directives::default(),
        binding: Some(absolute_binding("main")),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    let contents = PlanFileContents {
        version: PlanFile::CURRENT_VERSION,
        carina_version: env!("CARGO_PKG_VERSION").to_string(),
        timestamp: "2026-07-03T00:00:00Z".to_string(),
        source_path: carina_core::paths::PersistedPath::new(&scenario.project).unwrap(),
        source_identity: carina_core::paths::CanonicalPath::new(&scenario.project).unwrap(),
        state_lineage: Some(state.lineage.clone()),
        state_serial: Some(state.serial),
        provider_configs: mock_saved_provider_configs(),
        backend_config: Some(BackendConfig {
            backend_type: "local".to_string(),
            attributes: (HashMap::<String, _>::from([(
                "path".to_string(),
                Value::Concrete(ConcreteValue::String("carina.state.json".into())),
            )]))
            .try_into()
            .unwrap(),
            attribute_spans: Default::default(),
        })
        .into(),
        plan: plan.to_snapshot(),
        sorted_resources: vec![],
        sorted_value_destroy_dependencies: vec![],
        sorted_explicit_destroy_dependencies: vec![],
        unresolved_resources: vec![],
        compositions: vec![],
        data_sources: vec![],
        data_source_origins: vec![],
        data_source_values: vec![],
        current_states: vec![],
        upstream_snapshot: Default::default(),
        upstream_sources: vec![],
        wait_bindings: vec![],
    };
    let plan_file = record_with_mock_provider(contents);
    let plan_path = scenario.project.join("deposed-plan.json");
    fs::write(
        &plan_path,
        carina_core::utils::pretty_with_newline(&plan_file).unwrap(),
    )
    .unwrap();

    let output = scenario.apply_plan(&plan_path);
    assert_success("carina apply plan", &output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("(deposed main-old)"),
        "saved-plan display should mark the deposed delete:\n{stdout}"
    );
    assert!(
        stdout.contains("name: 'main-old'") && stdout.contains("status: 'STALE'"),
        "saved-plan display should render deposed attributes from state:\n{stdout}"
    );
}
