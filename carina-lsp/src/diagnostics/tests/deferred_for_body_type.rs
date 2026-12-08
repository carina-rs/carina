//! Deferred loop variables retain the iterable's static element type (#4428).

use super::*;
use carina_provider_mock::{ConfiguredBuiltinMock, MockScope};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};

fn diagnostics(exports: &str) -> Vec<Diagnostic> {
    let root = tempfile::tempdir().expect("tempdir");
    let up = root.path().join("up");
    let down = root.path().join("down");
    for project in [&up, &down] {
        std::fs::create_dir(project).expect("create project directory");
        std::fs::write(project.join("providers.crn"), "provider mock {}\n")
            .expect("write providers");
        std::fs::write(
            project.join("backend.crn"),
            "backend local { path = 'carina.state.json' }\n",
        )
        .expect("write backend");
    }
    std::fs::write(up.join("main.crn"), exports).expect("write upstream exports");
    let source = "let up = upstream_state { source = '../up' }\n\
                  let c = for (_, n) in up.names {\n  mock.example.consumer {\n    plain = n\n  }\n}\n";
    let path = down.join("main.crn");
    std::fs::write(&path, source).expect("write loop body");
    let engine = DiagnosticEngine::new(
        loaded_providers_from_factories(vec![Box::new(ConfiguredBuiltinMock::new(
            Default::default(),
            MockScope::memory(),
        ))]),
        vec!["mock".to_string()],
    );
    engine.analyze(&create_document_at(source, path.clone()), Some(&path))
}

#[test]
fn deferred_for_body_type_mismatch_is_located_on_assignment() {
    let diagnostics = diagnostics("exports { names: list(Int) = [7] }\n");
    let mismatch = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.message.contains("expected String, got Int"))
        .unwrap_or_else(|| panic!("missing loop-body type mismatch: {diagnostics:#?}"));
    // Resource TypeMismatch currently uses WARNING in the LSP (#4653).
    // This regression concerns admission and location, not that severity policy.
    assert!(matches!(
        mismatch.severity,
        Some(DiagnosticSeverity::ERROR | DiagnosticSeverity::WARNING)
    ));
    assert_eq!(mismatch.range.start.line, 3, "{mismatch:#?}");
    assert_eq!(mismatch.range.end.line, 3, "{mismatch:#?}");
    assert!(
        4 <= mismatch.range.start.character
            && mismatch.range.start.character < mismatch.range.end.character
            && mismatch.range.end.character <= 13,
        "the diagnostic must lie within `plain = n`, rather than `up.names`: {mismatch:#?}",
    );
}

#[test]
fn deferred_for_body_type_matching_string_is_accepted() {
    let diagnostics = diagnostics("exports { names: list(String) = ['a'] }\n");
    assert!(
        diagnostics.iter().all(|diagnostic| {
            diagnostic.severity != Some(DiagnosticSeverity::ERROR)
                && !diagnostic.message.contains("Type mismatch:")
        }),
        "{diagnostics:#?}",
    );
}

#[test]
fn deferred_for_body_type_inferred_export_keeps_current_acceptance() {
    // carina#4655 changes inferred-export comparison at consumers. Until then,
    // this source deliberately supplies no static element type to the body.
    let diagnostics = diagnostics("exports { names = [7] }\n");
    assert!(
        diagnostics.iter().all(|diagnostic| {
            diagnostic.severity != Some(DiagnosticSeverity::ERROR)
                && !diagnostic.message.contains("Type mismatch:")
        }),
        "{diagnostics:#?}",
    );
}
