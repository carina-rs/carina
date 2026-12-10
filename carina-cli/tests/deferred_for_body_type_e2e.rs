//! Static admission of deferred resource bodies (carina#4428).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[path = "support/conversion_factory.rs"]
mod identity_schema;

const INT_EXPORT: &str = "exports { names: list(Int) = [7] }\n";

fn run(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .env("CARINA_MOCK_STATE_FILE", project.join("mock-state.json"))
        .env("CARINA_MOCK_OP_LOG", project.join("operations.log"))
        .args(args)
        .output()
        .expect("run carina")
}

fn output_text(output: &Output) -> String {
    format!(
        "exit: {}\nstdout:\n{}stderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn run_success(project: &Path, args: &[&str]) {
    let output = run(project, args);
    assert!(
        output.status.success(),
        "carina {args:?} in {}:\n{}",
        project.display(),
        output_text(&output),
    );
}

struct Fixture {
    _root: tempfile::TempDir,
    down: PathBuf,
}

impl Fixture {
    fn new(exports: &str, assignment: &str) -> Self {
        Self::for_resource(exports, "mock.example.consumer", assignment)
    }

    fn for_resource(exports: &str, resource_type: &str, assignment: &str) -> Self {
        Self::for_source(
            exports,
            &format!(
                "\nlet c = for (_, n) in up.names {{\n  {resource_type} {{\n    {assignment}\n  }}\n}}\n",
            ),
        )
    }

    fn for_source(exports: &str, source: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let up = root.path().join("up");
        let down = root.path().join("down");
        for project in [&up, &down] {
            fs::create_dir(project).expect("create project directory");
            fs::write(project.join("providers.crn"), "provider mock {}\n")
                .expect("write provider configuration");
            fs::write(
                project.join("backend.crn"),
                "backend local { path = 'carina.state.json' }\n",
            )
            .expect("write backend configuration");
        }
        fs::write(up.join("main.crn"), exports).expect("write upstream configuration");
        fs::write(
            down.join("upstream.crn"),
            "let up = upstream_state { source = '../up' }\n",
        )
        .expect("write sibling upstream declaration");
        fs::write(down.join("main.crn"), source).expect("write downstream loop");
        run_success(&up, &["init"]);
        run_success(&down, &["init"]);
        run_success(&up, &["apply", "--auto-approve"]);
        Self { _root: root, down }
    }

    fn observe(&self, args: &[&str]) -> Output {
        let output = run(&self.down, args);
        eprintln!("carina {args:?}:\n{}", output_text(&output));
        output
    }

    fn assert_no_provider_calls(&self) {
        let log = match fs::read_to_string(self.down.join("operations.log")) {
            Ok(log) => log,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => panic!("read provider operation log: {error}"),
        };
        assert!(
            log.is_empty(),
            "the static body mismatch must precede provider operations:\n{log}",
        );
    }
}

fn assert_mismatch(output: &Output, slot: &str) {
    let text = output_text(output);
    assert!(
        !output.status.success(),
        "missing static rejection:\n{text}"
    );
    for expected in [slot, "expected String, got Int"] {
        assert!(text.contains(expected), "missing {expected:?}:\n{text}");
    }
    assert_eq!(
        text.matches("expected String, got Int").count(),
        1,
        "each slot has exactly one diagnostic owner:\n{text}"
    );
    assert!(
        !text.contains("resolved value constraint failed"),
        "the loop body must fail statically, before expansion into c[0]:\n{text}",
    );
}

fn assert_body_location(output: &Output) {
    let text = output_text(output);
    assert!(
        text.contains("main.crn:4") || text.contains("main.crn at line 4"),
        "the diagnostic must locate `plain = n` in the loop body:\n{text}",
    );
}

fn round5_collection_cases() -> Vec<(String, String)> {
    let mut cases = Vec::new();
    for export in ["s", "names"] {
        for (assignment, message) in [
            ("plain = [n]", "expected String, got collection"),
            ("plain = { a = n }", "expected String, got collection"),
            ("nested = [n]", "expected map(String), got collection"),
            ("list = { a = n }", "expected list(String), got collection"),
        ] {
            cases.push((
                format!("let c = for (_, n) in up.{export} {{ mock.example.consumer {{ {assignment} }} }}\n"),
                message.to_string(),
            ));
        }
    }
    cases.push((
        "let c = for (_, n) in up.names { mock.example.consumer { list = [['a'], [n]] } }\n"
            .to_string(),
        "expected String, got list(String)".to_string(),
    ));
    cases
}

fn round5_ordinary_collection_failures(args: &[&str]) {
    for (source, message) in round5_collection_cases() {
        let fixture = Fixture::for_source(
            "exports { names: list(Int) = [7] s: list(String) = ['a'] }\n",
            &source,
        );
        let output = fixture.observe(args);
        assert!(!output.status.success(), "{}", output_text(&output));
        if args.contains(&"--json") {
            let report: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("validate JSON");
            let value_start = source.find(" = ").unwrap();
            let value_start = source[value_start + 3..].find(" = ").unwrap() + value_start + 6;
            let value_end = source.rfind(" } }").unwrap();
            let resource_start = source.find("mock.example.consumer").unwrap();
            let resource_end = value_end + 2;
            let expected = [
                (value_start + 1, value_end + 1),
                (resource_start + 1, resource_end + 1),
            ]
            .map(|(start, end)| {
                serde_json::json!({
                    "message": message,
                    "severity": "error",
                    "code": null,
                    "location": {
                        "file": "main.crn",
                        "range": {
                            "start": { "line": 1, "column": start },
                            "end": { "line": 1, "column": end },
                        },
                    },
                })
            });
            assert_eq!(report["status"], "error", "{source}: {report}");
            assert_eq!(
                report["errors"],
                serde_json::json!(expected),
                "{source}: {report}"
            );
        } else {
            let expected = format!("Error: ./main.crn at line 1\nError: {message}\n").repeat(2);
            assert_eq!(
                String::from_utf8_lossy(&output.stderr),
                expected,
                "{source}"
            );
        }
        fixture.assert_no_provider_calls();
    }
}

#[test]
fn round5_ordinary_collection_failures_validate_keep_main_owners() {
    round5_ordinary_collection_failures(&["validate"]);
}

#[test]
fn round5_ordinary_collection_failures_json_keep_main_counts_and_locations() {
    round5_ordinary_collection_failures(&["validate", "--json"]);
}

#[test]
fn round5_ordinary_collection_failures_plan_keep_main_owners() {
    round5_ordinary_collection_failures(&["plan"]);
}

#[test]
fn round5_module_upstream_rejection_owns_cli_diagnostic() {
    let fixture = Fixture::for_source(INT_EXPORT, "");
    fs::remove_file(fixture.down.join("upstream.crn")).expect("remove root upstream");
    fs::create_dir(fixture.down.join("child")).expect("create child module");
    fs::write(
        fixture.down.join("child/main.crn"),
        "arguments { x: String }\nlet up2 = upstream_state { source = '../../up' }\nmock.example.consumer { plain = x }\n",
    )
    .expect("write child module");
    fs::write(
        fixture.down.join("main.crn"),
        "let child = use { source = './child' }\nlet inst = child { x = 'a' }\n",
    )
    .expect("write root module call");
    let message = "child: upstream_state declarations are not allowed inside modules. Define upstream_state declarations at the root configuration level.";
    for args in [
        &["validate"][..],
        &["validate", "--json"][..],
        &["plan"][..],
    ] {
        let output = fixture.observe(args);
        assert!(!output.status.success(), "{}", output_text(&output));
        if args.contains(&"--json") {
            let report: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("validate JSON");
            assert_eq!(report["status"], "error", "{report}");
            assert_eq!(
                report["errors"],
                serde_json::json!([{
                    "message": message, "severity": "error", "code": null, "location": null,
                }]),
                "{report}"
            );
        } else {
            assert_eq!(
                String::from_utf8_lossy(&output.stderr),
                format!("Error: {message}\n")
            );
        }
        fixture.assert_no_provider_calls();
    }
}

#[test]
fn declared_int_loop_body_validate_reports_slot_mismatch() {
    let fixture = Fixture::new(INT_EXPORT, "plain = n");
    let output = fixture.observe(&["validate"]);
    assert_mismatch(&output, "plain");
    assert_body_location(&output);
    fixture.assert_no_provider_calls();
}

#[test]
fn declared_int_loop_body_validate_json_locates_assignment() {
    let fixture = Fixture::new(INT_EXPORT, "plain = n");
    let output = fixture.observe(&["validate", "--json"]);
    assert_mismatch(&output, "plain");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("validate JSON");
    assert_eq!(json["status"], "error", "{json}");
    let errors = json["errors"].as_array().expect("diagnostic array");
    assert_eq!(errors.len(), 1, "{json}");
    let mismatches: Vec<_> = errors
        .iter()
        .filter(|error| {
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains("expected String, got Int"))
        })
        .collect();
    assert_eq!(mismatches.len(), 1, "{json}");
    let mismatch = mismatches[0];
    assert_eq!(mismatch["severity"], "error", "{json}");
    assert!(
        mismatch["location"]["file"]
            .as_str()
            .is_some_and(|file| file.ends_with("main.crn")),
        "{json}",
    );
    let range = &mismatch["location"]["range"];
    assert_eq!(range["start"]["line"], 4, "{json}");
    assert_eq!(range["end"]["line"], 4, "{json}");
    let start = range["start"]["column"].as_u64().expect("start column");
    let end = range["end"]["column"].as_u64().expect("end column");
    assert!(
        5 <= start && start < end && end <= 14,
        "the diagnostic must lie within `plain = n`, rather than the iterable: {json}",
    );
    fixture.assert_no_provider_calls();
}

#[test]
fn declared_int_loop_body_plan_uses_static_diagnostic_before_provider_calls() {
    let fixture = Fixture::new(INT_EXPORT, "plain = n");
    let output = fixture.observe(&["plan"]);
    assert_mismatch(&output, "plain");
    assert_body_location(&output);
    let text = output_text(&output);
    assert!(
        !text.contains("Using mock provider") && !text.contains("Refreshing state..."),
        "the body diagnostic must precede provider initialization and refresh:\n{text}",
    );
    fixture.assert_no_provider_calls();
}

fn assert_mixed_list_mismatch(output: &Output) {
    let text = output_text(output);
    assert!(
        !output.status.success(),
        "missing static rejection:\n{text}"
    );
    // Main's known-loop form reports this mismatch, rather than a common
    // collection type inference error or a resolved-value constraint failure.
    assert_eq!(
        text.matches("Type mismatch: expected String, got Int")
            .count(),
        1,
        "each mixed list has exactly one diagnostic owner:\n{text}",
    );
    assert!(
        !text.contains("resolved value constraint failed")
            && !text.contains("Using mock provider")
            && !text.contains("Refreshing state..."),
        "the mixed list must fail before expansion and provider initialization:\n{text}",
    );
    assert_body_location(output);
}

#[test]
fn declared_int_loop_body_mixed_list_validate_reports_one_mismatch() {
    let fixture = Fixture::new(INT_EXPORT, "list = ['a', n]");
    let output = fixture.observe(&["validate"]);
    assert_mixed_list_mismatch(&output);
    fixture.assert_no_provider_calls();
}

#[test]
fn declared_int_loop_body_mixed_list_validate_json_reports_one_mismatch() {
    for assignment in ["list = ['a', n]", "list = [n, 'a']", "list = ['a', n, n]"] {
        let fixture = Fixture::new(INT_EXPORT, assignment);
        let output = fixture.observe(&["validate", "--json"]);
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("validate JSON");
        assert_eq!(json["status"], "error", "{json}");
        let errors = json["errors"].as_array().expect("diagnostic array");
        assert_eq!(errors.len(), 1, "{json}");
        assert_eq!(errors[0]["severity"], "error", "{json}");
        assert!(
            errors[0]["message"]
                .as_str()
                .is_some_and(|message| message.contains("Type mismatch: expected String, got Int")),
            "{json}",
        );
        assert_eq!(errors[0]["location"]["range"]["start"]["line"], 4, "{json}");
        assert_eq!(errors[0]["location"]["range"]["end"]["line"], 4, "{json}");
        assert!(!output.status.success(), "{}", output_text(&output));
        fixture.assert_no_provider_calls();
    }
}

#[test]
fn declared_int_loop_body_mixed_list_plan_reports_one_static_mismatch() {
    let fixture = Fixture::new(INT_EXPORT, "list = ['a', n]");
    let output = fixture.observe(&["plan"]);
    assert_mixed_list_mismatch(&output);
    fixture.assert_no_provider_calls();
}

fn assert_collection_shape_keeps_main_owners(assignment: &str, json: bool) {
    let fixture = Fixture::new(INT_EXPORT, assignment);
    let args = if json {
        &["validate", "--json"][..]
    } else {
        &["validate"][..]
    };
    let output = fixture.observe(args);
    let text = output_text(&output);
    assert!(!output.status.success(), "{assignment}:\n{text}");
    if json {
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("validate JSON");
        assert_eq!(json["status"], "error", "{assignment}: {json}");
        let errors = json["errors"].as_array().expect("diagnostic array");
        assert_eq!(errors.len(), 2, "{assignment}: {json}");
        assert_eq!(errors[0]["severity"], "error", "{assignment}: {json}");
        assert_eq!(
            errors[0]["location"]["range"]["start"]["line"], 4,
            "the assignment owns the error, not the resource header: {assignment}: {json}",
        );
        assert_eq!(errors[1]["severity"], "error", "{assignment}: {json}");
        assert_eq!(errors[1]["location"]["range"]["start"]["line"], 3, "{json}");
        assert_eq!(errors[1]["location"]["range"]["end"]["line"], 5, "{json}");
    } else {
        assert_eq!(
            text.matches("expected String, got").count(),
            2,
            "main retains both ordinary diagnostic owners: {assignment}:\n{text}",
        );
    }
    assert!(
        text.contains("expected String, got list(String)"),
        "ordinary admission must retain main's diagnostic: {assignment}:\n{text}",
    );
    fixture.assert_no_provider_calls();
}

#[test]
fn deferred_collection_shape_nested_list_validate_keeps_main_owners() {
    assert_collection_shape_keeps_main_owners("list = [['a'], [n]]", false);
}

#[test]
fn deferred_collection_shape_nested_list_json_keeps_main_owners() {
    assert_collection_shape_keeps_main_owners("list = [['a'], [n]]", true);
}

#[test]
fn deferred_collection_shape_upstream_first_validate_keeps_main_owners() {
    assert_collection_shape_keeps_main_owners("list = [n, ['a']]", false);
}

#[test]
fn deferred_collection_shape_upstream_first_json_keeps_main_owners() {
    assert_collection_shape_keeps_main_owners("list = [n, ['a']]", true);
}

#[test]
fn deferred_collection_shape_ordinary_first_validate_keeps_main_owners() {
    assert_collection_shape_keeps_main_owners("list = [['a'], n]", false);
}

#[test]
fn deferred_collection_shape_ordinary_first_json_keeps_main_owners() {
    assert_collection_shape_keeps_main_owners("list = [['a'], n]", true);
}

#[test]
fn deferred_collection_shape_map_validate_keeps_main_owners() {
    assert_collection_shape_keeps_main_owners("nested = { a = ['x'], b = n }", false);
}

#[test]
fn deferred_collection_shape_map_json_keeps_main_owners() {
    assert_collection_shape_keeps_main_owners("nested = { a = ['x'], b = n }", true);
}

#[test]
fn deferred_collection_shape_references_keep_one_schema_error() {
    for fixture in [
        Fixture::new(INT_EXPORT, "list = [['a'], ['b']]"),
        Fixture::for_source(
            INT_EXPORT,
            "\nlet c = for (_, n) in [7] {\n  mock.example.consumer {\n    list = [['a'], [n]]\n  }\n}\n",
        ),
    ] {
        for args in [&["validate"][..], &["validate", "--json"][..]] {
            let output = fixture.observe(args);
            let text = output_text(&output);
            assert!(!output.status.success(), "{text}");
            assert_eq!(
                text.matches("List item at index 0: Type mismatch: expected String, got List")
                    .count(),
                1,
                "{text}",
            );
            if args.contains(&"--json") {
                let json: serde_json::Value =
                    serde_json::from_slice(&output.stdout).expect("validate JSON");
                assert_eq!(json["errors"].as_array().unwrap().len(), 1, "{json}");
            }
            fixture.assert_no_provider_calls();
        }
    }
}

#[test]
fn declared_int_loop_body_string_list_controls_are_accepted() {
    for assignment in ["list = ['a', 'b']", r#"list = ["${n}", 'a']"#] {
        let fixture = Fixture::new(INT_EXPORT, assignment);
        for args in [&["validate"][..], &["plan"][..]] {
            let output = fixture.observe(args);
            assert!(output.status.success(), "{}", output_text(&output));
        }
    }
}

#[test]
fn declared_int_loop_body_mixed_list_keeps_existing_diagnostic_owners() {
    for assignment in ["list = ['a', 7]", "list = ['a', 7, n]"] {
        let ordinary = Fixture::new("exports { names = [7] }", assignment);
        let discovered = Fixture::new(INT_EXPORT, assignment);
        let baseline = ordinary.observe(&["validate", "--json"]);
        let output = discovered.observe(&["validate", "--json"]);
        let baseline: serde_json::Value =
            serde_json::from_slice(&baseline.stdout).expect("ordinary validate JSON");
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("validate JSON");
        assert!(!output.status.success(), "{json}");
        assert_eq!(json["errors"], baseline["errors"], "{assignment}: {json}");
        assert_eq!(json["errors"].as_array().unwrap().len(), 1, "{json}");
        discovered.assert_no_provider_calls();
    }
}

#[test]
fn declared_int_loop_body_nested_map_field_is_rejected_statically() {
    let fixture = Fixture::new(INT_EXPORT, "nested = { field = n }");
    for args in [&["validate"][..], &["plan"][..]] {
        let output = fixture.observe(args);
        assert_mismatch(&output, "nested");
        fixture.assert_no_provider_calls();
    }
}

#[test]
fn declared_int_loop_body_nested_struct_field_is_rejected_statically() {
    let fixture = Fixture::for_resource(
        INT_EXPORT,
        "mock.test.resource",
        "name = 'c'\n    lifecycle_configuration = { transition = { storage_class = n } }",
    );
    for args in [&["validate"][..], &["plan"][..]] {
        let output = fixture.observe(args);
        assert_mismatch(&output, "lifecycle_configuration");
        fixture.assert_no_provider_calls();
    }
}

const NESTED_RULE_ALIAS: &str = "rule { action = 'a' condition { value = n } }";
const NESTED_TRANSITION_ALIAS: &str =
    "lifecycle_configuration = { transition { storage_class = n } }";

fn struct_body_fixture(exports: &str, assignment: &str) -> Fixture {
    Fixture::for_source(
        exports,
        &format!(
            "for (i, n) in up.names {{\n  mock.test.resource {{\n    name = \"r${{i}}\"\n    {assignment}\n  }}\n}}\n",
        ),
    )
}

fn assert_struct_body_rejection(assignment: &str, args: &[&str], slot: &str) {
    let fixture = struct_body_fixture(INT_EXPORT, assignment);
    let output = fixture.observe(args);
    let text = output_text(&output);
    assert!(
        !output.status.success(),
        "missing static rejection:\n{text}"
    );
    for expected in [slot, "expected", "String", "Int"] {
        assert!(text.contains(expected), "missing {expected:?}:\n{text}");
    }
    assert!(
        !text.contains("resolved value constraint failed")
            && !text.contains("Using mock provider")
            && !text.contains("Refreshing state..."),
        "the struct mismatch must precede expansion and provider initialization:\n{text}",
    );
    if args.contains(&"--json") {
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("validate JSON");
        assert_eq!(json["status"], "error", "{json}");
        let errors = json["errors"].as_array().expect("diagnostic array");
        assert_eq!(errors.len(), 1, "{json}");
        assert_eq!(errors[0]["severity"], "error", "{json}");
        assert_eq!(errors[0]["location"]["range"]["start"]["line"], 4, "{json}");
        assert_eq!(errors[0]["location"]["range"]["end"]["line"], 4, "{json}");
    } else {
        assert_eq!(text.matches("expected").count(), 1, "{text}");
    }
    fixture.assert_no_provider_calls();
}

#[test]
fn deferred_for_nested_rule_alias_validate() {
    assert_struct_body_rejection(NESTED_RULE_ALIAS, &["validate"], "rule");
}

#[test]
fn deferred_for_nested_rule_alias_validate_json() {
    assert_struct_body_rejection(NESTED_RULE_ALIAS, &["validate", "--json"], "rule");
}

#[test]
fn deferred_for_nested_rule_alias_plan() {
    assert_struct_body_rejection(NESTED_RULE_ALIAS, &["plan"], "rule");
}

#[test]
fn deferred_for_nested_transition_alias_validate() {
    assert_struct_body_rejection(
        NESTED_TRANSITION_ALIAS,
        &["validate"],
        "lifecycle_configuration",
    );
}

#[test]
fn deferred_for_nested_transition_alias_validate_json() {
    assert_struct_body_rejection(
        NESTED_TRANSITION_ALIAS,
        &["validate", "--json"],
        "lifecycle_configuration",
    );
}

#[test]
fn deferred_for_nested_transition_alias_plan() {
    assert_struct_body_rejection(
        NESTED_TRANSITION_ALIAS,
        &["plan"],
        "lifecycle_configuration",
    );
}

#[test]
fn deferred_for_union_struct_validate() {
    assert_struct_body_rejection("choice = { value = n }", &["validate"], "choice");
}

#[test]
fn deferred_for_union_struct_validate_json() {
    assert_struct_body_rejection("choice = { value = n }", &["validate", "--json"], "choice");
}

#[test]
fn deferred_for_union_struct_plan() {
    assert_struct_body_rejection("choice = { value = n }", &["plan"], "choice");
}

#[test]
fn deferred_for_union_struct_integer_arm_is_accepted() {
    let fixture = struct_body_fixture(INT_EXPORT, "choice = { number = n }");
    for args in [
        &["validate"][..],
        &["validate", "--json"][..],
        &["plan"][..],
    ] {
        let output = fixture.observe(args);
        assert!(output.status.success(), "{}", output_text(&output));
        if args.contains(&"--json") {
            let json: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("validate JSON");
            assert_eq!(json["status"], "ok", "{json}");
        }
        if args.contains(&"validate") {
            fixture.assert_no_provider_calls();
        }
    }
}

#[test]
fn deferred_for_nested_aliases_match_canonical_diagnostics() {
    for (alias, canonical) in [
        (
            NESTED_RULE_ALIAS,
            "rule { action = 'a' conditions = [{ value = n }] }",
        ),
        (
            NESTED_TRANSITION_ALIAS,
            "lifecycle_configuration = { transitions = [{ storage_class = n }] }",
        ),
    ] {
        let messages = [alias, canonical].map(|assignment| {
            let fixture = struct_body_fixture(INT_EXPORT, assignment);
            let output = fixture.observe(&["validate", "--json"]);
            assert!(!output.status.success(), "{}", output_text(&output));
            let json: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("validate JSON");
            let errors = json["errors"].as_array().expect("diagnostic array");
            assert_eq!(errors.len(), 1, "{json}");
            let message = errors[0]["message"].as_str().expect("diagnostic message");
            assert!(message.contains("expected String, got Int"), "{json}");
            fixture.assert_no_provider_calls();
            message.to_owned()
        });
        assert_eq!(messages[0], messages[1], "{alias}");
    }
}

#[test]
fn deferred_for_nested_aliases_accept_matching_strings() {
    for assignment in [
        NESTED_RULE_ALIAS,
        NESTED_TRANSITION_ALIAS,
        "choice = { value = n }",
    ] {
        let fixture = struct_body_fixture("exports { names: list(String) = ['a'] }", assignment);
        for args in [
            &["validate"][..],
            &["validate", "--json"][..],
            &["plan"][..],
        ] {
            let output = fixture.observe(args);
            assert!(output.status.success(), "{}", output_text(&output));
            if args.contains(&"validate") {
                fixture.assert_no_provider_calls();
            }
        }
    }
}

#[test]
fn declared_string_loop_body_validate_accepts_matching_slot() {
    let fixture = Fixture::new("exports { names: list(String) = ['a'] }\n", "plain = n");
    let output = fixture.observe(&["validate"]);
    assert!(output.status.success(), "{}", output_text(&output));
    fixture.assert_no_provider_calls();
}

#[test]
fn declared_upstream_loop_body_static_condition_checks_only_selected_branch() {
    for source in [
        "let flag = false\nlet c = for (_, n) in up.names { mock.example.consumer { plain = if flag { n } else { 'x' } } }",
        "let flag = true\nlet c = for (_, n) in up.names { mock.example.consumer { plain = if flag { 'x' } else { n } } }",
        "let c = for (_, n) in up.names { mock.example.consumer { plain = if false { n } else { 'x' } } }",
        "let flag = false\nlet c = for (_, n) in [7] { mock.example.consumer { plain = if flag { n } else { 'x' } } }",
        "let flag = false\nlet c = for (_, n) in up.names { mock.example.consumer { plain = if flag { 7 } else { 'x' } } }",
    ] {
        let fixture = Fixture::for_source(INT_EXPORT, source);
        for args in [&["validate"][..], &["plan"][..]] {
            let output = fixture.observe(args);
            assert!(
                output.status.success(),
                "{source}\n{}",
                output_text(&output)
            );
        }
    }
}

#[test]
fn declared_string_loop_body_accepts_nested_fields() {
    for (resource_type, assignment) in [
        ("mock.example.consumer", "nested = { field = n }"),
        (
            "mock.test.resource",
            "name = 'c'\n    lifecycle_configuration = { transition = { storage_class = n } }",
        ),
    ] {
        let fixture = Fixture::for_resource(
            "exports { names: list(String) = ['a'] }\n",
            resource_type,
            assignment,
        );
        for args in [&["validate"][..], &["plan"][..]] {
            let output = fixture.observe(args);
            assert!(output.status.success(), "{}", output_text(&output));
        }
    }
}

#[test]
fn int_loop_body_interpolation_is_a_string() {
    let fixture = Fixture::new(INT_EXPORT, r#"plain = "${n}""#);
    for args in [&["validate"][..], &["plan"][..]] {
        let output = fixture.observe(args);
        assert!(output.status.success(), "{}", output_text(&output));
    }
}

#[test]
fn inferred_int_loop_body_keeps_current_consumer_behavior() {
    let fixture = Fixture::new("exports { names = [7] }\n", "plain = n");
    // carina#4655 changes inferred-export comparison at consumers. Today the
    // consumer has no static element type, so validate accepts this loop and
    // plan discovers the Int-to-String mismatch only after reading the export.
    let validation = fixture.observe(&["validate", "--json"]);
    assert!(validation.status.success(), "{}", output_text(&validation));
    let json: serde_json::Value =
        serde_json::from_slice(&validation.stdout).expect("validate JSON");
    assert_eq!(json["status"], "ok", "{json}");
    let plan = fixture.observe(&["plan"]);
    assert!(!plan.status.success(), "{}", output_text(&plan));
    let text = output_text(&plan);
    assert!(text.contains("resolved value constraint failed"), "{text}");
    assert!(text.contains("expected String, got Int"), "{text}");
}

#[test]
fn declared_collection_loop_elements_accept_matching_slots() {
    for (exports, assignment) in [
        (
            "exports { names: list(list(String)) = [['a']] }",
            "list = n",
        ),
        (
            "exports { names: list(map(String)) = [{ k = 'a' }] }",
            "nested = n",
        ),
    ] {
        let fixture = Fixture::new(exports, assignment);
        for args in [&["validate"][..], &["plan"][..]] {
            let output = fixture.observe(args);
            assert!(output.status.success(), "{}", output_text(&output));
        }
    }
}

#[test]
fn declared_identity_map_loop_element_accepts_same_identity_slot() {
    use carina_cli::{
        commands::validate::validate_diagnostics_with_factories,
        test_support::{TestCommandRuntime, run_plan_with_factories},
        wiring::LoadedProviderFactory,
    };
    use carina_core::paths::ResolvedPath;
    // Reuse the existing native mock.Name fixture through the real CLI pipeline.
    let fixture = Fixture::for_source(
        "exports { names = { a = 'key-a' } }",
        "let c = for _, account_id in up.names { mock.Sink { attr = account_id } }",
    );
    let up = fixture._root.path().join("up");
    fs::write(
        up.join("main.crn"),
        "exports { names: map(mock.Name) = { a = 'key-a' } }\n",
    )
    .unwrap();
    for project in [&up, &fixture.down] {
        let report = validate_diagnostics_with_factories(
            &ResolvedPath::new(project).unwrap(),
            LoadedProviderFactory::for_test(identity_schema::factories()),
            Default::default(),
        );
        assert!(report.errors.is_empty(), "{}", report.json);
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let result = runtime.block_on(run_plan_with_factories(
        &TestCommandRuntime::new(),
        &fixture.down,
        LoadedProviderFactory::for_test(identity_schema::factories()),
    ));
    assert!(result.unwrap());
}

#[test]
fn declared_struct_loop_element_and_int_to_float_are_accepted() {
    for (exports, assignment) in [
        (
            "exports { names: list(struct { budget_name: String, budget_type: String, time_unit: String }) = [{ budget_name = 'b' budget_type = 'COST' time_unit = 'MONTHLY' }] }",
            "budget = n",
        ),
        (
            "exports { names: list(Int) = [7] }",
            "budget = { budget_type = 'COST' time_unit = 'MONTHLY' } notifications_with_subscribers = [{ notification_type = 'ACTUAL' threshold = n }]",
        ),
    ] {
        let fixture = Fixture::for_resource(exports, "mock.budgets.Budget", assignment);
        for args in [&["validate"][..], &["plan"][..]] {
            let output = fixture.observe(args);
            assert!(output.status.success(), "{}", output_text(&output));
        }
    }
}

#[test]
fn body_let_mismatch_has_one_diagnostic_owner() {
    let fixture = Fixture::for_source(
        INT_EXPORT,
        "let c = for (_, n) in up.names { let x = n\n mock.example.consumer { plain = x } }",
    );
    for args in [
        &["validate"][..],
        &["validate", "--json"][..],
        &["plan"][..],
    ] {
        let output = fixture.observe(args);
        assert_mismatch(&output, "plain");
        fixture.assert_no_provider_calls();
    }
}

#[test]
fn upstream_map_shape_keeps_occurrence_aware_diagnostic() {
    for (element, value) in [("String", "'x'"), ("Int", "7")] {
        let fixture = Fixture::new(
            &format!("exports {{ names: map({element}) = {{ a = {value} }} }}"),
            "plain = n",
        );
        for args in [
            &["validate"][..],
            &["validate", "--json"][..],
            &["plan"][..],
        ] {
            let output = fixture.observe(args);
            let text = output_text(&output);
            assert!(!output.status.success(), "{text}");
            for expected in [
                "up.names",
                "declared as",
                &format!("map({element})"),
                "use `for k, v in ...` to iterate the map",
            ] {
                assert!(text.contains(expected), "missing {expected:?}:\n{text}");
            }
            assert_eq!(text.matches("declared as").count(), 1, "{text}");
            assert!(!text.contains("expected list iterable, got map"), "{text}");
            if element == "Int" {
                assert_mismatch(&output, "plain");
            }
        }
    }
}

#[test]
fn upstream_value_key_and_body_mismatch_are_both_reported() {
    let fixture = Fixture::for_source(
        INT_EXPORT,
        "let c = for n in up.names { mock.example.consumer { plain = n } }",
    );
    for args in [
        &["validate"][..],
        &["validate", "--json"][..],
        &["plan"][..],
    ] {
        let output = fixture.observe(args);
        assert_mismatch(&output, "plain");
        let text = output_text(&output);
        assert_eq!(
            text.matches("Element type Int cannot be a value key")
                .count(),
            1,
            "{text}"
        );
    }
}

#[test]
fn declared_projection_loop_body_has_one_diagnostic_owner() {
    for (exports, assignment) in [
        (
            "exports { names: list(map(Int)) = [{ k = 7 }] }",
            "plain = n.k",
        ),
        (
            "exports { names: list(map(Int)) = [{ k = 7 }] }",
            "plain = n['k']",
        ),
        ("exports { names: list(list(Int)) = [[7]] }", "plain = n[0]"),
    ] {
        let fixture = Fixture::new(exports, assignment);
        for args in [
            &["validate"][..],
            &["validate", "--json"][..],
            &["plan"][..],
        ] {
            let output = fixture.observe(args);
            assert_mismatch(&output, "plain");
            fixture.assert_no_provider_calls();
        }
    }
}
