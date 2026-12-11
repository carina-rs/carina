//! Correct-behavior regressions for the first slice of carina#4301.

use std::sync::Arc;

use carina_core::{
    EnvironmentSnapshot,
    config_loader::{load_configuration, load_configuration_for_saved_rehydration},
    module_resolver::resolve_modules_with_providerless_config,
    parser::ProviderContext,
    paths::ResolvedPath,
    resource::{ConcreteValue, DeferredValue, Value, ValueKind},
    schema::{
        AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry, StructField, TypeIdentity,
    },
};

fn text<P: ValueKind>(value: &str) -> Value<P> {
    Value::Concrete(ConcreteValue::String(value.into()))
}

fn secret(value: Value) -> Value {
    Value::Deferred(DeferredValue::Secret(
        carina_core::resource::SecretPayload::from_observation(value),
    ))
}

fn fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    dir
}

#[test]
fn issue_2791_secret_validation_matrix() {
    let custom = AttributeType::refined_string_with_validator(
        TypeIdentity::bare("Rejected"),
        None,
        None,
        carina_core::schema::validator(|_| {
            Err(carina_core::schema::TypeError::ValidationFailed {
                message: "private-validation-message".into(),
            })
        }),
        None,
    );
    let cases = [
        (
            "primitive",
            AttributeType::int(),
            text("private-invalid-int"),
        ),
        (
            "enum",
            AttributeType::enum_(
                TypeIdentity::bare("Choice"),
                Some(vec!["ok".into()]),
                vec![],
                None,
                None,
            ),
            text("private-invalid-enum"),
        ),
        ("custom", custom, text("private-custom")),
        (
            "list",
            AttributeType::list(AttributeType::int()),
            Value::Concrete(ConcreteValue::List(vec![secret(text("private-item"))])),
        ),
        (
            "map",
            AttributeType::map(AttributeType::int()),
            Value::Concrete(ConcreteValue::Map(
                indexmap::indexmap! { "key".into() => secret(text("private-entry")) },
            )),
        ),
        (
            "struct",
            AttributeType::struct_(
                "Record",
                vec![StructField::required("count", AttributeType::int()).build()],
            ),
            Value::Concrete(ConcreteValue::Map(
                indexmap::indexmap! { "count".into() => secret(text("private-field")) },
            )),
        ),
    ];
    let mut failures = Vec::new();
    for (label, ty, invalid) in cases {
        let schema = ResourceSchema::new("test.Record")
            .attribute(AttributeSchema::required("value", ty).build())
            .validate()
            .unwrap();
        let attribute = schema.effective_attribute("value").unwrap();
        for (position, value) in [("inner", invalid.clone()), ("whole", secret(invalid))] {
            match attribute.validate(&value) {
                Ok(()) => failures.push(format!("{label}/{position}: invalid value accepted")),
                Err(error) => {
                    let rendered = format!("{error:?} {error}");
                    if (value_is_secret(&value) || matches!(label, "list" | "map" | "struct"))
                        && rendered.contains("private-")
                    {
                        failures.push(format!("{label}/{position}: protected diagnostic leaked"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

fn value_is_secret(value: &Value) -> bool {
    matches!(value, Value::Deferred(DeferredValue::Secret(_)))
}

#[test]
fn issue_3979_validate_strict_rejects_secret_missing_env_and_decrypt() {
    let mut failures = Vec::new();
    for (label, expression) in [
        ("env", "env(\"CARINA_4301_MISSING\")"),
        ("decrypt", "decrypt(\"private-ciphertext\")"),
    ] {
        for protected in [false, true] {
            let expression = if protected {
                format!("secret({expression})")
            } else {
                expression.into()
            };
            let source = format!(
                "let target = mock.test.resource {{ name = \"target\" comment = {expression} }}\n"
            );
            let dir = fixture(&[
                ("main.crn", &source),
                ("providers.crn", "provider mock {}\n"),
            ]);
            let mut context = ProviderContext::new(EnvironmentSnapshot::empty());
            context.decryptor = Some(Arc::new(|_, _| {
                Err(carina_core::parser::DecryptError::Other)
            }));
            match load_configuration(&ResolvedPath::new(dir.path()).unwrap(), &context) {
                Ok(_) => failures.push(format!(
                    "{label}/secret={protected}: strict validation accepted failing builtin"
                )),
                Err(error) if protected && error.contains("private-") => {
                    failures.push(format!("{label}: protected failure leaked"))
                }
                Err(_) => {}
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

#[test]
fn issue_3979_saved_rehydration_retains_unavailable_candidates() {
    let expression = "env(\"private-missing-env\")";
    let dir = fixture(&[
        ("providers.crn", "provider mock {}\n"),
        ("value.crn", &format!("let token = {expression}\n")),
    ]);
    let context = ProviderContext::new(EnvironmentSnapshot::empty());
    let loaded = load_configuration_for_saved_rehydration(
        &ResolvedPath::new(dir.path()).unwrap(),
        &context,
        &SchemaRegistry::new(),
    )
    .expect("rehydration must retain failed candidate evidence regardless of protection");
    let token = loaded.parsed.variables["token"].as_value();
    assert!(matches!(
        token,
        Value::Deferred(DeferredValue::Unavailable { .. })
    ));
}

#[test]
fn issue_3979_retained_coalesce_does_not_execute_during_strict_resolution() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = fixture(&[
        ("providers.crn", "provider mock {}\n"),
        (
            "main.crn",
            "let origin = mock.test.resource { name = \"origin\" }\nlet target = mock.test.resource { name = \"target\" comment = decrypt(origin.comment ?? origin.identifier) }\n",
        ),
    ]);
    let calls = Arc::new(AtomicUsize::new(0));
    let decrypt_calls = Arc::clone(&calls);
    let mut context = ProviderContext::new(EnvironmentSnapshot::empty());
    context.decryptor = Some(Arc::new(move |_, _| {
        decrypt_calls.fetch_add(1, Ordering::SeqCst);
        Err(carina_core::parser::DecryptError::Other)
    }));
    let loaded = load_configuration(&ResolvedPath::new(dir.path()).unwrap(), &context)
        .expect("a retained fallback is not required yet");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(matches!(
        loaded.parsed.resources[1].get_attr("comment"),
        Some(Value::Deferred(DeferredValue::Secret(_)))
    ));
}

#[test]
fn bootstrap_and_saved_loading_only_demand_consumed_backend_values() {
    let directory = fixture(&[
        (
            "main.crn",
            "let item = mock.test.resource { name = 'item' }\n",
        ),
        (
            "providers.crn",
            "provider mock {}\nlet token = env('UNSET_X')\nlet unused = env('UNSET_Y')\n",
        ),
        ("backend.crn", "backend local { path = 'state.json' }\n"),
    ]);
    let path = ResolvedPath::new(directory.path()).unwrap();
    let context = ProviderContext::new(EnvironmentSnapshot::empty());
    for loader in [
        carina_core::config_loader::load_configuration_for_bootstrap,
        saved_load_with_rendered_error,
    ] {
        let loaded = loader(&path, &context, &SchemaRegistry::new()).unwrap();
        assert!(matches!(
            loaded
                .parsed
                .variables
                .get("token")
                .map(|value| value.as_value()),
            Some(Value::Deferred(DeferredValue::Unavailable { .. }))
        ));
        assert!(matches!(
            loaded
                .parsed
                .variables
                .get("unused")
                .map(|value| value.as_value()),
            Some(Value::Deferred(DeferredValue::Unavailable { .. }))
        ));
    }
}

#[test]
fn saved_loading_rejects_unavailable_backend_values_with_location() {
    let directory = fixture(&[
        (
            "main.crn",
            "let item = mock.test.resource { name = 'item' }\n",
        ),
        ("providers.crn", "provider mock {}\n"),
        ("backend.crn", "backend s3 { bucket = env('MISSING') }\n"),
    ]);
    let context = ProviderContext::new(EnvironmentSnapshot::empty());
    let error = carina_core::config_loader::load_configuration_for_saved_rehydration(
        &ResolvedPath::new(directory.path()).unwrap(),
        &context,
        &SchemaRegistry::new(),
    )
    .err()
    .unwrap();
    let error = error.to_string();
    assert!(error.contains("backend.crn:1:"), "{error}");
    assert!(
        error.contains("environment variable 'MISSING' is not set"),
        "{error}"
    );
}

#[test]
fn metadata_backend_demands_its_let_dependency_but_not_unrelated_lets() {
    let directory = fixture(&[
        (
            "main.crn",
            "let item = mock.test.resource { name = 'item' }\n",
        ),
        (
            "providers.crn",
            "provider mock {}\nlet token = env('UNSET_X')\nlet unrelated = env('UNSET_Y')\n",
        ),
        ("backend.crn", "backend local { path = token }\n"),
    ]);
    let context = ProviderContext::new(EnvironmentSnapshot::empty());
    for loader in [
        carina_core::config_loader::load_configuration_for_bootstrap,
        saved_load_with_rendered_error,
    ] {
        let error = loader(
            &ResolvedPath::new(directory.path()).unwrap(),
            &context,
            &SchemaRegistry::new(),
        )
        .err()
        .unwrap();
        assert!(error.contains("backend.crn:1:"), "{error}");
        assert!(
            error.contains("environment variable 'UNSET_X' is not set"),
            "{error}"
        );
        assert!(!error.contains("UNSET_Y"), "{error}");
    }
}

#[test]
fn r5_bootstrap_phase_survives_providerless_module_resolution() {
    let dir = fixture(&[
        (
            "main.crn",
            "let child = use { source = './child' }\nlet instance = child {}\n",
        ),
        (
            "child/main.crn",
            "arguments { name: String = 'safe' }\nlet unused = env('R5_MODULE_UNSET')\nlet item = mock.test.resource { name = name }\n",
        ),
    ]);
    let context = ProviderContext::new(EnvironmentSnapshot::empty());
    let path = ResolvedPath::new(dir.path()).unwrap();
    let loaded =
        carina_core::config_loader::parse_directory_for_bootstrap(&path, &context).unwrap();
    let expanded =
        carina_core::validation::deferred_types::with_session_for_test(&context, |session| {
            resolve_modules_with_providerless_config(
                loaded,
                &path,
                session,
                &SchemaRegistry::new(),
                carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            )
        })
        .unwrap();
    assert_eq!(expanded.resources.len(), 1);
}

#[test]
fn r5_saved_loader_classifies_failed_backend_roots() {
    use carina_core::config_loader::ConfigurationLoadFailureKind;
    let context = ProviderContext::new(EnvironmentSnapshot::empty());
    for expression in [
        "env('R5_BACKEND_UNSET')",
        "['safe'][7]",
        "secret(env('R5_BACKEND_UNSET'))",
    ] {
        let dir = fixture(&[(
            "backend.crn",
            &format!("backend local {{ path = {expression} }}\n"),
        )]);
        let error = load_configuration_for_saved_rehydration(
            &ResolvedPath::new(dir.path()).unwrap(),
            &context,
            &SchemaRegistry::new(),
        )
        .err()
        .unwrap();
        assert_eq!(
            error.kind(),
            ConfigurationLoadFailureKind::BackendInput,
            "{expression}: {error}"
        );
        assert!(error.to_string().contains("backend.crn"), "{error}");
    }
}

fn saved_load_with_rendered_error(
    path: &ResolvedPath,
    context: &ProviderContext,
    schemas: &SchemaRegistry,
) -> Result<carina_core::config_loader::LoadedConfig, String> {
    load_configuration_for_saved_rehydration(path, context, schemas)
        .map_err(|error| error.to_string())
}

#[test]
fn r5_metadata_discovery_leaves_unconsumed_backend_values_deferred() {
    let directory = fixture(&[(
        "backend.crn",
        "backend local { path = env('R5_UNUSED_BACKEND') }\n",
    )]);
    let path = ResolvedPath::new(directory.path()).unwrap();
    let context = ProviderContext::new(EnvironmentSnapshot::empty());
    let schemas = SchemaRegistry::new();
    assert!(
        carina_core::config_loader::load_configuration_for_metadata(&path, &context, &schemas)
            .unwrap()
            .parsed
            .backend
            .is_some()
    );
    assert!(
        carina_core::config_loader::parse_directory_for_metadata(
            &path,
            &context,
            &Default::default(),
            &schemas
        )
        .unwrap()
        .backend
        .is_some()
    );
    let error =
        carina_core::config_loader::load_configuration_for_bootstrap(&path, &context, &schemas)
            .err()
            .unwrap();
    assert!(error.contains("is not set"));
}

#[test]
fn r5_upstream_export_discovery_retains_unrelated_failed_inputs() {
    let directory = fixture(&[
        ("main.crn", "// downstream\n"),
        (
            "upstream/main.crn",
            "let unused = env('R5_EXPORT_UNSET')\nexports { label: String = 'visible' }\n",
        ),
    ]);
    let context = ProviderContext::new(EnvironmentSnapshot::empty());
    let source = carina_core::parser::UpstreamState {
        binding: carina_core::resource::RelativeBindingName::new("upstream"),
        source: "./upstream".into(),
    };
    let exports =
        carina_core::validation::deferred_types::with_session_for_test(&context, |session| {
            carina_core::upstream_exports::discover_upstream_exports(
                &ResolvedPath::new(directory.path()).unwrap(),
                &[source],
                session,
                Some(&SchemaRegistry::new()),
            )
        });
    assert!(
        exports
            .get(&carina_core::resource::RelativeBindingName::new("upstream"))
            .is_some_and(|entries| entries.contains_key("label")),
        "{exports:?}"
    );
}
