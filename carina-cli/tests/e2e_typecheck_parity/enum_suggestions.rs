//! Every offered enum spelling must survive the real directory validation pipeline.

use super::*;
use carina_core::resource::{EnumValueResolver, RawEnumIdentifier};
use carina_core::schema::{
    CompiledAttributeType, DslTransform, PatternAttributeType, PatternForm, TypeError, TypeIdentity,
};
use carina_lsp::code_action::{
    EnumDiagnosticData, EnumDiagnosticKind, code_actions_for_diagnostic,
};
use carina_lsp::completion::CompletionProvider;
use tower_lsp::lsp_types::{CompletionItemKind, Url};

struct Case {
    identity: &'static str,
    values: &'static [&'static str],
    aliases: &'static [(&'static str, &'static str)],
    transform: Option<DslTransform>,
    writable: &'static [&'static str],
}

impl Case {
    fn enum_type<R: PatternForm>(&self) -> PatternAttributeType<R> {
        self.enum_type_with_transform(self.transform.clone())
    }

    fn schema_enum_type<R: PatternForm>(&self) -> PatternAttributeType<R> {
        self.enum_type_with_transform(None)
    }

    fn enum_type_with_transform<R: PatternForm>(
        &self,
        transform: Option<DslTransform>,
    ) -> PatternAttributeType<R> {
        PatternAttributeType::enum_(
            TypeIdentity::from_dotted(self.identity),
            Some(self.values.iter().map(|value| (*value).into()).collect()),
            self.aliases
                .iter()
                .map(|(api, dsl)| ((*api).into(), (*dsl).into()))
                .collect(),
            None,
            transform,
        )
    }

    fn finish_schema(&self, schema: ResourceSchema) -> ValidatedResourceSchema {
        let schema = schema.validate().unwrap();
        match &self.transform {
            Some(transform) => schema.with_closed_enum_transform_for_test(
                &TypeIdentity::from_dotted(self.identity),
                transform.clone(),
            ),
            None => schema,
        }
    }

    fn provider(&self) -> &str {
        self.identity
            .split_once('.')
            .map_or("test", |(provider, _)| provider)
    }

    fn resource(&self) -> &str {
        self.identity
            .rsplit_once('.')
            .map_or("test.Holder", |(resource, _)| resource)
    }

    fn schemas(&self) -> SchemaRegistry {
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            self.provider(),
            self.finish_schema(
                ResourceSchema::new(self.resource().split_once('.').unwrap().1)
                    .attribute(AttributeSchema::required("value", self.schema_enum_type()).build()),
            ),
        );
        schemas.insert(
            self.provider(),
            ResourceSchema::new("Source").validate().unwrap(),
        );
        schemas
    }

    fn fixture(&self) -> TempDir {
        write_fixture(&[
            (
                "providers.crn",
                &format!("provider {} {{}}\n", self.provider()),
            ),
            ("backend.crn", "backend local { path = 'state.json' }\n"),
            ("main.crn", ""),
        ])
    }

    fn write_value(&self, fixture: &TempDir, value: &str) {
        std::fs::write(
            fixture.path().join("main.crn"),
            format!("{} {{\n  value = {value}\n}}\n", self.resource()),
        )
        .unwrap();
    }

    fn full(&self, tail: &str) -> String {
        if self.identity.contains('.') {
            format!("{}.{tail}", self.identity)
        } else {
            tail.to_owned()
        }
    }

    fn assert_round_trips(&self, fixture: &TempDir, spellings: &[String]) {
        self.assert_round_trips_with_schemas(fixture, spellings, &self.schemas());
    }

    fn assert_round_trips_with_schemas(
        &self,
        fixture: &TempDir,
        spellings: &[String],
        schemas: &SchemaRegistry,
    ) {
        assert!(!spellings.is_empty(), "writable siblings must remain");
        for spelling in spellings {
            self.write_value(fixture, spelling);
            let errors = cli_diagnostics(factories_for(schemas), fixture);
            assert!(
                errors.is_empty(),
                "suggested {spelling:?} failed validate: {errors:#?}"
            );
        }
        assert_eq!(
            spellings,
            &self
                .writable
                .iter()
                .map(|tail| self.full(tail))
                .collect::<Vec<_>>()
        );
    }
}

fn sakura() -> Case {
    Case {
        identity: "sakura.security_control.EvaluationRule.EvaluationRuleId",
        values: &["server-no-public-ip", "disk-encryption-enabled"],
        aliases: &[],
        transform: None,
        writable: &["server_no_public_ip", "disk_encryption_enabled"],
    }
}

#[test]
fn sakura_enum_code_actions_round_trip_through_validate() {
    let case = sakura();
    let fixture = case.fixture();
    let schemas = case.schemas();
    let engine = engine_with_schemas(schemas.clone());
    let path = fixture.path().join("main.crn");
    let uri = Url::from_file_path(&path).unwrap();
    let expected = case
        .writable
        .iter()
        .map(|tail| case.full(tail))
        .collect::<Vec<_>>();

    for input in [case.full("unknown"), "'unknown'".to_owned()] {
        case.write_value(&fixture, &input);
        let errors = cli_diagnostics(factories_for(&schemas), &fixture);
        assert!(!errors.is_empty(), "invalid probe must fail validate");
        let source = std::fs::read_to_string(&path).unwrap();
        let diagnostics = lsp_diagnostics(&engine, &fixture, "main.crn");
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| EnumDiagnosticData::from_diagnostic(diagnostic).is_some())
            .unwrap_or_else(|| panic!("missing enum diagnostic: {diagnostics:#?}"));
        let payload_text = diagnostic.data.as_ref().unwrap()["expected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|variant| variant["text"].as_str().expect("checked edit text"))
            .collect::<Vec<_>>();
        assert_eq!(
            payload_text,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );

        let actions = code_actions_for_diagnostic(&uri, diagnostic);
        assert_eq!(actions.len(), expected.len());
        for (action, spelling) in actions.iter().zip(&expected) {
            let edits = &action.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri];
            assert_eq!(edits.len(), 1);
            let edit = &edits[0];
            assert_eq!(edit.new_text, *spelling);
            assert_eq!(edit.range, diagnostic.range);
            assert_eq!(edit.range.start.line, 1);
            assert_eq!(edit.range.end.line, 1);
            let line_start = source.find('\n').unwrap() + 1;
            let mut edited = source.clone();
            edited.replace_range(
                line_start + edit.range.start.character as usize
                    ..line_start + edit.range.end.character as usize,
                &edit.new_text,
            );
            std::fs::write(&path, edited).unwrap();
            let errors = cli_diagnostics(factories_for(&schemas), &fixture);
            assert!(
                errors.is_empty(),
                "code-action edit {spelling:?} failed validate: {errors:#?}"
            );
        }
    }
}

fn aws_ipsec() -> Case {
    Case {
        identity: "aws.ec2.VpnGateway.Type",
        values: &["ipsec.1"],
        aliases: &[("ipsec.1", "ipsec_1")],
        transform: None,
        writable: &["ipsec_1"],
    }
}

fn aws_ipsec_without_alias() -> Case {
    Case {
        aliases: &[],
        writable: &["ipsec.1"],
        ..aws_ipsec()
    }
}

fn aws_versioning() -> Case {
    Case {
        identity: "aws.s3.Bucket.VersioningStatus",
        values: &["Enabled", "Suspended"],
        aliases: &[("Enabled", "enabled"), ("Suspended", "suspended")],
        transform: None,
        writable: &["enabled", "suspended"],
    }
}

fn transformed() -> Case {
    Case {
        transform: Some(DslTransform::HyphenToUnderscore),
        ..sakura()
    }
}

fn unwritable() -> Case {
    Case {
        values: &["server-no-public-ip", "a b", "text/plain"],
        writable: &["server_no_public_ip"],
        ..sakura()
    }
}

fn bare() -> Case {
    Case {
        identity: "Protocol",
        values: &["tcp", "udp", "icmp"],
        aliases: &[],
        transform: None,
        writable: &["tcp", "udp", "icmp"],
    }
}

fn string_literal_error(case: &Case) -> TypeError {
    let schemas = case.schemas();
    let custom_types = carina_core::provider::provider_custom_types_from_factories(Arc::new(
        factories_for(&schemas),
    ));
    let schema = schemas
        .get(
            case.provider(),
            case.resource().split_once('.').unwrap().1,
            carina_core::schema::SchemaKind::Resource,
        )
        .unwrap();
    let value: Value = Value::Concrete(ConcreteValue::String("unknown".into()));
    carina_core::test_utils::admit_resource_attributes(
        schema,
        &[("value".to_owned(), value)].into_iter().collect(),
        &|_| true,
        &custom_types,
    )
    .unwrap_err()
    .into_iter()
    .next()
    .unwrap()
}

fn error_suggestions(case: Case, string_literal: bool) {
    let attr: CompiledAttributeType = case.enum_type();
    let (error, input) = if string_literal {
        (string_literal_error(&case), "'unknown'".to_owned())
    } else {
        let raw = case.full("unknown");
        (
            EnumValueResolver::new(&attr)
                .resolve_raw(&RawEnumIdentifier::parse(&raw))
                .unwrap_err(),
            raw,
        )
    };
    let expected = match &error {
        TypeError::StringLiteralExpectedEnum { expected, .. } if string_literal => expected,
        TypeError::InvalidEnumVariant { expected, .. } if !string_literal => expected,
        _ => panic!("unexpected diagnostic: {error:?}"),
    };
    let fixture = case.fixture();
    case.write_value(&fixture, &input);
    let errors = cli_diagnostics(factories_for(&case.schemas()), &fixture);
    assert!(!errors.is_empty(), "invalid probe must fail validate");
    for variant in expected {
        assert!(
            errors
                .iter()
                .any(|error| error.contains(&variant.to_string())),
            "{errors:#?}"
        );
    }
    case.assert_round_trips(
        &fixture,
        &expected
            .iter()
            .map(|variant| variant.dsl_spelling())
            .collect::<Vec<_>>(),
    );
}

fn shadow_suggestions(case: Case) {
    // Bare enums have no distinct qualified spelling: qualified == name, so
    // the shadow hint is suppressed because it cannot disambiguate the binding.
    if !case.identity.contains('.') {
        return;
    }
    let fixture = case.fixture();
    for tail in case.writable {
        // Only identifier-shaped members can collide with a lexical binding.
        if !carina_core::utils::is_identifier_safe(tail) {
            continue;
        }
        std::fs::write(
            fixture.path().join("bindings.crn"),
            format!("let {tail} = {}.Source {{}}\n", case.provider()),
        )
        .unwrap();
        case.write_value(&fixture, tail);
        let errors = cli_diagnostics(factories_for(&case.schemas()), &fixture);
        let message = errors
            .iter()
            .find(|error| error.contains("was interpreted as"))
            .unwrap_or_else(|| panic!("missing shadow suggestion: {errors:#?}"));
        let spelling = message
            .split("write `")
            .nth(1)
            .unwrap()
            .split('`')
            .next()
            .unwrap();
        case.write_value(&fixture, spelling);
        let errors = cli_diagnostics(factories_for(&case.schemas()), &fixture);
        assert!(
            errors.is_empty(),
            "shadow suggestion {spelling:?} failed validate: {errors:#?}"
        );
        assert_eq!(spelling, case.full(tail));
    }
}

fn completion_items(
    case: &Case,
    fixture: &TempDir,
    schemas: SchemaRegistry,
    position: Position,
) -> Vec<tower_lsp::lsp_types::CompletionItem> {
    let loaded = carina_core::provider::loaded_provider_snapshot_from_factories(
        Arc::new(factories_for(&schemas)),
        SchemaRegistry::new(),
        carina_core::EnvironmentSnapshot::empty(),
    );
    let completion = CompletionProvider::new(
        Arc::new(schemas),
        vec![case.provider().into()],
        Vec::new(),
        Vec::new(),
    );
    let path = fixture.path().join("main.crn");
    let doc = Document::new_with_path(
        std::fs::read_to_string(&path).unwrap(),
        path,
        Arc::new(carina_core::parser::ProviderContext::new(
            carina_core::EnvironmentSnapshot::empty(),
        )),
    );
    completion.complete(
        &doc,
        position,
        Some(fixture.path()),
        loaded.provider_context(),
    )
}

fn completion_suggestions(case: Case) {
    let fixture = case.fixture();
    case.write_value(&fixture, "");
    let items = completion_items(&case, &fixture, case.schemas(), Position::new(1, 10));
    let spellings = items
        .iter()
        .filter(|item| item.kind == Some(CompletionItemKind::ENUM_MEMBER))
        .map(|item| {
            let spelling = item.insert_text.clone().expect("enum insert_text");
            assert_eq!(item.label, spelling);
            spelling
        })
        .collect::<Vec<_>>();
    case.assert_round_trips(&fixture, &spellings);
}

#[test]
fn enum_suggestions_all_unwritable_omit_clauses_and_lsp_candidates() {
    let case = Case {
        identity: "test.Holder.Mode",
        values: &["a b", "text/plain"],
        aliases: &[],
        transform: None,
        writable: &[],
    };
    let fixture = case.fixture();
    let schemas = case.schemas();
    let engine = engine_with_schemas(schemas.clone());
    let uri = Url::from_file_path(fixture.path().join("main.crn")).unwrap();

    for (input, message, kind) in [
        (
            "'unknown'",
            "'value' (Mode) expects an enum identifier, got a string literal 'unknown'.",
            EnumDiagnosticKind::StringLiteral,
        ),
        (
            "test.Holder.Mode.unknown",
            "Invalid value test.Holder.Mode.unknown for 'value' (Mode)",
            EnumDiagnosticKind::BareInvalid,
        ),
    ] {
        case.write_value(&fixture, input);
        let errors = cli_diagnostics(factories_for(&schemas), &fixture);
        assert_eq!(errors.len(), 1, "{input}: {errors:#?}");
        assert!(
            errors[0].ends_with(&format!(": {message}")),
            "{input}: {errors:#?}"
        );

        let diagnostics = lsp_diagnostics(&engine, &fixture, "main.crn");
        assert_eq!(diagnostics.len(), 1, "{input}: {diagnostics:#?}");
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.message, message, "{input}");
        let payload = EnumDiagnosticData::from_diagnostic(diagnostic)
            .expect("enum diagnostic must retain its empty expected list");
        assert_eq!(payload.kind(), kind);
        assert!(payload.expected().is_empty(), "{payload:#?}");
        assert!(code_actions_for_diagnostic(&uri, diagnostic).is_empty());
    }

    case.write_value(&fixture, "");
    let items = completion_items(&case, &fixture, schemas, Position::new(1, 10));
    assert!(
        items
            .iter()
            .all(|item| item.kind != Some(CompletionItemKind::ENUM_MEMBER)),
        "no enum member can be written: {items:#?}"
    );
}

fn curated_completion_suggestions(case: Case) {
    for through_ref in [false, true] {
        let fixture = case.fixture();
        case.write_value(&fixture, "");
        let mut schemas = case.schemas();
        let mut resource = ResourceSchema::new(case.resource().split_once('.').unwrap().1);
        let attr_type = if through_ref {
            resource = resource.with_def("Choice", case.schema_enum_type());
            AttributeType::ref_("Choice")
        } else {
            case.schema_enum_type()
        };
        schemas.insert(
            case.provider(),
            case.finish_schema(
                resource.attribute(
                    AttributeSchema::required("value", attr_type)
                        .with_completions(
                            case.values
                                .iter()
                                .map(|value| {
                                    carina_core::schema::CompletionValue::new(*value, "API value")
                                })
                                .collect(),
                        )
                        .build(),
                ),
            ),
        );
        let items = completion_items(&case, &fixture, schemas.clone(), Position::new(1, 10));
        let spellings = items
            .iter()
            .filter(|item| item.kind == Some(CompletionItemKind::ENUM_MEMBER))
            .map(|item| {
                let spelling = item.insert_text.clone().unwrap();
                assert_eq!(item.label, spelling);
                spelling
            })
            .collect::<Vec<_>>();
        case.assert_round_trips_with_schemas(&fixture, &spellings, &schemas);
    }
}

fn map_key_completion_suggestions(case: Case) {
    let fixture = case.fixture();
    let mut schemas = case.schemas();
    schemas.insert(
        case.provider(),
        case.finish_schema(
            ResourceSchema::new(case.resource().split_once('.').unwrap().1).attribute(
                AttributeSchema::required(
                    "value",
                    AttributeType::map_with_key(case.schema_enum_type(), AttributeType::string()),
                )
                .build(),
            ),
        ),
    );
    case.write_value(&fixture, "{\n    \n  }");
    let items = completion_items(&case, &fixture, schemas.clone(), Position::new(2, 4));
    let items = items
        .iter()
        .filter(|item| item.kind == Some(CompletionItemKind::ENUM_MEMBER))
        .collect::<Vec<_>>();
    assert!(!items.is_empty(), "writable map keys must remain");
    let mut tails = Vec::new();
    for item in items {
        let insertion = item.insert_text.as_deref().unwrap();
        case.write_value(&fixture, &format!("{{ {insertion}'ok' }}"));
        let errors = cli_diagnostics(factories_for(&schemas), &fixture);
        assert!(
            errors.is_empty(),
            "map key suggestion {insertion:?} failed validate: {errors:#?}"
        );
        tails.push(item.label.as_str());
    }
    tails.sort_unstable();
    let mut expected = case
        .writable
        .iter()
        .map(|tail| {
            if carina_core::utils::is_identifier_safe(tail) {
                (*tail).to_owned()
            } else {
                format!("'{tail}'")
            }
        })
        .collect::<Vec<_>>();
    expected.sort_unstable();
    assert_eq!(tails, expected);
}

macro_rules! round_trip_tests {
    ($case:ident) => {
        mod $case {
            use super::*;

            #[test]
            fn enum_suggestions_string_literal_round_trip() {
                error_suggestions($case(), true);
            }
            #[test]
            fn enum_suggestions_invalid_variant_round_trip() {
                error_suggestions($case(), false);
            }
            #[test]
            fn enum_suggestions_shadow_round_trip() {
                shadow_suggestions($case());
            }
            #[test]
            fn enum_suggestions_completion_round_trip() {
                completion_suggestions($case());
            }
            #[test]
            fn enum_suggestions_curated_completion_round_trip() {
                curated_completion_suggestions($case());
            }
            #[test]
            fn enum_suggestions_map_key_completion_round_trip() {
                map_key_completion_suggestions($case());
            }
        }
    };
}

round_trip_tests!(sakura);
round_trip_tests!(aws_ipsec);
round_trip_tests!(aws_ipsec_without_alias);
round_trip_tests!(aws_versioning);
round_trip_tests!(transformed);
round_trip_tests!(unwritable);
round_trip_tests!(bare);
