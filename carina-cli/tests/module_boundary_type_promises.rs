//! #4302: declared module boundaries through the real binary, mock and local only.

#[path = "support/module_boundary_type_promises.rs"]
#[allow(dead_code)]
mod fixture;

#[path = "support/boundary_union_probe.rs"]
mod union_probe;

use std::path::Path;
use std::process::{Command, Output};

use fixture::Directory;

fn normalize_stream(stream: &str) -> String {
    // The state flush count and elapsed time are timing-dependent on main, so this
    // test does not pin the final serial or duration.
    let stream = regex_lite::Regex::new(r"State saved \(serial: [0-9]+\)")
        .unwrap()
        .replace_all(stream, "State saved (serial: N)");
    regex_lite::Regex::new(r"took [0-9]+\.[0-9]+s")
        .unwrap()
        .replace_all(&stream, "took N.Ns")
        .into_owned()
}

fn assert_stream_eq(actual: &[u8], expected: &str, context: &str) {
    assert_eq!(
        normalize_stream(&String::from_utf8_lossy(actual)),
        normalize_stream(expected),
        "{context}"
    );
}

#[test]
fn non_boundary_union_keeps_main_resource_conversion_and_typed_export() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("main.crn"), union_probe::SOURCE).unwrap();
    let diagnostics = carina_cli::commands::validate::validate_diagnostics_with_factories(
        &carina_core::paths::ResolvedPath::new(directory.path()).unwrap(),
        carina_cli::wiring::LoadedProviderFactory::for_test(vec![Box::new(
            union_probe::UnionProbeFactory,
        )]),
        Default::default(),
    );
    assert!(diagnostics.errors.is_empty(), "{}", diagnostics.json);
}

fn run(directory: &Directory, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", directory.home())
        .env("TMPDIR", directory.home())
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .expect("run carina")
}

fn initialize(directory: &Directory, uses_upstream: bool) {
    if uses_upstream {
        for args in [&["init"][..], &["apply", "--auto-approve"][..]] {
            let output = run(directory, &directory.upstream(), args);
            assert!(output.status.success(), "upstream {args:?}: {output:?}");
        }
    }
    let output = run(directory, &directory.root, &["init"]);
    assert!(output.status.success(), "init: {output:?}");
}

fn check_case(id: &str) {
    let case = fixture::case(id);
    let directory = Directory::new(&case);
    initialize(&directory, case["uses_upstream"].as_bool().unwrap());
    // Execute both commands even when validate differs, so red evidence includes plan.
    let validate = run(&directory, &directory.root, &["validate"]);
    let plan = run(&directory, &directory.root, &["plan"]);
    let expected = &case["expected"];
    assert_eq!(
        validate.status.code().map(i64::from),
        expected["validate_exit"].as_i64(),
        "{id} validate: {validate:?}; plan: {plan:?}"
    );
    assert_eq!(
        validate.stderr,
        expected["validate_stderr"].as_str().unwrap().as_bytes(),
        "{id} validate stderr"
    );
    assert_eq!(
        plan.status.code().map(i64::from),
        expected["plan_exit"].as_i64(),
        "{id} plan: {plan:?}"
    );
    if case["status"] == "new_rejection" {
        assert_eq!(plan.stderr, validate.stderr, "{id} plan stderr");
    } else if case["status"] == "inferred_kind_fit" {
        assert!(plan.stderr.is_empty(), "{id}: {plan:?}");
        for line in expected["plan_sink_lines"].as_array().unwrap() {
            assert!(
                String::from_utf8_lossy(&plan.stdout).contains(line.as_str().unwrap()),
                "{id}: {plan:?}"
            );
        }
    } else {
        let goldens: serde_json::Value = serde_json::from_str(include_str!(
            "fixtures/module_boundary_type_promises/unchanged-main.json"
        ))
        .unwrap();
        for (command, actual) in [("validate", validate), ("plan", plan)] {
            let golden = &goldens[id][command];
            assert_stream_eq(
                &actual.stdout,
                golden["stdout"].as_str().unwrap(),
                &format!("{id} {command} stdout"),
            );
            assert_stream_eq(
                &actual.stderr,
                golden["stderr"].as_str().unwrap(),
                &format!("{id} {command} stderr"),
            );
        }
    }
}

fn check_review_case(case: &serde_json::Value) {
    let directory = Directory::new(case);
    initialize(&directory, true);
    for command in ["validate", "plan"] {
        let output = run(&directory, &directory.root, &[command]);
        assert_eq!(
            output.status.code().map(i64::from),
            case["expected"]["validate_exit"].as_i64(),
            "{case}: {output:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            case["expected"]["validate_stderr"].as_str().unwrap(),
            "{case}"
        );
    }
}

fn check_round5_case(id: &str) {
    let case = fixture::round5_case(id);
    let directory = Directory::new(&case);
    initialize(&directory, false);
    for command in ["validate", "plan"] {
        let output = run(&directory, &directory.root, &[command]);
        assert_eq!(
            output.status.code().map(i64::from),
            case["expected"]["validate_exit"].as_i64(),
            "{id} {command}: {output:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            case["expected"]["validate_stderr"].as_str().unwrap(),
            "{id} {command}"
        );
    }
}

macro_rules! round5_case {
    ($name:ident) => {
        #[test]
        fn $name() {
            check_round5_case(stringify!($name));
        }
    };
}

round5_case!(known_alias_leaf);
round5_case!(known_annotation_leaf);
round5_case!(known_upper_leaf);
round5_case!(known_list_leaf);
round5_case!(known_invalid_leaf);
// carina#4646 tracks a known sibling masking this unknown union leaf.
round5_case!(unknown_union_leaf);
// carina#4643 tracks binding-use validation for a bare let name.
round5_case!(binding_alias_still_accepted);
// carina#4643 also tracks forwarded arguments admitted through a binding.
round5_case!(forwarded_argument_still_accepted);

fn check_round6_case(id: &str) {
    let case = fixture::round6_case(id);
    let directory = Directory::new(&case);
    initialize(&directory, true);
    for command in ["validate", "plan"] {
        let output = run(&directory, &directory.root, &[command]);
        assert_eq!(
            output.status.code().map(i64::from),
            case["expected"]["validate_exit"].as_i64(),
            "{id} {command}: {output:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            case["expected"]["validate_stderr"].as_str().unwrap(),
            "{id} {command}"
        );
        if case["status"] == "unchanged" {
            let main = &case["main"][command];
            assert_eq!(output.status.code().map(i64::from), main["exit"].as_i64());
            assert_stream_eq(
                &output.stdout,
                main["stdout"].as_str().unwrap(),
                &format!("{id} {command} stdout"),
            );
            assert_stream_eq(
                &output.stderr,
                main["stderr"].as_str().unwrap(),
                &format!("{id} {command} stderr"),
            );
        }
    }
}

macro_rules! round6_case {
    ($name:ident) => {
        #[test]
        fn $name() {
            check_round6_case(stringify!($name));
        }
    };
}

round6_case!(round6_known_struct_conditional_then);
round6_case!(round6_known_struct_coalesce);
round6_case!(round6_known_struct_conditional_else);
round6_case!(round6_known_struct_conditional_builtin);
round6_case!(round6_known_struct_alias_conditional_then);
round6_case!(round6_known_struct_alias_coalesce);
round6_case!(round6_known_list_conditional_then);
round6_case!(round6_known_list_coalesce);
round6_case!(round6_known_map_conditional_then);
round6_case!(round6_known_alone_conditional_then);
round6_case!(round6_known_alone_coalesce);
round6_case!(round6_known_alone_conditional_else);
round6_case!(round6_known_alone_conditional_builtin);
round6_case!(round6_known_alone_alias_conditional_then);
round6_case!(round6_known_alone_alias_coalesce);
round6_case!(round6_selected_unknown_struct);
round6_case!(round6_unknown_typed_selected);
round6_case!(round6_unknown_typed_selected_alias_condition);

fn check_round8_case(id: &str) {
    let case = if id.starts_with("round9_") {
        fixture::round9_case(id)
    } else {
        fixture::round8_case(id)
    };
    let directory = Directory::new(&case);
    initialize(&directory, true);
    // Keep both results in red evidence even when validate differs from main.
    let outputs =
        ["validate", "plan"].map(|command| (command, run(&directory, &directory.root, &[command])));
    for (command, output) in &outputs {
        assert_eq!(
            output.status.code().map(i64::from),
            case["expected"]["validate_exit"].as_i64(),
            "{id} {command}: {outputs:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            case["expected"]["validate_stderr"].as_str().unwrap(),
            "{id} {command}"
        );
        if case["status"] != "new_rejection" {
            let main = &case["main"][command];
            assert_eq!(output.status.code().map(i64::from), main["exit"].as_i64());
            assert_stream_eq(
                &output.stdout,
                main["stdout"].as_str().unwrap(),
                &format!("{id} {command} stdout"),
            );
        }
    }
}

macro_rules! round8_case {
    ($name:ident) => {
        #[test]
        fn $name() {
            check_round8_case(stringify!($name));
        }
    };
}

round8_case!(round8_known_struct_selected_lower);
round8_case!(round8_known_struct_lower_conditional);
round8_case!(round8_known_struct_selected_cidr_subnet);
round8_case!(round8_known_struct_lower_coalesce);
round8_case!(round8_known_struct_indexed_lower_alias);
round8_case!(round8_known_struct_bare_lower_alias);
round8_case!(round8_known_list_lower_alias);
round8_case!(round8_known_map_lower_alias);
round8_case!(round8_known_literal_union_lower_conditional);
round8_case!(round8_all_unknown_list);
round8_case!(round8_all_unknown_map);
round8_case!(round8_all_unknown_struct);
// carina#4646 tracks these accepted containers with unknown leaves.
round8_case!(round8_mixed_known_struct_argument);
round8_case!(round8_mixed_known_struct_annotation);
round8_case!(round8_mixed_known_list);
round8_case!(round8_mixed_known_map);
round8_case!(round8_mixed_known_union_sibling);
round8_case!(round8_known_invalid_struct_selected_lower);

round8_case!(round9_selected_empty_list);
round8_case!(round9_selected_empty_map);
round8_case!(round9_selected_empty_list_in_unknown_struct);

macro_rules! round6_widened_case {
    ($name:ident) => {
        #[test]
        fn $name() {
            for annotation in [false, true] {
                check_review_case(&fixture::round6_widened_case(stringify!($name), annotation));
            }
        }
    };
}

round6_widened_case!(round6_widened_cidr_union);
round6_widened_case!(round6_widened_mixed_union);
round6_widened_case!(round6_widened_literal_prefix_union);

#[test]
fn typed_cidr_export_interpolation_still_loses_its_refinement() {
    check_review_case(&fixture::review_case(
        "Ipv4Cidr",
        Some("String"),
        r#""${up.c}""#,
        false,
    ));
}

#[test]
fn recovery_boundaries_keep_main_streams_with_and_without_applied_state() {
    let goldens: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/module_boundary_type_promises/recovery-main.json"
    ))
    .unwrap();
    let mut failures = Vec::new();
    for id in ["2-1", "2-13", "5-5"] {
        let case = fixture::case(id);
        let directory = Directory::new(&case);
        initialize(&directory, true);
        for applied in [false, true] {
            if applied {
                for (file, source) in case["files"].as_object().unwrap() {
                    directory.write(
                        file,
                        &source
                            .as_str()
                            .unwrap()
                            .replace(r#""${''}${up.s}""#, "'10.0.0.0/16'")
                            .replace(r#""${''}${input}""#, "'10.0.0.0/16'")
                            .replace(r#""${''}${a}""#, "'10.0.0.0/16'"),
                    );
                }
                let output = run(&directory, &directory.root, &["apply", "--auto-approve"]);
                assert!(output.status.success(), "seed {id}: {output:?}");
                for (file, source) in case["files"].as_object().unwrap() {
                    directory.write(file, source.as_str().unwrap());
                }
            }
            let state_path = directory.root.join("carina.state.json");
            if applied {
                // Apply can flush intermediate progress. Fix the input snapshot's
                // serial, so the measured main recovery streams are deterministic.
                let mut state: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
                state["serial"] = 2.into();
                std::fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
            }
            let before = std::fs::read(&state_path).ok();
            for args in [
                &["state", "refresh"][..],
                &["destroy", "--auto-approve"][..],
            ] {
                if let Some(before) = &before {
                    std::fs::write(&state_path, before).unwrap();
                }
                let output = run(&directory, &directory.root, args);
                let key = format!(
                    "{} {}",
                    if applied { "True" } else { "False" },
                    args.join(" ")
                );
                let actual = serde_json::json!({"exit": output.status.code(), "stdout": String::from_utf8_lossy(&output.stdout), "stderr": String::from_utf8_lossy(&output.stderr)});
                let mut normalized_actual = actual.clone();
                let mut normalized_expected = goldens[id][&key].clone();
                if args == ["state", "refresh"] {
                    // Preserve the main recording; successful refresh now reports lock release.
                    normalized_expected["stdout"] = format!(
                        "{}  ✓ Lock released\n",
                        normalized_expected["stdout"].as_str().unwrap()
                    )
                    .into();
                }
                for output in [&mut normalized_actual, &mut normalized_expected] {
                    for stream in ["stdout", "stderr"] {
                        output[stream] = normalize_stream(output[stream].as_str().unwrap()).into();
                    }
                }
                if normalized_actual != normalized_expected {
                    failures.push(format!(
                        "{id} {key}: expected {normalized_expected}; actual {normalized_actual}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn mixed_struct_boundaries_still_accepted() {
    // carina#4646 tracks the unchecked unknown CIDR field.
    for (declared, value) in [
        (
            "struct { cidr: Ipv4Cidr, n: Int }",
            r#"{ cidr = "${''}${up.s}", n = 1 }"#,
        ),
        (
            "struct { cidr: Ipv4Cidr, other: String }",
            r#"{ cidr = "${''}${up.s}", other = 'x' }"#,
        ),
    ] {
        for annotation in [false, true] {
            check_review_case(&fixture::review_case(declared, None, value, annotation));
        }
    }
}

#[test]
fn union_boundaries_prefer_proven_members_in_both_orders() {
    for declared in ["Ipv4Cidr | String", "String | Ipv4Cidr"] {
        for annotation in [false, true] {
            check_review_case(&fixture::review_case(
                declared,
                None,
                r#""${''}${up.s}""#,
                annotation,
            ));
        }
    }
}

#[test]
fn union_boundary_without_a_proven_member_is_unproven() {
    for annotation in [false, true] {
        check_review_case(&fixture::review_case(
            "Ipv4Cidr | Int",
            Some("String | Int"),
            r#""${''}${up.s}""#,
            annotation,
        ));
    }
}

#[test]
fn additional_expression_shapes_and_untyped_functions_keep_their_contracts() {
    for value in [
        r#"["${up.s}"][0]"#,
        r#""${up.s}" ?? '10.0.0.0/16'"#,
        r#"if flag { "${up.s}" } else { '10.0.0.0/16' }"#,
        "up.s |> lower()",
    ] {
        check_review_case(&fixture::review_case(
            "Ipv4Cidr",
            Some("String"),
            value,
            false,
        ));
    }
    // carina#4642 tracks the still-accepted result of an untyped function.
    let mut case = fixture::review_case("Ipv4Cidr", None, "f(up.s)", false);
    let source = case["files"]["main.crn"].as_str().unwrap();
    case["files"]["main.crn"] = format!("fn f(x) {{ \"${{x}}\" }}\n{source}").into();
    check_review_case(&case);
}

#[test]
fn imported_annotation_reference_finding_suppresses_the_promise_like_lsp() {
    let directory = Directory::new(&fixture::case("1-1"));
    directory.write(
        "main.crn",
        "let child = use { source = './child' }\nlet m = child {}\n",
    );
    directory.write("child/main.crn", "let src = mock.test.resource { name = 'src' }\nattributes { out: Ipv4Cidr = \"${src.absent}\" }\n");
    initialize(&directory, false);
    for command in ["validate", "plan"] {
        let output = run(&directory, &directory.root, &[command]);
        assert_eq!(output.status.code(), Some(1));
        assert!(promise_messages(&output).is_empty(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "Error: child: attribute 'out': unknown attribute 'absent' on 'src' in reference src.absent Did you mean 'parent'?\n"
        );
    }
}

macro_rules! table_case {
    ($name:ident, $id:literal) => {
        #[test]
        fn $name() {
            check_case($id);
        }
    };
}

#[test]
fn mixed_known_invalid_and_unknown_list_keeps_existing_error_alone() {
    for annotation in [false, true] {
        let case = fixture::case("4-5");
        let directory = Directory::new(&case);
        let value = r#"['bad-id', "${''}${src.identifier}"]"#;
        let expected = if annotation {
            directory.write(
                "main.crn",
                "let child = use { source = './child' }\nlet m = child {}\n",
            );
            directory.write("child/main.crn", &format!("let src = mock.test.resource {{ name = 'src' }}\nattributes {{ out: list(Ipv4Cidr) = {value} }}\n"));
            "Error: child: attribute 'out': at list element 0: expected Ipv4Cidr, got string 'bad-id': Validation failed: Invalid CIDR format 'bad-id': expected IP/prefix\n"
        } else {
            directory.write("main.crn", &format!("let src = mock.test.resource {{ name = 'src' }}\nlet child = use {{ source = './child' }}\nlet m = child {{ a = {value} }}\n"));
            "Error: main.crn at line 3\nError: module call 'm': argument 'a': at list element 0: expected Ipv4Cidr, got string 'bad-id': Validation failed: Invalid CIDR format 'bad-id': expected IP/prefix\n"
        };
        initialize(&directory, false);
        for command in ["validate", "plan"] {
            let output = run(&directory, &directory.root, &[command]);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert_eq!(String::from_utf8(output.stderr).unwrap(), expected);
        }
    }
}

fn promise_messages(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.contains("so validate cannot prove it fits"))
        .map(str::to_owned)
        .collect()
}

#[test]
fn repeated_calls_report_once_per_authored_argument() {
    let case = fixture::case("4-2");
    let directory = Directory::new(&case);
    let source = case["files"]["main.crn"].as_str().unwrap();
    directory.write(
        "main.crn",
        &format!(
            "{source}{}",
            source.lines().last().unwrap().replace("let m =", "let n =") + "\n"
        ),
    );
    initialize(&directory, false);
    for command in ["validate", "plan"] {
        let output = run(&directory, &directory.root, &[command]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let findings = promise_messages(&output);
        assert_eq!(findings.len(), 2, "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).lines().count(),
            2,
            "{output:?}"
        );
        for (line, name) in [(3, "m"), (4, "n")] {
            assert!(
                findings.iter().any(|finding| finding.contains(&format!(
                    "./main.crn:{line}:21: module call '{name}': argument 'a'"
                ))),
                "{findings:?}"
            );
        }
    }
}

#[test]
fn repeated_module_instances_report_attribute_declaration_once() {
    let case = fixture::case("2-13");
    let directory = Directory::new(&case);
    let source = case["files"]["main.crn"].as_str().unwrap();
    directory.write(
        "main.crn",
        &format!("{source}let n = child {{ input = 'bad-id' }}\n"),
    );
    initialize(&directory, false);
    for command in ["validate", "plan"] {
        let output = run(&directory, &directory.root, &[command]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            case["expected"]["validate_stderr"].as_str().unwrap()
        );
    }
}

#[test]
fn nested_authored_call_is_reported_once_across_instances() {
    let case = fixture::case("5-5");
    let directory = Directory::new(&case);
    let source = case["files"]["main.crn"].as_str().unwrap();
    directory.write(
        "main.crn",
        &format!("{source}let n = child {{ a = up.s }}\n"),
    );
    initialize(&directory, true);
    for command in ["validate", "plan"] {
        let output = run(&directory, &directory.root, &[command]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            case["expected"]["validate_stderr"].as_str().unwrap()
        );
    }
}

#[test]
fn unrelated_unknown_attribute_is_reported_alongside_boundary() {
    for id in ["4-2", "2-13"] {
        let case = fixture::case(id);
        let directory = Directory::new(&case);
        directory.write(
            "unrelated.crn",
            "mock.test.resource { name = 'unrelated' unexpected_attribute = true }\n",
        );
        initialize(&directory, false);
        for command in ["validate", "plan"] {
            let output = run(&directory, &directory.root, &[command]);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert_eq!(promise_messages(&output).len(), 1, "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("Unknown attribute 'unexpected_attribute'"),
                "{output:?}"
            );
        }
    }
}

#[test]
fn deferred_builtin_constructions_use_the_same_declared_boundaries() {
    for (expression, declared, actual) in [
        ("cidr_subnet(x, 1, 0)", "Ipv4Cidr", "String"),
        ("join('', [x])", "Ipv4Cidr", "String"),
        ("lower(x)", "Ipv4Cidr", "String"),
        ("replace('a', 'b', x)", "Ipv4Cidr", "String"),
        ("trim(x)", "Ipv4Cidr", "String"),
        ("upper(x)", "Ipv4Cidr", "String"),
        ("split(',', x)", "list(Ipv4Cidr)", "list(String)"),
        ("split(',', x)[0]", "Ipv4Cidr", "String"),
        ("x |> upper()", "Ipv4Cidr", "String"),
        ("upper(join('', [x]))", "Ipv4Cidr", "String"),
        ("[join('', [x])]", "list(Ipv4Cidr)", "list(String)"),
        ("{ k = upper(x) }", "map(Ipv4Cidr)", "map(String)"),
    ] {
        for annotation in [false, true] {
            let directory = Directory::new(&fixture::case("4-2"));
            let (position, repair, location) = if annotation {
                directory.write(
                    "main.crn",
                    "let child = use { source = './child' }\nlet m = child { x = '10.0.0.0/16' }\n",
                );
                directory.write("child/main.crn", &format!("arguments {{ x: String }}\nattributes {{ out: {declared} = {expression} }}\n"));
                (
                    "attribute 'out'",
                    "attribute",
                    format!(
                        "./child/main.crn:2:{}",
                        format!("attributes {{ out: {declared} = ").len() + 1
                    ),
                )
            } else {
                directory.write("main.crn", &format!("let src = mock.test.resource {{ name = 'src' }}\nlet x = src.identifier\nlet child = use {{ source = './child' }}\nlet m = child {{ a = {expression} }}\n"));
                directory.write(
                    "child/main.crn",
                    &format!("arguments {{ a: {declared} }}\n"),
                );
                (
                    "module call 'm': argument 'a'",
                    "argument",
                    "./main.crn:4:21".to_owned(),
                )
            };
            initialize(&directory, false);
            let message = format!(
                "{position} is declared as {declared}, but its value has type {actual}, so validate cannot prove it fits. Pass a value known at validate, or declare the {repair} as {actual} and let the resource attribute that receives it check the value."
            );
            let validate = run(&directory, &directory.root, &["validate"]);
            let plan = run(&directory, &directory.root, &["plan"]);
            assert_eq!(
                validate.status.code(),
                Some(1),
                "{expression}, annotation={annotation}: {validate:?}"
            );
            assert_eq!(
                plan.status.code(),
                Some(1),
                "{expression}, annotation={annotation}: {plan:?}"
            );
            assert_eq!(promise_messages(&validate).len(), 1, "{validate:?}");
            assert_eq!(
                String::from_utf8_lossy(&validate.stderr),
                format!("Error: {location}: {message}\n")
            );
            assert_eq!(
                plan.stderr, validate.stderr,
                "{expression}, annotation={annotation}"
            );
        }
    }
}

table_case!(unchanged_1_1, "1-1");
table_case!(unchanged_1_2, "1-2");
table_case!(unchanged_1_3, "1-3");
table_case!(unchanged_1_4, "1-4");
table_case!(unchanged_1_5, "1-5");
table_case!(unchanged_1_6, "1-6");
table_case!(new_rejection_2_1, "2-1");
table_case!(new_rejection_2_2, "2-2");
table_case!(new_rejection_2_3, "2-3");
table_case!(new_rejection_2_4, "2-4");
table_case!(new_rejection_2_5, "2-5");
table_case!(new_rejection_2_6, "2-6");
table_case!(new_rejection_2_7, "2-7");
table_case!(new_rejection_2_8, "2-8");
table_case!(unchanged_2_9, "2-9");
table_case!(unchanged_2_10, "2-10");
table_case!(unchanged_2_11, "2-11");
table_case!(unchanged_2_12, "2-12");
table_case!(new_rejection_2_13, "2-13");
table_case!(new_rejection_2_14, "2-14");
table_case!(new_rejection_2_15, "2-15");
table_case!(unchanged_3_1, "3-1");
table_case!(unchanged_3_2, "3-2");
table_case!(unchanged_3_3, "3-3");
table_case!(unchanged_3_4, "3-4");
table_case!(unchanged_3_9, "3-9");
table_case!(unchanged_3_5, "3-5");
table_case!(unchanged_3_6, "3-6");
table_case!(inferred_schema_string_fits_function_cidr_parameter, "3-8");
table_case!(unchanged_4_1, "4-1");
table_case!(new_rejection_4_2, "4-2");
table_case!(new_rejection_4_3, "4-3");
table_case!(unchanged_4_4, "4-4");
table_case!(new_rejection_4_5, "4-5");
table_case!(unchanged_4_6, "4-6");
table_case!(new_rejection_4_7, "4-7");
table_case!(new_rejection_4_8, "4-8");
table_case!(unchanged_4_9, "4-9");
table_case!(unchanged_4_10, "4-10");
table_case!(unchanged_4_11, "4-11");
table_case!(unchanged_5_1, "5-1");
table_case!(unchanged_5_2, "5-2");
table_case!(unchanged_5_3, "5-3");
table_case!(unchanged_5_4, "5-4");
table_case!(new_rejection_5_5, "5-5");
