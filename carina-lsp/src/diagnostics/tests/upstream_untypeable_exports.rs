//! Every uncheckable upstream reference owns one error, including expressions.

use super::*;
use carina_provider_mock::{ConfiguredBuiltinMock, MockScope};
use tower_lsp::lsp_types::{DiagnosticSeverity, Position, Range};

#[path = "../../../../carina-cli/tests/support/untypeable_exports.rs"]
mod support;
use support::{Fixture, Kind, OfflineConsumer, SITES};

#[test]
fn declared_upstream_attribute_module_argument_preserves_expanded_diagnostics() {
    check_declared_module_argument(
        "up.x.y",
        "upstream_state `up.x` is declared as `String` (a scalar), but `.y` reads it as a struct; scalars have no fields",
    );
}

#[test]
fn declared_upstream_subscript_module_argument_preserves_expanded_diagnostics() {
    check_declared_module_argument(
        "up.x[0]",
        "upstream_state `up.x` is declared as `String`; `up.x[0]` does not fit",
    );
}

fn check_declared_module_argument(argument: &str, message: &str) {
    use carina_core::{config_loader::SourceOverrides, paths::ResolvedPath};

    let fixture = Fixture::declared_module_argument(argument);
    // An independent child error must survive the invalid upstream argument.
    std::fs::write(
        fixture.down.join("child/main.crn"),
        "mock.example.consumer { plain = 42 }\n",
    )
    .unwrap();
    let engine = DiagnosticEngine::new(
        loaded_providers_from_factories(vec![Box::new(ConfiguredBuiltinMock::new(
            Default::default(),
            MockScope::memory(),
        ))]),
        vec!["mock".into()],
    );
    // Reproduce main's expansion boundary on this exact buffer before
    // comparing editor diagnostics against the literal-argument control.
    engine.with_run_for_test(|run| {
        let base = ResolvedPath::new(&fixture.down).unwrap();
        let overrides = SourceOverrides::default();
        let mut merged = run.parse_merged_with_buffer(&base, &overrides).unwrap();
        let snapshot = Arc::clone(&merged.directory);
        let tree =
            carina_core::parser::AnalysisTree::try_from_file(snapshot.parsed.parsed()).unwrap();
        run.resolve_merged_modules(
            &mut merged,
            &tree,
            &base,
            carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            &overrides,
            &mut carina_core::test_utils::conversion_validation(),
        );
        assert!(matches!(
            merged.module_resolution,
            checks::MergedModuleResolution::Expanded { .. }
        ));
    });
    let path = fixture.down.join("main.crn");
    // Module diagnostics cover the whole call, so retain its authored width.
    let control_argument = format!("'{}'", "x".repeat(argument.len() - 2));
    let control = fixture.source.replace(argument, &control_argument);
    let control_diagnostics =
        engine.analyze(&create_document_at(&control, path.clone()), Some(&path));
    let slot_error = |diagnostic: &&tower_lsp::lsp_types::Diagnostic| {
        diagnostic.message.contains("expected String, got Int")
    };
    let expected: Vec<_> = control_diagnostics
        .iter()
        .filter(slot_error)
        .cloned()
        .collect();
    assert_eq!(expected.len(), 1, "{control_diagnostics:#?}");
    let diagnostics = engine.analyze(
        &create_document_at(&fixture.source, path.clone()),
        Some(&path),
    );
    eprintln!("declared upstream module argument {argument}: {diagnostics:#?}");
    let mut expected_diagnostics = vec![tower_lsp::lsp_types::Diagnostic {
        range: Range::new(Position::new(1, 20), Position::new(1, 24)),
        severity: Some(DiagnosticSeverity::ERROR),
        source: Some("carina".into()),
        message: message.into(),
        ..Default::default()
    }];
    expected_diagnostics.extend(expected);
    assert_eq!(diagnostics, expected_diagnostics);
}

#[test]
fn upstream_untypeable_exports_locate_each_reference() {
    let mut failures = Vec::new();
    for kind in [Kind::Reexport, Kind::MissingProvider] {
        for (site, source) in SITES {
            let fixture = Fixture::new(kind, source);
            // Keep the fixture alive through sibling-file and upstream reads.
            assert!(fixture.root.path().join("up/exports.crn").exists());
            let provider: Box<dyn ProviderFactory> = match kind {
                Kind::Reexport => Box::new(ConfiguredBuiltinMock::new(
                    Default::default(),
                    MockScope::memory(),
                )),
                Kind::MissingProvider => Box::new(OfflineConsumer(Arc::default())),
            };
            let name = provider.name().to_string();
            let engine =
                DiagnosticEngine::new(loaded_providers_from_factories(vec![provider]), vec![name]);
            let path = fixture.down.join("main.crn");
            let diagnostics = engine.analyze(
                &create_document_at(&fixture.source, path.clone()),
                Some(&path),
            );
            let errors: Vec<_> = diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            let offset = fixture.source.find("up.x").unwrap();
            let prefix = &fixture.source[..offset];
            let line = prefix.bytes().filter(|byte| *byte == b'\n').count() as u32;
            let column = prefix.rsplit('\n').next().unwrap().len() as u32;
            let expected_range =
                Range::new(Position::new(line, column), Position::new(line, column + 4));
            if errors.len() != 1
                || diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.message.contains("type cannot be checked here"))
                    .count()
                    != 1
                || errors[0].message != kind.message("x")
                || errors[0].range != expected_range
            {
                failures.push(format!("{kind:?} {site}: {diagnostics:#?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn declared_upstream_function_mismatch_preserves_expanded_module_diagnostics() {
    use carina_core::{config_loader::SourceOverrides, paths::ResolvedPath};

    let directory = tempfile::tempdir().unwrap();
    for name in ["up", "child"] {
        std::fs::create_dir(directory.path().join(name)).unwrap();
    }
    std::fs::write(
        directory.path().join("up/exports.crn"),
        "exports { s: String = 'a' }\n",
    )
    .unwrap();
    std::fs::write(
        directory.path().join("child/main.crn"),
        "arguments { unused: Int = 1 }\nmock.example.consumer { plain = 42 }\n",
    )
    .unwrap();
    let source = "provider mock {}\nlet up = upstream_state { source = './up' }\nfn f(v: Int) { v }\nexports { y = f(up.s) }\nlet child = use { source = './child' }\nlet instance = child {}\n";
    let path = directory.path().join("main.crn");
    std::fs::write(&path, source).unwrap();
    let engine = DiagnosticEngine::new(
        loaded_providers_from_factories(vec![Box::new(ConfiguredBuiltinMock::new(
            Default::default(),
            MockScope::memory(),
        ))]),
        vec!["mock".into()],
    );
    // Main did not supply upstream types to the resolver. The declared
    // mismatch was diagnosed after expansion, so it could not hide the
    // independent slot error inside this module instance.
    engine.with_run_for_test(|run| {
        let base = ResolvedPath::new(directory.path()).unwrap();
        let overrides = SourceOverrides::default();
        let mut merged = run.parse_merged_with_buffer(&base, &overrides).unwrap();
        let snapshot = Arc::clone(&merged.directory);
        let tree =
            carina_core::parser::AnalysisTree::try_from_file(snapshot.parsed.parsed()).unwrap();
        run.resolve_merged_modules(
            &mut merged,
            &tree,
            &base,
            carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            &overrides,
            &mut carina_core::test_utils::conversion_validation(),
        );
        assert!(
            matches!(
                merged.module_resolution,
                checks::MergedModuleResolution::Expanded { .. }
            ),
            "main's resolver must expand the original buffer"
        );
    });
    // Removing the mismatch isolates the diagnostic owned by the expanded
    // graph. Compare the full diagnostic, including its range and severity.
    let control = source.replace("f(up.s)", "f(1)");
    let control_diagnostics =
        engine.analyze(&create_document_at(&control, path.clone()), Some(&path));
    let errors = |diagnostics: &[tower_lsp::lsp_types::Diagnostic]| {
        let mut errors: Vec<_> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
            .cloned()
            .collect();
        errors.sort_by(|left, right| left.message.cmp(&right.message));
        errors
    };
    let expected = errors(&control_diagnostics);
    assert_eq!(expected.len(), 1, "{control_diagnostics:#?}");
    assert!(
        expected[0].message.contains("expected String, got Int"),
        "{expected:?}"
    );
    let diagnostics = engine.analyze(&create_document_at(source, path.clone()), Some(&path));
    println!("declared upstream mismatch: main={expected:?}, LSP={diagnostics:#?}");
    let mismatch = diagnostics
        .iter()
        .find(|diagnostic| {
            diagnostic.message
                == "function 'f': argument 1: reference up.s: expected Int, got String (from up.s)"
        })
        .expect("main's declared function mismatch must remain visible");
    assert_eq!(mismatch.severity, Some(DiagnosticSeverity::WARNING));
    assert_eq!(
        mismatch.range,
        Range::new(Position::new(3, 16), Position::new(3, 20))
    );
    assert_eq!(errors(&diagnostics), expected);
}
