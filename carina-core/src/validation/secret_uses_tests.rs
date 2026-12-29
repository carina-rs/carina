use super::*;
use crate::parser::{SyntaxInventory, parse_syntax_inventory};
use std::{collections::BTreeSet, path::Path};

#[path = "../../../carina-cli/tests/support/secret_positions.rs"]
mod fixtures;
use fixtures::{Fixture, ValidateExpectation, resource, source};

fn syntax(source: &str, path: &str) -> SyntaxInventory {
    parse_syntax_inventory(source, Path::new(path))
        .unwrap()
        .syntax()
        .clone()
}

fn report(source: &str) -> SecretUseReport {
    syntax(source, "main.crn").judge_with_schemas(None, SecretUseSchemaSource::Unavailable)
}

fn assert_codes(source: &str, codes: &[&str]) {
    let report = report(source);
    assert_eq!(
        report
            .findings()
            .iter()
            .map(SecretUseFinding::code)
            .collect::<Vec<_>>(),
        codes
    );
}

#[test]
fn secret_position_kind_follows_authored_configuration_attributes() {
    for intrinsic in [
        r#"secret("PXold9")"#,
        r#"secret(mock.kms.decrypt("PXold9"))"#,
    ] {
        for text in [
            format!("provider mock {{ reference_table = {intrinsic} }}"),
            format!("let named = provider mock {{ reference_table = {intrinsic} }}"),
            format!("provider mock {{ default_tags = {{ k = [{intrinsic}] }} }}"),
            format!("provider mock {{ reference_table = upper(({intrinsic})) }}"),
            format!("backend local {{ path = {intrinsic} }}"),
            format!(
                "backend github {{ repository = {intrinsic} branch = \"b\" path = \"s.json\" }}"
            ),
        ] {
            let report = report(&text);
            let [finding] = report.findings() else {
                panic!("expected one configuration position finding: {report:?}");
            };
            assert_eq!(finding.code(), SecretUseCode::SecretPosition.code());
            assert_eq!(
                finding.position_kind(),
                Some(SecretPositionKind::ConfigurationAttribute)
            );
            assert_eq!(
                finding.message(),
                SecretPositionKind::ConfigurationAttribute.message()
            );
            assert!(!format!("{report:?} {report}").contains(fixtures::SECRET_TOKEN));
        }
    }
    for text in [
        "let hidden = secret(\"PXold9\")\nprovider mock { reference_table = hidden }",
        "mock.test.resource { comment = upper(secret(\"PXold9\")) }",
        "exports { out: String = secret(\"PXold9\") }",
    ] {
        let report = report(text);
        let [finding] = report.findings() else {
            panic!("expected one expression position finding: {report:?}");
        };
        assert_eq!(
            finding.position_kind(),
            Some(SecretPositionKind::Expression)
        );
        assert_eq!(finding.message(), SecretUseCode::SecretPosition.message());
    }
}

#[test]
fn failed_parse_secret_positions_share_authored_judgement_locations() {
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    for text in [
        "let hidden = secret(env(\"UNAVAILABLE_SECRET_POSITION_PAYLOAD\"))",
        "let hidden = secret(mock.kms.decrypt(\"ciphertext\"))",
        "mock.test.resource { comment = secret(secret(\"private\")) }",
        "mock.test.resource { comment = \"private\" |> secret() |> upper() }",
    ] {
        let path = Path::new("failed.crn");
        assert!(crate::parser::parse_file(text, path, &context).is_err());
        let inventory = syntax(text, "failed.crn");
        let report = inventory.judge_failed_parse();
        let full = inventory.judge_with_schemas(None, SecretUseSchemaSource::Unavailable);
        let positions = full
            .findings()
            .iter()
            .filter(|finding| matches!(finding.kind, SecretUseKind::Position(_)))
            .cloned()
            .collect::<Vec<_>>();
        assert!(!positions.is_empty());
        assert_eq!(report.findings(), positions);
        assert!(
            report
                .findings()
                .iter()
                .all(|finding| finding.location().file().path() == path)
        );
    }
}

#[test]
fn failed_parse_secret_positions_exclude_reads() {
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let text = source(r#"comment = secret("private")"#)
        + &resource("comment = src.comment")
        + "let invalid = unknown_function()\n";
    assert!(crate::parser::parse_file(&text, Path::new("failed.crn"), &context).is_err());
    let inventory = syntax(&text, "failed.crn");
    assert!(
        inventory
            .judge_with_schemas(None, SecretUseSchemaSource::Unavailable)
            .findings()
            .iter()
            .any(|finding| finding.kind == SecretUseKind::Reference)
    );
    assert!(inventory.judge_failed_parse().findings().is_empty());
}

#[test]
fn failed_parse_secret_positions_require_the_rejected_intrinsic_kind() {
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    for (text, expected) in [
        ("let hidden = secret(\"private\")", true),
        (
            "let hidden = secret(mock.kms.decrypt(\"ciphertext\"))",
            true,
        ),
        (
            "mock.test.resource { comment = secret(secret(\"private\")) }",
            true,
        ),
        (
            "mock.test.resource { comment = secret(unknown_function()) }",
            false,
        ),
        (
            "let broken = unknown_function()\nlet hidden = secret(\"private\")",
            false,
        ),
    ] {
        let error = crate::parser::parse_file(text, Path::new("failed.crn"), &context)
            .expect_err("fixture must fail semantic parsing");
        assert_eq!(error.is_secret_position_failure(), expected);
    }
}

#[test]
fn failed_secret_position_error_carries_every_finding_without_source() {
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    for text in [
        format!(
            "let x = secret(\"{}\")\nlet y = secret(\"{}\")",
            fixtures::SECRET_TOKEN,
            fixtures::SECRET_TOKEN
        ),
        format!(
            "let x = secret(mock.kms.decrypt(\"{}\"))",
            fixtures::SECRET_TOKEN
        ),
        format!(
            "mock.test.resource {{ comment = secret(secret(\"{}\")) }}",
            fixtures::SECRET_TOKEN
        ),
        format!(
            "fn hidden(x: String): String {{ secret(\"{}\") }}",
            fixtures::SECRET_TOKEN
        ),
    ] {
        let path = Path::new("not-on-disk.crn");
        let expected = syntax(&text, "not-on-disk.crn").judge_failed_parse();
        assert!(!expected.findings().is_empty());
        let error = crate::parser::parse_file(&text, path, &context).unwrap_err();
        assert!(error.is_secret_position_failure());
        let protected = error
            .protected_failure()
            .expect("findings remain protected");
        let diagnostics = error.diagnostics(None, crate::parser::ParseDiagnosticStyle::Machine);
        assert_eq!(diagnostics.len(), expected.findings().len());
        for (diagnostic, finding) in diagnostics.iter().zip(expected.findings()) {
            match diagnostic {
                crate::parser::ParseDiagnostic::Finding(actual) => {
                    assert_eq!(actual.code(), finding.code())
                }
                crate::parser::ParseDiagnostic::ProviderSecret(actual) => {
                    panic!("unexpected provider secret finding: {actual:?}")
                }
                crate::parser::ParseDiagnostic::Parser(parser) => {
                    panic!("expected authored finding: {parser:?}")
                }
            }
            assert_eq!(diagnostic.message(), finding.message());
            assert_eq!(diagnostic.file(), Some(path));
            let range = diagnostic.range().unwrap();
            let span = finding.location().span();
            assert_eq!(
                (range.start_line, range.start_column),
                (span.start_line(), span.start_column())
            );
            assert_eq!(
                (range.end_line, range.end_column),
                (span.end_line(), span.end_column())
            );
        }
        let displays = [error.to_string(), protected.to_string()];
        for display in &displays {
            for finding in expected.findings() {
                let span = finding.location().span();
                assert!(
                    display.contains(&format!(
                        "{}:{}:{}: [{}] {}",
                        path.display(),
                        span.start_line(),
                        span.start_column(),
                        finding.code(),
                        finding.message()
                    )),
                    "the typed failure must retain every authored finding: {display}"
                );
            }
        }
        for rendered in displays.into_iter().chain([format!("{error:?}")]) {
            assert!(
                !rendered
                    .to_ascii_lowercase()
                    .contains(&fixtures::SECRET_TOKEN.to_ascii_lowercase())
            );
            assert!(!text.lines().any(|line| rendered.contains(line)));
        }
    }
}

macro_rules! case {
    ($name:ident, $accepts:literal, $fixture:expr) => {
        #[test]
        fn $name() {
            let fixture: Fixture = $fixture;
            let mut inventory = SyntaxInventory::default();
            for path in &fixture.files {
                inventory.extend(
                    parse_syntax_inventory(&std::fs::read_to_string(path).unwrap(), path)
                        .unwrap()
                        .syntax()
                        .clone(),
                );
            }
            let schemas = block_alias_schemas();
            let report =
                inventory.judge_with_schemas(None, SecretUseSchemaSource::Available(&schemas));
            let codes = report
                .findings()
                .iter()
                .map(SecretUseFinding::code)
                .collect::<BTreeSet<_>>();
            match fixture.expectation($accepts) {
                ValidateExpectation::Accept => {
                    assert!(report.findings().is_empty(), "{report:?}");
                }
                ValidateExpectation::Judgement(code) => {
                    assert!(
                        report
                            .findings()
                            .iter()
                            .any(|finding| finding.code() == code.code()),
                        "{report:?}"
                    );
                }
                ValidateExpectation::TypeLayer { also_judged } => {
                    assert_eq!(
                        codes,
                        also_judged
                            .into_iter()
                            .map(SecretUseCode::code)
                            .collect::<BTreeSet<_>>(),
                        "{report:?}"
                    );
                }
                ValidateExpectation::TypedJudgement(_) | ValidateExpectation::Other(_) => {
                    // CLI and LSP consumers verify the rejection from the other layer.
                    assert_eq!(codes, BTreeSet::new(), "{report:?}");
                }
            }
            if let Some(path) = fixture.additional_position_path {
                assert!(
                    report
                        .findings()
                        .iter()
                        .any(|finding| finding.position_kind()
                            == Some(SecretPositionKind::ListElement)
                            && finding.message().contains(&format!("('{path}')"))),
                    "{report:?}"
                );
            }
            if let Some(kind) = fixture.expected_position_kind
                && !matches!(
                    fixture.expectation($accepts),
                    ValidateExpectation::TypedJudgement(_)
                )
            {
                assert_eq!(
                    report
                        .findings()
                        .iter()
                        .filter(|finding| finding.position_kind() == Some(kind))
                        .count(),
                    fixture.position_count
                );
                let finding = report
                    .findings()
                    .iter()
                    .find(|finding| finding.position_kind() == Some(kind))
                    .expect("expected position kind");
                assert_eq!(finding.message(), fixture.expected_message());
                if let Some((file, line, column)) = fixture.finding_location {
                    assert!(finding.location().file().path().ends_with(file));
                    assert_eq!(
                        (
                            finding.location().span().start_line(),
                            finding.location().span().start_column()
                        ),
                        (line, column)
                    );
                }
            }
            let rendered = format!("{report:?}");
            assert!(
                !rendered
                    .to_ascii_lowercase()
                    .contains(&fixtures::SECRET_TOKEN.to_ascii_lowercase())
            );
        }
    };
}

fixtures::secret_position_cases!(case);

#[test]
fn unavailable_schemas_match_retained_judgement_with_an_empty_registry() {
    let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let schemas = crate::schema::SchemaRegistry::new();
    for read in ["src.name", "src.rules[0].action"] {
        let text = source(r#"rules = [{ action = secret("x") }]"#)
            + &resource(&format!("comment = {read}"));
        let parsed = crate::parser::parse(&text, &config).unwrap();
        let unavailable = parsed
            .parser_binding_metadata
            .syntax()
            .judge_with_schemas(None, SecretUseSchemaSource::Unavailable);
        let retained = crate::config_loader::load_buffer_configuration(
            &parsed,
            &schemas,
            &config,
            crate::upstream_exports::UpstreamTypeSource::Unavailable,
        );
        assert_eq!(
            unavailable.findings(),
            retained.judged().secret_uses().findings()
        );
        // With no schema, a list-valued field might be a block alias. Both
        // paths conservatively reject an overlapping read, even of src.name.
        assert_eq!(unavailable.findings().len(), 1);
        assert_eq!(unavailable.findings()[0].code(), "secret-reference");
    }
}

#[test]
fn unused_function_and_unselected_branch_are_walked() {
    assert_codes(
        "fn unused(x: String): String { secret(x) }",
        &["secret-position"],
    );
    assert_codes(
        r#"fn unused(x: String = secret("x")): String { x }"#,
        &["secret-position"],
    );
    assert_codes(
        r#"mock.test.resource { comment = if true { "public" } else { secret("x") } }"#,
        &["secret-position"],
    );
}

#[test]
fn discard_bindings_are_authored_ownership_roots() {
    assert_codes(r#"let _ = secret("x")"#, &["secret-position"]);
    assert_codes(
        r#"let _ = secret(mock.kms.decrypt("ciphertext"))"#,
        &["secret-position"],
    );
    assert_codes(
        &(source(r#"comment = secret("x")"#) + "let _ = src.comment"),
        &["secret-reference"],
    );
}

#[test]
fn intrinsic_payloads_are_public_contexts() {
    assert_codes(
        r#"mock.test.resource { comment = secret(secret("x")) }"#,
        &["secret-position"],
    );
    assert_codes(
        r#"mock.test.resource { comment = secret(secret(mock.kms.decrypt("ciphertext"))) }"#,
        &["secret-position"],
    );
}

#[test]
fn provider_call_positions_need_no_runtime_context() {
    assert_codes(
        r#"let src = read mock.test.resource { comment = secret("x") }
mock.test.resource { comment = src.name }"#,
        &[],
    );
    assert_codes(
        r#"provider mock {}
let src = read mock.test.resource { comment = secret(mock.kms.decrypt("ciphertext")) }
mock.test.resource { comment = src.comment }"#,
        &["secret-reference"],
    );
    assert_codes(
        r#"provider mock {}
mock.test.resource { comment = secret(mock.kms.decrypt("ciphertext")) }"#,
        &[],
    );
    assert_codes(
        r#"let unused = secret(mock.kms.decrypt("ciphertext"))"#,
        &["secret-position"],
    );
    assert_codes(
        r#"mock.test.resource { comment = secret({ key = "ciphertext" }) }"#,
        &["secret-position"],
    );
    assert_codes(
        r#"mock.test.resource { comment = secret(["ciphertext"]) }"#,
        &["secret-position"],
    );
    assert_codes(
        r#"let m = use { source = "./m" }
let instance = m { pw = secret(mock.kms.decrypt("ciphertext")) }"#,
        &["secret-position"],
    );
}

#[test]
fn ancestor_reads_reject_assignment_keys_values_and_iteration() {
    let seed = source(r#"tags = { private = secret("x") pub = "public" }"#);
    for body in [
        "tags = src.tags",
        "items = keys(src.tags)",
        "items = values(src.tags)",
    ] {
        assert_codes(&(seed.clone() + &resource(body)), &["secret-reference"]);
    }
    assert_codes(
        &(seed + "for k, v in src.tags { mock.test.resource { name = k } }"),
        &["secret-reference"],
    );
}

#[test]
fn keyed_loop_public_child_reads_match_dot_and_subscript() {
    let seed = source(r#"tags = { a = { x = "public" } }"#);
    for reader in ["v.x", r#"v["x"]"#] {
        assert_codes(
            &format!(
                "{seed}for k, v in src.tags {{ mock.test.resource {{ name = k comment = {reader} }} }}"
            ),
            &[],
        );
    }
}

#[test]
fn keyed_loop_secret_leaf_reads_match_dot_and_subscript() {
    let seed = source(r#"tags = { a = { x = secret("x") } }"#);
    for reader in ["v.x", r#"v["x"]"#] {
        let report = report(&format!(
            "{seed}for k, v in src.tags {{ mock.test.resource {{ name = k comment = {reader} }} }}"
        ));
        // A secret leaf makes the iterable read itself invalid, before any
        // child is selected. Both spellings must receive that same rejection.
        assert_eq!(report.findings().len(), 1, "{reader}: {report:?}");
        let finding = &report.findings()[0];
        assert_eq!(finding.code(), "secret-reference", "{reader}");
        assert_eq!(
            finding.location().span().start_line(),
            seed.lines().count() + 1,
            "{reader}"
        );
    }
}

#[test]
fn bound_keyed_loop_secret_child_reads_match_dot_subscript_and_dynamic_index() {
    for (reader, codes) in [
        (r#"rs["a"].comment"#, &["secret-reference"][..]),
        ("rs.a.comment", &["secret-reference"][..]),
        ("rs[key].comment", &["secret-reference"][..]),
        (r#"rs["a"].name"#, &[][..]),
    ] {
        assert_codes(
            &format!(
                r#"let key = "a"
let items = {{ a = "public" }}
let rs = for (k, v) in items {{
  mock.test.resource {{ name = v comment = secret("x") }}
}}
exports {{ x: String = {reader} }}"#
            ),
            codes,
        );
    }
}

#[test]
fn bound_loop_child_passed_as_handle_has_no_finding() {
    assert_codes(
        r#"let rs = for (_, v) in ["a", "b"] {
  mock.test.resource { name = v comment = secret("x") }
}
fn f(r: mock.test.resource): String { "public" }
exports { x: String = f(rs[0]) }"#,
        &[],
    );
}

#[test]
fn if_bound_resource_secret_read_has_no_authored_finding() {
    assert_codes(
        r#"let rs = if true {
  mock.test.resource { name = "r" comment = secret("x") }
}
exports { x: String = rs.comment }"#,
        &[],
    );
}

#[test]
fn ordinary_resource_map_alias_keeps_initializer_finding() {
    let report = report(
        &(source(r#"tags = { k = secret("x") p = "public" }"#)
            + "let c = src.tags\nexports { x: String = c.k }\n"),
    );
    assert_eq!(
        report
            .findings()
            .iter()
            .map(|finding| {
                let span = finding.location().span();
                (finding.code(), span.start_line(), span.start_column())
            })
            .collect::<Vec<_>>(),
        [("secret-reference", 5, 9)]
    );
}

#[test]
fn complete_paths_preserve_public_siblings_in_functions() {
    let seed = source(r#"tags = { private = secret("x") pub = "public" }"#);
    let functions = r#"
fn inner(r: mock.test.resource): String { r.tags["pub"] }
fn outer(r: mock.test.resource): String { inner(r) }
"#;
    assert_codes(&(seed + functions + &resource("comment = outer(src)")), &[]);
}

#[test]
fn parameter_reads_reach_a_fixed_point_across_sibling_functions() {
    let mut inventory = syntax(
        r#"fn outer(r: mock.test.resource): String { middle(r) }"#,
        "outer.crn",
    );
    inventory.extend(syntax(
        r#"fn middle(r: mock.test.resource): String { inner(r) }"#,
        "middle.crn",
    ));
    inventory.extend(syntax(
        r#"fn inner(r: mock.test.resource): String { r.comment }"#,
        "inner.crn",
    ));
    inventory.extend(syntax(
        &(source(r#"comment = secret("x")"#) + &resource("comment = outer(src)")),
        "main.crn",
    ));
    let report = inventory.judge_with_schemas(None, SecretUseSchemaSource::Unavailable);
    assert_eq!(report.findings().len(), 1);
    assert_eq!(report.findings()[0].code(), "secret-reference");
    assert_eq!(
        report.findings()[0].location().file().path(),
        Path::new("main.crn")
    );
}

#[test]
fn ordinary_local_declaration_links_resolve_handle_aliases() {
    let seed = source(r#"comment = secret("x")"#);
    for body in [
        "let alias = r\n alias.comment",
        "let alias = r\n inner(alias)",
    ] {
        let text = format!(
            "{seed}\nfn inner(r: mock.test.resource): String {{ r.comment }}\nfn pick(r: mock.test.resource): String {{ {body} }}\n{}",
            resource("comment = pick(src)")
        );
        assert_codes(&text, &["secret-reference"]);
    }
}

#[test]
fn wait_aliases_use_the_authored_target_link() {
    let seed = source(r#"comment = secret("x")"#);
    assert_codes(
        &(seed.clone()
            + "let ready = wait src { until = src.enabled == true }\n"
            + &resource("comment = ready.comment")),
        &["secret-reference"],
    );
    assert_codes(
        &(seed
            + "fn pick(r: mock.test.resource): String {\nlet ready = wait r { until = r.enabled == true }\nready.comment\n}\n"
            + &resource("comment = pick(src)")),
        &["secret-reference"],
    );
}

#[test]
fn unused_function_global_reads_are_checked() {
    assert_codes(
        &(source(r#"comment = secret("x")"#) + "fn unused(): String { src.comment }"),
        &["secret-reference"],
    );
}

#[test]
fn module_instances_keep_distinct_resource_and_function_identities() {
    use crate::resource::{ModuleInstanceScope, RootScope};
    let template = syntax(
        &(source(r#"comment = secret("x")"#)
            + "fn pick(r: mock.test.resource): String { r.comment }\n"
            + &resource("comment = pick(src)")),
        "module/resources.crn",
    );
    let root = RootScope::new();
    let mut expanded = syntax(&source("comment = \"public\""), "main.crn")
        .map_bindings(&mut |binding| root.resolve(binding));
    for name in ["first", "second"] {
        let scope = ModuleInstanceScope::for_call("module", Some(name), name);
        expanded.extend(
            template
                .clone()
                .map_bindings(&mut |binding| scope.resolve(binding)),
        );
    }
    let report = expanded.judge_with_schemas(None, SecretUseSchemaSource::Unavailable);
    // Source diagnostics deduplicate identical module-template locations.
    assert_eq!(report.findings().len(), 1);
    assert_eq!(report.findings()[0].code(), "secret-reference");
}

#[test]
fn syntax_only_collection_aliases_wait_for_type_judgement() {
    assert_codes(
        r#"let values = { key = "public" }
mock.test.resource { tags = secret(values) }"#,
        &[],
    );
    assert_codes(
        r#"fn f(): String {
let values = { key = "public" }
"public"
}

mock.test.resource {
let values = { key = "public" }
tags = secret(values)
}"#,
        &[],
    );
    assert_codes(
        r#"mock.test.resource { unknown = [{ unknown_field = secret("x") }] }"#,
        &[],
    );
    assert_codes(
        r#"mock.test.resource { rules { action = secret("x") } }"#,
        &[],
    );
}

#[test]
fn expanded_pipe_allows_root_and_rejects_operand() {
    assert_codes(r#"mock.test.resource { comment = "x" |> secret() }"#, &[]);
    assert_codes(
        r#"mock.test.resource { comment = "x" |> secret() |> upper() }"#,
        &["secret-position"],
    );
}

#[test]
fn reference_reads_inside_secret_and_provider_call_are_checked() {
    let seed = "provider mock {}\n".to_owned() + &source(r#"comment = secret("x")"#);
    for body in [
        "comment = secret(src.comment)",
        "comment = secret(mock.kms.decrypt(src.comment))",
    ] {
        let report = report(&(seed.clone() + &resource(body)));
        assert!(
            report
                .findings()
                .iter()
                .any(|finding| finding.code() == "secret-reference"),
            "{report:?}"
        );
    }
}

#[test]
fn annotations_and_summaries_are_collected_without_projections() {
    let inventory = syntax(
        &(source(r#"tags = { private = secret("x") pub = "public" }"#)
            + "fn pick(r: mock.test.resource): String { r.tags[\"pub\"] }\n"
            + &resource("comment = pick(src)")),
        "main.crn",
    );
    let uses = inventory.secret_uses();
    assert_eq!(uses.leaves.len(), 1);
    let (CanonicalSecretPath(path), _) = uses.leaves[0]
        .path
        .resolve(SecretUseSchemaSource::Unavailable);
    assert_eq!(
        path,
        vec![
            Selector::Key("tags".into()),
            Selector::Key("private".into())
        ]
    );
    assert_eq!(
        uses.parameters[&RelativeBindingName::new("pick")],
        BTreeSet::from([(
            0,
            vec![Selector::Key("tags".into()), Selector::Key("pub".into())]
        )])
    );
}

#[test]
fn named_module_handle_arguments_resolve_through_syntax() {
    use crate::resource::{ModuleInstanceScope, RootScope};
    let root = RootScope::new();
    let mut inventory = syntax(
        &(source(r#"comment = secret("x")"#)
            + "let m = use { source = \"./module\" }\nlet inst = m { r = src }"),
        "main.crn",
    )
    .map_bindings(&mut |binding| root.resolve(binding));
    let scope = ModuleInstanceScope::for_call("m", Some("inst"), "inst");
    let template = syntax(
        "arguments { r: mock.test.resource }\nmock.test.resource { comment = r.comment }",
        "module/main.crn",
    );
    let mut template = template.map_bindings(&mut |binding| scope.resolve(binding));
    let call = &inventory.secret_uses().pending_module_arguments[0].call;
    template.instantiate_secret_arguments(
        inventory.secret_uses(),
        call,
        scope.binding_identity(),
        [("r".into(), scope.resolve(RelativeBindingName::new("r")))],
    );
    inventory.extend(template);
    let report = inventory.judge_with_schemas(None, SecretUseSchemaSource::Unavailable);
    assert_eq!(report.findings().len(), 1);
    assert_eq!(report.findings()[0].code(), "secret-reference");
}

#[test]
fn module_handle_outputs_select_public_and_private_siblings() {
    use crate::resource::{ModuleInstanceScope, RootScope};
    let root = RootScope::new();
    let scope = ModuleInstanceScope::for_call("m", Some("inst"), "inst");
    let mut template = syntax(
        &(source(r#"comment = secret("x") tags = { private = secret("y") pub = "public" }"#)
            + "attributes { out: mock.test.resource = src }"),
        "module/main.crn",
    )
    .map_bindings(&mut |binding| scope.resolve(binding));
    template.instantiate_secret_outputs(scope.binding_identity());
    for (expression, rejects) in [
        ("inst.out.comment", true),
        (r#"inst.out.tags["private"]"#, true),
        (r#"inst.out.tags["pub"]"#, false),
        ("inst.out.name", false),
        ("pick(inst.out)", true),
    ] {
        let mut inventory = syntax(
            &("let m = use { source = \"./module\" }\nlet inst = m {}\nfn pick(r: mock.test.resource): String { r.comment }\n".to_string()
                + &resource(&format!("comment = {expression}"))),
            "main.crn",
        ).map_bindings(&mut |binding| root.resolve(binding));
        inventory.extend(template.clone());
        let report = inventory.judge_with_schemas(None, SecretUseSchemaSource::Unavailable);
        assert_eq!(report.findings().len(), usize::from(rejects), "{report:?}");
    }
    // A public output named `src` must not redirect a module-local read of
    // the private resource let that happens to have the same spelling.
    let mut inventory = syntax(&resource("comment = inst.src.comment"), "main.crn")
        .map_bindings(&mut |binding| root.resolve(binding));
    let mut collision_template = syntax(
        &(source(r#"comment = secret("x")"#)
            + "let other = mock.test.resource { comment = \"public\" }\nattributes { src: mock.test.resource = other }\n"
            + &resource("comment = src.comment")),
        "module/main.crn",
    ).map_bindings(&mut |binding| scope.resolve(binding));
    collision_template.instantiate_secret_outputs(scope.binding_identity());
    inventory.extend(collision_template);
    let report = inventory.judge_with_schemas(None, SecretUseSchemaSource::Unavailable);
    assert_eq!(report.findings().len(), 1, "{report:?}");
    assert_eq!(
        report.findings()[0].location().file().path(),
        Path::new("module/main.crn")
    );
}

#[test]
fn computation_without_a_declaration_link_stays_unresolved() {
    let text = source(r#"comment = secret("x")"#)
        + "fn pick(r: mock.test.resource): String {\n let alias = identity(r)\n alias.comment\n}\n"
        + &resource("comment = pick(src)");
    // This is a syntax-only recovery test; an ordinary semantic checker may
    // reject the function or handle return. No alias interpreter is invented.
    assert_codes(&text, &[]);
}

#[test]
fn resource_parameter_defaults_are_syntactic_edges() {
    let seed = source(r#"comment = secret("x")"#);
    assert_codes(
        &(seed.clone()
            + "fn pick(r: mock.test.resource = src): String { r.comment }\n"
            + &resource("comment = pick()")),
        &["secret-reference"],
    );
    assert_codes(
        &(seed
            + "fn pick(r: mock.test.resource, s: mock.test.resource = r): String { s.comment }\n"
            + &resource("comment = pick(src)")),
        &["secret-reference"],
    );
}

#[test]
fn global_function_aliases_use_declaration_links() {
    let text = source(r#"comment = secret("x")"#)
        + "fn pick(r: mock.test.resource): String { r.comment }\nlet alias = pick\n"
        + &resource("comment = alias(src)");
    assert_codes(&text, &["secret-reference"]);
}

#[test]
fn recursive_recovery_syntax_does_not_grow_summary_paths() {
    assert_codes(
        "fn recursive(r: Any): String { recursive(r.next) }\nlet alias = recursive",
        &[],
    );
    assert_codes(
        "fn recursive(r: Any): String { alias(r.next) }\nlet alias = recursive",
        &[],
    );
}

#[test]
fn known_collection_payloads_are_rejected_by_type_without_evaluation() {
    use crate::parser::{ProviderContext, retained::judge_expressions};
    let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    for input in [
        "let pw = { k = \"public\" }\nmock.test.resource { tags = secret(pw) }",
        "let pw = [\"public\"]\nmock.test.resource { items = secret(pw) }",
        "fn pw(): list(String) { [\"public\"] }\nmock.test.resource { items = secret(pw()) }",
        "mock.test.resource { items = secret(split(\",\", \"public\")) }",
    ] {
        let parsed = crate::parser::parse(input, &config).unwrap();
        let types = judge_expressions(
            &parsed,
            &crate::schema::SchemaRegistry::new(),
            &config,
            crate::upstream_exports::UpstreamTypeSource::Unavailable,
        );
        let report = parsed
            .parser_binding_metadata
            .syntax()
            .judge_with_schemas(Some(&types), SecretUseSchemaSource::Unavailable);
        assert_eq!(report.findings().len(), 1, "{report:?}");
        assert_eq!(report.findings()[0].code(), "secret-position");
    }
}

#[test]
fn literal_list_map_and_struct_fields_reject_secrets_with_core_built_schema() {
    use crate::schema::{
        PatternAttributeSchema as Attr, PatternAttributeType as Ty, PatternResourceSchema,
        PatternStructField, SchemaRegistry,
    };
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.Collection")
            .attribute(Attr::optional("maps", Ty::list(Ty::map(Ty::string()))).build())
            .attribute(
                Attr::optional(
                    "structs",
                    Ty::list(Ty::struct_(
                        "Entry",
                        vec![PatternStructField::optional("k", Ty::string()).build()],
                    )),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = crate::parser::parse(
        r#"mock.test.Collection {
        maps = [{ k = secret("public") }]
        structs = [{ k = secret("public") }]
    }"#,
        &config,
    )
    .unwrap();
    let judged = crate::parser::retained::JudgedFile::new(
        parsed,
        &schemas,
        &config,
        crate::upstream_exports::UpstreamTypeSource::Unavailable,
    );
    assert_eq!(judged.secret_uses().findings().len(), 2);
    assert!(
        judged
            .secret_uses()
            .findings()
            .iter()
            .all(|finding| finding.position_kind() == Some(SecretPositionKind::ListElement))
    );
    crate::validation::tests::validate_resource_ref_types_for_test(judged.file(), &schemas)
        .unwrap();
}

// Core cannot depend on the mock provider. Mirror its block aliases here;
// the shared CLI/LSP rows below exercise the provider's actual schemas.
fn block_alias_schemas() -> crate::schema::SchemaRegistry {
    use crate::schema::{
        PatternAttributeSchema as Attr, PatternAttributeType as Ty, PatternResourceSchema,
        PatternStructField as Field, SchemaRegistry,
    };
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.resource")
            .attribute(Attr::required("name", Ty::string()).build())
            .attribute(Attr::optional("comment", Ty::string()).build())
            .attribute(Attr::optional("domain_validation_options", Ty::list(Ty::string())).build())
            .attribute(
                Attr::optional(
                    "actions",
                    Ty::list(Ty::struct_(
                        "Action",
                        vec![
                            Field::required("order", Ty::int()).build(),
                            Field::required("type", Ty::string()).build(),
                            Field::optional(
                                "oidc",
                                Ty::struct_(
                                    "Oidc",
                                    vec![
                                        Field::required("issuer", Ty::string()).build(),
                                        Field::optional("client_secret", Ty::string())
                                            .write_only()
                                            .build(),
                                    ],
                                ),
                            )
                            .build(),
                        ],
                    )),
                )
                .build(),
            )
            .attribute(
                Attr::optional(
                    "rules",
                    Ty::list(Ty::struct_(
                        "Rule",
                        vec![
                            Field::optional("action", Ty::string()).build(),
                            Field::optional(
                                "conditions",
                                Ty::list(Ty::struct_(
                                    "Condition",
                                    vec![Field::optional("value", Ty::string()).build()],
                                )),
                            )
                            .with_block_name("condition")
                            .build(),
                        ],
                    )),
                )
                .with_block_name("rule")
                .build(),
            )
            .attribute(
                Attr::optional(
                    "lifecycle_configuration",
                    Ty::struct_(
                        "LifecycleConfiguration",
                        vec![
                            Field::optional(
                                "transitions",
                                Ty::list(Ty::struct_(
                                    "Transition",
                                    vec![Field::optional("storage_class", Ty::string()).build()],
                                )),
                            )
                            .with_block_name("transition")
                            .build(),
                            Field::optional(
                                "transition",
                                Ty::struct_(
                                    "Transition",
                                    vec![Field::optional("storage_class", Ty::string()).build()],
                                ),
                            )
                            .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    schemas
}

fn assert_block_alias_read(body: &str, destination: &str, loaded: bool, rejects: bool) {
    let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = crate::parser::parse(&(source(body) + &resource(destination)), &config).unwrap();
    let schemas = if loaded {
        block_alias_schemas()
    } else {
        crate::schema::SchemaRegistry::new()
    };
    let judged = crate::parser::retained::JudgedFile::new(
        parsed,
        &schemas,
        &config,
        crate::upstream_exports::UpstreamTypeSource::Unavailable,
    );
    let codes = judged
        .secret_uses()
        .findings()
        .iter()
        .map(SecretUseFinding::code)
        .collect::<Vec<_>>();
    let mut expected = Vec::new();
    if loaded && !body.contains("transition =") {
        expected.push("secret-position");
    }
    if rejects {
        expected.push("secret-reference");
    }
    assert_eq!(codes, expected);
}

macro_rules! block_alias_read {
    ($name:ident, $body:literal, $destination:literal, $loaded:literal, $rejects:literal) => {
        #[test]
        fn $name() {
            assert_block_alias_read($body, $destination, $loaded, $rejects);
        }
    };
}

block_alias_read!(
    block_alias_top_level_leaf,
    r#"rule { action = secret("x") }"#,
    "comment = src.rules[0].action",
    true,
    true
);
block_alias_read!(
    block_alias_top_level_ancestor,
    r#"rule { action = secret("x") }"#,
    "rules = src.rules",
    true,
    true
);
block_alias_read!(
    block_alias_nested_condition_leaf,
    r#"rule { condition { value = secret("x") } }"#,
    "comment = src.rules[0].conditions[0].value",
    true,
    true
);
block_alias_read!(
    block_alias_nested_struct_leaf,
    r#"lifecycle_configuration = { transition { storage_class = secret("x") } }"#,
    "comment = src.lifecycle_configuration.transitions[0].storage_class",
    true,
    true
);
block_alias_read!(
    block_alias_nested_struct_ancestor,
    r#"lifecycle_configuration = { transition { storage_class = secret("x") } }"#,
    "lifecycle_configuration = src.lifecycle_configuration",
    true,
    true
);
block_alias_read!(
    block_alias_nested_struct_attribute_ancestor,
    r#"lifecycle_configuration = { transition { storage_class = secret("x") } }"#,
    "lifecycle_configuration = { transitions = src.lifecycle_configuration.transitions }",
    true,
    true
);
block_alias_read!(
    block_alias_unloaded_schema_ancestor,
    r#"rule { action = secret("x") }"#,
    "rules = src.rules",
    false,
    true
);
block_alias_read!(
    block_alias_public_sibling,
    r#"rule { action = secret("x") condition { value = "public" } }"#,
    "comment = src.rules[0].conditions[0].value",
    true,
    false
);
block_alias_read!(
    block_alias_assigned_singular_field_keeps_its_identity,
    r#"lifecycle_configuration = { transition = { storage_class = secret("x") } }"#,
    "comment = src.lifecycle_configuration.transitions[0].storage_class",
    true,
    false
);
block_alias_read!(
    block_alias_unloaded_schema_leaf,
    r#"rule { action = secret("x") }"#,
    "comment = src.rules[0].action",
    false,
    true
);
block_alias_read!(
    block_alias_unloaded_schema_nested_leaf,
    r#"lifecycle_configuration = { transition { storage_class = secret("x") } }"#,
    "comment = src.lifecycle_configuration.transitions[0].storage_class",
    false,
    true
);

fn expanded_fixture_report(fixture: &Fixture) -> SecretUseReport {
    let mut config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    config
        .resource_types
        .insert(("mock".into(), "test.resource".into()));
    let schemas = block_alias_schemas();
    let path = crate::paths::ResolvedPath::new(fixture.path()).unwrap();
    let loaded = crate::config_loader::load_configuration_with_config(&path, &config, &schemas)
        .expect("module argument fixture loads");
    let expanded = crate::validation::deferred_types::with_session_for_test(&config, |session| {
        crate::module_resolver::resolve_modules_with_providerless_config(
            loaded.parsed,
            &path,
            session,
            &schemas,
            crate::upstream_exports::UpstreamTypeSource::Unavailable,
        )
    })
    .expect("resource handle argument expands");
    let judged = crate::parser::retained::JudgedFile::new(
        expanded,
        &schemas,
        &config,
        crate::upstream_exports::UpstreamTypeSource::Unavailable,
    );
    judged.secret_uses().clone()
}

fn assert_expanded_module_handle_argument(binding: &str) {
    let fixture = Fixture::new(
        source(r#"comment = secret("x")"#)
            + &format!("let m = use {{ source = \"./m\" }}\n{binding}m {{ r = src }}\n"),
    )
    .file("m/arguments.crn", "arguments { r: mock.test.resource }\n")
    .file("m/main.crn", &resource("comment = r.comment"));
    let report = expanded_fixture_report(&fixture);
    let findings = report.findings();
    assert_eq!(
        findings.len(),
        1,
        "module must reject the secret attribute read"
    );
    assert_eq!(findings[0].code(), "secret-reference");
    assert_eq!(
        findings[0].location().file().path(),
        fixture.path().join("m/main.crn")
    );
}

#[test]
fn expanded_anonymous_module_handle_argument_rejects_secret_read() {
    assert_expanded_module_handle_argument("");
}

#[test]
fn expanded_let_bound_module_handle_argument_rejects_secret_read() {
    assert_expanded_module_handle_argument("let inst = ");
}

#[test]
fn expanded_module_handle_arguments_keep_instances_distinct() {
    for calls in [
        "m { r = src }\nm { r = public }",
        "let first = m { r = src }\nlet second = m { r = public }",
    ] {
        let fixture = Fixture::new(
            source(r#"comment = secret("x")"#)
                + "let public = mock.test.resource { name = \"public\" comment = \"public\" }\n"
                + "let m = use { source = \"./m\" }\n"
                + calls,
        )
        .file("m/arguments.crn", "arguments { r: mock.test.resource }\n")
        .file("m/main.crn", &resource("comment = r.comment"));
        let report = expanded_fixture_report(&fixture);
        assert_eq!(report.findings().len(), 1);
        assert_eq!(report.findings()[0].code(), "secret-reference");
    }
}

#[test]
fn expanded_nested_anonymous_module_handle_argument_rejects_secret_read() {
    let fixture = Fixture::new(
        source(r#"comment = secret("x")"#) + "let m = use { source = \"./m\" }\nm { r = src }\n",
    )
    .file("m/arguments.crn", "arguments { r: mock.test.resource }\n")
    .file(
        "m/main.crn",
        "let child = use { source = \"./child\" }\nchild { r = r }\n",
    )
    .file(
        "m/child/arguments.crn",
        "arguments { r: mock.test.resource }\n",
    )
    .file("m/child/main.crn", &resource("comment = r.comment"));
    let report = expanded_fixture_report(&fixture);
    assert_eq!(report.findings().len(), 1);
    assert_eq!(report.findings()[0].code(), "secret-reference");
    assert_eq!(
        report.findings()[0].location().file().path(),
        fixture.path().join("m/child/main.crn")
    );
}

#[test]
fn list_secret_positions_use_write_only_ancestry_and_fail_closed_with_a_schema() {
    use crate::schema::{
        PatternAttributeSchema as Attr, PatternAttributeType as Ty, PatternResourceSchema,
        PatternStructField as Field,
    };
    let fields = vec![
        Field::optional("public", Ty::string()).build(),
        Field::optional(
            "nested",
            Ty::struct_(
                "Nested",
                vec![Field::optional("public", Ty::string()).build()],
            ),
        )
        .build(),
        Field::optional(
            "children",
            Ty::list(Ty::struct_(
                "Child",
                vec![Field::optional("public", Ty::string()).build()],
            )),
        )
        .build(),
        Field::optional("private", Ty::string())
            .write_only()
            .build(),
        Field::optional(
            "credentials",
            Ty::struct_(
                "Credentials",
                vec![Field::optional("value", Ty::string()).build()],
            ),
        )
        .write_only()
        .build(),
    ];
    let mut schemas = SchemaRegistry::new();
    for read in [false, true] {
        let mut schema = PatternResourceSchema::new("test.Positions")
            .with_def("Entry", Ty::struct_("Entry", fields.clone()))
            // Schema validation forbids write-only union members; rejection blocks no allowed form.
            .with_def(
                "UnionEntry",
                Ty::struct_(
                    "UnionEntry",
                    vec![Field::optional("public", Ty::string()).build()],
                ),
            )
            .attribute(Attr::optional("tags", Ty::map(Ty::string())).build())
            .attribute(Attr::optional("comment", Ty::string()).build())
            .attribute(Attr::optional("map_entries", Ty::map(Ty::list(Ty::ref_("Entry")))).build())
            .attribute(Attr::optional("entries", Ty::list(Ty::ref_("Entry"))).build())
            .attribute(
                Attr::optional("write_only", Ty::list(Ty::ref_("UnionEntry")))
                    .write_only()
                    .build(),
            )
            .attribute(
                Attr::optional(
                    "parent",
                    Ty::struct_(
                        "Parent",
                        vec![
                            Field::optional("entries", Ty::list(Ty::ref_("UnionEntry")))
                                .write_only()
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .attribute(
                Attr::optional(
                    "union",
                    Ty::union(vec![Ty::string(), Ty::list(Ty::ref_("UnionEntry"))]),
                )
                .build(),
            )
            .attribute(
                Attr::optional(
                    "union_entries",
                    Ty::list(Ty::union(vec![Ty::string(), Ty::ref_("UnionEntry")])),
                )
                .build(),
            )
            .attribute(Attr::optional("single", Ty::ref_("Entry")).build());
        if read {
            schema = schema.as_data_source();
        }
        schemas.insert("mock", schema.validate().unwrap());
    }
    for (body, rejects) in [
        ("entries = [{ public = secret('private') }]", true),
        ("entries = [{ private = secret('private') }]", false),
        (
            "entries = [{ credentials = { value = secret('private') } }]",
            false,
        ),
        ("write_only = [{ public = secret('private') }]", false),
        (
            "parent = { entries = [{ public = secret('private') }] }",
            false,
        ),
        ("union = [{ public = secret('private') }]", true),
        ("union_entries = [{ public = secret('private') }]", true),
        ("tags { a = secret('private') }", false),
        ("comment = [{ x = secret('private') }]", false),
        (
            "map_entries { group = [{ public = secret('private') }] }",
            true,
        ),
        ("unknown = [{ public = secret('private') }]", true),
        ("entries = [{ unknown = secret('private') }]", true),
        ("single { public = secret('private') }", false),
        ("single { nested { public = secret('private') } }", false),
        ("single { children { public = secret('private') } }", true),
    ] {
        for prefix in ["", "let input = read "] {
            let inventory = syntax(
                &format!("{prefix}mock.test.Positions {{ {body} }}"),
                "main.crn",
            );
            let report =
                inventory.judge_with_schemas(None, SecretUseSchemaSource::Available(&schemas));
            assert_eq!(
                report.findings().len(),
                usize::from(rejects),
                "{body}: {report:?}"
            );
            assert!(report.findings().iter().all(|finding| finding.position_kind() == Some(SecretPositionKind::ListElement)));
            let empty = SchemaRegistry::new();
            for unavailable in [
                SecretUseSchemaSource::Unavailable,
                SecretUseSchemaSource::Available(&empty),
            ] {
                assert!(
                    inventory
                        .judge_with_schemas(None, unavailable)
                        .findings()
                        .is_empty()
                );
            }
        }
    }
    let missing = syntax(
        "mock.test.Missing { entries = [{ public = secret('private') }] }",
        "main.crn",
    );
    assert!(
        missing
            .judge_with_schemas(None, SecretUseSchemaSource::Available(&schemas))
            .findings()
            .is_empty()
    );
}

#[test]
fn bare_list_secret_keeps_expression_rejection_without_schema_evidence() {
    let source = "mock.test.resource { rules = [secret('s'), 'public'] }";
    let inventory = syntax(source, "main.crn");
    let schemas = block_alias_schemas();
    let empty = SchemaRegistry::new();
    for schemas in [
        SecretUseSchemaSource::Unavailable,
        SecretUseSchemaSource::Available(&empty),
        SecretUseSchemaSource::Available(&schemas),
    ] {
        let report = inventory.judge_with_schemas(None, schemas);
        let [finding] = report.findings() else {
            panic!("{report:?}")
        };
        assert_eq!(
            finding.position_kind(),
            Some(SecretPositionKind::Expression)
        );
        assert_eq!(finding.message(), SecretUseCode::SecretPosition.message());
        assert_eq!(
            finding.location().span().start_column(),
            source.find("secret(").unwrap() + 1
        );
    }
}
