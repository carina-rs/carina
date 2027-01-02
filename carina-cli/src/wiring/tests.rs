fn test_registry_source(value: &str) -> carina_core::provider_source::RegistrySource {
    use carina_core::provider_source::{ProviderSource, RemoteSource};
    let ProviderSource::Remote(RemoteSource::Registry(source)) = value.parse().unwrap() else {
        panic!("expected registry source: {value}");
    };
    source
}

fn test_github_source(value: &str) -> carina_core::provider_source::GithubSource {
    use carina_core::provider_source::{ProviderSource, RemoteSource};
    let ProviderSource::Remote(RemoteSource::GithubDirect(source)) = value.parse().unwrap() else {
        panic!("expected github source: {value}");
    };
    source
}

use super::*;
use carina_core::schema::SchemaKind;

mod move_authority;
mod other_instance;

fn add_state_block_effects_for_test<D>(
    plan: &mut impl carina_core::planning_state::StatePlanEdits,
    blocks: &[StateBlock],
    state_file: &Option<StateFile>,
    moved_pairs: &ResolvedMovePairs,
    resources: &[Resource<ModuleSource, NoPlaceholder, AbsoluteBindingAddress, D>],
    context: StateBlockEvaluationContext<'_>,
) -> Result<(), carina_core::resolver::ResolutionError> {
    let admitted = admit_state_block_effects(blocks, resources, &[], moved_pairs, state_file)
        .expect("fixture state-block destinations are declared");
    super::add_state_block_effects(plan, &admitted, state_file, resources, context)
}

fn loaded_state_for_test(state: &StateFile) -> StateFile {
    carina_state::load_state(&serde_json::to_string(state).unwrap()).unwrap()
}

#[test]
fn historical_binding_view_preserves_managed_and_legacy_data_source_kinds() {
    use carina_state::ResourceState;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
    );
    let mut state = StateFile::new();
    let mut data_sources = Vec::new();
    for (binding, applied, attributes, declared_read, expected_kind) in [
        ("legacy", false, true, true, SchemaKind::DataSource),
        ("empty_legacy", false, false, true, SchemaKind::DataSource),
        ("managed", true, true, true, SchemaKind::Resource),
        ("unmatched", false, true, false, SchemaKind::Resource),
    ] {
        let mut row = if applied {
            ResourceState::try_applied("test.Lookup", test_identity(binding), "mock", "managed-id")
                .unwrap()
        } else {
            ResourceState::new("test.Lookup", test_identity(binding), "mock")
        };
        row.binding = Some(absolute_binding(binding));
        if attributes {
            row.set_persisted_attribute("value", serde_json::json!("historical"));
        }
        state.upsert_resource(row).unwrap();
        if declared_read {
            let mut query = DataSource::with_provider("mock", "test.Lookup", binding, None);
            query.binding = Some(absolute_binding(binding));
            data_sources.push(query);
        }
        let view = AnonymousReconciliationStateView::for_test(
            &ctx,
            &state,
            &resolved_move_pairs_for_test([]),
            AnonymousIdentityDeclarations {
                managed: &[],
                data_sources: &data_sources,
            },
        );
        let entries = view.entries_by_binding(&StateBlockClaims::empty(), binding);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, expected_kind, "{binding}");
        assert_eq!(entries[0].attribute_values.is_empty(), !attributes);
    }
    assert_eq!(
        state.resources().len(),
        4,
        "classification must not alter stored rows"
    );
}

#[test]
fn prefix_pair_resolution_cannot_drop_a_deferred_finding() {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        carina_core::schema::ResourceSchema::new("Sink")
            .attribute(
                carina_core::schema::AttributeSchema::required(
                    "name",
                    carina_core::schema::AttributeType::string(),
                )
                .build(),
            )
            .attribute(
                carina_core::schema::AttributeSchema::provider_populated(
                    "identifier",
                    carina_core::schema::AttributeType::string(),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    let context =
        carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let parsed = carina_core::parser::parse_file_and_resolve(
        "let src = mock.Sink { name = 'source' }\nmock.Sink { name_prefix = src.identifier }",
        std::path::Path::new("test.crn"),
        &context,
    )
    .unwrap();
    let pair = CanonicalResourcePair::for_test(resolve_file_for_test(parsed), Vec::new());
    let error = pair.resolve_attr_prefixes(&schemas).expect_err(
        "a pair with a deferred companion must return its finding, never silent success",
    );
    assert_eq!(error.lines().count(), 1);
    assert!(error.contains("'name_prefix' must be known at plan time to generate 'name', but it depends on 'src.identifier', which is known only after apply"));
}

#[tokio::test]
async fn issue_4304_3a_review2_read_only_validation_preserves_authored_defaults() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("providers.crn"),
        "provider mock { default_tags = { Owner = 'carina' } }\n",
    )
    .unwrap();
    std::fs::write(
        project.path().join("main.crn"),
        "let example = mock.test.resource {}\n",
    )
    .unwrap();
    let project = ResolvedPath::new(project.path()).unwrap();
    let runtime = crate::test_support::TestCommandRuntime::new();
    let context =
        carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let loaded = carina_core::config_loader::load_configuration_with_config(
        &project,
        &context,
        &SchemaRegistry::new(),
    )
    .unwrap();
    let mut notices = ProviderNoticeSink::new(|_| {});
    let validated = ProviderLoad::load(&runtime, &loaded.parsed.providers, &project, &mut notices)
        .unwrap()
        .validate_read_only_config(loaded.parsed, &project, &loaded.duplicate_declarations)
        .unwrap();
    let read_only = crate::commands::plan::load_and_resolve_read_only_provider_configs(
        &runtime,
        validated.resources(),
        &project,
        &context,
        validated.context().schemas(),
        validated.context().credential_catalog(),
    )
    .await
    .unwrap();
    let desired = crate::commands::plan::load_and_resolve_provider_configs(
        &runtime,
        validated.resources(),
        &project,
        &context,
        validated.context().schemas(),
        validated.context().credential_catalog(),
    )
    .await
    .unwrap();
    let authored = &validated.resources().providers[0].default_tags;
    carina_core::assert_differ_eq!(
        authored.get("Owner").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("carina".into())))
    );
    carina_core::assert_differ_eq!(
        &desired.configs().as_provider_configs()[0].default_tags,
        authored
    );
    assert_eq!(read_only.configs().configurations().len(), 1);
}

#[test]
fn round2_1_validate_load_error_precedes_unsettled_checks_with_main_variant() {
    let runtime = crate::test_support::TestCommandRuntime::new();
    let wiring = WiringContext::new_for_test(&runtime, vec![], &[]);
    let context = wiring.provider_context().as_provider_context();
    let checks =
        carina_core::validation::deferred_types::TypeCheckSession::run(context, |session| {
            let missing = carina_core::parser::parse_type_expr_str(
                "Missing",
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .unwrap();
            session.record_type(&missing, "load declaration");
            Err::<(), _>(AppError::Config("configuration load failed".into()))
        });
    let diagnostics = checks.diagnostics().iter().filter_map(|diagnostic| match diagnostic {
        carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic::UnsettledLoadedCheck(error) => Some(error.message.as_str()),
        _ => None,
    }).collect::<Vec<_>>().join("\n");
    assert!(!diagnostics.is_empty());
    let expected = format!("configuration load failed\n{}", diagnostics);
    let error = settle_type_checks(checks, AppError::Validation).unwrap_err();
    assert_eq!(
        crate::error::format_error_with_source_chain(&error),
        expected
    );
    assert!(matches!(error, AppError::Validation(_)), "{error:?}");
}

#[test]
fn round2_1_plan_preparation_uses_main_factory_variant_and_order() {
    let runtime = crate::test_support::TestCommandRuntime::new();
    let wiring = WiringContext::new_for_test(&runtime, vec![], &[]);
    let context = wiring.provider_context().as_provider_context();
    let plan_errors = vec![carina_core::plan::PlanError::new(
        ResourceId::with_identity("mock.thing", "item"),
        carina_core::plan::PlanErrorKind::MissingProviderIdentifier,
    )]
    .try_into()
    .unwrap();
    for primary in [
        PlanPreparationError::Plan(plan_errors),
        PlanPreparationError::Provider(HostError::api_error("primary provider failure")),
    ] {
        let primary_text = primary.to_string();
        let checks =
            carina_core::validation::deferred_types::TypeCheckSession::run(context, |session| {
                let missing = carina_core::parser::parse_type_expr_str(
                    "Missing",
                    &carina_core::parser::ProviderContext::new(
                        carina_core::EnvironmentSnapshot::empty(),
                    ),
                )
                .unwrap();
                session.record_type(&missing, "plan declaration");
                Err::<(), _>(primary)
            });
        let diagnostics = checks.diagnostics().iter().filter_map(|diagnostic| match diagnostic {
            carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic::UnsettledLoadedCheck(error) => Some(error.message.as_str()),
            _ => None,
        }).collect::<Vec<_>>().join("\n");
        assert!(!diagnostics.is_empty());
        let expected = format!("{primary_text}\n{}", diagnostics);
        let error = settle_type_checks(checks, |text| {
            PlanPreparationError::Provider(HostError::internal(text))
        })
        .unwrap_err();
        assert_eq!(
            crate::error::format_error_with_source_chain(&error),
            expected
        );
        assert!(
            matches!(error, PlanPreparationError::Provider(_)),
            "{error:?}"
        );
    }
}

#[test]
fn round1_4_chained_upstream_diagnostics_are_rendered_once() {
    let context =
        carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let declarations = HashMap::from([(
        "count".into(),
        carina_core::upstream_exports::UpstreamExportEntry {
            static_type: carina_core::validation::resolve_export_static_type_for_consumer(
                carina_core::static_type::ExportStaticType::Declared(
                    carina_core::parser::TypeExpr::Int,
                ),
                &context,
            )
            .unwrap(),
            value: None,
        },
    )]);
    let error =
        carina_core::validation::deferred_types::with_session_for_test(&context, |session| {
            carina_core::upstream_exports::ResolvedUpstreamSource::for_test(
                "orgs",
                Some(&declarations),
            )
            .admit_snapshot(
                HashMap::from([(
                    "count".into(),
                    carina_core::resource::Value::Concrete(
                        carina_core::resource::ConcreteValue::String("bad".into()),
                    ),
                )]),
                session,
            )
        })
        .unwrap_err();
    let error =
        AppError::UpstreamSnapshotChanged(Box::new(crate::error::UpstreamSnapshotChangedError {
            message: "snapshot-marker".into(),
            error: AppError::TypeCheckDiagnostics(Box::new(crate::error::TypeCheckDiagnostics {
                error: AppError::UpstreamExportAdmission(Box::new(error)),
                diagnostics: "diagnostic-marker".into(),
            })),
        }));
    assert!(std::error::Error::source(&error).is_none());
    let message = crate::error::format_error_with_source_chain(&error);
    assert_eq!(error.to_string(), message);
    assert_eq!(
        message,
        "snapshot-marker\ndiagnostic-marker\nupstream export 'orgs.count'\nexpected Int, got string"
    );
    for fragment in [
        "snapshot-marker",
        "diagnostic-marker",
        "upstream export 'orgs.count'",
        "expected Int",
    ] {
        assert_eq!(message.matches(fragment).count(), 1, "{message}");
    }
}

#[test]
fn review_6_settlement_keeps_typed_admission_error_with_diagnostics() {
    use carina_core::static_type::ExportStaticType;
    use carina_core::upstream_exports::UpstreamExportEntry;
    let runtime = crate::test_support::TestCommandRuntime::new();
    let wiring = WiringContext::new_for_test(&runtime, vec![], &[]);
    let context = wiring.provider_context().as_provider_context();
    let declarations = HashMap::from([(
        "count".into(),
        UpstreamExportEntry {
            static_type: carina_core::validation::resolve_export_static_type_for_consumer(
                ExportStaticType::Declared(carina_core::parser::TypeExpr::Int),
                context,
            )
            .unwrap(),
            value: None,
        },
    )]);
    let checks =
        carina_core::validation::deferred_types::TypeCheckSession::run(context, |session| {
            let unavailable = carina_core::parser::parse_type_expr_str(
                "Missing",
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .unwrap();
            session.record_type(&unavailable, "another declaration");
            carina_core::upstream_exports::ResolvedUpstreamSource::for_test(
                "up",
                Some(&declarations),
            )
            .admit_snapshot(
                HashMap::from([(
                    "count".into(),
                    carina_core::resource::Value::Concrete(
                        carina_core::resource::ConcreteValue::String("bad".into()),
                    ),
                )]),
                session,
            )
        });
    assert!(!checks.diagnostics().is_empty());
    let error = settle_upstream_admission(checks)
        .map_err(AppError::from)
        .unwrap_err();
    assert!(std::error::Error::source(&error).is_none());
    let AppError::TypeCheckDiagnostics(diagnostics) = &error else {
        panic!("additional diagnostics must retain their typed primary error: {error:?}");
    };
    assert!(matches!(
        diagnostics.error,
        AppError::UpstreamExportAdmission(_)
    ));
    let message = crate::error::format_error_with_source_chain(&error);
    assert_eq!(
        message.matches("upstream export 'up.count'").count(),
        1,
        "{message}"
    );
    assert_eq!(
        message.matches("expected Int, got string").count(),
        1,
        "{message}"
    );
}
use crate::provider_text_fixtures::*;
use carina_core::provider::{Provider, ProviderError, ProviderNormalizer};
use carina_core::schema::{
    PatternAttributeSchema, PatternAttributeType, PatternResourceSchema, PatternStructField,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use carina_core::data_source_value::{DataSourceValue, DataSourceValues};
use carina_core::executor::{
    ExecutionEvent, ExecutionObserver, ExecutionOutcome, LiveExecutionInput, ProviderCheckInputs,
    UnresolvedResource,
};
use carina_core::provider::{
    AppliedIdentifier, AppliedState, BoxFuture, CreateOutcome, CreateRequest, ProviderResult,
    ReadOutcome, ReadRequest, Sent, UpdateOutcome, UpdateRequest,
};
use carina_core::resource::{
    ResolvedResource, ResolvedResourceId, Resource, ResourceId, ResourceIdentity, State, Value,
};
use carina_core::schema::TypeIdentity;
use carina_core::value::canonicalize_resources_with_schemas;

fn absolute_binding(name: &str) -> carina_core::resource::AbsoluteBindingAddress {
    carina_core::resource::absolute_binding_address_for_test(name)
}

#[test]
fn upstream_metadata_retains_the_command_environment() {
    let runtime = crate::test_support::TestCommandRuntime::new();
    let ctx = WiringContext::new_for_test(&runtime, vec![], &[]);
    let ambient = carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::new(
        [("UPSTREAM_VALUE".into(), "captured-value".into())],
    ));
    let enriched = ctx.provider_context().with_runtime(&ambient);

    assert_eq!(
        enriched.environment.get("UPSTREAM_VALUE"),
        ambient.environment.get("UPSTREAM_VALUE")
    );
    assert_eq!(
        enriched.known_custom_types(),
        ctx.provider_context().known_custom_types()
    );
    assert_eq!(
        enriched.resource_types,
        ctx.provider_context().resource_types
    );
}

#[test]
fn plan_boundary_collects_every_resource_and_attribute_failure() {
    let runtime = crate::test_support::TestCommandRuntime::new();
    let schema = PatternResourceSchema::new("example.consumer")
        .attribute(PatternAttributeSchema::required("name", PatternAttributeType::string()).build())
        .attribute(
            PatternAttributeSchema::optional("plain", PatternAttributeType::string()).build(),
        )
        .validate()
        .unwrap();
    let ctx = WiringContext::new_for_test_with_additional_schemas::<
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
    >(&runtime, vec![], &[], [("mock".into(), schema)]);
    let fixture_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/value_knowledge/plan_boundary");
    let directory = ResolvedPath::new(&fixture_path).unwrap();
    let config =
        carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let parsed = carina_core::config_loader::parse_directory(&directory, &config).unwrap();
    let mut parsed = parsed
        .into_parsed()
        .into_expanded(ctx.schemas(), &config)
        .unwrap();
    let origins = parsed.resources.clone(); // allow: direct — fixture test inspection
    // Model the invariant violation at the end of resolution: a ready
    // expression was returned without evaluation. Each candidate must be
    // reported, including siblings on the same resource.
    for resource in &mut parsed.resources {
        for value in resource.attributes.values_mut() {
            *value = Value::Deferred(carina_core::resource::DeferredValue::Interpolation(vec![
                carina_core::resource::InterpolationPart::Expr(value.clone()),
            ]));
        }
    }
    let errors =
        carina_core::validation::deferred_types::with_session_for_test(&config, |session| {
            validate_resolved_value_constraints(
                &ctx,
                &ResolvedBindings::default(),
                &parsed.resources,
                &origins,
                &[],
                &[],
                session,
            )
        });
    assert_eq!(errors.len(), 4);
    assert!(errors.iter().all(|entry| matches!(
        &entry.kind,
        carina_core::plan::PlanErrorKind::Knowledge { error, .. }
            if matches!(error.as_ref(), carina_core::resource::knowledge::KnowledgeError::UnresolvedAtBoundary { sites } if !sites.is_empty())
    )));
    assert!(
        errors
            .iter()
            .all(|error| serde_json::to_value(error).is_err())
    );
    let rendered = errors
        .iter()
        .map(|error| error.display_with_project_dir(&fixture_path).to_string())
        .collect::<Vec<_>>()
        .join("\n");
    for path in ["first.name", "first.plain", "second.name", "second.plain"] {
        assert!(rendered.contains(path), "missing {path}: {rendered}");
    }
}

#[test]
fn review3_resolved_constraint_origins_mask_secret_paths() {
    let schema = PatternResourceSchema::new("test.Resource")
        .attribute(PatternAttributeSchema::optional("attr", PatternAttributeType::string()).build())
        .validate()
        .unwrap();
    let reference = Value::Deferred(DeferredValue::ResourceRef {
        path: carina_core::resource::AccessPath::new("private_source", "token")
            .resolve_root_for_test(),
    });
    let error = TypeError::PatternMismatch {
        value: "bad".into(),
        pattern: carina_core::schema::PatternSpec::new(
            "^ok$",
            carina_core::schema::PatternMatch::Full,
        )
        .into(),
        attribute: Some("attr".into()),
        type_name: None,
    };
    let public = IndexMap::from([("attr".into(), reference.clone())]);
    assert_eq!(
        resolved_constraint_context(&error, &public, schema.as_schema()),
        (vec!["attr".into()], vec!["private_source.token".into()])
    );
    let protected = IndexMap::from([(
        "attr".into(),
        Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(reference),
        )),
    )]);
    let (_, origins) = resolved_constraint_context(&error, &protected, schema.as_schema());
    assert_eq!(origins, vec!["(secret)"]);
    assert!(!format!("{origins:?}").contains("private_source"));
}

#[test]
fn transient_error_uses_typed_policy_despite_display_truncation() {
    for marker in ["ThrottlingException", "Rate exceeded"] {
        let error = ProviderError::api_error(format!("{} {marker}", "x".repeat(9 * 1024)))
            .with_retryability(carina_core::provider_text::Retryability::Transient)
            .round_trip()
            .into_host_for_test();

        assert!(!error.to_string().contains(marker));
        assert!(error.is_transient(), "typed retry policy lost for {marker}");
    }
}

#[test]
fn environment_snapshot_survives_provider_loading_and_validation_catalogs() {
    let runtime = crate::test_support::TestCommandRuntime::new().with_environment(
        carina_core::EnvironmentSnapshot::new([("NAME".to_string(), "snapshot-resource".into())]),
    );
    let wiring = WiringContext::new_for_test(&runtime, vec![], &[]);
    let validation_catalog = wiring.validation_catalog::<
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
    >(&[], &HashMap::new());
    for context in [
        wiring.provider_context().as_provider_context(),
        &validation_catalog,
    ] {
        let mut parsed = carina_core::parser::parse_file(
            "mock.test.resource { name = env('NAME') }",
            Path::new("test.crn"),
            context,
        )
        .unwrap();
        carina_core::parser::resolve_resource_refs_with_config(&mut parsed, context).unwrap();
        assert_eq!(
            carina_core::value::format_value(parsed.resources[0].get_attr("name").unwrap()),
            "'snapshot-resource'",
        );
    }
}

#[test]
fn static_validation_walks_multifile_modules_using_environment_snapshot() {
    let runtime = crate::test_support::TestCommandRuntime::new().with_environment(
        carina_core::EnvironmentSnapshot::new([("MODULE_VERSION".to_string(), "1.0.0".into())]),
    );
    let project = tempfile::tempdir().unwrap();
    let module = project.path().join("child");
    std::fs::create_dir(&module).unwrap();
    std::fs::write(
        project.path().join("main.crn"),
        "let child = use { source = './child' }\n",
    )
    .unwrap();
    std::fs::write(project.path().join("providers.crn"), "provider mock {}\n").unwrap();
    std::fs::write(module.join("arguments.crn"), "arguments { name: String }\n").unwrap();
    std::fs::write(
        module.join("provider.crn"),
        "fn module_version() { env('MODULE_VERSION') }\nprovider mock { x = module_version() }\n",
    )
    .unwrap();
    let project_path = carina_core::paths::ResolvedPath::new(project.path()).unwrap();
    let context = carina_core::parser::ProviderContext::new(runtime.environment().clone());
    assert!(
        carina_core::module_resolver::load_module(&project_path.join("child").unwrap(), &context,)
            .is_some(),
        "module must parse with supplied env"
    );
    let loaded = carina_core::config_loader::load_configuration_with_config(
        &project_path,
        &context,
        &SchemaRegistry::new(),
    )
    .unwrap();
    let providers =
        ProviderLoad::for_test_with_provider_phase(&runtime, Vec::new(), &loaded.parsed.providers);
    let errors = providers
        .validation_report(
            &loaded.parsed,
            &project_path,
            false,
            &loaded.duplicate_declarations,
        )
        .into_errors();
    let messages = errors.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert!(
        messages.iter().any(
            |message| message.contains("child: provider blocks are not allowed inside modules")
        ),
        "static validation skipped the imported module: {messages:#?}",
    );
}

fn root_resource_ref(binding: &str, attribute: &str) -> Value {
    Value::resource_ref(binding, attribute, Vec::new()).resolve_root_for_test()
}

#[test]
fn state_block_import_propagates_unavailable_historical_secret() {
    let mut source: Resource = Resource::with_provider("mock", "test.resource", "source", None);
    source.binding = Some(absolute_binding("source"));
    let target: Resource = Resource::with_provider("mock", "test.resource", "target", None);
    let historical = carina_core::value::redact_secrets_in_value(&Value::Deferred(
        DeferredValue::Secret(carina_core::resource::SecretPayload::from_observation(
            Value::Concrete(ConcreteValue::String("secret-id".into())),
        )),
    ))
    .expect("capture historical secret");
    let state = carina_core::resource::SnapshotState::existing(
        source.id.clone(),
        HashMap::from([("password".into(), historical)]),
    )
    .with_identifier("source-id");
    let current = carina_core::resource::into_plan_input_current_map(
        HashMap::from([(source.id.clone(), Current::from_snapshot(state))]),
        &SchemaRegistry::new(),
        std::slice::from_ref(&source),
    );
    let bindings = carina_core::binding_index::ResolvedBindings::pre_apply_live(
        carina_core::binding_index::LivePreApplyInputs {
            managed: &[source],
            compositions: &[],
            managed_current: &current,
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
    );
    let blocks = vec![StateBlock::Import {
        to: StateBlockAddress::new("mock", "test.resource", "target"),
        to_location: None,
        id: root_resource_ref("source", "password"),
    }];
    let mut plan = Plan::new();
    let removed = ResolvedRemovedClaims::resolve(&blocks, None);
    let result = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            add_state_block_effects_for_test(
                &mut plan,
                &blocks,
                &None,
                &ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[])),
                &[target],
                StateBlockEvaluationContext {
                    removed: &removed,
                    bindings: &bindings,
                    session,
                },
            )
        },
    );
    assert!(matches!(
        result,
        Err(carina_core::resolver::ResolutionError::UnavailableSecret(error))
            if error.path() == "source.password",
    ));
    assert!(plan.effects().is_empty());
}

fn comparison_provider_for_resources(
    schemas: &SchemaRegistry,
    resources: &[Resource],
) -> ProviderRouter {
    carina_core::provider::comparison_fixture_for_test(
        schemas,
        resources.iter().map(|resource| &resource.id),
    )
    .1
}

#[test]
fn non_mock_validation_does_not_resolve_invalid_mock_storage() {
    use crate::error::CommandInputError;
    use crate::runtime::{BuiltinMockInputs, CommandInputs, CommandRuntime, InvocationHooks};
    use carina_provider_mock::{MockBehavior, MockScope};

    let dirs = carina_core::TestUserDirs::new();
    let runtime = CommandRuntime::new(
        (*dirs).clone(),
        CommandInputs {
            environment: carina_core::EnvironmentSnapshot::empty(),
            builtin_mock: BuiltinMockInputs::deferred(|| {
                let path = Path::new("/").to_path_buf();
                let scope = MockScope::file(path.clone()).map_err(|error| {
                    CommandInputError::MockStorage {
                        path: carina_core::paths::DisplayPath::new(&path).unwrap(),
                        error,
                    }
                })?;
                Ok(ConfiguredBuiltinMock::new(MockBehavior::default(), scope))
            }),

            accepted_egress: Default::default(),
            accepted_credentials: carina_provider_resolver::AcceptedCredentialSources::parse_os(
                &[],
                None,
                &carina_core::paths::ResolvedPath::new("/").unwrap(),
            )
            .unwrap(),
            color_mode: crate::output_style::ColorMode::Plain,
            cursor: crate::cursor::CursorState::new(),
            hooks: InvocationHooks::default(),
        },
    );
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("main.crn"), "provider test {}\n").unwrap();
    let project_path = carina_core::paths::ResolvedPath::new(project.path()).unwrap();
    let loaded = carina_core::config_loader::load_configuration(
        &project_path,
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let providers = ProviderLoad {
        context: WiringContext::new(
            &runtime,
            LoadedProviderFactory::for_test(vec![Box::new(RawEnumStateFactory)]),
            &loaded.parsed.providers,
        )
        .expect("non-mock wiring must not resolve mock storage"),
        load_errors: HashMap::new(),
    };
    providers
        .validation_report(
            &loaded.parsed,
            &project_path,
            false,
            &loaded.duplicate_declarations,
        )
        .into_result()
        .expect("validation with a loaded non-mock provider must succeed");

    let providers: Vec<ProviderConfig> = Vec::new();
    let error = WiringContext::new(&runtime, Vec::new(), &providers)
        .err()
        .expect("implicit mock selection must report the pending storage error");
    let expected_path = carina_core::paths::DisplayPath::new("/").unwrap();
    assert!(matches!(
        error,
        AppError::CommandInput(ref error)
            if matches!(error.as_ref(), CommandInputError::MockStorage { path, .. } if path == &expected_path)
    ));
}

#[test]
fn retained_deferred_warnings_match_source_location_for_both_file_owners() {
    let project = tempfile::tempdir().unwrap();
    let source = project.path().join("main.crn");
    std::fs::write(&source, "let orgs = upstream_state { source = '../orgs' }\nlet rows = for item in orgs.ids { mock.test.resource { name = item } }\n").unwrap();
    let loaded = carina_core::config_loader::load_configuration(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let parsed = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            carina_core::module_resolver::resolve_modules_with_providerless_config(
                loaded.parsed,
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                session,
                &SchemaRegistry::new(),
                carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .unwrap()
        },
    );
    let mut parsed = parsed
        .into_expanded(
            &SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .unwrap();
    parsed.warnings = vec![
        carina_core::parser::ParseWarning {
            file: Some(source.display().to_string()),
            line: 2,
            kind: WarningKind::DeferredFor,
            span: None,
            message: "owned deferred warning".into(),
        },
        carina_core::parser::ParseWarning {
            file: Some(project.path().join("other.crn").display().to_string()),
            line: 2,
            kind: WarningKind::DeferredFor,
            span: None,
            message: "other file warning".into(),
        },
        carina_core::parser::ParseWarning {
            file: Some(source.display().to_string()),
            line: 2,
            kind: WarningKind::SingleQuotedInterpolation,
            span: None,
            message: "unrelated same-line warning".into(),
        },
    ];
    let bindings = carina_core::binding_index::IterableBindings::from_upstream_only(
        std::collections::BTreeMap::new(),
    );
    let mut pair = CanonicalResourcePair::for_test(parsed.clone(), Vec::new());
    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| parsed.expand_partitioned(&bindings, session),
    )
    .unwrap();
    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| pair.expand_deferred_for_expressions(&bindings, session),
    )
    .unwrap();
    for warnings in [&parsed.warnings, &pair.parsed().warnings] {
        assert_eq!(
            warnings
                .iter()
                .map(|warning| warning.message.as_str())
                .collect::<Vec<_>>(),
            ["other file warning", "unrelated same-line warning"]
        );
    }
}

fn reconcile_anonymous_identifiers_with_ctx(
    ctx: &WiringContext,
    resources: &[Resource],
    data_sources: &[DataSource],
    state_view: &AnonymousReconciliationStateView,
    claims: &StateBlockClaims,
) -> Vec<ResolvedMove> {
    let comparison_provider = comparison_provider_for_resources(ctx.schemas(), resources);
    super::reconcile_anonymous_identifiers_with_ctx(
        ctx,
        &comparison_provider,
        resources,
        data_sources,
        state_view,
        claims,
        carina_core::identifier::InstanceMatching::Same,
    )
    .expect("anonymous reconciliation comparison fixture must resolve")
}

fn detect_legacy_loop_moves_with_ctx(
    ctx: &WiringContext,
    resources: &[Resource],
    state_view: &AnonymousReconciliationStateView,
    claims: &StateBlockClaims,
    reserved_moves: &[ResolvedMove],
) -> Vec<ResolvedMove> {
    let comparison_provider = comparison_provider_for_resources(ctx.schemas(), resources);
    super::detect_legacy_loop_moves_with_ctx(
        ctx,
        &comparison_provider,
        resources,
        state_view,
        claims,
        reserved_moves,
    )
    .expect("legacy-loop comparison fixture must resolve")
}

fn detect_anonymous_to_named_moves_with_ctx(
    ctx: &WiringContext,
    resources: &[Resource],
    candidates: &HashSet<ResourceId>,
    providers: &[carina_core::parser::ExpandedProviderConfig],
    state_view: &AnonymousReconciliationStateView,
    claims: &StateBlockClaims,
    claimed_origins: &identifier::AnonymousToNamedClaimedOrigins,
) -> Result<identifier::AnonymousToNamedRenameDetection, AppError> {
    let comparison_provider = comparison_provider_for_resources(ctx.schemas(), resources);
    super::detect_anonymous_to_named_moves_with_ctx(
        ctx,
        &comparison_provider,
        identifier::AnonymousToNamedCandidates::new(resources, candidates, claimed_origins),
        providers,
        state_view,
        claims,
        carina_core::identifier::InstanceMatching::Same,
    )
}

fn detect_anonymous_to_named_moves_to_fixed_point(
    ctx: &WiringContext,
    resources: &[Resource],
    providers: &[carina_core::parser::ExpandedProviderConfig],
    state_file: &StateFile,
    initial_moved_pairs: &ResolvedMovePairs,
    claims: &StateBlockClaims,
) -> Result<Vec<ResolvedMove>, AppError> {
    let loaded = carina_state::load_state(&serde_json::to_string(state_file).unwrap()).unwrap();
    let comparison_provider = comparison_provider_for_resources(ctx.schemas(), resources);
    super::detect_anonymous_to_named_moves_to_fixed_point(
        ctx,
        &comparison_provider,
        AnonymousIdentityDeclarations {
            managed: resources,
            data_sources: &[],
        },
        providers,
        &loaded,
        initial_moved_pairs,
        claims,
    )
}

#[test]
fn saved_plan_validation_ready_constructor_is_unit_typed() {
    let ready: ValidationReady<()> = ValidationReady::from_saved_plan_artifact();
    let ValidationReady {
        inner: (), origin, ..
    } = ready;

    assert!(matches!(origin, ValidationReadyOrigin::SavedPlanArtifact));
}

fn missing_identifier_plan_error(identity: &str) -> carina_core::plan::PlanError {
    carina_core::plan::PlanError::new(
        ResourceId::with_identity("test.thing", test_identity(identity)),
        carina_core::plan::PlanErrorKind::MissingProviderIdentifier,
    )
}

fn render_plan_error(error: &carina_core::plan::PlanError) -> String {
    error
        .display_with_project_dir(std::path::Path::new("."))
        .to_string()
}

#[test]
fn non_empty_plan_errors_reject_empty_and_preserve_order() {
    assert!(NonEmptyPlanErrors::try_from(Vec::new()).is_err());

    let first = missing_identifier_plan_error("first");
    let second = missing_identifier_plan_error("second");
    let errors = NonEmptyPlanErrors::try_from(vec![first.clone(), second.clone()])
        .expect("two errors are non-empty");

    assert_eq!(errors.as_slice(), &[first, second]);
}

#[test]
fn successful_validation_report_returns_the_resolved_file_as_a_result() {
    let providers = ProviderLoad::for_test(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
    );
    let parsed = carina_core::parser::InferredFile::default();
    let parsed = carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed);
    let report = providers.validation_report(
        &parsed,
        &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        true,
        &[],
    );

    let resolved = report
        .into_result()
        .unwrap_or_else(|errors| panic!("empty configuration must validate: {errors:?}"));
    assert!(resolved.parsed().resources.is_empty());
}

#[test]
fn validation_failure_type_rejects_an_empty_error_vector() {
    assert!(NonEmptyValidationErrors::try_from(Vec::new()).is_err());
}

#[tokio::test]
async fn post_expansion_seam_carries_non_empty_preparation_diagnostics() {
    let context = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
    );
    let resources = canonical_unresolved(Vec::new(), context.schemas());
    let expanded_resources = ExpandedCanonicalResources { resources };
    let residual_deferred_for = expanded_resources
        .parsed()
        .deferred_for_expressions()
        .empty_like();
    let expansion = PostExpansionPlanView {
        data: PostExpansionPlanData {
            type_warnings: Vec::new(),
            reference_preparation: Default::default(),
            expanded_resources,
            sorted_resources: Vec::new(),
            addressed: AddressedState {
                refresh_rows: RefreshRows::default(),
                managed_current: HashMap::new(),
                orphans: Orphans::new(),
                saved_attrs: crate::empty_lifted_saved_attrs(),
                prev_explicit: HashMap::new(),
                moved_pairs: resolved_move_pairs_for_test([]),
            },
            data_source_values: DataSourceValues::empty(),
            wait_aliases: Vec::new(),
            residual_deferred_for,
            deferred_create_targets: DeferredCreateTargets::partition_for_expansion(
                carina_core::parser::ExpandedFile::<()>::default().into_deferred_for_expressions(),
                &carina_core::binding_index::IterableBindings::from_upstream_only(
                    Default::default(),
                ),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .1,
        },
        children: AbsentChildrenSettled,
    }
    .into_plan_settled();
    let provider = carina_core::provider::ProviderRouter::new();
    let state_file = None;
    let state_block_claims = StateBlockClaims::default();
    let resolved_state_block_targets = crate::test_support::empty_state_block_targets();
    let expected = missing_identifier_plan_error("diagnostic");
    let preparation_errors =
        NonEmptyPlanErrors::try_from(vec![expected.clone()]).expect("one error is non-empty");

    let outcome = build_post_expansion_plan::<PlanMode, _>(
        PostExpansionPlanInput::for_fixture(
            &context,
            expansion,
            PostExpansionPlanEnvironment {
                data_sources: &[],
                provider: &provider,
                normalizer: &provider,
                provider_configs: &[],
                remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                    Default::default(),
                ),
                state_file: &carina_state::ObservedStateFile::for_test((state_file).clone()),
                state_block_claims: &state_block_claims,
                resolved_state_block_targets: &resolved_state_block_targets,
                preparation_errors: Some(preparation_errors),
                missing_retirements: None,
            },
        ),
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await
    .expect("typed preparation diagnostics should produce an outcome");

    let PostExpansionOutcome::Diagnostics(diagnostics) = outcome else {
        panic!("non-empty preparation diagnostics must not produce a plan")
    };
    let errors = diagnostics.errors().clone();
    let (_artifacts, plan) = diagnostics.into_parts();
    assert_eq!(errors.as_slice(), &[expected]);
    assert_eq!(plan.errors(), errors.as_slice());
}

struct RawEnumStateFactory;

impl ProviderFactory for RawEnumStateFactory {
    fn name(&self) -> &str {
        "test"
    }

    fn display_name(&self) -> &str {
        "raw enum state test provider"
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
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
        Box::pin(async {
            Ok(carina_core::provider::UnboundProvider::new(
                Box::new(RawEnumStateProvider) as Box<dyn carina_core::provider::Provider>,
            ))
        })
    }

    fn create_normalizer(
        &self,
        _config: &carina_core::provider::ProviderSession,
    ) -> BoxFuture<'_, ProviderResult<Box<dyn ProviderNormalizer>>> {
        Box::pin(async {
            Ok(Box::new(carina_core::provider::NoopNormalizer) as Box<dyn ProviderNormalizer>)
        })
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let mode = PatternAttributeType::enum_(
            carina_core::schema::enum_identity("Mode", Some("test.thing")),
            Some(vec!["Allow".to_string(), "Deny".to_string()]),
            vec![
                ("Allow".to_string(), "allow".to_string()),
                ("Deny".to_string(), "deny".to_string()),
            ],
            None,
            None,
        );
        let collection_mode = PatternAttributeType::enum_(
            carina_core::schema::enum_identity("Mode", Some("test.collection.Identity")),
            Some(vec!["Allow".to_string(), "Deny".to_string()]),
            vec![
                ("Allow".to_string(), "allow".to_string()),
                ("Deny".to_string(), "deny".to_string()),
            ],
            None,
            None,
        );
        vec![
            PatternResourceSchema::new("thing")
                .attribute(
                    PatternAttributeSchema::required("mode", mode)
                        .create_only()
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("priority", PatternAttributeType::int())
                        .create_only()
                        .build(),
                )
                .validate()
                .expect("raw enum test schema is valid"),
            PatternResourceSchema::new("collection.Identity")
                .attribute(
                    PatternAttributeSchema::optional(
                        "modes",
                        PatternAttributeType::unordered_list(collection_mode),
                    )
                    .create_only()
                    .build(),
                )
                .validate()
                .expect("collection enum test schema is valid"),
        ]
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            Default::default(),
            Vec::new(),
        )
        .expect("raw enum test provider schema must be valid")
    }
}

struct RawEnumStateProvider;

impl Provider for RawEnumStateProvider {
    fn name(&self) -> &str {
        "test"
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
                AppliedState::new(
                    id,
                    identifier.to_string(),
                    HashMap::from([(
                        "mode".to_string(),
                        Value::Concrete(ConcreteValue::String("Allow".into())),
                    )]),
                )
                .expect("raw enum test identifier is non-empty"),
            ))
        })
    }

    fn read_data_source(
        &self,
        _resource: &carina_core::provider::ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<State>> {
        Box::pin(async { panic!("raw enum test must not read a data source") })
    }

    fn create(
        &self,
        _id: &ResourceId,
        _request: CreateRequest,
        _attempt: carina_core::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<CreateOutcome, carina_core::provider::CreateFailure>> {
        Box::pin(async { panic!("raw enum test must not create") })
    }

    fn resume_create(
        &self,
        _request: carina_core::provider::ResumeCreateRequest,
    ) -> BoxFuture<
        '_,
        Result<carina_core::provider::ResumeOutcome, carina_core::provider::ResumeFailure>,
    > {
        Box::pin(async { panic!("raw enum test must not resume create") })
    }

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: carina_core::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<UpdateOutcome>> {
        Box::pin(async { panic!("raw enum test must not update") })
    }

    fn delete(
        &self,
        _attempt: carina_core::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { panic!("raw enum test must not delete") })
    }
}

fn raw_enum_state_file() -> StateFile {
    let mut row =
        carina_state::state::ResourceState::try_applied("thing", "item", "test", "provider-id")
            .expect("raw enum test identifier is non-empty")
            .with_attribute("mode", serde_json::json!("Allow"));
    row.binding = Some(absolute_binding("item"));
    let mut state = StateFile::new();
    state
        .upsert_resource(row)
        .expect("raw enum test state row is unique");
    state
}

#[tokio::test]
async fn plan_lifts_raw_api_enum_prior_state_on_live_and_cached_paths() {
    let parsed = parse(
        r#"
provider test {}

let item = test.thing {
  mode = test.thing.Mode.allow
}
"#,
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("parse raw enum plan fixture");
    let provider_configs = resolved_provider_configs(&parsed);

    for refresh in [true, false] {
        let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            vec![Box::new(RawEnumStateFactory)],
            provider_configs.as_provider_configs(),
        );
        let canonical_resources = canonical_pair(
            &parsed,
            parsed.resources.clone(), // allow: direct — plan-time reconciliation
            wiring.context().schemas(),
        );
        let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);
        let state_file = Some(raw_enum_state_file());
        let planned = create_plan_from_parsed_with_upstream_with_ctx(
            validated,
            &provider_configs,
            &carina_state::ObservedStateFile::for_test((state_file).clone()),
            refresh,
            ProgressSink::Human,
            &crate::commands::plan::LoadedUpstreamBindings::for_test(
                std::collections::BTreeMap::new(),
            ),
            &StateBlockClaims::default(),
            &crate::test_support::empty_state_block_targets(),
            crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
        )
        .await
        .unwrap_or_else(|error| panic!("refresh={refresh} plan failed: {error}"));
        let planned = planned.resources();

        assert!(
            planned.plan.effects().is_empty(),
            "refresh={refresh} produced a phantom enum diff: {:#?}",
            planned.plan.effects(),
        );
        let id = ResourceId::with_provider_identity("test", "thing", "item", None);
        let Current::Present(prior) = &planned.managed_current[&id] else {
            panic!("refresh={refresh} prior state is not present")
        };
        assert!(
            matches!(
                prior.state().attributes.get("mode"),
                Some(Value::Concrete(ConcreteValue::CanonicalEnum(value)))
                    if value.api_value() == "Allow"
            ),
            "refresh={refresh} did not lift raw enum state: {:?}",
            prior.state().attributes.get("mode"),
        );
    }
}

#[tokio::test]
async fn anonymous_to_named_enum_and_int_match_through_multifile_state_wiring() {
    use carina_core::config_loader::load_configuration_with_config;

    const ANONYMOUS_NAME: &str = "test_thing_22222222";

    let project = tempfile::tempdir().expect("create temporary project");
    std::fs::write(project.path().join("providers.crn"), "provider test {}\n")
        .expect("write provider fixture");
    std::fs::write(
        project.path().join("main.crn"),
        "backend local { path = \"carina.state.json\" }\n",
    )
    .expect("write backend fixture");
    std::fs::write(
        project.path().join("resource.crn"),
        r#"let typed = test.thing {
  mode = test.thing.Mode.allow
  priority = 7
}
"#,
    )
    .expect("write typed resource fixture");

    let loaded = load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .expect("load multi-file fixture");
    let parsed = resolve_file_for_test(loaded.parsed.into_parsed());
    let provider_configs = resolved_provider_configs_from_resolved(&parsed, &HashMap::new());
    let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(RawEnumStateFactory)],
        provider_configs.as_provider_configs(),
    );
    let canonical_resources = canonical_pair_from_resolved(
        &parsed,
        parsed.resources.clone(), // allow: direct — plan-time reconciliation
        wiring.context().schemas(),
    );
    let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);

    let mut row = carina_state::state::ResourceState::try_applied(
        "thing",
        ANONYMOUS_NAME,
        "test",
        "provider-id",
    )
    .expect("typed state identifier is non-empty")
    .with_attribute("mode", serde_json::json!("Allow"))
    .with_attribute("priority", serde_json::json!(7));
    row.binding = None;
    let mut persisted = StateFile::new();
    persisted
        .upsert_resource(row)
        .expect("typed anonymous state row is unique");
    let state_path = project.path().join("carina.state.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&persisted).expect("serialize real state fixture"),
    )
    .expect("write real state fixture");
    let state_file = Some(
        carina_state::state::load_state(
            &std::fs::read_to_string(&state_path).expect("read real state fixture"),
        )
        .expect("decode real state fixture"),
    );

    let planned = create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        &provider_configs,
        &carina_state::ObservedStateFile::for_test((state_file).clone()),
        false,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(std::collections::BTreeMap::new()),
        &StateBlockClaims::default(),
        &crate::test_support::empty_state_block_targets(),
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await
    .expect("build enum/int rename plan");
    let effects = planned.resources().plan.effects();

    assert_eq!(effects.len(), 1, "expected a pure move plan: {effects:#?}");
    let Effect::Move(edge) = &effects[0] else {
        panic!("expected enum/int anonymous rename to be a move: {effects:#?}")
    };
    let from = edge.from();
    let to = edge.to();
    assert_eq!(from.identity_str(), ANONYMOUS_NAME);
    assert_eq!(to.identity_str(), "typed");
}

#[tokio::test]
async fn anonymous_to_named_unordered_enum_list_matches_reordered_persisted_state() {
    use carina_core::config_loader::load_configuration_with_config;

    const ANONYMOUS_NAME: &str = "test_collection_identity_22222222";

    let project = tempfile::tempdir().expect("create temporary project");
    std::fs::write(project.path().join("providers.crn"), "provider test {}\n")
        .expect("write provider fixture");
    std::fs::write(
        project.path().join("main.crn"),
        "backend local { path = \"carina.state.json\" }\n",
    )
    .expect("write backend fixture");
    std::fs::write(
        project.path().join("resource.crn"),
        r#"let typed = test.collection.Identity {
  modes = [
    test.collection.Identity.Mode.allow,
    test.collection.Identity.Mode.deny,
  ]
}
"#,
    )
    .expect("write unordered enum resource fixture");

    let loaded = load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .expect("load multi-file fixture");
    let parsed = loaded.parsed.into_parsed();
    let provider_configs = resolved_provider_configs(&parsed);
    let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(RawEnumStateFactory)],
        provider_configs.as_provider_configs(),
    );
    let canonical_resources = canonical_pair(
        &parsed,
        parsed.resources.clone(), // allow: direct — plan-time reconciliation
        wiring.context().schemas(),
    );
    let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);

    let mut row = carina_state::state::ResourceState::try_applied(
        "collection.Identity",
        ANONYMOUS_NAME,
        "test",
        "provider-id",
    )
    .expect("collection state identifier is non-empty")
    .with_attribute("modes", serde_json::json!(["Deny", "Allow"]));
    row.binding = None;
    let mut persisted = StateFile::new();
    persisted
        .upsert_resource(row)
        .expect("unordered anonymous state row is unique");
    let state_path = project.path().join("carina.state.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&persisted).expect("serialize real state fixture"),
    )
    .expect("write real state fixture");
    let state_file = Some(
        carina_state::state::load_state(
            &std::fs::read_to_string(&state_path).expect("read real state fixture"),
        )
        .expect("decode real state fixture"),
    );

    let planned = create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        &provider_configs,
        &carina_state::ObservedStateFile::for_test((state_file).clone()),
        false,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(std::collections::BTreeMap::new()),
        &StateBlockClaims::default(),
        &crate::test_support::empty_state_block_targets(),
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await
    .expect("build unordered enum rename plan");
    let effects = planned.resources().plan.effects();

    assert_eq!(effects.len(), 1, "expected a pure move plan: {effects:#?}");
    let Effect::Move(edge) = &effects[0] else {
        panic!("expected unordered enum anonymous rename to be a move: {effects:#?}")
    };
    let from = edge.from();
    let to = edge.to();
    assert_eq!(from.identity_str(), ANONYMOUS_NAME);
    assert_eq!(to.identity_str(), "typed");
}

#[test]
fn anonymous_to_named_fixed_point_uses_state_origin_after_undeclared_hash_projection() {
    use carina_core::config_loader::load_configuration_with_config;

    const STATE_ORIGIN: &str = "legacy_thing";
    const PROJECTED_HASH: &str = "test_thing_22222222";

    let project = tempfile::tempdir().expect("create temporary project");
    std::fs::write(project.path().join("providers.crn"), "provider test {}\n")
        .expect("write provider fixture");
    std::fs::write(
        project.path().join("main.crn"),
        "backend local { path = \"carina.state.json\" }\n",
    )
    .expect("write backend fixture");
    std::fs::write(
        project.path().join("moves.crn"),
        format!(
            r#"moved {{
  from = test.thing '{STATE_ORIGIN}'
  to   = test.thing '{PROJECTED_HASH}'
}}
"#,
        ),
    )
    .expect("write explicit move fixture");
    std::fs::write(
        project.path().join("resource.crn"),
        r#"let typed = test.thing {
  mode = test.thing.Mode.allow
  priority = 7
}
"#,
    )
    .expect("write named resource fixture");

    let loaded = load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .expect("load multi-file fixture");
    let parsed = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            carina_core::module_resolver::resolve_modules_with_providerless_config(
                loaded.parsed,
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                session,
                &SchemaRegistry::new(),
                carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("test fixture crosses module resolution")
        },
    );
    assert_eq!(parsed.state_blocks.len(), 1, "fixture must parse one move");
    let provider_configs = resolved_provider_configs_from_resolved(&parsed, &HashMap::new());
    let parsed = parsed
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("anonymous move fixture has no parser placeholders");
    let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(RawEnumStateFactory)],
        provider_configs.as_provider_configs(),
    );

    let mut row = carina_state::state::ResourceState::try_applied(
        "thing",
        STATE_ORIGIN,
        "test",
        "provider-id",
    )
    .expect("typed state identifier is non-empty")
    .with_attribute("mode", serde_json::json!("Allow"))
    .with_attribute("priority", serde_json::json!(7));
    row.binding = None;
    let mut persisted = StateFile::new();
    persisted
        .upsert_resource(row)
        .expect("typed state row is unique");
    let state_path = project.path().join("carina.state.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&persisted).expect("serialize real state fixture"),
    )
    .expect("write real state fixture");
    let state_file = carina_state::state::load_state(
        &std::fs::read_to_string(&state_path).expect("read real state fixture"),
    )
    .expect("decode real state fixture");
    let state_origin =
        ResolvedResourceId::with_provider_identity("test", "thing", STATE_ORIGIN, None);
    let projected_hash =
        ResolvedResourceId::with_provider_identity("test", "thing", PROJECTED_HASH, None);

    let detected = detect_anonymous_to_named_moves_to_fixed_point(
        wiring.context(),
        &parsed.resources,
        provider_configs.as_provider_configs(),
        &state_file,
        &resolved_move_pairs_for_test([(state_origin.clone(), projected_hash)]),
        &StateBlockClaims::empty(),
    )
    .expect("projected anonymous-to-named detection must converge");

    assert_eq!(detected.len(), 1, "expected one final rename: {detected:?}");
    assert_eq!(detected[0].from(), &state_origin);
    assert_eq!(detected[0].to().identity_str(), "typed");
}

#[tokio::test]
async fn anonymous_to_named_two_destinations_for_one_orphan_are_ambiguous() {
    use carina_core::config_loader::load_configuration_with_config;

    const ANONYMOUS_NAME: &str = "test_thing_33333333";
    let first_then_second = r#"let first = test.thing {
  mode = test.thing.Mode.allow
  priority = 7
}

let second = test.thing {
  mode = test.thing.Mode.allow
  priority = 7
}
"#;
    let second_then_first = r#"let second = test.thing {
  mode = test.thing.Mode.allow
  priority = 7
}

let first = test.thing {
  mode = test.thing.Mode.allow
  priority = 7
}
"#;

    for resources in [first_then_second, second_then_first] {
        let project = tempfile::tempdir().expect("create temporary project");
        std::fs::write(project.path().join("providers.crn"), "provider test {}\n")
            .expect("write provider fixture");
        std::fs::write(
            project.path().join("main.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .expect("write backend fixture");
        std::fs::write(project.path().join("resources.crn"), resources)
            .expect("write competing resources fixture");

        let loaded = load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &SchemaRegistry::new(),
        )
        .expect("load multi-file fixture");
        let parsed = loaded.parsed.into_parsed();
        let provider_configs = resolved_provider_configs(&parsed);
        let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            vec![Box::new(RawEnumStateFactory)],
            provider_configs.as_provider_configs(),
        );
        let canonical_resources = canonical_pair(
            &parsed,
            parsed.resources.clone(), // allow: direct — plan-time reconciliation
            wiring.context().schemas(),
        );
        let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);

        let mut row = carina_state::state::ResourceState::try_applied(
            "thing",
            ANONYMOUS_NAME,
            "test",
            "provider-id",
        )
        .expect("typed state identifier is non-empty")
        .with_attribute("mode", serde_json::json!("Allow"))
        .with_attribute("priority", serde_json::json!(7));
        row.binding = None;
        let mut persisted = StateFile::new();
        persisted
            .upsert_resource(row)
            .expect("anonymous state row is unique");
        let state_path = project.path().join("carina.state.json");
        std::fs::write(
            &state_path,
            serde_json::to_vec_pretty(&persisted).expect("serialize real state fixture"),
        )
        .expect("write real state fixture");
        let state_file = Some(
            carina_state::state::load_state(
                &std::fs::read_to_string(&state_path).expect("read real state fixture"),
            )
            .expect("decode real state fixture"),
        );

        let planned = create_plan_from_parsed_with_upstream_with_ctx(
            validated,
            &provider_configs,
            &carina_state::ObservedStateFile::for_test((state_file).clone()),
            false,
            ProgressSink::Human,
            &crate::commands::plan::LoadedUpstreamBindings::for_test(
                std::collections::BTreeMap::new(),
            ),
            &StateBlockClaims::default(),
            &crate::test_support::empty_state_block_targets(),
            crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
        )
        .await
        .expect("a contested orphan must fall back to delete and create");

        assert!(
            planned
                .resources()
                .plan
                .effects()
                .iter()
                .all(|effect| !matches!(effect, Effect::Move(_))),
            "neither resource may claim the contested row: {:#?}",
            planned.resources().plan.effects(),
        );
    }
}

#[tokio::test]
async fn anonymous_to_named_cross_pass_contest_withdraws_all_moves_in_both_orders() {
    use carina_core::config_loader::load_configuration_with_config;
    use std::hash::{Hash, Hasher};

    const MATCHING_ORPHAN: &str = "awscc_ec2_route_11111111";
    let simhash_only_orphan = {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        "route_table_id=ResourceRef(direct.id)".hash(&mut hasher);
        format!("awscc_ec2_route_{:016x}", hasher.finish())
    };
    let direct_then_deferred = r#"let direct = awscc.ec2.Route {
  route_table_id = "rtb-private"
}

let deferred = awscc.ec2.Route {
  route_table_id = direct.id
}
"#;
    let deferred_then_direct = r#"let deferred = awscc.ec2.Route {
  route_table_id = direct.id
}

let direct = awscc.ec2.Route {
  route_table_id = "rtb-private"
}
"#;

    for resources in [direct_then_deferred, deferred_then_direct] {
        let project = tempfile::tempdir().expect("create temporary project");
        std::fs::write(project.path().join("providers.crn"), "provider awscc {}\n")
            .expect("write provider fixture");
        std::fs::write(
            project.path().join("main.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .expect("write backend fixture");
        std::fs::write(project.path().join("resources.crn"), resources)
            .expect("write competing resources fixture");

        let loaded = load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &SchemaRegistry::new(),
        )
        .expect("load multi-file fixture");
        let parsed = loaded.parsed.into_parsed();
        let provider_configs = resolved_provider_configs(&parsed);
        let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            vec![Box::new(AssociationCreateOnlyFactory)],
            provider_configs.as_provider_configs(),
        );
        let canonical_resources = canonical_pair(
            &parsed,
            parsed.resources.clone(), // allow: direct — plan-time reconciliation
            wiring.context().schemas(),
        );
        let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);

        let mut matching = carina_state::state::ResourceState::try_applied(
            "ec2.Route",
            MATCHING_ORPHAN,
            "awscc",
            "matching-provider-id",
        )
        .expect("matching state identifier is non-empty")
        .with_attribute("route_table_id", serde_json::json!("rtb-private"))
        .with_attribute("id", serde_json::json!("rtb-private"));
        matching.binding = None;
        let mut simhash_only = carina_state::state::ResourceState::try_applied(
            "ec2.Route",
            test_identity(simhash_only_orphan.clone()),
            "awscc",
            "simhash-provider-id",
        )
        .expect("fallback state identifier is non-empty")
        .with_attribute("legacy_marker", serde_json::json!(true));
        simhash_only.binding = None;
        let mut persisted = StateFile::new();
        persisted
            .upsert_resource(matching)
            .expect("matching anonymous row is unique");
        persisted
            .upsert_resource(simhash_only)
            .expect("fallback anonymous row is unique");
        let state_path = project.path().join("carina.state.json");
        std::fs::write(
            &state_path,
            serde_json::to_vec_pretty(&persisted).expect("serialize real state fixture"),
        )
        .expect("write real state fixture");
        let state_file = Some(
            carina_state::state::load_state(
                &std::fs::read_to_string(&state_path).expect("read real state fixture"),
            )
            .expect("decode real state fixture"),
        );

        let planned = create_plan_from_parsed_with_upstream_with_ctx(
            validated,
            &provider_configs,
            &carina_state::ObservedStateFile::for_test((state_file).clone()),
            false,
            ProgressSink::Human,
            &crate::commands::plan::LoadedUpstreamBindings::for_test(
                std::collections::BTreeMap::new(),
            ),
            &StateBlockClaims::default(),
            &crate::test_support::empty_state_block_targets(),
            crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
        )
        .await
        .expect("a cross-pass contest must fall back to delete and create");
        let effects = planned.resources().plan.effects();

        assert!(
            effects
                .iter()
                .all(|effect| !matches!(effect, Effect::Move(_))),
            "neither named resource may move a row after the later contest: {effects:#?}",
        );
    }
}

#[test]
fn data_source_reads_select_only_the_owning_identical_anonymous_call() {
    let tmp = tempfile::tempdir().expect("temporary project");
    let module_dir = tmp.path().join("modules/query");
    let root_dir = tmp.path().join("root");
    std::fs::create_dir_all(&module_dir).unwrap();
    std::fs::create_dir_all(&root_dir).unwrap();
    std::fs::write(
        module_dir.join("main.crn"),
        r#"
attributes {
  marker = "fixed"
}

let matches = read mock.test.Matches {
  pattern = "fixed"
}
"#,
    )
    .unwrap();
    let root_body = r#"
let query = use {
  source = "$MODULE"
}

query {}
query {}
"#
    .replace("$MODULE", &module_dir.display().to_string());
    let root_file = root_dir.join("main.crn");
    std::fs::write(&root_file, &root_body).unwrap();

    let config =
        carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let parsed = carina_core::parser::parse_file(&root_body, &root_file, &config)
        .expect("root fixture must parse");
    let parsed =
        carina_core::validation::deferred_types::with_session_for_test(&config, |session| {
            carina_core::module_resolver::resolve_modules_with_providerless_config(
                carina_core::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                &carina_core::paths::ResolvedPath::new(&root_dir).unwrap(),
                session,
                &SchemaRegistry::new(),
                carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("anonymous calls must expand")
        });
    let parsed = parsed
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("anonymous module-call fixture has no parser placeholders");

    assert_eq!(
        parsed.compositions.len(),
        2,
        "fixture must produce two calls"
    );
    assert_eq!(
        parsed.data_sources.len(),
        2,
        "each anonymous call must produce its own query"
    );
    let relevant = relevant_compositions_for_data_source_reads(
        &[],
        &parsed.compositions,
        std::slice::from_ref(&parsed.data_sources[0]),
        &parsed.data_sources,
    );

    assert_eq!(relevant.len(), 1);
    assert_eq!(
        relevant[0].call_path().immediate().id,
        parsed.compositions[0].call_path().immediate().id,
        "a query must be gated only by the parser-minted call path that owns it"
    );
}

#[test]
fn data_source_reads_include_every_ancestor_module_gate() {
    let tmp = tempfile::tempdir().expect("temporary project");
    let inner_dir = tmp.path().join("modules/inner");
    let outer_dir = tmp.path().join("modules/outer");
    let root_dir = tmp.path().join("root");
    for directory in [&inner_dir, &outer_dir, &root_dir] {
        std::fs::create_dir_all(directory).unwrap();
    }
    std::fs::write(
        inner_dir.join("main.crn"),
        r#"
let matches = read mock.test.Matches {
  pattern = "fixed"
}

attributes {
  marker = "inner"
}
"#,
    )
    .unwrap();
    std::fs::write(
        outer_dir.join("main.crn"),
        format!(
            r#"
let inner = use {{
  source = "{}"
}}

inner {{}}

attributes {{
  marker = "outer"
}}
"#,
            inner_dir.display(),
        ),
    )
    .unwrap();
    let root_body = format!(
        r#"
let outer = use {{
  source = "{}"
}}

outer {{}}
"#,
        outer_dir.display(),
    );
    let root_file = root_dir.join("main.crn");
    std::fs::write(&root_file, &root_body).unwrap();

    let config =
        carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let parsed = carina_core::parser::parse_file(&root_body, &root_file, &config)
        .expect("root fixture must parse");
    let parsed =
        carina_core::validation::deferred_types::with_session_for_test(&config, |session| {
            carina_core::module_resolver::resolve_modules_with_providerless_config(
                carina_core::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                &carina_core::paths::ResolvedPath::new(&root_dir).unwrap(),
                session,
                &SchemaRegistry::new(),
                carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("nested calls must expand")
        });
    let parsed = parsed
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("nested module-call fixture has no parser placeholders");

    let outer = parsed
        .compositions
        .iter()
        .find(|composition| composition.call_path().calls().count() == 1)
        .expect("outer composition");
    let relevant = relevant_compositions_for_data_source_reads(
        &[],
        &parsed.compositions,
        &parsed.data_sources,
        &parsed.data_sources,
    );

    assert!(
        relevant.iter().any(|composition| {
            composition.call_path().immediate().id == outer.call_path().immediate().id
        }),
        "the query's outer ancestor must retain its module gate: {relevant:#?}",
    );
}

#[test]
fn execution_minting_checks_load_completeness_after_skipped_validation_in_provider_name_order() {
    let provider_configs = || -> Vec<ProviderConfig<ParserPlaceholder>> {
        ["zeta", "alpha"]
            .into_iter()
            .map(|name| ProviderConfig {
                name: name.to_string(),
                source: Some(
                    format!("file:///definitely-missing/{name}.wasm")
                        .parse()
                        .unwrap(),
                ),
                version: None,
                revision: None,
                unresolved_attributes: Default::default(),
                binding: None,
                attributes: Default::default(),
                default_tags: Default::default(),
            })
            .collect::<Vec<_>>()
    };
    let incomplete_load = || {
        let provider_configs = provider_configs();
        ProviderLoad::for_test_with_load_errors(
            &crate::test_support::TestCommandRuntime::new(),
            Vec::new(),
            &provider_configs,
            HashMap::from([
                ("zeta".to_string(), "zeta failed".to_string()),
                ("alpha".to_string(), "alpha failed".to_string()),
            ]),
        )
    };
    let invalid_config = || {
        crate::test_support::inferred_fixture(
            "provider zeta { source = 'file:///definitely-missing/zeta.wasm' }\nprovider alpha { source = 'file:///definitely-missing/alpha.wasm' }\narguments { unrelated: String }\n",
        )
    };

    let evaluated_error = match incomplete_load().validate_evaluated_config(
        carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(invalid_config()),
        &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        true,
        &[],
    ) {
        Ok(_) => panic!("incomplete provider loads must not mint execution wiring"),
        Err(error) => error,
    };
    let unresolved = carina_core::parser::ParsedFile::default();
    let pair_error = match incomplete_load().validate_config_pair(
        carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(invalid_config()),
        carina_core::config_loader::UnresolvedConfigSnapshot::from_parsed(unresolved),
        &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        true,
        &[],
    ) {
        Ok(_) => panic!("incomplete provider loads must not mint execution wiring"),
        Err(error) => error,
    };

    let expected = "arguments blocks are only valid inside module definitions, not in root configurations.\nalpha failed\nzeta failed";
    assert_eq!(evaluated_error.to_string(), expected);
    assert_eq!(pair_error.to_string(), expected);
}

#[test]
fn skipped_resource_validation_keeps_partial_catalog_through_binding_readiness() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("main.crn"),
        "provider unavailable {}\nfn echo(value: Missing): Missing { value }\nlet result = echo('ok')\n",
    )
    .unwrap();
    let project_path = carina_core::paths::ResolvedPath::new(project.path()).unwrap();
    let loaded = carina_core::config_loader::load_configuration_with_config(
        &project_path,
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .unwrap();
    let providers = || {
        ProviderLoad::for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            Vec::new(),
            &loaded.parsed.providers,
        )
    };
    let reporting_providers = providers();
    let report = reporting_providers.validation_report(&loaded.parsed, &project_path, true, &[]);
    assert!(!report.provider_type_warnings().is_empty());
    report
        .into_result()
        .expect("partial annotations must defer");

    providers()
        .validate_evaluated_config(loaded.parsed.clone(), &project_path, true, &[])
        .expect("binding readiness must retain the partial catalog");
    providers()
        .validate_config_pair(
            loaded.parsed.clone(),
            loaded.unresolved_parsed,
            &project_path,
            true,
            &[],
        )
        .expect("paired binding readiness must retain the partial catalog");
}

#[test]
fn settlement_includes_checks_from_binding_readiness() {
    use carina_core::validation::deferred_types::ProviderTypeCheckSite;
    let context = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
    );
    let parsed = carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(
        carina_core::parser::InferredFile::default(),
    );
    let expected = carina_core::parser::parse_type_expr_str(
        "Missing",
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let report = validation_report_with(
        &context,
        &HashMap::new(),
        &parsed,
        &carina_core::paths::ResolvedPath::new(".").unwrap(),
        ValidationMode::Recovery,
        &[],
        crate::commands::ConfigNameResolution::EvaluatedOnly,
        |_parsed, catalog| {
            catalog.record(
                &expected,
                ProviderTypeCheckSite::new(
                    carina_core::parser::parse_file(
                        "attributes { value: Missing = 'id' }",
                        Path::new("main.crn"),
                        &carina_core::parser::ProviderContext::new(
                            carina_core::EnvironmentSnapshot::empty(),
                        ),
                    )
                    .unwrap()
                    .attribute_params[0]
                        .type_check_location()
                        .clone(),
                    "binding readiness",
                ),
            );
            Ok(())
        },
    );
    let errors = report.into_errors();
    assert_eq!(errors.len(), 1);
    let message = errors[0].to_string();
    assert!(message.contains("binding readiness"), "{message}");
    assert!(
        message.contains("remained deferred in a fully loaded provider catalog"),
        "{message}"
    );
}

#[test]
fn plan_config_minting_rejects_a_standalone_module_template() {
    let project = tempfile::tempdir().expect("temporary standalone module");
    std::fs::write(
        project.path().join("main.crn"),
        r#"arguments { flag: Bool }
attributes {
  value: String = if flag { "yes" } else { "no" }
}
"#,
    )
    .unwrap();
    let loaded = carina_core::config_loader::load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .expect("standalone module loads");
    let providers = ProviderLoad::for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &loaded.parsed.providers,
    );

    let error = providers
        .validate_config_pair(
            loaded.parsed,
            loaded.unresolved_parsed,
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            false,
            &loaded.duplicate_declarations,
        )
        .expect_err("planning-ready config minting must audit unresolved module templates")
        .to_string();

    assert!(
        error.contains("cannot publish a reusable module template")
            && error.contains("argument-dependent `if`"),
        "unexpected planning-readiness error: {error}",
    );
}

#[test]
fn plan_style_config_pair_minting_collects_load_and_unrelated_validation_errors() {
    let provider: ProviderConfig<ParserPlaceholder> = ProviderConfig {
        name: "broken".to_string(),
        source: Some("file:///definitely-missing/broken.wasm".parse().unwrap()),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };
    let providers = ProviderLoad::for_test_with_load_errors(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        std::slice::from_ref(&provider),
        HashMap::from([("broken".to_string(), "broken provider failed".to_string())]),
    );
    let parsed = crate::test_support::inferred_fixture(
        "provider broken { source = 'file:///definitely-missing/broken.wasm' }\narguments { unrelated: String }\n",
    );

    let unresolved = carina_core::config_loader::UnresolvedConfigSnapshot::from_parsed(
        carina_core::parser::ParsedFile::default(),
    );
    let error = match providers.validate_config_pair(
        carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed),
        unresolved,
        &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        false,
        &[],
    ) {
        Ok(_) => panic!("plan-style validation must reject both independent errors"),
        Err(error) => error,
    };
    let message = error.to_string();

    assert!(message.contains("broken provider failed"), "{message}");
    assert!(message.contains("arguments blocks"), "{message}");
}

#[test]
fn plan_style_config_pair_rejects_undefined_deferred_for_iterable() {
    let project = tempfile::tempdir().expect("undefined iterable plan fixture");
    let child = project.path().join("child");
    std::fs::create_dir(&child).expect("create child module");
    std::fs::write(
        child.join("main.crn"),
        "arguments { item: String }\nattributes { value = item }\n",
    )
    .expect("write child module");
    std::fs::write(
        project.path().join("main.crn"),
        "let child = use { source = './child' }\n\
         let items = ['one']\n\
         let mods = for n in itmes { child { item = n } }\n",
    )
    .expect("write root configuration");

    let loaded = carina_core::config_loader::load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .expect("load plan fixture");
    let providers = ProviderLoad::for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &loaded.parsed.providers,
    );
    let error = match providers.validate_config_pair(
        loaded.parsed,
        loaded.unresolved_parsed,
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        false,
        &loaded.duplicate_declarations,
    ) {
        Ok(_) => panic!("plan-style validation must reject the undefined loop iterable"),
        Err(error) => error,
    };
    let message = error.to_string();

    assert!(
        message.contains("Undefined identifier `itmes`"),
        "{message}"
    );
    assert!(message.contains("Did you mean `items`"), "{message}");
    assert!(message.contains("main.crn"), "{message}");
}

#[test]
fn plan_style_config_pair_rejects_module_internal_undefined_deferred_for_iterable() {
    let project = tempfile::tempdir().expect("module undefined iterable plan fixture");
    let parent = project.path().join("parent");
    std::fs::create_dir(&parent).expect("create parent module");
    std::fs::write(
        parent.join("main.crn"),
        "let items = ['one']\n\
         let resources = for item in itmes {\n\
           mock.test.resource { name = item }\n\
         }\n\
         attributes { value = 'parent' }\n",
    )
    .expect("write parent module");
    std::fs::write(
        project.path().join("main.crn"),
        "let parent = use { source = './parent' }\nparent {}\n",
    )
    .expect("write root configuration");

    let loaded = carina_core::config_loader::load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .expect("load plan fixture");
    let providers = ProviderLoad::for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &loaded.parsed.providers,
    );
    let error = match providers.validate_config_pair(
        loaded.parsed,
        loaded.unresolved_parsed,
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        false,
        &loaded.duplicate_declarations,
    ) {
        Ok(_) => panic!("plan-style validation must reject the module-internal typo"),
        Err(error) => error,
    };
    let message = error.to_string();

    assert!(
        message.contains("Undefined identifier `itmes`"),
        "{message}"
    );
    assert!(message.contains("parent/main.crn"), "{message}");
    assert!(
        message.contains("module call in main.crn at line 2"),
        "{message}"
    );
}

#[test]
fn plan_style_config_pair_reports_every_undefined_deferred_for_iterable() {
    let project = tempfile::tempdir().expect("multiple undefined iterable plan fixture");
    let child = project.path().join("child");
    let parent = project.path().join("parent");
    std::fs::create_dir(&child).expect("create child module");
    std::fs::create_dir(&parent).expect("create parent module");
    std::fs::write(
        child.join("main.crn"),
        "let first_resources = for item in frist_items {\n\
           mock.test.resource { name = item }\n\
         }\n\
         let second_resources = for item in secnd_items {\n\
           mock.test.resource { name = item }\n\
         }\n\
         attributes { value = 'child' }\n",
    )
    .expect("write child module");
    std::fs::write(
        parent.join("main.crn"),
        "let child = use { source = '../child' }\n\
         child {}\n\
         attributes { value = 'parent' }\n",
    )
    .expect("write parent module");
    std::fs::write(
        project.path().join("main.crn"),
        "let parent = use { source = './parent' }\nparent {}\n",
    )
    .expect("write root configuration");

    let loaded = carina_core::config_loader::load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .expect("load plan fixture");
    let providers = ProviderLoad::for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &loaded.parsed.providers,
    );
    let error = match providers.validate_config_pair(
        loaded.parsed,
        loaded.unresolved_parsed,
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        false,
        &loaded.duplicate_declarations,
    ) {
        Ok(_) => panic!("plan-style validation must reject both undefined loop iterables"),
        Err(error) => error,
    };
    let message = error.to_string();

    assert!(
        message.contains("Undefined identifier `frist_items`"),
        "{message}"
    );
    assert!(
        message.contains("Undefined identifier `secnd_items`"),
        "{message}"
    );
}

#[test]
fn hard_reporting_load_returns_schema_only_diagnostics() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let base = tempfile::tempdir().unwrap();
    let provider: ProviderConfig = ProviderConfig {
        name: "mock".to_string(),
        source: Some("file:///definitely-missing/mock.wasm".parse().unwrap()),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };
    let (providers, hard_error) = ProviderLoad::load_reporting(
        &user_dirs,
        &[provider.clone(), provider],
        &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
        &mut crate::commands::human_provider_notices(user_dirs.color_mode()),
    )
    .expect("test mock inputs must be valid");
    assert!(
        hard_error
            .as_ref()
            .is_some_and(|error| error.to_string().contains("declared more than once")),
        "fixture must exercise the hard loader failure"
    );

    let parsed = carina_core::parser::InferredFile::default();
    let parsed = carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed);
    let report = providers.validation_report(
        &parsed,
        &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
        true,
        &[],
    );

    assert!(report.errors().is_empty());
    assert!(report.schemas().iter().next().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_sourced_default_provider_kind_stops_before_a_second_load() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let tmp = tempfile::tempdir().unwrap();
    let source_path = tmp.path().join("duplicate-provider.wasm");
    let installed_path = tmp
        .path()
        .join(".carina/providers/file/duplicate-provider/duplicate-provider.wasm");
    std::fs::create_dir_all(installed_path.parent().unwrap()).unwrap();
    std::fs::write(&source_path, b"duplicate fixture").unwrap();
    std::fs::write(&installed_path, b"duplicate fixture").unwrap();
    let config: carina_core::parser::ExpandedProviderConfig = ProviderConfig {
        name: "duplicate".into(),
        source: Some(format!("file://{}", source_path.display()).parse().unwrap()),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };
    let configs = [config.clone(), config];

    let hard_loads = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&hard_loads);

    let result = build_factories_from_providers_impl_using_for_test(
        &user_dirs,
        &provider_loading_configs(&configs),
        &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
        move |_verified| {
            observed.fetch_add(1, Ordering::SeqCst);
            async {
                Err(carina_plugin_host::WasmProviderLoadError::Other(
                    "first load failed".into(),
                ))
            }
        },
        &mut crate::wiring::ProviderNoticeSink::new(move |_| {}),
    );
    let Err(error) = result else {
        panic!("duplicate sourced defaults must be a hard validation error")
    };

    let AppError::Validation(message) = error else {
        panic!("expected duplicate-provider validation error")
    };
    assert!(message.contains("duplicate"), "{message}");
    assert_eq!(hard_loads.load(Ordering::SeqCst), 1);
}

fn parse(
    input: &str,
    config: &carina_core::parser::ProviderContext,
) -> Result<carina_core::parser::ParsedFile, carina_core::parser::ParseError> {
    carina_core::parser::parse_file(input, std::path::Path::new("wiring_test.crn"), config)
}

fn pathless_test_type(
    attr_type: carina_core::schema::AttributeType,
) -> carina_core::schema::RootlessType {
    carina_core::schema::ValidatedConfigSchema::validate(BTreeMap::from([(
        "value".to_string(),
        attr_type,
    )]))
    .expect("test config type must be valid")
    .rootless_type("value")
    .expect("test config type must exist")
}

macro_rules! unexpected_resume_create {
    () => {
        fn resume_create(
            &self,
            _request: carina_core::provider::ResumeCreateRequest,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::ResumeOutcome, carina_core::provider::ResumeFailure>,
        > {
            Box::pin(async { panic!("unexpected resume_create") })
        }
    };
}

enum ReadBehavior {
    WrongIdentity,
    Success,
    NotFound,
    ApiError,
    NotFoundThenSuccess,
    TransientThenSuccess,
    Transient,
}

fn resolved(resource: Resource) -> ResolvedResource {
    ResolvedResource::collect_resolved([resource])
        .expect("fixture identity resolves")
        .remove(0)
}

fn test_data_source_values(
    data_sources: &[DataSource],
    states: &HashMap<ResourceId, State>,
) -> DataSourceValues {
    DataSourceValues::from_data_sources(data_sources, |data_source| {
        states.get(&data_source.id).map_or_else(
            || DataSourceValue::deferred_to_apply(Vec::new()),
            |state| DataSourceValue::read(state.clone().to_snapshot()),
        )
    })
}

fn resolve_file_for_test<E>(
    parsed: carina_core::parser::File<E>,
) -> carina_core::parser::ModuleResolvedFile<E::Absolute>
where
    E: carina_core::parser::ResolveExportBindingPhase<carina_core::resource::ParserPlaceholder>,
{
    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            carina_core::module_resolver::resolve_modules_with_providerless_config(
                carina_core::config_loader::RootDirectoryParse::from_parsed_for_test(parsed),
                &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                session,
                &carina_core::schema::SchemaRegistry::new(),
                carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("test fixture crosses module resolution")
        },
    )
}

fn canonical_unresolved(
    resources: Vec<Resource>,
    schemas: &SchemaRegistry,
) -> CanonicalResourcePair<carina_core::parser::ExpandedParsedExportParam> {
    let mut parsed = carina_core::parser::ExpandedParsedFile::default();
    parsed.resources = resources;
    carina_core::schema::resolve_file_block_names_with_schemas(&mut parsed, schemas)
        .expect("test block-name resolution must succeed");
    let unresolved = parsed.resources.clone(); // allow: direct — fixture test inspection
    CanonicalResourcePair::for_test(parsed, unresolved)
}

const TEST_COMMIT_SHA: &str = "abcdef0123456789abcdef0123456789abcdef01";

fn test_commit_sha() -> carina_provider_resolver::CommitSha {
    serde_json::from_str(&format!("{TEST_COMMIT_SHA:?}"))
        .expect("test commit SHA must be canonical")
}

fn test_artifact_id(value: u64) -> carina_provider_resolver::ArtifactId {
    serde_json::from_str(&value.to_string()).expect("test artifact ID must be numeric")
}

fn canonical_pair<E>(
    evaluated: &carina_core::parser::File<E>,
    unresolved_resources: Vec<
        Resource<ModuleSource, ParserPlaceholder, carina_core::resource::RelativeBindingName>,
    >,
    schemas: &SchemaRegistry,
) -> CanonicalResourcePair<
    <E::Absolute as carina_core::parser::IntoExpandedExportParam<
        carina_core::resource::AbsoluteBindingAddress,
    >>::Expanded,
>
where
    E: Clone
        + carina_core::parser::ResolveExportBindingPhase<carina_core::resource::ParserPlaceholder>,
    E::Absolute:
        carina_core::parser::IntoExpandedExportParam<carina_core::resource::AbsoluteBindingAddress>,
{
    let mut unresolved = carina_core::parser::ParsedFile::default();
    unresolved.resources = unresolved_resources;
    let pair = resolve_config_block_names_for_test(
        resolve_file_for_test(evaluated.clone()),
        carina_core::config_loader::UnresolvedConfigSnapshot::from_parsed(unresolved),
        schemas,
    )
    .expect("test block-name resolution must succeed");
    ParserCanonicalResourcePair::from_block_pair(pair, schemas)
        .into_expanded_for_test()
        .expect("test values must contain no leftover parser placeholders")
}

fn canonical_pair_from_resolved<
    E: Clone
        + carina_core::parser::IntoExpandedExportParam<carina_core::resource::AbsoluteBindingAddress>,
>(
    evaluated: &carina_core::parser::ModuleResolvedFile<E>,
    unresolved_resources: Vec<
        Resource<ModuleSource, ParserPlaceholder, carina_core::resource::AbsoluteBindingAddress>,
    >,
    schemas: &SchemaRegistry,
) -> CanonicalResourcePair<E::Expanded> {
    let mut evaluated = evaluated.clone();
    carina_core::schema::resolve_file_block_names_with_schemas(&mut evaluated, schemas)
        .expect("test evaluated block-name resolution must succeed");
    let mut unresolved = evaluated.clone();
    unresolved.resources = unresolved_resources;
    carina_core::schema::resolve_file_block_names_with_schemas(&mut unresolved, schemas)
        .expect("test unresolved block-name resolution must succeed");
    ParserCanonicalResourcePair::for_test(evaluated, unresolved.resources, schemas)
        .into_expanded_for_test()
        .expect("test values must contain no leftover parser placeholders")
}

fn canonical_expanded_pair<E: Clone>(
    evaluated: &carina_core::parser::ExpandedFile<E>,
    unresolved_resources: Vec<Resource>,
    schemas: &SchemaRegistry,
) -> CanonicalResourcePair<E> {
    let mut evaluated = evaluated.clone();
    carina_core::schema::resolve_file_block_names_with_schemas(&mut evaluated, schemas)
        .expect("test evaluated block-name resolution must succeed");
    let mut unresolved = carina_core::parser::ExpandedParsedFile::default();
    unresolved.resources = unresolved_resources;
    carina_core::schema::resolve_file_block_names_with_schemas(&mut unresolved, schemas)
        .expect("test unresolved block-name resolution must succeed");
    CanonicalResourcePair::for_test(evaluated, unresolved.resources)
}

fn build_resource_views_pair_for_test(
    unresolved: CanonicalResourcePair<carina_core::parser::ExpandedParsedExportParam>,
    _state_file: Option<&StateFile>,
    inputs: LivePreApplyInputs<'_>,
) -> Result<(ResolvedResourceViews, ResolvedResourceViews), carina_core::resolver::ResolutionError>
{
    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            ResolvedResourceViews::build_pair_with_stability(
                &unresolved,
                inputs,
                &HashMap::new(),
                session,
            )
        },
    )
}

fn resolved_provider_configs<E>(
    parsed: &carina_core::parser::File<E>,
) -> carina_core::parser::ResolvedProviderConfigs
where
    E: Clone
        + carina_core::parser::ResolveExportBindingPhase<carina_core::resource::ParserPlaceholder>,
    E::Absolute:
        carina_core::parser::IntoExpandedExportParam<carina_core::resource::AbsoluteBindingAddress>,
{
    resolved_provider_configs_with_remote(parsed, &HashMap::new())
}

fn resolved_provider_configs_from_resolved<
    E: Clone
        + carina_core::parser::IntoExpandedExportParam<carina_core::resource::AbsoluteBindingAddress>,
>(
    parsed: &carina_core::parser::ModuleResolvedFile<E>,
    remote: &HashMap<String, HashMap<String, Value<ParserPlaceholder>>>,
) -> carina_core::parser::ResolvedProviderConfigs {
    let parsed = parsed
        .clone()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("test provider config must contain no parser placeholders");
    let remote = remote
        .iter()
        .map(|(binding, attributes)| {
            carina_core::resource::into_expanded_value_map::<HashMap<_, _>, _>(
                attributes.clone(),
                None,
            )
            .map(|attributes| (binding.clone(), attributes))
        })
        .collect::<Result<HashMap<_, _>, _>>()
        .expect("test remote bindings contain no parser placeholders");
    let remote = carina_core::upstream_exports::remote_bindings_for_test(remote);
    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            carina_core::parser::resolve_provider_attributes_with_remote(
                &parsed,
                &remote,
                session,
                &carina_core::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .expect("test provider configs must resolve")
}

fn tied_union_error_with_attributes(first: &'static str, second: &'static str) -> TypeError {
    let rejecting_member = |attribute: &'static str, pattern: &'static str| {
        carina_core::schema::AttributeType::refined_string_with_validator(
            TypeIdentity::bare("TestValidator"),
            None,
            None,
            carina_core::schema::validator(move |_| {
                Err(TypeError::PatternMismatch {
                    value: "invalid".into(),
                    pattern: carina_core::schema::PatternSpec::new(
                        pattern,
                        carina_core::schema::PatternMatch::Full,
                    )
                    .into(),
                    attribute: Some(attribute.to_string()),
                    type_name: None,
                })
            }),
            None,
        )
    };
    let union = carina_core::schema::AttributeType::union(vec![
        rejecting_member(first, "^first$"),
        rejecting_member(second, "^second$"),
    ]);

    pathless_test_type(union)
        .validate(&Value::<carina_core::resource::NoPlaceholder>::Concrete(
            ConcreteValue::String("invalid".into()),
        ))
        .expect_err("both union members must reject the value")
}

fn tied_union_error_with_one_unattributed_failure() -> TypeError {
    let attributed = carina_core::schema::AttributeType::refined_string_with_validator(
        TypeIdentity::bare("TestValidator"),
        None,
        None,
        carina_core::schema::validator(|_| {
            Err(TypeError::PatternMismatch {
                value: "invalid".into(),
                pattern: carina_core::schema::PatternSpec::new(
                    "^first$",
                    carina_core::schema::PatternMatch::Full,
                )
                .into(),
                attribute: Some("target".to_string()),
                type_name: None,
            })
        }),
        None,
    );
    let unattributed = carina_core::schema::AttributeType::refined_string_with_validator(
        TypeIdentity::bare("TestValidator"),
        None,
        None,
        carina_core::schema::validator(|_| {
            Err(TypeError::ValidationFailed {
                message: "second failure".into(),
            })
        }),
        None,
    );

    pathless_test_type(carina_core::schema::AttributeType::union(vec![
        attributed,
        unattributed,
    ]))
    .validate(&Value::<carina_core::resource::NoPlaceholder>::Concrete(
        ConcreteValue::String("invalid".into()),
    ))
    .expect_err("both union members must reject the value")
}

#[test]
fn tied_union_error_reports_shared_attribute() {
    let error = tied_union_error_with_attributes("target", "target");
    assert_eq!(error.attribute_name(), Some("target"));
}

#[test]
fn tied_union_error_with_different_attributes_has_no_single_attribute() {
    let error = tied_union_error_with_attributes("first", "second");
    assert_eq!(error.attribute_name(), None);
}

#[test]
fn tied_union_error_ignores_failures_without_an_attribute() {
    let error = tied_union_error_with_one_unattributed_failure();
    assert_eq!(error.attribute_name(), Some("target"));
}

#[tokio::test]
async fn shared_desired_pipeline_runs_host_default_tag_normalization() {
    let public_tag = Value::Concrete(ConcreteValue::String("test-only-default-tag-secret".into()));
    let provider_config: carina_core::parser::ExpandedProviderConfig = ProviderConfig {
        name: BUILTIN_PROVIDER_NAME.to_string(),
        attributes: Default::default(),
        default_tags: (IndexMap::<String, _>::from([(
            "SecretTag".to_string(),
            public_tag.clone(),
        )]))
        .try_into()
        .unwrap(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    };
    let provider_configs = vec![provider_config];
    let ctx = WiringContext::new_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &provider_configs,
    );
    let mut resources = vec![Resource::with_provider(
        BUILTIN_PROVIDER_NAME,
        "test.resource",
        "default-tag-target",
        None,
    )];

    prepare_desired_side_for_plan(
        &mut resources,
        &mut [],
        &provider_configs,
        &carina_core::provider::NoopNormalizer,
        &ctx,
    )
    .await
    .expect("test normalizer should traverse the shared desired pipeline");

    let Value::Concrete(ConcreteValue::Map(tags)) = resources[0]
        .attributes
        .get("tags")
        .expect("host default-tag normalization should merge default tags")
    else {
        panic!("merged tags must be a map")
    };
    carina_core::assert_differ_eq!(tags.get("SecretTag"), Some(&public_tag));
}

#[tokio::test]
async fn plan_desired_pipeline_rejects_unresolved_enums_at_every_schema_position() {
    struct EnumSchemaFactory;

    impl ProviderFactory for EnumSchemaFactory {
        fn name(&self) -> &str {
            "test"
        }

        fn display_name(&self) -> &str {
            "test"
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
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
            unreachable!("plan canonicalization test does not create providers")
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                Default::default(),
                Vec::new(),
            )
            .unwrap()
        }

        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
                let mode = PatternAttributeType::enum_(
                    carina_core::schema::enum_identity("Mode", Some("test.thing")),
                    Some(vec!["Allow".to_string()]),
                    vec![("Allow".to_string(), "allow".to_string())],
                    None,
                    None,
                );
                vec![
                    PatternResourceSchema::new("thing")
                        .attribute(PatternAttributeSchema::optional("top", mode.clone()).build())
                        .attribute(
                            PatternAttributeSchema::optional(
                                "nested",
                                PatternAttributeType::struct_(
                                    "Settings",
                                    vec![
                                        PatternStructField::optional("mode", mode.clone()).build(),
                                    ],
                                ),
                            )
                            .build(),
                        )
                        .attribute(
                            PatternAttributeSchema::optional(
                                "items",
                                PatternAttributeType::list(mode.clone()),
                            )
                            .build(),
                        )
                        .attribute(
                            PatternAttributeSchema::optional(
                                "unselected_union",
                                PatternAttributeType::union(vec![
                                    PatternAttributeType::list(mode),
                                    PatternAttributeType::map(PatternAttributeType::string()),
                                ]),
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

    let invalid = || {
        Value::Concrete(ConcreteValue::enum_identifier(
            "test.thing.Mode.not_a_member",
        ))
    };
    let cases = [
        ("top", invalid()),
        (
            "nested",
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "mode".to_string(),
                invalid(),
            )]))),
        ),
        (
            "items",
            Value::Concrete(ConcreteValue::List(vec![invalid()])),
        ),
        ("unselected_union", invalid()),
    ];

    for (attribute, value) in cases {
        let provider_configs: Vec<carina_core::parser::ExpandedProviderConfig> = Vec::new();
        let ctx = WiringContext::new_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            vec![Box::new(EnumSchemaFactory)],
            &provider_configs,
        );
        let mut resources = vec![
            Resource::with_provider("test", "thing", attribute, None)
                .with_attribute(attribute, value),
        ];

        let error = prepare_desired_side_for_plan(
            &mut resources,
            &mut [],
            &provider_configs,
            &carina_core::provider::NoopNormalizer,
            &ctx,
        )
        .await
        .expect_err("an unresolved enum must abort plan desired preprocessing");

        assert!(error.to_string().contains(attribute), "{error}");
        assert!(error.detail().cause().is_some());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_provider_name_mismatches_map_to_fatal_source_errors() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let tmp = tempfile::tempdir().unwrap();
    let wasm_path = tmp.path().join("provider.wasm");
    std::fs::write(&wasm_path, b"fixture").unwrap();
    let source: ProviderSource = format!("file://{}", wasm_path.display()).parse().unwrap();
    let config = ProviderConfig::<NoPlaceholder> {
        name: "configured".into(),
        source: Some(source.clone()),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };
    let installed = carina_provider_resolver::find_file_provider_source(
        &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &config.loading_projection(),
    )
    .unwrap();

    let reported_mismatch = installed.with_load_error(
        carina_plugin_host::WasmProviderLoadError::ProviderNameMismatch {
            configured: "configured".into(),
            reported: "reported".into(),
        },
    );
    let reported = source_provider_kind_mismatch_from_load_error(&source, &reported_mismatch)
        .expect("an artifact-reported name mismatch must be fatal");
    assert_eq!(
        reported.to_string(),
        format!(
            "Provider block kind 'configured' does not match loaded provider name 'reported' from source '{source}'."
        )
    );

    let installed_path = tmp
        .path()
        .join(".carina/providers/file/provider/provider.wasm");
    std::fs::create_dir_all(installed_path.parent().unwrap()).unwrap();
    std::fs::write(&installed_path, b"fixture").unwrap();

    let result = build_factories_from_providers_impl_using_for_test(
        &user_dirs,
        &provider_loading_configs(std::slice::from_ref(&config)),
        &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
        |_verified| async {
            Err(
                carina_plugin_host::WasmProviderLoadError::ProviderNameMismatch {
                    configured: "configured".into(),
                    reported: "reported".into(),
                },
            )
        },
        &mut crate::wiring::ProviderNoticeSink::new(move |_| {}),
    );
    let Err(error) = result else {
        panic!("artifact-reported provider kind mismatch must be fatal")
    };
    assert!(matches!(error, AppError::SourceProviderKindMismatch { .. }));
}

#[test]
fn unsigned_github_factory_load_uses_explicit_consent_error() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(unsigned_github_factory_load_case());
}

async fn unsigned_github_factory_load_case() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(user_dirs.user_dirs().trust_record_dir()).unwrap();
    let source = "github.com/carina-rs/carina-provider-aws";
    let version = "0.1.0";
    let provider_source: ProviderSource = source.parse().unwrap();
    let ProviderSource::Remote(remote_source) = &provider_source else {
        panic!("official source must be remote")
    };
    let wasm_path = carina_provider_resolver::cache_path_wasm(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &remote_source.source_key(),
        version,
    );
    std::fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
    std::fs::write(&wasm_path, b"official provider fixture").unwrap();
    let mut lock = carina_provider_resolver::LockFile::default();
    lock.upsert(carina_provider_resolver::LockEntry {
        name: "aws".into(),
        kind: carina_provider_resolver::LockEntryKind::GithubRelease {
            source: test_github_source(source),
            version: version.parse().unwrap(),
            tag: serde_json::from_str(&format!("\"v{version}\"")).unwrap(),
            asset_id: serde_json::from_str("42").unwrap(),
            constraint: None,
        },
        sha256: carina_provider_resolver::sha256_file(
            &carina_core::paths::ResolvedPath::new(&wasm_path).unwrap(),
        )
        .unwrap(),
        registry: None,
    });
    lock.save(&project.path().join("carina-providers.lock"))
        .unwrap();
    let config: carina_core::parser::ExpandedProviderConfig = ProviderConfig {
        name: "aws".into(),
        source: Some(provider_source),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };
    let loader_called = Arc::new(AtomicBool::new(false));
    let called = Arc::clone(&loader_called);

    let result = build_factories_from_providers_impl_using_for_test(
        &user_dirs,
        &provider_loading_configs(std::slice::from_ref(&config)),
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        move |verified| {
            assert!(verified.carina_rs_signed().is_none());
            called.store(true, Ordering::SeqCst);
            async {
                Err(carina_plugin_host::WasmProviderLoadError::EgressConsent(
                    carina_provider_resolver::EgressConsentError::MissingConsent,
                ))
            }
        },
        &mut crate::wiring::ProviderNoticeSink::new(move |_| {}),
    );

    let (factories, errors) = result.unwrap_or_else(|error| {
        panic!("unsigned GitHub sources must use the ordinary loader path: {error}")
    });
    assert!(loader_called.load(Ordering::SeqCst));
    assert!(factories.is_empty());
    let rendered = errors
        .get("aws")
        .expect("missing explicit consent must be reported");
    assert!(
        rendered
            .starts_with("the provider declares egress hosts but has no consented egress record"),
        "{rendered}"
    );
    assert!(
        std::fs::read_dir(user_dirs.user_dirs().trust_record_dir())
            .unwrap()
            .next()
            .is_none(),
        "loading must not manufacture an origin proof"
    );
}

fn resolved_provider_configs_with_remote<E>(
    parsed: &carina_core::parser::File<E>,
    remote: &HashMap<String, HashMap<String, Value>>,
) -> carina_core::parser::ResolvedProviderConfigs
where
    E: Clone
        + carina_core::parser::ResolveExportBindingPhase<carina_core::resource::ParserPlaceholder>,
    E::Absolute:
        carina_core::parser::IntoExpandedExportParam<carina_core::resource::AbsoluteBindingAddress>,
{
    let parsed = parsed
        .clone()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("test provider config must contain no parser placeholders");
    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            carina_core::parser::resolve_provider_attributes_with_remote(
                &parsed,
                &carina_core::upstream_exports::remote_bindings_for_test(remote.clone()),
                session,
                &carina_core::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .expect("test provider configs must resolve")
}

fn validated_provider_configs(
    configs: Vec<carina_core::parser::ExpandedProviderConfig>,
) -> carina_core::parser::ResolvedProviderConfigs {
    let mut parsed = carina_core::parser::ExpandedInferredFile::default();
    parsed.providers = configs;
    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            carina_core::parser::resolve_provider_attributes_with_remote(
                &parsed,
                &std::collections::BTreeMap::new(),
                session,
                &carina_core::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .expect("test provider configs must resolve")
}

#[allow(clippy::too_many_arguments)]
async fn create_plan_from_parsed_with_upstream_for_test<E>(
    parsed: &carina_core::parser::File<E>,
    provider_configs: &carina_core::parser::ResolvedProviderConfigs,
    unresolved_resources: &[Resource<
        ModuleSource,
        ParserPlaceholder,
        carina_core::resource::RelativeBindingName,
    >],
    state_file: &Option<StateFile>,
    refresh: bool,
    remote_bindings: &HashMap<String, HashMap<String, Value>>,
    state_block_claims: &StateBlockClaims,
    resolved_state_block_targets: &ResolvedStateBlockTargets,
    fixture_factories: Vec<Box<dyn ProviderFactory>>,
    base_dir: &Path,
) -> Result<PlanContext, AppError>
where
    E: Clone
        + carina_core::parser::ResolveExportBindingPhase<carina_core::resource::ParserPlaceholder>,
    E::Absolute:
        carina_core::parser::IntoExpandedExportParam<carina_core::resource::AbsoluteBindingAddress>,
    <E::Absolute as carina_core::parser::IntoExpandedExportParam<
        carina_core::resource::AbsoluteBindingAddress,
    >>::Expanded: Clone,
{
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let (mut factories, _) = build_factories_from_providers(
        &user_dirs,
        &provider_loading_configs(provider_configs.as_provider_configs()),
        &carina_core::paths::ResolvedPath::new(base_dir).unwrap(),
        &mut crate::wiring::ProviderNoticeSink::new(move |_| {}),
    )?;
    factories.extend(LoadedProviderFactory::for_test(fixture_factories));
    let wiring = ValidatedWiring::for_test_with_provider_phase(
        &user_dirs,
        factories,
        provider_configs.as_provider_configs(),
    );
    let ctx = wiring.context();
    let mut unresolved = carina_core::parser::ParsedFile::default();
    unresolved.resources = unresolved_resources.to_vec();
    let canonical_resources = resolve_config_block_names_for_test(
        resolve_file_for_test(parsed.clone()),
        carina_core::config_loader::UnresolvedConfigSnapshot::from_parsed(unresolved),
        ctx.schemas(),
    )
    .expect("test block-name resolution must succeed");
    let validated = wiring.validated_parser_pair_for_test(
        ParserCanonicalResourcePair::from_block_pair(canonical_resources, ctx.schemas()),
    );
    create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        provider_configs,
        &carina_state::ObservedStateFile::for_test((state_file).clone()),
        refresh,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(
            carina_core::upstream_exports::remote_bindings_for_test(remote_bindings.clone()),
        ),
        state_block_claims,
        resolved_state_block_targets,
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await
    .map(ValidatedConfig::into_context_for_test)
}

#[allow(clippy::too_many_arguments)]
fn create_plan(
    managed: &[Resource],
    data_sources: &[carina_core::resource::DataSource],
    provider: &dyn carina_core::provider::HostProvider,
    current_states: &HashMap<ResourceId, carina_core::resource::PlanInputCurrent>,
    directives_map: &HashMap<ResourceId, carina_core::resource::PersistedDirectives>,
    registry: &SchemaRegistry,
    saved_attrs: &carina_core::provider::LiftedSavedAttrs,
    prev_explicit: &HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView>,
    orphans: &Orphans,
    wait_bindings: &[carina_core::parser::WaitBinding<
        carina_core::resource::AbsoluteBindingAddress,
    >],
) -> Plan {
    let mut configuration = carina_core::parser::ExpandedParsedFile::default();
    configuration.resources = managed.to_vec();
    configuration.data_sources = data_sources.to_vec();
    configuration.wait_bindings = wait_bindings.to_vec();
    let graph = carina_core::resolved_graph::resolve_expanded_graph(configuration.into())
        .expect("plan fixture graph");
    let managed = managed
        .iter()
        .cloned()
        .map(|resource| graph.resolve_resource(resource, registry))
        .collect::<Result<Vec<_>, _>>()
        .expect("fixture resource dependencies");
    let data_sources = data_sources
        .iter()
        .cloned()
        .map(|source| graph.resolve_data_source(source))
        .collect::<Result<Vec<_>, _>>()
        .expect("fixture data-source dependencies");
    let wait_bindings = wait_bindings
        .iter()
        .map(|wait| graph.resolve_wait_binding(wait))
        .collect::<Result<Vec<_>, _>>()
        .expect("fixture wait dependencies");
    carina_core::differ::create_plan_for_test(
        &managed,
        &data_sources,
        provider,
        carina_core::differ::PlanPriorStates::new(current_states, orphans),
        directives_map,
        registry,
        saved_attrs,
        prev_explicit,
        &wait_bindings,
    )
    .expect("test provider hints should succeed")
}

fn test_identity(value: impl Into<String>) -> ResourceIdentity {
    ResourceIdentity::try_from(value.into()).unwrap()
}

struct ReadWithRetryProvider {
    behavior: ReadBehavior,
    read_calls: AtomicUsize,
    data_source_read_calls: AtomicUsize,
}

struct NoopExecutionObserver;

impl ExecutionObserver for NoopExecutionObserver {
    fn on_event(&self, _event: &ExecutionEvent) {}
}

#[tokio::test]
async fn plan_preprocessor_propagates_normalizer_failure() {
    struct FailingNormalizer {
        state_called: Arc<AtomicBool>,
    }

    impl ProviderNormalizer for FailingNormalizer {
        fn normalize_desired<'a>(
            &'a self,
            _resources: &'a mut [carina_core::resource::ProviderResource],
        ) -> BoxFuture<'a, ProviderResult<()>> {
            Box::pin(async { Err(ProviderError::internal("plan normalization failed")) })
        }

        fn normalize_state<'a>(
            &'a self,
            _current_states: &'a mut carina_core::provider::StateTransformMap,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            Box::pin(async move {
                self.state_called.store(true, Ordering::SeqCst);
                Ok(())
            })
        }

        fn hydrate_read_state<'a>(
            &'a self,
            _current_states: &'a mut carina_core::provider::StateTransformMap,
            _saved_attrs: &'a carina_core::provider::SavedAttrs,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            carina_core::provider::ready_noop()
        }
    }

    let state_called = Arc::new(AtomicBool::new(false));
    let normalizer = FailingNormalizer {
        state_called: Arc::clone(&state_called),
    };
    let normalizer = std::sync::Arc::new(normalizer);
    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
    );
    let (mut resources, _) = build_resource_views_pair_for_test(
        canonical_unresolved(Vec::new(), ctx.schemas()),
        None::<&StateFile>,
        carina_core::binding_index::LivePreApplyInputs {
            managed: &[],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
    )
    .unwrap();
    let module_gate = carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
    let mut current_states = HashMap::new();
    let mut data_source_values = DataSourceValues::empty();
    let mut orphans = Orphans::new();

    let error = PlanPreprocessor::new(
        &crate::provider_text_fixtures::normalizer(
            "mock",
            Box::new(std::sync::Arc::clone(&normalizer)),
        ),
        &ctx,
    )
    .prepare(
        &mut resources,
        &[],
        &module_gate,
        &mut current_states,
        &mut data_source_values,
        &mut orphans,
        &[],
        &mut [],
        &[],
    )
    .await
    .expect_err("normalizer failure must abort plan preprocessing");

    match error {
        PlanPreparationError::Provider(error) => {
            assert_eq!(error.to_string(), "plan normalization failed");
        }
        PlanPreparationError::Plan(errors) => panic!("unexpected plan errors: {errors:#?}"),
        error @ PlanPreparationError::Knowledge { .. } => {
            panic!("unexpected knowledge error: {error}")
        }
        PlanPreparationError::ModuleConstraint(error) => {
            panic!("unexpected constraint resolution error: {error:?}")
        }
    }
    assert!(
        !state_called.load(Ordering::SeqCst),
        "state normalization must not run after desired normalization fails"
    );
}

#[test]
fn provider_plan_preparation_error_chain_renders_leaf_once() {
    let error = PlanPreparationError::Provider(
        carina_core::provider::ProviderError::api_error_caused_by(
            "x",
            std::io::Error::other("provider leaf reason"),
        )
        .into_host_for_test(),
    );

    let rendered = error.to_string();

    assert_eq!(
        rendered.matches("provider leaf reason").count(),
        1,
        "{rendered}"
    );
}

#[tokio::test]
async fn post_reconcile_managed_set_promotes_transformed_orphan_for_bindings_and_diff() {
    struct TransformingNormalizer;

    impl ProviderNormalizer for TransformingNormalizer {
        fn normalize_desired<'a>(
            &'a self,
            _resources: &'a mut [carina_core::resource::ProviderResource],
        ) -> BoxFuture<'a, ProviderResult<()>> {
            carina_core::provider::ready_noop()
        }

        fn normalize_state<'a>(
            &'a self,
            states: &'a mut carina_core::provider::StateTransformMap,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            for state in states.values_mut().filter(|state| state.exists) {
                if carina_core::resource::DifferEq::differ_eq(
                    &(state.attributes.get("status")),
                    &(Some(&Value::Concrete(ConcreteValue::String(
                        "provider-alias".into(),
                    )))),
                ) {
                    state.attributes.insert(
                        "status".to_string(),
                        Value::Concrete(ConcreteValue::String("canonical".into())),
                    );
                }
            }
            carina_core::provider::ready_noop()
        }

        fn hydrate_read_state<'a>(
            &'a self,
            states: &'a mut carina_core::provider::StateTransformMap,
            _saved_attrs: &'a carina_core::provider::SavedAttrs,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            for state in states.values_mut().filter(|state| state.exists) {
                state.attributes.insert(
                    "restored".to_string(),
                    Value::Concrete(ConcreteValue::String("saved".into())),
                );
            }
            carina_core::provider::ready_noop()
        }
    }

    let old_id = ResourceId::with_provider_identity("mock", "test.resource", "old", None);
    let target_id = ResourceId::with_provider_identity("mock", "test.resource", "target", None);
    let mut desired = Resource::with_provider("mock", "test.resource", "target", None)
        .with_attribute(
            "status",
            Value::Concrete(ConcreteValue::String("canonical".into())),
        )
        .with_attribute(
            "restored",
            Value::Concrete(ConcreteValue::String("saved".into())),
        );
    desired.binding = Some(absolute_binding("resource"));
    let (mut resources, _) = build_resource_views_pair_for_test(
        canonical_unresolved(vec![desired], &SchemaRegistry::new()),
        None::<&StateFile>,
        LivePreApplyInputs {
            managed: &[],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
    )
    .unwrap();
    let resource_origins = resources.paired_unresolved_resources();
    let mut current_states = HashMap::new();
    let orphan_state = State::<carina_core::resource::NoPlaceholder>::existing(
        old_id.clone(),
        HashMap::from([
            (
                "status".to_string(),
                Value::Concrete(ConcreteValue::String("provider-alias".into())),
            ),
            (
                "observed".to_string(),
                Value::Concrete(ConcreteValue::String("from-provider".into())),
            ),
        ]),
    )
    .with_identifier("resource-123");
    let present = match Current::from_state(orphan_state) {
        Current::Absent(state) => panic!("test orphan is absent: {state:?}"),
        Current::Present(present) => present,
        Current::MissingIdentifier(state) => {
            panic!("test orphan lacks a provider identifier: {state:?}")
        }
        Current::CreateInFlight(pending) => {
            panic!("test orphan unexpectedly has an in-flight create: {pending:?}")
        }
        Current::CreateOutcomeUnknown(unknown) => {
            panic!("test orphan unexpectedly has an unknown create outcome: {unknown:?}")
        }
    };
    let mut orphans = Orphans::from(
        [carina_core::differ::Orphan::present(
            present,
            Some(absolute_binding("resource")),
            carina_core::resource::PersistedDirectives::default(),
        )]
        .map(|orphan| {
            (
                carina_core::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                orphan,
            )
        }),
    );
    let normalizer = TransformingNormalizer;
    let normalizer = std::sync::Arc::new(normalizer);
    let saved_attrs = crate::empty_lifted_saved_attrs();
    let data_source_id = ResourceId::with_provider_identity("mock", "test.lookup", "source", None);
    let data_source_states = HashMap::from([(
        data_source_id.clone(),
        State::<carina_core::resource::NoPlaceholder>::existing(
            data_source_id.clone(),
            HashMap::from([(
                "status".to_string(),
                Value::Concrete(ConcreteValue::String("provider-alias".into())),
            )]),
        ),
    )]);
    let data_source = DataSource::with_provider("mock", "test.lookup", "source", None);
    let mut data_source_values =
        test_data_source_values(std::slice::from_ref(&data_source), &data_source_states);
    let projected_state = ProjectedStateRead::for_test_unmoved(None);

    hydrate_prior_data_source_values(
        &mut current_states,
        &mut data_source_values,
        &mut orphans,
        &crate::provider_text_fixtures::normalizer(
            "mock",
            Box::new(std::sync::Arc::clone(&normalizer)),
        ),
        &saved_attrs,
        &projected_state,
    )
    .await
    .unwrap();
    PlanPreprocessor::new(
        &crate::provider_text_fixtures::normalizer(
            "mock",
            Box::new(std::sync::Arc::clone(&normalizer)),
        ),
        &WiringContext::new_for_test(
            &crate::test_support::TestCommandRuntime::new(),
            Vec::new(),
            &[],
        ),
    )
    .prepare(
        &mut resources,
        &resource_origins,
        &carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]),
        &mut current_states,
        &mut data_source_values,
        &mut orphans,
        &[],
        &mut [],
        &[],
    )
    .await
    .unwrap();

    let data_source_state = data_source_values
        .read_states()
        .find_map(|(id, state)| (id == &data_source_id).then_some(state))
        .expect("configured data source remains read");
    carina_core::assert_differ_eq!(
        data_source_state.attributes.get("status"),
        Some(&Value::Concrete(ConcreteValue::String("canonical".into())))
    );
    carina_core::assert_differ_eq!(
        data_source_state.attributes.get("restored"),
        Some(&Value::Concrete(ConcreteValue::String("saved".into())))
    );
    assert!(data_source_state.identifier.is_none());

    let move_effect: Effect = Effect::Move(carina_core::effect::MoveEdge::for_test(
        ResolvedResourceId::new(old_id.clone()),
        ResolvedResourceId::new(target_id.clone()),
        None,
    ));
    let authority = move_effect
        .move_authority()
        .expect("the fixture effect is a move");
    assert!(matches!(
        promote_orphan_or_move_current_state(&mut current_states, &mut orphans, &authority, None)
            .unwrap(),
        MoveTransferOutcome::Transferred,
    ));
    assert!(orphans.is_empty());
    assert!(current_states.contains_key(&target_id));

    let provider_states =
        carina_core::differ::provider_states_for(&current_states, &orphans, resources.resources());
    let input_states = carina_core::resource::into_plan_input_current_map(
        provider_states,
        &SchemaRegistry::new(),
        resources.resources(),
    );
    resources.rebuild_bindings_after_identity_reconciliation(RebuildBindingsInputs {
        compositions: &[],
        managed_current: &input_states,
        data_source_values: &DataSourceValues::empty(),
        remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
            Default::default(),
        ),
        wait_aliases: &[],
    });
    carina_core::assert_differ_eq!(
        resources
            .bindings()
            .get("resource")
            .and_then(|attrs| attrs.get("observed")),
        Some(&Value::Concrete(ConcreteValue::String(
            "from-provider".into()
        ))),
        "post-reconcile bindings must derive from the same managed set as the differ",
    );
    let plan = create_plan(
        resources.resources(),
        &[],
        &carina_core::provider::ProviderRouter::new(),
        &carina_core::resource::into_plan_input_current_map::<
            carina_core::resource::ModuleSource,
            carina_core::resource::UnexpandedDependencyFields,
        >(
            current_states,
            &SchemaRegistry::new(),
            resources.resources(),
        ),
        &HashMap::new(),
        &SchemaRegistry::new(),
        &saved_attrs,
        &HashMap::new(),
        &orphans,
        &[],
    );

    assert!(
        plan.effects().is_empty(),
        "a promoted orphan transformed by every prior-state stage must be a no-op, got {:?}",
        plan.effects()
    );
}

#[tokio::test]
async fn combined_hydration_keeps_managed_state_out_of_same_id_data_source() {
    let id = ResourceId::with_provider_identity("mock", "test.resource", "orphan", None);
    let marker = carina_core::resource::PartialReadMarker::new(
        carina_core::resource::PendingReRead::incomplete("provider read omitted token"),
        BTreeSet::from(["token".to_string()]),
    )
    .expect("fixture has a missing attribute");
    let mut row = carina_state::ResourceState::try_applied(
        &id.resource_type,
        id.identity().expect("resolved test id").clone(),
        &id.provider,
        "resource-123",
    )
    .expect("fixture identifier is non-empty");
    row.binding = Some(absolute_binding("orphan"));
    row.set_persisted_attribute("managed_saved", serde_json::json!("saved-value"));
    row = crate::fixture_resource_state_metadata(
        row,
        Some(vec!["managed_saved".to_string()]),
        Some(Some(marker.clone())),
    );
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(row)
        .expect("test state setup must be valid");
    let saved_attrs = state_file.build_saved_attrs().lift(&SchemaRegistry::new());

    let mut orphans = state_file
        .build_orphans(&HashSet::new())
        .into_plan_orphans();
    let orphan = orphans.remove(&id).expect("orphan row");
    let refreshed =
        State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
            .with_identifier("resource-123");
    orphans.insert(
        carina_core::resource::ResolvedResourceId::new(id.clone()),
        orphan.with_refreshed_state(refreshed.to_snapshot()),
    );
    let state = match orphans[&id].current() {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::MissingIdentifier(state) => state.state(),
        Current::CreateInFlight(pending) => {
            panic!("orphan unexpectedly remained in flight: {pending:?}")
        }
        Current::CreateOutcomeUnknown(unknown) => {
            panic!("orphan unexpectedly became outcome unknown: {unknown:?}")
        }
    };
    assert_eq!(state.partial_read, None);

    let mut current_states = HashMap::new();
    let data_source = DataSource::with_provider("mock", "test.resource", "orphan", None);
    let mut data_source_values =
        DataSourceValues::from_data_sources(std::slice::from_ref(&data_source), |_| {
            DataSourceValue::read(
                (State::<carina_core::resource::NoPlaceholder>::existing(
                    id.clone(),
                    HashMap::new(),
                ))
                .to_snapshot(),
            )
        });
    let projected_state = ProjectedStateRead::for_test_unmoved(Some(&state_file));
    hydrate_prior_data_source_values(
        &mut current_states,
        &mut data_source_values,
        &mut orphans,
        &crate::provider_text_fixtures::normalizer("mock", Box::new(SavedAttrsHydratingNormalizer)),
        &saved_attrs,
        &projected_state,
    )
    .await
    .expect("combined state hydration");

    let state = match orphans[&id].current() {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::MissingIdentifier(state) => state.state(),
        Current::CreateInFlight(pending) => {
            panic!("orphan unexpectedly remained in flight: {pending:?}")
        }
        Current::CreateOutcomeUnknown(unknown) => {
            panic!("orphan unexpectedly became outcome unknown: {unknown:?}")
        }
    };
    assert_eq!(state.partial_read, Some(marker));
    carina_core::assert_differ_eq!(
        state.attributes.get("managed_saved"),
        Some(&Value::Concrete(ConcreteValue::String(
            "saved-value".into()
        )))
    );
    let data_source_state = data_source_values
        .read_states()
        .find_map(|(read_id, state)| (read_id == &id).then_some(state))
        .expect("configured data source remains read");
    assert!(!data_source_state.attributes.contains_key("managed_saved"));
    assert_eq!(data_source_state.partial_read, None);
    assert!(current_states.is_empty());
}

#[tokio::test]
async fn instantiate_provider_into_router_propagates_normalizer_creation_failure() {
    struct FailingNormalizerFactory;

    impl ProviderFactory for FailingNormalizerFactory {
        fn name(&self) -> &str {
            "failing"
        }

        fn display_name(&self) -> &str {
            "Failing normalizer factory"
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
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
            Box::pin(async {
                Ok(carina_core::provider::UnboundProvider::new(Box::new(
                    ConfiguredBuiltinMock::new(
                        carina_provider_mock::MockBehavior::default(),
                        carina_provider_mock::MockScope::memory(),
                    )
                    .create_provider()
                    .into_inner_for_test(),
                )
                    as Box<dyn carina_core::provider::Provider>))
            })
        }

        fn create_normalizer(
            &self,
            _config: &carina_core::provider::ProviderSession,
        ) -> BoxFuture<'_, ProviderResult<Box<dyn ProviderNormalizer>>> {
            Box::pin(async { Err(ProviderError::internal("normalizer initialization failed")) })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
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

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(FailingNormalizerFactory)],
        &[],
    );
    let config = ProviderConfig {
        name: "failing".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    };
    let configs = validated_provider_configs(vec![config]);
    let config = configs.iter().next().unwrap();
    let mut router = ProviderRouter::new();
    let error = instantiate_provider_into_router(
        &ctx,
        &mut router,
        config,
        None,
        ProgressSink::Human,
        &provider_mod::ProviderPlan::state_only(),
    )
    .await
    .expect_err("normalizer creation failure must abort provider router setup");

    let AppError::Provider(error) = error else {
        panic!("expected provider error, got {error}");
    };
    assert_eq!(error.to_string(), "normalizer initialization failed");
    assert_eq!(
        error
            .detail()
            .provider_name
            .as_ref()
            .map(|text| text.as_diagnostic())
            .as_deref(),
        Some("failing")
    );
}

#[test]
fn named_provider_reports_unavailable_sourced_default() {
    let configs = validated_provider_configs(vec![ProviderConfig {
        name: "missing".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: Some("named".to_string()),
    }]);
    let source: ProviderSource = "file:///missing.wasm".parse().unwrap();

    assert_eq!(
        missing_provider_message(configs.iter().next().unwrap(), Some(&source)).as_deref(),
        Some(
            "Named provider instance 'named' (kind 'missing') cannot be loaded because the kind's default instance is unavailable."
        )
    );
}

#[tokio::test]
async fn provider_progress_is_emitted_after_provider_initialization() {
    struct ProgressOrderingFactory {
        lines: &'static RecordedProgressLines,
    }

    impl ProviderFactory for ProgressOrderingFactory {
        fn name(&self) -> &str {
            "ordering"
        }

        fn display_name(&self) -> &str {
            "Progress ordering factory"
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
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
            Box::pin(async move {
                if self.lines.is_empty() {
                    Ok(carina_core::provider::UnboundProvider::new(Box::new(
                        ConfiguredBuiltinMock::new(
                            carina_provider_mock::MockBehavior::default(),
                            carina_provider_mock::MockScope::memory(),
                        )
                        .create_provider()
                        .into_inner_for_test(),
                    )
                        as Box<dyn carina_core::provider::Provider>))
                } else {
                    Err(ProviderError::internal(
                        "provider progress was emitted before initialization",
                    ))
                }
            })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                Default::default(),
                Vec::new(),
            )
            .unwrap()
        }

        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            Vec::new()
        }
    }

    let lines = Box::leak(Box::new(RecordedProgressLines::default()));
    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(ProgressOrderingFactory { lines })],
        &[],
    );
    let configs = validated_provider_configs(vec![ProviderConfig {
        name: "ordering".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    }]);
    let mut router = ProviderRouter::new();

    instantiate_provider_into_router(
        &ctx,
        &mut router,
        configs.iter().next().unwrap(),
        None,
        ProgressSink::Recorded(lines),
        &provider_mod::ProviderPlan::state_only(),
    )
    .await
    .expect("provider initialization must precede its progress line");

    assert_eq!(lines.len(), 1);
}

#[tokio::test]
async fn provider_progress_uses_schema_region() {
    let runtime = crate::test_support::TestCommandRuntime::new();
    let ctx = WiringContext::new_for_test(
        &runtime,
        vec![
            Box::new(RawEnumStateFactory),
            Box::new(RegionIdentityFactory),
        ],
        &[],
    );
    let configs = validated_provider_configs(vec![
        ProviderConfig {
            name: "test".to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        },
        region_provider_config("aws.Region.ap_northeast_1"),
    ]);
    let lines = Box::leak(Box::new(RecordedProgressLines::default()));
    let mut router = ProviderRouter::new();
    let color_mode = ctx.runtime.color_mode();

    for config in configs.iter() {
        instantiate_provider_into_router(
            &ctx,
            &mut router,
            config,
            None,
            ProgressSink::Recorded(lines),
            &provider_mod::ProviderPlan::state_only(),
        )
        .await
        .expect("provider initialization must succeed");
    }

    assert_eq!(
        lines.snapshot(),
        [
            "Using test (instance=default)".cyan(color_mode).to_string(),
            "Using awscc (region: ap-northeast-1, instance=default)"
                .cyan(color_mode)
                .to_string(),
        ]
    );
}

#[tokio::test]
async fn sourced_provider_initialization_error_keeps_provider_and_phase() {
    struct FailingInitializeFactory;

    impl ProviderFactory for FailingInitializeFactory {
        fn name(&self) -> &str {
            "aws"
        }

        fn display_name(&self) -> &str {
            "Failing initialize factory"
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
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
            Box::pin(async {
                Err(
                    carina_plugin_host::wasm_factory::decode_initialize_string_error_for_test(
                        "initialization rejected",
                    ),
                )
            })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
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

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(FailingInitializeFactory)],
        &[],
    );
    let configs = validated_provider_configs(vec![ProviderConfig {
        name: "aws".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: Some("file:///provider.wasm".parse().unwrap()),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    }]);
    let mut router = ProviderRouter::new();
    let error = instantiate_provider_into_router(
        &ctx,
        &mut router,
        configs.iter().next().unwrap(),
        None,
        ProgressSink::Human,
        &provider_mod::ProviderPlan::state_only(),
    )
    .await
    .expect_err("provider initialization must fail");

    let AppError::Provider(error) = error else {
        panic!("expected provider error")
    };
    assert_eq!(
        error
            .detail()
            .provider_name
            .as_ref()
            .map(|text| text.as_diagnostic())
            .as_deref(),
        Some("aws")
    );
    assert_eq!(
        error
            .detail()
            .operation
            .as_ref()
            .map(|text| text.as_diagnostic())
            .as_deref(),
        Some("initialize")
    );
}

struct ProviderConfigConstraintFactory {
    creates: Arc<AtomicUsize>,
}

impl ProviderFactory for ProviderConfigConstraintFactory {
    fn name(&self) -> &str {
        "test"
    }

    fn display_name(&self) -> &str {
        "provider config constraint test provider"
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
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Ok(carina_core::provider::UnboundProvider::new(Box::new(
                ConfiguredBuiltinMock::new(
                    carina_provider_mock::MockBehavior::default(),
                    carina_provider_mock::MockScope::memory(),
                )
                .create_provider()
                .into_inner_for_test(),
            )
                as Box<dyn carina_core::provider::Provider>))
        })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            carina_core::schema::ValidatedConfigSchema::validate(BTreeMap::from([(
                "role_arn".to_string(),
                PatternAttributeType::refined_string(
                    None,
                    Some(carina_core::schema::PatternSpec::new(
                        r"^arn:aws:iam::[0-9]{12}:role/.+$".to_string(),
                        carina_core::schema::PatternMatch::Full,
                    )),
                    None,
                    None,
                ),
            )]))
            .expect("test provider config schema must be valid"),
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

#[tokio::test]
async fn sourced_default_provider_executes_the_factory_retained_by_wiring_context() {
    let project = tempfile::tempdir().unwrap();
    let source_path = project.path().join("provider.wasm");
    std::fs::write(&source_path, b"artifact loaded into the context").unwrap();
    let config = ProviderConfig {
        name: "test".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: Some(format!("file://{}", source_path.display()).parse().unwrap()),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    };
    let configs = validated_provider_configs(vec![config]);
    let creates = Arc::new(AtomicUsize::new(0));
    let ctx = WiringContext::new_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(ProviderConfigConstraintFactory {
            creates: Arc::clone(&creates),
        })],
        configs.as_provider_configs(),
    );

    std::fs::write(&source_path, b"artifact swapped after context construction").unwrap();

    let router = create_providers_from_configs_with_ctx(
        &ctx,
        &crate::commands::apply::saved_plan::VerifiedSavedPlanProviderInputs::for_test(
            configs.clone(),
        ),
        &carina_core::provider::ProviderPlan::state_only(),
    )
    .await
    .expect("router construction must use the already-loaded context factory");

    assert_eq!(creates.load(Ordering::SeqCst), 1);
    assert!(!router.is_empty());
}

fn resolved_invalid_provider_config() -> (
    carina_core::parser::InferredFile,
    carina_core::parser::ResolvedProviderConfigs,
) {
    let parsed = crate::test_support::inferred_fixture(
        "provider test { role_arn = net.role_arn }\nlet net = upstream_state { source = './net' }\n",
    );
    let remote = HashMap::from([(
        "net".to_string(),
        HashMap::from([(
            "role_arn".to_string(),
            Value::Concrete(ConcreteValue::String("not-an-arn".into())),
        )]),
    )]);
    let configs = resolved_provider_configs_with_remote(&parsed, &remote);
    (parsed, configs)
}

fn assert_provider_config_constraint_error(error: &AppError) {
    let message = error.to_string();
    assert!(message.contains("provider test"), "{message}");
    assert!(message.contains("role_arn"), "{message}");
    assert!(
        message.contains(r"^arn:aws:iam::[0-9]{12}:role/.+$"),
        "{message}"
    );
}

#[tokio::test]
async fn plan_revalidates_resolved_upstream_provider_config_before_factory_creation() {
    let (parsed, provider_configs) = resolved_invalid_provider_config();
    let creates = Arc::new(AtomicUsize::new(0));
    let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(ProviderConfigConstraintFactory {
            creates: Arc::clone(&creates),
        })],
        provider_configs.as_provider_configs(),
    );
    let ctx = wiring.context();
    let canonical_resources = canonical_pair(&parsed, Vec::new(), ctx.schemas());
    let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);
    let result = create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        &provider_configs,
        &carina_state::ObservedStateFile::for_test(None),
        false,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(std::collections::BTreeMap::new()),
        &StateBlockClaims::default(),
        &crate::test_support::empty_state_block_targets(),
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await;
    let error = match result {
        Ok(_) => panic!("resolved provider config must be rejected during plan"),
        Err(error) => error,
    };

    assert_provider_config_constraint_error(&error);
    assert_eq!(creates.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn apply_provider_construction_revalidates_resolved_upstream_config() {
    let (_parsed, provider_configs) = resolved_invalid_provider_config();
    let creates = Arc::new(AtomicUsize::new(0));
    let ctx = WiringContext::new_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(ProviderConfigConstraintFactory {
            creates: Arc::clone(&creates),
        })],
        provider_configs.as_provider_configs(),
    );
    let error = match get_provider_with_ctx(
        &ctx,
        &provider_configs,
        ProgressSink::Human,
        &carina_core::provider::ProviderPlan::state_only(),
    )
    .await
    {
        Ok(_) => panic!("resolved provider config must be rejected before apply construction"),
        Err(error) => error,
    };

    assert_provider_config_constraint_error(&error);
    assert_eq!(creates.load(Ordering::SeqCst), 0);
}

struct CascadeAwsccFactory;

impl ProviderFactory for CascadeAwsccFactory {
    fn name(&self) -> &str {
        "awscc"
    }

    fn display_name(&self) -> &str {
        "AWSCC cascade test provider"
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
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
        Box::pin(async {
            Ok(carina_core::provider::UnboundProvider::new(
                Box::new(CascadeCreateProvider::default())
                    as Box<dyn carina_core::provider::Provider>,
            ))
        })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            vec![
                PatternResourceSchema::new("ec2.Vpc")
                    .attribute(
                        PatternAttributeSchema::optional(
                            "cidr_block",
                            PatternAttributeType::string(),
                        )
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
                    .with_coexisting_replacement(),
                PatternResourceSchema::new("ec2.Subnet")
                    .attribute(
                        PatternAttributeSchema::optional("vpc_id", PatternAttributeType::string())
                            .create_only()
                            .build(),
                    )
                    .attribute(
                        PatternAttributeSchema::optional(
                            "cidr_block",
                            PatternAttributeType::string(),
                        )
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
                    .with_coexisting_replacement(),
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

#[derive(Clone, Default)]
struct CascadeCreateProvider {
    creates: CreateCalls,
}

type CreateCall = (String, HashMap<String, Value>);
type CreateCalls = Arc<Mutex<Vec<CreateCall>>>;

impl CascadeCreateProvider {
    fn create_calls(&self) -> Vec<CreateCall> {
        self.creates.lock().unwrap().clone()
    }
}

impl Provider for CascadeCreateProvider {
    fn name(&self) -> &str {
        "cascade_create"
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
        _resource: &carina_core::provider::ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<State>> {
        Box::pin(async { Err(ProviderError::internal("read_data_source not used")) })
    }

    fn create(
        &self,
        id: &ResourceId,
        request: CreateRequest,
        attempt: carina_core::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<CreateOutcome, carina_core::provider::CreateFailure>> {
        let id = id.clone();
        let attrs = request.resource().as_resource().resolved_attributes();
        self.creates
            .lock()
            .unwrap()
            .push((id.to_string(), attrs.clone()));

        Box::pin(async move {
            if id.resource_type == "ec2.Vpc" {
                return Ok(attempt
                    .issued(
                        AppliedIdentifier::new("vpc-new").expect("fixture identifier is non-empty"),
                        Sent::AllRequestAttributes,
                    )
                    .succeeded(HashMap::from([(
                        "vpc_id".to_string(),
                        Value::Concrete(ConcreteValue::String("vpc-new".into())),
                    )])));
            }

            if id.resource_type == "ec2.Subnet" {
                return Ok(attempt
                    .issued(
                        AppliedIdentifier::new("subnet-new")
                            .expect("fixture identifier is non-empty"),
                        Sent::AllRequestAttributes,
                    )
                    .succeeded(HashMap::from([(
                        "subnet_id".to_string(),
                        Value::Concrete(ConcreteValue::String("subnet-new".into())),
                    )])));
            }

            Err(attempt.not_created(ProviderError::internal(format!("unexpected create {id}"))))
        })
    }

    unexpected_resume_create!();

    fn update(
        &self,
        _id: &ResourceId,
        _identifier: &carina_core::provider::AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: carina_core::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<UpdateOutcome>> {
        Box::pin(async { Err(ProviderError::internal("update not used")) })
    }

    fn delete(
        &self,
        _attempt: carina_core::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl ReadWithRetryProvider {
    fn new(behavior: ReadBehavior) -> Self {
        Self {
            behavior,
            read_calls: AtomicUsize::new(0),
            data_source_read_calls: AtomicUsize::new(0),
        }
    }

    fn read_calls(&self) -> usize {
        self.read_calls.load(Ordering::SeqCst)
    }

    fn data_source_read_calls(&self) -> usize {
        self.data_source_read_calls.load(Ordering::SeqCst)
    }
}

impl Provider for ReadWithRetryProvider {
    fn name(&self) -> &str {
        "test"
    }

    fn read(
        &self,
        id: &ResourceId,
        identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        let id = id.clone();
        let identifier = identifier.clone();
        let attempt = self.read_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            match self.behavior {
                ReadBehavior::WrongIdentity => Ok(ReadOutcome::found(
                    AppliedState::new(
                        ResourceId::with_identity("test.Resource", "unexpected"),
                        identifier.as_str(),
                        HashMap::new(),
                    )
                    .unwrap(),
                )),
                ReadBehavior::Success => Ok(ReadOutcome::found(
                    AppliedState::new(id, identifier.as_str(), HashMap::new())
                        .expect("typed read identifier is non-empty"),
                )),
                ReadBehavior::NotFound => Err(ProviderError::not_found("missing")),
                ReadBehavior::ApiError => Err(ProviderError::api_error("boom")),
                ReadBehavior::TransientThenSuccess if attempt >= 3 => Ok(ReadOutcome::found(
                    AppliedState::new(id, identifier.as_str(), HashMap::new()).unwrap(),
                )),
                ReadBehavior::Transient | ReadBehavior::TransientThenSuccess => {
                    Err(ProviderError::api_error("temporarily unavailable")
                        .with_retryability(carina_core::provider_text::Retryability::Transient))
                }
                ReadBehavior::NotFoundThenSuccess if attempt == 0 => {
                    Err(ProviderError::not_found("missing"))
                }
                ReadBehavior::NotFoundThenSuccess => Ok(ReadOutcome::found(
                    AppliedState::new(id, identifier.as_str(), HashMap::new())
                        .expect("typed read identifier is non-empty"),
                )),
            }
        })
    }

    fn read_data_source(
        &self,
        resource: &carina_core::provider::ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<State>> {
        self.data_source_read_calls.fetch_add(1, Ordering::SeqCst);
        let id = resource.id.clone();
        Box::pin(async move {
            Ok(State::<carina_core::resource::NoPlaceholder>::existing(
                id,
                HashMap::new(),
            ))
        })
    }

    fn create(
        &self,
        _id: &ResourceId,
        _request: carina_core::provider::CreateRequest,
        attempt: carina_core::provider::CreateAttempt,
    ) -> BoxFuture<'_, Result<CreateOutcome, carina_core::provider::CreateFailure>> {
        Box::pin(async move {
            Ok(attempt
                .issued(
                    AppliedIdentifier::new("mock-id").expect("fixture identifier is non-empty"),
                    Sent::AllRequestAttributes,
                )
                .succeeded(HashMap::new()))
        })
    }

    unexpected_resume_create!();

    fn update(
        &self,
        id: &ResourceId,
        identifier: &carina_core::provider::AppliedIdentifier,
        _request: UpdateRequest,
        _attempt: carina_core::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<UpdateOutcome>> {
        let id = id.clone();
        let identifier = identifier.to_string();
        Box::pin(async move {
            Ok(UpdateOutcome::success(
                AppliedState::new(id, identifier, HashMap::new())
                    .expect("provider input identifier is non-empty"),
            ))
        })
    }

    fn delete(
        &self,
        _attempt: carina_core::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move { Ok(()) })
    }
}

struct ManagedAndDataSourceFactory;

struct SavedAttrsHydratingNormalizer;

impl ProviderNormalizer for SavedAttrsHydratingNormalizer {
    fn normalize_desired<'a>(
        &'a self,
        _resources: &'a mut [carina_core::resource::ProviderResource],
    ) -> BoxFuture<'a, ProviderResult<()>> {
        carina_core::provider::ready_noop()
    }

    fn normalize_state<'a>(
        &'a self,
        _states: &'a mut carina_core::provider::StateTransformMap,
    ) -> BoxFuture<'a, ProviderResult<()>> {
        carina_core::provider::ready_noop()
    }

    fn hydrate_read_state<'a>(
        &'a self,
        states: &'a mut carina_core::provider::StateTransformMap,
        saved_attrs: &'a carina_core::provider::SavedAttrs,
    ) -> BoxFuture<'a, ProviderResult<()>> {
        for (id, state) in states {
            if let Some(saved) = saved_attrs.get(id) {
                for (attribute, value) in saved {
                    state
                        .attributes
                        .entry(attribute.clone())
                        .or_insert_with(|| value.clone());
                }
            }
        }
        carina_core::provider::ready_noop()
    }
}

impl ProviderFactory for ManagedAndDataSourceFactory {
    fn name(&self) -> &str {
        "test"
    }

    fn display_name(&self) -> &str {
        "managed/data-source collision test provider"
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
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
        Box::pin(async {
            Ok(carina_core::provider::UnboundProvider::new(
                Box::new(ReadWithRetryProvider::new(ReadBehavior::Success))
                    as Box<dyn carina_core::provider::Provider>,
            ))
        })
    }

    fn create_normalizer(
        &self,
        _config: &carina_core::provider::ProviderSession,
    ) -> BoxFuture<'_, ProviderResult<Box<dyn ProviderNormalizer>>> {
        Box::pin(async {
            Ok(Box::new(SavedAttrsHydratingNormalizer) as Box<dyn ProviderNormalizer>)
        })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            vec![
                PatternResourceSchema::new("shared.Type"),
                PatternResourceSchema::new("shared.Type").as_data_source(),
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

#[tokio::test]
async fn plan_deletes_managed_orphan_and_reads_same_id_data_source() {
    use carina_core::parser::ProviderContext;
    use carina_state::state::ResourceState;

    let parsed = parse(
        r#"
provider test {}

let shared = read test.shared.Type {}
"#,
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("parse managed-to-data-source fixture");
    let data_source_id = parsed.data_sources[0].id.clone();
    let identity = data_source_id
        .identity()
        .expect("let-bound data source identity is resolved")
        .clone();
    let mut prior_row = ResourceState::try_applied(
        data_source_id.resource_type.clone(),
        identity,
        data_source_id.provider.clone(),
        "managed-provider-id",
    )
    .expect("fixture identifier is non-empty");
    prior_row.binding = Some(absolute_binding("shared"));
    prior_row.set_persisted_attribute(
        "managed_saved",
        serde_json::json!("managed-write-only-value"),
    );
    let partial_read = carina_core::resource::PartialReadMarker::new(
        carina_core::resource::PendingReRead::incomplete("managed read omitted an attribute"),
        BTreeSet::from(["managed_missing".to_string()]),
    )
    .expect("fixture has a missing attribute");
    prior_row = crate::fixture_resource_state_metadata(
        prior_row,
        Some(vec!["managed_saved".to_string()]),
        Some(Some(partial_read.clone())),
    );
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(prior_row)
        .expect("test state row is unique");
    let state_file = Some(state_file);
    let provider_configs = resolved_provider_configs(&parsed);
    let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(ManagedAndDataSourceFactory)],
        provider_configs.as_provider_configs(),
    );
    let ctx = wiring.context();
    let canonical_resources = canonical_pair(
        &parsed,
        parsed.resources.clone(), // allow: direct — plan-time reconciliation
        ctx.schemas(),
    );
    let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);

    let plan_context = create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        &provider_configs,
        &carina_state::ObservedStateFile::for_test((state_file).clone()),
        true,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(std::collections::BTreeMap::new()),
        &StateBlockClaims::default(),
        &crate::test_support::empty_state_block_targets(),
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await
    .expect("managed orphan and same-id data source must coexist through planning");
    let plan_context = plan_context.resources();

    let summary = plan_context.plan.summary();
    assert_eq!(summary.read, 0);
    assert_eq!(summary.delete, 1);
    let PlanOutcome::Planned(display) = &plan_context.plan else {
        panic!("valid managed-orphan and data-source plan");
    };
    assert_eq!(display.classified().completed_reads().len(), 1);
    assert_eq!(
        display.classified().completed_reads()[0].id(),
        &data_source_id
    );
    assert_eq!(plan_context.plan.effects().len(), 2);
    assert!(plan_context.plan.errors().is_empty());

    let orphan_state = match &plan_context.managed_current[&data_source_id] {
        Current::Present(present) => present.state(),
        Current::Absent(absent) => panic!("managed orphan unexpectedly absent: {absent:?}"),
        Current::MissingIdentifier(unidentified) => {
            panic!("managed orphan unexpectedly lacks an identifier: {unidentified:?}")
        }
        Current::CreateInFlight(pending) => {
            panic!("managed orphan unexpectedly has an in-flight create: {pending:?}")
        }
        Current::CreateOutcomeUnknown(unknown) => {
            panic!("managed orphan unexpectedly has an unknown create outcome: {unknown:?}")
        }
    };
    carina_core::assert_differ_eq!(
        orphan_state.attributes.get("managed_saved"),
        Some(&Value::Concrete(ConcreteValue::String(
            "managed-write-only-value".into()
        )))
    );
    assert_eq!(orphan_state.partial_read, Some(partial_read));

    let data_source_state = plan_context
        .data_source_values
        .read_states()
        .find_map(|(id, state)| (id == &data_source_id).then_some(state))
        .expect("plan data source was read");
    assert!(!data_source_state.attributes.contains_key("managed_saved"));
    assert_eq!(data_source_state.partial_read, None);
}

#[tokio::test]
async fn read_with_retry_translates_not_found_to_state_not_found() {
    let provider = ReadWithRetryProvider::new(ReadBehavior::NotFound);
    let provider = std::sync::Arc::new(provider);
    let id = ResourceId::with_identity("test.Resource", "gone");

    let identifier = crate::fixture_applied_identifier("some-identifier");
    let state = read_with_retry(
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        &crate::test_support::refresh_target(&id, &identifier),
    )
    .await
    .expect("not found should translate into a not_found state");

    assert!(!state.exists);
    assert_eq!(state.id, id);
    assert_eq!(state.identifier, None);
}

#[tokio::test]
async fn confirmed_missing_canonical_not_found_mints_evidence_without_a_policy() {
    use crate::commands::shared::managed_refresh::{
        read_managed_observation, retire_confirmed_missing,
    };
    let provider = std::sync::Arc::new(ReadWithRetryProvider::new(ReadBehavior::NotFound));
    let boundary =
        crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));
    let id = ResourceId::with_provider_identity("test", "test.Resource", "gone", None);
    let mut state = carina_state::StateFile::new();
    state
        .upsert_resource(
            carina_state::ResourceState::try_applied("test.Resource", "gone", "test", "gone-id")
                .unwrap(),
        )
        .unwrap();
    let target = carina_state::PreparedRows::from_state(
        Some(&state),
        &carina_state::ResolvedRemovedClaims::resolve(&[], None),
    )
    .refreshable
    .current(&id)
    .unwrap()
    .read_target()
    .unwrap();
    let read = read_managed_observation(&boundary, &target, Some(&state))
        .await
        .unwrap();
    assert!(!read.value.exists);
    let evidence = read
        .not_found
        .expect("a live NotFound error mints evidence");
    assert!(retire_confirmed_missing(&mut state, &evidence).unwrap());
    assert!(state.resources().is_empty());
    assert_eq!(provider.read_calls(), 1);
}

#[tokio::test]
async fn read_with_retry_propagates_other_errors() {
    let provider = ReadWithRetryProvider::new(ReadBehavior::ApiError);
    let provider = std::sync::Arc::new(provider);
    let id = ResourceId::with_identity("test.Resource", "broken");

    let identifier = crate::fixture_applied_identifier("some-identifier");
    let result = read_with_retry(
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        &crate::test_support::refresh_target(&id, &identifier),
    )
    .await;

    {
        use carina_core::provider::HostError as ProviderError;
        assert!(matches!(result, Err(ProviderError::ApiError(_))));
    }
}

#[tokio::test]
async fn read_with_retry_does_not_retry_not_found() {
    let provider = ReadWithRetryProvider::new(ReadBehavior::NotFoundThenSuccess);
    let provider = std::sync::Arc::new(provider);
    let id = ResourceId::with_identity("test.Resource", "gone");

    let identifier = crate::fixture_applied_identifier("some-identifier");
    let state = read_with_retry(
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        &crate::test_support::refresh_target(&id, &identifier),
    )
    .await
    .expect("not found should translate into a not_found state");

    assert!(!state.exists);
    assert_eq!(state.id, id);
    assert_eq!(state.identifier, None);
    assert_eq!(provider.read_calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn managed_observation_uses_three_transient_retries_for_every_target() {
    for deposed in [false, true] {
        for succeeds in [false, true] {
            let behavior = if succeeds {
                ReadBehavior::TransientThenSuccess
            } else {
                ReadBehavior::Transient
            };
            let provider = std::sync::Arc::new(ReadWithRetryProvider::new(behavior));
            let boundary =
                crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));
            let id = ResourceId::with_provider_identity("test", "test.Resource", "r", None);
            let identifier = crate::fixture_applied_identifier("r-id");
            let target = crate::test_support::refresh_target(&id, &identifier);
            let started = tokio::time::Instant::now();
            let result = if deposed {
                carina_core::managed_read::read_managed_resource(&boundary, &id, &identifier)
                    .await
                    .map(|read| read.into_state())
            } else {
                crate::commands::shared::managed_refresh::read_managed_observation(
                    &boundary, &target, None,
                )
                .await
                .map(|read| {
                    assert!(read.not_found.is_none());
                    read.value
                })
            };
            assert_eq!(provider.read_calls(), 4);
            assert_eq!(started.elapsed(), std::time::Duration::from_secs(7));
            if succeeds {
                assert!(result.unwrap().exists);
            } else {
                assert!(matches!(
                    result,
                    Err(carina_core::provider::HostError::ApiError(_))
                ));
            }
        }
    }
}

#[tokio::test]
async fn outcome_unknown_refresh_preserves_managed_and_orphan_rows_without_provider_read() {
    let provider = ReadWithRetryProvider::new(ReadBehavior::Success);
    let provider = std::sync::Arc::new(provider);
    let id = ResourceId::with_provider_identity("test", "test.Resource", "unknown", None);
    let unknown =
        crate::fixture_unknown_create_outcome(&id, ProviderError::api_error("guest trapped"));

    let refreshed = refresh_loaded_resource_with_retry(
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        crate::test_support::refresh_current(Current::create_outcome_unknown(unknown.clone())),
        None,
        &SchemaRegistry::new(),
    )
    .await
    .expect("an outcome-unknown managed row must be carried without a read");
    let Current::CreateOutcomeUnknown(refreshed_unknown) = refreshed else {
        panic!("managed refresh changed the outcome-unknown lifecycle")
    };
    assert_eq!(refreshed_unknown, unknown);

    let orphan = Orphan::create_outcome_unknown(
        unknown.clone(),
        Some(absolute_binding("unknown")),
        carina_core::resource::PersistedDirectives::default(),
    );
    let orphan = PreparedRows::from_snapshots(
        [(
            carina_core::resource::ResolvedResourceId::new(id),
            orphan.into_current(),
        )],
        &ResolvedRemovedClaims::resolve(&[], None),
    )
    .refreshable
    .build_orphans(&HashSet::new())
    .into_iter()
    .next()
    .unwrap()
    .1;
    let refreshed_orphan = observe_loaded_orphan_with_retry(
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        orphan,
        None,
        &SchemaRegistry::new(),
    )
    .await
    .expect("an outcome-unknown orphan must be carried without a read");
    assert!(refreshed_orphan.not_found.is_none());
    assert!(matches!(
        refreshed_orphan.value.current(),
        Current::CreateOutcomeUnknown(refreshed_unknown) if refreshed_unknown == &unknown
    ));
    assert_eq!(provider.read_calls(), 0);
}

/// Verify that provider state normalization plus host schema lifting prevents
/// false diffs for enum values in state.
///
/// When state contains raw AWS enum values (e.g., "default") and desired
/// resources have been resolved by the host to canonical API values, the
/// differ must compare the same typed representation on both sides.
///
/// Both the plan path (wiring.rs) and the apply path (apply.rs) run provider
/// state normalization before the host's schema-positioned lift.
#[test]
#[ignore = "requires provider binary for state normalization"]
fn test_normalize_state_prevents_false_enum_diff() {
    let ctx =
        WiringContext::new_for_test(&crate::test_support::TestCommandRuntime::new(), vec![], &[]);

    // Desired resource with the parser-authored typed enum value.
    let mut resource = Resource::with_provider("awscc", "ec2.Vpc", "test-vpc", None);
    resource.set_attr(
        "instance_tenancy".to_string(),
        Value::Concrete(ConcreteValue::enum_identifier(
            "awscc.ec2.Vpc.InstanceTenancy.default",
        )),
    );
    carina_core::value::canonicalize_resources_with_schemas(
        std::slice::from_mut(&mut resource),
        ctx.schemas(),
    )
    .unwrap();

    // State with raw AWS value (as returned by provider.read())
    let id = resource.id.clone();
    let mut state_attrs = HashMap::new();
    state_attrs.insert(
        "instance_tenancy".to_string(),
        Value::Concrete(ConcreteValue::String("default".into())),
    );
    let state = State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), state_attrs)
        .with_identifier("test-vpc");
    let mut current_states = HashMap::new();
    current_states.insert(id.clone(), Current::from_state(state));

    // Without normalize_state, the differ would see a false diff
    let resources_without = vec![resource.clone()];
    let directives_map: HashMap<ResourceId, carina_core::resource::PersistedDirectives> =
        HashMap::new();
    let schemas = SchemaRegistry::new();
    let saved_attrs = crate::empty_lifted_saved_attrs();
    let prev_explicit = HashMap::new();
    let orphan_deps = Orphans::new();
    let plan_without = create_plan(
        &resources_without,
        &[],
        &carina_core::provider::ProviderRouter::new(),
        &carina_core::resource::into_plan_input_current_map::<
            carina_core::resource::ModuleSource,
            carina_core::resource::UnexpandedDependencyFields,
        >(
            current_states.clone(),
            &carina_core::schema::SchemaRegistry::new(),
            &[] as &[Resource],
        ),
        &directives_map,
        &schemas,
        &saved_attrs,
        &prev_explicit,
        &orphan_deps,
        &[],
    );
    assert!(
        !plan_without.effects().is_empty(),
        "Without normalize_state, differ should see a false diff"
    );

    // After normalize_state, state values match desired values → no diff
    let provider_configs = validated_provider_configs(Vec::new());
    normalize_state_with_ctx(
        &ctx,
        &provider_configs,
        &mut current_states,
        &carina_core::provider::ProviderPlan::state_only(),
    )
    .unwrap();
    let resources_with = vec![resource];
    let plan_with = create_plan(
        &resources_with,
        &[],
        &carina_core::provider::ProviderRouter::new(),
        &carina_core::resource::into_plan_input_current_map::<
            carina_core::resource::ModuleSource,
            carina_core::resource::UnexpandedDependencyFields,
        >(
            current_states.clone(),
            &carina_core::schema::SchemaRegistry::new(),
            &[],
        ),
        &directives_map,
        &schemas,
        &saved_attrs,
        &prev_explicit,
        &orphan_deps,
        &[],
    );
    assert!(
        plan_with.effects().is_empty(),
        "After normalize_state, no false diff should occur"
    );
}

#[test]
fn normalize_state_with_ctx_prepares_config_inside_time_enabled_multithread_runtime() {
    struct BlockInPlaceValidationFactory {
        validated: Arc<AtomicBool>,
        received_region: Arc<Mutex<Option<Value>>>,
    }

    impl ProviderFactory for BlockInPlaceValidationFactory {
        fn name(&self) -> &str {
            "block-in-place"
        }

        fn display_name(&self) -> &str {
            "block-in-place validation test provider"
        }

        fn validate_config(
            &self,
            attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
            _session: &carina_core::provider::ProviderValidationInputs,
        ) -> carina_core::provider::ProviderResult<()> {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(tokio::time::sleep(std::time::Duration::ZERO));
            });
            self.validated.store(true, Ordering::SeqCst);
            *self.received_region.lock().unwrap() = attributes.get("region").cloned();
            Ok(())
        }

        fn create_provider(
            &self,
            _config: &carina_core::provider::ProviderSession,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
            Box::pin(async { unreachable!("state normalization does not create providers") })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                carina_core::schema::ValidatedConfigSchema::validate(
                    std::collections::BTreeMap::from([(
                        "region".into(),
                        carina_core::schema::AttributeType::string(),
                    )]),
                )
                .unwrap(),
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

    let validated = Arc::new(AtomicBool::new(false));
    let received_region = Arc::new(Mutex::new(None));
    let raw_configs = vec![ProviderConfig {
        name: "block-in-place".to_string(),
        attributes: (IndexMap::<String, _>::from([(
            "region".to_string(),
            Value::Concrete(ConcreteValue::String("resolved-region".into())),
        )]))
        .try_into()
        .unwrap(),
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    }];
    let provider_configs = validated_provider_configs(raw_configs);
    let ctx = WiringContext::new_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(BlockInPlaceValidationFactory {
            validated: Arc::clone(&validated),
            received_region: Arc::clone(&received_region),
        })],
        provider_configs.as_provider_configs(),
    );

    normalize_state_with_ctx(
        &ctx,
        &provider_configs,
        &mut HashMap::new(),
        &carina_core::provider::ProviderPlan::state_only(),
    )
    .expect("provider validation should run inside a time-enabled compatible runtime");

    assert!(validated.load(Ordering::SeqCst));
    carina_core::assert_differ_eq!(
        *received_region.lock().unwrap(),
        Some(Value::Concrete(ConcreteValue::String(
            "resolved-region".into()
        ))),
        "state normalization must prepare the declared provider config"
    );
}

#[test]
fn normalize_state_with_ctx_renders_provider_config_error_once() {
    let (_parsed, provider_configs) = resolved_invalid_provider_config();
    let ctx = WiringContext::new_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(ProviderConfigConstraintFactory {
            creates: Arc::new(AtomicUsize::new(0)),
        })],
        provider_configs.as_provider_configs(),
    );

    let error = normalize_state_with_ctx(
        &ctx,
        &provider_configs,
        &mut HashMap::new(),
        &carina_core::provider::ProviderPlan::state_only(),
    )
    .expect_err("invalid provider configuration must fail state normalization setup");
    let preparation_error = error
        .detail()
        .cause()
        .expect("configuration preparation error must remain the typed source");
    let leaf_reason = preparation_error.to_string();
    let rendered = error.to_string();

    assert_eq!(
        rendered.matches(&leaf_reason).count(),
        1,
        "leaf TypeError must render once, got: {rendered}"
    );
}

/// Verify that host default-tag merging prevents false diffs when default_tags are
/// configured in the provider block.
///
/// When default_tags are set and state already contains those tags (from a
/// previous apply), the differ must not report a diff for the tags. This
/// requires the desired normalization pipeline to add the default tags before
/// diffing.
///
/// Both the plan path and the apply path use the shared desired normalization
/// pipeline to maintain parity.
#[test]
fn test_merge_default_tags_prevents_false_diff() {
    // Build a minimal schema with the map(string) `tags` attribute required by
    // host default-tag merging.
    let schema = PatternResourceSchema::new("s3.Bucket").attribute(
        PatternAttributeSchema::optional(
            "tags",
            PatternAttributeType::map(PatternAttributeType::string()),
        )
        .build(),
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "awscc",
        schema.validate().expect("schema fixture must be valid"),
    );

    // Desired resource without explicit tags
    let resource = Resource::with_provider("awscc", "s3.Bucket", "test-bucket", None);

    // State already has the default tags (from a previous apply)
    let id = resource.id.clone();
    let mut state_attrs = HashMap::new();
    let mut tags = IndexMap::new();
    tags.insert(
        "Environment".to_string(),
        Value::Concrete(ConcreteValue::String("production".into())),
    );
    state_attrs.insert(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(tags)),
    );
    let state = State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), state_attrs)
        .with_identifier("test-bucket");
    let mut current_states = HashMap::new();
    current_states.insert(id.clone(), state);

    let default_tags: IndexMap<String, Value> = {
        let mut m = IndexMap::new();
        m.insert(
            "Environment".to_string(),
            Value::Concrete(ConcreteValue::String("production".into())),
        );
        m
    };

    // Simulate prev_explicit from a previous apply that included "tags"
    // (because default tags were merged correctly in the plan path).
    let mut prev_explicit: HashMap<ResourceId, carina_core::explicit::ExplicitFieldsView> =
        HashMap::new();
    prev_explicit.insert(
        resource.id.clone(),
        crate::test_support::stored_authoring_fixture(
            carina_core::explicit::ExplicitFields::Struct {
                children: std::collections::HashMap::from([(
                    "tags".to_string(),
                    carina_core::explicit::ExplicitFields::Leaf,
                )]),
            },
            None,
        )
        .view(),
    );

    // Without host merging, the desired resource has no tags,
    // but state has tags and prev_explicit says "tags" was previously desired.
    // The differ sees this as attribute removal → false Update diff.
    let resources_without = vec![resource.clone()];
    let directives_map: HashMap<ResourceId, carina_core::resource::PersistedDirectives> =
        HashMap::new();
    let saved_attrs = crate::empty_lifted_saved_attrs();
    let orphan_deps = Orphans::new();
    let plan_without = create_plan(
        &resources_without,
        &[],
        &carina_core::provider::ProviderRouter::new(),
        &crate::plan_input_current_from_states::<carina_core::resource::UnexpandedDependencyFields>(
            current_states.clone(),
            &carina_core::schema::SchemaRegistry::new(),
            &[],
        ),
        &directives_map,
        &schemas,
        &saved_attrs,
        &prev_explicit,
        &orphan_deps,
        &[],
    );
    assert!(
        !plan_without.effects().is_empty(),
        "without host default-tag merging, differ should see a false diff"
    );

    // After host merging, desired resource gains the default tags → no diff.
    let config = ProviderConfig {
        name: "awscc".to_string(),
        attributes: Default::default(),
        default_tags: (default_tags).try_into().unwrap(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    };
    let mut resources_with = vec![resource];
    carina_core::provider::merge_default_tags(&config, &mut resources_with, &schemas).unwrap();

    // After merging, desired now has tags matching state → no diff
    let plan_with = create_plan(
        &resources_with,
        &[],
        &carina_core::provider::ProviderRouter::new(),
        &crate::plan_input_current_from_states::<carina_core::resource::UnexpandedDependencyFields>(
            current_states.clone(),
            &carina_core::schema::SchemaRegistry::new(),
            &[],
        ),
        &directives_map,
        &schemas,
        &saved_attrs,
        &prev_explicit,
        &orphan_deps,
        &[],
    );
    assert!(
        plan_with.effects().is_empty(),
        "after host default-tag merging, no false diff should occur"
    );
}

/// Address projection must retain the source row's provider instance on both ends.
#[test]
fn moved_block_resolves_routed_instance_on_from_and_to() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::resource::ResourceId;
    use carina_state::state::{ResourceState, StateFile};

    // State has the source resource under a routed id.
    let mut state_file = StateFile::new();
    let mut rs = ResourceState::new("route53.RecordSet", "old_record", "aws");
    rs = rs.with_provider_instance_for_test(Some("management".to_string()));
    state_file
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    // Pre-populate managed current state with the routed `from` id (mirrors
    // what `build_state_for_resource` would produce).
    let routed_from = ResourceId::with_provider_identity(
        "aws",
        "route53.RecordSet",
        "old_record",
        Some("management".to_string()),
    );
    let mut current_states = HashMap::new();
    current_states.insert(routed_from.clone(), Current::absent(routed_from.clone()));

    let mut prev_explicit = HashMap::new();
    let mut saved_attrs = crate::empty_lifted_saved_attrs();

    // `moved` block addresses are routing-agnostic by construction
    // (the type makes routing unrepresentable here).
    let state_blocks: Vec<carina_core::parser::ExpandedStateBlock> = vec![StateBlock::Moved {
        addresses: MovedAddresses::for_test("aws", "route53.RecordSet", "old_record", "new_record"),
    }];

    let moved_pairs = materialize_moved_states(
        color_mode,
        &mut current_states,
        &mut Orphans::new(),
        &mut prev_explicit,
        &mut saved_attrs,
        &state_blocks,
        &Some(state_file.clone()),
    )
    .expect("fixture move routes must agree with current state");

    // The pair must inherit `from`'s routing so the downstream
    // `suppress_delete` lookup matches the orphan Delete's id.
    assert_eq!(moved_pairs.len(), 1);
    let from = moved_pairs[0].from();
    assert_eq!(
        from.provider_instance.as_deref(),
        Some("management"),
        "moved.from must inherit routing from the matched state row, got {from:?}",
    );

    // And managed current state must no longer carry the old key — the
    // state was actually transferred (not silently left under the
    // routed id while a None-routing key was inserted).
    assert!(
        !current_states.contains_key(&routed_from),
        "old routed key must be removed after move",
    );
}

#[test]
fn same_type_moved_block_parses_and_materializes_state() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::parser::ProviderContext;
    use carina_core::resource::ResourceId;
    use carina_state::state::{ResourceState, StateFile};

    let parsed = parse(
        r#"
            moved {
                from = awscc.s3.Bucket 'old_bucket'
                to   = awscc.s3.Bucket 'new_bucket'
            }
        "#,
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("same-type moved block must parse")
    .into_expanded(
        &carina_core::schema::SchemaRegistry::new(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("moved-block fixture has no parser placeholders");

    let from = ResourceId::with_provider_identity("awscc", "s3.Bucket", "old_bucket", None);
    let to = ResourceId::with_provider_identity("awscc", "s3.Bucket", "new_bucket", None);
    let mut current_states = HashMap::from([(to.clone(), Current::absent(to.clone()))]);
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(
            ResourceState::try_applied("s3.Bucket", "old_bucket", "awscc", "bucket-123")
                .expect("fixture identifier is non-empty"),
        )
        .expect("test state setup must be valid");
    let mut orphans = state_file
        .build_orphans(&HashSet::from([to.clone()]))
        .into_plan_orphans();

    let moved_pairs = materialize_moved_states(
        color_mode,
        &mut current_states,
        &mut orphans,
        &mut HashMap::new(),
        &mut crate::empty_lifted_saved_attrs(),
        &parsed.state_blocks,
        &Some(state_file.clone()),
    )
    .expect("fixture move routes must agree with current state");

    assert_eq!(
        move_endpoints(&moved_pairs).as_slice(),
        &[(
            ResolvedResourceId::new(from.clone()),
            ResolvedResourceId::new(to.clone())
        )]
    );
    assert!(!current_states.contains_key(&from));
    let moved = current_states
        .get(&to)
        .expect("source state must be transferred to the destination address");
    let moved = match moved {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::MissingIdentifier(state) => state.state(),
        Current::CreateInFlight(pending) => {
            panic!("moved test state unexpectedly remained in flight: {pending:?}")
        }
        Current::CreateOutcomeUnknown(unknown) => {
            panic!("moved test state unexpectedly became outcome unknown: {unknown:?}")
        }
    };
    assert_eq!(moved.id, to);
    assert_eq!(moved.identifier.as_deref(), Some("bucket-123"));
    assert!(orphans.is_empty());
}

#[test]
fn moved_in_flight_rebinds_resume_to_destination() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::effect::Effect;
    use carina_core::parser::ProviderContext;
    use carina_core::provider::Sent;
    use carina_state::state::{ResourceState, StateFile};

    let parsed = parse(
        r#"
            moved {
                from = mock.test.resource 'old_name'
                to   = mock.test.resource 'new_name'
            }
        "#,
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("same-type moved block must parse")
    .into_expanded(
        &carina_core::schema::SchemaRegistry::new(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("in-flight moved-block fixture has no parser placeholders");
    let from = ResourceId::with_provider_identity("mock", "test.resource", "old_name", None);
    let to = ResourceId::with_provider_identity("mock", "test.resource", "new_name", None);
    let desired = Resource::with_provider("mock", "test.resource", "new_name", None);
    let old_resource = resolved(Resource::with_provider(
        "mock",
        "test.resource",
        "old_name",
        None,
    ));
    let pending =
        crate::fixture_in_flight_create(&from, "opaque-token", None, Sent::AllRequestAttributes);
    let row = ResourceState::from_in_flight(
        carina_state::CreateRowResources::new([&old_resource])
            .in_flight(&pending)
            .unwrap(),
        None,
        carina_state::StateFile::new()
            .dependency_target_rows(&carina_core::schema::SchemaRegistry::new()),
        None,
        None,
        &carina_core::executor::CarriedMetadata::unchanged_for_test(),
        &carina_core::differ::exact_comparison_context_for_tests(),
    )
    .expect("in-flight fixture must encode");
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(row)
        .expect("test state setup must be valid");
    let mut current_states = HashMap::from([(to.clone(), Current::absent(to.clone()))]);
    let mut orphans = state_file
        .build_orphans(&HashSet::from([to.clone()]))
        .into_plan_orphans();

    let moved_pairs = materialize_moved_states(
        color_mode,
        &mut current_states,
        &mut orphans,
        &mut HashMap::new(),
        &mut crate::empty_lifted_saved_attrs(),
        &parsed.state_blocks,
        &Some(state_file.clone()),
    )
    .expect("fixture move routes must agree with current state");

    assert_eq!(
        move_endpoints(&moved_pairs).as_slice(),
        &[(
            ResolvedResourceId::new(from),
            ResolvedResourceId::new(to.clone())
        )]
    );
    let Current::CreateInFlight(rebound) = &current_states[&to] else {
        panic!("moved continuation must retain its in-flight type");
    };
    assert_eq!(rebound.id(), &to);
    let plan_current = carina_core::resource::into_plan_input_current_map(
        current_states,
        &SchemaRegistry::new(),
        std::slice::from_ref(&desired),
    );
    let plan = create_plan(
        std::slice::from_ref(&desired),
        &[],
        &carina_core::provider::ProviderRouter::new(),
        &plan_current,
        &HashMap::new(),
        &SchemaRegistry::new(),
        &crate::empty_lifted_saved_attrs(),
        &HashMap::new(),
        &orphans,
        &[],
    );
    assert!(matches!(
        plan.effects(),
        [Effect::ResumeCreate { resource, .. }] if resource.id == to
    ));
}

#[test]
fn moved_orphan_to_undeclared_address_cannot_authorize_effects() {
    use carina_core::parser::ProviderContext;
    let parsed = parse(
        "moved { from = mock.test.resource 'old_name' to = mock.test.resource 'new_name' }",
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .unwrap()
    .into_expanded(
        &SchemaRegistry::new(),
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let state_file = Some(bucket_state_file(&[]));
    let pairs = resolved_move_pairs_for_test([(
        ResolvedResourceId::with_provider_identity("mock", "test.resource", "old_name", None),
        ResolvedResourceId::with_provider_identity("mock", "test.resource", "new_name", None),
    )]);
    let Err(error) = admit_state_block_effects(
        &parsed.state_blocks,
        &[] as &[Resource],
        parsed.deferred_for_expressions(),
        &pairs,
        &state_file,
    ) else {
        panic!("an undeclared orphan target cannot produce a Move effect");
    };
    let AppError::StateBlockAdmission(error) = error else {
        panic!("expected typed state-block admission failure");
    };
    let carina_core::state_block_destination::StateBlockAdmissionError::Destination(error) = *error
    else {
        panic!("expected typed destination failure");
    };
    assert!(matches!(
        *error,
        carina_core::state_block_destination::StateBlockDestinationError::Undeclared { .. }
    ));
}

/// Sibling of `import_suppresses_create_when_target_resource_is_routed_to_named_instance`:
/// `removed { from = X 'addr' }` faces the same address-equality
/// mismatch when the state-resident resource has
/// `provider_instance = Some("X")` (originally created via
/// `directives { provider = X }`) but the user-typed `from` parses as
/// `provider_instance = None`. Without the root fix the orphan Delete
/// stays in the plan and the operator sees both `<- removed` and
/// `- delete` for the same address (carina#3324 root cause class).
#[test]
fn removed_block_suppresses_delete_when_state_resource_is_routed_to_named_instance() {
    use carina_core::effect::Effect;
    use carina_core::plan::Plan;
    use carina_core::resource::ResourceId;
    use carina_state::state::{ResourceState, StateFile};

    // State has a resource that was originally created via
    // `directives { provider = management }` — `provider_instance =
    // Some("management")`.
    let mut state_file = StateFile::new();
    let mut rs = ResourceState::new("route53.RecordSet", "r.delegation_ns", "aws");
    rs = rs.with_provider_instance_for_test(Some("management".to_string()));
    state_file
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    // The orphan Delete effect carries the same routed instance.
    let mut plan = Plan::new();
    plan.add(Effect::Delete {
        id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_provider_identity(
            "aws",
            "route53.RecordSet",
            "r.delegation_ns",
            Some("management".to_string()),
        )),
        identifier: crate::fixture_applied_identifier("record-current"),
        generation: carina_core::effect::EffectGeneration::Current,
        directives: carina_core::resource::Directives::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });

    // `removed` block addresses are routing-agnostic by construction
    // — the newtype makes routing unrepresentable here.
    let state_blocks: Vec<carina_core::parser::ExpandedStateBlock> = vec![StateBlock::Removed {
        from: StateBlockAddress::new("aws", "route53.RecordSet", "r.delegation_ns"),
    }];

    let bindings = carina_core::binding_index::ResolvedBindings::default();

    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            add_state_block_effects_for_test::<carina_core::resource::UnexpandedDependencyFields>(
                &mut plan,
                &state_blocks,
                &Some(state_file.clone()),
                &ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[])),
                &[],
                crate::wiring::StateBlockEvaluationContext {
                    removed: &ResolvedRemovedClaims::resolve(&state_blocks, Some(&state_file)),
                    bindings: &bindings,
                    session,
                },
            )
            .expect("state block identifiers resolve")
        },
    );

    let effects = plan.effects();
    assert_eq!(
        effects.len(),
        1,
        "expected only the Remove effect (orphan Delete must be suppressed \
         when the same address is being removed), got {effects:?}",
    );
    match &effects[0] {
        Effect::Remove { id } => {
            assert_eq!(
                id.provider_instance.as_deref(),
                Some("management"),
                "the remove effect must inherit the routed instance from the \
                 state row so apply-time routing sends the state-removal call \
                 to the correct provider instance",
            );
        }
        other => panic!("expected Remove effect, got {other:?}"),
    }
}

#[test]
fn removed_block_does_not_suppress_deposed_generation_delete() {
    use carina_core::effect::{Effect, EffectGeneration};
    use carina_core::plan::Plan;
    use carina_core::resource::ResourceId;
    use carina_state::state::{DeposedInstance, DeposedKey, ResourceState, StateFile};
    use std::collections::HashMap;

    let deposed_key = DeposedKey::new_unique();
    let mut state_file = StateFile::new();
    let mut rs = ResourceState::try_applied(
        "route53.RecordSet",
        "r.delegation_ns",
        "aws",
        "record-current",
    )
    .expect("fixture identifier is non-empty");
    rs.deposed.push(DeposedInstance::from_persisted_json(
        deposed_key.clone(),
        "record-deposed".to_string(),
        None,
        HashMap::new(),
        Default::default(),
    ));
    state_file
        .upsert_resource(rs)
        .expect("test state setup must be valid");

    let id =
        ResourceId::with_provider_identity("aws", "route53.RecordSet", "r.delegation_ns", None);
    let mut plan = Plan::new();
    plan.add(Effect::Delete {
        id: carina_core::resource::ResolvedResourceId::new(id.clone()),
        identifier: crate::fixture_applied_identifier("record-current"),
        generation: EffectGeneration::Current,
        directives: carina_core::resource::Directives::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    add_deposed_delete_effects(&mut plan, &Some(state_file.clone()), &[]);

    let state_blocks: Vec<carina_core::parser::ExpandedStateBlock> = vec![StateBlock::Removed {
        from: StateBlockAddress::new("aws", "route53.RecordSet", "r.delegation_ns"),
    }];
    let bindings = carina_core::binding_index::ResolvedBindings::default();

    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            add_state_block_effects_for_test::<carina_core::resource::UnexpandedDependencyFields>(
                &mut plan,
                &state_blocks,
                &Some(state_file.clone()),
                &ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[])),
                &[],
                crate::wiring::StateBlockEvaluationContext {
                    removed: &ResolvedRemovedClaims::resolve(&state_blocks, Some(&state_file)),
                    bindings: &bindings,
                    session,
                },
            )
            .expect("state block identifiers resolve")
        },
    );

    assert!(
        !plan.effects().iter().any(|effect| {
            matches!(
                effect,
                Effect::Delete {
                    generation: EffectGeneration::Current,
                    ..
                }
            )
        }),
        "removed block must suppress only the current-instance orphan delete"
    );
    assert!(
        plan.effects().iter().any(|effect| {
            matches!(
                effect,
                Effect::Delete {
                    identifier,
                    generation: EffectGeneration::Deposed(key),
                    ..
                } if identifier.as_str() == "record-deposed" && key == &deposed_key
            )
        }),
        "deposed generation delete must stay in the plan"
    );
    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Remove { .. })),
        "removed block must still emit the Remove state operation"
    );
}

#[test]
fn removed_suppresses_in_flight_orphan_error_and_keeps_deposed() {
    use carina_core::effect::{Effect, EffectGeneration};
    use carina_core::provider::Sent;
    use carina_core::resource::Resource;
    use carina_state::state::{DeposedInstance, DeposedKey, ResourceState, StateFile};
    use std::collections::{HashMap, HashSet};

    let resource = resolved(Resource::with_provider(
        "mock",
        "example.Widget",
        "pending",
        None,
    ));
    let pending = crate::fixture_in_flight_create(
        &resource.id,
        "opaque-token",
        None,
        Sent::AllRequestAttributes,
    );
    let mut row = ResourceState::from_in_flight(
        carina_state::CreateRowResources::new([&resource])
            .in_flight(&pending)
            .unwrap(),
        None,
        carina_state::StateFile::new()
            .dependency_target_rows(&carina_core::schema::SchemaRegistry::new()),
        None,
        None,
        &carina_core::executor::CarriedMetadata::unchanged_for_test(),
        &carina_core::differ::exact_comparison_context_for_tests(),
    )
    .expect("in-flight fixture must encode");
    let deposed_key = DeposedKey::new_unique();
    row.deposed.push(DeposedInstance::from_persisted_json(
        deposed_key.clone(),
        "old-id".to_string(),
        None,
        HashMap::new(),
        Default::default(),
    ));
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(row)
        .expect("test state setup must be valid");

    let orphans = state_file
        .build_orphans(&HashSet::new())
        .into_plan_orphans();
    let mut plan = create_plan(
        &[],
        &[],
        &carina_core::provider::ProviderRouter::new(),
        &HashMap::new(),
        &state_file.build_directives(),
        &SchemaRegistry::new(),
        &crate::empty_lifted_saved_attrs(),
        &HashMap::new(),
        &orphans,
        &[],
    );
    assert!(matches!(
        plan.errors(),
        [carina_core::plan::PlanError {
            kind: carina_core::plan::PlanErrorKind::CreateInFlightOrphan,
            ..
        }]
    ));
    add_deposed_delete_effects(&mut plan, &Some(state_file.clone()), &[]);

    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            add_state_block_effects_for_test::<carina_core::resource::UnexpandedDependencyFields>(
                &mut plan,
                &[StateBlock::Removed {
                    from: StateBlockAddress::new("mock", "example.Widget", "pending"),
                }],
                &Some(state_file.clone()),
                &ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[])),
                &[],
                crate::wiring::StateBlockEvaluationContext {
                    removed: &ResolvedRemovedClaims::resolve(
                        &[StateBlock::Removed {
                            from: StateBlockAddress::new("mock", "example.Widget", "pending"),
                        }],
                        Some(&state_file),
                    ),
                    bindings: &carina_core::binding_index::ResolvedBindings::default(),
                    session,
                },
            )
            .expect("state block identifiers resolve")
        },
    );

    assert!(plan.errors().is_empty());
    assert!(
        plan.effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Remove { id } if id.as_inner() == &resource.id))
    );
    assert!(plan.effects().iter().any(|effect| matches!(
        effect,
        Effect::Delete {
            generation: EffectGeneration::Deposed(key),
            ..
        } if key == &deposed_key
    )));
}

#[test]
fn deposed_delete_without_provider_identifier_becomes_plan_error() {
    use carina_core::plan::{Plan, PlanErrorKind};
    use carina_state::state::{DeposedInstance, DeposedKey, ResourceState, StateFile};
    use std::collections::HashMap;

    let mut row = ResourceState::new("example.Widget", "broken", "mock");
    let deposed_key = DeposedKey::new_unique();
    row.deposed.push(DeposedInstance::from_persisted_json(
        deposed_key.clone(),
        String::new(),
        None,
        HashMap::new(),
        Default::default(),
    ));
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(row)
        .expect("test state setup must be valid");
    let mut plan = Plan::new();

    add_deposed_delete_effects(&mut plan, &Some(state_file.clone()), &[]);

    assert!(plan.effects().is_empty());
    assert_eq!(plan.errors().len(), 1);
    assert_eq!(
        plan.errors()[0].kind,
        PlanErrorKind::MissingDeposedProviderIdentifier {
            key: deposed_key,
            current_identifier: None,
        }
    );
    let message = render_plan_error(&plan.errors()[0]);
    assert!(message.contains("mock.example.Widget.broken"), "{message}");
    assert!(message.contains("`removed` block"), "{message}");
    assert!(!message.contains("`import` block"), "{message}");
}

#[test]
fn malformed_deposed_generation_with_healthy_current_instance_recommends_reimport() {
    use carina_core::plan::Plan;
    use carina_state::state::{DeposedInstance, DeposedKey, ResourceState, StateFile};
    use std::collections::HashMap;

    let mut row =
        ResourceState::try_applied("example.Widget", "healthy-current", "mock", "current-id")
            .expect("fixture identifier is non-empty");
    row.deposed.push(DeposedInstance::from_persisted_json(
        DeposedKey::new_unique(),
        String::new(),
        None,
        HashMap::new(),
        Default::default(),
    ));
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(row)
        .expect("test state setup must be valid");
    let mut plan = Plan::new();

    add_deposed_delete_effects(&mut plan, &Some(state_file.clone()), &[]);

    let message = render_plan_error(&plan.errors()[0]);
    assert!(message.contains("`removed` block"), "{message}");
    assert!(message.contains("`import` block"), "{message}");
    assert!(message.contains("current-id"), "{message}");
}

#[test]
fn deposed_delete_waits_for_update_that_dropped_prior_reference() {
    use carina_core::effect::{Effect, EffectGeneration};
    use carina_core::plan::Plan;
    use carina_core::resource::{ConcreteValue, Resource, ResourceId, State, Value};
    use carina_state::state::{DeposedInstance, DeposedKey, ResourceState, StateFile};
    use std::collections::HashMap;

    let producer_id =
        ResourceId::with_provider_identity("aws", "example.Producer", "producer-id", None);
    let consumer_id =
        ResourceId::with_provider_identity("aws", "example.Consumer", "consumer-id", None);
    let mut producer_row = ResourceState::new("example.Producer", "producer-id", "aws");
    producer_row.binding = Some(absolute_binding("producer"));
    producer_row
        .deposed
        .push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            "producer-old".to_string(),
            None,
            HashMap::new(),
            Default::default(),
        ));
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(producer_row)
        .expect("test state setup must be valid");

    let from = State::<carina_core::resource::NoPlaceholder>::existing(
        consumer_id.clone(),
        HashMap::from([(
            "version".to_string(),
            Value::Concrete(ConcreteValue::Int(1)),
        )]),
    )
    .with_identifier("consumer-id")
    .with_dependency_bindings(crate::test_support::persisted([ResolvedResourceId::new(
        producer_id.clone(),
    )]));
    let to = Resource::with_provider("aws", "example.Consumer", "consumer-id", None)
        .with_absolute_binding(absolute_binding("consumer"))
        .with_attribute("version", Value::Concrete(ConcreteValue::Int(2)));
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::fixture_applied_identifier("consumer-id"),
        from: Box::new(from.to_snapshot()),
        to: resolved(to),
        changed_attributes: vec!["version".to_string()],
    });

    add_deposed_delete_effects(&mut plan, &Some(state_file.clone()), &[]);
    carina_core::differ::block_deletes_on_prior_consumer_updates(
        &mut plan,
        &state_file.build_directives(),
        &[],
        &std::iter::empty().collect(),
    );

    let delete = plan
        .effects()
        .iter()
        .find(|effect| {
            matches!(effect, Effect::Delete {
                id,
                generation: EffectGeneration::Deposed(_),
                ..
            } if id.as_inner() == &producer_id)
        })
        .expect("Deposed producer Delete must be added");
    let Effect::Delete {
        blocked_by_updates, ..
    } = delete
    else {
        unreachable!();
    };
    assert_eq!(blocked_by_updates.len(), 1);
    assert!(
        blocked_by_updates
            .iter()
            .any(|id| id.as_inner() == &consumer_id)
    );
}

#[test]
fn deposed_delete_waits_for_the_rows_in_flight_create() {
    use carina_core::effect::EffectGeneration;
    use carina_core::provider::Sent;
    use carina_state::state::{DeposedInstance, DeposedKey, ResourceState};
    use std::collections::HashMap;

    let resource = resolved(Resource::with_provider(
        "mock",
        "example.Widget",
        "pending",
        None,
    ));
    let pending =
        crate::fixture_in_flight_create(&resource.id, "opaque", None, Sent::AllRequestAttributes);
    let mut row = ResourceState::from_in_flight(
        carina_state::CreateRowResources::new([&resource])
            .in_flight(&pending)
            .unwrap(),
        None,
        carina_state::StateFile::new()
            .dependency_target_rows(&carina_core::schema::SchemaRegistry::new()),
        None,
        None,
        &carina_core::executor::CarriedMetadata::unchanged_for_test(),
        &carina_core::differ::exact_comparison_context_for_tests(),
    )
    .expect("in-flight fixture must encode");
    let key = DeposedKey::new_unique();
    row.deposed.push(DeposedInstance::from_persisted_json(
        key.clone(),
        "old-id".to_string(),
        None,
        HashMap::new(),
        Default::default(),
    ));

    let mut state = StateFile::new();
    state.upsert_resource(row).unwrap();
    let carina_core::planning_state::DeposedPlanWork {
        deletes: effects,
        errors,
        ..
    } = carina_core::planning_state::classify_deposed_generations(&state.planning_rows(), &[]);

    assert!(errors.is_empty());
    let [
        carina_core::effect::DeferredReplaceDelete {
            generation: EffectGeneration::Deposed(actual_key),
            blocked_by_updates,
            ..
        },
    ] = effects.as_slice()
    else {
        panic!("expected one deposed delete, got {effects:?}");
    };
    assert_eq!(actual_key, &key);
    assert_eq!(
        blocked_by_updates,
        &[resource.resolved_id()].into_iter().collect()
    );
}

/// carina#3324 regression: an import block targeting a let-bound
/// resource whose `directives { provider = <name> }` routes it to a
/// named provider instance must still suppress the resource's Create
/// effect. Before the fix, the import target was carrying the user-
/// typed `provider_instance = None` while the Create's resource had
/// the directive-routed `provider_instance = Some("management")`, so
/// the `suppress_create` set never matched and the same address
/// appeared as both `<- import` and `+ add` in the plan.
#[test]
fn import_suppresses_create_when_target_resource_is_routed_to_named_instance() {
    use carina_core::effect::Effect;
    use carina_core::plan::Plan;
    use carina_core::resource::Resource;

    // Let-bound resource with `directives { provider = management }`:
    // the parser stamps `provider_instance = Some("management")` on
    // its ResourceId.
    let resource = Resource::with_provider(
        "aws",
        "route53.RecordSet",
        "r.delegation_ns",
        Some("management".to_string()),
    );
    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved(resource.clone())));

    // The import block address has no routing slot (`StateBlockAddress`
    // is routing-agnostic by construction). The downstream resolver
    // is responsible for lifting routing from the matched Create.
    let state_blocks: Vec<carina_core::parser::ExpandedStateBlock> = vec![StateBlock::Import {
        to: StateBlockAddress::new("aws", "route53.RecordSet", "r.delegation_ns"),
        to_location: None,
        id: Value::Concrete(ConcreteValue::String(
            "|hosted-zone-id|registry-dev.carina-rs.dev|NS"
                .to_string()
                .into(),
        )),
    }];

    let bindings = carina_core::binding_index::ResolvedBindings::default();

    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            add_state_block_effects_for_test::<carina_core::resource::UnexpandedDependencyFields>(
                &mut plan,
                &state_blocks,
                &None,
                &ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[])),
                &[resource],
                crate::wiring::StateBlockEvaluationContext {
                    removed: &ResolvedRemovedClaims::resolve(&[], None),
                    bindings: &bindings,
                    session,
                },
            )
            .expect("state block identifiers resolve")
        },
    );

    let effects = plan.effects();
    assert_eq!(
        effects.len(),
        1,
        "expected only the Import effect (Create must be suppressed when \
         the same address is being imported), got {effects:?}",
    );
    match &effects[0] {
        Effect::Import { id, .. } => {
            assert_eq!(
                id.provider_instance.as_deref(),
                Some("management"),
                "the import effect must inherit the routed instance from the \
                 matched resource so apply-time routing sends the import call \
                 to the correct provider instance",
            );
        }
        other => panic!("expected Import effect, got {other:?}"),
    }
}

#[test]
fn import_replaces_only_a_create_outcome_unknown_row() {
    use carina_core::effect::Effect;
    use carina_core::plan::{Plan, PlanError};

    let resource = Resource::with_provider("mock", "test.Resource", "unknown", None);
    let address = StateBlockAddress::new("mock", "test.Resource", "unknown");
    let state = carina_state::load_state(
        &serde_json::json!({
            "version": 23,
            "exports_version": carina_state::PublishedExports::CURRENT_VERSION,
            "serial": 1,
            "lineage": "import-unknown",
            "carina_version": "test",
            "resources": [{
                "resource_type": "test.Resource",
                "identity": "unknown",
                "provider": "mock",
                "dependency_bindings": [],
                "current": {
                    "kind": "create_outcome_unknown",
                    "started_at": "2026-10-23T08:00:00Z"
                }
            }],
            "exports": {}
        })
        .to_string(),
    )
    .unwrap();
    let state_file = Some(state);
    let state_blocks = vec![StateBlock::Import {
        to: address.clone(),
        to_location: None,
        id: Value::Concrete(ConcreteValue::String("provider-id".to_string().into())),
    }];

    let resolution = resolve_state_blocks(
        &state_blocks,
        &state_file,
        std::slice::from_ref(&resource),
        &[],
    );
    assert!(resolution.claims.claims_to(&resource.id));
    let replacements = outcome_unknown_import_replacements(
        &state_blocks,
        &state_file,
        std::slice::from_ref(&resource),
        &[],
    );
    assert_eq!(replacements.len(), 1);
    assert_eq!(
        replacements.iter().next().unwrap().resource_id(),
        &resource.id
    );

    let mut plan = Plan::new();
    let bindings = carina_core::binding_index::ResolvedBindings::default();

    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            add_state_block_effects_for_test::<carina_core::resource::UnexpandedDependencyFields>(
                &mut plan,
                &state_blocks,
                &state_file,
                &ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[])),
                std::slice::from_ref(&resource),
                crate::wiring::StateBlockEvaluationContext {
                    removed: &ResolvedRemovedClaims::resolve(&state_blocks, state_file.as_ref()),
                    bindings: &bindings,
                    session,
                },
            )
            .expect("state block identifiers resolve")
        },
    );

    assert!(matches!(plan.effects(), [Effect::Import { .. }]));
    assert!(plan.errors().is_empty());

    let removed_blocks = vec![StateBlock::Removed { from: address }];
    let mut removed_plan = Plan::new();
    let CurrentInstance::CreateOutcomeUnknown { unknown } = state_file
        .as_ref()
        .unwrap()
        .find_resource_for_id(&resource.id)
        .unwrap()
        .current()
    else {
        panic!("fixture must retain an unknown outcome");
    };
    removed_plan.add_error(PlanError::create_outcome_unknown(unknown));
    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            add_state_block_effects_for_test(
                &mut removed_plan,
                &removed_blocks,
                &state_file,
                &ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[])),
                std::slice::from_ref(&resource),
                crate::wiring::StateBlockEvaluationContext {
                    removed: &ResolvedRemovedClaims::resolve(&removed_blocks, state_file.as_ref()),
                    bindings: &bindings,
                    session,
                },
            )
            .expect("state block identifiers resolve")
        },
    );
    assert!(matches!(removed_plan.effects(), [Effect::Remove { .. }]));
    assert!(matches!(
        removed_plan.errors(),
        [PlanError {
            kind: carina_core::plan::PlanErrorKind::CreateOutcomeUnknown(_),
            ..
        }]
    ));
}

#[test]
fn import_does_not_suppress_unknown_outcome_from_another_provider_instance() {
    use carina_core::effect::Effect;
    use carina_core::plan::{Plan, PlanError, PlanErrorKind};

    let imported = Resource::with_provider(
        "mock",
        "test.Resource",
        "shared",
        Some("imported".to_string()),
    );
    let unknown_id = ResourceId::with_provider_identity(
        "mock",
        "test.Resource",
        "shared",
        Some("unknown".to_string()),
    );
    let state = carina_state::load_state(
        &serde_json::json!({
            "version": 23,
            "exports_version": carina_state::PublishedExports::CURRENT_VERSION,
            "serial": 1,
            "lineage": "import-other-instance",
            "carina_version": "test",
            "resources": [{
                "resource_type": "test.Resource",
                "identity": "shared",
                "provider": "mock",
                "dependency_bindings": [],
                "current": {
                    "kind": "create_outcome_unknown",
                    "started_at": "2026-10-23T08:00:00Z"
                },
                "directives": { "provider_instance": "unknown" }
            }],
            "exports": {}
        })
        .to_string(),
    )
    .unwrap();
    let state_file = Some(state);
    let state_blocks = vec![StateBlock::Import {
        to: StateBlockAddress::new("mock", "test.Resource", "shared"),
        to_location: None,
        id: Value::Concrete(ConcreteValue::String("provider-id".to_string().into())),
    }];

    assert!(
        outcome_unknown_import_replacements(
            &state_blocks,
            &state_file,
            std::slice::from_ref(&imported),
            &[],
        )
        .is_empty(),
        "the import target is vacant on its selected provider instance",
    );

    let mut plan = Plan::new();
    plan.add(Effect::Create(resolved(imported.clone())));
    let CurrentInstance::CreateOutcomeUnknown { unknown } = state_file
        .as_ref()
        .unwrap()
        .find_resource_for_id(&unknown_id)
        .unwrap()
        .current()
    else {
        panic!("fixture must retain an unknown outcome");
    };
    plan.add_error(PlanError::create_outcome_unknown(unknown));
    carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            add_state_block_effects_for_test::<carina_core::resource::UnexpandedDependencyFields>(
                &mut plan,
                &state_blocks,
                &state_file,
                &ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[])),
                std::slice::from_ref(&imported),
                crate::wiring::StateBlockEvaluationContext {
                    removed: &ResolvedRemovedClaims::resolve(&state_blocks, state_file.as_ref()),
                    bindings: &carina_core::binding_index::ResolvedBindings::default(),
                    session,
                },
            )
            .expect("state block identifiers resolve")
        },
    );

    assert!(matches!(plan.effects(), [Effect::Import { id, .. }] if id.as_inner() == &imported.id));
    assert!(matches!(
        plan.errors(),
        [PlanError {
            resource_id,
            kind: PlanErrorKind::CreateOutcomeUnknown(recovery),
        }] if resource_id == &unknown_id && recovery.resource() == &unknown_id
            && matches!(recovery.issued_names(), carina_core::provider::IssuedNames::NotRecorded)
    ));
}

#[test]
fn test_materialize_moved_states_warns_on_missing_from() {
    use carina_state::state::{ResourceState, StateFile};

    let state_blocks: Vec<carina_core::parser::ExpandedStateBlock> = vec![StateBlock::Moved {
        addresses: MovedAddresses::for_test("awscc", "s3.Bucket", "old_bucket", "new_bucket"),
    }];
    let mut warnings = Vec::new();
    let moved_pairs = materialize_moved_states_with_warning_sink(
        &mut HashMap::new(),
        &mut Orphans::new(),
        &mut HashMap::new(),
        &mut crate::empty_lifted_saved_attrs(),
        MovedStateInputs {
            state_blocks: &state_blocks,
            state_file: &Some(StateFile::new()),
            resources: &[],
            deferred_for: &[],
        },
        &mut |warning| warnings.push(warning),
    )
    .expect("empty fixture has no mismatched move route");
    assert!(moved_pairs.is_empty());
    assert_eq!(
        warnings,
        vec![
            "warning: moved block from awscc.s3.Bucket 'old_bucket' to awscc.s3.Bucket 'new_bucket' was not applied: old_bucket not found in state"
                .to_string()
        ],
    );

    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(ResourceState::new("s3.Bucket", "new_bucket", "awscc"))
        .expect("test state setup must be valid");
    let mut warnings = Vec::new();
    let moved_pairs = materialize_moved_states_with_warning_sink(
        &mut HashMap::new(),
        &mut Orphans::new(),
        &mut HashMap::new(),
        &mut crate::empty_lifted_saved_attrs(),
        MovedStateInputs {
            state_blocks: &state_blocks,
            state_file: &Some(state_file.clone()),
            resources: &[],
            deferred_for: &[],
        },
        &mut |warning| warnings.push(warning),
    )
    .expect("fixture move routes must agree with current state");
    assert!(moved_pairs.is_empty());
    assert!(
        warnings.is_empty(),
        "already-applied from-absent/to-present moved block stays silent"
    );
}

fn bucket_id(name: &str) -> ResolvedResourceId {
    ResolvedResourceId::with_provider_identity("awscc", "s3.Bucket", test_identity(name), None)
}

fn bucket_resource(name: &str) -> Resource {
    Resource::with_provider("awscc", "s3.Bucket", test_identity(name), None)
}

fn resolved_desired_addresses<'a>(
    resources: &[Resource],
    deferred_for: &'a carina_core::parser::ResolvedDeferredForExpressions,
) -> ResolvedDesiredAddresses<'a> {
    ResolvedDesiredAddresses::from_resources(resources, deferred_for)
        .expect("test desired identities must be resolved")
}

fn bucket_state_file(names: &[&str]) -> carina_state::state::StateFile {
    use carina_state::state::{ResourceState, StateFile};

    let mut state_file = StateFile::new();
    for name in names {
        state_file
            .upsert_resource(ResourceState::new(
                "s3.Bucket",
                test_identity(*name),
                "awscc",
            ))
            .expect("test state setup must be valid");
    }
    state_file
}

fn assert_collision_contains(result: Result<(), AppError>, needle: &str) {
    let err = result.expect_err("expected collision error");
    assert!(
        matches!(err, AppError::Validation(_)),
        "collision errors must be validation errors, got {err:?}"
    );
    let message = err.to_string();
    assert!(
        message.contains(needle),
        "expected error to contain {needle:?}, got {message:?}"
    );
}

#[tokio::test]
async fn test_plan_fails_on_moved_from_colliding_with_desired() {
    use carina_core::parser::ProviderContext;

    let source = r#"
let live = awscc.s3.Bucket {
    bucket_name = "live"
}

moved {
    from = awscc.s3.Bucket "live"
    to   = awscc.s3.Bucket "renamed"
}
"#;
    let parsed = parse(
        source,
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("parse fixture");
    let expanded = parsed
        .clone()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("moved collision fixture has no parser placeholders");
    let state_file = Some(bucket_state_file(&["live"]));
    let StateBlockResolution {
        claims: state_block_claims,
        targets: resolved_state_block_targets,
    } = resolve_state_blocks(
        &expanded.state_blocks,
        &state_file,
        &expanded.resources,
        expanded.deferred_for_expressions(),
    );
    let tmp = tempfile::tempdir().expect("tempdir");
    let provider_configs = resolved_provider_configs(&parsed);
    let err = match create_plan_from_parsed_with_upstream_for_test(
        &parsed,
        &provider_configs,
        &parsed.resources,
        &state_file,
        false,
        &HashMap::new(),
        &state_block_claims,
        &resolved_state_block_targets,
        Vec::new(),
        tmp.path(),
    )
    .await
    {
        Ok(_) => panic!("plan must fail before producing a green move plan"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(
        matches!(err, AppError::Validation(_)),
        "plan collision errors must be validation errors, got {err:?}"
    );
    assert!(
        message.contains(
            "moved/rename pair from awscc.s3.Bucket live collides with a desired resource"
        ),
        "unexpected plan error: {message}"
    );
}

#[tokio::test]
async fn test_plan_fails_on_removed_from_colliding_with_expanded_loop_child() {
    use carina_core::parser::ProviderContext;
    use carina_state::state::{ResourceState, StateFile};

    let source = r#"
provider aws {}

let cert = aws.acm.Certificate {
    domain_name       = "r.example.com"
    validation_method = "DNS"
}

let records = for (_, opt) in cert.domain_validation_options {
    aws.route53.RecordSet {
        name             = opt.resource_record.name
        type             = "CNAME"
        resource_records = [opt.resource_record.value]
    }
}

removed {
    from = aws.route53.RecordSet "records[0]"
}
"#;
    let parsed = parse(
        source,
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("parse removed fixture");
    let expanded = parsed
        .clone()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("removed collision fixture has no parser placeholders");
    let state_file = {
        let mut sf = StateFile::new();
        sf.upsert_resource(
            ResourceState::try_applied("acm.Certificate", "cert", "aws", "cert-arn")
                .expect("fixture identifier is non-empty")
                .with_attribute("domain_name", serde_json::json!("r.example.com"))
                .with_attribute("validation_method", serde_json::json!("DNS"))
                .with_attribute(
                    "domain_validation_options",
                    serde_json::json!([
                        {
                            "resource_record": {
                                "name": "_a1.r.example.com",
                                "value": "_a1.acm-validations.aws."
                            }
                        }
                    ]),
                ),
        )
        .expect("test state setup must be valid");
        sf.upsert_resource(
            ResourceState::try_applied("route53.RecordSet", "records[0]", "aws", "record-set-id")
                .expect("fixture identifier is non-empty"),
        )
        .expect("test state setup must be valid");
        Some(sf)
    };
    let StateBlockResolution {
        claims: state_block_claims,
        targets: resolved_state_block_targets,
    } = resolve_state_blocks(
        &expanded.state_blocks,
        &state_file,
        &expanded.resources,
        expanded.deferred_for_expressions(),
    );
    let tmp = tempfile::tempdir().expect("tempdir");
    let provider_configs = resolved_provider_configs(&parsed);

    let err = match create_plan_from_parsed_with_upstream_for_test(
        &parsed,
        &provider_configs,
        &parsed.resources,
        &state_file,
        false,
        &HashMap::new(),
        &state_block_claims,
        &resolved_state_block_targets,
        vec![Box::new(DeferredForCollisionFactory)],
        tmp.path(),
    )
    .await
    {
        Ok(_) => panic!("plan must fail once deferred-for children are in the desired set"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(
        message.contains("removed block from aws.route53.RecordSet"),
        "unexpected plan error: {message}"
    );
    assert!(
        message.contains("collides with desired resource"),
        "unexpected plan error: {message}"
    );
}

fn detected_move_identity_pairs(moves: &[ResolvedMove]) -> Vec<(String, String)> {
    moves
        .iter()
        .map(|resolved_move| {
            (
                resolved_move.from().identity_str().to_string(),
                resolved_move.to().identity_str().to_string(),
            )
        })
        .collect()
}

fn test_detected_bucket_move(origin: &str, projected_from: &str, to: &str) -> ResolvedMove {
    ResolvedMove::for_test(bucket_id(origin), bucket_id(projected_from), bucket_id(to))
}

#[test]
fn resource_move_invariants_missing_detected_source_is_an_error() {
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::new(),
        orphans: Orphans::new(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([]),
    };

    let result = apply_detected_resource_moves(
        &mut addressed,
        vec![test_detected_bucket_move("missing", "missing", "target")],
        None,
        MoveOverlapPolicy::ComposeForward,
    );

    assert!(
        matches!(
            result,
            Err(AppError::MoveSourceNotLoaded { from, to })
                if from.identity_str() == "missing" && to.identity_str() == "target"
        ),
        "a missing move source must fail with the typed invariant error"
    );
    assert!(
        addressed.moved_pairs.is_empty(),
        "a failed transfer must not record a move"
    );
}

#[test]
fn explicit_move_accepts_deposed_only_source_that_is_present_in_state() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::parser::ProviderContext;
    use carina_state::DeposedKey;
    use carina_state::state::{DeposedInstance, ResourceState, StateFile};

    let parsed = parse(
        r#"
            moved {
                from = awscc.s3.Bucket 'old_bucket'
                to   = awscc.s3.Bucket 'new_bucket'
            }
        "#,
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("same-type moved block must parse")
    .into_expanded(
        &carina_core::schema::SchemaRegistry::new(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("deposed moved-block fixture has no parser placeholders");
    let from = bucket_id("old_bucket");
    let to = bucket_id("new_bucket");
    let mut deposed_only = ResourceState::new("s3.Bucket", from.identity().clone(), "awscc");
    deposed_only
        .deposed
        .push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            "bucket-deposed".to_string(),
            None,
            HashMap::new(),
            Default::default(),
        ));
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(deposed_only)
        .expect("test state setup must be valid");
    let mut managed_current = HashMap::from([(
        to.as_inner().clone(),
        Current::absent(to.as_inner().clone()),
    )]);
    let mut orphans = state_file
        .build_orphans(&HashSet::from([to.as_inner().clone()]))
        .into_plan_orphans();

    let moved_pairs = materialize_moved_states(
        color_mode,
        &mut managed_current,
        &mut orphans,
        &mut HashMap::new(),
        &mut crate::empty_lifted_saved_attrs(),
        &parsed.state_blocks,
        &Some(state_file.clone()),
    )
    .expect("a persisted deposed-only source is a valid move source");

    assert_eq!(
        move_endpoints(&moved_pairs).as_slice(),
        &[(from, to.clone())]
    );
    assert!(matches!(
        managed_current.get(to.as_inner()),
        Some(Current::Absent(state)) if state.state().id == *to.as_inner()
    ));
}

#[test]
fn detected_move_accepts_deposed_only_source_that_is_present_in_state() {
    use carina_state::DeposedKey;
    use carina_state::state::{DeposedInstance, ResourceState, StateFile};

    let from = bucket_id("old_bucket");
    let to = bucket_id("new_bucket");
    let mut deposed_only = ResourceState::new("s3.Bucket", from.identity().clone(), "awscc");
    deposed_only
        .deposed
        .push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            "bucket-deposed".to_string(),
            None,
            HashMap::new(),
            Default::default(),
        ));
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(deposed_only)
        .expect("test state setup must be valid");
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::new(),
        orphans: Orphans::new(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([]),
    };

    apply_detected_resource_moves(
        &mut addressed,
        vec![test_detected_bucket_move(
            "old_bucket",
            "old_bucket",
            "new_bucket",
        )],
        Some(&state_file),
        MoveOverlapPolicy::ComposeForward,
    )
    .expect("a persisted deposed-only source is a valid detected move source");

    assert_eq!(
        move_endpoints(addressed.moved_pairs()).as_slice(),
        &[(from, to)]
    );
}

#[test]
fn resource_move_invariants_chained_moves_are_composed() {
    let source = bucket_id("source");
    let intermediate = bucket_id("intermediate");
    let target = bucket_id("target");
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::from([(
            source.as_inner().clone(),
            Current::absent(source.as_inner().clone()),
        )]),
        orphans: Orphans::new(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([]),
    };

    apply_detected_resource_moves(
        &mut addressed,
        vec![
            test_detected_bucket_move("source", "source", "intermediate"),
            test_detected_bucket_move("source", "intermediate", "target"),
        ],
        None,
        MoveOverlapPolicy::ComposeForward,
    )
    .expect("both links have a loaded source");

    assert_eq!(
        move_endpoints(&addressed.moved_pairs).as_slice(),
        &[(source, target.clone())]
    );
    assert!(
        addressed.managed_current.contains_key(target.as_inner()),
        "the state maps must be re-keyed to the final destination"
    );
    assert!(
        !addressed
            .managed_current
            .contains_key(intermediate.as_inner())
    );
}

#[test]
fn resource_move_invariants_detected_target_cannot_be_an_explicit_source() {
    let explicit_source = bucket_id("explicit_source");
    let explicit_target = bucket_id("explicit_target");
    let detected_source = bucket_id("detected_source");
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::from([(
            detected_source.as_inner().clone(),
            Current::absent(detected_source.as_inner().clone()),
        )]),
        orphans: Orphans::new(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([(
            explicit_source.clone(),
            explicit_target.clone(),
        )]),
    };

    let detected = DetectedAutomaticMoves::from_moves(vec![test_detected_bucket_move(
        "detected_source",
        "detected_source",
        "explicit_source",
    )]);
    let result = detected.apply_after_explicit(&mut addressed, None);

    assert!(
        matches!(
            result,
            Err(AppError::DetectedMoveConflict {
                from,
                to,
                existing_from,
                existing_to,
            }) if *from == detected_source
                && *to == explicit_source
                && *existing_from == explicit_source
                && *existing_to == explicit_target
        ),
        "the pre-refresh projection cannot be applied across an explicit move"
    );
    assert_eq!(
        move_endpoints(&addressed.moved_pairs).as_slice(),
        &[(explicit_source.clone(), explicit_target)]
    );
    assert!(
        addressed
            .managed_current
            .contains_key(detected_source.as_inner()),
        "conflict detection must run before state is re-keyed"
    );
    assert!(
        !addressed
            .managed_current
            .contains_key(explicit_source.as_inner())
    );
}

#[test]
fn resource_move_invariants_detected_source_cannot_be_an_explicit_target() {
    let explicit_source = bucket_id("explicit_source");
    let explicit_target = bucket_id("explicit_target");
    let detected_target = bucket_id("detected_target");
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::from([(
            explicit_target.as_inner().clone(),
            Current::absent(explicit_target.as_inner().clone()),
        )]),
        orphans: Orphans::new(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([(
            explicit_source.clone(),
            explicit_target.clone(),
        )]),
    };

    let detected = DetectedAutomaticMoves::from_moves(vec![test_detected_bucket_move(
        "explicit_target",
        "explicit_target",
        "detected_target",
    )]);
    let result = detected.apply_after_explicit(&mut addressed, None);

    assert!(
        matches!(
            result,
            Err(AppError::DetectedMoveConflict {
                from,
                to,
                existing_from,
                existing_to,
            }) if *from == explicit_target
                && *to == detected_target
                && *existing_from == explicit_source
                && *existing_to == explicit_target
        ),
        "an automatic projection cannot compose through an explicit move"
    );
    assert_eq!(
        move_endpoints(&addressed.moved_pairs).as_slice(),
        &[(explicit_source, explicit_target.clone())]
    );
    assert!(
        addressed
            .managed_current
            .contains_key(explicit_target.as_inner()),
        "conflict detection must run before state is re-keyed"
    );
    assert!(
        !addressed
            .managed_current
            .contains_key(detected_target.as_inner())
    );
}

#[test]
fn resource_move_invariants_late_move_can_extend_an_early_chain() {
    let source = bucket_id("source");
    let intermediate = bucket_id("intermediate");
    let target = bucket_id("target");
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::from([(
            intermediate.as_inner().clone(),
            Current::absent(intermediate.as_inner().clone()),
        )]),
        orphans: Orphans::new(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([(source.clone(), intermediate.clone())]),
    };

    apply_detected_resource_moves(
        &mut addressed,
        vec![test_detected_bucket_move(
            "source",
            "intermediate",
            "target",
        )],
        None,
        MoveOverlapPolicy::ComposeForward,
    )
    .expect("late detection may extend the already-applied early move");

    assert_eq!(
        move_endpoints(&addressed.moved_pairs).as_slice(),
        &[(source, target.clone())]
    );
    assert!(addressed.managed_current.contains_key(target.as_inner()));
    assert!(
        !addressed
            .managed_current
            .contains_key(intermediate.as_inner())
    );
}

#[test]
fn test_plan_fails_on_two_moves_to_same_target() {
    let desired = vec![Resource::with_provider(
        "awscc",
        "s3.Bucket",
        "target",
        None,
    )];
    let state_file = Some(bucket_state_file(&["old_a", "old_b"]));
    let moved_pairs = resolved_move_pairs_for_test([
        (bucket_id("old_a"), bucket_id("target")),
        (bucket_id("old_b"), bucket_id("target")),
    ]);

    assert_collision_contains(
        validate_plan_time_state_block_collisions(
            &resolved_desired_addresses(
                &desired,
                &carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]),
            ),
            &moved_pairs,
            &crate::test_support::empty_state_block_targets(),
            &state_file,
        ),
        "two moved/rename pairs resolve to the same target awscc.s3.Bucket target",
    );
}

#[test]
fn test_plan_fails_on_two_moves_from_same_source() {
    let desired = vec![
        Resource::with_provider("awscc", "s3.Bucket", "target_a", None),
        Resource::with_provider("awscc", "s3.Bucket", "target_b", None),
    ];
    let state_file = Some(bucket_state_file(&["old"]));
    let moved_pairs = resolved_move_pairs_for_test([
        (bucket_id("old"), bucket_id("target_a")),
        (bucket_id("old"), bucket_id("target_b")),
    ]);

    assert_collision_contains(
        validate_plan_time_state_block_collisions(
            &resolved_desired_addresses(
                &desired,
                &carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]),
            ),
            &moved_pairs,
            &crate::test_support::empty_state_block_targets(),
            &state_file,
        ),
        "two moved/rename pairs share the same source awscc.s3.Bucket old",
    );
}

#[test]
fn test_plan_fails_on_removed_from_colliding_with_desired() {
    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let desired_name = "awscc_ec2_subnet_route_table_association_aaaaaaaa";
    let orphan_name = "awscc_ec2_subnet_route_table_association_bbbbbbbb";
    let mut resource = Resource::with_provider(
        "awscc",
        "ec2.SubnetRouteTableAssociation",
        desired_name,
        None,
    );
    resource.set_attr(
        "route_table_id".to_string(),
        Value::Concrete(ConcreteValue::String("rtb-private".into())),
    );
    resource.set_attr(
        "subnet_id".to_string(),
        Value::Concrete(ConcreteValue::String("subnet-current".into())),
    );
    let desired = vec![resource];
    let mut state = StateFile::new();
    state
        .upsert_resource(association_state(
            desired_name,
            "rtb-private",
            "subnet-current",
        ))
        .expect("test state setup must be valid");
    state
        .upsert_resource(association_state(
            orphan_name,
            "rtb-private",
            "subnet-orphan",
        ))
        .expect("test state setup must be valid");
    let state_file = Some(state.clone());
    let blocks: Vec<carina_core::parser::ExpandedStateBlock> = vec![StateBlock::Removed {
        from: StateBlockAddress::new("awscc", "ec2.SubnetRouteTableAssociation", desired_name),
    }];
    let resolution = resolve_state_blocks(&blocks, &state_file, &desired, &[]);
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: &desired,
            data_sources: &[],
        },
    );
    let moves = reconcile_anonymous_identifiers_with_ctx(
        &ctx,
        &desired,
        &[],
        &state_view,
        &resolution.claims,
    );

    assert!(moves.is_empty());
    assert_eq!(desired[0].id.identity_str(), Some(desired_name));

    assert_collision_contains(
        validate_plan_time_state_block_collisions(
            &resolved_desired_addresses(
                &desired,
                &carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]),
            ),
            &[],
            &resolution.targets,
            &state_file,
        ),
        "removed block from awscc.ec2.SubnetRouteTableAssociation awscc_ec2_subnet_route_table_association_aaaaaaaa collides with desired resource awscc.ec2.SubnetRouteTableAssociation awscc_ec2_subnet_route_table_association_aaaaaaaa",
    );
}

#[test]
fn test_plan_removed_deferred_child_collision_matches_binding_and_route() {
    for (binding, address, collision) in [
        ("rs", "rs[0]", true),
        ("rs", "rs.a", true),
        ("rs", "rs['a.b']", true),
        ("r.rs", "r.rs[0]", true),
        ("r.rs", "r.rs.a", true),
        ("rs", "rs", false),
        ("rs", "rs_other[0]", false),
        ("rs", "rs[0][1]", false),
        ("rs", "rs.a.value", false),
        ("rs", "r.rs[0]", false),
        ("r.rs", "rs[0]", false),
    ] {
        let deferred_for =
            carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                carina_core::parser::DeferredForExpression::new(
                    None,
                    1,
                    "for (_, item) in producer.strings".to_string(),
                    carina_core::parser::DeferredForTarget::bound(absolute_binding(binding))
                        .expect("fixture binding is valid"),
                    root_resource_ref("producer", "strings"),
                    carina_core::parser::ForBinding::Indexed("_".into(), "item".to_string()),
                    Resource::with_provider(
                        "mock",
                        "test.resource",
                        "pending",
                        Some("primary".to_string()),
                    ),
                ),
            ]);
        let desired = resolved_desired_addresses(&[], &deferred_for);
        for (provider, resource_type, instance, same_route) in [
            ("mock", "test.resource", Some("primary"), true),
            ("other", "test.resource", Some("primary"), false),
            ("mock", "other.resource", Some("primary"), false),
            ("mock", "test.resource", Some("secondary"), false),
            ("mock", "test.resource", None, false),
        ] {
            let blocks = vec![StateBlock::Removed {
                from: StateBlockAddress::new(provider, resource_type, address),
            }];
            let mut state = StateFile::new();
            let mut row = ResourceState::new(resource_type, address, provider);
            row = row.with_provider_instance_for_test(instance.map(str::to_string));
            state.upsert_resource(row).expect("valid fixture state");
            let state_file = Some(state);
            let targets = resolve_state_blocks(&blocks, &state_file, &[], &[]).targets;
            let result =
                validate_plan_time_state_block_collisions(&desired, &[], &targets, &state_file);
            if collision && same_route {
                let error = result.expect_err("a deferred child cannot also be removed");
                let AppError::Validation(message) = error else {
                    panic!("expected a validation error, got {error:?}");
                };
                assert_eq!(
                    message,
                    format!(
                        "removed block from mock.test.resource {address} collides with desired resource mock.test.resource {address}: applying this plan would both upsert and clean up the same resource id"
                    ),
                );
            } else {
                result.expect("an unrelated address or provider route must not collide");
            }
        }
    }
}

#[test]
fn test_plan_fails_on_move_onto_occupied_state_entry() {
    let desired = Vec::new();
    let state_file = Some(bucket_state_file(&["old", "occupied"]));
    let moved_pairs = resolved_move_pairs_for_test([(bucket_id("old"), bucket_id("occupied"))]);

    assert_collision_contains(
        validate_plan_time_state_block_collisions(
            &resolved_desired_addresses(
                &desired,
                &carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]),
            ),
            &moved_pairs,
            &crate::test_support::empty_state_block_targets(),
            &state_file,
        ),
        "moved/rename pair awscc.s3.Bucket old -> awscc.s3.Bucket occupied would overwrite an existing state entry",
    );
}

#[test]
fn test_plan_allows_from_absent_to_present_idempotent_noop() {
    let desired = Vec::new();
    let state_file = Some(bucket_state_file(&["already_moved"]));
    let state_blocks: Vec<carina_core::parser::ExpandedStateBlock> = vec![StateBlock::Moved {
        addresses: MovedAddresses::for_test("awscc", "s3.Bucket", "old_name", "already_moved"),
    }];
    let mut warnings = Vec::new();

    let moved_pairs = materialize_moved_states_with_warning_sink(
        &mut HashMap::new(),
        &mut Orphans::new(),
        &mut HashMap::new(),
        &mut crate::empty_lifted_saved_attrs(),
        MovedStateInputs {
            state_blocks: &state_blocks,
            state_file: &state_file,
            resources: &[],
            deferred_for: &[],
        },
        &mut |warning| warnings.push(warning),
    )
    .expect("fixture move routes must agree with current state");
    assert!(
        moved_pairs.is_empty(),
        "already-applied moved block must not produce a move pair"
    );
    assert!(
        warnings.is_empty(),
        "already-applied moved block must stay silent"
    );

    validate_plan_time_state_block_collisions(
        &resolved_desired_addresses(
            &desired,
            &carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]),
        ),
        &moved_pairs,
        &crate::test_support::empty_state_block_targets(),
        &state_file,
    )
    .expect("from-absent/to-present no-op must not error");
}

#[test]
fn test_plan_fails_on_synthesized_rename_colliding_with_moved_to() {
    let desired = Vec::new();
    let state_file = Some(bucket_state_file(&["operator_source", "anonymous_source"]));
    let operator_moved_pair = (bucket_id("operator_source"), bucket_id("named"));
    let synthesized_rename_pair = (bucket_id("anonymous_source"), bucket_id("named"));
    let moved_pairs = resolved_move_pairs_for_test([operator_moved_pair, synthesized_rename_pair]);

    assert_collision_contains(
        validate_plan_time_state_block_collisions(
            &resolved_desired_addresses(
                &desired,
                &carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]),
            ),
            &moved_pairs,
            &crate::test_support::empty_state_block_targets(),
            &state_file,
        ),
        "two moved/rename pairs resolve to the same target awscc.s3.Bucket named",
    );
}

#[test]
fn test_plan_fails_on_orphan_self_move() {
    let desired = Vec::new();
    let state_file = Some(bucket_state_file(&["orphan"]));
    let moved_pairs = resolved_move_pairs_for_test([(bucket_id("orphan"), bucket_id("orphan"))]);

    assert_collision_contains(
        validate_plan_time_state_block_collisions(
            &resolved_desired_addresses(
                &desired,
                &carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]),
            ),
            &moved_pairs,
            &crate::test_support::empty_state_block_targets(),
            &state_file,
        ),
        "moved block from and to name the same address awscc.s3.Bucket orphan: a self-move cannot transfer state",
    );
}

#[test]
fn test_plan_fails_on_rotation_shape() {
    let desired = vec![bucket_resource("b"), bucket_resource("c")];
    let state_file = Some(bucket_state_file(&["a", "b"]));
    let moved_pairs = resolved_move_pairs_for_test([
        (bucket_id("a"), bucket_id("b")),
        (bucket_id("b"), bucket_id("c")),
    ]);

    assert_collision_contains(
        validate_plan_time_state_block_collisions(
            &resolved_desired_addresses(
                &desired,
                &carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]),
            ),
            &moved_pairs,
            &crate::test_support::empty_state_block_targets(),
            &state_file,
        ),
        "moved/rename pair from awscc.s3.Bucket b collides with a desired resource",
    );
}

struct DeferredForCollisionFactory;

impl ProviderFactory for DeferredForCollisionFactory {
    fn name(&self) -> &str {
        "aws"
    }

    fn display_name(&self) -> &str {
        "AWS deferred-for collision test provider"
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
    ) -> carina_core::provider::BoxFuture<
        '_,
        carina_core::provider::ProviderResult<carina_core::provider::UnboundProvider>,
    > {
        Box::pin(async {
            Ok(carina_core::provider::UnboundProvider::new(Box::new(
                ConfiguredBuiltinMock::new(
                    carina_provider_mock::MockBehavior::default(),
                    carina_provider_mock::MockScope::memory(),
                )
                .create_provider()
                .into_inner_for_test(),
            )
                as Box<dyn carina_core::provider::Provider>))
        })
    }

    fn create_normalizer(
        &self,
        _config: &carina_core::provider::ProviderSession,
    ) -> carina_core::provider::BoxFuture<
        '_,
        carina_core::provider::ProviderResult<Box<dyn carina_core::provider::ProviderNormalizer>>,
    > {
        Box::pin(async {
            Ok(Box::new(carina_core::provider::NoopNormalizer)
                as Box<dyn carina_core::provider::ProviderNormalizer>)
        })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            Default::default(),
            Vec::new(),
        )
        .expect("deferred-for collision schemas must be valid")
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let resource_record = PatternAttributeType::struct_(
            "ResourceRecord",
            vec![
                PatternStructField::provider_populated("name", PatternAttributeType::string())
                    .build(),
                PatternStructField::provider_populated("value", PatternAttributeType::string())
                    .build(),
            ],
        );
        let schemas = vec![
            PatternResourceSchema::new("acm.Certificate")
                .attribute(
                    PatternAttributeSchema::optional("domain_name", PatternAttributeType::string())
                        .create_only()
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "validation_method",
                        PatternAttributeType::string(),
                    )
                    .create_only()
                    .build(),
                )
                .attribute(
                    PatternAttributeSchema::provider_populated(
                        "domain_validation_options",
                        PatternAttributeType::list(PatternAttributeType::struct_(
                            "DomainValidation",
                            vec![
                                PatternStructField::provider_populated(
                                    "resource_record",
                                    resource_record,
                                )
                                .build(),
                            ],
                        )),
                    )
                    .build(),
                ),
            PatternResourceSchema::new("route53.RecordSet")
                .attribute(
                    PatternAttributeSchema::optional("name", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("type", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "resource_records",
                        PatternAttributeType::list(PatternAttributeType::string()),
                    )
                    .build(),
                ),
        ];
        schemas
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("deferred-for collision schema must be valid")
            })
            .collect()
    }
}

struct AssociationCreateOnlyFactory;

impl ProviderFactory for AssociationCreateOnlyFactory {
    fn name(&self) -> &str {
        "awscc"
    }

    fn display_name(&self) -> &str {
        "AWSCC association create-only test provider"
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
    ) -> carina_core::provider::BoxFuture<
        '_,
        carina_core::provider::ProviderResult<carina_core::provider::UnboundProvider>,
    > {
        Box::pin(async {
            Ok(carina_core::provider::UnboundProvider::new(Box::new(
                ConfiguredBuiltinMock::new(
                    carina_provider_mock::MockBehavior::default(),
                    carina_provider_mock::MockScope::memory(),
                )
                .create_provider()
                .into_inner_for_test(),
            )
                as Box<dyn carina_core::provider::Provider>))
        })
    }

    fn create_normalizer(
        &self,
        _config: &carina_core::provider::ProviderSession,
    ) -> carina_core::provider::BoxFuture<
        '_,
        carina_core::provider::ProviderResult<Box<dyn carina_core::provider::ProviderNormalizer>>,
    > {
        Box::pin(async {
            Ok(Box::new(carina_core::provider::NoopNormalizer)
                as Box<dyn carina_core::provider::ProviderNormalizer>)
        })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            vec![
                PatternResourceSchema::new("s3.Bucket")
                    .with_unique_name_attribute("bucket_name")
                    .attribute(
                        PatternAttributeSchema::optional(
                            "bucket_name",
                            PatternAttributeType::string(),
                        )
                        .create_only()
                        .build(),
                    ),
                PatternResourceSchema::new("ec2.SubnetRouteTableAssociation")
                    .attribute(
                        PatternAttributeSchema::optional(
                            "route_table_id",
                            PatternAttributeType::string(),
                        )
                        .create_only()
                        .build(),
                    )
                    .attribute(
                        PatternAttributeSchema::optional(
                            "subnet_id",
                            PatternAttributeType::string(),
                        )
                        .create_only()
                        .build(),
                    ),
                PatternResourceSchema::new("ec2.RouteTable").attribute(
                    PatternAttributeSchema::provider_populated(
                        "id",
                        PatternAttributeType::string(),
                    )
                    .build(),
                ),
                PatternResourceSchema::new("ec2.Route")
                    .attribute(
                        PatternAttributeSchema::optional(
                            "route_table_id",
                            PatternAttributeType::string(),
                        )
                        .create_only()
                        .build(),
                    )
                    .attribute(
                        PatternAttributeSchema::provider_populated(
                            "id",
                            PatternAttributeType::string(),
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

fn route_table_state(binding: &str, id: &str) -> carina_state::state::ResourceState {
    let mut state =
        carina_state::state::ResourceState::new("ec2.RouteTable", test_identity(binding), "awscc");
    state.binding = Some(absolute_binding(binding));
    state.set_persisted_attribute("id".to_string(), serde_json::Value::String(id.to_string()));
    state
}

fn association_state(
    name: &str,
    route_table_id: &str,
    subnet_id: &str,
) -> carina_state::state::ResourceState {
    let mut state = carina_state::state::ResourceState::new(
        "ec2.SubnetRouteTableAssociation",
        test_identity(name),
        "awscc",
    );
    state.set_persisted_attribute(
        "route_table_id".to_string(),
        serde_json::Value::String(route_table_id.to_string()),
    );
    state.set_persisted_attribute(
        "subnet_id".to_string(),
        serde_json::Value::String(subnet_id.to_string()),
    );
    state
}

fn route_state(name: &str, route_table_id: &str) -> carina_state::state::ResourceState {
    let mut state =
        carina_state::state::ResourceState::new("ec2.Route", test_identity(name), "awscc");
    state.set_persisted_attribute(
        "route_table_id".to_string(),
        serde_json::Value::String(route_table_id.to_string()),
    );
    state
}

fn desired_association(name: &str, route_table_binding: &str, subnet_id: &str) -> Resource {
    let mut resource = Resource::with_provider(
        "awscc",
        "ec2.SubnetRouteTableAssociation",
        test_identity(name),
        None,
    );
    resource.set_attr(
        "route_table_id".to_string(),
        root_resource_ref(route_table_binding, "id"),
    );
    resource.set_attr(
        "subnet_id".to_string(),
        Value::Concrete(ConcreteValue::String(subnet_id.to_string().into())),
    );
    resource
}

fn desired_route(name: &str, route_table_binding: &str) -> Resource {
    use carina_core::resource::AccessPath;

    Resource::with_provider("awscc", "ec2.Route", test_identity(name), None).with_attribute(
        "route_table_id",
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::new(route_table_binding, "id").resolve_root_for_test(),
        }),
    )
}

#[test]
fn legacy_loop_detector_resolves_ref_only_ambiguity_through_state_view() {
    use carina_core::config_loader::load_configuration_with_config;
    use carina_state::state::{ResourceState, StateFile};

    let project = tempfile::tempdir().expect("create temporary project");
    std::fs::write(project.path().join("providers.crn"), "provider awscc {}\n")
        .expect("write provider fixture");
    std::fs::write(
        project.path().join("inputs.crn"),
        "let xs = ['only']\n\
         let private_rtb = awscc.ec2.RouteTable {}\n\
         let public_rtb = awscc.ec2.RouteTable {}\n",
    )
    .expect("write input fixture");
    std::fs::write(
        project.path().join("loop_private.crn"),
        "for _ in xs {\n\
           awscc.ec2.Route { route_table_id = private_rtb.id }\n\
         }\n",
    )
    .expect("write private loop fixture");
    std::fs::write(
        project.path().join("loop_public.crn"),
        "for _ in xs {\n\
           awscc.ec2.Route { route_table_id = public_rtb.id }\n\
         }\n",
    )
    .expect("write public loop fixture");

    let parsed = resolve_file_for_test(
        load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &SchemaRegistry::new(),
        )
        .expect("load multi-file fixture")
        .parsed
        .into_parsed(),
    );
    let providers = resolved_provider_configs_from_resolved(&parsed, &HashMap::new());
    let mut parsed = parsed
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("legacy-loop fixture has no parser placeholders");
    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let canonical = canonicalize_resources_with_schemas(&mut parsed.resources, ctx.schemas())
        .expect("fixture resources canonicalize");
    let errors =
        compute_anonymous_identifiers_with_ctx(&ctx, canonical, providers.as_provider_configs());
    assert!(errors.is_empty(), "fixture identities resolve: {errors:?}");
    let public_destination = parsed
        .resources
        .iter()
        .find(|resource| {
            resource.id.resource_type == "ec2.Route"
                && matches!(
                    resource.get_attr("route_table_id"),
                    Some(Value::Deferred(DeferredValue::ResourceRef { path }))
                        if path.binding() == "public_rtb"
                )
        })
        .and_then(|resource| resource.id.identity_str())
        .expect("public route has a resolved anonymous identity")
        .to_string();

    let mut state_file = StateFile::new();
    for (binding, route_table_id) in [("private_rtb", "rtb-private"), ("public_rtb", "rtb-public")]
    {
        let mut row = ResourceState::try_applied(
            "ec2.RouteTable",
            test_identity(binding),
            "awscc",
            route_table_id,
        )
        .expect("route-table provider id is non-empty")
        .with_attribute("id", serde_json::json!(route_table_id));
        row.binding = Some(absolute_binding(binding));
        state_file
            .upsert_resource(row)
            .expect("route-table state row is unique");
    }
    state_file
        .upsert_resource(
            ResourceState::try_applied(
                "ec2.Route",
                test_identity("_xs[0]"),
                "awscc",
                "legacy-route-id",
            )
            .expect("legacy route provider id is non-empty")
            .with_attribute("route_table_id", serde_json::json!("rtb-public")),
        )
        .expect("legacy route state row is unique");
    let claims = StateBlockClaims::empty();
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: &parsed.resources,
            data_sources: &parsed.data_sources,
        },
    );

    let moves =
        detect_legacy_loop_moves_with_ctx(&ctx, &parsed.resources, &state_view, &claims, &[]);

    assert_eq!(
        detected_move_identity_pairs(&moves),
        vec![("_xs[0]".to_string(), public_destination)],
        "the concrete dependency state must select the one ref-valued owner",
    );
}

#[tokio::test]
async fn prelude_multifile_plan_migrates_legacy_and_renames_named_orphan() {
    use carina_core::config_loader::load_configuration_with_config;
    use carina_state::state::{ResourceState, StateFile};

    let project = tempfile::tempdir().expect("create temporary project");
    std::fs::write(
        project.path().join("backend.crn"),
        "backend local { path = 'carina.state.json' }\n",
    )
    .expect("write backend fixture");
    std::fs::write(project.path().join("providers.crn"), "provider awscc {}\n")
        .expect("write provider fixture");
    std::fs::write(
        project.path().join("loop.crn"),
        "for _ in ['route'] {\n\
           awscc.ec2.Route { route_table_id = 'rtb-loop' }\n\
         }\n",
    )
    .expect("write loop fixture");
    std::fs::write(
        project.path().join("named.crn"),
        "let named = awscc.ec2.SubnetRouteTableAssociation {\n\
           route_table_id = 'rtb-named'\n\
           subnet_id = 'subnet-named'\n\
         }\n",
    )
    .expect("write named fixture");

    let loaded = load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .expect("load multi-file fixture");
    let parsed = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            carina_core::module_resolver::resolve_modules_with_providerless_config(
                loaded.parsed,
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                session,
                &SchemaRegistry::new(),
                carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("test fixture crosses module resolution")
        },
    );
    let provider_configs = resolved_provider_configs_from_resolved(&parsed, &HashMap::new());
    let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        provider_configs.as_provider_configs(),
    );

    let expanded = parsed
        .clone()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("prelude plan fixture has no parser placeholders");
    let mut resolved_resources = expanded.resources.clone(); // allow: direct — fixture test inspection
    let canonical =
        canonicalize_resources_with_schemas(&mut resolved_resources, wiring.context().schemas())
            .expect("fixture resources canonicalize");
    let identity_errors = compute_anonymous_identifiers_with_ctx(
        wiring.context(),
        canonical,
        provider_configs.as_provider_configs(),
    );
    assert!(
        identity_errors.is_empty(),
        "fixture identities must resolve: {identity_errors:?}"
    );
    let loop_destination = resolved_resources
        .iter()
        .find(|resource| resource.id.resource_type == "ec2.Route")
        .and_then(|resource| resource.id.identity_str())
        .expect("loop route has a resolved anonymous identity")
        .to_string();

    let mut persisted = StateFile::new();
    persisted
        .upsert_resource(
            ResourceState::try_applied(
                "ec2.Route",
                test_identity("_for0[0]"),
                "awscc",
                "loop-route-id",
            )
            .expect("legacy route provider id is non-empty")
            .with_attribute("route_table_id", serde_json::json!("rtb-loop")),
        )
        .expect("legacy route state row is unique");
    let named_orphan = "awscc_ec2_subnet_route_table_association_11111111";
    persisted
        .upsert_resource(
            ResourceState::try_applied(
                "ec2.SubnetRouteTableAssociation",
                test_identity(named_orphan),
                "awscc",
                "named-association-id",
            )
            .expect("association provider id is non-empty")
            .with_attribute("route_table_id", serde_json::json!("rtb-named"))
            .with_attribute("subnet_id", serde_json::json!("subnet-named")),
        )
        .expect("named orphan state row is unique");
    let state_path = project.path().join("carina.state.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&persisted).expect("serialize real state fixture"),
    )
    .expect("write real state fixture");
    let state_file = Some(
        carina_state::state::load_state(
            &std::fs::read_to_string(&state_path).expect("read real state fixture"),
        )
        .expect("decode real state fixture"),
    );

    let canonical_resources = canonical_pair_from_resolved(
        &parsed,
        parsed.resources.clone(), // allow: direct — plan-time reconciliation
        wiring.context().schemas(),
    );
    let mut validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);
    let identity_errors = validated
        .compute_anonymous_identifiers_for_fixture(provider_configs.as_provider_configs())
        .expect("prepare fixture identities before loading current rows");
    assert!(
        identity_errors.is_empty(),
        "fixture identities must resolve: {identity_errors:?}"
    );
    let planned = create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        &provider_configs,
        &carina_state::ObservedStateFile::for_test((state_file).clone()),
        false,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(std::collections::BTreeMap::new()),
        &StateBlockClaims::default(),
        &crate::test_support::empty_state_block_targets(),
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await
    .expect("build mixed automatic-move plan");
    let plan = &planned.resources().plan;
    let summary = plan.summary();
    assert_eq!(
        summary.create,
        0,
        "plan must not create: {:#?}",
        plan.effects()
    );
    assert_eq!(
        summary.delete,
        0,
        "plan must not delete: {:#?}",
        plan.effects()
    );
    assert_eq!(
        summary.update,
        0,
        "plan must not update: {:#?}",
        plan.effects()
    );
    assert_eq!(
        summary.replace,
        0,
        "plan must not replace: {:#?}",
        plan.effects()
    );
    let mut moves = plan
        .effects()
        .iter()
        .filter_map(|effect| match effect {
            Effect::Move(move_edge) => {
                let from = move_edge.from();
                let to = move_edge.to();
                Some((
                    from.identity_str().to_string(),
                    to.identity_str().to_string(),
                ))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    moves.sort();
    let mut expected = vec![
        ("_for0[0]".to_string(), loop_destination),
        (named_orphan.to_string(), "named".to_string()),
    ];
    expected.sort();
    assert_eq!(moves, expected, "plan must contain exactly the two moves");
    assert_eq!(summary.moved, 2);
}

#[tokio::test]
async fn late_multifile_plan_migrates_legacy_and_renames_named_orphan() {
    use carina_core::config_loader::load_configuration_with_config;
    use carina_core::parser::DeferredForTarget;
    use carina_state::state::{ResourceState, StateFile};

    let project = tempfile::tempdir().expect("create temporary project");
    std::fs::write(
        project.path().join("backend.crn"),
        "backend local { path = 'carina.state.json' }\n",
    )
    .expect("write backend fixture");
    std::fs::write(project.path().join("providers.crn"), "provider awscc {}\n")
        .expect("write provider fixture");
    std::fs::write(
        project.path().join("upstream.crn"),
        "let upstream = upstream_state { source = '../upstream' }\n",
    )
    .expect("write upstream fixture");
    std::fs::write(
        project.path().join("loops.crn"),
        "for _ in (upstream.routes) {\n\
           awscc.ec2.Route { route_table_id = 'rtb-loop' }\n\
         }\n\n\
         let named = for _ in (upstream.named) {\n\
           awscc.ec2.SubnetRouteTableAssociation {\n\
             route_table_id = 'rtb-named'\n\
             subnet_id = 'subnet-named'\n\
           }\n\
         }\n",
    )
    .expect("write deferred-loop fixture");

    let loaded = load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .expect("load multi-file fixture");
    let parsed = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            carina_core::module_resolver::resolve_modules_with_providerless_config(
                loaded.parsed,
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                session,
                &SchemaRegistry::new(),
                carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("test fixture crosses module resolution")
        },
    );
    assert_eq!(
        parsed.deferred_for_expressions().len(),
        2,
        "both resources must materialize after prelude detection",
    );
    let remote_bindings = HashMap::from([(
        "upstream".to_string(),
        HashMap::from([
            (
                "routes".to_string(),
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::String("route".into()),
                )])),
            ),
            (
                "named".to_string(),
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::String("named".into()),
                )])),
            ),
        ]),
    )]);
    let provider_configs = resolved_provider_configs_from_resolved(&parsed, &remote_bindings);
    let expanded_remote_bindings = remote_bindings
        .iter()
        .map(|(binding, attributes)| {
            carina_core::resource::into_expanded_value_map::<HashMap<_, _>, _>(
                attributes.clone(),
                None,
            )
            .map(|attributes| (binding.clone(), attributes))
        })
        .collect::<Result<HashMap<_, _>, _>>()
        .expect("test remote bindings contain no parser placeholders");
    let expanded_remote_bindings =
        carina_core::upstream_exports::remote_bindings_for_test(expanded_remote_bindings);
    let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        provider_configs.as_provider_configs(),
    );
    let expanded = parsed
        .clone()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("late deferred-loop fixture has no parser placeholders");

    let anonymous_loop = expanded
        .deferred_for_expressions()
        .iter()
        .find(|deferred| matches!(deferred.target(), DeferredForTarget::Unbound { .. }))
        .expect("fixture has one unbound deferred loop");
    let mut loop_children = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            let mut file = carina_core::parser::ExpandedParsedFile::default();
            file.replace_deferred_for_expressions(
                carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                    anonymous_loop.clone(),
                ]),
            );
            file.expand_deferred_for_expressions(
                &carina_core::binding_index::IterableBindings::from_upstream_only(
                    expanded_remote_bindings.clone(),
                ),
                session,
            )
            .map(|()| file.resources)
        },
    )
    .expect("deferred route loop expands");
    let canonical =
        canonicalize_resources_with_schemas(&mut loop_children, wiring.context().schemas())
            .expect("expanded route canonicalizes");
    let identity_errors = compute_anonymous_identifiers_with_ctx(
        wiring.context(),
        canonical,
        provider_configs.as_provider_configs(),
    );
    assert!(
        identity_errors.is_empty(),
        "expanded route identity resolves: {identity_errors:?}"
    );
    let loop_destination = loop_children[0]
        .id
        .identity_str()
        .expect("expanded route has an anonymous identity")
        .to_string();

    let mut persisted = StateFile::new();
    persisted
        .upsert_resource(
            ResourceState::try_applied(
                "ec2.Route",
                test_identity("_for0[0]"),
                "awscc",
                "loop-route-id",
            )
            .expect("legacy route provider id is non-empty")
            .with_attribute("route_table_id", serde_json::json!("rtb-loop")),
        )
        .expect("legacy route state row is unique");
    let named_orphan = "awscc_ec2_subnet_route_table_association_11111111";
    persisted
        .upsert_resource(
            ResourceState::try_applied(
                "ec2.SubnetRouteTableAssociation",
                test_identity(named_orphan),
                "awscc",
                "named-association-id",
            )
            .expect("association provider id is non-empty")
            .with_attribute("route_table_id", serde_json::json!("rtb-named"))
            .with_attribute("subnet_id", serde_json::json!("subnet-named")),
        )
        .expect("named orphan state row is unique");
    let state_path = project.path().join("carina.state.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&persisted).expect("serialize real state fixture"),
    )
    .expect("write real state fixture");
    let state_file = Some(
        carina_state::state::load_state(
            &std::fs::read_to_string(&state_path).expect("read real state fixture"),
        )
        .expect("decode real state fixture"),
    );

    let canonical_resources = canonical_pair_from_resolved(
        &parsed,
        parsed.resources.clone(), // allow: direct — plan-time reconciliation
        wiring.context().schemas(),
    );
    let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);
    let planned = create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        &provider_configs,
        &carina_state::ObservedStateFile::for_test((state_file).clone()),
        false,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(expanded_remote_bindings.clone()),
        &StateBlockClaims::default(),
        &crate::test_support::empty_state_block_targets(),
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await
    .expect("build late mixed automatic-move plan");
    let plan = &planned.resources().plan;
    let summary = plan.summary();
    assert_eq!(
        summary.create,
        0,
        "plan must not create: {:#?}",
        plan.effects()
    );
    assert_eq!(
        summary.delete,
        0,
        "plan must not delete: {:#?}",
        plan.effects()
    );
    assert_eq!(
        summary.update,
        0,
        "plan must not update: {:#?}",
        plan.effects()
    );
    assert_eq!(
        summary.replace,
        0,
        "plan must not replace: {:#?}",
        plan.effects()
    );
    let mut moves = plan
        .effects()
        .iter()
        .filter_map(|effect| match effect {
            Effect::Move(move_edge) => {
                let from = move_edge.from();
                let to = move_edge.to();
                Some((
                    from.identity_str().to_string(),
                    to.identity_str().to_string(),
                ))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    moves.sort();
    let mut expected = vec![
        ("_for0[0]".to_string(), loop_destination),
        (named_orphan.to_string(), "named.named".to_string()),
    ];
    expected.sort();
    assert_eq!(
        moves, expected,
        "plan must contain exactly the two late moves"
    );
    assert_eq!(summary.moved, 2);
}

#[test]
fn projected_moved_binding_resolves_for_anonymous_to_named_detection() {
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let old_binding = "old_rtb";
    let projected_binding = "private_rtb";
    let anonymous_name = "awscc_ec2_route_11111111";
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(route_table_state(old_binding, "rtb-private"))
        .expect("insert moved route-table state");
    state_file
        .upsert_resource(route_state(anonymous_name, "rtb-private"))
        .expect("insert anonymous route state");

    let source = ResolvedResourceId::with_provider_identity(
        "awscc",
        "ec2.RouteTable",
        test_identity(old_binding),
        None,
    );
    let target = ResolvedResourceId::with_provider_identity(
        "awscc",
        "ec2.RouteTable",
        test_identity(projected_binding),
        None,
    );
    let claims = StateBlockClaims::new(
        [StateBlockAddress::new(
            "awscc",
            "ec2.RouteTable",
            old_binding,
        )]
        .into_iter()
        .collect(),
        [StateBlockAddress::new(
            "awscc",
            "ec2.RouteTable",
            projected_binding,
        )]
        .into_iter()
        .collect(),
    );
    let mut desired = desired_route("nat", projected_binding);
    desired.binding = Some(absolute_binding("nat"));
    let mut declared_target = Resource::from_id(target.as_inner().clone());
    declared_target.binding = Some(absolute_binding(projected_binding));
    let resources = vec![declared_target, desired];
    let candidates = resources
        .iter()
        .map(|resource| resource.id.clone())
        .collect();
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([(source, target)]),
        AnonymousIdentityDeclarations {
            managed: &resources,
            data_sources: &[],
        },
    );
    assert_eq!(
        state_view
            .entries_by_binding(&claims, projected_binding)
            .len(),
        1,
        "the declared target must supply the moved row's typed binding",
    );

    let detection = detect_anonymous_to_named_moves_with_ctx(
        &ctx,
        &resources,
        &candidates,
        &[],
        &state_view,
        &claims,
        &identifier::AnonymousToNamedClaimedOrigins::default(),
    )
    .expect("empty provider configuration is valid");
    let (moves, contests) = detection.into_parts();
    assert!(contests.is_empty());

    assert_eq!(
        detected_move_identity_pairs(&moves),
        vec![(anonymous_name.to_string(), "nat".to_string())],
        "a moved dependency row must resolve under its projected binding",
    );
}

#[test]
fn projected_removed_origin_is_hidden_from_type_candidates_and_binding_resolution() {
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let origin_binding = "old_rtb";
    let projected_binding = "private_rtb";
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(route_table_state(origin_binding, "rtb-private"))
        .expect("insert projected route-table state");

    let origin = ResolvedResourceId::with_provider_identity(
        "awscc",
        "ec2.RouteTable",
        test_identity(origin_binding),
        None,
    );
    let projected = ResolvedResourceId::with_provider_identity(
        "awscc",
        "ec2.RouteTable",
        test_identity(projected_binding),
        None,
    );
    let claims = StateBlockClaims::new(
        [StateBlockAddress::new(
            "awscc",
            "ec2.RouteTable",
            origin_binding,
        )]
        .into_iter()
        .collect(),
        HashSet::new(),
    );
    let mut declared_target = Resource::from_id(projected.as_inner().clone());
    declared_target.binding = Some(absolute_binding(projected_binding));
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([(origin, projected)]),
        AnonymousIdentityDeclarations {
            managed: &[declared_target],
            data_sources: &[],
        },
    );
    assert_eq!(
        state_view
            .entries_by_binding(&StateBlockClaims::default(), projected_binding)
            .len(),
        1,
        "the projected row must be indexed before removal claims hide it",
    );

    assert!(
        state_view
            .entries_by_type(&claims, "awscc", "ec2.RouteTable")
            .candidates()
            .next()
            .is_none(),
        "a projected row claimed by removed.from must not be a type candidate",
    );
    assert!(
        state_view
            .entries_by_binding(&claims, projected_binding)
            .is_empty(),
        "the same removed row must not resolve a projected binding",
    );
}

#[test]
fn claimed_dependency_binding_is_hidden_from_anonymous_reconciliation() {
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let binding = "old_rtb";
    let anonymous_name = "awscc_ec2_route_11111111";
    let desired_name = "awscc_ec2_route_aaaaaaaa";
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(route_table_state(binding, "rtb-private"))
        .expect("insert claimed route-table state");
    state_file
        .upsert_resource(route_state(anonymous_name, "rtb-private"))
        .expect("insert anonymous route state");
    let claims = StateBlockClaims::new(
        [StateBlockAddress::new("awscc", "ec2.RouteTable", binding)]
            .into_iter()
            .collect(),
        HashSet::new(),
    );
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: &[],
            data_sources: &[],
        },
    );

    let moves = reconcile_anonymous_identifiers_with_ctx(
        &ctx,
        &[desired_route(desired_name, binding)],
        &[],
        &state_view,
        &claims,
    );

    assert!(
        moves.is_empty(),
        "a claimed-from dependency row must not resolve under its persisted binding: {moves:#?}",
    );
}

#[test]
fn resource_move_invariants_anonymous_match_uses_state_row_routing() {
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let old_name = "ec2_subnet_route_table_association_11111111";
    let new_name = "ec2_subnet_route_table_association_aaaaaaaa";
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(route_table_state("private_rtb", "rtb-private"))
        .expect("test state setup must be valid");
    let mut prior = association_state(old_name, "rtb-private", "subnet-a");
    prior = prior.with_provider_instance_for_test(Some("persisted-route".to_string()));
    state_file
        .upsert_resource(prior)
        .expect("test state setup must be valid");

    let mut desired = desired_association(new_name, "private_rtb", "subnet-a");
    desired.id.provider_instance = Some("desired-route".to_string());
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: std::slice::from_ref(&desired),
            data_sources: &[],
        },
    );
    let moves = reconcile_anonymous_identifiers_with_ctx(
        &ctx,
        &[desired],
        &[],
        &state_view,
        &StateBlockClaims::empty(),
    );

    assert!(
        moves.is_empty(),
        "another provider instance is not a move candidate"
    );
}

#[test]
fn resource_move_invariants_named_match_uses_state_row_routing() {
    use carina_state::state::{ResourceState, StateFile};

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let old_name = "awscc_s3_bucket_11111111";
    let mut prior = ResourceState::new("s3.Bucket", test_identity(old_name), "awscc");
    prior = prior.with_provider_instance_for_test(Some("persisted-route".to_string()));
    prior.set_persisted_attribute("bucket_name", serde_json::json!("logs"));
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(prior)
        .expect("test state setup must be valid");
    let desired = Resource::with_provider(
        "awscc",
        "s3.Bucket",
        test_identity("logs"),
        Some("desired-route".to_string()),
    )
    .with_absolute_binding(absolute_binding("logs"))
    .with_attribute(
        "bucket_name",
        Value::Concrete(ConcreteValue::String("logs".into())),
    );

    let resources = vec![desired];
    let candidates = resources
        .iter()
        .map(|resource| resource.id.clone())
        .collect();
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: &resources,
            data_sources: &[],
        },
    );
    let detection = detect_anonymous_to_named_moves_with_ctx(
        &ctx,
        &resources,
        &candidates,
        &[],
        &state_view,
        &StateBlockClaims::empty(),
        &identifier::AnonymousToNamedClaimedOrigins::default(),
    )
    .expect("empty provider configuration is valid for this create-only match");
    let (moves, contests) = detection.into_parts();
    assert!(contests.is_empty());

    assert!(
        moves.is_empty(),
        "another provider instance is not a move candidate"
    );
}

#[test]
fn resource_move_invariants_projected_attribute_less_row_is_not_a_candidate() {
    use carina_state::state::{ResourceState, StateFile};

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let source = bucket_id("awscc_s3_bucket_11111111");
    let target = bucket_id("awscc_s3_bucket_aaaaaaaa");
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(ResourceState::new(
            "s3.Bucket",
            source.identity().clone(),
            "awscc",
        ))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(ResourceState::new(
            "s3.Bucket",
            test_identity("awscc_s3_bucket_22222222"),
            "awscc",
        ))
        .expect("test state setup must be valid");

    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([(source, target.clone())]),
        AnonymousIdentityDeclarations {
            managed: &[],
            data_sources: &[],
        },
    );
    assert!(
        state_view
            .entries_by_type(&StateBlockClaims::empty(), "awscc", "s3.Bucket")
            .candidates()
            .next()
            .is_none(),
        "a projected row without persisted attributes is existence-only"
    );

    let desired = bucket_resource(target.identity_str());
    let moves = reconcile_anonymous_identifiers_with_ctx(
        &ctx,
        &[desired],
        &[],
        &state_view,
        &StateBlockClaims::empty(),
    );
    assert!(
        moves.is_empty(),
        "the projected target must still satisfy the exact-address existence check"
    );
}

#[test]
fn resource_move_invariants_unprojected_in_flight_target_blocks_orphan_match() {
    use carina_core::provider::Sent;
    use carina_state::state::{ResourceState, StateFile};

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let old_name = "ec2_subnet_route_table_association_11111111";
    let target_name = "ec2_subnet_route_table_association_aaaaaaaa";
    let desired = desired_association(target_name, "private_rtb", "subnet-a");
    let persisted_target = Resource::with_provider(
        "awscc",
        "ec2.SubnetRouteTableAssociation",
        test_identity(target_name),
        None,
    )
    .with_attribute(
        "route_table_id",
        Value::Concrete(ConcreteValue::String("rtb-private".into())),
    )
    .with_attribute(
        "subnet_id",
        Value::Concrete(ConcreteValue::String("subnet-a".into())),
    );
    let resolved_persisted_target = resolved(persisted_target);
    let pending = crate::fixture_in_flight_create(
        &desired.id,
        "opaque-token",
        None,
        Sent::AllRequestAttributes,
    );
    let in_flight = ResourceState::from_in_flight(
        carina_state::CreateRowResources::new([&resolved_persisted_target])
            .in_flight(&pending)
            .unwrap(),
        None,
        carina_state::StateFile::new()
            .dependency_target_rows(&carina_core::schema::SchemaRegistry::new()),
        None,
        None,
        &carina_core::executor::CarriedMetadata::unchanged_for_test(),
        &carina_core::differ::exact_comparison_context_for_tests(),
    )
    .expect("in-flight fixture must encode");
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(route_table_state("private_rtb", "rtb-private"))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(association_state(old_name, "rtb-private", "subnet-a"))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(in_flight)
        .expect("test state setup must be valid");

    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: std::slice::from_ref(&desired),
            data_sources: &[],
        },
    );
    let moves = reconcile_anonymous_identifiers_with_ctx(
        &ctx,
        &[desired],
        &[],
        &state_view,
        &StateBlockClaims::empty(),
    );

    assert!(
        moves.is_empty(),
        "the existing in-flight target address must prevent rebinding an orphan onto it"
    );
}

#[test]
fn resource_move_invariants_projected_state_read_preserves_dependency_bindings() {
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let old_name = "ec2_subnet_route_table_association_11111111";
    let new_name = "ec2_subnet_route_table_association_aaaaaaaa";
    let mut prior = association_state(old_name, "rtb-private", "subnet-a");
    let route_table_id =
        ResolvedResourceId::with_provider_identity("awscc", "ec2.RouteTable", "private_rtb", None);
    prior.dependency_bindings = crate::test_support::persisted([route_table_id.clone()]);
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(route_table_state("private_rtb", "rtb-private"))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(prior)
        .expect("test state setup must be valid");
    let desired = desired_association(new_name, "private_rtb", "subnet-a");
    let resources = vec![desired];
    let state = Some(loaded_state_for_test(&state_file));
    let mut parsed = carina_core::parser::ExpandedInferredFile::default();
    parsed.resources = resources;
    let comparison_provider = comparison_provider_for_resources(ctx.schemas(), &parsed.resources);
    let detected = DeferredForExpansionPrelude::new_for_test(&parsed, &state, ctx.schemas())
        .expect("build expansion prelude")
        .detect_moves(
            &ctx,
            &comparison_provider,
            &[],
            &[],
            &StateBlockClaims::empty(),
        )
        .expect("the automatic move projection must resolve");
    let (loaded_id, loaded) = detected.build_current(&parsed.resources[0].id);
    let saved = detected.saved_dependency_bindings();

    assert_eq!(loaded_id.identity_str(), Some(old_name));
    assert_eq!(loaded.id().identity_str(), Some(old_name));
    assert_eq!(
        saved.get(&parsed.resources[0].id),
        Some(&crate::test_support::persisted([route_table_id])),
        "phase-1 metadata lookup must read the moved source row"
    );
}

#[test]
fn detect_moves_prefers_exact_legacy_before_heuristic() {
    use carina_state::state::{ResourceState, StateFile};

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let parsed = parse(
        "for subnet in ['subnet-a'] {\n\
           awscc.ec2.SubnetRouteTableAssociation {\n\
             route_table_id = 'rtb-private'\n\
             subnet_id = subnet\n\
           }\n\
         }\n",
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("legacy-loop fixture parses");
    let mut parsed = resolve_file_for_test(parsed);
    let canonical = carina_core::value::canonicalize_resources_with_schemas(
        &mut parsed.resources,
        ctx.schemas(),
    )
    .expect("fixture canonicalizes");
    assert!(compute_anonymous_identifiers_with_ctx(&ctx, canonical, &[]).is_empty());
    let destination = parsed.resources[0]
        .id
        .identity_str()
        .expect("anonymous destination assigned")
        .to_string();
    let parsed = parsed
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("legacy-loop fixture has no leftover parser placeholders");

    let exact_legacy = ResourceState::try_applied(
        "ec2.SubnetRouteTableAssociation",
        test_identity("_for0[0]"),
        "awscc",
        "exact-provider-id",
    )
    .expect("non-empty provider id");
    let heuristic_name = "awscc_ec2_subnet_route_table_association_11111111";
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(exact_legacy)
        .expect("exact legacy state row");
    state_file
        .upsert_resource(association_state(heuristic_name, "rtb-private", "subnet-a"))
        .expect("heuristic candidate state row");
    let state = Some(loaded_state_for_test(&state_file));
    let comparison_provider = comparison_provider_for_resources(ctx.schemas(), &parsed.resources);

    let detected = DeferredForExpansionPrelude::new_for_test(&parsed, &state, ctx.schemas())
        .expect("build expansion prelude")
        .detect_moves(
            &ctx,
            &comparison_provider,
            &[],
            &[],
            &StateBlockClaims::empty(),
        )
        .expect("automatic move detection succeeds");

    assert_eq!(
        detected_move_identity_pairs(&detected.automatic_moves.moves),
        vec![("_for0[0]".to_string(), destination)],
        "the exact attr-less legacy row must be projected before the heuristic can consume its destination",
    );
}

fn assert_claimed_association_stays_orphaned_after_reconcile() {
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let old_name = "ec2_subnet_route_table_association_11111111";
    let desired_name = "ec2_subnet_route_table_association_aaaaaaaa";
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(route_table_state("private_rtb", "rtb-private"))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(association_state(old_name, "rtb-private", "subnet-a"))
        .expect("test state setup must be valid");
    let resources = vec![desired_association(desired_name, "private_rtb", "subnet-a")];
    let state_blocks: Vec<carina_core::parser::ExpandedStateBlock> = vec![StateBlock::Removed {
        from: StateBlockAddress::new("awscc", "ec2.SubnetRouteTableAssociation", old_name),
    }];
    let claims =
        resolve_state_block_claims(&state_blocks, &Some(state_file.clone()), &resources, &[]);
    assert!(
        claims
            .screen_entries(
                "awscc",
                "ec2.SubnetRouteTableAssociation",
                [old_name],
                |name| name,
            )
            .candidates()
            .next()
            .is_none(),
        "effective removed block must claim its state entry"
    );

    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: &resources,
            data_sources: &[],
        },
    );
    let moves =
        reconcile_anonymous_identifiers_with_ctx(&ctx, &resources, &[], &state_view, &claims);

    assert!(moves.is_empty());
    assert_eq!(
        resources[0].id.identity_str().expect("resolved identity"),
        desired_name,
        "claimed state entry must not be rebound to the desired resource"
    );
    assert!(
        state_file
            .find_resource("awscc", "ec2.SubnetRouteTableAssociation", old_name)
            .is_some(),
        "claimed state entry must survive under its old name for the orphan path"
    );
}

#[test]
fn claimed_state_entry_is_excluded_from_automatic_move_detection() {
    assert_claimed_association_stays_orphaned_after_reconcile();
}

#[test]
fn destroy_and_state_refresh_identity_preparation_preserve_anonymous_addresses() {
    use carina_core::schema::ValidatedResourceSchema;
    use carina_state::state::StateFile;

    let old_name = "ec2_subnet_route_table_association_11111111";
    let fresh_name = "ec2_subnet_route_table_association_aaaaaaaa";
    let desired = || {
        Resource::with_provider(
            "awscc",
            "ec2.SubnetRouteTableAssociation",
            test_identity(fresh_name),
            None,
        )
        .with_attribute(
            "route_table_id",
            Value::Concrete(ConcreteValue::String("rtb-private".into())),
        )
        .with_attribute(
            "subnet_id",
            Value::Concrete(ConcreteValue::String("subnet-a".into())),
        )
    };
    let state = || {
        let mut state = StateFile::new();
        state
            .upsert_resource(association_state(old_name, "rtb-private", "subnet-a"))
            .expect("test state setup must be valid");
        Some(state)
    };
    let config = || {
        let mut parsed = ExpandedInferredFile::default();
        parsed.resources = vec![desired()];
        ValidatedConfig::from_factories_with_additional_schemas_for_test::<
            carina_core::resource::NoPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
        >(
            &crate::test_support::TestCommandRuntime::new(),
            parsed,
            vec![Box::new(AssociationCreateOnlyFactory)],
            &[],
            Vec::<(String, ValidatedResourceSchema)>::new(),
        )
    };

    let mut destroy_config = config();
    let destroy_state = state();
    destroy_config
        .reconcile_for_destroy(&destroy_state)
        .unwrap();
    assert!(
        destroy_state
            .as_ref()
            .and_then(|state| {
                state.find_resource("awscc", "ec2.SubnetRouteTableAssociation", old_name)
            })
            .is_some(),
        "destroy must leave the persisted row at its old address for orphan deletion"
    );
    assert_eq!(
        destroy_config.evaluated_resources_for_test().resources[0]
            .id
            .identity_str(),
        Some(fresh_name)
    );

    let mut refresh_config = config();
    let refresh_state = state();
    refresh_config
        .reconcile_for_state_refresh(&refresh_state)
        .unwrap();
    assert!(
        refresh_state
            .as_ref()
            .and_then(|state| {
                state.find_resource("awscc", "ec2.SubnetRouteTableAssociation", old_name)
            })
            .is_some(),
        "state refresh must keep the persisted row at its old address"
    );
    assert_eq!(
        refresh_config.evaluated_resources_for_test().resources[0]
            .id
            .identity_str(),
        Some(fresh_name)
    );
}

#[test]
fn reconcile_anonymous_identifiers_with_ctx_resolves_deferred_create_only_from_state_bindings() {
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(route_table_state("private_rtb", "rtb-private"))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(route_table_state("public_rtb", "rtb-public"))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(association_state(
            "ec2_subnet_route_table_association_11111111",
            "rtb-private",
            "subnet-a",
        ))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(association_state(
            "ec2_subnet_route_table_association_22222222",
            "rtb-public",
            "subnet-a",
        ))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(association_state(
            "ec2_subnet_route_table_association_33333333",
            "rtb-private",
            "subnet-c",
        ))
        .expect("test state setup must be valid");

    let resources = vec![
        desired_association(
            "ec2_subnet_route_table_association_aaaaaaaa",
            "private_rtb",
            "subnet-a",
        ),
        desired_association(
            "ec2_subnet_route_table_association_bbbbbbbb",
            "public_rtb",
            "subnet-a",
        ),
        desired_association(
            "ec2_subnet_route_table_association_cccccccc",
            "private_rtb",
            "subnet-c",
        ),
    ];

    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: &resources,
            data_sources: &[],
        },
    );
    let moves = reconcile_anonymous_identifiers_with_ctx(
        &ctx,
        &resources,
        &[],
        &state_view,
        &carina_core::identifier::StateBlockClaims::empty(),
    );

    let names: Vec<_> = resources
        .iter()
        .map(|resource| resource.id.identity_str().expect("resolved identity"))
        .collect();
    assert_eq!(
        names,
        vec![
            "ec2_subnet_route_table_association_aaaaaaaa",
            "ec2_subnet_route_table_association_bbbbbbbb",
            "ec2_subnet_route_table_association_cccccccc",
        ],
        "desired anonymous associations must retain their freshly computed identities",
    );
    assert_eq!(
        detected_move_identity_pairs(&moves),
        vec![
            (
                "ec2_subnet_route_table_association_11111111".to_string(),
                "ec2_subnet_route_table_association_aaaaaaaa".to_string(),
            ),
            (
                "ec2_subnet_route_table_association_22222222".to_string(),
                "ec2_subnet_route_table_association_bbbbbbbb".to_string(),
            ),
            (
                "ec2_subnet_route_table_association_33333333".to_string(),
                "ec2_subnet_route_table_association_cccccccc".to_string(),
            ),
        ],
        "resolved create-only values must produce state-row moves",
    );
}

#[test]
fn reconcile_anonymous_identifiers_reserves_same_type_data_source_binding() {
    use carina_core::resource::DataSource;

    use carina_state::state::{ResourceState, StateFile};

    let managed_schema = PatternResourceSchema::new("s3.Bucket")
        .attribute(
            PatternAttributeSchema::optional("bucket", PatternAttributeType::string())
                .create_only()
                .build(),
        )
        .validate()
        .expect("managed fixture schema must be valid");
    let data_source_schema = PatternResourceSchema::new("s3.Bucket")
        .attribute(
            PatternAttributeSchema::optional("bucket", PatternAttributeType::string()).build(),
        )
        .as_data_source()
        .validate()
        .expect("data-source fixture schema must be valid");
    let ctx = WiringContext::new_for_test_with_additional_schemas::<
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
    >(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
        [
            ("aws".to_string(), managed_schema),
            ("aws".to_string(), data_source_schema),
        ],
    );

    let mut state_file = StateFile::new();
    let mut prior = ResourceState::new("s3.Bucket", test_identity("logs"), "aws");
    prior.set_persisted_attribute("bucket", serde_json::json!("x"));
    state_file
        .upsert_resource(prior)
        .expect("test state setup must be valid");

    let managed = vec![
        Resource::with_provider(
            "aws",
            "s3.Bucket",
            test_identity("aws_s3_bucket_aaaaaaaa"),
            None,
        )
        .with_attribute("bucket", Value::Concrete(ConcreteValue::String("x".into()))),
    ];
    let mut data_source =
        DataSource::with_provider("aws", "s3.Bucket", test_identity("logs"), None)
            .with_attribute("bucket", Value::Concrete(ConcreteValue::String("x".into())));
    data_source.binding = Some(absolute_binding("logs"));
    let data_sources = vec![data_source];

    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: &managed,
            data_sources: &data_sources,
        },
    );
    let moves = reconcile_anonymous_identifiers_with_ctx(
        &ctx,
        &managed,
        &data_sources,
        &state_view,
        &StateBlockClaims::empty(),
    );

    assert!(moves.is_empty());
    assert_ne!(
        managed[0].id, data_sources[0].id,
        "anonymous managed resource must not adopt a data-source binding's ResourceId",
    );
}

#[test]
fn test_stale_moved_block_releases_claims() {
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(route_table_state("private_rtb", "rtb-private"))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(association_state(
            "ec2_subnet_route_table_association_11111111",
            "rtb-private",
            "subnet-a",
        ))
        .expect("test state setup must be valid");

    let resources = vec![desired_association(
        "ec2_subnet_route_table_association_aaaaaaaa",
        "private_rtb",
        "subnet-a",
    )];
    let state_blocks: Vec<carina_core::parser::ExpandedStateBlock> = vec![StateBlock::Moved {
        addresses: MovedAddresses::for_test(
            "awscc",
            "ec2.SubnetRouteTableAssociation",
            "does_not_exist",
            "ec2_subnet_route_table_association_aaaaaaaa",
        ),
    }];
    let claims =
        resolve_state_block_claims(&state_blocks, &Some(state_file.clone()), &resources, &[]);

    assert!(
        !claims.claims_to(&resources[0].id),
        "ineffective moved block must not pin its to address"
    );
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: &resources,
            data_sources: &[],
        },
    );
    let moves =
        reconcile_anonymous_identifiers_with_ctx(&ctx, &resources, &[], &state_view, &claims);

    assert_eq!(
        resources[0].id.identity_str().expect("resolved identity"),
        "ec2_subnet_route_table_association_aaaaaaaa",
        "reconciliation must not rewrite the desired identity"
    );
    assert_eq!(
        detected_move_identity_pairs(&moves),
        vec![(
            "ec2_subnet_route_table_association_11111111".to_string(),
            "ec2_subnet_route_table_association_aaaaaaaa".to_string(),
        )],
        "stale moved block must release claims so meaning-based matching can move the row"
    );
}

#[test]
fn moved_blocks_are_honored_before_heuristic_reconciliation_for_five_renames() {
    let color_mode = crate::output_style::ColorMode::Plain;
    use carina_core::resource::ResourceId;
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let mut state_file = StateFile::new();
    let mut resources = Vec::new();
    let mut state_blocks = Vec::new();
    let mut current_states = HashMap::new();
    let mut old_names = Vec::new();
    let mut desired_names = Vec::new();

    for idx in 0..5 {
        let binding = format!("rtb_{idx}");
        let route_table_id = format!("rtb-{idx}");
        let subnet_id = format!("subnet-{idx}");
        let old_name = format!("ec2_subnet_route_table_association_old_{idx:08x}");
        let desired_name = format!("ec2_subnet_route_table_association_new_{idx:08x}");

        state_file
            .upsert_resource(route_table_state(&binding, &route_table_id))
            .expect("test state setup must be valid");
        state_file
            .upsert_resource(association_state(&old_name, &route_table_id, &subnet_id))
            .expect("test state setup must be valid");
        resources.push(desired_association(&desired_name, &binding, &subnet_id));
        state_blocks.push(StateBlock::Moved {
            addresses: MovedAddresses::for_test(
                "awscc",
                "ec2.SubnetRouteTableAssociation",
                test_identity(old_name.clone()),
                test_identity(desired_name.clone()),
            ),
        });

        let old_id = ResourceId::with_provider_identity(
            "awscc",
            "ec2.SubnetRouteTableAssociation",
            test_identity(old_name.clone()),
            None,
        );
        current_states.insert(old_id.clone(), Current::absent(old_id));
        old_names.push(old_name);
        desired_names.push(desired_name);
    }

    let claims =
        resolve_state_block_claims(&state_blocks, &Some(state_file.clone()), &resources, &[]);
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: &resources,
            data_sources: &[],
        },
    );
    let moves =
        reconcile_anonymous_identifiers_with_ctx(&ctx, &resources, &[], &state_view, &claims);
    assert!(moves.is_empty());
    assert_eq!(
        resources
            .iter()
            .map(|resource| resource
                .id
                .identity_str()
                .expect("resolved identity")
                .to_string())
            .collect::<Vec<_>>(),
        desired_names,
        "heuristics must not re-key desired resources whose names are moved.to claims"
    );

    let moved_pairs = materialize_moved_states(
        color_mode,
        &mut current_states,
        &mut Orphans::new(),
        &mut HashMap::new(),
        &mut crate::empty_lifted_saved_attrs(),
        &state_blocks,
        &Some(state_file.clone()),
    )
    .expect("fixture move routes must agree with current state");
    assert_eq!(moved_pairs.len(), 5);
    for (idx, edge) in moved_pairs.iter().enumerate() {
        let (from, to) = (edge.from(), edge.to());
        assert_eq!(from.identity_str(), old_names[idx]);
        assert_eq!(to.identity_str(), desired_names[idx]);
    }
    for name in old_names {
        let id = ResourceId::with_provider_identity(
            "awscc",
            "ec2.SubnetRouteTableAssociation",
            test_identity(name),
            None,
        );
        assert!(
            !current_states.contains_key(&id),
            "old state key must be removed after materialized move"
        );
    }
    for name in desired_names {
        let id = ResourceId::with_provider_identity(
            "awscc",
            "ec2.SubnetRouteTableAssociation",
            test_identity(name),
            None,
        );
        assert!(
            current_states.contains_key(&id),
            "desired state key must exist after materialized move"
        );
    }
}

#[tokio::test]
async fn anonymous_cascade_child_create_uses_unresolved_source_after_state_identity_reconcile() {
    use carina_core::binding_index::ResolvedBindings;
    use carina_core::effect::Effect;
    use carina_core::parser::ProviderContext;
    use carina_state::state::{ResourceState, StateFile};

    fn string(value: &str) -> Value {
        Value::Concrete(ConcreteValue::String(value.to_string().into()))
    }

    fn compute_initial_anonymous_ids(
        ctx: &WiringContext,
        parsed: &mut carina_core::parser::ModuleResolvedParsedFile,
    ) {
        let canonical =
            canonicalize_resources_with_schemas(&mut parsed.resources, ctx.schemas()).unwrap();
        let errors = compute_anonymous_identifiers_with_ctx(ctx, canonical, &parsed.providers);
        assert!(errors.is_empty(), "anonymous id setup failed: {errors:?}");
    }

    fn concrete_subnet_identity(
        ctx: &WiringContext,
        providers: &[carina_core::parser::ExpandedProviderConfig],
    ) -> String {
        let mut resources = vec![
            Resource::pending_with_provider("awscc", "ec2.Subnet", None)
                .with_attribute("vpc_id", string("vpc-old"))
                .with_attribute("cidr_block", string("10.220.1.0/24"))
                .with_attribute("availability_zone", string("ap-northeast-1c")),
        ];
        let canonical = canonicalize_resources_with_schemas(&mut resources, ctx.schemas()).unwrap();
        let errors = compute_anonymous_identifiers_with_ctx(ctx, canonical, providers);
        assert!(errors.is_empty(), "state id setup failed: {errors:?}");
        resources[0]
            .id
            .identity_str()
            .expect("resolved identity")
            .to_string()
    }

    let source = r#"
        provider awscc {
        }

        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.221.0.0/16"
            directives {
                create_before_destroy = true
            }
        }

        awscc.ec2.Subnet {
            vpc_id = vpc.vpc_id
            cidr_block = "10.221.1.0/24"
            availability_zone = "ap-northeast-1c"
        }
    "#;

    let wiring = ValidatedWiring::from_factories_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(CascadeAwsccFactory)],
        &[],
    );
    let ctx = wiring.context();
    let mut parsed = resolve_file_for_test(
        parse(
            source,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse fixture"),
    );
    let mut unresolved_parsed = parsed.clone();
    compute_initial_anonymous_ids(ctx, &mut parsed);
    compute_initial_anonymous_ids(ctx, &mut unresolved_parsed);

    let unresolved_subnet_key_before_plan = unresolved_parsed
        .resources
        .iter()
        .find(|resource| resource.id.resource_type == "ec2.Subnet")
        .expect("anonymous subnet should parse")
        .id
        .clone();
    let expanded_provider_configs = parsed
        .clone()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("cascade fixture has no leftover parser placeholders")
        .providers;
    let state_subnet_identity = concrete_subnet_identity(ctx, &expanded_provider_configs);

    let mut vpc_state = ResourceState::try_applied("ec2.Vpc", "vpc", "awscc", "vpc-old")
        .expect("fixture identifier is non-empty")
        .with_attribute("cidr_block", serde_json::json!("10.220.0.0/16"))
        .with_attribute("vpc_id", serde_json::json!("vpc-old"));
    vpc_state.binding = Some(absolute_binding("vpc"));

    let mut subnet_state = ResourceState::try_applied(
        "ec2.Subnet",
        test_identity(&state_subnet_identity),
        "awscc",
        "subnet-old",
    )
    .expect("fixture identifier is non-empty")
    .with_attribute("vpc_id", serde_json::json!("vpc-old"))
    .with_attribute("cidr_block", serde_json::json!("10.220.1.0/24"))
    .with_attribute("availability_zone", serde_json::json!("ap-northeast-1c"));
    subnet_state.dependency_bindings =
        crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
            "awscc", "ec2.Vpc", "vpc", None,
        )]);

    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(vpc_state)
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(subnet_state)
        .expect("test state setup must be valid");

    let provider_configs = resolved_provider_configs_from_resolved(&parsed, &HashMap::new());
    let canonical_resources = canonical_pair_from_resolved(
        &parsed,
        unresolved_parsed.resources.clone(), // allow: direct — plan-time reconciliation
        ctx.schemas(),
    );
    let validated = ValidatedConfig::from_wiring_ref_for_test(&wiring, canonical_resources);
    let plan_ctx = create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        &provider_configs,
        &carina_state::ObservedStateFile::for_test(Some(state_file.clone())),
        false,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(std::collections::BTreeMap::new()),
        &StateBlockClaims::empty(),
        &crate::test_support::empty_state_block_targets(),
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await
    .expect("plan should build");
    let plan_ctx = plan_ctx.into_context_for_test();

    let subnet_create = plan_ctx
        .plan
        .effects()
        .iter()
        .find_map(|effect| match effect {
            Effect::Create(resource) if resource.id.resource_type == "ec2.Subnet" => {
                Some(resource.id.clone())
            }
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "plan should contain anonymous subnet replacement create; summary: {:?}; effects: {:?}; errors: {:?}",
                plan_ctx.plan.summary(),
                plan_ctx.plan.effects(),
                plan_ctx.plan.errors()
            )
        });
    let unresolved_keys: Vec<String> = plan_ctx
        .unresolved_resources
        .iter()
        .map(|resource| resource.as_resource().id.to_string())
        .collect();

    let unresolved_resources: HashMap<ResolvedResourceId, UnresolvedResource> = plan_ctx
        .unresolved_resources
        .iter()
        .map(|resource| {
            (
                ResolvedResourceId::new(resource.as_resource().id.clone()),
                resource.clone(),
            )
        })
        .collect();
    let sorted_resources: Vec<_> = plan_ctx
        .sorted_resources
        .iter()
        .map(|resource| resource.as_inner().clone())
        .collect();
    let plan_input_states = carina_core::resource::into_plan_input_current_map(
        plan_ctx.managed_current.clone(),
        ctx.schemas(),
        &sorted_resources,
    );
    let bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
        managed: &sorted_resources,
        compositions: &[],
        managed_current: &plan_input_states,
        data_source_values: &plan_ctx.data_source_values,
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    let executable_data_source_values = plan_ctx
        .data_source_values
        .clone()
        .into_executable()
        .expect("fixture plan must not contain blocked data sources");
    let provider = CascadeCreateProvider::default();
    let provider = std::sync::Arc::new(provider);
    let data_source_origins = plan_ctx
        .data_sources
        .iter()
        .cloned()
        .map(|source| source.into_value_snapshot())
        .collect::<Vec<_>>();
    let input = LiveExecutionInput {
        observation_state: std::sync::Arc::new(
            carina_core::value::ObservationState::empty_for_test(),
        ),
        provider_context: carina_core::parser::ProviderContext::clone(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
        ),
        plan: match &plan_ctx.plan {
            PlanOutcome::Planned(plan) => plan.checked(),
            PlanOutcome::Diagnostics(_) => panic!("expected checked plan"),
        },
        provider_check_inputs: ProviderCheckInputs::PlanNormalized {
            resource_origins: &unresolved_resources,
            data_source_origins: &data_source_origins,
        },
        compositions: &[],
        bindings,
        managed_current: plan_ctx.managed_current,
        data_source_values: executable_data_source_values,
        normalizer: &carina_core::provider::NoopNormalizer,
        provider_configs: &carina_core::test_utils::resolved_provider_configs(
            provider_configs.as_provider_configs(),
        ),
        factories: ctx.factories(),
        schemas: ctx.schemas(),
        parallelism: carina_core::executor::TEST_UNCAPPED,
        precompleted_success_count: 0,
        checkpoint_sink: carina_core::executor::ExecutionCheckpointSink::noop(),
    };
    let outcome = carina_core::executor::execute_live_plan_for_test(
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        input,
        &NoopExecutionObserver,
        carina_core::shutdown::ShutdownToken::running(),
    )
    .await;
    let result = match outcome {
        ExecutionOutcome::Completed(result) => carina_core::test_utils::execution_result(result),
        ExecutionOutcome::Cancelled(_) => panic!("test plan should not be cancelled"),
    };
    assert_eq!(result.failure_count(), 0);

    let create_calls = provider.create_calls();
    let subnet_call = create_calls
        .iter()
        .find(|(id, _)| id.contains(".ec2.Subnet."))
        .unwrap_or_else(|| panic!("subnet create missing from calls: {create_calls:?}"));
    carina_core::assert_differ_eq!(
        subnet_call.1.get("vpc_id"),
        Some(&string("vpc-new")),
        "anonymous subnet create must re-resolve vpc.vpc_id from the replacement VPC state. \
         unresolved key before plan: {unresolved_subnet_key_before_plan}; \
         state identity: {state_subnet_identity}; effect id: {subnet_create}; \
         unresolved map keys: {unresolved_keys:?}; calls: {create_calls:?}"
    );
}

#[tokio::test]
async fn moved_blocks_plan_level_fixture_emits_five_moves_only() {
    use carina_core::effect::Effect;
    use carina_core::parser::ProviderContext;
    use carina_state::state::{ResourceState, StateFile};

    // This plan-level fixture pins moved materialization and Move-effect
    // emission at the `create_plan_from_parsed_with_upstream_with_ctx` seam. The
    // claims-precedence ordering itself is covered by
    // `moved_blocks_are_honored_before_heuristic_reconciliation_for_five_renames`.
    let mut source = "provider awscc {}\n".to_string();
    let mut state_file = StateFile::new();
    for idx in 0..5 {
        let old_name = format!("old_assoc_{idx}");
        let desired_name = format!("desired_assoc_{idx}");
        let route_table_id = format!("rtb-{idx}");
        let subnet_id = format!("subnet-{idx}");

        source.push_str(&format!(
            r#"
let {desired_name} = awscc.ec2.SubnetRouteTableAssociation {{
    route_table_id = "{route_table_id}"
    subnet_id      = "{subnet_id}"
}}

moved {{
    from = awscc.ec2.SubnetRouteTableAssociation "{old_name}"
    to   = awscc.ec2.SubnetRouteTableAssociation "{desired_name}"
}}
"#
        ));

        state_file
            .upsert_resource(
                ResourceState::try_applied(
                    "ec2.SubnetRouteTableAssociation",
                    test_identity(old_name),
                    "awscc",
                    format!("assoc-{idx}"),
                )
                .expect("fixture identifier is non-empty")
                .with_attribute("route_table_id", serde_json::Value::String(route_table_id))
                .with_attribute("subnet_id", serde_json::Value::String(subnet_id)),
            )
            .expect("test state setup must be valid");
    }

    let parsed = parse(
        &source,
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("parse fixture");
    let expanded = parsed
        .clone()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("five-move fixture has no parser placeholders");
    let StateBlockResolution {
        claims: state_block_claims,
        targets: resolved_state_block_targets,
    } = resolve_state_blocks(
        &expanded.state_blocks,
        &Some(state_file.clone()),
        &expanded.resources,
        expanded.deferred_for_expressions(),
    );
    let tmp = tempfile::tempdir().expect("tempdir");
    let provider_configs = resolved_provider_configs(&parsed);
    let ctx = create_plan_from_parsed_with_upstream_for_test(
        &parsed,
        &provider_configs,
        &parsed.resources,
        &Some(state_file.clone()),
        false,
        &HashMap::new(),
        &state_block_claims,
        &resolved_state_block_targets,
        vec![Box::new(AssociationCreateOnlyFactory)],
        tmp.path(),
    )
    .await
    .expect("plan fixture");

    let summary = ctx.plan.summary();
    assert_eq!(summary.create, 0, "moved fixture must not add resources");
    assert_eq!(
        summary.delete, 0,
        "moved fixture must not destroy resources"
    );
    assert_eq!(
        summary.replace, 0,
        "moved fixture must not replace resources"
    );
    assert_eq!(summary.update, 0, "moved fixture must not update resources");
    assert_eq!(summary.moved, 5, "all five moved blocks must be honored");
    assert_eq!(ctx.plan.mutation_count(), 5);
    assert!(
        ctx.plan
            .effects()
            .iter()
            .all(|effect| matches!(effect, Effect::Move(_))),
        "plan must contain only Move effects, got {:?}",
        ctx.plan.effects()
    );
}

/// Regression test for carina#1683: data source input attributes that
/// reference another resource must be resolved against current state
/// *before* being passed to `read_data_source_with_retry`. Without
/// resolution the provider receives a debug-formatted `ResourceRef`
/// string and ships it to the remote API as a literal.
#[test]
fn resolve_data_source_refs_replaces_resource_ref_with_concrete_value() {
    use carina_core::resource::DataSource;

    let identity_store_id = "d-9067c29a4b";

    // Managed resource with a binding — phase 1 would have refreshed it.
    let mut sso = Resource::with_provider("awscc", "sso.Instance", "carina-rs", None);
    sso.binding = Some(absolute_binding("sso"));

    // Data source referencing `sso.identity_store_id`. carina#3181:
    // data sources are a distinct typestate.
    let mut mizzy: DataSource =
        DataSource::with_provider("aws", "identitystore.user", "mizzy", None);
    mizzy.attributes.insert(
        "identity_store_id".to_string(),
        root_resource_ref("sso", "identity_store_id"),
    );
    mizzy.attributes.insert(
        "user_name".to_string(),
        Value::Concrete(ConcreteValue::String("gosukenator@gmail.com".into())),
    );

    // Managed current state after phase 1: sso has been refreshed and its
    // state carries the concrete identity_store_id.
    let mut current_states: HashMap<ResourceId, State> = HashMap::new();
    let sso_state = State::<carina_core::resource::NoPlaceholder>::existing(
        sso.id.clone(),
        HashMap::from([(
            "identity_store_id".to_string(),
            Value::Concrete(ConcreteValue::String(identity_store_id.into())),
        )]),
    );
    current_states.insert(sso.id.clone(), sso_state);

    let empty_registry = carina_core::schema::SchemaRegistry::new();
    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_data_source_refs_for_refresh(
                &[sso],
                &[mizzy],
                DataSourceRefreshContext {
                    graph_metadata: &Default::default(),
                    compositions: &[],
                    managed_current: ManagedCurrentView::base(&crate::managed_current_from_states(
                        current_states.clone(),
                    )),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    schemas: &empty_registry,
                    wait_aliases: &[],
                    session,
                },
            )
        },
    )
    .expect("resolution should succeed");

    assert_eq!(resolved.len(), 1, "only the data source should be returned");
    let DataSourceRefreshResolution::Resolved(resolved_mizzy) = &resolved[0] else {
        panic!("current-state-backed data source must be refreshable: {resolved:?}");
    };
    carina_core::assert_differ_eq!(
        resolved_mizzy.get_attr("identity_store_id"),
        Some(&Value::Concrete(ConcreteValue::String(
            identity_store_id.into()
        ))),
        "identity_store_id should be resolved to the concrete state value, \
         not a ResourceRef"
    );
    carina_core::assert_differ_eq!(
        resolved_mizzy.get_attr("user_name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "gosukenator@gmail.com".into()
        ))),
        "literal inputs should pass through untouched"
    );
}

#[test]
fn resolve_data_source_refs_for_refresh_defers_unresolved_apply_time_input() {
    use carina_core::resource::DataSource;

    let mut target: Resource = Resource::with_provider("test", "Upstream", "target", None);
    target.binding = Some(absolute_binding("target"));
    target.set_attr(
        "name",
        Value::Concrete(ConcreteValue::String("target".into())),
    );

    let mut lookup: DataSource = DataSource::with_provider("test", "Lookup", "roles", None);
    lookup.attributes.insert(
        "filter".to_string(),
        root_resource_ref("target", "generated"),
    );

    let empty_registry = carina_core::schema::SchemaRegistry::new();
    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_data_source_refs_for_refresh(
                &[target],
                &[lookup],
                DataSourceRefreshContext {
                    graph_metadata: &Default::default(),
                    compositions: &[],
                    managed_current: ManagedCurrentView::base(&HashMap::new()),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    schemas: &empty_registry,
                    wait_aliases: &[],
                    session,
                },
            )
        },
    )
    .expect("resolution should classify deferred refs");

    assert_eq!(resolved.len(), 1);
    let DataSourceRefreshResolution::DeferredToApply {
        resource,
        unresolved,
    } = &resolved[0]
    else {
        panic!("unresolved input must be deferred, got {resolved:?}");
    };
    assert_eq!(resource.id.resource_type, "Lookup");
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].attribute, "filter");
    assert_eq!(unresolved[0].diagnostic_references(), ["target.generated"]);
}

#[test]
fn resolve_data_source_refs_for_refresh_defers_bare_binding_ref_to_new_resource() {
    use carina_core::resource::DataSource;

    let mut target: Resource = Resource::with_provider("test", "Upstream", "target", None);
    target.binding = Some(absolute_binding("target"));

    let mut lookup: DataSource = DataSource::with_provider("test", "Lookup", "roles", None);
    lookup.attributes.insert(
        "filter".to_string(),
        Value::Deferred(DeferredValue::BindingRef {
            binding: absolute_binding("target"),
        }),
    );

    let empty_registry = carina_core::schema::SchemaRegistry::new();
    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_data_source_refs_for_refresh(
                &[target],
                &[lookup],
                DataSourceRefreshContext {
                    graph_metadata: &Default::default(),
                    compositions: &[],
                    managed_current: ManagedCurrentView::base(&HashMap::new()),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    schemas: &empty_registry,
                    wait_aliases: &[],
                    session,
                },
            )
        },
    )
    .expect("resolution should classify bare binding refs");

    let DataSourceRefreshResolution::DeferredToApply { unresolved, .. } = &resolved[0] else {
        panic!("bare BindingRef to a new resource must defer: {resolved:?}");
    };
    assert_eq!(unresolved[0].attribute, "filter");
    assert_eq!(unresolved[0].diagnostic_references(), ["target"]);
}

#[test]
fn resolve_data_source_refs_for_refresh_defers_unknown_input_instead_of_calling_provider() {
    use carina_core::resource::{ApplyTimeUnknown, DataSource};

    let mut lookup: DataSource = DataSource::with_provider("test", "Lookup", "roles", None);
    let reason = ApplyTimeUnknown::PendingReRead(carina_core::resource::PendingReRead::not_found());
    lookup.attributes.insert(
        "filter".to_string(),
        Value::Deferred(DeferredValue::Unknown(reason.clone())),
    );

    let empty_registry = carina_core::schema::SchemaRegistry::new();
    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_data_source_refs_for_refresh(
                &[],
                &[lookup],
                DataSourceRefreshContext {
                    graph_metadata: &Default::default(),
                    compositions: &[],
                    managed_current: ManagedCurrentView::base(&HashMap::new()),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    schemas: &empty_registry,
                    wait_aliases: &[],
                    session,
                },
            )
        },
    )
    .expect("resolution should classify unknown inputs");

    let DataSourceRefreshResolution::DeferredToApply { unresolved, .. } = &resolved[0] else {
        panic!("Unknown input must not be treated as provider-ready: {resolved:?}");
    };
    assert_eq!(unresolved[0].attribute, "filter");
    assert!(unresolved[0].has_unknowns());
    assert_eq!(
        serde_json::to_value(&unresolved[0]).unwrap()["unknowns"],
        serde_json::to_value(vec![reason]).unwrap()
    );
}

#[test]
fn resolve_data_source_refs_for_refresh_defers_resolvable_interpolation_when_target_is_new() {
    use carina_core::resource::{DataSource, ExpandedInterpolationPart as InterpolationPart};

    let mut target: Resource = Resource::with_provider("test", "Upstream", "target", None);
    target.binding = Some(absolute_binding("target"));
    target.set_attr(
        "role_name",
        Value::Concrete(ConcreteValue::String("target-role".into())),
    );

    let mut lookup: DataSource = DataSource::with_provider("test", "Lookup", "roles", None);
    lookup.attributes.insert(
        "name_regex".to_string(),
        Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("^".into()),
            InterpolationPart::Expr(root_resource_ref("target", "role_name")),
            InterpolationPart::Literal("$".into()),
        ])),
    );

    let empty_registry = carina_core::schema::SchemaRegistry::new();
    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_data_source_refs_for_refresh(
                &[target],
                &[lookup],
                DataSourceRefreshContext {
                    graph_metadata: &Default::default(),
                    compositions: &[],
                    managed_current: ManagedCurrentView::base(&HashMap::new()),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    schemas: &empty_registry,
                    wait_aliases: &[],
                    session,
                },
            )
        },
    )
    .expect("resolution should classify new-target input as deferred");

    let DataSourceRefreshResolution::DeferredToApply { unresolved, .. } = &resolved[0] else {
        panic!("value-resolvable input that references a new resource must defer: {resolved:?}");
    };
    assert_eq!(unresolved[0].diagnostic_references(), ["target.role_name"]);
}

#[test]
fn resolve_data_source_refs_for_refresh_defers_folded_input_with_missing_dependency() {
    use carina_core::resource::DataSource;

    let mut target: Resource =
        Resource::with_provider("test", "Upstream", "registry_publish.target", None);
    target.binding = Some(absolute_binding("registry_publish.target"));

    // A resolved input may be folded to a concrete string while retaining
    // its structural dependency. Module expansion must carry that dependency
    // under the same instance-prefixed binding used by the managed target.
    let mut lookup: DataSource =
        DataSource::with_provider("test", "Lookup", "registry_publish.roles", None);
    lookup.binding = Some(absolute_binding("registry_publish.roles"));
    lookup.attributes.insert(
        "filter".to_string(),
        Value::Concrete(ConcreteValue::String("^target$".into())),
    );
    lookup
        .dependencies
        .value_bindings
        .insert(absolute_binding("registry_publish.target"));

    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_data_source_refs_for_refresh(
                &[target],
                &[lookup],
                DataSourceRefreshContext {
                    graph_metadata: &Default::default(),
                    compositions: &[],
                    managed_current: ManagedCurrentView::base(&HashMap::new()),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    schemas: &carina_core::schema::SchemaRegistry::new(),
                    wait_aliases: &[],
                    session,
                },
            )
        },
    )
    .expect("resolution should classify the preserved dependency");

    assert!(
        matches!(
            resolved[0],
            DataSourceRefreshResolution::DeferredToApply { .. }
        ),
        "a folded input whose dependency is not in state must defer: {resolved:?}"
    );
}

struct ReplacementReadObservation {
    context: PlanContext,
    passes: usize,
    operations: String,
}

async fn replacement_read_plan(
    source: &str,
    rows: &[(&str, serde_json::Value)],
    require_existing_match: bool,
) -> Result<ReplacementReadObservation, AppError> {
    replacement_read_plan_with_refresh(source, rows, require_existing_match, false).await
}

async fn replacement_read_plan_with_refresh(
    source: &str,
    rows: &[(&str, serde_json::Value)],
    require_existing_match: bool,
    refresh: bool,
) -> Result<ReplacementReadObservation, AppError> {
    replacement_read_plan_with_provider_omissions(
        source,
        rows,
        require_existing_match,
        refresh,
        &[],
    )
    .await
}

async fn replacement_read_plan_with_provider_omissions(
    source: &str,
    rows: &[(&str, serde_json::Value)],
    require_existing_match: bool,
    refresh: bool,
    provider_omits: &[(&str, &str)],
) -> Result<ReplacementReadObservation, AppError> {
    let directory = tempfile::tempdir().unwrap();
    let mock_state = directory.path().join("mock.json");
    let operation_log = directory.path().join("operations.log");
    let mut state = StateFile::new();
    let mut mock_rows = serde_json::Map::new();
    for (binding, attributes) in rows {
        let identifier = attributes["identifier"].as_str().unwrap();
        let mut row = carina_state::ResourceState::try_applied(
            "test.resource",
            test_identity(*binding),
            "mock",
            identifier,
        )
        .unwrap();
        row.binding = Some(absolute_binding(binding));
        for (key, value) in attributes.as_object().unwrap() {
            row.set_persisted_attribute(key, value.clone());
        }
        state.upsert_resource(row).unwrap();
        // Mock managed objects are keyed by provider identifier, not address.
        mock_rows.insert(identifier.to_owned(), attributes.clone());
    }
    for (binding, attribute) in provider_omits {
        let identifier = rows
            .iter()
            .find(|(row_binding, _)| row_binding == binding)
            .unwrap()
            .1["identifier"]
            .as_str()
            .unwrap();
        mock_rows
            .get_mut(identifier)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(*attribute);
    }
    std::fs::write(&mock_state, serde_json::to_vec(&serde_json::json!({
        "version": 3,
        "states": mock_rows,
        "data_sources": {
            "iam.Roles.q": {"names": ["same"], "require_existing_match": require_existing_match},
            "iam.Roles.q3": {"names": ["same"]}
        }
    })).unwrap()).unwrap();
    let runtime = crate::test_support::TestCommandRuntime::with_mock(
        carina_provider_mock::MockBehavior {
            observations: carina_provider_mock::MockObservations {
                operation_log: Some(operation_log.clone()),
                ..Default::default()
            },
            ..Default::default()
        },
        carina_provider_mock::MockScope::file(mock_state).unwrap(),
    );
    // The CLI loader captures read inputs during root reference resolution,
    // before managed attributes are folded into their desired values.
    std::fs::write(directory.path().join("main.crn"), source).unwrap();
    let loaded = carina_core::config_loader::load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(directory.path()).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        &SchemaRegistry::new(),
    )
    .unwrap();
    let parsed = loaded.parsed.into_parsed();
    let configs = resolved_provider_configs(&parsed);
    let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
        &runtime,
        vec![],
        configs.as_provider_configs(),
    );
    let canonical = resolve_config_block_names_for_test(
        resolve_file_for_test(parsed),
        loaded.unresolved_parsed,
        wiring.context().schemas(),
    )
    .expect("test block-name resolution must succeed");
    let canonical =
        ParserCanonicalResourcePair::from_block_pair(canonical, wiring.context().schemas())
            .into_expanded_for_test()
            .expect("test values must contain no leftover parser placeholders");
    let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical);
    let planned = create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        &configs,
        &carina_state::ObservedStateFile::for_test(Some(state)),
        refresh,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(Default::default()),
        &StateBlockClaims::default(),
        &crate::test_support::empty_state_block_targets(),
        RowRequest::None,
    )
    .await?;
    let passes = planned.resources().candidate_passes;
    Ok(ReplacementReadObservation {
        passes,
        context: planned.into_context_for_test(),
        operations: std::fs::read_to_string(operation_log).unwrap_or_default(),
    })
}

fn replacement_read_old_r() -> serde_json::Value {
    serde_json::json!({"name": "a", "replacement_key": "k1", "comment": "1", "identifier": "a-id"})
}

#[tokio::test]
async fn data_source_update_loop_defers_changed_input_and_inherits_downstream() {
    let observed = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k1" comment = "2" }
let rc = r.comment
let q = read mock.iam.Roles { name_regex = rc }
let q3 = read mock.iam.Roles { name_regex = q.names[0] }
"#,
        &[("r", replacement_read_old_r())],
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        observed.passes, 2,
        "an update changing a read input must replan"
    );
    assert_eq!(
        observed.context.data_source_values.deferred_reads().count(),
        2
    );
    assert_eq!(observed.context.data_source_values.read_states().count(), 0);
    for source in ["q", "q3"] {
        assert_eq!(
            observed
                .operations
                .lines()
                .filter(|line| *line == format!("read iam.Roles.{source}"))
                .count(),
            1,
            "pinned downstream reads must never run again: {}",
            observed.operations
        );
    }
}

#[tokio::test]
async fn data_source_update_loop_compares_builtin_results_instead_of_attribute_names() {
    let observed = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k1" comment = "2" }
let q = read mock.iam.Roles { name_regex = "len-${length(r.comment)}" }
"#,
        &[("r", replacement_read_old_r())],
        false,
    )
    .await
    .unwrap();
    assert_eq!(observed.passes, 1);
    assert_eq!(observed.context.data_source_values.read_states().count(), 1);
    assert_eq!(
        observed.context.data_source_values.deferred_reads().count(),
        0
    );
}

#[tokio::test]
async fn data_source_update_loop_compares_the_input_used_by_the_plan_time_read() {
    let observed = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource {
  name = "a" replacement_key = "k1" comment = "2" tags = { t = "2" }
  directives { ignore_changes = [comment] }
}
let q = read mock.iam.Roles { name_regex = r.comment }
"#,
        &[(
            "r",
            serde_json::json!({
                "name": "a", "replacement_key": "k1", "comment": "1",
                "tags": {"t": "1"}, "identifier": "a-id"
            }),
        )],
        false,
    )
    .await
    .expect("the actual plan-time input differs from current state even after ignore_changes");
    assert_eq!(observed.passes, 2);
    assert_eq!(
        observed.context.data_source_values.deferred_reads().count(),
        1
    );
}

#[tokio::test]
async fn data_source_update_loop_discards_a_premature_read_error() {
    let observed = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k1" comment = "2" }
let q = read mock.iam.Roles { name_regex = r.comment }
"#,
        &[("r", replacement_read_old_r())],
        true,
    )
    .await
    .expect("a read that only succeeds after the update must defer its provisional error");
    assert_eq!(observed.passes, 2);
    assert_eq!(
        observed.context.data_source_values.deferred_reads().count(),
        1
    );
    assert_eq!(
        observed
            .operations
            .lines()
            .filter(|line| *line == "read iam.Roles.q")
            .count(),
        1
    );
}

#[tokio::test]
async fn data_source_replacement_loop_publishes_warning_on_expansion_error() {
    // Capture production stderr in a subprocess without redirecting descriptors
    // shared by other tests, including the legacy-warning writer.
    if std::env::var_os("CARINA_REPLACEMENT_READ_WARNING_TEST").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wiring::tests::data_source_replacement_loop_publishes_warning_on_expansion_error",
                "--nocapture",
            ])
            .env("CARINA_REPLACEMENT_READ_WARNING_TEST", "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        let warning = "single-quoted string contains '${...}'";
        assert_eq!(stderr.matches(warning).count(), 1, "{stderr}");
        assert!(
            stderr.find(warning).unwrap() < stderr.find("planning error:").unwrap(),
            "{stderr}"
        );
        return;
    }

    let error = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k1" comment = '${literal}' }
let q = read mock.iam.Roles { name_regex = r.identifier }
let children = for (_, item) in q.names {
  mock.test.resource {
    name = item
    directives { force_delete = item }
  }
}
"#,
        &[("r", replacement_read_old_r())],
        false,
    )
    .await
    .err()
    .expect("a string loop element must fail Boolean directive evaluation");
    assert!(
        matches!(error, AppError::DeferredForExpansion(_)),
        "{error:?}"
    );
    assert!(
        error.to_string().contains("directives.force_delete"),
        "{error}"
    );
    eprintln!("planning error: {error}");
}

#[tokio::test]
async fn data_source_replacement_loop_defers_actual_replacement() {
    let observed = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k2" comment = "1" }
let q = read mock.iam.Roles { name_regex = r.identifier }
"#,
        &[("r", replacement_read_old_r())],
        false,
    )
    .await
    .unwrap();
    assert_eq!(observed.passes, 2);
    assert!(
        !observed.context.plan.has_errors(),
        "{:?}",
        observed.context.plan.errors()
    );
    assert!(
        observed
            .context
            .data_source_values
            .read_states()
            .next()
            .is_none()
    );
    assert_eq!(
        observed.context.data_source_values.deferred_reads().count(),
        1
    );
    assert_eq!(
        observed
            .operations
            .lines()
            .filter(|line| *line == "read iam.Roles.q")
            .count(),
        1,
        "a pinned read must never be retried in a later candidate pass"
    );
}

#[tokio::test]
async fn data_source_replacement_loop_unaffected_read_needs_one_candidate() {
    let observed = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k2" comment = "1" }
let q = read mock.iam.Roles { name_regex = "literal" }
"#,
        &[("r", replacement_read_old_r())],
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        observed.passes, 1,
        "unrelated replacements must not add a candidate pass"
    );
    assert_eq!(observed.context.data_source_values.read_states().count(), 1);
    assert_eq!(
        observed.context.data_source_values.deferred_reads().count(),
        0
    );
}

#[tokio::test]
async fn data_source_replacement_loop_missing_create_only_readback_stays_plan_time() {
    // The provider omits a create-only readback that the real differ ignores
    // under this resource's directives. An eager attribute comparison would
    // invent a replacement; only the actual plan can decide read deferral.
    let observed = replacement_read_plan_with_provider_omissions(
        r#"
provider mock {}
let r = mock.test.resource {
  name = "same-name"
  directives { ignore_changes = [name] }
}
let q = read mock.iam.Roles { name_regex = r.identifier }
"#,
        &[(
            "r",
            serde_json::json!({"name": "same-name", "identifier": "old-id"}),
        )],
        false,
        true,
        &[("r", "name")],
    )
    .await
    .unwrap();
    assert!(
        !observed
            .context
            .plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Delete { .. } | Effect::Create(_))),
        "missing create-only readback must not predict replacement: {:?}",
        observed.context.plan.effects()
    );
    assert!(
        !observed.context.plan.has_errors(),
        "{:?}",
        observed.context.plan.errors()
    );
    assert_eq!(observed.passes, 1);
    assert_eq!(observed.context.data_source_values.read_states().count(), 1);
    assert_eq!(
        observed.context.data_source_values.deferred_reads().count(),
        0
    );
}

#[tokio::test]
async fn data_source_replacement_loop_monotone_cascade_needs_three_candidates() {
    let observed = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a2" replacement_key = "k2" comment = "1" }
let q = read mock.iam.Roles { name_regex = r.identifier }
let s = mock.test.resource { name = "s" replacement_key = q.names[0] }
let q3 = read mock.iam.Roles { name_regex = s.identifier }
"#,
        &[
            ("r", replacement_read_old_r()),
            (
                "s",
                serde_json::json!({"name": "s", "replacement_key": "same", "identifier": "s-id"}),
            ),
        ],
        false,
    )
    .await
    .unwrap();
    assert!(
        !observed.context.plan.has_errors(),
        "{:?}",
        observed.context.plan.errors()
    );
    assert_eq!(
        observed.passes, 3,
        "q defers first, then s replaces and q3 defers"
    );
    let deferred = observed
        .context
        .data_source_values
        .deferred_reads()
        .map(|(id, _)| id.identity_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(deferred, BTreeSet::from(["q", "q3"]));
    for query in ["q", "q3"] {
        assert_eq!(
            observed
                .operations
                .lines()
                .filter(|line| *line == format!("read iam.Roles.{query}"))
                .count(),
            1,
            "deferred sets only grow; each provisional read executes once"
        );
    }
}

#[tokio::test]
async fn data_source_replacement_loop_holds_and_discards_folded_read_error() {
    let observed = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k2" comment = "1" }
let q = read mock.iam.Roles { name_regex = r.replacement_key }
"#,
        &[("r", replacement_read_old_r())],
        true,
    )
    .await
    .unwrap();
    assert_eq!(observed.passes, 2);
    assert!(!observed.context.plan.has_errors());
    assert_eq!(observed.context.data_source_values.read_states().count(), 0);
    assert_eq!(
        observed.context.data_source_values.deferred_reads().count(),
        1
    );
    assert_eq!(
        observed
            .operations
            .lines()
            .filter(|line| *line == "read iam.Roles.q")
            .count(),
        1
    );
}

#[tokio::test]
async fn data_source_read_loop_reports_held_unchanged_input_error_with_original_type() {
    let error = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k1" comment = "2" }
let q = read mock.iam.Roles { name_regex = "missing-${length(r.comment)}" }
"#,
        &[("r", replacement_read_old_r())],
        true,
    )
    .await
    .err()
    .expect("an unchanged input must preserve the provisional read error");
    let immediate = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k1" comment = "2" }
let q = read mock.iam.Roles { name_regex = "missing-1" }
"#,
        &[("r", replacement_read_old_r())],
        true,
    )
    .await
    .err()
    .expect("literal read error must also fail the plan");
    assert!(matches!(error, AppError::Provider(_)), "{error:?}");
    assert!(matches!(immediate, AppError::Provider(_)), "{immediate:?}");
    assert_eq!(
        error.to_string(),
        immediate.to_string(),
        "holding must preserve the original error text and type"
    );
}

#[tokio::test]
async fn data_source_replacement_loop_discards_expansion_children_and_retains_apply_time_for() {
    let observed = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a2" replacement_key = "k2" comment = "1" }
let q = read mock.iam.Roles { name_regex = r.identifier }
let children = for (_, item) in q.names {
  mock.test.resource { name = "child-${item}" }
}
"#,
        &[("r", replacement_read_old_r())],
        false,
    )
    .await
    .unwrap();
    assert_eq!(observed.passes, 2);
    assert!(
        !observed.context.plan.has_errors(),
        "{:?}",
        observed.context.plan.errors()
    );
    assert_eq!(
        observed.context.sorted_resources.len(),
        1,
        "discarded children must not enter final desired resources"
    );
    let missing_upstream = replacement_read_plan(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k2" comment = "1" }
let q = read mock.iam.Roles { name_regex = r.identifier }
let children = for (_, item) in q.names {
  mock.test.resource { name = "child-${item}" }
}
"#,
        &[],
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        observed.context.residual_deferred_for.len(),
        missing_upstream.context.residual_deferred_for.len(),
        "newly deferred reads use the same apply-time/residual split as missing upstreams"
    );
    assert!(
        observed
            .context
            .plan
            .effects()
            .iter()
            .any(|effect| matches!(
                effect,
                Effect::DeferredCreate(_) | Effect::DeferredReplace(_)
            ))
    );
    assert!(
        !observed.context.managed_current.keys().any(|id| id
            .identity_str()
            .is_some_and(|identity| identity.starts_with("children["))),
        "discarded child observations must not leak into final plan state"
    );
}

#[tokio::test]
async fn data_source_replacement_loop_reuses_refreshed_children_across_candidates() {
    let observed = replacement_read_plan_with_refresh(
        r#"
provider mock {}
let r = mock.test.resource { name = "a" replacement_key = "k2" comment = "1" }
let q = read mock.iam.Roles { name_regex = r.identifier }
let q3 = read mock.iam.Roles { name_regex = "literal" }
let children = for (_, item) in q3.names {
  mock.test.resource { name = "child-${item}" }
}
"#,
        &[
            ("r", replacement_read_old_r()),
            (
                "children[0]",
                serde_json::json!({"name": "child-same", "identifier": "child-same-id"}),
            ),
        ],
        false,
        true,
    )
    .await
    .unwrap();
    assert_eq!(observed.passes, 2);
    assert!(
        !observed.context.plan.has_errors(),
        "{:?}",
        observed.context.plan.errors()
    );
    assert_eq!(
        observed
            .operations
            .lines()
            .filter(|line| *line == "read test.resource.children[0]")
            .count(),
        1,
        "the same existing expansion child must be live-read only once across passes: {}",
        observed.operations
    );
    assert_eq!(
        observed
            .context
            .sorted_resources
            .iter()
            .filter(|resource| resource.id.identity_str() == Some("children[0]"))
            .count(),
        1
    );
    assert_eq!(
        observed.context.data_source_values.read_states().count(),
        1,
        "unaffected q3 stays plan-time"
    );
}

#[test]
fn resolve_data_source_refs_for_refresh_does_not_treat_missing_create_only_readback_as_replace() {
    use carina_core::resource::{AccessPath, DataSource};

    let mut target: Resource = Resource::with_provider("test", "Role", "target", None);
    target.binding = Some(absolute_binding("target"));
    target.set_attr(
        "role_name",
        Value::Concrete(ConcreteValue::String("same-name".into())),
    );

    let mut lookup: DataSource = DataSource::with_provider("test", "Lookup", "roles", None);
    lookup.attributes.insert(
        "filter".to_string(),
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::new("target", "role_name").resolve_root_for_test(),
        }),
    );

    let mut current_states = HashMap::new();
    current_states.insert(
        target.id.clone(),
        State::<carina_core::resource::NoPlaceholder>::existing(target.id.clone(), HashMap::new())
            .with_identifier("old-id"),
    );
    let mut registry = carina_core::schema::SchemaRegistry::new();
    registry.insert(
        "test",
        (PatternResourceSchema::new("Role").attribute(
            PatternAttributeSchema::optional("role_name", PatternAttributeType::string())
                .create_only()
                .build(),
        ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_data_source_refs_for_refresh(
                &[target],
                &[lookup],
                DataSourceRefreshContext {
                    graph_metadata: &Default::default(),
                    compositions: &[],
                    managed_current: ManagedCurrentView::base(&crate::managed_current_from_states(
                        current_states.clone(),
                    )),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    schemas: &registry,
                    wait_aliases: &[],
                    session,
                },
            )
        },
    )
    .expect("resolution should not infer replacement from a missing read-back value");

    assert!(
        matches!(resolved[0], DataSourceRefreshResolution::Resolved(_)),
        "an existing resource with a missing read-back create-only attr should refresh, not defer: {resolved:?}"
    );
}

#[test]
fn resolve_data_source_refs_for_refresh_defers_when_any_input_references_new_resource() {
    use carina_core::resource::{AccessPath, DataSource};

    let mut existing: Resource = Resource::with_provider("test", "Upstream", "existing", None);
    existing.binding = Some(absolute_binding("existing"));
    let mut target: Resource = Resource::with_provider("test", "Upstream", "target", None);
    target.binding = Some(absolute_binding("target"));

    let mut lookup: DataSource = DataSource::with_provider("test", "Lookup", "roles", None);
    lookup.attributes.insert(
        "existing_filter".to_string(),
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::new("existing", "name").resolve_root_for_test(),
        }),
    );
    lookup.attributes.insert(
        "new_filter".to_string(),
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::new("target", "name").resolve_root_for_test(),
        }),
    );

    let mut current_states = HashMap::new();
    current_states.insert(
        existing.id.clone(),
        State::<carina_core::resource::NoPlaceholder>::existing(
            existing.id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("existing".into())),
            )]),
        ),
    );

    let empty_registry = carina_core::schema::SchemaRegistry::new();
    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_data_source_refs_for_refresh(
                &[existing, target],
                &[lookup],
                DataSourceRefreshContext {
                    graph_metadata: &Default::default(),
                    compositions: &[],
                    managed_current: ManagedCurrentView::base(&crate::managed_current_from_states(
                        current_states.clone(),
                    )),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    schemas: &empty_registry,
                    wait_aliases: &[],
                    session,
                },
            )
        },
    )
    .expect("resolution should classify mixed existing/new refs");

    assert!(
        matches!(
            resolved[0],
            DataSourceRefreshResolution::DeferredToApply { .. }
        ),
        "any new-resource input must defer the whole read: {resolved:?}"
    );
}

#[test]
fn resolve_data_source_refs_for_refresh_defers_read_chain_from_new_resource() {
    use carina_core::resource::{AccessPath, DataSource};

    let mut target: Resource = Resource::with_provider("test", "Upstream", "target", None);
    target.binding = Some(absolute_binding("target"));

    let mut first: DataSource = DataSource::with_provider("test", "Lookup", "first", None);
    first.binding = Some(absolute_binding("first"));
    first.attributes.insert(
        "filter".to_string(),
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::new("target", "name").resolve_root_for_test(),
        }),
    );

    let mut second: DataSource = DataSource::with_provider("test", "Lookup", "second", None);
    second.binding = Some(absolute_binding("second"));
    second.attributes.insert(
        "filter".to_string(),
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::new("first", "names").resolve_root_for_test(),
        }),
    );

    let empty_registry = carina_core::schema::SchemaRegistry::new();
    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_data_source_refs_for_refresh(
                &[target],
                &[first, second],
                DataSourceRefreshContext {
                    graph_metadata: &Default::default(),
                    compositions: &[],
                    managed_current: ManagedCurrentView::base(&HashMap::new()),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    schemas: &empty_registry,
                    wait_aliases: &[],
                    session,
                },
            )
        },
    )
    .expect("resolution should propagate deferred read chains");

    assert!(
        resolved.iter().all(|resolution| matches!(
            resolution,
            DataSourceRefreshResolution::DeferredToApply { .. }
        )),
        "read B must defer when it depends on deferred read A: {resolved:?}"
    );
}

#[test]
fn provisional_data_source_classifier_reads_existing_resource_before_plan_replacement() {
    use carina_core::resource::{AccessPath, DataSource};

    let mut target: Resource = Resource::with_provider("test", "Role", "target", None);
    target.binding = Some(absolute_binding("target"));
    target.set_attr(
        "role_name",
        Value::Concrete(ConcreteValue::String("new-name".into())),
    );

    let mut lookup: DataSource = DataSource::with_provider("test", "Lookup", "roles", None);
    lookup.attributes.insert(
        "filter".to_string(),
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::new("target", "arn").resolve_root_for_test(),
        }),
    );

    let mut current_states = HashMap::new();
    current_states.insert(
        target.id.clone(),
        State::<carina_core::resource::NoPlaceholder>::existing(
            target.id.clone(),
            HashMap::from([
                (
                    "role_name".to_string(),
                    Value::Concrete(ConcreteValue::String("old-name".into())),
                ),
                (
                    "arn".to_string(),
                    Value::Concrete(ConcreteValue::String("old-arn".into())),
                ),
            ]),
        )
        .with_identifier("old-id"),
    );
    let mut registry = carina_core::schema::SchemaRegistry::new();
    registry.insert(
        "test",
        (PatternResourceSchema::new("Role")
            .attribute(
                PatternAttributeSchema::optional("role_name", PatternAttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::provider_populated("arn", PatternAttributeType::string())
                    .build(),
            ))
        .validate()
        .expect("schema fixture must be valid"),
    );

    let resolved = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_data_source_refs_for_refresh(
                &[target],
                &[lookup],
                DataSourceRefreshContext {
                    graph_metadata: &Default::default(),
                    compositions: &[],
                    managed_current: ManagedCurrentView::base(&crate::managed_current_from_states(
                        current_states.clone(),
                    )),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    schemas: &registry,
                    wait_aliases: &[],
                    session,
                },
            )
        },
    )
    .expect("resolution should classify refs to existing resources");

    // This provisional classifier checks existence only; the replacement-read
    // loop later consumes the actual differ output and pins the read to apply.
    // No replacement prediction belongs at this pre-plan seam (carina#3666).
    assert!(
        matches!(resolved[0], DataSourceRefreshResolution::Resolved(_)),
        "read must refresh when the referenced binding already exists in state: {resolved:?}"
    );
}

#[tokio::test]
async fn literal_input_data_source_refresh_reads_provider_once() {
    carina_core::validation::deferred_types::with_session_for_test_async(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        async |session| {
            use carina_core::resource::DataSource;

            let mut lookup: DataSource = DataSource::with_provider("test", "Lookup", "roles", None);
            lookup.attributes.insert(
                "filter".to_string(),
                Value::Concrete(ConcreteValue::String("literal".into())),
            );

            let mut schemas = carina_core::schema::SchemaRegistry::new();
            schemas.insert(
                "test",
                carina_core::schema::PatternResourceSchema::new("Lookup")
                    .as_data_source()
                    .attribute(
                        carina_core::schema::PatternAttributeSchema::optional(
                            "filter",
                            carina_core::schema::PatternAttributeType::string(),
                        )
                        .build(),
                    )
                    .validate()
                    .unwrap(),
            );
            let resolved = carina_core::validation::deferred_types::with_session_for_test(
                &carina_core::parser::LoadedProviderContext::empty_for_test(),
                |session| {
                    resolve_data_source_refs_for_refresh(
                        &[],
                        &[lookup],
                        DataSourceRefreshContext {
                            graph_metadata: &Default::default(),
                            compositions: &[],
                            managed_current: ManagedCurrentView::base(&HashMap::new()),
                            remote_bindings:
                                &crate::commands::plan::LoadedUpstreamBindings::for_test(
                                    Default::default(),
                                ),
                            schemas: &schemas,
                            wait_aliases: &[],
                            session,
                        },
                    )
                },
            )
            .expect("literal inputs should be refreshable");

            let provider = ReadWithRetryProvider::new(ReadBehavior::NotFound);

            let provider = std::sync::Arc::new(provider);
            let bindings = ResolvedBindings::default();
            let module_gate =
                carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
            for resolution in resolved {
                match resolution {
                    DataSourceRefreshResolution::Resolved(resource) => {
                        read_data_source_with_retry(
                            &crate::provider_text_fixtures::boundary(Box::new(
                                std::sync::Arc::clone(&provider),
                            )),
                            &resource,
                            &bindings,
                            &module_gate,
                            &schemas,
                            session,
                        )
                        .await
                        .expect("literal input read should succeed");
                    }
                    DataSourceRefreshResolution::DeferredToApply { .. } => {
                        panic!("literal input read must not be deferred");
                    }
                }
            }

            assert_eq!(
                provider.data_source_read_calls(),
                1,
                "literal-input data source should be read exactly once during refresh",
            );
        },
    )
    .await
}

#[tokio::test]
async fn invalid_data_source_preparation_keeps_complete_typed_diagnostic() {
    carina_core::validation::deferred_types::with_session_for_test_async(&carina_core::parser::LoadedProviderContext::empty_for_test(), async |session| {
    use carina_core::resource::DataSource;

    let lookup = <DataSource>::with_provider("test", "Lookup", "roles", None).with_attribute(
        "filter",
        Value::Concrete(ConcreteValue::String("bad".into())),
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "test",
        (PatternResourceSchema::new("Lookup")
            .attribute(
                PatternAttributeSchema::optional(
                    "filter",
                    PatternAttributeType::refined_string(
                        None,
                        Some(carina_core::schema::PatternSpec::new("^good-", carina_core::schema::PatternMatch::Substring { reason: carina_core::schema::PatternReason::new("Fixture deliberately validates only the prefix").unwrap() })),
                        None,
                        None,
                    ),
                )
                .build(),
            )
            .as_data_source())
        .validate()
        .expect("schema fixture must be valid"),
    );
    let provider = ReadWithRetryProvider::new(ReadBehavior::NotFound);
    let provider = std::sync::Arc::new(provider);
    let module_gate = carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);

    let error = read_data_source_with_retry(
        &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
        &lookup,
        &ResolvedBindings::default(),
        &module_gate,
        &schemas,
        session,
    )
    .await
    .expect_err("invalid data-source input must fail preparation");

    assert_eq!(
        error.to_string(),
        "[Lookup.roles] test.Lookup.roles: value constraint failed before provider dispatch: Invalid value 'bad' for 'filter': does not match required pattern /^good-/ (Substring: Fixture deliberately validates only the prefix)"
    );
    let AppError::ProviderPreparation(preparation) = &error else {
        panic!("typed preparation error was erased: {error:?}");
    };
    let carina_core::executor::ProviderPreparationError::ValueConstraint { errors, .. } =
        preparation.preparation_error()
    else {
        panic!("typed schema error was erased: {error:?}");
    };
    assert!(errors.errors().next().is_some());
    assert_eq!(
        error
            .to_string()
            .matches("does not match required pattern /^good-/")
            .count(),
        1
    );
    assert!(std::error::Error::source(&error).is_none());
    assert_eq!(provider.data_source_read_calls(), 0);
}).await
}

// Two resources with unknown types must surface as two distinct
// `AppError::Validation` entries instead of one joined string, so
// the driver can accumulate diagnostics across validators.
#[test]
fn validate_resources_with_ctx_returns_each_error_as_app_error() {
    let ctx =
        WiringContext::new_for_test(&crate::test_support::TestCommandRuntime::new(), vec![], &[]);

    // Empty provider string sidesteps the "unknown provider, skip"
    // escape hatch (`known_providers` is empty), so each bad resource
    // produces its own "Unknown resource type" entry.
    let mut parsed = crate::test_support::parsed_fixture(
        "let first = foo.nothing {}\nlet second = bar.nothing {}\n",
    );
    parsed.resources[0].id = ResourceId::with_identity("foo.nothing", "first");
    parsed.resources[1].id = ResourceId::with_identity("bar.nothing", "second");
    let parsed = resolve_file_for_test(parsed);

    let provider_ctx = ctx.provider_context();
    let errors = validate_resources_with_ctx(&ctx, &parsed, provider_ctx);
    assert_eq!(errors.len(), 2, "got {errors:?}");
    for err in &errors {
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
    }
}

// Smoke test for the dependency-chain wrappers: empty input
// exercises each wrapper and pins the `Vec<AppError>` return
// type. A regression back to `Result` fails to compile here.
#[test]
fn dependency_chain_wrappers_return_vec_app_error() {
    let ctx =
        WiringContext::new_for_test(&crate::test_support::TestCommandRuntime::new(), vec![], &[]);
    let mut resources: Vec<Resource> = Vec::new();
    let providers: Vec<carina_core::parser::ExpandedProviderConfig> = Vec::new();

    let mut file = carina_core::parser::ExpandedParsedFile::default();
    let errors = resolve_attr_prefixes_with_ctx(&ctx, &mut file);
    assert!(errors.is_empty(), "resolve_attr_prefixes: got {errors:?}");

    let canonical_resources =
        carina_core::value::canonicalize_resources_with_schemas(&mut resources, ctx.schemas())
            .unwrap();
    let errors = compute_anonymous_identifiers_with_ctx(&ctx, canonical_resources, &providers);
    assert!(
        errors.is_empty(),
        "compute_anonymous_identifiers: got {errors:?}",
    );
}

#[test]
fn paired_block_name_resolution_covers_resources_and_deferred_templates() {
    let schema = PatternResourceSchema::new("thing")
        .attribute(
            PatternAttributeSchema::optional(
                "rules",
                PatternAttributeType::list(PatternAttributeType::struct_(
                    "Rule",
                    vec![
                        PatternStructField::optional("action", PatternAttributeType::string())
                            .build(),
                    ],
                )),
            )
            .with_block_name("rule")
            .build(),
        )
        .validate()
        .expect("block-name fixture schema must be valid");
    let ctx = WiringContext::new_for_test_with_additional_schemas::<
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
    >(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
        [("test".to_string(), schema)],
    );
    let evaluated = crate::test_support::parsed_fixture(
        "let direct = test.thing { rule { action = 'allow' } }\nlet items = for item in direct.items { test.thing { rule { action = 'allow' } } }\n",
    );
    let unresolved = evaluated.clone();
    let evaluated = resolve_file_for_test(evaluated);

    let canonical_unresolved = resolve_config_names_with_ctx(
        &ValidationPipelineAccess::new(),
        &ctx,
        evaluated,
        carina_core::config_loader::UnresolvedConfigSnapshot::from_parsed(unresolved),
    )
    .expect("paired block aliases must resolve");

    assert!(
        canonical_unresolved.parsed().resources[0]
            .attributes
            .contains_key("rules")
    );
    assert!(
        !canonical_unresolved.parsed().resources[0]
            .attributes
            .contains_key("rule")
    );
    let evaluated_deferred = &canonical_unresolved.parsed().deferred_for_expressions()[0];
    assert!(evaluated_deferred.attributes().contains_key("rules"));

    let unresolved_resources = canonical_unresolved.unresolved();
    assert!(unresolved_resources[0].attributes.contains_key("rules"));
    assert!(!unresolved_resources[0].attributes.contains_key("rule"));
}

#[test]
fn paired_block_name_resolution_reports_shared_conflict_once() {
    let schema = PatternResourceSchema::new("thing")
        .attribute(
            PatternAttributeSchema::optional(
                "rules",
                PatternAttributeType::list(PatternAttributeType::struct_(
                    "Rule",
                    vec![
                        PatternStructField::optional("action", PatternAttributeType::string())
                            .build(),
                    ],
                )),
            )
            .with_block_name("rule")
            .build(),
        )
        .validate()
        .expect("block-name fixture schema must be valid");
    let ctx = WiringContext::new_for_test_with_additional_schemas::<
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
    >(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
        [("test".to_string(), schema)],
    );
    let evaluated =
        crate::test_support::parsed_fixture("let direct = test.thing { rule = [] rules = [] }\n");
    let unresolved = evaluated.clone();
    let evaluated = resolve_file_for_test(evaluated);

    let errors = resolve_config_names_with_ctx(
        &ValidationPipelineAccess::new(),
        &ctx,
        evaluated,
        carina_core::config_loader::UnresolvedConfigSnapshot::from_parsed(unresolved),
    )
    .expect_err("mixed block and attribute syntax must fail");

    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0].to_string(),
        "test.thing.direct: cannot use both 'rule' and 'rules' (they refer to the same attribute)"
    );
}

#[test]
fn deferred_block_name_conflict_reports_materialized_template_address() {
    let schema = PatternResourceSchema::new("thing")
        .attribute(
            PatternAttributeSchema::optional(
                "rules",
                PatternAttributeType::list(PatternAttributeType::struct_(
                    "Rule",
                    vec![
                        PatternStructField::optional("action", PatternAttributeType::string())
                            .build(),
                    ],
                )),
            )
            .with_block_name("rule")
            .build(),
        )
        .validate()
        .expect("block-name fixture schema must be valid");
    let ctx = WiringContext::new_for_test_with_additional_schemas::<
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
    >(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
        [("test".to_string(), schema)],
    );
    let rules = Value::Concrete(ConcreteValue::List(Vec::new()));
    let template_resource = Resource::with_provider("test", "thing", "pending", None)
        .with_attribute("rule", rules.clone())
        .with_attribute("rules", rules);
    let deferred = carina_core::parser::DeferredForExpression::new(
        Some("main.crn".to_string()),
        4,
        "for (_, item) in pending.items".to_string(),
        carina_core::parser::DeferredForTarget::bound(absolute_binding("rs"))
            .expect("fixture binding is valid"),
        Value::resource_ref("pending", "items", Vec::new()).resolve_root_for_test(),
        carina_core::parser::ForBinding::Indexed("_".into(), "item".to_string()),
        template_resource,
    );
    let unresolved = carina_core::parser::ParsedFile::default();
    let mut evaluated = resolve_file_for_test(carina_core::parser::ParsedFile::default());
    evaluated.replace_deferred_for_expressions(
        carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([deferred]),
    );

    let errors = resolve_config_names_with_ctx(
        &ValidationPipelineAccess::new(),
        &ctx,
        evaluated,
        carina_core::config_loader::UnresolvedConfigSnapshot::from_parsed(unresolved),
    )
    .expect_err("mixed block and attribute syntax must fail");

    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0].to_string(),
        "test.thing.rs[?]: cannot use both 'rule' and 'rules' (they refer to the same attribute)"
    );
}

#[test]
fn paired_name_resolution_retains_post_alias_prefix_changes_in_owned_file() {
    let schema = PatternResourceSchema::new("thing")
        .attribute(PatternAttributeSchema::optional("name", PatternAttributeType::string()).build())
        .validate()
        .expect("name fixture schema must be valid");
    let ctx = WiringContext::new_for_test_with_additional_schemas::<
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
    >(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
        [("test".to_string(), schema)],
    );
    let evaluated =
        crate::test_support::parsed_fixture("let direct = test.thing { name_prefix = 'owned-' }\n");
    let unresolved = evaluated.clone();
    let evaluated = resolve_file_for_test(evaluated);

    let canonical = resolve_config_names_with_ctx(
        &ValidationPipelineAccess::new(),
        &ctx,
        evaluated,
        carina_core::config_loader::UnresolvedConfigSnapshot::from_parsed(unresolved),
    )
    .expect("paired name resolution must succeed");

    let resource = &canonical.parsed().resources[0];
    assert_eq!(resource.prefixes.get("name"), Some(&"owned-".to_string()));
    assert!(!resource.attributes.contains_key("name_prefix"));
    assert!(matches!(
        resource.attributes.get("name"),
        Some(Value::Deferred(DeferredValue::Unknown(carina_core::resource::ApplyTimeUnknown::PendingPrefixName(pending))))
            if pending.prefix() == "owned-"
    ));
}

fn prefix_reconciliation_resource(attributes: &[&str]) -> Resource {
    let mut resource = Resource::with_provider("mock", "test.resource", "example", None);
    for attribute in attributes {
        resource
            .prefixes
            .insert((*attribute).to_string(), format!("{attribute}-prefix-"));
        resource.set_attr(
            (*attribute).to_string(),
            Value::Concrete(ConcreteValue::String(
                format!("generated-{attribute}-fallback").into(),
            )),
        );
    }
    resource
}

fn prefix_reconciliation_state_file(
    attributes: HashMap<String, Value>,
    partial_read: Option<carina_core::resource::PartialReadMarker>,
    prefixes: &[&str],
) -> StateFile {
    let id = ResourceId::with_provider_identity("mock", "test.resource", "example", None);
    let mut provider_state =
        State::<carina_core::resource::NoPlaceholder>::existing(id, attributes)
            .with_identifier("provider-id");
    provider_state.partial_read = partial_read;
    let mut row = carina_state::ResourceState::from_provider_state(
        "test.resource",
        "example",
        "mock",
        &provider_state,
    )
    .expect("prefix fixture state is persistable");
    row = row.into_writable().unwrap().with_prefixes_for_test(
        prefixes
            .iter()
            .map(|attribute| ((*attribute).to_string(), format!("{attribute}-prefix-")))
            .collect(),
    );
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(row)
        .expect("prefix fixture row is unique");
    state_file
}

fn reconcile_prefixes_from_refreshed_current(
    resource: &mut Resource,
    state_file: &StateFile,
    current: Current,
) {
    let managed_current = HashMap::from([(resource.id.clone(), current)]);
    let prefix_state_info = refreshed_prefix_state_info(
        std::slice::from_ref(resource),
        &Some(state_file.clone()),
        &managed_current,
    )
    .unwrap();
    let RefreshedPrefixStateInfo::Computed(prefixes) = prefix_state_info else {
        panic!("fixture has a state file");
    };
    identifier::reconcile_prefixed_names(std::slice::from_mut(resource), &prefixes);
}

fn assert_plain_prefix_value(resource: &Resource, attribute: &str, expected: &str) {
    assert!(
        matches!(
            resource.attributes.get(attribute),
            Some(Value::Concrete(ConcreteValue::String(value)))
                if value.expose_plaintext() == expected
        ),
        "expected {attribute:?} to be {expected:?}, got {:?}",
        resource.attributes.get(attribute),
    );
}

#[test]
fn refreshed_prefix_reconciliation_does_not_overlay_a_missing_current_route() {
    let mut resource = prefix_reconciliation_resource(&["name"]);
    let state = prefix_reconciliation_state_file(
        HashMap::from([(
            "name".into(),
            Value::Concrete(ConcreteValue::String("stored-name".into())),
        )]),
        None,
        &["name"],
    );
    let RefreshedPrefixStateInfo::Computed(prefixes) = refreshed_prefix_state_info(
        std::slice::from_ref(&resource),
        &Some(state),
        &HashMap::new(),
    )
    .unwrap() else {
        panic!("fixture has a state file")
    };
    identifier::reconcile_prefixed_names(std::slice::from_mut(&mut resource), &prefixes);
    assert_plain_prefix_value(&resource, "name", "generated-name-fallback");
}

#[test]
fn refreshed_prefix_reconciliation_keeps_stored_name_when_current_is_absent() {
    let mut resource = prefix_reconciliation_resource(&["name"]);
    let state_file = prefix_reconciliation_state_file(
        HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("stored-name".into())),
        )]),
        None,
        &["name"],
    );

    reconcile_prefixes_from_refreshed_current(
        &mut resource,
        &state_file,
        Current::absent(ResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "example",
            None,
        )),
    );

    assert_plain_prefix_value(&resource, "name", "stored-name");
}

#[test]
fn refreshed_prefix_reconciliation_keeps_stored_name_when_current_omits_it() {
    let mut resource = prefix_reconciliation_resource(&["name"]);
    let state_file = prefix_reconciliation_state_file(
        HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("stored-name".into())),
        )]),
        None,
        &["name"],
    );
    let id = resource.id.clone();
    let current = Current::from_state(
        State::<carina_core::resource::NoPlaceholder>::existing(id, HashMap::new())
            .with_identifier("provider-id"),
    );

    reconcile_prefixes_from_refreshed_current(&mut resource, &state_file, current);

    assert_plain_prefix_value(&resource, "name", "stored-name");
}

#[test]
fn refreshed_prefix_reconciliation_prefers_current_marker_then_current_value() {
    let pending = carina_core::resource::PendingReRead::incomplete("provider omitted name");
    let marker = carina_core::resource::PartialReadMarker::new(
        pending.clone(),
        BTreeSet::from(["name".to_string()]),
    )
    .expect("fixture marker covers one attribute");
    let state_file = prefix_reconciliation_state_file(
        HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("stored-name".into())),
        )]),
        None,
        &["name"],
    );
    let id = ResourceId::with_provider_identity("mock", "test.resource", "example", None);
    let mut current_state =
        State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
            .with_identifier("provider-id");
    current_state.partial_read = Some(marker);
    let mut marked_resource = prefix_reconciliation_resource(&["name"]);

    reconcile_prefixes_from_refreshed_current(
        &mut marked_resource,
        &state_file,
        Current::from_state(current_state),
    );

    assert!(matches!(
        marked_resource.attributes.get("name"),
        Some(Value::Deferred(DeferredValue::Unknown(
            carina_core::resource::ApplyTimeUnknown::PendingReRead(actual)
        ))) if actual == &pending
    ));

    let mut valued_resource = prefix_reconciliation_resource(&["name"]);
    let current_with_value = Current::from_state(
        State::<carina_core::resource::NoPlaceholder>::existing(
            id,
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("refreshed-name".into())),
            )]),
        )
        .with_identifier("provider-id"),
    );

    reconcile_prefixes_from_refreshed_current(
        &mut valued_resource,
        &state_file,
        current_with_value,
    );

    assert_plain_prefix_value(&valued_resource, "name", "refreshed-name");
}

#[test]
fn pre_refresh_prefix_reconciliation_uses_persisted_value_and_marker() {
    let pending = carina_core::resource::PendingReRead::read_failed("read failed");
    let marker = carina_core::resource::PartialReadMarker::new(
        pending.clone(),
        BTreeSet::from(["alias".to_string()]),
    )
    .expect("fixture marker covers one attribute");
    let state_file = prefix_reconciliation_state_file(
        HashMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("stored-name".into())),
        )]),
        Some(marker),
        &["name", "alias"],
    );
    let mut resources = vec![prefix_reconciliation_resource(&["name", "alias"])];

    reconcile_prefixed_names(&mut resources, &Some(state_file)).unwrap();

    assert_plain_prefix_value(&resources[0], "name", "stored-name");
    assert!(matches!(
        resources[0].attributes.get("alias"),
        Some(Value::Deferred(DeferredValue::Unknown(
            carina_core::resource::ApplyTimeUnknown::PendingReRead(actual)
        ))) if actual == &pending
    ));
}

struct RegionIdentityFactory;

impl carina_core::provider::ProviderFactory for RegionIdentityFactory {
    fn name(&self) -> &str {
        "awscc"
    }

    fn display_name(&self) -> &str {
        "AWSCC region identity test provider"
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
    ) -> carina_core::provider::BoxFuture<
        '_,
        carina_core::provider::ProviderResult<carina_core::provider::UnboundProvider>,
    > {
        Box::pin(async {
            Ok(carina_core::provider::UnboundProvider::new(Box::new(
                ConfiguredBuiltinMock::new(
                    carina_provider_mock::MockBehavior::default(),
                    carina_provider_mock::MockScope::memory(),
                )
                .create_provider()
                .into_inner_for_test(),
            )
                as Box<dyn carina_core::provider::Provider>))
        })
    }

    fn create_normalizer(
        &self,
        _config: &carina_core::provider::ProviderSession,
    ) -> carina_core::provider::BoxFuture<
        '_,
        carina_core::provider::ProviderResult<Box<dyn carina_core::provider::ProviderNormalizer>>,
    > {
        Box::pin(async {
            Ok(Box::new(carina_core::provider::NoopNormalizer)
                as Box<dyn carina_core::provider::ProviderNormalizer>)
        })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            carina_core::schema::ValidatedConfigSchema::validate(BTreeMap::from([(
                "region".to_string(),
                PatternAttributeType::enum_(
                    carina_core::schema::TypeIdentity::new(
                        Some("aws"),
                        Vec::<String>::new(),
                        "Region",
                    ),
                    Some(vec!["ap-northeast-1".to_string()]),
                    vec![("ap-northeast-1".to_string(), "ap_northeast_1".to_string())],
                    None,
                    None,
                ),
            )]))
            .expect("test provider config schema must be valid"),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            vec![
                PatternResourceSchema::new("ec2.Route").attribute(
                    PatternAttributeSchema::optional(
                        "route_table_id",
                        PatternAttributeType::string(),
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

    fn identity_attributes(&self) -> Vec<&str> {
        vec!["region"]
    }
}

fn region_identity_ctx() -> WiringContext {
    WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(RegionIdentityFactory)],
        &[],
    )
}

fn region_provider_config(raw_region: &str) -> carina_core::parser::ExpandedProviderConfig {
    ProviderConfig {
        name: "awscc".to_string(),
        attributes: {
            let attributes: indexmap::IndexMap<String, Value> = indexmap::indexmap! {
                "region".to_string() => Value::Concrete(ConcreteValue::enum_identifier(raw_region)),
            };
            attributes.try_into().unwrap()
        },
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    }
}

fn anonymous_route_resource() -> Resource {
    let mut resource = Resource::pending_with_provider("awscc", "ec2.Route", None);
    resource.set_attr(
        "route_table_id".to_string(),
        Value::Concrete(ConcreteValue::String("rtb-123".into())),
    );
    resource
}

fn two_anonymous_loop_collision_file() -> carina_core::parser::ParsedFile {
    carina_core::parser::parse_file(
        "for subnet in ['same', 'same'] {\n  awscc.ec2.SubnetRouteTableAssociation { route_table_id = 'rtb-a' subnet_id = subnet }\n}\n\
         for subnet in ['same', 'same'] {\n  awscc.ec2.SubnetRouteTableAssociation { route_table_id = 'rtb-b' subnet_id = subnet }\n}\n",
        std::path::Path::new("aggregate.crn"),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("two-loop identity fixture parses")
}

fn assert_two_loop_identity_aggregate(error: AppError) {
    let rendered = error.to_string();
    assert!(
        matches!(
            error,
            AppError::AnonymousIdentity(
                carina_core::identifier::AnonymousIdentityError::Aggregate(_)
            )
        ),
        "identity failures must retain the typed aggregate: {rendered}",
    );
    assert!(rendered.contains("at aggregate.crn:1"), "{rendered}");
    assert!(rendered.contains("at aggregate.crn:4"), "{rendered}");
}

#[test]
fn file_deferred_expansion_target_reports_all_anonymous_identity_errors() {
    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let mut parsed = two_anonymous_loop_collision_file()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("identity fixture has no leftover parser placeholders");

    let error = <carina_core::parser::ExpandedParsedFile as DeferredExpansionTarget<
        carina_core::parser::ExpandedParsedExportParam,
    >>::compute_anonymous_identifiers(&mut parsed, &ctx, &[])
    .expect_err("both loop collisions must fail identity assignment");

    assert_two_loop_identity_aggregate(error);
}

#[test]
fn canonical_pair_deferred_expansion_target_reports_all_anonymous_identity_errors() {
    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let parsed = two_anonymous_loop_collision_file();
    let mut pair = canonical_pair(
        &parsed,
        parsed.resources.clone(), // allow: direct — plan-time reconciliation
        ctx.schemas(),
    );

    let error = <CanonicalResourcePair<carina_core::parser::ExpandedParsedExportParam> as DeferredExpansionTarget<
        carina_core::parser::ExpandedParsedExportParam,
    >>::compute_anonymous_identifiers(&mut pair, &ctx, &[])
    .expect_err("both pair-owned loop collisions must fail identity assignment");

    assert_two_loop_identity_aggregate(error);
}

#[test]
fn late_anonymous_identity_resolution_reports_all_typed_identity_errors() {
    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let parsed = two_anonymous_loop_collision_file()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("identity fixture has no leftover parser placeholders");
    let (mut resources, _) = build_resource_views_pair_for_test(
        canonical_unresolved(parsed.resources, ctx.schemas()),
        None::<&StateFile>,
        LivePreApplyInputs {
            managed: &[],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
    )
    .expect("identity fixture has no unresolved references");
    let claims = StateBlockClaims::empty();
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::new(),
        orphans: Orphans::new(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([]),
    };
    let comparison_provider =
        comparison_provider_for_resources(ctx.schemas(), resources.resources());
    let deferred_for =
        carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]);

    let result = reconcile_late_anonymous_identities(
        &ctx,
        LateAnonymousIdentityInputs {
            resources: &mut resources,
            deferred_for: &deferred_for,
            addressed: &mut addressed,
            data_sources: &[],
            state_file: None,
            state_block_claims: &claims,
            providers: &[],
            comparison_provider: &comparison_provider,
        },
    );
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("late identity assignment must retain both loop failures"),
    };

    assert_two_loop_identity_aggregate(error);
}

#[test]
fn late_anonymous_identity_resolution_reports_all_unavailable_provider_schemas() {
    let ctx =
        WiringContext::new_for_test(&crate::test_support::TestCommandRuntime::new(), vec![], &[]);
    let (mut resources, _) = build_resource_views_pair_for_test(
        canonical_unresolved(
            vec![
                Resource::pending_with_provider("aws", "s3.Bucket", None),
                Resource::pending_with_provider("aws", "s3.Bucket", None),
                Resource::pending_with_provider("awscc", "ec2.Vpc", Some("secondary".to_string())),
            ],
            ctx.schemas(),
        ),
        None::<&StateFile>,
        LivePreApplyInputs {
            managed: &[],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
    )
    .expect("schema-less test resource has no references to resolve");
    let claims = StateBlockClaims::empty();
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::new(),
        orphans: Orphans::new(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([]),
    };
    let comparison_provider =
        comparison_provider_for_resources(ctx.schemas(), resources.resources());
    let deferred_for =
        carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]);

    let result = reconcile_late_anonymous_identities(
        &ctx,
        LateAnonymousIdentityInputs {
            resources: &mut resources,
            deferred_for: &deferred_for,
            addressed: &mut addressed,
            data_sources: &[],
            state_file: None,
            state_block_claims: &claims,
            providers: &[],
            comparison_provider: &comparison_provider,
        },
    );

    let error = match result {
        Ok(_) => panic!("schema-less anonymous resource must not receive a fallback identity"),
        Err(error) => error,
    };
    assert!(matches!(error, AppError::Config(_)), "got {error:?}");
    assert_eq!(
        error.to_string(),
        "2 anonymous aws.s3.Bucket resources need provider 'aws', which is not declared or could not be loaded; declare provider 'aws' so its schema is available\n\
         anonymous awscc.ec2.Vpc resource needs provider instance 'secondary' of 'awscc', which is not declared or could not be loaded; declare provider 'awscc' so its schema is available",
    );
    assert!(
        resources
            .resources()
            .iter()
            .all(|resource| resource.id.identity_str().is_none()),
        "the error path must leave every anonymous identity pending",
    );
}

#[test]
fn late_anonymous_reconciliation_sees_early_move_target_and_leaves_other_orphan() {
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let desired = Resource::with_provider(
        "awscc",
        "ec2.SubnetRouteTableAssociation",
        test_identity("fresh_late_identity"),
        None,
    )
    .with_attribute(
        "route_table_id",
        Value::Concrete(ConcreteValue::String("rtb-private".into())),
    )
    .with_attribute(
        "subnet_id",
        Value::Concrete(ConcreteValue::String("subnet-a".into())),
    );
    let (mut resources, _) = build_resource_views_pair_for_test(
        canonical_unresolved(vec![desired], ctx.schemas()),
        None::<&StateFile>,
        LivePreApplyInputs {
            managed: &[],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
    )
    .expect("late-reconciliation fixture has no unresolved live references");

    let early_source_name = "ec2_subnet_route_table_association_11111111";
    let other_orphan_name = "ec2_subnet_route_table_association_22222222";
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(association_state(
            early_source_name,
            "rtb-private",
            "subnet-a",
        ))
        .expect("test state setup must be valid");
    state_file
        .upsert_resource(association_state(
            other_orphan_name,
            "rtb-private",
            "subnet-b",
        ))
        .expect("test state setup must be valid");

    let desired_id = ResolvedResourceId::new(resources.resources()[0].id.clone());
    let early_source_id = ResolvedResourceId::with_provider_identity(
        "awscc",
        "ec2.SubnetRouteTableAssociation",
        test_identity(early_source_name),
        None,
    );
    let other_orphan_id = ResolvedResourceId::with_provider_identity(
        "awscc",
        "ec2.SubnetRouteTableAssociation",
        test_identity(other_orphan_name),
        None,
    );
    let desired_ids = HashSet::from([desired_id.as_inner().clone()]);
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::new(),
        orphans: state_file.build_orphans(&desired_ids).into_plan_orphans(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([]),
    };
    let claims = StateBlockClaims::empty();
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: resources.resources(),
            data_sources: &[],
        },
    );
    let early_moves = reconcile_anonymous_identifiers_with_ctx(
        &ctx,
        resources.resources(),
        &[],
        &state_view,
        &claims,
    );
    assert_eq!(
        detected_move_identity_pairs(&early_moves),
        vec![(
            early_source_name.to_string(),
            desired_id.identity_str().to_string(),
        )],
        "the unique full match must win over the partial-match orphan",
    );
    apply_detected_resource_moves(
        &mut addressed,
        early_moves,
        Some(&state_file),
        MoveOverlapPolicy::ComposeForward,
    )
    .expect("early move must re-key its orphan state");
    let early_pair = (early_source_id, desired_id.clone());
    assert_eq!(
        move_endpoints(&addressed.moved_pairs).as_slice(),
        std::slice::from_ref(&early_pair)
    );
    assert!(addressed.orphans.contains_key(other_orphan_id.as_inner()));
    let comparison_provider =
        comparison_provider_for_resources(ctx.schemas(), resources.resources());
    let deferred_for =
        carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]);

    let state_file = loaded_state_for_test(&state_file);
    reconcile_late_anonymous_identities(
        &ctx,
        LateAnonymousIdentityInputs {
            resources: &mut resources,
            deferred_for: &deferred_for,
            addressed: &mut addressed,
            data_sources: &[],
            state_file: Some(&state_file),
            state_block_claims: &claims,
            providers: &[],
            comparison_provider: &comparison_provider,
        },
    )
    .expect("late anonymous identity must resolve");

    assert_eq!(
        move_endpoints(&addressed.moved_pairs).as_slice(),
        &[early_pair],
        "the projected early destination must make late reconciliation a no-op"
    );
    assert!(
        addressed.orphans.contains_key(other_orphan_id.as_inner()),
        "the other matching row must remain an orphan and therefore a Delete candidate",
    );
}

#[test]
fn late_anonymous_reconciliation_composes_from_projected_source_to_new_hash() {
    use carina_state::state::StateFile;

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let origin_name = "ec2_subnet_route_table_association_11111111";
    let early_name = "ec2_subnet_route_table_association_22222222";
    let late_name = "ec2_subnet_route_table_association_33333333";
    let desired = Resource::with_provider(
        "awscc",
        "ec2.SubnetRouteTableAssociation",
        test_identity(early_name),
        None,
    )
    .with_attribute(
        "route_table_id",
        Value::Concrete(ConcreteValue::String("rtb-private".into())),
    )
    .with_attribute(
        "subnet_id",
        Value::Concrete(ConcreteValue::String("subnet-a".into())),
    );
    let (mut resources, _) = build_resource_views_pair_for_test(
        canonical_unresolved(vec![desired], ctx.schemas()),
        None::<&StateFile>,
        LivePreApplyInputs {
            managed: &[],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
    )
    .expect("late-reconciliation fixture has no unresolved live references");

    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(association_state(origin_name, "rtb-private", "subnet-a"))
        .expect("test state setup must be valid");

    let origin_id = ResolvedResourceId::with_provider_identity(
        "awscc",
        "ec2.SubnetRouteTableAssociation",
        test_identity(origin_name),
        None,
    );
    let early_id = ResolvedResourceId::new(resources.resources()[0].id.clone());
    let desired_ids = HashSet::from([early_id.as_inner().clone()]);
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::new(),
        orphans: state_file.build_orphans(&desired_ids).into_plan_orphans(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([]),
    };
    let claims = StateBlockClaims::empty();
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: resources.resources(),
            data_sources: &[],
        },
    );
    let early_moves = reconcile_anonymous_identifiers_with_ctx(
        &ctx,
        resources.resources(),
        &[],
        &state_view,
        &claims,
    );
    apply_detected_resource_moves(
        &mut addressed,
        early_moves,
        Some(&state_file),
        MoveOverlapPolicy::ComposeForward,
    )
    .expect("early move must re-key its orphan state");
    assert_eq!(
        move_endpoints(&addressed.moved_pairs).as_slice(),
        &[(origin_id.clone(), early_id.clone())]
    );

    resources.resources_mut()[0].id = ResourceId::with_provider_identity(
        "awscc",
        "ec2.SubnetRouteTableAssociation",
        test_identity(late_name),
        None,
    );
    let late_id = ResolvedResourceId::new(resources.resources()[0].id.clone());
    let comparison_provider =
        comparison_provider_for_resources(ctx.schemas(), resources.resources());
    let deferred_for =
        carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]);

    let state_file = loaded_state_for_test(&state_file);
    reconcile_late_anonymous_identities(
        &ctx,
        LateAnonymousIdentityInputs {
            resources: &mut resources,
            deferred_for: &deferred_for,
            addressed: &mut addressed,
            data_sources: &[],
            state_file: Some(&state_file),
            state_block_claims: &claims,
            providers: &[],
            comparison_provider: &comparison_provider,
        },
    )
    .expect("late reconciliation must extend the early move chain");

    assert_eq!(
        move_endpoints(&addressed.moved_pairs).as_slice(),
        &[(origin_id, late_id.clone())]
    );
    assert!(addressed.managed_current.contains_key(late_id.as_inner()));
    assert!(!addressed.managed_current.contains_key(early_id.as_inner()));
}

#[test]
fn late_anonymous_identity_reconciliation_moves_deferred_legacy_row() {
    use carina_state::state::{ResourceState, StateFile};

    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(AssociationCreateOnlyFactory)],
        &[],
    );
    let parsed = parse(
        "let upstream = upstream_state { source = '../upstream' }\n\
         for key, subnet in upstream.subnets {\n\
           awscc.ec2.SubnetRouteTableAssociation {\n\
             route_table_id = 'rtb-private'\n\
             subnet_id = subnet\n\
           }\n\
         }\n",
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("deferred map loop parses")
    .into_expanded(
        &carina_core::schema::SchemaRegistry::new(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("deferred map-loop fixture has no parser placeholders");
    let iterables = carina_core::binding_index::IterableBindings::from_upstream_only(
        carina_core::upstream_exports::remote_bindings_for_test(HashMap::from([(
            "upstream".into(),
            HashMap::from([(
                "subnets".into(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "alpha".into(),
                    Value::Concrete(ConcreteValue::String("subnet-a".into())),
                )]))),
            )]),
        )])),
    );
    let children = carina_core::validation::deferred_types::with_session_for_test(
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        |session| {
            let mut file = carina_core::parser::ExpandedParsedFile::default();
            file.replace_deferred_for_expressions(
                carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                    parsed.deferred_for_expressions()[0].clone(),
                ]),
            );
            file.expand_deferred_for_expressions(&iterables, session)
                .map(|()| file.resources)
        },
    )
    .expect("planning-time upstream map expands");
    assert_eq!(children[0].id.identity_str(), None);

    let (mut resources, _) = build_resource_views_pair_for_test(
        canonical_unresolved(children, ctx.schemas()),
        None::<&StateFile>,
        LivePreApplyInputs {
            managed: &[],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
    )
    .expect("expanded deferred child has no unresolved references");

    let legacy = ResourceState::try_applied(
        "ec2.SubnetRouteTableAssociation",
        test_identity("_subnets.alpha"),
        "awscc",
        "legacy-provider-id",
    )
    .expect("non-empty provider id");
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(legacy)
        .expect("legacy deferred row");
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::new(),
        orphans: state_file
            .build_orphans(&HashSet::new())
            .into_plan_orphans(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        prev_explicit: HashMap::new(),
        moved_pairs: resolved_move_pairs_for_test([]),
    };
    let claims = StateBlockClaims::empty();
    let comparison_provider =
        comparison_provider_for_resources(ctx.schemas(), resources.resources());
    let deferred_for =
        carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]);

    let state_file = loaded_state_for_test(&state_file);
    reconcile_late_anonymous_identities(
        &ctx,
        LateAnonymousIdentityInputs {
            resources: &mut resources,
            deferred_for: &deferred_for,
            addressed: &mut addressed,
            data_sources: &[],
            state_file: Some(&state_file),
            state_block_claims: &claims,
            providers: &[],
            comparison_provider: &comparison_provider,
        },
    )
    .expect("late anonymous identity and exact migration resolve");

    let destination = resources.resources()[0]
        .id
        .identity_str()
        .expect("late identity assigned")
        .to_string();
    assert_eq!(
        addressed
            .moved_pairs
            .iter()
            .map(|edge| (
                edge.from().identity_str().to_string(),
                edge.to().identity_str().to_string(),
            ))
            .collect::<Vec<_>>(),
        vec![("_subnets.alpha".to_string(), destination)],
    );
}

#[test]
fn compute_anonymous_identifiers_with_ctx_canonicalizes_provider_config_identity_enums() {
    let ctx = region_identity_ctx();
    let providers_awscc = vec![region_provider_config("awscc.Region.ap_northeast_1")];
    let providers_aws = vec![region_provider_config("aws.Region.ap_northeast_1")];

    let mut resources_awscc = vec![anonymous_route_resource()];
    let mut resources_aws = vec![anonymous_route_resource()];
    let canonical_awscc = carina_core::value::canonicalize_resources_with_schemas(
        &mut resources_awscc,
        ctx.schemas(),
    )
    .unwrap();
    let errors = compute_anonymous_identifiers_with_ctx(&ctx, canonical_awscc, &providers_awscc);
    assert!(errors.is_empty(), "awscc spelling errors: {errors:?}");
    let canonical_aws =
        carina_core::value::canonicalize_resources_with_schemas(&mut resources_aws, ctx.schemas())
            .unwrap();
    let errors = compute_anonymous_identifiers_with_ctx(&ctx, canonical_aws, &providers_aws);
    assert!(errors.is_empty(), "aws spelling errors: {errors:?}");

    assert_eq!(
        resources_awscc[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        resources_aws[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        "provider config region spelling must canonicalize before anonymous hash"
    );
}

#[test]
fn detected_anonymous_to_named_moves_canonicalize_provider_config_identity_enums() {
    use carina_state::state::{ResourceState, StateFile};

    let ctx = region_identity_ctx();
    let providers_awscc = vec![region_provider_config("awscc.Region.ap_northeast_1")];
    let providers_aws = vec![region_provider_config("aws.Region.ap_northeast_1")];

    let mut anonymous = vec![anonymous_route_resource()];
    let canonical_anonymous =
        carina_core::value::canonicalize_resources_with_schemas(&mut anonymous, ctx.schemas())
            .unwrap();
    let errors =
        compute_anonymous_identifiers_with_ctx(&ctx, canonical_anonymous, &providers_awscc);
    assert!(errors.is_empty(), "anonymous setup errors: {errors:?}");
    let old_name = anonymous[0]
        .id
        .identity_str()
        .expect("resolved identity")
        .to_string();

    let mut named = anonymous_route_resource();
    named.id = ResourceId::with_provider_identity("awscc", "ec2.Route", "route", None);
    named.binding = Some(absolute_binding("route"));
    let resources = vec![named.clone()];
    let candidates = resources
        .iter()
        .map(|resource| resource.id.clone())
        .collect();

    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(
            ResourceState::try_applied("ec2.Route", test_identity(&old_name), "awscc", "route-123")
                .expect("fixture identifier is non-empty"),
        )
        .expect("test state setup must be valid");
    let desired_ids = HashSet::from([named.id.clone()]);
    let mut addressed = AddressedState {
        refresh_rows: RefreshRows::default(),
        managed_current: HashMap::new(),
        orphans: state_file.build_orphans(&desired_ids).into_plan_orphans(),
        prev_explicit: HashMap::new(),
        saved_attrs: crate::empty_lifted_saved_attrs(),
        moved_pairs: resolved_move_pairs_for_test([]),
    };
    let state_view = AnonymousReconciliationStateView::for_test(
        &ctx,
        &state_file,
        &resolved_move_pairs_for_test([]),
        AnonymousIdentityDeclarations {
            managed: &resources,
            data_sources: &[],
        },
    );
    let detection = detect_anonymous_to_named_moves_with_ctx(
        &ctx,
        &resources,
        &candidates,
        &providers_aws,
        &state_view,
        &carina_core::identifier::StateBlockClaims::empty(),
        &identifier::AnonymousToNamedClaimedOrigins::default(),
    )
    .unwrap();
    let (moves, contests) = detection.into_parts();
    assert!(contests.is_empty());
    apply_detected_resource_moves(
        &mut addressed,
        moves,
        Some(&state_file),
        MoveOverlapPolicy::ComposeForward,
    )
    .unwrap();

    assert_eq!(
        move_endpoints(&addressed.moved_pairs).as_slice(),
        &[(
            ResolvedResourceId::with_provider_identity(
                "awscc",
                "ec2.Route",
                test_identity(&old_name),
                None,
            ),
            ResolvedResourceId::new(named.id.clone())
        )],
        "provider config region spelling must canonicalize before rename simhash"
    );
    assert!(addressed.orphans.is_empty());
    let current = addressed
        .managed_current
        .get(&named.id)
        .expect("renamed state");
    let state = match current {
        Current::Absent(state) => state.state(),
        Current::Present(present) => present.state(),
        Current::MissingIdentifier(state) => state.state(),
        Current::CreateInFlight(pending) => {
            panic!("renamed test state unexpectedly remained in flight: {pending:?}")
        }
        Current::CreateOutcomeUnknown(unknown) => {
            panic!("renamed test state unexpectedly became outcome unknown: {unknown:?}")
        }
    };
    assert_eq!(state.identifier.as_deref(), Some("route-123"));
}

// Smoke test for the provider/composition wrappers and the typed module-call
// checker on empty input.
#[test]
fn module_checker_and_provider_wrappers_accept_empty_input() {
    let ctx =
        WiringContext::new_for_test(&crate::test_support::TestCommandRuntime::new(), vec![], &[]);
    let authored = crate::test_support::parsed_fixture("");
    let parsed = resolve_file_for_test(authored.clone());
    let provider_ctx = ctx.provider_context();

    let errors = validate_provider_region_with_ctx(&ctx, &authored);
    assert!(errors.is_empty(), "provider_region: got {errors:?}");

    let module_signatures = carina_core::module_resolver::ResolvedModuleSignatures::new();
    let configuration = carina_core::config_loader::load_buffer_configuration(
        &authored,
        ctx.schemas(),
        provider_ctx.as_provider_context(),
        carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
    );
    let binding_use_report = carina_core::validation::check_bare_binding_uses(
        &carina_core::validation::ValidationTypeContext::new(
            configuration.judged(),
            provider_ctx,
            &module_signatures,
        ),
    );
    let bindings = carina_core::binding_index::BindingIndex::from_parsed_with_module_signatures(
        &authored,
        ctx.schemas(),
        &module_signatures,
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    );
    let findings =
        carina_core::validation::deferred_types::with_session_for_test(provider_ctx, |session| {
            carina_core::validation::check_module_calls(
                carina_core::validation::ModuleCallCheckInput {
                    authored: &authored,
                    semantic: Some(&authored),
                    base_dir: Some(
                        &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                    ),
                    imported_signatures: &module_signatures,
                    provider_context: session,
                    schemas: ctx.schemas(),
                    binding_use_report: &binding_use_report,
                    bindings: &bindings,
                    reference_checks: carina_core::validation::ModuleCallReferenceChecks::Enabled,
                },
            )
            .map(carina_core::test_utils::ordinary_sink_findings_for_test)
            .unwrap()
        });
    assert!(findings.is_empty(), "module_calls: got {findings:?}");

    let errors = validate_composition_ref_types_with_ctx(&ctx, &parsed);
    assert!(errors.is_empty(), "composition_ref_types: got {errors:?}");
}

// carina#3913: read_with_retry accepts only a validated provider identifier,
// so a caller cannot accidentally turn a missing identifier into an
// identity-less provider read.
#[cfg(test)]
mod read_with_retry_identifier_tests {
    use super::*;
    use carina_core::provider::{ProviderResult, ReadRequest};
    use carina_core::resource::State;
    use futures::future::BoxFuture;
    use std::sync::Mutex;

    /// A provider whose `read` records every invocation. Used to verify
    /// that `read_with_retry` does *not* call into the provider when
    /// `identifier` is None.
    struct RecordingProvider {
        calls: Mutex<Vec<(ResourceId, String)>>,
    }

    impl RecordingProvider {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl Provider for RecordingProvider {
        fn name(&self) -> &str {
            "recording"
        }

        fn read(
            &self,
            id: &ResourceId,
            identifier: &AppliedIdentifier,
            _request: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
            self.calls
                .lock()
                .unwrap()
                .push((id.clone(), identifier.as_str().to_string()));
            let id = id.clone();
            let identifier = identifier.clone();
            Box::pin(async move {
                Ok(ReadOutcome::found(
                    AppliedState::new(id, identifier.as_str(), HashMap::new())
                        .expect("typed read identifier is non-empty"),
                ))
            })
        }

        fn read_data_source(
            &self,
            resource: &carina_core::provider::ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<State>> {
            let id = resource.id.clone();
            Box::pin(
                async move { Ok(State::<carina_core::resource::NoPlaceholder>::not_found(id)) },
            )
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
            Box::pin(async move {
                Ok(attempt
                    .issued(
                        AppliedIdentifier::new("recording-id")
                            .expect("fixture identifier is non-empty"),
                        Sent::AllRequestAttributes,
                    )
                    .succeeded(HashMap::new()))
            })
        }

        unexpected_resume_create!();

        fn update(
            &self,
            id: &ResourceId,
            identifier: &carina_core::provider::AppliedIdentifier,
            _request: carina_core::provider::UpdateRequest,
            _attempt: carina_core::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UpdateOutcome>> {
            let id = id.clone();
            let identifier = identifier.to_string();
            Box::pin(async move {
                Ok(carina_core::provider::UpdateOutcome::success(
                    AppliedState::new(id, identifier, HashMap::new())
                        .expect("provider input identifier is non-empty"),
                ))
            })
        }

        fn delete(
            &self,
            _attempt: carina_core::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn read_with_retry_forwards_validated_identifier() {
        let provider = RecordingProvider::new();
        let provider = std::sync::Arc::new(provider);
        let id = ResourceId::with_provider_identity("awscc", "iam.Role", "existing", None);
        let identifier = crate::fixture_applied_identifier("AROABC123");

        let _state = read_with_retry(
            &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
            &crate::test_support::refresh_target(&id, &identifier),
        )
        .await
        .unwrap();

        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "provider.read must be called exactly once");
        assert_eq!(calls[0].1, "AROABC123");
    }
}

// ---------------------------------------------------------------------
// carina#3132 PR-1: `expand_same_config_deferred_for` — the pure
// post-refresh expansion the plan path calls. Tested with a hand-built
// post-refresh managed current state (the documented refresh-phase output);
// `create_plan_from_parsed_with_upstream_with_ctx` invokes this exact function,
// so this is the real plan-path expansion, not a transform in
// isolation (cf. MEMORY "unit-test path ≠ apply path").
//
// `--refresh=false` needs no dedicated case here: the pure function is
// refresh-agnostic (it expands against whatever managed-current map it is
// given — cached-state and live-refresh are the same input shape, both
// covered below). The only refresh-specific code is the child-state
// restore in `create_plan_from_parsed_with_upstream_with_ctx`, which routes the
// new children through the *same* `sf.build_state_for_resource` /
// `State::not_found` path the original resources already use under
// `--refresh=false` (via the shared `children()` filter).
// ---------------------------------------------------------------------
#[test]
fn deferred_template_binding_match_requires_single_numeric_index() {
    use carina_core::differ::binding_matches_deferred_template;
    let target = carina_core::parser::DeferredForTarget::bound(
        carina_core::resource::absolute_binding_address_for_test("validation_records"),
    )
    .expect("fixture binding is valid");
    assert!(binding_matches_deferred_template(
        &absolute_binding("validation_records[0]"),
        &target
    ));
    assert!(binding_matches_deferred_template(
        &absolute_binding("validation_records[42]"),
        &target
    ));
    assert!(!binding_matches_deferred_template(
        &absolute_binding("validation_records[]"),
        &target
    ));
    assert!(!binding_matches_deferred_template(
        &absolute_binding("validation_records[abc]"),
        &target
    ));
    assert!(!binding_matches_deferred_template(
        &absolute_binding("validation_records[0][1]"),
        &target
    ));
}

async fn plan_deferred_for_with_state_block(
    state_block: &str,
    keep_other_child: bool,
) -> Result<Plan, AppError> {
    use carina_core::parser::ProviderContext;

    let source = format!(
        r#"
provider aws {{}}

let cert = aws.acm.Certificate {{
    domain_name = "r.example.com"
    validation_method = "DNS"
}}

let records = for (_, opt) in cert.domain_validation_options {{
    aws.route53.RecordSet {{
        name = opt.resource_record.name
        type = "CNAME"
        resource_records = [opt.resource_record.value]
    }}
}}

{state_block}
"#,
    );
    let parsed = parse(
        &source,
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("parse state-block fixture");
    let expanded = parsed
        .clone()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .unwrap();
    assert_eq!(expanded.deferred_for_expressions().len(), 1);

    let mut state_file = StateFile::new();
    for index in 0..=usize::from(keep_other_child) {
        let child = format!("records[{index}]");
        let mut row = carina_state::ResourceState::try_applied(
            "route53.RecordSet",
            test_identity(child.clone()),
            "aws",
            format!("old-record-{index}"),
        )
        .unwrap();
        row.binding = Some(absolute_binding(&child));
        state_file.upsert_resource(row).unwrap();
    }
    let state_file = Some(state_file);
    let provider_configs = resolved_provider_configs(&parsed);
    let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(DeferredForCollisionFactory)],
        provider_configs.as_provider_configs(),
    );
    let StateBlockResolution { claims, targets } = resolve_state_blocks(
        &expanded.state_blocks,
        &state_file,
        &expanded.resources,
        expanded.deferred_for_expressions(),
    );
    let canonical_resources = canonical_pair(
        &parsed,
        parsed.resources.clone(), // allow: direct — plan-time reconciliation
        wiring.context().schemas(),
    );
    let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);

    // Use the production post-expansion path: create_plan_with_cascades,
    // then finish's state-block callback, then deferred-effect emission.
    let planned = create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        &provider_configs,
        &carina_state::ObservedStateFile::for_test((state_file).clone()),
        false,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(std::collections::BTreeMap::new()),
        &claims,
        &targets,
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await?;
    let plan = planned.into_context_for_test().plan;
    assert!(plan.errors().is_empty(), "{:#?}", plan.errors());
    assert_eq!(plan.effects().len(), 3, "{:#?}", plan.effects());
    assert!(
        matches!(&plan.effects()[0], Effect::Create(resource) if resource.binding.as_ref().map(|binding| binding.as_str()) == Some("cert"))
    );
    assert!(
        !plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Delete { .. })),
        "state-block deletes must be suppressed and any other child delete absorbed: {:#?}",
        plan.effects(),
    );

    let deferred = plan
        .effects()
        .iter()
        .find(|effect| {
            matches!(
                effect,
                Effect::DeferredCreate(_) | Effect::DeferredReplace(_)
            )
        })
        .expect("retained loop must emit a deferred effect");
    let template = if keep_other_child {
        let Effect::DeferredReplace(payload) = deferred else {
            panic!(
                "the remaining child needs a deferred replacement: {:#?}",
                plan.effects()
            )
        };
        assert_eq!(payload.deletes.len(), 1);
        assert_eq!(payload.deletes[0].id.identity().as_str(), "records[1]");
        assert_eq!(payload.deletes[0].identifier.as_str(), "old-record-1");
        assert_eq!(
            payload.deletes[0]
                .binding
                .as_ref()
                .map(|binding| binding.as_str()),
            Some("records[1]")
        );
        &payload.template
    } else {
        let Effect::DeferredCreate(payload) = deferred else {
            panic!(
                "suppressing the only prior child leaves a deferred create: {:#?}",
                plan.effects()
            )
        };
        &payload.template
    };
    assert_eq!(template.target().bound_binding(), Some("records"));
    assert!(
        matches!(
            plan.effects().last(),
            Some(Effect::DeferredCreate(_) | Effect::DeferredReplace(_))
        ),
        "deferred effects must follow state-block effects: {:#?}",
        plan.effects()
    );
    Ok(plan.as_plan().clone())
}

#[tokio::test]
async fn removed_block_deferred_child_collision_is_rejected_before_deferred_emission() {
    for keep_other_child in [false, true] {
        let result = plan_deferred_for_with_state_block(
            r#"removed { from = aws.route53.RecordSet "records[0]" }"#,
            keep_other_child,
        )
        .await;
        assert_collision_contains(
            result.map(|_| ()),
            "removed block from aws.route53.RecordSet records[0] collides with desired resource aws.route53.RecordSet records[0]: applying this plan would both upsert and clean up the same resource id",
        );
    }
}

#[tokio::test]
async fn moved_source_deferred_child_collision_is_rejected_before_deferred_emission() {
    for keep_other_child in [false, true] {
        let result = plan_deferred_for_with_state_block(
            r#"moved {
                from = aws.route53.RecordSet "records[0]"
                to = aws.route53.RecordSet "retired"
            }"#,
            keep_other_child,
        )
        .await;
        assert_collision_contains(
            result.map(|_| ()),
            "moved/rename pair from aws.route53.RecordSet records[0] collides with a desired resource: applying this plan would both upsert and clean up the same resource id",
        );
    }
}

mod expand_same_config_deferred_for_tests {
    use super::*;
    use carina_core::binding_index::WaitAliasSpec;
    use carina_core::parser::{ProviderContext, WarningKind};
    use carina_core::resource::{ApplyTimeUnknown, ConcreteValue, DeferredValue, State, Value};
    use std::collections::{HashMap, HashSet};

    fn parse_resolved(
        input: &str,
        config: &ProviderContext,
    ) -> Result<carina_core::parser::ModuleResolvedParsedFile, Box<dyn std::error::Error>> {
        let parsed = parse(input, config)?;
        carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                carina_core::module_resolver::resolve_modules_providerless(
                    carina_core::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                    &carina_core::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                    session,
                    carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
                )
                .map_err(Box::<dyn std::error::Error>::from)
            },
        )
    }

    /// `let cert` (same-config) + a `for` over its provider-read
    /// `account_ids`, plus a plain independent resource so re-sort
    /// stability has something to preserve order against.
    ///
    /// The loop body uses the **bare** loop variable (`target = id`).
    /// Chained loop-var field access (`opt.resource_record.name`) is
    /// covered separately by
    /// `chained_loop_var_field_access_resolves_post_expansion` below
    /// (carina#3136).
    const SRC: &str = r#"
        let cert = aws.acm.Certificate {
            domain_name       = "registry.example.com"
            validation_method = "DNS"
        }

        aws.ec2.Vpc {
            name       = "anchor"
            cidr_block = "10.0.0.0/16"
        }

        for (_, id) in cert.account_ids {
            aws.sso.Assignment {
                instance_arn = "arn:aws:sso:::instance/ssoins-1"
                target_id    = id
                target_type  = "AWS_ACCOUNT"
            }
        }
    "#;

    /// Build managed current state as the refresh phase would: the parsed
    /// `cert` resource's own id → an existing State carrying the
    /// provider-read list attribute the loop iterates.
    fn states_with_cert<D, B: carina_core::resource::BindingAddress>(
        parsed: &carina_core::parser::File<
            carina_core::parser::ParsedExportParam<ParserPlaceholder, B>,
            ParserPlaceholder,
            ParserPlaceholder,
            D,
            B,
        >,
        attr: &str,
        value: Value,
    ) -> HashMap<ResourceId, State> {
        let cert = parsed
            .resources
            .iter()
            .find(|r| r.binding.as_ref().map(|binding| binding.as_str()) == Some("cert"))
            .expect("parsed cert resource");
        let mut attrs = HashMap::new();
        attrs.insert(attr.to_string(), value);
        let mut states = HashMap::new();
        states.insert(
            cert.id.clone(),
            State::<carina_core::resource::NoPlaceholder>::existing(cert.id.clone(), attrs)
                .with_identifier("cert-id"),
        );
        states
    }

    fn account_ids() -> Value {
        Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("111111111111".into())),
            Value::Concrete(ConcreteValue::String("222222222222".into())),
        ]))
    }

    fn unknown_account_ids() -> Value {
        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            carina_core::resource::PendingReRead::not_found(),
        )))
    }

    #[test]
    fn deferred_for_warning_filter_preserves_single_quoted_warning_on_same_line() {
        let src = "for k in upstream.ids { awscc.s3.Bucket { name = 'a-${k}' } }\n";
        let parsed = parse_resolved(
            src,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("fixture parses");
        assert_eq!(parsed.deferred_for_expressions().len(), 1);
        assert!(
            parsed
                .warnings
                .iter()
                .any(|w| w.kind == WarningKind::SingleQuotedInterpolation),
            "fixture should carry the single-quoted interpolation-like warning"
        );
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("warning fixture has no leftover parser placeholders");

        let out = expand_same_config_deferred_for(
            &parsed,
            &[],
            &HashMap::new(),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &HashSet::new(),
            &HashSet::new(),
        )
        .expect("deferred-for expansion should succeed");

        assert!(
            out.printed_warnings,
            "same-line deferred-for filtering must not delete unrelated parse warnings"
        );
    }

    #[test]
    fn saved_plan_expansion_suppresses_duplicate_warning_output_but_keeps_candidate_state() {
        let src = "for k in upstream.ids { awscc.s3.Bucket { name = 'a-${k}' } }\n";
        let parsed = parse(
            src,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("fixture parses");
        let mut parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("warning fixture has no leftover parser placeholders");
        let state_file = None;
        let schemas = SchemaRegistry::new();
        let identity_context = WiringContext::new_for_test(
            &crate::test_support::TestCommandRuntime::new(),
            Vec::new(),
            &[],
        );
        let prelude = DeferredForExpansionPrelude::new_for_test(&parsed, &state_file, &schemas)
            .expect("build expansion prelude");
        let prepared = prelude
            .preserve_addresses(PreserveDeferredForExpansionInputs {
                managed_current: HashMap::new(),
                orphans: Orphans::new(),
                already_refreshed: HashSet::new(),
            })
            .seal(DataSourceValues::empty());

        let out = futures::executor::block_on(prepared.expand_parsed(
            &mut parsed,
            &schemas,
            &crate::commands::plan::LoadedUpstreamBindings::for_test(
                std::collections::BTreeMap::new(),
            ),
            DeferredForWarningPolicy::Suppress,
            &ProviderRouter::new(),
            &identity_context,
        ))
        .expect("deferred-for expansion should succeed");
        assert!(
            !out.printed_warnings,
            "verification must not print warnings"
        );

        let expanded = out.into_expanded_file(parsed);
        assert_eq!(
            expanded.deferred_for_expressions().len(),
            1,
            "a DeferredCreate template remains available for secret rehydration"
        );
        assert!(
            expanded
                .warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::SingleQuotedInterpolation),
            "suppression controls rendering, not the candidate parser state"
        );
    }

    /// Direct unit test of `RefreshableChildIds::select` — the sole
    /// constructor of the post-expansion refresh iterator. The
    /// `expand_*` tests cover it end-to-end, but `select` carries the
    /// carina#3141 invariant ("yield exactly the ids in the set, skip
    /// everything else") and a refactor could break it without tripping
    /// the higher-level tests, so pin it directly. Builds a
    /// `RefreshableChildIds` from a known id subset and asserts `select`
    /// over a resource slice yields precisely those resources, in slice
    /// order, and nothing outside the set.
    #[test]
    fn refreshable_child_ids_select_yields_exactly_the_set() {
        // `Resource::new` gives each resource a distinct, concrete
        // `ResourceId` directly — no parse/ID-reconcile step, so the
        // test pins `select`'s set-membership logic in isolation
        // (anonymous ids are still pending right after `parse`, which is
        // a different concern covered by the expand_* tests).
        let r_a = Resource::new("aws.ec2.Vpc", "a");
        let r_b = Resource::new("aws.ec2.Vpc", "b");
        let r_c = Resource::new("aws.ec2.Vpc", "c");
        let resources = vec![r_a.clone(), r_b.clone(), r_c.clone()];

        // Refreshable set = {a, c}; b must be skipped.
        let mut ids = std::collections::HashSet::new();
        ids.insert(r_a.id.clone());
        ids.insert(r_c.id.clone());
        let refreshable = RefreshableChildIds(ids);

        assert_eq!(refreshable.len(), 2);
        assert!(!refreshable.is_empty());
        assert!(refreshable.contains(&r_a.id));
        assert!(!refreshable.contains(&r_b.id));

        let no_orphans = Orphans::new();
        let selected: Vec<&ResourceId> = refreshable
            .select(&resources, &no_orphans)
            .map(|r| &r.id)
            .collect();
        assert_eq!(
            selected,
            vec![&r_a.id, &r_c.id],
            "select must yield exactly the set members, in slice order, \
             and skip the resource not in the set"
        );

        // An empty set selects nothing — the "all expanded children are
        // moved targets" case from the plan/apply guard.
        let empty = RefreshableChildIds::default();
        assert!(empty.is_empty());
        assert_eq!(empty.select(&resources, &no_orphans).count(), 0);

        let orphan_state =
            State::<carina_core::resource::NoPlaceholder>::existing(r_a.id.clone(), HashMap::new())
                .with_identifier("resource-a");
        let present = match Current::from_state(orphan_state) {
            Current::Absent(state) => panic!("test orphan is absent: {state:?}"),
            Current::Present(present) => present,
            Current::MissingIdentifier(state) => {
                panic!("test orphan lacks a provider identifier: {state:?}")
            }
            Current::CreateInFlight(pending) => {
                panic!("test orphan unexpectedly has an in-flight create: {pending:?}")
            }
            Current::CreateOutcomeUnknown(unknown) => {
                panic!("test orphan unexpectedly has an unknown create outcome: {unknown:?}")
            }
        };
        let orphan_owned = Orphans::from(
            [carina_core::differ::Orphan::present(
                present,
                Some(absolute_binding("a")),
                carina_core::resource::PersistedDirectives::default(),
            )]
            .map(|orphan| {
                (
                    carina_core::resource::ResolvedResourceId::new(orphan.current().id().clone()),
                    orphan,
                )
            }),
        );
        let selected: Vec<&ResourceId> = refreshable
            .select(&resources, &orphan_owned)
            .map(|r| &r.id)
            .collect();
        assert_eq!(
            selected,
            vec![&r_c.id],
            "an orphan-owned child must not be duplicated into current states by refresh"
        );
    }

    #[test]
    fn same_config_read_iterable_materializes_in_plan_resources() {
        let parsed = parse_resolved(
            SRC,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        assert_eq!(
            parsed.deferred_for_expressions().len(),
            1,
            "loop must be deferred at parse time (iterable is a same-config provider-read)"
        );
        let states = states_with_cert(&parsed, "account_ids", account_ids());
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("deferred-for fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();

        let out = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand");

        let assignments: Vec<_> = out
            .sorted_resources
            .iter()
            .filter(|r| r.id.resource_type.contains("Assignment"))
            .collect();
        assert_eq!(
            assignments.len(),
            2,
            "one concrete Assignment per cert.account_ids entry; got {:?}",
            out.sorted_resources
                .iter()
                .map(|r| r.id.to_string())
                .collect::<Vec<_>>()
        );

        // The bare loop variable must be substituted from the
        // *refreshed* cert value — proving the post-refresh
        // ResolvedBindings view (not the empty pre-refresh map) fed the
        // expansion. This is the carina#3132 fix.
        let mut targets: Vec<String> = assignments
            .iter()
            .filter_map(|r| match r.get_attr("target_id") {
                Some(Value::Concrete(ConcreteValue::String(s))) => {
                    Some(s.expose_plaintext().to_owned())
                }
                _ => None,
            })
            .collect();
        targets.sort();
        assert_eq!(
            targets,
            vec!["111111111111".to_string(), "222222222222".to_string()],
            "target_id must be substituted from the refreshed \
             cert.account_ids entries"
        );

        assert!(
            out.residual_deferred_for.is_empty(),
            "resolved loop must leave no residual; got {:?}",
            out.residual_deferred_for
        );
        let expanded = out.into_expanded_file(parsed);
        assert!(
            expanded.deferred_for_expressions().is_empty(),
            "materialized loops must not remain in the candidate parser view"
        );
    }

    #[test]
    fn expand_same_config_emits_deferred_create_when_iterable_is_unresolved() {
        let parsed = parse(
            SRC,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let states = states_with_cert(&parsed, "account_ids", unknown_account_ids());
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("deferred-for fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();

        let out = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand");

        assert_eq!(
            out.deferred_create_targets.len(),
            1,
            "one deferred-for expression should be carried for apply-time re-expansion"
        );
        assert_eq!(
            out.deferred_create_targets.templates()[0].root_bindings(),
            std::collections::BTreeSet::from([absolute_binding("cert")])
        );
        assert!(
            out.sorted_resources
                .iter()
                .all(|r| !r.id.resource_type.contains("Assignment")),
            "no Assignment may be pre-expanded from an unresolved iterable"
        );
        assert!(
            out.new_child_ids.is_empty(),
            "unresolved iterable must not report materialized children"
        );
        let expanded = out.into_expanded_file(parsed);
        assert_eq!(
            expanded.deferred_for_expressions().len(),
            1,
            "deferred effect templates must remain in the candidate parser view"
        );
    }

    #[test]
    fn expand_same_config_pre_expands_when_iterable_is_concrete() {
        let parsed = parse(
            SRC,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let states = states_with_cert(&parsed, "account_ids", account_ids());
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("deferred-for fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();

        let out = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand");

        let assignments: Vec<_> = out
            .sorted_resources
            .iter()
            .filter(|r| r.id.resource_type.contains("Assignment"))
            .collect();
        assert_eq!(assignments.len(), 2);
        assert!(
            out.deferred_create_targets.is_empty(),
            "fully concrete iterable must pre-expand instead of emitting DeferredCreate"
        );
    }

    #[test]
    fn expand_same_config_passes_through_pr3558_dependency_bindings_on_pre_expanded_children() {
        let parsed = parse(
            SRC,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let states = states_with_cert(&parsed, "account_ids", account_ids());
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("deferred-for fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();

        let out = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand");

        let assignments: Vec<_> = out
            .sorted_resources
            .iter()
            .filter(|r| r.id.resource_type.contains("Assignment"))
            .collect();
        assert_eq!(assignments.len(), 2);
        for assignment in assignments {
            assert!(
                assignment
                    .dependencies
                    .value_bindings
                    .contains(&absolute_binding("cert")),
                "pre-expanded child must retain the iterable binding dependency"
            );
        }
    }

    #[test]
    fn resort_preserves_pre_expansion_relative_order() {
        // carina#3132 highest-risk requirement: appending loop children
        // and re-sorting must not reorder already-planned resources
        // (SimHash / moved-matching stability).
        let parsed = parse(
            SRC,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let states = states_with_cert(&parsed, "account_ids", account_ids());
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("deferred-for fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();
        let pre_order: Vec<String> = sorted.iter().map(|r| r.id.to_string()).collect();

        let out = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand");

        let post_filtered: Vec<String> = out
            .sorted_resources
            .iter()
            .map(|r| r.id.to_string())
            .filter(|id| pre_order.contains(id))
            .collect();
        assert_eq!(
            post_filtered, pre_order,
            "re-sort must preserve the relative order of already-planned resources"
        );
        assert!(
            out.sorted_resources
                .iter()
                .any(|resource| resource.id.to_string() == "aws.ec2.Vpc.<pending>"),
            "comparison-only fixture schemas must not resolve or drop a pre-existing pending id"
        );
        // The two materialized Assignment children — and only those —
        // are reported as new (none of the pre-expansion ids leak in).
        assert_eq!(
            out.new_child_ids.len(),
            2,
            "new_child_ids must be exactly the materialized loop children"
        );
        assert!(
            out.new_child_ids
                .iter()
                .all(|id| !pre_order.contains(&id.to_string())),
            "new_child_ids must not include any pre-expansion resource"
        );
    }

    #[test]
    fn unresolvable_iterable_stays_deferred_no_misexpansion() {
        // No cert state → iterable genuinely unknowable. The loop must
        // stay in residual (carina#3128 placeholder), NOT mis-expand.
        let parsed = parse(
            SRC,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("deferred-for fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();
        let empty_states: HashMap<ResourceId, State> = HashMap::new();

        let out = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(empty_states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand");

        assert!(
            out.sorted_resources
                .iter()
                .all(|r| !r.id.resource_type.contains("Assignment")),
            "no Assignment may materialize without a resolvable iterable"
        );
        assert_eq!(
            out.deferred_create_targets.len(),
            1,
            "the unresolvable loop must become an apply-time re-expansion target"
        );
        assert!(
            out.residual_deferred_for.is_empty(),
            "apply-time re-expansion targets must not be mixed into residual deferred-for warnings"
        );
        assert_eq!(
            out.sorted_resources.len(),
            sorted.len(),
            "resource set unchanged when nothing materialized"
        );
    }

    #[test]
    fn upstream_state_iterable_still_expands_via_unified_view() {
        // Regression guard: the pre-existing `upstream_state` iterable
        // path must keep working now that it flows through the same
        // projected ResolvedBindings (design non-goal: must not regress
        // the upstream path).
        let src = r#"
            let orgs = upstream_state {
                source = "../organizations"
            }

            for account_id in orgs.accounts {
                awscc.sso.Assignment {
                    instance_arn = 'arn:aws:sso:::instance/ssoins-1'
                    target_id    = account_id
                    target_type  = 'AWS_ACCOUNT'
                }
            }
        "#;
        let parsed = parse(
            src,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        assert_eq!(parsed.parsed_deferred_for_expressions().len(), 1);
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("upstream deferred-for fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();

        let mut orgs_attrs = HashMap::new();
        orgs_attrs.insert(
            "accounts".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                Value::Concrete(ConcreteValue::String("111111111111".into())),
                Value::Concrete(ConcreteValue::String("222222222222".into())),
            ])),
        );
        let mut remote = HashMap::new();
        remote.insert("orgs".to_string(), orgs_attrs);

        let out = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &HashMap::new(),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &carina_core::upstream_exports::remote_bindings_for_test(remote.clone()),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand");

        let assignments = out
            .sorted_resources
            .iter()
            .filter(|r| r.id.resource_type.contains("Assignment"))
            .count();
        assert_eq!(
            assignments, 2,
            "upstream_state iterable must still expand via the unified view"
        );
        assert!(out.residual_deferred_for.is_empty());
    }

    #[test]
    fn chained_loop_var_field_access_resolves_post_expansion() {
        // carina#3136 (the flipped carina#3132 PR-1 limitation pin):
        // chained field access on the loop variable
        // (`opt.resource_record.name`) is parsed to
        // `Access(Placeholder(LoopSlot::Value), .resource_record.name)` and reduced against the
        // real element by `substitute_placeholder` at for-expansion.
        // The loop materializes AND its attributes resolve to concrete
        // values — this is the carina#3132 PR-3 real-registry shape.
        let src = r#"
            let cert = aws.acm.Certificate {
                domain_name       = "r.example.com"
                validation_method = "DNS"
            }

            for (_, opt) in cert.domain_validation_options {
                aws.route53.RecordSet {
                    name             = opt.resource_record.name
                    type             = "CNAME"
                    resource_records = [opt.resource_record.value]
                }
            }
        "#;
        let parsed = parse(
            src,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");

        let mut rr = indexmap::IndexMap::new();
        rr.insert(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("_a1.r.example.com".into())),
        );
        rr.insert(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("_a1.acm-validations.aws.".into())),
        );
        let mut entry = indexmap::IndexMap::new();
        entry.insert(
            "resource_record".to_string(),
            Value::Concrete(ConcreteValue::Map(rr)),
        );
        let dvo = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(entry),
        )]));
        let states = states_with_cert(&parsed, "domain_validation_options", dvo);
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("chained deferred-for fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();

        let out = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand");

        let record_sets: Vec<_> = out
            .sorted_resources
            .iter()
            .filter(|r| r.id.resource_type.contains("RecordSet"))
            .collect();
        assert_eq!(
            record_sets.len(),
            1,
            "loop materializes one RecordSet per domain_validation_options entry"
        );
        // carina#3136: the chained loop-var ref is now substituted from
        // the real refreshed element — `name` is the concrete String,
        // not an unresolved ResourceRef.
        carina_core::assert_differ_eq!(
            record_sets[0].get_attr("name"),
            Some(&Value::Concrete(ConcreteValue::String(
                "_a1.r.example.com".into()
            ))),
            "name must resolve to the refreshed \
             cert.domain_validation_options[0].resource_record.name"
        );
        // And the nested access inside a list literal
        // (`resource_records = [opt.resource_record.value]`) resolves too.
        carina_core::assert_differ_eq!(
            record_sets[0].get_attr("resource_records"),
            Some(&Value::Concrete(ConcreteValue::List(vec![
                Value::Concrete(ConcreteValue::String("_a1.acm-validations.aws.".into()))
            ]))),
            "resource_records[0] must resolve to ...resource_record.value"
        );
    }

    /// The carina#3141 repro DSL: `let cert` + same-config
    /// `for (_, opt) in cert.domain_validation_options` loop. Builds the
    /// expansion once with NO moved targets, then again declaring the
    /// materialized child as a `moved` `to`. Asserts:
    ///   - `new_child_ids` is identical in both runs (the moved-exclusion
    ///     must not change what materialized).
    ///   - run 1: the child IS in `refreshable_child_ids` (non-moved
    ///     expanded children are still refreshed — regression guard
    ///     against an over-broad filter).
    ///   - run 2: the child is NOT in `refreshable_child_ids` (its
    ///     migrated state from `materialize_moved_states` must survive,
    ///     so the differ emits `Move`, never a same-address `Create`).
    ///
    /// Both the plan path (`create_plan_from_parsed_with_upstream_with_ctx`) and
    /// the apply path (`run_apply_locked`) refresh exactly
    /// `refreshable_child_ids` — this single typed field is what makes
    /// the moved-exclusion impossible to diverge between them
    /// (cf. MEMORY "unit-test path ≠ apply path"; the divergence is a
    /// compile error against `DeferredForExpansion`, not a runtime gap).
    #[test]
    fn moved_target_child_is_excluded_from_refreshable_set() {
        let src = r#"
            let cert = aws.acm.Certificate {
                domain_name       = "r.example.com"
                validation_method = "DNS"
            }

            let records = for (_, opt) in cert.domain_validation_options {
                aws.route53.RecordSet {
                    name             = opt.resource_record.name
                    type             = "CNAME"
                    resource_records = [opt.resource_record.value]
                }
            }
        "#;
        let parsed = parse(
            src,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");

        let mut rr = indexmap::IndexMap::new();
        rr.insert(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("_a1.r.example.com".into())),
        );
        rr.insert(
            "value".to_string(),
            Value::Concrete(ConcreteValue::String("_a1.acm-validations.aws.".into())),
        );
        let mut entry = indexmap::IndexMap::new();
        entry.insert(
            "resource_record".to_string(),
            Value::Concrete(ConcreteValue::Map(rr)),
        );
        let dvo = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(entry),
        )]));
        let states = states_with_cert(&parsed, "domain_validation_options", dvo);
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("moved-target fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();

        // Run 1: no moved targets — the expanded child must be both a
        // new child AND refreshable (regression guard: the #3141 filter
        // must not skip refresh for ordinary expanded children).
        let out_no_moved = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand without moved targets");

        assert_eq!(
            out_no_moved.new_child_ids.len(),
            1,
            "one RecordSet materialized per domain_validation_options entry"
        );
        let child_id = out_no_moved
            .new_child_ids
            .iter()
            .next()
            .expect("the materialized child id")
            .clone();
        assert!(
            out_no_moved.refreshable_child_ids.contains(&child_id),
            "a non-moved expanded child must still be refreshed"
        );

        // Run 2: declare that same child id as a `moved` `to`.
        let mut moved_targets = std::collections::HashSet::new();
        moved_targets.insert(child_id.clone());
        let out_moved = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &moved_targets,
            &std::collections::HashSet::new(),
        )
        .expect("expand with the child as a moved target");

        assert_eq!(
            out_moved.new_child_ids, out_no_moved.new_child_ids,
            "the moved-exclusion must not change what materialized"
        );
        assert!(
            !out_moved.refreshable_child_ids.contains(&child_id),
            "a child that is a `moved` target must be excluded from \
             refreshable_child_ids so its migrated state is not \
             overwritten by a not_found provider read (carina#3141)"
        );
        assert!(
            out_moved.refreshable_child_ids.is_empty(),
            "the only expanded child is the moved target, so nothing \
             is refreshable; got {:?}",
            out_moved.refreshable_child_ids
        );
    }

    /// Multi-entry variant: ≥2 `domain_validation_options` (real ACM
    /// certs have apex + SAN). Moving only the first index must exclude
    /// exactly that child from refresh and leave the second one
    /// refreshable — the per-index `moved` (`[0]`, `[1]`, …) and the
    /// exclusion set are both exercised, not just the single-entry case.
    #[test]
    fn moved_exclusion_is_per_child_with_multiple_entries() {
        let src = r#"
            let cert = aws.acm.Certificate {
                domain_name       = "r.example.com"
                validation_method = "DNS"
            }

            let records = for (_, opt) in cert.domain_validation_options {
                aws.route53.RecordSet {
                    name             = opt.resource_record.name
                    type             = "CNAME"
                    resource_records = [opt.resource_record.value]
                }
            }
        "#;
        let parsed = parse(
            src,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");

        let make_entry = |name: &str, value: &str| {
            let mut rr = indexmap::IndexMap::new();
            rr.insert(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String(name.into())),
            );
            rr.insert(
                "value".to_string(),
                Value::Concrete(ConcreteValue::String(value.into())),
            );
            let mut entry = indexmap::IndexMap::new();
            entry.insert(
                "resource_record".to_string(),
                Value::Concrete(ConcreteValue::Map(rr)),
            );
            Value::Concrete(ConcreteValue::Map(entry))
        };
        let dvo = Value::Concrete(ConcreteValue::List(vec![
            make_entry("_apex.r.example.com", "_apex.acm-validations.aws."),
            make_entry("_san.r.example.com", "_san.acm-validations.aws."),
        ]));
        let states = states_with_cert(&parsed, "domain_validation_options", dvo);
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("multi-child deferred-for fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();

        let baseline = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand");
        assert_eq!(
            baseline.new_child_ids.len(),
            2,
            "two RecordSets materialized (apex + SAN)"
        );

        // Move only one of the two children.
        let mut ids: Vec<ResourceId> = baseline.new_child_ids.iter().cloned().collect();
        ids.sort_by_key(|id| id.to_string());
        let moved_child = ids[0].clone();
        let kept_child = ids[1].clone();

        let mut moved_targets = std::collections::HashSet::new();
        moved_targets.insert(moved_child.clone());
        let out = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &moved_targets,
            &std::collections::HashSet::new(),
        )
        .expect("expand");

        assert_eq!(
            out.new_child_ids, baseline.new_child_ids,
            "moved-exclusion must not change what materialized"
        );
        assert!(
            !out.refreshable_child_ids.contains(&moved_child),
            "the moved child must be excluded from refresh"
        );
        assert!(
            out.refreshable_child_ids.contains(&kept_child),
            "the non-moved child must still be refreshed"
        );
        assert_eq!(
            out.refreshable_child_ids.len(),
            1,
            "exactly one of two children is refreshable; got {:?}",
            out.refreshable_child_ids
        );
    }

    /// carina#3145: a for-loop child that was applied on a previous run
    /// is in the state file. On the next `plan`/`apply`, the phase-1
    /// orphan pass classifies it as an orphan (it is not yet a desired
    /// resource — expansion happens *after* refresh) and performs a live
    /// provider read of it, storing the result in managed current state. The
    /// post-expansion child refresh then reads the *same* address a
    /// second time. Two live provider reads for one resource.
    ///
    /// The fix decides "already live-read this run" *once*, in the same
    /// place the moved-target exclusion is decided, and carries it in the
    /// typed `RefreshableChildIds` so the plan and apply paths cannot
    /// diverge. This test pins that contract: an id in `already_refreshed`
    /// must materialize as a child but be excluded from
    /// `refreshable_child_ids` (no redundant second read), while a child
    /// not in that set stays refreshable.
    #[test]
    fn already_refreshed_child_is_excluded_from_refreshable_set() {
        let src = r#"
            let cert = aws.acm.Certificate {
                domain_name       = "r.example.com"
                validation_method = "DNS"
            }

            let records = for (_, opt) in cert.domain_validation_options {
                aws.route53.RecordSet {
                    name             = opt.resource_record.name
                    type             = "CNAME"
                    resource_records = [opt.resource_record.value]
                }
            }
        "#;
        let parsed = parse(
            src,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse");

        let make_entry = |name: &str, value: &str| {
            let mut rr = indexmap::IndexMap::new();
            rr.insert(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String(name.into())),
            );
            rr.insert(
                "value".to_string(),
                Value::Concrete(ConcreteValue::String(value.into())),
            );
            let mut entry = indexmap::IndexMap::new();
            entry.insert(
                "resource_record".to_string(),
                Value::Concrete(ConcreteValue::Map(rr)),
            );
            Value::Concrete(ConcreteValue::Map(entry))
        };
        let dvo = Value::Concrete(ConcreteValue::List(vec![
            make_entry("_apex.r.example.com", "_apex.acm-validations.aws."),
            make_entry("_san.r.example.com", "_san.acm-validations.aws."),
        ]));
        let states = states_with_cert(&parsed, "domain_validation_options", dvo);
        let parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("already-refreshed fixture has no leftover parser placeholders");
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();

        // Baseline: nothing pre-refreshed — both children materialize and
        // are refreshable (the single live read happens post-expansion).
        let baseline = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )
        .expect("expand");
        assert_eq!(
            baseline.new_child_ids.len(),
            2,
            "two RecordSets materialized (apex + SAN)"
        );
        assert_eq!(
            baseline.refreshable_child_ids.len(),
            2,
            "with nothing pre-refreshed both children are refreshable"
        );

        // The phase-1 orphan pass already live-read the first child this
        // run (it is in the state file from a prior apply, not yet a
        // desired resource at orphan time).
        let mut ids: Vec<ResourceId> = baseline.new_child_ids.iter().cloned().collect();
        ids.sort_by_key(|id| id.to_string());
        let already_read = ids[0].clone();
        let still_unread = ids[1].clone();

        let mut already_refreshed = std::collections::HashSet::new();
        already_refreshed.insert(already_read.clone());

        let out = expand_same_config_deferred_for(
            &parsed,
            &sorted,
            &crate::managed_current_from_states(states.clone()),
            &DataSourceValues::empty(),
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::provider::RawSavedAttrs::default()
                .lift(&carina_core::schema::SchemaRegistry::new()),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[] as &[WaitAliasSpec],
            &std::collections::HashSet::new(),
            &already_refreshed,
        )
        .expect("expand");

        assert_eq!(
            out.new_child_ids, baseline.new_child_ids,
            "the already-refreshed exclusion must not change what materialized"
        );
        assert!(
            !out.refreshable_child_ids.contains(&already_read),
            "a child already live-read by the phase-1 orphan pass must be \
             excluded from refreshable_child_ids so it is not read a \
             second time (carina#3145)"
        );
        assert!(
            out.refreshable_child_ids.contains(&still_unread),
            "a child not yet read this run must still be refreshed"
        );
        assert_eq!(
            out.refreshable_child_ids.len(),
            1,
            "exactly one of two children is refreshable; got {:?}",
            out.refreshable_child_ids
        );
    }
}

/// Tests for the unified "Using <provider>" announcement format
/// (carina#3067). The default-instance and named-instance code paths
/// must emit the same shape so that CI logs are unambiguous about
/// which kind / instance / region was wired up.
#[cfg(test)]
mod using_line_format_tests {
    use super::super::format_provider_using_line;

    #[test]
    fn default_instance_with_source() {
        // Default instance (no binding). Source is always known on this
        // path because the default instance is the only one that
        // load-sources a factory.
        let source = "github.com/carina-rs/carina-provider-awscc"
            .parse()
            .unwrap();
        assert_eq!(
            format_provider_using_line("awscc", Some("ap-northeast-1"), None, Some(&source)),
            "Using awscc (region: ap-northeast-1, instance=default, \
             source: github.com/carina-rs/carina-provider-awscc)",
        );
    }

    #[test]
    fn named_instance_with_source() {
        // Named instance. Source belongs to the kind, not the instance,
        // and is still included so that one log line is enough to
        // identify what got wired up.
        let source = "github.com/carina-rs/carina-provider-aws".parse().unwrap();
        assert_eq!(
            format_provider_using_line("aws", Some("us-east-1"), Some("us"), Some(&source)),
            "Using aws (region: us-east-1, instance=us, \
             source: github.com/carina-rs/carina-provider-aws)",
        );
    }

    #[test]
    fn instance_label_uses_default_marker_when_unbound() {
        // The kind's default instance must be labeled "instance=default"
        // explicitly, not omitted — the omission is what made the old
        // default-line and named-line shapes diverge.
        let line = format_provider_using_line("aws", Some("ap-northeast-1"), None, None);
        assert!(
            line.contains("instance=default"),
            "default instance must surface as 'instance=default'; got: {line}",
        );
    }

    #[test]
    fn kind_label_is_kind_name_not_display_name() {
        // The label must be the kind name ("aws") — what the user
        // writes in `provider <kind> {}` and routes to via
        // `directives.provider` — not the factory's display_name
        // ("AWS provider"). The old named-instance path used
        // display_name, which made the two log lines disagree on
        // what to call the same construct.
        let line = format_provider_using_line("aws", Some("us-east-1"), Some("us"), None);
        assert!(
            line.starts_with("Using aws "),
            "kind label must be the kind name, not a display name; got: {line}",
        );
    }

    #[test]
    fn default_instance_without_region_with_source() {
        let source = "github.com/carina-rs/carina-provider-github"
            .parse()
            .unwrap();
        assert_eq!(
            format_provider_using_line("github", None, None, Some(&source)),
            "Using github (instance=default, source: github.com/carina-rs/carina-provider-github)",
        );
    }

    #[test]
    fn named_instance_without_region_or_source() {
        assert_eq!(
            format_provider_using_line("github", None, Some("team"), None),
            "Using github (instance=team)",
        );
    }
}

#[cfg(test)]
mod kind_default_source_tests {
    use super::super::kind_default_source;
    use carina_core::parser::{ExpandedProviderConfig, ResolvedProviderConfigs};

    fn config(name: &str, binding: Option<&str>, source: Option<&str>) -> ExpandedProviderConfig {
        ExpandedProviderConfig {
            name: name.to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: source.map(|source| source.parse().unwrap()),
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: binding.map(str::to_string),
        }
    }

    fn resolved(configs: Vec<ExpandedProviderConfig>) -> ResolvedProviderConfigs {
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers = configs;
        carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .unwrap()
    }

    #[test]
    fn returns_source_of_matching_kind_default() {
        let configs = resolved(vec![
            config(
                "aws",
                None,
                Some("github.com/carina-rs/carina-provider-aws"),
            ),
            config("aws", Some("named"), None),
        ]);
        assert_eq!(
            kind_default_source(&configs, "aws").map(ToString::to_string),
            Some("github.com/carina-rs/carina-provider-aws".to_string()),
        );
    }

    #[test]
    fn ignores_named_instances_with_same_kind() {
        // Named instance comes first in the slice. The function must
        // still pick the default, not the named — otherwise it would
        // return the named instance's (always-None) source.
        let configs = resolved(vec![
            config("aws", Some("named"), None),
            config(
                "aws",
                None,
                Some("github.com/carina-rs/carina-provider-aws"),
            ),
        ]);
        assert_eq!(
            kind_default_source(&configs, "aws").map(ToString::to_string),
            Some("github.com/carina-rs/carina-provider-aws".to_string()),
        );
    }

    #[test]
    fn different_kinds_do_not_cross_leak() {
        // Two kinds, each with their own default + source. Asking for
        // one kind must never return the other's source.
        let configs = resolved(vec![
            config(
                "aws",
                None,
                Some("github.com/carina-rs/carina-provider-aws"),
            ),
            config(
                "awscc",
                None,
                Some("github.com/carina-rs/carina-provider-awscc"),
            ),
        ]);
        assert_eq!(
            kind_default_source(&configs, "aws").map(ToString::to_string),
            Some("github.com/carina-rs/carina-provider-aws".to_string()),
        );
        assert_eq!(
            kind_default_source(&configs, "awscc").map(ToString::to_string),
            Some("github.com/carina-rs/carina-provider-awscc".to_string()),
        );
    }

    #[test]
    fn returns_none_when_kind_default_has_no_source() {
        let configs = resolved(vec![config("mock", None, None)]);
        assert_eq!(kind_default_source(&configs, "mock"), None);
    }

    #[test]
    fn returns_none_when_kind_is_absent() {
        let configs = resolved(vec![config(
            "aws",
            None,
            Some("github.com/carina-rs/carina-provider-aws"),
        )]);
        assert_eq!(kind_default_source(&configs, "awscc"), None);
    }
}

/// carina#3688 composition regression: the CLI's one provider-loader seam
/// must combine the host's structured instantiation diagnostic with the
/// resolver's typed lock provenance. Neither half may be re-derived at a
/// command-specific consumer.
fn push_test_leb128_u32(bytes: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        bytes.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn append_test_custom_section(component: &mut Vec<u8>, name: &str, payload: &[u8]) {
    let mut contents = Vec::new();
    push_test_leb128_u32(
        &mut contents,
        u32::try_from(name.len()).expect("custom section name length fits u32"),
    );
    contents.extend_from_slice(name.as_bytes());
    contents.extend_from_slice(payload);

    component.push(0);
    push_test_leb128_u32(
        component,
        u32::try_from(contents.len()).expect("custom section length fits u32"),
    );
    component.extend_from_slice(&contents);
}

#[tokio::test(flavor = "multi_thread")]
async fn installed_revision_instantiation_error_includes_lock_provenance() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let source = "github.com/example/carina-provider-awscc";
    let revision = "main";
    let resolved_sha = test_commit_sha();
    let github_source = match source
        .parse::<carina_core::provider_source::ProviderSource>()
        .unwrap()
    {
        carina_core::provider_source::ProviderSource::Remote(
            carina_core::provider_source::RemoteSource::GithubDirect(source),
        ) => source,
        parsed => panic!("expected GitHub source: {parsed}"),
    };
    let wasm_path = carina_provider_resolver::revision_resolver::cache_path_revision(
        &carina_core::paths::ResolvedPath::new(base).unwrap(),
        &github_source,
        &resolved_sha,
    );
    std::fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
    let mut wasm = wat::parse_str(
        r#"
            (component
              (type $empty (instance))
              (import "wasi:http/types@0.2.9" (instance (type $empty)))
            )
        "#,
    )
    .unwrap();
    append_test_custom_section(&mut wasm, "carina:egress", br#"{"version":1,"hosts":[]}"#);
    std::fs::write(&wasm_path, wasm).unwrap();

    let mut lock = carina_provider_resolver::LockFile::default();
    lock.upsert(carina_provider_resolver::LockEntry {
        name: "awscc".into(),
        kind: carina_provider_resolver::LockEntryKind::Revision {
            source: test_github_source(source),
            revision: revision.into(),
            resolved_sha: resolved_sha.clone(),
            artifact_id: test_artifact_id(42),
        },
        sha256: carina_provider_resolver::sha256_file(
            &carina_core::paths::ResolvedPath::new(&wasm_path).unwrap(),
        )
        .unwrap(),
        registry: None,
    });
    lock.save(&base.join("carina-providers.lock")).unwrap();
    let config: ProviderConfig = ProviderConfig {
        name: "awscc".into(),
        source: Some(source.parse().unwrap()),
        version: None,
        revision: Some(revision.into()),
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };
    let cache = tempfile::tempdir().unwrap();
    let cache_path = cache.path().to_path_buf();

    let (factories, errors) = build_factories_from_providers_impl_using_for_test(
        &user_dirs,
        &provider_loading_configs(&[config]),
        &carina_core::paths::ResolvedPath::new(base).unwrap(),
        move |verified| {
            let cache_path = cache_path.clone();
            async move {
                carina_plugin_host::WasmProviderFactory::from_bytes_with_cache_dir(
                    verified,
                    &cache_path,
                    &mut carina_plugin_host::WasmLoadNoticeSink::new(move |_| {}),
                )
                .await
            }
        },
        &mut crate::wiring::ProviderNoticeSink::new(move |_| {}),
    )
    .unwrap();
    assert!(factories.is_empty());
    let rendered = errors
        .get("awscc")
        .expect("factory loading must retain resolver provenance");

    assert!(rendered.starts_with("Failed to instantiate WASM component (HTTP)"));
    assert!(rendered.contains("Provider: awscc"));
    assert!(rendered.contains(&format!("Artifact: {}", wasm_path.display())));
    assert!(rendered.contains("wasi:http/types@0.2.9"));
    assert!(rendered.contains("Host wasi:http version: 0.2.6"));
    assert!(rendered.contains("carina-providers.lock"));
    assert!(rendered.contains("revision main"));
    assert!(rendered.contains(&format!("resolved_sha {TEST_COMMIT_SHA}")));
    assert!(
        rendered.contains(&format!("`carina init --upgrade {}`", base.display())),
        "{rendered}"
    );
}

#[test]
fn missing_locked_revision_artifact_reaches_cli_with_pin_and_init_hint() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let source = "github.com/carina-rs/carina-provider-awscc";
    let revision = "main";
    let resolved_sha = test_commit_sha();
    let lock_path = base.join("carina-providers.lock");
    let mut lock = carina_provider_resolver::LockFile::default();
    lock.upsert(carina_provider_resolver::LockEntry {
        name: "awscc".into(),
        kind: carina_provider_resolver::LockEntryKind::Revision {
            source: test_github_source(source),
            revision: revision.into(),
            resolved_sha,
            artifact_id: test_artifact_id(42),
        },
        sha256: "fixture".into(),
        registry: None,
    });
    lock.save(&lock_path).unwrap();
    let config: ProviderConfig = ProviderConfig {
        name: "awscc".into(),
        source: Some(source.parse().unwrap()),
        version: None,
        revision: Some(revision.into()),
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };

    let (factories, errors) = build_factories_from_providers(
        &user_dirs,
        &provider_loading_configs(&[config]),
        &carina_core::paths::ResolvedPath::new(base).unwrap(),
        &mut crate::wiring::ProviderNoticeSink::new(move |_| {}),
    )
    .unwrap();
    let rendered = errors
        .get("awscc")
        .expect("missing locked artifact must reach the CLI diagnostic boundary");

    assert!(factories.is_empty());
    assert!(rendered.starts_with("Provider 'awscc' not installed."));
    assert!(rendered.contains(&lock_path.display().to_string()));
    assert!(rendered.contains("revision main"));
    assert!(rendered.contains(&format!("resolved_sha {TEST_COMMIT_SHA}")));
    assert!(
        rendered.contains(&format!("Run `carina init {}`", base.display())),
        "{rendered}"
    );
    assert!(!rendered.contains("lock is stale"));
    assert!(!rendered.contains("carina init --upgrade"));
}

#[tokio::test(flavor = "multi_thread")]
async fn registry_source_reaches_cli_artifact_loader() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let source = "example/awscc";
    let version = "0.5.0";
    let provider_source: ProviderSource = source.parse().unwrap();
    let ProviderSource::Remote(remote_source) = &provider_source else {
        panic!("registry source must parse as remote")
    };
    let wasm_path = carina_provider_resolver::cache_path_wasm(
        &carina_core::paths::ResolvedPath::new(base).unwrap(),
        &remote_source.source_key(),
        version,
    );
    std::fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
    std::fs::write(&wasm_path, b"not a wasm component").unwrap();

    let mut lock = carina_provider_resolver::LockFile::default();
    lock.upsert(carina_provider_resolver::LockEntry {
        name: "awscc".into(),
        kind: carina_provider_resolver::LockEntryKind::Version {
            source: test_registry_source(source),
            version: version.into(),
            constraint: None,
        },
        sha256: carina_provider_resolver::sha256_file(
            &carina_core::paths::ResolvedPath::new(&wasm_path).unwrap(),
        )
        .unwrap(),
        registry: None,
    });
    lock.save(&base.join("carina-providers.lock")).unwrap();

    let config: ProviderConfig = ProviderConfig {
        name: "awscc".into(),
        source: Some(provider_source),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };

    let (factories, errors) = build_factories_from_providers(
        &user_dirs,
        &provider_loading_configs(&[config]),
        &carina_core::paths::ResolvedPath::new(base).unwrap(),
        &mut crate::wiring::ProviderNoticeSink::new(move |_| {}),
    )
    .unwrap();
    let rendered = errors
        .get("awscc")
        .expect("the invalid fixture should fail only after registry resolution");

    assert!(factories.is_empty());
    assert!(rendered.contains("carina-providers.lock"), "{rendered}");
    assert!(rendered.contains("version 0.5.0"), "{rendered}");
}

#[tokio::test(flavor = "multi_thread")]
async fn registry_source_reaches_plan_apply_provider_loader() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let source = "example/awscc";
    let version = "0.5.0";
    let provider_source: ProviderSource = source.parse().unwrap();
    let ProviderSource::Remote(remote_source) = &provider_source else {
        panic!("registry source must parse as remote")
    };
    let wasm_path = carina_provider_resolver::cache_path_wasm(
        &carina_core::paths::ResolvedPath::new(base).unwrap(),
        &remote_source.source_key(),
        version,
    );
    std::fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
    std::fs::write(&wasm_path, b"not a wasm component").unwrap();

    let mut lock = carina_provider_resolver::LockFile::default();
    lock.upsert(carina_provider_resolver::LockEntry {
        name: "awscc".into(),
        kind: carina_provider_resolver::LockEntryKind::Version {
            source: test_registry_source(source),
            version: version.into(),
            constraint: None,
        },
        sha256: carina_provider_resolver::sha256_file(
            &carina_core::paths::ResolvedPath::new(&wasm_path).unwrap(),
        )
        .unwrap(),
        registry: None,
    });
    lock.save(&base.join("carina-providers.lock")).unwrap();

    let config = ProviderConfig {
        name: "awscc".into(),
        source: Some(provider_source),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };
    let (factories, errors) = build_factories_from_providers(
        &user_dirs,
        &provider_loading_configs(std::slice::from_ref(&config)),
        &carina_core::paths::ResolvedPath::new(base).unwrap(),
        &mut crate::wiring::ProviderNoticeSink::new(move |_| {}),
    )
    .expect("registry source must reach the single factory-load boundary");
    let load_error = errors
        .get("awscc")
        .expect("invalid WASM fixture must be reported during factory loading");
    assert!(
        load_error.contains("failed to read provider component"),
        "{load_error}"
    );
    assert!(load_error.contains("carina-providers.lock"), "{load_error}");
    assert!(load_error.contains("version 0.5.0"), "{load_error}");

    let configs = validated_provider_configs(vec![config]);
    let ctx = WiringContext::new(&user_dirs, factories, configs.as_provider_configs()).unwrap();
    let router = get_provider_with_ctx(
        &ctx,
        &configs,
        ProgressSink::Human,
        &carina_core::provider::ProviderPlan::state_only(),
    )
    .await
    .expect("the router must not retry a factory load that already failed");
    assert!(router.is_empty());
}

#[test]
fn runtime_instantiation_error_retains_installed_artifact_provenance() {
    let tmp = tempfile::tempdir().unwrap();
    let wasm_path = tmp.path().join("local-provider.wasm");
    std::fs::write(&wasm_path, b"fixture").unwrap();
    let config: ProviderConfig = ProviderConfig {
        name: "local".into(),
        source: Some(format!("file://{}", wasm_path.display()).parse().unwrap()),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };
    let installed = carina_provider_resolver::find_file_provider_source(
        &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &config.loading_projection(),
    )
    .unwrap();

    let error = runtime_instantiation_error_with_provenance(
        &installed,
        std::io::Error::other("runtime instantiation failed"),
    )
    .into_host_for_test();
    let cause = error
        .detail()
        .cause()
        .expect("the ProviderError boundary must retain the artifact wrapper");

    assert!(
        cause
            .downcast_ref::<carina_provider_resolver::ProviderArtifactLoadError<std::io::Error>>()
            .is_some()
    );
    let rendered = error.to_string();
    assert!(rendered.contains("runtime instantiation failed"));
    assert!(rendered.contains("Provider: local"));
    assert!(rendered.contains(&format!("Artifact: {}", wasm_path.display())));
    assert!(rendered.contains("provider resolved from file://"));
    assert!(rendered.contains("not controlled by carina-providers.lock"));
}

#[test]
fn unversioned_lock_error_reaches_cli_typed_with_restore_remediation() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    std::fs::write(
        base.join("carina-providers.lock"),
        r#"[[provider]]
name = "awscc"
source = "github.com/carina-rs/carina-provider-awscc"
mode = "revision"
revision = "main"
resolved_sha = "967e645a7153522ca60ef942183d3fc338fc7c27"
sha256 = "3bd19254ba60717dabdc12c663ef96e0be72e5a2fbc192cf3a5d15ef6578f14f"
"#,
    )
    .unwrap();
    let config: ProviderConfig = ProviderConfig {
        name: "awscc".into(),
        source: Some(
            "github.com/carina-rs/carina-provider-awscc"
                .parse()
                .unwrap(),
        ),
        version: None,
        revision: Some("main".into()),
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };

    let runtime_error = match build_factories_from_providers(
        &user_dirs,
        &provider_loading_configs(std::slice::from_ref(&config)),
        &carina_core::paths::ResolvedPath::new(base).unwrap(),
        &mut crate::wiring::ProviderNoticeSink::new(move |_| {}),
    ) {
        Err(error) => error,
        Ok(_) => panic!("unversioned provider lock must be returned as an error"),
    };
    let rendered = runtime_error.to_string();
    assert!(
        rendered.contains("predates lock format versioning"),
        "{rendered}"
    );
    assert!(
        rendered.contains("restore this file from version control or backup"),
        "{rendered}"
    );
    assert!(
        rendered.contains("preserve it for manual inspection"),
        "{rendered}"
    );

    assert!(
        matches!(
            &runtime_error,
            AppError::LockConstraint(carina_provider_resolver::LockConstraintError::LockFile(_))
        ),
        "the CLI diagnostic must retain the typed lock-file error"
    );
    assert_eq!(
        rendered.matches("predates lock format versioning").count(),
        1
    );
    assert!(std::error::Error::source(&runtime_error).is_none());
}

#[test]
fn runtime_factory_loader_returns_lock_constraint_error_instead_of_exiting() {
    let user_dirs = crate::test_support::TestCommandRuntime::new();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let source = "github.com/carina-rs/carina-provider-awscc";
    let mut lock = carina_provider_resolver::LockFile::default();
    lock.upsert(carina_provider_resolver::LockEntry {
        name: "awscc".into(),
        kind: carina_provider_resolver::LockEntryKind::GithubRelease {
            source: test_github_source(source),
            version: "1.0.0".parse().unwrap(),
            tag: serde_json::from_str("\"v1.0.0\"").unwrap(),
            asset_id: serde_json::from_str("42").unwrap(),
            constraint: None,
        },
        sha256: "fixture".into(),
        registry: None,
    });
    lock.save(&base.join("carina-providers.lock")).unwrap();
    let config: ProviderConfig = ProviderConfig {
        name: "awscc".into(),
        source: Some(source.parse().unwrap()),
        version: Some(carina_core::version_constraint::VersionConstraint::parse("^2.0.0").unwrap()),
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
        attributes: Default::default(),
        default_tags: Default::default(),
    };

    let result = build_factories_from_providers(
        &user_dirs,
        &provider_loading_configs(&[config]),
        &carina_core::paths::ResolvedPath::new(base).unwrap(),
        &mut crate::wiring::ProviderNoticeSink::new(move |_| {}),
    );
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("mismatched provider lock must be returned as an error"),
    };

    let rendered = error.to_string();
    assert!(rendered.contains("locked at version 1.0.0"));
    assert!(
        rendered.contains(&format!("`carina init --upgrade {}`", base.display())),
        "{rendered}"
    );
}

mod resolved_value_constraint_gate {
    use carina_core::provider::{Provider, ProviderError};
    use carina_core::schema::{
        PatternAttributeSchema, PatternAttributeType, PatternResourceSchema,
    };

    use super::super::*;
    use super::{
        absolute_binding, build_resource_views_pair_for_test, canonical_expanded_pair,
        canonical_unresolved, render_plan_error, root_resource_ref,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    use carina_core::binding_index::LivePreApplyInputs;
    use carina_core::parser::{CompareOp, ValidateExpr};
    use carina_core::plan::PlanErrorKind;
    use carina_core::provider::{
        AppliedIdentifier, BoxFuture, CreateOutcome, CreateRequest, ProviderFactory,
        ProviderNormalizer, ProviderResult, ReadOutcome, ReadRequest, UpdateOutcome, UpdateRequest,
        ready_noop,
    };
    use carina_core::resource::{
        ApplyTimeUnknown, DataSource, InterpolationPart, LiveComposition, LiveCompositionSignature,
        PendingModuleConstraint,
    };
    use carina_core::schema::{TypeIdentity, ValidatorType};

    fn text(value: &str) -> Value {
        Value::Concrete(ConcreteValue::String(value.to_string().into()))
    }

    struct ConstraintFactory;

    impl ProviderFactory for ConstraintFactory {
        fn name(&self) -> &str {
            "test"
        }

        fn display_name(&self) -> &str {
            "resolved constraint test provider"
        }

        fn validate_config(
            &self,
            _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
            _session: &carina_core::provider::ProviderValidationInputs,
        ) -> carina_core::provider::ProviderResult<()> {
            Ok(())
        }

        fn validate_custom_type(
            &self,
            identity: &TypeIdentity,
            value: &carina_core::provider::CanonicalCustomTypeValue,
            _session: &carina_core::provider::ProviderValidationInputs,
        ) -> carina_core::provider::ProviderResult<()> {
            if identity.kind == "ExternalId" && value.as_str() == "bad" {
                Err(carina_core::provider::ProviderError::invalid_input(
                    "external id rejected",
                ))
            } else {
                Ok(())
            }
        }

        fn create_provider(
            &self,
            _config: &carina_core::provider::ProviderSession,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
            Box::pin(async {
                Ok(carina_core::provider::UnboundProvider::new(Box::new(
                    ConfiguredBuiltinMock::new(
                        carina_provider_mock::MockBehavior::default(),
                        carina_provider_mock::MockScope::memory(),
                    )
                    .create_provider()
                    .into_inner_for_test(),
                )
                    as Box<dyn carina_core::provider::Provider>))
            })
        }

        fn create_normalizer(
            &self,
            _config: &carina_core::provider::ProviderSession,
        ) -> BoxFuture<'_, ProviderResult<Box<dyn ProviderNormalizer>>> {
            Box::pin(async {
                Ok(Box::new(carina_core::provider::NoopNormalizer) as Box<dyn ProviderNormalizer>)
            })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                Default::default(),
                Vec::new(),
            )
            .unwrap()
        }

        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
                let pattern_type = PatternAttributeType::refined_string(
                    None,
                    Some(carina_core::schema::PatternSpec::new(
                        "^good-",
                        carina_core::schema::PatternMatch::Substring {
                            reason: carina_core::schema::PatternReason::new(
                                "Fixture deliberately validates only the prefix",
                            )
                            .unwrap(),
                        },
                    )),
                    None,
                    None,
                );
                let custom_type = PatternAttributeType::refined_string(
                    Some(TypeIdentity::bare("ExternalId")),
                    None,
                    None,
                    None,
                );
                vec![
                    PatternResourceSchema::new("source").attribute(
                        PatternAttributeSchema::optional(
                            "value",
                            PatternAttributeType::union(vec![
                                PatternAttributeType::string(),
                                PatternAttributeType::map(PatternAttributeType::string()),
                            ]),
                        )
                        .build(),
                    ),
                    PatternResourceSchema::new("consumer.Pattern").attribute(
                        PatternAttributeSchema::optional("target", pattern_type.clone()).build(),
                    ),
                    PatternResourceSchema::new("consumer.Custom")
                        .attribute(PatternAttributeSchema::optional("target", custom_type).build()),
                    PatternResourceSchema::new("consumer.Validated")
                        .attribute(
                            PatternAttributeSchema::optional(
                                "tags",
                                PatternAttributeType::map(PatternAttributeType::string()),
                            )
                            .build(),
                        )
                        .with_declared_validators(vec![ValidatorType::TagsKeyValueCheck]),
                    PatternResourceSchema::new("lookup.Pattern")
                        .attribute(PatternAttributeSchema::optional("target", pattern_type).build())
                        .as_data_source(),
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

    struct RecordingDataSourceFactory {
        reads: Arc<AtomicUsize>,
    }

    struct RecordingDataSourceProvider {
        reads: Arc<AtomicUsize>,
    }

    impl ProviderFactory for RecordingDataSourceFactory {
        fn name(&self) -> &str {
            "test"
        }

        fn display_name(&self) -> &str {
            "module constraint refresh test provider"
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
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
            let reads = self.reads.clone();
            Box::pin(async move {
                Ok(carina_core::provider::UnboundProvider::new(Box::new(
                    RecordingDataSourceProvider { reads },
                )
                    as Box<dyn carina_core::provider::Provider>))
            })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                Default::default(),
                Vec::new(),
            )
            .unwrap()
        }

        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            let schema_drafts: Vec<carina_core::schema::ResourceSchema> = vec![
                PatternResourceSchema::new("lookup")
                    .as_data_source()
                    .attribute(
                        PatternAttributeSchema::optional("query", PatternAttributeType::string())
                            .build(),
                    ),
            ];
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

    impl Provider for RecordingDataSourceProvider {
        fn name(&self) -> &str {
            "recording-data-source"
        }

        fn read(
            &self,
            id: &ResourceId,
            _identifier: &AppliedIdentifier,
            _request: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
            let id = id.clone();
            Box::pin(async move { Ok(ReadOutcome::not_found(id)) })
        }

        fn read_data_source(
            &self,
            resource: &carina_core::provider::ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<carina_core::resource::State>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let id = resource.id.clone();
            Box::pin(async move {
                Ok(carina_core::resource::State::<
                    carina_core::resource::NoPlaceholder,
                >::existing(id, HashMap::new()))
            })
        }

        fn create(
            &self,
            _id: &ResourceId,
            _request: CreateRequest,
            attempt: carina_core::provider::CreateAttempt,
        ) -> BoxFuture<'_, Result<CreateOutcome, carina_core::provider::CreateFailure>> {
            Box::pin(async move {
                Err(attempt.not_created(ProviderError::internal("unexpected create")))
            })
        }

        unexpected_resume_create!();

        fn update(
            &self,
            _id: &ResourceId,
            _identifier: &carina_core::provider::AppliedIdentifier,
            _request: UpdateRequest,
            _attempt: carina_core::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<UpdateOutcome>> {
            Box::pin(async { Err(ProviderError::internal("unexpected update")) })
        }

        fn delete(
            &self,
            _attempt: carina_core::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            Box::pin(async { Err(ProviderError::internal("unexpected delete")) })
        }
    }

    #[derive(Default, Clone)]
    struct RewritingNormalizer {
        desired_calls: Arc<AtomicUsize>,
    }

    impl ProviderNormalizer for RewritingNormalizer {
        fn normalize_desired<'a>(
            &'a self,
            resources: &'a mut [carina_core::resource::ProviderResource],
        ) -> BoxFuture<'a, ProviderResult<()>> {
            self.desired_calls.fetch_add(1, Ordering::SeqCst);
            for resource in resources {
                if resource.attributes.contains_key("target") {
                    resource.set_attr("target", text("good-normalized"));
                }
            }
            ready_noop()
        }

        fn normalize_state<'a>(
            &'a self,
            _current_states: &'a mut carina_core::provider::StateTransformMap,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            ready_noop()
        }

        fn hydrate_read_state<'a>(
            &'a self,
            _current_states: &'a mut carina_core::provider::StateTransformMap,
            _saved_attrs: &'a carina_core::provider::SavedAttrs,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            ready_noop()
        }
    }

    fn ref_value() -> Value {
        root_resource_ref("producer", "value")
    }

    fn into_plan_errors(error: PlanPreparationError) -> Vec<carina_core::plan::PlanError> {
        match error {
            PlanPreparationError::Plan(errors) => errors.into_vec(),
            PlanPreparationError::Knowledge {
                resource,
                attribute,
                error,
            } => vec![carina_core::plan::PlanError {
                resource_id: *resource,
                kind: carina_core::plan::PlanErrorKind::Knowledge {
                    attribute,
                    error: Box::new(error),
                },
            }],
            PlanPreparationError::ModuleConstraint(error) => {
                panic!("unexpected constraint resolution error: {error:?}")
            }
            PlanPreparationError::Provider(error) => {
                panic!("test normalizer unexpectedly failed: {error}")
            }
        }
    }

    fn managed_expression_resources(
        consumer_type: &str,
        producer_value: Value,
        expression: Value,
    ) -> Result<(ResolvedResourceViews, Vec<Resource>), carina_core::resolver::ResolutionError>
    {
        let producer = Resource::with_provider("test", "source", "producer", None)
            .with_absolute_binding(absolute_binding("producer"))
            .with_attribute("value", producer_value);
        let resolved_attribute = if consumer_type == "consumer.Validated" {
            "tags"
        } else {
            "target"
        };
        let consumer = Resource::with_provider("test", consumer_type, "consumer", None)
            .with_absolute_binding(absolute_binding("consumer"))
            .with_attribute(resolved_attribute, expression);
        let source = vec![producer, consumer];
        let compositions = Vec::<LiveComposition>::new();
        let current_states = HashMap::new();
        let remote_bindings = HashMap::new();
        let wait_aliases = Vec::new();
        let (resources, _) = build_resource_views_pair_for_test(
            canonical_unresolved(source, &SchemaRegistry::new()),
            None::<&carina_state::StateFile>,
            LivePreApplyInputs {
                managed: &[],
                compositions: &compositions,
                managed_current: &current_states,
                data_source_values: &DataSourceValues::empty(),
                remote_bindings: &carina_core::upstream_exports::remote_bindings_for_test(
                    remote_bindings.clone(),
                ),
                wait_aliases: &wait_aliases,
            },
        )?;
        let origins = resources.paired_unresolved_resources();
        Ok((resources, origins))
    }

    async fn prepare_managed(
        consumer_type: &str,
        producer_value: Value,
        normalizer: &RewritingNormalizer,
    ) -> Result<(), Vec<carina_core::plan::PlanError>> {
        prepare_managed_expression(consumer_type, producer_value, ref_value(), normalizer).await
    }

    async fn prepare_managed_expression(
        consumer_type: &str,
        producer_value: Value,
        expression: Value,
        normalizer: &RewritingNormalizer,
    ) -> Result<(), Vec<carina_core::plan::PlanError>> {
        let wiring = ValidatedWiring::from_factories_for_test(
            &crate::test_support::TestCommandRuntime::new(),
            vec![Box::new(ConstraintFactory)],
            &[],
        );
        let ctx = wiring.context();
        let (mut resources, origins) =
            managed_expression_resources(consumer_type, producer_value, expression).map_err(
                |error| {
                    vec![carina_core::plan::PlanError {
                        resource_id: ResourceId::with_provider_identity(
                            "mock",
                            consumer_type,
                            "consumer",
                            None,
                        ),
                        kind: carina_core::plan::PlanErrorKind::ValueResolution {
                            attribute: "value".into(),
                            error: Box::new(error),
                        },
                    }]
                },
            )?;
        let compositions = Vec::new();
        let module_gate =
            carina_core::executor::ModuleConstraintGate::from_live_compositions(&compositions);
        let mut current_states = HashMap::new();
        let mut data_source_values = DataSourceValues::empty();
        let mut orphans = Orphans::new();
        let mut data_sources = Vec::new();
        let data_source_origins = Vec::new();
        PlanPreprocessor::new(
            &crate::provider_text_fixtures::normalizer("test", Box::new(normalizer.clone())),
            ctx,
        )
        .prepare(
            &mut resources,
            &origins,
            &module_gate,
            &mut current_states,
            &mut data_source_values,
            &mut orphans,
            &[],
            &mut data_sources,
            &data_source_origins,
        )
        .await
        .map(|_| ())
        .map_err(into_plan_errors)
    }

    fn pending_composition(
        arguments: Vec<(&str, Value)>,
        constraint: PendingModuleConstraint,
    ) -> LiveComposition {
        LiveComposition {
            id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual", "checked",
            )),
            signature: LiveCompositionSignature {
                arguments: arguments
                    .into_iter()
                    .map(|(name, value)| {
                        (
                            name.to_string(),
                            carina_core::resource::LiveCompositionArgument::from_value(
                                carina_core::resource::PublicValue::admit(value).unwrap(),
                                carina_core::validation::resolve_consumer_static_type_for_signature(
                                    &carina_core::parser::TypeExpr::String,
                                    &carina_core::parser::ProviderContext::new(
                                        carina_core::EnvironmentSnapshot::empty(),
                                    ),
                                ),
                                carina_core::parser::ArgumentOrigin::Defaulted,
                            ),
                        )
                    })
                    .collect(),
                attributes: IndexMap::new(),
                pending_constraints: vec![constraint],
            },
            binding: Some(absolute_binding("checked")),
            dependency_bindings: Default::default(),
            module_name: "checked_module".to_string(),
            instance: "root.checked".to_string(),
            call_path: crate::test_composition_call_path(),
            quoted_string_attrs: HashSet::new(),
            declaration: Default::default(),
        }
    }

    fn not_bad(variable: &str) -> ValidateExpr {
        ValidateExpr::Compare {
            lhs: Box::new(ValidateExpr::Var(variable.to_string())),
            op: CompareOp::Ne,
            rhs: Box::new(ValidateExpr::String(
                serde_json::from_value(serde_json::json!("'bad'")).unwrap(),
            )),
        }
    }

    async fn prepare_composition(
        producer_values: Vec<(&str, Value)>,
        composition: &mut LiveComposition,
    ) -> Result<(), Vec<carina_core::plan::PlanError>> {
        let wiring = ValidatedWiring::from_factories_for_test(
            &crate::test_support::TestCommandRuntime::new(),
            vec![Box::new(ConstraintFactory)],
            &[],
        );
        let ctx = wiring.context();
        let mut producer = Resource::with_provider("test", "source", "producer", None)
            .with_absolute_binding(absolute_binding("producer"));
        for (name, value) in producer_values {
            producer.set_attr(name, value);
        }
        let compositions = std::slice::from_ref(composition);
        let current_states = HashMap::new();
        let remote_bindings = HashMap::new();
        let wait_aliases = Vec::new();
        let (mut resources, _) = build_resource_views_pair_for_test(
            canonical_unresolved(vec![producer], ctx.schemas()),
            None::<&carina_state::StateFile>,
            LivePreApplyInputs {
                managed: &[],
                compositions,
                managed_current: &current_states,
                data_source_values: &DataSourceValues::empty(),
                remote_bindings: &carina_core::upstream_exports::remote_bindings_for_test(
                    remote_bindings.clone(),
                ),
                wait_aliases: &wait_aliases,
            },
        )
        .unwrap();
        let origins = resources.paired_unresolved_resources();
        let mut states = HashMap::new();
        let mut data_source_values = DataSourceValues::empty();
        let mut orphans = Orphans::new();
        let mut data_sources = Vec::new();
        let module_gate = carina_core::executor::ModuleConstraintGate::from_live_compositions(
            std::slice::from_ref(composition),
        );

        PlanPreprocessor::new(&carina_core::provider::NoopNormalizer, ctx)
            .prepare(
                &mut resources,
                &origins,
                &module_gate,
                &mut states,
                &mut data_source_values,
                &mut orphans,
                &[],
                &mut data_sources,
                &[],
            )
            .await
            .map(|_| ())
            .map_err(into_plan_errors)
    }

    fn assert_resolved_error(
        errors: &[carina_core::plan::PlanError],
        expected_type: &str,
        expected_attribute: &str,
        expected_message: &str,
    ) {
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert_eq!(errors[0].resource_id.resource_type, expected_type);
        match &errors[0].kind {
            PlanErrorKind::ResolvedValueConstraint {
                attributes,
                origins,
                message,
            } => {
                assert_eq!(attributes, &[expected_attribute]);
                assert_eq!(origins, &["producer.value"]);
                assert!(message.contains(expected_message), "{message}");
            }
            other => panic!("unexpected plan error: {other:?}"),
        }
        let rendered = render_plan_error(&errors[0]);
        assert!(rendered.contains(expected_type), "{rendered}");
        assert!(rendered.contains(expected_attribute), "{rendered}");
        assert!(rendered.contains("producer.value"), "{rendered}");
    }

    #[tokio::test]
    async fn resolved_reference_constraint_fails_before_normalization() {
        let normalizer = RewritingNormalizer::default();
        let errors = prepare_managed("consumer.Pattern", text("bad"), &normalizer)
            .await
            .expect_err("resolved invalid pattern must fail planning");

        assert_resolved_error(&errors, "consumer.Pattern", "target", "required pattern");
        assert_eq!(normalizer.desired_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn resolved_secret_reference_constraint_fails_masked_before_normalization() {
        let plaintext = "plan-time-plaintext";
        let normalizer = RewritingNormalizer::default();
        let secret = Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(text(plaintext)),
        ));

        let errors = prepare_managed("consumer.Pattern", secret, &normalizer)
            .await
            .expect_err("resolved secret must fail its authored-value constraint");
        let rendered = errors
            .iter()
            .map(render_plan_error)
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains(&carina_core::resource::SecretInPublicPosition.to_string()),
            "errors: {rendered}"
        );
        assert!(
            !rendered.contains(plaintext),
            "secret leaked in plan error: {rendered}"
        );
        assert_eq!(normalizer.desired_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn still_unknown_reference_is_not_rejected() {
        let normalizer = RewritingNormalizer::default();
        let unknown = Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            carina_core::resource::PendingReRead::not_found(),
        )));

        prepare_managed("consumer.Pattern", unknown, &normalizer)
            .await
            .expect("unknown value must remain pending");
        assert_eq!(normalizer.desired_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn resolved_reference_runs_provider_custom_type_lookup() {
        let normalizer = RewritingNormalizer::default();
        let errors = prepare_managed("consumer.Custom", text("bad"), &normalizer)
            .await
            .expect_err("provider custom type must run at the resolution gate");

        assert_resolved_error(&errors, "consumer.Custom", "target", "external id rejected");
        assert_eq!(normalizer.desired_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn authored_expression_resolved_invalid_interpolation_keeps_named_constraint_gate() {
        for (source, suffix) in [("bad", ""), ("ba", "d")] {
            let normalizer = RewritingNormalizer::default();
            let expression = Value::Deferred(DeferredValue::Interpolation(vec![
                InterpolationPart::Expr(ref_value()),
                InterpolationPart::Literal(suffix.into()),
            ]));
            let errors = prepare_managed_expression(
                "consumer.Custom",
                text(source),
                expression,
                &normalizer,
            )
            .await
            .expect_err("resolved interpolation must satisfy the named String constraint");
            assert_resolved_error(&errors, "consumer.Custom", "target", "external id rejected");
            assert_eq!(normalizer.desired_calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn resolved_reference_runs_resource_validator() {
        let normalizer = RewritingNormalizer::default();
        let malformed_tags = Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("key".to_string(), text("Project")),
            ("value".to_string(), text("carina")),
        ])));
        let errors = prepare_managed("consumer.Validated", malformed_tags, &normalizer)
            .await
            .expect_err("resource validator must run at the resolution gate");

        assert_resolved_error(
            &errors,
            "consumer.Validated",
            "tags",
            "tags map contains both 'key' and 'value'",
        );
        assert_eq!(normalizer.desired_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn resolved_data_source_input_uses_the_same_gate() {
        let ctx = WiringContext::new_for_test(
            &crate::test_support::TestCommandRuntime::new(),
            vec![Box::new(ConstraintFactory)],
            &[],
        );
        let normalizer = RewritingNormalizer::default();
        let normalizer = std::sync::Arc::new(normalizer);
        let (mut resources, _) = build_resource_views_pair_for_test(
            canonical_unresolved(Vec::new(), ctx.schemas()),
            None::<&carina_state::StateFile>,
            LivePreApplyInputs {
                managed: &[],
                compositions: &[],
                managed_current: &HashMap::new(),
                data_source_values: &DataSourceValues::empty(),
                remote_bindings: &Default::default(),
                wait_aliases: &[],
            },
        )
        .unwrap();
        let mut data_sources: Vec<DataSource> = vec![
            DataSource::with_provider("test", "lookup.Pattern", "lookup", None)
                .with_attribute("target", text("bad")),
        ];
        let data_source_origins: Vec<DataSource> = vec![
            DataSource::with_provider("test", "lookup.Pattern", "lookup", None)
                .with_attribute("target", ref_value()),
        ];
        let module_gate = carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
        let mut states = HashMap::new();
        let mut data_source_values = super::test_data_source_values(&data_sources, &HashMap::new());
        let mut orphans = Orphans::new();

        let errors = PlanPreprocessor::new(
            &crate::provider_text_fixtures::normalizer(
                "test",
                Box::new(std::sync::Arc::clone(&normalizer)),
            ),
            &ctx,
        )
        .prepare(
            &mut resources,
            &[],
            &module_gate,
            &mut states,
            &mut data_source_values,
            &mut orphans,
            &[],
            &mut data_sources,
            &data_source_origins,
        )
        .await
        .expect_err("invalid resolved data-source input must fail planning");
        let errors = into_plan_errors(errors);

        assert_resolved_error(&errors, "lookup.Pattern", "target", "required pattern");
        assert_eq!(normalizer.desired_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn resolved_module_argument_validation_is_a_structured_plan_error() {
        let source = ref_value();
        let constraint = PendingModuleConstraint::argument_validation(
            "value",
            0,
            not_bad("value"),
            "value must not be bad".to_string(),
        );
        let mut composition = pending_composition(vec![("value", source.clone())], constraint);

        let errors = prepare_composition(vec![("value", text("bad"))], &mut composition)
            .await
            .expect_err("resolved invalid module argument must fail planning");

        assert_eq!(errors.len(), 1, "{errors:#?}");
        match &errors[0].kind {
            PlanErrorKind::ModuleConstraint(diagnostic) => {
                assert_eq!(diagnostic.module, "checked_module");
                assert_eq!(diagnostic.instance, "root.checked");
                assert_eq!(diagnostic.arguments, ["value"]);
                assert_eq!(diagnostic.message, "value must not be bad");
                assert_eq!(
                    diagnostic.actuals,
                    [("value".to_string(), "'bad'".to_string())]
                );
            }
            other => panic!("unexpected plan error: {other:?}"),
        }
        let rendered = render_plan_error(&errors[0]);
        for expected in [
            "module 'checked_module' (call 'checked')",
            "value",
            "value must not be bad",
            "'bad'",
        ] {
            assert!(rendered.contains(expected), "{rendered}");
        }
        carina_core::assert_differ_eq!(
            composition.signature.arguments["value"].value(),
            &source,
            "plan evaluation must not replace the stored source expression"
        );
    }

    /// Regression test for carina#3448: plan-time upstream substitutions honor sink refinements.
    #[tokio::test]
    async fn upstream_export_substituted_at_plan_is_revalidated_against_sink_schema() {
        let temp = tempfile::tempdir().unwrap();
        let network_dir = temp.path().join("network");
        let consumer_dir = temp.path().join("consumer");
        std::fs::create_dir_all(&network_dir).unwrap();
        std::fs::create_dir_all(&consumer_dir).unwrap();
        std::fs::write(
            network_dir.join("main.crn"),
            r#"backend local { path = "carina.state.json" }
exports { team_prefix: String = "x" }"#,
        )
        .unwrap();

        let mut upstream_state = StateFile::new();
        upstream_state.insert_export_json_for_test(
            "team_prefix".to_string(),
            serde_json::json!("Tokyo_Platform"),
        );
        std::fs::write(
            network_dir.join("carina.state.json"),
            serde_json::to_string(&upstream_state).unwrap(),
        )
        .unwrap();

        let provider_config: carina_core::parser::ExpandedProviderConfig = ProviderConfig {
            name: "test".to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        };
        let target = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Expr(root_resource_ref("net", "team_prefix")),
            InterpolationPart::Literal("-logs".into()),
        ]));
        let consumer = Resource::with_provider("test", "consumer.Pattern", "sink", None)
            .with_absolute_binding(absolute_binding("sink"))
            .with_attribute("target", target);
        let unresolved_resources = vec![consumer.clone()];
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers.push(provider_config);
        parsed.resources.push(consumer); // allow: direct — fixture test inspection
        parsed
            .upstream_states
            .push(carina_core::parser::UpstreamState {
                binding: absolute_binding("net"),
                source: std::path::PathBuf::from("../network"),
            });

        let mut cycle_guard = crate::commands::plan::seed_cycle_guard(
            &carina_core::paths::ResolvedPath::new(&consumer_dir).unwrap(),
        );
        let remote_bindings = crate::commands::plan::load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed.upstream_states,
            &carina_core::paths::ResolvedPath::new(&consumer_dir).unwrap(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut cycle_guard,
        )
        .await
        .expect("upstream state fixture must load");
        let wiring = ValidatedWiring::from_factories_for_test(
            &crate::test_support::TestCommandRuntime::new(),
            vec![Box::new(ConstraintFactory)],
            &[],
        );
        let ctx = wiring.context();
        let provider_configs = carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &remote_bindings,
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .expect("test provider configs must resolve");
        let canonical_resources =
            canonical_expanded_pair(&parsed, unresolved_resources, ctx.schemas());
        let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);
        let plan = create_plan_from_parsed_with_upstream_with_ctx(
            validated,
            &provider_configs,
            &carina_state::ObservedStateFile::for_test(None),
            true,
            ProgressSink::Human,
            &crate::commands::plan::LoadedUpstreamBindings::for_test(remote_bindings.clone()),
            &StateBlockClaims::default(),
            &crate::test_support::empty_state_block_targets(),
            crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
        )
        .await
        .expect("resolved-value violations must be represented by the plan");
        let plan = plan.resources();

        assert_eq!(plan.plan.errors().len(), 1, "{:#?}", plan.plan.errors());
        match &plan.plan.errors()[0].kind {
            PlanErrorKind::ResolvedValueConstraint {
                attributes,
                message,
                origins,
                ..
            } => {
                assert_eq!(attributes, &["target"]);
                assert_eq!(origins, &["net.team_prefix"]);
                assert!(message.contains("Tokyo_Platform-logs"), "{message}");
                assert!(message.contains("required pattern"), "{message}");
            }
            other => panic!("unexpected plan error: {other:?}"),
        }
        assert!(
            plan.plan.effects().is_empty(),
            "constraint failures must not produce effects: {:#?}",
            plan.plan.effects()
        );
    }

    #[tokio::test]
    async fn plan_refresh_reads_data_source_before_reporting_unrelated_module_constraint() {
        let constraint = PendingModuleConstraint::argument_validation(
            "value",
            0,
            not_bad("value"),
            "value must not be bad".to_string(),
        );
        let composition = pending_composition(vec![("value", text("bad"))], constraint);
        let data_source: DataSource =
            DataSource::with_provider("test", "lookup", "unrelated", None)
                .with_attribute("query", text("literal"));
        let provider_config: carina_core::parser::ExpandedProviderConfig = ProviderConfig {
            name: "test".to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        };
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers.push(provider_config);
        parsed.compositions.push(composition);
        parsed.data_sources.push(data_source);
        let reads = Arc::new(AtomicUsize::new(0));
        let wiring = ValidatedWiring::from_factories_for_test(
            &crate::test_support::TestCommandRuntime::new(),
            vec![Box::new(RecordingDataSourceFactory {
                reads: reads.clone(),
            })],
            &[],
        );
        let ctx = wiring.context();
        let provider_configs = carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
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
        let canonical_resources = canonical_expanded_pair(&parsed, Vec::new(), ctx.schemas());
        let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);
        let plan = create_plan_from_parsed_with_upstream_with_ctx(
            validated,
            &provider_configs,
            &carina_state::ObservedStateFile::for_test(None),
            true,
            ProgressSink::Human,
            &crate::commands::plan::LoadedUpstreamBindings::for_test(
                std::collections::BTreeMap::new(),
            ),
            &StateBlockClaims::default(),
            &crate::test_support::empty_state_block_targets(),
            crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
        )
        .await
        .expect("module violations must be represented by the plan");
        let plan = plan.resources();

        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "an unrelated module constraint must not block the query phase"
        );
        assert_eq!(plan.plan.errors().len(), 1, "{:#?}", plan.plan.errors());
        assert!(matches!(
            &plan.plan.errors()[0].kind,
            PlanErrorKind::ModuleConstraint(diagnostic)
                if diagnostic.module == "checked_module"
                    && diagnostic.instance == "root.checked"
                    && diagnostic.message == "value must not be bad"
        ));
    }

    #[tokio::test]
    async fn resolved_cross_argument_require_is_a_structured_plan_error() {
        let constraint = PendingModuleConstraint::require(
            0,
            ValidateExpr::Compare {
                lhs: Box::new(ValidateExpr::Var("left".to_string())),
                op: CompareOp::Eq,
                rhs: Box::new(ValidateExpr::Var("right".to_string())),
            },
            serde_json::from_value(serde_json::json!("'left and right must match'")).unwrap(),
        );
        let mut composition = pending_composition(
            vec![
                ("left", ref_value()),
                ("right", root_resource_ref("producer", "other")),
            ],
            constraint,
        );

        let errors = prepare_composition(
            vec![("value", text("left")), ("other", text("right"))],
            &mut composition,
        )
        .await
        .expect_err("resolved invalid require must fail planning");

        match &errors[0].kind {
            PlanErrorKind::ModuleConstraint(diagnostic) => {
                assert_eq!(diagnostic.arguments, ["left", "right"]);
                assert_eq!(diagnostic.message, "left and right must match");
                assert_eq!(
                    diagnostic.actuals,
                    [
                        ("left".to_string(), "'left'".to_string()),
                        ("right".to_string(), "'right'".to_string()),
                    ]
                );
            }
            other => panic!("unexpected plan error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn unknown_module_argument_stays_pending_without_rewriting_source() {
        let source = ref_value();
        let constraint = PendingModuleConstraint::argument_validation(
            "value",
            0,
            not_bad("value"),
            "value must not be bad".to_string(),
        );
        let mut composition = pending_composition(vec![("value", source.clone())], constraint);
        let unknown = Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            carina_core::resource::PendingReRead::not_found(),
        )));

        prepare_composition(vec![("value", unknown)], &mut composition)
            .await
            .expect("unknown module argument must remain pending");

        assert_eq!(composition.signature.pending_constraints.len(), 1);
        carina_core::assert_differ_eq!(composition.signature.arguments["value"].value(), &source);
    }

    #[tokio::test]
    async fn unpublished_module_argument_stays_pending_without_plan_error() {
        let source = ref_value();
        let constraint = PendingModuleConstraint::argument_validation(
            "value",
            0,
            not_bad("value"),
            "value must not be bad".to_string(),
        );
        let mut composition = pending_composition(vec![("value", source.clone())], constraint);

        prepare_composition(Vec::new(), &mut composition)
            .await
            .expect("an unpublished argument must remain pending during planning");

        assert_eq!(composition.signature.pending_constraints.len(), 1);
        carina_core::assert_differ_eq!(composition.signature.arguments["value"].value(), &source);
    }

    #[tokio::test]
    async fn satisfied_module_constraint_is_retained_for_apply_time_recheck() {
        let constraint = PendingModuleConstraint::argument_validation(
            "value",
            0,
            not_bad("value"),
            "value must not be bad".to_string(),
        );
        let mut composition = pending_composition(vec![("value", ref_value())], constraint);

        prepare_composition(vec![("value", text("good"))], &mut composition)
            .await
            .expect("satisfied constraint must pass");

        assert_eq!(composition.signature.pending_constraints.len(), 1);
    }

    #[tokio::test]
    async fn module_constraint_actuals_mask_secret_values() {
        let constraint = PendingModuleConstraint::argument_validation(
            "value",
            0,
            not_bad("value"),
            "value must not be bad".to_string(),
        );
        let mut composition = pending_composition(vec![("value", ref_value())], constraint);
        let secret = Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(text("bad")),
        ));

        let errors = prepare_composition(vec![("value", secret)], &mut composition)
            .await
            .expect_err("invalid secret value must fail without disclosure");
        let rendered = render_plan_error(&errors[0]);

        assert!(
            rendered.contains(&carina_core::resource::SecretInPublicPosition.to_string()),
            "{rendered}"
        );
        assert!(!rendered.contains("\"bad\""), "{rendered}");
        assert!(!rendered.contains("Secret("), "{rendered}");
    }
}

#[test]
fn settlement_loaded_validation_report_cannot_hide_pending_evidence() {
    use carina_core::validation::deferred_types::{ProviderTypeCheckSite, TypeCheckSession};
    let catalog = carina_core::parser::LoadedProviderContext::empty_for_test();
    let schemas = SchemaRegistry::new();
    let checks = TypeCheckSession::run(&catalog, |checks| {
        let expected = carina_core::parser::parse_type_expr_str(
            "Typo",
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        checks.record(
            &expected,
            ProviderTypeCheckSite::new(
                carina_core::parser::parse_file(
                    "\n  attributes { value: Missing = 'id' }",
                    Path::new("/project/main.crn"),
                    &carina_core::parser::ProviderContext::new(
                        carina_core::EnvironmentSnapshot::empty(),
                    ),
                )
                .unwrap()
                .attribute_params[0]
                    .type_check_location()
                    .clone(),
                "attribute 'x'",
            ),
        );
        let authored =
            carina_core::parser::parse_file("", Path::new("/project/main.crn"), checks.catalog())
                .unwrap();
        crate::commands::ConfigurationValidation {
            result: Ok(carina_core::identifier::canonicalize_file_prefixes(
                Default::default(),
                &schemas,
            )),
            authored_inputs: authored.authored_inputs().unwrap().clone(),
            warnings: Vec::new(),
        }
    });
    let report: ValidationReport = ValidationReport::settle(checks, &schemas);
    let errors = report.into_errors();
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0]
            .to_string()
            .contains("remained deferred in a fully loaded provider catalog")
    );
}

#[test]
fn reporting_load_findings_match_validation_source_policy() {
    let parsed = carina_core::parser::parse_file(
        "provider missing {}\n",
        Path::new("main.crn"),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let load = ProviderLoad::for_test_with_load_errors(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &parsed.providers,
        HashMap::from([("broken".into(), "broken provider failed".into())]),
    );
    let load = ReportingProviderLoad {
        context: load.context,
        load_errors: load.load_errors,
    };
    let reporting = load
        .load_findings(&parsed.providers, false)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let validation = provider_load_findings(
        &load.context,
        &load.load_errors,
        &parsed.providers,
        ValidationMode::from_skip_resource_validation(false),
    )
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>();
    assert_eq!(reporting, validation);
    let skipped = load.load_findings(&parsed.providers, true);
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].to_string(), "broken provider failed");
}

#[test]
fn partial_catalog_runs_loaded_resource_validation_and_honours_skip() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("main.crn"), "provider mock {}\nprovider broken {}\nmock.test.resource { name = 'bucket' bukcet = 'typo' }\n").unwrap();
    let project_path = carina_core::paths::ResolvedPath::new(directory.path()).unwrap();
    let loaded = carina_core::config_loader::load_configuration(
        &project_path,
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let providers = ProviderLoad::for_test_with_load_errors(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &loaded.parsed.providers,
        HashMap::from([("broken".into(), "broken provider failed".into())]),
    );
    let errors = providers
        .validation_report(&loaded.parsed, &project_path, false, &[])
        .into_errors();
    let messages = errors.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(messages.len(), 2, "{messages:#?}");
    assert!(
        messages.iter().any(|message| message.contains("bukcet")),
        "{messages:#?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message == "broken provider failed"),
        "{messages:#?}"
    );
    let skipped = providers
        .validation_report(&loaded.parsed, &project_path, true, &[])
        .into_errors();
    assert_eq!(skipped.len(), 1, "{skipped:#?}");
    assert_eq!(skipped[0].to_string(), "broken provider failed");
}

fn move_endpoints(edges: &[MoveEdge]) -> Vec<(ResolvedResourceId, ResolvedResourceId)> {
    edges
        .iter()
        .map(|edge| (edge.from().clone(), edge.to().clone()))
        .collect()
}

fn resolved_move_pairs_for_test(
    pairs: impl IntoIterator<Item = (ResolvedResourceId, ResolvedResourceId)>,
) -> carina_core::effect::ResolvedMovePairs {
    let mut plan = Plan::new();
    for (from, to) in pairs {
        plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
            from, to, None,
        )));
    }
    carina_core::effect::ResolvedMovePairs::from_saved_plan(plan.move_effects())
}

#[test]
fn destroy_refreshes_claimed_rows_in_dependency_order_before_unclaimed_rows() {
    let schemas = SchemaRegistry::new();
    let id = |name| ResolvedResourceId::with_provider_identity("mock", "test.resource", name, None);
    let mut state = StateFile::new();
    for name in ["c", "x", "a", "b"] {
        state
            .upsert_resource(
                ResourceState::try_applied("test.resource", name, "mock", format!("{name}-id"))
                    .unwrap(),
            )
            .unwrap();
    }
    let state = Some(state);
    let mut file = ExpandedInferredFile::default();
    file.resources = vec![
        Resource::from_id(id("d").into_inner())
            .with_absolute_binding(absolute_binding("d"))
            .with_attribute("comment", root_resource_ref("b", "identifier")),
        Resource::from_id(id("b").into_inner()).with_absolute_binding(absolute_binding("b")),
    ];
    let detected = DetectedDeferredForExpansionPrelude {
        prelude: DeferredForExpansionPrelude::new_for_test(&file, &state, &schemas).unwrap(),
        automatic_moves: DetectedAutomaticMoves::from_moves(Vec::new()),
    };
    let graph = carina_core::resolved_graph::resolve_expanded_graph(file.into()).unwrap();
    let configuration = StateRowConfiguration::resolve(
        &graph,
        &resolved_move_pairs_for_test([(id("x"), id("d"))]),
        &carina_core::identifier::OtherInstanceMatches::empty(),
        &detected.destroy_row_addresses(),
        &schemas,
    )
    .unwrap();
    let (rows, _) = detected.into_destroy_rows(&configuration);
    assert_eq!(
        rows.iter()
            .map(|(id, _)| id.as_resolved().identity_str())
            .collect::<Vec<_>>(),
        ["b", "x", "a", "c"],
    );
    assert_eq!(
        rows.iter()
            .map(|(_, row)| row.sort_name())
            .collect::<Vec<_>>(),
        ["b", "d", "a", "c"],
    );
}

#[test]
fn destroy_row_protection_combines_claims_and_overrides_persisted_directives() {
    use carina_core::resource::PreventDestroySource::{ExplicitDirective, SchemaDefault};

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        carina_core::schema::ResourceSchema::new("test.resource")
            .default_prevent_destroy()
            .validate()
            .unwrap(),
    );
    for (claims, persisted, expected) in [
        (vec![None, Some(true)], false, Some(ExplicitDirective)),
        (vec![Some(true), None], false, Some(ExplicitDirective)),
        (
            vec![Some(false), Some(true)],
            false,
            Some(ExplicitDirective),
        ),
        (vec![Some(false), None], false, Some(SchemaDefault)),
        (vec![Some(false), Some(false)], true, None),
        (vec![], true, Some(ExplicitDirective)),
        (vec![], false, None),
    ] {
        let mut stored =
            ResourceState::try_applied("test.resource", "old", "mock", "old-id").unwrap();
        let mut directives = stored.directives().clone();
        directives.set_prevent_destroy(persisted);
        stored.update_directives(directives);
        let mut state = StateFile::new();
        state.upsert_resource(stored).unwrap();
        let state = Some(state);
        let resources: Vec<_> = claims
            .iter()
            .enumerate()
            .map(|(index, protection)| {
                let mut resource = Resource::with_provider(
                    "mock",
                    "test.resource",
                    test_identity(format!("target{index}")),
                    None,
                );
                if let Some(protection) = protection {
                    resource.directives = resource.directives.with_prevent_destroy(*protection);
                }
                resource
            })
            .collect();
        let id = ResolvedResourceId::with_provider_identity("mock", "test.resource", "old", None);
        let pairs = resolved_move_pairs_for_test(resources.iter().map(|resource| {
            (
                id.clone(),
                ResolvedResourceId::try_new(resource.id.clone()).unwrap(),
            )
        }));
        let mut file = ExpandedInferredFile::default();
        file.resources = resources;
        let detected = DetectedDeferredForExpansionPrelude {
            prelude: DeferredForExpansionPrelude::new_for_test(&file, &state, &schemas).unwrap(),
            automatic_moves: DetectedAutomaticMoves::from_moves(Vec::new()),
        };
        let graph = carina_core::resolved_graph::resolve_expanded_graph(file.into()).unwrap();
        let configuration = StateRowConfiguration::resolve(
            &graph,
            &pairs,
            &carina_core::identifier::OtherInstanceMatches::empty(),
            &detected.destroy_row_addresses(),
            &schemas,
        )
        .unwrap();
        let (rows, removed) = detected.into_destroy_rows(&configuration);
        let entries: Vec<_> = rows.iter().collect();
        assert!(removed.is_empty());
        let [(row_id, row)] = entries.as_slice() else {
            panic!("expected one state row");
        };
        assert_eq!(row_id.as_resolved(), &id);
        assert_eq!(
            configuration
                .deletion_permit(row.refreshable().as_orphan(), &schemas)
                .err()
                .map(|protection| protection.source()),
            expected,
            "{claims:?}"
        );
        let persisted: Directives = row.refreshable().as_orphan().directives().into();
        let retirement_directives = row.configured_directives().unwrap_or(&persisted);
        assert_eq!(
            schemas
                .resolve_directives(id.as_inner(), SchemaKind::Resource, retirement_directives)
                .prevent_destroy_source(),
            expected,
            "retirement protection must agree for {claims:?}",
        );
    }
}

#[test]
fn destroy_row_move_protection_adds_to_unprotected_claims_and_preserves_unclaimed_protection() {
    use carina_core::resource::PreventDestroySource::ExplicitDirective;
    use carina_core::row_protection::{DeclaredProtectionReason, RowDeletionProtection};

    let schemas = SchemaRegistry::new();
    let id = |name| ResolvedResourceId::with_provider_identity("mock", "test.resource", name, None);
    let mut state = StateFile::new();
    for name in ["old", "o2", "recorded"] {
        let mut stored =
            ResourceState::try_applied("test.resource", name, "mock", format!("{name}-id"))
                .unwrap();
        let mut directives = stored.directives().clone();
        directives.set_prevent_destroy(name == "recorded");
        stored.update_directives(directives);
        state.upsert_resource(stored).unwrap();
    }
    let state = Some(state);
    let mut file = ExpandedInferredFile::default();
    file.resources = ["o2", "new"]
        .map(|name| {
            let mut resource = Resource::from_id(id(name).into_inner());
            resource.directives = resource.directives.with_prevent_destroy(name == "o2");
            resource
        })
        .into_iter()
        .collect();
    let detected = DetectedDeferredForExpansionPrelude {
        prelude: DeferredForExpansionPrelude::new_for_test(&file, &state, &schemas).unwrap(),
        automatic_moves: DetectedAutomaticMoves::from_moves(Vec::new()),
    };
    let graph = carina_core::resolved_graph::resolve_expanded_graph(file.into()).unwrap();
    let configuration = StateRowConfiguration::resolve(
        &graph,
        &resolved_move_pairs_for_test([(id("old"), id("o2")), (id("o2"), id("new"))]),
        &carina_core::identifier::OtherInstanceMatches::empty(),
        &detected.destroy_row_addresses(),
        &schemas,
    )
    .unwrap();
    let (rows, _) = detected.into_destroy_rows(&configuration);
    let (_, row) = rows
        .iter()
        .find(|(address, _)| address.as_resolved() == &id("o2"))
        .unwrap();
    assert_eq!(row.claims.len(), 1);
    assert!(row.claims[0].protection().is_none());
    let Err(RowDeletionProtection::Declared(protection)) =
        configuration.deletion_permit(row.refreshable().as_orphan(), &schemas)
    else {
        panic!("the move group must protect the unprotected claim");
    };
    assert_eq!(protection.source, ExplicitDirective);
    assert!(matches!(
        protection.reason,
        DeclaredProtectionReason::MoveConnected { .. }
    ));
    let (_, row) = rows
        .iter()
        .find(|(address, _)| address.as_resolved() == &id("recorded"))
        .unwrap();
    assert!(row.claims.is_empty());
    assert_eq!(
        configuration
            .deletion_permit(row.refreshable().as_orphan(), &schemas)
            .unwrap_err(),
        RowDeletionProtection::Existing(ExplicitDirective)
    );
}

#[test]
fn validate_rejects_empty_interpolation_in_export_value() {
    let parsed = parse(
        "exports { url = \"${}\" }\n",
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("export fixture parses");
    let parsed = resolve_file_for_test(parsed);
    let errors = parsed
        .validate_expansion_boundary(carina_core::parser::ParserPlaceholderBoundary::ExpandedFile)
        .expect_err("empty interpolation must fail expansion")
        .into_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    let message = errors[0].to_string();
    assert!(
        message.contains("exports") && message.contains("url"),
        "{message}"
    );
}
#[test]
fn validate_rejects_empty_interpolation_in_attribute_param_default() {
    let parsed = parse(
        "attributes { region = \"${}\" }\n",
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("attribute fixture parses");
    let parsed = resolve_file_for_test(parsed);
    let errors = parsed
        .validate_expansion_boundary(carina_core::parser::ParserPlaceholderBoundary::ExpandedFile)
        .expect_err("empty interpolation must fail expansion")
        .into_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
}

#[tokio::test]
async fn builtin_wiring_keeps_alias_storage_and_normalizer_observations_scoped() {
    carina_core::validation::deferred_types::with_session_for_test_async(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        async |session| {
            use carina_core::resource::Directives;

            for explicit in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let state_path = directory.path().join("mock.json");
                let maximum = directory.path().join("max");
                let runtime = crate::test_support::TestCommandRuntime::with_mock(
                    carina_provider_mock::MockBehavior {
                        observations: carina_provider_mock::MockObservations {
                            max_active: Some(maximum.clone()),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    carina_provider_mock::MockScope::file(state_path.clone()).unwrap(),
                );
                let providers = if explicit {
                    parse(
                        "provider mock {}\n",
                        &carina_core::parser::ProviderContext::new(
                            carina_core::EnvironmentSnapshot::empty(),
                        ),
                    )
                    .unwrap()
                    .into_expanded(
                        &carina_core::schema::SchemaRegistry::new(),
                        &carina_core::parser::ProviderContext::new(
                            carina_core::EnvironmentSnapshot::empty(),
                        ),
                    )
                    .unwrap()
                    .providers
                } else {
                    Vec::new()
                };
                let resolved = validated_provider_configs(providers);
                let loaded = ProviderLoad::load(
                    &runtime,
                    resolved.as_provider_configs(),
                    &carina_core::paths::ResolvedPath::new(directory.path()).unwrap(),
                    &mut crate::commands::human_provider_notices(runtime.color_mode()),
                )
                .unwrap()
                .into_complete()
                .unwrap();
                let ctx = &loaded.context;
                std::fs::write(&maximum, "existing observation").unwrap();
                let _normalizers = create_normalizers_from_configs_with_ctx(
                    ctx,
                    &crate::commands::apply::saved_plan::VerifiedSavedPlanProviderInputs::for_test(
                        resolved.clone(),
                    ),
                    &carina_core::provider::ProviderPlan::state_only(),
                )
                .await
                .unwrap();
                assert!(!state_path.exists());
                assert_eq!(
                    std::fs::read_to_string(&maximum).unwrap(),
                    "existing observation"
                );
                assert!(matches!(
                    ctx.provider_artifacts.get("mock"),
                    Some(LoadedProviderArtifact::BuiltIn)
                ));
                let provider = get_provider_with_ctx(
                    ctx,
                    &resolved,
                    ProgressSink::Human,
                    &carina_core::provider::ProviderPlan::state_only(),
                )
                .await
                .unwrap();
                let resource = Resource::with_provider("mock", "test.resource", "same", None)
                    .with_attribute(
                        "name",
                        Value::Concrete(ConcreteValue::String("same".into())),
                    );
                let id = resource.id.clone();
                let bindings = ResolvedBindings::default();
                let gate = carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
                let preparation = carina_core::executor::ProviderPreparationContext::for_test(
                    &bindings,
                    &gate,
                    &[],
                    &carina_core::provider::NoopNormalizer,
                    ctx.schemas(),
                    session,
                );
                let request = carina_core::executor::prepare_create_request(resource, &preparation)
                    .await
                    .unwrap();
                let prepared = carina_core::replacement::create_permit_with_schemas_for_test(
                    request,
                    ctx.schemas(),
                );
                let (create, cancellation) =
                    carina_core::test_utils::prepared_write::dispatch_create_outcome(
                        &provider, prepared,
                    );
                let identifier = create.await.unwrap().identifier().clone();
                drop(cancellation);
                let read_id = if explicit {
                    id.clone()
                } else {
                    let mut legacy = id.clone();
                    legacy.provider.clear();
                    legacy
                };
                assert!(
                    carina_core::managed_read::read_managed_resource_once(
                        &provider,
                        &read_id,
                        &identifier
                    )
                    .await
                    .unwrap()
                    .into_state()
                    .exists
                );
                carina_core::executor::dispatch_delete(
                    &provider,
                    carina_core::executor::delete_permit_for_test(
                        read_id.clone(),
                        identifier.clone(),
                        Directives::default(),
                    ),
                    &carina_core::schema::SchemaRegistry::new(),
                )
                .await
                .unwrap();
                assert!(
                    !carina_core::managed_read::read_managed_resource_once(
                        &provider,
                        &id,
                        &identifier
                    )
                    .await
                    .unwrap()
                    .into_state()
                    .exists
                );
                assert_eq!(runtime.provider_load_count(), 1);
            }
        },
    )
    .await;
}

#[tokio::test]
async fn round2_binding_stability_reuses_normalized_inputs() {
    carina_core::validation::deferred_types::with_session_for_test_async(
        &carina_core::parser::LoadedProviderContext::empty_for_test(),
        async |session| {
            struct AlreadyNormalized;
            impl ProviderNormalizer for AlreadyNormalized {
                fn normalize_desired<'a>(
                    &'a self,
                    _: &'a mut [carina_core::resource::ProviderResource],
                ) -> BoxFuture<'a, ProviderResult<()>> {
                    Box::pin(async {
                        Err(ProviderError::internal(
                            "desired values must not be normalized again",
                        ))
                    })
                }
                fn normalize_state<'a>(
                    &'a self,
                    _: &'a mut carina_core::provider::StateTransformMap,
                ) -> BoxFuture<'a, ProviderResult<()>> {
                    Box::pin(async {
                        Err(ProviderError::internal(
                            "read values must not be normalized again",
                        ))
                    })
                }
                fn hydrate_read_state<'a>(
                    &'a self,
                    _: &'a mut carina_core::provider::StateTransformMap,
                    _: &'a carina_core::provider::SavedAttrs,
                ) -> BoxFuture<'a, ProviderResult<()>> {
                    carina_core::provider::ready_noop()
                }
            }
            let parsed = parse(
                "",
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .unwrap()
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .unwrap();
            let mut schemas = SchemaRegistry::new();
            schemas.insert(
                "test",
                PatternResourceSchema::new("test.Widget")
                    .attribute(
                        PatternAttributeSchema::optional("name", PatternAttributeType::string())
                            .build(),
                    )
                    .validate()
                    .unwrap(),
            );
            let resource = Resource::with_provider("test", "test.Widget", "example", None)
                .with_attribute(
                    "name",
                    Value::Concrete(ConcreteValue::String("normalized".into())),
                );
            let state =
                carina_core::resource::State::<carina_core::resource::NoPlaceholder>::existing(
                    resource.id.clone(),
                    resource.resolved_attributes(),
                )
                .with_identifier("id");
            let current = HashMap::from([(resource.id.clone(), Current::from_state(state))]);
            let mut provider =
                comparison_provider_for_resources(&schemas, std::slice::from_ref(&resource));
            provider.add_initialized_normalizer(crate::provider_text_fixtures::normalizer(
                "test",
                Box::new(AlreadyNormalized),
            ));
            let saved = carina_core::provider::RawSavedAttrs::default().lift(&schemas);
            let stability = derive_managed_binding_stability(
                &parsed,
                std::slice::from_ref(&resource),
                ManagedBindingStabilityContext {
                    managed_current: &current,
                    data_source_values: &DataSourceValues::empty(),
                    schemas: &schemas,
                    saved_attrs: &saved,
                    prev_explicit: &HashMap::new(),
                    remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                        Default::default(),
                    ),
                    wait_aliases: &[],
                    provider: &provider,
                    reference_preparation:
                        &mut carina_core::references::ReferencePreparation::default(),
                    session,
                },
            )
            .await
            .unwrap();
            assert_eq!(
                stability[&resource.id],
                carina_core::binding_index::ManagedBindingStability::NoPlannedEffect
            );
        },
    )
    .await;
}

#[test]
fn plan_knowledge_error_is_terminal_and_renders_its_attribute_once() {
    let resource: Resource = Resource::with_provider("mock", "test.resource", "pending", None);
    let values = IndexMap::from([(
        "value".to_owned(),
        Value::Deferred(DeferredValue::Interpolation(vec![])),
    )]);
    let mut errors = Vec::new();
    project_plan_attributes(
        &resource.id,
        &values,
        &ResolvedBindings::default(),
        &mut errors,
    );
    let PlanError {
        resource_id,
        kind: carina_core::plan::PlanErrorKind::Knowledge { attribute, error },
    } = errors.pop().expect("one classified attribute error")
    else {
        panic!("typed knowledge failure");
    };
    let error = PlanPreparationError::Knowledge {
        resource: Box::new(resource_id),
        attribute,
        error: *error,
    };
    assert!(std::error::Error::source(&error).is_none());
    assert_eq!(error.to_string().matches(".value:").count(), 1);
}

#[test]
fn retry_policy_inherits_transient_causes_and_respects_explicit_overrides() {
    use carina_core::provider_text::Retryability;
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

#[tokio::test]
async fn provider_config_directory_builtin_rejects_undeclared_values() {
    for declaration in ["provider mock", "let east = provider mock"] {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("providers.crn"),
            format!(
                "{}{declaration} {{ opaque = Opaque }}\n",
                if declaration.starts_with("let ") {
                    "provider mock {}\n"
                } else {
                    ""
                }
            ),
        )
        .unwrap();
        std::fs::write(
            directory.path().join("values.crn"),
            "let Opaque = 18446744073709551615s\n",
        )
        .unwrap();
        let context =
            carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let schemas = carina_core::schema::SchemaRegistry::new();
        let loaded = carina_core::config_loader::load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(directory.path()).unwrap(),
            &context,
            &schemas,
        )
        .unwrap();
        let providers = (*loaded.parsed)
            .clone()
            .into_expanded(&schemas, &context)
            .unwrap()
            .providers;
        let resolved = validated_provider_configs(providers);
        let runtime = crate::test_support::TestCommandRuntime::with_mock(
            Default::default(),
            carina_provider_mock::MockScope::memory(),
        );
        let load = ProviderLoad::load(
            &runtime,
            resolved.as_provider_configs(),
            &carina_core::paths::ResolvedPath::new(directory.path()).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .unwrap()
        .into_complete()
        .unwrap();
        let error = get_provider_with_ctx(
            &load.context,
            &resolved,
            ProgressSink::Human,
            &carina_core::provider::ProviderPlan::state_only(),
        )
        .await
        .err()
        .expect("undeclared keys must fail before wire conversion");
        assert!(error.to_string().contains("Unknown attribute 'opaque'"));
    }
}

fn builtin_normalization_fixture() -> (WiringContext, ResolvedProviderConfigs) {
    let configs = carina_core::test_utils::configuration::provider_directory(
        "provider mock { validate_config_trap = true }",
        "let sibling = 'value'",
    );
    let runtime = crate::test_support::TestCommandRuntime::new();
    let ctx = WiringContext::new_for_test_with_provider_phase(
        &runtime,
        vec![],
        configs.as_provider_configs(),
    );
    (ctx, configs)
}

#[test]
fn state_normalization_does_not_construct_the_builtin_provider() {
    let (ctx, configs) = builtin_normalization_fixture();
    normalize_state_with_ctx(
        &ctx,
        &configs,
        &mut HashMap::new(),
        &provider_mod::ProviderPlan::state_only(),
    )
    .expect("native state normalization has no provider factory call");
}

#[tokio::test]
async fn builtin_normalization_uses_only_its_dedicated_factory() {
    let (ctx, configs) = builtin_normalization_fixture();
    create_normalizers_from_configs_with_ctx(
        &ctx,
        &crate::commands::apply::saved_plan::VerifiedSavedPlanProviderInputs::for_test(
            configs.clone(),
        ),
        &provider_mod::ProviderPlan::state_only(),
    )
    .await
    .expect("native normalization admits the dedicated factory's empty configuration");
}

#[test]
fn schema_override_errors_choose_the_first_argument() {
    for _ in 0..64 {
        let overrides = [
            ("zulu".to_owned(), PathBuf::from("missing-zulu.wasm")),
            ("alpha".to_owned(), PathBuf::from("missing-alpha.wasm")),
        ]
        .into_iter()
        .collect();
        let error = schema_check_provider_configs(&[], &overrides).unwrap_err();
        assert_eq!(
            error.to_string(),
            "provider schema override names undeclared default provider 'zulu'"
        );
    }
}

#[tokio::test]
async fn plan_read_outcomes_retain_matching_sources_for_observation_output() {
    use carina_core::parser::ProviderContext;
    use carina_state::state::ResourceState;

    let parsed = parse(
        r#"
provider test {}

let shared = read test.shared.Type {}
"#,
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("parse managed-to-data-source fixture");
    let data_source_id = parsed.data_sources[0].id.clone();
    let identity = data_source_id
        .identity()
        .expect("let-bound data source identity is resolved")
        .clone();
    let mut prior_row = ResourceState::try_applied(
        data_source_id.resource_type.clone(),
        identity,
        data_source_id.provider.clone(),
        "managed-provider-id",
    )
    .expect("fixture identifier is non-empty");
    prior_row.binding = Some(absolute_binding("shared"));
    prior_row.set_persisted_attribute(
        "managed_saved",
        serde_json::json!("managed-write-only-value"),
    );
    let partial_read = carina_core::resource::PartialReadMarker::new(
        carina_core::resource::PendingReRead::incomplete("managed read omitted an attribute"),
        BTreeSet::from(["managed_missing".to_string()]),
    )
    .expect("fixture has a missing attribute");
    prior_row = crate::fixture_resource_state_metadata(
        prior_row,
        Some(vec!["managed_saved".to_string()]),
        Some(Some(partial_read.clone())),
    );
    let mut state_file = StateFile::new();
    state_file
        .upsert_resource(prior_row)
        .expect("test state row is unique");
    let state_file = Some(state_file);
    let provider_configs = resolved_provider_configs(&parsed);
    let wiring = ValidatedWiring::from_factories_for_test_with_provider_phase(
        &crate::test_support::TestCommandRuntime::new(),
        vec![Box::new(ManagedAndDataSourceFactory)],
        provider_configs.as_provider_configs(),
    );
    let ctx = wiring.context();
    let canonical_resources = canonical_pair(
        &parsed,
        parsed.resources.clone(), // allow: direct — plan-time reconciliation
        ctx.schemas(),
    );
    let validated = ValidatedConfig::from_wiring_for_test(wiring, canonical_resources);

    let plan_context = create_plan_from_parsed_with_upstream_with_ctx(
        validated,
        &provider_configs,
        &carina_state::ObservedStateFile::for_test((state_file).clone()),
        true,
        ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(std::collections::BTreeMap::new()),
        &StateBlockClaims::default(),
        &crate::test_support::empty_state_block_targets(),
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await
    .expect("managed orphan and same-id data source must coexist through planning");
    let plan_context = plan_context.resources();

    let read_ids = plan_context
        .data_source_values
        .read_states()
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    assert_eq!(
        read_ids.len(),
        1,
        "measurement reaches a real data-source read"
    );
    for id in read_ids {
        assert!(
            plan_context
                .data_sources
                .iter()
                .any(|source| &source.id == id)
        );
        assert!(
            plan_context
                .data_source_values
                .data_sources()
                .iter()
                .any(|source| &source.id == id)
        );
    }
    eprintln!(
        "S5 production plan: 1 read, 0 missing ctx.data_sources entries; total read/source pairing retained"
    );
}

// Compatibility measurement: native reads do not establish the map-key invariant.
#[tokio::test]
async fn native_refresh_can_return_an_embedded_id_different_from_lookup_key() {
    let provider = ReadWithRetryProvider::new(ReadBehavior::WrongIdentity);
    let id = ResourceId::with_identity("test.Resource", "expected");
    let loaded = crate::test_support::refresh_current(Current::from_state(
        State::existing(id.clone(), HashMap::new()).with_identifier("expected-id"),
    ));
    let current = refresh_loaded_resource_with_retry(
        &crate::provider_text_fixtures::boundary(Box::new(provider)),
        loaded,
        None,
        &SchemaRegistry::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        current.id(),
        &ResourceId::with_identity("test.Resource", "unexpected")
    );
    assert_ne!(current.id(), &id);
}

#[test]
fn moved_source_collision_ignores_object_instances() {
    for (source_instance, desired_instance) in [
        (None, None),
        (Some("east"), Some("east")),
        (Some("east"), None),
        (None, Some("east")),
    ] {
        let from = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "a",
            source_instance.map(str::to_owned),
        );
        let to = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "m",
            source_instance.map(str::to_owned),
        );
        let desired = [Resource::with_provider(
            "mock",
            "test.resource",
            "a",
            desired_instance.map(str::to_owned),
        )];
        let deferred =
            carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]);
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::new("test.resource", "a", "mock")
                    .with_provider_instance_for_test(source_instance.map(str::to_owned)),
            )
            .unwrap();
        let moves = resolved_move_pairs_for_test([(from, to)]);
        let error = validate_plan_time_state_block_collisions(
            &resolved_desired_addresses(&desired, &deferred),
            &moves,
            &crate::test_support::empty_state_block_targets(),
            &Some(state),
        )
        .expect_err("a move source and a new definition share one state row");
        let AppError::Validation(message) = error else {
            panic!("{error:?}")
        };
        assert_eq!(
            message,
            "moved/rename pair from mock.test.resource a collides with a desired resource: applying this plan would both upsert and clean up the same resource id. First apply the moved block without a definition of that resource; then remove the moved block, add the definition and apply again."
        );
    }
}

#[test]
fn moved_source_deferred_collision_requires_the_same_provider_instance() {
    for (source_instance, desired_instance) in [
        (None, None),
        (Some("east"), Some("east")),
        (Some("east"), None),
        (None, Some("east")),
        (Some("east"), Some("west")),
    ] {
        let deferred =
            carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                carina_core::parser::DeferredForExpression::new(
                    None,
                    1,
                    "for (_, item) in producer.strings".to_owned(),
                    carina_core::parser::DeferredForTarget::bound(absolute_binding("rs")).unwrap(),
                    root_resource_ref("producer", "strings"),
                    carina_core::parser::ForBinding::Indexed("_".into(), "item".into()),
                    Resource::with_provider(
                        "mock",
                        "test.resource",
                        "pending",
                        desired_instance.map(str::to_owned),
                    ),
                ),
            ]);
        let from = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "rs[0]",
            source_instance.map(str::to_owned),
        );
        let to = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "m",
            source_instance.map(str::to_owned),
        );
        let moves = resolved_move_pairs_for_test([(from, to)]);
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::new("test.resource", "rs[0]", "mock")
                    .with_provider_instance_for_test(source_instance.map(str::to_owned)),
            )
            .unwrap();
        let result = validate_plan_time_state_block_collisions(
            &resolved_desired_addresses(&[], &deferred),
            &moves,
            &crate::test_support::empty_state_block_targets(),
            &Some(state),
        );
        if source_instance == desired_instance {
            let AppError::Validation(message) = result.unwrap_err() else {
                panic!("expected a deferred move-source collision");
            };
            assert_eq!(
                message,
                "moved/rename pair from mock.test.resource rs[0] collides with a desired resource: applying this plan would both upsert and clean up the same resource id"
            );
        } else {
            result.expect("a deferred template under another instance does not claim the source");
        }
    }
}

#[test]
fn moved_source_collision_omits_migration_advice_for_swaps_and_shifts() {
    for (pairs, desired, collision) in [
        ([("a", "b"), ("b", "a")], ["a", "b"], "a"),
        ([("a", "b"), ("b", "c")], ["b", "c"], "b"),
    ] {
        let id = |address| {
            ResolvedResourceId::with_provider_identity("mock", "test.resource", address, None)
        };
        let moves =
            resolved_move_pairs_for_test(pairs.into_iter().map(|(from, to)| (id(from), id(to))));
        let desired = desired.map(|address| Resource::from_id(id(address).into_inner()));
        let deferred =
            carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]);
        let AppError::Validation(message) = validate_plan_time_state_block_collisions(
            &resolved_desired_addresses(&desired, &deferred),
            &moves,
            &crate::test_support::empty_state_block_targets(),
            &None,
        )
        .unwrap_err() else {
            panic!("expected a move-source collision");
        };
        assert_eq!(
            message,
            format!(
                "moved/rename pair from mock.test.resource {collision} collides with a desired resource: applying this plan would both upsert and clean up the same resource id"
            )
        );
    }
}

#[test]
fn moved_source_reuse_allows_absent_sources_and_two_step_migration() {
    for (source_instance, desired_instance) in [(Some("east"), None), (None, Some("east"))] {
        for (state_address, keep_moved, declare_source) in [
            (Some("a"), true, false),
            (Some("m"), true, false),
            (Some("m"), true, true),
            (None, true, true),
            (Some("m"), false, true),
        ] {
            let blocks: Vec<carina_core::parser::ExpandedStateBlock> = if keep_moved {
                vec![StateBlock::Moved {
                    addresses: MovedAddresses::for_test("mock", "test.resource", "a", "m"),
                }]
            } else {
                Vec::new()
            };
            let mut state = StateFile::new();
            if let Some(address) = state_address {
                state
                    .upsert_resource(
                        ResourceState::try_applied("test.resource", address, "mock", "object")
                            .unwrap()
                            .with_provider_instance_for_test(source_instance.map(str::to_owned)),
                    )
                    .unwrap();
            }
            let state = Some(loaded_state_for_test(&state));
            let mut desired = vec![Resource::with_provider(
                "mock",
                "test.resource",
                "m",
                source_instance.map(str::to_owned),
            )];
            if declare_source {
                desired.push(Resource::with_provider(
                    "mock",
                    "test.resource",
                    "a",
                    desired_instance.map(str::to_owned),
                ));
            }
            let moves = ResolvedMovePairs::from_addressed_moves(
                resolve_explicit_moved_blocks(&blocks, &state, |_| None, &mut |_| {}).unwrap(),
            );
            assert_eq!(
                moves.len(),
                usize::from(state_address == Some("a") && keep_moved)
            );
            let deferred =
                carina_core::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]);
            validate_plan_time_state_block_collisions(
                &resolved_desired_addresses(&desired, &deferred),
                &moves,
                &crate::test_support::empty_state_block_targets(),
                &state,
            )
            .expect("an inactive move or a separate migration step must remain valid");
        }
    }
}
