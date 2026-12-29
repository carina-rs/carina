//! Executable form of the #4589 authored-position and reference case table.

#[path = "support/secret_positions.rs"]
mod fixtures;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use carina_core::validation::secret_uses::{SecretPositionKind, SecretUseCode};
use fixtures::{Fixture, SECRET_TOKEN, TYPE_LAYER_MESSAGE, resource, source};

fn run(fixture: &Fixture, args: &[&str]) -> Output {
    let home = fixture.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    // Inherited mock controls must not change a row or write outside its fixture.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("CARINA_MOCK_") {
            command.env_remove(name);
        }
    }
    command
        .current_dir(fixture.path())
        .args(args)
        .env("HOME", &home)
        .env("CARINA_TEST_HOME", &home)
        .env("CARINA_TRUST_RECORD_DIR", home.join(".carina/trust"))
        .env("CARINA_PLUGIN_CACHE_DIR", home.join(".carina/plugin-cache"))
        .env("CARINA_MOCK_STATE_FILE", home.join("mock-state.json"))
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .output()
        .expect("run the real carina binary")
}

fn assert_redacted(bytes: &[u8]) {
    assert!(
        !bytes
            .windows(SECRET_TOKEN.len())
            .any(|window| window.eq_ignore_ascii_case(SECRET_TOKEN.as_bytes())),
        "CLI output or generated file disclosed the secret token (case-insensitive)"
    );
}

fn output_text(output: &Output) -> String {
    assert_redacted(&output.stdout);
    assert_redacted(&output.stderr);
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_generated_files_redacted(directory: &Path, inputs: &BTreeMap<PathBuf, Vec<u8>>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            assert_generated_files_redacted(&path, inputs);
        } else {
            let bytes = std::fs::read(&path).unwrap();
            // Unchanged authored fixtures deliberately contain the secret token.
            if inputs.get(&path) != Some(&bytes) {
                assert_redacted(&bytes);
            }
        }
    }
}

fn assert_rejected_at_plan(fixture: &Fixture) {
    let inputs = fixture
        .files
        .iter()
        .map(|path| (path.clone(), std::fs::read(path).unwrap()))
        .collect();
    let init = run(fixture, &["init", "."]);
    let text = output_text(&init);
    // Include state, plan, locks and the isolated home's mock-state.json, if written.
    assert_generated_files_redacted(fixture.path(), &inputs);
    assert!(init.status.success(), "init must succeed: {text}");

    let plan = run(fixture, &["plan", "--out", "plan.json", "."]);
    let text = output_text(&plan);
    assert_generated_files_redacted(fixture.path(), &inputs);
    assert!(
        plan.status.code().is_some_and(|code| code != 0),
        "plan must reject this row with a non-zero exit code: {text}"
    );
    assert!(
        text.contains(TYPE_LAYER_MESSAGE),
        "plan must report the type-layer rejection: {text}"
    );
}

fn assert_validate(fixture: Fixture, accepts: bool) {
    let expected = fixture.expectation(accepts);
    let output = run(&fixture, &["validate", "."]);
    let text = output_text(&output);
    if !accepts {
        assert!(
            text.contains(&fixture.expected_message()),
            "validate must report {expected:?}: {text}"
        );
    }
    if let Some((file, line, column)) = fixture.finding_location {
        assert!(
            text.contains(&format!("{file}:{line}:{column}:")),
            "validate must report the shared finding location {file}:{line}:{column}: {text}"
        );
    }
    if accepts {
        assert!(
            output.status.success(),
            "validate must accept this row: {text}"
        );
    } else {
        assert!(
            output.status.code().is_some_and(|code| code != 0),
            "validate must reject this row with a non-zero exit code: {text}"
        );
    }
    if let Some(path) = fixture.additional_position_path {
        let message = format!(
            "secret() cannot be used inside a list element ('{path}'): a provider can return list elements in a different order, and the value could then be shown. Use secret() on an attribute, map value or struct field outside a list; inside a list only write-only fields accept it."
        );
        assert!(text.contains(&message), "{text}");
        let json = run(&fixture, &["validate", "--json", "."]);
        let text = output_text(&json);
        assert_eq!(json.status.code(), Some(1), "{text}");
        assert!(json.stderr.is_empty(), "{text}");
        let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        assert!(
            report["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|error| { error["code"] == "secret-position" && error["message"] == message }),
            "{text}"
        );
    }
    if fixture.expected_position_kind.is_some()
        && let Some((file, line, column)) = fixture.finding_location
    {
        let code = fixture.expected_code.unwrap();
        let message = if fixture.expected_position_kind == Some(SecretPositionKind::ListElement) {
            fixture.expected_message()
        } else {
            format!("[{code}] {}", fixture.expected_message())
        };
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("Error:"))
                .count(),
            fixture.position_count,
            "{text}"
        );
        assert!(
            text.lines()
                .any(|actual| actual == format!("Error: ./{file}:{line}:{column}: {message}")),
            "validate must render the complete finding line: {text}"
        );
        let json = run(&fixture, &["validate", "--json", "."]);
        let text = output_text(&json);
        assert_eq!(json.status.code(), Some(1), "{text}");
        assert!(json.stderr.is_empty(), "{text}");
        let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        let errors = report["errors"].as_array().unwrap();
        assert_eq!(errors.len(), fixture.position_count, "{text}");
        for error in errors {
            assert_eq!(error["code"], code);
            assert_eq!(error["message"], fixture.expected_message());
        }
        assert_eq!(errors[0]["code"], code);
        assert_eq!(errors[0]["message"], fixture.expected_message());
        assert!(
            errors[0]["location"]["file"]
                .as_str()
                .unwrap()
                .ends_with(file)
        );
        assert_eq!(errors[0]["location"]["range"]["start"]["line"], line);
        assert_eq!(errors[0]["location"]["range"]["start"]["column"], column);
    }
    if fixture.reject_at_plan {
        assert!(accepts, "plan-only rejection rows must pass validate");
        assert_rejected_at_plan(&fixture);
    }
}

macro_rules! case {
    ($name:ident, $accepts:literal, $fixture:expr) => {
        #[test]
        fn $name() {
            assert_validate($fixture, $accepts);
        }
    };
}

// Provider function positions also run through the real binary in provider_functions_e2e.
fixtures::secret_position_cases!(case);

#[test]
fn known_non_list_schema_errors_do_not_add_list_secret_positions() {
    for (body, expected_type) in [
        (r#"tags { a = secret("PXold9") }"#, "map"),
        (r#"comment = [{ x = secret("PXold9") }]"#, "string"),
    ] {
        let fixture = Fixture::resource(body);
        let output = run(&fixture, &["validate", "--json", "."]);
        let rendered = output_text(&output);
        assert_eq!(output.status.code(), Some(1), "{rendered}");
        assert!(!rendered.contains("secret-position"), "{rendered}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let errors = report["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{rendered}");
        let message = errors[0]["message"].as_str().unwrap().to_ascii_lowercase();
        assert!(
            message.contains(expected_type) && message.contains("list"),
            "{rendered}"
        );
    }
}

fn assert_no_source(output: &Output, source: &str) -> String {
    let text = output_text(output);
    for line in source.lines().filter(|line| line.trim().len() > 1) {
        assert!(
            !text.contains(line),
            "CLI output disclosed an authored source line"
        );
    }
    text
}

#[test]
fn failed_secret_position_is_located_and_redacted_in_text_and_json() {
    let source = format!("let x = secret(\"{SECRET_TOKEN}\")\n");
    let fixture = Fixture::new(&source);
    let human = run(&fixture, &["validate", "."]);
    let text = assert_no_source(&human, &source);
    assert_eq!(human.status.code(), Some(1));
    assert!(text.contains(SecretUseCode::SecretPosition.message()));
    assert!(text.contains(SecretUseCode::SecretPosition.code()));
    assert_eq!(
        text.lines()
            .filter(|line| line.contains("[secret-position]"))
            .collect::<Vec<_>>(),
        [format!(
            "Error: ./main.crn:1:9: [secret-position] {}",
            SecretUseCode::SecretPosition.message()
        )]
    );

    let json = run(&fixture, &["validate", "--json", "."]);
    assert_no_source(&json, &source);
    assert_eq!(json.status.code(), Some(1));
    assert!(json.stderr.is_empty());
    let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0]["message"],
        SecretUseCode::SecretPosition.message()
    );
    assert_eq!(errors[0]["code"], SecretUseCode::SecretPosition.code());
    assert_eq!(errors[0]["location"]["range"]["start"]["line"], 1);
    assert_eq!(errors[0]["location"]["range"]["start"]["column"], 9);
}

fn assert_failed_secret_position(args: &[&str], file: &str) {
    let source = format!("let x = secret(\"{SECRET_TOKEN}\")\n");
    let fixture = Fixture::new("").file(file, &source);
    let output = run(&fixture, args);
    let text = assert_no_source(&output, &source);
    assert_eq!(output.status.code(), Some(1), "{text}");
    if args.contains(&"--json") {
        assert!(output.stderr.is_empty());
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let errors = report["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["code"], SecretUseCode::SecretPosition.code());
        assert_eq!(
            errors[0]["message"],
            SecretUseCode::SecretPosition.message()
        );
        assert!(
            errors[0]["location"]["file"]
                .as_str()
                .unwrap()
                .ends_with(file)
        );
        assert_eq!(errors[0]["location"]["range"]["start"]["line"], 1);
        assert_eq!(errors[0]["location"]["range"]["start"]["column"], 9);
    } else {
        assert_eq!(
            text.lines()
                .filter(|line| line.contains("[secret-position]"))
                .collect::<Vec<_>>(),
            [format!(
                "Error: ./{file}:1:9: [secret-position] {}",
                SecretUseCode::SecretPosition.message()
            )],
            "the parse failure must carry its fixed explanation and authored location: {text}"
        );
    }
}

#[test]
fn failed_secret_position_validate_displays_carried_findings() {
    assert_failed_secret_position(&["validate", "."], "main.crn");
    assert_failed_secret_position(&["validate", "--json", "."], "main.crn");
}

#[test]
fn failed_secret_position_plan_displays_carried_findings() {
    assert_failed_secret_position(&["plan", "."], "main.crn");
}

#[test]
fn failed_secret_position_validate_displays_carried_findings_in_loading_files() {
    // These file names do not put the unrelated let in init's loading slice.
    for file in ["backend.crn", "providers.crn"] {
        assert_failed_secret_position(&["validate", "."], file);
    }
}

#[test]
fn failed_secret_position_apply_displays_carried_findings() {
    assert_failed_secret_position(&["apply", "--auto-approve", "."], "main.crn");
}

#[test]
fn failed_secret_position_destroy_displays_carried_findings() {
    assert_failed_secret_position(&["destroy", "--auto-approve", "."], "main.crn");
}

#[test]
fn failed_secret_position_text_uses_only_each_findings_own_path() {
    let rejected = format!("let x = secret(\"{SECRET_TOKEN}\")\n");
    let fixtures = [
        (Fixture::new(&rejected), ".", "./main.crn"),
        (Fixture::new("").file("a.crn", &rejected), ".", "./a.crn"),
        (
            Fixture::new("let m = use { source = \"./m\" }\nlet inst = m {}\n")
                .file("m/main.crn", &rejected),
            ".",
            "./m/main.crn",
        ),
        (
            Fixture::new("let up = upstream_state { source = \"./up\" }\n")
                .file("up/main.crn", &rejected),
            ".",
            "./up/main.crn",
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (fixture, input, file) in fixtures {
        for command in ["validate", "plan"] {
            let output = run(&fixture, &[command, input]);
            let text = assert_no_source(&output, &rejected);
            assert_eq!(output.status.code(), Some(1), "{text}");
            actual.push(
                text.lines()
                    .filter(|line| line.starts_with("Error:"))
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
            );
            expected.push(vec![format!(
                "Error: {file}:1:9: [secret-position] {}",
                SecretUseCode::SecretPosition.message()
            )]);
        }
    }
    assert_eq!(
        actual, expected,
        "every wrapper must preserve only the finding's own location"
    );
}

#[test]
fn failed_secret_positions_text_preserves_each_finding() {
    let fixture = Fixture::new(format!(
        "let x = secret(\"{SECRET_TOKEN}\")\nlet y = secret(\"{SECRET_TOKEN}\")\n"
    ));
    for command in ["validate", "plan"] {
        let output = run(&fixture, &[command, "."]);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("Error:"))
                .collect::<Vec<_>>(),
            [1, 2].map(|line| format!(
                "Error: ./main.crn:{line}:9: [secret-position] {}",
                SecretUseCode::SecretPosition.message()
            )),
            "each finding must keep its own complete line: {text}"
        );
    }
}

#[test]
fn valid_secret_position_with_unrelated_syntax_error_stays_masked() {
    let source =
        resource(&format!("  comment = secret(\"{SECRET_TOKEN}\")")) + "let broken = ???\n";
    let fixture = Fixture::new(&source);
    for args in [&["validate", "."][..], &["validate", "--json", "."][..]] {
        let output = run(&fixture, args);
        let text = assert_no_source(&output, &source);
        assert_eq!(output.status.code(), Some(1));
        assert!(text.contains("Syntax error"));
        assert!(!text.contains(SecretUseCode::SecretPosition.message()));
        assert!(!text.contains(SecretUseCode::SecretPosition.code()));
        if args.contains(&"--json") {
            assert!(output.stderr.is_empty());
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["errors"].as_array().unwrap().len(), 1);
            assert!(report["errors"][0]["code"].is_null());
        }
    }
}

#[test]
fn provider_call_result_type_checks_loaded_provider_declarations() {
    let fixture = Fixture::new(
        "mock.test.resource { name = 'dst' choice = { number = secret(mock.number()) } }\n",
    );
    // Part B supplies the built-in mock's declaration table during validate.
    // The former unknown-return fixture now fails for its undeclared function.
    let output = run(&fixture, &["validate", "--json", "."]);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["errors"].as_array().unwrap().len(), 1, "{text}");
    assert_eq!(
        report["errors"][0]["message"],
        "provider mock declares no function number"
    );
}

#[test]
fn provider_function_alias_with_missing_plugin_uses_kind_loading_fields() {
    for (expression, expected) in [
        (
            "secret(us.kms.decrypt('AQID'))",
            "Provider 'absent' not installed. Run `carina init`",
        ),
        (
            "us.kms.decrypt('AQID')",
            "us.kms.decrypt() returns a secret value; write it as secret(us.kms.decrypt(...))",
        ),
        (
            "secret(upper(us.decrypt('AQID')))",
            "secret() must contain us.decrypt(...) as its whole value; the decrypted value cannot be combined with other expressions. Encrypt the complete value instead.",
        ),
    ] {
        let fixture = Fixture::resource(&format!("comment = {expression}")).file(
            "providers.crn",
            "provider mock {}\nprovider absent { source = 'github.com/example/carina-provider-absent' version = '=1.0.0' }\nlet us = provider absent {}\n",
        );
        let output = run(&fixture, &["validate", "--json", "."]);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(1), "{text}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let errors = report["errors"].as_array().unwrap();
        assert!(
            errors.iter().any(|error| error["message"] == expected),
            "{text}"
        );
        if expression == "secret(us.kms.decrypt('AQID'))" {
            assert_eq!(errors.len(), 1, "{text}");
        }
    }
}
