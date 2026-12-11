//! Round-two cross-checks must reject once, at the upstream reference, on every surface.
use carina_cli::{
    commands::validate::validate_diagnostics_with_factories, wiring::LoadedProviderFactory,
};
use carina_core::{
    EnvironmentSnapshot, parser::ProviderContext, paths::ResolvedPath, provider::*,
    schema::SchemaRegistry,
};
use carina_lsp::{diagnostics::DiagnosticEngine, document::Document};
use std::{path::Path, sync::Arc};
use tower_lsp::lsp_types::{DiagnosticSeverity, Position, Range};

pub fn assert_rejection(
    root: &Path,
    factories: impl Fn() -> Vec<Box<dyn ProviderFactory>>,
    reference: &str,
    export_value: serde_json::Value,
    message: &str,
) {
    let path = root.join("main.crn");
    let source = std::fs::read_to_string(&path).unwrap();
    let offset = source.find(reference).unwrap();
    let prefix = &source[..offset];
    let line = prefix.bytes().filter(|b| *b == b'\n').count() as u32;
    let column = prefix.rsplit('\n').next().unwrap().len() as u32;
    let end = column + reference.len() as u32;
    let cli = validate_diagnostics_with_factories(
        &ResolvedPath::new(root).unwrap(),
        LoadedProviderFactory::for_test(factories()),
        Default::default(),
    )
    .json;
    assert_eq!(
        cli["errors"],
        serde_json::json!([{
            "code": null, "severity": "error", "message": message,
            "location": { "file": path, "range": {
                "start": { "line": line + 1, "column": column + 1 },
                "end": { "line": line + 1, "column": end + 1 }
            } }
        }]),
        "{cli}"
    );
    let native = factories();
    let provider_names = native
        .iter()
        .map(|factory| factory.name().to_owned())
        .collect();
    let loaded = loaded_provider_snapshot_from_factories(
        Arc::new(native),
        SchemaRegistry::new(),
        EnvironmentSnapshot::empty(),
    );
    let engine = DiagnosticEngine::new(Arc::new(loaded), provider_names);
    let document = Document::new_with_path(
        source,
        path.clone(),
        Arc::new(ProviderContext::new(EnvironmentSnapshot::empty())),
    );
    let diagnostics = engine.analyze(&document, Some(&path));
    let errors: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .collect();
    assert_eq!(errors.len(), 1, "{diagnostics:#?}");
    assert_eq!(errors[0].message, message);
    assert_eq!(
        errors[0].range,
        Range::new(Position::new(line, column), Position::new(line, end))
    );

    let backend: carina_state::BackendLock = serde_json::from_value(
        serde_json::json!({"backend_type": "local", "attributes": {"path": "carina.state.json"}}),
    )
    .unwrap();
    for directory in [root.to_path_buf(), root.parent().unwrap().join("upstream")] {
        backend
            .save(&ResolvedPath::new(directory).unwrap())
            .unwrap();
    }
    // The stored value fits the destination; source inference must reject
    // independently of the value that plan would read at runtime.
    let mut state = carina_state::StateFile::new();
    state.exports.insert(
        reference.split_once('.').unwrap().1.into(),
        serde_json::from_value(export_value).unwrap(),
    );
    std::fs::write(
        root.parent().unwrap().join("upstream/carina.state.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    let error = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(carina_cli::test_support::run_plan_with_factories(
            &carina_cli::test_support::TestCommandRuntime::new(),
            root,
            LoadedProviderFactory::for_test(factories()),
        ))
        .expect_err("plan must reject the same reference before initializing a provider");
    let rendered = carina_cli::error::format_error_with_source_chain(&error);
    assert_eq!(rendered.matches(message).count(), 1, "{rendered}");
    assert_eq!(rendered.matches("main.crn:").count(), 1, "{rendered}");
    assert!(
        rendered.contains(&format!("main.crn:{}:{}:", line + 1, column + 1)),
        "{rendered}"
    );
}
