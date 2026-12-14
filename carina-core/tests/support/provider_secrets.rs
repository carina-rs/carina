#![allow(dead_code)]
use carina_core::provider::*;
use carina_core::schema::*;
use std::sync::Arc;

pub struct Factory;
pub fn config_schema() -> ValidatedConfigSchema {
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
        .unwrap()
}
impl ProviderFactory for Factory {
    fn name(&self) -> &str {
        "acme"
    }
    fn display_name(&self) -> &str {
        "Acme secret fixture"
    }
    fn validate_config(
        &self,
        attributes: &CanonicalProviderConfigAttributes,
        _: &ProviderValidationInputs,
    ) -> ProviderResult<()> {
        assert!(
            !attributes.contains_key("api_token"),
            "analysis must withhold secret attributes"
        );
        assert!(
            !attributes.contains_key("opt_token"),
            "analysis must withhold secret attributes"
        );
        Ok(())
    }
    fn create_provider(
        &self,
        _: &ProviderSession,
        _: InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<ProviderInitialization>> {
        Box::pin(async { panic!("schema-only fixture") })
    }
    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        vec![
            ResourceSchema::new("test.widget")
                .attribute(AttributeSchema::required("name", AttributeType::string()).build())
                .validate()
                .unwrap(),
        ]
    }
    fn schema_witness(&self) -> ValidatedProviderSchemaWitness {
        ValidatedProviderSchemaWitness::new(
            self.schemas(),
            config_schema(),
            Default::default(),
            vec![],
        )
        .unwrap()
    }
}
pub fn snapshot() -> LoadedProviderSnapshot {
    loaded_provider_snapshot_from_factories(
        Arc::new(vec![Box::new(Factory)]),
        SchemaRegistry::new(),
        carina_core::EnvironmentSnapshot::new([]),
    )
}
pub const CASES: &[(&str, &str, &str)] = &[
    (
        "missing",
        "provider-secret-missing",
        "provider acme requires secret attribute api_token; write api_token = env(\"NAME\").",
    ),
    (
        "literal",
        "provider-secret-form",
        "api_token is a secret attribute of provider acme; write env(\"NAME\") directly.",
    ),
    (
        "interpolation",
        "provider-secret-form",
        "api_token is a secret attribute of provider acme; write env(\"NAME\") directly.",
    ),
    (
        "binding",
        "provider-secret-form",
        "api_token is a secret attribute of provider acme; write env(\"NAME\") directly.",
    ),
    (
        "upstream",
        "provider-secret-form",
        "api_token is a secret attribute of provider acme; write env(\"NAME\") directly.",
    ),
    (
        "builtin",
        "provider-secret-form",
        "api_token is a secret attribute of provider acme; write env(\"NAME\") directly.",
    ),
    (
        "user_function",
        "provider-secret-form",
        "api_token is a secret attribute of provider acme; write env(\"NAME\") directly.",
    ),
    (
        "env_binding",
        "provider-secret-form",
        "api_token is a secret attribute of provider acme; the argument of env() must be a string literal.",
    ),
    (
        "env_interpolation",
        "provider-secret-form",
        "api_token is a secret attribute of provider acme; the argument of env() must be a string literal.",
    ),
    (
        "coalesce",
        "provider-secret-form",
        "api_token is a secret attribute of provider acme; write env(\"NAME\") directly.",
    ),
    (
        "secret_intrinsic",
        "secret-position",
        "secret() and decrypt() cannot be used in provider or backend configuration.",
    ),
    (
        "decrypt_intrinsic",
        "secret-position",
        "secret() and decrypt() cannot be used in provider or backend configuration.",
    ),
];

pub struct DefaultFactory;
impl ProviderFactory for DefaultFactory {
    fn name(&self) -> &str {
        Factory.name()
    }
    fn display_name(&self) -> &str {
        Factory.display_name()
    }
    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        Factory.schemas()
    }
    fn schema_witness(&self) -> ValidatedProviderSchemaWitness {
        Factory.schema_witness()
    }
    fn credential_defaults(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        std::collections::BTreeMap::from([
            ("api_token".into(), vec!["ACME_TOKEN".into()]),
            ("opt_token".into(), vec!["OPT_TOKEN".into()]),
        ])
    }
    fn validate_config(
        &self,
        attributes: &CanonicalProviderConfigAttributes,
        session: &ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Factory.validate_config(attributes, session)
    }
    fn create_provider(
        &self,
        session: &ProviderSession,
        mint: InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<ProviderInitialization>> {
        Factory.create_provider(session, mint)
    }
}

pub fn default_snapshot() -> LoadedProviderSnapshot {
    loaded_provider_snapshot_from_factories(
        Arc::new(vec![Box::new(DefaultFactory)]),
        SchemaRegistry::new(),
        carina_core::EnvironmentSnapshot::new([]),
    )
}
