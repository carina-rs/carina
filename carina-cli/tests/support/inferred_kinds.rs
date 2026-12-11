//! Directory fixtures and the issue #4655 admission matrix, shared with LSP.
use std::{fs, path::PathBuf};

#[derive(Clone, Debug)]
pub struct Case {
    pub id: String,
    pub upstream: String,
    pub source: String,
    pub parameter: String,
    pub expected: Option<String>,
    pub custom: bool,
    pub files: Vec<(&'static str, &'static str)>,
}

pub struct Fixture {
    pub root: tempfile::TempDir,
    pub down: PathBuf,
}

impl Fixture {
    pub fn new(case: &Case) -> Self {
        let root = tempfile::tempdir().unwrap();
        let down = root.path().join("down");
        for name in ["up", "down", "down/child"] {
            let directory = root.path().join(name);
            fs::create_dir_all(&directory).unwrap();
            if name != "down/child" {
                fs::write(directory.join("providers.crn"), "provider mock {}\n").unwrap();
                fs::write(
                    directory.join("backend.crn"),
                    "backend local { path = 'carina.state.json' }\n",
                )
                .unwrap();
            }
        }
        fs::write(root.path().join("up/main.crn"), &case.upstream).unwrap();
        fs::write(
            down.join("upstream.crn"),
            "let up = upstream_state { source = '../up' }\n",
        )
        .unwrap();
        fs::write(down.join("main.crn"), &case.source).unwrap();
        for (path, source) in &case.files {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
        }
        let body = if case.parameter == "Int" {
            "mock.iam.Role { role_name = 'child' max_session_duration = a }"
        } else {
            "mock.example.consumer { plain = 'child' }"
        };
        fs::write(
            down.join("child/main.crn"),
            format!("arguments {{ a: {} }}\n{body}\n", case.parameter),
        )
        .unwrap();
        Self { root, down }
    }
}

impl Case {
    pub fn location(&self, file: PathBuf) -> serde_json::Value {
        if self.id == "r6_let_coalesce_fitting_kind_bad_default" {
            return serde_json::json!({ "file": file, "range": { "start": { "line": 2, "column": 56 }, "end": { "line": 2, "column": 57 } } });
        }
        if self.id == "r4_single_member_upstream_loop_keeps_kind_check" {
            return serde_json::json!({ "file": file, "range": { "start": { "line": 1, "column": 11 }, "end": { "line": 1, "column": 15 } } });
        }
        if self.id == "no_exact_function_promise" {
            return serde_json::json!({ "file": file, "range": { "start": { "line": 2, "column": 15 }, "end": { "line": 2, "column": 22 } } });
        }
        if self.id == "literal_union_s4" {
            return serde_json::json!({ "file": file, "range": { "start": { "line": 1, "column": 14 }, "end": { "line": 1, "column": 28 } } });
        }
        let offset = self.source.find("up.").unwrap();
        let reference_len = self.source[offset..]
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
            .count();
        let prefix = &self.source[..offset];
        let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
        let column = prefix.rsplit('\n').next().unwrap().len() + 1;
        serde_json::json!({ "file": file, "range": {
            "start": { "line": line, "column": column },
            "end": { "line": line, "column": column + reference_len }
        } })
    }
}

fn assignment(context: &str, slot: &str, expected: &str, actual: &str) -> String {
    format!(
        "{context}cannot assign {actual} to '{slot}': expected {expected}, got {actual} (from up.x, which is inferred as {actual})"
    )
}

fn site(site: &str, slot: &str, ty: &str, fallback: &str) -> String {
    match site {
        "s1" => format!("{slot}\n"),
        "s2" => "let child = use { source = './child' }\nchild { a = up.x }\n".into(),
        "s3" => format!("fn f(v: {ty}): {ty} {{ v }}\nexports {{ y = f(up.x) }}\n"),
        "s4" => format!("exports {{ y: {ty} = up.x }}\n"),
        "s7_left" => format!("exports {{ y: {ty} = up.x ?? {fallback} }}\n"),
        "s7_right" => format!("exports {{ y: {ty} = {fallback} ?? up.x }}\n"),
        "s5" => "mock.example.consumer { plain = \"v-${up.x}\" }\n".into(),
        "s6" => "let c = for v in up.x { mock.example.consumer { plain = v } }\n".into(),
        "s8" => "exports { y = up.x }\n".into(),
        _ => panic!("unknown site {site}"),
    }
}

pub fn extend_schemas(
    mut schemas: Vec<carina_core::schema::ValidatedResourceSchema>,
) -> Vec<carina_core::schema::ValidatedResourceSchema> {
    use carina_core::schema::{
        AttributeSchema, AttributeType, ResourceSchema, StructField, TypeIdentity,
    };
    let choice = || {
        AttributeType::enum_(
            TypeIdentity::from_dotted("mock.KindSource.Choice"),
            Some(vec!["repo".into()]),
            Vec::new(),
            None,
            None,
        )
    };
    let name = || {
        AttributeType::refined_string(
            Some(TypeIdentity::from_dotted("mock.Name")),
            None,
            Some((Some(1), Some(8))),
            None,
        )
    };
    schemas.push(
        ResourceSchema::new("KindSource")
            .with_def("Text", AttributeType::string())
            .attribute(AttributeSchema::optional("ref_text", AttributeType::ref_("Text")).build())
            .attribute(AttributeSchema::optional("ref_attr", name()).build())
            .attribute(AttributeSchema::optional("converted_attr", name()).build())
            .attribute(
                AttributeSchema::optional(
                    "enum_payload",
                    AttributeType::struct_(
                        "EnumPayload",
                        vec![StructField::optional("choice", choice()).build()],
                    ),
                )
                .build(),
            )
            .attribute(AttributeSchema::optional("enum_map", AttributeType::map(choice())).build())
            .attribute(
                AttributeSchema::optional(
                    "payload",
                    AttributeType::struct_(
                        "Payload",
                        vec![
                            StructField::optional(
                                "choice",
                                AttributeType::union(vec![
                                    AttributeType::string(),
                                    AttributeType::int(),
                                ]),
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

pub fn cases() -> Vec<Case> {
    let upstreams = [
        (
            "k01",
            "exports { x = \"text\" }",
            "String",
            "String",
            "mock.example.consumer { plain = up.x }",
            "'fallback'",
        ),
        (
            "k02",
            "exports { x = 5 }",
            "Int",
            "Int",
            "mock.iam.Role { role_name = 'd' max_session_duration = up.x }",
            "1",
        ),
        (
            "k03",
            "exports { x = [\"a\", \"b\"] }",
            "list(String)",
            "list(String)",
            "mock.example.consumer { list = up.x }",
            "['fallback']",
        ),
        (
            "k04",
            "exports { x = { a = \"b\" } }",
            "object",
            "map(String)",
            "mock.example.consumer { nested = up.x }",
            "{ a = 'fallback' }",
        ),
        (
            "k05",
            "let r = mock.test.reference { name = 'u' key = 'k-1' }\nexports { x = r.key }",
            "String",
            "mock.keys.Key.Reference",
            "mock.test.reference { name = 'd' key = up.x }",
            "'k-2'",
        ),
        (
            "k06",
            "exports { x = 'dev' }",
            "String",
            "String",
            "mock.example.consumer { plain = up.x }",
            "'fallback'",
        ),
        (
            "k10",
            "let r = mock.test.resource { name = 'u' }\nexports { x = r.identifier }",
            "String",
            "String",
            "mock.example.consumer { plain = up.x }",
            "'fallback'",
        ),
    ];
    let mut cases = Vec::new();
    for (key, upstream, actual, fitting, fit_slot, fallback) in upstreams {
        for s in ["s1", "s2", "s3", "s4", "s7_left", "s7_right"] {
            let (ty, slot, label) = if key == "k02" || (s == "s1" && key == "k03") {
                ("String", "mock.example.consumer { plain = up.x }", "plain")
            } else if s == "s1" && key == "k04" {
                (
                    "list(String)",
                    "mock.example.consumer { list = up.x }",
                    "list",
                )
            } else {
                (
                    "Int",
                    "mock.iam.Role { role_name = 'd' max_session_duration = up.x }",
                    "max_session_duration",
                )
            };
            let message = match s {
                "s1" => assignment("", label, ty, actual),
                "s2" => assignment(
                    "module call 'child (anonymous call)': argument 'a': ",
                    "a",
                    ty,
                    actual,
                ),
                "s3" => format!(
                    "function 'f': parameter 'v' is declared as {ty}, but upstream export 'up.x' is inferred as {actual}"
                ),
                _ => assignment("export 'y': ", "y", ty, actual),
            };
            cases.push(Case {
                id: format!("{key}_{s}_misfit"),
                upstream: upstream.into(),
                source: site(s, slot, ty, if ty == "String" { "'fallback'" } else { "1" }),
                parameter: ty.into(),
                expected: Some(message),
                custom: false,
                files: Vec::new(),
            });
        }
        for s in ["s1", "s2", "s3", "s4", "s7_left", "s7_right", "s8"] {
            cases.push(Case {
                id: format!("{key}_{s}_fit"),
                upstream: upstream.into(),
                source: site(s, fit_slot, fitting, fallback),
                parameter: fitting.into(),
                expected: None,
                custom: false,
                files: Vec::new(),
            });
        }
        for s in ["s5", "s6"] {
            let expected = if s == "s5" && ["k03", "k04"].contains(&key) {
                Some(format!(
                    "string interpolation expected scalar value but up.x is inferred as {actual}"
                ))
            } else if s == "s6" && key != "k03" {
                Some(format!(
                    "for binding expected list iterable but up.x is inferred as {actual}"
                ))
            } else {
                None
            };
            cases.push(Case {
                id: format!("{key}_{s}"),
                upstream: upstream.into(),
                source: site(s, "", "", ""),
                parameter: "Int".into(),
                expected,
                custom: false,
                files: Vec::new(),
            });
        }
    }
    for (name, upstream) in [
        ("literal", "exports { x = \"text\" }"),
        ("quoted", "exports { x = 'dev' }"),
        ("interpolation", "let y = 'b'\nexports { x = \"a-${y}\" }"),
        ("join", "exports { x = join(',', ['a']) }"),
        ("cidr", "exports { x = cidr_subnet('10.0.0.0/16', 8, 1) }"),
    ] {
        for (identity, ty, slot, label, custom) in [
            (
                "reference",
                "mock.keys.Key.Reference",
                "mock.test.reference { name = 'd' key = up.x }",
                "key",
                false,
            ),
            (
                "refinement",
                "mock.Name",
                "mock.Sink { attr = up.x }",
                "attr",
                true,
            ),
        ] {
            for s in ["s1", "s2", "s4", "s7_left", "s7_right"] {
                let message = match s {
                    "s1" => assignment("", label, ty, "String"),
                    "s2" => assignment(
                        "module call 'child (anonymous call)': argument 'a': ",
                        "a",
                        ty,
                        "String",
                    ),
                    _ => assignment("export 'y': ", "y", ty, "String"),
                };
                cases.push(Case {
                    id: format!("made_{name}_{identity}_{s}"),
                    upstream: upstream.into(),
                    source: site(s, slot, ty, "'k-2'"),
                    parameter: ty.into(),
                    expected: Some(message),
                    custom,
                    files: Vec::new(),
                });
            }
        }
    }
    for (id, upstream, source, parameter, custom) in [
        (
            "schema_string_into_reference",
            "let r = mock.test.resource { name = 'u' }\nexports { x = r.name }",
            "mock.test.reference { name = 'd' key = up.x }",
            "String",
            false,
        ),
        (
            "schema_string_into_refinement",
            "let r = mock.test.resource { name = 'u' }\nexports { x = r.name }",
            "mock.Sink { attr = up.x }",
            "String",
            true,
        ),
        (
            "coalesce_mixed_string_provenance",
            "let r = mock.test.resource { name = 'u' }\nexports { x = r.name ?? 'fallback' }",
            "mock.test.reference { name = 'd' key = up.x }",
            "String",
            false,
        ),
        (
            "if_mixed_string_provenance",
            "let r = mock.test.resource { name = 'u' }\nexports { x = if true { r.name } else { 'fallback' } }",
            "mock.test.reference { name = 'd' key = up.x }",
            "String",
            false,
        ),
        (
            "map_key_value_for",
            "exports { x = { a = 'b' } }",
            "let c = for (k, v) in up.x { mock.example.consumer { plain = v } }",
            "String",
            false,
        ),
        (
            "map_into_struct",
            "exports { x = { storage_class = 'GLACIER' } }",
            "mock.test.resource { name = 'd' lifecycle_configuration = { transition = up.x } }",
            "String",
            false,
        ),
        (
            "list_map_into_list_struct",
            "exports { x = [{ action = 'allow' }] }",
            "mock.test.resource { name = 'd' rules = up.x }",
            "String",
            false,
        ),
        (
            "map_into_module_struct",
            "exports { x = { storage_class = 'GLACIER' } }",
            "let child = use { source = './child' }\nchild { a = up.x }",
            "struct { storage_class: String }",
            false,
        ),
        (
            "list_map_into_module_list_struct",
            "exports { x = [{ action = 'allow' }] }",
            "let child = use { source = './child' }\nchild { a = up.x }",
            "list(struct { action: String })",
            false,
        ),
        (
            "schema_union_passthrough",
            "let r = mock.KindSource { payload = { choice = 'v' } }\nexports { x = r.payload }",
            "mock.KindSource { payload = up.x }",
            "String",
            true,
        ),
        (
            "schema_ref_passthrough",
            "let r = mock.KindSource { ref_text = 'v' }\nexports { x = r.ref_text }",
            "mock.KindSource { ref_text = up.x }",
            "String",
            true,
        ),
        (
            "schema_enum_passthrough",
            "let r = mock.actions.OidcSubject { claim_keys = [mock.actions.OidcSubject.ClaimKey.repo] }\nexports { x = r.claim_keys }",
            "mock.actions.OidcSubject { claim_keys = up.x }",
            "String",
            true,
        ),
        (
            "int_widens_float",
            "exports { x = 5 }",
            "exports { y: Float = up.x }",
            "Float",
            false,
        ),
        (
            "bool_fit",
            "exports { x = true }",
            "exports { y: Bool = up.x }",
            "Bool",
            false,
        ),
        (
            "float_fit",
            "exports { x = 1.5 }",
            "exports { y: Float = up.x }",
            "Float",
            false,
        ),
        (
            "inexact_list_no_kind",
            "let selected = mock.actions.OidcSubject.ClaimKey.repo\nexports { x = [selected] }",
            "exports { y: list(String) = up.x }",
            "String",
            true,
        ),
        (
            "inexact_map_no_kind",
            "let selected = mock.actions.OidcSubject.ClaimKey.repo\nexports { x = { a = selected } }",
            "exports { y: map(String) = up.x }",
            "String",
            true,
        ),
    ] {
        cases.push(Case {
            id: id.into(),
            upstream: upstream.into(),
            source: format!("{source}\n"),
            parameter: parameter.into(),
            expected: None,
            custom,
            files: Vec::new(),
        });
    }
    for (id, upstream, source, expected, custom) in [
        (
            "recursive_list_misfit",
            "exports { x = [5] }",
            "mock.example.consumer { list = up.x }",
            Some(assignment("", "list", "list(String)", "list(Int)")),
            false,
        ),
        (
            "nested_list_misfit",
            "exports { x = [[5]] }",
            "exports { y: list(list(String)) = up.x }",
            Some(assignment(
                "export 'y': ",
                "y",
                "list(list(String))",
                "list(list(Int))",
            )),
            false,
        ),
        (
            "bool_misfit",
            "exports { x = true }",
            "exports { y: Int = up.x }",
            Some(assignment("export 'y': ", "y", "Int", "Bool")),
            false,
        ),
        (
            "float_misfit",
            "exports { x = 1.5 }",
            "exports { y: Int = up.x }",
            Some(assignment("export 'y': ", "y", "Int", "Float")),
            false,
        ),
        (
            "inexact_coalesce_no_kind",
            "let selected = mock.actions.OidcSubject.ClaimKey.repo\nexports { x = selected ?? 'repo' }",
            "mock.iam.Role { role_name = 'd' max_session_duration = up.x }",
            None,
            true,
        ),
        (
            "inexact_builtin_no_kind",
            "let selected = mock.actions.OidcSubject.ClaimKey.repo\nexports { x = join(',', [selected]) }",
            "mock.test.reference { name = 'd' key = up.x }",
            None,
            true,
        ),
    ] {
        cases.push(Case {
            id: id.into(),
            upstream: upstream.into(),
            source: format!("{source}\n"),
            parameter: "Int".into(),
            expected,
            custom,
            files: Vec::new(),
        });
    }
    for s in ["s2", "s4"] {
        let context = if s == "s2" {
            "module call 'child (anonymous call)': argument 'a': "
        } else {
            "export 'y': "
        };
        cases.push(Case {
            id: format!("literal_union_{s}"),
            upstream: "exports { x = 'dev' }".into(),
            source: site(s, "", "'dev' | 'prod'", ""),
            parameter: "'dev' | 'prod'".into(),
            expected: Some(format!(
                "{context}expected 'dev' | 'prod', got resource reference"
            )),
            custom: false,
            files: Vec::new(),
        });
    }
    for (identity, ty, slot, custom) in [
        (
            "reference",
            "mock.keys.Key.Reference",
            "mock.test.reference { name = 'd' key = up.x }",
            false,
        ),
        ("refinement", "mock.Name", "mock.Sink { attr = up.x }", true),
    ] {
        for s in ["s2", "s4", "s7_left", "s7_right"] {
            cases.push(Case {
                id: format!("schema_string_{identity}_{s}"),
                upstream: "let r = mock.test.resource { name = 'u' }\nexports { x = r.name }"
                    .into(),
                source: site(s, slot, ty, "'u'"),
                parameter: ty.into(),
                expected: None,
                custom,
                files: Vec::new(),
            });
        }
    }
    for (id, upstream, source, expected) in [
        (
            "enum_identifier_has_no_kind",
            "exports { x = mock.actions.OidcSubject.ClaimKey.repo }",
            "exports { y: Int = up.x }",
            None,
        ),
        (
            "schema_ref_has_no_kind",
            "let r = mock.KindSource { ref_text = 'v' }\nexports { x = r.ref_text }",
            "exports { y: Int = up.x }",
            None,
        ),
        (
            "schema_struct_with_union_field_is_object",
            "let r = mock.KindSource { payload = { choice = 'v' } }\nexports { x = r.payload }",
            "exports { y: Int = up.x }",
            Some(assignment("export 'y': ", "y", "Int", "object")),
        ),
        (
            "list_of_enum_has_no_kind",
            "let selected = mock.actions.OidcSubject.ClaimKey.repo\nexports { x = [selected] }",
            "exports { y: Int = up.x }",
            None,
        ),
        (
            "map_of_enum_has_no_kind",
            "let selected = mock.actions.OidcSubject.ClaimKey.repo\nexports { x = { a = selected } }",
            "exports { y: Int = up.x }",
            None,
        ),
        (
            "sole_enum_reference_interpolation_has_no_kind",
            "let selected = mock.actions.OidcSubject.ClaimKey.repo\nexports { x = \"${selected}\" }",
            "exports { y: Int = up.x }",
            None,
        ),
        (
            "function_result_exact",
            "fn f(v: Int): Int { v }\nexports { x = f(5) }",
            "exports { y: String = up.x }",
            Some(assignment("export 'y': ", "y", "String", "Int")),
        ),
        (
            "function_inexact_child",
            "let selected = mock.actions.OidcSubject.ClaimKey.repo\nfn f(v: String): Int { 5 }\nexports { x = f(selected) }",
            "exports { y: String = up.x }",
            None,
        ),
    ] {
        cases.push(Case {
            id: id.into(),
            upstream: upstream.into(),
            source: format!("{source}\n"),
            parameter: "String".into(),
            expected,
            custom: true,
            files: Vec::new(),
        });
    }
    cases.push(Case {
        id: "no_exact_function_promise".into(),
        upstream: "exports { x = mock.actions.OidcSubject.ClaimKey.repo }".into(),
        source: "fn f(v: String): String { v }\nexports { y = f(up.x) }\n".into(),
        parameter: "String".into(),
        expected: Some("function 'f': parameter 'v' is declared as String, but its argument comes from upstream export 'up.x', which has no declared type, so validate cannot prove it fits. Pass a value known at validate, or declare the export's type.".into()),
        custom: true,
                files: Vec::new(),
    });
    // S7's resource attributes also exercise coalesce beneath the schema walk.
    // Keep the annotated-export coalesce rows above as separate coverage.
    let resource_coalesces: Vec<_> = cases
        .iter()
        .filter(|case| case.id.contains("_s7_"))
        .map(|case| {
            let mut row = case.clone();
            let (head, label) = match row.parameter.as_str() {
                "String" => ("mock.example.consumer { ", "plain"),
                "Int" => ("mock.iam.Role { role_name = 'd' ", "max_session_duration"),
                "list(String)" => ("mock.example.consumer { ", "list"),
                "map(String)" => ("mock.example.consumer { ", "nested"),
                "mock.keys.Key.Reference" => ("mock.test.reference { name = 'd' ", "key"),
                "mock.Name" => ("mock.Sink { ", "attr"),
                ty => panic!("unmapped S7 resource type {ty}"),
            };
            let prefix = format!("exports {{ y: {} = ", row.parameter);
            let expression = row
                .source
                .strip_prefix(&prefix)
                .unwrap()
                .strip_suffix(" }\n")
                .unwrap();
            row.source = format!("{head}{label} = {expression} }}\n");
            row.id.push_str("_resource");
            row.custom = row.parameter == "mock.Name";
            row.expected = row.expected.map(|message| {
                message
                    .strip_prefix("export 'y': ")
                    .unwrap()
                    .replace("to 'y'", &format!("to '{label}'"))
            });
            row
        })
        .collect();
    cases.extend(resource_coalesces);
    cases.extend(round_one_cases());
    cases.extend(round_two_cases());
    cases.push(Case {
        id: "r3_multi_member_upstream_loop_defers_kind_checks".into(),
        upstream: "exports { a = 'k-1' b = 'k-2' }\n".into(),
        source: "let sinks = for v in [up.a, up.b] {\n  mock.KindSource {\n    converted_attr = v as mock.Name\n    ref_attr = v\n  }\n}\n".into(),
        parameter: "String".into(),
        expected: None,
        custom: true,
        files: Vec::new(),
    });
    cases.push(Case {
        id: "r4_single_member_upstream_loop_keeps_kind_check".into(),
        upstream: "exports { a = 'k-1' }\n".into(),
        source: "for v in [up.a] { mock.KindSource { ref_attr = v } }\n".into(),
        parameter: "String".into(),
        expected: Some(assignment("", "ref_attr", "mock.Name", "String").replace("up.x", "up.a")),
        custom: true,
        files: Vec::new(),
    });
    cases.extend(round_five_cases());
    cases.extend(round_six_cases());
    for case in &mut cases {
        // Source-less builtin mocks do not publish a named annotation catalog.
        // Native factories exercise the production CLI reporter with that catalog.
        if case.source.contains("mock.keys.Key.Reference")
            || (case.source.contains("child {")
                && case.parameter.contains("mock.keys.Key.Reference"))
        {
            case.custom = true;
        }
    }
    cases
}

fn round_six_cases() -> Vec<Case> {
    let resource_string = "mock.example.consumer { name = 'c' plain = v }";
    let resource_int = "mock.iam.Role { role_name = 'r' max_session_duration = v }";
    let mut cases: Vec<_> = [
        ("int_string_resource", "up.n ?? 'x'", resource_string, "", "plain", "String", "Int", "up.n"),
        ("string_int_resource", "up.a ?? 5", resource_int, "", "max_session_duration", "Int", "String", "up.a"),
        ("two_references_resource", "up.n ?? up.a", resource_string, "", "plain", "String", "Int", "up.n"),
        ("int_int_resource", "up.n ?? 7", resource_string, "", "plain", "String", "Int", "up.n"),
        ("made_string_reference", "up.a ?? 'lit'", "mock.test.reference { name = 'd' key = v }", "", "key", "mock.keys.Key.Reference", "String", "up.a"),
        ("module_argument", "up.a ?? 5", "let child = use { source = './child' }\nchild { a = v }", "module call 'child (anonymous call)': argument 'a': ", "a", "Int", "String", "up.a"),
        ("function_parameter", "up.n ?? 'x'", "fn f(v: String): String { v }\nexports { y = f(v) }", "", "", "String", "Int", "up.n"),
        ("annotated_export", "up.n ?? 'x'", "exports { y: String = v }", "export 'y': ", "y", "String", "Int", "up.n"),
        ("attribute", "up.n ?? 'x'", "attributes { y: String = v }", "attribute 'y': ", "y", "String", "Int", "up.n"),
        ("conversion_receipt", "['x' as mock.Name, up.n]", "mock.Sink { items = v }", "", "items", "mock.Name", "Int", "up.n"),
    ]
    .into_iter()
    .map(|(name, value, sink, context, slot, expected, actual, reference)| Case {
        id: if name == "conversion_receipt" {
            "r6_binding_conversion_receipt".into()
        } else {
            format!("r6_let_coalesce_{name}")
        },
        upstream: "exports { n = 5  a = 'k-1' }\n".into(),
        source: format!("let v = {value}\n{sink}\n"),
        parameter: "Int".into(),
        expected: Some(if name == "function_parameter" {
            "function 'f': parameter 'v' is declared as String, but upstream export 'up.n' is inferred as Int".into()
        } else {
            assignment(context, slot, expected, actual).replace("up.x", reference)
        }),
        custom: name == "conversion_receipt",
        files: if name == "attribute" {
            // An attributes configuration is a module, which cannot declare a backend.
            vec![("down/backend.crn", "")]
        } else {
            Vec::new()
        },
    })
    .collect();
    cases.push(Case {
        id: "r6_let_coalesce_fitting_kind_bad_default".into(),
        upstream: "exports { n = 5  a = 'k-1' }\n".into(),
        source: format!("let v = up.n ?? 'lit'\n{resource_int}\n"),
        parameter: "Int".into(),
        expected: Some("expected Int, got String".into()),
        custom: false,
        files: Vec::new(),
    });
    cases
}

fn round_five_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (shape, upstream, source) in [
        (
            "upstream_list",
            "exports { xs = ['k-1'] }\n",
            "for v in up.xs { mock.KindSource { ref_attr = v } }\n",
        ),
        (
            "upstream_map",
            "exports { m = { a = 'k-1' } }\n",
            "for k, v in up.m { mock.KindSource { ref_attr = v } }\n",
        ),
    ] {
        for fits in [false, true] {
            cases.push(Case {
                id: format!("r5_{shape}_{}", if fits { "fits" } else { "named_sink" }),
                upstream: upstream.into(),
                source: if fits {
                    source.replace("ref_attr", "ref_text")
                } else {
                    source.into()
                },
                parameter: "String".into(),
                expected: None,
                custom: true,
                files: Vec::new(),
            });
        }
    }
    for fits in [false, true] {
        let ty = if fits { "String" } else { "mock.Name" };
        let suffix = if fits { "fits" } else { "mismatch" };
        cases.push(Case {
            id: format!("r5_single_member_module_argument_{suffix}"),
            upstream: "exports { a = 'k-1' }\n".into(),
            source: "let child = use { source = './child' }\nfor v in [up.a] { child { a = v } }\n"
                .into(),
            parameter: ty.into(),
            expected: (!fits).then(|| {
                assignment(
                    "module call 'child (anonymous call)': argument 'a': ",
                    "a",
                    ty,
                    "String",
                )
                .replace("up.x", "up.a")
            }),
            custom: true,
            files: Vec::new(),
        });
        cases.push(Case {
            id: format!("r5_single_member_function_parameter_{suffix}"),
            upstream: "exports { a = 'k-1' }\n".into(),
            source: format!(
                "fn f(v: {ty}): {ty} {{ v }}\nfor v in [up.a] {{ mock.KindSource {{ ref_text = f(v) }} }}\n"
            ),
            parameter: "String".into(),
            expected: (!fits).then(|| {
                "function 'f': parameter 'v' is declared as mock.Name, but upstream export 'up.a' is inferred as String".into()
            }),
            custom: true,
            files: Vec::new(),
        });
    }
    cases
}

fn round_one_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (name, value, access, fallback) in [
        ("field", "{ x = 'v' }", "m.x", "{ x = 's' }"),
        ("string_subscript", "{ x = 'v' }", "m['x']", "{ x = 's' }"),
        ("list_subscript", "['v']", "m[0]", "['s']"),
    ] {
        cases.push(Case {
            id: format!("r1_access_coalesced_{name}_no_kind"),
            upstream: format!("exports {{ x = {value} }}\n"),
            source: format!(
                "let m = up.x ?? {fallback}\nmock.example.consumer {{ plain = {access} }}\n"
            ),
            parameter: "String".into(),
            expected: None,
            custom: false,
            files: Vec::new(),
        });
    }
    for (id, upstream, source, expected) in [
        (
            "r1_selected_field_keeps_child_kind",
            "let m = { value = 5 }\nexports { x = m.value }",
            "mock.example.consumer { plain = up.x }",
            Some(assignment("", "plain", "String", "Int")),
        ),
        (
            "r1_selected_subscript_keeps_child_kind",
            "let m = [5]\nexports { x = m[0] }",
            "mock.example.consumer { plain = up.x }",
            Some(assignment("", "plain", "String", "Int")),
        ),
        (
            "r1_single_reference_identity_passthrough",
            "let r = mock.test.reference { name = 'u' key = 'k-1' }\nexports { x = \"${r.key}\" }",
            "mock.test.reference { name = 'd' key = up.x }",
            None,
        ),
        (
            "r1_single_reference_schema_string_not_made",
            "let r = mock.test.resource { name = 'u' }\nexports { x = \"${r.name}\" }",
            "mock.test.reference { name = 'd' key = up.x }",
            None,
        ),
        (
            "r1_single_reference_inexact_no_kind",
            "let r = mock.KindSource { ref_text = 'v' }\nexports { x = \"${r.ref_text}\" }",
            "exports { y: Int = up.x }",
            None,
        ),
        (
            "r1_multiple_reference_interpolation_made",
            "let r = mock.test.reference { name = 'u' key = 'k-1' }\nexports { x = \"${r.key}${r.key}\" }",
            "mock.test.reference { name = 'd' key = up.x }",
            Some(assignment("", "key", "mock.keys.Key.Reference", "String")),
        ),
        (
            "r1_schema_struct_enum_is_object",
            "let r = mock.KindSource { enum_payload = { choice = mock.KindSource.Choice.repo } }\nexports { x = r.enum_payload }",
            "exports { y: Int = up.x }",
            Some(assignment("export 'y': ", "y", "Int", "object")),
        ),
        (
            "r1_schema_map_enum_is_object",
            "let r = mock.KindSource { enum_map = { a = mock.KindSource.Choice.repo } }\nexports { x = r.enum_map }",
            "exports { y: Int = up.x }",
            Some(assignment("export 'y': ", "y", "Int", "object")),
        ),
    ] {
        cases.push(Case {
            id: id.into(),
            upstream: upstream.into(),
            source: format!("{source}\n"),
            parameter: "String".into(),
            expected,
            custom: upstream.contains("mock.KindSource"),
            files: Vec::new(),
        });
    }
    for (id, module, source, expected) in [
        (
            "r1_module_declared_identity",
            "arguments { x: String }\nattributes { arn: mock.Name = \"arn:${x}\" }\n",
            "mock.Sink { attr = up.x }",
            None,
        ),
        (
            "r1_module_declared_reference",
            "arguments { x: String }\nattributes { arn: mock.keys.Key.Reference = \"arn:${x}\" }\n",
            "mock.test.reference { name = 'd' key = up.x }",
            None,
        ),
        (
            "r1_module_unannotated_made_string",
            "arguments { x: String }\nattributes { arn = \"arn:${x}\" }\n",
            "mock.Sink { attr = up.x }",
            Some(assignment("", "attr", "mock.Name", "String")),
        ),
    ] {
        cases.push(Case {
            id: id.into(),
            upstream: "let module = use { source = './module' }\nlet m = module { x = 'id' }\nexports { x = m.arn }\n".into(),
            source: format!("{source}\n"),
            parameter: "String".into(),
            expected,
            custom: true,
            files: vec![("up/module/main.crn", module)],
        });
    }
    cases
}

fn round_two_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (id, expression) in [
        ("lower", "lower(r.key)"),
        ("upper", "upper(r.key)"),
        ("trim", "trim(r.key)"),
        ("replace", "replace('a', 'b', r.key)"),
        ("split", "split(',', r.key)"),
    ] {
        let list = id == "split";
        cases.push(Case {
            id: format!("r2_{id}_schema_reference_not_made"),
            upstream: format!(
                "let r = mock.test.reference {{ name = 'u' key = 'k-1' }}\nexports {{ x = {expression} }}\n"
            ),
            source: if list {
                "exports { y: list(mock.keys.Key.Reference) = up.x }\n".into()
            } else {
                "mock.test.reference { name = 'd' key = up.x }\n".into()
            },
            parameter: "String".into(),
            expected: None,
            custom: list,
            files: Vec::new(),
        });
    }
    for (id, upstream, source, expected, custom) in [
        (
            "r2_lower_still_has_string_kind",
            "let r = mock.test.reference { name = 'u' key = 'k-1' }\nexports { x = lower(r.key) }",
            "exports { y: Int = up.x }",
            Some(assignment("export 'y': ", "y", "Int", "String")),
            false,
        ),
        (
            "r2_conversion_drops_operand_reference",
            "exports { x = 'ok' }",
            "mock.Sink { attr = up.x as mock.Name }",
            None,
            true,
        ),
    ] {
        cases.push(Case {
            id: id.into(),
            upstream: upstream.into(),
            source: format!("{source}\n"),
            parameter: "String".into(),
            expected,
            custom,
            files: Vec::new(),
        });
    }
    // Value-producing comprehensions are not legal Carina syntax. An indexed
    // module loop is the closest exported selection that exercises Element.
    cases.push(Case {
        id: "r2_loop_selected_schema_string_not_made".into(),
        upstream: "let r = mock.test.resource { name = 'r' }\nlet m = use { source = './module' }\nlet xs = for (i, v) in ['k-1', r.name] { m { value = v } }\nexports { x = xs[1].out }\n".into(),
        source: "mock.test.reference { name = 'd' key = up.x }\n".into(),
        parameter: "String".into(),
        expected: None,
        custom: false,
        files: vec![("up/module/main.crn", "arguments { value: String }\nattributes { out = value }\n")],
    });
    cases
}

pub fn declared_coalesced_access_case() -> Case {
    Case {
        id: "r2_declared_coalesced_access_keeps_diagnostics".into(),
        upstream: "exports { x: map(Int) = { a = 1 } }\n".into(),
        source: "let m = up.x ?? { a = 1 }\nexports { y: Int = m.a }\n".into(),
        parameter: "String".into(),
        expected: Some("export 'y': expected Int, got access expression".into()),
        custom: false,
        files: Vec::new(),
    }
}

pub fn unresolved_sink_case() -> Case {
    Case {
        id: "r1_unresolved_sink_annotation".into(),
        upstream: "exports { x = 's' }\n".into(),
        source: "exports { y: bad.Type = up.x }\n".into(),
        parameter: "String".into(),
        expected: None,
        custom: false,
        files: Vec::new(),
    }
}

pub fn split_misfit_expectations(file: &std::path::Path) -> Vec<serde_json::Value> {
    let source = std::fs::read_to_string(file).unwrap();
    let rows = [
        (3, "up.i", assignment("", "plain", "String", "Int")),
        (
            4,
            "up.map",
            assignment("", "list", "list(String)", "object"),
        ),
        (5, "up.i", assignment("", "nested", "map(String)", "Int")),
        (
            7,
            "up.s",
            assignment("", "max_session_duration", "Int", "String"),
        ),
        (
            8,
            "up.s",
            "for binding expected list iterable but up.x is inferred as String".into(),
        ),
        (
            10,
            "up.s",
            assignment(
                "module call 'child (anonymous call)': argument 'a': ",
                "a",
                "Int",
                "String",
            ),
        ),
    ];
    rows.into_iter().map(|(line, reference, message)| {
        let column = source.lines().nth(line - 1).unwrap().find(reference).unwrap() + 1;
        serde_json::json!({ "code": null, "severity": "error", "message": message.replace("up.x", reference),
            "location": { "file": file, "range": { "start": { "line": line, "column": column }, "end": { "line": line, "column": column + reference.len() } } } })
    }).collect()
}
