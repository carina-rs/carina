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
                                fixture.expected_code.expect("located finding code").into(),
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
    // Pin the existing LSP scope defect for sibling exports until it is fixed.
    if let Some(name) = fixture.lsp_undefined_child {
        assert!(accepts, "only accepting rows may pin an LSP scope defect");
        let message = format!(
            "Undefined resource: '{name}'. Define it with 'let {name} = <provider>.<service>.<Type> {{ ... }}'"
        );
        let errors = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
            .collect::<Vec<_>>();
        assert!(
            !errors.is_empty()
                && errors
                    .iter()
                    .all(|diagnostic| diagnostic.message == message),
            "LSP must report only the existing undefined child error for {name}: {rendered}"
        );
        assert!(
            !diagnostics.iter().any(|diagnostic| {
                matches!(
                    &diagnostic.code,
                    Some(NumberOrString::String(code))
                        if code == "secret-position" || code == "secret-reference"
                )
            }),
            "public child reads must have no secret-use findings: {rendered}"
        );
        return;
    }
    if !accepts {
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.severity == Some(DiagnosticSeverity::ERROR)
                    && match expected {
                        ValidateExpectation::Judgement(code)
                        | ValidateExpectation::TypedJudgement(code) => {
                            diagnostic.code == Some(NumberOrString::String(code.code().into()))
                                && fixture.expected_position_kind.is_none_or(|_kind| {
                                    diagnostic.message == fixture.expected_message()
                                })
                        }
                        ValidateExpectation::TypeLayer { .. } | ValidateExpectation::Other(_) => {
                            diagnostic.message.contains(&fixture.expected_message())
                        }
                        ValidateExpectation::Accept => false,
                    }
            }),
            "LSP must report {expected:?}: {rendered}"
        );
    }
    if let Some(path) = fixture.additional_position_path {
        assert!(
            diagnostics.iter().any(|diagnostic| diagnostic.code
                == Some(NumberOrString::String("secret-position".into()))
                && diagnostic.message.contains(&format!("('{path}')"))),
            "{rendered}"
        );
    }
    if fixture.expected_position_kind.is_some() && fixture.finding_location.is_some() {
        let mut positions = Vec::new();
        for diagnostic in &diagnostics {
            if diagnostic.message == fixture.expected_message()
                && !positions.contains(&diagnostic.range)
            {
                positions.push(diagnostic.range);
            }
        }
        assert_eq!(positions.len(), fixture.position_count, "{rendered}");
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

    fn assert_validate_parity(fixture: &Fixture, file: &str, count: usize) -> serde_json::Value {
        let cli = carina_cli::commands::validate::validate_diagnostics_with_factories(
            &carina_core::paths::ResolvedPath::new(fixture.path()).unwrap(),
            carina_cli::wiring::LoadedProviderFactory::for_test(vec![Box::new(
                ConfiguredBuiltinMock::new(MockBehavior::default(), MockScope::memory()),
            )]),
            Default::default(),
        );
        let cli_errors = cli.json["errors"].as_array().unwrap();
        assert_eq!(cli_errors.len(), count, "{}", cli.json);
        let (engine, context) = diagnostic_engine();
        let path = fixture.path().join(file);
        let document = Document::new_with_path(
            std::fs::read_to_string(&path).unwrap(),
            path.clone(),
            context,
        );
        let report = engine.analyze_document_set(&document, Some(&path), &[]);
        let lsp_errors = report
            .values()
            .flatten()
            .filter(|finding| finding.severity == Some(DiagnosticSeverity::ERROR))
            .map(|finding| {
                serde_json::json!({
                    "code": finding.code,
                    "message": finding.message,
                    "range": {
                        "start": {"line": finding.range.start.line + 1,
                                  "column": finding.range.start.character + 1},
                        "end": {"line": finding.range.end.line + 1,
                                "column": finding.range.end.character + 1},
                    },
                })
            })
            .collect::<Vec<_>>();
        let expected = cli_errors
            .iter()
            .map(|finding| {
                serde_json::json!({
                    "code": finding["code"],
                    "message": finding["message"],
                    "range": finding["location"]["range"],
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lsp_errors, expected,
            "LSP and validate must publish the same set"
        );
        cli.json
    }

    #[test]
    fn directory_secret_positions_match_validate() {
        let fixture = Fixture::new("")
            .file("a.crn", "fn helper(): String { \"x\" }\n")
            .file(
                "b.crn",
                &format!("let y = helper()\nlet x = secret(\"{SECRET_TOKEN}\")\n"),
            );
        let cli = assert_validate_parity(&fixture, "b.crn", 1);
        assert_eq!(cli["errors"][0]["code"], "secret-position");
        assert_eq!(
            cli["errors"][0]["message"],
            SecretUseCode::SecretPosition.message()
        );
        assert_eq!(cli["errors"][0]["location"]["range"]["start"]["line"], 2);
        assert_eq!(cli["errors"][0]["location"]["range"]["start"]["column"], 9);
    }

    #[test]
    fn unrelated_parse_failure_secret_positions_match_validate() {
        let fixture = Fixture::new(format!(
            "let broken = unknown_function()\nlet hidden = secret(\"{SECRET_TOKEN}\")\n"
        ));
        let cli = assert_validate_parity(&fixture, "main.crn", 1);
        assert!(cli["errors"][0]["code"].is_null());
        assert_eq!(
            cli["errors"][0]["message"],
            "Unknown function 'unknown_function'"
        );
    }

    #[test]
    fn multiple_secret_positions_match_validate() {
        let fixture = Fixture::new(format!(
            "let x = secret(\"{SECRET_TOKEN}\")\nlet y = secret(\"{SECRET_TOKEN}\")\n"
        ));
        assert_validate_parity(&fixture, "main.crn", 2);
    }

    #[test]
    fn module_secret_positions_match_validate() {
        let fixture = Fixture::new("let m = use { source = \"./m\" }\nlet inst = m {}\n").file(
            "m/main.crn",
            &format!("let x = secret(\"{SECRET_TOKEN}\")\n"),
        );
        assert_validate_parity(&fixture, "main.crn", 1);
    }

    #[test]
    fn upstream_secret_positions_match_validate() {
        let fixture = Fixture::new("let up = upstream_state { source = \"./up\" }\n").file(
            "up/main.crn",
            &format!("let x = secret(\"{SECRET_TOKEN}\")\n"),
        );
        assert_validate_parity(&fixture, "main.crn", 1);
    }

    #[test]
    fn upstream_module_secret_positions_match_validate() {
        let fixture = Fixture::new("let up = upstream_state { source = \"./up\" }\n")
            .file(
                "up/main.crn",
                "let m = use { source = \"./m\" }\nlet inst = m {}\n",
            )
            .file(
                "up/m/main.crn",
                &format!("let x = secret(\"{SECRET_TOKEN}\")\n"),
            );
        assert_validate_parity(&fixture, "main.crn", 1);
    }

    #[test]
    fn failed_semantic_parse_recovers_only_secret_positions() {
        let (engine, context) = diagnostic_engine();
        for read in ["src.name", "src.rules[0].action"] {
            let fixture = Fixture::new(
                source(r#"rules = [{ action = secret("x") }]"#)
                    + &resource(&format!("comment = {read}"))
                    + &format!("let hidden = secret(\"{SECRET_TOKEN}\")\n")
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
            let positions = report[&path]
                .iter()
                .filter(|diagnostic| {
                    diagnostic.code == Some(NumberOrString::String("secret-position".into()))
                })
                .collect::<Vec<_>>();
            assert_eq!(positions.len(), 1, "{positions:?}");
            assert_eq!(
                positions[0].message,
                SecretUseCode::SecretPosition.message()
            );
            assert_eq!(positions[0].range.start.line, 8);
            assert_eq!(positions[0].range.start.character, 13);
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
                let references = findings
                    .iter()
                    .filter(|(_, finding)| {
                        finding.code == Some(NumberOrString::String("secret-reference".into()))
                    })
                    .copied()
                    .collect::<Vec<_>>();
                assert_eq!(references.len(), published_count, "{name}: {findings:?}");
                let positions = findings
                    .iter()
                    .filter(|(_, finding)| {
                        finding.code == Some(NumberOrString::String("secret-position".into()))
                    })
                    .copied()
                    .collect::<Vec<_>>();
                let position_count = usize::from(name == "source.crn");
                assert_eq!(positions.len(), position_count, "{name}: {findings:?}");
                assert_eq!(
                    findings.len(),
                    published_count + position_count,
                    "{name}: {findings:?}"
                );
                if let Some((owner, finding)) = positions.first().copied() {
                    assert_eq!(owner, &fixture.path().join("source.crn"));
                    assert!(
                        finding
                            .message
                            .contains("inside a list element ('rules.action')")
                    );
                    assert_eq!(finding.range.start.line, 2);
                    assert_eq!(finding.range.start.character, 20);
                }
                if published_count == 1 {
                    let (path, finding) = references[0];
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
