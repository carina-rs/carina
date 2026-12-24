//! carina#4841: service spelling must not change enum classification in validate.

use carina_cli::commands::validate::{ValidateDiagnostics, validate_diagnostics_with_factories};
use carina_cli::error::AppError;
use carina_cli::wiring::LoadedProviderFactory;
use carina_core::provider::{
    BoxFuture, CanonicalProviderConfigAttributes, ProviderFactory, ProviderResult, ProviderSession,
    ProviderValidationInputs, UnboundProvider,
};
use carina_core::schema::{
    AttributeSchema, AttributeType, ResourceSchema, TypeError, TypeIdentity,
    ValidatedProviderSchemaWitness, ValidatedResourceSchema,
};

const SERVICES: [&str; 2] = ["securitycontrol", "security_control"];

struct EnumFactory(&'static str);

impl ProviderFactory for EnumFactory {
    fn name(&self) -> &str {
        "sakura"
    }

    fn display_name(&self) -> &str {
        "Enum service spelling fixture"
    }

    fn validate_config(
        &self,
        _: &CanonicalProviderConfigAttributes,
        _: &ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _: &ProviderSession,
    ) -> BoxFuture<'_, ProviderResult<UnboundProvider>> {
        panic!("validate must use schemas without initializing a provider")
    }

    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        vec![
            ResourceSchema::new(format!("{}.EvaluationRule", self.0))
                .attribute(
                    AttributeSchema::required(
                        "rule_id",
                        AttributeType::enum_(
                            TypeIdentity::new(
                                Some("sakura"),
                                [self.0, "EvaluationRule"],
                                "EvaluationRuleId",
                            ),
                            Some(vec!["server_no_public_ip".into(), "v".into()]),
                            vec![],
                            None,
                            None,
                        ),
                    )
                    .build(),
                )
                .validate()
                .unwrap(),
        ]
    }

    fn schema_witness(&self) -> ValidatedProviderSchemaWitness {
        ValidatedProviderSchemaWitness::new(self.schemas(), Default::default(), vec![]).unwrap()
    }
}

fn validate_source(service: &'static str, main: &str) -> ValidateDiagnostics {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("main.crn"), main).unwrap();
    std::fs::write(
        directory.path().join("providers.crn"),
        "provider sakura {}\n",
    )
    .unwrap();
    validate_diagnostics_with_factories(
        &carina_core::paths::ResolvedPath::new(directory.path()).unwrap(),
        LoadedProviderFactory::for_test(vec![Box::new(EnumFactory(service))]),
        Default::default(),
    )
}

fn resource(service: &str, value: &str) -> String {
    format!("sakura.{service}.EvaluationRule {{\n  rule_id = {value}\n}}\n")
}

fn paired_validation(value: impl Fn(&str) -> String, prefix: &str) -> [ValidateDiagnostics; 2] {
    let reports = SERVICES.map(|service| {
        validate_source(
            service,
            &format!("{prefix}{}", resource(service, &value(service))),
        )
    });
    // Compare the typed application error kinds as well as the public messages.
    assert_eq!(
        reports[0]
            .errors
            .iter()
            .map(std::mem::discriminant)
            .collect::<Vec<_>>(),
        reports[1]
            .errors
            .iter()
            .map(std::mem::discriminant)
            .collect::<Vec<_>>(),
        "plain: {:?}; underscore: {:?}",
        reports[0].errors,
        reports[1].errors,
    );
    let messages = |report: &ValidateDiagnostics| {
        report.json["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|error| {
                (
                    error["code"].clone(),
                    error["severity"].clone(),
                    error["message"]
                        .as_str()
                        .unwrap()
                        .replace("security_control", "securitycontrol")
                        .replace("bar_baz", "barbaz"),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(messages(&reports[0]), messages(&reports[1]));
    reports
}

fn assert_namespace_error(report: &ValidateDiagnostics) {
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    let AppError::ResourceAdmission(finding) = &report.errors[0] else {
        panic!("expected a schema namespace error, got {:?}", report.errors);
    };
    assert!(
        matches!(
            finding.type_error(),
            Some(TypeError::ResourceValidationFailed { .. })
        ),
        "{finding:?}",
    );
    let message = finding.message();
    assert!(message.contains("expected format"), "{message}");
    assert!(!message.contains("Undefined identifier"), "{message}");
}

#[test]
fn enum_service_underscore_full_form_validates() {
    let reports = paired_validation(
        |service| format!("sakura.{service}.EvaluationRule.EvaluationRuleId.server_no_public_ip"),
        "",
    );
    for report in reports {
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.json["status"], "ok");
        assert_eq!(report.json["resource_count"], 1);
    }
}

#[test]
fn enum_service_underscore_extra_segment_is_namespace_error() {
    for report in paired_validation(
        |service| format!("sakura.{service}.EvaluationRule.EvaluationRuleId.v.extra"),
        "",
    ) {
        assert_namespace_error(&report);
    }
}

#[test]
fn enum_service_underscore_type_name_underscore_is_namespace_error() {
    for report in paired_validation(
        |service| format!("sakura.{service}.EvaluationRule.EvaluationRule_Id.v"),
        "",
    ) {
        assert_namespace_error(&report);
    }
}

#[test]
fn enum_service_underscore_unknown_type_is_namespace_error() {
    for report in paired_validation(|service| format!("sakura.{service}.NoSuch.Kind.v"), "") {
        assert_namespace_error(&report);
    }
}

#[test]
fn enum_service_underscore_foreign_namespace_matches_plain_service() {
    for report in paired_validation(
        |service| {
            let foreign_service = if service.contains('_') {
                "bar_baz"
            } else {
                "barbaz"
            };
            format!("foo.{foreign_service}.Qux.Kind.v")
        },
        "",
    ) {
        assert_namespace_error(&report);
    }
}

#[test]
fn enum_service_underscore_unused_foreign_let_validates() {
    let reports = SERVICES.map(|service| {
        let foreign_service = if service.contains('_') {
            "bar_baz"
        } else {
            "barbaz"
        };
        validate_source(
            service,
            &format!("let x = foo.{foreign_service}.Qux.Kind.v\n"),
        )
    });
    for report in reports {
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.json["status"], "ok");
    }
}

#[test]
fn enum_service_underscore_binding_still_wins() {
    for report in paired_validation(
        |service| format!("sakura.{service}.EvaluationRule.EvaluationRuleId.server_no_public_ip"),
        "let sakura = 'x'\n",
    ) {
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        let message = report.errors[0].to_string();
        assert!(message.contains("cannot apply access"), "{message}");
        assert!(!message.contains("expected format"), "{message}");
    }
}

#[test]
fn enum_service_underscore_four_part_hint_round_trips() {
    let reports = paired_validation(
        |service| format!("sakura.{service}.EvaluationRuleId.server_no_public_ip"),
        "",
    );
    for (service, report) in SERVICES.into_iter().zip(reports) {
        assert_namespace_error(&report);
        let message = report.json["errors"][0]["message"].as_str().unwrap();
        let hint = message
            .split("or ")
            .last()
            .unwrap()
            .strip_suffix(".value")
            .unwrap();
        assert_eq!(
            hint,
            format!("sakura.{service}.EvaluationRule.EvaluationRuleId")
        );
        let corrected = format!("{hint}.server_no_public_ip");
        let report = validate_source(service, &resource(service, &corrected));
        assert!(report.errors.is_empty(), "{corrected}: {:?}", report.errors);
    }
}
