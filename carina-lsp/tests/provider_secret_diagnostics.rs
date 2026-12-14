#[path = "../../carina-core/tests/support/provider_secrets.rs"]
mod fixture;
use carina_core::paths::ResolvedPath;
use carina_lsp::{diagnostics::DiagnosticEngine, document::Document};
use std::sync::Arc;
use tower_lsp::lsp_types::{DiagnosticSeverity, NumberOrString};

#[test]
fn provider_secret_directory_diagnostics_have_exact_codes_messages_and_spans() {
    let snapshot = Arc::new(fixture::snapshot());
    let engine = DiagnosticEngine::new(Arc::clone(&snapshot), vec!["acme".into()]);
    for &(case, code, message) in fixture::CASES {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../carina-cli/tests/fixtures/provider_secrets")
            .join(case);
        let file = ResolvedPath::new(root.join("providers.crn")).unwrap();
        let path = file.source_label();
        let source = file.read_to_string().unwrap();
        let doc = Document::new_with_path(
            source.clone(),
            path.clone(),
            Arc::new(snapshot.provider_context().as_provider_context().clone()),
        );
        let all = engine.analyze(&doc, Some(&path));
        let findings: Vec<_> = all
            .iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert_eq!(findings.len(), 1, "{case}: {all:?}");
        assert_eq!(
            findings[0].code,
            Some(NumberOrString::String(code.into())),
            "{case}: {all:?}"
        );
        assert_eq!(findings[0].message, message, "{case}");
        let range = findings[0].range;
        assert_eq!(
            range.start.line,
            if case == "missing" { 0 } else { 3 },
            "{case}"
        );
        assert_eq!(
            range.start.character,
            if case == "missing" { 0 } else { 14 },
            "{case}"
        );
        if case != "missing" {
            assert_eq!(range.end.line, 3);
            assert_eq!(
                range.end.character as usize,
                source.lines().nth(3).unwrap().len(),
                "{case}"
            );
        }
        assert!(!format!("{all:?}").contains("lit-tok"));
    }
}

#[test]
fn direct_literal_env_is_accepted_without_reading_environment() {
    let snapshot = Arc::new(fixture::snapshot());
    let engine = DiagnosticEngine::new(Arc::clone(&snapshot), vec!["acme".into()]);
    for case in ["direct_env", "optional_absent", "public"] {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../carina-cli/tests/fixtures/provider_secrets")
            .join(case);
        for name in ["main.crn", "providers.crn", "backend.crn"] {
            let file = ResolvedPath::new(root.join(name)).unwrap();
            let path = file.source_label();
            let doc = Document::new_with_path(
                file.read_to_string().unwrap(),
                path.clone(),
                Arc::new(snapshot.provider_context().as_provider_context().clone()),
            );
            let all = engine.analyze(&doc, Some(&path));
            assert!(
                !all.iter()
                    .any(|d| d.severity == Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR)),
                "{case}/{name}: {all:?}"
            );
        }
    }
}

#[test]
fn required_secret_with_declared_default_is_not_missing() {
    let snapshot = Arc::new(fixture::default_snapshot());
    let engine = DiagnosticEngine::new(Arc::clone(&snapshot), vec!["acme".into()]);
    for case in ["defaults", "defaults_authored"] {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../carina-cli/tests/fixtures/provider_secrets")
            .join(case);
        for name in ["main.crn", "providers.crn", "backend.crn"] {
            let path = root.join(name);
            let doc = Document::new_with_path(
                std::fs::read_to_string(&path).unwrap(),
                path.clone(),
                Arc::new(snapshot.provider_context().as_provider_context().clone()),
            );
            let all = engine.analyze(&doc, Some(&path));
            assert!(
                !all.iter()
                    .any(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR)),
                "{case}/{name}: {all:?}"
            );
        }
    }
}
#[test]
fn secret_form_suggestion_includes_declared_default() {
    let snapshot = Arc::new(fixture::default_snapshot());
    let engine = DiagnosticEngine::new(Arc::clone(&snapshot), vec!["acme".into()]);
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../carina-cli/tests/fixtures/provider_secrets/defaults_literal/providers.crn");
    let source = std::fs::read_to_string(&path).unwrap();
    let document = Document::new_with_path(
        source.clone(),
        path.clone(),
        Arc::new(snapshot.provider_context().as_provider_context().clone()),
    );
    let all = engine.analyze(&document, Some(&path));
    let findings: Vec<_> = all
        .iter()
        .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
        .collect();
    assert_eq!(findings.len(), 1, "{all:?}");
    assert_eq!(
        findings[0].code,
        Some(NumberOrString::String("provider-secret-form".into()))
    );
    assert_eq!(
        findings[0].message,
        "api_token is a secret attribute of provider acme; write env(\"NAME\") directly, or omit it to read ACME_TOKEN."
    );
    assert_eq!(
        findings[0].range.start,
        tower_lsp::lsp_types::Position::new(3, 14)
    );
    assert_eq!(
        findings[0].range.end,
        tower_lsp::lsp_types::Position::new(3, source.lines().nth(3).unwrap().len() as u32)
    );
}
