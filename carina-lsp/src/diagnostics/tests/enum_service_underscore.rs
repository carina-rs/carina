use super::*;
use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, TypeIdentity};

fn diagnostics(service: &str, main: &str) -> Vec<Diagnostic> {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("providers.crn"), "provider sakura {}\n").unwrap();
    let path = root.path().join("main.crn");
    std::fs::write(&path, main).unwrap();
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "sakura",
        ResourceSchema::new(format!("{service}.EvaluationRule"))
            .attribute(
                AttributeSchema::required(
                    "rule_id",
                    AttributeType::enum_(
                        TypeIdentity::new(
                            Some("sakura"),
                            [service, "EvaluationRule"],
                            "EvaluationRuleId",
                        ),
                        Some(vec!["server_no_public_ip".into()]),
                        vec![],
                        None,
                        None,
                    ),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    let engine = custom_engine(schemas);
    engine.analyze(&create_document_at(main, path.clone()), Some(&path))
}

fn paired_diagnostics(value: impl Fn(&str) -> String, prefix: &str) -> [Vec<Diagnostic>; 2] {
    let reports = ["securitycontrol", "security_control"].map(|service| {
        let main = format!(
            "{prefix}sakura.{service}.EvaluationRule {{\n  rule_id = {}\n}}\n",
            value(service),
        );
        diagnostics(service, &main)
    });
    let normalized = |diagnostics: &[Diagnostic]| {
        diagnostics
            .iter()
            .map(|diagnostic| {
                (
                    diagnostic
                        .message
                        .replace("security_control", "securitycontrol"),
                    diagnostic.severity,
                    diagnostic.code.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(normalized(&reports[0]), normalized(&reports[1]));
    reports
}

fn assert_namespace_error(diagnostics: &[Diagnostic]) {
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let diagnostic = &diagnostics[0];
    assert!(
        diagnostic.message.contains("expected format"),
        "{diagnostic:#?}"
    );
    assert!(
        !diagnostic.message.contains("Undefined resource"),
        "{diagnostic:#?}"
    );
    assert!(
        !diagnostic.message.contains("Undefined identifier"),
        "{diagnostic:#?}"
    );
}

#[test]
fn enum_service_underscore_full_form_has_no_diagnostics() {
    for service in ["securitycontrol", "security_control"] {
        let main = format!(
            "sakura.{service}.EvaluationRule {{\n  rule_id = sakura.{service}.EvaluationRule.EvaluationRuleId.server_no_public_ip\n}}\n"
        );
        let diagnostics = diagnostics(service, &main);
        assert!(diagnostics.is_empty(), "{service}: {diagnostics:#?}");
    }
}

#[test]
fn enum_service_underscore_extra_segment_is_namespace_error() {
    for diagnostics in paired_diagnostics(
        |service| {
            format!("sakura.{service}.EvaluationRule.EvaluationRuleId.server_no_public_ip.extra")
        },
        "",
    ) {
        assert_namespace_error(&diagnostics);
    }
}

#[test]
fn enum_service_underscore_type_name_underscore_is_namespace_error() {
    for diagnostics in paired_diagnostics(
        |service| format!("sakura.{service}.EvaluationRule.EvaluationRule_Id.server_no_public_ip"),
        "",
    ) {
        assert_namespace_error(&diagnostics);
    }
}

#[test]
fn enum_service_underscore_binding_still_wins() {
    for diagnostics in paired_diagnostics(
        |service| format!("sakura.{service}.EvaluationRule.EvaluationRuleId.server_no_public_ip"),
        "let sakura = 'x'\n",
    ) {
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.message.contains("cannot apply access")
                    && diagnostic.message.contains("to string")
                    && diagnostic.severity == Some(DiagnosticSeverity::ERROR)
            }),
            "expected a string access error: {diagnostics:#?}",
        );
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.message.contains("expected format")),
            "{diagnostics:#?}",
        );
    }
}

#[test]
fn enum_service_underscore_wrong_namespace_matches_plain_service() {
    let diagnostics = ["securitycontrol", "security_control"].map(|service| {
        let main = format!(
            "sakura.{service}.EvaluationRule {{\n  rule_id = sakura.{service}.NoSuch.Kind.server_no_public_ip\n}}\n"
        );
        let diagnostics = diagnostics(service, &main);
        assert_eq!(diagnostics.len(), 1, "{service}: {diagnostics:#?}");
        let diagnostic = &diagnostics[0];
        assert!(diagnostic.message.contains("expected format"), "{diagnostic:#?}");
        assert!(!diagnostic.message.contains("Undefined resource"), "{diagnostic:#?}");
        (
            diagnostic.message.replace("security_control", "securitycontrol"),
            diagnostic.severity,
            diagnostic.code.clone(),
            diagnostic.source.clone(),
        )
    });
    assert_eq!(diagnostics[0], diagnostics[1]);
}

#[test]
fn enum_service_underscore_unused_foreign_let_has_no_undefined_resource() {
    let diagnostics = ["barbaz", "bar_baz"].map(|service| {
        let main = format!("let x = foo.{service}.Qux.Kind.v\n");
        let diagnostics = diagnostics("security_control", &main);
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.message.contains("Undefined resource")),
            "{service}: {diagnostics:#?}",
        );
        diagnostics
            .into_iter()
            .map(|diagnostic| {
                (
                    diagnostic.message.replace("bar_baz", "barbaz"),
                    diagnostic.severity,
                    diagnostic.code,
                )
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(diagnostics[0], diagnostics[1]);
}
