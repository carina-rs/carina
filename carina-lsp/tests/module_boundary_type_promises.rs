//! #4302: use the CLI's confirmed table for message, file, severity and range parity.

#[path = "../../carina-cli/tests/support/module_boundary_type_promises.rs"]
#[allow(dead_code)]
mod fixture;

#[path = "../../carina-cli/tests/support/boundary_union_probe.rs"]
mod union_probe;

use std::sync::Arc;

use carina_core::{EnvironmentSnapshot, parser::ProviderContext, schema::SchemaRegistry};
use carina_lsp::{diagnostics::DiagnosticEngine, document::Document};
use tower_lsp::lsp_types::{DiagnosticSeverity, Position, Range};

#[test]
fn non_boundary_union_keeps_main_resource_conversion_and_typed_export() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("main.crn");
    std::fs::write(&path, union_probe::SOURCE).unwrap();
    let loaded = carina_core::provider::loaded_provider_snapshot_from_factories(
        Arc::new(vec![Box::new(union_probe::UnionProbeFactory)]),
        SchemaRegistry::new(),
        EnvironmentSnapshot::empty(),
    );
    let document = Document::new_with_path(
        union_probe::SOURCE.into(),
        path.clone(),
        Arc::new(ProviderContext::new(EnvironmentSnapshot::empty())),
    );
    let diagnostics = DiagnosticEngine::new(Arc::new(loaded), vec!["mock".into()])
        .analyze(&document, Some(&path));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

fn document(directory: &fixture::Directory, file: &str) -> Document {
    let path = directory.root.join(file);
    Document::new_with_path(
        std::fs::read_to_string(&path).unwrap(),
        path,
        Arc::new(ProviderContext::new(EnvironmentSnapshot::empty())),
    )
}

fn engine() -> DiagnosticEngine {
    let loaded = carina_core::provider::loaded_provider_snapshot_from_factories(
        Arc::new(vec![Box::new(
            carina_provider_mock::ConfiguredBuiltinMock::new(
                Default::default(),
                carina_provider_mock::MockScope::memory(),
            ),
        )]),
        SchemaRegistry::new(),
        EnvironmentSnapshot::empty(),
    );
    DiagnosticEngine::new(Arc::new(loaded), vec!["mock".into()])
}

fn check_case(id: &str) {
    let case = fixture::case(id);
    check_boundary_case(&case, id);
}

#[test]
fn inferred_schema_string_fits_function_cidr_parameter() {
    let directory = fixture::Directory::new(&fixture::case("3-8"));
    let root = document(&directory, "main.crn");
    let child = document(&directory, "child/main.crn");
    for active in [&root, &child] {
        let report =
            engine().analyze_document_set(active, Some(active.source_file()), &[&root, &child]);
        assert!(report.values().all(Vec::is_empty), "{report:#?}");
    }
}

fn check_round5_case(id: &str) {
    let case = fixture::round5_case(id);
    let directory = fixture::Directory::new(&case);
    let root = document(&directory, "main.crn");
    let child = document(&directory, "child/main.crn");
    for active in [&root, &child] {
        let report =
            engine().analyze_document_set(active, Some(active.source_file()), &[&root, &child]);
        if id == "known_invalid_leaf" {
            if active.source_file() == child.source_file() {
                continue;
            }
            let diagnostics: Vec<_> = report
                .iter()
                .flat_map(|(path, diagnostics)| {
                    diagnostics.iter().map(move |diagnostic| (path, diagnostic))
                })
                .collect();
            assert_eq!(diagnostics.len(), 1, "{id}: {report:#?}");
            let (path, diagnostic) = diagnostics[0];
            assert_eq!(path, &directory.root.join("main.crn"));
            let expected = case["expected"]["validate_stderr"]
                .as_str()
                .unwrap()
                .lines()
                .last()
                .unwrap()
                .split_once("module call")
                .unwrap()
                .1;
            assert_eq!(diagnostic.message, format!("module call{expected}"));
            assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::ERROR));
        } else {
            assert!(report.values().all(Vec::is_empty), "{id}: {report:#?}");
        }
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
    if case["status"] == "new_rejection" {
        check_boundary_case(&case, id);
        return;
    }
    let directory = fixture::Directory::new(&case);
    let root = document(&directory, "main.crn");
    let child = document(&directory, "child/main.crn");
    for active in [&root, &child] {
        let report =
            engine().analyze_document_set(active, Some(active.source_file()), &[&root, &child]);
        assert!(report.values().all(Vec::is_empty), "{id}: {report:#?}");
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
    if case["status"] == "new_rejection" {
        check_boundary_case(&case, id);
        return;
    }
    let directory = fixture::Directory::new(&case);
    let root = document(&directory, "main.crn");
    let child = document(&directory, "child/main.crn");
    for active in [&root, &child] {
        let report =
            engine().analyze_document_set(active, Some(active.source_file()), &[&root, &child]);
        if case["status"] == "existing_error" {
            if active.source_file() == child.source_file() {
                continue;
            }
            let diagnostics: Vec<_> = report.values().flatten().collect();
            assert_eq!(diagnostics.len(), 1, "{id}: {report:#?}");
            assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
            assert_eq!(
                diagnostics[0].message,
                case["expected"]["validate_stderr"]
                    .as_str()
                    .unwrap()
                    .lines()
                    .last()
                    .unwrap()
                    .strip_prefix("Error: ")
                    .unwrap(),
                "{id}: {report:#?}"
            );
        } else {
            assert!(report.values().all(Vec::is_empty), "{id}: {report:#?}");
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
                check_boundary_case(
                    &fixture::round6_widened_case(stringify!($name), annotation),
                    stringify!($name),
                );
            }
        }
    };
}

round6_widened_case!(round6_widened_cidr_union);
round6_widened_case!(round6_widened_mixed_union);
round6_widened_case!(round6_widened_literal_prefix_union);

#[test]
fn typed_cidr_export_interpolation_still_loses_its_refinement() {
    check_boundary_case(
        &fixture::review_case("Ipv4Cidr", Some("String"), r#""${up.c}""#, false),
        "typed CIDR interpolation",
    );
}

fn check_boundary_case(case: &serde_json::Value, id: &str) {
    assert_eq!(case["status"], "new_rejection");
    let directory = fixture::Directory::new(case);
    let (file, line, column, end, message) = fixture::expected_diagnostic(case);
    let expected_path = directory.root.join(&file);
    let root = document(&directory, "main.crn");
    let child = document(&directory, "child/main.crn");
    let owner = document(&directory, &file);
    let engine = engine();
    // Analyze the root with the declaration document open, then the authored owner.
    // This checks publication to the child file as well as direct editor analysis.
    for (active, opened) in [
        (&root, vec![&root]),
        (&root, vec![&root, &child, &owner]),
        (&child, vec![&root, &child, &owner]),
    ] {
        let report = engine.analyze_document_set(active, Some(active.source_file()), &opened);
        let errors: Vec<_> = report
            .iter()
            .flat_map(|(path, diagnostics)| {
                diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
                    .map(move |diagnostic| (path, diagnostic))
            })
            .collect();
        if active.source_file() == child.source_file() && file == "main.crn" {
            assert!(
                errors.is_empty(),
                "{id}: the child declaration must not inherit its caller's error: {report:#?}"
            );
            continue;
        }
        assert_eq!(
            errors.len(),
            1,
            "{id}, opened {}: {report:#?}",
            active.source_file().display()
        );
        let (path, diagnostic) = errors[0];
        assert_eq!(path, &expected_path, "{id}: {report:#?}");
        assert_eq!(diagnostic.message, message, "{id}");
        assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::ERROR), "{id}");
        assert_eq!(
            diagnostic.range,
            Range::new(Position::new(line, column), Position::new(line, end)),
            "{id}"
        );
    }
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
            let directory =
                fixture::Directory::new(&fixture::review_case(declared, None, value, annotation));
            let root = document(&directory, "main.crn");
            let child = document(&directory, "child/main.crn");
            for active in [&root, &child] {
                let report = engine().analyze_document_set(
                    active,
                    Some(active.source_file()),
                    &[&root, &child],
                );
                assert!(
                    report.values().all(Vec::is_empty),
                    "{declared}: {report:#?}"
                );
            }
        }
    }
}

#[test]
fn union_boundaries_prefer_proven_members_in_both_orders() {
    for declared in ["Ipv4Cidr | String", "String | Ipv4Cidr"] {
        for annotation in [false, true] {
            let directory = fixture::Directory::new(&fixture::review_case(
                declared,
                None,
                r#""${''}${up.s}""#,
                annotation,
            ));
            let root = document(&directory, "main.crn");
            let child = document(&directory, "child/main.crn");
            for active in [&root, &child] {
                let report = engine().analyze_document_set(
                    active,
                    Some(active.source_file()),
                    &[&root, &child],
                );
                assert!(
                    report.values().all(Vec::is_empty),
                    "{declared}, annotation={annotation}: {report:#?}"
                );
            }
        }
    }
}

#[test]
fn union_boundary_without_a_proven_member_is_unproven() {
    for annotation in [false, true] {
        check_boundary_case(
            &fixture::review_case(
                "Ipv4Cidr | Int",
                Some("String | Int"),
                r#""${''}${up.s}""#,
                annotation,
            ),
            "union without proof",
        );
    }
}

// Expectations follow HEAD's direct typecheck path. Existing expression
// errors retain their value ranges; value-check warnings retain name ranges.
#[test]
fn existing_annotation_value_diagnostics_keep_main_messages_and_ranges() {
    for (source, expected) in [
        (
            "attributes { v: mock.test.resource = 'x' }\n",
            vec![(
                0,
                13,
                14,
                DiagnosticSeverity::WARNING,
                "expected mock.test.resource, got string 'x'",
            )],
        ),
        (
            "let other = mock.test.default_prevent_destroy { name = 'net' }\nattributes { v: mock.test.resource = other }\n",
            vec![(
                1,
                37,
                42,
                DiagnosticSeverity::ERROR,
                "expected mock.test.resource, got mock.test.default_prevent_destroy",
            )],
        ),
        (
            "attributes { first: mock.test.resource = 'x' }\nattributes { second: mock.test.resource = 'y' }\n",
            vec![
                (
                    0,
                    13,
                    18,
                    DiagnosticSeverity::WARNING,
                    "expected mock.test.resource, got string 'x'",
                ),
                (
                    1,
                    13,
                    19,
                    DiagnosticSeverity::WARNING,
                    "expected mock.test.resource, got string 'y'",
                ),
            ],
        ),
    ] {
        let directory = fixture::Directory::new(&fixture::case("1-1"));
        directory.write("main.crn", source);
        let doc = document(&directory, "main.crn");
        let report = engine().analyze_document_set(&doc, Some(doc.source_file()), &[&doc]);
        let diagnostics = &report[&directory.root.join("main.crn")];
        let actual: Vec<_> = diagnostics
            .iter()
            .map(|d| {
                (
                    d.range.start.line,
                    d.range.start.character,
                    d.range.end.character,
                    d.severity.unwrap(),
                    d.message.as_str(),
                )
            })
            .collect();
        assert_eq!(actual, expected, "{report:#?}");
        assert!(
            diagnostics
                .iter()
                .all(|d| d.range.start.line == d.range.end.line)
        );
    }
}

#[test]
fn imported_annotation_reference_finding_suppresses_the_promise_like_cli() {
    let directory = fixture::Directory::new(&fixture::case("1-1"));
    directory.write(
        "main.crn",
        "let child = use { source = './child' }\nlet m = child {}\n",
    );
    directory.write("child/main.crn", "let src = mock.test.resource { name = 'src' }\nattributes { out: Ipv4Cidr = \"${src.absent}\" }\n");
    let root = document(&directory, "main.crn");
    let report = engine().analyze_document_set(&root, Some(root.source_file()), &[&root]);
    let diagnostics: Vec<_> = report
        .iter()
        .flat_map(|(path, diagnostics)| {
            diagnostics.iter().map(move |diagnostic| (path, diagnostic))
        })
        .collect();
    assert_eq!(diagnostics.len(), 1, "{report:#?}");
    let (path, diagnostic) = diagnostics[0];
    assert_eq!(path, &directory.root.join("main.crn"));
    assert_eq!(
        diagnostic.message,
        "module './child': attribute 'out': unknown attribute 'absent' on 'm.src' in reference m.src.absent Did you mean 'parent'?"
    );
    assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::ERROR));
    assert_eq!(
        diagnostic.range,
        Range::new(Position::new(1, 8), Position::new(1, 16))
    );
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
fn repeated_calls_and_declarations_keep_authored_ownership() {
    for (id, call, expected_count) in [
        (
            "4-2",
            "let n = child { a = \"${''}${src.identifier}\" }\n",
            2,
        ),
        ("2-13", "let n = child { input = 'bad-id' }\n", 1),
        ("5-5", "let n = child { a = up.s }\n", 1),
    ] {
        let case = fixture::case(id);
        let directory = fixture::Directory::new(&case);
        directory.write(
            "main.crn",
            &format!("{}{call}", case["files"]["main.crn"].as_str().unwrap()),
        );
        let root = document(&directory, "main.crn");
        let child = document(&directory, "child/main.crn");
        let report =
            engine().analyze_document_set(&root, Some(root.source_file()), &[&root, &child]);
        let findings: Vec<_> = report
            .iter()
            .flat_map(|(path, diagnostics)| {
                diagnostics
                    .iter()
                    .filter(|diagnostic| {
                        diagnostic
                            .message
                            .contains("so validate cannot prove it fits")
                    })
                    .map(move |diagnostic| (path, diagnostic))
            })
            .collect();
        assert_eq!(findings.len(), expected_count, "{id}: {report:#?}");
        assert_eq!(
            report
                .values()
                .flatten()
                .filter(|finding| finding.severity == Some(DiagnosticSeverity::ERROR))
                .count(),
            expected_count,
            "{id}: {report:#?}"
        );
        let file = fixture::expected_diagnostic(&case).0;
        for (path, finding) in findings {
            assert_eq!(path, &directory.root.join(&file));
            assert_eq!(finding.severity, Some(DiagnosticSeverity::ERROR));
        }
    }
}

#[test]
fn unrelated_attribute_diagnostic_survives_new_boundary_finding() {
    for id in ["4-2", "2-13"] {
        let case = fixture::case(id);
        let directory = fixture::Directory::new(&case);
        directory.write(
            "unrelated.crn",
            "mock.test.resource { name = 'unrelated' unexpected_attribute = true }\n",
        );
        let root = document(&directory, "main.crn");
        let sibling = document(&directory, "unrelated.crn");
        let child = document(&directory, "child/main.crn");
        let engine = engine();
        let root_report = engine.analyze_document_set(
            &root,
            Some(root.source_file()),
            &[&root, &sibling, &child],
        );
        let promises: Vec<_> = root_report
            .values()
            .flatten()
            .filter(|diagnostic| {
                diagnostic
                    .message
                    .contains("so validate cannot prove it fits")
            })
            .collect();
        assert_eq!(promises.len(), 1, "{id}: {root_report:#?}");
        let sibling_report = engine.analyze_document_set(
            &sibling,
            Some(sibling.source_file()),
            &[&root, &sibling, &child],
        );
        assert!(
            sibling_report[&directory.root.join("unrelated.crn")]
                .iter()
                .any(|diagnostic| diagnostic
                    .message
                    .contains("Unknown attribute 'unexpected_attribute'")),
            "{id}: {sibling_report:#?}"
        );
    }
}

table_case!(new_rejection_2_1, "2-1");
table_case!(new_rejection_2_2, "2-2");
table_case!(new_rejection_2_3, "2-3");
table_case!(new_rejection_2_4, "2-4");
table_case!(new_rejection_2_5, "2-5");
table_case!(new_rejection_2_6, "2-6");
table_case!(new_rejection_2_7, "2-7");
table_case!(new_rejection_2_8, "2-8");
table_case!(new_rejection_2_13, "2-13");
table_case!(new_rejection_2_14, "2-14");
table_case!(new_rejection_2_15, "2-15");
table_case!(new_rejection_4_2, "4-2");
table_case!(new_rejection_4_3, "4-3");
table_case!(new_rejection_4_5, "4-5");
table_case!(new_rejection_4_7, "4-7");
table_case!(new_rejection_4_8, "4-8");
table_case!(new_rejection_5_5, "5-5");
