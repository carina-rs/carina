//! Directory-level name-resolution regressions for init's checked backend slice.

use carina_core::{
    EnvironmentSnapshot,
    config_loader::{ConfigurationLoadFailureKind, load_init_configuration_report},
    parser::InitConfiguration,
    paths::ResolvedPath,
    resource::{ConcreteValue, Value},
};

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    for (name, source) in files {
        std::fs::write(directory.path().join(name), source).unwrap();
    }
    directory
}

fn load(files: &[(&str, &str)]) -> InitConfiguration {
    let directory = project(files);
    load_init_configuration_report(
        &ResolvedPath::new(directory.path()).unwrap(),
        &EnvironmentSnapshot::empty(),
    )
    .unwrap()
}

fn assert_path(files: &[(&str, &str)], expected: &str) {
    let loaded = load(files);
    let backend = loaded.backend().unwrap();
    assert_eq!(backend.backend_type, "local");
    carina_core::assert_differ_eq!(
        backend.attributes["path"].as_value(),
        &Value::Concrete(ConcreteValue::String(expected.into())),
    );
    assert!(backend.attribute_spans.contains_key("path"));
}

#[test]
fn minimal_provider_headers_load_without_a_backend() {
    for (source, binding) in [
        ("provider mock {}", None),
        ("let named = provider mock {}", Some("named")),
    ] {
        let loaded = load(&[("main.crn", source)]);
        assert_eq!(loaded.providers().len(), 1);
        assert_eq!(loaded.providers()[0].name(), "mock");
        assert_eq!(loaded.providers()[0].binding(), binding);
        assert!(loaded.backend().is_none());
    }
}

#[test]
fn empty_backend_has_no_attributes() {
    let loaded = load(&[("backend.crn", "backend local {}")]);
    let backend = loaded.backend().unwrap();
    assert_eq!(backend.backend_type, "local");
    assert!(backend.attributes.is_empty());
    assert!(backend.attribute_spans.is_empty());
}

#[test]
fn backend_let_in_another_file() {
    assert_path(
        &[
            ("backend.crn", "backend local { path = location }"),
            ("values.crn", "let location = 'sibling.json'"),
        ],
        "sibling.json",
    );
}

#[test]
fn backend_namespaced_enum_identifiers_match_the_whole_loader() {
    use carina_core::{
        config_loader::load_configuration_for_bootstrap_report, parser::ProviderContext,
        schema::SchemaRegistry,
    };

    for (declaration, expression, expected) in [
        ("", "aws.Region.ap_northeast_1", "aws.Region.ap_northeast_1"),
        ("", "Region.ap_northeast_1", "Region.ap_northeast_1"),
        (
            "",
            "aws.s3.VersioningStatus.Enabled",
            "aws.s3.VersioningStatus.Enabled",
        ),
        (
            "",
            "awscc.ec2.Vpc.InstanceTenancy.default",
            "awscc.ec2.Vpc.InstanceTenancy.default",
        ),
        (
            "",
            "awscc.ec2.vpn_gateway.Type.ipsec.1",
            "awscc.ec2.vpn_gateway.Type.ipsec.1",
        ),
        (
            "",
            "aws.iam.PolicyDocument.Version.2012_10_17",
            "aws.iam.PolicyDocument.Version.2012_10_17",
        ),
        (
            "let selected = aws.Region.ap_northeast_1",
            "selected",
            "aws.Region.ap_northeast_1",
        ),
        (
            "fn selected() { aws.Region.ap_northeast_1 }",
            "selected()",
            "aws.Region.ap_northeast_1",
        ),
    ] {
        let directory = project(&[
            (
                "backend.crn",
                &format!(
                    "backend s3 {{ bucket = 'state' key = 'state.json' region = {expression} }}"
                ),
            ),
            ("values.crn", declaration),
        ]);
        let path = ResolvedPath::new(directory.path()).unwrap();
        let environment = EnvironmentSnapshot::empty();
        let init = load_init_configuration_report(&path, &environment).unwrap();
        let whole = load_configuration_for_bootstrap_report(
            &path,
            &ProviderContext::new(environment),
            &SchemaRegistry::new(),
        )
        .unwrap();
        carina_core::assert_differ_eq!(
            init.backend().unwrap().attributes["region"].as_value(),
            &Value::Concrete(ConcreteValue::enum_identifier(expected)),
            "{declaration}; region = {expression}",
        );
        assert_eq!(
            serde_json::to_value(init.backend()).unwrap(),
            serde_json::to_value(whole.parsed.backend.as_ref()).unwrap(),
            "{declaration}; region = {expression}",
        );
    }
}

#[test]
fn lexical_bindings_take_precedence_over_namespaced_enum_literals() {
    assert_path(
        &[
            (
                "backend.crn",
                "backend local { path = aws.Region.ap_northeast_1 }",
            ),
            (
                "values.crn",
                "let aws = { Region = { ap_northeast_1 = 'binding.json' } }",
            ),
        ],
        "binding.json",
    );
    assert_path(
        &[
            (
                "backend.crn",
                "backend local { path = location({ Region = { ap_northeast_1 = 'parameter.json' } }) }",
            ),
            (
                "function.crn",
                "fn location(aws) { aws.Region.ap_northeast_1 }",
            ),
            ("a.crn", "let aws = 'a'"),
            ("b.crn", "let aws = 'b'"),
        ],
        "parameter.json",
    );
    assert_backend_error(
        &[
            (
                "backend.crn",
                "backend local { path = aws.Region.ap_northeast_1 }",
            ),
            ("a.crn", "let aws = 'a'"),
            ("b.crn", "let aws = 'b'"),
        ],
        "duplicate binding 'aws': declared in a.crn and b.crn",
    );
    assert_backend_error(
        &[
            (
                "backend.crn",
                "backend local { path = aws.Region.ap_northeast_1 }",
            ),
            (
                "values.crn",
                "let aws = mock.test.Thing { name = 'literal' }",
            ),
        ],
        "reference 'aws.Region.ap_northeast_1'",
    );
}

#[test]
fn backend_let_chain_crosses_four_files_in_reverse_dependency_order() {
    assert_path(
        &[
            ("a.crn", "backend local { path = first }"),
            ("b.crn", "let first = second"),
            ("c.crn", "let second = third"),
            ("d.crn", "let third = fourth"),
            ("e.crn", "let fourth = 'chain.json'"),
        ],
        "chain.json",
    );
}

#[test]
fn backend_function_calls_sibling_function_with_literal_argument() {
    assert_path(
        &[
            ("backend.crn", "backend local { path = outer() }"),
            ("outer.crn", "fn outer() { inner('functions') }"),
            ("inner.crn", "fn inner(value) { \"${value}.json\" }"),
        ],
        "functions.json",
    );
}

#[test]
fn backend_function_body_does_not_see_root_lets() {
    assert_backend_validation_error(
        &[
            ("backend.crn", "backend local { path = f() }"),
            ("function.crn", "fn f() { base }"),
            ("values.crn", "let base = 'b'"),
        ],
        "Invalid attribute 'path' for backend type 'local': Validation failed: unresolved enum identifier `base` survived canonicalization",
    );
}

#[test]
fn backend_sibling_function_argument_does_not_see_root_lets() {
    assert_backend_error(
        &[
            ("backend.crn", "backend local { path = outer() }"),
            ("outer.crn", "fn outer() { inner(prefix) }"),
            ("inner.crn", "fn inner(value) { \"${value}.json\" }"),
            ("values.crn", "let prefix = 'functions'"),
        ],
        "backend local attribute 'path': the backend value must be known and public before init",
    );
}

#[test]
fn backend_call_resolves_function_before_same_named_let() {
    assert_path(
        &[(
            "main.crn",
            "let f = 'x' fn f() { 'a.json' } backend local { path = f() }",
        )],
        "a.json",
    );
}

#[test]
fn function_parameter_shadows_duplicated_root_let() {
    assert_path(
        &[
            (
                "backend.crn",
                "backend local { path = identity(path) } let path = 'parameter.json'",
            ),
            ("function.crn", "fn identity(duplicated) { duplicated }"),
            ("a.crn", "let duplicated = 'a'"),
            ("b.crn", "let duplicated = 'b'"),
        ],
        "parameter.json",
    );
}

#[test]
fn function_and_if_locals_shadow_duplicated_root_lets() {
    assert_path(
        &[
            ("backend.crn", "backend local { path = location() }"),
            (
                "function.crn",
                "fn location() { let duplicate = 'local' if true { let duplicate = \"${duplicate}.json\" duplicate } else { let duplicate = 'else.json' duplicate } }",
            ),
            ("a.crn", "let duplicate = 'a'"),
            ("b.crn", "let duplicate = 'b'"),
        ],
        "local.json",
    );
}

#[test]
fn backend_ordinary_lets_keep_map_list_interpolation_and_call_semantics() {
    assert_path(
        &[
            ("backend.crn", "backend local { path = paths.selected[0] }"),
            (
                "values.crn",
                "let paths = { selected = [\"${prefix}.json\"] }",
            ),
            ("prefix.crn", "let prefix = replace('-', '_', 'map-value')"),
        ],
        "map_value.json",
    );
}

#[test]
fn backend_lets_keep_direct_pipe_call_semantics() {
    assert_path(
        &[
            ("backend.crn", "backend local { path = location }"),
            (
                "values.crn",
                "let location = 'pipe-value.json' |> replace('-', '_')",
            ),
        ],
        "pipe_value.json",
    );
}

#[test]
fn nested_map_block_locals_shadow_root_duplicates() {
    assert_path(
        &[
            (
                "backend.crn",
                "backend local { path = paths.nested[0].selected }",
            ),
            (
                "values.crn",
                "let paths = { nested { let duplicate = 'nested.json' selected = duplicate } }",
            ),
            ("a.crn", "let duplicate = 'a'"),
            ("b.crn", "let duplicate = 'b'"),
        ],
        "nested.json",
    );
}

fn assert_backend_error(files: &[(&str, &str)], expected: &str) {
    let directory = project(files);
    let failure = load_init_configuration_report(
        &ResolvedPath::new(directory.path()).unwrap(),
        &EnvironmentSnapshot::empty(),
    )
    .unwrap_err();
    assert_eq!(failure.kind(), ConfigurationLoadFailureKind::BackendInput);
    assert!(failure.to_string().contains(expected), "{failure}");
    assert!(!directory.path().join(".carina").exists());
    assert!(!directory.path().join("carina-providers.lock").exists());
    assert!(!directory.path().join("carina-backend.lock").exists());
}

fn assert_backend_validation_error(files: &[(&str, &str)], expected: &str) {
    use carina_core::{
        config_loader::load_configuration_for_bootstrap_report, parser::ProviderContext,
        schema::SchemaRegistry, validation::admission::configuration::backend,
    };

    let directory = project(files);
    let path = ResolvedPath::new(directory.path()).unwrap();
    let environment = EnvironmentSnapshot::empty();
    let init = load_init_configuration_report(&path, &environment).unwrap();
    let whole = load_configuration_for_bootstrap_report(
        &path,
        &ProviderContext::new(environment),
        &SchemaRegistry::new(),
    )
    .unwrap();
    // Init admits the evaluated backend through the same boundary as validate/plan.
    for error in [
        backend::admit(init.backend().unwrap()).unwrap_err(),
        backend::admit(whole.parsed.backend.as_ref().unwrap()).unwrap_err(),
    ] {
        assert_eq!(error.to_string(), expected);
    }
}

#[test]
fn backend_direct_env_error_keeps_the_attribute_location_and_builtin_prefix() {
    let directory = project(&[("main.crn", "backend local { path = env('ZZ_UNSET_X') }")]);
    let error = load_init_configuration_report(
        &ResolvedPath::new(directory.path()).unwrap(),
        &EnvironmentSnapshot::empty(),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ConfigurationLoadFailureKind::BackendInput);
    assert_eq!(
        error.to_string(),
        format!(
            "{}:1:17: Invalid expression at line 1: env(): environment variable 'ZZ_UNSET_X' is not set",
            directory.path().join("main.crn").display(),
        ),
    );
}

#[test]
fn backend_function_env_error_keeps_the_function_location() {
    use carina_core::{
        config_loader::load_configuration_for_bootstrap_report, parser::ProviderContext,
        schema::SchemaRegistry,
    };

    for (expression, functions, declaration) in [
        ("loc()", "fn loc() { env('NOPE_X') }", ""),
        ("a()", "fn a() { b() }\nfn b() { env('NOPE_X') }", ""),
        ("p", "fn loc() { env('NOPE_X') }", "let p = loc()"),
    ] {
        let directory = project(&[
            (
                "backend.crn",
                &format!("backend local {{ path = {expression} }}"),
            ),
            ("f.crn", functions),
            ("values.crn", declaration),
        ]);
        let path = ResolvedPath::new(directory.path()).unwrap();
        let environment = EnvironmentSnapshot::empty();
        let expected = load_configuration_for_bootstrap_report(
            &path,
            &ProviderContext::new(environment.clone()),
            &SchemaRegistry::new(),
        )
        .err()
        .expect("the full loader must report the missing environment variable")
        .to_string();
        let error = load_init_configuration_report(&path, &environment).unwrap_err();
        assert_eq!(error.kind(), ConfigurationLoadFailureKind::BackendInput);
        let rendered = error.to_string();
        assert_eq!(rendered, expected, "path = {expression}");
        assert!(!rendered.contains("backend.crn"), "{rendered}");
    }
}

#[test]
fn backend_let_env_error_is_reported_once_at_the_backend_attribute() {
    let directory = project(&[
        ("backend.crn", "backend local { path = p }"),
        ("paths.crn", "\n            let p = env('P')\n"),
    ]);
    let error = load_init_configuration_report(
        &ResolvedPath::new(directory.path()).unwrap(),
        &EnvironmentSnapshot::empty(),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ConfigurationLoadFailureKind::BackendInput);
    let rendered = error.to_string();
    assert!(
        rendered.starts_with(&format!(
            "{}:1:17: ",
            directory.path().join("backend.crn").display(),
        )),
        "{rendered}",
    );
    assert!(
        rendered.contains("env(): environment variable 'P' is not set"),
        "{rendered}",
    );
    assert!(!rendered.contains("paths.crn"), "{rendered}");
}

#[test]
fn inline_provider_expressions_are_rejected_in_the_backend_closure() {
    for source in [
        "backend local { path = provider mock {} }",
        "let location = { value = provider mock {} } backend local { path = location.value }",
        "fn location(): String { provider mock {} } backend local { path = location() }",
    ] {
        assert_backend_error(&[("backend.crn", source)], "reference 'provider mock'");
    }
}

#[test]
fn for_bodies_are_structural_and_cannot_produce_backend_values() {
    // The grammar admits `for` in expressions, but its body must produce a
    // resource, read or module call; there is no value comprehension form.
    assert_backend_error(
        &[
            ("backend.crn", "backend local { path = items }"),
            (
                "values.crn",
                "let items = for item in ['x'] { let path = item mock.test.Thing { name = path } }",
            ),
        ],
        "known before apply",
    );
}

#[test]
fn closure_checks_unselected_if_and_coalesce_branches_and_optional_defaults() {
    for expression in [
        "if true { 'selected.json' } else { resource.name }",
        "'selected.json' ?? resource.name",
        "choose('selected.json')",
    ] {
        assert_backend_error(
            &[
                (
                    "backend.crn",
                    &format!("backend local {{ path = {expression} }}"),
                ),
                (
                    "functions.crn",
                    "fn choose(value = resource.name) { value }",
                ),
                (
                    "resource.crn",
                    "let resource = mock.test.Thing { name = 'literal' }",
                ),
            ],
            "reference 'resource.name'",
        );
    }
}

#[test]
fn closure_checks_duplicates_and_secrets_even_in_unselected_syntax() {
    for expression in [
        "if true { 'selected.json' } else { duplicate }",
        "'selected.json' ?? duplicate",
    ] {
        assert_backend_error(
            &[
                (
                    "backend.crn",
                    &format!("backend local {{ path = {expression} }}"),
                ),
                ("a.crn", "let duplicate = 'a'"),
                ("b.crn", "let duplicate = 'b'"),
            ],
            "duplicate binding 'duplicate': declared in a.crn and b.crn",
        );
    }
    for expression in [
        "if true { 'selected.json' } else { protected }",
        "'selected.json' ?? protected",
    ] {
        assert_backend_error(
            &[
                (
                    "backend.crn",
                    &format!("backend local {{ path = {expression} }}"),
                ),
                ("values.crn", "let protected = decrypt('PRIVATE_CANARY')"),
            ],
            "[secret-position]",
        );
    }
}

#[test]
fn unknown_backend_identifiers_are_rejected_instead_of_becoming_enum_values() {
    for (expression, reference) in [
        ("missing", "missing"),
        ("missing.path", "missing.path"),
        ("missing[0]", "missing[0]"),
        ("missing [ 0 ] . path", "missing [ 0 ] . path"),
        ("missing.path[0].value", "missing.path[0].value"),
        ("missing('x')", "missing"),
        ("aws.region.ap_northeast_1", "aws.region.ap_northeast_1"),
        (
            "aws.Region.ap_northeast_1[0]",
            "aws.Region.ap_northeast_1[0]",
        ),
    ] {
        for suffix in [" ", "  \n\t", " /* trailing comment */ "] {
            assert_backend_error(
                &[(
                    "backend.crn",
                    &format!("backend local {{ path = {expression}{suffix}}}"),
                )],
                &format!(
                    "reference '{reference}' cannot be used; the backend value must be known before apply"
                ),
            );
        }
    }
}

#[test]
fn syntax_then_loading_literals_then_backend_closure_determine_error_precedence() {
    let directory = project(&[
        ("a.crn", "provider mock { version = invalid }"),
        ("b.crn", "backend local { path = missing }"),
        ("z.crn", "let broken = ["),
    ]);
    let path = ResolvedPath::new(directory.path()).unwrap();
    let syntax = load_init_configuration_report(&path, &EnvironmentSnapshot::empty()).unwrap_err();
    assert!(syntax.to_string().contains("z.crn"), "{syntax}");
    assert!(!syntax.to_string().contains("must be a string literal"));
    std::fs::write(directory.path().join("z.crn"), "let unused = 1 + 'bad'").unwrap();
    let literal = load_init_configuration_report(&path, &EnvironmentSnapshot::empty()).unwrap_err();
    assert!(
        literal
            .to_string()
            .contains("'version' must be a string literal"),
        "{literal}"
    );
    std::fs::write(directory.path().join("a.crn"), "provider mock {}").unwrap();
    let backend = load_init_configuration_report(&path, &EnvironmentSnapshot::empty()).unwrap_err();
    assert_eq!(backend.kind(), ConfigurationLoadFailureKind::BackendInput);
    assert!(
        backend.to_string().contains("reference 'missing'"),
        "{backend}"
    );
}

#[test]
fn tracked_backend_directories_match_the_whole_bootstrap_loader() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;
    use std::process::Command;

    use carina_core::{
        config_loader::load_configuration_for_bootstrap_report,
        parser::{ConfigurationBlock, ProviderContext, parse_syntax_inventory},
        resource::knowledge::KnowledgeContext,
        schema::SchemaRegistry,
        value::format_value_user_facing,
    };

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    // Walk the tracked tree, rather than maintaining an example allowlist that
    // silently omits newly added fixtures. This includes all crates' fixtures,
    // site examples and docs/examples wherever their .crn files live.
    let tracked = Command::new("git")
        .args(["ls-files", "-z", "--", "*.crn"])
        .current_dir(root)
        .output()
        .expect("list locally tracked configuration fixtures");
    assert!(
        tracked.status.success(),
        "{}",
        String::from_utf8_lossy(&tracked.stderr)
    );
    let mut directories = BTreeSet::new();
    for file in tracked
        .stdout
        .split(|byte| *byte == 0)
        .filter(|file| !file.is_empty())
    {
        let file = root.join(std::str::from_utf8(file).unwrap());
        let source = std::fs::read_to_string(&file).unwrap();
        let has_backend = match parse_syntax_inventory(&source, &file) {
            Ok(inventory) => inventory
                .syntax()
                .configuration_blocks()
                .iter()
                .any(|block| *block.detail() == ConfigurationBlock::Backend),
            // Keep malformed fixtures in the baseline failure output too.
            Err(_) => source.split_whitespace().any(|token| token == "backend"),
        };
        if has_backend {
            directories.insert(file.parent().unwrap().to_path_buf());
        }
    }
    assert!(
        !directories.is_empty(),
        "the parity scan must find tracked backend blocks"
    );
    let environment = EnvironmentSnapshot::empty();
    let context = ProviderContext::new(environment.clone());
    let schemas = SchemaRegistry::new();
    let mut compared = 0;
    let mut intended_rejections = 0;
    let mut skipped = 0;
    for directory in directories {
        let label = directory.strip_prefix(root).unwrap();
        let path = ResolvedPath::new(&directory).unwrap();
        let init = load_init_configuration_report(&path, &environment);
        let whole = match load_configuration_for_bootstrap_report(&path, &context, &schemas) {
            Ok(whole) => whole,
            Err(error) => {
                // No reference value exists when the baseline rejects a
                // fixture (including intentional unrelated semantic failures).
                let init_summary = match &init {
                    Ok(init) => match init.backend() {
                        Some(backend) => {
                            let attributes = backend
                                .attributes
                                .iter()
                                .collect::<BTreeMap<_, _>>()
                                .into_iter()
                                .map(|(key, value)| {
                                    format!(" {key}={}", format_value_user_facing(value.as_value()))
                                })
                                .collect::<String>();
                            format!("init backend: {}{attributes}", backend.backend_type)
                        }
                        None => "init backend: none".into(),
                    },
                    Err(error) => format!("init error: {:?} {error}", error.kind()),
                };
                eprintln!(
                    "SKIP {}: whole bootstrap loader: {error}; {init_summary}",
                    label.display(),
                );
                skipped += 1;
                continue;
            }
        };
        let has_deferred_backend = whole.parsed.backend.as_ref().is_some_and(|backend| {
            backend.attributes.values().any(|value| {
                value
                    .as_value()
                    .knowledge(&KnowledgeContext::validation())
                    .expect("classify baseline backend attribute")
                    .into_classification()
                    .into_known()
                    .is_err()
            })
        });
        if has_deferred_backend {
            // Whole loading preserves deferred inputs for provider resolution;
            // init deliberately rejects them before that phase (D5-D7).
            let Err(error) = init else {
                panic!(
                    "{}: init accepted a deferred backend input",
                    label.display()
                );
            };
            assert_eq!(
                error.kind(),
                ConfigurationLoadFailureKind::BackendInput,
                "{}: {error}",
                label.display(),
            );
            assert!(
                error.to_string().contains("known before apply"),
                "{}: {error}",
                label.display(),
            );
            eprintln!("INTENDED-REJECT {}", label.display());
            intended_rejections += 1;
            continue;
        }
        let init = init.unwrap_or_else(|error| {
            panic!(
                "{}: init disagrees with successful whole loader: {error}",
                label.display()
            )
        });
        let expected = whole
            .parsed
            .backend
            .clone()
            .map(|backend| backend.into_expanded())
            .transpose()
            .unwrap_or_else(|error| {
                panic!(
                    "{}: baseline backend is not expanded: {error}",
                    label.display()
                )
            });
        assert_eq!(
            serde_json::to_value(init.backend()).unwrap(),
            serde_json::to_value(expected.as_ref()).unwrap(),
            "backend mismatch in {}",
            label.display(),
        );
        compared += 1;
    }
    eprintln!(
        "backend parity: {compared} directories compared; {intended_rejections} intended rejections; {skipped} baseline failures skipped"
    );
    assert!(
        compared > 0,
        "parity must compare at least one successful baseline"
    );
}

#[test]
fn optional_defaults_are_checked_but_unconsumed_env_calls_are_not_demanded() {
    assert_path(
        &[
            (
                "backend.crn",
                "backend local { path = location('provided.json') }",
            ),
            ("functions.crn", "fn location(value = fallback) { value }"),
            (
                "values.crn",
                "let fallback = env('UNSET_INIT_OPTIONAL_DEFAULT')",
            ),
        ],
        "provided.json",
    );
    assert_path(
        &[
            (
                "backend.crn",
                "backend local { path = 'provided.json' ?? fallback }",
            ),
            (
                "values.crn",
                "let fallback = env('UNSET_INIT_COALESCE_DEFAULT')",
            ),
        ],
        "provided.json",
    );
}

#[test]
fn function_defaults_do_not_see_root_lets() {
    assert_backend_validation_error(
        &[
            ("backend.crn", "backend local { path = location() }"),
            ("function.crn", "fn location(value = fallback) { value }"),
            ("values.crn", "let fallback = 'default.json'"),
        ],
        "Invalid attribute 'path' for backend type 'local': Validation failed: unresolved enum identifier `fallback` survived canonicalization",
    );
}

#[test]
fn function_defaults_do_not_select_unrelated_root_lets() {
    for root_lets in [
        vec![
            ("a.crn", "let duplicate = 'a'"),
            ("b.crn", "let duplicate = 'b'"),
        ],
        vec![("values.crn", "let duplicate = decrypt('PRIVATE_CANARY')")],
    ] {
        let mut files = vec![
            (
                "backend.crn",
                "backend local { path = choose('selected.json') }",
            ),
            ("functions.crn", "fn choose(value = duplicate) { value }"),
        ];
        files.extend(root_lets);
        assert_path(&files, "selected.json");
    }
}

#[test]
fn unclassified_callable_values_and_root_arguments_fail_closed() {
    for source in [
        "let operation = replace('x', 'y') backend local { path = operation('x') }",
        "arguments { path: String = 'default.json' } backend local { path = path }",
        "fn location() { 'value' } backend local { path = location }",
        "backend local { path = \"${}\" }",
    ] {
        assert_backend_error(&[("main.crn", source)], "known before apply");
    }
}

#[test]
fn function_parameter_calls_report_unknown_function() {
    assert_backend_error(
        &[(
            "main.crn",
            "fn f(h) { h('a') } backend local { path = f('value') }",
        )],
        "Unknown function 'h'",
    );
}

#[test]
fn cycles_are_rejected_before_slice_evaluation() {
    assert_backend_error(
        &[
            ("backend.crn", "backend local { path = first }"),
            ("a.crn", "let first = second"),
            ("b.crn", "let second = third"),
            ("c.crn", "let third = first"),
        ],
        "Cyclic let binding",
    );
}

#[test]
fn recursive_backend_functions_use_the_function_recursion_diagnostic() {
    assert_backend_error(
        &[
            (
                "backend.crn",
                "backend s3 { bucket = recurse('bucket') key = 'state.json' }",
            ),
            ("functions.crn", "fn recurse(x) { recurse(x) }"),
        ],
        "Recursive function call detected: recurse",
    );
}

#[test]
fn backend_values_are_recursively_known_and_type_errors_are_demanded() {
    assert_backend_error(
        &[
            (
                "backend.crn",
                "backend local { nested = { paths = [path] } }",
            ),
            ("values.crn", "let path = env('UNSET_INIT_NESTED_PATH')"),
        ],
        "UNSET_INIT_NESTED_PATH",
    );
    assert_backend_error(
        &[
            ("backend.crn", "backend local { path = invalid }"),
            ("values.crn", "let invalid = 1 + 'bad'"),
        ],
        "integer",
    );
    assert_backend_error(
        &[
            ("backend.crn", "backend local { path = location('text') }"),
            (
                "function.crn",
                "fn location(value: Int): String { 'path.json' }",
            ),
        ],
        "parameter 'value'",
    );
}

#[test]
fn for_does_not_have_a_value_body_grammar() {
    let directory = project(&[
        ("backend.crn", "backend local { path = values }"),
        ("values.crn", "let values = for value in ['x'] { value }"),
    ]);
    let error = load_init_configuration_report(
        &ResolvedPath::new(directory.path()).unwrap(),
        &EnvironmentSnapshot::empty(),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ConfigurationLoadFailureKind::Configuration);
    assert!(error.to_string().contains("values.crn"), "{error}");
}

#[test]
fn header_secret_findings_exclude_unrelated_let_payloads() {
    let directory = project(&[(
        "main.crn",
        "let unused = secret('UNRELATED_CANARY') provider mock { version = secret('HEADER_CANARY') }",
    )]);
    let error = load_init_configuration_report(
        &ResolvedPath::new(directory.path()).unwrap(),
        &EnvironmentSnapshot::empty(),
    )
    .unwrap_err();
    let rendered = error.to_string();
    assert!(
        rendered.contains("cannot be used in provider or backend configuration"),
        "{error}"
    );
    assert!(!rendered.contains("CANARY"), "{error}");
    for diagnostic in error.diagnostics() {
        if let carina_core::config_loader::ConfigurationLoadDiagnostic::Parse { error, .. } =
            diagnostic
        {
            let report = error.secret_position_report().unwrap();
            assert_eq!(report.findings().len(), 1);
        }
    }
}

#[test]
fn secret_checks_include_provider_and_selected_function_bodies() {
    for (source, kind) in [
        (
            "provider mock { ordinary = decrypt('PRIVATE_CANARY') }",
            ConfigurationLoadFailureKind::Configuration,
        ),
        (
            "let named = provider mock { ordinary = decrypt('PRIVATE_CANARY') }",
            ConfigurationLoadFailureKind::Configuration,
        ),
        (
            "fn location(): String { decrypt('PRIVATE_CANARY') } backend local { path = location() }",
            ConfigurationLoadFailureKind::BackendInput,
        ),
    ] {
        let directory = project(&[("main.crn", source)]);
        let error = load_init_configuration_report(
            &ResolvedPath::new(directory.path()).unwrap(),
            &EnvironmentSnapshot::empty(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), kind, "{error}");
        let rendered = error.to_string();
        assert!(rendered.contains("[secret-position]"), "{rendered}");
        assert!(!rendered.contains("PRIVATE_CANARY"), "{rendered}");
    }
}

#[test]
fn loading_preserves_repeated_default_provider_headers() {
    let loaded = load(&[
        ("a.crn", "provider mock {}"),
        ("b.crn", "provider mock {}"),
        ("backend.crn", "backend local { path = 'state.json' }"),
    ]);
    assert_eq!(loaded.providers().len(), 2);
    assert!(
        loaded
            .providers()
            .iter()
            .all(|provider| provider.is_default())
    );
    carina_core::assert_differ_eq!(
        loaded.backend().unwrap().attributes["path"].as_value(),
        &Value::Concrete(ConcreteValue::String("state.json".into()))
    );
}

#[test]
fn last_backend_in_one_file_wins_but_backends_across_files_conflict() {
    assert_path(
        &[(
            "backend.crn",
            "backend local { path = 'first.json' } backend local { path = 'last.json' }",
        )],
        "last.json",
    );
    let directory = project(&[
        ("a.crn", "backend local { path = 'a.json' }"),
        ("b.crn", "backend local { path = 'b.json' }"),
    ]);
    let error = load_init_configuration_report(
        &ResolvedPath::new(directory.path()).unwrap(),
        &EnvironmentSnapshot::empty(),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ConfigurationLoadFailureKind::BackendInput);
    assert_eq!(
        error.to_string(),
        format!(
            "{}: multiple backend blocks defined",
            directory.path().join("b.crn").display()
        ),
    );
    assert_backend_error(
        &[(
            "backend.crn",
            "backend local { path = decrypt('PRIVATE_CANARY') } backend local { path = 'last.json' }",
        )],
        "[secret-position]",
    );
}
