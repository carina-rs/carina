//! Retained metadata and rejected keys must preserve conversion diagnostics.

use std::{path::Path, process::Command};

use serde_json::{Value, json};

fn conversion_error(message: &str, line: usize, start: usize, end: usize) -> Value {
    json!({
        "message": message,
        "severity": "error",
        "code": "conversion_unsupported_position",
        "location": {
            "file": "main.crn",
            "range": {
                "start": { "line": line, "column": start },
                "end": { "line": line, "column": end },
            },
        },
    })
}

fn assert_conversion_diagnostics(fixture: &str, errors: &[Value], text: &str) {
    let directory = tempfile::tempdir().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/directive_slot_diagnostics")
        .join(fixture);
    for name in ["main.crn", "providers.crn"] {
        std::fs::copy(source.join(name), directory.path().join(name)).unwrap();
    }
    let validate = |json| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        command
            .current_dir(directory.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .args(["validate", "."]);
        if json {
            command.arg("--json");
        }
        command.output().unwrap()
    };
    let output = validate(true);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["errors"], json!(errors), "{document:#}");
    let output = validate(false);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(String::from_utf8(output.stderr).unwrap(), text);
}

#[test]
fn conversion_only_in_directives_keeps_its_placement_diagnostic() {
    assert_conversion_diagnostics(
        "directives-only",
        &[conversion_error(
            "conversion is not supported at this position yet",
            2,
            60,
            98,
        )],
        "Error: ./main.crn:2:60: conversion is not supported at this position yet\n",
    );
}

#[test]
fn rejected_key_keeps_key_and_value_conversion_diagnostics() {
    assert_conversion_diagnostics(
        "rejected-key",
        &[
            conversion_error("conversion is not supported at this position", 4, 7, 50),
            conversion_error("conversion cannot be checked here", 4, 56, 94),
        ],
        "Error: ./main.crn:4:7: conversion is not supported at this position\n\
         Error: ./main.crn:4:56: conversion cannot be checked here\n",
    );
}

// The shared `coalesce_operand` case covers the rejected secret operands.
// Public deferred Bools keep these controls on the directive evaluation path.
#[test]
fn prevent_destroy_mixed_alternatives_keeps_base_diagnostics() {
    assert_conversion_diagnostics(
        "mixed-prevent-destroy",
        &[json!({
            "message": "./main.crn:1:64: directives.prevent_destroy must resolve to a Bool for resource `mock.test.resource.<pending>`; got a deferred expression",
            "severity": "error",
            "code": null,
            "location": null,
        })],
        "Error: ./main.crn:1:64: directives.prevent_destroy must resolve to a Bool for resource `mock.test.resource.<pending>`; got a deferred expression\n",
    );
}

#[test]
fn force_delete_mixed_alternatives_keeps_base_diagnostics() {
    assert_conversion_diagnostics(
        "mixed-force-delete",
        &[json!({
            "message": "./main.crn:1:61: directives.force_delete must resolve to a Bool for resource `mock.test.resource.<pending>`; got a deferred expression",
            "severity": "error",
            "code": null,
            "location": null,
        })],
        "Error: ./main.crn:1:61: directives.force_delete must resolve to a Bool for resource `mock.test.resource.<pending>`; got a deferred expression\n",
    );
}

// These pin base diagnostics, including source ranges, for directive thunks.
// The shared `coalesce_operand` case covers secret left operands.
fn assert_directive_thunk_diagnostics(fixture: &str) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/directive_slot_diagnostics")
        .join(fixture);
    let errors: Vec<Value> =
        serde_json::from_slice(&std::fs::read(source.join("expected-errors.json")).unwrap())
            .unwrap();
    let text = std::fs::read_to_string(source.join("expected-stderr.txt")).unwrap();
    assert_conversion_diagnostics(fixture, &errors, &text);
}

// The shared case table has a secret left operand, but no secret fallback.
fn assert_secret_fallback_rejection(
    fixture: &str,
    public: &str,
    secret: &str,
    start: usize,
    end: usize,
) {
    use carina_core::parser::{ParseDiagnostic, ParseDiagnosticStyle, ProviderContext, parse_file};

    let source = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/directive_slot_diagnostics")
            .join(fixture)
            .join("main.crn"),
    )
    .unwrap();
    assert!(source.contains(public));
    let source = source.replace(public, secret);
    let path = Path::new("main.crn");
    let error = parse_file(
        &source,
        path,
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect_err("a secret fallback must reject before thunk evaluation");
    let diagnostics = error.diagnostics(Some(path), ParseDiagnosticStyle::Machine);
    let [ParseDiagnostic::Finding(finding)] = diagnostics.as_slice() else {
        panic!("expected one secret-position finding: {diagnostics:?}");
    };
    assert_eq!(finding.code(), "secret-position");
    assert_eq!(
        finding.message(),
        "secret() and decrypt() are allowed only as complete attribute or literal field values; their payload cannot be a map or list."
    );
    assert_eq!(finding.location().file().path(), path);
    let span = finding.location().span();
    let line = if fixture == "thunk-transitive-reference" {
        2
    } else {
        1
    };
    assert_eq!(
        (
            span.start_line(),
            span.start_column(),
            span.end_line(),
            span.end_column()
        ),
        (line, start, line, end)
    );
    assert!(!format!("{diagnostics:?} {error}").contains(secret));
    let payload = secret
        .strip_prefix("?? secret(")
        .unwrap()
        .strip_suffix(')')
        .unwrap();
    assert!(!format!("{diagnostics:?} {error}").contains(payload));
}

#[test]
fn directives_thunk_direct_reference_keeps_base_diagnostics() {
    assert_directive_thunk_diagnostics("thunk-direct-reference");
}

#[test]
fn directives_thunk_indexed_secret_keeps_base_diagnostics() {
    assert_directive_thunk_diagnostics("thunk-indexed-secret");
}

#[test]
fn directives_thunk_indexed_force_delete_keeps_base_diagnostics() {
    assert_directive_thunk_diagnostics("thunk-indexed-force-delete");
}

#[test]
fn directives_thunk_transitive_reference_keeps_base_diagnostics() {
    assert_directive_thunk_diagnostics("thunk-transitive-reference");
    assert_secret_fallback_rejection(
        "thunk-transitive-reference",
        "?? 'z'",
        "?? secret('z')",
        42,
        53,
    );
}

#[test]
fn directives_thunk_directive_reference_keeps_base_diagnostics() {
    assert_directive_thunk_diagnostics("thunk-directive-reference");
    assert_secret_fallback_rejection(
        "thunk-directive-reference",
        "?? false",
        "?? secret(false)",
        99,
        112,
    );
}

#[test]
fn directives_thunk_self_reference_keeps_base_diagnostics() {
    assert_directive_thunk_diagnostics("thunk-self-reference");
}
