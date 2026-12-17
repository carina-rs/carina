//! carina#3920 case C: init evaluates only provider loading and backend inputs.

#[path = "support/init_loading_project.rs"]
mod fixture;

use std::{fs, process::Output};

use fixture::{Project, output_text};

const SECRET_POSITION: &str =
    "[secret-position] secret() cannot be used in provider or backend configuration.";

fn assert_initialized(output: &Output) {
    assert!(output.status.success(), "{}", output_text(output));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Initialized successfully."),
        "{}",
        output_text(output),
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr)
            .contains("provider functions are not supported yet"),
        "{}",
        output_text(output),
    );
}

fn init_project(files: &[(&str, &str)]) -> Project {
    let project = Project::new(files);
    assert_initialized(&project.run(&["init", "."]));
    project
}

fn assert_init_rejected(files: &[(&str, &str)], expected: &[&str]) {
    let project = Project::new(files);
    let output = project.run(&["init", "."]);
    assert!(
        output.status.code().is_some_and(|code| code != 0),
        "{}",
        output_text(&output),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    for message in expected {
        assert!(
            stderr.contains(message),
            "expected {message:?}: {}",
            output_text(&output),
        );
    }
    assert_no_loading_artifacts(&project, &output);
}

fn assert_no_loading_artifacts(project: &Project, output: &Output) {
    for action in ["Resolving", "Upgrading", "Verifying locked"] {
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains(action),
            "{}",
            output_text(output)
        );
    }
    for artifact in ["carina-providers.lock", "carina-backend.lock", ".carina"] {
        assert!(
            !project.path.join(artifact).exists(),
            "{artifact} must not be created: {}",
            output_text(output)
        );
    }
}

fn assert_backend_reference_rejected(files: &[(&str, &str)], reference: &str) {
    let project = Project::new(files);
    let output = project.run(&["init", "."]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.code().is_some_and(|code| code != 0),
        "{}",
        output_text(&output),
    );
    assert!(
        !stdout.contains("Resolving"),
        "backend references must be rejected before provider resolution: {}",
        output_text(&output),
    );
    for expected in ["backend", "path", reference] {
        assert!(
            stderr.contains(expected),
            "expected {expected:?}: {}",
            output_text(&output),
        );
    }
    assert!(
        !stderr.contains("ResourceRef("),
        "the error must identify the authored reference: {}",
        output_text(&output),
    );
    for artifact in ["carina-backend.lock", ".carina"] {
        assert!(
            !project.path.join(artifact).exists(),
            "{artifact} must not be created for an invalid backend: {}",
            output_text(&output),
        );
    }
    assert_no_loading_artifacts(&project, &output);
}

fn assert_backend_duplicate_rejected(files: &[(&str, &str)], expected: &str) {
    let project = Project::new(files);
    let output = project.run(&["init", "."]);
    assert!(
        output.status.code().is_some_and(|code| code != 0),
        "{}",
        output_text(&output),
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(expected),
        "expected {expected:?}: {}",
        output_text(&output),
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("Resolving"),
        "duplicate backend bindings must be rejected before provider resolution: {}",
        output_text(&output),
    );
    assert!(
        !project.path.join("carina-backend.lock").exists(),
        "carina-backend.lock must not be created for a duplicate backend binding: {}",
        output_text(&output),
    );
    assert_no_loading_artifacts(&project, &output);
}

#[test]
fn init_skips_unconsumed_provider_values_and_same_file_resource_duplicates() {
    let project = init_project(&[
        (
            "providers.crn",
            "provider mock { region = env('PROBE_MISSING') default_tags = invalid('x') ordinary = 1 + 'bad' } let named = provider mock { region = nofunc('x') default_tags = env('PROBE_MISSING') }",
        ),
        (
            "a.crn",
            "let item = mock.test.Thing { name = 'a' } let item = mock.test.Thing { name = nofunc('b') }",
        ),
        ("backend.crn", "backend local { path = 'state.json' }"),
    ]);
    assert_backend_lock_path(&project, "state.json");
}

#[test]
fn init_rejects_reached_duplicate_functions_before_provider_resolution() {
    assert_backend_duplicate_rejected(
        &[
            ("providers.crn", "provider mock {}"),
            ("backend.crn", "backend local { path = location() }"),
            ("a.crn", "fn location() { 'a.json' }"),
            ("b.crn", "fn location() { 'b.json' }"),
        ],
        "duplicate function 'location': declared in a.crn and b.crn",
    );
}

#[test]
fn init_preserves_terminal_references_through_lets_and_functions() {
    for declaration in [
        "let target = mock.test.Thing { name = 'literal' }",
        "let target = read mock.test.Thing { name = 'literal' }",
        "let target = provider mock {}",
    ] {
        assert_backend_reference_rejected(
            &[
                ("providers.crn", "provider mock {}"),
                ("backend.crn", "backend local { path = final_value }"),
                ("value.crn", "let final_value = location(target.name)"),
                ("function.crn", "fn location(value) { value }"),
                ("target.crn", declaration),
            ],
            "target.name",
        );
    }
}

#[test]
fn function_scope_rejects_root_let_capture() {
    for (declarations, expression, expected, init_expected) in [
        (
            "let base = 'b'\nfn f() { base }",
            "f()",
            "Invalid attribute 'path' for backend type 'local': `base` is an identifier, not a string; write the value as a quoted string",
            None,
        ),
        (
            "fn location(value = fallback) { value }\nlet fallback = 'default.json'",
            "location()",
            "Invalid attribute 'path' for backend type 'local': `fallback` is an identifier, not a string; write the value as a quoted string",
            None,
        ),
        (
            "fn outer() { inner(prefix) }\nfn inner(value) { \"${value}.json\" }\nlet prefix = 'functions'",
            "outer()",
            "Invalid attribute 'path' for backend type 'local': Type mismatch: expected String, got Interpolation",
            Some(
                "backend local attribute 'path': the backend value must be known and public before init",
            ),
        ),
    ] {
        let project = Project::new(&[(
            "main.crn",
            &format!("{declarations}\nbackend local {{ path = {expression} }}\n"),
        )]);
        for command in ["init", "validate", "plan"] {
            let expected = if command == "init" {
                init_expected.unwrap_or(expected)
            } else {
                expected
            };
            let output = project.run(&[command, "."]);
            assert!(!output.status.success(), "{}", output_text(&output));
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(expected),
                "expected {expected:?}: {}",
                output_text(&output),
            );
            assert_no_loading_artifacts(&project, &output);
        }
    }
}

fn assert_backend_lock_path(project: &Project, expected: &str) {
    let lock: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(project.path.join("carina-backend.lock")).unwrap(),
    )
    .unwrap();
    assert_eq!(lock["attributes"]["path"], expected, "{lock}");
}

#[test]
fn u1_init_skips_provider_call_in_resource_tags() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        (
            "main.crn",
            "mock.test.Thing {\n  name = \"a\"\n  tags = { T = secret(mock.kms.decrypt(\"Y2lwaGVy\")) }\n}\n",
        ),
    ]);
}

#[test]
fn u2_init_skips_provider_call_in_exports() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        (
            "exports.crn",
            "exports { t = secret(mock.kms.decrypt(\"Y2lwaGVy\")) }\n",
        ),
    ]);
}

#[test]
fn u3_init_skips_provider_call_in_module_arguments() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        ("m/main.crn", "arguments { x: String }\n"),
        (
            "main.crn",
            "let mod = use { source = \"./m\" }\nmod { x = secret(mock.kms.decrypt(\"Y2lwaGVy\")) }\n",
        ),
    ]);
}

#[test]
fn u4_init_skips_provider_call_in_unused_let() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        (
            "main.crn",
            "let unused = secret(mock.kms.decrypt(\"Y2lwaGVy\"))\n",
        ),
    ]);
}

#[test]
fn u5_init_skips_provider_call_in_unused_function() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        (
            "main.crn",
            "fn unused() { secret(mock.kms.decrypt(\"Y2lwaGVy\")) }\n",
        ),
    ]);
}

#[test]
fn u6_init_skips_unknown_function_in_resource_attribute() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        ("main.crn", "mock.test.Thing { name = nofunc(\"x\") }\n"),
    ]);
}

#[test]
fn u7_init_skips_unknown_function_in_unused_function() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        ("main.crn", "fn unused() { nofunc(\"x\") }\n"),
    ]);
}

#[test]
fn u8_init_skips_invalid_arithmetic_in_resource_attribute() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        ("main.crn", "mock.test.Thing { name = 1 + \"x\" }\n"),
    ]);
}

#[test]
fn u9_init_skips_invalid_arithmetic_in_unused_let() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        ("main.crn", "let unused = 1 + \"x\"\n"),
    ]);
}

#[test]
fn s8_init_skips_provider_call_referenced_by_ordinary_provider_attribute() {
    init_project(&[(
        "main.crn",
        "let c = secret(mock.kms.decrypt(\"Y2lwaGVy\"))\nprovider mock { x = c }\n",
    )]);
}

#[test]
fn s9_init_skips_provider_call_function_in_ordinary_provider_attribute() {
    init_project(&[(
        "main.crn",
        "fn c() { secret(mock.kms.decrypt(\"Y2lwaGVy\")) }\nprovider mock { x = c() }\n",
    )]);
}

#[test]
fn x1_init_rejects_cross_file_duplicate_let_referenced_by_backend() {
    assert_backend_duplicate_rejected(
        &[
            ("providers.crn", "provider mock {}\n"),
            ("backend.crn", "backend local { path = p }\n"),
            ("a.crn", "let p = \"a.json\"\n"),
            ("b.crn", "let p = \"b.json\"\n"),
        ],
        "duplicate binding 'p': declared in a.crn and b.crn",
    );
}

#[test]
fn x1b_init_rejects_cross_file_duplicate_let_indirectly_referenced_by_backend() {
    assert_backend_duplicate_rejected(
        &[
            ("providers.crn", "provider mock {}\n"),
            ("backend.crn", "backend local { path = c }\n"),
            ("vars.crn", "let c = p\n"),
            ("a.crn", "let p = \"a.json\"\n"),
            ("b.crn", "let p = \"b.json\"\n"),
        ],
        "duplicate binding 'p': declared in a.crn and b.crn",
    );
}

// guard: unchanged by case C
#[test]
fn x2_init_rejects_same_file_duplicate_let_referenced_by_backend() {
    let project = Project::new(&[(
        "main.crn",
        "let p = \"a.json\"\nlet p = \"b.json\"\nbackend local { path = p }\nprovider mock {}\n",
    )]);
    let output = project.run(&["init", "."]);
    assert!(
        output.status.code().is_some_and(|code| code != 0),
        "{}",
        output_text(&output),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("duplicate binding"),
        "{}",
        output_text(&output),
    );
    assert!(
        stderr.contains("'p'") || stderr.contains(": p"),
        "expected the duplicate binding name p: {}",
        output_text(&output),
    );
    assert!(
        !project.path.join("carina-backend.lock").exists(),
        "carina-backend.lock must not be created for a duplicate backend binding: {}",
        output_text(&output),
    );
}

// guard: unchanged by case C
#[test]
fn x3_init_skips_unused_cross_file_duplicate_let() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        ("a.crn", "let z = \"a\"\n"),
        ("b.crn", "let z = \"b\"\n"),
    ]);
}

#[test]
fn x4_init_skips_unused_same_file_duplicate_let() {
    init_project(&[(
        "main.crn",
        "provider mock {}\nlet z = \"a\"\nlet z = \"b\"\n",
    )]);
}

// guard: unchanged by case C
#[test]
fn x5_init_skips_unused_cross_file_duplicate_resource_binding() {
    init_project(&[
        ("providers.crn", "provider mock {}\n"),
        ("a.crn", "let r = mock.test.Thing { name = \"a\" }\n"),
        ("b.crn", "let r = mock.test.Thing { name = \"b\" }\n"),
    ]);
}

#[test]
fn x6_init_skips_unused_same_file_duplicate_function() {
    // This asserts the intended init behavior even if the parser currently rejects
    // duplicate function declarations.
    init_project(&[(
        "main.crn",
        "provider mock {}\nfn f() { \"a\" }\nfn f() { \"b\" }\n",
    )]);
}

#[test]
fn d5_init_rejects_resource_backend_reference_before_provider_resolution() {
    assert_backend_reference_rejected(
        &[(
            "main.crn",
            "provider mock {}\nlet r = mock.test.Thing { name = \"a\" }\nbackend local { path = r.name }\n",
        )],
        "r.name",
    );
}

#[test]
fn d6_init_rejects_upstream_backend_reference_before_provider_resolution() {
    assert_backend_reference_rejected(
        &[
            (
                "../up/main.crn",
                "backend local { path = \"up.json\" }\nprovider mock {}\nexports { s = \"text\" }\n",
            ),
            (
                "main.crn",
                "let up = upstream_state { source = \"../up\" }\nbackend local { path = up.s }\nprovider mock {}\n",
            ),
        ],
        "up.s",
    );
}

#[test]
fn d7_init_rejects_module_backend_reference_before_provider_resolution() {
    assert_backend_reference_rejected(
        &[
            ("m/main.crn", "attributes { out: String = \"v\" }\n"),
            (
                "main.crn",
                "let mod = use { source = \"./m\" }\nlet c = mod {}\nbackend local { path = c.out }\nprovider mock {}\n",
            ),
        ],
        "c.out",
    );
}

// guard: unchanged by case C
#[test]
fn b5_init_resolves_backend_path_from_sibling_let() {
    let project = init_project(&[
        ("providers.crn", "provider mock {}\n"),
        ("backend.crn", "backend local { path = p }\n"),
        ("vars.crn", "let p = \"sibling.json\"\n"),
    ]);
    assert_backend_lock_path(&project, "sibling.json");
}

// guard: unchanged by case C
#[test]
fn b4_init_resolves_backend_path_from_environment() {
    let project = Project::new(&[
        ("providers.crn", "provider mock {}\n"),
        (
            "backend.crn",
            "backend local { path = env('PROBE_PATH') }\n",
        ),
    ]);
    let output = project.run_with_env(&["init", "."], &[("PROBE_PATH", "env.json")]);
    assert_initialized(&output);
    assert_backend_lock_path(&project, "env.json");
}

// guard: unchanged by case C
#[test]
fn e1_init_rejects_missing_backend_environment_variable() {
    assert_init_rejected(
        &[
            ("providers.crn", "provider mock {}\n"),
            (
                "backend.crn",
                "backend local { path = env('PROBE_MISSING') }\n",
            ),
        ],
        &["PROBE_MISSING", "is not set"],
    );
}

// guard: unchanged by case C
#[test]
fn s1_init_rejects_direct_provider_call_in_provider_configuration() {
    assert_init_rejected(
        &[(
            "providers.crn",
            "provider mock { x = secret(mock.kms.decrypt(\"Y2lwaGVy\")) }\n",
        )],
        &[SECRET_POSITION],
    );
}

#[test]
fn init_reports_provider_secret_position_before_multiple_backends() {
    let project = Project::new(&[
        (
            "a.crn",
            "provider mock {\n  x = secret('a')\n}\nbackend local {\n  path = 'a'\n}\n",
        ),
        ("b.crn", "backend local {\n  path = 'b'\n}\n"),
    ]);
    let output = project.run(&["init", "."]);
    assert!(
        output.status.code().is_some_and(|code| code != 0),
        "{}",
        output_text(&output),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(SECRET_POSITION), "{}", output_text(&output),);
    assert!(
        !stderr.contains("multiple backend blocks"),
        "{}",
        output_text(&output),
    );
    assert_no_loading_artifacts(&project, &output);
}

// guard: unchanged by case C
#[test]
fn s5_init_rejects_direct_provider_call_in_backend_configuration() {
    assert_init_rejected(
        &[
            ("providers.crn", "provider mock {}\n"),
            (
                "backend.crn",
                "backend local { path = secret(mock.kms.decrypt(\"Y2lwaGVy\")) }\n",
            ),
        ],
        &[SECRET_POSITION],
    );
}

// guard: unchanged by case C
#[test]
fn s7_init_rejects_secret_let_referenced_by_backend_path() {
    assert_init_rejected(
        &[(
            "main.crn",
            "let p = secret(mock.kms.decrypt(\"Y2lwaGVy\"))\nbackend local { path = p }\nprovider mock {}\n",
        )],
        &["[secret-position]"],
    );
}

// guard: unchanged by case C
#[test]
fn u15_init_still_parses_resource_syntax() {
    assert_init_rejected(
        &[
            ("providers.crn", "provider mock {}\n"),
            ("main.crn", "mock.test.Thing { name = \"a\" "),
        ],
        &[],
    );
}

// guard: unchanged by case C
#[test]
fn p2_init_rejects_non_literal_provider_source() {
    assert_init_rejected(
        &[(
            "main.crn",
            "let s = \"file:///nonexistent/x.wasm\"\nprovider mock { source = s }\n",
        )],
        &["'source' must be a string literal"],
    );
}

// guard: unchanged by case C
#[test]
fn n5_init_does_not_fetch_module_providers() {
    init_project(&[
        (
            "m/main.crn",
            "provider mock { source = \"file:///nonexistent/inmodule.wasm\" }\n",
        ),
        (
            "main.crn",
            "provider mock {}\nlet mod = use { source = \"./m\" }\nmod {}\n",
        ),
    ]);
}
