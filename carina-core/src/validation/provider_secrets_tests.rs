use crate::parser::{ProviderContext, parse_file_and_resolve};
use crate::schema::{AttributeType, SecretRequirement, ValidatedConfigSchema};

fn context() -> ProviderContext {
    ProviderContext::new(crate::EnvironmentSnapshot::empty()).with_config_schema(
        "acme",
        ValidatedConfigSchema::builder()
            .attribute("region", AttributeType::string())
            .secret_attribute(
                "api_token",
                AttributeType::string(),
                SecretRequirement::Required,
            )
            .secret_attribute(
                "opt_token",
                AttributeType::string(),
                SecretRequirement::Optional,
            )
            .build()
            .unwrap(),
    )
}

fn check(expression: &str, prelude: &str, expected: &str) {
    let source = format!("{prelude}provider acme {{\n  api_token = {expression}\n}}\n");
    let error = parse_file_and_resolve(&source, std::path::Path::new("providers.crn"), &context())
        .unwrap_err();
    let message = error.to_string();
    assert!(message.contains(expected), "{message}");
    assert!(!message.contains("lit-tok"), "{message}");
}

const FORM: &str = "[provider-secret-form] api_token is a secret attribute of provider acme; write env(\"NAME\") directly.";

fn default_context() -> ProviderContext {
    context()
        .with_credential_defaults(
            "acme",
            std::collections::BTreeMap::from([
                (
                    "api_token".into(),
                    vec!["ACME_TOKEN".into(), "ACME_TOKEN_FALLBACK".into()],
                ),
                ("opt_token".into(), vec!["OPT_TOKEN".into()]),
            ]),
        )
        .unwrap()
}

#[test]
fn unregistered_credential_defaults_do_not_panic() {
    let result = ProviderContext::new(crate::EnvironmentSnapshot::empty())
        .with_credential_defaults("unregistered", std::collections::BTreeMap::new());
    let Err(error) = result else {
        panic!("defaults for an unregistered provider must return a typed error");
    };
    assert_eq!(
        error,
        crate::parser::CredentialDefaultsError::UnregisteredProvider {
            provider: "unregistered".into(),
        }
    );
}

#[test]
fn required_secret_with_declared_default_is_not_missing() {
    assert!(
        parse_file_and_resolve(
            "provider acme {}",
            std::path::Path::new("providers.crn"),
            &default_context()
        )
        .is_ok()
    );
}

#[test]
fn secret_form_suggestion_includes_declared_default() {
    let context = default_context()
        .with_credential_defaults(
            "acme",
            std::collections::BTreeMap::from([("api_token".into(), vec!["ACME_TOKEN".into()])]),
        )
        .unwrap();
    let error = parse_file_and_resolve(
        "provider acme { api_token = \"lit-tok\" }",
        std::path::Path::new("providers.crn"),
        &context,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("write env(\"NAME\") directly, or omit it to read ACME_TOKEN."),
        "{error}"
    );
    assert!(!error.to_string().contains("lit-tok"));
}

fn resolve_defaults(
    body: &str,
    batch: &crate::parser::PreReadProviderSecrets,
) -> Result<crate::parser::ResolvedProviderConfigs, crate::parser::ProviderConfigResolutionError> {
    let context = default_context();
    let parsed = parse_file_and_resolve(
        &format!("provider acme {{ {body} }}"),
        std::path::Path::new("providers.crn"),
        &context,
    )
    .unwrap()
    .into_expanded(&crate::schema::SchemaRegistry::new(), &context)
    .unwrap();
    crate::validation::deferred_types::with_session_for_test(&context, |session| {
        crate::parser::ResolvedProviderConfigs::resolve_with_remote(
            &parsed,
            &crate::upstream_exports::remote_bindings_for_test(Default::default()),
            session,
            batch,
        )
    })
}

#[test]
fn missing_preread_required_entry_reports_default_candidates() {
    let error = resolve_defaults("", &crate::parser::PreReadProviderSecrets::new([])).unwrap_err();
    assert_eq!(
        error.to_string(),
        "provider acme: secret attribute api_token is required; set one of ACME_TOKEN, ACME_TOKEN_FALLBACK, or write api_token = env(\"NAME\") in the provider block"
    );
}

#[test]
fn preread_default_cannot_override_authored_or_public_config() {
    use crate::{provider::ProviderInstanceKey, resource::SecretPayload};
    let key = ProviderInstanceKey::new("acme", None);
    let batch = crate::parser::PreReadProviderSecrets::new([
        (
            (key.clone(), "api_token".into()),
            SecretPayload::from_provider_env("ACME_TOKEN".into(), "private-default".into()),
        ),
        (
            (key, "region".into()),
            SecretPayload::from_provider_env("ACME_TOKEN".into(), "private-default".into()),
        ),
    ]);
    let error = resolve_defaults(
        "api_token = env(\"AUTHORED_UNSET\") region = \"public\"",
        &batch,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "provider acme: secret attribute api_token reads environment variable AUTHORED_UNSET, which is not set"
    );
    let resolved = resolve_defaults("region = \"public\"", &batch).unwrap();
    let json = serde_json::to_value(
        crate::parser::SavedProviderConfigs::from(&resolved)
            .redact_secrets()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        json[0]["attributes"]["region"],
        serde_json::json!({"String":"public"})
    );
    assert_eq!(
        json[0]["attributes"]["api_token"]["SecretEnv"]["variable"],
        "ACME_TOKEN"
    );
}

#[test]
fn factory_discovery_keeps_headers_before_secret_validation() {
    for body in ["", "api_token = \"lit-tok\"", "api_token = env(n)"] {
        let source = format!("provider acme {{ source = \"file://acme.wasm\" {body} }}");
        let headers = crate::parser::parse_provider_factory_declarations(
            &source,
            std::path::Path::new("providers.crn"),
            &context(),
        )
        .unwrap();
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].name(), "acme");
        assert!(
            parse_file_and_resolve(&source, std::path::Path::new("providers.crn"), &context())
                .is_err()
        );
    }
}

#[test]
fn provider_source_discovery_precedes_binding_environment_evaluation() {
    use crate::provider::*;
    struct Factory;
    impl ProviderFactory for Factory {
        fn name(&self) -> &str {
            "acme"
        }
        fn display_name(&self) -> &str {
            "Acme"
        }
        fn schemas(&self) -> Vec<crate::schema::ValidatedResourceSchema> {
            vec![]
        }
        fn schema_witness(&self) -> crate::schema::ValidatedProviderSchemaWitness {
            crate::schema::ValidatedProviderSchemaWitness::new(
                vec![],
                context().provider_config_schemas["acme"].schema().clone(),
                Default::default(),
                vec![],
            )
            .unwrap()
        }
        fn validate_config(
            &self,
            _: &CanonicalProviderConfigAttributes,
            _: &ProviderValidationInputs,
        ) -> ProviderResult<()> {
            Ok(())
        }
        fn create_provider(
            &self,
            _: &ProviderSession,
            _: InitializeOutcomeMint,
        ) -> BoxFuture<'_, ProviderResult<ProviderInitialization>> {
            Box::pin(async { panic!("source discovery cannot initialize a provider") })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        "let t = env(\"ABSENT_PROVIDER_TOKEN\")\n",
    )
    .unwrap();
    std::fs::write(
        directory.path().join("providers.crn"),
        "provider acme { api_token = t }\n",
    )
    .unwrap();
    std::fs::write(directory.path().join("backend.crn"), "backend local {}\n").unwrap();
    let root = crate::paths::ResolvedPath::new(directory.path()).unwrap();
    let sources = crate::config_loader::ProviderConfigurationSources::read(&root).unwrap();
    assert_eq!(sources.providers()[0].name(), "acme");
    let snapshot = loaded_provider_snapshot_from_factories(
        std::sync::Arc::new(vec![Box::new(Factory)]),
        Default::default(),
        crate::EnvironmentSnapshot::empty(),
    );
    let error = match sources.load(&snapshot, &context()) {
        Ok(_) => panic!("binding syntax must be rejected before environment evaluation"),
        Err(error) => error,
    };
    assert!(error.to_string().contains(FORM), "{error}");
    assert!(!error.to_string().contains("not set"), "{error}");
}

#[test]
fn direct_literal_env_is_accepted_without_reading_environment() {
    assert!(
        parse_file_and_resolve(
            "provider acme { api_token = env(\"ABSENT_PROVIDER_TOKEN\") }",
            std::path::Path::new("providers.crn"),
            &context()
        )
        .is_ok()
    );
}
#[test]
fn required_secret_without_default_is_missing() {
    let error = parse_file_and_resolve(
        "provider acme {}",
        std::path::Path::new("providers.crn"),
        &context(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("[provider-secret-missing] provider acme requires secret attribute api_token; write api_token = env(\"NAME\")."), "{error}");
}
#[test]
fn optional_secret_without_default_is_absent() {
    let parsed = parse_file_and_resolve(
        "provider acme { api_token = env(\"FOO_TOKEN\") }",
        std::path::Path::new("providers.crn"),
        &context(),
    )
    .unwrap();
    assert!(!parsed.providers[0].attributes.contains_key("opt_token"));
}
#[test]
fn secret_literal_is_rejected_without_echo() {
    check("\"lit-tok\"", "", FORM);
}
#[test]
fn secret_interpolation_is_rejected() {
    check("\"Bearer ${env(\"FOO_TOKEN\")}\"", "", FORM);
}
#[test]
fn secret_binding_reference_is_rejected_syntactically() {
    check("t", "let t = env(\"FOO_TOKEN\")\n", FORM);
}
#[test]
fn secret_upstream_reference_is_rejected_syntactically() {
    check("up.tok", "", FORM);
}
#[test]
fn secret_builtin_and_user_function_calls_are_rejected() {
    check("lower(env(\"FOO_TOKEN\"))", "", FORM);
    check("tok()", "fn tok(): String { env(\"FOO_TOKEN\") }\n", FORM);
}
#[test]
fn secret_env_argument_requires_plain_literal() {
    let expected = "[provider-secret-form] api_token is a secret attribute of provider acme; the argument of env() must be a string literal.";
    check("env(n)", "let n = \"FOO_TOKEN\"\n", expected);
    check("env(\"FOO_${\"TOKEN\"}\")", "", expected);
}
#[test]
fn secret_coalesce_and_other_forms_are_rejected() {
    check("env(\"NOPE\") ?? \"x\"", "", FORM);
}
#[test]
fn secret_intrinsics_keep_only_secret_position_error() {
    for expression in [
        "secret(env(\"FOO_TOKEN\"))",
        "secret(acme.decrypt(\"AQID\"))",
    ] {
        let source = format!("provider acme {{ api_token = {expression} }}");
        let error =
            parse_file_and_resolve(&source, std::path::Path::new("providers.crn"), &context())
                .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(
                "[secret-position] secret() cannot be used in provider or backend configuration."
            ),
            "{message}"
        );
        assert!(!message.contains("provider-secret-form"), "{message}");
    }
}

fn resolve(
    variable: &str,
    value: Option<&str>,
    optional: bool,
) -> Result<crate::parser::ResolvedProviderConfigs, crate::parser::ProviderConfigResolutionError> {
    let mut context = context();
    context.environment = crate::EnvironmentSnapshot::new(
        value
            .map(|value| (variable.to_owned(), value.into()))
            .into_iter()
            .chain([("REQUIRED_TOKEN".into(), "required-private-token".into())]),
    );
    let extra = if optional {
        format!(" opt_token = env(\"{variable}\")")
    } else {
        String::new()
    };
    let required_variable = if optional { "REQUIRED_TOKEN" } else { variable };
    let source = format!(
        "provider acme {{ region = \"public-region\" api_token = env(\"{required_variable}\"){extra} }}"
    );
    let parsed = parse_file_and_resolve(&source, std::path::Path::new("providers.crn"), &context)
        .unwrap()
        .into_expanded(&crate::schema::SchemaRegistry::new(), &context)
        .unwrap();
    crate::validation::deferred_types::with_session_for_test(&context, |session| {
        crate::parser::ResolvedProviderConfigs::resolve_with_remote(
            &parsed,
            &crate::upstream_exports::remote_bindings_for_test(Default::default()),
            session,
            &crate::parser::PreReadProviderSecrets::new([]),
        )
    })
}

#[test]
fn provider_env_payload_rejected_by_public_admission() {
    use crate::resource::{PublicValue, SecretPayload, Value};
    let payload =
        SecretPayload::from_provider_env("FOO_TOKEN".into(), "private-provider-token".into());
    let value: Value = payload.as_value().clone();
    assert!(PublicValue::admit(value).is_err());
}

#[test]
fn provider_secret_provenance_survives_stage_maps() {
    let resolved = resolve("FOO_TOKEN", Some("private-provider-token"), false).unwrap();
    let saved = crate::parser::SavedProviderConfigs::from(&resolved)
        .redact_secrets()
        .unwrap();
    let json = serde_json::to_value(saved).unwrap();
    assert_eq!(
        json[0]["attributes"]["api_token"]["SecretEnv"]["variable"],
        "FOO_TOKEN"
    );
    assert!(!json.to_string().contains("private-provider-token"));
    assert_eq!(
        json[0]["attributes"]["region"],
        serde_json::json!({"String":"public-region"})
    );
}

#[test]
fn secret_env_marker_uses_selected_name_and_argon2id_hash() {
    let resolved = resolve("FOO_TOKEN", Some("private-provider-token"), false).unwrap();
    let saved = crate::parser::SavedProviderConfigs::from(&resolved)
        .redact_secrets()
        .unwrap();
    let json = serde_json::to_value(saved).unwrap();
    let marker = &json[0]["attributes"]["api_token"]["SecretEnv"];
    assert_eq!(marker["variable"], "FOO_TOKEN");
    assert!(marker["hash"].as_str().unwrap().starts_with("$argon2id$"));
}

#[test]
fn optional_absence_is_not_a_secret_marker() {
    let resolved = resolve("FOO_TOKEN", Some("private-provider-token"), false).unwrap();
    let json = serde_json::to_value(
        crate::parser::SavedProviderConfigs::from(&resolved)
            .redact_secrets()
            .unwrap(),
    )
    .unwrap();
    assert!(json[0]["attributes"].get("opt_token").is_none());
}

#[test]
fn authored_secret_unset_errors_for_required_and_optional() {
    for optional in [false, true] {
        let error = resolve("FOO_TOKEN", None, optional).unwrap_err();
        let attribute = if optional { "opt_token" } else { "api_token" };
        assert_eq!(
            error.to_string(),
            format!(
                "provider acme: secret attribute {attribute} reads environment variable FOO_TOKEN, which is not set"
            )
        );
    }
}
#[test]
fn authored_secret_empty_errors_for_required_and_optional() {
    for optional in [false, true] {
        let error = resolve("FOO_TOKEN", Some(""), optional).unwrap_err();
        let attribute = if optional { "opt_token" } else { "api_token" };
        assert_eq!(
            error.to_string(),
            format!(
                "provider acme: secret attribute {attribute} reads environment variable FOO_TOKEN, which is empty"
            )
        );
    }
}

#[test]
fn saved_provider_secret_same_name_and_value_applies() {
    let resolved = resolve("FOO_TOKEN", Some("private-provider-token"), false).unwrap();
    let candidates = crate::parser::SavedProviderConfigs::from(&resolved);
    let saved = candidates.redact_secrets().unwrap();
    let restored = saved.rehydrate_secrets(&candidates).unwrap();
    assert!(crate::parser::ResolvedProviderConfigs::try_from(restored).is_ok());
}

fn changed(variable: &str, value: &str) {
    let resolved = resolve("FOO_TOKEN", Some("private-provider-token"), false).unwrap();
    let saved = crate::parser::SavedProviderConfigs::from(&resolved)
        .redact_secrets()
        .unwrap();
    let candidate = resolve(variable, Some(value), false).unwrap();
    let error = saved
        .rehydrate_secrets(&crate::parser::SavedProviderConfigs::from(&candidate))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "saved plan provider acme: secret attribute api_token changed since the plan was created; run carina plan again"
    );
}
#[test]
fn saved_provider_secret_changed_value_rejected() {
    changed("FOO_TOKEN", "changed-token");
}
#[test]
fn saved_provider_secret_authored_name_change_rejected_even_for_same_value() {
    changed("OTHER_TOKEN", "private-provider-token");
}

#[test]
fn provider_config_wire_preserves_secret_scope() {
    use crate::resource::{DeferredValue, Value};
    let resolved = resolve("FOO_TOKEN", Some("private-provider-token"), false).unwrap();
    let factory = crate::test_utils::configuration::ConfigFactory::new(
        context().provider_config_schemas["acme"].schema().clone(),
    )
    .named("acme");
    let ready =
        crate::executor::prepare_provider_ready_config(&factory, resolved.iter().next().unwrap())
            .unwrap();
    assert!(matches!(
        ready.attributes()["api_token"],
        Value::Deferred(DeferredValue::Secret(_))
    ));
    assert_eq!(
        ready.wire_attributes().get("api_token").unwrap().value(),
        &carina_provider_protocol::types::Value::String("private-provider-token".into())
    );
    let wire: Vec<_> = ready
        .wire_attributes()
        .transport_iter()
        .map(|(key, value)| (key, value.value(), value.is_secret()))
        .collect();
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "admission/configuration/fixtures/configuration_wire.json"
    ))
    .unwrap();
    assert_eq!(
        serde_json::to_string(&wire).unwrap(),
        fixture["protected_wire"]
    );
}

#[test]
fn read_only_provider_configs_keep_secret_payload() {
    let mut context = context();
    context.environment =
        crate::EnvironmentSnapshot::new([("FOO_TOKEN".into(), "private-provider-token".into())]);
    let parsed = parse_file_and_resolve(
        "provider acme { api_token = env(\"FOO_TOKEN\") }",
        std::path::Path::new("providers.crn"),
        &context,
    )
    .unwrap()
    .into_expanded(&crate::schema::SchemaRegistry::new(), &context)
    .unwrap();
    crate::validation::deferred_types::with_session_for_test(&context, |session| {
        use crate::parser::{ProviderConfiguration, ProviderConfigurations};
        let configs = crate::parser::ReadOnlyProviderConfigs::resolve_with_remote(
            &parsed,
            &crate::upstream_exports::remote_bindings_for_test(Default::default()),
            session,
            &crate::parser::PreReadProviderSecrets::new([]),
        )
        .unwrap();
        assert!(
            configs.configurations().first().unwrap().attributes()["api_token"]
                .secret_payload()
                .is_some()
        );
    });
}

#[test]
fn config_secret_is_masked_before_validate_and_initialize() {
    use crate::provider::*;
    struct Echo;
    impl ProviderFactory for Echo {
        fn name(&self) -> &str {
            "acme"
        }
        fn display_name(&self) -> &str {
            "Acme"
        }
        fn schemas(&self) -> Vec<crate::schema::ValidatedResourceSchema> {
            vec![]
        }
        fn schema_witness(&self) -> crate::schema::ValidatedProviderSchemaWitness {
            crate::schema::ValidatedProviderSchemaWitness::new(
                vec![],
                context().provider_config_schemas["acme"].schema().clone(),
                Default::default(),
                vec![],
            )
            .unwrap()
        }
        fn validate_config(
            &self,
            attributes: &CanonicalProviderConfigAttributes,
            _: &ProviderValidationInputs,
        ) -> ProviderResult<()> {
            assert!(matches!(
                attributes["api_token"],
                crate::resource::Value::Deferred(crate::resource::DeferredValue::Secret(_))
            ));
            Err(ProviderError::api_error_caused_by(
                "validate saw private-provider-token",
                std::io::Error::other("nested private-provider-token"),
            ))
        }
        fn create_provider(
            &self,
            _: &ProviderSession,
            _: InitializeOutcomeMint,
        ) -> BoxFuture<'_, ProviderResult<ProviderInitialization>> {
            Box::pin(async { panic!("validate must fail before initialization") })
        }
    }
    let resolved = resolve("FOO_TOKEN", Some("private-provider-token"), false).unwrap();
    let error =
        crate::executor::prepare_provider_ready_config(&Echo, resolved.iter().next().unwrap())
            .unwrap_err();
    let text = error.to_string();
    assert!(text.contains("validate saw (secret)"), "{text}");
    assert!(text.contains("nested (secret)"), "{text}");
    assert!(!text.contains("private-provider-token"), "{text}");
}

#[test]
fn credential_defaults_survive_provider_source_loading() {
    use crate::provider::*;
    struct Factory;
    impl ProviderFactory for Factory {
        fn name(&self) -> &str {
            "acme"
        }
        fn display_name(&self) -> &str {
            "Acme"
        }
        fn schemas(&self) -> Vec<crate::schema::ValidatedResourceSchema> {
            vec![]
        }
        fn schema_witness(&self) -> crate::schema::ValidatedProviderSchemaWitness {
            crate::schema::ValidatedProviderSchemaWitness::new(
                vec![],
                ValidatedConfigSchema::builder()
                    .secret_attribute(
                        "api_token",
                        AttributeType::string(),
                        SecretRequirement::Required,
                    )
                    .build()
                    .unwrap(),
                Default::default(),
                vec![],
            )
            .unwrap()
        }
        fn credential_defaults(&self) -> std::collections::BTreeMap<String, Vec<String>> {
            std::collections::BTreeMap::from([("api_token".into(), vec!["ACME_TOKEN".into()])])
        }
        fn validate_config(
            &self,
            attributes: &CanonicalProviderConfigAttributes,
            _: &ProviderValidationInputs,
        ) -> ProviderResult<()> {
            assert!(!attributes.contains_key("api_token"));
            Ok(())
        }
        fn create_provider(
            &self,
            _: &ProviderSession,
            _: InitializeOutcomeMint,
        ) -> BoxFuture<'_, ProviderResult<ProviderInitialization>> {
            Box::pin(async { panic!("analysis cannot initialize") })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    for (file, source) in [
        ("main.crn", "let marker = true"),
        (
            "providers.crn",
            "provider acme { source = 'file://acme.wasm' }",
        ),
        ("backend.crn", "backend local {}"),
    ] {
        std::fs::write(directory.path().join(file), source).unwrap();
    }
    let root = crate::paths::ResolvedPath::new(directory.path()).unwrap();
    let sources = crate::config_loader::ProviderConfigurationSources::read(&root).unwrap();
    let snapshot = loaded_provider_snapshot_from_factories(
        std::sync::Arc::new(vec![Box::new(Factory)]),
        Default::default(),
        crate::EnvironmentSnapshot::empty(),
    );
    assert!(
        sources
            .load(
                &snapshot,
                &ProviderContext::new(crate::EnvironmentSnapshot::empty())
            )
            .is_ok(),
        "source loading must retain agreed defaults without reading them"
    );
}
