//! carina#4305: provider-config causes must not expose secrets in diagnostics.

use std::sync::Arc;

use carina_core::provider::{
    BoxFuture, CanonicalProviderConfigAttributes, InitializeOutcomeMint, ProviderError,
    ProviderFactory, ProviderInitialization, ProviderResult, ProviderSession,
    ProviderValidationInputs, loaded_provider_snapshot_from_factories,
};
use carina_core::schema::{
    SchemaRegistry, ValidatedProviderSchemaWitness, ValidatedResourceSchema,
};
use carina_lsp::diagnostics::DiagnosticEngine;
use carina_lsp::document::Document;

#[path = "../../carina-provider-mock/tests/support/provider_text_secret.rs"]
mod fixture;
use fixture::{EchoFactory, Failure, MASK, PUBLIC, SECRET};

struct CredentialValidationFactory(EchoFactory);

impl ProviderFactory for CredentialValidationFactory {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn display_name(&self) -> &str {
        self.0.display_name()
    }

    fn validate_config(
        &self,
        _attributes: &CanonicalProviderConfigAttributes,
        session: &ProviderValidationInputs,
    ) -> ProviderResult<()> {
        // Providers can obtain credentials outside their DSL configuration.
        session
            .diagnostics()
            .register_protected(
                carina_provider_protocol::diagnostics::ProtectedMaterial::GithubToken(
                    SECRET.to_owned(),
                ),
            )
            .expect("register the fixture credential before reporting its validation error");
        Err(fixture::round_trip(ProviderError::api_error_caused_by(
            "mock config rejected",
            std::io::Error::other(format!(
                "invalid config credential {SECRET}; public={PUBLIC}"
            )),
        )))
    }

    fn create_provider(
        &self,
        config: &ProviderSession,
        initialize_outcome: InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<ProviderInitialization>> {
        self.0.create_provider(config, initialize_outcome)
    }

    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        self.0.schemas()
    }

    fn schema_witness(&self) -> ValidatedProviderSchemaWitness {
        self.0.schema_witness()
    }
}

#[test]
fn provider_config_cause_secret_is_redacted_from_lsp_diagnostic() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("providers.crn");
    let source = "provider mock {}\n".to_string();
    std::fs::write(&path, &source).unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        "mock.test.resource { name = \"probe\" }\n",
    )
    .unwrap();
    let factories = vec![Box::new(CredentialValidationFactory(EchoFactory(
        Failure::ConfigCause,
    ))) as Box<dyn ProviderFactory>];
    let providers = loaded_provider_snapshot_from_factories(
        Arc::new(factories),
        SchemaRegistry::new(),
        carina_core::EnvironmentSnapshot::empty(),
    );
    let engine = DiagnosticEngine::new(Arc::new(providers), vec!["mock".into()]);
    let document = Document::new_with_path(
        source,
        path.clone(),
        Arc::new(carina_core::parser::ProviderContext::new(
            carina_core::EnvironmentSnapshot::empty(),
        )),
    );
    let diagnostics = engine.analyze(&document, Some(&path));
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.message.contains("mock config rejected"))
        .unwrap_or_else(|| {
            panic!("provider config validation diagnostic missing: {diagnostics:#?}")
        });
    assert!(
        diagnostic.message.contains(PUBLIC),
        "non-secret cause context was lost: {diagnostic:#?}"
    );
    assert!(
        !diagnostic.message.contains(SECRET),
        "provider config secret plaintext leaked to LSP diagnostic: {diagnostic:#?}"
    );
    assert!(
        diagnostic.message.contains(MASK),
        "missing {MASK} in diagnostic: {diagnostic:#?}"
    );
    assert!(
        !serde_json::to_string(&diagnostics)
            .unwrap()
            .contains(SECRET),
        "protected credential leaked to another LSP diagnostic"
    );
}
