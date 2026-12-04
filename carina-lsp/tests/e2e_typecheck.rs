//! End-to-end type-check tests covering parse → resolve → validate (#2215).
//!
//! Each scenario builds a directory-shaped fixture (`main.crn`,
//! `exports.crn`, `providers.crn`) under `tempfile::tempdir()` and runs the
//! LSP `DiagnosticEngine::analyze` against it. The point is to
//! catch interaction bugs between parsing, resolution, and schema validation
//! that the existing per-`AttributeType::validate` unit tests miss — and to
//! enforce the "directory-scoped, never single-file" rule from `CLAUDE.md`
//! for type checking.
//!
//! CLI parity (`carina validate` produces the same diagnostic set) is left
//! to a follow-up because exercising the CLI binary in tests requires a
//! provider plugin that is not built in this repo. These LSP-side tests
//! still pin the parse → resolve → validate pipeline end-to-end.

mod support;

use carina_core::schema::{
    AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry, StructField, legacy_validator,
};
use support::fixture::{analyze, engine_with_schemas, single_schema_map, write_fixture};

#[test]
fn ambiguous_map_shaped_union_checks_upstream_reference_types_across_files() {
    use tower_lsp::lsp_types::DiagnosticSeverity;

    let schemas = single_schema_map(
        ResourceSchema::new("r.res").attribute(
            AttributeSchema::optional(
                "name",
                AttributeType::union(vec![
                    AttributeType::map(AttributeType::string()),
                    AttributeType::struct_(
                        "Count",
                        vec![StructField::optional("count", AttributeType::string()).build()],
                    ),
                ]),
            )
            .build(),
        ),
    );
    for (ty, value, accepted) in [("Int", "42", false), ("String", "'count'", true)] {
        let fixture = write_fixture(&[
            ("providers.crn", "provider test {}\n"),
            (
                "upstream.crn",
                "let orgs = upstream_state { source = './organizations' }\n",
            ),
            (
                "consumer.crn",
                "test.r.res {\n  name = { count = orgs.count }\n}\n",
            ),
        ]);
        std::fs::create_dir(fixture.path().join("organizations")).unwrap();
        std::fs::write(
            fixture.path().join("organizations/exports.crn"),
            format!("exports {{ count: {ty} = {value} }}\n"),
        )
        .unwrap();
        let engine = engine_with_schemas(schemas.clone());
        for file in ["providers.crn", "upstream.crn", "consumer.crn"] {
            let diagnostics = analyze(&engine, &fixture, file);
            if accepted || file != "consumer.crn" {
                assert!(diagnostics.is_empty(), "{ty}, {file}: {diagnostics:#?}");
            } else {
                assert_eq!(diagnostics.len(), 1, "{ty}, {file}: {diagnostics:#?}");
                assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::WARNING));
                assert!(
                    diagnostics[0].message.contains(
                        "cannot assign Int to 'name': expected String, got Int (from orgs.count)"
                    ),
                    "{diagnostics:#?}"
                );
                assert_eq!(diagnostics[0].range.start.line, 1);
            }
        }
    }
}

#[test]
fn single_reference_interpolation_scalar_constraints_and_module_call() {
    use carina_core::schema::TypeIdentity;
    use tower_lsp::lsp_types::DiagnosticSeverity;

    let schemas = single_schema_map(
        ResourceSchema::new("r.scalar")
            .attribute(AttributeSchema::provider_populated("port", AttributeType::int()).build())
            .attribute(
                AttributeSchema::provider_populated("value", AttributeType::string()).build(),
            )
            .attribute(AttributeSchema::optional("plain", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional(
                    "digits",
                    AttributeType::refined_string(
                        Some(TypeIdentity::new(Some("test"), ["r"], "Digits")),
                        Some(carina_core::schema::PatternSpec::new(
                            "^[0-9]+$",
                            carina_core::schema::PatternMatch::Full,
                        )),
                        Some((Some(2), Some(4))),
                        None,
                    ),
                )
                .build(),
            ),
    );
    let engine = engine_with_schemas(schemas);
    for module in [false, true] {
        for (origin, rhs, attribute, accepted) in [
            ("let port = 42", "\"${port}\"", "plain", true),
            ("let port = source.port", "\"${port}\"", "plain", true),
            ("let port = 42", "\"${port}\"", "digits", true),
            ("let port = 1", "\"${port}\"", "digits", false),
            ("let port = 12345", "\"${port}\"", "digits", false),
            ("let port = -42", "\"${port}\"", "digits", false),
            ("let port = source.port", "\"${port}\"", "digits", !module),
            ("let x = source.value", "\"${x}\"", "digits", false),
            ("let x = source.digits", "\"${x}\"", "digits", true),
            ("let x = source.value", "\"${x}-inline\"", "digits", !module),
        ] {
            let fixture = write_fixture(&[
                ("providers.crn", "provider test {}\n"),
                ("source.crn", "let source = test.r.scalar {}\n"),
                ("aliases.crn", &format!("{origin}\n")),
                ("main.crn", ""),
            ]);
            let source = if module {
                std::fs::create_dir(fixture.path().join("child")).unwrap();
                let ty = if attribute == "plain" {
                    "String"
                } else {
                    "test.r.Digits"
                };
                std::fs::write(
                    fixture.path().join("child/arguments.crn"),
                    format!("arguments {{ value: {ty} }}\n"),
                )
                .unwrap();
                std::fs::write(
                    fixture.path().join("child/main.crn"),
                    "attributes { result = value }\n",
                )
                .unwrap();
                format!(
                    "let template = use {{ source = './child' }}\nlet sink = template {{ value = {rhs} }}\n"
                )
            } else {
                format!("let sink = test.r.scalar {{ {attribute} = {rhs} }}\n")
            };
            std::fs::write(fixture.path().join("main.crn"), &source).unwrap();
            let errors: Vec<_> = analyze(&engine, &fixture, "main.crn")
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            assert_eq!(
                errors.is_empty(),
                accepted,
                "{module}: {origin}: {source}: {errors:#?}"
            );
        }
    }
}

#[test]
fn single_reference_interpolation_matches_direct_directory_diagnostic() {
    use carina_core::schema::TypeIdentity;
    use tower_lsp::lsp_types::DiagnosticSeverity;

    let schemas = single_schema_map(
        ResourceSchema::new("r.typed")
            .attribute(
                AttributeSchema::provider_populated("value", AttributeType::string()).build(),
            )
            .attribute(
                AttributeSchema::optional(
                    "role_name",
                    AttributeType::refined_string(
                        Some(TypeIdentity::new(Some("test"), ["r"], "RoleName")),
                        None,
                        None,
                        None,
                    ),
                )
                .build(),
            ),
    );
    let engine = engine_with_schemas(schemas);
    for module in [false, true] {
        for (ty, attribute, accepted) in [
            ("String", "value", false),
            ("test.r.RoleName", "role_name", true),
        ] {
            let fixture = write_fixture(&[
                (
                    "providers.crn",
                    if module { "provider test {}\n" } else { "" },
                ),
                ("source.crn", "let source = test.r.typed {}\n"),
                ("aliases.crn", &format!("let x = source.{attribute}\n")),
                ("main.crn", ""),
            ]);
            let (file, reference) = if module {
                std::fs::write(
                    fixture.path().join("main.crn"),
                    "let template = use { source = './child' }\nlet child = template { name = x }\n",
                )
                .unwrap();
                std::fs::create_dir(fixture.path().join("child")).unwrap();
                std::fs::write(
                    fixture.path().join("child/arguments.crn"),
                    format!("arguments {{ name: {ty} }}\n"),
                )
                .unwrap();
                ("child/main.crn", "name")
            } else {
                ("main.crn", "x")
            };
            let sink = fixture.path().join(file);
            let source = |rhs: &str| {
                if module {
                    format!("test.r.typed {{\n  role_name = {rhs}\n}}\n")
                } else {
                    format!("attributes {{\n  role_name: test.r.RoleName = {rhs}\n}}\n")
                }
            };
            std::fs::write(&sink, source(reference)).unwrap();
            let direct: Vec<_> = analyze(&engine, &fixture, file)
                .into_iter()
                .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            assert_eq!(direct.len(), usize::from(!accepted), "{direct:#?}");
            let mut siblings = vec!["source.crn", "aliases.crn", "providers.crn"];
            if module {
                siblings.extend(["main.crn", "child/arguments.crn"]);
            }
            let direct_siblings: Vec<_> = siblings
                .iter()
                .map(|sibling| analyze(&engine, &fixture, sibling))
                .collect();
            std::fs::write(&sink, source(&format!("\"${{{reference}}}\""))).unwrap();
            let wrapped: Vec<_> = analyze(&engine, &fixture, file)
                .into_iter()
                .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            assert_eq!(wrapped.len(), direct.len(), "{module}: {ty}: {wrapped:#?}");
            for (wrapped, direct) in wrapped.iter().zip(&direct) {
                assert_eq!(wrapped.message, direct.message);
                assert_eq!(wrapped.severity, Some(DiagnosticSeverity::ERROR));
                assert_eq!(wrapped.source, direct.source);
                assert_eq!(wrapped.code, direct.code);
                assert_eq!(wrapped.range.start.line, 1);
            }
            for (sibling, direct) in siblings.iter().zip(direct_siblings) {
                let diagnostics = analyze(&engine, &fixture, sibling);
                assert_eq!(diagnostics, direct, "{module}: {ty}: {sibling}");
            }
        }
    }
}

#[test]
fn authored_expression_unsaved_fallback_owns_one_exact_diagnostic() {
    use std::sync::Arc;
    use tower_lsp::lsp_types::{DiagnosticSeverity, Position, Range};
    let fixture = write_fixture(&[
        ("main.crn", "let b = a ?? 'valid'\n"),
        ("origin.crn", "let first = 'present'\n"),
        ("aliases.crn", "let a = first\n"),
        ("exports.crn", "exports {}\n"),
        ("providers.crn", ""),
        ("backend.crn", "backend local { path = 'state.json' }\n"),
    ]);
    let engine = engine_with_schemas(SchemaRegistry::new());
    let path = fixture.path().join("main.crn");
    let doc = carina_lsp::document::Document::new_with_path(
        "let b = a ?? 42\n".into(),
        path.clone(),
        Arc::new(carina_core::parser::ProviderContext::new(
            carina_core::EnvironmentSnapshot::empty(),
        )),
    );
    let diagnostics = engine.analyze(&doc, Some(&path));
    let errors = diagnostics
        .iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .collect::<Vec<_>>();
    assert_eq!(errors.len(), 1, "{diagnostics:#?}");
    assert!(
        errors[0].message.contains("String") && errors[0].message.contains("Int"),
        "{errors:#?}"
    );
    assert_eq!(
        errors[0].range,
        Range::new(Position::new(0, 13), Position::new(0, 15))
    );
    for sibling in ["origin.crn", "aliases.crn", "exports.crn"] {
        assert!(
            analyze(&engine, &fixture, sibling)
                .iter()
                .all(|d| d.severity != Some(DiagnosticSeverity::ERROR)),
            "{sibling}"
        );
    }
}

fn count_with(diags: &[tower_lsp::lsp_types::Diagnostic], substring: &str) -> usize {
    diags
        .iter()
        .filter(|d| d.message.contains(substring))
        .count()
}

/// Cheap helper for assertion failure messages: pull just the messages out
/// of a diagnostic slice for `{:?}` printing, so each test doesn't have to
/// build the same `Vec<&String>` inline.
fn messages_of(diags: &[tower_lsp::lsp_types::Diagnostic]) -> Vec<&String> {
    diags.iter().map(|d| &d.message).collect()
}

fn fixture_enum_segment_as_aws_value(s: &str) -> String {
    // Mirrors the old last-dot-segment semantics for these dot-free fixture
    // values, then rewrites DSL underscores to AWS hyphens.
    s.split('.').next_back().unwrap_or(s).replace('_', "-")
}

// ---------------------------------------------------------------
// Scenario 1: Enum with bare / TypeQualified / fully-qualified
// ---------------------------------------------------------------

fn enum_schemas() -> SchemaRegistry {
    let mode = AttributeType::enum_(
        carina_core::schema::enum_identity("Mode", Some("test.r")),
        Some(vec!["fast".to_string(), "slow".to_string()]),
        vec![],
        None,
        None,
    );
    single_schema_map(
        ResourceSchema::new("r.mode_holder")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("mode", mode).build()),
    )
}

#[test]
fn enum_bare_typequalified_fully_qualified_all_pass() {
    let engine = engine_with_schemas(enum_schemas());
    // All three accepted shapes side-by-side. None should produce a Mode diag.
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
test.r.mode_holder {
    name = "a"
    mode = fast
}
test.r.mode_holder {
    name = "b"
    mode = Mode.slow
}
test.r.mode_holder {
    name = "c"
    mode = test.r.Mode.fast
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    assert_eq!(
        count_with(&diags, "Mode"),
        0,
        "expected no Mode diagnostics, got: {:?}",
        messages_of(&diags),
    );
}

#[test]
fn enum_invalid_value_reports_diagnostic() {
    let engine = engine_with_schemas(enum_schemas());
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
test.r.mode_holder {
    name = "a"
    mode = "bogus"
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    // The bad value must surface in a diagnostic so users can locate it.
    assert!(
        diags.iter().any(|d| d.message.contains("bogus")),
        "expected diagnostic mentioning the bad value `bogus`, got: {:?}",
        messages_of(&diags),
    );
}

// ---------------------------------------------------------------
// Scenario 2: Custom type with `to_dsl` normalization (Region-like)
// ---------------------------------------------------------------

fn region_schemas() -> SchemaRegistry {
    // Mirrors the production `aws_region()` shape (#2248): the `Custom`
    // validate path does **not** consult the schema-level `to_dsl`
    // callback — only `Enum` validation does, for alias matching.
    // So a `Custom` validator that wants to accept both DSL
    // (`test.Region.ap_northeast_1`) and raw AWS-string (`"ap-northeast-1"`)
    // forms must normalise inside the callback, exactly as
    // `carina-aws-types::types::aws_region` does.
    fn validate_region(v: &carina_core::resource::Value) -> Result<(), String> {
        const VALID: &[&str] = &["ap-northeast-1", "us-west-2"];
        if let carina_core::resource::Value::Concrete(
            carina_core::resource::ConcreteValue::String(s),
        ) = v
        {
            // Same shape as `aws_region()`: strip any namespace prefix
            // (DSL form) and rewrite `_` → `-` to get the AWS form.
            let normalized = fixture_enum_segment_as_aws_value(s.expose_plaintext());
            if VALID.contains(&normalized.as_str()) {
                return Ok(());
            }
            return Err(format!("invalid Region '{}'", s.expose_plaintext()));
        }
        Err("expected string".to_string())
    }
    let region_custom = AttributeType::enum_(
        carina_core::schema::enum_identity("Region", Some("test")),
        None,
        vec![],
        Some(legacy_validator(move |value| {
            validate_region(value).map_err(Into::into)
        })),
        Some(carina_core::schema::DslTransform::HyphenToUnderscore),
    );

    single_schema_map(
        ResourceSchema::new("r.region_holder")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("region", region_custom).build()),
    )
}

#[test]
fn region_accepts_bare_and_typequalified_forms() {
    let engine = engine_with_schemas(region_schemas());
    // Bare and `TypeName.member` shorthands both resolve to the canonical
    // `test.Region.ap_northeast_1` and pass the validator.
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
let a = test.r.region_holder {
    name = "a"
    region = ap_northeast_1
}
let b = test.r.region_holder {
    name = "b"
    region = Region.us_west_2
}
let c = test.r.region_holder {
    name = "c"
    region = test.Region.ap_northeast_1
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    assert_eq!(
        count_with(&diags, "Region") + count_with(&diags, "region"),
        0,
        "expected no Region diagnostics, got: {:?}",
        messages_of(&diags),
    );
}

#[test]
fn region_accepts_aws_string_form() {
    // The AC of #2248: a Custom type with a hyphen-tolerant validator
    // must accept the raw AWS string form (`"ap-northeast-1"`) just as it
    // accepts the DSL form (`ap_northeast_1`). The schema's `to_dsl`
    // callback alone is *not* enough — the `Custom` validate path does
    // not consult it, so the validator itself has to handle both shapes.
    let engine = engine_with_schemas(region_schemas());
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
let a = test.r.region_holder {
    name = "a"
    region = "ap-northeast-1"
}
let b = test.r.region_holder {
    name = "b"
    region = "us-west-2"
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    assert_eq!(
        count_with(&diags, "Region") + count_with(&diags, "region"),
        0,
        "expected no Region diagnostics for raw AWS string form, got: {:?}",
        messages_of(&diags),
    );
}

#[test]
fn region_rejects_unknown_value() {
    let engine = engine_with_schemas(region_schemas());
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
test.r.region_holder {
    name = "a"
    region = mars_1
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    assert!(
        diags
            .iter()
            .any(|d| d.message.contains("Region") || d.message.contains("mars")),
        "expected a diagnostic mentioning the bad region, got: {:?}",
        messages_of(&diags),
    );
}

// ---------------------------------------------------------------
// Scenario 3: nested-Struct field type mismatch
//
// Two flavours: a single nested Struct (kept here because it pins the
// pure recursion path) and a `List<Struct>` flavour (#2249) that uses
// `with_block_name` so the user writes repeated `outer { ... }` blocks
// — list literals (`outer = [{...}]`) trip the prefer-block-syntax
// warning and short-circuit the type-check.
// ---------------------------------------------------------------

fn nested_struct_schemas() -> SchemaRegistry {
    // Single Struct holding another single Struct — keeps the fixture in
    // block syntax (no list literals) so the test exercises only the
    // nested-Struct type-check path, not the prefer-block-syntax warning.
    let inner = AttributeType::struct_(
        "Inner".to_string(),
        vec![StructField::optional("leaf", AttributeType::int()).build()],
    );
    let outer = AttributeType::struct_(
        "Outer".to_string(),
        vec![
            StructField::optional("inner", inner).build(),
            StructField::optional("label", AttributeType::string()).build(),
        ],
    );

    single_schema_map(
        ResourceSchema::new("r.nested")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("outer", outer).build()),
    )
}

#[test]
fn nested_struct_int_field_with_string_value_diagnoses() {
    let engine = engine_with_schemas(nested_struct_schemas());
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
test.r.nested {
    name = "a"
    outer = {
        label = "x"
        inner = { leaf = "not-an-int" }
    }
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    // The mismatch is on `leaf` which is an `Int` field; the message must
    // anchor on the field name OR the offending value.
    assert!(
        diags.iter().any(|d| d.message.contains("leaf")
            || d.message.contains("Int")
            || d.message.contains("not-an-int")),
        "expected diagnostic for nested Int field type mismatch, got: {:?}",
        messages_of(&diags),
    );
}

// ---------------------------------------------------------------
// Scenario 4: Union with multiple member candidates
// ---------------------------------------------------------------

fn union_schemas() -> SchemaRegistry {
    let union = AttributeType::union(vec![AttributeType::int(), AttributeType::string()]);
    single_schema_map(
        ResourceSchema::new("r.union")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("value", union).build()),
    )
}

#[test]
fn union_accepts_either_member() {
    let engine = engine_with_schemas(union_schemas());
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
test.r.union {
    name = "a"
    value = 42
}
test.r.union {
    name = "b"
    value = "hello"
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    let value_diags = count_with(&diags, "Type mismatch");
    assert_eq!(
        value_diags,
        0,
        "expected no Type mismatch diagnostics on union members, got: {:?}",
        messages_of(&diags),
    );
}

#[test]
fn union_rejects_non_member_type() {
    let engine = engine_with_schemas(union_schemas());
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
test.r.union {
    name = "a"
    value = true
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    // Bool doesn't match any Union(Int, String) member, so the engine
    // should anchor on the `value` field or the rejected `Bool` type.
    assert!(
        diags.iter().any(|d| d.message.contains("value")
            || d.message.contains("Bool")
            || d.message.contains("Union")),
        "expected diagnostic for Bool not matching Union<Int, String>, got: {:?}",
        messages_of(&diags),
    );
}

// ---------------------------------------------------------------
// Scenario 5: ResourceRef pointing to a binding declared in a sibling file
// ---------------------------------------------------------------

fn resource_ref_schemas() -> SchemaRegistry {
    // Producer: declares a `name` and an `id` attribute marked read-only
    // (provider-computed). Consumers reference it via `<binding>.id`.
    let producer = ResourceSchema::new("r.producer")
        .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
        .attribute(AttributeSchema::provider_populated("id", AttributeType::string()).build());

    // Consumer: takes a string `target_id`. The fixture below feeds it the
    // producer's computed `id` via a ResourceRef declared in a sibling file.
    let consumer = ResourceSchema::new("r.consumer")
        .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
        .attribute(AttributeSchema::optional("target_id", AttributeType::string()).build());

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        producer.resource_type().to_string(),
        producer.validate().expect("schema fixture must be valid"),
    );
    schemas.insert(
        consumer.resource_type().to_string(),
        consumer.validate().expect("schema fixture must be valid"),
    );
    schemas
}

#[test]
fn resource_ref_across_sibling_files_resolves() {
    let engine = engine_with_schemas(resource_ref_schemas());
    let fixture = write_fixture(&[
        (
            "main.crn",
            r#"
test.r.consumer {
    name = "c1"
    target_id = upstream.id
}
"#,
        ),
        (
            "exports.crn",
            r#"
let upstream = test.r.producer {
    name = "p1"
}
"#,
        ),
    ]);
    let diags = analyze(&engine, &fixture, "main.crn");
    let undefined = diags
        .iter()
        .filter(|d| d.message.contains("upstream") && d.message.contains("Undefined"))
        .count();
    assert_eq!(
        undefined,
        0,
        "expected `upstream` to resolve from sibling file; got: {:?}",
        messages_of(&diags),
    );
}

// ---------------------------------------------------------------
// Scenario 6: Unknown attribute with `suggestion`
// ---------------------------------------------------------------

fn typed_ref_anonymous_refined_string_schemas() -> SchemaRegistry {
    use carina_core::schema::TypeIdentity;

    let named = AttributeType::refined_string(
        Some(TypeIdentity::new(Some("test"), Vec::<String>::new(), "Arn")),
        None,
        None,
        None,
    );
    let refined = AttributeType::refined_string(
        None,
        Some(carina_core::schema::PatternSpec::new(
            r"^[ -~]+$".to_string(),
            carina_core::schema::PatternMatch::Full,
        )),
        Some((Some(1), Some(1024))),
        None,
    );
    let mut schemas = SchemaRegistry::new();
    for schema in [
        ResourceSchema::new("r.TypedProducer")
            .attribute(AttributeSchema::provider_populated("typed_out", named).build()),
        ResourceSchema::new("r.RefinedConsumer")
            .attribute(AttributeSchema::optional("x", refined.clone()).build())
            .attribute(AttributeSchema::optional("xs", AttributeType::list(refined)).build()),
        ResourceSchema::new("r.NamedConsumer").attribute(
            AttributeSchema::required(
                "arn",
                AttributeType::refined_string(
                    Some(TypeIdentity::new(Some("test"), ["iam", "Role"], "Arn")),
                    None,
                    None,
                    None,
                ),
            )
            .build(),
        ),
    ] {
        schemas.insert("test", schema.validate().expect("typed reference schema"));
    }
    schemas
}

#[test]
fn typed_ref_anonymous_refined_string_has_no_type_mismatch_diagnostic() {
    let engine = engine_with_schemas(typed_ref_anonymous_refined_string_schemas());
    let fixture = write_fixture(&[
        ("providers.crn", "provider test {}\n"),
        ("producer.crn", "let producer = test.r.TypedProducer {}\n"),
        (
            "consumer.crn",
            "test.r.RefinedConsumer {\n  x = producer.typed_out\n  xs = [producer.typed_out]\n}\n",
        ),
    ]);
    let diags = analyze(&engine, &fixture, "consumer.crn");
    assert!(
        diags.is_empty(),
        "typed references must defer anonymous String constraints to resolution; got: {:?}",
        messages_of(&diags),
    );
}

#[test]
fn typed_ref_anonymous_ranged_int_has_no_type_mismatch_diagnostic() {
    use carina_core::schema::TypeIdentity;

    let mut schemas = SchemaRegistry::new();
    for schema in [
        ResourceSchema::new("r.TypedProducer").attribute(
            AttributeSchema::provider_populated(
                "typed_port",
                AttributeType::refined_int(
                    Some(TypeIdentity::new(
                        Some("test"),
                        Vec::<String>::new(),
                        "Port",
                    )),
                    None,
                ),
            )
            .build(),
        ),
        ResourceSchema::new("r.RefinedConsumer").attribute(
            AttributeSchema::optional(
                "port",
                AttributeType::refined_int(None, Some((Some(1), Some(1024)))),
            )
            .build(),
        ),
    ] {
        schemas.insert(
            "test",
            schema.validate().expect("typed reference Int schema"),
        );
    }
    let engine = engine_with_schemas(schemas);
    let fixture = write_fixture(&[
        ("providers.crn", "provider test {}\n"),
        ("producer.crn", "let producer = test.r.TypedProducer {}\n"),
        (
            "consumer.crn",
            "test.r.RefinedConsumer {\n  port = producer.typed_port\n}\n",
        ),
    ]);
    let diags = analyze(&engine, &fixture, "consumer.crn");
    assert!(
        diags.is_empty(),
        "typed references must defer anonymous Int constraints to resolution; got: {:?}",
        messages_of(&diags),
    );
}

#[test]
fn typed_ref_anonymous_refined_string_named_mismatch_keeps_diagnostic() {
    let engine = engine_with_schemas(typed_ref_anonymous_refined_string_schemas());
    let fixture = write_fixture(&[
        ("providers.crn", "provider test {}\n"),
        ("producer.crn", "let producer = test.r.TypedProducer {}\n"),
        (
            "consumer.crn",
            "test.r.NamedConsumer {\n  arn = producer.typed_out\n}\n",
        ),
    ]);
    let diags = analyze(&engine, &fixture, "consumer.crn");
    assert_eq!(diags.len(), 1, "{:?}", messages_of(&diags));
    for expected in [
        "Type mismatch:",
        "got test.Arn",
        "test.iam.Role.Arn",
        "producer.typed_out",
    ] {
        assert!(
            diags[0].message.contains(expected),
            "{:?}",
            messages_of(&diags)
        );
    }
}

#[test]
fn unknown_attribute_emits_suggestion() {
    let engine = engine_with_schemas(single_schema_map(
        ResourceSchema::new("r.suggester")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("description", AttributeType::string()).build()),
    ));
    // Misspell `description` as `descritpion` — engine should suggest the
    // correct name in its diagnostic message.
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
test.r.suggester {
    name = "a"
    descritpion = "x"
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    let suggestion_hit = diags
        .iter()
        .find(|d| d.message.contains("descritpion") && d.message.contains("description"));
    assert!(
        suggestion_hit.is_some(),
        "expected an unknown-attribute diagnostic suggesting `description`, got: {:?}",
        messages_of(&diags),
    );
}

// ---------------------------------------------------------------
// Scenario 3b: List<Struct> with nested-Struct field error (#2249)
//
// `with_block_name("outer")` lets the user write repeated `outer { ... }`
// blocks instead of a list literal `outer = [{...}]`. The list literal
// would trip the LSP prefer-block-syntax warning before the type-check
// could reach the bad field, masking the diagnostic this test is here
// to pin.
// ---------------------------------------------------------------

fn list_struct_schemas() -> SchemaRegistry {
    let inner = AttributeType::struct_(
        "Inner".to_string(),
        vec![StructField::optional("leaf", AttributeType::int()).build()],
    );
    let outer = AttributeType::list(AttributeType::struct_(
        "Outer".to_string(),
        vec![
            StructField::optional("inner", inner).build(),
            StructField::optional("label", AttributeType::string()).build(),
        ],
    ));

    single_schema_map(
        ResourceSchema::new("r.list_nested")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional("outer", outer)
                    .with_block_name("outer")
                    .build(),
            ),
    )
}

#[test]
fn list_struct_int_field_with_string_value_diagnoses() {
    let engine = engine_with_schemas(list_struct_schemas());
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
test.r.list_nested {
    name = "a"
    outer {
        label = "first"
        inner = { leaf = 30 }
    }
    outer {
        label = "second"
        inner = { leaf = "not-an-int" }
    }
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    // Guardrail: prefer-block-syntax warnings must not leak in for this
    // schema shape; if one does, the test below would silently pass on
    // the warning instead of the type-check.
    assert!(
        diags
            .iter()
            .all(|d| !d.message.contains("Prefer block syntax")),
        "prefer-block-syntax warning leaked in despite `with_block_name`, got: {:?}",
        messages_of(&diags),
    );
    assert!(
        diags.iter().any(|d| d.message.contains("leaf")
            || d.message.contains("Int")
            || d.message.contains("not-an-int")),
        "expected diagnostic for nested Int field in repeated `outer` block, got: {:?}",
        messages_of(&diags),
    );
}

// Rename variant: schema attribute is plural (`rules`), block name is
// singular (`rule`) — the realistic AWS shape (`bucket.lifecycle.rules` +
// repeated `rule { ... }` blocks). The single-schema-shape test above
// would silently pass even if the LSP forgot to honour the rename, so a
// dedicated case is needed.
fn list_struct_renamed_block_schemas() -> SchemaRegistry {
    let rule = AttributeType::list(AttributeType::struct_(
        "Rule".to_string(),
        vec![StructField::optional("days", AttributeType::int()).build()],
    ));

    single_schema_map(
        ResourceSchema::new("r.renamed_block")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional("rules", rule)
                    .with_block_name("rule")
                    .build(),
            ),
    )
}

#[test]
fn list_struct_renamed_block_int_field_with_string_value_diagnoses() {
    let engine = engine_with_schemas(list_struct_renamed_block_schemas());
    let fixture = write_fixture(&[(
        "main.crn",
        r#"
test.r.renamed_block {
    name = "a"
    rule {
        days = 7
    }
    rule {
        days = "not-an-int"
    }
}
"#,
    )]);
    let diags = analyze(&engine, &fixture, "main.crn");
    assert!(
        diags
            .iter()
            .all(|d| !d.message.contains("Prefer block syntax")),
        "prefer-block-syntax warning leaked in despite `with_block_name`, got: {:?}",
        messages_of(&diags),
    );
    assert!(
        diags.iter().any(|d| d.message.contains("days")
            || d.message.contains("Int")
            || d.message.contains("not-an-int")),
        "expected diagnostic for Int field in repeated `rule` block (attribute is `rules`), got: {:?}",
        messages_of(&diags),
    );
}

#[test]
fn pattern_modes_directory_typecheck() {
    for (attribute, value, accepted) in [
        ("full", "xabcx", false),
        ("substring", "xabcx", true),
        ("substring", "xyz", false),
        ("full", "abc", true),
    ] {
        let source =
            format!("let patterned = mock.test.pattern_modes {{ {attribute} = '{value}' }}\n");
        let exports = format!("exports {{ marker = patterned.{attribute} }}\n");
        let fixture = write_fixture(&[
            ("providers.crn", "provider mock {}\n"),
            ("main.crn", &source),
            ("exports.crn", &exports),
        ]);
        let mut schemas = SchemaRegistry::new();
        for schema in carina_provider_mock::builtin_schemas() {
            schemas.insert("mock", schema);
        }
        let diagnostics = analyze(&engine_with_schemas(schemas), &fixture, "main.crn");
        assert_eq!(
            diagnostics.is_empty(),
            accepted,
            "{attribute}={value}: {diagnostics:#?}"
        );
        if !accepted {
            assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
            assert_eq!(
                diagnostics[0].severity,
                Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR)
            );
            assert!(
                diagnostics[0]
                    .message
                    .contains("does not match required pattern"),
                "{diagnostics:#?}"
            );
        }
    }
}
