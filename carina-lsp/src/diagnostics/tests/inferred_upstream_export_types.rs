//! carina#4377: use the CLI directory fixtures through the editor's loader.

use super::*;
use carina_cli::commands::validate::validate_diagnostics_with_factories;
use carina_cli::wiring::LoadedProviderFactory;
use carina_core::paths::ResolvedPath;
use carina_provider_mock::{ConfiguredBuiltinMock, MockScope};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};

#[path = "../../../../carina-cli/tests/support/lossy_upstream_export_schema.rs"]
mod lossy_schema;

fn mock_factory() -> Box<dyn ProviderFactory> {
    Box::new(ConfiguredBuiltinMock::new(
        Default::default(),
        MockScope::memory(),
    ))
}

fn case_diagnostics(case: &str) -> (Vec<Diagnostic>, serde_json::Value) {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../carina-cli/tests/fixtures/inferred_upstream_export_types")
        .join(case)
        .join("down");
    directory_diagnostics(case, &directory)
}

fn directory_diagnostics(
    case: &str,
    directory: &std::path::Path,
) -> (Vec<Diagnostic>, serde_json::Value) {
    let path = directory.join("main.crn");
    let source = std::fs::read_to_string(&path).unwrap();
    let factory = || -> Box<dyn ProviderFactory> {
        if case.starts_with("lossy_") {
            Box::new(lossy_schema::LossyExportFactory)
        } else {
            mock_factory()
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

fn assert_cli_message_and_location(
    case: &str,
    diagnostic: &Diagnostic,
    cli: &serde_json::Value,
    message: &str,
    range: Range,
) {
    let cli_errors = cli["errors"].as_array().unwrap();
    assert_eq!(cli_errors.len(), 1, "{case}: {cli}");
    assert_eq!(cli_errors[0]["severity"], "error", "{case}");
    assert_eq!(cli_errors[0]["message"], diagnostic.message, "{case}");
    let location = &cli_errors[0]["location"];
    assert!(
        location["file"]
            .as_str()
            .unwrap()
            .ends_with("/down/main.crn")
    );
    let actual_range = diagnostic.range;
    assert_eq!(
        location["range"],
        serde_json::json!({
            "start": { "line": actual_range.start.line + 1, "column": actual_range.start.character + 1 },
            "end": { "line": actual_range.end.line + 1, "column": actual_range.end.character + 1 },
        }),
        "{case}",
    );
    assert_eq!(diagnostic.message, message, "{case}");
    assert_eq!(actual_range, range, "{case}");
}

fn assert_cli_parity(case: &str, message: &str, range: Range) {
    let (diagnostics, cli) = case_diagnostics(case);
    let errors: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
        .collect();
    assert_eq!(errors.len(), 1, "{case}: {diagnostics:#?}; CLI: {cli}");
    assert_cli_message_and_location(case, errors[0], &cli, message, range);
}

fn assert_warning_cli_parity(case: &str, message: &str, range: Range) {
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
    assert_cli_message_and_location(case, mismatches[0], &cli, message, range);
}

#[test]
fn inferred_upstream_row01_matches_cli_message_and_location() {
    assert_warning_cli_parity(
        "row01_int_to_string",
        "Type mismatch: expected String, got Int (from up.x)",
        Range::new(Position::new(2, 2), Position::new(2, 7)),
    );
}

#[test]
fn declared_upstream_row01_matches_cli_message_and_location() {
    assert_warning_cli_parity(
        "row01_declared_int_to_string",
        "Type mismatch: expected String, got Int (from up.x)",
        Range::new(Position::new(2, 2), Position::new(2, 7)),
    );
}

#[test]
fn inferred_upstream_row20_matches_cli_wording_and_location() {
    assert_cli_parity(
        "row20_scalar_field",
        "upstream_state `up.x` is inferred as `mock.keys.Key.Reference` (a scalar), but `.foo` reads it as a struct; scalars have no fields",
        Range::new(Position::new(2, 10), Position::new(2, 14)),
    );
}

#[test]
fn inferred_upstream_module_argument_matches_cli_message_and_location() {
    assert_cli_parity(
        "module_inferred_string_to_int",
        "module call 'child (anonymous call)': argument 'a': cannot assign String to 'a': expected Int, got String (from up.s)",
        Range::new(Position::new(2, 12), Position::new(2, 16)),
    );
}

#[test]
fn inferred_upstream_module_interpolation_matches_cli_single_error() {
    assert_cli_parity(
        "module_interpolation_to_cidr",
        "module call 'child (anonymous call)': argument 'a' is declared as Ipv4Cidr, but its value has type String, so validate cannot prove it fits. Pass a value known at validate, or declare the argument as String and let the resource attribute that receives it check the value.",
        Range::new(Position::new(2, 12), Position::new(2, 22)),
    );
}

#[test]
fn inferred_upstream_list_field_stays_unchecked_like_cli() {
    assert_cli_acceptance_parity("inferred_list_field");
}

#[test]
fn inferred_upstream_list_subscript_stays_unchecked_like_cli() {
    assert_cli_acceptance_parity("inferred_list_string_subscript");
}

#[test]
fn inferred_upstream_for_iterable_matches_cli_wording_and_location() {
    assert_cli_parity(
        "inferred_scalar_for_iterable",
        "upstream_state `up.x` is inferred as `String` but `for-expression `for v in up.x`` requires a list iterable",
        Range::new(Position::new(1, 9), Position::new(1, 13)),
    );
}

#[test]
fn inferred_upstream_struct_field_stays_unchecked_like_cli() {
    assert_cli_acceptance_parity("inferred_struct_field");
}

fn assert_cli_acceptance_parity(case: &str) {
    let (diagnostics, cli) = case_diagnostics(case);
    assert_acceptance(case, &diagnostics, &cli);
}

fn assert_acceptance(case: &str, diagnostics: &[Diagnostic], cli: &serde_json::Value) {
    assert_eq!(cli["status"], "ok", "{case}: {cli}");
    assert!(
        cli["errors"].as_array().is_none_or(Vec::is_empty),
        "{case}: {cli}"
    );
    assert!(
        diagnostics.iter().all(
            |diagnostic| diagnostic.severity != Some(DiagnosticSeverity::ERROR)
                && !diagnostic.message.starts_with("Type mismatch:")
        ),
        "{case}: {diagnostics:#?}",
    );
}

#[test]
fn inferred_upstream_reexport_acceptance_matches_cli() {
    assert_cli_acceptance_parity("row21_reexport_unchecked");
}

#[test]
fn inferred_upstream_function_parameter_acceptance_matches_cli() {
    assert_cli_acceptance_parity("function_inferred_string_to_string");
}

#[test]
fn inferred_upstream_acceptance_row03_string_to_string() {
    assert_cli_acceptance_parity("row03_string_to_string");
}

#[test]
fn inferred_upstream_acceptance_row05_list_to_list() {
    assert_cli_acceptance_parity("row05_list_to_list");
}

#[test]
fn inferred_upstream_acceptance_row07_map_to_map() {
    assert_cli_acceptance_parity("row07_map_to_map");
}

#[test]
fn inferred_upstream_acceptance_row11_string_attribute_to_string() {
    assert_cli_acceptance_parity("row11_string_attribute_to_string");
}

#[test]
fn inferred_upstream_acceptance_row14_identity_to_identity() {
    assert_cli_acceptance_parity("row14_identity_to_identity");
}

#[test]
fn inferred_upstream_acceptance_row16_identity_to_string_tag() {
    assert_cli_acceptance_parity("row16_identity_to_string_tag");
}

#[test]
fn inferred_upstream_acceptance_mock_string_to_reference() {
    assert_cli_acceptance_parity("mock_string_to_reference");
}

#[test]
fn inferred_upstream_acceptance_lossy_union_struct_field() {
    assert_lossy_acceptance_with_scalar_control("lossy_union_struct_field");
}

#[test]
fn inferred_upstream_acceptance_lossy_union_int_field() {
    assert_lossy_acceptance_with_scalar_control("lossy_union_int_field");
}

#[test]
fn inferred_upstream_acceptance_lossy_closed_enum() {
    assert_lossy_acceptance_with_scalar_control("lossy_closed_enum");
}

fn assert_lossy_acceptance_with_scalar_control(case: &str) {
    let root = tempfile::tempdir().unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../carina-cli/tests/fixtures/inferred_upstream_export_types")
        .join(case);
    for side in ["up", "down"] {
        let target = root.path().join(side);
        std::fs::create_dir_all(&target).unwrap();
        for entry in std::fs::read_dir(source.join(side)).unwrap() {
            let entry = entry.unwrap();
            assert!(entry.file_type().unwrap().is_file());
            std::fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
        }
    }
    let down = root.path().join("down");
    let (diagnostics, cli) = directory_diagnostics(case, &down);
    assert_acceptance(case, &diagnostics, &cli);

    // An exact sibling scalar must still fail. This proves the injected schema
    // is loaded on the consumer side, even when the main export is unchecked.
    let path = down.join("main.crn");
    let mut source = std::fs::read_to_string(&path).unwrap();
    let line = source.lines().count() as u32;
    let control = "let scalar_control = mock.LossySource { exact_string = up.count }\n";
    let column = control.find("exact_string").unwrap() as u32;
    source.push_str(control);
    std::fs::write(path, source).unwrap();
    let (diagnostics, cli) = directory_diagnostics(case, &down);
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.message.starts_with("Type mismatch:"))
        .collect();
    assert_eq!(mismatches.len(), 1, "{case}: {diagnostics:#?}; {cli}");
    assert_eq!(mismatches[0].severity, Some(DiagnosticSeverity::WARNING));
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.severity != Some(DiagnosticSeverity::ERROR)),
        "{case}: {diagnostics:#?}",
    );
    assert_cli_message_and_location(
        case,
        mismatches[0],
        &cli,
        "Type mismatch: expected String, got Int (from up.count)",
        Range::new(
            Position::new(line, column),
            Position::new(line, column + 12),
        ),
    );
}

#[test]
fn inferred_upstream_acceptance_map_literal_to_struct_attribute() {
    assert_cli_acceptance_parity("map_literal_to_struct_attribute");
}

#[test]
fn inferred_upstream_acceptance_list_of_maps_to_struct_attribute() {
    assert_cli_acceptance_parity("list_of_maps_to_struct_attribute");
}

#[test]
fn inferred_upstream_acceptance_map_literal_to_struct_module_argument() {
    assert_cli_acceptance_parity("map_literal_to_struct_module_argument");
}

#[test]
fn inferred_upstream_acceptance_row06_list_to_string() {
    assert_cli_acceptance_parity("row06_list_to_string");
}

#[test]
fn inferred_upstream_acceptance_row08_map_to_list() {
    assert_cli_acceptance_parity("row08_map_to_list");
}

#[test]
fn inferred_upstream_acceptance_row09_map_field_to_int() {
    assert_cli_acceptance_parity("row09_map_field_to_int");
}

#[test]
fn inferred_upstream_acceptance_list_element_to_int() {
    assert_cli_acceptance_parity("list_element_to_int");
}

#[test]
fn inferred_upstream_acceptance_lossy_enum_identifier() {
    assert_lossy_acceptance_with_scalar_control("lossy_enum_identifier");
}

#[test]
fn inferred_upstream_acceptance_lossy_enum_identifier_via_let() {
    assert_lossy_acceptance_with_scalar_control("lossy_enum_identifier_via_let");
}

#[test]
fn inferred_upstream_acceptance_lossy_string_backed_enum_identifier() {
    assert_lossy_acceptance_with_scalar_control("lossy_string_backed_enum_identifier");
}
