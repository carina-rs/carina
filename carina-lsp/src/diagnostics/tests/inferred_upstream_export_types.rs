//! carina#4377 fallback: CLI/LSP parity for main's upstream export behavior.

use super::*;
use carina_cli::commands::validate::validate_diagnostics_with_factories;
use carina_cli::wiring::LoadedProviderFactory;
use carina_core::paths::ResolvedPath;
use carina_provider_mock::{ConfiguredBuiltinMock, MockScope};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};

#[path = "../../../../carina-cli/tests/support/conversion_factory.rs"]
mod enum_schema;

fn case_diagnostics(case: &str) -> (Vec<Diagnostic>, serde_json::Value) {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../carina-cli/tests/fixtures/inferred_upstream_export_types")
        .join(case)
        .join("down");
    directory_diagnostics(&directory, case == "inferred_enum_identifiers")
}

fn directory_diagnostics(
    directory: &std::path::Path,
    enum_identifiers: bool,
) -> (Vec<Diagnostic>, serde_json::Value) {
    let path = directory.join("main.crn");
    let source = std::fs::read_to_string(&path).unwrap();
    let factory = || -> Box<dyn ProviderFactory> {
        if enum_identifiers {
            enum_schema::factories().pop().unwrap()
        } else {
            Box::new(ConfiguredBuiltinMock::new(
                Default::default(),
                MockScope::memory(),
            ))
        }
    };
    let engine = DiagnosticEngine::new(
        loaded_providers_from_factories(vec![factory()]),
        vec!["mock".into()],
    );
    let diagnostics = engine.analyze(&create_document_at(&source, path.clone()), Some(&path));
    let cli = validate_diagnostics_with_factories(
        &ResolvedPath::new(directory).unwrap(),
        LoadedProviderFactory::for_test(vec![factory()]),
        Default::default(),
    );
    (diagnostics, cli.json)
}

fn assert_cli_acceptance_parity(case: &str) {
    let (diagnostics, cli) = case_diagnostics(case);
    assert_eq!(cli["status"], "ok", "{case}: {cli}");
    assert!(
        cli["errors"].as_array().is_none_or(Vec::is_empty),
        "{case}: {cli}"
    );
    // TypeMismatch is a WARNING on main (carina#4653), so checking only ERROR
    // would miss a consumer rejection. Unrelated unused-binding warnings remain.
    assert!(
        diagnostics.iter().all(
            |diagnostic| diagnostic.severity != Some(DiagnosticSeverity::ERROR)
                && !diagnostic.message.starts_with("Type mismatch:")
        ),
        "{case}: {diagnostics:#?}",
    );
}

fn assert_message_and_location(
    case: &str,
    diagnostic: &Diagnostic,
    cli: &serde_json::Value,
    message: &str,
) {
    let errors = cli["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{case}: {cli}");
    assert_eq!(errors[0]["severity"], "error", "{case}");
    assert_eq!(diagnostic.message, message, "{case}");
    assert_eq!(errors[0]["message"], message, "{case}");
    let location = &errors[0]["location"];
    assert!(
        location["file"]
            .as_str()
            .unwrap()
            .ends_with("/down/main.crn")
    );
    let range = diagnostic.range;
    assert_eq!(
        location["range"],
        serde_json::json!({
            "start": { "line": range.start.line + 1, "column": range.start.character + 1 },
            "end": { "line": range.end.line + 1, "column": range.end.character + 1 },
        }),
        "{case}",
    );
}

fn assert_cli_parity(case: &str, message: &str) {
    let (diagnostics, cli) = case_diagnostics(case);
    let errors: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
        .collect();
    assert_eq!(errors.len(), 1, "{case}: {diagnostics:#?}; CLI: {cli}");
    assert_message_and_location(case, errors[0], &cli, message);
}

fn assert_warning_cli_parity(case: &str, message: &str) {
    let (diagnostics, cli) = case_diagnostics(case);
    // Main reports resource-attribute TypeMismatch as WARNING, including for
    // declared exports, while CLI reports ERROR. Preserve this pre-existing
    // severity difference; its fix is tracked in carina#4653.
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.message.starts_with("Type mismatch:"))
        .collect();
    assert_eq!(mismatches.len(), 1, "{case}: {diagnostics:#?}");
    assert_eq!(mismatches[0].severity, Some(DiagnosticSeverity::WARNING));
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.severity != Some(DiagnosticSeverity::ERROR)),
        "{case}: {diagnostics:#?}",
    );
    assert_message_and_location(case, mismatches[0], &cli, message);
}

#[test]
fn inferred_consumer_sites_match_main_acceptance() {
    assert_cli_acceptance_parity("inferred_consumer_sites");
}

#[test]
fn inferred_enum_identifiers_match_main_acceptance() {
    assert_cli_acceptance_parity("inferred_enum_identifiers");
}

#[test]
fn declared_function_parameter_matches_main_acceptance() {
    assert_cli_acceptance_parity("function_declared_string_to_string");
}

#[test]
fn inferred_operator_keeps_main_messages_and_locations() {
    let (diagnostics, cli) = case_diagnostics("inferred_operator");
    let errors: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
        .collect();
    assert_eq!(errors.len(), 1, "{diagnostics:#?}; {cli}");
    let message = "operator '+': left operand must be Int, got unproven type (binding `up` is not inferable in this context)";
    assert_eq!(errors[0].message, message);
    let cli_errors = cli["errors"].as_array().unwrap();
    assert_eq!(cli_errors.len(), 1, "{cli}");
    assert_eq!(cli_errors[0]["severity"], "error");
    assert_eq!(cli_errors[0]["message"], message);
    // Main's LSP and CLI human output point at '+', while CLI JSON points at
    // the attribute name. Pin both existing locations without changing them.
    assert_eq!(
        errors[0].range,
        Range::new(Position::new(1, 86), Position::new(1, 87)),
    );
    assert_eq!(
        cli_errors[0]["location"]["range"],
        serde_json::json!({
            "start": { "line": 2, "column": 59 },
            "end": { "line": 2, "column": 79 },
        }),
    );
}

#[test]
fn inferred_function_parameter_matches_main_error() {
    assert_cli_parity(
        "function_inferred_string_to_string",
        "function 'f': parameter 'x' is declared as String, but its argument comes from upstream export 'up.raw', which has no declared type, so validate cannot prove it fits. Pass a value known at validate, or declare the export's type.",
    );
}

#[test]
fn declared_int_to_string_matches_main_warning() {
    assert_warning_cli_parity(
        "row01_declared_int_to_string",
        "Type mismatch: expected String, got Int (from up.x)",
    );
}

#[test]
fn declared_string_to_int_matches_main_warning() {
    assert_warning_cli_parity(
        "row31_declared_string_to_int",
        "Type mismatch: expected Int, got String (from up.x)",
    );
}

#[test]
fn declared_scalar_field_matches_main_error() {
    assert_cli_parity(
        "declared_scalar_field",
        "upstream_state `up.x` is declared as `String` (a scalar), but `.foo` reads it as a struct; scalars have no fields",
    );
}

#[test]
fn declared_module_argument_matches_main_error() {
    assert_cli_parity(
        "module_declared_string_to_int",
        "module call 'child (anonymous call)': argument 'a': cannot assign String to 'a': expected Int, got String (from up.s)",
    );
}

#[test]
fn module_interpolation_matches_main_single_error() {
    assert_cli_parity(
        "module_interpolation_to_cidr",
        "module call 'child (anonymous call)': argument 'a' is declared as Ipv4Cidr, but its value has type String, so validate cannot prove it fits. Pass a value known at validate, or declare the argument as String and let the resource attribute that receives it check the value.",
    );
}

#[test]
fn failed_export_inference_is_an_upstream_source_error_with_cli_parity() {
    for uses_export in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let upstream = root.path().join("up");
        let downstream = root.path().join("down");
        for directory in [&upstream, &downstream] {
            std::fs::create_dir(directory).unwrap();
            std::fs::write(directory.join("providers.crn"), "provider mock {}\n").unwrap();
            std::fs::write(
                directory.join("backend.crn"),
                "backend local { path = \"carina.state.json\" }\n",
            )
            .unwrap();
        }
        std::fs::write(
            upstream.join("main.crn"),
            "exports {\n  x = [\"a\", 1]\n}\n",
        )
        .unwrap();
        let attribute = if uses_export {
            "list = up.x"
        } else {
            "plain = \"z\""
        };
        std::fs::write(
            downstream.join("main.crn"),
            format!(
                "let up = upstream_state {{ source = \"../up\" }}\nmock.example.consumer {{ {attribute} }}\n"
            ),
        )
        .unwrap();

        let (diagnostics, cli) = directory_diagnostics(&downstream, false);
        let errors: Vec<_> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert_eq!(
            errors.len(),
            1,
            "uses_export={uses_export}: {diagnostics:#?}; {cli}"
        );
        let message = &errors[0].message;
        for expected in [
            "upstream_state `up`: failed to parse source `../up`:",
            "up/main.crn:2:3:",
            "export 'x': type annotation required: collection element types disagree: `String` vs `Int`",
        ] {
            assert!(message.contains(expected), "{message}");
        }
        assert_eq!(cli["status"], "error", "{cli}");
        assert_message_and_location("failed export inference", errors[0], &cli, message);
    }
}
