//! Build plan output from `tests/fixtures/plan_display` directories.
//!
//! Shared between the plan snapshot tests and the `plan-fixture` example
//! binary. It builds from fixture state without loading provider plugins or
//! performing live provider reads, so rendering works without installed
//! providers.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use carina_core::config_loader::load_configuration_with_config;
use carina_core::data_source_value::{DataSourceValue, DataSourceValues};
use carina_core::differ::Orphans;
use carina_core::executor::UnresolvedResource;
use carina_core::plan::Plan;
use carina_core::provider::{
    BoxFuture, ProviderFactory, ProviderInitialization, ProviderInstanceKey, ProviderRouter,
};
use carina_core::resource::{Current, ResolvedResource, ResourceId, SnapshotState, State};
use carina_core::schema::{
    AttributeSchema, AttributeType, DslTransform, ResourceSchema, SchemaRegistry, StructField,
    TypeIdentity, ValidatedResourceSchema,
};
use carina_state::{PublishedExports, StateFile, load_state};

use crate::commands::plan::compute_export_diffs;
use crate::commands::shared::state_writeback::persisted_directive_changes;
use crate::error::AppError;
use crate::moved_hint::{MovedBlockHints, detect_moved_block_hints};
use crate::plan_summary::PlanChangeSummary;
use crate::runtime::CommandRuntime;
use crate::wiring::{LoadedProviderFactory, ProviderLoad, ValidatedConfig};

/// Fixture root path relative to the `carina-cli` crate manifest.
const FIXTURE_SUBPATH: &str = "tests/fixtures/plan_display";

/// Minimal schema catalog for provider-less plan fixtures.
///
/// These schemas intentionally model the immutable inputs needed for anonymous
/// identity plus the schema-sensitive fields used by fixture diffing. Richer
/// provider-specific formatting/validation fixtures add local schemas below,
/// which take precedence over matching entries in this catalog.
fn fixture_schemas() -> Vec<(String, ValidatedResourceSchema)> {
    let create_only_string = |name| {
        AttributeSchema::optional(name, AttributeType::string())
            .create_only()
            .build()
    };
    let identity_string = |name| {
        AttributeSchema::optional(name, AttributeType::string())
            .create_only()
            .identity()
            .build()
    };
    let aws = |schema| ("aws".to_string(), schema);
    let awscc = |schema| ("awscc".to_string(), schema);
    let schemas = vec![
        aws(ResourceSchema::new("acm.Certificate")
            .attribute(create_only_string("domain_name"))
            .attribute(
                AttributeSchema::provider_populated(
                    "domain_validation_options",
                    AttributeType::list(AttributeType::struct_(
                        "DomainValidation",
                        vec![
                            StructField::provider_populated("domain_name", AttributeType::string())
                                .build(),
                            StructField::provider_populated(
                                "resource_record",
                                AttributeType::struct_(
                                    "ResourceRecord",
                                    vec![
                                        StructField::provider_populated(
                                            "name",
                                            AttributeType::string(),
                                        )
                                        .build(),
                                        // The real provider uses a string enum here. The
                                        // provider-less fixture catalog keeps the nested
                                        // value as a string; RecordSet.type below carries
                                        // the enum needed at the create-only match seam.
                                        StructField::provider_populated(
                                            "type",
                                            AttributeType::string(),
                                        )
                                        .build(),
                                        StructField::provider_populated(
                                            "value",
                                            AttributeType::string(),
                                        )
                                        .build(),
                                    ],
                                ),
                            )
                            .build(),
                        ],
                    )),
                )
                .build(),
            )),
        aws(ResourceSchema::new("acm.CertificateValidation")
            .attribute(create_only_string("certificate_arn"))
            .attribute(create_only_string("validation_record_id"))),
        aws(ResourceSchema::new("iam.Role")
            .attribute(identity_string("role_name"))
            .with_unique_name_attribute("role_name")),
        aws(ResourceSchema::new("route53.RecordSet")
            .attribute(create_only_string("hosted_zone_id"))
            .attribute(create_only_string("name"))
            .attribute(
                AttributeSchema::optional("type", fixture_route53_record_type())
                    .create_only()
                    .build(),
            )),
        aws(ResourceSchema::new("s3.Bucket").attribute(create_only_string("bucket_name"))),
        awscc(ResourceSchema::new("ec2.RouteTable").attribute(create_only_string("vpc_id"))),
        awscc(
            ResourceSchema::new("ec2.SecurityGroup")
                .attribute(create_only_string("group_name"))
                .attribute(create_only_string("vpc_id")),
        ),
        awscc(
            ResourceSchema::new("ec2.Subnet")
                .attribute(create_only_string("availability_zone"))
                .attribute(create_only_string("cidr_block"))
                .attribute(create_only_string("vpc_id")),
        ),
        awscc(
            ResourceSchema::new("ec2.Vpc")
                .attribute(create_only_string("cidr_block"))
                .attribute(
                    AttributeSchema::optional("instance_tenancy", fixture_instance_tenancy_type())
                        .build(),
                )
                .attribute(
                    AttributeSchema::optional("enable_dns_support", AttributeType::bool()).build(),
                )
                .attribute(
                    AttributeSchema::optional("tags", AttributeType::map(AttributeType::string()))
                        .build(),
                ),
        ),
        awscc(
            ResourceSchema::new("elasticloadbalancingv2.Listener")
                .attribute(
                    AttributeSchema::optional(
                        "default_actions",
                        AttributeType::list(AttributeType::struct_(
                            "Action",
                            vec![
                                StructField::optional(
                                    "authenticate_oidc_config",
                                    AttributeType::struct_(
                                        "AuthenticateOidcConfig",
                                        vec![
                                            StructField::optional(
                                                "issuer",
                                                AttributeType::string(),
                                            )
                                            .build(),
                                            StructField::optional(
                                                "client_secret",
                                                AttributeType::string(),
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
                .attribute(AttributeSchema::optional("ssl_policy", AttributeType::string()).build())
                .attribute(
                    AttributeSchema::optional("port", AttributeType::int())
                        .create_only()
                        .build(),
                ),
        ),
        awscc(
            ResourceSchema::new("iam.Role")
                .attribute(identity_string("role_name"))
                .with_unique_name_attribute("role_name"),
        ),
        awscc(
            ResourceSchema::new("issue3885.Role")
                .attribute(create_only_string("role_name"))
                .attribute(
                    AttributeSchema::provider_populated("arn", AttributeType::string()).build(),
                ),
        ),
        awscc(
            ResourceSchema::new("iam.RolePolicy")
                .attribute(create_only_string("policy_name"))
                .attribute(create_only_string("role_name"))
                .attribute(
                    AttributeSchema::optional("policy_document", AttributeType::string()).build(),
                ),
        ),
        awscc(
            ResourceSchema::new("logs.LogGroup")
                .attribute(identity_string("log_group_name"))
                .with_unique_name_attribute("log_group_name"),
        ),
        awscc(ResourceSchema::new("s3.Bucket").attribute(create_only_string("bucket_name"))),
        awscc(
            ResourceSchema::new("sso.Assignment")
                .attribute(create_only_string("instance_arn"))
                .attribute(create_only_string("permission_set_arn"))
                .attribute(create_only_string("principal_id"))
                .attribute(create_only_string("principal_type"))
                .attribute(create_only_string("target_id"))
                .attribute(create_only_string("target_type")),
        ),
        awscc(
            ResourceSchema::new("test.Widget")
                .attribute(create_only_string("external_name"))
                .attribute(
                    AttributeSchema::optional("b", AttributeType::list(AttributeType::string()))
                        .build(),
                ),
        ),
    ];
    schemas
        .into_iter()
        .map(|(provider, schema)| {
            (
                provider,
                schema.validate().expect("fixture schema must be valid"),
            )
        })
        .collect()
}

/// Comparison evidence for fixture renderers that build rows on demand.
pub struct FixtureReferences(carina_core::references::ResolvedReferences);

impl FixtureReferences {
    pub fn for_display(&self) -> carina_core::detail_rows::DetailComparisons<'_> {
        carina_core::detail_rows::DetailComparisons::Planning(&self.0)
    }
}

/// Complete output of fixture-based plan construction.
pub struct FixturePlan {
    pub classified: Option<carina_core::classified_plan::ClassifiedPlan>,
    pub data_source_values: DataSourceValues,
    pub plan: Plan,
    pub checked: Option<carina_core::input_rules::InputCheckedPlan>,
    pub references: FixtureReferences,
    pub moved_hints: MovedBlockHints,
    /// Resolved desired resources, including unchanged resources omitted from
    /// `plan.effects()`. Plan-image tests use these to retain only unchanged
    /// connectors between changed nodes.
    pub desired_resources: Vec<ResolvedResource>,
    /// Pre-resolution resource snapshots paired to `desired_resources`.
    pub unresolved_resources: Vec<UnresolvedResource>,
    pub compositions: Vec<carina_core::resource::LiveComposition>,
    pub managed_current: HashMap<ResourceId, Current>,
    pub data_source_states: HashMap<ResourceId, SnapshotState>,
    pub state_file: Option<StateFile>,
    pub schemas: SchemaRegistry,
    pub moved_origins: HashMap<ResourceId, ResourceId>,
    pub deferred_for_expressions: carina_core::parser::ResolvedDeferredForExpressions,
    pub export_params: Vec<carina_core::parser::ExpandedInferredExportParam>,
    pub resolved_export_params: carina_core::validation::ExportsCheckedPreApply<
        carina_core::parser::ExpandedInferredExportParam,
    >,
    /// Per-resource user-authoring trees lifted from the fixture's
    /// `carina.state.json`. Forwarded to `format_plan` so server-side
    /// default fields the user never wrote do not surface in plan
    /// output (refs awscc#206).
    pub prev_explicit: HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    /// Plan-scoped lineage of leaf nodes back to their composition
    /// call sites — surfaced here so fixture-based snapshot tests
    /// can render the composition-group header the same way the
    /// real `carina plan` command does (carina#3322).
    pub expansion_trace: carina_core::resource::ExpansionTrace,
}

impl FixturePlan {
    pub async fn prepare_display(
        &self,
        detail: carina_core::detail_rows::DetailLevel,
        provider: &ProviderRouter,
    ) -> carina_core::provider::HostResult<Option<carina_core::detail_rows::PreparedPlanDisplay>>
    {
        let Some(classified) = &self.classified else {
            return Ok(None);
        };
        let historical = classified.historical().clone();
        carina_core::references::ReferencePreparation::default()
            .display(
                classified,
                &self.references.0,
                historical,
                detail,
                &self.schemas,
                &self.prev_explicit,
                provider,
            )
            .await
            .map(|display| Some(display.value))
    }
}

/// Build an explicitly scoped provider router for rendering a hand-built plan.
pub fn provider_router_for_plan<S>(
    runtime: &crate::runtime::CommandRuntime,
    plan: &Plan<S>,
) -> Result<ProviderRouter, AppError> {
    let mut file = carina_core::parser::ExpandedFile::<()>::default();
    file.resources = plan
        .effects()
        .iter()
        .filter_map(|effect| match effect.as_resource_ref() {
            Some(carina_core::parser::ResourceRef::Resource(resource)) => {
                let mut desired = carina_core::resource::Resource::from_id(resource.id.clone());
                desired.attributes = resource.attributes.clone();
                Some(desired)
            }
            _ => None,
        })
        .collect();
    let admission = carina_core::validation::ResolvedFile::for_test(file).provider_plan();
    let instances = plan
        .effects()
        .iter()
        .map(|effect| ProviderInstanceKey::from(effect.resource_id()))
        .collect::<std::collections::BTreeSet<_>>();
    let mut provider = ProviderRouter::new();
    for instance in instances {
        let initialized = futures::executor::block_on(
            carina_core::provider::ProviderBoundary::initialize_for_test(
                runtime.builtin_mock()?,
                &admission.test_session(instance.provider(), instance.provider_instance(), None),
            ),
        )?;
        provider.add_provider_instance(instance, initialized);
    }
    Ok(provider)
}

/// Build a plan from a fixture directory name (e.g. "all_create"). Resolves
/// the fixture under `CARGO_MANIFEST_DIR/tests/fixtures/plan_display/<name>`.
#[cfg(test)]
pub fn build_plan_from_fixture_name(
    runtime: &CommandRuntime,
    fixture_dir: &str,
) -> Result<FixturePlan, AppError> {
    build_plan_from_fixture_name_using(runtime, fixture_dir, LoadedProviderFactory::for_test)
}

/// Build a fixture plan with caller-supplied, identity-carrying factories.
pub fn build_plan_from_fixture_name_using<F>(
    runtime: &CommandRuntime,
    fixture_dir: &str,
    load_factories: F,
) -> Result<FixturePlan, AppError>
where
    F: Fn(Vec<Box<dyn ProviderFactory>>) -> Vec<LoadedProviderFactory>,
{
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let fixture_path = PathBuf::from(format!(
        "{}/{}/{}",
        manifest_dir, FIXTURE_SUBPATH, fixture_dir
    ));
    build_plan_from_fixture_path_using(runtime, &fixture_path, load_factories)
}

/// Build the exact non-destroy display summary for a fixture, including its
/// state-aware export diff and residual deferred-for entries.
pub fn build_fixture_plan_change_summary(fixture: &FixturePlan) -> PlanChangeSummary {
    let current_exports = fixture
        .state_file
        .as_ref()
        .map(|state| state.exports.clone())
        .unwrap_or_default();
    let export_changes = compute_export_diffs(&fixture.resolved_export_params, &current_exports);
    let directive_changes = persisted_directive_changes(
        fixture.state_file.as_ref(),
        &fixture.desired_resources,
        &fixture.plan,
    );
    PlanChangeSummary::new(
        fixture
            .classified
            .as_ref()
            .expect("diagnostic fixtures have no display summary"),
        &export_changes,
        &fixture.deferred_for_expressions,
        &directive_changes,
    )
}

/// Build a plan from an absolute fixture path. Loads the configuration,
/// validates with `skip_resource_validation=true` (no provider plugin load),
/// and produces a provider-less fixture plan from the persisted state.
#[cfg(test)]
pub fn build_plan_from_fixture_path(
    runtime: &CommandRuntime,
    fixture_path: &Path,
) -> Result<FixturePlan, AppError> {
    build_plan_from_fixture_path_using(runtime, fixture_path, LoadedProviderFactory::for_test)
}

/// Build a fixture plan with caller-supplied, identity-carrying factories.
pub fn build_plan_from_fixture_path_using<F>(
    runtime: &CommandRuntime,
    fixture_path: &Path,
    load_factories: F,
) -> Result<FixturePlan, AppError>
where
    F: Fn(Vec<Box<dyn ProviderFactory>>) -> Vec<LoadedProviderFactory>,
{
    let builtin_mock = runtime.builtin_mock()?;
    let fixture_pathbuf = fixture_path.to_path_buf();
    let state_path = fixture_path.join(carina_state::LocalBackend::DEFAULT_STATE_FILE);

    let project = carina_core::paths::ResolvedPath::new(&fixture_pathbuf).unwrap();
    let loaded = load_configuration_with_config(
        &project,
        &carina_core::parser::ProviderContext::new(runtime.environment().clone()),
        &SchemaRegistry::new(),
    )?;
    let duplicate_declarations = loaded.duplicate_declarations;
    let unresolved_parsed = loaded.unresolved_parsed;
    let parsed = loaded.parsed;
    let base_dir = &project;
    // Fixture planning deliberately skips loading provider artifacts. Supply
    // only the enum metadata validation needs here: the full fixture schema
    // catalog would assign anonymous identities earlier than the real plan
    // path and make the harness observe the wrong inputs.
    let validation_providers = ProviderLoad::for_fixture_with_additional_schemas(
        runtime,
        load_factories(fixture_provider_config_factories()),
        &parsed.providers,
        fixture_validation_enum_schemas(&fixture_pathbuf),
    );
    let validation_config = validation_providers.validate_config_pair(
        parsed,
        unresolved_parsed,
        base_dir,
        true,
        &duplicate_declarations,
    )?;
    let canonical_resources = validation_config.into_resources_for_fixture();
    let provider_configs = canonical_resources.parsed().providers.clone();
    let mut state_file: Option<StateFile> = if state_path.exists() {
        let json = std::fs::read_to_string(&state_path).unwrap();
        // Fixtures use the same current-state loader as backend reads.
        Some(load_state(&json).unwrap())
    } else {
        None
    };

    // This fixture intentionally uses a second, fuller schema context for
    // planning; the test-only constructor marks that separately assembled
    // context as the fixture's validated execution wiring.
    let mut fixture_schemas = fixture_schemas();
    for resource in canonical_resources.parsed().iter_all_resources() {
        for (owner, schema) in &mut fixture_schemas {
            if owner == &resource.id().provider
                && schema.as_schema().resource_type() == resource.id().resource_type
            {
                *schema = match &resource {
                    carina_core::parser::ResourceRef::Resource(resource) => {
                        schema.with_fixture_attributes(&resource.attributes)
                    }
                    carina_core::parser::ResourceRef::DataSource(resource) => {
                        schema.with_fixture_attributes(&resource.attributes)
                    }
                    carina_core::parser::ResourceRef::Deferred { resource, .. } => {
                        schema.with_fixture_attributes(resource.attributes())
                    }
                    carina_core::parser::ResourceRef::LiveComposition(_) => schema.clone(),
                };
            }
        }
    }
    let mut validated_config = ValidatedConfig::for_fixture_with_additional_schemas(
        runtime,
        canonical_resources,
        load_factories(fixture_provider_factories(&fixture_pathbuf)),
        &provider_configs,
        fixture_schemas,
    );
    if fixture_pathbuf.file_name().is_some_and(|name| {
        name == "moved_claims_precede_heuristics"
            || name == "anonymous_old_identity_name_override"
            || name == "anonymous_old_identity_update"
            || name == "anonymous_loop_insert_before"
            || name == "anonymous_loop_reorder"
            || name == "anonymous_loop_delete_earlier"
            || name == "anonymous_loop_sibling_files"
            || name == "anonymous_loop_same_tail"
            || name == "anonymous_if_legacy"
            || name == "anonymous_loop_deferred_map"
            || name == "anonymous_loop_module_call"
            || name == "anonymous_loop_claimed_legacy"
            || name == "anonymous_loop_new_id_exists"
    }) {
        // These fixtures exercise pre-refresh anonymous reconciliation, so
        // compute their desired addresses before claims and move detection.
        let errors = validated_config
            .compute_anonymous_identifiers_for_fixture(&provider_configs)
            .unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }
    let crate::wiring::StateBlockResolution {
        claims: state_block_claims,
        targets: resolved_state_block_targets,
    } = validated_config.reconcile_identities_with_state(&state_file);
    let (wiring, canonical_resources) = validated_config.context_and_resources();
    let parsed = canonical_resources.parsed();

    // carina#3181: `parsed.resources` is managed-only; data sources live
    // in `parsed.data_sources`. Only managed resources are dependency-
    // sorted.
    let data_sources: Vec<carina_core::resource::DataSource> = parsed.data_sources.clone();
    if let Some(sf) = state_file.as_mut() {
        sf.remove_legacy_data_source_rows(&data_sources);
    }
    let expansion_prelude = crate::wiring::DeferredForExpansionPrelude::new(
        canonical_resources,
        &resolved_state_block_targets.removed_from,
        &state_file,
        wiring.schemas(),
    )
    .expect("fixture deferred-for prelude must resolve");

    // Fixture plans use the same missing-state contract as the CLI loader.
    let mut remote_bindings: carina_core::upstream_exports::AdmittedRemoteBindings =
        Default::default();
    for us in &parsed.upstream_states {
        let dir = base_dir.join(&us.source).unwrap();
        let state_path = dir
            .join(carina_state::LocalBackend::DEFAULT_STATE_FILE)
            .unwrap();
        let exports = state_path
            .read()
            .ok()
            .map(|bytes| PublishedExports::from_state_bytes(&bytes))
            .transpose()?
            .ok_or_else(|| {
                AppError::Config(format!(
                    "upstream_state '{}': no state found at {}",
                    us.binding,
                    dir.display()
                ))
            })?;
        let bindings = carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::ProviderContext::new(runtime.environment().clone()),
            |session| {
                carina_core::upstream_exports::ResolvedUpstreamSource::for_test(
                    us.binding.as_str(),
                    None,
                )
                .decode_and_admit(
                    exports
                        .values()
                        .iter()
                        .map(|(key, value)| (key.clone(), value)),
                    session,
                )
                .map_err(|error| AppError::UpstreamExportAdmission(Box::new(error)))
            },
        )?;
        remote_bindings.insert(us.binding.to_string(), bindings);
    }
    let resolved_provider_configs = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(runtime.environment().clone()),
        |session| {
            carina_core::parser::resolve_provider_attributes_with_remote(
                parsed,
                &remote_bindings,
                session,
                &carina_core::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .expect("fixture provider configs must resolve");
    carina_core::validation::deferred_types::with_session_for_test(
        wiring.provider_context(),
        |session| carina_core::resolver::resolve_loaded_inputs(parsed, &remote_bindings, session),
    )
    .map_err(AppError::ValueResolution)?;
    let raw_provider_configs = resolved_provider_configs.as_provider_configs();
    // Fixture planning still follows the production comparison path: every
    // resource route has an initialized provider and an explicit scope.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("failed to build tokio runtime for fixture providers");
    let mut provider_router = ProviderRouter::new();
    for factory in wiring.factories() {
        let resolved_config = resolved_provider_configs.provider_or_implicit(factory.name());
        let config = rt
            .block_on(async {
                carina_core::executor::prepare_provider_ready_config(
                    factory.as_ref(),
                    resolved_config.as_ref(),
                )
            })
            .expect("fixture provider config unexpectedly failed validation");
        provider_router.add_initialized_normalizer(
            rt.block_on(
                carina_core::provider::ProviderBoundary::initialize_normalizer_for_test(
                    factory.as_ref(),
                    &validated_config.provider_plan().test_session(
                        factory.name(),
                        None,
                        Some(&config),
                    ),
                ),
            )
            .expect("fixture normalizer creation unexpectedly failed"),
        );
        provider_router.add_provider(
            factory.name().to_string(),
            rt.block_on(
                carina_core::provider::ProviderBoundary::initialize_for_test(
                    builtin_mock,
                    &validated_config
                        .provider_plan()
                        .test_session(factory.name(), None, None),
                ),
            )
            .expect("fixture provider initializes through its session"),
        );
    }
    // Built-in fixture providers (notably `mock`) do not have a loaded
    // factory, so the loop above cannot register their routes. Register every
    // exact route named by provider configuration or fixture resources; this
    // also keeps named instances aligned with the ResourceId used later by
    // comparison resolution.
    let fixture_routes = raw_provider_configs
        .iter()
        .map(ProviderInstanceKey::from)
        .chain(
            parsed
                .resources
                .iter()
                .map(|resource| ProviderInstanceKey::from(&resource.id)),
        )
        .chain(
            data_sources
                .iter()
                .map(|resource| ProviderInstanceKey::from(&resource.id)),
        )
        .collect::<BTreeSet<_>>();
    for route in fixture_routes {
        let initialized = rt
            .block_on(
                carina_core::provider::ProviderBoundary::initialize_for_test(
                    builtin_mock,
                    &validated_config.provider_plan().test_session(
                        route.provider(),
                        route.provider_instance(),
                        None,
                    ),
                ),
            )
            .expect("fixture route initializes through its session");
        provider_router.add_provider_instance(route, initialized);
    }
    let expansion_prelude = expansion_prelude
        .detect_moves(
            wiring,
            &provider_router,
            &data_sources,
            raw_provider_configs,
            &state_block_claims,
        )
        .expect("fixture automatic moves must resolve");
    let sorted_resources = expansion_prelude.sorted_resources();

    let mut managed_current: HashMap<ResourceId, Current> = HashMap::new();
    let mut data_source_states: HashMap<ResourceId, State> = HashMap::new();
    let mut orphans = Orphans::new();
    if state_file.is_some() {
        for resource in sorted_resources {
            let (loaded_id, current) = expansion_prelude.build_current(&resource.id);
            managed_current.insert(loaded_id, current);
        }
        data_source_states.extend(data_sources.iter().map(|source| {
            (
                source.id.clone(),
                State::<carina_core::resource::NoPlaceholder>::not_found(source.id.clone()),
            )
        }));

        orphans = expansion_prelude
            .loaded_orphans(
                data_sources
                    .iter()
                    .map(|data_source| data_source.id.clone()),
            )
            .into_plan_orphans();
    } else {
        for resource in sorted_resources {
            managed_current.insert(resource.id.clone(), Current::absent(resource.id.clone()));
        }
        for ds in &data_sources {
            data_source_states.insert(
                ds.id.clone(),
                State::<carina_core::resource::NoPlaceholder>::not_found(ds.id.clone()),
            );
        }
    }
    // Optional address-selected responses are fixture data, not provider I/O.
    let seed_path = fixture_path.join("mock-provider-state.json");
    if seed_path.exists() {
        let seed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(seed_path).expect("read fixture mock responses"))
                .expect("fixture mock response JSON");
        for source in &data_sources {
            let address = format!(
                "{}.{}",
                source.id.resource_type,
                source.id.identity_display()
            );
            if let Some(attributes) = seed["data_sources"][&address].as_object() {
                let attributes = attributes
                    .iter()
                    .map(|(key, value)| {
                        let value: carina_core::value::PersistedValue =
                            serde_json::from_value(value.clone())
                                .expect("fixture persisted output");
                        (
                            key.clone(),
                            value
                                .decode()
                                .expect("fixture output is available")
                                .to_value_at(format!("{address}.{key}"))
                                .expect("fixture output is executable"),
                        )
                    })
                    .collect();
                let attributes =
                    carina_provider_mock::protect_data_source_outputs(&source.id, attributes);
                data_source_states.insert(
                    source.id.clone(),
                    State::existing(source.id.clone(), attributes),
                );
            }
        }
    }
    let deferred_inputs = crate::wiring::classify_apply_time_data_source_read_inputs(
        &data_sources,
        sorted_resources,
        &managed_current,
    );
    let data_source_values = DataSourceValues::from_data_sources(&data_sources, |source| {
        match deferred_inputs.get(&source.id) {
            Some(inputs) => DataSourceValue::deferred_to_apply(inputs.clone()),
            None => DataSourceValue::read(
                data_source_states
                    .get(&source.id)
                    .expect("fixture initialized every source")
                    .to_snapshot(),
            ),
        }
    });

    // Fixtures have no provider/upstream I/O phase. Loops rooted in loaded
    // managed state or seeded completed reads can materialize here; keep every other loop as
    // a display residual instead of turning it into an executable deferred
    // create. This stays fixture-only because production must retain those
    // deferred creates for apply-time expansion.
    let managed_bindings: HashSet<carina_core::resource::AbsoluteBindingAddress> =
        expansion_prelude
            .sorted_resources()
            .iter()
            .filter_map(|resource| resource.binding.clone())
            .chain(
                data_source_values
                    .iter()
                    .filter_map(|(source, value)| match value {
                        DataSourceValue::Read(state) if state.exists => source.binding.clone(),
                        DataSourceValue::Read(_state) => None,
                        DataSourceValue::DeferredToApply(_inputs) => None,
                        DataSourceValue::BlockedByPlanError => None,
                    }),
            )
            .collect();
    let (non_managed_deferred_for, _managed_deferred_for) = parsed
        .deferred_for_expressions()
        .clone()
        .partition(|deferred| {
            !deferred
                .root_bindings()
                .iter()
                .any(|binding| managed_bindings.contains(binding))
        });
    let reconciled_expansion = expansion_prelude
        .bind_projected_phase1_state(managed_current, orphans, HashSet::new())
        .reconcile_addresses(
            runtime.color_mode(),
            parsed,
            crate::wiring::DeferredForWarningPolicy::Print,
        )
        .expect("fixture move routes must match their loaded current states");
    let prepared_expansion = reconciled_expansion.seal(data_source_values);
    let mut validated_expansion = validated_config
        .expand_deferred_for_plan(
            prepared_expansion,
            &remote_bindings,
            crate::wiring::DeferredForWarningPolicy::Print,
            &provider_router,
        )
        .expect("fixture deferred-for expansion failed");
    validated_expansion.retain_fixture_deferred_for(&managed_bindings, non_managed_deferred_for);
    let parsed = validated_expansion.resources().parsed();
    let export_params = parsed.export_params.clone();
    let expansion_trace = parsed.expansion_trace.clone();
    let export_wait_aliases: Vec<carina_core::binding_index::WaitAliasSpec> = parsed
        .wait_bindings
        .iter()
        .map(carina_core::binding_index::WaitAliasSpec::from)
        .collect();
    let schemas = validated_expansion.context().schemas().clone();
    let post_expansion = {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("failed to build tokio runtime for post-expansion plan construction");
        let validated_expansion = match state_file.as_ref() {
            Some(state_file) => rt
                .block_on(
                    validated_expansion
                        .settle_expanded_children_from_cache(&provider_router, state_file),
                )
                .expect("fixture expanded-child cached-state restore must succeed"),
            None => validated_expansion.settle_expanded_children_absent(),
        };
        rt.block_on(
            validated_expansion.finish_post_expansion_plan::<crate::wiring::PlanMode>(
                crate::wiring::PostExpansionPlanEnvironment {
                    data_sources: &data_sources,
                    provider: &provider_router,
                    normalizer: &provider_router,
                    provider_configs: raw_provider_configs,
                    remote_bindings: &remote_bindings,
                    state_file: &carina_state::ObservedStateFile::for_test(state_file.clone()),
                    state_block_claims: &state_block_claims,
                    resolved_state_block_targets: &resolved_state_block_targets,
                    preparation_errors: None,
                },
                crate::wiring::RowRequest::None,
            ),
        )
        .expect("fixture post-expansion plan construction must succeed")
    };
    Ok(match post_expansion {
        crate::wiring::PostExpansionOutcome::Diagnostics(diagnostics) => {
            let (artifacts, plan) = diagnostics.into_parts();
            let crate::wiring::PostExpansionArtifacts {
                expanded_resources: validated_expansion,
                residual_deferred_for,
                compositions,
                data_sources: _,
                managed_current,
                data_source_values,
                moved_origins,
                prev_explicit,
                wait_aliases: _,
            } = artifacts;

            let moved_hints =
                detect_moved_block_hints(&plan, &managed_current, &schemas, &provider_router)
                    .expect("fixture moved-hint comparisons must resolve");
            let references = FixtureReferences(carina_core::references::prepare_empty_for_tests());
            FixturePlan {
                classified: None,
                data_source_values: data_source_values.clone(),
                plan,
                checked: None,
                references,
                moved_hints,
                // Error plans abort before resolved-resource and export consumers.
                desired_resources: Vec::new(),
                unresolved_resources: Vec::new(),
                compositions,
                managed_current,
                data_source_states: data_source_values.read_states_map(),
                state_file,
                schemas,
                moved_origins,
                deferred_for_expressions: residual_deferred_for,
                export_params,
                resolved_export_params:
                    carina_core::validation::deferred_types::with_session_for_test(
                        validated_expansion.context().provider_context(),
                        |session| {
                            carina_core::validation::check_export_values_pre_apply(
                                &[],
                                &carina_core::binding_index::ResolvedBindings::default(),
                                session,
                                carina_core::parser::retained::ProjectedPhase::plan_context::<
                                    carina_core::resource::NoPlaceholder,
                                    carina_core::resource::AbsoluteBindingAddress,
                                >(
                                    &carina_core::resource::knowledge::KnowledgeContext::plan(
                                        &carina_core::binding_index::ResolvedBindings::default(),
                                    ),
                                ),
                            )
                        },
                    )
                    .expect("empty exports are checked"),
                prev_explicit,
                expansion_trace,
            }
        }
        crate::wiring::PostExpansionOutcome::Planned(crate::wiring::PostExpansionPlan {
            plan,
            artifacts,
            resources:
                crate::wiring::PostExpansionResolvedResources {
                    resolved: resolved_resources,
                    unresolved: unresolved_resources,
                    name_override_cleanup: _,
                },
        }) => {
            let crate::wiring::PostExpansionArtifacts {
                expanded_resources: validated_expansion,
                residual_deferred_for,
                compositions,
                data_sources: _,
                managed_current,
                data_source_values,
                moved_origins,
                prev_explicit,
                wait_aliases: _,
            } = artifacts;

            let classified = plan.classified().clone();
            let (checked, references) = match plan {
                crate::wiring::PlannedPlan::Unrendered { plan, references } => {
                    (plan.into_checked(), FixtureReferences(references))
                }
                crate::wiring::PlannedPlan::Rendered {
                    plan, references, ..
                } => (plan.into_checked(), FixtureReferences(references)),
            };
            let plan = checked.plan().clone().into_unadmitted();
            let moved_hints =
                detect_moved_block_hints(&plan, &managed_current, &schemas, &provider_router)
                    .expect("fixture moved-hint comparisons must resolve");
            let resources_for_exports = resolved_resources
                .iter()
                .map(|resource| resource.as_inner().clone())
                .collect::<Vec<_>>();
            let resolved_export_params = crate::commands::plan::check_exports_pre_apply(
                crate::commands::plan::CheckExportsPreApplyInput {
                    export_params: &export_params,
                    resources: &resources_for_exports,
                    compositions: &compositions,
                    managed_current: &managed_current,
                    data_source_values: &data_source_values,
                    remote_bindings: &remote_bindings,
                    state_file: state_file.as_ref(),
                    plan: &plan,
                    schemas: &schemas,
                    wait_aliases: &export_wait_aliases,
                    provider_context: validated_expansion.context().provider_context(),
                },
            )
            .expect("fixture exports must resolve without secrets");

            FixturePlan {
                classified: Some(classified),
                data_source_values: data_source_values.clone(),
                plan,
                checked: Some(checked),
                references,
                moved_hints,
                desired_resources: resolved_resources,
                unresolved_resources,
                compositions,
                managed_current,
                data_source_states: data_source_values.into_read_states(),
                state_file,
                schemas,
                moved_origins,
                deferred_for_expressions: residual_deferred_for,
                export_params,
                resolved_export_params,
                prev_explicit,
                expansion_trace,
            }
        }
    })
}

fn fixture_provider_factories(fixture_path: &Path) -> Vec<Box<dyn ProviderFactory>> {
    let mut factories: Vec<Box<dyn ProviderFactory>> =
        match fixture_path.file_name().and_then(|name| name.to_str()) {
            Some("dynamic_enum_az_no_diff") => vec![Box::new(DynamicEnumFixtureFactory)],
            Some("enum_display") => vec![Box::new(EnumDisplayFixtureFactory)],
            Some("list_diff_best_first_mid_insert") => {
                vec![Box::new(BestFirstPairingFixtureFactory)]
            }
            Some("moved_claims_precede_heuristics") => {
                vec![Box::new(MovedClaimsPrecedeHeuristicsFixtureFactory)]
            }
            Some("plan_image_anonymous") => vec![Box::new(PlanImageFixtureFactory)],
            Some("plan_image_module_cascade" | "plan_image_reference_layout") => {
                vec![Box::new(PlanImageFixtureFactory)]
            }
            Some("anonymous_create_only_rekey")
            | Some("anonymous_old_identity_name_override")
            | Some("replace_create_only")
            | Some("replace_with_non_forcing_diffs") => {
                vec![Box::new(ReplaceCreateOnlyFixtureFactory)]
            }
            Some("route53_hosted_zone_name_strip_suffix_no_diff") => {
                vec![Box::new(Route53HostedZoneFixtureFactory)]
            }
            Some("resolved_value_constraint_multifile") => {
                vec![Box::new(ResolvedValueConstraintFixtureFactory)]
            }
            _ => vec![],
        };

    // Most display fixtures intentionally omit real provider artifacts. Their
    // provider blocks still use typed Region enum syntax, so model that small
    // piece of provider metadata instead of allowing an unresolved identifier
    // through the harness. A fixture-specific factory wins when present.
    for provider in ["aws", "awscc"] {
        if !factories.iter().any(|factory| factory.name() == provider) {
            factories.push(Box::new(FixtureProviderConfigFactory { provider }));
        }
    }
    factories
}

fn fixture_provider_config_factories() -> Vec<Box<dyn ProviderFactory>> {
    vec![
        Box::new(FixtureProviderConfigFactory { provider: "aws" }),
        Box::new(FixtureProviderConfigFactory { provider: "awscc" }),
    ]
}

fn fixture_validation_enum_schemas(fixture_path: &Path) -> Vec<(String, ValidatedResourceSchema)> {
    let mut schemas = match fixture_path.file_name().and_then(|name| name.to_str()) {
        Some("dynamic_enum_az_no_diff") => vec![(
            "fixture".to_string(),
            ResourceSchema::new("network.Subnet").attribute(
                AttributeSchema::required("availability_zone", fixture_zone_name_type()).build(),
            ),
        )],
        Some("enum_display" | "no_changes_enum") => vec![(
            "awscc".to_string(),
            ResourceSchema::new("ec2.Vpc")
                .attribute(
                    AttributeSchema::required("cidr_block", AttributeType::string())
                        .create_only()
                        .build(),
                )
                .attribute(
                    AttributeSchema::required("instance_tenancy", fixture_instance_tenancy_type())
                        .build(),
                ),
        )],
        _ => Vec::new(),
    };
    schemas.push((
        "aws".to_string(),
        ResourceSchema::new("route53.RecordSet").attribute(
            AttributeSchema::optional("type", fixture_route53_record_type())
                .create_only()
                .build(),
        ),
    ));
    schemas
        .into_iter()
        .map(|(provider, schema)| {
            (
                provider,
                schema
                    .validate()
                    .expect("fixture validation schema must be valid"),
            )
        })
        .collect()
}

fn fixture_region_attribute_types(provider: &str) -> carina_core::schema::ValidatedConfigSchema {
    carina_core::schema::ValidatedConfigSchema::validate(BTreeMap::from([(
        "region".to_string(),
        AttributeType::enum_(
            TypeIdentity::new(Some(provider), Vec::<String>::new(), "Region"),
            None,
            vec![],
            None,
            Some(DslTransform::HyphenToUnderscore),
        ),
    )]))
    .expect("fixture provider config schema must be valid")
}

fn fixture_instance_tenancy_type() -> AttributeType {
    AttributeType::enum_(
        TypeIdentity::new(Some("awscc"), ["ec2", "Vpc"], "InstanceTenancy"),
        Some(vec![
            "default".to_string(),
            "dedicated".to_string(),
            "host".to_string(),
        ]),
        vec![],
        None,
        None,
    )
}

fn fixture_route53_record_type() -> AttributeType {
    AttributeType::enum_(
        TypeIdentity::new(Some("aws"), ["route53"], "RecordType"),
        Some(vec!["CNAME".to_string()]),
        vec![("CNAME".to_string(), "cname".to_string())],
        None,
        None,
    )
}

fn fixture_zone_name_type() -> AttributeType {
    AttributeType::enum_(
        TypeIdentity::new(
            Some("fixture"),
            vec!["network".to_string(), "Subnet".to_string()],
            "ZoneName",
        ),
        None,
        vec![],
        None,
        Some(DslTransform::HyphenToUnderscore),
    )
}

struct FixtureProviderConfigFactory {
    provider: &'static str,
}

impl ProviderFactory for FixtureProviderConfigFactory {
    fn name(&self) -> &str {
        self.provider
    }

    fn display_name(&self) -> &str {
        "Fixture provider config schema"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, carina_core::provider::ProviderResult<ProviderInitialization>> {
        Box::pin(async { unreachable!("plan fixture does not instantiate providers") })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            fixture_region_attribute_types(self.provider),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = Vec::new();
        schema_drafts
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("factory test schema must be valid")
            })
            .collect()
    }
}

struct ResolvedValueConstraintFixtureFactory;

impl ProviderFactory for ResolvedValueConstraintFixtureFactory {
    fn name(&self) -> &str {
        "fixture"
    }

    fn display_name(&self) -> &str {
        "Resolved value constraint fixture provider"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, carina_core::provider::ProviderResult<ProviderInitialization>> {
        Box::pin(async { unreachable!("plan fixture does not instantiate providers") })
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
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            let constrained = AttributeType::refined_string(
                None,
                Some(carina_core::schema::PatternSpec::new(
                    "^good-",
                    carina_core::schema::PatternMatch::Substring {
                        reason: carina_core::schema::PatternReason::new(
                            "Plan fixture deliberately validates only the prefix",
                        )
                        .unwrap(),
                    },
                )),
                None,
                None,
            );
            vec![
                ResourceSchema::new("test.Source")
                    .attribute(AttributeSchema::required("value", AttributeType::string()).build()),
                ResourceSchema::new("test.Consumer")
                    .attribute(AttributeSchema::required("target", constrained).build()),
            ]
        };
        schema_drafts
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("factory test schema must be valid")
            })
            .collect()
    }
}

struct BestFirstPairingFixtureFactory;

impl ProviderFactory for BestFirstPairingFixtureFactory {
    fn name(&self) -> &str {
        "awscc"
    }

    fn display_name(&self) -> &str {
        "AWS Cloud Control fixture provider"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, carina_core::provider::ProviderResult<ProviderInitialization>> {
        Box::pin(async { unreachable!("plan fixture does not instantiate providers") })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            fixture_region_attribute_types(self.name()),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            let statement = AttributeType::list(AttributeType::struct_(
                "Statement",
                vec![
                    StructField::optional("sid", AttributeType::string()).build(),
                    StructField::optional("effect", AttributeType::string()).build(),
                    StructField::optional("action", AttributeType::list(AttributeType::string()))
                        .build(),
                    StructField::optional("resource", AttributeType::list(AttributeType::string()))
                        .build(),
                ],
            ));
            vec![
                ResourceSchema::new("iam.RolePolicy")
                    .attribute(
                        AttributeSchema::required("policy_name", AttributeType::string())
                            .create_only()
                            .build(),
                    )
                    .attribute(
                        AttributeSchema::required("role_name", AttributeType::string())
                            .create_only()
                            .build(),
                    )
                    .attribute(AttributeSchema::required("statement", statement).build()),
            ]
        };
        schema_drafts
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("factory test schema must be valid")
            })
            .collect()
    }
}

struct ReplaceCreateOnlyFixtureFactory;

impl ProviderFactory for ReplaceCreateOnlyFixtureFactory {
    fn name(&self) -> &str {
        "test"
    }

    fn display_name(&self) -> &str {
        "Test fixture provider"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, carina_core::provider::ProviderResult<ProviderInitialization>> {
        Box::pin(async { unreachable!("plan fixture does not instantiate providers") })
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
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> =
            vec![replace_create_only_widget_schema()];
        schema_drafts
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("factory test schema must be valid")
            })
            .collect()
    }
}

fn replace_create_only_widget_schema() -> ResourceSchema {
    ResourceSchema::new("test.Widget")
        .attribute(
            AttributeSchema::optional("external_name", AttributeType::string())
                .create_only()
                .build(),
        )
        .attribute(
            AttributeSchema::optional("legacy_token", AttributeType::string())
                .create_only()
                .removable()
                .build(),
        )
        .attribute(AttributeSchema::optional("description", AttributeType::string()).build())
        .attribute(AttributeSchema::optional("metric_name", AttributeType::string()).build())
        .attribute(AttributeSchema::optional("scope", AttributeType::string()).build())
}

struct PlanImageFixtureFactory;

impl ProviderFactory for PlanImageFixtureFactory {
    fn name(&self) -> &str {
        "test"
    }

    fn display_name(&self) -> &str {
        "Plan image fixture provider"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, carina_core::provider::ProviderResult<ProviderInitialization>> {
        Box::pin(async { unreachable!("plan fixture does not instantiate providers") })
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
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            vec![
                replace_create_only_widget_schema()
                    .attribute(
                        AttributeSchema::provider_populated("output_id", AttributeType::string())
                            .build(),
                    )
                    .with_unique_name_attribute("external_name"),
            ]
        };
        schema_drafts
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("factory test schema must be valid")
            })
            .collect()
    }
}

struct MovedClaimsPrecedeHeuristicsFixtureFactory;

impl ProviderFactory for MovedClaimsPrecedeHeuristicsFixtureFactory {
    fn name(&self) -> &str {
        "awscc"
    }

    fn display_name(&self) -> &str {
        "AWS Cloud Control fixture provider"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, carina_core::provider::ProviderResult<ProviderInitialization>> {
        Box::pin(async { unreachable!("plan fixture does not instantiate providers") })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            fixture_region_attribute_types(self.name()),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            vec![
                ResourceSchema::new("test.Widget").attribute(
                    AttributeSchema::optional("external_name", AttributeType::string())
                        .create_only()
                        .build(),
                ),
            ]
        };
        schema_drafts
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("factory test schema must be valid")
            })
            .collect()
    }
}

struct EnumDisplayFixtureFactory;

impl ProviderFactory for EnumDisplayFixtureFactory {
    fn name(&self) -> &str {
        "awscc"
    }

    fn display_name(&self) -> &str {
        "AWS Cloud Control fixture provider"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, carina_core::provider::ProviderResult<ProviderInitialization>> {
        Box::pin(async { unreachable!("plan fixture does not instantiate providers") })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            fixture_region_attribute_types(self.name()),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            vec![
                ResourceSchema::new("ec2.Vpc")
                    .attribute(
                        AttributeSchema::required("cidr_block", AttributeType::string())
                            .create_only()
                            .build(),
                    )
                    .attribute(
                        AttributeSchema::required(
                            "instance_tenancy",
                            fixture_instance_tenancy_type(),
                        )
                        .build(),
                    ),
            ]
        };
        schema_drafts
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("factory test schema must be valid")
            })
            .collect()
    }
}

struct DynamicEnumFixtureFactory;

impl ProviderFactory for DynamicEnumFixtureFactory {
    fn name(&self) -> &str {
        "fixture"
    }

    fn display_name(&self) -> &str {
        "Fixture provider"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, carina_core::provider::ProviderResult<ProviderInitialization>> {
        Box::pin(async { unreachable!("plan fixture does not instantiate providers") })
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
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            vec![ResourceSchema::new("network.Subnet").attribute(
                AttributeSchema::required("availability_zone", fixture_zone_name_type()).build(),
            )]
        };
        schema_drafts
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("factory test schema must be valid")
            })
            .collect()
    }
}

struct Route53HostedZoneFixtureFactory;

impl ProviderFactory for Route53HostedZoneFixtureFactory {
    fn name(&self) -> &str {
        "fixture"
    }

    fn display_name(&self) -> &str {
        "Fixture provider"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, carina_core::provider::ProviderResult<ProviderInitialization>> {
        Box::pin(async { unreachable!("plan fixture does not instantiate providers") })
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
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            let zone_name = AttributeType::refined_string(
                Some(TypeIdentity::new(
                    Some("fixture"),
                    vec!["route53".to_string(), "HostedZone".to_string()],
                    "Name",
                )),
                None,
                Some((None, Some(1024))),
                Some(DslTransform::StripSuffix(".".to_string())),
            );
            vec![
                ResourceSchema::new("route53.HostedZone")
                    .attribute(AttributeSchema::required("name", zone_name).build()),
            ]
        };
        schema_drafts
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("factory test schema must be valid")
            })
            .collect()
    }
}

/// Collect `Delete`-effect attributes keyed by resource id plus generation.
pub fn delete_instance_attributes_from_plan(
    plan: &Plan,
    managed_current: &HashMap<ResourceId, Current>,
    state_file: Option<&StateFile>,
) -> carina_core::detail_rows::HistoricalDisplayAttributes {
    crate::commands::plan::collect_historical_display_attributes(
        plan,
        managed_current,
        &carina_state::ObservedStateFile::for_test(state_file.cloned()),
    )
    .expect("fixture historical identities are valid")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn completed_read_fixture_examples_retain_final_outcomes() {
        for (name, completed, deferred, creates) in [
            ("reads_literal", 1, 0, 1),
            ("reads_consumers", 1, 0, 3),
            ("reads_chained", 2, 0, 1),
            ("reads_deferred", 0, 1, 2),
            ("reads_mixed", 1, 1, 1),
            ("reads_module", 1, 0, 2),
        ] {
            let runtime = crate::test_support::TestCommandRuntime::new();
            let fixture = build_plan_from_fixture_name(&runtime, name).unwrap();
            let classified = fixture.classified.as_ref().expect("valid fixture");
            assert_eq!(classified.completed_reads().len(), completed, "{name}");
            assert_eq!(classified.summary().read, deferred, "{name}");
            assert_eq!(classified.summary().create, creates, "{name}");
            assert_eq!(
                fixture.data_source_values.iter().count(),
                completed + deferred,
                "{name}"
            );
            if name == "reads_consumers" {
                let provider = provider_router_for_plan(&runtime, &fixture.plan).unwrap();
                let display =
                    tokio::runtime::Runtime::new()
                        .unwrap()
                        .block_on(fixture.prepare_display(
                            carina_core::detail_rows::DetailLevel::Full,
                            &provider,
                        ))
                        .unwrap()
                        .unwrap();
                let output = crate::display::format_prepared_plan(
                    runtime.color_mode(),
                    &display,
                    &build_fixture_plan_change_summary(&fixture),
                    Some(&fixture.schemas),
                    &fixture.moved_origins,
                    Some(&fixture.prev_explicit),
                    Some(&fixture.expansion_trace),
                    &provider,
                )
                .unwrap();
                let expected = include_str!("../tests/fixtures/plan_display/reads_case3.snap")
                    .split("\n---\n")
                    .nth(1)
                    .unwrap();
                assert_eq!(output.trim(), expected.trim());
            }
            if name == "reads_module" {
                let read = &classified.completed_reads()[0];
                assert!(
                    read.rendered_attributes()
                        .iter()
                        .any(|(key, value)| key == "names" && value.plain() == "['n1', 'n2']"),
                    "module fixture read {} must use its seeded response",
                    read.id()
                );
            }
        }
    }

    #[test]
    fn r11_fixture_plan_skip_validation_keeps_judge_conversion_errors() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let directory = tempfile::tempdir().unwrap();
        for suffix in ["", " as aws.route53.RecordType"] {
            fs::write(directory.path().join("main.crn"), format!("provider aws {{ region = 'us-east-1' }}\nlet record = aws.route53.RecordSet {{ hosted_zone_id = 'zone' name = 'example.test' type = aws.route53.RecordType.cname{suffix} }}\n")).unwrap();
            if suffix.is_empty() {
                let fixture = build_plan_from_fixture_path(&runtime, directory.path()).unwrap();
                assert_eq!(fixture.desired_resources.len(), 1);
            } else {
                let error = build_plan_from_fixture_path(&runtime, directory.path())
                    .err()
                    .expect("skipping resource admission cannot skip a Judge error");
                let message = crate::error::format_error_with_source_chain(&error);
                assert!(
                    message.contains("conversion target must be a loaded named scalar type"),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn round1_8_corrupt_fixture_export_is_not_an_absent_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let upstream = root.path().join("upstream");
        let downstream = root.path().join("downstream");
        fs::create_dir(&upstream).unwrap();
        fs::create_dir(&downstream).unwrap();
        fs::write(
            upstream.join("main.crn"),
            "exports { count: String = 'authored' }\n",
        )
        .unwrap();
        fs::write(downstream.join("main.crn"), "provider mock {}\nlet orgs = upstream_state { source = '../upstream' }\nlet item = mock.test.resource { name = 'item'\ncomment = \"${orgs.count ?? 'fallback'}\" }\n").unwrap();
        let mut state = serde_json::to_value(StateFile::new()).unwrap();
        state["exports"] = serde_json::json!({"count": ["before", null, "after"]});
        fs::write(
            upstream.join("carina.state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        let runtime = crate::test_support::TestCommandRuntime::new();
        let error = build_plan_from_fixture_path(&runtime, &downstream)
            .err()
            .expect("corrupt fixture exports must fail admission instead of becoming absent");
        assert!(
            matches!(error, AppError::UpstreamExportAdmission(_)),
            "{error:?}"
        );
        let message = crate::error::format_error_with_source_chain(&error);
        assert!(
            message.contains("orgs.count") && message.contains("[1]"),
            "{message}"
        );
    }

    #[test]
    fn fixture_plan_and_router_return_typed_mock_input_errors() {
        use crate::cursor::CursorState;
        use crate::error::CommandInputError;
        use crate::output_style::ColorMode;
        use crate::runtime::{BuiltinMockInputs, CommandInputs, InvocationHooks};
        use crate::wiring::TrustedLocalGrantInputs;
        use carina_provider_mock::{ConfiguredBuiltinMock, MockBehavior, MockScope};

        let dirs = carina_core::TestUserDirs::new();
        let runtime = CommandRuntime::new(
            (*dirs).clone(),
            CommandInputs {
                environment: carina_core::EnvironmentSnapshot::empty(),
                builtin_mock: BuiltinMockInputs::deferred(|| {
                    let path = PathBuf::from("/");
                    let scope = MockScope::file(path.clone()).map_err(|error| {
                        CommandInputError::MockStorage {
                            path: carina_core::paths::DisplayPath::new(&path).unwrap(),
                            error,
                        }
                    })?;
                    Ok(ConfiguredBuiltinMock::new(MockBehavior::default(), scope))
                }),
                trusted_local_grants: TrustedLocalGrantInputs::new(Vec::new(), None),
                accepted_egress: Default::default(),
                accepted_credentials:
                    carina_provider_resolver::AcceptedCredentialSources::parse_os(
                        &[],
                        None,
                        &carina_core::paths::ResolvedPath::new("/").unwrap(),
                    )
                    .unwrap(),
                color_mode: ColorMode::Ansi,
                cursor: CursorState::new(),
                hooks: InvocationHooks::default(),
            },
        );
        let mut plan: Plan = Plan::new();
        plan.add(carina_core::effect::Effect::Create(ResolvedResource::new(
            carina_core::resource::Resource::with_provider("mock", "test.resource", "item", None)
                .into_value_snapshot(),
        )));

        let router_error = provider_router_for_plan(&runtime, &plan).err().unwrap();
        let fixture_error = build_plan_from_fixture_name_using(
            &runtime,
            "all_create",
            LoadedProviderFactory::for_test,
        )
        .err()
        .unwrap();
        for error in [router_error, fixture_error] {
            let AppError::CommandInput(error) = error else {
                panic!("expected a typed command input error, got {error:?}");
            };
            let CommandInputError::MockStorage {
                path,
                error: io_error,
            } = error.as_ref()
            else {
                panic!("expected a typed mock storage error, got {error:?}");
            };
            assert_eq!(path, &carina_core::paths::DisplayPath::new("/").unwrap());
            assert_eq!(io_error.kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(io_error.to_string(), "mock state path has no file name");
        }
    }

    #[test]
    fn fixture_plan_uses_callers_runtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("main.crn"),
            "provider mock {}\nlet item = mock.test.resource { name = \"fixture\" }\n",
        )
        .expect("write fixture");
        let maximum = temp.path().join("maximum");
        let runtime = crate::test_support::TestCommandRuntime::with_mock(
            carina_provider_mock::MockBehavior {
                observations: carina_provider_mock::MockObservations {
                    max_active: Some(maximum.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
            carina_provider_mock::MockScope::memory(),
        );

        let fixture = build_plan_from_fixture_path(&runtime, temp.path())
            .expect("fixture mock inputs must be valid");

        assert_eq!(fixture.desired_resources.len(), 1);
        assert_eq!(fs::read_to_string(maximum).unwrap(), "0");
    }

    #[test]
    fn providerless_fixture_plan_canonicalizes_block_names_in_both_snapshots() {
        let runtime = crate::test_support::TestCommandRuntime::new();

        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("main.crn"),
            r#"provider mock {}

let item = mock.test.resource {
  name = "fixture-block"
  rule { action = "allow" }
}
"#,
        )
        .expect("write fixture");

        let fixture = build_plan_from_fixture_path(&runtime, temp.path())
            .expect("fixture mock inputs must be valid");
        let desired = fixture
            .desired_resources
            .iter()
            .find(|resource| resource.id.resource_type == "test.resource")
            .expect("desired fixture resource")
            .as_resource();
        assert!(desired.attributes.contains_key("rules"));
        assert!(!desired.attributes.contains_key("rule"));

        let unresolved = fixture
            .unresolved_resources
            .iter()
            .find(|resource| resource.as_resource().id.resource_type == "test.resource")
            .expect("unresolved fixture resource")
            .as_resource();
        assert!(unresolved.attributes.contains_key("rules"));
        assert!(!unresolved.attributes.contains_key("rule"));
    }
}
