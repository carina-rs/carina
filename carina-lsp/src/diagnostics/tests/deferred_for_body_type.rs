//! Deferred loop variables retain the iterable's static element type (#4428).

use super::*;
use carina_provider_mock::{ConfiguredBuiltinMock, MockScope};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};

fn diagnostics(exports: &str) -> Vec<Diagnostic> {
    diagnostics_for_assignment(exports, "plain = n")
}

fn diagnostics_for_assignment(exports: &str, assignment: &str) -> Vec<Diagnostic> {
    diagnostics_for_source(
        exports,
        &format!(
            "\nlet c = for (_, n) in up.names {{\n  mock.example.consumer {{\n    {assignment}\n  }}\n}}\n",
        ),
    )
}

fn diagnostics_for_source(exports: &str, source: &str) -> Vec<Diagnostic> {
    let root = tempfile::tempdir().expect("tempdir");
    let up = root.path().join("up");
    let down = root.path().join("down");
    for project in [&up, &down] {
        std::fs::create_dir(project).expect("create project directory");
        std::fs::write(project.join("providers.crn"), "provider mock {}\n")
            .expect("write providers");
        std::fs::write(
            project.join("backend.crn"),
            "backend local { path = 'carina.state.json' }\n",
        )
        .expect("write backend");
    }
    std::fs::write(up.join("main.crn"), exports).expect("write upstream exports");
    std::fs::write(
        down.join("upstream.crn"),
        "let up = upstream_state { source = '../up' }\n",
    )
    .expect("write sibling upstream declaration");
    let path = down.join("main.crn");
    std::fs::write(&path, source).expect("write loop body");
    let engine = if exports.contains("mock.shared.Mode") {
        test_engine_with_enum_declared_custom_type().0
    } else {
        DiagnosticEngine::new(
            loaded_providers_from_factories(vec![Box::new(ConfiguredBuiltinMock::new(
                Default::default(),
                MockScope::memory(),
            ))]),
            vec!["mock".to_string()],
        )
    };
    engine.analyze(&create_document_at(source, path.clone()), Some(&path))
}

#[test]
fn deferred_for_body_type_mismatch_is_located_on_assignment() {
    let diagnostics = diagnostics("exports { names: list(Int) = [7] }\n");
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.message.contains("expected String, got Int"))
        .collect();
    assert_eq!(mismatches.len(), 1, "{diagnostics:#?}");
    let mismatch = mismatches[0];
    // Resource TypeMismatch currently uses WARNING in the LSP (#4653).
    // This regression concerns admission and location, not that severity policy.
    assert!(matches!(
        mismatch.severity,
        Some(DiagnosticSeverity::ERROR | DiagnosticSeverity::WARNING)
    ));
    assert_eq!(mismatch.range.start.line, 3, "{mismatch:#?}");
    assert_eq!(mismatch.range.end.line, 3, "{mismatch:#?}");
    assert!(
        4 <= mismatch.range.start.character
            && mismatch.range.start.character < mismatch.range.end.character
            && mismatch.range.end.character <= 13,
        "the diagnostic must lie within `plain = n`, rather than `up.names`: {mismatch:#?}",
    );
}

#[test]
fn deferred_for_body_type_matching_string_is_accepted() {
    let diagnostics = diagnostics("exports { names: list(String) = ['a'] }\n");
    assert!(
        diagnostics.iter().all(|diagnostic| {
            diagnostic.severity != Some(DiagnosticSeverity::ERROR)
                && !diagnostic.message.contains("Type mismatch:")
        }),
        "{diagnostics:#?}",
    );
}

fn assert_round5_ordinary_collection_failure(
    export: &str,
    assignment: &str,
    message: &str,
    warnings: &[(&str, &str)],
) {
    let source = format!(
        "let c = for (_, n) in up.{export} {{ mock.example.consumer {{ {assignment} }} }}\n",
    );
    let diagnostics = diagnostics_for_source(
        "exports { names: list(Int) = [7] s: list(String) = ['a'] }\n",
        &source,
    );
    let value_start = source.find(assignment).unwrap() + assignment.find(" = ").unwrap() + 3;
    let value_end = source.rfind(" } }").unwrap();
    let mut expected = vec![
        (
            DiagnosticSeverity::ERROR,
            message.to_string(),
            value_start,
            value_end,
        ),
        (
            DiagnosticSeverity::ERROR,
            message.to_string(),
            source.find("mock.example.consumer").unwrap(),
            value_end + 2,
        ),
    ];
    for (token, warning) in warnings {
        let start = source.find(token).unwrap();
        expected.push((
            DiagnosticSeverity::WARNING,
            warning.to_string(),
            start,
            start + token.len(),
        ));
    }
    let actual = diagnostics
        .iter()
        .map(|diagnostic| {
            assert_eq!(diagnostic.range.start.line, 0, "{diagnostic:#?}");
            assert_eq!(diagnostic.range.end.line, 0, "{diagnostic:#?}");
            (
                diagnostic.severity.expect("diagnostic severity"),
                diagnostic.message.clone(),
                diagnostic.range.start.character as usize,
                diagnostic.range.end.character as usize,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(actual, expected, "{source}: {diagnostics:#?}");
}

#[test]
fn deferred_for_round5_ordinary_collection_failures_keep_main_errors_and_warnings() {
    for export in ["s", "names"] {
        for (assignment, message, attribute, warning) in [
            (
                "plain = [n]",
                "expected String, got collection",
                "plain",
                "Type mismatch: expected String, got List",
            ),
            (
                "plain = { a = n }",
                "expected String, got collection",
                "plain",
                "Type mismatch: expected String, got Map",
            ),
            (
                "nested = [n]",
                "expected map(String), got collection",
                "nested",
                "Type mismatch: expected Map<String>, got List",
            ),
            (
                "list = { a = n }",
                "expected list(String), got collection",
                "list",
                "Type mismatch: expected List<String>, got Map",
            ),
        ] {
            assert_round5_ordinary_collection_failure(
                export,
                assignment,
                message,
                &[(attribute, warning)],
            );
        }
    }
}

#[test]
fn deferred_for_round5_nested_collection_failure_keeps_main_errors_and_warnings() {
    assert_round5_ordinary_collection_failure(
        "names",
        "list = [['a'], [n]]",
        "expected String, got list(String)",
        &[
            (
                "['a']",
                "Type mismatch: expected String, got List for 'list[0]'",
            ),
            (
                "[n]",
                "Type mismatch: expected String, got List for 'list[1]'",
            ),
        ],
    );
}

#[test]
fn deferred_for_body_type_mixed_list_reports_one_mismatch_on_assignment() {
    for assignment in ["list = ['a', n]", "list = [n, 'a']", "list = ['a', n, n]"] {
        let diagnostics =
            diagnostics_for_assignment("exports { names: list(Int) = [7] }\n", assignment);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
        let mismatch = &diagnostics[0];
        assert!(
            mismatch
                .message
                .contains("Type mismatch: expected String, got Int"),
            "{diagnostics:#?}",
        );
        assert_eq!(mismatch.range.start.line, 3, "{mismatch:#?}");
        assert_eq!(mismatch.range.end.line, 3, "{mismatch:#?}");
        assert!(
            4 <= mismatch.range.start.character
                && mismatch.range.start.character < mismatch.range.end.character
                && mismatch.range.end.character <= 4 + assignment.len() as u32,
            "the diagnostic must locate the mixed list assignment: {mismatch:#?}",
        );
    }
}

fn struct_body_diagnostics(assignment: &str) -> Vec<Diagnostic> {
    diagnostics_for_source(
        "exports { names: list(Int) = [7] }\n",
        &format!(
            "for (i, n) in up.names {{\n  mock.test.resource {{\n    name = \"r${{i}}\"\n    {assignment}\n  }}\n}}\n",
        ),
    )
}

fn assert_struct_body_diagnostic(assignment: &str, slot: &str) {
    let diagnostics = struct_body_diagnostics(assignment);
    let mismatches = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.message.contains("expected"))
        .collect::<Vec<_>>();
    assert_eq!(mismatches.len(), 1, "{assignment}: {diagnostics:#?}");
    let mismatch = mismatches[0];
    for expected in [slot, "expected", "String", "Int"] {
        assert!(
            mismatch.message.contains(expected),
            "missing {expected:?}: {mismatch:#?}",
        );
    }
    assert_eq!(mismatch.range.start.line, 3, "{mismatch:#?}");
    assert_eq!(mismatch.range.end.line, 3, "{mismatch:#?}");
}

#[test]
fn deferred_for_nested_rule_alias_has_one_diagnostic() {
    assert_struct_body_diagnostic("rule { action = 'a' condition { value = n } }", "rule");
}

#[test]
fn deferred_for_nested_transition_alias_has_one_diagnostic() {
    assert_struct_body_diagnostic(
        "lifecycle_configuration = { transition { storage_class = n } }",
        "lifecycle_configuration",
    );
}

#[test]
fn deferred_for_union_struct_has_one_diagnostic() {
    assert_struct_body_diagnostic("choice = { value = n }", "choice");
}

#[test]
fn deferred_for_union_struct_integer_arm_is_accepted() {
    assert_accepted(&struct_body_diagnostics("choice = { number = n }"));
}

#[test]
fn deferred_for_nested_aliases_match_canonical_diagnostics() {
    for (alias, canonical) in [
        (
            "rule { action = 'a' condition { value = n } }",
            "rule { action = 'a' conditions = [{ value = n }] }",
        ),
        (
            "lifecycle_configuration = { transition { storage_class = n } }",
            "lifecycle_configuration = { transitions = [{ storage_class = n }] }",
        ),
    ] {
        let messages = [alias, canonical].map(|assignment| {
            struct_body_diagnostics(assignment)
                .into_iter()
                .filter(|diagnostic| diagnostic.message.contains("expected String, got Int"))
                .map(|diagnostic| diagnostic.message)
                .collect::<Vec<_>>()
        });
        assert_eq!(messages[0].len(), 1, "{alias}: {messages:#?}");
        assert_eq!(messages[0], messages[1], "{alias}");
    }
}

#[test]
fn deferred_for_body_type_collection_shapes_keep_schema_warnings_and_ordinary_errors() {
    for (assignment, ordinary_assignment, count) in [
        ("list = [['a'], [n]]", "list = [['a'], ['b']]", 2),
        ("list = [['a'], n]", "list = [['a'], 'b']", 1),
        (
            "nested = { a = ['x'], b = n }",
            "nested = { a = ['x'], b = 'b' }",
            1,
        ),
    ] {
        let diagnostics =
            diagnostics_for_assignment("exports { names: list(Int) = [7] }\n", assignment);
        let ordinary =
            diagnostics_for_assignment("exports { names: list(Int) = [7] }\n", ordinary_assignment);
        let mismatches = |diagnostics: &[Diagnostic]| {
            diagnostics
                .iter()
                .filter(|diagnostic| {
                    diagnostic.severity == Some(DiagnosticSeverity::WARNING)
                        && diagnostic.message.contains("expected String, got")
                })
                .map(|diagnostic| diagnostic.message.clone())
                .collect::<Vec<_>>()
        };
        // Main retains ordinary failures alongside the schema warnings. Extra
        // upstream evidence cannot replace either existing owner.
        assert_eq!(
            mismatches(&diagnostics),
            mismatches(&ordinary),
            "{assignment}"
        );
        assert_eq!(mismatches(&diagnostics).len(), count, "{diagnostics:#?}");
        let errors = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 2, "{diagnostics:#?}");
        assert!(
            errors
                .iter()
                .all(|diagnostic| diagnostic.message == "expected String, got list(String)")
        );
        for diagnostic in &diagnostics {
            if diagnostic.severity == Some(DiagnosticSeverity::WARNING) {
                assert_eq!(diagnostic.range.start.line, 3, "{diagnostic:#?}");
                assert_eq!(diagnostic.range.end.line, 3, "{diagnostic:#?}");
            }
        }
    }
}

#[test]
fn deferred_for_body_type_string_list_controls_are_accepted() {
    for assignment in ["list = ['a', 'b']", r#"list = ["${n}", 'a']"#] {
        assert_accepted(&diagnostics_for_assignment(
            "exports { names: list(Int) = [7] }\n",
            assignment,
        ));
    }
}

#[test]
fn deferred_for_body_type_mixed_list_keeps_existing_diagnostic_owners() {
    for assignment in ["list = ['a', 7]", "list = ['a', 7, n]"] {
        let ordinary = diagnostics_for_assignment("exports { names = [7] }", assignment);
        let discovered =
            diagnostics_for_assignment("exports { names: list(Int) = [7] }", assignment);
        assert_eq!(discovered, ordinary, "{assignment}");
        assert_eq!(
            discovered
                .iter()
                .filter(|d| d
                    .message
                    .contains("Type mismatch: expected String, got Int"))
                .count(),
            1,
            "{assignment}: {discovered:#?}",
        );
    }
}

#[test]
fn deferred_for_body_type_excluded_forms_keep_current_acceptance() {
    // These pre-existing gaps are outside #4428's resource-slot check.
    for source in [
        "let c = for (_, n) in up.names { mock.example.consumer { plain = n ?? 'x' } }",
        "let c = for (_, n) in up.names { mock.example.consumer { plain = upper(n) } }",
        "fn f(x: String): String { x }\nlet c = for (_, n) in up.names { mock.example.consumer { plain = f(n) } }",
        "let c = for (i, _) in up.names { mock.example.consumer { plain = i } }",
    ] {
        let diagnostics = diagnostics_for_source("exports { names: list(Int) = [7] }", source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:#?}");
    }
}

#[test]
fn deferred_for_body_type_interpolation_is_a_string() {
    let diagnostics =
        diagnostics_for_assignment("exports { names: list(Int) = [7] }\n", r#"plain = "${n}""#);
    assert!(
        diagnostics.iter().all(|diagnostic| {
            diagnostic.severity != Some(DiagnosticSeverity::ERROR)
                && !diagnostic.message.contains("Type mismatch:")
        }),
        "{diagnostics:#?}",
    );
}

#[test]
fn deferred_for_body_type_inferred_export_keeps_current_acceptance() {
    // carina#4655 changes inferred-export comparison at consumers. Until then,
    // this source deliberately supplies no static element type to the body.
    let diagnostics = diagnostics("exports { names = [7] }\n");
    assert!(
        diagnostics.iter().all(|diagnostic| {
            diagnostic.severity != Some(DiagnosticSeverity::ERROR)
                && !diagnostic.message.contains("Type mismatch:")
        }),
        "{diagnostics:#?}",
    );
}

fn assert_accepted(diagnostics: &[Diagnostic]) {
    assert!(
        diagnostics.iter().all(|diagnostic| {
            diagnostic.severity != Some(DiagnosticSeverity::ERROR)
                && !diagnostic.message.contains("Type mismatch:")
                && !diagnostic.message.contains("expected ")
        }),
        "{diagnostics:#?}"
    );
}

#[test]
fn deferred_for_body_type_collections_identity_struct_and_widening_are_accepted() {
    for (exports, source) in [
        (
            "exports { names: list(list(String)) = [['a']] }",
            "let c = for (_, n) in up.names { mock.example.consumer { list = n } }",
        ),
        (
            "exports { names: list(map(String)) = [{ k = 'a' }] }",
            "let c = for (_, n) in up.names { mock.example.consumer { nested = n } }",
        ),
        (
            "exports { names: map(mock.shared.Mode) = { a = mock.shared.Mode.enabled } }",
            "let c = for _, n in up.names { mock.test.consumer { mode = n } }",
        ),
        (
            "exports { names: list(struct { budget_name: String, budget_type: String, time_unit: String }) = [{ budget_name = 'b' budget_type = 'COST' time_unit = 'MONTHLY' }] }",
            "let c = for (_, n) in up.names { mock.budgets.Budget { budget = n } }",
        ),
        (
            "exports { names: list(Int) = [7] }",
            "let c = for (_, n) in up.names { mock.budgets.Budget { budget = { budget_type = 'COST' time_unit = 'MONTHLY' } notifications_with_subscribers = [{ notification_type = 'ACTUAL' threshold = n }] } }",
        ),
    ] {
        assert_accepted(&diagnostics_for_source(exports, source));
    }
}

#[test]
fn deferred_for_body_type_let_has_one_diagnostic() {
    let diagnostics = diagnostics_for_source(
        "exports { names: list(Int) = [7] }",
        "let c = for (_, n) in up.names { let x = n\n mock.example.consumer { plain = x } }",
    );
    assert_eq!(
        diagnostics
            .iter()
            .filter(|d| d.message.contains("expected String, got Int"))
            .count(),
        1,
        "{diagnostics:#?}"
    );
}

#[test]
fn deferred_for_body_type_preserves_iterable_diagnostics() {
    let diagnostics = diagnostics_for_source(
        "exports { names: map(String) = { a = 'x' } }",
        "let c = for (_, n) in up.names { mock.example.consumer { plain = n } }",
    );
    assert_eq!(
        diagnostics
            .iter()
            .filter(|d| d
                .message
                .contains("use `for k, v in ...` to iterate the map"))
            .count(),
        1,
        "{diagnostics:#?}"
    );
    assert!(
        !diagnostics
            .iter()
            .any(|d| d.message.contains("expected list iterable, got map")),
        "{diagnostics:#?}"
    );
    let map_diagnostics = diagnostics_for_source(
        "exports { names: map(Int) = { a = 7 } }",
        "let c = for (_, n) in up.names { mock.example.consumer { plain = n } }",
    );
    for expected in [
        "use `for k, v in ...` to iterate the map",
        "expected String, got Int",
    ] {
        assert_eq!(
            map_diagnostics
                .iter()
                .filter(|d| d.message.contains(expected))
                .count(),
            1,
            "{map_diagnostics:#?}"
        );
    }
    let diagnostics = diagnostics_for_source(
        "exports { names: list(Int) = [7] }",
        "let c = for n in up.names { mock.example.consumer { plain = n } }",
    );
    for expected in [
        "Element type Int cannot be a value key",
        "expected String, got Int",
    ] {
        assert_eq!(
            diagnostics
                .iter()
                .filter(|d| d.message.contains(expected))
                .count(),
            1,
            "{diagnostics:#?}"
        );
    }
}

#[test]
fn deferred_for_body_type_projection_has_one_diagnostic_owner() {
    for (exports, assignment) in [
        (
            "exports { names: list(map(Int)) = [{ k = 7 }] }",
            "plain = n.k",
        ),
        (
            "exports { names: list(map(Int)) = [{ k = 7 }] }",
            "plain = n['k']",
        ),
        ("exports { names: list(list(Int)) = [[7]] }", "plain = n[0]"),
    ] {
        let diagnostics = diagnostics_for_assignment(exports, assignment);
        assert_eq!(
            diagnostics
                .iter()
                .filter(|d| d.message.contains("expected String, got Int"))
                .count(),
            1,
            "{diagnostics:#?}"
        );
    }
}

#[test]
fn deferred_for_body_type_static_condition_checks_only_selected_branch() {
    for source in [
        "let flag = false\nlet c = for (_, n) in up.names { mock.example.consumer { plain = if flag { n } else { 'x' } } }",
        "let flag = true\nlet c = for (_, n) in up.names { mock.example.consumer { plain = if flag { 'x' } else { n } } }",
        "let c = for (_, n) in up.names { mock.example.consumer { plain = if false { n } else { 'x' } } }",
        "let flag = false\nlet c = for (_, n) in [7] { mock.example.consumer { plain = if flag { n } else { 'x' } } }",
        "let flag = false\nlet c = for (_, n) in up.names { mock.example.consumer { plain = if flag { 7 } else { 'x' } } }",
    ] {
        assert_accepted(&diagnostics_for_source(
            "exports { names: list(Int) = [7] }",
            source,
        ));
    }
}

#[test]
fn deferred_for_matching_upstream_type_preserves_ordinary_nested_sibling_findings() {
    let assignment = "nested = { field = n other = 7 }";
    let ordinary = diagnostics_for_assignment("exports { names = ['a'] }", assignment);
    let discovered =
        diagnostics_for_assignment("exports { names: list(String) = ['a'] }", assignment);
    assert_eq!(
        discovered, ordinary,
        "the matching upstream element cannot transfer an ordinary sibling's diagnostic",
    );
}

fn discovery_unavailable_engine() -> DiagnosticEngine {
    DiagnosticEngine::new(
        loaded_providers_from_factories(vec![Box::new(ConfiguredBuiltinMock::new(
            Default::default(),
            MockScope::memory(),
        ))]),
        vec!["mock".to_string()],
    )
}

fn discovery_unavailable_source(ordinary: &str) -> String {
    format!(
        "let up = upstream_state {{ source = '../up' }}\n{ordinary}\nlet c = for (_, n) in up.names {{ mock.example.consumer {{ plain = n }} }}\n",
    )
}

#[test]
fn deferred_for_upstream_discovery_broken_sibling_keeps_ordinary_diagnostics() {
    let root = tempfile::tempdir().unwrap();
    let up = root.path().join("up");
    let down = root.path().join("down");
    std::fs::create_dir(&up).unwrap();
    std::fs::create_dir(&down).unwrap();
    std::fs::write(up.join("exports.crn"), "exports { names: list(Int) = [7] }").unwrap();
    std::fs::write(down.join("providers.crn"), "provider mock {}").unwrap();
    std::fs::write(down.join("broken.crn"), "let broken = {").unwrap();
    let path = down.join("main.crn");
    let engine = discovery_unavailable_engine();
    for ordinary in [
        "mock.example.consumer { plain = 'x' }",
        "mock.example.consumer { plain = 7 }",
    ] {
        let source = discovery_unavailable_source(ordinary);
        std::fs::write(&path, &source).unwrap();
        let actual = engine.analyze(&create_document_at(&source, path.clone()), Some(&path));
        let expected = engine.analyze(&create_document(ordinary), None);
        assert_eq!(
            actual.iter().map(|d| &d.message).collect::<Vec<_>>(),
            expected.iter().map(|d| &d.message).collect::<Vec<_>>(),
            "discovery failure must defer upstream types and retain ordinary checks: {actual:#?}",
        );
    }
}

#[test]
fn deferred_for_upstream_discovery_untitled_keeps_ordinary_diagnostics() {
    let engine = discovery_unavailable_engine();
    for ordinary in [
        "mock.example.consumer { plain = 'x' }",
        "mock.example.consumer { plain = 7 }",
    ] {
        let source = discovery_unavailable_source(ordinary);
        let actual = engine.analyze(&create_document(&source), None);
        let expected = engine.analyze(&create_document(ordinary), None);
        assert_eq!(
            actual.iter().map(|d| &d.message).collect::<Vec<_>>(),
            expected.iter().map(|d| &d.message).collect::<Vec<_>>(),
            "untitled buffers must defer upstream types and retain ordinary checks: {actual:#?}",
        );
    }
}
