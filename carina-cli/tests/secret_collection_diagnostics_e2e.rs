//! CLI/LSP rejection parity for whole-collection secret payloads (#4589).

use std::sync::Arc;

use carina_cli::wiring::LoadedProviderFactory;
use carina_core::provider::{
    BoxFuture, CanonicalProviderConfigAttributes, InitializeOutcomeMint, ProviderFactory,
    ProviderInitialization, ProviderResult, loaded_provider_snapshot_from_factories,
};
use carina_core::schema::{
    AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry, TypeIdentity,
    ValidatedProviderSchemaWitness, ValidatedResourceSchema,
};
use carina_lsp::diagnostics::DiagnosticEngine;
use carina_lsp::document::Document;

struct CollectionFactory;

impl ProviderFactory for CollectionFactory {
    fn name(&self) -> &str {
        "mock"
    }

    fn display_name(&self) -> &str {
        "Secret collection diagnostics fixture"
    }

    fn validate_config(
        &self,
        _: &CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _: &carina_core::provider::ProviderSession,
        _: InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<ProviderInitialization>> {
        Box::pin(async { panic!("validation must not instantiate providers") })
    }

    fn schema_witness(&self) -> ValidatedProviderSchemaWitness {
        ValidatedProviderSchemaWitness::new(
            self.schemas(),
            Default::default(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        let password = AttributeType::refined_string(None, None, Some((Some(2), Some(4))), None);
        vec![
            ResourceSchema::new("test.Collection")
                .attribute(
                    AttributeSchema::optional("passwords", AttributeType::list(password.clone()))
                        .build(),
                )
                .attribute(
                    AttributeSchema::optional(
                        "modes",
                        AttributeType::list(AttributeType::enum_(
                            TypeIdentity::bare("Mode"),
                            Some(vec!["allowed".into()]),
                            Vec::new(),
                            None,
                            None,
                        )),
                    )
                    .build(),
                )
                .attribute(
                    AttributeSchema::optional("password_map", AttributeType::map(password)).build(),
                )
                .validate()
                .unwrap(),
        ]
    }
}

fn assert_secret_collection_parity(assignment: &str, private: &[&str]) {
    let directory = tempfile::tempdir().unwrap();
    let source = format!("mock.test.Collection {{\n  {assignment}\n}}\n");
    std::fs::write(directory.path().join("providers.crn"), "provider mock {}\n").unwrap();
    std::fs::write(directory.path().join("main.crn"), &source).unwrap();
    let expected =
        carina_core::validation::secret_uses::SecretPositionKind::CollectionPayload.message();
    let cli = carina_cli::commands::validate::validate_with_factories(
        &carina_core::paths::ResolvedPath::new(directory.path()).unwrap(),
        LoadedProviderFactory::for_test(vec![Box::new(CollectionFactory)]),
    );
    assert_eq!(cli.len(), 1, "CLI diagnostics: {cli:#?}");
    assert!(cli[0].ends_with(expected), "{cli:#?}");

    let providers = loaded_provider_snapshot_from_factories(
        Arc::new(vec![Box::new(CollectionFactory) as Box<dyn ProviderFactory>]),
        SchemaRegistry::new(),
        carina_core::EnvironmentSnapshot::empty(),
    );
    let engine = DiagnosticEngine::new(Arc::new(providers), vec!["mock".into()]);
    let mut lsp = Vec::new();
    for name in ["providers.crn", "main.crn"] {
        let path = directory.path().join(name);
        let doc = Document::new_with_path(
            std::fs::read_to_string(&path).unwrap(),
            path.clone(),
            Arc::new(carina_core::parser::ProviderContext::new(
                carina_core::EnvironmentSnapshot::empty(),
            )),
        );
        let diagnostics = engine.analyze(&doc, Some(&path));
        if name == "providers.crn" {
            assert!(diagnostics.is_empty(), "{diagnostics:#?}");
        }
        lsp.extend(diagnostics);
    }
    assert_eq!(lsp.len(), 1, "{lsp:#?}");
    let diagnostic = &lsp[0];
    assert_eq!(diagnostic.message, expected);
    assert_eq!(
        diagnostic.severity,
        Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR)
    );
    assert_eq!(
        diagnostic.code,
        Some(tower_lsp::lsp_types::NumberOrString::String(
            "secret-position".into()
        ))
    );
    let start = 2 + assignment.find("secret").unwrap() as u32;
    let end = 2 + assignment.encode_utf16().count() as u32;
    assert_eq!(
        diagnostic.range,
        tower_lsp::lsp_types::Range::new(
            tower_lsp::lsp_types::Position::new(1, start),
            tower_lsp::lsp_types::Position::new(1, end),
        )
    );
    let rendered = format!("{cli:#?}\n{lsp:#?}");
    for value in private {
        assert!(!rendered.contains(value), "leaked {value}: {rendered}");
    }
}

#[test]
fn whole_secret_refined_list_directory_lsp_matches_cli() {
    assert_secret_collection_parity("passwords = secret(['ok'])", &["'ok'"]);
}

#[test]
fn whole_secret_enum_list_directory_lsp_matches_cli() {
    assert_secret_collection_parity("modes = secret([allowed])", &[]);
}

#[test]
fn whole_secret_refined_map_directory_lsp_matches_cli() {
    assert_secret_collection_parity(
        "password_map = secret({ private_key = 'ok' })",
        &["private_key", "'ok'"],
    );
}
