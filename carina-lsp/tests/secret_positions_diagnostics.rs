//! Executable form of the #4589 authored-position and reference case table.

#[path = "../../carina-cli/tests/support/secret_positions.rs"]
mod fixtures;

use std::sync::Arc;

use carina_core::{
    EnvironmentSnapshot, provider::loaded_provider_snapshot_from_factories, schema::SchemaRegistry,
};
use carina_lsp::{diagnostics::DiagnosticEngine, document::Document};
use carina_provider_mock::{ConfiguredBuiltinMock, MockBehavior, MockScope};
use fixtures::{Fixture, SECRET_TOKEN, resource, source};
use tower_lsp::lsp_types::{DiagnosticSeverity, NumberOrString};

fn assert_diagnostics(fixture: Fixture, accepts: bool) {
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
    let mut diagnostics = Vec::new();
    // Check every sibling and module file, including routed module diagnostics.
    // A single active main.crn buffer can miss a provider/let/module finding.
    for path in &fixture.files {
        let document = Document::new_with_path(
            std::fs::read_to_string(path).unwrap(),
            path.clone(),
            Arc::clone(&context),
        );
        let report = engine.analyze_document_set(&document, Some(path), &[]);
        diagnostics.extend(report.into_values().flatten());
    }
    let rendered = serde_json::to_string(&diagnostics).unwrap();
    assert!(
        !rendered
            .to_ascii_lowercase()
            .contains(&SECRET_TOKEN.to_ascii_lowercase()),
        "LSP diagnostics disclosed the secret token (case-insensitive)"
    );
    if let Some(code) = fixture.expected_code {
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.severity == Some(DiagnosticSeverity::ERROR)
                    && diagnostic.code == Some(NumberOrString::String(code.into()))
            }),
            "LSP must report {code}"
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
}
