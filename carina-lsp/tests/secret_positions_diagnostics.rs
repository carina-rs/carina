//! Executable form of the #4589 authored-position and reference case table.

#[path = "../../carina-cli/tests/support/secret_positions.rs"]
mod fixtures;

use std::sync::Arc;

use carina_core::{
    EnvironmentSnapshot,
    provider::loaded_provider_snapshot_from_factories,
    schema::SchemaRegistry,
    validation::secret_uses::{SecretPositionKind, SecretUseCode},
};
use carina_lsp::{diagnostics::DiagnosticEngine, document::Document};
use carina_provider_mock::{ConfiguredBuiltinMock, MockBehavior, MockScope};
use fixtures::{Fixture, SECRET_TOKEN, ValidateExpectation, resource, source};
use tower_lsp::lsp_types::{DiagnosticSeverity, NumberOrString};

fn diagnostic_engine() -> (DiagnosticEngine, Arc<carina_core::parser::ProviderContext>) {
    let providers = Arc::new(loaded_provider_snapshot_from_factories(
        Arc::new(vec![Box::new(ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::memory(),
        ))]),
        SchemaRegistry::new(),
        EnvironmentSnapshot::empty(),
    ));
    let context = Arc::new(providers.provider_context().as_provider_context().clone());
    let engine = DiagnosticEngine::new(providers, vec!["mock".into()]);
    (engine, context)
}

fn assert_diagnostics(fixture: Fixture, accepts: bool) {
    let expected = fixture.expectation(accepts);
    let (engine, context) = diagnostic_engine();
    let mut diagnostics = Vec::new();
    let mut found_location = false;
    // Check every sibling and module file, including routed module diagnostics.
    // A single active main.crn buffer can miss a provider/let/module finding.
    for path in &fixture.files {
        let document = Document::new_with_path(
            std::fs::read_to_string(path).unwrap(),
            path.clone(),
            Arc::clone(&context),
        );
        let report = engine.analyze_document_set(&document, Some(path), &[]);
        if let Some((file, line, column)) = fixture.finding_location {
            found_location |= report.iter().any(|(path, findings)| {
                path == &fixture.path().join(file)
                    && findings.iter().any(|finding| {
                        finding.code
                            == Some(NumberOrString::String(
                                SecretUseCode::SecretPosition.code().into(),
                            ))
                            && finding.range.start.line as usize + 1 == line
                            && finding.range.start.character as usize + 1 == column
                    })
            });
        }
        for diagnostics in report.values() {
            let secret_findings = diagnostics
                .iter()
                .filter(|diagnostic| {
                    matches!(
                        &diagnostic.code,
                        Some(NumberOrString::String(code))
                            if code == "secret-position" || code == "secret-reference"
                    )
                })
                .collect::<Vec<_>>();
            for (index, finding) in secret_findings.iter().enumerate() {
                assert!(
                    !secret_findings[..index].contains(finding),
                    "secret-use findings must be published once per document"
                );
            }
        }
        diagnostics.extend(report.into_values().flatten());
    }
    let rendered = serde_json::to_string(&diagnostics).unwrap();
    assert!(
        !rendered
            .to_ascii_lowercase()
            .contains(&SECRET_TOKEN.to_ascii_lowercase()),
        "LSP diagnostics disclosed the secret token (case-insensitive)"
    );
    if let Some(location) = fixture.finding_location {
        assert!(
            found_location,
            "LSP must report the shared finding location {location:?}: {rendered}"
        );
    }
    if !accepts {
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.severity == Some(DiagnosticSeverity::ERROR)
                    && match expected {
                        ValidateExpectation::Judgement(code)
                        | ValidateExpectation::TypedJudgement(code) => {
                            diagnostic.code == Some(NumberOrString::String(code.code().into()))
                                && fixture
                                    .expected_position_kind
                                    .is_none_or(|kind| diagnostic.message == kind.message())
                        }
                        ValidateExpectation::TypeLayer { .. } | ValidateExpectation::Other(_) => {
                            diagnostic.message.contains(fixture.expected_message())
                        }
                        ValidateExpectation::Accept => false,
                    }
            }),
            "LSP must report {expected:?}: {rendered}"
        );
    }
    let has_error = diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR));
    assert_eq!(
        has_error, !accepts,
        "LSP must report an Error exactly for reject rows: {rendered}"
    );
}

macro_rules! case {
    ($name:ident, $accepts:literal, $fixture:expr) => {
        #[test]
        fn $name() {
            assert_diagnostics($fixture, $accepts);
        }
    };
}

// Keep the shared rows under the name selected by `test(secret_positions)`.
mod secret_positions {
    use super::*;

    fixtures::secret_position_cases!(case);

    #[test]
    fn failed_semantic_parse_recovers_only_secret_positions() {
        let (engine, context) = diagnostic_engine();
        for read in ["src.name", "src.rules[0].action"] {
            let fixture = Fixture::new(
                source(r#"rules = [{ action = secret("x") }]"#)
                    + &resource(&format!("comment = {read}"))
                    + "let invalid = unknown_function()\n",
            );
            let path = fixture.path().join("main.crn");
            let document = Document::new_with_path(
                std::fs::read_to_string(&path).unwrap(),
                path.clone(),
                Arc::clone(&context),
            );
            assert!(document.parsed().is_none());
            let report = engine.analyze_document_set(&document, Some(&path), &[]);
            let findings = report[&path]
                .iter()
                .filter(|diagnostic| {
                    diagnostic.code == Some(NumberOrString::String("secret-reference".into()))
                })
                .collect::<Vec<_>>();
            assert!(findings.is_empty(), "{findings:?}");
        }
    }

    #[test]
    fn list_field_secret_sibling_reads_use_directory_schemas() {
        let (engine, context) = diagnostic_engine();
        for (read, expected_count) in [("src.name", 0), ("src.rules[0].action", 1)] {
            let fixture = Fixture::resource(&format!("comment = {read}")).file(
                "source.crn",
                &source(r#"rules = [{ action = secret("PXold9") }]"#),
            );
            let reader = fixture.path().join("main.crn");
            for name in ["main.crn", "source.crn"] {
                let path = fixture.path().join(name);
                let document = Document::new_with_path(
                    std::fs::read_to_string(&path).unwrap(),
                    path.clone(),
                    Arc::clone(&context),
                );
                let report = engine.analyze_document_set(&document, Some(&path), &[]);
                let findings = report
                    .iter()
                    .flat_map(|(path, diagnostics)| {
                        diagnostics
                            .iter()
                            .filter(|diagnostic| {
                                diagnostic.severity == Some(DiagnosticSeverity::ERROR)
                            })
                            .map(move |diagnostic| (path, diagnostic))
                    })
                    .collect::<Vec<_>>();
                // Same-directory findings are published by their own document
                // analysis; module findings can be routed to another file.
                let published_count = if path == reader { expected_count } else { 0 };
                assert_eq!(findings.len(), published_count, "{name}: {findings:?}");
                if published_count == 1 {
                    let (path, finding) = findings[0];
                    assert_eq!(path, &reader);
                    assert_eq!(
                        finding.code,
                        Some(NumberOrString::String("secret-reference".into()))
                    );
                    assert_eq!(finding.range.start.line, 2);
                    assert_eq!(finding.range.start.character, 10);
                }
            }
        }
    }
}
