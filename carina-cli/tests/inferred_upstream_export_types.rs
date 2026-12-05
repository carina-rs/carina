//! carina#4377 fallback: inferred exports retain main's consumer behavior.

use std::path::Path;
use std::process::{Command, Output};

#[path = "support/conversion_factory.rs"]
mod enum_schema;

fn copy_fixture(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_fixture(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn run_cli(directory: &Path, arguments: &[&str]) -> Output {
    // nextest supplies an isolated HOME; mock state stays inside this fixture.
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(directory)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "warn")
        .env_remove("CLICOLOR_FORCE")
        .args(arguments)
        .output()
        .expect("run carina")
}

fn check_errors(case: &str, expected: &[&str]) {
    let root = tempfile::tempdir().unwrap();
    copy_fixture(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/inferred_upstream_export_types")
            .join(case),
        root.path(),
    );
    let upstream = run_cli(&root.path().join("up"), &["validate", "."]);
    assert!(upstream.status.success(), "{case}: {upstream:?}");
    let down = root.path().join("down");
    let output = run_cli(&down, &["validate", ".", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{case}: {error}; {output:?}"));
    let messages: Vec<_> = report["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|error| error["message"].as_str().unwrap())
        .collect();
    assert_eq!(messages, expected, "{case}: {report:#}; {output:?}");
    assert_eq!(output.status.success(), expected.is_empty(), "{output:?}");
    let human = run_cli(&down, &["validate", "."]);
    assert_eq!(human.status.success(), expected.is_empty(), "{human:?}");
    assert_eq!(
        String::from_utf8_lossy(&human.stderr),
        std::fs::read_to_string(root.path().join("expected.stderr")).unwrap(),
        "{case}: main's exact human diagnostic",
    );
    assert!(!root.path().join("up/carina.state.json").exists());
    assert!(!down.join("carina.state.json").exists());
}

#[test]
fn inferred_exports_stay_unchecked_at_consumer_sites() {
    // Attributes, collection/struct arguments, interpolation, field
    // access, subscripts and for iterables all retain main's acceptance.
    check_errors("inferred_consumer_sites", &[]);
}

#[test]
fn inferred_enum_identifiers_stay_unchecked() {
    use carina_cli::{
        commands::validate::validate_diagnostics_with_factories, wiring::LoadedProviderFactory,
    };
    use carina_core::paths::ResolvedPath;

    // Reuse the existing test factory's ClaimKey enum without adding mock types.
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/inferred_upstream_export_types/inferred_enum_identifiers");
    for side in ["up", "down"] {
        let report = validate_diagnostics_with_factories(
            &ResolvedPath::new(fixture.join(side)).unwrap(),
            LoadedProviderFactory::for_test(enum_schema::factories()),
            Default::default(),
        );
        assert!(report.errors.is_empty(), "{side}: {}", report.json);
        assert_eq!(report.json["status"], "ok", "{side}: {}", report.json);
    }
}

#[test]
fn declared_function_parameter_remains_accepted() {
    check_errors("function_declared_string_to_string", &[]);
}

macro_rules! rejects {
    ($test:ident, $case:literal, $message:literal) => {
        #[test]
        fn $test() {
            check_errors($case, &[$message]);
        }
    };
}

rejects!(
    inferred_operator_keeps_main_unproven_type_error,
    "inferred_operator",
    "operator '+': left operand must be Int, got unproven type (binding `up` is not inferable in this context)"
);
rejects!(
    inferred_function_parameter_keeps_no_declared_type_error,
    "function_inferred_string_to_string",
    "function 'f': parameter 'x' is declared as String, but its argument comes from upstream export 'up.raw', which has no declared type, so validate cannot prove it fits. Pass a value known at validate, or declare the export's type."
);
rejects!(
    declared_int_to_string_keeps_main_error,
    "row01_declared_int_to_string",
    "Type mismatch: expected String, got Int (from up.x)"
);
rejects!(
    declared_string_to_int_keeps_main_error,
    "row31_declared_string_to_int",
    "Type mismatch: expected Int, got String (from up.x)"
);
rejects!(
    declared_scalar_field_keeps_main_wording,
    "declared_scalar_field",
    "upstream_state `up.x` is declared as `String` (a scalar), but `.foo` reads it as a struct; scalars have no fields"
);
rejects!(
    declared_module_argument_keeps_main_error,
    "module_declared_string_to_int",
    "module call 'child (anonymous call)': argument 'a': cannot assign String to 'a': expected Int, got String (from up.s)"
);
rejects!(
    module_interpolation_keeps_main_single_error,
    "module_interpolation_to_cidr",
    "module call 'child (anonymous call)': argument 'a' is declared as Ipv4Cidr, but its value has type String, so validate cannot prove it fits. Pass a value known at validate, or declare the argument as String and let the resource attribute that receives it check the value."
);
