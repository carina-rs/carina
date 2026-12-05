//! #4377 round 3: exact CLI output captured from main (0baeca25e).
use std::process::Command;

fn assert_main_parity(name: &str) {
    let cases: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/issue_4377_review3/main-output.json")).unwrap();
    let case = &cases[name];
    let fixture = tempfile::tempdir().unwrap();
    for (filename, source) in case["files"].as_object().unwrap() {
        let path = fixture.path().join(filename);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source.as_str().unwrap()).unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    command
        .args(["validate", "."])
        .current_dir(fixture.path())
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("AWS") {
            command.env_remove(key);
        }
    }
    let output = command.output().unwrap();
    // Only substitute the temporary root; retain every diagnostic byte and path.
    let normalize = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes).replace(fixture.path().to_str().unwrap(), "<fixture>")
    };
    let actual = serde_json::json!({
        "exit": output.status.code(), "stdout": normalize(&output.stdout),
        "stderr": normalize(&output.stderr),
    });
    assert_eq!(actual, case["expected"], "main output parity: {name}");
}

macro_rules! main_parity {
    ($($test:ident: $case:literal),+ $(,)?) => { $(
        #[test] fn $test() { assert_main_parity($case); }
    )+ };
}

main_parity! {
    issue_4377_review3_main_parity_local_values_type_error: "local_values_type_error",
    issue_4377_review3_main_parity_local_length_type_error: "local_length_type_error",
    issue_4377_review3_main_parity_local_list_type_error: "local_list_type_error",
    issue_4377_review3_main_parity_local_map_type_error: "local_map_type_error",

    issue_4377_review3_main_parity_known_selector_mixed_map: "local_known_selector_mixed_map",
    issue_4377_review3_main_parity_known_selector_mixed_map_module: "local_known_selector_mixed_map_module",
    issue_4377_review3_main_parity_empty_coalesce: "empty_coalesce",
    issue_4377_review3_main_parity_empty_concat: "empty_concat",
    issue_4377_review3_main_parity_empty_for: "empty_for",
    issue_4377_review3_main_parity_empty_join: "empty_join",
    issue_4377_review3_main_parity_empty_list: "empty_list",
    issue_4377_review3_main_parity_empty_map: "empty_map",
    issue_4377_review3_main_parity_fixture_anonymous_loop_deferred_map: "fixture_anonymous_loop_deferred_map",
    issue_4377_review3_main_parity_fixture_upstream_state_map_dot_notation: "fixture_upstream_state_map_dot_notation",
    issue_4377_review3_main_parity_fixture_upstream_state_map_subscript: "fixture_upstream_state_map_subscript",
    issue_4377_review3_main_parity_function_identity_declared: "function_identity_declared",
    issue_4377_review3_main_parity_function_identity_inferred: "function_identity_inferred",
    issue_4377_review3_main_parity_function_interpolation: "function_interpolation",
    issue_4377_review3_main_parity_function_join: "function_join",
    issue_4377_review3_main_parity_function_list: "function_list",
    issue_4377_review3_main_parity_function_map: "function_map",
    issue_4377_review3_main_parity_function_pipeline: "function_pipeline",
    issue_4377_review3_main_parity_function_tags: "function_tags",
    issue_4377_review3_main_parity_function_typed_argument: "function_typed_argument",
    issue_4377_review3_main_parity_function_upper: "function_upper",
    issue_4377_review3_main_parity_indeterminate_map: "indeterminate_map",
    issue_4377_review3_main_parity_local_export_unknown: "local_export_unknown",
    issue_4377_review3_main_parity_local_field: "local_field",
    issue_4377_review3_main_parity_local_five_unknown: "local_five_unknown",
    issue_4377_review3_main_parity_local_for: "local_for",
    issue_4377_review3_main_parity_local_index: "local_index",
    issue_4377_review3_main_parity_local_int_field: "local_int_field",
    issue_4377_review3_main_parity_local_let: "local_let",
    issue_4377_review3_main_parity_local_list: "local_list",
    issue_4377_review3_main_parity_local_map: "local_map",
    issue_4377_review3_main_parity_local_module_argument: "local_module_argument",
    issue_4377_review3_main_parity_local_module_attribute: "local_module_attribute",
    issue_4377_review3_main_parity_local_module_body: "local_module_body",
    issue_4377_review3_main_parity_local_module_literal_argument_access: "local_module_literal_argument_access",
    issue_4377_review3_main_parity_local_module_map: "local_module_map",
    issue_4377_review3_main_parity_local_module_upstream_argument_access: "local_module_upstream_argument_access",
    issue_4377_review3_main_parity_local_read_field: "local_read_field",
    issue_4377_review3_main_parity_local_read_unknown: "local_read_unknown",
    issue_4377_review3_main_parity_local_secret: "local_secret",
    issue_4377_review3_main_parity_local_two_anonymous_unknown_export: "local_two_anonymous_unknown_export",
    issue_4377_review3_main_parity_local_two_unknown: "local_two_unknown",
    issue_4377_review3_main_parity_local_multiple_nested: "local_multiple_nested",
    issue_4377_review3_main_parity_local_unknown: "local_unknown",
    issue_4377_review3_main_parity_local_unused_let: "local_unused_let",
    issue_4377_review3_main_parity_local_upper: "local_upper",
    issue_4377_review3_main_parity_map_pipeline: "map_pipeline",
    issue_4377_review3_main_parity_map_selector: "map_selector",
    issue_4377_review3_main_parity_provider_secret_export: "provider_secret_export",
    issue_4377_review3_main_parity_provider_secret_subscript: "provider_secret_subscript",
    issue_4377_review3_main_parity_provider_unknown: "provider_unknown",
}
