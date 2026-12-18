//! The same authored provider-call cases and full messages as `carina validate`.

#[path = "../../carina-cli/tests/support/provider_functions.rs"]
mod fixtures;
#[path = "support/fixture.rs"]
#[allow(dead_code)]
mod schema_fixtures;

use std::sync::Arc;

use carina_core::{
    EnvironmentSnapshot, parser::ProviderContext,
    provider::loaded_provider_snapshot_from_factories, schema::SchemaRegistry,
};
use carina_lsp::{diagnostics::DiagnosticEngine, document::Document};
use carina_provider_mock::{ConfiguredBuiltinMock, MockBehavior, MockScope};
use fixtures::*;
use tower_lsp::lsp_types::DiagnosticSeverity;

fn assert_diagnostics(fixture: Fixture) {
    let mut factories: Vec<Box<dyn carina_core::provider::ProviderFactory>> = vec![Box::new(
        ConfiguredBuiltinMock::new(MockBehavior::default(), MockScope::memory()),
    )];
    let mut names = vec!["mock".into()];
    if fixture.no_function_provider && matches!(fixture.availability, Availability::Installed) {
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock_http",
            carina_core::schema::ResourceSchema::new("test.empty")
                .validate()
                .unwrap(),
        );
        factories.extend(schema_fixtures::factories_for(&schemas));
        names.push("mock_http".into());
    }
    let providers = Arc::new(loaded_provider_snapshot_from_factories(
        Arc::new(factories),
        SchemaRegistry::new(),
        EnvironmentSnapshot::new([("CARINA_4759_CIPHERTEXT".into(), "AQID".into())]),
    ));
    let context: Arc<ProviderContext> =
        Arc::new(providers.provider_context().as_provider_context().clone());
    let engine = DiagnosticEngine::new(providers, names);
    let mut findings = Vec::new();
    // Analyze each authored buffer so provider/backend/export files and module
    // arguments participate in the same directory judgement as the CLI.
    for (path, source) in &fixture.files {
        let document = Document::new_with_path(source.clone(), path.clone(), Arc::clone(&context));
        let report = engine.analyze_document_set(&document, Some(path), &[]);
        findings.extend(report.into_iter().flat_map(|(path, diagnostics)| {
            diagnostics
                .into_iter()
                .map(move |finding| (path.clone(), finding))
        }));
    }
    let errors = findings
        .iter()
        .filter(|(_, finding)| finding.severity == Some(DiagnosticSeverity::ERROR))
        .collect::<Vec<_>>();
    match &fixture.expected {
        Expected::AnonymousFunctionCollision => {
            let message = errors
                .iter()
                .find_map(|(_, finding)| {
                    finding
                        .message
                        .starts_with(ANONYMOUS_FUNCTION_COLLISION_PREFIX)
                        .then_some(finding.message.as_str())
                })
                .unwrap_or_else(|| {
                    panic!("expected the anonymous identity collision: {errors:#?}")
                });
            assert_anonymous_function_collision(message);
        }
        Expected::Accept => assert!(errors.is_empty(), "{:?}: {errors:#?}", fixture.availability),
        Expected::MissingResourceSchema(instance) => {
            // Row 47 defers declaration classification without suppressing
            // the editor's existing unknown-schema resource diagnostic.
            let expected = format!(
                "Provider '{instance}' has no loaded schema for this file: no provider block for it was found in this file's configuration."
            );
            assert!(!errors.is_empty());
            assert!(
                errors
                    .iter()
                    .all(|(_, finding)| finding.message == expected),
                "{errors:#?}"
            );
        }
        Expected::Message(expected) | Expected::SingleMessage(expected) => {
            if matches!(fixture.expected, Expected::SingleMessage(_)) {
                assert!(
                    errors
                        .iter()
                        .all(|(_, finding)| finding.message == *expected),
                    "{errors:#?}"
                );
            }
            let matching = errors
                .iter()
                .filter(|(_, finding)| finding.message == *expected)
                .collect::<Vec<_>>();
            assert!(
                !matching.is_empty(),
                "expected full message {expected:?}: {errors:#?}"
            );
            if let Some((file, line, column)) = fixture.expected_start() {
                assert!(
                    matching.iter().any(|(path, finding)| {
                        *path == file
                            && finding.range.start.line as usize + 1 == line
                            && finding.range.start.character as usize + 1 == column
                    }),
                    "expected authored location {}:{line}:{column}: {errors:#?}",
                    file.display()
                );
            }
        }
        Expected::SyntaxError => assert!(
            errors
                .iter()
                .any(|(_, finding)| finding.message.contains("Syntax error")),
            "expected a syntax error: {errors:#?}"
        ),
    }
}

macro_rules! case {
    ($name:ident, $builder:expr) => {
        mod $name {
            use super::*;

            #[test]
            fn installed() {
                let build_fixture: fn(Availability) -> Fixture = $builder;
                assert_diagnostics(build_fixture(Availability::Installed));
            }

            #[test]
            fn missing() {
                let build_fixture: fn(Availability) -> Fixture = $builder;
                assert_diagnostics(build_fixture(Availability::Missing));
            }
        }
    };
}

mod provider_functions {
    use super::*;

    fixtures::provider_function_cases!(case);
    fixtures::provider_module_declaration_cases!(case);

    #[test]
    fn anonymous_alias_function_block_has_only_its_role_diagnostic() {
        assert_diagnostics(Fixture::new(Availability::Installed, "us.kms.decrypt { name = 'dst' }\n")
            .file("aliases.crn", "let us = provider mock {}\n")
            .reject_resource_when_schema_available("us.kms.decrypt is a function, not a resource type; write it as secret(us.kms.decrypt(...)) in an attribute value", "us"));
    }
}
