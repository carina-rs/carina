//! Executed #4591 case table, including complete diagnostics and saved plan data.

#[path = "common/loop_dot_cases.rs"]
mod cases;

#[path = "common/reported_loop_selector_cases.rs"]
mod reported_selector_cases;

use std::path::Path;
use std::process::{Command, Output};

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(root)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .args(args)
        .output()
        .unwrap()
}

fn diagnostics(root: &Path) -> (bool, Vec<String>) {
    let (success, report) = validate_report(root);
    let errors = report["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| entry["message"].as_str().unwrap().to_owned())
        .collect();
    (success, errors)
}

fn validate_report(root: &Path) -> (bool, serde_json::Value) {
    let output = run(root, &["validate", ".", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)));
    (output.status.success(), report)
}

// Defaults, whole-group calls and already-rejected indexed bodies keep main's
// records. Other body selectors agree with subscripts or reject at the body.
fn assert_function_diagnostics(root: &Path, row: &cases::Row, position: &str) {
    if !cases::keeps_main_function_record(row, position) {
        let dot = observe_fn_body_validate(root);
        let label = format!("{}, {:?}, {position}, {}", row.id, row.kind, row.reader);
        if row.kind == cases::Kind::Indexed {
            let expected = if position.starts_with("unused") {
                Vec::new()
            } else {
                let source = std::fs::read_to_string(root.join("other.crn")).unwrap();
                let column = if position.starts_with("deferred") {
                    source.find('"').unwrap() + 1
                } else {
                    source.find(row.reader).unwrap() + 1
                };
                vec![cases::function_body::diagnostic(
                    cases::function_body::INDEXED,
                    "other.crn",
                    Some((1, column as u32)),
                )]
            };
            assert_eq!(dot, (expected.is_empty(), expected), "{label}");
        } else {
            cases::reader(
                root,
                position,
                &row.reader.replace("children.a", "children['a']"),
            );
            let bracket = observe_fn_body_validate(root);
            assert_eq!(dot, bracket, "{label}: body dot must match subscript");
        }
        return;
    }
    let expected = cases::main_function_record(row, position);
    let label = format!("{}, {:?}, {position}, {}", row.id, row.kind, row.reader);
    let output = run(root, &["validate", ".", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(
        output.status.code().map(i64::from),
        expected["status"].as_i64(),
        "{label}"
    );
    assert_eq!(
        report
            .get("errors")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
        expected["errors"],
        "{label}"
    );
}

fn plan(root: &Path) -> serde_json::Value {
    let output = run(root, &["plan", "--json", "--refresh=false", "."]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(plan.as_object_mut().unwrap().remove("timestamp").is_some());
    plan
}

#[test]
fn loop_dot_case_table() {
    run_case_table(|_| true);
}

#[test]
fn issue_4377_review3_loop_handles_and_module_exports() {
    run_case_table(|row| matches!(row.id, "2-4" | "2-9"));
}

#[test]
fn loop_dot_reported_selector_stops_expression_errors() {
    for module in [false, true] {
        assert_reported_selector_errors(reported_selector_cases::cases(), module);
    }
}

#[test]
fn loop_dot_reported_selector_after_another_failure_matches_current_diagnostics() {
    assert_reported_selector_errors([reported_selector_cases::input_i()], false);
    assert_reported_selector_errors([reported_selector_cases::input_i_cli_module()], true);
}

#[test]
fn loop_dot_reported_selector_stops_type_mismatch_in_same_attribute() {
    for case in [
        reported_selector_cases::Case {
            id: "selector-stops-type-mismatch",
            declaration: "let children = for (_, item) in ['a'] { mock.test.resource { name = item } }\n",
            attributes: "name = 'y' tags = { a = children.a.name, d = 1 }",
            errors: &["cannot apply access .a to list(mock.test.resource)"],
        },
        reported_selector_cases::Case {
            id: "fixed-selector-reveals-type-mismatch",
            declaration: "let children = for (_, item) in ['a'] { mock.test.resource { name = item } }\n",
            attributes: "name = 'y' tags = { a = children[0].name, d = 1 }",
            errors: &["expected String, got Int", "expected String, got Int"],
        },
    ] {
        for module in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path();
            let owner = reported_selector_cases::fixture(root, &case, module);
            cases::write(
                root,
                owner,
                &format!("mock.test.resource {{ {} }}\n", case.attributes),
            );
            assert!(run(root, &["init", "."]).status.success());
            let (success, errors) = diagnostics(root);
            assert!(!success, "{}, module={module}", case.id);
            assert_eq!(errors, case.errors, "{}, module={module}", case.id);
        }
    }
}

fn assert_reported_selector_errors(
    cases: impl IntoIterator<Item = reported_selector_cases::Case>,
    module: bool,
) {
    let mut failures = Vec::new();
    for case in cases {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        reported_selector_cases::fixture(root, &case, module);
        assert!(run(root, &["init", "."]).status.success());
        let (success, mut errors) = diagnostics(root);
        let mut expected = case.errors.to_vec();
        errors.sort();
        expected.sort();
        if success || errors != expected {
            failures.push(format!(
                "{}, module={module}: {errors:?}, expected exactly {expected:?}",
                case.id,
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn loop_dot_case_table_module_internal_rejections_are_reported_once() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let mut failures = Vec::new();
    for row in cases::rows()
        .into_iter()
        .filter(|row| matches!(row.id, "2-3" | "2-11" | "2-13"))
    {
        cases::module_fixture(root, &row);
        assert!(run(root, &["init", "."]).status.success());
        let cases::Outcome::Error(expected) = row.expected else {
            unreachable!("rejected selector row");
        };
        for &position in &cases::POSITIONS[..7] {
            let owner = cases::module_reader(root, position, row.reader);
            let source = std::fs::read_to_string(root.join(&owner)).unwrap();
            let column = source.find(row.reader).unwrap() + 1;
            let output = run(root, &["validate", ".", "--json"]);
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let expected = serde_json::json!([{
                "message": expected[0],
                "severity": "error",
                "code": null,
                "location": {
                    "file": owner,
                    "range": {
                        "start": { "line": 1, "column": column },
                        "end": { "line": 1, "column": column + row.reader.len() },
                    },
                },
            }]);
            if output.status.code() != Some(1) || report["errors"] != expected {
                failures.push(format!(
                    "{}, {:?}, module-internal {position}, {}: {}, expected exactly {expected}",
                    row.id, row.kind, row.reader, report["errors"]
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn loop_dot_case_table_export_rejection_rendering() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let mut failures = Vec::new();
    for row in cases::rows()
        .into_iter()
        .filter(|row| matches!(row.id, "2-3" | "2-10" | "2-11" | "2-12" | "2-13"))
    {
        cases::fixture(root, &row);
        let source = std::fs::read_to_string(root.join("main.crn")).unwrap();
        cases::write(
            root,
            "main.crn",
            &source
                .replace("k, v in", "_, v in")
                .replace("(i, v) in", "(_, v) in"),
        );
        assert!(run(root, &["init", "."]).status.success());
        let cases::Outcome::Error([error]) = row.expected else {
            unreachable!("one rejected selector");
        };
        cases::reader(root, "export plain", row.reader);
        let expected_message =
            format!("./exports.crn:1:11: export 'out': type annotation required: {error}");
        let output = run(root, &["validate", ".", "--json"]);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let expected = serde_json::json!([{
            "message": expected_message,
            "severity": "error",
            "code": null,
            "location": null,
        }]);
        if report["errors"] != expected {
            failures.push(format!(
                "{}, {:?}, {}: JSON {} != {expected}",
                row.id, row.kind, row.reader, report["errors"]
            ));
        }
        let output = run(root, &["validate", "."]);
        let expected_text = format!("Validating...\nError: {expected_message}\n");
        let actual_text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if actual_text != expected_text {
            failures.push(format!(
                "{}, {:?}, {}: text {actual_text:?} != {expected_text:?}",
                row.id, row.kind, row.reader
            ));
        }
    }
    // The established subscript rejection uses the same export inference path.
    let row = cases::rows()
        .into_iter()
        .find(|row| row.id == "2-11" && row.kind == cases::Kind::Map)
        .unwrap();
    cases::fixture(root, &row);
    let source = std::fs::read_to_string(root.join("main.crn")).unwrap();
    cases::write(root, "main.crn", &source.replace("k, v in", "_, v in"));
    cases::reader(root, "export plain", "children[0].name");
    let message = "./exports.crn:1:11: export 'out': type annotation required: cannot apply access [0] to keyed loop group";
    let output = run(root, &["validate", ".", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["errors"],
        serde_json::json!([{
            "message": message,
            "severity": "error",
            "code": null,
            "location": null,
        }])
    );
    let output = run(root, &["validate", "."]);
    assert_eq!(
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
        format!("Validating...\nError: {message}\n")
    );
    // Other rejected export rows already share their producer with bracket
    // spelling. Compare the complete terminal records to prevent a shape split.
    for row in cases::rows()
        .into_iter()
        .filter(|row| matches!(row.id, "2-2" | "2-4" | "2-15"))
    {
        cases::fixture(root, &row);
        let subscript = match row.id {
            "2-2" => "children['zzz'].name",
            "2-4" => "children['a']",
            "2-15" => "children['a'].b.name",
            _ => unreachable!(),
        };
        let mut rendered = Vec::new();
        for reader in [row.reader, subscript] {
            cases::reader(root, "export plain", reader);
            let output = run(root, &["validate", "."]);
            assert_eq!(output.status.code(), Some(1), "{row:?}, {reader}");
            rendered.push((output.stdout, output.stderr));
        }
        assert_eq!(rendered[0], rendered[1], "{row:?}");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn loop_dot_review_round3_bare_function_condition() {
    run_case_table(|row| row.id == "2-25");
}

#[test]
fn loop_dot_review_round3_whole_group_function() {
    run_case_table(|row| row.id == "2-24");
}

#[test]
fn loop_dot_review_round1_function_contexts() {
    run_case_table(|row| row.id == "2-19");
}

#[test]
fn loop_dot_function_body_selects_children_and_default_keeps_main_call_site_error() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    cases::write(root, "providers.crn", "provider mock {}\n");
    cases::write(
        root,
        "backend.crn",
        "backend local { path = 'carina.state.json' }\n",
    );
    let main: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/loop_dot_function_main.json")).unwrap();
    for (label, case) in main["direct_calls"].as_object().unwrap() {
        cases::write(root, "main.crn", case["source"].as_str().unwrap());
        if label.ends_with("default-false") {
            let expected = if label.starts_with("indexed") {
                vec![cases::function_body::diagnostic(
                    cases::function_body::INDEXED,
                    "main.crn",
                    Some((2, 21)),
                )]
            } else {
                Vec::new()
            };
            assert_eq!(
                observe_fn_body_validate(root),
                (expected.is_empty(), expected),
                "{label}"
            );
            continue;
        }
        let output = run(root, &["validate", "."]);
        assert_eq!(
            output.status.code().map(i64::from),
            case["status"].as_i64(),
            "{label}"
        );
        assert_eq!(
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
            case["text"].as_str().unwrap(),
            "{label}"
        );
        let output = run(root, &["validate", ".", "--json"]);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["errors"], case["errors"], "{label}");
    }
}

#[test]
fn loop_dot_review_round1_unrelated_cli_scope() {
    run_case_table(|row| matches!(row.id, "2-20" | "2-21"));
}

#[test]
fn loop_dot_review_round2_deferred_function_contexts() {
    run_case_table(|row| row.id == "2-22" || row.positions.contains(&"deferred function body"));
}

#[test]
fn loop_dot_review_round2_unrelated_export_failure() {
    run_case_table(|row| row.id == "2-23");
}

#[test]
fn loop_dot_review_round2_module_arguments() {
    run_case_table(|row| matches!(row.id, "2-2" | "2-17"));
}

#[test]
fn loop_dot_review_round2_non_loop_module_access_matches_main() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let row = cases::rows()
        .into_iter()
        .find(|row| row.id == "2-23")
        .unwrap();
    cases::fixture(root, &row);
    cases::write(
        root,
        "main.crn",
        "let child = use { source = './child' }\nlet m = child { value = 'x' }\n",
    );
    assert!(run(root, &["init", "."]).status.success());
    for (reader, expected) in [
        ("(m).x", vec![]),
        (
            "(m).missing",
            vec!["unknown attribute 'missing' on 'm' in reference m.missing"],
        ),
    ] {
        cases::write(
            root,
            "other.crn",
            &format!("let other = mock.test.resource {{ name = 'other' comment = {reader} }}\n"),
        );
        let (valid, errors) = diagnostics(root);
        assert_eq!(valid, expected.is_empty(), "{reader}");
        assert_eq!(errors, expected, "{reader}");
    }
}

fn run_case_table(include: impl Fn(&cases::Row) -> bool) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let rows = cases::rows();
    cases::fixture(root, &rows[0]);
    let init = run(root, &["init", "."]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let mut failures = Vec::new();
    for row in rows.into_iter().filter(include) {
        cases::fixture(root, &row);
        for &position in row.positions {
            cases::reader(root, position, row.reader);
            if matches!(row.expected, cases::Outcome::MainFunction) {
                assert_function_diagnostics(root, &row, position);
                continue;
            }
            let mut dot = diagnostics(root);
            let label = format!("{}, {:?}, {position}, {}", row.id, row.kind, row.reader);
            match row.expected {
                cases::Outcome::MainFunction => unreachable!("main records checked above"),
                cases::Outcome::Validates if !dot.0 => failures.push(format!("{label}: {dot:?}")),
                cases::Outcome::Validates => {}
                cases::Outcome::Error(expected) => {
                    let expected = expected.iter().map(|message| {
                        if cases::inferred_selector_export(&row, position) {
                            format!("./exports.crn:1:11: export 'out': type annotation required: {message}")
                        } else {
                            (*message).to_owned()
                        }
                    }).collect::<Vec<_>>();
                    if dot.0 || dot.1 != expected {
                        failures.push(format!("{label}: {dot:?}, expected {expected:?}"));
                    }
                }
                cases::Outcome::SurfaceErrors { cli, lsp } => {
                    assert_ne!(cli, lsp, "each surface preserves main's wording");
                    if dot.0 || dot.1 != cli {
                        failures.push(format!("{label}: {dot:?}, expected {cli:?}"));
                    }
                }
                cases::Outcome::SameAsSubscript(subscript) => {
                    cases::reader(root, position, subscript);
                    let mut bracket = diagnostics(root);
                    if row.id == "2-6a" {
                        for (observed, reader) in
                            [(&mut dot, row.reader), (&mut bracket, subscript)]
                        {
                            assert_eq!(
                                observed.1,
                                [format!(
                                    "deferred-for iterable `{reader}`: expected list iterable, got map"
                                )]
                            );
                            observed.1[0] = observed.1[0].replace(reader, "<reader>");
                        }
                    }
                    if dot != bracket || (!matches!(row.id, "2-4" | "2-6a") && !dot.0) {
                        failures.push(format!("{label}: dot {dot:?}, subscript {bracket:?}"));
                    } else if row.id == "2-6a" && dot.0 {
                        failures.push(format!("{label}: simple map iteration must be rejected"));
                    } else if dot.0 {
                        let bracket_plan = plan(root);
                        cases::reader(root, position, row.reader);
                        let dot_plan = plan(root);
                        if dot_plan != bracket_plan {
                            failures.push(format!("{label}: dot/subscript plans differ:\n{dot_plan:#}\n{bracket_plan:#}"));
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn loop_dot_underscore_remains_a_syntax_error() {
    let root = tempfile::tempdir().unwrap();
    for kind in [
        cases::Kind::Map,
        cases::Kind::ValueKeyed,
        cases::Kind::Indexed,
    ] {
        let row = cases::Row {
            id: "2-16",
            kind,
            key: "_k",
            reader: "children._k.name",
            positions: cases::POSITIONS,
            expected: cases::Outcome::Error(&[]),
        };
        cases::fixture(root.path(), &row);
        for &position in row.positions {
            cases::reader(root.path(), position, row.reader);
            let (valid, errors) = diagnostics(root.path());
            assert!(
                !valid && errors.iter().any(|error| error.contains("Syntax error")),
                "{kind:?}, {position}: {errors:?}"
            );
        }
    }
}

// #4599: every approved row has its own independently selectable test.
fn observe_fn_body_validate(root: &Path) -> (bool, Vec<cases::function_body::Diagnostic>) {
    let (success, report) = validate_report(root);
    let mut errors = report["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            let start = &entry["location"]["range"]["start"];
            cases::function_body::diagnostic(
                entry["message"].as_str().unwrap(),
                entry["location"]["file"].as_str().unwrap_or(""),
                start["line"]
                    .as_u64()
                    .map(|line| (line as u32, start["column"].as_u64().unwrap() as u32)),
            )
        })
        .collect::<Vec<_>>();
    errors.sort();
    (success, errors)
}

fn run_fn_body_dot_row(row: &str) {
    let mut failures = Vec::new();
    for case in cases::function_body::cases(row) {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        case.write(root, false);
        // Initialize providers before invalid expressions can preempt validate.
        for (name, _) in &case.files {
            cases::write(root, name, "");
        }
        let init = run(root, &["init", "."]);
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        case.write(root, false);
        let dot = observe_fn_body_validate(root);
        let mut expected = case.cli.clone();
        expected.sort();
        if dot != (expected.is_empty(), expected.clone()) {
            failures.push(format!(
                "{}: dot actual {dot:?}; expected {expected:?}",
                case.label
            ));
        }
        let dot_plan = (row == "3-4").then(|| plan(root));
        if case.equivalent.is_some() {
            case.write(root, true);
            let bracket = observe_fn_body_validate(root);
            // Missing-key subscripts currently have no CLI range. Dot rejection
            // must gain the body location; compare their exact message multisets.
            let messages = |errors: &[cases::function_body::Diagnostic]| {
                errors
                    .iter()
                    .map(|error| error.message.clone())
                    .collect::<Vec<_>>()
            };
            let bracket_matches = if row.starts_with("5-") {
                bracket.0 == expected.is_empty() && messages(&bracket.1) == messages(&expected)
            } else {
                bracket == (expected.is_empty(), expected.clone())
            };
            if !bracket_matches {
                failures.push(format!(
                    "{}: subscript actual {bracket:?}; expected {expected:?}",
                    case.label
                ));
            }
            if (dot.0, messages(&dot.1)) != (bracket.0, messages(&bracket.1)) {
                failures.push(format!(
                    "{}: dot {dot:?} != subscript {bracket:?}",
                    case.label
                ));
            }
            if let Some(dot_plan) = dot_plan {
                let bracket_plan = plan(root);
                let name = |plan: &serde_json::Value| {
                    plan["sorted_resources"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|resource| resource["binding"] == "r")
                        .expect("planned resource r")["attributes"]["name"]
                        .clone()
                };
                let dot_name = name(&dot_plan);
                let bracket_name = name(&bracket_plan);
                assert_eq!(dot_name, bracket_name, "{}: r.name", case.label);
                assert_eq!(bracket_name, serde_json::json!({ "String": "x" }));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn fn_body_dot_1_1_called_keyed_children() {
    run_fn_body_dot_row("1-1");
}

#[test]
fn fn_body_dot_1_2_sibling_loop() {
    run_fn_body_dot_row("1-2");
}

#[test]
fn fn_body_dot_1_3_loop_after_caller() {
    run_fn_body_dot_row("1-3");
}

#[test]
fn fn_body_dot_1_4_deferred_argument() {
    run_fn_body_dot_row("1-4");
}

#[test]
fn fn_body_dot_1_5_sibling_deferred_provenance() {
    run_fn_body_dot_row("1-5");
}

#[test]
fn fn_body_dot_1_6_uncalled() {
    run_fn_body_dot_row("1-6");
}

#[test]
fn fn_body_dot_1_7_tag_subscript() {
    run_fn_body_dot_row("1-7");
}

#[test]
fn fn_body_dot_1_8_attribute_named_key() {
    run_fn_body_dot_row("1-8");
}

#[test]
fn fn_body_dot_1_9_bare_child_provenance() {
    run_fn_body_dot_row("1-9");
}

#[test]
fn fn_body_dot_1_10_whole_group_keeps_main() {
    run_fn_body_dot_row("1-10");
}

#[test]
fn fn_body_dot_2_1_called_default_keeps_main() {
    run_fn_body_dot_row("2-1");
}

#[test]
fn fn_body_dot_2_2_uncalled_default_keeps_main() {
    run_fn_body_dot_row("2-2");
}

#[test]
fn fn_body_dot_3_1_parameter_shadows_loop() {
    run_fn_body_dot_row("3-1");
}

#[test]
fn fn_body_dot_3_2_local_shadows_loop() {
    run_fn_body_dot_row("3-2");
}

#[test]
fn fn_body_dot_3_3_parameter_default_keeps_main() {
    run_fn_body_dot_row("3-3");
}

#[test]
fn fn_body_dot_3_4_local_initializer_reads_outer_loop() {
    run_fn_body_dot_row("3-4");
}

#[test]
fn fn_body_dot_3_5_alias_keeps_main() {
    run_fn_body_dot_row("3-5");
}

#[test]
fn fn_body_dot_4_1_module_scope() {
    run_fn_body_dot_row("4-1");
}

#[test]
fn fn_body_dot_4_2_root_loop_is_not_visible() {
    run_fn_body_dot_row("4-2");
}

#[test]
fn fn_body_dot_5_1_called_rejections() {
    run_fn_body_dot_row("5-1");
}

#[test]
fn fn_body_dot_5_1_deferred_template_rejections() {
    run_fn_body_dot_row("5-1-deferred-template");
}

#[test]
fn fn_body_dot_5_1_sibling_call_rejections() {
    run_fn_body_dot_row("5-1-sibling-call");
}

#[test]
fn fn_body_dot_5_1_module_dotted_key_suggestions() {
    run_fn_body_dot_row("5-1-dotted-key-module");
}

#[test]
fn fn_body_dot_5_2_module_rejections() {
    run_fn_body_dot_row("5-2");
}

#[test]
fn fn_body_dot_5_3_uncalled_rejections() {
    run_fn_body_dot_row("5-3");
}

// Row 5-4 asserts the measured CLI status and full error ranges for each shape.
fn observe_fn_body_dot_5_4_cli(name: &str) -> (i32, Vec<serde_json::Value>) {
    let case = cases::function_body::deferred_call_case(name);
    observe_deferred_call_cli(name, &case)
}

fn observe_deferred_call_cli(
    name: &str,
    case: &cases::function_body::DeferredCallCase,
) -> (i32, Vec<serde_json::Value>) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    case.write(root);
    for file in case.files.keys() {
        cases::write(root, file, "");
    }
    let init = run(root, &["init", "."]);
    assert!(init.status.success(), "{name}: {init:?}");
    case.write(root);
    let output = run(root, &["validate", ".", "--json"]);
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{name}: {output:?}"));
    let actual = (
        output.status.code().unwrap(),
        report["errors"].as_array().cloned().unwrap_or_default(),
    );
    assert_eq!(actual.0, case.cli_status, "{name}: {report:#}");
    assert_eq!(actual.1, case.cli_errors, "{name}: {report:#}");
    if let Some(expected) = &case.plan_text {
        let output = run(root, &["plan", "."]);
        assert!(output.status.success(), "{name}: {output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let (_, body) = text.split_once("Execution Plan:\n").expect("plan body");
        assert_eq!(body, expected, "{name}: plan values");
    }
    actual
}

fn observe_fn_body_dot_5_5_cli(name: &str) {
    observe_deferred_call_cli(name, &cases::function_body::deferred_template_case(name));
}

#[tokio::test]
async fn fn_body_dot_5_5_mock_apply_replans_cleanly() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let case = cases::function_body::deferred_template_case("mock_apply");
    case.write(root);
    let runtime = carina_cli::test_support::TestCommandRuntime::with_mock(
        carina_provider_mock::MockBehavior::default(),
        carina_provider_mock::MockScope::memory(),
    );
    carina_cli::commands::init::run_init(&runtime, root, false, false, false, false)
        .await
        .unwrap();
    carina_cli::commands::apply::run_apply_with_factories_for_test(&runtime, root, Vec::new())
        .await
        .unwrap();

    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("carina.state.json")).unwrap()).unwrap();
    let names = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|resource| {
            (
                resource["binding"].as_str().unwrap(),
                resource["current"]["attributes"]["name"].as_str().unwrap(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        names,
        std::collections::BTreeMap::from([
            ("source", "source"),
            ("rs[0]", "p-stickiness.type"),
            ("rs[1]", "p-load_balancing.algorithm.type"),
        ])
    );
    assert!(
        !carina_cli::test_support::run_refreshing_plan_with_factories(&runtime, root, Vec::new())
            .await
            .unwrap(),
        "the expanded function-call names must converge after apply"
    );
}

fn compare_fn_body_dot_5_4_cli(layout: &str, iterable: &str) {
    let mut dot = observe_fn_body_dot_5_4_cli(&format!("dot_{layout}_{iterable}"));
    let mut subscript = observe_fn_body_dot_5_4_cli(&format!("subscript_{layout}_{iterable}"));
    // Full ranges were checked above. Only their spelling-dependent ends differ;
    // empty loops have identical complete error results.
    for (_, errors) in [&mut dot, &mut subscript] {
        for error in errors {
            error["location"]["range"]
                .as_object_mut()
                .unwrap()
                .remove("end");
        }
    }
    assert_eq!(dot, subscript, "{layout}, {iterable}");
}

#[test]
fn fn_body_dot_5_4_dot_single_unknown() {
    observe_fn_body_dot_5_4_cli("dot_single_unknown");
}

#[test]
fn fn_body_dot_5_4_dot_single_empty() {
    observe_fn_body_dot_5_4_cli("dot_single_empty");
}

#[test]
fn fn_body_dot_5_4_dot_separate_unknown() {
    observe_fn_body_dot_5_4_cli("dot_separate_unknown");
}

#[test]
fn fn_body_dot_5_4_dot_separate_empty() {
    observe_fn_body_dot_5_4_cli("dot_separate_empty");
}

#[test]
fn fn_body_dot_5_4_subscript_single_unknown() {
    observe_fn_body_dot_5_4_cli("subscript_single_unknown");
}

#[test]
fn fn_body_dot_5_4_subscript_single_empty() {
    observe_fn_body_dot_5_4_cli("subscript_single_empty");
}

#[test]
fn fn_body_dot_5_4_subscript_separate_unknown() {
    observe_fn_body_dot_5_4_cli("subscript_separate_unknown");
}

#[test]
fn fn_body_dot_5_4_subscript_separate_empty() {
    observe_fn_body_dot_5_4_cli("subscript_separate_empty");
}

#[test]
fn fn_body_dot_5_4_indexed_a_single_unknown() {
    observe_fn_body_dot_5_4_cli("indexed_a_single_unknown");
}

#[test]
fn fn_body_dot_5_4_indexed_a_separate_unknown() {
    observe_fn_body_dot_5_4_cli("indexed_a_separate_unknown");
}

#[test]
fn fn_body_dot_5_4_map_zero_single_unknown() {
    observe_fn_body_dot_5_4_cli("map_zero_single_unknown");
}

#[test]
fn fn_body_dot_5_4_map_zero_separate_unknown() {
    observe_fn_body_dot_5_4_cli("map_zero_separate_unknown");
}

#[test]
fn fn_body_dot_5_4_map_3rd_single_unknown() {
    observe_fn_body_dot_5_4_cli("map_3rd_single_unknown");
}

#[test]
fn fn_body_dot_5_4_map_3rd_separate_unknown() {
    observe_fn_body_dot_5_4_cli("map_3rd_separate_unknown");
}

#[test]
fn fn_body_dot_5_4_dot_and_subscript_single_unknown() {
    compare_fn_body_dot_5_4_cli("single", "unknown");
}

#[test]
fn fn_body_dot_5_4_dot_and_subscript_single_empty() {
    compare_fn_body_dot_5_4_cli("single", "empty");
}

#[test]
fn fn_body_dot_5_4_dot_and_subscript_separate_unknown() {
    compare_fn_body_dot_5_4_cli("separate", "unknown");
}

#[test]
fn fn_body_dot_5_4_dot_and_subscript_separate_empty() {
    compare_fn_body_dot_5_4_cli("separate", "empty");
}

#[test]
fn fn_body_dot_5_5_noarg_single() {
    observe_fn_body_dot_5_5_cli("noarg_single");
}

#[test]
fn fn_body_dot_5_5_noarg_separate() {
    observe_fn_body_dot_5_5_cli("noarg_separate");
}

#[test]
fn fn_body_dot_5_5_constant_arg_single() {
    observe_fn_body_dot_5_5_cli("constant_arg_single");
}

#[test]
fn fn_body_dot_5_5_constant_arg_separate() {
    observe_fn_body_dot_5_5_cli("constant_arg_separate");
}

#[test]
fn fn_body_dot_5_5_loop_value_single() {
    observe_fn_body_dot_5_5_cli("loop_value_single");
}

#[test]
fn fn_body_dot_5_5_loop_value_separate() {
    observe_fn_body_dot_5_5_cli("loop_value_separate");
}

#[test]
fn fn_body_dot_5_5_loop_field_indexed_single() {
    observe_fn_body_dot_5_5_cli("loop_field_indexed_single");
}

#[test]
fn fn_body_dot_5_5_loop_field_indexed_separate() {
    observe_fn_body_dot_5_5_cli("loop_field_indexed_separate");
}

#[test]
fn fn_body_dot_5_5_loop_field_value_single() {
    observe_fn_body_dot_5_5_cli("loop_field_value_single");
}

#[test]
fn fn_body_dot_5_5_loop_field_value_separate() {
    observe_fn_body_dot_5_5_cli("loop_field_value_separate");
}

#[test]
fn fn_body_dot_5_5_body_let_single() {
    observe_fn_body_dot_5_5_cli("body_let_single");
}

#[test]
fn fn_body_dot_5_5_body_let_separate() {
    observe_fn_body_dot_5_5_cli("body_let_separate");
}

#[test]
fn fn_body_dot_5_5_body_resource_single() {
    observe_fn_body_dot_5_5_cli("body_resource_single");
}

#[test]
fn fn_body_dot_5_5_body_resource_separate() {
    observe_fn_body_dot_5_5_cli("body_resource_separate");
}

#[test]
fn fn_body_dot_5_5_two_constant_attrs_single() {
    observe_fn_body_dot_5_5_cli("two_constant_attrs_single");
}

#[test]
fn fn_body_dot_5_5_two_constant_attrs_separate() {
    observe_fn_body_dot_5_5_cli("two_constant_attrs_separate");
}

#[test]
fn fn_body_dot_5_5_two_value_attrs_single() {
    observe_fn_body_dot_5_5_cli("two_value_attrs_single");
}

#[test]
fn fn_body_dot_5_5_two_value_attrs_separate() {
    observe_fn_body_dot_5_5_cli("two_value_attrs_separate");
}

#[test]
fn fn_body_dot_5_5_nested_block_alias_single() {
    observe_fn_body_dot_5_5_cli("nested_block_alias_single");
}

#[test]
fn fn_body_dot_5_5_nested_block_alias_separate() {
    observe_fn_body_dot_5_5_cli("nested_block_alias_separate");
}

#[test]
fn fn_body_dot_5_5_server_added_list_single() {
    observe_fn_body_dot_5_5_cli("server_added_list_single");
}

#[test]
fn fn_body_dot_5_5_server_added_list_separate() {
    observe_fn_body_dot_5_5_cli("server_added_list_separate");
}

#[test]
fn fn_body_dot_5_5_interpolation_single() {
    observe_fn_body_dot_5_5_cli("interpolation_single");
}

#[test]
fn fn_body_dot_5_5_interpolation_separate() {
    observe_fn_body_dot_5_5_cli("interpolation_separate");
}

#[test]
fn fn_body_dot_5_5_pipe_single() {
    observe_fn_body_dot_5_5_cli("pipe_single");
}

#[test]
fn fn_body_dot_5_5_pipe_separate() {
    observe_fn_body_dot_5_5_cli("pipe_separate");
}

#[test]
fn fn_body_dot_5_5_promise_outside() {
    observe_fn_body_dot_5_5_cli("promise_outside");
}

#[test]
fn fn_body_dot_5_5_promise_inside() {
    observe_fn_body_dot_5_5_cli("promise_inside");
}

#[test]
fn fn_body_dot_6_saved_plan_format_and_unrelated_errors_keep_main() {
    run_case_table(|row| matches!(row.id, "2-20" | "2-21" | "2-23" | "2-25"));
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    // Saving is local and uses the established subscript so this compatibility
    // guard is green independently of the new function-body spelling.
    cases::function_body::cases("1-1")[0].write(root, true);
    assert!(run(root, &["init", "."]).status.success());
    let output = run(
        root,
        &["plan", "--refresh=false", "--out", "plan.json", "."],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("plan.json")).unwrap()).unwrap();
    assert_eq!(plan["version"], 47);
}
