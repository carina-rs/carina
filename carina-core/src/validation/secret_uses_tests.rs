use super::*;
use crate::parser::{SyntaxInventory, parse_syntax_inventory};
use std::path::Path;

#[path = "../../../carina-cli/tests/support/secret_positions.rs"]
mod fixtures;
use fixtures::{Fixture, resource, source};

fn syntax(source: &str, path: &str) -> SyntaxInventory {
    parse_syntax_inventory(source, Path::new(path))
        .unwrap()
        .syntax()
        .clone()
}

fn report(source: &str) -> SecretUseReport {
    syntax(source, "main.crn").secret_uses().judge(None)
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
            let report = inventory.secret_uses().judge(None);
            // This collector has no type report. Nonliteral Q3 payloads are
            // decided by the typed judgement, covered below and by CLI/LSP.
            let syntax_accepts = $accepts || stringify!($name).starts_with("q3_known_");
            assert_eq!(report.findings().is_empty(), syntax_accepts, "{report:?}");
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
    assert_codes(r#"let _ = decrypt("ciphertext")"#, &["secret-position"]);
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
        r#"mock.test.resource { comment = secret(decrypt("ciphertext")) }"#,
        &["secret-position"],
    );
}

#[test]
fn decrypt_positions_need_no_runtime_context() {
    assert_codes(
        r#"let src = read mock.test.resource { comment = secret("x") }
mock.test.resource { comment = src.name }"#,
        &[],
    );
    assert_codes(
        r#"let src = read mock.test.resource { comment = decrypt("ciphertext") }
mock.test.resource { comment = src.comment }"#,
        &["secret-reference"],
    );
    assert_codes(
        r#"mock.test.resource { comment = decrypt("ciphertext") }"#,
        &[],
    );
    assert_codes(
        r#"let unused = decrypt("ciphertext")"#,
        &["secret-position"],
    );
    assert_codes(
        r#"mock.test.resource { comment = decrypt({ key = "ciphertext" }) }"#,
        &["secret-position"],
    );
    assert_codes(
        r#"mock.test.resource { comment = decrypt(["ciphertext"]) }"#,
        &["secret-position"],
    );
    assert_codes(
        r#"let m = use { source = "./m" }
let instance = m { pw = decrypt("ciphertext") }"#,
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
    let report = inventory.secret_uses().judge(None);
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
    let report = expanded.secret_uses().judge(None);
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
fn reference_reads_inside_secret_and_decrypt_are_checked() {
    let seed = source(r#"comment = secret("x")"#);
    for body in [
        "comment = secret(src.comment)",
        "comment = decrypt(src.comment)",
    ] {
        assert_codes(&(seed.clone() + &resource(body)), &["secret-reference"]);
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
    assert_eq!(
        uses.leaves[0].path,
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
    inventory.extend(template.map_bindings(&mut |binding| scope.resolve(binding)));
    let report = inventory.secret_uses().judge(None);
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
        let report = inventory.secret_uses().judge(None);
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
    let report = inventory.secret_uses().judge(None);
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
        let types = judge_expressions(&parsed, &crate::schema::SchemaRegistry::new(), &config);
        let report = parsed
            .parser_binding_metadata
            .syntax()
            .secret_uses()
            .judge(Some(&types));
        assert_eq!(report.findings().len(), 1, "{report:?}");
        assert_eq!(report.findings()[0].code(), "secret-position");
    }
}

#[test]
fn literal_list_map_and_struct_fields_are_valid_with_core_built_schema() {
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
    let judged = crate::parser::retained::JudgedFile::new(parsed, &schemas, &config);
    assert!(judged.secret_uses().findings().is_empty());
    crate::validation::tests::validate_resource_ref_types_for_test(judged.file(), &schemas)
        .unwrap();
}
