//! carina#4377: consumer checks for inferred, consumer-nameable scalar exports.

use std::path::Path;
use std::process::{Command, Output};

#[path = "support/lossy_upstream_export_schema.rs"]
mod lossy_schema;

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
    // nextest's carina-user-dirs setup supplies an isolated HOME. The mock
    // provider and both local backends stay inside this copied fixture.
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(directory)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "warn")
        .env_remove("CLICOLOR_FORCE")
        .args(arguments)
        .output()
        .expect("run carina")
}

fn fixture(case: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    copy_fixture(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/inferred_upstream_export_types")
            .join(case),
        root.path(),
    );
    root
}

fn check_errors(case: &str, expected: &[&str]) {
    let root = fixture(case);
    let down = root.path().join("down");
    let output = run_cli(&down, &["validate", ".", "--json"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{case}: {error}; {output:?}"));
    let messages: Vec<_> = report["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|error| error["message"].as_str().unwrap())
        .collect();
    assert_eq!(messages, expected, "{case}: {report:#}; stderr: {stderr}");
    assert_eq!(output.status.success(), expected.is_empty(), "{output:?}");

    let human = run_cli(&down, &["validate", "."]);
    assert_eq!(human.status.success(), expected.is_empty(), "{human:?}");
    assert_eq!(
        String::from_utf8_lossy(&human.stderr),
        std::fs::read_to_string(root.path().join("expected.stderr")).unwrap(),
        "{case}: exact human diagnostic",
    );
    assert!(!root.path().join("up/carina.state.json").exists());
    assert!(!down.join("carina.state.json").exists());
}

#[test]
fn inferred_scalar_field_uses_inferred_wording() {
    check_errors(
        "row20_scalar_field",
        &[
            "upstream_state `up.x` is inferred as `mock.keys.Key.Reference` (a scalar), but `.foo` reads it as a struct; scalars have no fields",
        ],
    );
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
    row01_int_to_string,
    "row01_int_to_string",
    "Type mismatch: expected String, got Int (from up.x)"
);
rejects!(
    row02_string_to_int,
    "row02_string_to_int",
    "Type mismatch: expected Int, got String (from up.x)"
);
rejects!(
    row12_int_attribute_to_string,
    "row12_int_attribute_to_string",
    "Type mismatch: expected String, got Int (from up.x)"
);
rejects!(
    row17_identity_to_int,
    "row17_identity_to_int",
    "Type mismatch: expected Int, got mock.keys.Key.Reference (from up.x)"
);
rejects!(
    row23_join_to_int,
    "row23_join_to_int",
    "Type mismatch: expected Int, got String (from up.x)"
);
rejects!(
    row23_length_to_string,
    "row23_length_to_string",
    "Type mismatch: expected String, got Int (from up.x)"
);
rejects!(
    row24_coalesced_attribute_to_int,
    "row24_coalesced_attribute_to_int",
    "Type mismatch: expected Int, got String (from up.x)"
);
rejects!(
    row27_populated_attribute_to_int,
    "row27_populated_attribute_to_int",
    "Type mismatch: expected Int, got String (from up.x)"
);
rejects!(
    row28_unapplied_int_to_string,
    "row28_unapplied_int_to_string",
    "Type mismatch: expected String, got Int (from up.x)"
);
rejects!(
    row31_declared_string_to_int,
    "row31_declared_string_to_int",
    "Type mismatch: expected Int, got String (from up.x)"
);
rejects!(
    module_inferred_string_to_int,
    "module_inferred_string_to_int",
    "module call 'child (anonymous call)': argument 'a': cannot assign String to 'a': expected Int, got String (from up.s)"
);
rejects!(
    module_interpolation_to_cidr,
    "module_interpolation_to_cidr",
    "module call 'child (anonymous call)': argument 'a' is declared as Ipv4Cidr, but its value has type String, so validate cannot prove it fits. Pass a value known at validate, or declare the argument as String and let the resource attribute that receives it check the value."
);

// Scalar inference and declared shapes retain their diagnostic text.
rejects!(
    inferred_scalar_for_iterable,
    "inferred_scalar_for_iterable",
    "upstream_state `up.x` is inferred as `String` but `for-expression `for v in up.x`` requires a list iterable"
);
rejects!(
    declared_scalar_field,
    "declared_scalar_field",
    "upstream_state `up.x` is declared as `String` (a scalar), but `.foo` reads it as a struct; scalars have no fields"
);
rejects!(
    declared_list_field,
    "declared_list_field",
    "upstream_state `up.x` is declared as `list(String)` but `.foo` reads it as a struct; iterate the list with `for x in up.x` to access elements"
);
rejects!(
    declared_list_string_subscript,
    "declared_list_string_subscript",
    "upstream_state `up.x` is declared as `list(String)`; `up.x['a']` does not fit; integer subscript `[i]` reads list elements"
);
rejects!(
    declared_scalar_for_iterable,
    "declared_scalar_for_iterable",
    "upstream_state `up.x` is declared as `String` but `for-expression `for v in up.x`` requires a list iterable"
);

macro_rules! accepts {
    ($test:ident) => {
        #[test]
        fn $test() {
            check_errors(stringify!($test), &[]);
        }
    };
}

accepts!(row06_list_to_string);
accepts!(row08_map_to_list);
accepts!(row09_map_field_to_int);
accepts!(list_element_to_int);
accepts!(inferred_list_field);
accepts!(inferred_list_string_subscript);
accepts!(inferred_struct_field);
accepts!(row03_string_to_string);
accepts!(row05_list_to_list);
accepts!(row07_map_to_map);
accepts!(row11_string_attribute_to_string);
// The mock has one reference identity; rows 14/16 use that existing type.
accepts!(row14_identity_to_identity);
accepts!(row16_identity_to_string_tag);
accepts!(row21_reexport_unchecked);

// The mock reference identity accepts a plain String as authoring input.
accepts!(mock_string_to_reference);

#[test]
fn inferred_string_satisfies_function_parameter() {
    check_errors("function_inferred_string_to_string", &[]);
}

#[test]
fn inferred_string_refined_function_parameter_matches_declared() {
    let reports: Vec<_> = [
        "function_inferred_string_to_cidr",
        "function_declared_string_to_cidr",
    ]
    .map(|case| {
        let root = fixture(case);
        let output = run_cli(&root.path().join("down"), &["validate", ".", "--json"]);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        println!("{case}: {report:#}");
        (output.status.code(), report)
    })
    .into_iter()
    .collect();
    // Preserve the declared path's existing acceptance (carina#4594).
    assert_eq!(reports[1].0, Some(0), "{reports:#?}");
    assert_eq!(reports[0].0, Some(0), "{reports:#?}");
    assert_eq!(reports[0].1["status"], "ok", "{reports:#?}");
    assert!(
        reports[0].1["errors"].as_array().is_none_or(Vec::is_empty),
        "{reports:#?}"
    );
    assert_eq!(reports[0].0, reports[1].0, "{reports:#?}");
    let messages = |report: &serde_json::Value| {
        report["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|error| error["message"].as_str().unwrap().replace("up.s", "up.raw"))
            .collect::<Vec<_>>()
    };
    assert_eq!(messages(&reports[0].1), messages(&reports[1].1));
}

fn check_lossy_export_acceptance(case: &str) {
    use carina_cli::commands::validate::validate_diagnostics_with_factories;
    use carina_cli::wiring::LoadedProviderFactory;
    use carina_core::paths::ResolvedPath;

    let directory = fixture(case);
    for side in ["up", "down"] {
        let report = validate_diagnostics_with_factories(
            &ResolvedPath::new(directory.path().join(side)).unwrap(),
            LoadedProviderFactory::for_test(vec![Box::new(lossy_schema::LossyExportFactory)]),
            Default::default(),
        );
        assert_eq!(
            report.json["status"], "ok",
            "{case}/{side}: {}",
            report.json
        );
        assert!(report.errors.is_empty(), "{case}/{side}: {}", report.json);
    }
    // The sibling exact attribute must still be checked. This also proves the
    // injected schema was loaded in both the upstream and consumer directories.
    let source = directory.path().join("down/main.crn");
    let mut text = std::fs::read_to_string(&source).unwrap();
    text.push_str("let scalar_control = mock.LossySource { exact_string = up.count }\n");
    std::fs::write(&source, text).unwrap();
    let control = validate_diagnostics_with_factories(
        &ResolvedPath::new(directory.path().join("down")).unwrap(),
        LoadedProviderFactory::for_test(vec![Box::new(lossy_schema::LossyExportFactory)]),
        Default::default(),
    );
    let messages: Vec<_> = control.json["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["message"].as_str().unwrap())
        .collect();
    assert_eq!(
        messages,
        ["Type mismatch: expected String, got Int (from up.count)"],
        "{case}: {}",
        control.json
    );
}

#[test]
fn lossy_union_struct_export_stays_unchecked_at_consumer() {
    check_lossy_export_acceptance("lossy_union_struct_field");
}

#[test]
fn lossy_union_int_export_stays_unchecked_at_consumer() {
    check_lossy_export_acceptance("lossy_union_int_field");
}

#[test]
fn lossy_closed_enum_export_stays_unchecked_at_consumer() {
    check_lossy_export_acceptance("lossy_closed_enum");
}

#[test]
fn map_literal_to_struct_attribute() {
    check_collection_acceptance("map_literal_to_struct_attribute");
}

#[test]
fn list_of_maps_to_struct_attribute() {
    check_collection_acceptance("list_of_maps_to_struct_attribute");
}

#[test]
fn map_literal_to_struct_module_argument() {
    check_collection_acceptance("map_literal_to_struct_module_argument");
}

fn check_collection_acceptance(case: &str) {
    check_errors(case, &[]);
    let root = fixture(case);
    for (side, arguments) in [
        ("up", vec!["init", "."]),
        ("up", vec!["apply", "--auto-approve", "."]),
        ("down", vec!["init", "."]),
        ("down", vec!["plan", "."]),
        ("down", vec!["apply", "--auto-approve", "."]),
    ] {
        let output = run_cli(&root.path().join(side), &arguments);
        assert!(
            output.status.success(),
            "{case}/{side} {arguments:?}: {output:?}"
        );
    }
}

#[test]
fn lossy_enum_identifier_stays_unchecked_at_consumer() {
    check_lossy_export_acceptance("lossy_enum_identifier");
}

#[test]
fn lossy_enum_identifier_via_let_stays_unchecked_at_consumer() {
    check_lossy_export_acceptance("lossy_enum_identifier_via_let");
}

#[test]
fn lossy_string_backed_enum_identifier_stays_unchecked_at_consumer() {
    check_lossy_export_acceptance("lossy_string_backed_enum_identifier");
}
