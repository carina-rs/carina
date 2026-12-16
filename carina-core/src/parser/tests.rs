use super::ast::BindingSeedMetadata;
use super::*;
use crate::binding_index::{IterableBindings, LivePreDataSourceReadInputs, ResolvedBindings};
use crate::parser::ParseErrorLeaf;
use crate::resolver::resolve_refs_with_state_and_remote;
use crate::resource::{
    AbsoluteBindingAddress, AuthoredConcreteValue as ConcreteValue,
    AuthoredDeferredValue as DeferredValue, AuthoredInterpolationPart as InterpolationPart,
    AuthoredValue as Value, DeferredValue as GenericDeferredValue, DiagnosticSourceSpan,
    ExpandedConcreteValue, ExpandedDeferredValue, ExpandedInterpolationPart, ExpandedResource,
    ExpandedValue, ForLoopElement, LoopKind, LoopOriginKind, LoopSlot, ModuleSource,
    ParserPlaceholder, PreventDestroy, Resource as GenericResource, RootScope,
    Value as GenericValue,
};
use crate::schema::TypeIdentity;
use crate::schema::{PatternAttributeSchema, PatternAttributeType, PatternResourceSchema};
use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};

#[test]
fn issue4398_arguments_members_parse() {
    let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    for source in [
        "arguments { require before == after, 'same' before: Int after: Int require before == after, 'same' }",
        "arguments { before: Int require before == after, 'same' after: Int require before == after, 'same' }",
    ] {
        let file = parse(source, &config).unwrap();
        assert_eq!(
            file.arguments
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            ["before", "after"]
        );
        assert_eq!(file.requires.len(), 2);
        crate::assert_differ_eq!(file.requires[0].condition, file.requires[1].condition);
    }
    let file = parse(
        "arguments { require: Int required: Int requirements: Int }",
        &config,
    )
    .unwrap();
    assert_eq!(
        file.arguments
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["require", "required", "requirements"]
    );
    assert!(file.requires.is_empty());
}

#[test]
fn issue4398_require_only_arguments_members() {
    let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let file = parse(
        "arguments { require true, 'first' require false, 'second' }",
        &config,
    )
    .unwrap();
    assert!(file.arguments.is_empty());
    assert_eq!(
        file.requires
            .iter()
            .map(|r| r.error_message.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    for source in [
        "require true, 'x'",
        "arguments { n: Int { require true, 'x' } }",
        "attributes { require true, 'x' }",
        "if true { require true, 'x' }",
    ] {
        assert!(parse(source, &config).is_err(), "{source}");
    }
}

#[test]
fn issue4398_module_require_inference_parity() {
    let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let file = parse("arguments { require 1.5 + 1 == 2, 'bad' n: Int }", &config).unwrap();
    let schemas = crate::schema::SchemaRegistry::new();
    let buffer = crate::config_loader::load_buffer_configuration(
        &file,
        &schemas,
        &config,
        crate::upstream_exports::UpstreamTypeSource::Unavailable,
    );
    let findings = buffer.judged().report().inference_findings();
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(
        findings[0].detail().to_string(),
        "operator '+': left operand must be Int, got Float"
    );
}

#[test]
fn issue4398_directory_requires_are_not_declarations() {
    use crate::config_loader::{DeclarationKind, parse_directory};
    let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    for reverse in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = if reverse {
            ["z.crn", "a.crn"]
        } else {
            ["a.crn", "z.crn"]
        };
        for (name, source) in files.into_iter().zip([
            "arguments { require before == after, 'same' before: Int require before == after, 'same' }",
            "arguments { require before == after, 'same' after: Int require before == after, 'same' }",
        ]) { std::fs::write(dir.path().join(name), source).unwrap(); }
        let parsed = parse_directory(
            &crate::paths::ResolvedPath::new(dir.path()).unwrap(),
            &config,
        )
        .unwrap();
        let tree = AnalysisTree::try_from_file(parsed.parsed()).unwrap();
        let names: Vec<_> = tree
            .syntax()
            .declarations()
            .iter()
            .filter(|d| d.detail().kind() == DeclarationKind::Argument)
            .map(|d| d.detail().name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(
            names.contains(&"before") && names.contains(&"after"),
            "{names:?}"
        );
        assert_eq!(parsed.parsed().requires.len(), 4);
        for require in &parsed.parsed().requires {
            crate::assert_differ_eq!(require.condition, parsed.parsed().requires[0].condition);
        }
    }
}

#[test]
fn constraint_interpolation_is_rejected_without_retaining_authored_text() {
    for (source, position) in [
        (
            r#"arguments { require "${secret('CANARY_4386')}" == 'x', 'bad' }"#,
            "`require` condition",
        ),
        (
            r#"arguments { require length("${secret('CANARY_4386')}") > 0, 'bad' }"#,
            "`require` condition",
        ),
        (
            r#"arguments { x: String { validation { condition = x != "${secret('CANARY_4386')}" } } }"#,
            "validation condition",
        ),
        (
            r#"arguments { require false, "${secret('CANARY_4386')}" }"#,
            "`require` message",
        ),
    ] {
        let result = parse_file(
            source,
            std::path::Path::new("checked/main.crn"),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        assert!(
            result.is_err(),
            "interpolation in {position} must be rejected"
        );
        let error = result.unwrap_err();
        assert_eq!(
            error.diagnostics(None, crate::parser::ParseDiagnosticStyle::Machine)[0].message(),
            format!("interpolation is not supported in a {position}")
        );
        assert_eq!(
            error.source_file(),
            Some(std::path::Path::new("checked/main.crn"))
        );
        assert!(error.diagnostic_range().is_some());
        assert!(!format!("{error:?} {error}").contains("CANARY_4386"));
    }
}

#[test]
fn constraint_literal_values_keep_their_raw_escapes() {
    for literal in [
        r#""plain""#,
        r#"'${secret("literal")}'"#,
        r#""\${secret('literal')}""#,
        r#""a\nb\t\"\\""#,
        r#"'a\'b\\c'"#,
    ] {
        let source = format!("arguments {{ require {literal} == {literal}, {literal} }}");
        let parsed = parse_file(
            &source,
            std::path::Path::new("main.crn"),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let ValidateExpr::Compare { lhs, rhs, .. } = &parsed.requires[0].condition else {
            panic!("expected comparison")
        };
        for expression in [lhs, rhs] {
            let ValidateExpr::String(value) = expression.as_ref() else {
                panic!("expected literal")
            };
            assert_eq!(
                value.as_str().as_bytes(),
                &literal.as_bytes()[1..literal.len() - 1]
            );
        }
        assert_eq!(
            parsed.requires[0].error_message.as_str().as_bytes(),
            &literal.as_bytes()[1..literal.len() - 1]
        );
    }
}

#[test]
fn constraint_interpolation_error_keeps_only_typed_position_and_authored_range() {
    let source = "let heading = <<-TEXT\n  prefix\nTEXT\narguments { require '日本語' == \"before ${secret({ CANARY_4386 = 'value' })} after\", 'bad' }\n";
    let error = parse_file(
        source,
        std::path::Path::new("checked/main.crn"),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let finding = error.element_diagnostic().expect("authored finding");
    assert!(matches!(
        finding.detail(),
        ParseError::Leaf(ParseErrorLeaf::InterpolationInConstraintString {
            kind: ConstraintStringPosition::RequireCondition,
            ..
        })
    ));
    let range = error.diagnostic_range().unwrap();
    assert_eq!((range.start_line, range.start_column), (4, 38));
    assert!(!format!("{error:?} {error}").contains("CANARY_4386"));
}

#[test]
fn round10_source_span_index_debug_hides_secret_names() {
    let source = "let x = mock.test.resource { name = secret({ 'CANARY' = 1 }) }";
    let index = SourceSpanIndex::parse(source).unwrap();
    assert!(!format!("{index:?}").contains("CANARY"));
    assert!(!format!("{index:#?}").contains("CANARY"));
    let binding = index.let_binding_spans().get("x").unwrap();
    assert_eq!(binding.name.start_column(), 5);
    let value = index
        .attribute_value_source_spans("name", &crate::schema::FieldPath::new(), None)
        .unwrap()
        .value;
    assert_eq!(
        &source[value.start_byte()..value.end_byte()],
        "secret({ 'CANARY' = 1 })"
    );
}

#[test]
fn round8_expression_fixture_does_not_acquire_failed_file_classification() {
    let text: super::retained::DiagnosticSourceText = "secret".into();
    assert_eq!(text.into_text().unwrap().as_ref(), "secret");
}

#[test]
fn round8_require_fixture_message_keeps_its_literal_context() {
    let message = "secret('PUBLIC') is literal message text";
    let block: RequireBlock = RequireBlock::dummy(ValidateExpr::Bool(false), message.to_owned());
    assert_eq!(block.error_message, message);
}

#[test]
fn round8_deferred_template_error_keeps_parsed_header() {
    let error = parse(
        "let cert = aws.acm.Certificate { domain_name = 'example.com' }\n\
         let records = for secret in cert.domain_validation_options {\n\
           read aws.route53.RecordSet { '_invalid' = secret }\n\
         }\n",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("`for secret in cert.domain_validation_options`"),
        "{text}"
    );
    assert!(!text.contains("<redacted>"), "{text}");
}

#[test]
fn review3_secret_reference_inventory_debug_hides_paths() {
    let parsed = parse(
        "mock.test.Resource { attr = secret(private_typo.token) }",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let text = format!("{:?}", parsed.resources[0].dependencies);
    assert!(!text.contains("private_typo"), "{text}");
}

#[test]
fn review3_secret_undefined_reference_masks_identifier() {
    let parsed = parse(
        "mock.test.Resource { attr = secret(private_typo.token) }",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let errors = check_identifier_scope(&parsed);
    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0].to_string(),
        "Undefined identifier `(secret)`: no bindings are in scope (let / upstream_state / read / module / function / for / fn / arguments)"
    );
    for text in [errors[0].to_string(), format!("{:?}", errors[0])] {
        assert!(!text.contains("private_typo"), "{text}");
    }
    let public = parse(
        "mock.test.Resource { attr = private_typo.token }",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert!(
        check_identifier_scope(&public)[0]
            .to_string()
            .contains("private_typo")
    );
}

#[test]
fn review3_secret_reference_origins_retain_scope_after_attribute_removal() {
    let mut parsed = parse(
        "let private_source = mock.test.Resource {}\nmock.test.Resource { attr = secret(private_source.token) }",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    ).unwrap();
    // Exercise both removed and unwrapped values: retained origins are the
    // authority when normalization discarded an annotation.
    let original = parsed.resources[1].attributes["attr"].clone();
    let Value::Deferred(DeferredValue::Secret(payload)) = original else {
        panic!("secret reference")
    };
    for normalized in [None, Some(payload.expose_plaintext().clone())] {
        parsed.resources[1].attributes.clear();
        if let Some(value) = normalized {
            parsed.resources[1].attributes.insert("attr".into(), value);
        }
        let tree = AnalysisTree::try_from_file(&parsed).unwrap();
        let references = tree.resources().nth(1).unwrap().references();
        assert_eq!(references.len(), 1);
        assert!(!format!("{references:?}").contains("private_source"));
    }
}

#[test]
fn review3_secret_missing_syntax_provenance_masks_reference() {
    let mut parsed = parse(
        "mock.test.Resource {}",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    parsed.resources[0].attributes.insert(
        "attr".into(),
        Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Deferred(
                DeferredValue::ResourceRef {
                    path: crate::resource::AccessPath::new("private_source", "token"),
                },
            )),
        )),
    );
    let error = AnalysisTree::try_from_file(&parsed)
        .err()
        .expect("missing reference provenance");
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains("private_source"), "{text}");
    }
}

#[test]
fn declaration_location_and_envelope_keep_parser_span() {
    let source = "// sibling declaration\nlet bucket = mock.test.Resource { name = '東京' }\n";
    let file = preprocess_file(source).unwrap();
    let pair = file
        .parse()
        .unwrap()
        .flatten()
        .find(|pair| pair.as_rule() == Rule::resource_expr)
        .unwrap();
    let location =
        DeclarationLocation::from_pair(&pair, &file, std::path::Path::new("sibling.crn"));
    assert_eq!(location.file().path(), std::path::Path::new("sibling.crn"));
    assert_eq!(location.span().start_line(), 2);
    assert_eq!(
        &source[location.span().start_byte()..location.span().end_byte()],
        "mock.test.Resource { name = '東京' }",
    );

    let diagnostic = Located::new(location.clone(), "example finding");
    assert_eq!(diagnostic.location(), &location);
    assert_eq!(diagnostic.detail(), &"example finding");
    assert_eq!(diagnostic.into_parts(), (location, "example finding"));
}

#[test]
fn analysis_tree_rejects_unlocated_data_wait_and_nested_declarations() {
    let source = "arguments { flag: Bool names: list(String) }\n\
        let named = mock.test.Resource { name = 'named' }\n\
        let lookup = read mock.test.Lookup { name = 'lookup' }\n\
        let ready = wait named { until = named.status == 'ready' }\n\
        let items = for n in names { mock.test.Resource { name = n } }\n\
        let reads = for n in names { read mock.test.Lookup { name = n } }\n\
        let selected = if flag { mock.test.Resource { name = 'then' } } else { mock.test.Resource { name = 'else' } }\n\
        let selected_read = if flag { read mock.test.Lookup { name = 'then' } } else { read mock.test.Lookup { name = 'else' } }\n";
    for case in 0..7 {
        let mut parsed = parse(
            source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        assert!(AnalysisTree::try_from_file(&parsed).is_ok());
        let expected = match case {
            0 => {
                parsed.data_sources[0].declaration = Default::default();
                AnalysisItemKind::DataSource
            }
            1 => {
                parsed.wait_bindings[0].declaration = Default::default();
                AnalysisItemKind::Wait
            }
            2 => {
                parsed.parsed_deferred_for_expressions_mut()[0].body =
                    DeferredForBody::resource(GenericResource::new("test.Resource", "synthetic"));
                AnalysisItemKind::DeferredResource
            }
            3 => {
                let DeferredForBody::Read(data) =
                    &mut parsed.parsed_deferred_for_expressions_mut()[1].body
                else {
                    panic!("read template")
                };
                data.declaration = Default::default();
                AnalysisItemKind::DataSource
            }
            4 | 5 => {
                let deferred = &mut parsed.deferred_module_ifs[0];
                let branch = if case == 4 {
                    &mut deferred.then_branch
                } else {
                    deferred.else_branch.as_mut().unwrap()
                };
                let DeferredIfBody::Resource(resource) = branch else {
                    panic!("resource branch")
                };
                resource.declaration = Default::default();
                AnalysisItemKind::Resource
            }
            6 => {
                let DeferredIfBody::DataSource(data) =
                    &mut parsed.deferred_module_ifs[1].then_branch
                else {
                    panic!("read branch")
                };
                data.declaration = Default::default();
                AnalysisItemKind::DataSource
            }
            _ => unreachable!(),
        };
        let error = match AnalysisTree::try_from_file(&parsed) {
            Ok(_) => panic!("case {case} admitted unlocated {expected:?}"),
            Err(error) => error,
        };
        match error.kind() {
            AnalysisTreeErrorKind::MissingResourceProvenance { kind, .. } => {
                assert_eq!(*kind, expected)
            }
            AnalysisTreeErrorKind::MissingWaitProvenance { .. } => {
                assert_eq!(expected, AnalysisItemKind::Wait)
            }
            error @ (AnalysisTreeErrorKind::InsideSecret
            | AnalysisTreeErrorKind::SlotAdmissionUnavailable { .. }
            | AnalysisTreeErrorKind::MissingElementProvenance { .. }
            | AnalysisTreeErrorKind::MissingSyntaxProvenance { .. }
            | AnalysisTreeErrorKind::UncanonicalizedResource { .. }) => {
                panic!("unexpected element invariant: {error}")
            }
        }
    }
}

#[test]
fn attribute_value_source_span_ignores_names_in_earlier_nested_maps() {
    let source = "mock.test.Resource {\n  nested = { values = [\"a\"] }\n  values = [\"repo\", \"repo\"]\n}\n";
    let path = crate::schema::FieldPath::new().push_index(1);
    let span = attribute_value_source_span(source, "values", &path, Some((0, 4)))
        .unwrap()
        .expect("the direct resource attribute has a second item");
    assert_eq!(span.start_line(), 3);
    assert_eq!(&source[span.start_byte()..span.end_byte()], "\"repo\"");
}

fn resolve_remote_bindings(
    remote: HashMap<String, HashMap<String, Value>>,
) -> crate::upstream_exports::AdmittedRemoteBindings {
    let scope = RootScope::new();
    crate::upstream_exports::remote_bindings_for_test(
        remote
            .into_iter()
            .map(|(binding, attributes)| {
                let attributes = attributes
                    .into_iter()
                    .map(|(name, value)| {
                        let value = value
                            .resolve_root(&scope)
                            .into_expanded()
                            .expect("remote test binding contains no parser placeholder");
                        (name, value)
                    })
                    .collect();
                (binding, attributes)
            })
            .collect(),
    )
}

fn parsed_int_binding(source: &str, name: &str) -> i64 {
    let parsed = parse_and_resolve(source).expect("integer expression should parse and resolve");
    let value = parsed
        .variables
        .get(name)
        .map(|value| value.as_value())
        .unwrap_or_else(|| panic!("missing `{name}` binding"));
    let Value::Concrete(ConcreteValue::Int(value)) = value else {
        panic!("`{name}` should be an Int, got {value:?}");
    };
    *value
}

#[test]
fn min_exact_numeric_dsl() {
    assert_eq!(
        parsed_int_binding("let x = min(9007199254740992, 9007199254740993)", "x"),
        9_007_199_254_740_992,
    );
    assert_eq!(
        parsed_int_binding("let x = min(9223372036854775806, 9223372036854775807)", "x"),
        i64::MAX - 1,
    );
    let parsed = parse_and_resolve("let x = min(9007199254740993, 9007199254740992.0)").unwrap();
    crate::assert_differ_eq!(
        parsed.variables.get("x").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::Float(crate::finite(
            9_007_199_254_740_992.0
        ))))
    );
}

#[test]
fn integer_arithmetic_obeys_precedence_parentheses_and_left_associativity() {
    assert_eq!(parsed_int_binding("let value = 1 + 2 * 3", "value"), 7);
    assert_eq!(parsed_int_binding("let value = (1 + 2) * 3", "value"), 9);
    assert_eq!(
        parsed_int_binding("let value = [10, 20][1] + 1", "value"),
        21,
        "postfix access must bind more tightly than arithmetic",
    );
    assert_eq!(
        parsed_int_binding("let value = 1 + 2 |> max(10)", "value"),
        10,
        "arithmetic must bind more tightly than the pipe operator",
    );
    assert_eq!(parsed_int_binding("let value = 20 - 6 - 3", "value"), 11);
    assert_eq!(parsed_int_binding("let value = 20 / 3 / 2", "value"), 3);
    assert_eq!(parsed_int_binding("let value = -5 / 2", "value"), -2);
    assert_eq!(parsed_int_binding("let value = -5 % 2", "value"), -1);
    assert_eq!(
        parsed_int_binding("let value = -9223372036854775808", "value"),
        i64::MIN,
        "the signed i64 minimum remains a numeric literal",
    );

    let compose_error = parse_and_resolve("let value = 1 + 2 >> max(10)")
        .expect_err("arithmetic binds before function composition");
    assert!(
        compose_error.to_string().contains("left side of >>"),
        "unexpected composition error: {compose_error}",
    );

    let parsed =
        parse_and_resolve("let source = test.clock {}\nlet value = source.seconds ?? 2 + 3")
            .expect("coalesce default arithmetic should parse");
    let Some(Value::Deferred(DeferredValue::Coalesce { default, .. })) =
        parsed.variables.get("value").map(|value| value.as_value())
    else {
        panic!("deferred coalesce should retain its folded arithmetic default");
    };
    crate::assert_differ_eq!(**default, Value::Concrete(ConcreteValue::Int(5)));
}

#[test]
fn integer_arithmetic_lexing_preserves_signed_literals_and_comments() {
    for (expression, expected) in [
        ("5-1", 4),
        ("5 -1", 4),
        ("5 - 1", 4),
        ("5--1", 6),
        ("5 + -1", 4),
        ("6 / /* outer /* nested */ block */ 2", 3),
        ("6 /* block */ * 2", 12),
        ("6 # line\n / 2", 3),
        ("6 // line\n / 2", 3),
    ] {
        assert_eq!(
            parsed_int_binding(&format!("let value = {expression}"), "value"),
            expected,
            "expression: {expression}"
        );
        let interpolated = parse_and_resolve(&format!("let value = \"${{{expression}}}\""))
            .unwrap_or_else(|error| panic!("interpolation {expression:?} failed: {error}"));
        crate::assert_differ_eq!(
            interpolated
                .variables
                .get("value")
                .map(|value| value.as_value()),
            Some(&Value::Concrete(ConcreteValue::String(
                expected.to_string().into(),
            ))),
            "interpolation expression: {expression}",
        );
    }

    for expression in ["a-1", "a -1", "a - 1", "a--1", "a + -1"] {
        let expected = if expression == "a--1" { 6 } else { 4 };
        assert_eq!(
            parsed_int_binding(&format!("let a = 5\nlet value = {expression}"), "value"),
            expected,
            "identifier-adjacent expression: {expression}",
        );
    }

    assert!(
        parse_and_resolve("let value = -(1)").is_err(),
        "minus is part of a signed numeric literal, not a unary operator",
    );
}

#[test]
fn integer_arithmetic_reports_checked_zero_errors() {
    for (expression, expected) in [
        ("1 / 0", "division by zero"),
        ("1 % 0", "remainder by zero"),
    ] {
        let error = parse_and_resolve(&format!("let value = {expression}"))
            .expect_err("zero divisor must be rejected");
        assert!(
            error.to_string().contains(expected),
            "expected {expected:?}, got {error}"
        );
    }
}

#[test]
fn integer_arithmetic_operator_span_uses_original_line_after_heredoc() {
    let error = parse(
        "let p = <<EOT\na\nb\nc\nd\nEOT\n\nlet x = 1 / 0\n",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("division by zero after a heredoc must be rejected");

    let ParseError::Leaf(ParseErrorLeaf::IntegerArithmetic {
        line,
        column,
        end_column,
        message,
    }) = error
    else {
        panic!("expected an operator-local arithmetic error, got: {error}");
    };
    assert_eq!((line, column, end_column), (8, 11, 12));
    assert!(message.contains("division by zero"), "{message}");
}

#[test]
fn integer_arithmetic_rejects_every_non_int_operand_family() {
    for (expression, expected) in [
        ("1.0 + 2.0", "Float"),
        ("-1.0 + 2", "Float"),
        ("1 + 2.0", "Float"),
        ("'x' + 1", "String"),
        ("true + 1", "Bool"),
        ("1s + 1", "Duration"),
        ("[1] + [2]", "List"),
        ("{ a = 1 } + { a = 2 }", "Map"),
    ] {
        let error = parse_and_resolve(&format!("let value = {expression}"))
            .expect_err("non-Int operands must be rejected");
        assert!(
            error.to_string().contains(expected),
            "expression {expression:?}: expected {expected:?}, got {error}"
        );
    }
}

#[test]
fn integer_arithmetic_converts_to_string_only_at_interpolation_boundary() {
    let parsed = parse_and_resolve(
        r#"
        let plain = 125 / 60
        let text = "minutes=${125 / 60}"
        "#,
    )
    .expect("arithmetic should be valid in and outside interpolation");

    crate::assert_differ_eq!(
        parsed.variables.get("plain").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::Int(2)))
    );
    crate::assert_differ_eq!(
        parsed.variables.get("text").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("minutes=2".into())))
    );
}

#[test]
fn deferred_integer_arithmetic_stays_typed_inside_interpolation_and_tracks_dependencies() {
    let parsed = parse_and_resolve(
        r#"
        let source = test.clock {}
        let plain = (source.seconds + 30) / 60
        let text = "minutes=${(source.seconds + 30) / 60}"
        "#,
    )
    .expect("resource Int arithmetic should remain deferred");

    let plain = parsed
        .variables
        .get("plain")
        .map(|value| value.as_value())
        .expect("plain binding");
    assert!(matches!(
        plain,
        Value::Deferred(DeferredValue::IntegerArithmetic(_))
    ));
    assert_eq!(
        plain.root_bindings(),
        [RelativeBindingName::new("source")].into()
    );

    let Some(Value::Deferred(DeferredValue::Interpolation(parts))) =
        parsed.variables.get("text").map(|value| value.as_value())
    else {
        panic!("deferred interpolation should retain its expression part");
    };
    assert!(parts.iter().any(|part| matches!(
        part,
        InterpolationPart::Expr(Value::Deferred(DeferredValue::IntegerArithmetic(_)))
    )));
}

#[test]
fn integer_arithmetic_accepts_typed_function_and_module_operands() {
    let function = parse_and_resolve(
        r#"
        fn plus_one(value: Int): Int {
            value + 1
        }
        let result = plus_one(41)
        "#,
    )
    .expect("a typed Int function parameter is a valid arithmetic operand");
    crate::assert_differ_eq!(
        function
            .variables
            .get("result")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::Int(42)))
    );

    let module = parse(
        r#"
        arguments {
            count: Int
        }
        attributes {
            doubled: Int = count * 2
        }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a typed Int module argument is a valid deferred arithmetic operand");
    assert!(matches!(
        module.attribute_params[0].value,
        Some(BoundaryExpression::Value(ref value)) if matches!(value.as_value(), Value::Deferred(DeferredValue::IntegerArithmetic(_)))
    ));
}

#[test]
fn wait_predicates_reject_actual_integer_arithmetic_with_targeted_error() {
    for predicate in [
        "source.count + 1 == 2",
        "(source.count + 1) == 2",
        "source.count == (1 + 1)",
    ] {
        let source = r#"
        let source = mock.test.Thing { name = 'source' }
        let ready = wait source {
            until = __PREDICATE__
        }
        "#
        .replace("__PREDICATE__", predicate);
        let error = parse(
            &source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("wait predicates deliberately remain narrow equality predicates");
        assert!(
            error
                .to_string()
                .contains("integer arithmetic is not supported in wait predicates"),
            "predicate {predicate:?} produced an unexpected error: {error}"
        );
    }
}

#[test]
fn structural_for_declarations_keep_pipe_and_postfix_behavior() {
    let resource_pipe = parse(
        r#"
        fn f(value) { 7 }
        let n = for (_, x) in [1] {
            mock.test.Thing { value = x }
        } |> f()
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("the resource binding should replace the pipe's computed value binding");
    assert_eq!(resource_pipe.resources.len(), 1);
    assert!(
        !resource_pipe.variables.contains_key("n"),
        "a resource pipe must not also leave `n` bound to the pipe result",
    );
    assert!(resource_pipe.structural_bindings.contains("n"));

    let module_pipe = parse(
        r#"
        fn f(value) { 7 }
        let n = for (_, x) in [1] {
            child { value = x }
        } |> f()
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a structural module-call for-expression should remain a valid pipe input");
    assert_eq!(module_pipe.module_calls.len(), 1);
    assert!(
        !module_pipe.variables.contains_key("n"),
        "a module-call pipe must not also leave `n` bound to the pipe result",
    );
    assert!(module_pipe.structural_bindings.contains("n"));

    for body in ["mock.test.Thing { value = x }", "child { value = x }"] {
        let postfix = parse(
            &format!("let n = for (_, x) in [1] {{ {body} }}.value"),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("postfix access on a structural for-expression is invalid");
        assert!(
            postfix
                .to_string()
                .contains("postfix access cannot be applied to a resource or module declaration"),
            "body {body:?} produced an unexpected postfix diagnostic: {postfix}",
        );

        let arithmetic = parse(
            &format!("let n = for (_, x) in [1] {{ {body} }} + 1"),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("integer arithmetic on a structural for-expression is invalid");
        assert!(
            arithmetic.to_string().contains(
                "integer arithmetic cannot be applied to a resource, module, data-source, or import declaration"
            ),
            "body {body:?} produced an unexpected arithmetic diagnostic: {arithmetic}",
        );
    }
}

#[test]
fn structural_for_resource_pipe_is_not_exported_as_a_value() {
    let parsed = parse(
        r#"
        fn f(value) { 7 }
        let n = for (_, x) in [1] {
            mock.test.Thing { value = x }
        } |> f()
        exports { out: Int = n }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("the parser must retain the structural side of the resource pipe");

    assert_eq!(
        parsed.export_params[0]
            .value
            .as_ref()
            .and_then(BoundaryExpression::handle)
            .map(|handle| handle.diagnostic_name()),
        Some("n"),
        "the computed pipe value must not escape under the resource binding name",
    );
}

#[test]
fn value_producing_for_body_is_a_syntax_error() {
    let error = parse(
        "mock.test.Thing { attr = for x in [1] { x } }",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("for-expression bodies cannot produce ordinary values");
    let is_syntax_error = match &error {
        ParseError::Leaf(ParseErrorLeaf::Syntax(_)) => true,
        ParseError::Located { error, .. } => {
            matches!(error.as_ref(), ParseError::Leaf(ParseErrorLeaf::Syntax(_)))
        }
        ParseError::AtElement(_)
        | ParseError::DeferredForBodyTemplate { .. }
        | ParseError::Leaf(_) => false,
    };
    assert!(
        is_syntax_error,
        "value-producing for body must fail in the grammar, got: {error}",
    );
    assert!(
        !error
            .to_string()
            .contains("structural ForExpr expression reached ordinary value lowering"),
        "value-producing for body leaked into ordinary value lowering: {error}",
    );
}

#[test]
fn structural_declarations_are_parsed_before_pipe_application() {
    for (source, binding, expected_module_calls, expected_upstreams) in [
        (
            r#"
            fn f(value) { 1 }
            let v = mymod { a = 1 } |> f()
        "#,
            "v",
            1,
            0,
        ),
        (
            r#"
            fn f(value) { 1 }
            let u = upstream_state { source = "../x" } |> f()
        "#,
            "u",
            0,
            1,
        ),
    ] {
        let parsed = parse(
            source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap_or_else(|error| panic!("structural pipe should parse: {error}"));
        assert!(
            !parsed.variables.contains_key(binding),
            "a structural declaration must not also retain its pipe result as a value",
        );
        assert_eq!(parsed.module_calls.len(), expected_module_calls);
        assert_eq!(parsed.upstream_states.len(), expected_upstreams);
    }
}

#[test]
fn postfix_and_arithmetic_on_declarations_have_targeted_errors() {
    let postfix = parse(
        "let b = aws.s3.Bucket { name = 'b' }.arn",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("postfix access on an inline resource declaration is invalid");
    assert!(
        postfix
            .to_string()
            .contains("postfix access cannot be applied to a resource or module declaration"),
        "unexpected postfix diagnostic: {postfix}",
    );

    let arithmetic = parse(
        "let n = for (_, x) in [1] { mock.test.Thing { value = x } } + 1",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("integer arithmetic on a structural declaration is invalid");
    assert!(
        arithmetic.to_string().contains(
            "integer arithmetic cannot be applied to a resource, module, data-source, or import declaration"
        ),
        "unexpected arithmetic diagnostic: {arithmetic}",
    );
}

#[test]
fn value_if_expressions_are_integer_operands_in_every_position() {
    for expression in [
        "if c { 1 } else { 2 } + 1",
        "1 + if c { 1 } else { 2 }",
        "(if c { 1 } else { 2 }) + 1",
        "1 + (if c { 1 } else { 2 })",
    ] {
        let parsed = parse_and_resolve(&format!("let c = true\nlet x = {expression}"))
            .unwrap_or_else(|error| panic!("let operand {expression:?} failed: {error}"));
        crate::assert_differ_eq!(
            parsed.variables.get("x").map(|value| value.as_value()),
            Some(&Value::Concrete(ConcreteValue::Int(2))),
            "let operand: {expression}",
        );

        let parsed = parse_and_resolve(&format!(
            "let c = true\nmock.test.Thing {{ n = {expression} }}"
        ))
        .unwrap_or_else(|error| panic!("attribute operand {expression:?} failed: {error}"));
        crate::assert_differ_eq!(
            parsed.resources[0].get_attr("n"),
            Some(&Value::Concrete(ConcreteValue::Int(2))),
            "attribute operand: {expression}",
        );
    }
}

#[test]
fn declaration_if_expressions_are_rejected_as_integer_operands_everywhere() {
    let declaration = "if c { mock.test.Child { n = 1 } } else { mock.test.Child { n = 2 } }";
    let expected = "integer arithmetic cannot be applied to a resource, module, data-source, or import declaration";

    for expression in [
        format!("{declaration} + 1"),
        format!("1 + {declaration}"),
        format!("({declaration}) + 1"),
        format!("1 + ({declaration})"),
    ] {
        for source in [
            format!("let c = true\nlet x = {expression}"),
            format!("let c = true\nmock.test.Thing {{ n = {expression} }}"),
        ] {
            let error = parse(
                &source,
                &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .expect_err("a declaration-valued if cannot be an integer operand");
            assert!(
                error.to_string().contains(expected),
                "expression {expression:?} produced an unexpected error: {error}",
            );
        }
    }
}

#[test]
fn resource_valued_let_rhs_shapes_match_lsp_selector_contract() {
    let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    for (case, rhs, accepted) in [
        ("a", "(mock.ec2.Vpc {})", false),
        ("b", "y ?? mock.ec2.Vpc {}", false),
        ("c", "mock.ec2.Vpc {} ?? y", false),
        (
            "d",
            "if c { mock.ec2.Vpc {} } else { if d { mock.ec2.Vpc {} } else { mock.ec2.Vpc {} } }",
            false,
        ),
        (
            "e",
            "if c { mock.ec2.Vpc {} } else { mock.ec2.Vpc {} }",
            true,
        ),
        ("f", "if c { let l = 1\n mock.ec2.Vpc {} }", true),
        (
            "g",
            "if c { read mock.ec2.Vpc {} } else { read mock.ec2.Vpc {} }",
            true,
        ),
    ] {
        for condition in [false, true] {
            let source =
                format!("let c = {condition}\nlet d = false\nlet y = 'a'\nlet x = {rhs}\n");
            let result = parse_file(&source, std::path::Path::new("main.crn"), &context);
            match &result {
                Ok(_) => println!("{case} (c={condition}): accepted"),
                Err(error) => println!("{case} (c={condition}): rejected: {error}"),
            }
            // Core does not lower the nested else tail when c is true.
            let accepted = accepted || case == "d" && condition;
            assert_eq!(result.is_ok(), accepted, "case {case}, c={condition}");
        }
    }
}

#[test]
fn let_rhs_coalesce_errors_keep_the_authored_line() {
    let closure_error = parse(
        "let source = mock.test.Thing {}\nlet a = source.value\nlet x = a ?? join(\",\")",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a closure cannot be a coalesce default value");
    let ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line, .. }) = closure_error else {
        panic!("expected an invalid-expression error, got: {closure_error}");
    };
    assert_eq!(line, 3);

    let resource_error = parse(
        "let first = 1\nlet second = 2\nlet b = mock.test.Thing {} ?? 1",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a resource declaration cannot be coalesced as a value");
    let ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line, message }) = resource_error
    else {
        panic!("expected an invalid-expression error, got: {resource_error}");
    };
    assert_eq!(line, 3);
    assert!(message.contains("not a value"), "{message}");

    let upstream_error = parse(
        "let first = 1\nlet u = upstream_state { source = \"../x\" } ?? {}",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("an upstream-state declaration cannot be coalesced as a value");
    let ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line, message }) = upstream_error
    else {
        panic!("expected an invalid-expression error, got: {upstream_error}");
    };
    assert_eq!(line, 2);
    assert!(message.contains("not a value"), "{message}");
}

#[test]
fn integer_arithmetic_in_a_for_body_resolves_after_its_deferred_iterable() {
    let parsed = cross_deferred_for_resolution_seam(
        parse(
            r#"
            let source = mock.test.Source {}
            let children = for (_, item) in source.items {
                mock.test.Target { count = item + 1 }
            }
            "#,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred iterable fixture parses"),
    );
    let template_count = parsed.deferred_for_expressions()[0]
        .template_resource()
        .attributes()
        .get("count")
        .expect("template count");
    assert!(matches!(
        template_count,
        GenericValue::Deferred(GenericDeferredValue::IntegerArithmetic(_))
    ));
    let mut parsed = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred arithmetic fixture crosses the placeholder boundary");

    let mut bindings = ResolvedBindings::default();
    bindings.set(
        "source",
        HashMap::from([(
            "items".to_string(),
            ExpandedValue::Concrete(ExpandedConcreteValue::List(vec![ExpandedValue::Concrete(
                ExpandedConcreteValue::Int(41),
            )])),
        )]),
        crate::binding_index::BindingValueSource::Local,
    );
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(&bindings.project_iterable_bindings(), session)
        },
    )
    .expect("deferred loop expands");
    crate::assert_differ_eq!(
        parsed
            .resources
            .iter()
            .find(|resource| {
                resource
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.as_str() == "children[0]")
            })
            .and_then(|resource| resource.get_attr("count")),
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::Int(42))),
    );
}

#[test]
fn deferred_for_projection_evaluates_nested_env_from_the_caller_snapshot() {
    for names in [["alpha", "beta"], ["gamma", "delta"]] {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::new([(
            "CARINA_DEFERRED_LIST".to_string(),
            names.join(",").into(),
        )]));
        let schemas = crate::schema::SchemaRegistry::new();
        let parsed = parse(
            r#"
            let upstream = upstream_state { source = "../upstream" }
            let source = mock.test.Source {
                list = split(",", env(upstream.variable))
            }
            let children = for item in source.list {
                mock.test.Target { name = item }
            }
            "#,
            &context,
        )
        .expect("the environment lookup stays deferred until upstream is loaded");
        crate::validation::deferred_types::with_session_for_test(&context, |session| {
            let mut expanded = crate::module_resolver::resolve_modules_with_providerless_config(
                crate::config_loader::RootDirectoryParse::from_parsed_for_test(parsed),
                &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                session,
                &schemas,
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("fixture crosses module resolution")
            .into_expanded(&schemas, &context)
            .expect("fixture crosses the placeholder boundary");
            assert_eq!(expanded.deferred_for_expressions().len(), 1);
            let source = expanded
                .resources
                .iter()
                .find(|resource| {
                    resource
                        .binding
                        .as_ref()
                        .is_some_and(|name| name.as_str() == "source")
                })
                .expect("source resource");
            let mut bindings = ResolvedBindings::default();
            bindings.set(
                "source",
                HashMap::from([("list".to_string(), source.get_attr("list").unwrap().clone())]),
                crate::binding_index::BindingValueSource::Local,
            );
            bindings.set(
                "upstream",
                HashMap::from([(
                    "variable".to_string(),
                    ExpandedValue::Concrete(ExpandedConcreteValue::String(
                        "CARINA_DEFERRED_LIST".into(),
                    )),
                )]),
                crate::binding_index::BindingValueSource::Upstream,
            );
            expanded
                .expand_deferred_for_expressions(&bindings.project_iterable_bindings(), session)
                .expect("projection evaluates nested builtins with the caller's snapshot");
            assert!(expanded.deferred_for_expressions().is_empty());
            for name in &names {
                let binding = format!("children.{name}");
                let child = expanded
                    .resources
                    .iter()
                    .find(|resource| {
                        resource
                            .binding
                            .as_ref()
                            .is_some_and(|name| name.as_str() == binding)
                    })
                    .expect("expanded child");
                crate::assert_differ_eq!(
                    child.get_attr("name"),
                    Some(&ExpandedValue::Concrete(ExpandedConcreteValue::String(
                        (*name).into()
                    ))),
                );
            }
        });
    }
}

#[test]
fn loop_directive_projection_evaluates_env_from_the_caller_snapshot() {
    let context = ProviderContext::new(crate::EnvironmentSnapshot::new([(
        "DIRECTIVE_VARIABLE".to_string(),
        "captured".into(),
    )]));
    let expression = GenericValue::Deferred(GenericDeferredValue::FunctionCall {
        name: crate::builtins::BuiltinFunction::env,
        args: vec![
            GenericValue::Deferred(GenericDeferredValue::Placeholder(LoopSlot::Value))
                .try_into()
                .unwrap(),
        ],
        source_line: 1.into(),
    });
    let item = ExpandedValue::Concrete(ExpandedConcreteValue::String("DIRECTIVE_VARIABLE".into()));
    crate::validation::deferred_types::with_session_for_test(&context, |session| {
        for evaluation in [
            crate::resolver::RuntimeContext::Projection(&context),
            crate::resolver::RuntimeContext::Session(session),
        ] {
            let resolved = resolve_loop_directive_value(
                expression.clone(),
                None,
                None,
                &item,
                crate::resource::AccessMissPolicy::Error,
                evaluation,
            )
            .expect("both preview and expansion use the caller's snapshot");
            crate::assert_differ_eq!(
                resolved,
                ExpandedValue::Concrete(ExpandedConcreteValue::String("captured".into())),
            );
        }
    });
}

fn cross_deferred_for_resolution_seam<E>(parsed: File<E>) -> ModuleResolvedFile<E::Absolute>
where
    E: ResolveExportBindingPhase<ParserPlaceholder>,
{
    crate::validation::deferred_types::with_session_for_test(
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            crate::module_resolver::resolve_modules_with_providerless_config(
                crate::config_loader::RootDirectoryParse::from_parsed_for_test(parsed),
                &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                session,
                &crate::schema::SchemaRegistry::new(),
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("deferred fixture crosses the module-resolution seam")
        },
    )
}

fn known(type_expr: TypeExpr) -> TypeExpr {
    type_expr
}

fn known_opt(type_expr: TypeExpr) -> Option<TypeExpr> {
    Some(known(type_expr))
}

fn expect_known(static_type: &TypeExpr) -> &TypeExpr {
    static_type
}

fn expanded_value(value: &Value) -> ExpandedValue {
    value
        .clone()
        .resolve_root(&RootScope::new())
        .into_expanded()
        .expect("test value must contain no parser placeholder")
}

fn empty_interpolation_placeholder() -> Value {
    Value::Deferred(DeferredValue::Placeholder(
        ParserPlaceholder::EmptyInterpolation {
            source: DiagnosticSourceSpan::authored("test.crn".into(), 1, 1, 1, 4),
        },
    ))
}

#[test]
fn file_into_expanded_collects_every_leftover_with_locations() {
    let source = r#"
        let greeting = "${}"

        let item = mock.test.resource {
            name = "${}"
        }

        exports {
            broken: String = "${}"
        }
    "#;
    let parsed = parse(
        source,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("fixture must parse");

    let error = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("every parser placeholder must be rejected at the expansion boundary");
    let messages = error.to_string();

    for expected in [
        "let `greeting`: empty interpolation `${}` — fill in the expression or remove it",
        "attribute `name`: empty interpolation `${}` — fill in the expression or remove it",
        "exports `broken`: empty interpolation `${}` — fill in the expression or remove it",
    ] {
        assert!(
            messages.contains(expected),
            "missing {expected:?} from collected leftovers:\n{messages}",
        );
    }
    assert_eq!(
        messages.matches("empty interpolation `${}`").count(),
        3,
        "each leftover must be reported exactly once:\n{messages}",
    );
}

#[test]
fn file_into_expanded_collects_multiple_leftovers_inside_one_value() {
    let empty = empty_interpolation_placeholder;
    let mut file = ParsedFile::default();
    file.variables.insert(
        "greeting".to_string(),
        crate::resource::PublicValue::admit(Value::Concrete(ConcreteValue::List(vec![
            empty(),
            empty(),
        ])))
        .unwrap(),
    );

    let rendered = file
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("both nested placeholders must be rejected")
        .to_string();

    assert_eq!(
        rendered
            .matches("let `greeting`: empty interpolation `${}`")
            .count(),
        2,
        "every placeholder occurrence must survive collection:\n{rendered}",
    );
}

#[test]
fn file_into_expanded_locates_leftovers_in_every_value_bearing_field() {
    let empty = empty_interpolation_placeholder;
    let mut file = ParsedFile::default();

    file.providers.push(ProviderConfig {
        name: "mock".to_string(),
        attributes: (IndexMap::<String, _>::from([("region".to_string(), empty())]))
            .try_into()
            .unwrap(),
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    });
    file.backend = Some(BackendConfig {
        backend_type: "local".to_string(),
        attributes: (HashMap::<String, _>::from([("path".to_string(), empty())]))
            .into_iter()
            .collect::<indexmap::IndexMap<_, _>>()
            .try_into()
            .unwrap(),
        attribute_spans: Default::default(),
    });
    file.variables.insert(
        "greeting".to_string(),
        crate::resource::PublicValue::admit(empty()).unwrap(),
    );

    let mut resource = GenericResource::<
        ModuleSource,
        ParserPlaceholder,
        RelativeBindingName,
    >::pending_with_provider(
        "mock",
        "test.resource",
        None,
    );
    resource.attributes.insert("name".to_string(), empty());
    file.resources.push(resource);

    file.module_calls.push(ModuleCall::test(
        "example_module",
        Some("component".to_string()),
        indexmap::IndexMap::from([(
            "input".to_string(),
            ModuleArgument::new(crate::resource::PublicValue::admit(empty()).unwrap()),
        )]),
    ));
    file.arguments.push(ArgumentParameter {
        name: "input".to_string(),
        static_type: TypeExpr::String,
        default: Some(crate::resource::PublicValue::admit(empty()).unwrap()),
        description: None,
        validations: vec![ValidationBlock::dummy(
            ValidateExpr::BoundArgument {
                argument: "input".to_string(),
                operand: "input".to_string(),
                value: empty(),
            },
            None,
        )],
    });
    file.attribute_params.push(AttributeParameter::dummy(
        "output".to_string(),
        Some(TypeExpr::String),
        Some(crate::resource::PublicValue::admit(empty()).unwrap()),
    ));
    file.export_params.push(ParsedExportParam::dummy(
        "published".to_string(),
        Some(TypeExpr::String),
        Some(empty()),
    ));
    file.state_blocks.push(StateBlock::Import {
        to: StateBlockAddress::new("mock", "test.resource", "existing"),
        to_span: None,
        id: empty(),
    });
    file.wait_bindings.push(WaitBinding {
        binding: "ready".into(),
        target: "resource".into(),
        until_raw: "resource.status == \"ready\"".to_string(),
        until_predicate: UntilPredicateAst {
            root: "resource".into(),
            attribute_segments: vec!["status".to_string()],
            rhs: serde_json::from_value(serde_json::json!({"String": "'ready'"})).unwrap(),
        },
        timeout_secs: None,
        depends_on: Default::default(),
        line: 1,
        declaration: Default::default(),
    });
    file.requires.push(RequireBlock::dummy(
        ValidateExpr::BoundArgument {
            argument: "input".to_string(),
            operand: "input".to_string(),
            value: empty(),
        },
        "input is required".to_string(),
    ));

    let mut template_resource =
        GenericResource::<ModuleSource, ParserPlaceholder, RelativeBindingName>::pending(
            "mock.test.resource",
        );
    template_resource
        .attributes
        .insert("name".to_string(), empty());
    let target = DeferredForTarget::bound(crate::resource::RelativeBindingName::new("items"))
        .expect("fixture binding is valid");
    let body = DeferredForBody::resource(template_resource);
    file.parsed_deferred_for_expressions_mut()
        .push(ParsedDeferredForExpression::new(
            (
                Some("loops.crn".to_string()),
                1,
                SourceSpan::dummy(),
                crate::parser::AuthoredExpressionText::test_for_header(
                    "let rows = for item in pending.items { mock.test.resource {} }",
                ),
            ),
            target,
            empty(),
            ParsedDeferredForIterableState::Deferred,
            ForBinding::Simple("item".to_string()),
            body,
        ));

    let rendered = file
        .validate_expansion_boundary(ParserPlaceholderBoundary::ExpandedFile)
        .expect_err("the fixture intentionally leaves placeholders in every field")
        .to_string();

    for expected in [
        "provider `mock` attribute `region`:",
        "backend `local` attribute `path`:",
        "let `greeting`:",
        "attribute `name`:",
        "module call `component` argument `input`:",
        "arguments `input` default:",
        "arguments `input` validation:",
        "attributes `output` default:",
        "exports `published`:",
        "import `mock.test.resource.existing` id:",
        "require `1`:",
        "deferred `for item in pending.items` iterable:",
        "deferred `for item in pending.items` attribute `name`:",
    ] {
        assert!(
            rendered.contains(expected),
            "missing context {expected:?} from:\n{rendered}",
        );
    }
    assert_eq!(rendered.matches("empty interpolation `${}`").count(), 13);
}

#[test]
fn module_argument_in_variable_is_allowed_only_at_module_definition_boundary() {
    let mut file = ParsedFile::default();
    file.variables.insert(
        "derived".to_string(),
        crate::resource::PublicValue::admit(Value::Deferred(DeferredValue::Placeholder(
            ParserPlaceholder::ModuleArgument {
                name: "environment".to_string(),
                diagnostic: Default::default(),
            },
        )))
        .unwrap(),
    );

    file.validate_expansion_boundary(ParserPlaceholderBoundary::ModuleDefinition)
        .expect("a module local is inlined into consumers before argument substitution");
    let error = file
        .validate_expansion_boundary(ParserPlaceholderBoundary::ExpandedFile)
        .expect_err("no module argument may remain after module expansion")
        .to_string();
    assert!(
        error.contains("let `derived`: unresolved module argument: environment"),
        "the expanded-file boundary must retain the variable context: {error}",
    );
}

#[test]
fn expansion_boundary_checks_canonical_deferred_template_resource_attributes() {
    let mut template_resource =
        GenericResource::<ModuleSource, ParserPlaceholder, RelativeBindingName>::pending(
            "mock.test.resource",
        );
    template_resource
        .attributes
        .insert("name".to_string(), empty_interpolation_placeholder());
    let mut file = ParsedFile::default();
    let target = DeferredForTarget::bound(crate::resource::RelativeBindingName::new("items"))
        .expect("fixture binding is valid");
    let body = DeferredForBody::resource(template_resource);
    file.parsed_deferred_for_expressions_mut()
        .push(ParsedDeferredForExpression::new(
            (
                Some("loops.crn".to_string()),
                1,
                SourceSpan::dummy(),
                crate::parser::AuthoredExpressionText::test_for_header(
                    "let rows = for item in pending.items { mock.test.resource {} }",
                ),
            ),
            target,
            Value::Deferred(DeferredValue::BindingRef {
                binding: "pending.items".into(),
            }),
            ParsedDeferredForIterableState::Deferred,
            ForBinding::Simple("item".to_string()),
            body,
        ));

    let rendered = file
        .validate_expansion_boundary(ParserPlaceholderBoundary::ExpandedFile)
        .expect_err("the canonical template resource must be checked")
        .to_string();

    assert_eq!(rendered.matches("empty interpolation `${}`").count(), 1);
    assert!(
        rendered.contains("deferred `for item in pending.items` attribute `name`:"),
        "the canonical template attribute must retain its semantic location: {rendered}",
    );
}

#[test]
fn parse_and_resolve_returns_value_only_no_closure() {
    // Issue #2230 acceptance criterion 3: `parse_and_resolve` must
    // never expose a closure to its caller. Type-system enforcement
    // makes the literal claim trivially true (`Value::Closure` does
    // not exist), so this test doubles as a smoke check that
    // legitimate partial-application expressions (data-last pipes
    // + builtin chaining) still parse and produce a `Value` tree
    // that no consumer needs to inspect for a closure case.
    let input = r#"
        let xs = ["a", "b", "c"]
        let joined = xs |> join("-")
    "#;
    let parsed = parse_and_resolve(input).expect("parse_and_resolve should succeed");
    let joined = parsed
        .variables
        .get("joined")
        .map(|value| value.as_value())
        .expect("joined binding present");
    // No `Closure` arm exists on `Value`, so the only way this
    // could fail is if the call survived as a `FunctionCall` —
    // also a valid `Value`, never a closure. The point of the
    // test is that the type contract holds: whatever shape this
    // is, downstream code does not have to consider closures.
    match joined {
        Value::Concrete(ConcreteValue::String(_))
        | Value::Deferred(DeferredValue::FunctionCall { .. }) => {}
        other => panic!("unexpected variant for `joined`: {other:?}"),
    }
}

#[test]
fn unfinished_closure_in_let_binding_is_dropped() {
    // Issue #2230 acceptance criterion 2: a `let` binding holding
    // an unfinished partial application must not surface a closure
    // to the caller. The evaluator-internal `EvalValue::Closure`
    // is dropped at the lowering boundary; the binding name simply
    // does not appear in `ParsedFile.variables`.
    let input = r#"let f = join("-")"#;
    let parsed = parse_and_resolve(input).expect("partial application in let binding should parse");
    assert!(
        parsed
            .variables
            .get("f")
            .map(|value| value.as_value())
            .is_none(),
        "closure binding must not survive into ParsedFile.variables"
    );
}

#[test]
fn iter_all_resources_yields_direct_then_deferred() {
    let src = r#"
        provider test {
            source = 'x/y'
            version = '0.1'
            region = 'ap-northeast-1'
        }
        test.r.res {
            name = "direct"
        }
        for _, id in orgs.accounts {
            test.r.res {
                name = id
            }
        }
    "#;
    let parsed = cross_deferred_for_resolution_seam(
        parse(
            src,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap(),
    )
    .into_expanded(
        &crate::schema::SchemaRegistry::new(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("resource iterator fixture contains no parser placeholders");

    let items: Vec<_> = parsed.iter_all_resources().collect();
    assert_eq!(items.len(), 2, "expected one direct + one deferred");

    // The direct managed resource comes first.
    let ResourceRef::Resource(resource) = items[0] else {
        panic!("expected a direct managed resource, got {:?}", items[0]);
    };
    assert!(matches!(items[0].context(), ResourceContext::Direct));
    crate::assert_differ_eq!(
        resource.attributes.get("name"),
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::String(
            "direct".into()
        )))
    );

    // The for-expression template body comes last as a Deferred arm.
    let ResourceRef::Deferred { resource, deferred } = items[1] else {
        panic!("expected a resolved deferred resource, got {:?}", items[1]);
    };
    assert_eq!(resource.id(), deferred.template_resource_id());
    assert!(matches!(items[1].context(), ResourceContext::Deferred(_)));
}

#[test]
fn resolved_resource_iterator_is_phase_exhaustive() {
    let resolved = cross_deferred_for_resolution_seam(ParsedFile::default());

    let kinds = resolved
        .iter_all_resources()
        .map(|resource| match resource {
            ResourceRef::Resource(resource) => resource.id.resource_type.as_str(),
            ResourceRef::LiveComposition(composition) => composition.id.resource_type.as_str(),
            ResourceRef::DataSource(data_source) => data_source.id.resource_type.as_str(),
            ResourceRef::Deferred { resource, deferred } => {
                assert_eq!(
                    resource.id().resource_type,
                    deferred.template_resource_id().resource_type
                );
                resource.id().resource_type.as_str()
            }
        })
        .collect::<Vec<_>>();

    assert!(kinds.is_empty());
}

/// carina#3181: `iter_all_resources` yields each resource exactly once
/// with the correct typed arm — a managed resource as `Managed`, a
/// `read` resource as `DataSource` — chaining the typed slices.
#[test]
fn iter_all_resources_classifies_managed_and_data_source_arms() {
    let src = r#"
        provider aws {
            region = aws.Region.ap_northeast_1
        }
        let bucket = aws.s3.Bucket {
            bucket = "my-bucket"
        }
        let _ = read aws.sts.caller_identity {}
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    let items: Vec<_> = parsed.iter_all_resources().collect();
    // Exactly one managed + one data source — the `read` resource must
    // NOT also appear as a `Managed` arm.
    assert_eq!(items.len(), 2, "expected one managed + one data source");

    let managed: Vec<_> = items
        .iter()
        .filter(|r| matches!(r, ResourceRef::Resource(_)))
        .collect();
    let data_sources: Vec<_> = items
        .iter()
        .filter(|r| matches!(r, ResourceRef::DataSource(_)))
        .collect();
    assert_eq!(managed.len(), 1);
    assert_eq!(data_sources.len(), 1);
    assert_eq!(managed[0].id().resource_type, "s3.Bucket");
    assert_eq!(data_sources[0].id().resource_type, "sts.caller_identity");
}

/// carina#3181: the parser routes managed resources and `read` data
/// sources into separate typed slices on [`ParsedFile`].
#[test]
fn parser_routes_managed_and_data_sources_to_typed_slices() {
    let src = r#"
        provider aws {
            region = aws.Region.ap_northeast_1
        }
        let bucket = aws.s3.Bucket {
            bucket = "my-bucket"
        }
        let _ = read aws.sts.caller_identity {}
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // `resources` is managed-only, `data_sources` holds the read.
    assert_eq!(parsed.resources.len(), 1); // allow: direct — fixture test inspection
    assert_eq!(parsed.data_sources.len(), 1);
    assert_eq!(parsed.resources[0].id.resource_type, "s3.Bucket"); // allow: direct — fixture test inspection
    assert_eq!(
        parsed.data_sources[0].id.resource_type,
        "sts.caller_identity"
    );
}

#[test]
fn parse_provider_block() {
    let input = r#"
        provider aws {
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.providers.len(), 1);
    assert_eq!(result.providers[0].name, "aws");
}

#[test]
fn parse_resource_with_namespaced_type() {
    let input = r#"
        let my_bucket = aws.s3_bucket {
            name = "my-bucket"
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);

    let resource = &result.resources[0];
    assert_eq!(resource.id.resource_type, "s3_bucket");
    assert_eq!(
        resource.id.identity_str().expect("resolved identity"),
        "my_bucket"
    ); // binding name becomes the resource ID
    crate::assert_differ_eq!(
        resource.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("my-bucket".into())))
    );
    crate::assert_differ_eq!(
        resource.get_attr("region"),
        Some(&Value::Concrete(ConcreteValue::enum_identifier(
            "aws.Region.ap_northeast_1".to_string()
        )))
    );
}

#[test]
fn parse_resource_attributes_contain_no_host_metadata() {
    let input = r#"
        let named = aws.s3_bucket {
            name = "named"
        }

        aws.s3_bucket {
            name = "anonymous"
        }

        let existing = read aws.s3_bucket {
            name = "existing"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    for resource in &result.resources {
        assert!(
            resource.attributes.keys().all(|key| !key.starts_with('_')),
            "managed resource attributes must be purely user-authored: {:?}",
            resource.attributes
        );
    }
    for data_source in &result.data_sources {
        assert!(
            data_source
                .attributes
                .keys()
                .all(|key| !key.starts_with('_')),
            "data-source attributes must be purely user-authored: {:?}",
            data_source.attributes
        );
    }
}

#[test]
fn parse_rejects_reserved_top_level_resource_attribute_names() {
    let inputs = [
        r#"let named = aws.s3_bucket { "_x" = 1 }"#,
        r#"aws.s3_bucket { "_x" = 1 }"#,
        r#"let existing = read aws.s3_bucket { "_x" = 1 }"#,
    ];

    for input in inputs {
        let error = parse(
            input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("reserved top-level resource attribute must be rejected");
        let expected_start_column = input.find("\"_x\"").unwrap() + 1;
        match &error {
            ParseError::Leaf(ParseErrorLeaf::ReservedResourceAttribute {
                attribute,
                line,
                column,
                end_line,
                end_column,
            }) => {
                assert_eq!(attribute, "_x");
                assert_eq!(*line, 1);
                assert_eq!(*column, expected_start_column);
                assert_eq!(*end_line, 1);
                assert_eq!(*end_column, expected_start_column + "\"_x\"".len());
            }
            other => panic!("unexpected parser error: {other:?}"),
        }
        assert_eq!(
            error.to_string(),
            format!(
                "Reserved attribute name '_x' at line 1, column {expected_start_column}: names starting with '_' are reserved for Carina"
            )
        );
    }
}

#[test]
fn parse_allows_underscore_prefixed_map_entries_inside_resource_attributes() {
    let input = r#"
        let bucket = aws.s3_bucket {
            tags = {
                "_x" = "y"
            }
            settings {
                "_nested" = "z"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let Some(Value::Concrete(ConcreteValue::Map(tags))) = result.resources[0].get_attr("tags")
    else {
        panic!("tags must parse as a concrete map");
    };
    crate::assert_differ_eq!(
        tags.get("_x"),
        Some(&Value::Concrete(ConcreteValue::String("y".into())))
    );
    let Some(Value::Concrete(ConcreteValue::List(settings))) =
        result.resources[0].get_attr("settings")
    else {
        panic!("settings must parse as a nested block list");
    };
    let Value::Concrete(ConcreteValue::Map(settings)) = &settings[0] else {
        panic!("settings block must contain a concrete map");
    };
    crate::assert_differ_eq!(
        settings.get("_nested"),
        Some(&Value::Concrete(ConcreteValue::String("z".into())))
    );
}

#[test]
fn parse_multiple_resources() {
    let input = r#"
        let logs = aws.s3_bucket {
            name = "app-logs"
        }

        let data = aws.s3_bucket {
            name = "app-data"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 2);
    assert_eq!(
        result.resources[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        "logs"
    ); // binding name becomes the resource ID
    assert_eq!(
        result.resources[1]
            .id
            .identity_str()
            .expect("resolved identity"),
        "data"
    );
}

#[test]
fn parse_variable_and_resource() {
    let input = r#"
        let default_region = aws.Region.ap_northeast_1

        let my_bucket = aws.s3_bucket {
            name = "my-bucket"
            region = default_region
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("region"),
        Some(&Value::Concrete(ConcreteValue::enum_identifier(
            "aws.Region.ap_northeast_1".to_string()
        )))
    );
}

#[test]
fn parse_full_example() {
    let input = r#"
        # Provider configuration
        provider aws {
            region = aws.Region.ap_northeast_1
        }

        # Variables
        let versioning = true
        let retention_days = 90

        # Resources
        let app_logs = aws.s3_bucket {
            name = "my-app-logs"
            versioning = versioning
            expiration_days = retention_days
        }

        let app_data = aws.s3_bucket {
            name = "my-app-data"
            versioning = versioning
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.providers.len(), 1);
    assert_eq!(result.resources.len(), 2);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("versioning"),
        Some(&Value::Concrete(ConcreteValue::Bool(true)))
    );
    crate::assert_differ_eq!(
        result.resources[0].get_attr("expiration_days"),
        Some(&Value::Concrete(ConcreteValue::Int(90)))
    );
}

#[test]
fn function_call_is_parsed() {
    let input = r#"
        let my_bucket = aws.s3_bucket {
            name = env("SOME_VAR")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::env,
            args: vec![
                Value::Concrete(ConcreteValue::String("SOME_VAR".into()))
                    .try_into()
                    .unwrap()
            ],
            source_line: (0).into(),
        }))
    );
}

#[test]
fn parse_gcp_resource() {
    let input = r#"
        let my_bucket = gcp.storage.bucket {
            name = "my-gcp-bucket"
            location = gcp.Location.asia_northeast1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    assert_eq!(result.resources[0].id.resource_type, "storage.bucket");
    assert_eq!(result.resources[0].id.provider, "gcp");
    // _provider attribute should NOT be set (provider identity is in ResourceId)
    assert!(!result.resources[0].attributes.contains_key("_provider"));
}

#[test]
fn parse_anonymous_resource() {
    let input = r#"
        aws.s3_bucket {
            name = "my-anonymous-bucket"
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);

    let resource = &result.resources[0];
    assert_eq!(resource.id.resource_type, "s3_bucket");
    assert_eq!(resource.id.identity_str(), None); // anonymous identity is computed later
}

#[test]
fn parse_mixed_resources() {
    let input = r#"
        # Anonymous resource
        aws.s3_bucket {
            name = "anonymous-bucket"
        }

        # Named resource
        let named = aws.s3_bucket {
            name = "named-bucket"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 2);
    assert_eq!(result.resources[0].id.identity_str(), None); // anonymous identity is computed later
    assert_eq!(
        result.resources[1]
            .id
            .identity_str()
            .expect("resolved identity"),
        "named"
    ); // binding name becomes the resource ID
}

#[test]
fn parse_anonymous_resource_without_name_succeeds() {
    let input = r#"
        aws.s3_bucket {
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.resources[0].id.identity_str(), None); // identity is computed later
}

#[test]
fn parse_resource_reference() {
    let input = r#"
        let bucket = aws.s3_bucket {
            name = "my-bucket"
            region = aws.Region.ap_northeast_1
        }

        let policy = aws.s3_bucket_policy {
            name = "my-policy"
            bucket = bucket.name
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 2);

    // Before resolution, the attribute should be a ResourceRef
    let policy = &result.resources[1];
    crate::assert_differ_eq!(
        policy.get_attr("bucket"),
        Some(&Value::resource_ref(
            "bucket".to_string(),
            "name".to_string(),
            vec![]
        ))
    );
}

#[test]
fn parse_and_resolve_resource_reference() {
    let input = r#"
        let bucket = aws.s3_bucket {
            name = "my-bucket"
            region = aws.Region.ap_northeast_1
        }

        let policy = aws.s3_bucket_policy {
            name = "my-policy"
            bucket = bucket.name
            bucket_region = bucket.region
        }
    "#;

    let result = parse_and_resolve(input).unwrap();
    assert_eq!(result.resources.len(), 2);

    // After resolution, the attribute should be the actual value
    let policy = &result.resources[1];
    crate::assert_differ_eq!(
        policy.get_attr("bucket"),
        Some(&Value::Concrete(ConcreteValue::String("my-bucket".into())))
    );
    crate::assert_differ_eq!(
        policy.get_attr("bucket_region"),
        Some(&Value::Concrete(ConcreteValue::enum_identifier(
            "aws.Region.ap_northeast_1".to_string()
        )))
    );
}

#[test]
fn parse_undefined_two_part_identifier_becomes_resource_ref() {
    // A 2-part dotted identifier whose head is not a known binding in
    // this file lowers to `Value::Deferred(DeferredValue::ResourceRef)`, not a literal string.
    // Two reasons:
    //   - the head may legitimately live in a sibling `.crn` (the
    //     directory-scoped, multi-file shape), and
    //   - the post-merge `check_identifier_scope` walk produces a
    //     proper "Undefined identifier" diagnostic with did-you-mean
    //     suggestions when the binding really is undeclared.
    // Issues #2435 (subscript form) and #2447 (dot-notation form).
    let input = r#"
        let policy = aws.s3_bucket_policy {
            name = "my-policy"
            bucket = nonexistent.name
        }
    "#;

    let result = parse_and_resolve(input);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    match parsed.resources[0].get_attr("bucket") {
        Some(Value::Deferred(DeferredValue::ResourceRef { path })) => {
            assert_eq!(path.binding(), "nonexistent");
            assert_eq!(path.attribute(), "name");
            assert!(path.leading_field_path().is_empty());
            assert!(path.trailing_subscripts().is_empty());
        }
        other => panic!("expected ResourceRef, got {other:?}"),
    }

    // Pin that the post-merge scope walk surfaces a clear undefined
    // diagnostic for the lowered ref — without this, the silent
    // ResourceRef shape would land in the resolver as an unresolvable
    // dangling reference instead of the user-friendly error the
    // previous "literal string" fallback produced indirectly.
    let scope_errors = crate::parser::check_identifier_scope(&parsed);
    assert!(
        scope_errors
            .iter()
            .any(|e| e.to_string().contains("nonexistent")),
        "expected check_identifier_scope to flag `nonexistent`, got: {scope_errors:?}"
    );
}

#[test]
fn parse_bare_identifier_becomes_enum_identifier() {
    // Phase 3 of carina#2986: a bare identifier that is not a known
    // variable or binding lowers to `ConcreteValue::EnumIdentifier`, the
    // strict short-form variant. The validator performs schema-aware
    // namespace expansion against the enclosing `Enum`; this is the
    // mechanism that turns `dedicated` into
    // `awscc.ec2.Vpc.InstanceTenancy.dedicated` at validation time without
    // requiring schema context in the parser.
    let input = r#"
        let vpc = awscc.ec2.Vpc {
            instance_tenancy = dedicated
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("instance_tenancy"),
        Some(&Value::Concrete(ConcreteValue::enum_identifier(
            "dedicated".to_string()
        )))
    );
}

#[test]
fn resource_reference_preserves_namespaced_id() {
    // Ensure that aws.Region.ap_northeast_1 is NOT treated as a resource reference
    let input = r#"
        let bucket = aws.s3_bucket {
            name = "my-bucket"
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("region"),
        Some(&Value::Concrete(ConcreteValue::enum_identifier(
            "aws.Region.ap_northeast_1".to_string()
        )))
    );
}

#[test]
fn fully_qualified_shape_keeps_bound_value_head_semantics_in_every_value_position() {
    let parsed = parse(
        r#"
            let cfg = {
                envs = {
                    Prod = {
                        cidr = "10.0.0.0/16"
                    }
                }
            }
            let direct = cfg.envs.Prod.cidr
            let interpolated = "${cfg.envs.Prod.cidr}"
            let called = upper(cfg.envs.Prod.cidr)
            exports {
                exported: String = cfg.envs.Prod.cidr
            }
            mock.test.Consumer {
                name = cfg.envs.Prod.cidr
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a PascalCase path segment must not override a bound value head");

    let expected = Value::Concrete(ConcreteValue::String("10.0.0.0/16".into()));
    crate::assert_differ_eq!(
        parsed.variables.get("direct").map(|value| value.as_value()),
        Some(&expected)
    );
    crate::assert_differ_eq!(
        parsed
            .variables
            .get("interpolated")
            .map(|value| value.as_value()),
        Some(&expected)
    );
    assert!(matches!(
        parsed.variables.get("called").map(|value| value.as_value()),
        Some(Value::Deferred(DeferredValue::FunctionCall { args, .. }))
            if args.len() == 1 && crate::resource::DifferEq::differ_eq(&(args[0].walker_value()), &(&expected))
    ));
    crate::assert_differ_eq!(
        parsed
            .export_params
            .iter()
            .find(|export| export.name == "exported")
            .and_then(|export| export.value.as_ref())
            .and_then(BoundaryExpression::value),
        Some(&expected),
    );
    crate::assert_differ_eq!(parsed.resources[0].get_attr("name"), Some(&expected),);
}

#[test]
fn fully_qualified_shape_keeps_bound_structural_head_semantics_in_every_value_position() {
    for declaration in [
        r#"let network = mock.test.Network { name = "main" }"#,
        r#"let network = upstream_state { source = "../network" }"#,
    ] {
        let parsed = parse(
            &format!(
                r#"
                    {declaration}
                    let direct = network.vpcs.Main.id
                    let interpolated = "${{network.vpcs.Main.id}}"
                    let called = upper(network.vpcs.Main.id)
                    exports {{
                        exported: String = network.vpcs.Main.id
                    }}
                    mock.test.Consumer {{
                        name = network.vpcs.Main.id
                    }}
                "#,
            ),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("a PascalCase path segment must not override a structural binding head");

        let expected = Value::resource_ref(
            "network".to_string(),
            "vpcs".to_string(),
            vec!["Main".to_string(), "id".to_string()],
        );
        crate::assert_differ_eq!(
            parsed.variables.get("direct").map(|value| value.as_value()),
            Some(&expected)
        );
        crate::assert_differ_eq!(
            parsed
                .variables
                .get("interpolated")
                .map(|value| value.as_value()),
            Some(&Value::Deferred(DeferredValue::Interpolation(vec![
                InterpolationPart::Expr(expected.clone()),
            ]))),
        );
        assert!(matches!(
            parsed.variables.get("called").map(|value| value.as_value()),
            Some(Value::Deferred(DeferredValue::FunctionCall { args, .. }))
                if args.len() == 1 && crate::resource::DifferEq::differ_eq(&(args[0].walker_value()), &(&expected))
        ));
        crate::assert_differ_eq!(
            parsed
                .export_params
                .iter()
                .find(|export| export.name == "exported")
                .and_then(|export| export.value.as_ref())
                .and_then(BoundaryExpression::value),
            Some(&expected),
        );
        crate::assert_differ_eq!(
            parsed
                .resources
                .iter()
                .find(|resource| resource.id.resource_type == "test.Consumer")
                .and_then(|resource| resource.get_attr("name")),
            Some(&expected),
        );
    }
}

#[test]
fn namespaced_id_with_digit_segment() {
    // Enum values containing dots (e.g., "ipsec.1") should be parsed
    // as part of a namespaced_id when written as an identifier
    let input = r#"
        let gw = awscc.ec2.vpn_gateway {
            type = awscc.ec2.vpn_gateway.Type.ipsec.1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("type"),
        Some(&Value::Concrete(ConcreteValue::enum_identifier(
            "awscc.ec2.vpn_gateway.Type.ipsec.1".to_string()
        )))
    );
}

#[test]
fn namespaced_id_with_numeric_tail() {
    // Digit-led tails with underscores (e.g. `2012_10_17`) parse as the
    // trailing segment of a namespaced enum value — the shape needed for
    // IAM policy version identifiers (`aws.iam.PolicyDocument.Version.2012_10_17`,
    // carina#3051). Subsumes the previous `ASCII_DIGIT+`-only rule.
    let input = r#"
        let role = aws.iam.Role {
            assume_role_policy_document = {
                version = aws.iam.PolicyDocument.Version.2012_10_17
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let policy = result.resources[0]
        .get_attr("assume_role_policy_document")
        .expect("policy doc attr");
    let Value::Concrete(ConcreteValue::Map(map)) = policy else {
        panic!("expected map, got {:?}", policy);
    };
    crate::assert_differ_eq!(
        map.get("version"),
        Some(&Value::Concrete(ConcreteValue::enum_identifier(
            "aws.iam.PolicyDocument.Version.2012_10_17".to_string()
        )))
    );
}

#[test]
fn namespaced_id_numeric_tail_preserves_pure_digits() {
    // The new `numeric_tail` rule must not regress the prior `ASCII_DIGIT+`
    // behavior. Pure-digit tails (e.g. `.1`) still parse and surface as
    // `EnumIdentifier` exactly as before.
    let input = r#"
        let gw = awscc.ec2.vpn_gateway {
            kind = Type.1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("kind"),
        Some(&Value::Concrete(ConcreteValue::enum_identifier(
            "Type.1".to_string()
        )))
    );
}

#[test]
fn parse_nested_blocks_terraform_style() {
    let input = r#"
        let web_sg = aws.security_group {
            name        = "web-sg"
            region      = aws.Region.ap_northeast_1
            vpc         = "my-vpc"
            description = "Web server security group"

            ingress {
                protocol  = "tcp"
                from_port = 80
                to_port   = 80
                cidr      = "0.0.0.0/0"
            }

            ingress {
                protocol  = "tcp"
                from_port = 443
                to_port   = 443
                cidr      = "0.0.0.0/0"
            }

            egress {
                protocol  = "-1"
                from_port = 0
                to_port   = 0
                cidr      = "0.0.0.0/0"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);

    let sg = &result.resources[0];
    assert_eq!(sg.id.resource_type, "security_group");

    // Check ingress is a list with 2 items
    let ingress = sg.get_attr("ingress").unwrap();
    if let Value::Concrete(ConcreteValue::List(items)) = ingress {
        assert_eq!(items.len(), 2);

        // Check first ingress rule
        if let Value::Concrete(ConcreteValue::Map(rule)) = &items[0] {
            crate::assert_differ_eq!(
                rule.get("protocol"),
                Some(&Value::Concrete(ConcreteValue::String("tcp".into())))
            );
            crate::assert_differ_eq!(
                rule.get("from_port"),
                Some(&Value::Concrete(ConcreteValue::Int(80)))
            );
        } else {
            panic!("Expected map for ingress rule");
        }
    } else {
        panic!("Expected list for ingress");
    }

    // Check egress is a list with 1 item
    let egress = sg.get_attr("egress").unwrap();
    if let Value::Concrete(ConcreteValue::List(items)) = egress {
        assert_eq!(items.len(), 1);
    } else {
        panic!("Expected list for egress");
    }
}

#[test]
fn parse_list_syntax() {
    let input = r#"
        let rt = aws.route_table {
            name   = "public-rt"
            region = aws.Region.ap_northeast_1
            vpc    = "my-vpc"
            routes = [
                { destination = "0.0.0.0/0", gateway = "my-igw" },
                { destination = "10.0.0.0/8", gateway = "local" }
            ]
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);

    let rt = &result.resources[0];
    let routes = rt.get_attr("routes").unwrap();
    if let Value::Concrete(ConcreteValue::List(items)) = routes {
        assert_eq!(items.len(), 2);

        if let Value::Concrete(ConcreteValue::Map(route)) = &items[0] {
            crate::assert_differ_eq!(
                route.get("destination"),
                Some(&Value::Concrete(ConcreteValue::String("0.0.0.0/0".into())))
            );
            crate::assert_differ_eq!(
                route.get("gateway"),
                Some(&Value::Concrete(ConcreteValue::String("my-igw".into())))
            );
        } else {
            panic!("Expected map for route");
        }
    } else {
        panic!("Expected list for routes");
    }
}

#[test]
fn parse_directory_module() {
    let input = r#"
        arguments {
            vpc_id: String
            enable_https: Bool = true
        }

        attributes {
            sg_id: String = web_sg.id
        }

        let web_sg = aws.security_group {
            name   = "web-sg"
            vpc_id = vpc_id
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // Check arguments
    assert_eq!(result.arguments.len(), 2);
    assert_eq!(result.arguments[0].name, "vpc_id");
    assert_eq!(result.arguments[0].static_type, known(TypeExpr::String));
    assert!(result.arguments[0].default.is_none());

    assert_eq!(result.arguments[1].name, "enable_https");
    assert_eq!(result.arguments[1].static_type, known(TypeExpr::Bool));
    crate::assert_differ_eq!(
        result.arguments[1]
            .default
            .as_ref()
            .map(|value| value.as_value()),
        Some(Value::Concrete(ConcreteValue::Bool(true))).as_ref()
    );

    // Check attribute params
    assert_eq!(result.attribute_params.len(), 1);
    assert_eq!(result.attribute_params[0].name, "sg_id");
    assert_eq!(
        result.attribute_params[0].static_type,
        known_opt(TypeExpr::String)
    );

    // Check resource has argument reference (lexically scoped)
    assert_eq!(result.resources.len(), 1);
    let sg = &result.resources[0];
    crate::assert_differ_eq!(
        sg.get_attr("vpc_id"),
        Some(&Value::Deferred(DeferredValue::Placeholder(
            ParserPlaceholder::ModuleArgument {
                name: "vpc_id".to_string(),
                diagnostic: Default::default(),
            },
        )))
    );
}

#[test]
fn parse_use_expression() {
    let input = r#"
        let web_tier = use { source = "./modules/web_tier" }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.uses.len(), 1);
    assert_eq!(result.uses[0].path, "./modules/web_tier");
    assert_eq!(result.uses[0].alias, "web_tier");
}

#[test]
fn parse_use_expression_requires_source() {
    let input = r#"
        let web_tier = use { }
    "#;

    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("source"),
        "error should mention missing source, got: {msg}"
    );
}

#[test]
fn parse_use_expression_rejects_unknown_attribute() {
    let input = r#"
        let web_tier = use { source = "./x", bogus = "y" }
    "#;

    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("bogus"),
        "error should mention unexpected attribute, got: {msg}"
    );
}

// The `use` expression is only valid as a top-level `let` binding RHS.
// The grammar previously accepted it in any primary-value position, which
// produced silent evaluator failures (issue #2233). These tests pin the
// grammar boundary: any non-let-RHS position must be a parse error.

#[test]
fn parse_use_expression_rejected_as_module_call_argument() {
    let input = r#"
        some_module {
          network = use { source = "./modules/network" }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "use expression as module-call argument must be rejected, got: {result:?}"
    );
}

#[test]
fn parse_use_expression_rejected_in_list() {
    let input = r#"
        let mods = [use { source = "./modules/a" }]
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "use expression inside a list must be rejected, got: {result:?}"
    );
}

#[test]
fn parse_use_expression_rejected_in_if_branch() {
    let input = r#"
        let net = if true { use { source = "./a" } } else { use { source = "./b" } }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "use expression inside an if branch must be rejected, got: {result:?}"
    );
}

#[test]
fn parse_use_expression_rejected_in_local_let() {
    // `local_binding` (block-scoped `let`) goes through `parse_expression`,
    // which has no `use_expr` handling. Must be a parse error, not silent failure.
    let input = r#"
        aws.s3.bucket {
          name = "my-bucket"
          let mod_x = use { source = "./modules/x" }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "use expression inside a local let binding must be rejected, got: {result:?}"
    );
}

#[test]
fn parse_generic_type_expressions() {
    let input = r#"
        arguments {
            ports: list(Int)
            tags: map(String)
            cidrs: list(String)
        }

        attributes {
            result: list(String) = items.ids
        }

        let items = aws.item {
            name = "test"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    assert_eq!(
        result.arguments[0].static_type,
        known(TypeExpr::List(Box::new(TypeExpr::Int)))
    );
    assert_eq!(
        result.arguments[1].static_type,
        known(TypeExpr::Map(Box::new(TypeExpr::String)))
    );
    assert_eq!(
        result.arguments[2].static_type,
        known(TypeExpr::List(Box::new(TypeExpr::String)))
    );
    assert_eq!(
        result.attribute_params[0].static_type,
        known_opt(TypeExpr::List(Box::new(TypeExpr::String)))
    );
    assert!(result.attribute_params[0].value.is_some());
}

#[test]
fn parse_ref_type_expression() {
    let input = r#"
        arguments {
            vpc: aws.vpc
            enable_https: Bool = true
        }

        attributes {
            security_group_id: aws.security_group = web_sg.id
        }

        let web_sg = aws.security_group {
            name   = "web-sg"
            vpc_id = vpc
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // Check ref type argument
    assert_eq!(result.arguments[0].name, "vpc");
    assert_eq!(
        result.arguments[0].static_type,
        known(TypeExpr::DottedUnresolved(ResourceTypePath::new(
            "aws", "vpc"
        )))
    );
    assert!(result.arguments[0].default.is_none());

    // Check ref type attribute param
    assert_eq!(result.attribute_params[0].name, "security_group_id");
    assert_eq!(
        result.attribute_params[0].static_type,
        known_opt(TypeExpr::DottedUnresolved(ResourceTypePath::new(
            "aws",
            "security_group"
        )))
    );
}

#[test]
fn parse_ref_type_with_nested_resource_type() {
    let input = r#"
        arguments {
            sg: aws.security_group
            rule: aws.security_group.ingress_rule
        }

        attributes {
            out: String = sg.name
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // Single-level resource type
    assert_eq!(
        result.arguments[0].static_type,
        known(TypeExpr::DottedUnresolved(ResourceTypePath::new(
            "aws",
            "security_group"
        )))
    );

    // Nested resource type (security_group.ingress_rule)
    assert_eq!(
        result.arguments[1].static_type,
        known(TypeExpr::DottedUnresolved(ResourceTypePath::new(
            "aws",
            "security_group.ingress_rule"
        )))
    );
}

#[test]
fn parse_struct_type_expression() {
    let input = r#"
        exports {
            accounts: struct {
                registry_prod: AwsAccountId,
                registry_dev: AwsAccountId,
            } = {
                registry_prod = "111111111111"
                registry_dev  = "222222222222"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.export_params.len(), 1);
    let ep = &result.export_params[0];
    assert_eq!(ep.name, "accounts");
    let expected = TypeExpr::Struct {
        fields: vec![
            (
                "registry_prod".to_string(),
                crate::parser::bare_type_for_test("aws_account_id".to_string()),
            ),
            (
                "registry_dev".to_string(),
                crate::parser::bare_type_for_test("aws_account_id".to_string()),
            ),
        ],
    };
    assert_eq!(ep.static_type, known_opt(expected));
}

#[test]
fn parse_struct_type_nested_in_list_and_map() {
    let input = r#"
        arguments {
            items: list(struct { name: String, value: Int })
            registry: map(struct { arn: String, id: String })
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(
        result.arguments[0].static_type,
        known(TypeExpr::List(Box::new(TypeExpr::Struct {
            fields: vec![
                ("name".to_string(), TypeExpr::String),
                ("value".to_string(), TypeExpr::Int),
            ],
        })))
    );
    assert_eq!(
        result.arguments[1].static_type,
        known(TypeExpr::Map(Box::new(TypeExpr::Struct {
            fields: vec![
                ("arn".to_string(), TypeExpr::String),
                ("id".to_string(), TypeExpr::String),
            ],
        })))
    );
}

#[test]
fn parse_struct_type_rejects_duplicate_field_name() {
    let input = r#"
        exports {
            x: struct { a: String, a: Int } = { a = "hi" }
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("duplicate field name 'a'"),
        "expected duplicate-name error, got: {msg}"
    );
}

#[test]
fn struct_type_expr_display_renders_with_braces() {
    let t = TypeExpr::Struct {
        fields: vec![
            ("name".to_string(), TypeExpr::String),
            ("value".to_string(), TypeExpr::Int),
        ],
    };
    assert_eq!(t.to_string(), "struct { name: String, value: Int }");

    let empty = TypeExpr::Struct { fields: vec![] };
    assert_eq!(empty.to_string(), "struct {}");
}

#[test]
fn schema_type_serde_preserves_every_scalar_kind_without_registry() {
    use crate::schema::RefinedScalarKind;

    for kind in [
        RefinedScalarKind::String,
        RefinedScalarKind::Int,
        RefinedScalarKind::Float,
    ] {
        let identity = TypeIdentity::from_dotted("test.counter.Count");
        let declaration = match kind {
            RefinedScalarKind::String => crate::schema::CompiledAttributeType::refined_string(
                Some(identity),
                Some(
                    crate::schema::CompiledPattern::try_new(&crate::schema::PatternSpec::new(
                        "^[A-Z]+$",
                        crate::schema::PatternMatch::Full,
                    ))
                    .unwrap(),
                ),
                Some((Some(1), Some(64))),
                None,
            ),
            RefinedScalarKind::Int => crate::schema::CompiledAttributeType::refined_int(
                Some(identity),
                Some((Some(2), Some(42))),
            ),
            RefinedScalarKind::Float => crate::schema::CompiledAttributeType::refined_float(
                Some(identity),
                Some((Some(crate::finite(0.5)), Some(crate::finite(9.5)))),
            ),
        };
        let original = TypeExpr::SchemaType {
            owned: crate::parser::ResolvedSchemaType::from_schema_declaration("test", &declaration)
                .unwrap(),
        };
        let wire = serde_json::to_value(&original).unwrap();
        assert_eq!(
            wire["SchemaType"]["owned"]["scalar_kind"],
            serde_json::to_value(kind).unwrap()
        );
        let decoded: TypeExpr = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, original);
        let lifted = crate::validation::lift_type_expr(&decoded).expect("decoded kind must lift");
        assert_eq!(
            crate::provider::identified_custom_type_scalar_kind(&lifted).unwrap(),
            Some(kind)
        );
        match lifted.raw_shape() {
            crate::schema::RawShape::String {
                identity_layer:
                    crate::schema::StringIdentityParts {
                        length, pattern, ..
                    },
                ..
            } => {
                assert_eq!(length, Some((Some(1), Some(64))));
                assert_eq!(
                    pattern,
                    Some(&crate::schema::PatternSpec::new(
                        "^[A-Z]+$",
                        crate::schema::PatternMatch::Full
                    ))
                );
            }
            crate::schema::RawShape::Int {
                identity_layer: crate::schema::IntIdentityParts { range, .. },
                ..
            } => {
                assert_eq!(range, Some((Some(2), Some(42))));
            }
            crate::schema::RawShape::Float { range, .. } => {
                assert_eq!(
                    range,
                    Some((Some(crate::finite(0.5)), Some(crate::finite(9.5))))
                );
            }
            _ => panic!("scalar witness must retain its declaration"),
        }
    }
}

#[test]
fn schema_type_serde_requires_explicit_constraint_record_and_bounds() {
    let declaration = crate::schema::CompiledAttributeType::refined_int(
        Some(TypeIdentity::bare("Count")),
        Some((None, Some(42))),
    );
    let original = TypeExpr::SchemaType {
        owned: crate::parser::ResolvedSchemaType::from_schema_declaration("test", &declaration)
            .unwrap(),
    };
    let mut wire = serde_json::to_value(&original).unwrap();
    wire["SchemaType"]["owned"]
        .as_object_mut()
        .unwrap()
        .remove("constraints");
    assert!(
        serde_json::from_value::<TypeExpr>(wire).is_err(),
        "missing constraint evidence must never become an unbounded declaration"
    );
    let mut wire = serde_json::to_value(&original).unwrap();
    wire["SchemaType"]["owned"]["constraints"]["scalar"]["Int"]["identity_range"]
        .as_object_mut()
        .unwrap()
        .remove("min");
    assert!(
        serde_json::from_value::<TypeExpr>(wire).is_err(),
        "an omitted endpoint is not explicit unbounded evidence"
    );
}

#[test]
fn schema_type_serde_bounded_declaration_validates_constraint_evidence() {
    let declaration = crate::schema::CompiledAttributeType::refined_string(
        Some(TypeIdentity::bare("Name")),
        Some(
            crate::schema::CompiledPattern::try_new(&crate::schema::PatternSpec::new(
                "^[A-Z]+$",
                crate::schema::PatternMatch::Full,
            ))
            .unwrap(),
        ),
        Some((Some(1), Some(64))),
        None,
    );
    let original = TypeExpr::SchemaType {
        owned: crate::parser::ResolvedSchemaType::from_schema_declaration("test", &declaration)
            .unwrap(),
    };
    let wire = serde_json::to_value(&original).unwrap();
    let restored: TypeExpr = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(restored, original);
    let lifted = crate::validation::lift_type_expr(&restored).unwrap();
    assert!(
        lifted
            .validate(&Value::Concrete(ConcreteValue::String("VALID".into())))
            .is_ok()
    );
    assert!(
        lifted
            .validate(&Value::Concrete(ConcreteValue::String("invalid".into())))
            .is_err()
    );
    assert!(
        lifted
            .validate(&Value::Concrete(ConcreteValue::String(
                "A".repeat(65).into()
            )))
            .is_err()
    );

    for pointer in [
        "/SchemaType/owned/constraints",
        "/SchemaType/owned/constraints/scalar",
        "/SchemaType/owned/constraints/empty_intersection",
        "/SchemaType/owned/constraints/scalar/String/identity_layer/length",
        "/SchemaType/owned/constraints/scalar/String/identity_layer/length/min",
        "/SchemaType/owned/constraints/scalar/String/identity_layer/length/max",
        "/SchemaType/owned/constraints/scalar/String/identity_layer/patterns",
    ] {
        let mut invalid = wire.clone();
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        invalid
            .pointer_mut(parent)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(
            serde_json::from_value::<TypeExpr>(invalid).is_err(),
            "missing {pointer}"
        );
    }
    for (pointer, value) in [
        (
            "/SchemaType/owned/constraints/scalar/String/identity_layer/length/min",
            serde_json::json!({"Inclusive": 65}),
        ),
        (
            "/SchemaType/owned/constraints/scalar/String/identity_layer/length/min",
            serde_json::json!({"Inclusive": -1}),
        ),
        (
            "/SchemaType/owned/constraints/scalar/String/identity_layer/patterns",
            serde_json::json!(["["]),
        ),
        (
            "/SchemaType/owned/constraints/empty_intersection",
            serde_json::json!(true),
        ),
        (
            "/SchemaType/owned/constraints/scalar",
            serde_json::json!({"Int": {"range": {"min": "Unbounded", "max": "Unbounded"}}}),
        ),
    ] {
        let mut invalid = wire.clone();
        *invalid.pointer_mut(pointer).unwrap() = value;
        assert!(
            serde_json::from_value::<TypeExpr>(invalid).is_err(),
            "invalid {pointer}"
        );
    }
}

#[test]
fn schema_type_serde_rejects_empty_owners_with_or_without_scalar_kind() {
    for scalar_kind in [Some(serde_json::json!("Int")), None] {
        let mut owned = serde_json::json!({
            "owners": [],
            "identity": TypeIdentity::from_dotted("test.counter.Count"),
        });
        if let Some(kind) = scalar_kind {
            owned["scalar_kind"] = kind;
        }
        assert!(
            serde_json::from_value::<TypeExpr>(serde_json::json!({"SchemaType": {"owned": owned}}))
                .is_err()
        );
    }
}

#[test]
fn schema_type_serde_rejects_scalar_kind_that_conflicts_with_its_declaration() {
    let original = TypeExpr::SchemaType {
        owned: crate::parser::OwnedTypeIdentity::provider(
            "test",
            TypeIdentity::bare("Count"),
            crate::schema::RefinedScalarKind::Int,
        )
        .unbounded_witness_for_test(),
    };
    let mut wire = serde_json::to_value(&original).unwrap();
    wire["SchemaType"]["owned"]["scalar_kind"] = serde_json::json!("String");
    assert!(
        serde_json::from_value::<TypeExpr>(wire).is_err(),
        "decoding cannot change the scalar kind independently of its declaration"
    );
}

#[test]
fn schema_type_serde_rejects_scalar_metadata_without_declaration_evidence() {
    let original = TypeExpr::SchemaType {
        owned: crate::parser::OwnedTypeIdentity::provider(
            "test",
            TypeIdentity::bare("Count"),
            crate::schema::RefinedScalarKind::Int,
        )
        .unbounded_witness_for_test(),
    };
    let mut wire = serde_json::to_value(&original).unwrap();
    wire["SchemaType"]["owned"]
        .as_object_mut()
        .unwrap()
        .remove("declaration");
    assert!(
        serde_json::from_value::<TypeExpr>(wire).is_err(),
        "scalar metadata alone is not declaration evidence"
    );
    let mut wire = serde_json::to_value(&original).unwrap();
    wire["SchemaType"]["owned"]["identity"] =
        serde_json::to_value(TypeIdentity::bare("OtherCount")).unwrap();
    assert!(
        serde_json::from_value::<TypeExpr>(wire).is_err(),
        "decoding must validate identity against the declaration too"
    );
}

#[test]
fn user_fn_loaded_catalog_strictly_checks_custom_type_arguments_and_returns() {
    let config = ProviderContext {
        custom_types: crate::parser::ProviderCustomTypes::loaded(
            std::collections::HashSet::from([crate::parser::OwnedTypeIdentity::provider(
                "test",
                TypeIdentity::bare("AccountId"),
                crate::schema::RefinedScalarKind::String,
            )]),
            Box::new(|target, _| {
                Err(crate::parser::fixture_invalid_custom_type_value(
                    target,
                    crate::schema::TypeError::ValidationFailed {
                        message: "rejected by loaded catalog".into(),
                    },
                ))
            }),
        ),
        ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
    };
    for source in [
        "fn f(x: AccountId) { x }\nlet value = f('account')\n",
        "fn f(): AccountId { 'account' }\nlet value = f()\n",
    ] {
        let error =
            parse(source, &config).expect_err("loaded checking must invoke the provider validator");
        assert!(
            error.to_string().contains("rejected by loaded catalog"),
            "{error}"
        );
    }
    let loaded_empty = ProviderContext {
        custom_types: crate::parser::ProviderCustomTypes::loaded(
            Default::default(),
            Box::new(|_, _| Ok(())),
        ),
        ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
    };
    let error = parse(
        "fn f(x: Arn) { x }\nlet value = f('arn:aws:s3:::bucket')\n",
        &loaded_empty,
    )
    .expect_err("a loaded catalog must reject an undeclared Arn");
    assert!(error.to_string().contains("Arn"), "{error}");
}

#[test]
fn struct_type_expr_roundtrips_through_serde_json() {
    let t = TypeExpr::Struct {
        fields: vec![
            ("name".to_string(), TypeExpr::String),
            ("value".to_string(), TypeExpr::Int),
        ],
    };
    let json = serde_json::to_string(&t).unwrap();
    let back: TypeExpr = serde_json::from_str(&json).unwrap();
    assert_eq!(t, back);
}

#[test]
fn parse_attributes_without_type_annotation() {
    let input = r#"
        attributes {
            security_group = sg.id
        }

        let sg = aws.security_group {
            name = "web-sg"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    assert_eq!(result.attribute_params.len(), 1);
    assert_eq!(result.attribute_params[0].name, "security_group");
    assert_eq!(result.attribute_params[0].static_type, None);
    assert!(result.attribute_params[0].value.is_some());
}

#[test]
fn parse_attributes_mixed_typed_and_untyped() {
    let input = r#"
        attributes {
            vpc_id: awscc.ec2.VpcId = vpc.vpc_id
            security_group = sg.id
            subnet_ids: list(String) = subnets.ids
        }

        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }

        let sg = aws.security_group {
            name = "web-sg"
        }

        let subnets = aws.subnet {
            vpc_id = vpc.vpc_id
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    assert_eq!(result.attribute_params.len(), 3);

    // Explicit type
    assert_eq!(result.attribute_params[0].name, "vpc_id");
    assert!(result.attribute_params[0].static_type.is_some());
    assert!(result.attribute_params[0].value.is_some());

    // No type annotation
    assert_eq!(result.attribute_params[1].name, "security_group");
    assert_eq!(result.attribute_params[1].static_type, None);
    assert!(result.attribute_params[1].value.is_some());

    // Explicit type
    assert_eq!(result.attribute_params[2].name, "subnet_ids");
    assert_eq!(
        result.attribute_params[2].static_type,
        known_opt(TypeExpr::List(Box::new(TypeExpr::String)))
    );
    assert!(result.attribute_params[2].value.is_some());
}

#[test]
fn resource_type_path_parse() {
    // Simple resource type
    let path = ResourceTypePath::parse("aws.vpc").unwrap();
    assert_eq!(path.provider, "aws");
    assert_eq!(path.resource_type, "vpc");

    // Nested resource type
    let path2 = ResourceTypePath::parse("aws.security_group.ingress_rule").unwrap();
    assert_eq!(path2.provider, "aws");
    assert_eq!(path2.resource_type, "security_group.ingress_rule");

    // Invalid (single component)
    assert!(ResourceTypePath::parse("vpc").is_none());
}

#[test]
fn resource_type_path_display() {
    let path = ResourceTypePath::new("aws", "vpc");
    assert_eq!(path.to_string(), "aws.vpc");

    let path2 = ResourceTypePath::new("aws", "security_group.ingress_rule");
    assert_eq!(path2.to_string(), "aws.security_group.ingress_rule");
}

#[test]
fn type_expr_display_with_ref() {
    assert_eq!(TypeExpr::String.to_string(), "String");
    assert_eq!(TypeExpr::Bool.to_string(), "Bool");
    assert_eq!(TypeExpr::Int.to_string(), "Int");
    assert_eq!(
        TypeExpr::List(Box::new(TypeExpr::String)).to_string(),
        "list(String)"
    );
    assert_eq!(
        TypeExpr::Ref(ResourceTypePath::new("aws", "vpc")).to_string(),
        "aws.vpc"
    );
}

#[test]
fn parse_float_literal() {
    let input = r#"
        let bucket = aws.s3_bucket {
            name = "test"
            weight = 2.5
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("weight"),
        Some(&Value::Concrete(ConcreteValue::Float(crate::finite(2.5))))
    );
}

#[test]
fn parse_negative_float_literal() {
    let input = r#"
        let bucket = aws.s3_bucket {
            name = "test"
            offset = -0.5
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("offset"),
        Some(&Value::Concrete(ConcreteValue::Float(crate::finite(-0.5))))
    );
}

#[test]
fn type_expr_display_float() {
    assert_eq!(TypeExpr::Float.to_string(), "Float");
}

#[test]
fn type_expr_display_primitives_are_pascal_case() {
    assert_eq!(TypeExpr::String.to_string(), "String");
    assert_eq!(TypeExpr::Int.to_string(), "Int");
    assert_eq!(TypeExpr::Bool.to_string(), "Bool");
    assert_eq!(TypeExpr::Float.to_string(), "Float");
    assert_eq!(
        TypeExpr::List(Box::new(TypeExpr::Int)).to_string(),
        "list(Int)"
    );
    assert_eq!(
        TypeExpr::Map(Box::new(TypeExpr::String)).to_string(),
        "map(String)"
    );
}

#[test]
fn parse_backend_block() {
    let input = r#"
        backend s3 {
            bucket      = "my-carina-state"
            key         = "infra/prod/carina.crnstate"
            region      = aws.Region.ap_northeast_1
            encrypt     = true
            auto_create = true
        }

        provider aws {
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // Check backend
    assert!(result.backend.is_some());
    let backend = result.backend.unwrap();
    assert_eq!(backend.backend_type, "s3");
    crate::assert_differ_eq!(
        backend
            .attributes
            .get("bucket")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String(
            "my-carina-state".into()
        )))
    );
    crate::assert_differ_eq!(
        backend.attributes.get("key").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String(
            "infra/prod/carina.crnstate".into()
        )))
    );
    crate::assert_differ_eq!(
        backend
            .attributes
            .get("region")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::enum_identifier(
            "aws.Region.ap_northeast_1".to_string()
        )))
    );
    crate::assert_differ_eq!(
        backend
            .attributes
            .get("encrypt")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::Bool(true)))
    );
    crate::assert_differ_eq!(
        backend
            .attributes
            .get("auto_create")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::Bool(true)))
    );

    // Check provider
    assert_eq!(result.providers.len(), 1);
    assert_eq!(result.providers[0].name, "aws");
}

#[test]
fn parse_backend_block_with_resources() {
    let input = r#"
        backend s3 {
            bucket = "my-state"
            key    = "prod/carina.state"
            region = aws.Region.ap_northeast_1
        }

        provider aws {
            region = aws.Region.ap_northeast_1
        }

        aws.s3_bucket {
            name       = "my-state"
            versioning = "Enabled"
        }

        aws.ec2.Vpc {
            name       = "main-vpc"
            cidr_block = "10.0.0.0/16"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    assert!(result.backend.is_some());
    let backend = result.backend.unwrap();
    assert_eq!(backend.backend_type, "s3");
    crate::assert_differ_eq!(
        backend
            .attributes
            .get("bucket")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("my-state".into())))
    );

    assert_eq!(result.providers.len(), 1);
    assert_eq!(result.resources.len(), 2);
}

#[test]
fn parse_read_resource_expr() {
    let input = r#"
        let existing = read aws.s3_bucket {
            name = "my-existing-bucket"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    // carina#3181 PR C: the `read` resource lands in `data_sources`.
    assert!(result.resources.is_empty());
    assert_eq!(result.data_sources.len(), 1);

    let data_source = &result.data_sources[0];
    assert_eq!(data_source.id.resource_type, "s3_bucket");
    assert_eq!(
        data_source.id.identity_str().expect("resolved identity"),
        "existing"
    ); // binding name becomes the resource ID
}

#[test]
fn parse_read_resource_does_not_inject_data_source_attribute() {
    // Regression test for #2224: a `read` block produces a data source
    // — there must be no `_data_source` key shadowing it in the
    // attribute map. carina#3181 PR C: it lands in `data_sources`.
    let input = r#"
        let existing = read aws.s3_bucket {
            name = "my-bucket"
            region = "us-east-1"
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert!(result.resources.is_empty());
    let data_source = &result.data_sources[0];
    assert!(data_source.attributes.contains_key("name"));
    assert!(data_source.attributes.contains_key("region"));
    assert!(!data_source.attributes.contains_key("_data_source"));
}

#[test]
fn parse_read_resource_without_name_uses_binding() {
    let input = r#"
        let existing = read aws.s3_bucket {
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok());
    let parsed = result.unwrap();
    // carina#3181 PR C: `read` resources live in the `data_sources` slice.
    assert_eq!(
        parsed.data_sources[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        "existing"
    ); // binding name
}

#[test]
fn parse_read_with_regular_resources() {
    let input = r#"
        # Read existing bucket (data source)
        let existing_bucket = read aws.s3_bucket {
            name = "existing-bucket"
        }

        # Create new bucket that depends on reading the existing one
        let new_bucket = aws.s3_bucket {
            name = "new-bucket"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // carina#3181 PR C: the data source and the managed resource land
    // in separate typed slices.
    assert_eq!(result.data_sources.len(), 1);
    assert_eq!(
        result.data_sources[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        "existing_bucket"
    ); // binding name

    assert_eq!(result.resources.len(), 1);
    assert_eq!(
        result.resources[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        "new_bucket"
    ); // binding name
}

#[test]
fn parse_directives_force_delete() {
    let input = r#"
        let bucket = awscc.s3_bucket {
            bucket_name = "my-bucket"
            directives {
                force_delete = true
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);

    let resource = &result.resources[0];
    assert_eq!(resource.id.resource_type, "s3_bucket");
    assert!(
        resource
            .directives
            .clone()
            .resolve(
                &resource.id,
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .force_delete
    );
    // directives should NOT appear in attributes
    assert!(!resource.attributes.contains_key("directives"));
}

#[test]
fn parse_directives_default_when_absent() {
    let input = r#"
        let bucket = awscc.s3_bucket {
            bucket_name = "my-bucket"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    assert!(
        !result.resources[0]
            .directives
            .clone()
            .resolve(
                &result.resources[0].id,
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .force_delete
    );
    assert_eq!(
        result.resources[0]
            .directives
            .clone()
            .resolve(
                &result.resources[0].id,
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .prevent_destroy_setting(),
        PreventDestroy::Unspecified
    );
}

#[test]
fn directive_value_spans_trim_trailing_trivia_after_heredoc() {
    let source_file = std::path::Path::new("directive-locations.crn");
    let value_prefix = "    prevent_destroy = ";
    for prefix in ["", "let doc = <<EOT\nbody\nEOT\n"] {
        for trailing in [
            "\n",
            " // comment\n",
            " /* comment */\n",
            " /* comment\nmore */\n",
        ] {
            let input = format!(
                "{prefix}let flag = true\nlet r = mock.test.resource {{\n  name = 'r'\n  directives {{\n{value_prefix}flag{trailing}  }}\n}}\n"
            );
            let parsed = parse_file(
                &input,
                source_file,
                &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .unwrap();
            let mut directives = parsed.resources[0].directives.clone();
            let mut sources = Vec::new();
            directives.map_expressions(|expression| sources.push(expression.source().clone()));
            assert_eq!(sources.len(), 1, "{input}");
            let (file, span) = sources[0].authored_location().unwrap();
            assert_eq!(file, source_file);
            let line = prefix.lines().count() + 5;
            let column = value_prefix.len() + 1;
            assert_eq!(span.start_line(), line, "{input}");
            assert_eq!(span.start_column(), column, "{input}");
            assert_eq!(span.end_line(), line, "{input}");
            assert_eq!(span.end_column(), column + "flag".len(), "{input}");
        }
    }
}

#[test]
fn parse_prevent_destroy_preserves_literal_true_and_false_as_explicit() {
    for (literal, expected) in [
        ("true", PreventDestroy::Explicit(true)),
        ("false", PreventDestroy::Explicit(false)),
    ] {
        let input = format!(
            r#"
                let resource = mock.test.resource {{
                    name = "example"
                    directives {{ prevent_destroy = {literal} }}
                }}
            "#
        );
        let parsed = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("literal must parse");
        assert_eq!(
            parsed.resources[0]
                .directives
                .clone()
                .resolve(
                    &parsed.resources[0].id,
                    crate::resource::ProviderDirectiveSchema::Unavailable
                )
                .unwrap()
                .prevent_destroy_setting(),
            expected
        );
    }
}

#[test]
fn parse_prevent_destroy_folded_false_is_explicit() {
    let input = r#"
        let protection = false
        let resource = mock.test.resource {
            name = "example"
            directives { prevent_destroy = protection }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("expression must parse");
    assert_eq!(
        parsed.resources[0]
            .directives
            .clone()
            .resolve(
                &parsed.resources[0].id,
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .prevent_destroy_setting(),
        PreventDestroy::Explicit(false),
        "a folded false is an explicit opt-out"
    );
    assert!(parsed.warnings.is_empty());
}

#[test]
fn parse_prevent_destroy_non_literal_true_fails_closed() {
    let input = r#"
        let protection = true
        let resource = mock.test.resource {
            name = "example"
            directives { prevent_destroy = protection }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("expression must parse");
    assert_eq!(
        parsed.resources[0]
            .directives
            .clone()
            .resolve(
                &parsed.resources[0].id,
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .prevent_destroy_setting(),
        PreventDestroy::Explicit(true),
        "a non-literal expression that resolves to true must retain fail-closed protection"
    );
    assert!(parsed.warnings.is_empty());
}

#[test]
fn parse_directives_anonymous_resource() {
    let input = r#"
        awscc.s3_bucket {
            bucket_name = "my-bucket"
            directives {
                force_delete = true
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    assert!(
        result.resources[0]
            .directives
            .clone()
            .resolve(
                &result.resources[0].id,
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .force_delete
    );
    assert!(!result.resources[0].attributes.contains_key("directives"));
}

/// Regression test for issue #146: anonymous AWSCC resources should not have
/// a spurious "name" attribute injected into the attributes map.
#[test]
fn anonymous_resource_no_spurious_unique_name_attribute() {
    let input = r#"
        awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);

    let resource = &result.resources[0];
    assert_eq!(resource.id.identity_str(), None); // anonymous identity is computed later
    // "name" must NOT appear in attributes unless the user explicitly wrote it
    assert!(
        !resource.attributes.contains_key("name"),
        "Anonymous AWSCC resource should not have 'name' in attributes, but found: {:?}",
        resource.get_attr("name")
    );
}

/// Regression test for issue #146: let-bound AWSCC resources should not have
/// a spurious "name" attribute injected by the parser.
#[test]
fn let_bound_resource_no_spurious_unique_name_attribute() {
    let input = r#"
        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);

    let resource = &result.resources[0];
    assert_eq!(
        resource.id.identity_str().expect("resolved identity"),
        "vpc"
    ); // binding name → resource name
    // "name" must NOT appear in attributes (it's only the id.name, not an attribute)
    assert!(
        !resource.attributes.contains_key("name"),
        "Let-bound AWSCC resource should not have 'name' in attributes, but found: {:?}",
        resource.get_attr("name")
    );
}

#[test]
fn parse_directives_create_before_destroy() {
    let input = r#"
        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
            directives {
                create_before_destroy = true
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);

    let resource = &result.resources[0];
    assert!(
        resource
            .directives
            .clone()
            .resolve(
                &resource.id,
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .create_before_destroy
    );
    assert!(
        !resource
            .directives
            .clone()
            .resolve(
                &resource.id,
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .force_delete
    );
    assert!(!resource.attributes.contains_key("directives"));
}

#[test]
fn parse_directives_both_force_delete_and_create_before_destroy() {
    let input = r#"
        let bucket = awscc.s3_bucket {
            bucket_name = "my-bucket"
            directives {
                force_delete = true
                create_before_destroy = true
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);

    let resource = &result.resources[0];
    assert!(
        resource
            .directives
            .clone()
            .resolve(
                &resource.id,
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .force_delete
    );
    assert!(
        resource
            .directives
            .clone()
            .resolve(
                &resource.id,
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .create_before_destroy
    );
    assert!(!resource.attributes.contains_key("directives"));
}

#[test]
fn parse_block_syntax_inside_map() {
    let input = r#"
        let role = awscc.iam.role {
            assume_role_policy_document = {
                version = "2012-10-17"
                statement {
                    effect    = "Allow"
                    principal = { service = "lambda.amazonaws.com" }
                    action    = "sts:AssumeRole"
                }
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);

    let role = &result.resources[0];
    let doc = role.get_attr("assume_role_policy_document").unwrap();
    if let Value::Concrete(ConcreteValue::Map(map)) = doc {
        crate::assert_differ_eq!(
            map.get("version"),
            Some(&Value::Concrete(ConcreteValue::String("2012-10-17".into())))
        );
        // statement block becomes a list with one element
        let statement = map.get("statement").unwrap();
        if let Value::Concrete(ConcreteValue::List(stmts)) = statement {
            assert_eq!(stmts.len(), 1);
            if let Value::Concrete(ConcreteValue::Map(stmt)) = &stmts[0] {
                crate::assert_differ_eq!(
                    stmt.get("effect"),
                    Some(&Value::Concrete(ConcreteValue::String("Allow".into())))
                );
                crate::assert_differ_eq!(
                    stmt.get("action"),
                    Some(&Value::Concrete(ConcreteValue::String(
                        "sts:AssumeRole".into()
                    )))
                );
            } else {
                panic!("Expected map for statement");
            }
        } else {
            panic!("Expected list for statement");
        }
    } else {
        panic!("Expected map for assume_role_policy_document");
    }
}

#[test]
fn parse_multiple_blocks_inside_map() {
    let input = r#"
        let role = awscc.iam.role {
            policy_document = {
                version = "2012-10-17"
                statement {
                    effect = "Allow"
                    action = "s3:GetObject"
                }
                statement {
                    effect = "Deny"
                    action = "s3:DeleteObject"
                }
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let role = &result.resources[0];
    let doc = role.get_attr("policy_document").unwrap();
    if let Value::Concrete(ConcreteValue::Map(map)) = doc {
        let statement = map.get("statement").unwrap();
        if let Value::Concrete(ConcreteValue::List(stmts)) = statement {
            assert_eq!(stmts.len(), 2);
        } else {
            panic!("Expected list for statement");
        }
    } else {
        panic!("Expected map for policy_document");
    }
}

#[test]
fn parse_list_syntax_inside_map_still_works() {
    // Backward compatibility: list literal syntax still works
    let input = r#"
        let role = awscc.iam.role {
            assume_role_policy_document = {
                version = "2012-10-17"
                statement = [
                    {
                        effect    = "Allow"
                        principal = { service = "lambda.amazonaws.com" }
                        action    = "sts:AssumeRole"
                    }
                ]
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let role = &result.resources[0];
    let doc = role.get_attr("assume_role_policy_document").unwrap();
    if let Value::Concrete(ConcreteValue::Map(map)) = doc {
        let statement = map.get("statement").unwrap();
        if let Value::Concrete(ConcreteValue::List(stmts)) = statement {
            assert_eq!(stmts.len(), 1);
        } else {
            panic!("Expected list for statement");
        }
    } else {
        panic!("Expected map for assume_role_policy_document");
    }
}

#[test]
fn parse_deeply_nested_blocks() {
    // Test nested blocks at depth 2: resource { outer { inner { ... } } }
    let input = r#"
        let r = aws.test.resource {
            outer {
                inner {
                    leaf = "value"
                }
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let r = &result.resources[0];

    let outer = r.get_attr("outer").unwrap();
    if let Value::Concrete(ConcreteValue::List(outer_items)) = outer {
        assert_eq!(outer_items.len(), 1);
        if let Value::Concrete(ConcreteValue::Map(outer_map)) = &outer_items[0] {
            let inner = outer_map.get("inner").unwrap();
            if let Value::Concrete(ConcreteValue::List(inner_items)) = inner {
                assert_eq!(inner_items.len(), 1);
                if let Value::Concrete(ConcreteValue::Map(inner_map)) = &inner_items[0] {
                    crate::assert_differ_eq!(
                        inner_map.get("leaf"),
                        Some(&Value::Concrete(ConcreteValue::String("value".into())))
                    );
                } else {
                    panic!("Expected map for inner block");
                }
            } else {
                panic!("Expected list for inner");
            }
        } else {
            panic!("Expected map for outer block");
        }
    } else {
        panic!("Expected list for outer");
    }
}

#[test]
fn parse_nested_block_in_map() {
    // Test nested block inside map value: attr = { block { ... } }
    let input = r#"
        let role = aws.iam.Role {
            policy_document = {
                statement {
                    effect = "Allow"
                    action = "s3:GetObject"
                }
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let role = &result.resources[0];

    let doc = role.get_attr("policy_document").unwrap();
    if let Value::Concrete(ConcreteValue::Map(map)) = doc {
        let statement = map.get("statement").unwrap();
        if let Value::Concrete(ConcreteValue::List(items)) = statement {
            assert_eq!(items.len(), 1);
            if let Value::Concrete(ConcreteValue::Map(s)) = &items[0] {
                crate::assert_differ_eq!(
                    s.get("effect"),
                    Some(&Value::Concrete(ConcreteValue::String("Allow".into())))
                );
            } else {
                panic!("Expected map for statement");
            }
        } else {
            panic!("Expected list for statement");
        }
    } else {
        panic!("Expected map for policy_document");
    }
}

#[test]
fn test_find_resource_by_attr() {
    let input = r#"
        aws.s3.Bucket {
            bucket = "my-bucket"
        }
        aws.s3.Bucket {
            bucket = "other-bucket"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    assert!(
        parsed
            .find_resource_by_attr("s3.Bucket", "bucket", "my-bucket")
            .is_some()
    );
    assert!(
        parsed
            .find_resource_by_attr("s3.Bucket", "bucket", "other-bucket")
            .is_some()
    );
    assert!(
        parsed
            .find_resource_by_attr("s3.Bucket", "bucket", "no-such")
            .is_none()
    );
    assert!(
        parsed
            .find_resource_by_attr("ec2.Vpc", "bucket", "my-bucket")
            .is_none()
    );
}

#[test]
fn parse_integer_overflow_returns_error() {
    // i64::MAX is 9223372036854775807; one more should fail
    let input = r#"
provider aws {
region = aws.Region.ap_northeast_1
}

aws.s3.Bucket {
name = "test"
count = 99999999999999999999
}
"#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("integer literal out of range"),
        "expected 'integer literal out of range' error, got: {err}"
    );
}

#[test]
fn pipe_operator_desugars_to_function_call() {
    let input = r#"
        let x = "hello" |> upper()
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    // "hello" |> upper() desugars to upper("hello")
    crate::assert_differ_eq!(
        result.variables.get("x").map(|value| value.as_value()),
        Some(&Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::upper,
            args: vec![
                Value::Concrete(ConcreteValue::String("hello".into()))
                    .try_into()
                    .unwrap()
            ],
            source_line: (0).into(),
        }))
    );
}

#[test]
fn pipe_operator_in_attribute_desugars() {
    let input = r#"
        let bucket = aws.s3_bucket {
            name = "test" |> lower()
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::lower,
            args: vec![
                Value::Concrete(ConcreteValue::String("test".into()))
                    .try_into()
                    .unwrap()
            ],
            source_line: (0).into(),
        }))
    );
}

#[test]
fn join_function_call_parsed() {
    let input = r#"
        let bucket = aws.s3_bucket {
            name = join("-", ["a", "b", "c"])
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    // At parse time, function calls remain as FunctionCall values
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::join,
            args: vec![
                Value::Concrete(ConcreteValue::String("-".into()))
                    .try_into()
                    .unwrap(),
                Value::Concrete(ConcreteValue::List(vec![
                    Value::Concrete(ConcreteValue::String("a".into())),
                    Value::Concrete(ConcreteValue::String("b".into())),
                    Value::Concrete(ConcreteValue::String("c".into())),
                ]))
                .try_into()
                .unwrap(),
            ],
            source_line: (0).into(),
        }))
    );
}

#[test]
fn pipe_with_join_parsed() {
    let input = r#"
        let bucket = aws.s3_bucket {
            name = ["a", "b", "c"] |> join("-")
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    // ["a", "b", "c"] |> join("-") desugars to join("-", ["a", "b", "c"])
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::join,
            args: vec![
                Value::Concrete(ConcreteValue::String("-".into()))
                    .try_into()
                    .unwrap(),
                Value::Concrete(ConcreteValue::List(vec![
                    Value::Concrete(ConcreteValue::String("a".into())),
                    Value::Concrete(ConcreteValue::String("b".into())),
                    Value::Concrete(ConcreteValue::String("c".into())),
                ]))
                .try_into()
                .unwrap(),
            ],
            source_line: (0).into(),
        }))
    );
}

#[test]
fn join_with_multiple_pipes() {
    // Chain: value |> f1(args) |> f2(args)
    let input = r#"
        let x = ["a", "b"] |> join("-") |> upper()
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    // Pipe chaining: ["a", "b"] |> join("-") |> upper()
    // => upper(join("-", ["a", "b"]))
    crate::assert_differ_eq!(
        result.variables.get("x").map(|value| value.as_value()),
        Some(&Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::upper,
            args: vec![
                Value::Deferred(DeferredValue::FunctionCall {
                    name: crate::builtins::BuiltinFunction::join,
                    args: vec![
                        Value::Concrete(ConcreteValue::String("-".into()))
                            .try_into()
                            .unwrap(),
                        Value::Concrete(ConcreteValue::List(vec![
                            Value::Concrete(ConcreteValue::String("a".into())),
                            Value::Concrete(ConcreteValue::String("b".into())),
                        ]))
                        .try_into()
                        .unwrap(),
                    ],
                    source_line: (0).into(),
                })
                .try_into()
                .unwrap()
            ],
            source_line: (0).into(),
        }))
    );
}

#[test]
fn unknown_function_call_is_rejected_during_parsing() {
    let input = r#"
        let x = foo()
    "#;
    let error = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("an unknown name cannot become a deferred builtin call");
    assert!(
        error.to_string().contains("Unknown function 'foo'"),
        "unexpected error: {error}",
    );
}

#[test]
fn join_resolved_during_resource_ref_resolution() {
    let input = r#"
        let bucket = aws.s3_bucket {
            name = join("-", ["my", "bucket", "name"])
        }
    "#;
    let mut result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    resolve_resource_refs(
        &mut result,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "my-bucket-name".into()
        )))
    );
}

#[test]
fn pipe_join_resolved_during_resource_ref_resolution() {
    let input = r#"
        let bucket = aws.s3_bucket {
            name = ["my", "bucket"] |> join("-")
        }
    "#;
    let mut result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    resolve_resource_refs(
        &mut result,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("my-bucket".into())))
    );
}

#[test]
fn partial_application_let_binding_dropped_from_variables() {
    // After #2230 a `let` binding holding a partial application
    // is an evaluator-only artifact: it lives on `EvalValue`
    // during parsing so a later pipe / call can finish it, but
    // it never reaches `ParsedFile.variables`. Parsing succeeds;
    // the binding simply does not appear in the user-facing
    // variable map.
    let input = r#"
        let f = map(".subnet_id")
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("partial application in let binding should parse");
    assert!(
        result
            .variables
            .get("f")
            .map(|value| value.as_value())
            .is_none()
    );
}

#[test]
fn partial_application_join_with_pipe() {
    // `["a", "b"] |> join(",")` desugars to join(",", ["a","b"]) which is a full call.
    // At parse time it stays as FunctionCall; resolution evaluates it.
    let input = r#"
        let bucket = aws.s3_bucket {
            name = ["a", "b"] |> join(",")
        }
    "#;
    let mut result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    resolve_resource_refs(
        &mut result,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("a,b".into())))
    );
}

#[test]
fn partial_application_closure_direct_call() {
    // `let f = join(","); let x = f(["a", "b"])` should work
    let input = r#"
        let f = join(",")
        let x = f(["a", "b"])
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.variables.get("x").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("a,b".into())))
    );
}

#[test]
fn partial_application_chained_pipes() {
    // `["a", "b"] |> join(",") |> upper()` — resolved via resource refs
    let input = r#"
        let bucket = aws.s3_bucket {
            name = ["a", "b"] |> join(",") |> upper()
        }
    "#;
    let mut result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    resolve_resource_refs(
        &mut result,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("A,B".into())))
    );
}

#[test]
fn partial_application_closure_pipe() {
    // `let f = join(","); let x = ["a", "b"] |> f()` should work
    let input = r#"
        let f = join(",")
        let x = ["a", "b"] |> f()
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.variables.get("x").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("a,b".into())))
    );
}

#[test]
fn partial_application_too_many_args_errors() {
    // Calling a closure with too many args should error
    let input = r#"
        let f = join(",")
        let x = f(["a", "b"], "extra")
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
}

#[test]
fn partial_application_replace() {
    // `replace` has arity 3, partial application with 2 args
    let input = r#"
        let dash_to_underscore = replace("-", "_")
        let x = "hello-world" |> dash_to_underscore()
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.variables.get("x").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String(
            "hello_world".into()
        )))
    );
}

#[test]
fn partial_application_in_resource_attribute() {
    // Partial application in a resource attribute via pipe
    let input = r#"
        let bucket = aws.s3_bucket {
            name = ["my", "bucket"] |> join("-")
        }
    "#;
    let mut parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    resolve_resource_refs(
        &mut parsed,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        parsed.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("my-bucket".into())))
    );
}

#[test]
fn partial_application_closure_in_resource_attribute() {
    // Closure variable used in resource attribute via pipe
    let input = r#"
        let dash_join = join("-")
        let bucket = aws.s3_bucket {
            name = ["my", "bucket"] |> dash_join()
        }
    "#;
    let mut parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    resolve_resource_refs(
        &mut parsed,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        parsed.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("my-bucket".into())))
    );
}

#[test]
fn partial_application_closure_direct_call_in_resource_attribute() {
    // Closure variable used in resource attribute via direct call
    let input = r#"
        let dash_join = join("-")
        let bucket = aws.s3_bucket {
            name = dash_join(["my", "bucket"])
        }
    "#;
    let mut parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    resolve_resource_refs(
        &mut parsed,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        parsed.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("my-bucket".into())))
    );
}

#[test]
fn forward_reference_parsed_as_resource_ref() {
    // Issue #866: Forward references should be resolved as ResourceRef,
    // not silently left as a plain string.
    let input = r#"
        let subnet = awscc.ec2.Subnet {
            vpc_id     = vpc.vpc_id
            cidr_block = "10.0.1.0/24"
        }

        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 2);

    let subnet = &result.resources[0];
    // Forward reference vpc.vpc_id should be a ResourceRef, not a plain String
    crate::assert_differ_eq!(
        subnet.get_attr("vpc_id"),
        Some(&Value::resource_ref(
            "vpc".to_string(),
            "vpc_id".to_string(),
            vec![]
        )),
        "Forward reference should be parsed as ResourceRef, got: {:?}",
        subnet.get_attr("vpc_id")
    );
}

#[test]
fn forward_reference_resolve_works() {
    // Issue #866: parse_and_resolve should work with forward references
    let input = r#"
        let subnet = awscc.ec2.Subnet {
            vpc_id     = vpc.vpc_id
            cidr_block = "10.0.1.0/24"
        }

        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }
    "#;

    // parse_and_resolve should not error on forward references
    let result = parse_and_resolve(input);
    assert!(
        result.is_ok(),
        "parse_and_resolve should succeed with forward references, got: {:?}",
        result.err()
    );
}

#[test]
fn forward_reference_unused_binding_detection() {
    // Forward-referenced bindings should be detected as used
    let input = r#"
        let subnet = awscc.ec2.Subnet {
            vpc_id     = vpc.vpc_id
            cidr_block = "10.0.1.0/24"
        }

        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }
    "#;

    let authored = crate::config_loader::AuthoredBindingView::parse_source(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let unused = crate::validation::check_unused_bindings(&authored);
    // vpc is referenced by subnet, so should NOT be unused
    assert!(
        !unused.contains(&"vpc".to_string()),
        "vpc should not be unused, but check_unused_bindings returned: {:?}",
        unused
    );
}

#[test]
fn forward_reference_in_nested_value() {
    // Forward references inside list/map values should also be resolved
    let input = r#"
        let subnet = awscc.ec2.Subnet {
            vpc_id     = vpc.vpc_id
            cidr_block = "10.0.1.0/24"
            tags = [{ vpc_ref = vpc.vpc_id }]
        }

        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[0];
    // Check nested reference in list > map
    if let Some(Value::Concrete(ConcreteValue::List(items))) = subnet.get_attr("tags") {
        if let Some(Value::Concrete(ConcreteValue::Map(map))) = items.first() {
            crate::assert_differ_eq!(
                map.get("vpc_ref"),
                Some(&Value::resource_ref(
                    "vpc".to_string(),
                    "vpc_id".to_string(),
                    vec![]
                )),
                "Nested forward reference should be resolved"
            );
        } else {
            panic!("Expected map in tags list");
        }
    } else {
        panic!("Expected tags to be a list");
    }
}

#[test]
fn forward_reference_chained_three_parts() {
    // Issue #1259: chained forward references parse as ResourceRef
    // values with a field path.
    let input = r#"
        let subnet = awscc.ec2.Subnet {
            vpc_id     = vpc.encryption_specification.status
            cidr_block = "10.0.1.0/24"
        }

        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[0];
    crate::assert_differ_eq!(
        subnet.get_attr("vpc_id"),
        Some(&Value::resource_ref(
            "vpc".to_string(),
            "encryption_specification".to_string(),
            vec!["status".to_string()]
        )),
        "Chained forward reference should be parsed as ResourceRef with field_path"
    );
}

#[test]
fn forward_reference_chained_four_parts() {
    // Issue #1259: deep chained forward references parse as ResourceRef
    // values with multiple field path entries.
    let input = r#"
        let subnet = awscc.ec2.Subnet {
            vpc_id     = vpc.config.deep.nested
            cidr_block = "10.0.1.0/24"
        }

        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[0];
    crate::assert_differ_eq!(
        subnet.get_attr("vpc_id"),
        Some(&Value::resource_ref(
            "vpc".to_string(),
            "config".to_string(),
            vec!["deep".to_string(), "nested".to_string()]
        )),
        "Deep chained forward reference should have multiple field_path entries"
    );
}

#[test]
fn duplicate_let_binding_resource_produces_error() {
    // Issue #915: Duplicate let bindings should produce an error,
    // not silently overwrite the first binding.
    let input = r#"
        let rt = awscc.ec2.RouteTable {
            vpc_id = "vpc-123"
        }

        let rt = awscc.ec2.RouteTable {
            vpc_id = "vpc-456"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "Duplicate let binding 'rt' should produce an error, but parsing succeeded: {:?}",
        result.unwrap()
    );
    let err = result.unwrap_err();
    let ParseError::Leaf(ParseErrorLeaf::DuplicateBinding { name, line }) = &err else {
        panic!("Expected DuplicateBinding error, got: {err}");
    };
    assert_eq!(name, "rt");
    assert_eq!(
        *line, 6,
        "Duplicate binding should report the line of the second 'let rt', got line {line}"
    );

    let err_str = err.to_string();
    assert!(
        err_str.contains("Duplicate") && err_str.contains("rt"),
        "Error should mention duplicate binding 'rt', got: {err_str}"
    );
}

#[test]
fn duplicate_let_binding_variable_produces_error() {
    // Issue #915: Duplicate variable bindings should also produce an error.
    let input = r#"
        let region = aws.Region.ap_northeast_1
        let region = aws.Region.us_east_1
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "Duplicate let binding 'region' should produce an error, but parsing succeeded: {:?}",
        result.unwrap()
    );
    let err = result.unwrap_err();
    let ParseError::Leaf(ParseErrorLeaf::DuplicateBinding { name, line }) = &err else {
        panic!("Expected DuplicateBinding error, got: {err}");
    };
    assert_eq!(name, "region");
    assert_eq!(
        *line, 3,
        "Duplicate binding should report the line of the second 'let region', got line {line}"
    );

    let err_str = err.to_string();
    assert!(
        err_str.contains("Duplicate") && err_str.contains("region"),
        "Error should mention duplicate binding 'region', got: {err_str}"
    );
}

#[test]
fn distinct_let_bindings_are_accepted() {
    // Sanity check: different binding names should work fine
    let input = r#"
        let rt1 = awscc.ec2.RouteTable {
            vpc_id = "vpc-123"
        }

        let rt2 = awscc.ec2.RouteTable {
            vpc_id = "vpc-456"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_ok(),
        "Distinct let bindings should parse successfully, got: {:?}",
        result.err()
    );
    assert_eq!(result.unwrap().resources.len(), 2);
}

#[test]
fn parse_error_has_internal_error_variant() {
    // Verify the InternalError variant exists and formats correctly
    let err = ParseError::Leaf(ParseErrorLeaf::InternalError {
        expected: "identifier".to_string(),
        context: "provider block".to_string(),
    });
    let msg = err.to_string();
    assert!(
        msg.contains("expected identifier in provider block"),
        "InternalError should format with expected and context, got: {msg}"
    );
}

#[test]
fn parse_slash_slash_comment_standalone() {
    let input = r#"
        // This is a C-style comment
        provider aws {
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.providers.len(), 1);
    assert_eq!(result.providers[0].name, "aws");
}

#[test]
fn parse_slash_slash_comment_inline() {
    let input = r#"
        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"  // inline comment
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.0.0.0/16".into()
        )))
    );
}

#[test]
fn parse_mixed_comment_styles() {
    let input = r#"
        # shell-style comment
        // C-style comment
        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"  // inline C-style
            tags = { Name = "main" }    # inline shell-style
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.0.0.0/16".into()
        )))
    );
}

#[test]
fn parse_block_comment_single_line() {
    let input = r#"
        /* single line block comment */
        provider aws {
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.providers.len(), 1);
    assert_eq!(result.providers[0].name, "aws");
}

#[test]
fn parse_block_comment_multi_line() {
    let input = r#"
        /*
          Multi-line block comment.
          All content is ignored by the parser.
        */
        provider aws {
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.providers.len(), 1);
    assert_eq!(result.providers[0].name, "aws");
}

#[test]
fn parse_block_comment_nested() {
    let input = r#"
        /* outer
          /* inner comment */
          still commented out
        */
        provider aws {
            region = aws.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.providers.len(), 1);
    assert_eq!(result.providers[0].name, "aws");
}

#[test]
fn parse_block_comment_inline() {
    let input = r#"
        let vpc = awscc.ec2.Vpc {
            cidr_block = /* inline block comment */ "10.0.0.0/16"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.0.0.0/16".into()
        )))
    );
}

#[test]
fn parse_block_comment_with_all_comment_styles() {
    let input = r#"
        # shell-style comment
        // C-style comment
        /* block comment */
        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"  // inline C-style
            tags = { Name = "main" }    # inline shell-style
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
}

#[test]
fn parse_provider_block_defers_non_literal_default_tags() {
    // `tags.tags` is a ResourceRef into a module-call binding — the parser
    // cannot inline-resolve it (the module hasn't been loaded yet), so the
    // value must travel through the resolver pass. Without deferral, the
    // legacy peel pattern dropped this silently into an empty default_tags.
    let input = r#"
        let st = use { source = "./modules/standard-tags" }

        let tags = st {
          environment = "dev"
        }

        provider awscc {
          source       = "github.com/carina-rs/carina-provider-awscc"
          revision     = "main"
          default_tags = tags.tags
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let pc = &parsed.providers[0];

    assert!(
        pc.default_tags.is_empty(),
        "default_tags must stay empty until the post-resolver finalize step \
         resolves `tags.tags`"
    );
    assert!(
        pc.unresolved_attributes.contains_key("default_tags"),
        "non-literal default_tags must be deferred into unresolved_attributes, \
         not dropped"
    );
}

#[test]
fn provider_block_undefined_let_reference_flagged() {
    // `nonexistent.tags` is a ResourceRef (bare identifiers without field
    // access parse to Value::Concrete(ConcreteValue::String) per parser/expressions/primary.rs and
    // are intentionally not scope-checked). The `.tags` access is what
    // upgrades the value into a ResourceRef whose root must resolve.
    let input = r#"
        provider awscc {
          source       = "github.com/carina-rs/carina-provider-awscc"
          revision     = "main"
          default_tags = nonexistent.tags
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let errs = check_identifier_scope(&parsed);
    assert!(
        errs.iter().any(|e| format!("{e}").contains("nonexistent")),
        "expected UndefinedIdentifier for `nonexistent`, got: {errs:?}"
    );
}

#[test]
fn finalize_provider_configs_promotes_resolved_default_tags() {
    // After parse + resolve, a non-literal `default_tags = some_let.field`
    // must end up resolved into the typed `default_tags` field, with
    // `unresolved_attributes` drained.
    let input = r#"
        let shared = { region = "ap-northeast-1", env = "dev" }

        provider awscc {
          source       = "github.com/carina-rs/carina-provider-awscc"
          revision     = "main"
          default_tags = shared
        }
    "#;

    // `let shared = { ... }` is inlined by the parser at parse time, so
    // `default_tags = shared` reaches the literal-Map peel directly and
    // `unresolved_attributes` stays empty in this single-file test. The
    // genuine ResourceRef path (`default_tags = mod.tags`) needs a
    // multi-file fixture and is covered by Task 5 (#2751).
    let parsed = parse_and_resolve(input).unwrap();
    let pc = &parsed.providers[0];

    assert!(
        pc.unresolved_attributes.is_empty(),
        "finalize must drain unresolved_attributes; got: {:?}",
        pc.unresolved_attributes
    );
    crate::assert_differ_eq!(
        pc.default_tags.get("region").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String(
            "ap-northeast-1".into()
        ))),
        "resolved default_tags must contain the literal map's entries; got: {:?}",
        pc.default_tags
    );
    crate::assert_differ_eq!(
        pc.default_tags.get("env").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("dev".into()))),
    );
}

#[test]
fn finalize_provider_configs_resolves_resource_ref_default_tags() {
    // The genuine target shape: `default_tags = binding.attr` where the
    // attribute is itself a literal map. The deferred ResourceRef must be
    // resolved by `resolve_resource_refs` before `finalize_provider_configs`
    // promotes it.
    let input = r#"
        let cfg = aws.s3.Bucket {
          name = "x"
          tags = { Project = "carina-rs", Env = "dev" }
        }

        provider awscc {
          source       = "github.com/carina-rs/carina-provider-awscc"
          revision     = "main"
          default_tags = cfg.tags
        }
    "#;

    let parsed = parse_and_resolve(input).unwrap();
    let pc = &parsed.providers[0];

    assert!(
        pc.unresolved_attributes.is_empty(),
        "finalize must drain unresolved_attributes; got: {:?}",
        pc.unresolved_attributes
    );
    crate::assert_differ_eq!(
        pc.default_tags.get("Project").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("carina-rs".into()))),
        "ResourceRef default_tags must resolve to the referenced map; got: {:?}",
        pc.default_tags
    );
    crate::assert_differ_eq!(
        pc.default_tags.get("Env").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("dev".into()))),
    );
}

#[test]
fn finalize_provider_configs_rejects_non_map_default_tags() {
    // `default_tags = "not a map"` must surface as a typed error after
    // finalize, instead of silently producing an empty map.
    let input = r#"
        let bad = "not a map"

        provider awscc {
          source       = "github.com/carina-rs/carina-provider-awscc"
          revision     = "main"
          default_tags = bad
        }
    "#;

    let err = parse_and_resolve(input).unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("default_tags"),
        "error must mention default_tags; got: {msg}"
    );
}

#[test]
fn resolve_provider_attributes_with_remote_substitutes_upstream_refs() {
    // carina#3182: a ResourceRef nested inside provider attributes
    // (e.g. `assume_role = { role_arn = upstream.arn }`) must be
    // substituted from `remote_bindings` before the attributes cross
    // the WASM provider boundary.
    use crate::parser::resolve_provider_attributes_with_remote;

    let input = r#"
        let mgmt = upstream_state { source = "../mgmt" }

        provider aws {
          source = "github.com/carina-rs/carina-provider-aws"
          revision = "main"
          region = "ap-northeast-1"
          assume_role = {
            role_arn = mgmt.role_arn
            session_name = "downstream"
          }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // Pre-check: the ref survives parsing nested inside the assume_role map.
    let pre = parsed.providers[0]
        .attributes
        .get("assume_role")
        .unwrap()
        .as_public()
        .unwrap()
        .as_value();
    match pre {
        Value::Concrete(ConcreteValue::Map(m)) => match m.get("role_arn").unwrap() {
            Value::Deferred(DeferredValue::ResourceRef { path }) => {
                assert_eq!(path.binding(), "mgmt");
                assert_eq!(path.attribute(), "role_arn");
            }
            other => panic!("expected ResourceRef pre-resolve, got: {other:?}"),
        },
        other => panic!("expected Map for assume_role, got: {other:?}"),
    }

    // Build a `remote_bindings` shape mirroring what `load_upstream_states`
    // produces at plan/apply time.
    let parsed = cross_deferred_for_resolution_seam(parsed);
    let mut mgmt_attrs: HashMap<String, crate::resource::ExpandedValue> = HashMap::new();
    mgmt_attrs.insert(
        "role_arn".to_string(),
        crate::resource::ExpandedValue::Concrete(crate::resource::ExpandedConcreteValue::String(
            "arn:aws:iam::123456789012:role/writer".into(),
        )),
    );
    let mut remote: HashMap<String, HashMap<String, crate::resource::ExpandedValue>> =
        HashMap::new();
    remote.insert("mgmt".to_string(), mgmt_attrs);

    let expanded = parsed
        .clone()
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("provider config must contain no parser placeholders");
    let resolved = crate::validation::deferred_types::with_session_for_test(
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            resolve_provider_attributes_with_remote(
                &expanded,
                &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
                session,
                &crate::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .expect("resolve must succeed");

    let assume_role = resolved
        .iter()
        .next()
        .unwrap()
        .attributes()
        .get("assume_role")
        .unwrap()
        .as_value();
    let crate::resource::ExpandedValue::Concrete(crate::resource::ExpandedConcreteValue::Map(m)) =
        assume_role
    else {
        panic!("expected Map for assume_role post-resolve, got: {assume_role:?}");
    };
    crate::assert_differ_eq!(
        m.get("role_arn"),
        Some(&crate::resource::ExpandedValue::Concrete(
            crate::resource::ExpandedConcreteValue::String(
                "arn:aws:iam::123456789012:role/writer".into()
            ),
        )),
        "role_arn must be substituted from remote_bindings; got: {m:?}",
    );
    crate::assert_differ_eq!(
        m.get("session_name"),
        Some(&crate::resource::ExpandedValue::Concrete(
            crate::resource::ExpandedConcreteValue::String("downstream".into()),
        )),
        "literal sibling must be preserved",
    );

    let GenericValue::Concrete(crate::resource::ConcreteValue::Map(raw)) = parsed.providers[0]
        .attributes
        .get("assume_role")
        .unwrap()
        .as_public()
        .unwrap()
        .as_value()
    else {
        panic!("expected raw provider map to remain intact");
    };
    assert!(
        matches!(
            raw.get("role_arn"),
            Some(GenericValue::Deferred(
                GenericDeferredValue::ResourceRef { .. }
            ))
        ),
        "resolution must not create a second mutable source of truth in parsed.providers"
    );
}

#[test]
fn resolve_provider_attributes_with_remote_rejects_unknown_refs() {
    // A value carrying the `ResolvedProviderConfigs` capability must not
    // contain a deferred provider reference. Missing remote state is
    // therefore an error at the resolution seam, not later at provider
    // construction (carina#3845).
    use crate::parser::resolve_provider_attributes_with_remote;

    let input = r#"
        let mgmt = upstream_state { source = "../mgmt" }

        provider aws {
          source = "github.com/carina-rs/carina-provider-aws"
          revision = "main"
          region = "ap-northeast-1"
          assume_role = {
            role_arn = mgmt.role_arn
          }
        }
    "#;

    let parsed = cross_deferred_for_resolution_seam(
        parse(
            input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap(),
    )
    .into_expanded(
        &crate::schema::SchemaRegistry::new(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("provider config must contain no parser placeholders");
    let empty: HashMap<String, HashMap<String, crate::resource::ExpandedValue>> = HashMap::new();

    let error = crate::validation::deferred_types::with_session_for_test(
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            resolve_provider_attributes_with_remote(
                &parsed,
                &crate::upstream_exports::remote_bindings_for_test(empty.clone()),
                session,
                &crate::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .expect_err("resolved provider configs must reject a missing binding");

    let message = error.to_string();
    assert!(message.contains("assume_role"), "{message}");
    assert!(message.contains("mgmt.role_arn"), "{message}");
}

#[test]
fn resolve_provider_attributes_with_remote_uses_sibling_user_functions() {
    use crate::config_loader::parse_directory;
    use crate::parser::resolve_provider_attributes_with_remote;

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("helpers.crn"),
        "fn provider_region() { 'ap-northeast-1' }",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("provider.crn"),
        r#"provider mock {
  source = "carina-rs/mock"
  region = provider_region()
}"#,
    )
    .unwrap();

    let parsed = crate::validation::deferred_types::with_session_for_test(
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            crate::module_resolver::resolve_modules_with_providerless_config(
                parse_directory(
                    &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
                    &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .unwrap(),
                &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
                session,
                &crate::schema::SchemaRegistry::new(),
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("provider config crosses the module-resolution seam")
        },
    )
    .into_expanded(
        &crate::schema::SchemaRegistry::new(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("provider config must contain no parser placeholders");
    let resolved = crate::validation::deferred_types::with_session_for_test(
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            resolve_provider_attributes_with_remote(
                &parsed,
                &std::collections::BTreeMap::new(),
                session,
                &crate::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .expect("provider attributes should use the merged user-function scope");
    crate::assert_differ_eq!(
        resolved.as_provider_configs()[0]
            .attributes
            .get("region")
            .map(|value| value.as_public().unwrap().as_value()),
        Some(&crate::resource::ExpandedValue::Concrete(
            crate::resource::ExpandedConcreteValue::String("ap-northeast-1".into()),
        )),
    );
}

#[test]
fn resolve_provider_attributes_with_remote_preserves_function_call_line() {
    use crate::config_loader::parse_directory;
    use crate::parser::{ProviderConfigResolutionError, resolve_provider_attributes_with_remote};

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("helpers.crn"),
        "fn bad_region() { upper(1) }",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("provider.crn"),
        r#"provider mock {
  source = "carina-rs/mock"
  region = bad_region()
}"#,
    )
    .unwrap();

    let parsed = crate::validation::deferred_types::with_session_for_test(
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            crate::module_resolver::resolve_modules_with_providerless_config(
                parse_directory(
                    &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
                    &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .unwrap(),
                &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
                session,
                &crate::schema::SchemaRegistry::new(),
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("provider config crosses the module-resolution seam")
        },
    )
    .into_expanded(
        &crate::schema::SchemaRegistry::new(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("provider config must contain no parser placeholders");
    let error = crate::validation::deferred_types::with_session_for_test(
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            resolve_provider_attributes_with_remote(
                &parsed,
                &std::collections::BTreeMap::new(),
                session,
                &crate::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .expect_err("invalid sibling function should fail at the authored provider call");
    let ProviderConfigResolutionError::Parse(ParseError::Located { path, error }) = error else {
        panic!("expected an authored expression error, got {error:?}")
    };
    assert_eq!(path, tmp.path().join("helpers.crn"));
    let ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line, .. }) = *error else {
        panic!("expected an authored expression error, got {error:?}")
    };
    assert_eq!(line, 1, "function body line must not be replaced by 0");
}

#[test]
fn provider_default_tags_require_known_values_in_live_and_saved_configs() {
    use crate::parser::resolve_provider_attributes_with_remote;
    let parsed = parse(
        "let mgmt = upstream_state { source = '../mgmt' }\nprovider aws { default_tags = { Owner = mgmt.owner } }",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    ).unwrap();
    let remote: HashMap<String, HashMap<String, crate::resource::ExpandedValue>> = HashMap::new();

    let parsed = cross_deferred_for_resolution_seam(parsed)
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("provider config must contain no parser placeholders");
    let error = crate::validation::deferred_types::with_session_for_test(
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            resolve_provider_attributes_with_remote(
                &parsed,
                &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
                session,
                &crate::parser::PreReadProviderSecrets::new([]),
            )
        },
    )
    .unwrap_err();
    assert!(matches!(error,
        ProviderConfigResolutionError::Invariant(ProviderConfigInvariantError::UnresolvedAttribute { attribute, .. })
            if attribute == "default_tags.Owner"
    ));
    let encoded = serde_json::to_value(&parsed.providers).unwrap();
    let decoded: SavedProviderConfigs = serde_json::from_value(encoded).unwrap();
    let error = ResolvedProviderConfigs::try_from(decoded).unwrap_err();
    assert!(
        matches!(error, ProviderConfigInvariantError::UnresolvedAttribute { attribute, .. }
        if attribute == "default_tags.Owner")
    );
}

#[test]
fn saved_plan_provider_configs_require_fully_resolved_attributes() {
    let parsed = parse(
        r#"
            let mgmt = upstream_state { source = "../mgmt" }
            provider aws {
                assume_role = { role_arn = mgmt.role_arn }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    let json = serde_json::to_string(&parsed.providers).unwrap();
    let saved: SavedProviderConfigs = serde_json::from_str(&json).unwrap();
    let error = ResolvedProviderConfigs::try_from(saved)
        .expect_err("a saved plan must not mint resolved configs from deferred values");

    assert!(
        matches!(
            &error,
            ProviderConfigInvariantError::UnresolvedAttribute { .. }
        ),
        "unexpected validation error: {error}"
    );
    assert!(error.to_string().contains("assume_role"));
}

#[test]
fn saved_plan_provider_configs_accept_fully_resolved_attributes() {
    let parsed = parse(
        r#"
            provider aws {
                region = "ap-northeast-1"
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    let json = serde_json::to_string(&parsed.providers).unwrap();
    let saved: SavedProviderConfigs = serde_json::from_str(&json).unwrap();
    let resolved = ResolvedProviderConfigs::try_from(saved)
        .expect("literal saved-plan config must be accepted");

    crate::assert_differ_eq!(
        resolved
            .iter()
            .next()
            .unwrap()
            .attributes()
            .get("region")
            .map(|value| value.as_value()),
        Some(&crate::resource::ExpandedValue::Concrete(
            crate::resource::ExpandedConcreteValue::String("ap-northeast-1".into()),
        ))
    );
}

#[test]
fn provider_config_carries_unresolved_attributes_field() {
    use crate::parser::ast::ProviderConfig;

    let pc: ProviderConfig<ParserPlaceholder, RelativeBindingName> = ProviderConfig {
        name: "awscc".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    };
    assert!(pc.unresolved_attributes.is_empty());
}

#[test]
fn parse_provider_block_with_default_tags() {
    let input = r#"
        provider awscc {
            region = awscc.Region.ap_northeast_1
            default_tags = {
                Environment = "production"
                Team        = "platform"
                ManagedBy   = "carina"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.providers.len(), 1);
    assert_eq!(result.providers[0].name, "awscc");
    // default_tags should be extracted from attributes
    assert!(!result.providers[0].attributes.contains_key("default_tags"));
    assert_eq!(result.providers[0].default_tags.len(), 3);
    crate::assert_differ_eq!(
        result.providers[0]
            .default_tags
            .get("Environment")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("production".into())))
    );
    crate::assert_differ_eq!(
        result.providers[0]
            .default_tags
            .get("Team")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("platform".into())))
    );
    crate::assert_differ_eq!(
        result.providers[0]
            .default_tags
            .get("ManagedBy")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("carina".into())))
    );
}

#[test]
fn parse_provider_block_without_default_tags() {
    let input = r#"
        provider awscc {
            region = awscc.Region.ap_northeast_1
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.providers.len(), 1);
    assert!(result.providers[0].default_tags.is_empty());
}

#[test]
fn parse_provider_block_with_source_and_version() {
    let input = r#"
        provider mock {
            source = "github.com/carina-rs/carina-provider-mock"
            version = "0.1.0"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.providers.len(), 1);

    let provider = &parsed.providers[0];
    assert_eq!(provider.name, "mock");
    assert_eq!(
        provider.source.as_ref().map(ToString::to_string),
        Some("github.com/carina-rs/carina-provider-mock".to_string())
    );
    assert_eq!(provider.version.as_ref().unwrap().raw, "0.1.0");
    // source and version should NOT be in attributes
    assert!(!provider.attributes.contains_key("source"));
    assert!(!provider.attributes.contains_key("version"));
}

fn parse_typed_provider_source(source: &str) -> crate::provider_source::ProviderSource {
    let input = format!("provider test {{\n    source = '{source}'\n    version = '0.1.0'\n}}");
    parse(
        &input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap()
    .providers[0]
        .source
        .clone()
        .expect("provider source should be extracted")
}

#[test]
fn parse_provider_block_classifies_supported_source_shapes() {
    use crate::provider_source::ProviderSource;

    for source in [
        "carina-rs/awscc",
        "registry.example.com/ns/name",
        "github.com/o/r",
        "file:///x.wasm",
    ] {
        assert_eq!(
            parse_typed_provider_source(source),
            source.parse::<ProviderSource>().unwrap()
        );
    }
}

#[test]
fn parse_provider_block_rejects_invalid_source_shapes() {
    for source in ["a/b/c/d", "/x"] {
        let input = format!("provider test {{ source = '{source}' }}");
        let error = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("invalid provider source must fail at the parser boundary");
        assert!(
            error.to_string().contains("Invalid source format"),
            "unexpected error for {source}: {error}"
        );
    }
}

#[test]
fn invalid_provider_source_reports_attribute_line_and_provider() {
    let input = "provider awscc {\n  region = 'ap-northeast-1'\n\n  source = 'a/b/c/d'\n}";

    let error = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("invalid provider source must report its authored line");

    match error {
        ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line, message }) => {
            assert_eq!(line, 4);
            assert!(
                message.starts_with("Provider 'awscc': Invalid source format: a/b/c/d"),
                "{message}"
            );
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn provider_loading_attributes_reject_values_that_would_be_silently_dropped() {
    let cases = [
        (
            "source",
            "env(\"CARINA_TEST_PROVIDER_SOURCE_MUST_BE_LITERAL_3958\")",
        ),
        ("source", "\"carina-rs/${missing}\""),
        ("source", "42"),
        ("version", "\"0.${missing}\""),
        ("version", "42"),
        ("revision", "\"main-${missing}\""),
        ("revision", "42"),
    ];

    for (attribute, value) in cases {
        let input = format!("provider test {{\n  {attribute} = {value}\n}}");
        let error = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("provider loading attribute must be a plain string literal");

        match error {
            ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line, message }) => {
                assert_eq!(line, 2, "unexpected line for {attribute} = {value}");
                assert_eq!(
                    message,
                    format!("Provider 'test': '{attribute}' must be a string literal")
                );
            }
            other => panic!("unexpected error for {attribute} = {value}: {other}"),
        }
    }
}

fn assert_provider_loading_attribute_requires_literal(input: &str, attribute: &str, line: usize) {
    let context = ProviderContext::new(crate::EnvironmentSnapshot::new([(
        "PROBE_VER".to_string(),
        "0.1.0".into(),
    )]));
    let error = parse(input, &context)
        .expect_err("provider loading attributes must reject evaluated strings");
    match error {
        ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line: actual_line,
            message,
        }) => {
            assert_eq!(actual_line, line, "{input}");
            assert_eq!(
                message,
                format!("Provider 'mock': '{attribute}' must be a string literal"),
                "{input}",
            );
        }
        other => panic!("unexpected error for {input}: {other}"),
    }
}

#[test]
fn provider_version_v2_rejects_same_file_variable() {
    assert_provider_loading_attribute_requires_literal(
        "let v = \"0.1.0\"\nprovider mock {\n  version = v\n}\n",
        "version",
        3,
    );
}

#[test]
fn provider_version_v3_rejects_aliased_variable() {
    assert_provider_loading_attribute_requires_literal(
        "let a = \"0.1.0\"\nlet b = a\nprovider mock {\n  version = b\n}\n",
        "version",
        4,
    );
}

#[test]
fn provider_version_v4_rejects_user_function() {
    assert_provider_loading_attribute_requires_literal(
        "fn v() { \"0.1.0\" }\nprovider mock {\n  version = v()\n}\n",
        "version",
        3,
    );
}

#[test]
fn provider_version_v5_rejects_environment_function() {
    assert_provider_loading_attribute_requires_literal(
        "fn v() { env('PROBE_VER') }\nprovider mock {\n  version = v()\n}\n",
        "version",
        3,
    );
}

#[test]
fn provider_revision_r1_rejects_same_file_variable() {
    assert_provider_loading_attribute_requires_literal(
        "let r = \"abc123\"\nprovider mock {\n  revision = r\n}\n",
        "revision",
        3,
    );
}

#[test]
fn provider_revision_r2_rejects_user_function() {
    assert_provider_loading_attribute_requires_literal(
        "fn r() { \"abc123\" }\nprovider mock {\n  revision = r()\n}\n",
        "revision",
        3,
    );
}

#[test]
fn provider_loading_attributes_reject_secret_calls_before_literal_checks() {
    for attribute in ["source", "version", "revision"] {
        for expression in ["secret('LOADING_CANARY')", "decrypt('LOADING_CANARY')"] {
            let mut context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
            context.decryptor = Some(std::sync::Arc::new(|_, _| {
                panic!("a provider loading header must not invoke the decryptor")
            }));
            let input = format!("provider mock {{\n  {attribute} = {expression}\n}}\n");
            let error = parse(&input, &context).expect_err("configuration secret position");
            let message = error.to_string();
            assert!(
                message.contains("[secret-position] secret() and decrypt() cannot be used in provider or backend configuration."),
                "{attribute}: {message}",
            );
            assert!(!message.contains("must be a string literal"), "{message}");
            assert!(!message.contains("LOADING_CANARY"), "{message}");
            assert_eq!(
                error.secret_position_report().unwrap().findings()[0]
                    .location()
                    .span()
                    .start_line(),
                2,
            );
        }
    }
}

#[test]
fn provider_loading_projection_preserves_metadata_and_instance_identity() {
    let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = parse(
        "provider mock { source = 'example/mock' version = '^1.0' region = 'public' default_tags = { Team = 'core' } }\nlet secondary = provider mock { region = 'other' }\n",
        &context,
    ).unwrap();
    for config in &parsed.providers {
        let loading: ProviderLoadingConfig = config.loading_projection();
        assert_eq!(loading.name(), config.name);
        assert_eq!(loading.binding(), config.binding.as_deref());
        assert_eq!(loading.source(), config.source.as_ref());
        assert_eq!(loading.version(), config.version.as_ref());
        assert_eq!(loading.revision(), config.revision.as_deref());
        assert_eq!(loading.is_default(), config.is_default());
        assert_eq!(
            crate::provider::ProviderInstanceKey::from(&loading),
            crate::provider::ProviderInstanceKey::from(config),
        );
    }
    let parsed = parse("provider mock { revision = 'main' }", &context).unwrap();
    assert_eq!(
        parsed.providers[0].loading_projection().revision(),
        Some("main")
    );
}

// guard: unchanged by case C
#[test]
fn provider_version_rejects_sibling_file_variable_with_attribute_line() {
    let directory = tempfile::tempdir().unwrap();
    for (name, source) in [
        ("providers.crn", "provider mock {\n  version = v\n}\n"),
        ("vars.crn", "let v = \"0.1.0\"\n"),
    ] {
        std::fs::write(directory.path().join(name), source).unwrap();
    }
    let result = crate::config_loader::load_configuration_with_config(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        &crate::schema::SchemaRegistry::new(),
    );
    let Err(error) = result else {
        panic!("a sibling variable must not become a literal loading attribute")
    };
    assert!(
        error.ends_with(
            "providers.crn: Invalid expression at line 2: Provider 'mock': 'version' must be a string literal"
        ),
        "{error}",
    );
}

#[test]
fn provider_source_serde_uses_validated_string_wire_form() {
    use crate::provider_source::ProviderSource;

    let sources = [
        "file:///x.wasm",
        "github.com/o/r",
        "carina-rs/awscc",
        "registry.example.com/ns/name",
    ]
    .map(|source| source.parse::<ProviderSource>().unwrap());

    for source in sources {
        let json = serde_json::to_string(&source).unwrap();
        assert_eq!(json, format!("\"{source}\""));
        assert_eq!(
            serde_json::from_str::<ProviderSource>(&json).unwrap(),
            source
        );
    }
    assert_eq!(
        serde_json::to_string(&"carina-rs/awscc".parse::<ProviderSource>().unwrap()).unwrap(),
        "\"carina-rs/awscc\""
    );
    assert!(serde_json::from_str::<ProviderSource>("\"a/b/c/d\"").is_err());
}

#[test]
fn parse_provider_block_without_source() {
    let input = r#"
        provider awscc {
            region = awscc.Region.ap_northeast_1
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let provider = &parsed.providers[0];
    assert!(provider.source.is_none());
    assert!(provider.version.is_none());
}

#[test]
fn parse_provider_block_with_version_constraint() {
    let input = r#"
        provider mock {
            source = "github.com/carina-rs/carina-provider-mock"
            version = "~0.5.0"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let provider = &parsed.providers[0];
    let vc = provider.version.as_ref().unwrap();
    assert_eq!(vc.raw, "~0.5.0");
    assert!(vc.matches("0.5.3").unwrap());
    assert!(!vc.matches("0.6.0").unwrap());
}

#[test]
fn parse_provider_block_with_invalid_version_constraint() {
    let input = r#"
        provider mock {
            source = "github.com/carina-rs/carina-provider-mock"
            version = "not-valid"
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
}

#[test]
fn parse_provider_block_with_revision() {
    let input = r#"
        provider mock {
            source = "github.com/carina-rs/carina-provider-mock"
            revision = "feature-branch"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.providers.len(), 1);

    let provider = &parsed.providers[0];
    assert_eq!(provider.name, "mock");
    assert_eq!(
        provider.source.as_ref().map(ToString::to_string),
        Some("github.com/carina-rs/carina-provider-mock".to_string())
    );
    assert_eq!(provider.revision.as_deref(), Some("feature-branch"));
    assert!(provider.version.is_none());
    assert!(!provider.attributes.contains_key("revision"));
}

#[test]
fn parse_provider_block_with_revision_sha() {
    let input = r#"
        provider mock {
            source = "github.com/carina-rs/carina-provider-mock"
            revision = "abc123def456"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let provider = &parsed.providers[0];
    assert_eq!(provider.revision.as_deref(), Some("abc123def456"));
}

#[test]
fn parse_provider_block_version_and_revision_mutually_exclusive() {
    let input = r#"
        provider mock {
            source = "github.com/carina-rs/carina-provider-mock"
            version = "0.1.0"
            revision = "main"
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("mutually exclusive"),
        "Error should mention mutual exclusivity, got: {err}"
    );
}

#[test]
fn resolve_resource_refs_with_argument_parameters() {
    let input = r#"
        arguments {
            cidr_block: String
            subnet_cidr: String
            az: String
        }

        let vpc = awscc.ec2.Vpc {
            cidr_block = cidr_block
        }

        let subnet = awscc.ec2.Subnet {
            vpc_id = vpc.vpc_id
            cidr_block = subnet_cidr
            availability_zone = az
        }

        attributes {
            vpc_id: awscc.ec2.Vpc = vpc.vpc_id
        }
    "#;

    // parse_and_resolve should succeed without "Undefined variable" errors
    let result = parse_and_resolve(input);
    assert!(result.is_ok(), "Expected Ok, got: {:?}", result.err());

    let parsed = result.unwrap();
    assert_eq!(parsed.resources.len(), 2); // allow: direct — fixture test inspection
    assert_eq!(parsed.arguments.len(), 3);
}

#[test]
fn parse_let_binding_module_call() {
    let input = r#"
        let web_tier = use { source = "./modules/web_tier" }

        let web = web_tier {
            vpc = "vpc-123"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.module_calls.len(), 1);

    let call = &result.module_calls[0];
    assert_eq!(call.module_name, "web_tier");
    assert_eq!(call.binding_name.as_deref(), Some("web"));
    crate::assert_differ_eq!(
        call.argument("vpc").and_then(ModuleArgument::value),
        Some(&Value::Concrete(ConcreteValue::String("vpc-123".into())))
    );
}

#[test]
fn module_call_ids_are_equal_across_independent_reparses() {
    let input = "let module = use { source = './module' }\nlet call = module {}\n";
    let path = std::path::Path::new("/tmp/project/main.crn");

    let first = parse_file(
        input,
        path,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("first parse");
    let second = parse_file(
        input,
        path,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("second parse");

    assert_eq!(first.module_calls[0].id(), second.module_calls[0].id());
}

#[test]
fn module_call_ids_distinguish_files_and_authored_spans() {
    let input = "let module = use { source = './module' }\nmodule {}\nmodule {}\n";
    let first_file = parse_file(
        input,
        std::path::Path::new("/tmp/project/first.crn"),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("first file");
    let second_file = parse_file(
        input,
        std::path::Path::new("/tmp/project/second.crn"),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("second file");

    assert_ne!(
        first_file.module_calls[0].id(),
        first_file.module_calls[1].id()
    );
    assert_ne!(
        first_file.module_calls[0].id(),
        second_file.module_calls[0].id()
    );
}

#[test]
fn parse_module_call_binding_enables_resource_ref() {
    // After `let web = web_tier { ... }`, `web.security_group` should
    // resolve as ResourceRef.
    let input = r#"
        let web_tier = use { source = "./modules/web_tier" }

        let web = web_tier {
            vpc = "vpc-123"
        }

        let sg = awscc.ec2.SecurityGroup {
            group_description = "test"
            group_name = web.security_group
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let sg = &result.resources[0];
    crate::assert_differ_eq!(
        sg.get_attr("group_name"),
        Some(&Value::resource_ref(
            "web".to_string(),
            "security_group".to_string(),
            vec![]
        ))
    );
}

#[test]
fn parse_string_interpolation_simple() {
    let input = r#"
        let env = "prod"
        let vpc = aws.ec2.Vpc {
            name = "vpc-${env}"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    crate::assert_differ_eq!(
        vpc.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("vpc-prod".into())))
    );
}

#[test]
fn parse_string_interpolation_multiple_exprs() {
    let input = r#"
        let env = "prod"
        let region = "us-east-1"
        let vpc = aws.ec2.Vpc {
            name = "vpc-${env}-${region}"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    crate::assert_differ_eq!(
        vpc.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "vpc-prod-us-east-1".into()
        )))
    );
}

#[test]
fn parse_string_interpolation_with_resource_ref() {
    let input = r#"
        let vpc = aws.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }
        let subnet = aws.ec2.Subnet {
            name = "subnet-${vpc.vpc_id}"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[1];
    crate::assert_differ_eq!(
        subnet.get_attr("name"),
        Some(&Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("subnet-".into()),
            InterpolationPart::Expr(Value::resource_ref(
                "vpc".to_string(),
                "vpc_id".to_string(),
                vec![]
            )),
        ])))
    );
}

#[test]
fn parse_string_no_interpolation() {
    // Strings without ${} should remain as plain Value::Concrete(ConcreteValue::String)
    let input = r#"
        let vpc = aws.ec2.Vpc {
            name = "my-vpc"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    crate::assert_differ_eq!(
        vpc.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("my-vpc".into())))
    );
}

#[test]
fn parse_string_dollar_without_brace() {
    // A $ not followed by { should be literal
    let input = r#"
        let vpc = aws.ec2.Vpc {
            name = "price$100"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    crate::assert_differ_eq!(
        vpc.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("price$100".into())))
    );
}

#[test]
fn parse_string_escaped_interpolation() {
    // \${ should be literal ${
    let input = r#"
        let vpc = aws.ec2.Vpc {
            name = "literal\${expr}"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    crate::assert_differ_eq!(
        vpc.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "literal${expr}".into()
        )))
    );
}

#[test]
fn parse_empty_interpolation_accepted_as_unknown() {
    // `${}` mid-edit must NOT abort parsing — instead it is stamped as
    // `Value::Deferred(DeferredValue::Placeholder(EmptyInterpolation))` so other diagnostics in the
    // file (sibling let bindings, type mismatches, etc.) keep running.
    // See #2480 — pre-fix, this input rejected the entire AST with
    // `expected primary` and made every let binding appear undefined.
    let input = r#"
        let bucket = aws.s3.Bucket {
            name = "arn:${}:root"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("empty `${}` must parse, not abort");
    let bucket = &result.resources[0];
    let attr = bucket.get_attr("name").expect("name attr");
    let parts = match attr {
        Value::Deferred(DeferredValue::Interpolation(parts)) => parts,
        other => panic!(
            "expected Value::Deferred(DeferredValue::Interpolation), got {:?}",
            other
        ),
    };
    let has_empty = parts.iter().any(|p| {
        matches!(
            p,
            crate::resource::InterpolationPart::Expr(Value::Deferred(DeferredValue::Placeholder(
                ParserPlaceholder::EmptyInterpolation { .. }
            )))
        )
    });
    assert!(
        has_empty,
        "expected an InterpolationPart::Expr(Value::Deferred(DeferredValue::Placeholder(EmptyInterpolation))) in the parsed parts; got {:?}",
        parts
    );
}

#[test]
fn parse_whitespace_only_interpolation_accepted_as_unknown() {
    // `${ }` (only whitespace inside) must also be accepted, not just
    // the zero-char `${}` shape. The grammar's `inline_ws*` covers
    // space and tab; both stamp the same `EmptyInterpolation` marker.
    let input = "
        let bucket = aws.s3.Bucket {
            name = \"arn:${ \t  \t}:root\"
        }
    ";

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("`${  }` (whitespace-only) must parse, not abort");
    let bucket = &result.resources[0];
    let attr = bucket.get_attr("name").expect("name attr");
    let parts = match attr {
        Value::Deferred(DeferredValue::Interpolation(parts)) => parts,
        other => panic!(
            "expected Value::Deferred(DeferredValue::Interpolation), got {:?}",
            other
        ),
    };
    let has_empty = parts.iter().any(|p| {
        matches!(
            p,
            crate::resource::InterpolationPart::Expr(Value::Deferred(DeferredValue::Placeholder(
                ParserPlaceholder::EmptyInterpolation { .. }
            )))
        )
    });
    assert!(
        has_empty,
        "whitespace-only `${{}}` must stamp EmptyInterpolation; got {:?}",
        parts
    );
}

#[test]
fn empty_interpolation_retains_authored_file_and_original_range() {
    let input = "let a = \"x${}\"\nlet b = <<EOT\nprefix ${}\nEOT\n";
    let source_file = std::path::Path::new("locations.crn");
    let parsed = parse_file(
        input,
        source_file,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("empty interpolations must retain parser provenance");

    let location = |name: &str| {
        let mut locations = Vec::new();
        parsed
            .variables
            .get(name)
            .map(|value| value.as_value())
            .unwrap_or_else(|| panic!("missing variable {name}"))
            .visit_placeholders(&mut |placeholder, _| {
                if let ParserPlaceholder::EmptyInterpolation { source } = placeholder
                    && let Some((file, range)) = source.authored_location()
                {
                    locations.push((file.to_path_buf(), range));
                }
            });
        assert_eq!(locations.len(), 1, "expected one location for {name}");
        locations.pop().expect("one collected location")
    };

    let (file, inline) = location("a");
    assert_eq!(file, source_file);
    assert_eq!(inline.start_line(), 1);
    assert_eq!(inline.start_column(), 11);
    assert_eq!(inline.end_line(), 1);
    assert_eq!(inline.end_column(), 14);

    let (file, heredoc) = location("b");
    assert_eq!(file, source_file);
    assert_eq!(heredoc.start_line(), 3);
    assert_eq!(heredoc.start_column(), 8);
    assert_eq!(heredoc.end_line(), 3);
    assert_eq!(heredoc.end_column(), 11);
}

#[test]
fn parse_interpolation_expression_uses_ordinary_whitespace_rules() {
    let spaced = parse(
        r#"let value = "x-${join('-', ['a'])}""#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("whitespace between interpolation function arguments must parse");
    let compact = parse(
        r#"let value = "x-${join('-',['a'])}""#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("compact interpolation must parse");
    let commented = parse(
        r#"let value = "x-${join('-', /* elements */ ['a'])}""#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("comments between interpolation expression tokens must parse");

    crate::assert_differ_eq!(
        spaced.variables.get("value").map(|value| value.as_value()),
        compact.variables.get("value").map(|value| value.as_value()),
        "whitespace inside an interpolation expression must not change its value"
    );
    crate::assert_differ_eq!(
        commented
            .variables
            .get("value")
            .map(|value| value.as_value()),
        compact.variables.get("value").map(|value| value.as_value()),
        "comments inside an interpolation expression must not change its value"
    );
}

#[test]
fn parse_interpolation_expression_allows_spaced_operators_and_arguments() {
    let spaced = parse(
        r#"let value = "x-${ ['a', 'b'] |> join('-') }""#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("ordinary expression spacing inside interpolation must parse");
    let compact = parse(
        r#"let value = "x-${['a','b']|>join('-')}""#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("compact operator expression inside interpolation must parse");

    crate::assert_differ_eq!(
        spaced.variables.get("value").map(|value| value.as_value()),
        compact.variables.get("value").map(|value| value.as_value())
    );
}

#[test]
fn parse_interpolation_allows_normal_trivia_at_non_empty_edges() {
    let compact = parse(
        "let x = 'a'\nlet value = \"x-${x}\"",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("compact interpolation must parse");

    for (input, description) in [
        (
            "let x = 'a'\nlet value = \"x-${ x }\"",
            "spaces around an interpolation expression",
        ),
        (
            "let x = 'a'\nlet value = \"x-${\nx\n}\"",
            "newlines around an interpolation expression",
        ),
        (
            "let x = 'a'\nlet value = \"x-${x // trailing comment\n}\"",
            "a line comment after an interpolation expression",
        ),
    ] {
        let parsed = parse(
            input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap_or_else(|error| panic!("{description} must parse: {error}"));
        crate::assert_differ_eq!(
            parsed.variables.get("value").map(|value| value.as_value()),
            compact.variables.get("value").map(|value| value.as_value()),
            "{description} must not change the interpolation value"
        );
    }
}

#[test]
fn parse_interpolation_allows_newlines_inside_expression() {
    let multiline = parse(
        "let value = \"x-${join('-',\n    ['a'])}\"",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a newline between interpolation function arguments must parse");
    let compact = parse(
        r#"let value = "x-${join('-',['a'])}""#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("compact interpolation must parse");

    crate::assert_differ_eq!(
        multiline
            .variables
            .get("value")
            .map(|value| value.as_value()),
        compact.variables.get("value").map(|value| value.as_value())
    );

    let multiline_nested_brace = parse(
        "let value = \"x-${{value = 'a'\n}.value}\"",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a newline before a nested expression brace must not look like edge trivia");
    let compact_nested_brace = parse(
        r#"let value = "x-${{value = 'a'}.value}""#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("compact nested-brace interpolation must parse");
    crate::assert_differ_eq!(
        multiline_nested_brace
            .variables
            .get("value")
            .map(|value| value.as_value()),
        compact_nested_brace
            .variables
            .get("value")
            .map(|value| value.as_value())
    );
}

#[test]
fn parse_interpolation_rejects_multiline_empty_body() {
    for input in ["let value = \"x-${\n}\"", "let value = \"x-${ \n }\""] {
        assert!(
            parse(
                input,
                &ProviderContext::new(crate::EnvironmentSnapshot::empty())
            )
            .is_err(),
            "an empty interpolation that spans a newline must be rejected: {input:?}"
        );
    }
}

#[test]
fn parse_interpolation_rejects_comment_only_body() {
    assert!(
        parse(
            "let value = \"${ /* c */ }\"",
            &ProviderContext::new(crate::EnvironmentSnapshot::empty())
        )
        .is_err(),
        "a comment without an expression must not satisfy interpolation_expr"
    );
}

#[test]
fn parse_interpolation_line_comment_consumes_closing_syntax_to_newline() {
    let commented = parse(
        "let x = 'a'\nlet value = \"${x # c }\"\n}\"",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("the interpolation must close on the line after a line comment");
    let compact = parse(
        "let x = 'a'\nlet value = \"${x}\"",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("compact interpolation must parse");

    crate::assert_differ_eq!(
        commented
            .variables
            .get("value")
            .map(|value| value.as_value()),
        compact.variables.get("value").map(|value| value.as_value())
    );
}

#[test]
fn parse_heredoc_inside_multiline_interpolation() {
    let heredoc = parse(
        "let value = \"x-${join('-',\n  [<<EOT\nhello\nEOT\n  ])}\"",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a heredoc expression inside a multiline interpolation must parse");
    let compact = parse(
        "let value = \"x-${join('-', ['hello'])}\"",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("compact equivalent must parse");

    crate::assert_differ_eq!(
        heredoc.variables.get("value").map(|value| value.as_value()),
        compact.variables.get("value").map(|value| value.as_value())
    );
}

#[test]
fn parse_heredoc_interpolation_is_confined_to_one_physical_body_line() {
    for body in ["${\n  name\n}", "${join(\"-\", [name])}", "${ name # c }"] {
        let input = format!("let name = 'value'\nlet value = <<EOT\n{body}\nEOT\n");
        assert!(
            parse(
                &input,
                &ProviderContext::new(crate::EnvironmentSnapshot::empty())
            )
            .is_err(),
            "heredoc interpolation body must follow preprocessed string rules: {body:?}"
        );
    }
}

#[test]
fn parse_heredoc_backslash_does_not_escape_interpolation() {
    let parsed = parse(
        "let name = 'value'\nlet value = <<EOT\n\\${name}\nEOT\n",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a backslash before `${name}` must not suppress heredoc interpolation");

    crate::assert_differ_eq!(
        parsed.variables.get("value").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("\\value".into())))
    );
}

#[test]
fn parse_empty_interpolation_does_not_break_sibling_bindings() {
    // The whole file's other let bindings stay accessible — concretely,
    // a binding declared after the empty `${}` line still appears in
    // the resulting resource set. Pre-fix the parse error short-
    // circuited everything past the offending line.
    let input = r#"
        let bucket = aws.s3.Bucket {
            name = "arn:${}:root"
        }
        let vpc = aws.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("must parse");
    let resource_names: Vec<&str> = result
        .resources
        .iter()
        .map(|r| {
            r.binding
                .as_ref()
                .map(|binding| binding.as_str())
                .unwrap_or("")
        })
        .collect();
    assert!(
        resource_names.contains(&"bucket") && resource_names.contains(&"vpc"),
        "both let-bound resources must survive an empty `${{}}`; got: {:?}",
        resource_names
    );
}

#[test]
fn parse_string_interpolation_with_bool() {
    let input = r#"
        let vpc = aws.ec2.Vpc {
            name = "enabled-${true}"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    crate::assert_differ_eq!(
        vpc.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "enabled-true".into()
        )))
    );
}

#[test]
fn parse_string_interpolation_with_number() {
    let input = r#"
        let vpc = aws.ec2.Vpc {
            name = "port-${8080}"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    crate::assert_differ_eq!(
        vpc.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("port-8080".into())))
    );
}

#[test]
fn parse_string_interpolation_only_expr() {
    // String with only interpolation, no literal parts
    let input = r#"
        let name = "prod"
        let vpc = aws.ec2.Vpc {
            tag = "${name}"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    crate::assert_differ_eq!(
        vpc.get_attr("tag"),
        Some(&Value::Concrete(ConcreteValue::String("prod".into())))
    );
}

#[test]
fn parse_local_let_binding_in_resource_block() {
    let input = r#"
        let subnet = awscc.ec2.Subnet {
            let name = "my-subnet"
            cidr_block = "10.0.1.0/24"
            tag_name = name
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[0];

    // Local let binding should NOT appear in attributes
    assert!(!subnet.attributes.contains_key("name"));

    // The local binding value should be resolved in subsequent attributes
    crate::assert_differ_eq!(
        subnet.get_attr("tag_name"),
        Some(&Value::Concrete(ConcreteValue::String("my-subnet".into())))
    );
    crate::assert_differ_eq!(
        subnet.get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.0.1.0/24".into()
        )))
    );
}

#[test]
fn parse_local_let_binding_with_interpolation() {
    let input = r#"
        let env = "prod"
        let subnet = awscc.ec2.Subnet {
            let name = "app-${env}"
            cidr_block = "10.0.1.0/24"
            tag_name = name
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[0];

    // Local binding should resolve outer scope variable in interpolation.
    crate::assert_differ_eq!(
        subnet.get_attr("tag_name"),
        Some(&Value::Concrete(ConcreteValue::String("app-prod".into())))
    );
}

#[test]
fn parse_local_let_binding_chain() {
    let input = r#"
        let subnet = awscc.ec2.Subnet {
            let prefix = "app"
            let name = "${prefix}-subnet"
            cidr_block = "10.0.1.0/24"
            tag_name = name
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[0];

    // Chained local bindings should resolve correctly.
    crate::assert_differ_eq!(
        subnet.get_attr("tag_name"),
        Some(&Value::Concrete(ConcreteValue::String("app-subnet".into())))
    );

    // Local bindings should NOT appear in attributes
    assert!(!subnet.attributes.contains_key("prefix"));
    assert!(!subnet.attributes.contains_key("name"));
}

#[test]
fn parse_local_let_binding_with_function_call() {
    let input = r#"
        let subnet = awscc.ec2.Subnet {
            let name = "my-subnet"
            cidr_block = "10.0.1.0/24"
            tag_name = upper(name)
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[0];

    // Local binding used inside function call
    crate::assert_differ_eq!(
        subnet.get_attr("tag_name"),
        Some(&Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::upper,
            args: vec![
                Value::Concrete(ConcreteValue::String("my-subnet".into()))
                    .try_into()
                    .unwrap()
            ],
            source_line: (0).into(),
        }))
    );
}

#[test]
fn parse_local_let_binding_in_anonymous_resource() {
    let input = r#"
        awscc.ec2.Subnet {
            let name = "my-subnet"
            cidr_block = "10.0.1.0/24"
            tag_name = name
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[0];

    // Local let binding should work in anonymous resources too
    assert!(!subnet.attributes.contains_key("name"));
    crate::assert_differ_eq!(
        subnet.get_attr("tag_name"),
        Some(&Value::Concrete(ConcreteValue::String("my-subnet".into())))
    );
}

#[test]
fn parse_local_let_binding_in_nested_block() {
    let input = r#"
        let subnet = awscc.ec2.Subnet {
            let env = "prod"
            cidr_block = "10.0.1.0/24"
            tags {
                Name = env
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[0];

    // Local binding should be visible in nested blocks
    if let Some(Value::Concrete(ConcreteValue::List(tags_list))) = subnet.get_attr("tags") {
        if let Some(Value::Concrete(ConcreteValue::Map(tags))) = tags_list.first() {
            crate::assert_differ_eq!(
                tags.get("Name"),
                Some(&Value::Concrete(ConcreteValue::String("prod".into())))
            );
        } else {
            panic!("Expected Map in tags list");
        }
    } else {
        panic!("Expected tags attribute as List");
    }
}

#[test]
fn parse_for_expression_over_list() {
    let input = r#"
        let subnets = for az in ["ap-northeast-1a", "ap-northeast-1c"] {
            awscc.ec2.Subnet {
                availability_zone = az
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    // for expression expands to individual resources at parse time
    assert_eq!(result.resources.len(), 2);

    // Resources should be addressed as subnets['ap-northeast-1a'] and subnets['ap-northeast-1c']
    assert_eq!(
        result.resources[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        "subnets['ap-northeast-1a']"
    );
    assert_eq!(
        result.resources[1]
            .id
            .identity_str()
            .expect("resolved identity"),
        "subnets['ap-northeast-1c']"
    );

    // Each resource should have the loop variable substituted
    crate::assert_differ_eq!(
        result.resources[0].get_attr("availability_zone"),
        Some(&Value::Concrete(ConcreteValue::String(
            "ap-northeast-1a".into()
        )))
    );
    crate::assert_differ_eq!(
        result.resources[1].get_attr("availability_zone"),
        Some(&Value::Concrete(ConcreteValue::String(
            "ap-northeast-1c".into()
        )))
    );
}

#[test]
fn parse_for_expression_with_index() {
    let input = r#"
        let subnets = for (i, az) in ["ap-northeast-1a", "ap-northeast-1c"] {
            awscc.ec2.Subnet {
                availability_zone = az
                cidr_block = cidr_subnet("10.0.0.0/16", 8, i)
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 2);

    assert_eq!(
        result.resources[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        "subnets[0]"
    );
    assert_eq!(
        result.resources[1]
            .id
            .identity_str()
            .expect("resolved identity"),
        "subnets[1]"
    );

    // Check index variable is substituted
    if let Some(Value::Deferred(DeferredValue::FunctionCall { args, .. })) =
        result.resources[0].get_attr("cidr_block")
    {
        crate::assert_differ_eq!(
            args[2].walker_value(),
            &Value::Concrete(ConcreteValue::Int(0))
        );
    } else {
        panic!("Expected FunctionCall for cidr_block");
    }

    if let Some(Value::Deferred(DeferredValue::FunctionCall { args, .. })) =
        result.resources[1].get_attr("cidr_block")
    {
        crate::assert_differ_eq!(
            args[2].walker_value(),
            &Value::Concrete(ConcreteValue::Int(1))
        );
    } else {
        panic!("Expected FunctionCall for cidr_block");
    }
}

#[test]
fn parse_for_expression_over_map() {
    let input = r#"
        let cidrs = {
            prod    = "10.0.0.0/16"
            staging = "10.1.0.0/16"
        }

        let networks = for name, cidr in cidrs {
            awscc.ec2.Vpc {
                cidr_block = cidr
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 2);

    // Map iteration produces map-keyed addresses in canonical dot
    // form (#1903) — both keys here are identifier-safe.
    let names: Vec<&str> = result
        .resources
        .iter()
        .map(|r| r.id.identity_str().expect("resolved identity"))
        .collect();
    assert!(names.contains(&"networks.prod"));
    assert!(names.contains(&"networks.staging"));
}

#[test]
fn eager_for_expansion_assigns_distinct_list_and_map_addresses() {
    let list = parse(
        r#"
            let resources = for name in ["alpha", "beta"] {
                mock.test.resource { name = name }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let list_ids: Vec<_> = list
        .resources
        .iter()
        .map(|resource| resource.id.identity_str().unwrap())
        .collect();
    assert_eq!(list_ids, ["resources.alpha", "resources.beta"]);
    assert_ne!(list.resources[0].id, list.resources[1].id);

    let map = parse(
        r#"
            let names = {
                first  = "alpha"
                second = "beta"
            }
            let resources = for key, name in names {
                mock.test.resource { name = name }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let map_ids: Vec<_> = map
        .resources
        .iter()
        .map(|resource| resource.id.identity_str().unwrap())
        .collect();
    assert!(map_ids.contains(&"resources.first"));
    assert!(map_ids.contains(&"resources.second"));
    assert_ne!(map.resources[0].id, map.resources[1].id);
}

#[test]
fn parse_for_expression_with_local_binding() {
    let input = r#"
        let subnets = for (i, az) in ["ap-northeast-1a", "ap-northeast-1c"] {
            let cidr = cidr_subnet("10.0.0.0/16", 8, i)
            awscc.ec2.Subnet {
                cidr_block = cidr
                availability_zone = az
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 2);

    // Local binding should be resolved within each iteration
    if let Some(Value::Deferred(DeferredValue::FunctionCall { name, args, .. })) =
        result.resources[0].get_attr("cidr_block")
    {
        assert_eq!(name, "cidr_subnet");
        crate::assert_differ_eq!(
            args[2].walker_value(),
            &Value::Concrete(ConcreteValue::Int(0))
        );
    } else {
        panic!("Expected FunctionCall for cidr_block");
    }
}

#[test]
fn parse_for_expression_with_module_call() {
    let input = r#"
        let web = use { source = "modules/web" }

        let envs = {
            prod    = "10.0.0.0/16"
            staging = "10.1.0.0/16"
        }

        let webs = for name, cidr in envs {
            web { vpc_cidr = cidr }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // for expression with module call should produce module calls, not resources
    assert_eq!(result.module_calls.len(), 2);

    // Module calls have canonical dot-form binding names (#1903) —
    // both keys here are identifier-safe.
    let binding_names: Vec<&str> = result
        .module_calls
        .iter()
        .map(|c| c.binding_name.as_deref().unwrap())
        .collect();
    assert!(binding_names.contains(&"webs.prod"));
    assert!(binding_names.contains(&"webs.staging"));

    // Each module call should have the loop variable substituted in arguments
    for call in &result.module_calls {
        assert_eq!(call.module_name, "web");
        assert!(call.contains_argument("vpc_cidr"));
    }

    // Verify the argument values are the substituted loop values
    let prod_call = result
        .module_calls
        .iter()
        .find(|c| c.binding_name.as_deref() == Some("webs.prod"))
        .unwrap();
    crate::assert_differ_eq!(
        prod_call
            .argument("vpc_cidr")
            .and_then(ModuleArgument::value),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.0.0.0/16".into()
        )))
    );

    let staging_call = result
        .module_calls
        .iter()
        .find(|c| c.binding_name.as_deref() == Some("webs.staging"))
        .unwrap();
    crate::assert_differ_eq!(
        staging_call
            .argument("vpc_cidr")
            .and_then(ModuleArgument::value),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.1.0.0/16".into()
        )))
    );
}

#[test]
fn parse_for_expression_with_module_call_over_list() {
    let input = r#"
        let web = use { source = "modules/web" }

        let webs = for cidr in ["10.0.0.0/16", "10.1.0.0/16"] {
            web { vpc_cidr = cidr }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // for expression with module call over list
    assert_eq!(result.module_calls.len(), 2);
    assert_eq!(result.resources.len(), 0);

    assert_eq!(
        result.module_calls[0].binding_name.as_deref(),
        Some("webs['10.0.0.0/16']")
    );
    assert_eq!(
        result.module_calls[1].binding_name.as_deref(),
        Some("webs['10.1.0.0/16']")
    );

    crate::assert_differ_eq!(
        result.module_calls[0]
            .argument("vpc_cidr")
            .and_then(ModuleArgument::value),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.0.0.0/16".into()
        )))
    );
    crate::assert_differ_eq!(
        result.module_calls[1]
            .argument("vpc_cidr")
            .and_then(ModuleArgument::value),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.1.0.0/16".into()
        )))
    );

    assert_eq!(
        result.module_calls[0].source_span(),
        result.module_calls[1].source_span(),
        "for iterations retain the authored body span",
    );
    assert_ne!(
        result.module_calls[0].id(),
        result.module_calls[1].id(),
        "the parser expansion discriminator must distinguish iterations",
    );
}

#[test]
fn test_chained_field_access_two_levels() {
    // a.b.c should parse as ResourceRef with binding_name="a", attribute_name="b", field_path=["c"]
    let input = r#"
        let vpc = awscc.ec2.Vpc {
            name = "test-vpc"
        }

        awscc.ec2.Subnet {
            name = "test-subnet"
            vpc_id = vpc.network.vpc_id
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[1];
    let vpc_id = subnet.get_attr("vpc_id").expect("vpc_id attribute");
    match vpc_id {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            let binding_name = path.binding();
            let attribute_name = path.attribute();
            let field_path = path.leading_field_path();
            assert_eq!(binding_name, "vpc");
            assert_eq!(attribute_name, "network");
            assert_eq!(field_path, vec!["vpc_id"]);
        }
        other => panic!("Expected ResourceRef with field_path, got {:?}", other),
    }
}

#[test]
fn test_chained_field_access_three_levels() {
    // a.b.c.d should parse as ResourceRef with binding_name="a", attribute_name="b", field_path=["c", "d"]
    let input = r#"
        let web = awscc.ec2.Vpc {
            name = "test"
        }

        awscc.ec2.Subnet {
            name = "test-subnet"
            vpc_id = web.output.network.vpc_id
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = &result.resources[1];
    let vpc_id = subnet.get_attr("vpc_id").expect("vpc_id attribute");
    match vpc_id {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            let binding_name = path.binding();
            let attribute_name = path.attribute();
            let field_path = path.leading_field_path();
            assert_eq!(binding_name, "web");
            assert_eq!(attribute_name, "output");
            assert_eq!(field_path, vec!["network", "vpc_id"]);
        }
        other => panic!("Expected ResourceRef with field_path, got {:?}", other),
    }
}

#[test]
fn parse_index_access_with_integer() {
    // subnets[0].subnet_id should parse as ResourceRef with binding_name="subnets[0]"
    let input = r#"
        let subnets = for (_, az) in ["ap-northeast-1a", "ap-northeast-1c"] {
            awscc.ec2.Subnet {
                availability_zone = az
            }
        }

        awscc.ec2.RouteTable {
            name = "test"
            subnet_id = subnets[0].subnet_id
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let rt = result.resources.last().expect("route_table resource");
    let subnet_id = rt.get_attr("subnet_id").expect("subnet_id attribute");
    match subnet_id {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            let binding_name = path.binding();
            let attribute_name = path.attribute();
            let field_path = path.leading_field_path();
            assert_eq!(binding_name, "subnets[0]");
            assert_eq!(attribute_name, "subnet_id");
            assert!(field_path.is_empty());
        }
        other => panic!("Expected ResourceRef, got {:?}", other),
    }
}

#[test]
fn parse_index_access_with_string_key() {
    // `networks["prod"].vpc_id` parses as a ResourceRef whose binding
    // name is the canonical dot form `networks.prod` (#1903) — the
    // index-access syntax with an identifier-safe string key
    // collapses to the same address that `for`-iteration emits.
    let input = r#"
        let cidrs = {
            prod    = "10.0.0.0/16"
            staging = "10.1.0.0/16"
        }

        let networks = for name, cidr in cidrs {
            awscc.ec2.Vpc {
                cidr_block = cidr
            }
        }

        awscc.ec2.Subnet {
            name = "test"
            vpc_id = networks["prod"].vpc_id
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = result.resources.last().expect("subnet resource");
    let vpc_id = subnet.get_attr("vpc_id").expect("vpc_id attribute");
    match vpc_id {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            let binding_name = path.binding();
            let attribute_name = path.attribute();
            let field_path = path.leading_field_path();
            assert_eq!(binding_name, "networks.prod");
            assert_eq!(attribute_name, "vpc_id");
            assert!(field_path.is_empty());
        }
        other => panic!("Expected ResourceRef, got {:?}", other),
    }
}

#[test]
fn parse_index_access_with_chained_fields() {
    // webs["prod"].security_group.id should parse with field_path
    let input = r#"
        let cidrs = {
            prod    = "10.0.0.0/16"
            staging = "10.1.0.0/16"
        }

        let webs = for name, cidr in cidrs {
            awscc.ec2.Vpc {
                cidr_block = cidr
            }
        }

        awscc.ec2.Subnet {
            name = "test"
            sg_id = webs["prod"].security_group.id
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = result.resources.last().expect("subnet resource");
    let sg_id = subnet.get_attr("sg_id").expect("sg_id attribute");
    match sg_id {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            let binding_name = path.binding();
            let attribute_name = path.attribute();
            let field_path = path.leading_field_path();
            assert_eq!(binding_name, "webs.prod");
            assert_eq!(attribute_name, "security_group");
            assert_eq!(field_path, vec!["id"]);
        }
        other => panic!("Expected ResourceRef with field_path, got {:?}", other),
    }
}

#[test]
fn parse_subscript_after_field_access_with_integer() {
    // `orgs.accounts[0]` — subscript after `binding.field`. Issue #2318.
    let input = r#"
        let orgs = upstream_state { source = "../organizations" }

        awscc.ec2.Subnet {
            name = "test"
            cidr_block = orgs.accounts[0]
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = result.resources.last().expect("subnet");
    let value = subnet.get_attr("cidr_block").expect("cidr_block");
    match value {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            assert_eq!(path.binding(), "orgs");
            assert_eq!(path.attribute(), "accounts");
            assert!(path.leading_field_path().is_empty());
            assert_eq!(
                path.trailing_subscripts(),
                [crate::resource::Subscript::Int { index: 0 }]
            );
            assert_eq!(path.to_dot_string(), "orgs.accounts[0]");
        }
        other => panic!("Expected ResourceRef with subscript, got {:?}", other),
    }
}

#[test]
fn parse_subscript_after_field_access_with_string_key() {
    // `orgs.accounts["alpha"]` — subscript after `binding.field`. Issue #2318.
    let input = r#"
        let orgs = upstream_state { source = "../organizations" }

        awscc.ec2.Subnet {
            name = "test"
            cidr_block = orgs.accounts["alpha"]
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = result.resources.last().expect("subnet");
    let value = subnet.get_attr("cidr_block").expect("cidr_block");
    match value {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            assert_eq!(path.binding(), "orgs");
            assert_eq!(path.attribute(), "accounts");
            assert!(path.leading_field_path().is_empty());
            assert_eq!(
                path.trailing_subscripts(),
                [crate::resource::Subscript::Str {
                    key: "alpha".into()
                }]
            );
            assert_eq!(path.to_dot_string(), "orgs.accounts['alpha']");
        }
        other => panic!("Expected ResourceRef with subscript, got {:?}", other),
    }
}

#[test]
fn parse_chained_subscripts_after_field_access() {
    // `orgs.matrix[0][1]` — multiple subscripts after field access.
    // The shape check relies on the AST exposing them in source order.
    let input = r#"
        let orgs = upstream_state { source = "../organizations" }

        awscc.ec2.Subnet {
            name = "test"
            cidr_block = orgs.matrix[0][1]
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = result.resources.last().expect("subnet");
    let value = subnet.get_attr("cidr_block").expect("cidr_block");
    match value {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            assert_eq!(path.binding(), "orgs");
            assert_eq!(path.attribute(), "matrix");
            assert!(path.leading_field_path().is_empty());
            assert_eq!(
                path.trailing_subscripts(),
                [
                    crate::resource::Subscript::Int { index: 0 },
                    crate::resource::Subscript::Int { index: 1 },
                ]
            );
        }
        other => panic!("Expected ResourceRef, got {:?}", other),
    }
}

#[test]
fn parse_negative_subscript_is_rejected() {
    // `orgs.accounts[-1]` — the DSL has no `[-1]` "from end" semantic.
    // Rejecting at parse time avoids the validator passing and the
    // resolver silently falling back to an unresolved ref.
    let input = r#"
        let orgs = upstream_state { source = "../organizations" }

        awscc.ec2.Subnet {
            name = "test"
            cidr_block = orgs.accounts[-1]
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{:?}", err);
    assert!(
        msg.contains("non-negative"),
        "expected non-negative rejection, got: {msg}"
    );
}

#[test]
fn parse_field_after_subscript_after_field_is_accepted() {
    // `a.b[0].c` — chained index-then-field access (carina#3025).
    // The grammar accepts any mix of `.field` / `[idx]` continuations
    // and the AST stores them as an ordered `Vec<PathSegment>`, so
    // source order survives end-to-end.
    let input = r#"
        let orgs = upstream_state { source = "../organizations" }

        awscc.ec2.Subnet {
            name = "test"
            cidr_block = orgs.accounts[0].id
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = result.resources.last().expect("subnet");
    let value = subnet.get_attr("cidr_block").expect("cidr_block");
    match value {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            use crate::resource::{PathSegment, Subscript};
            assert_eq!(path.binding(), "orgs");
            assert_eq!(path.attribute(), "accounts");
            assert_eq!(
                path.segments(),
                &[
                    PathSegment::Subscript {
                        index: Subscript::Int { index: 0 }
                    },
                    PathSegment::Field {
                        name: "id".to_string()
                    },
                ]
            );
        }
        other => panic!("expected ResourceRef, got: {other:?}"),
    }
}

#[test]
fn parse_subscript_after_nested_field_access() {
    // `orgs.account.accounts[0]` — subscript after a multi-level field
    // chain. Should populate both `field_path` and `subscripts`.
    let input = r#"
        let orgs = upstream_state { source = "../organizations" }

        awscc.ec2.Subnet {
            name = "test"
            cidr_block = orgs.account.accounts[0]
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = result.resources.last().expect("subnet");
    let value = subnet.get_attr("cidr_block").expect("cidr_block");
    match value {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            assert_eq!(path.binding(), "orgs");
            assert_eq!(path.attribute(), "account");
            assert_eq!(path.leading_field_path(), vec!["accounts"]);
            assert_eq!(
                path.trailing_subscripts(),
                [crate::resource::Subscript::Int { index: 0 }]
            );
        }
        other => panic!("Expected ResourceRef, got {:?}", other),
    }
}

#[test]
fn parse_import_block() {
    let input = r#"
        import {
            to = awscc.ec2.Vpc "main-vpc"
            id = "vpc-0abc123def456"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.state_blocks.len(), 1);
    match &result.state_blocks[0] {
        StateBlock::Import { to, to_span: _, id } => {
            assert_eq!(to.provider, "awscc");
            assert_eq!(to.resource_type, "ec2.Vpc");
            assert_eq!(to.name_str(), "main-vpc");
            crate::assert_differ_eq!(
                id,
                &Value::Concrete(ConcreteValue::String("vpc-0abc123def456".into()))
            );
        }
        other => panic!("Expected Import, got {:?}", other),
    }
}

#[test]
fn parse_import_block_preserves_interpolation_segments() {
    // carina#3329: a `"${X.attr}|literal"`-shaped `id` in an `import`
    // block must keep the `${...}` segment as a deferred `Expr` part,
    // so the plan-time resolver can either resolve it to a concrete
    // string or preserve the deferred expression for display. Pre-#3329
    // the parser collapsed the `id` to a `String` and silently
    // dropped every `${...}` segment, presenting a partially-
    // substituted literal (`"|literal"`) as if it were a real cloud
    // identifier.
    let input = r#"
        let management_route53 = upstream_state {
            source = "../management/route53"
        }

        import {
            to = aws.route53.RecordSet "r.delegation_ns"
            id = "${management_route53.apex_zone_id}|registry-dev.carina-rs.dev|NS"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.state_blocks.len(), 1);
    match &result.state_blocks[0] {
        StateBlock::Import { id, .. } => match id {
            Value::Deferred(DeferredValue::Interpolation(parts)) => {
                // Three parts expected: ${...} expr, "|registry-dev.carina-rs.dev|" literal, "NS" literal.
                // After canonicalization adjacent literals may merge, so check structurally:
                let has_expr = parts
                    .iter()
                    .any(|p| matches!(p, InterpolationPart::Expr(_)));
                assert!(
                    has_expr,
                    "expected an `Expr` part for `${{management_route53.apex_zone_id}}`, got {:?}",
                    parts
                );
                let literal_concat: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        InterpolationPart::Literal(s) => Some(s.expose_plaintext()),
                        InterpolationPart::Expr(_) => None,
                    })
                    .collect();
                assert!(
                    literal_concat.contains("|registry-dev.carina-rs.dev|NS"),
                    "expected literal segments to retain `|registry-dev.carina-rs.dev|NS`, got {:?}",
                    parts
                );
            }
            other => panic!(
                "expected Value::Deferred(Interpolation) for interpolated import id, got {:?}",
                other
            ),
        },
        other => panic!("Expected Import, got {:?}", other),
    }
}

#[test]
fn parse_removed_block() {
    let input = r#"
        removed {
            from = awscc.ec2.Vpc "legacy-vpc"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.state_blocks.len(), 1);
    match &result.state_blocks[0] {
        StateBlock::Removed { from } => {
            assert_eq!(from.provider, "awscc");
            assert_eq!(from.resource_type, "ec2.Vpc");
            assert_eq!(from.name_str(), "legacy-vpc");
        }
        other => panic!("Expected Removed, got {:?}", other),
    }
}

#[test]
fn double_quoted_state_block_address_decodes_escapes() {
    let input = r#"
        removed {
            from = awscc.ec2.Vpc "legacy-\"vpc"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let StateBlock::Removed { from } = &result.state_blocks[0] else {
        panic!("expected removed block");
    };
    assert_eq!(from.name_str(), r#"legacy-"vpc"#);
}

#[test]
fn state_block_address_rejects_interpolation() {
    let input = r#"
        removed {
            from = awscc.ec2.Vpc "legacy-${name}"
        }
    "#;

    let error = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("interpolation has no meaning in a state block address");
    assert!(
        error.to_string().contains("interpolation is not allowed"),
        "unexpected error: {error}"
    );
}

#[test]
fn empty_removed_identity_reports_its_source_line_and_reason_once() {
    let input = r#"
removed { from = mock.test.resource "" }
"#;

    let error = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("an empty removed-block identity must be rejected");

    assert_eq!(
        error.to_string(),
        "Invalid expression at line 2: resource identity cannot be empty"
    );
    assert_eq!(
        error
            .to_string()
            .matches("resource identity cannot be empty")
            .count(),
        1
    );
    assert!(std::error::Error::source(&error).is_none());
}

#[test]
fn parse_moved_block() {
    let input = r#"
        moved {
            from = awscc.ec2.Subnet "old-name"
            to   = awscc.ec2.Subnet "new-name"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.state_blocks.len(), 1);
    match &result.state_blocks[0] {
        StateBlock::Moved { addresses } => {
            let from = addresses.from();
            let to = addresses.to();
            assert_eq!(from.provider, "awscc");
            assert_eq!(from.resource_type, "ec2.Subnet");
            assert_eq!(from.name_str(), "old-name");
            assert_eq!(to.provider, "awscc");
            assert_eq!(to.resource_type, "ec2.Subnet");
            assert_eq!(to.name_str(), "new-name");
        }
        other => panic!("Expected Moved, got {:?}", other),
    }
}

#[test]
fn parse_moved_block_rejects_different_resource_types() {
    let input = r#"
        moved {
            from = aws.svc.Source 'a'
            to   = aws.svc.Dest 'b'
        }
    "#;

    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Invalid expression at line 0: moved block requires 'from' and 'to' to use the same provider and resource type (got 'aws.svc.Source' and 'aws.svc.Dest'); a provider or resource type change is not a move. Remove the moved block and let the plan delete and create the resource, or use 'removed' and 'import' to preserve the existing cloud resource"
    );
}

#[test]
fn parse_moved_block_rejects_different_providers() {
    let input = r#"
        moved {
            from = aws.svc.X 'a'
            to   = awscc.svc.X 'b'
        }
    "#;

    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Invalid expression at line 0: moved block requires 'from' and 'to' to use the same provider and resource type (got 'aws.svc.X' and 'awscc.svc.X'); a provider or resource type change is not a move. Remove the moved block and let the plan delete and create the resource, or use 'removed' and 'import' to preserve the existing cloud resource"
    );
}

#[test]
fn moved_block_accepts_three_map_key_address_forms() {
    // #1903: a `moved` block addresses a map-keyed resource. All three
    // input shapes — bare dot, single-quoted bracket, double-quoted
    // bracket — must collapse to the canonical form so existing state
    // (which may have been written under any historical shape) still
    // resolves.
    // The DSL has two string-literal forms. We pair each input shape
    // with the outer quoting that lets the inner shape sit unescaped:
    // - dot form: any outer
    // - `['key']`: outer `"`-delimited
    // - `["key"]`: outer `'`-delimited
    let cases = [
        (
            "dot",
            r#"to = awscc.sso.Assignment "_accounts.registry_prod""#,
        ),
        (
            "single-quote bracket",
            r#"to = awscc.sso.Assignment "_accounts['registry_prod']""#,
        ),
        (
            "double-quote bracket",
            r#"to = awscc.sso.Assignment '_accounts["registry_prod"]'"#,
        ),
    ];
    for (label, to_clause) in cases {
        let input = format!(
            r#"
                moved {{
                    from = awscc.sso.Assignment "_accounts[0]"
                    {}
                }}
            "#,
            to_clause
        );
        let result = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap_or_else(|e| panic!("parse failed for {label}: {e:?}"));
        assert_eq!(result.state_blocks.len(), 1);
        match &result.state_blocks[0] {
            StateBlock::Moved { addresses } => {
                let to = addresses.to();
                assert_eq!(
                    to.name_str(),
                    "_accounts.registry_prod",
                    "input shape {label} must canonicalize to dot form",
                );
            }
            other => panic!("Expected Moved, got {:?}", other),
        }
    }
}

#[test]
fn moved_block_keeps_non_identifier_safe_key_in_quoted_form() {
    // Keys with hyphens, spaces, or leading digits are not
    // identifier-safe — the canonical form keeps them in single-quoted
    // brackets. Both legacy `["..."]` and `['...']` collapse to
    // single-quoted.
    let input = r#"
        moved {
            from = awscc.sso.Assignment "_accounts[0]"
            to   = awscc.sso.Assignment '_envs["prod-east"]'
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    match &result.state_blocks[0] {
        StateBlock::Moved { addresses } => {
            let to = addresses.to();
            assert_eq!(to.name_str(), "_envs['prod-east']");
        }
        other => panic!("Expected Moved, got {:?}", other),
    }
}

#[test]
fn for_expression_over_map_uses_canonical_dot_form() {
    // The emit side mirrors the canonicalizer: a map iteration where
    // every key is identifier-safe must produce `binding.key` addresses
    // — no embedded quotes — so `moved`/`removed` blocks targeting
    // those resources can stay quote-free.
    let input = r#"
        let envs = {
            prod = "p"
            dev  = "d"
        }

        let resources = for key, val in envs {
            awscc.ec2.Subnet {
                name = key
            }
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let names: Vec<&str> = result
        .resources
        .iter()
        .map(|r| r.id.identity_str().expect("resolved identity"))
        .collect();
    assert_eq!(names, vec!["resources.dev", "resources.prod"]);
}

#[test]
fn parse_for_expression_with_keys_function_call() {
    let input = r#"
        let tags = {
            Name = "web"
            Env  = "prod"
        }

        let resources = for key in keys(tags) {
            awscc.ec2.Subnet {
                name = key
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    // keys({Name = "web", Env = "prod"}) should evaluate to ["Env", "Name"] (sorted)
    assert_eq!(result.resources.len(), 2);
    assert_eq!(
        result.resources[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        "resources.Env"
    );
    assert_eq!(
        result.resources[1]
            .id
            .identity_str()
            .expect("resolved identity"),
        "resources.Name"
    );
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("Env".into())))
    );
    crate::assert_differ_eq!(
        result.resources[1].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("Name".into())))
    );
}

#[test]
fn parse_for_expression_with_values_function_call() {
    let input = r#"
        let cidrs = {
            prod    = "10.0.0.0/16"
            staging = "10.1.0.0/16"
        }

        let networks = for cidr in values(cidrs) {
            awscc.ec2.Vpc {
                cidr_block = cidr
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    // values() returns values sorted by key: prod, staging
    assert_eq!(result.resources.len(), 2);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.0.0.0/16".into()
        )))
    );
    crate::assert_differ_eq!(
        result.resources[1].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.1.0.0/16".into()
        )))
    );
}

#[test]
fn parse_for_expression_with_concat_function_call() {
    let input = r#"
        let networks = for cidr in concat(["10.0.0.0/16"], ["10.1.0.0/16"]) {
            awscc.ec2.Vpc {
                cidr_block = cidr
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 2);
    // concat(items, base_list) => base_list ++ items
    // So concat(["10.0.0.0/16"], ["10.1.0.0/16"]) => ["10.1.0.0/16", "10.0.0.0/16"]
    crate::assert_differ_eq!(
        result.resources[0].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.1.0.0/16".into()
        )))
    );
    crate::assert_differ_eq!(
        result.resources[1].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.0.0.0/16".into()
        )))
    );
}

#[test]
fn parse_for_expression_with_runtime_function_call_errors() {
    // Function call with runtime-dependent args (ResourceRef) should error
    let input = r#"
        let vpc = awscc.ec2.Vpc {
            name = "test"
        }

        let subnets = for key in keys(vpc.tags) {
            awscc.ec2.Subnet {
                name = key
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("runtime"),
        "Expected error about runtime dependency, got: {}",
        err
    );
}

#[test]
fn invalid_for_iterable_truncates_unicode_by_chars_and_renders_as_a_literal() {
    let value = format!("{}あいう", "a".repeat(49));
    let input = format!("for item in (\"{value}\") {{ awscc.ec2.Vpc {{ name = item }} }}");

    let error = parse(
        &input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a string cannot be used as a for iterable");
    let expected = format!("iterable is string '{}あ'… (expected list)", "a".repeat(49));

    assert!(
        error.to_string().contains(&expected),
        "unexpected error: {error}"
    );
}

// ── if/else expression tests ──

#[test]
fn parse_if_true_condition_includes_resource() {
    let input = r#"
        let alarm = if true {
            awscc.cloudwatch.alarm {
                alarm_name = "cpu-high"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    assert_eq!(
        result.resources[0]
            .id
            .identity_str()
            .expect("resolved identity"),
        "alarm"
    );
    crate::assert_differ_eq!(
        result.resources[0].get_attr("alarm_name"),
        Some(&Value::Concrete(ConcreteValue::String("cpu-high".into())))
    );
}

#[test]
fn parse_if_false_condition_no_resource() {
    let input = r#"
        let alarm = if false {
            awscc.cloudwatch.alarm {
                alarm_name = "cpu-high"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 0);
}

#[test]
fn parse_if_else_true_uses_if_branch() {
    let input = r#"
        let vpc = if true {
            awscc.ec2.Vpc {
                cidr_block = "10.0.0.0/16"
            }
        } else {
            awscc.ec2.Vpc {
                cidr_block = "172.16.0.0/16"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.0.0.0/16".into()
        )))
    );
}

#[test]
fn parse_if_else_false_uses_else_branch() {
    let input = r#"
        let vpc = if false {
            awscc.ec2.Vpc {
                cidr_block = "10.0.0.0/16"
            }
        } else {
            awscc.ec2.Vpc {
                cidr_block = "172.16.0.0/16"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "172.16.0.0/16".into()
        )))
    );
}

#[test]
fn parse_if_else_value_expression() {
    let input = r#"
        let instance_type = if true {
            "m5.xlarge"
        } else {
            "t3.micro"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 0);
    // The binding should be set to the value from the true branch
    // We verify by using the variable in a resource
    let input2 = r#"
        let instance_type = if true {
            "m5.xlarge"
        } else {
            "t3.micro"
        }

        awscc.ec2.Instance {
            instance_type = instance_type
        }
    "#;

    let result2 = parse(
        input2,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result2.resources[0].get_attr("instance_type"),
        Some(&Value::Concrete(ConcreteValue::String("m5.xlarge".into())))
    );
}

#[test]
fn parse_if_else_value_expression_false_branch() {
    let input = r#"
        let instance_type = if false {
            "m5.xlarge"
        } else {
            "t3.micro"
        }

        awscc.ec2.Instance {
            instance_type = instance_type
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("instance_type"),
        Some(&Value::Concrete(ConcreteValue::String("t3.micro".into())))
    );
}

#[test]
fn parse_if_with_variable_condition() {
    let input = r#"
        let enable_monitoring = true

        let alarm = if enable_monitoring {
            awscc.cloudwatch.alarm {
                alarm_name = "cpu-high"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
}

#[test]
fn parse_if_non_bool_condition_errors() {
    let input = r#"
        let alarm = if "not_a_bool" {
            awscc.cloudwatch.alarm {
                alarm_name = "cpu-high"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("Bool"),
        "Expected error about Bool condition, got: {}",
        err
    );
}

#[test]
fn parse_if_env_condition_includes_the_string_value() {
    let variable = "CARINA_3849_IF_CONDITION";
    let plaintext = "hunter2SECRET";
    let config = ProviderContext::new(crate::EnvironmentSnapshot::new([(
        variable.to_string(),
        plaintext.into(),
    )]));
    let input = format!(
        r#"
        let alarm = if env('{variable}') {{
            'enabled'
        }} else {{
            'disabled'
        }}
    "#
    );

    let error = parse(&input, &config).expect_err("non-bool condition");
    let message = error.to_string();

    assert!(message.contains(plaintext), "message={message}");
    assert!(message.contains("got: string"), "message={message}");
    assert!(
        !message.contains(crate::schema::SECRET_VALUE_MASK),
        "message={message}"
    );
}

#[test]
fn parse_if_resource_ref_condition_errors() {
    let input = r#"
        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }

        let alarm = if vpc.enabled {
            awscc.cloudwatch.alarm {
                alarm_name = "cpu-high"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("runtime") || err.contains("statically"),
        "Expected error about runtime dependency, got: {}",
        err
    );
}

#[test]
fn parse_if_module_argument_defers_value_selection() {
    let parsed = parse(
        r#"
            arguments { flag: Bool }
            let choice = if flag { "yes" } else { "no" }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a Bool module argument may select a value branch during expansion");
    assert!(matches!(
        parsed.variables.get("choice").map(|value| value.as_value()),
        Some(Value::Deferred(DeferredValue::ModuleIf(_)))
    ));
}

#[test]
fn parse_if_module_argument_defers_structural_selection() {
    let parsed = parse(
        r#"
            arguments { flag: Bool }
            let choice = if flag {
                mock.test.Thing { name = "yes" }
            } else {
                mock.test.Thing { name = "no" }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a Bool module argument may select a resource branch during expansion");
    assert_eq!(parsed.deferred_module_ifs.len(), 1);
    assert!(matches!(
        parsed.deferred_module_ifs[0].then_branch(),
        super::DeferredIfBody::Resource(_)
    ));
}

#[test]
fn parse_if_module_argument_defers_nested_value_carriers() {
    let parsed = parse(
        r#"
            arguments { flag: Bool }

            attributes {
                selected: String = if flag { "yes" } else { "no" }
            }

            mock.test.Thing {
                direct = if flag { "yes" } else { "no" }
                nested = [
                    { selected = if flag { "yes" } else { "no" } }
                ]
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("deferred value conditionals may appear in every recursive value carrier");

    assert!(matches!(
        parsed.attribute_params[0].value,
        Some(BoundaryExpression::Value(ref value)) if matches!(value.as_value(), Value::Deferred(DeferredValue::ModuleIf(_)))
    ));
    assert!(matches!(
        parsed.resources[0].get_attr("direct"),
        Some(Value::Deferred(DeferredValue::ModuleIf(_)))
    ));
    let Some(Value::Concrete(ConcreteValue::List(items))) = parsed.resources[0].get_attr("nested")
    else {
        panic!("nested carrier was not parsed as a list")
    };
    let Value::Concrete(ConcreteValue::Map(item)) = &items[0] else {
        panic!("nested carrier item was not parsed as a map")
    };
    assert!(matches!(
        item.get("selected"),
        Some(Value::Deferred(DeferredValue::ModuleIf(_)))
    ));
}

#[test]
fn parse_if_module_argument_through_pure_user_function_is_deferred() {
    let parsed = parse(
        r#"
            arguments { flag: Bool }
            fn identity(value: Bool): Bool { value }
            let choice = if identity(flag) { "yes" } else { "no" }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a pure user function of a module argument remains module-dependent");
    assert!(matches!(
        parsed.variables.get("choice").map(|value| value.as_value()),
        Some(Value::Deferred(DeferredValue::ModuleIf(_)))
    ));
}

#[test]
fn parse_if_static_pure_function_with_handle_argument_keeps_head_behavior() {
    let parsed = parse(
        r#"
            let source = mock.test.Thing { name = "source" }
            fn always_true(value: mock.test.Thing): Bool { true }
            let choice = if always_true(source) { "yes" } else { "no" }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("is_static_value-accepted handle arguments must remain valid in root conditions");

    crate::assert_differ_eq!(
        parsed.variables.get("choice").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("yes".into())))
    );
}

#[test]
fn parse_if_runtime_conditions_keep_static_parse_error() {
    let cases = [
        "if source.ready { \"yes\" } else { \"no\" }",
        "if [source.ready][0] { \"yes\" } else { \"no\" }",
        "if identity(source.ready) { \"yes\" } else { \"no\" }",
    ];

    for condition in cases {
        let input = format!(
            r#"
                fn identity(value: Bool): Bool {{ value }}
                let source = mock.test.Thing {{ name = "source" }}
                let choice = {condition}
            "#,
        );
        let error = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("resource-dependent conditions must remain parse errors");
        assert!(
            error.to_string().contains(
                "if condition depends on a runtime value; condition must be statically known at parse time"
            ),
            "runtime-condition wording changed for `{condition}`: {error}",
        );
    }
}

#[test]
fn parse_if_user_function_body_with_runtime_reference_keeps_static_parse_error() {
    let input = r#"
        let source = mock.test.Thing { name = "source" }
        fn selected(flag: Bool): Bool {
            let ignored = flag
            source.ready
        }
        arguments { flag: Bool }
        let choice = if selected(flag) { "yes" } else { "no" }
    "#;

    let error = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a runtime reference inside a function body must dominate its module argument");
    assert!(
        error.to_string().contains(
            "if condition depends on a runtime value; condition must be statically known at parse time"
        ),
        "runtime-condition wording changed: {error}",
    );
}

#[test]
fn parse_if_runtime_condition_in_module_reports_condition_line() {
    let source = r#"arguments { flag: Bool }
let runtime = mock.test.Thing { name = "runtime" }
let choice = if runtime.ready { "yes" } else { "no" }
"#;

    let error = super::parse_file(
        source,
        std::path::Path::new("module/main.crn"),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("runtime conditions in module templates must still fail while parsing");

    assert!(
        matches!(
            error,
            super::ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line: 3, ref message })
                if message == "if condition depends on a runtime value; condition must be statically known at parse time"
        ),
        "unexpected module runtime-condition diagnostic: {error}",
    );
}

#[test]
fn parse_if_module_argument_value_without_else_is_rejected() {
    let error = parse(
        r#"
            arguments { flag: Bool }
            let choice = if flag { "yes" }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("value conditionals require an else branch");

    assert!(
        matches!(
            error,
            super::ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line: 3, ref message })
                if message == "an `if` that produces a value must have an `else` branch, because there is no value to use when the condition is false; add `else { <value> }`"
        ),
        "unexpected missing-else error: {error}",
    );
}

#[test]
fn parse_if_module_argument_resource_without_else_is_deferred() {
    let parsed = parse(
        r#"
            arguments { flag: Bool }
            let choice = if flag {
                mock.test.Thing { name = "yes" }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a false structural branch may contribute no resource");
    assert_eq!(parsed.deferred_module_ifs.len(), 1);
    assert!(parsed.deferred_module_ifs[0].else_branch().is_none());
}

#[test]
fn parse_if_module_argument_rejects_mixed_value_and_structural_branches() {
    let cases = [
        (
            r#"
                arguments { flag: Bool }
                let choice = if flag {
                    mock.test.Thing { name = "yes" }
                } else {
                    "no"
                }
            "#,
            "both branches of this `if` must be the same kind: the `then` branch declares resources/module calls but the `else` branch produces a value; make both branches values, or both branches resource/module declarations",
        ),
        (
            r#"
                arguments { flag: Bool }
                let choice = if flag {
                    "yes"
                } else {
                    mock.test.Thing { name = "no" }
                }
            "#,
            "both branches of this `if` must be the same kind: the `then` branch produces a value but the `else` branch declares resources/module calls; make both branches values, or both branches resource/module declarations",
        ),
    ];

    for (input, expected) in cases {
        let error = parse(
            input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("a binding category cannot depend on a caller argument");
        assert!(
            matches!(
                error,
                super::ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line: 3, ref message })
                    if message == expected
            ),
            "unexpected mixed-branch error: {error}",
        );
    }
}

#[test]
fn parse_if_static_value_without_else_is_rejected_in_statement_position() {
    let expected = "an `if` that produces a value must have an `else` branch, because there is no value to use when the condition is false; add `else { <value> }`";
    for condition in ["true", "false"] {
        let input = format!("let choice = if {condition} {{ 'yes' }}\n");
        let error = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("statement-position value conditionals require an else branch");
        assert!(
            matches!(
                error,
                super::ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line: 1, ref message })
                    if message == expected
            ),
            "unexpected missing-else error for {condition}: {error}",
        );
    }
}

#[test]
fn parse_if_static_rejects_mixed_value_and_structural_branches() {
    let cases = [
        (
            r#"mock.test.Thing { name = "yes" }"#,
            r#""no""#,
            "both branches of this `if` must be the same kind: the `then` branch declares resources/module calls but the `else` branch produces a value; make both branches values, or both branches resource/module declarations",
        ),
        (
            r#""yes""#,
            r#"mock.test.Thing { name = "no" }"#,
            "both branches of this `if` must be the same kind: the `then` branch produces a value but the `else` branch declares resources/module calls; make both branches values, or both branches resource/module declarations",
        ),
    ];
    for condition in ["true", "false"] {
        for (then_body, else_body, expected) in cases {
            let input = format!(
                r#"
                    let choice = if {condition} {{
                        {then_body}
                    }} else {{
                        {else_body}
                    }}
                "#,
            );
            let error = parse(
                &input,
                &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .expect_err("a root binding category cannot depend on branch selection");
            assert!(
                matches!(
                    error,
                    super::ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line: 2, ref message })
                        if message == expected
                ),
                "unexpected mixed-branch error for {condition}: {error}",
            );
        }
    }
}

#[test]
fn parse_nested_structural_if_in_value_position_reports_the_structural_error() {
    let expected = "resource expressions and module calls cannot be used in if value expressions; use a let binding instead";
    let cases = [
        (
            "root",
            r#"let nested = if true {
  if true { mock.test.resource { name = "n" } }
}
"#,
        ),
        (
            "module",
            r#"arguments { flag: Bool }
let nested = if flag {
  if true { mock.test.resource { name = "n" } }
}
"#,
        ),
    ];

    for (label, source) in cases {
        let error = super::parse_file(
            source,
            std::path::Path::new("module/main.crn"),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                super::ParseError::Leaf(ParseErrorLeaf::InvalidExpression { ref message, .. })
                    if message == expected
            ),
            "{label} nested structural-if diagnostic was misleading: {error}",
        );
    }
}

#[test]
fn parse_if_rejects_resource_producing_for_branches_for_static_conditions() {
    let expected = "resource-producing `for` expressions cannot be used directly as `if` branches; condition the `for` iterable instead, for example `for item in (if flag { items } else { [] }) { ... }`";

    for condition in ["true", "false"] {
        let source = format!(
            r#"let selected = if {condition} {{
  for name in ["one", "two"] {{
    mock.test.resource {{ name = name }}
  }}
}} else {{
  mock.test.resource {{ name = "fallback" }}
}}
"#,
        );
        let error = parse(
            &source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("a resource-producing for cannot be an if branch");
        assert!(
            matches!(
                error,
                ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line: 1, ref message })
                    if message == expected
            ),
            "static `{condition}` reported the wrong diagnostic: {error}",
        );
        assert!(!error.to_string().contains("Internal parser error"));
    }
}

#[test]
fn parse_if_rejects_every_resource_producing_for_module_branch_shape() {
    let expected = "resource-producing `for` expressions cannot be used directly as `if` branches; condition the `for` iterable instead, for example `for item in (if flag { items } else { [] }) { ... }`";
    let cases = [
        (
            "for expressions in both branches",
            r#"arguments { flag: Bool }
let selected = if flag {
  for name in ["then"] { mock.test.resource { name = name } }
} else {
  for name in ["else"] { mock.test.resource { name = name } }
}
"#,
        ),
        (
            "a for expression paired with a resource",
            r#"arguments { flag: Bool }
let selected = if flag {
  for name in ["then"] { mock.test.resource { name = name } }
} else {
  mock.test.resource { name = "else" }
}
"#,
        ),
        (
            "a for expression without an else branch",
            r#"arguments { flag: Bool }
let selected = if flag {
  for name in ["then"] { mock.test.resource { name = name } }
}
"#,
        ),
    ];

    for (label, source) in cases {
        let error = parse(
            source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("a resource-producing for cannot be an if branch");
        assert!(
            matches!(
                error,
                ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line: 2, ref message })
                    if message == expected
            ),
            "{label} reported the wrong diagnostic: {error}",
        );
        assert!(!error.to_string().contains("Internal parser error"));
    }
}

#[test]
fn parse_if_with_module_call() {
    let input = r#"
        let web = use { source = "modules/web" }

        let monitoring = if true {
            web { vpc_id = "vpc-123" }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.module_calls.len(), 1);
    assert_eq!(result.module_calls[0].module_name, "web");
}

#[test]
fn parse_if_false_with_module_call() {
    let input = r#"
        let web = use { source = "modules/web" }

        let monitoring = if false {
            web { vpc_id = "vpc-123" }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.module_calls.len(), 0);
}

#[test]
fn parse_if_with_local_binding() {
    let input = r#"
        let alarm = if true {
            let name = "cpu-high"
            awscc.cloudwatch.alarm {
                alarm_name = name
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("alarm_name"),
        Some(&Value::Concrete(ConcreteValue::String("cpu-high".into())))
    );
}

#[test]
fn parse_if_else_value_expr_in_attribute_true() {
    let input = r#"
        let is_production = true

        awscc.ec2.Vpc {
            cidr_block = if is_production { "10.0.0.0/16" } else { "172.16.0.0/16" }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "10.0.0.0/16".into()
        )))
    );
}

#[test]
fn parse_if_else_value_expr_in_attribute_false() {
    let input = r#"
        let is_production = false

        awscc.ec2.Vpc {
            cidr_block = if is_production { "10.0.0.0/16" } else { "172.16.0.0/16" }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("cidr_block"),
        Some(&Value::Concrete(ConcreteValue::String(
            "172.16.0.0/16".into()
        )))
    );
}

#[test]
fn parse_if_value_expr_no_else_true_errors() {
    // Value-producing conditionals always require an else branch (#1203),
    // even when a literal condition would select the then branch eagerly.
    let input = r#"
        awscc.ec2.Vpc {
            cidr_block = if true { "10.0.0.0/16" }
        }
    "#;

    let error = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("value if without else must be rejected")
    .to_string();
    assert!(
        error.contains("an `if` that produces a value must have an `else` branch, because there is no value to use when the condition is false; add `else { <value> }`"),
        "unexpected missing-else error: {error}"
    );
}

#[test]
fn parse_if_value_expr_no_else_false_errors() {
    // When condition is false and no else, it's an error in value position
    let input = r#"
        awscc.ec2.Vpc {
            cidr_block = if false { "10.0.0.0/16" }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("an `if` that produces a value must have an `else` branch, because there is no value to use when the condition is false; add `else { <value> }`"),
        "unexpected missing-else error: {}",
        err
    );
}

#[test]
fn if_value_expr_rejects_structural_handle_as_a_module_argument() {
    let error = parse(
        r#"
            let primary = mock.test.Network { name = "primary" }
            let fallback = mock.test.Network { name = "fallback" }
            let child_module = use { source = "./child" }
            child_module {
                vpc = if true { primary } else { fallback }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("an if value branch must cross the ordinary Value boundary");

    assert!(
        error.to_string().contains("not a value"),
        "unexpected error: {error}",
    );
}

#[test]
fn postfix_if_value_expr_rejects_structural_handle_before_field_access() {
    let error = parse(
        r#"
            let primary = mock.test.Network { name = "primary" }
            let fallback = mock.test.Network { name = "fallback" }
            let selected = (if true { primary } else { fallback }).id
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("postfix access must not make a structural if branch into a value");

    assert!(
        error.to_string().contains("not a value"),
        "unexpected error: {error}",
    );
}

#[test]
fn if_value_expr_preserves_pending_bare_use_in_a_typed_resource_sink() {
    let parsed = parse(
        r#"
            let network = mock.test.Network { name = "primary" }
            mock.test.Consumer {
                name = if true { network } else { "fallback" }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("typed structural branches stay pending for the binding-use authority");

    let consumer = parsed
        .resources
        .iter()
        .find(|resource| resource.id.resource_type == "test.Consumer")
        .expect("consumer resource");
    assert!(consumer.get_attr("name").is_none());
    assert!(
        parsed
            .bare_binding_uses()
            .uses()
            .any(|use_site| { use_site.name == "network" && use_site.path.root_name() == "name" })
    );
    assert_eq!(parsed.bare_binding_uses().pending_slots().count(), 1);
}

#[test]
fn unbound_for_elements_are_pending_and_unbound() {
    let parsed = parse(
        r#"
        for az in ["ap-northeast-1a", "ap-northeast-1c"] {
            awscc.ec2.Subnet {
                availability_zone = az
            }
        }
    "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    let resources = parsed.iter_all_resources().collect::<Vec<_>>();
    assert_eq!(resources.len(), 2);
    for (index, resource) in resources.into_iter().enumerate() {
        let ResourceRef::Resource(resource) = resource else {
            panic!("unbound for fixture must emit managed resources")
        };
        assert!(resource.id.identity_str().is_none());
        assert_eq!(resource.binding, None);
        let origin = resource
            .loop_provenance
            .direct_origin()
            .expect("unbound for element must carry direct provenance");
        assert_eq!(
            origin.kind(),
            &LoopOriginKind::For {
                element: ForLoopElement::Index(index),
            }
        );
        assert_eq!(origin.file(), "test.crn");
        assert_eq!(origin.line(), 2);
    }
}

#[test]
fn unbound_for_legacy_addresses_match_old_spelling() {
    let parsed = parse(
        r#"
        let xs = {
            safe         = "one"
            'unsafe-key' = "two"
            "can't"      = "three"
        }
        for key, value in xs {
            mock.test.Resource {
                name = value
            }
        }
    "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    let legacy: Vec<_> = parsed
        .resources
        .iter()
        .map(|resource| {
            resource
                .loop_provenance
                .direct_origin()
                .expect("unbound for element provenance")
                .legacy_address()
                .exact_state_name()
                .to_string()
        })
        .collect();
    assert_eq!(legacy, ["_xs['can't']", "_xs.safe", "_xs['unsafe-key']"]);
}

#[test]
fn unbound_if_is_pending_and_unbound() {
    let parsed = parse(
        r#"
        if true {
            awscc.ec2.Vpc {
                cidr_block = "10.0.0.0/16"
            }
        }
    "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    let resources = parsed.iter_all_resources().collect::<Vec<_>>();
    assert_eq!(resources.len(), 1);
    let ResourceRef::Resource(resource) = resources[0] else {
        panic!("unbound if fixture must emit a managed resource")
    };
    assert!(resource.id.identity_str().is_none());
    assert_eq!(resource.binding, None);
    let origin = resource
        .loop_provenance
        .direct_origin()
        .expect("unbound if resource provenance");
    assert_eq!(origin.kind(), &LoopOriginKind::If);
    assert_eq!(origin.legacy_address().exact_state_name(), "_if0");
}

#[test]
fn unbound_loop_module_call_is_anonymous() {
    let parsed = parse(
        r#"
        let web = use { source = "modules/web" }
        for cidr in ["10.0.0.0/16"] {
            web { vpc_cidr = cidr }
        }
    "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    assert_eq!(parsed.module_calls.len(), 1);
    let call = &parsed.module_calls[0];
    assert_eq!(call.binding_name, None);
    let origin = call
        .loop_origin()
        .expect("unbound loop module call provenance");
    assert_eq!(
        origin.kind(),
        &LoopOriginKind::For {
            element: ForLoopElement::Index(0),
        }
    );
    assert_eq!(origin.legacy_address().exact_state_name(), "_for0[0]");
}

#[test]
fn unbound_for_read_requires_let() {
    let error = parse(
        r#"
        for name in ["example"] {
            read mock.test.Resource { name = name }
        }
    "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("an unbound for cannot create an addressable read");

    assert!(matches!(
        error,
        ParseError::Leaf(ParseErrorLeaf::UnboundLoopRead {
            kind: LoopKind::For,
            line: 2,
            ..
        })
    ));
    assert!(
        error
            .to_string()
            .contains("bind the for expression with `let`")
    );
}

#[test]
fn unbound_if_read_requires_let() {
    let error = parse(
        r#"
        if true {
            read mock.test.Resource { name = "example" }
        }
    "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("an unbound if cannot create an addressable read");

    assert!(matches!(
        error,
        ParseError::Leaf(ParseErrorLeaf::UnboundLoopRead {
            kind: LoopKind::If,
            line: 2,
            ..
        })
    ));
    assert!(
        error
            .to_string()
            .contains("bind the if expression with `let`")
    );
}

#[test]
fn deferred_unbound_target_round_trips() {
    let parsed = cross_deferred_for_resolution_seam(
        parse(
            r#"
        let orgs = upstream_state { source = "../orgs" }
        for account_id in orgs.accounts {
            awscc.sso.Assignment {
                target_id = account_id
            }
        }
    "#,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap(),
    );

    let target = parsed.deferred_for_expressions()[0].target();
    assert!(matches!(target, DeferredForTarget::Unbound { .. }));
    let json = serde_json::to_string(target).unwrap();
    let decoded: DeferredForTarget<crate::resource::AbsoluteBindingAddress> =
        serde_json::from_str(&json).unwrap();
    assert_eq!(&decoded, target);
}

#[test]
fn parse_top_level_for_expression() {
    let input = r#"
        for az in ["ap-northeast-1a", "ap-northeast-1c"] {
            awscc.ec2.Subnet {
                availability_zone = az
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 2);

    // Each resource should have the loop variable substituted
    crate::assert_differ_eq!(
        result.resources[0].get_attr("availability_zone"),
        Some(&Value::Concrete(ConcreteValue::String(
            "ap-northeast-1a".into()
        )))
    );
    crate::assert_differ_eq!(
        result.resources[1].get_attr("availability_zone"),
        Some(&Value::Concrete(ConcreteValue::String(
            "ap-northeast-1c".into()
        )))
    );
}

#[test]
fn parse_top_level_if_expression() {
    let input = r#"
        let enabled = true
        if enabled {
            awscc.cloudwatch.alarm {
                alarm_name = "cpu-high"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("alarm_name"),
        Some(&Value::Concrete(ConcreteValue::String("cpu-high".into())))
    );
}

#[test]
fn parse_top_level_multiple_for_no_collision() {
    let input = r#"
        for az in ["a", "b"] {
            awscc.ec2.Subnet {
                availability_zone = az
            }
        }
        for name in ["web", "api"] {
            awscc.ec2.SecurityGroup {
                group_name = name
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 4);

    // Live identities are anonymous and pending. The migration-only legacy
    // addresses still distinguish the first loop from the second.
    assert!(
        result
            .resources
            .iter()
            .all(|resource| resource.id.identity_str().is_none() && resource.binding.is_none())
    );
    let names: Vec<&str> = result
        .resources
        .iter()
        .map(|resource| {
            resource
                .loop_provenance
                .direct_origin()
                .expect("unbound loop origin")
                .legacy_address()
                .exact_state_name()
        })
        .collect();
    assert_eq!(names[0], "_for0[0]");
    assert_eq!(names[1], "_for0[1]");
    assert_eq!(names[2], "_for1[0]");
    assert_eq!(names[3], "_for1[1]");
}

#[test]
fn parse_top_level_for_uses_iterable_name_as_binding() {
    let input = r#"
        let azs = ["ap-northeast-1a", "ap-northeast-1c"]
        for az in azs {
            awscc.ec2.Subnet {
                availability_zone = az
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 2);

    assert!(
        result
            .resources
            .iter()
            .all(|resource| resource.id.identity_str().is_none() && resource.binding.is_none())
    );
    let names: Vec<&str> = result
        .resources
        .iter()
        .map(|resource| {
            resource
                .loop_provenance
                .direct_origin()
                .expect("unbound loop origin")
                .legacy_address()
                .exact_state_name()
        })
        .collect();
    assert_eq!(names[0], "_azs[0]");
    assert_eq!(names[1], "_azs[1]");
}

#[test]
fn parse_top_level_for_uses_last_segment_of_dotted_iterable() {
    let input = r#"
        let orgs = upstream_state {
            source = "../orgs"
        }
        for acct in orgs.accounts {
            awscc.sso.Assignment {
                target_id = acct
            }
        }
    "#;

    let result = cross_deferred_for_resolution_seam(
        parse(
            input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap(),
    );
    // Deferred (upstream_state not resolved), so no concrete resources
    // but the deferred target should retain _accounts only as migration provenance.
    let DeferredForTarget::Unbound { template } = result.deferred_for_expressions()[0].target()
    else {
        panic!("top-level deferred loop must remain unbound")
    };
    assert_eq!(template.legacy_base().exact_state_name(), "_accounts");
}

#[test]
fn parse_top_level_for_literal_list_uses_counter_fallback() {
    let input = r#"
        for az in ["a", "b"] {
            awscc.ec2.Subnet {
                availability_zone = az
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert!(
        result
            .resources
            .iter()
            .all(|resource| resource.id.identity_str().is_none() && resource.binding.is_none())
    );
    let names: Vec<&str> = result
        .resources
        .iter()
        .map(|resource| {
            resource
                .loop_provenance
                .direct_origin()
                .expect("unbound loop origin")
                .legacy_address()
                .exact_state_name()
        })
        .collect();
    assert_eq!(names[0], "_for0[0]");
    assert_eq!(names[1], "_for0[1]");
}

#[test]
fn parse_top_level_if_false_no_resources() {
    let input = r#"
        let enabled = false
        if enabled {
            awscc.cloudwatch.alarm {
                alarm_name = "cpu-high"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 0);
}

#[test]
fn parse_arguments_block_form_description_only() {
    let input = r#"
        arguments {
            vpc: awscc.ec2.Vpc {
                description = "The VPC to deploy into"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments.len(), 1);
    assert_eq!(result.arguments[0].name, "vpc");
    assert_eq!(
        result.arguments[0].static_type,
        known(TypeExpr::DottedUnresolved(ResourceTypePath::new(
            "awscc", "ec2.Vpc"
        )))
    );
    assert!(result.arguments[0].default.is_none());
    assert_eq!(
        result.arguments[0].description.as_deref(),
        Some("The VPC to deploy into")
    );
}

#[test]
fn parse_arguments_block_form_description_and_default() {
    let input = r#"
        arguments {
            port: Int {
                description = "Web server port"
                default     = 8080
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments.len(), 1);
    assert_eq!(result.arguments[0].name, "port");
    assert_eq!(result.arguments[0].static_type, known(TypeExpr::Int));
    crate::assert_differ_eq!(
        result.arguments[0]
            .default
            .as_ref()
            .map(|value| value.as_value()),
        Some(Value::Concrete(ConcreteValue::Int(8080))).as_ref()
    );
    assert_eq!(
        result.arguments[0].description.as_deref(),
        Some("Web server port")
    );
}

#[test]
fn parse_arguments_mixed_simple_and_block_form() {
    let input = r#"
        arguments {
            enable_https: Bool = true

            vpc: awscc.ec2.Vpc {
                description = "The VPC to deploy into"
            }

            port: Int {
                description = "Web server port"
                default     = 8080
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments.len(), 3);

    // Simple form (unchanged)
    assert_eq!(result.arguments[0].name, "enable_https");
    assert_eq!(result.arguments[0].static_type, known(TypeExpr::Bool));
    crate::assert_differ_eq!(
        result.arguments[0]
            .default
            .as_ref()
            .map(|value| value.as_value()),
        Some(Value::Concrete(ConcreteValue::Bool(true))).as_ref()
    );
    assert!(result.arguments[0].description.is_none());

    // Block form with description only
    assert_eq!(result.arguments[1].name, "vpc");
    assert_eq!(
        result.arguments[1].static_type,
        known(TypeExpr::DottedUnresolved(ResourceTypePath::new(
            "awscc", "ec2.Vpc"
        )))
    );
    assert!(result.arguments[1].default.is_none());
    assert_eq!(
        result.arguments[1].description.as_deref(),
        Some("The VPC to deploy into")
    );

    // Block form with description and default
    assert_eq!(result.arguments[2].name, "port");
    assert_eq!(result.arguments[2].static_type, known(TypeExpr::Int));
    crate::assert_differ_eq!(
        result.arguments[2]
            .default
            .as_ref()
            .map(|value| value.as_value()),
        Some(Value::Concrete(ConcreteValue::Int(8080))).as_ref()
    );
    assert_eq!(
        result.arguments[2].description.as_deref(),
        Some("Web server port")
    );
}

#[test]
fn parse_arguments_simple_form_has_no_description() {
    let input = r#"
        arguments {
            vpc_id: String
            port: Int = 8080
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments.len(), 2);
    assert!(result.arguments[0].description.is_none());
    assert!(result.arguments[1].description.is_none());
}

#[test]
fn parse_accepts_pascal_case_primitives() {
    let input = r#"
        arguments {
            a: String
            b: Int
            c: Bool
            d: Float
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments[0].static_type, known(TypeExpr::String));
    assert_eq!(result.arguments[1].static_type, known(TypeExpr::Int));
    assert_eq!(result.arguments[2].static_type, known(TypeExpr::Bool));
    assert_eq!(result.arguments[3].static_type, known(TypeExpr::Float));
}

#[test]
fn parse_still_accepts_lowercase_primitives_during_transition() {
    let input = r#"
        arguments {
            a: String
            b: Int
            c: Bool
            d: Float
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments[0].static_type, known(TypeExpr::String));
    assert_eq!(result.arguments[1].static_type, known(TypeExpr::Int));
    assert_eq!(result.arguments[2].static_type, known(TypeExpr::Bool));
    assert_eq!(result.arguments[3].static_type, known(TypeExpr::Float));
}

#[test]
fn parse_accepts_pascal_case_custom_types() {
    let input = r#"
        arguments {
            id: AwsAccountId
            cidr: Ipv4Cidr
            bucket_arn: Arn
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(
        result.arguments[0].static_type,
        known(crate::parser::bare_type_for_test(
            "aws_account_id".to_string()
        ))
    );
    assert_eq!(
        result.arguments[1].static_type,
        known(crate::parser::bare_type_for_test("ipv4_cidr".to_string()))
    );
    assert_eq!(
        result.arguments[2].static_type,
        known(crate::parser::bare_type_for_test("arn".to_string()))
    );
}

#[test]
fn parse_three_segment_resource_path_is_ref() {
    let input = r#"
        arguments {
            vpc: aws.ec2.Vpc
            bucket: aws.s3.Bucket
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    match expect_known(&result.arguments[0].static_type) {
        TypeExpr::DottedUnresolved(path) => {
            assert_eq!(path.provider, "aws");
            assert_eq!(path.resource_type, "ec2.Vpc");
        }
        other => panic!("expected DottedUnresolved, got {other:?}"),
    }
    match expect_known(&result.arguments[1].static_type) {
        TypeExpr::DottedUnresolved(path) => {
            assert_eq!(path.provider, "aws");
            assert_eq!(path.resource_type, "s3.Bucket");
        }
        other => panic!("expected DottedUnresolved, got {other:?}"),
    }
}

#[test]
fn parse_four_segment_path_with_pascal_tail_is_dotted_unresolved() {
    let input = r#"
        arguments {
            vpc_id: awscc.ec2.VpcId
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert!(matches!(
        result.arguments[0].static_type,
        TypeExpr::DottedUnresolved(_)
    ));
}

#[test]
fn type_expr_ref_display_roundtrips_three_segment_path() {
    let ty = TypeExpr::Ref(ResourceTypePath::new("aws", "ec2.Vpc"));
    assert_eq!(ty.to_string(), "aws.ec2.Vpc");

    let input = format!(r#"arguments {{ v: {} }}"#, ty);
    let parsed = parse(
        &input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(
        parsed.arguments[0].static_type,
        known(TypeExpr::DottedUnresolved(ResourceTypePath::new(
            "aws", "ec2.Vpc"
        )))
    );
}

#[test]
fn parser_rejects_lowercase_primitive_after_phase_c() {
    // Intentionally uses the old snake_case spelling to verify Phase C
    // rejection, so the type annotation below must NOT be mechanically
    // rewritten to PascalCase.
    let input = "arguments { a: string }";
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("unknown type 'string'") && msg.contains("'String'"),
        "expected rejection with hint pointing at 'String', got: {msg}"
    );
}

#[test]
fn parser_rejects_snake_case_custom_type_after_phase_c() {
    let input = "arguments { a: aws_account_id }";
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("unknown type 'aws_account_id'") && !msg.contains("'AwsAccountId'"),
        "expected rejection without an invented bare-name hint, got: {msg}"
    );
}

#[test]
fn parser_does_not_warn_on_new_spelling() {
    let input = r#"
        arguments {
            a: String
            b: AwsAccountId
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert!(
        !result
            .warnings
            .iter()
            .any(|w| w.message.contains("deprecated type spelling")),
        "should not warn on new spellings, got {:?}",
        result.warnings
    );
}

#[test]
fn parse_arguments_block_form_default_only() {
    let input = r#"
        arguments {
            port: Int {
                default = 8080
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments.len(), 1);
    assert_eq!(result.arguments[0].name, "port");
    crate::assert_differ_eq!(
        result.arguments[0]
            .default
            .as_ref()
            .map(|value| value.as_value()),
        Some(Value::Concrete(ConcreteValue::Int(8080))).as_ref()
    );
    assert!(result.arguments[0].description.is_none());
}

#[test]
fn parse_arguments_block_form_empty_block() {
    let input = r#"
        arguments {
            port: Int {}
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments.len(), 1);
    assert_eq!(result.arguments[0].name, "port");
    assert!(result.arguments[0].default.is_none());
    assert!(result.arguments[0].description.is_none());
}

#[test]
fn parse_arguments_block_form_string_default_not_confused_with_description() {
    let input = r#"
        arguments {
            name: String {
                description = "Name of the resource"
                default     = "my-resource"
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments.len(), 1);
    assert_eq!(result.arguments[0].name, "name");
    assert_eq!(result.arguments[0].static_type, known(TypeExpr::String));
    assert_eq!(
        result.arguments[0].description.as_deref(),
        Some("Name of the resource")
    );
    crate::assert_differ_eq!(
        result.arguments[0]
            .default
            .as_ref()
            .map(|value| value.as_value()),
        Some(Value::Concrete(ConcreteValue::String("my-resource".into()))).as_ref()
    );
}

#[test]
fn parse_arguments_block_form_validation_block() {
    let input = r#"
        arguments {
            port: Int {
                description = "Web server port"
                default     = 8080
                validation {
                    condition   = port >= 1 && port <= 65535
                    error_message = "Port must be between 1 and 65535"
                }
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments.len(), 1);
    let arg = &result.arguments[0];
    assert_eq!(arg.name, "port");
    assert_eq!(arg.static_type, known(TypeExpr::Int));
    crate::assert_differ_eq!(
        arg.default.as_ref().map(|value| value.as_value()),
        Some(Value::Concrete(ConcreteValue::Int(8080))).as_ref()
    );
    assert_eq!(arg.description.as_deref(), Some("Web server port"));
    assert_eq!(arg.validations.len(), 1);
    assert_eq!(
        arg.validations[0].error_message.as_deref(),
        Some("Port must be between 1 and 65535")
    );

    // Verify the validate expression structure:
    // port >= 1 && port <= 65535
    match &arg.validations[0].condition {
        ValidateExpr::And(left, right) => {
            match left.as_ref() {
                ValidateExpr::Compare { lhs, op, rhs } => {
                    crate::assert_differ_eq!(*lhs, Box::new(ValidateExpr::Var("port".to_string())));
                    assert_eq!(*op, CompareOp::Gte);
                    crate::assert_differ_eq!(*rhs, Box::new(ValidateExpr::Int(1)));
                }
                other => panic!("Expected Compare, got {:?}", other),
            }
            match right.as_ref() {
                ValidateExpr::Compare { lhs, op, rhs } => {
                    crate::assert_differ_eq!(*lhs, Box::new(ValidateExpr::Var("port".to_string())));
                    assert_eq!(*op, CompareOp::Lte);
                    crate::assert_differ_eq!(*rhs, Box::new(ValidateExpr::Int(65535)));
                }
                other => panic!("Expected Compare, got {:?}", other),
            }
        }
        other => panic!("Expected And, got {:?}", other),
    }
}

#[test]
fn parse_require_and_argument_validation_integer_arithmetic() {
    let input = r#"
        arguments {
            count: Int {
                default = 4
                validation {
                    condition = count % 2 == 0
                    error_message = "count must be even"
                }
            }

        require count / 2 >= 1, "count must be at least two" }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    let ValidateExpr::Compare { lhs, op, rhs } = &result.arguments[0].validations[0].condition
    else {
        panic!("argument validation must retain its comparison");
    };
    assert_eq!(*op, CompareOp::Eq);
    crate::assert_differ_eq!(**rhs, ValidateExpr::Int(0));
    assert!(matches!(
        lhs.as_ref(),
        ValidateExpr::IntegerArithmetic {
            op: crate::integer_arithmetic::IntegerOp::Remainder,
            ..
        }
    ));

    let ValidateExpr::Compare { lhs, op, rhs } = &result.requires[0].condition else {
        panic!("require must retain its comparison");
    };
    assert_eq!(*op, CompareOp::Gte);
    crate::assert_differ_eq!(**rhs, ValidateExpr::Int(1));
    assert!(matches!(
        lhs.as_ref(),
        ValidateExpr::IntegerArithmetic {
            op: crate::integer_arithmetic::IntegerOp::Divide,
            ..
        }
    ));
}

#[test]
fn validation_integer_operator_spans_use_original_lines_after_heredoc() {
    let input = "let p = <<EOT\na\nb\nEOT\narguments {\ncount: Int {\nvalidation {\ncondition = count + 1 > 0\n}\n}\n\nrequire count / 2 >= 1, \"x\" }\n";
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("fixture must parse");

    let ValidateExpr::Compare { lhs, .. } = &result.arguments[0].validations[0].condition else {
        panic!("validation must retain its comparison");
    };
    let ValidateExpr::IntegerArithmetic { operator_span, .. } = lhs.as_ref() else {
        panic!("validation lhs must retain integer arithmetic");
    };
    assert_eq!(
        (operator_span.line(), operator_span.column()),
        (Some(8), Some(19))
    );

    let ValidateExpr::Compare { lhs, .. } = &result.requires[0].condition else {
        panic!("require must retain its comparison");
    };
    let ValidateExpr::IntegerArithmetic { operator_span, .. } = lhs.as_ref() else {
        panic!("require lhs must retain integer arithmetic");
    };
    assert_eq!(
        (operator_span.line(), operator_span.column()),
        (Some(12), Some(15))
    );
}

#[test]
fn parse_arguments_block_form_validate_no_description() {
    let input = r#"
        arguments {
            count: Int {
                validation {
                    condition = count > 0
                }
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments.len(), 1);
    let arg = &result.arguments[0];
    assert_eq!(arg.validations.len(), 1);
    assert!(arg.validations[0].error_message.is_none());
    assert!(arg.description.is_none());
    assert!(arg.default.is_none());
}

#[test]
fn parse_arguments_block_form_validate_with_not() {
    let input = r#"
        arguments {
            enabled: Bool {
                validation {
                    condition = !enabled == false
                }
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments[0].validations.len(), 1);
}

#[test]
fn parse_arguments_block_form_validate_with_or() {
    let input = r#"
        arguments {
            port: Int {
                validation {
                    condition   = port == 80 || port == 443
                    error_message = "Port must be 80 or 443"
                }
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    match &result.arguments[0].validations[0].condition {
        ValidateExpr::Or(_, _) => {}
        other => panic!("Expected Or, got {:?}", other),
    }
}

#[test]
fn parse_arguments_block_form_validate_with_len() {
    let input = r#"
        arguments {
            name: String {
                validation {
                    condition   = len(name) >= 1 && len(name) <= 64
                    error_message = "Name must be between 1 and 64 characters"
                }
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments[0].validations.len(), 1);
    assert_eq!(
        result.arguments[0].validations[0].error_message.as_deref(),
        Some("Name must be between 1 and 64 characters")
    );
}

#[test]
fn parse_arguments_block_form_multiple_validation_blocks() {
    let input = r#"
        arguments {
            port: Int {
                validation {
                    condition   = port >= 1
                    error_message = "Port must be positive"
                }
                validation {
                    condition   = port <= 65535
                    error_message = "Port must be at most 65535"
                }
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments[0].validations.len(), 2);
    assert_eq!(
        result.arguments[0].validations[0].error_message.as_deref(),
        Some("Port must be positive")
    );
    assert_eq!(
        result.arguments[0].validations[1].error_message.as_deref(),
        Some("Port must be at most 65535")
    );
}

#[test]
fn env_missing_var_produces_error_at_parse_time() {
    // Use a var name that is extremely unlikely to be set
    let input = r#"
        provider aws {
            region = aws.Region.ap_northeast_1
        }

        aws.s3.Bucket {
            name = env("CARINA_TEST_NONEXISTENT_VAR_12345")
        }
    "#;

    let result = parse_and_resolve(input);
    assert!(
        result.is_err(),
        "Expected error for missing env var, got: {:?}",
        result
    );
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("CARINA_TEST_NONEXISTENT_VAR_12345"),
        "Error should mention the missing env var name, got: {}",
        err_msg
    );
}

#[test]
fn join_with_resolved_args_still_works() {
    let input = r#"
        provider aws {
            region = aws.Region.ap_northeast_1
        }

        aws.s3.Bucket {
            name = join("-", ["a", "b", "c"])
        }
    "#;

    let result = parse_and_resolve(input).unwrap();
    let resource = &result.resources[0];
    crate::assert_differ_eq!(
        resource.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("a-b-c".into()))),
    );
}

// --- User-defined function tests ---

#[test]
fn user_fn_simple_call() {
    let input = r#"
        fn greet(name) {
            join(" ", ["hello", name])
        }

        let vpc = aws.s3_bucket {
            name = greet("world")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "hello world".into()
        ))),
    );
}

#[test]
fn user_fn_with_default_param() {
    let input = r#"
        fn tag(env, suffix = "default") {
            join("-", [env, suffix])
        }

        let a = aws.s3_bucket {
            name = tag("prod")
        }

        let b = aws.s3_bucket {
            name = tag("prod", "web")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "prod-default".into()
        ))),
    );
    crate::assert_differ_eq!(
        result.resources[1].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("prod-web".into()))),
    );
}

#[test]
fn user_fn_with_local_let() {
    let input = r#"
        fn subnet_name(env, az) {
            let prefix = join("-", [env, "subnet"])
            join("-", [prefix, az])
        }

        let vpc = aws.s3_bucket {
            name = subnet_name("prod", "a")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "prod-subnet-a".into()
        ))),
    );
}

#[test]
fn user_fn_calling_builtin() {
    let input = r#"
        fn upper_name(name) {
            upper(name)
        }

        let vpc = aws.s3_bucket {
            name = upper_name("hello")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("HELLO".into()))),
    );
}

#[test]
fn user_fn_calling_another_fn() {
    let input = r#"
        fn prefix(env) {
            join("-", [env, "app"])
        }

        fn full_name(env, service) {
            join("-", [prefix(env), service])
        }

        let vpc = aws.s3_bucket {
            name = full_name("prod", "web")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "prod-app-web".into()
        ))),
    );
}

#[test]
fn user_fn_recursive_call_errors() {
    let input = r#"
        fn recurse(x) {
            recurse(x)
        }

        let vpc = aws.s3_bucket {
            name = recurse("hello")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("Recursive function call"),
        "Expected recursive function error, got: {err}"
    );
}

#[test]
fn user_fn_missing_required_arg_errors() {
    let input = r#"
        fn greet(name, title) {
            join(" ", [title, name])
        }

        let vpc = aws.s3_bucket {
            name = greet("world")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("expects at least 2"),
        "Expected missing arg error, got: {err}"
    );
}

#[test]
fn user_fn_too_many_args_errors() {
    let input = r#"
        fn greet(name) {
            join(" ", ["hello", name])
        }

        let vpc = aws.s3_bucket {
            name = greet("world", "extra")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("expects at most 1"),
        "Expected too many args error, got: {err}"
    );
}

#[test]
fn user_fn_shadows_builtin_errors() {
    let input = r#"
        fn join(sep, items) {
            sep
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("shadows a built-in function"),
        "Expected shadow error, got: {err}"
    );
}

#[test]
fn user_fn_duplicate_definition_errors() {
    let input = r#"
        fn greet(name) {
            name
        }

        fn greet(x) {
            x
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("duplicate function definition"),
        "Expected duplicate error, got: {err}"
    );
}

#[test]
fn user_fn_stored_in_parsed_file() {
    let input = r#"
        fn greet(name) {
            join(" ", ["hello", name])
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert!(result.user_functions.contains_key("greet"));
    let func = &result.user_functions["greet"];
    assert_eq!(func.name, "greet");
    assert_eq!(func.params.len(), 1);
    assert_eq!(func.params[0].name, "name");
}

#[test]
fn user_fn_no_params() {
    let input = r#"
        fn hello() {
            "hello"
        }

        let vpc = aws.s3_bucket {
            name = hello()
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("hello".into()))),
    );
}

#[test]
fn user_fn_indirect_recursion_errors() {
    let input = r#"
        fn foo(x) {
            bar(x)
        }

        fn bar(x) {
            foo(x)
        }

        let vpc = aws.s3_bucket {
            name = foo("hello")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("Recursive function call"),
        "Expected recursive function error, got: {err}"
    );
}

#[test]
fn user_fn_required_param_after_optional_errors() {
    let input = r#"
        fn bad(a = "x", b) {
            join("-", [a, b])
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("required parameter") && err.contains("cannot follow optional"),
        "Expected param ordering error, got: {err}"
    );
}

#[test]
fn user_fn_with_pipe_operator() {
    let input = r#"
        fn wrap(prefix, val) {
            join("-", [prefix, val])
        }

        let vpc = aws.s3_bucket {
            name = "world" |> wrap("hello")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "hello-world".into()
        ))),
    );
}

#[test]
fn user_fn_with_string_interpolation() {
    let input = r#"
        fn greet(name) {
            join(" ", ["hello", name])
        }

        let vpc = aws.s3_bucket {
            name = "${greet("world")}-suffix"
        }
    "#;

    // The greet() call evaluates to "hello world", which folds into
    // the surrounding "-suffix" literal.
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let name = result.resources[0].get_attr("name").unwrap();
    crate::assert_differ_eq!(
        name,
        &Value::Concrete(ConcreteValue::String("hello world-suffix".into()))
    );
}

#[test]
fn user_fn_interpolation_substitutes_param_inside_string() {
    let input = r#"
        fn bucket_name(env) {
            "myapp-${env}-bucket"
        }

        let bucket = aws.s3_bucket {
            name = bucket_name("prod")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "myapp-prod-bucket".into()
        ))),
    );
}

#[test]
fn user_fn_interpolation_substitutes_local_inside_string() {
    let input = r#"
        fn bucket_name(env) {
            let prefix = "myapp-${env}"
            "${prefix}-bucket"
        }

        let bucket = aws.s3_bucket {
            name = bucket_name("prod")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "myapp-prod-bucket".into()
        ))),
    );
}

#[test]
fn user_fn_typed_param_string() {
    let input = r#"
        fn greet(name: String) {
            join(" ", ["hello", name])
        }

        let vpc = aws.s3_bucket {
            name = greet("world")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.resources.len(), 1);
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "hello world".into()
        ))),
    );
}

#[test]
fn user_fn_typed_param_type_mismatch() {
    let input = r#"
        fn greet(name: String) {
            name
        }

        let vpc = aws.s3_bucket {
            name = greet(42)
        }
    "#;

    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert_eq!(
        msg,
        "Invalid expression at line 7: function 'greet': parameter 'name': expected String, got int (42)"
    );
}

#[test]
fn user_fn_typed_param_int() {
    let input = r#"
        fn double(x: Int) {
            x
        }

        let vpc = aws.s3_bucket {
            name = double("not_int")
        }
    "#;

    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert_eq!(
        msg,
        "Invalid expression at line 7: function 'double': parameter 'x': expected Int, got string 'not_int'"
    );
}

#[test]
fn user_fn_float_param_accepts_int_widening() {
    let input = r#"
        fn number(value: Float) {
            value
        }

        let result = aws.s3_bucket {
            name = number(42)
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        parsed.is_ok(),
        "an Int function argument must widen to Float: {:?}",
        parsed.err()
    );
}

#[test]
fn user_fn_checks_evaluated_builtin_string_results_at_the_parameter_boundary() {
    for (label, expression) in [("upper", "upper('x')"), ("join", "join(',', ['a'])")] {
        let input = format!(
            r#"
fn f(x: Int): String {{ 'a' }}
let result = mock.test.resource {{
    name = f({expression})
}}
"#
        );

        let error = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("a concrete String builtin result must not satisfy Int")
        .to_string();
        assert!(
            error.contains("function 'f': parameter 'x': expected Int, got string"),
            "{label}: {error}"
        );
        assert!(!error.contains("return value"), "{label}: {error}");
    }
}

#[test]
fn user_fn_accepts_evaluated_builtin_int_result_at_the_parameter_boundary() {
    let input = r#"
fn g(x: Int): Int { x }
let result = mock.test.resource {
    name = g(length([1, 2]))
}
"#;

    parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("length(list) returns an Int accepted by an Int parameter");
}

#[test]
fn user_fn_list_param_checks_element_types() {
    let input = r#"
        fn numbers(values: list(Int)) {
            values
        }

        let result = aws.s3_bucket {
            name = numbers(["not-an-int"])
        }
    "#;

    let error = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a String element must not satisfy list(Int)")
    .to_string();
    assert!(error.contains("list element 0"), "{error}");
}

#[test]
fn user_fn_typed_param_with_default() {
    let input = r#"
        fn tag(env: String, suffix: String = "default") {
            join("-", [env, suffix])
        }

        let a = aws.s3_bucket {
            name = tag("prod")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "prod-default".into()
        ))),
    );
}

#[test]
fn user_fn_mixed_typed_and_untyped() {
    let input = r#"
        fn tag(env, suffix: String) {
            join("-", [env, suffix])
        }

        let a = aws.s3_bucket {
            name = tag("prod", "web")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.resources[0].get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("prod-web".into()))),
    );
}

#[test]
fn user_fn_typed_param_bool_mismatch() {
    let input = r#"
        fn check(flag: Bool) {
            flag
        }

        let vpc = aws.s3_bucket {
            name = check("not_bool")
        }
    "#;

    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert_eq!(
        msg,
        "Invalid expression at line 7: function 'check': parameter 'flag': expected Bool, got string 'not_bool'. Use true or false."
    );
}

#[test]
fn typed_user_fn_accepts_value_unknown_in_deferred_for_body() {
    // RFC #2371 stage 3: a deferred for-expression binds the loop var
    // to `Value::Deferred(DeferredValue::Placeholder(LoopSlot::Value))` during template parsing. If a typed
    // user function is invoked with that placeholder, `check_fn_arg_type`
    // must skip the type check (the concrete type resolves at upstream
    // apply). Without the skip, parsing fails with `expects type 'String'`.
    let input = r#"
        fn label(s: String) {
            s
        }

        let net = upstream_state {
            source = "../net"
        }

        for x in net.names {
            aws.s3_bucket {
                name = label(x)
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_ok(),
        "deferred-for body must accept typed user fn called with Unknown loop var, got: {:?}",
        result.err()
    );
}

#[test]
fn typed_return_user_fn_accepts_value_unknown_in_deferred_for_body() {
    // Same skip rule must apply to return-type checking. The user fn
    // here has both a typed param and a typed return; both must let
    // `Value::Deferred(DeferredValue::Unknown)` pass through.
    let input = r#"
        fn label(s: String): String {
            s
        }

        let net = upstream_state {
            source = "../net"
        }

        for x in net.names {
            aws.s3_bucket {
                name = label(x)
            }
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_ok(),
        "typed-return user fn must accept Unknown propagation, got: {:?}",
        result.err()
    );
}

#[test]
fn user_fn_param_type_stored_in_parsed_file() {
    let input = r#"
        fn greet(name: String, count: Int) {
            name
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let func = result.user_functions.get("greet").unwrap();
    assert_eq!(func.params[0].param_type, Some(TypeExpr::String));
    assert_eq!(func.params[1].param_type, Some(TypeExpr::Int));
}

#[test]
fn user_fn_untyped_param_type_is_none() {
    let input = r#"
        fn greet(name) {
            name
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let func = result.user_functions.get("greet").unwrap();
    assert_eq!(func.params[0].param_type, None);
}

#[test]
fn user_fn_return_type_string() {
    let input = r#"
        fn greet(name: String): String {
            name
        }

        let vpc = aws.s3_bucket {
            name = greet("hello")
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let func = result.user_functions.get("greet").unwrap();
    assert_eq!(func.return_type, Some(TypeExpr::String));
}

#[test]
fn user_fn_return_type_none_when_omitted() {
    let input = r#"
        fn greet(name) {
            name
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let func = result.user_functions.get("greet").unwrap();
    assert_eq!(func.return_type, None);
}

#[test]
fn user_fn_return_type_mismatch_value() {
    let input = r#"
        fn bad(): String {
            42
        }

        let vpc = aws.s3_bucket {
            name = bad()
        }
    "#;

    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert_eq!(
        msg,
        "test.crn:3:13: User-defined function error: function 'bad': return value: expected String, got int (42)"
    );
    let finding = err
        .element_diagnostic()
        .expect("parser-owned return expression");
    assert_eq!(finding.location().span().start_line(), 3);
    assert_eq!(
        &input[finding.location().span().start_byte()..finding.location().span().end_byte()],
        "42"
    );
}

#[test]
fn user_fn_float_return_accepts_int_widening() {
    let input = r#"
        fn number(): Float {
            42
        }

        let result = aws.s3_bucket {
            name = number()
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        parsed.is_ok(),
        "an Int function return must widen to Float: {:?}",
        parsed.err()
    );
}

#[test]
fn user_fn_list_return_checks_element_types() {
    let input = r#"
        fn numbers(): list(Int) {
            ["not-an-int"]
        }

        let result = aws.s3_bucket {
            name = numbers()
        }
    "#;

    let error = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a String element must not satisfy list(Int)")
    .to_string();
    assert!(error.contains("list element 0"), "{error}");
}

#[test]
fn user_fn_literal_union_checks_parameters_and_returns() {
    let bad_argument = r#"
        fn environment(value: 'dev' | 'prod'): 'dev' | 'prod' {
            value
        }

        let result = aws.s3_bucket {
            name = environment("stg")
        }
    "#;
    let error = parse(
        bad_argument,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("an out-of-set function argument must be rejected")
    .to_string();
    assert!(error.contains("'dev' | 'prod'"), "{error}");

    let bad_return = r#"
        fn environment(): 'dev' | 'prod' {
            "stg"
        }

        let result = aws.s3_bucket {
            name = environment()
        }
    "#;
    let error = parse(
        bad_return,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("an out-of-set function return must be rejected")
    .to_string();
    assert!(error.contains("'dev' | 'prod'"), "{error}");
}

#[test]
fn parse_custom_schema_type_in_fn_param() {
    // Custom schema types like ipv4_cidr, ipv4_address, arn should be accepted as type annotations
    let input = r#"
        fn format_cidr(cidr_block: Ipv4Cidr) {
            cidr_block
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let func = result.user_functions.get("format_cidr").unwrap();
    assert_eq!(func.params[0].name, "cidr_block");
    assert_eq!(
        func.params[0].param_type,
        Some(crate::parser::bare_type_for_test("ipv4_cidr".to_string()))
    );
}

#[test]
fn parse_ipv4_address_type_in_fn_param() {
    let input = r#"
        fn f(addr: Ipv4Address) {
            addr
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let func = result.user_functions.get("f").unwrap();
    assert_eq!(
        func.params[0].param_type,
        Some(crate::parser::bare_type_for_test(
            "ipv4_address".to_string()
        ))
    );
}

#[test]
fn parse_arn_type_in_fn_param() {
    let input = r#"
        fn f(role: Arn) {
            role
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let func = result.user_functions.get("f").unwrap();
    assert_eq!(
        func.params[0].param_type,
        Some(crate::parser::bare_type_for_test("arn".to_string()))
    );
}

#[test]
fn parse_custom_type_in_list_generic() {
    let input = r#"
        fn f(cidrs: list(Ipv4Cidr)) {
            cidrs
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let func = result.user_functions.get("f").unwrap();
    assert_eq!(
        func.params[0].param_type,
        Some(TypeExpr::List(Box::new(crate::parser::bare_type_for_test(
            "ipv4_cidr".to_string()
        ))))
    );
}

#[test]
fn parse_custom_type_in_module_arguments() {
    let input = r#"
        arguments {
            vpc_cidr: Ipv4Cidr
            server_ip: Ipv4Address
        }

        awscc.ec2.Vpc {
            name       = "test"
            cidr_block = vpc_cidr
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.arguments[0].name, "vpc_cidr");
    assert_eq!(
        result.arguments[0].static_type,
        known(crate::parser::bare_type_for_test("ipv4_cidr".to_string()))
    );
    assert_eq!(result.arguments[1].name, "server_ip");
    assert_eq!(
        result.arguments[1].static_type,
        known(crate::parser::bare_type_for_test(
            "ipv4_address".to_string()
        ))
    );
}

#[test]
fn parse_custom_type_in_attributes() {
    let input = r#"
        attributes {
            block: Ipv4Cidr = vpc.cidr_block
        }

        let vpc = awscc.ec2.Vpc {
            name       = "test"
            cidr_block = "10.0.0.0/16"
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(
        result.attribute_params[0].static_type,
        known_opt(crate::parser::bare_type_for_test("ipv4_cidr".to_string()))
    );
}

#[test]
fn type_expr_display_simple() {
    assert_eq!(
        crate::parser::bare_type_for_test("ipv4_cidr".to_string()).to_string(),
        "Ipv4Cidr"
    );
    assert_eq!(
        crate::parser::bare_type_for_test("ipv4_address".to_string()).to_string(),
        "Ipv4Address"
    );
    assert_eq!(
        crate::parser::bare_type_for_test("arn".to_string()).to_string(),
        "Arn"
    );
}

#[test]
fn type_expr_display_simple_is_pascal_case() {
    assert_eq!(
        crate::parser::bare_type_for_test("aws_account_id".to_string()).to_string(),
        "AwsAccountId"
    );
    assert_eq!(
        crate::parser::bare_type_for_test("ipv4_cidr".to_string()).to_string(),
        "Ipv4Cidr"
    );
    assert_eq!(
        crate::parser::bare_type_for_test("arn".to_string()).to_string(),
        "Arn"
    );
}

// --- Issue #1285: Validate fn call arguments for custom types ---

#[test]
fn user_fn_domain_name_custom_types_validate_arguments() {
    for (type_name, domain, valid) in [
        ("DomainName", "example.com", true),
        ("DomainName", "EXAMPLE.Com.", true),
        ("DomainName", "*.example.com", false),
        ("DomainName", "example..com", false),
        ("DomainName", "localhost", false),
        ("WildcardDomainName", "example.com", true),
        ("WildcardDomainName", "*.example.com.", true),
        ("WildcardDomainName", "a.*.com", false),
        ("WildcardDomainName", "*.com", false),
    ] {
        let input = format!(
            "fn f(domain: {type_name}) {{ domain }}\nlet b = aws.s3_bucket {{ name = f({domain:?}) }}"
        );
        let result = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        if valid {
            assert!(result.is_ok(), "{type_name}: {domain:?}: {result:?}");
        } else {
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains(&format!("parameter 'domain': expected {type_name}")),
                "{message}"
            );
        }
    }
}

#[test]
fn user_fn_https_url_custom_type_validates_arguments() {
    for (url, valid) in [
        ("https://example.com:8443/oidc?q=1#keys", true),
        ("http://example.com", false),
        ("https://user@example.com", false),
    ] {
        let input =
            format!("fn f(url: HttpsUrl) {{ url }}\nlet b = aws.s3_bucket {{ name = f({url:?}) }}");
        let result = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        if valid {
            assert!(result.is_ok(), "{url:?}: {result:?}");
        } else {
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains("parameter 'url': expected HttpsUrl"),
                "{message}"
            );
        }
    }
}

#[test]
fn user_fn_https_url_custom_type_validates_return_values() {
    for (url, valid) in [
        ("https://[2001:db8::1]/keys", true),
        ("https://example.com:65536/keys", false),
    ] {
        let input =
            format!("fn f(): HttpsUrl {{ {url:?} }}\nlet b = aws.s3_bucket {{ name = f() }}");
        let result = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        if valid {
            assert!(result.is_ok(), "{url:?}: {result:?}");
        } else {
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains("return value: expected HttpsUrl"),
                "{message}"
            );
        }
    }
}

#[test]
fn user_fn_custom_type_cidr_arg_valid() {
    let input = r#"
        fn f(x: Ipv4Cidr) { x }

        let b = aws.s3_bucket {
            name = f("10.0.0.0/16")
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());
}

#[test]
fn user_fn_custom_type_cidr_arg_invalid() {
    let input = r#"
        fn f(x: Ipv4Cidr) { x }

        let b = aws.s3_bucket {
            name = f("invalid")
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("parameter 'x': expected Ipv4Cidr"),
        "Expected ipv4_cidr validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_ipv4_address_arg_valid() {
    let input = r#"
        fn f(x: Ipv4Address) { x }

        let b = aws.s3_bucket {
            name = f("10.0.0.1")
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());
}

#[test]
fn user_fn_custom_type_ipv4_address_arg_invalid() {
    let input = r#"
        fn f(x: Ipv4Address) { x }

        let b = aws.s3_bucket {
            name = f("invalid")
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("parameter 'x': expected Ipv4Address"),
        "Expected ipv4_address validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_ipv6_cidr_arg_valid() {
    let input = r#"
        fn f(x: Ipv6Cidr) { x }

        let b = aws.s3_bucket {
            name = f("2001:db8::/32")
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());
}

#[test]
fn user_fn_custom_type_ipv6_cidr_arg_invalid() {
    let input = r#"
        fn f(x: Ipv6Cidr) { x }

        let b = aws.s3_bucket {
            name = f("invalid")
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("parameter 'x': expected Ipv6Cidr"),
        "Expected ipv6_cidr validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_ipv6_address_arg_valid() {
    let input = r#"
        fn f(x: Ipv6Address) { x }

        let b = aws.s3_bucket {
            name = f("2001:db8::1")
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());
}

#[test]
fn user_fn_custom_type_http_response_status_code_arg_valid() {
    let input = r#"
        fn f(x: HttpResponseStatusCode) { x }

        let b = aws.s3_bucket {
            name = f("200")
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());
}

#[test]
fn user_fn_custom_type_http_response_status_code_arg_invalid() {
    let input = r#"
        fn f(x: HttpResponseStatusCode) { x }

        let b = aws.s3_bucket {
            name = f("nonsense")
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("parameter 'x': expected HttpResponseStatusCode"),
        "Expected http_response_status_code validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_redirect_protocol_arg_valid_invalid() {
    let valid = r##"
        fn f(x: RedirectProtocol) { x }

        let b = aws.s3_bucket {
            name = f("#{protocol}")
        }
    "##;
    let result = parse(
        valid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());

    let invalid = r##"
        fn f(x: RedirectProtocol) { x }

        let b = aws.s3_bucket {
            name = f("#{path}")
        }
    "##;
    let err = parse(
        invalid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("parameter 'x': expected RedirectProtocol"),
        "Expected redirect_protocol validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_redirect_host_arg_valid_invalid() {
    let valid = r##"
        fn f(x: RedirectHost) { x }

        let b = aws.s3_bucket {
            name = f("www-#{host}")
        }
    "##;
    let result = parse(
        valid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());

    let invalid = r##"
        fn f(x: RedirectHost) { x }

        let b = aws.s3_bucket {
            name = f("#{path}")
        }
    "##;
    let err = parse(
        invalid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("parameter 'x': expected RedirectHost"),
        "Expected redirect_host validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_redirect_port_arg_valid_invalid() {
    let valid = r##"
        fn f(x: RedirectPort) { x }

        let b = aws.s3_bucket {
            name = f("#{port}")
        }
    "##;
    let result = parse(
        valid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());

    let invalid = r##"
        fn f(x: RedirectPort) { x }

        let b = aws.s3_bucket {
            name = f("65536")
        }
    "##;
    let err = parse(
        invalid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("parameter 'x': expected RedirectPort"),
        "Expected redirect_port validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_redirect_path_arg_valid_invalid() {
    let valid = r##"
        fn f(x: RedirectPath) { x }

        let b = aws.s3_bucket {
            name = f("/#{host}/#{path}")
        }
    "##;
    let result = parse(
        valid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());

    let invalid = r##"
        fn f(x: RedirectPath) { x }

        let b = aws.s3_bucket {
            name = f("#{path}")
        }
    "##;
    let err = parse(
        invalid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("parameter 'x': expected RedirectPath"),
        "Expected redirect_path validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_redirect_query_arg_valid_invalid() {
    let valid = r##"
        fn f(x: RedirectQuery) { x }

        let b = aws.s3_bucket {
            name = f("next=#{path}&q=#{query}")
        }
    "##;
    let result = parse(
        valid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());

    let invalid = r##"
        fn f(x: RedirectQuery) { x }

        let b = aws.s3_bucket {
            name = f("#{bogus}")
        }
    "##;
    let err = parse(
        invalid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("parameter 'x': expected RedirectQuery"),
        "Expected redirect_query validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_ipv6_address_arg_invalid() {
    let input = r#"
        fn f(x: Ipv6Address) { x }

        let b = aws.s3_bucket {
            name = f("invalid")
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("parameter 'x': expected Ipv6Address"),
        "Expected ipv6_address validation error, got: {msg}"
    );
}

#[test]
fn user_fn_arn_argument_defers_without_schemas_and_rejects_unknown_loaded_type() {
    let input = r#"
        fn f(x: Arn) { x }

        let b = aws.s3_bucket {
            name = f("arn:aws:s3:::my-bucket")
        }
    "#;
    let source_file = std::path::Path::new("/project/main.crn");
    let parsed = parse_file(
        input,
        source_file,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("bootstrap parsing must retain the unresolved check");
    assert!(matches!(
        parsed.resources[0].attributes["name"],
        Value::Deferred(DeferredValue::ResolvedFunctionCall { .. })
    ));
    let checks = parsed
        .parser_binding_metadata
        .pending_function_type_checks();
    assert_eq!(checks.len(), 1, "the argument check must remain pending");
    assert_eq!(checks[0].function_name, "f");
    assert_eq!(checks[0].source_line, 5);
    assert_eq!(checks[0].source_file.as_deref(), Some(source_file));
    assert!(matches!(
        parsed.user_functions["f"].params[0].param_type,
        Some(TypeExpr::UnloadedSchemaType(_))
    ));
    let loaded = ProviderContext {
        custom_types: crate::parser::ProviderCustomTypes::loaded(
            Default::default(),
            Box::new(|_, _| panic!("an unknown type must never validate")),
        ),
        ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
    };
    let error = parse(input, &loaded).expect_err("a loaded catalog must reject an undeclared Arn");
    assert!(
        error.to_string().contains("unknown custom type 'Arn'"),
        "{error}"
    );
}

#[test]
fn user_fn_unloaded_custom_type_return_defers_until_schemas_are_loaded() {
    let parsed = parse(
        "fn f(): AccountId { 'account' }\nlet value = f()\n",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("an unloaded return annotation must preserve the deferred call");
    assert!(matches!(
        parsed.variables["value"].as_value(),
        Value::Deferred(DeferredValue::ResolvedFunctionCall { .. })
    ));
}

#[test]
fn user_fn_unloaded_custom_type_argument_defers_until_schemas_are_loaded() {
    let parsed = parse(
        "fn f(x: AccountId) { x }\nlet value = f('account')\n",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("an unloaded parameter annotation must preserve the deferred call");
    assert!(matches!(
        parsed.variables["value"].as_value(),
        Value::Deferred(DeferredValue::ResolvedFunctionCall { .. })
    ));
}

#[test]
fn user_fn_custom_type_arg_resource_ref_skipped() {
    // ResourceRef values should be accepted (resolved later)
    let input = r#"
        fn f(x: Ipv4Cidr) { x }

        let vpc = awscc.ec2.Vpc {
            cidr_block = "10.0.0.0/16"
        }

        let b = aws.s3_bucket {
            name = f(vpc.cidr_block)
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());
}

// --- Issue #1284: Validate fn return type for custom types ---

#[test]
fn user_fn_custom_type_return_cidr_valid() {
    let input = r#"
        fn f(): Ipv4Cidr { "10.0.0.0/16" }

        let b = aws.s3_bucket {
            name = f()
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());
}

#[test]
fn user_fn_custom_type_return_cidr_invalid() {
    let input = r#"
        fn f(): Ipv4Cidr { "invalid" }

        let b = aws.s3_bucket {
            name = f()
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("return value: expected Ipv4Cidr"),
        "Expected ipv4_cidr validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_return_ipv4_address_invalid() {
    let input = r#"
        fn f(): Ipv4Address { "invalid" }

        let b = aws.s3_bucket {
            name = f()
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("return value: expected Ipv4Address"),
        "Expected ipv4_address validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_return_http_response_status_code_valid() {
    let input = r#"
        fn f(): HttpResponseStatusCode { "200" }

        let b = aws.s3_bucket {
            name = f()
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());
}

#[test]
fn user_fn_custom_type_return_http_response_status_code_invalid() {
    let input = r#"
        fn f(): HttpResponseStatusCode { "100" }

        let b = aws.s3_bucket {
            name = f()
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("return value: expected HttpResponseStatusCode"),
        "Expected http_response_status_code validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_return_redirect_protocol_valid_invalid() {
    let valid = r##"
        fn f(): RedirectProtocol { "HTTPS" }

        let b = aws.s3_bucket {
            name = f()
        }
    "##;
    let result = parse(
        valid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());

    let invalid = r##"
        fn f(): RedirectProtocol { "#{path}" }

        let b = aws.s3_bucket {
            name = f()
        }
    "##;
    let err = parse(
        invalid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("return value: expected RedirectProtocol"),
        "Expected redirect_protocol validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_return_redirect_host_valid_invalid() {
    let valid = r##"
        fn f(): RedirectHost { "api-#{host}" }

        let b = aws.s3_bucket {
            name = f()
        }
    "##;
    let result = parse(
        valid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());

    let invalid = r##"
        fn f(): RedirectHost { "#{path}" }

        let b = aws.s3_bucket {
            name = f()
        }
    "##;
    let err = parse(
        invalid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("return value: expected RedirectHost"),
        "Expected redirect_host validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_return_redirect_port_valid_invalid() {
    let valid = r##"
        fn f(): RedirectPort { "443" }

        let b = aws.s3_bucket {
            name = f()
        }
    "##;
    let result = parse(
        valid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());

    let invalid = r##"
        fn f(): RedirectPort { "0" }

        let b = aws.s3_bucket {
            name = f()
        }
    "##;
    let err = parse(
        invalid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("return value: expected RedirectPort"),
        "Expected redirect_port validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_return_redirect_path_valid_invalid() {
    let valid = r##"
        fn f(): RedirectPath { "/#{path}" }

        let b = aws.s3_bucket {
            name = f()
        }
    "##;
    let result = parse(
        valid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());

    let invalid = r##"
        fn f(): RedirectPath { "relative" }

        let b = aws.s3_bucket {
            name = f()
        }
    "##;
    let err = parse(
        invalid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("return value: expected RedirectPath"),
        "Expected redirect_path validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_return_redirect_query_valid_invalid() {
    let valid = r##"
        fn f(): RedirectQuery { "next=#{path}&q=#{query}" }

        let b = aws.s3_bucket {
            name = f()
        }
    "##;
    let result = parse(
        valid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_ok(), "Expected OK, got: {:?}", result.err());

    let invalid = r##"
        fn f(): RedirectQuery { "#{bogus}" }

        let b = aws.s3_bucket {
            name = f()
        }
    "##;
    let err = parse(
        invalid,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("return value: expected RedirectQuery"),
        "Expected redirect_query validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_return_ipv6_cidr_invalid() {
    let input = r#"
        fn f(): Ipv6Cidr { "invalid" }

        let b = aws.s3_bucket {
            name = f()
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("return value: expected Ipv6Cidr"),
        "Expected ipv6_cidr validation error, got: {msg}"
    );
}

#[test]
fn user_fn_custom_type_return_ipv6_address_invalid() {
    let input = r#"
        fn f(): Ipv6Address { "invalid" }

        let b = aws.s3_bucket {
            name = f()
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("return value: expected Ipv6Address"),
        "Expected ipv6_address validation error, got: {msg}"
    );
}

// --- ProviderContext tests ---

#[test]
fn parse_env_resource_keeps_runtime_plan_and_state_plaintext() {
    let variable = "CARINA_3849_RESOURCE_ENV";
    let plaintext = "hunter2SECRET";
    let config = ProviderContext::new(crate::EnvironmentSnapshot::new([(
        variable.to_string(),
        plaintext.into(),
    )]));
    let input = format!(
        r#"
        let my_bucket = aws.s3_bucket {{
            name = env('{variable}')
        }}
    "#
    );

    let mut parsed = parse(&input, &config).unwrap();
    resolve_resource_refs_with_config(&mut parsed, &config).unwrap();

    let value = parsed.resources[0].get_attr("name").unwrap();
    assert_eq!(
        crate::ValueDescription::of(value).to_string(),
        "string 'hunter2SECRET'"
    );
    assert_eq!(crate::value::format_value(value), "'hunter2SECRET'");
    assert_eq!(
        crate::value::value_to_json(&expanded_value(value)).unwrap(),
        serde_json::json!(plaintext)
    );
}

#[test]
fn env_derived_provider_attribute_error_shows_plaintext() {
    let variable = "CARINA_3849_PROVIDER_ATTRIBUTE";
    let plaintext = "hunter2SECRET";
    let config = ProviderContext::new(crate::EnvironmentSnapshot::new([(
        variable.to_string(),
        plaintext.into(),
    )]));
    let input = format!(
        r#"
        fn version() {{ env('{variable}') }}
        provider mock {{
            x = {{ available = 1 }}[version()]
        }}
    "#
    );

    let error = parse(&input, &config).expect_err("missing provider attribute map key");
    let message = error.to_string();

    assert!(
        message.contains(&format!("key '{plaintext}' not found in map")),
        "message={message}"
    );
    assert!(
        !message.contains(crate::schema::SECRET_VALUE_MASK),
        "message={message}"
    );
}

#[test]
fn env_derived_subscript_is_shown_in_unresolved_reference_diagnostic() {
    let variable = "CARINA_3849_SUBSCRIPT_KEY";
    let plaintext = "hunter2SECRET";
    let config = ProviderContext::new(crate::EnvironmentSnapshot::new([(
        variable.to_string(),
        plaintext.into(),
    )]));
    let input = format!(
        r#"
        fn key() {{ env('{variable}') }}
        let unresolved = missing.value[key()]
    "#
    );

    let parsed = parse(&input, &config).expect("parse");
    let value = parsed
        .variables
        .get("unresolved")
        .map(|value| value.as_value())
        .expect("unresolved binding");
    let message = crate::value::value_to_json(&expanded_value(value))
        .expect_err("reference remains unresolved")
        .to_string();

    assert!(message.contains(plaintext), "message={message}");
    assert!(
        !message.contains(crate::schema::SECRET_VALUE_MASK),
        "message={message}"
    );
}

#[test]
fn env_derived_pre_field_subscript_is_shown_in_unresolved_reference_diagnostic() {
    let variable = "CARINA_3849_PRE_FIELD_SUBSCRIPT_KEY";
    let plaintext = "hunter2SECRET";
    let config = ProviderContext::new(crate::EnvironmentSnapshot::new([(
        variable.to_string(),
        plaintext.into(),
    )]));
    let input = format!(
        r#"
        fn key() {{ env('{variable}') }}
        let unresolved = missing[key()].value
    "#
    );

    let parsed = parse(&input, &config).expect("parse");
    let value = parsed
        .variables
        .get("unresolved")
        .map(|value| value.as_value())
        .expect("unresolved binding");
    let message = crate::value::value_to_json(&expanded_value(value))
        .expect_err("reference remains unresolved")
        .to_string();

    assert!(message.contains(plaintext), "message={message}");
    assert!(
        !message.contains(crate::schema::SECRET_VALUE_MASK),
        "message={message}"
    );
}

#[test]
fn parse_decrypt_uses_config_decryptor() {
    let config = ProviderContext {
        decryptor: Some(std::sync::Arc::new(|ciphertext, _key| {
            Ok(format!("decrypted:{ciphertext}"))
        })),
        ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
    };

    // decrypt() in resource attributes is resolved during resolve_resource_refs,
    // so we need to parse and then resolve with config.
    let input = r#"
        let my_bucket = aws.s3_bucket {
            name   = "test-bucket"
            secret = decrypt("AQICAHh")
        }
    "#;
    let mut parsed = parse(input, &config).unwrap();
    resolve_resource_refs_with_config(&mut parsed, &config).unwrap();
    assert_eq!(parsed.resources.len(), 1); // allow: direct — fixture test inspection
    let secret_val = parsed.resources[0].get_attr("secret").unwrap();
    crate::assert_differ_eq!(
        *secret_val,
        Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("decrypted:AQICAHh".into())
            ))
        ))
    );
    assert_eq!(crate::value::format_value(secret_val), "(secret)");
    let state_value = crate::value::value_to_json(&expanded_value(secret_val)).unwrap();
    let digest = state_value[crate::value::PERSISTED_SECRET_KEY]
        .as_str()
        .expect("Argon2id secret digest");
    assert!(crate::resource::RedactedSecretHash::from_encoded_digest(digest).is_some());
    assert!(!state_value.to_string().contains("decrypted:AQICAHh"));
}

#[test]
fn parse_decrypt_without_decryptor_errors() {
    let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());

    let input = r#"
        let my_bucket = aws.s3_bucket {
            name   = "test-bucket"
            secret = decrypt("AQICAHh")
        }
    "#;
    let result = parse(input, &config)
        .and_then(|mut parsed| resolve_resource_refs_with_config(&mut parsed, &config));
    assert!(result.is_err());
    let msg = format!("{}", result.unwrap_err());
    assert!(
        msg.contains("requires a configured provider"),
        "Expected decryptor error, got: {msg}"
    );
}

#[test]
fn builtin_custom_type_validation_uses_declared_scalar_kind() {
    let error = validate_custom_type(
        &TypeIdentity::bare("PositiveInt"),
        &(ExpandedValue::Concrete(ExpandedConcreteValue::String("5".into())))
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .unwrap()
            .into_known()
            .unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a string cannot satisfy an Int refinement")
    .to_string();

    assert!(
        error.contains("Type mismatch: expected PositiveInt"),
        "{error}"
    );
    assert!(!error.contains("unknown custom type"), "{error}");
}

#[test]
fn unresolved_simple_custom_type_never_falls_back_to_a_provider_validator() {
    let identity = TypeIdentity::bare("CustomType");
    let config = ProviderContext {
        custom_types: crate::parser::ProviderCustomTypes::loaded(
            std::collections::HashSet::from([crate::parser::OwnedTypeIdentity::provider(
                "test",
                identity.clone(),
                crate::schema::RefinedScalarKind::String,
            )]),
            Box::new(|_target, _value| {
                panic!("an unresolved Simple node must not enter provider routing")
            }),
        ),
        ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
    };

    let error = validate_custom_type(
        &TypeIdentity::bare("CustomType"),
        &(ExpandedValue::Concrete(ExpandedConcreteValue::String("valid-data".into())))
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .unwrap()
            .into_known()
            .unwrap(),
        &config,
    )
    .expect_err("provider-owned bare types must be represented as SchemaType");
    assert!(
        error.to_string().contains("owner-qualified schema type"),
        "{error}"
    );
}

#[test]
fn provider_context_lookup_preserves_typed_custom_validation_errors() {
    let identity = TypeIdentity::bare("CustomType");
    let declaration =
        PatternAttributeType::refined_string(Some(identity.clone()), None, None, None);
    let config = ProviderContext {
        custom_types: crate::parser::ProviderCustomTypes::loaded(
            Default::default(),
            Box::new(move |_target, _value| {
                Err(
                    crate::parser::CustomTypeValidationError::MissingDeclaration {
                        owner: "missing".to_string(),
                        identity: identity.clone(),
                    },
                )
            }),
        ),
        ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
    };
    let mut registry = crate::schema::SchemaRegistry::new();
    registry.insert(
        "missing",
        PatternResourceSchema::new("test.Missing")
            .attribute(PatternAttributeSchema::optional("value", declaration.clone()).build())
            .validate()
            .expect("typed-error fixture schema must validate"),
    );
    let schema = registry
        .get(
            "missing",
            "test.Missing",
            crate::schema::SchemaKind::Resource,
        )
        .expect("typed-error fixture schema must be registered");
    let error = crate::test_utils::admit_resource_attributes(
        schema,
        &indexmap::IndexMap::<String, ExpandedValue>::from([(
            "value".to_string(),
            ExpandedValue::Concrete(ExpandedConcreteValue::String("value".into())),
        )]),
        &|_| false,
        &config.custom_types,
    )
    .expect_err("the resolver's typed error must cross the schema lookup adapter");

    let [
        crate::schema::TypeError::CustomTypeValidation {
            error,
            attribute: Some(attribute),
        },
    ] = error.as_slice()
    else {
        panic!("expected typed custom-type validation error");
    };
    assert_eq!(attribute, "value");
    assert!(matches!(
        error.as_ref(),
        crate::parser::CustomTypeValidationError::MissingDeclaration { owner, .. }
            if owner == "missing"
    ));
}

#[test]
fn schema_custom_type_validation_accepts_a_loaded_context_witness() {
    let owned = crate::parser::OwnedTypeIdentity::provider(
        "test",
        TypeIdentity::from_dotted("test.Widget.Id"),
        crate::schema::RefinedScalarKind::String,
    );

    validate_schema_custom_type(
        &owned,
        &(ExpandedValue::Concrete(ExpandedConcreteValue::String("widget-1".into())))
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .unwrap()
            .into_known()
            .unwrap(),
        &crate::parser::LoadedProviderContext::empty_for_test(),
    )
    .expect("the loaded fixture resolver accepts the annotation");
}

#[test]
fn schema_custom_type_validation_preserves_bridge_decode_error_chain() {
    let owned = crate::parser::OwnedTypeIdentity::provider(
        "test",
        TypeIdentity::bare("Count"),
        crate::schema::RefinedScalarKind::Int,
    )
    .unbounded_witness_for_test();
    let config = ProviderContext {
        custom_types: crate::parser::ProviderCustomTypes::loaded(
            HashSet::from([(*owned).clone()]),
            Box::new(|_, _| Ok(())),
        )
        // This fixture accepts enum text so the resolved Int witness below
        // exercises bridge decoding after the declaration's local check.
        .with_declarations_for_test(std::collections::BTreeMap::from([(
            "test".into(),
            vec![crate::schema::CompiledAttributeType::enum_(
                owned.identity().clone(),
                None,
                Vec::new(),
                None,
                None,
            )],
        )])),
        ..ProviderContext::new(crate::EnvironmentSnapshot::empty())
    };
    let value = ExpandedValue::Concrete(ExpandedConcreteValue::EnumIdentifier(
        crate::resource::RawEnumIdentifier::parse("not_an_integer"),
    ));

    let error = super::functions::validate_schema_custom_type_with_context(
        &owned,
        &value
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .unwrap()
            .into_known()
            .unwrap(),
        &config,
    )
    .expect_err("invalid integer bridge text must fail decoding");
    let message = error.to_string();
    assert!(
        message.contains("invalid integer bridge value"),
        "{message}"
    );
    assert!(
        message.contains("invalid digit found in string"),
        "{message}"
    );
}

#[test]
fn secret_custom_type_values_do_not_reach_the_provider_resolver() {
    let identity = TypeIdentity::from_dotted("test.Widget.SecretId");
    let config = crate::parser::LoadedProviderContext::for_test(ProviderContext {
        custom_types: crate::parser::ProviderCustomTypes::loaded(
            std::collections::HashSet::from([crate::parser::OwnedTypeIdentity::provider(
                "test",
                identity.clone(),
                crate::schema::RefinedScalarKind::String,
            )]),
            Box::new(|_target, _value| panic!("secret plaintext reached provider validation")),
        ),
        ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
    });

    validate_schema_custom_type(
        &crate::parser::OwnedTypeIdentity::provider(
            "test",
            identity,
            crate::schema::RefinedScalarKind::String,
        ),
        &(ExpandedValue::Deferred(ExpandedDeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(ExpandedValue::Concrete(
                ExpandedConcreteValue::String("do-not-leak".into()),
            )),
        )))
        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
        .map(|proof| proof.into_classification())
        .unwrap()
        .into_known()
        .unwrap(),
        &config,
    )
    .expect("a secret value defers custom-type validation");
}

#[test]
fn provider_context_validator_receives_canonical_numeric_text() {
    use crate::schema::RefinedScalarKind;
    use std::sync::{Arc, Mutex};

    let identity = TypeIdentity::bare("NumericBridge");
    let seen = Arc::new(Mutex::new(Vec::new()));
    for (kind, value) in [
        (
            RefinedScalarKind::Int,
            ExpandedValue::Concrete(ExpandedConcreteValue::Int(-42)),
        ),
        (
            RefinedScalarKind::Float,
            ExpandedValue::Concrete(ExpandedConcreteValue::Float(crate::finite(1.25))),
        ),
        (
            RefinedScalarKind::String,
            ExpandedValue::Concrete(ExpandedConcreteValue::String("literal".into())),
        ),
    ] {
        let observed = Arc::clone(&seen);
        let config = crate::parser::LoadedProviderContext::for_test(ProviderContext {
            custom_types: crate::parser::ProviderCustomTypes::loaded(
                std::collections::HashSet::from([crate::parser::OwnedTypeIdentity::provider(
                    "test",
                    identity.clone(),
                    kind,
                )]),
                Box::new(move |_owned, value| {
                    let observed_value = match value {
                        ExpandedValue::Concrete(ExpandedConcreteValue::Int(value)) => {
                            format!("int:{value}")
                        }
                        ExpandedValue::Concrete(ExpandedConcreteValue::Float(value)) => {
                            format!("float:{value}")
                        }
                        ExpandedValue::Concrete(ExpandedConcreteValue::String(value)) => {
                            format!("string:{}", value.expose_plaintext())
                        }
                        other => format!("unexpected:{other:?}"),
                    };
                    observed.lock().unwrap().push(observed_value);
                    Ok(())
                }),
            ),
            ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
        });

        validate_schema_custom_type(
            &crate::parser::OwnedTypeIdentity::provider("test", identity.clone(), kind),
            &value
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .unwrap()
                .into_known()
                .unwrap(),
            &config,
        )
        .expect("supported scalar must reach the provider-context validator");
    }

    assert_eq!(
        *seen.lock().unwrap(),
        ["int:-42", "float:1.25", "string:literal"]
    );
}

#[test]
fn owner_routing_precedes_identity_collisions_and_preserves_typed_ints() {
    use crate::schema::legacy_validator;

    fn schema(identity: TypeIdentity, accepted: i64) -> crate::schema::ValidatedResourceSchema {
        PatternResourceSchema::new(format!("test.number_{accepted}"))
            .attribute(
                PatternAttributeSchema::optional(
                    "value",
                    PatternAttributeType::refined_int_with_validator(
                        identity,
                        None,
                        legacy_validator(move |value| match value {
                            crate::resource::ExpandedValue::Concrete(
                                crate::resource::ExpandedConcreteValue::Int(value),
                            ) if *value == accepted => Ok(()),
                            crate::resource::ExpandedValue::Concrete(
                                crate::resource::ExpandedConcreteValue::Int(value),
                            ) => Err((format!("expected {accepted}, got {value}")).into()),
                            _ => Err(("Expected integer".to_string()).into()),
                        }),
                    ),
                )
                .build(),
            )
            .validate()
            .expect("test schema must validate")
    }

    let identity = TypeIdentity::new(Some("shared"), ["number"], "X");
    let one = schema(identity.clone(), 5);
    let two = schema(identity.clone(), 7);
    let one_type = one
        .parts()
        .attributes
        .get("value")
        .expect("one value")
        .attr_type()
        .clone();
    let two_type = two
        .parts()
        .attributes
        .get("value")
        .expect("two value")
        .attr_type()
        .clone();
    let config = crate::parser::LoadedProviderContext::for_test(ProviderContext {
        custom_types: crate::parser::ProviderCustomTypes::loaded(
            std::collections::HashSet::from([
                crate::parser::OwnedTypeIdentity::provider(
                    "one",
                    identity.clone(),
                    crate::schema::RefinedScalarKind::Int,
                ),
                crate::parser::OwnedTypeIdentity::provider(
                    "two",
                    identity.clone(),
                    crate::schema::RefinedScalarKind::Int,
                ),
            ]),
            Box::new(move |target, value| {
                let owner = match target {
                    crate::parser::CustomTypeValidationTarget::Annotation(owned) => owned
                        .provider_names()
                        .next()
                        .expect("fixture annotation has one provider owner"),
                    crate::parser::CustomTypeValidationTarget::Declaration { owner, .. } => owner,
                };
                match owner {
                    "one" => one_type
                        .validate_identified_scalar_value(
                            &(value)
                                .knowledge(
                                    &crate::resource::knowledge::KnowledgeContext::validation(),
                                )
                                .map(|proof| proof.into_classification())
                                .unwrap()
                                .into_known()
                                .unwrap(),
                        )
                        .map_err(|error| {
                            crate::parser::fixture_invalid_custom_type_value(target, error)
                        }),
                    "two" => two_type
                        .validate_identified_scalar_value(
                            &(value)
                                .knowledge(
                                    &crate::resource::knowledge::KnowledgeContext::validation(),
                                )
                                .map(|proof| proof.into_classification())
                                .unwrap()
                                .into_known()
                                .unwrap(),
                        )
                        .map_err(|error| {
                            crate::parser::fixture_invalid_custom_type_value(target, error)
                        }),
                    owner => Err(crate::parser::fixture_custom_type_rejection(
                        target,
                        format!("unexpected owner {owner:?}"),
                    )),
                }
            }),
        ),
        ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
    });

    validate_schema_custom_type(
        &crate::parser::OwnedTypeIdentity::provider(
            "one",
            identity.clone(),
            crate::schema::RefinedScalarKind::Int,
        ),
        &(ExpandedValue::Concrete(ExpandedConcreteValue::Int(5)))
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .unwrap()
            .into_known()
            .unwrap(),
        &config,
    )
    .expect("owner one must get its own verdict");
    validate_schema_custom_type(
        &crate::parser::OwnedTypeIdentity::provider(
            "two",
            identity.clone(),
            crate::schema::RefinedScalarKind::Int,
        ),
        &(ExpandedValue::Concrete(ExpandedConcreteValue::Int(7)))
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .unwrap()
            .into_known()
            .unwrap(),
        &config,
    )
    .expect("owner two must get its own verdict");
    assert!(
        validate_schema_custom_type(
            &crate::parser::OwnedTypeIdentity::provider(
                "one",
                identity.clone(),
                crate::schema::RefinedScalarKind::Int
            ),
            &(ExpandedValue::Concrete(ExpandedConcreteValue::Int(7)))
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .unwrap()
                .into_known()
                .unwrap(),
            &config
        )
        .is_err()
    );
    assert!(
        validate_schema_custom_type(
            &crate::parser::OwnedTypeIdentity::provider(
                "two",
                identity.clone(),
                crate::schema::RefinedScalarKind::Int
            ),
            &(ExpandedValue::Concrete(ExpandedConcreteValue::Int(5)))
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .unwrap()
                .into_known()
                .unwrap(),
            &config
        )
        .is_err()
    );
}

#[test]
fn parse_custom_validator_rejects_invalid() {
    // Use a type name that the grammar accepts and has no built-in validator.
    // The "arn" type is accepted by the grammar as identifier. But it fails to parse.
    // Use "cidr" which is known to work in grammar. Register a custom stricter validator.
    // Actually, let's test validate_custom_type directly to avoid grammar issues.
    let identity = TypeIdentity::bare("CustomType");
    let validator_identity = identity.clone();
    let config = crate::parser::LoadedProviderContext::for_test(ProviderContext {
        custom_types: crate::parser::ProviderCustomTypes::loaded(
            std::collections::HashSet::from([crate::parser::OwnedTypeIdentity::provider(
                "test",
                identity.clone(),
                crate::schema::RefinedScalarKind::String,
            )]),
            Box::new(move |target, value| {
                if target.identity() != &validator_identity {
                    return Ok(());
                }
                let crate::resource::ExpandedValue::Concrete(
                    crate::resource::ExpandedConcreteValue::String(s),
                ) = value
                else {
                    return Err(crate::parser::fixture_custom_type_rejection(
                        target,
                        "Expected string",
                    ));
                };
                let s = s.expose_plaintext();
                if s.starts_with("valid-") {
                    Ok(())
                } else {
                    Err(crate::parser::fixture_custom_type_rejection(
                        target,
                        format!("custom_type must start with 'valid-', got '{s}'"),
                    ))
                }
            }),
        ),
        ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
    });

    // Test validate_custom_type directly since the grammar may not accept
    // arbitrary type names. This verifies the custom validator is called.
    let owned = crate::parser::OwnedTypeIdentity::provider(
        "test",
        identity,
        crate::schema::RefinedScalarKind::String,
    );
    let valid_result = validate_schema_custom_type(
        &owned,
        &(ExpandedValue::Concrete(ExpandedConcreteValue::String("valid-data".into())))
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .unwrap()
            .into_known()
            .unwrap(),
        &config,
    );
    assert!(valid_result.is_ok());

    let invalid_result = validate_schema_custom_type(
        &owned,
        &(ExpandedValue::Concrete(ExpandedConcreteValue::String("invalid".into())))
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .unwrap()
            .into_known()
            .unwrap(),
        &config,
    );
    assert!(invalid_result.is_err());
    let msg = invalid_result.unwrap_err();
    assert!(
        msg.to_string()
            .contains("custom_type must start with 'valid-'"),
        "Expected validation error, got: {msg}"
    );
}

#[test]
fn pascal_to_snake_conversion() {
    assert_eq!(super::pascal_to_snake("VpcId"), "vpc_id");
    assert_eq!(super::pascal_to_snake("SubnetId"), "subnet_id");
    assert_eq!(
        super::pascal_to_snake("SecurityGroupId"),
        "security_group_id"
    );
    assert_eq!(super::pascal_to_snake("Arn"), "arn");
    assert_eq!(super::pascal_to_snake("IamRoleArn"), "iam_role_arn");
}

#[test]
fn snake_to_pascal_conversion() {
    use super::snake_to_pascal;
    assert_eq!(snake_to_pascal("vpc_id"), "VpcId");
    assert_eq!(snake_to_pascal("aws_account_id"), "AwsAccountId");
    assert_eq!(snake_to_pascal("iam_policy_arn"), "IamPolicyArn");
    assert_eq!(snake_to_pascal("ipv4_cidr"), "Ipv4Cidr");
    assert_eq!(snake_to_pascal("arn"), "Arn");
    assert_eq!(snake_to_pascal("kms_key_arn"), "KmsKeyArn");
    for name in [
        "vpc_id",
        "aws_account_id",
        "iam_policy_arn",
        "ipv4_cidr",
        "arn",
    ] {
        assert_eq!(pascal_to_snake(&snake_to_pascal(name)), name);
    }
}

#[test]
fn parse_dotted_type_in_arguments_as_unresolved() {
    let input = r#"
arguments {
  vpc_id: awscc.ec2.VpcId
}
"#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.arguments.len(), 1);
    let arg = &parsed.arguments[0];
    assert_eq!(arg.name, "vpc_id");
    match expect_known(&arg.static_type) {
        TypeExpr::DottedUnresolved(path) => {
            assert_eq!(path.provider, "awscc");
            assert_eq!(path.resource_type, "ec2.VpcId");
        }
        other => panic!("Expected DottedUnresolved, got {:?}", other),
    }
}

#[test]
fn parse_schema_type_display() {
    let ctx = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let t = TypeExpr::SchemaType {
        owned: crate::parser::OwnedTypeIdentity::provider(
            "awscc",
            TypeIdentity::from_schema_type("awscc", "ec2", "VpcId"),
            crate::schema::RefinedScalarKind::String,
        )
        .unbounded_witness_for_test(),
    };
    assert_eq!(t.to_string(), "awscc.ec2.VpcId");

    let input = r#"
        let subnet = awscc.ec2.Subnet {
            vpc_id = awscc.ec2.Vpc.VpcId
        }
    "#;
    let parsed = parse(input, &ctx).unwrap();
    let resource = &parsed.resources[0];
    let attr = resource
        .attributes
        .get("vpc_id")
        .expect("vpc_id attribute present");
    // SchemaType-style identifier values must render as unquoted dotted identifiers.
    let formatted = crate::value::format_value(attr);
    assert_eq!(formatted, "awscc.ec2.Vpc.VpcId");
}

#[test]
fn parse_dotted_type_list_as_unresolved() {
    let input = r#"
arguments {
  subnet_ids: list(awscc.ec2.SubnetId)
}
"#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.arguments.len(), 1);
    let arg = &parsed.arguments[0];
    match expect_known(&arg.static_type) {
        TypeExpr::List(inner) => match inner.as_ref() {
            TypeExpr::DottedUnresolved(path) => {
                assert_eq!(path.provider, "awscc");
                assert_eq!(path.resource_type, "ec2.SubnetId");
            }
            other => panic!("Expected DottedUnresolved inside list, got {:?}", other),
        },
        other => panic!("Expected List, got {:?}", other),
    }
}

#[test]
fn parse_let_discard_read_resource() {
    let input = r#"
        provider aws {
            region = aws.Region.ap_northeast_1
        }

        let _ = read aws.sts.caller_identity {}
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    // carina#3181 PR C: `resources` is managed-only — the `read`
    // resource lives in the typed `data_sources` slice.
    assert!(result.resources.is_empty());
    assert_eq!(result.data_sources.len(), 1);
    assert_eq!(
        result.data_sources[0].id.resource_type,
        "sts.caller_identity"
    );
}

/// carina#3181 PR C: the parser partitions resources into the
/// managed-only `resources` Vec and the typed `data_sources` slice —
/// each resource lands in exactly one slice.
#[test]
fn parse_partitions_managed_and_data_source_slices() {
    let input = r#"
        provider aws {
            region = aws.Region.ap_northeast_1
        }

        let _ = read aws.sts.caller_identity {}

        let bucket = aws.s3.Bucket {
            bucket = "my-bucket"
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // `resources` is managed-only — just the bucket.
    assert_eq!(result.resources.len(), 1);
    assert_eq!(result.resources[0].id.resource_type, "s3.Bucket");

    // The data source lives only in the typed `data_sources` slice.
    assert_eq!(result.data_sources.len(), 1);
    assert_eq!(
        result.data_sources[0].id.resource_type,
        "sts.caller_identity"
    );

    // The parser never synthesizes composition resources — that is the
    // module expander's job.
    assert!(result.compositions.is_empty());
}

#[test]
fn parse_upstream_state_registers_binding() {
    // After parsing upstream_state, the binding should be registered so that
    // `network.vpc.vpc_id` is parsed as a ResourceRef.
    let input = r#"
        let network = upstream_state {
            source = "../network"
        }

        let web_sg = awscc.ec2.SecurityGroup {
            name = "web-sg"
            vpc_id = network.vpc.vpc_id
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.upstream_states.len(), 1);
    assert_eq!(result.resources.len(), 1);
    let vpc_id_attr = result.resources[0].get_attr("vpc_id").unwrap();
    match vpc_id_attr {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            assert_eq!(path.binding(), "network");
            assert_eq!(path.attribute(), "vpc");
            assert_eq!(path.leading_field_path(), vec!["vpc_id"]);
        }
        other => panic!("Expected ResourceRef, got: {:?}", other),
    }
}

#[test]
fn test_parse_require_statement() {
    let input = r#"
        arguments {
            enable_https: Bool = true
            has_cert: Bool = false

        require !enable_https || has_cert, "cert is required when HTTPS is enabled" }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.requires.len(), 1);
    assert_eq!(
        result.requires[0].error_message,
        "cert is required when HTTPS is enabled"
    );
    // Verify the condition is an Or expression
    match &result.requires[0].condition {
        ValidateExpr::Or(_, _) => {}
        other => panic!("Expected Or expression, got {:?}", other),
    }
}

#[test]
fn test_parse_require_with_len_function() {
    let input = r#"
        arguments {
            subnet_ids: list(String)

        require len(subnet_ids) >= 2, "ALB requires at least two subnets" }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.requires.len(), 1);
    assert_eq!(
        result.requires[0].error_message,
        "ALB requires at least two subnets"
    );
    match &result.requires[0].condition {
        ValidateExpr::Compare { lhs, op, rhs } => {
            assert!(
                matches!(lhs.as_ref(), ValidateExpr::FunctionCall { name, .. } if name == "len")
            );
            assert_eq!(*op, CompareOp::Gte);
            crate::assert_differ_eq!(**rhs, ValidateExpr::Int(2));
        }
        other => panic!("Expected Compare expression, got {:?}", other),
    }
}

#[test]
fn test_parse_require_with_null() {
    let input = r#"
        arguments {
            cert_arn: String = "default"

        require cert_arn != null, "cert_arn must not be null" }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.requires.len(), 1);
    match &result.requires[0].condition {
        ValidateExpr::Compare { lhs, op, rhs } => {
            assert!(matches!(lhs.as_ref(), ValidateExpr::Var(name) if name == "cert_arn"));
            assert_eq!(*op, CompareOp::Ne);
            crate::assert_differ_eq!(**rhs, ValidateExpr::Null);
        }
        other => panic!("Expected Compare expression, got {:?}", other),
    }
}

#[test]
fn test_parse_multiple_require_statements() {
    let input = r#"
        arguments {
            min_size: Int
            max_size: Int
            subnet_ids: list(String)

        require min_size <= max_size, "min_size must be <= max_size"
        require len(subnet_ids) >= 2, "need at least two subnets" }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.requires.len(), 2);
    assert_eq!(
        result.requires[0].error_message,
        "min_size must be <= max_size"
    );
    assert_eq!(
        result.requires[1].error_message,
        "need at least two subnets"
    );
}

#[test]
fn test_parse_require_with_and_operator() {
    let input = r#"
        arguments {
            port: Int = 80

        require port >= 1 && port <= 65535, "port must be between 1 and 65535" }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.requires.len(), 1);
    match &result.requires[0].condition {
        ValidateExpr::And(_, _) => {}
        other => panic!("Expected And expression, got {:?}", other),
    }
}

#[test]
fn test_parse_require_null_prefixed_variable() {
    // Ensure variables with names starting with "null" (e.g., "nullable")
    // are not mis-parsed as null_literal
    let input = r#"
        arguments {
            nullable: Bool = true

        require nullable, "must be true" }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(result.requires.len(), 1);
    match &result.requires[0].condition {
        ValidateExpr::Var(name) => {
            assert_eq!(name, "nullable");
        }
        other => panic!("Expected Var('nullable'), got {:?}", other),
    }
}

#[test]
fn test_compose_operator_followed_by_pipe_consumes_closure() {
    // After #2230, the composed closure produced by `>>` lives on
    // `EvalValue` and is consumed by the later pipe. The
    // intermediate binding `f` is an evaluator artifact and is
    // dropped at the parse boundary; only the fully-reduced
    // `result` survives.
    let input = r#"
        let f = map(".id") >> join(",")
        let result = [{ id = "a" }, { id = "b" }] |> f()
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    crate::assert_differ_eq!(
        result
            .variables
            .get("result")
            .map(|value| value.as_value())
            .unwrap(),
        &Value::Concrete(ConcreteValue::String("a,b".into()))
    );
    // `f` is a closure-only binding and does not appear in the
    // user-facing variable map.
    assert!(
        result
            .variables
            .get("f")
            .map(|value| value.as_value())
            .is_none()
    );
}

#[test]
fn test_compose_operator_with_pipe() {
    // Compose then use via pipe
    let input = r#"
        let transform = map(".name") >> join(", ")
        let names = [{ name = "alice" }, { name = "bob" }] |> transform()
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result
            .variables
            .get("names")
            .map(|value| value.as_value())
            .unwrap(),
        &Value::Concrete(ConcreteValue::String("alice, bob".into()))
    );
}

#[test]
fn test_compose_operator_two_step_chain() {
    // split(",") >> join("-") composed and applied
    let input = r#"
        let transform = split(",") >> join("-")
        let result = "a,b,c" |> transform()
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result
            .variables
            .get("result")
            .map(|value| value.as_value())
            .unwrap(),
        &Value::Concrete(ConcreteValue::String("a-b-c".into()))
    );
}

#[test]
fn test_compose_operator_error_on_non_closure_lhs() {
    // "hello" >> join(",") should fail
    let input = r#"
        let f = "hello" >> join(",")
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("left side of >> must be a Closure"),
        "unexpected error: {}",
        err
    );
}

#[test]
fn test_compose_operator_error_on_non_closure_rhs() {
    // join(",") >> "hello" should fail
    let input = r#"
        let f = join(",") >> "hello"
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("right side of >> must be a Closure"),
        "unexpected error: {}",
        err
    );
}

#[test]
fn test_compose_operator_precedence_with_pipe() {
    // Compose used with pipe via variable
    let input = r#"
        let pipeline = map(".x") >> join("-")
        let data = [{ x = "1" }, { x = "2" }]
        let result = data |> pipeline()
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result
            .variables
            .get("result")
            .map(|value| value.as_value())
            .unwrap(),
        &Value::Concrete(ConcreteValue::String("1-2".into()))
    );
}

#[test]
fn test_compose_three_functions() {
    // Three-way composition: parser must accept the chain and
    // (via #2230) keep the result confined to the evaluator-only
    // `EvalValue` layer. The binding is dropped from the
    // user-facing variable map; the test that the chain still
    // *applies* correctly is covered by
    // `test_compose_operator_followed_by_pipe_consumes_closure`.
    let input = r#"
        let transform = split(",") >> join("-") >> split("-")
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("three-way composition should parse");
    assert!(
        result
            .variables
            .get("transform")
            .map(|value| value.as_value())
            .is_none()
    );
}

#[test]
fn parse_single_quoted_string_literal() {
    let input = r#"
        let vpc = aws.ec2.Vpc {
            name = 'my-vpc'
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    crate::assert_differ_eq!(
        vpc.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("my-vpc".into())))
    );
}

#[test]
fn parse_single_quoted_string_no_interpolation() {
    // Single-quoted strings should NOT support interpolation — ${...} is literal
    let input = r#"
        let env = "prod"
        let vpc = aws.ec2.Vpc {
            name = 'vpc-${env}'
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    // Should be a plain string, not interpolated
    crate::assert_differ_eq!(
        vpc.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String("vpc-${env}".into())))
    );
}

#[test]
fn parse_single_quoted_interpolation_like_sequence_warns_for_each_occurrence() {
    let input = "let policy = '${a} and ${b}'";

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let warnings: Vec<_> = result
        .warnings
        .iter()
        .filter(|w| w.kind == WarningKind::SingleQuotedInterpolation)
        .collect();

    assert_eq!(
        warnings.len(),
        2,
        "expected one warning per interpolation-like sequence, got: {:?}",
        result.warnings
    );
}

#[test]
fn parse_single_quoted_interpolation_warning_uses_original_line_after_heredoc() {
    let input = r#"let doc = <<EOF
alpha
beta
EOF
let env = "prod"
let policy = 'arn:${env}:root'
"#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let warning = result
        .warnings
        .iter()
        .find(|w| w.kind == WarningKind::SingleQuotedInterpolation)
        .expect("single-quoted interpolation-like warning");

    assert_eq!(
        warning.line, 6,
        "warning should report the original source line after heredoc preprocessing"
    );
}

#[test]
fn module_call_source_spans_use_original_line_after_heredoc() {
    let input = r#"let m = use { source = './m' }
let document = <<EOT
alpha
beta
gamma
delta
EOT
let inst = m { nn = 1 }
"#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("fixture must parse");
    let call = parsed.module_calls.first().expect("module call");

    assert_eq!(call.source_span().start_line(), 8);
    assert_eq!(
        call.authored_argument("nn")
            .expect("authored argument")
            .key_span()
            .start_line(),
        8
    );
}

#[test]
fn module_call_argument_span_uses_original_line_for_heredoc_inside_call() {
    let input = r#"let inst = m {
  doc = <<EOT
a
b
EOT
  nn = 1
}
"#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("fixture must parse");
    let call = parsed.module_calls.first().expect("module call");

    assert_eq!(call.source_span().start_line(), 1);
    assert_eq!(
        call.authored_argument("nn")
            .expect("authored argument")
            .key_span()
            .start_line(),
        6
    );
}

#[test]
fn module_call_heredoc_value_span_uses_original_coordinates_and_bytes() {
    let input = "let inst = m {\n  doc = <<EOT\nalpha\nbeta\nEOT\n}\n";

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("fixture must parse");
    let call = parsed.module_calls.first().expect("module call");
    let span = call
        .authored_argument("doc")
        .expect("authored heredoc argument")
        .value_span();

    let expected_start = input.find("<<EOT").expect("opening marker");
    let closing_start = input.rfind("\nEOT").expect("closing marker") + 1;
    let expected_end = closing_start + "EOT".len();

    assert_eq!(span.start_byte(), expected_start);
    assert_eq!(span.end_byte(), expected_end);
    assert_eq!(span.start_line(), 2);
    assert_eq!(span.start_column(), 9);
    assert_eq!(span.end_line(), 5);
    assert_eq!(span.end_column(), 4);
}

fn assert_module_argument_span(
    input: &str,
    argument: &str,
    expected: (usize, usize, usize, usize, usize, usize),
) {
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("fixture must parse");
    let span = parsed
        .module_calls
        .first()
        .expect("module call")
        .authored_argument(argument)
        .expect("authored argument")
        .value_span();
    assert_eq!(
        (
            span.start_byte(),
            span.end_byte(),
            span.start_line(),
            span.start_column(),
            span.end_line(),
            span.end_column(),
        ),
        expected,
    );
}

#[test]
fn module_call_indented_heredoc_span_uses_exact_original_position() {
    assert_module_argument_span(
        "let inst = m {\n  doc = <<-EOT\n    alpha\n      beta\n    EOT\n}\n",
        "doc",
        (23, 58, 2, 9, 5, 8),
    );
}

#[test]
fn module_call_literal_heredoc_span_uses_exact_original_position() {
    assert_module_argument_span(
        "let inst = m {\n  doc = <<'EOT'\n${name}\nEOT\n}\n",
        "doc",
        (23, 42, 2, 9, 4, 4),
    );
}

#[test]
fn module_call_empty_heredoc_span_uses_exact_original_position() {
    assert_module_argument_span(
        "let inst = m {\n  doc = <<EOT\nEOT\n}\n",
        "doc",
        (23, 32, 2, 9, 3, 4),
    );
}

#[test]
fn module_call_crlf_heredoc_span_stops_at_the_closing_marker() {
    assert_module_argument_span(
        "let inst = m {\r\n  doc = <<EOT\r\nalpha\r\nEOT\r\n}\r\n",
        "doc",
        (24, 41, 2, 9, 4, 4),
    );
}

#[test]
fn module_call_multibyte_heredoc_span_uses_byte_and_character_coordinates() {
    assert_module_argument_span(
        "let inst = m { label = '日本' doc = <<EOT\né🙂\nEOT\n}\n",
        "doc",
        (38, 54, 1, 35, 3, 4),
    );
}

#[test]
fn module_call_heredoc_span_excludes_closing_marker_trailing_spaces() {
    assert_module_argument_span(
        "let inst = m {\n  doc = <<EOT\nalpha\nEOT  \n}\n",
        "doc",
        (23, 38, 2, 9, 4, 4),
    );
}

#[test]
fn module_argument_after_heredoc_uses_exact_original_position() {
    assert_module_argument_span(
        "let inst = m {\n  doc = <<EOT\nx\nEOT\n  after = \"ok\"\n}\n",
        "after",
        (45, 49, 5, 11, 5, 15),
    );
}

#[test]
fn authored_spans_share_trailing_whitespace_semantics_across_sites() {
    let input = "attributes {\n  output = {\n    enabled = true\n  }   \n}\nlet inst = m {\n  options = {\n    enabled = true\n  }   \n}\n";
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("fixture must parse");

    let declaration = parsed
        .attribute_params
        .first()
        .expect("attribute declaration")
        .source_span();
    let argument = parsed
        .module_calls
        .first()
        .expect("module call")
        .authored_argument("options")
        .expect("authored argument")
        .value_span();

    assert_eq!((declaration.end_line(), declaration.end_column()), (4, 4));
    assert_eq!((argument.end_line(), argument.end_column()), (9, 4));
}

#[test]
fn authored_value_spans_exclude_trailing_comments() {
    for comment in ["# note", "// note", "/* note */"] {
        let input = format!(
            "let inst = m {{\n  arg = value {comment}\n}}\n\
             attributes {{\n  attr = value {comment}\n}}\n\
             exports {{\n  out = value {comment}\n}}\n"
        );
        let parsed = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("fixture must parse");
        let value_ends = input
            .match_indices("value")
            .map(|(start, value)| start + value.len())
            .collect::<Vec<_>>();

        let argument = parsed.module_calls[0]
            .authored_argument("arg")
            .expect("authored argument")
            .value_span();
        let attribute = parsed.attribute_params[0].source_span();
        let export = parsed.export_params[0].source_span();

        assert_eq!(argument.end_byte(), value_ends[0], "comment: {comment}");
        assert_eq!(
            (argument.end_line(), argument.end_column()),
            (2, 14),
            "comment: {comment}"
        );
        assert_eq!(attribute.end_byte(), value_ends[1], "comment: {comment}");
        assert_eq!(
            (attribute.end_line(), attribute.end_column()),
            (5, 15),
            "comment: {comment}"
        );
        assert_eq!(export.end_byte(), value_ends[2], "comment: {comment}");
        assert_eq!(
            (export.end_line(), export.end_column()),
            (8, 14),
            "comment: {comment}"
        );
    }
}

#[test]
fn nested_string_comment_markers_do_not_truncate_authored_spans() {
    for value in [
        r##""${coalesce(x, "#fragment")}""##,
        r#""${coalesce(x, "https://a")}""#,
    ] {
        let call_source = format!("m {{ url = {value} }}");
        let input = format!(
            "fn coalesce(x: String, fallback: String): String {{ fallback }}\n\
             let x = \"x\"\n\
             {call_source}"
        );
        let parsed = parse(
            &input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("fixture must parse");
        let call = parsed.module_calls.first().expect("module call");
        let value_span = call
            .authored_argument("url")
            .expect("url argument")
            .value_span();
        let call_start = input.find(&call_source).expect("call in source");
        let value_start = input.find(value).expect("value in source");

        assert_eq!(
            (
                call.source_span().start_byte(),
                call.source_span().end_byte()
            ),
            (call_start, input.len()),
            "call span for {value}"
        );
        assert_eq!(
            (value_span.start_byte(), value_span.end_byte()),
            (value_start, value_start + value.len()),
            "value span for {value}"
        );
    }
}

#[test]
fn parse_single_quoted_string_escape_sequences() {
    let input = r#"
        let vpc = aws.ec2.Vpc {
            name = 'it\'s a test'
        }
    "#;

    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let vpc = &result.resources[0];
    crate::assert_differ_eq!(
        vpc.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "it's a test".into()
        )))
    );
}

#[test]
fn test_compose_three_functions_execution() {
    // Three-way composition applied end-to-end:
    // split(",") >> join("-") >> split("-") — split, rejoin, then split again
    let input = r#"
        let transform = split(",") >> join("-") >> split("-")
        let result = "a,b,c" |> transform()
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result
            .variables
            .get("result")
            .map(|value| value.as_value())
            .unwrap(),
        &Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("a".into())),
            Value::Concrete(ConcreteValue::String("b".into())),
            Value::Concrete(ConcreteValue::String("c".into())),
        ]))
    );
}

#[test]
fn parse_heredoc_basic() {
    let input = r#"
        aws.iam.Role {
            name = "my-role"
            policy = <<EOT
{
  "Version": "2012-10-17"
}
EOT
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let resource = &result.resources[0];
    crate::assert_differ_eq!(
        resource.get_attr("policy"),
        Some(&Value::Concrete(ConcreteValue::String(
            "{\n  \"Version\": \"2012-10-17\"\n}".into()
        )))
    );
}

#[test]
fn parse_heredoc_indented() {
    // <<- strips common leading whitespace
    let input = "aws.iam.Role {\n    name = \"my-role\"\n    policy = <<-EOT\n        line1\n        line2\n        line3\n    EOT\n}\n";
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let resource = &result.resources[0];
    crate::assert_differ_eq!(
        resource.get_attr("policy"),
        Some(&Value::Concrete(ConcreteValue::String(
            "line1\nline2\nline3".into()
        )))
    );
}

#[test]
fn parse_heredoc_empty() {
    let input = "aws.iam.Role {\n    name = \"my-role\"\n    policy = <<EOT\nEOT\n}\n";
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let resource = &result.resources[0];
    crate::assert_differ_eq!(
        resource.get_attr("policy"),
        Some(&Value::Concrete(ConcreteValue::String("".into())))
    );
}

#[test]
fn parse_heredoc_in_let_binding() {
    let input = r#"
        let doc = <<EOF
hello world
EOF
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    crate::assert_differ_eq!(
        result.variables.get("doc").map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String(
            "hello world".into()
        )))
    );
}

#[test]
fn quoted_string_as_map_key() {
    let input = r#"
        let m = {
            'token.actions.githubusercontent.com:aud' = 'sts.amazonaws.com'
            "aws:SourceIp" = '10.0.0.0/8'
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    if let Some(Value::Concrete(ConcreteValue::Map(map))) =
        result.variables.get("m").map(|value| value.as_value())
    {
        crate::assert_differ_eq!(
            map.get("token.actions.githubusercontent.com:aud"),
            Some(&Value::Concrete(ConcreteValue::String(
                "sts.amazonaws.com".into()
            )))
        );
        crate::assert_differ_eq!(
            map.get("aws:SourceIp"),
            Some(&Value::Concrete(ConcreteValue::String("10.0.0.0/8".into())))
        );
    } else {
        panic!(
            "Expected map, got {:?}",
            result.variables.get("m").map(|value| value.as_value())
        );
    }
}

#[test]
fn quoted_string_as_attribute_key_in_block() {
    let input = r#"
        awscc.iam.role {
            name = 'test-role'
            assume_role_policy_document = {
                version = '2012-10-17'
                statement {
                    effect = 'Allow'
                    action = 'sts:AssumeRoleWithWebIdentity'
                    condition = {
                        string_equals = {
                            'token.actions.githubusercontent.com:aud' = 'sts.amazonaws.com'
                        }
                    }
                }
            }
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let resource = &result.resources[0];
    // Navigate: assume_role_policy_document -> statement[0] -> condition -> string_equals
    let doc = resource.get_attr("assume_role_policy_document").unwrap();
    if let Value::Concrete(ConcreteValue::Map(doc_map)) = doc
        && let Some(Value::Concrete(ConcreteValue::List(statements))) = doc_map.get("statement")
        && let Value::Concrete(ConcreteValue::Map(stmt)) = &statements[0]
        && let Some(Value::Concrete(ConcreteValue::Map(condition))) = stmt.get("condition")
        && let Some(Value::Concrete(ConcreteValue::Map(string_equals))) =
            condition.get("string_equals")
    {
        crate::assert_differ_eq!(
            string_equals.get("token.actions.githubusercontent.com:aud"),
            Some(&Value::Concrete(ConcreteValue::String(
                "sts.amazonaws.com".into()
            )))
        );
    } else {
        panic!("Could not navigate to condition key");
    }
}

#[test]
fn parse_exports_block_basic() {
    let input = r#"
provider awscc {
  region = awscc.Region.ap_northeast_1
}

let vpc = awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'
}

exports {
  vpc_id = vpc.vpc_id
}
"#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.export_params.len(), 1);
    assert_eq!(parsed.export_params[0].name, "vpc_id");
    assert!(parsed.export_params[0].static_type.is_none());
    assert!(parsed.export_params[0].value.is_some());
}

#[test]
fn parse_exports_block_with_type() {
    let input = r#"
provider awscc {
  region = awscc.Region.ap_northeast_1
}

let vpc = awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'
}

exports {
  vpc_id: String = vpc.vpc_id
  cidr: String = vpc.cidr_block
}
"#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.export_params.len(), 2);
    assert_eq!(parsed.export_params[0].name, "vpc_id");
    assert!(parsed.export_params[0].static_type.is_some());
    assert_eq!(parsed.export_params[1].name, "cidr");
}

#[test]
fn parse_exports_block_list_round_trips_through_formatter() {
    // carina-rs/carina#2586: a multi-line list in source must round-trip
    // through the formatter as a multi-line list (one element per line,
    // trailing comma, normalized indentation). The formatter never
    // collapses multi-line layouts onto a single line.
    let input = r#"
provider awscc {
  region = awscc.Region.ap_northeast_1
}

let vpc = awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'
}

exports {
  vpc_ids: list(String) = [
vpc.vpc_id,
  ]
}
"#;

    let original = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let formatted =
        crate::formatter::format(input, &crate::formatter::FormatConfig::default()).unwrap();
    let reparsed = parse(
        &formatted,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    assert_eq!(
        formatted,
        r#"provider awscc {
  region = awscc.Region.ap_northeast_1
}

let vpc = awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'
}

exports {
  vpc_ids: list(String) = [
    vpc.vpc_id,
  ]
}
"#
    );
    crate::assert_differ_eq!(original.export_params, reparsed.export_params);
}

#[test]
fn coalesce_operator_retains_unresolved_ref_and_default() {
    let input = r#"
provider awscc {
  region = awscc.Region.ap_northeast_1
}

let vpc = awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'
}

awscc.ec2.Subnet {
  cidr_block = vpc.missing_attr ?? '10.0.1.0/24'
}
"#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = parsed
        .resources
        .iter()
        .find(|r| r.id.resource_type == "ec2.Subnet")
        .unwrap();
    let cidr = subnet.get_attr("cidr_block");
    let Some(Value::Deferred(DeferredValue::Coalesce { value, default })) = cidr else {
        panic!("unresolved ?? must remain deferred, got {cidr:?}");
    };
    let Value::Deferred(DeferredValue::ResourceRef { path }) = value.as_ref() else {
        panic!("coalesce must retain its reference operand, got {value:?}");
    };
    assert_eq!(path.binding(), "vpc");
    assert_eq!(path.attribute(), "missing_attr");
    crate::assert_differ_eq!(
        default.as_ref(),
        &Value::Concrete(ConcreteValue::String("10.0.1.0/24".into())),
    );
}

#[test]
fn coalesce_chain_is_parsed_right_associatively() {
    let input = r#"
let producer = mock.test.resource {
  name = "seed"
}

mock.test.resource {
  name = producer.comment ?? producer.parent ?? "default"
}
"#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let value = parsed.resources[1].get_attr("name").expect("consumer name");
    let Value::Deferred(DeferredValue::Coalesce {
        value: first,
        default: tail,
    }) = value
    else {
        panic!("expected outer coalesce, got {value:?}");
    };
    assert!(matches!(
        first.as_ref(),
        Value::Deferred(DeferredValue::ResourceRef { path })
            if path.binding() == "producer" && path.attribute() == "comment"
    ));
    let Value::Deferred(DeferredValue::Coalesce {
        value: second,
        default,
    }) = tail.as_ref()
    else {
        panic!("expected right-associated tail, got {tail:?}");
    };
    assert!(matches!(
        second.as_ref(),
        Value::Deferred(DeferredValue::ResourceRef { path })
            if path.binding() == "producer" && path.attribute() == "parent"
    ));
    crate::assert_differ_eq!(
        default.as_ref(),
        &Value::Concrete(ConcreteValue::String("default".into())),
    );
}

#[test]
fn coalesced_resource_ref_for_iterable_is_deferred_as_a_complete_expression() {
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }

        for account_id in (orgs.accounts ?? []) {
            awscc.sso.Assignment {
                instance_arn = 'arn:aws:sso:::instance/ssoins-12345'
                target_id = account_id
                target_type = 'AWS_ACCOUNT'
            }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let [deferred] = parsed.parsed_deferred_for_expressions() else {
        panic!(
            "coalesced unresolved iterable must produce one deferred for-expression: {:?}",
            parsed.parsed_deferred_for_expressions()
        );
    };
    let Value::Deferred(DeferredValue::Coalesce { value, default }) = &deferred.iterable else {
        panic!("deferred for must retain the full coalesce iterable");
    };
    assert!(matches!(
        value.as_ref(),
        Value::Deferred(DeferredValue::ResourceRef { path })
            if path.binding() == "orgs" && path.attribute() == "accounts"
    ));
    crate::assert_differ_eq!(
        default.as_ref(),
        &Value::Concrete(ConcreteValue::List(Vec::new())),
    );
}

#[test]
fn deferred_for_parser_retains_every_typed_body_kind() {
    let parsed = parse(
        r#"let child = use { source = "./child" }
let src = mock.test.resource { name = "src" }
let resources = for x in src.list { mock.test.resource { name = x } }
let reads = for x in src.list { read mock.iam.Roles { name_regex = x } }
let calls = for x in src.list { child { item = x } }
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("the parser must classify deferred bodies without rejecting them");

    let bodies = &parsed.parsed_deferred_for_expressions();
    assert_eq!(bodies.len(), 3);
    assert!(matches!(bodies[0].body(), DeferredForBody::Resource(_)));
    assert!(matches!(bodies[1].body(), DeferredForBody::Read(_)));
    assert!(matches!(bodies[2].body(), DeferredForBody::ModuleCall(_)));
}

#[test]
fn deferred_for_resource_body_retains_folded_prevent_destroy() {
    let parsed = parse(
        r#"let allow_destroy = false
let src = mock.test.resource { name = "src" }
let resources = for x in src.list {
  mock.test.resource {
    name = x
    directives { prevent_destroy = allow_destroy }
  }
}
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a deferred resource body with directives must parse");

    let [deferred] = parsed.parsed_deferred_for_expressions() else {
        panic!("expected one deferred loop")
    };
    let DeferredForBody::Resource(template) = deferred.body() else {
        panic!("expected a deferred resource body")
    };
    assert_eq!(
        template
            .directives()
            .clone()
            .resolve(
                template.id(),
                crate::resource::ProviderDirectiveSchema::Unavailable
            )
            .unwrap()
            .prevent_destroy_setting(),
        PreventDestroy::Explicit(false),
        "a folded directive must survive deferred-body parsing"
    );

    assert!(parsed.warnings.is_empty());
}

#[test]
fn static_for_resolves_folded_prevent_destroy_without_warnings() {
    let parsed = parse(
        r#"let allow_destroy = false
for name in ["one", "two", "three"] {
  mock.test.resource {
    name = name
    directives { prevent_destroy = allow_destroy }
  }
}
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a static resource loop with directives must parse");

    assert!(parsed.warnings.is_empty());
    for resource in parsed.resources {
        assert_eq!(
            resource
                .directives
                .resolve(
                    &resource.id,
                    crate::resource::ProviderDirectiveSchema::Unavailable
                )
                .unwrap()
                .prevent_destroy_setting(),
            PreventDestroy::Explicit(false)
        );
    }
}

#[test]
fn iter_all_resources_yields_parser_side_deferred_resource_bodies_only() {
    let parsed = parse(
        r#"let child = use { source = "./child" }
let src = mock.test.resource { name = "src" }
let resources = for x in src.list { mock.test.resource { name = x } }
let reads = for x in src.list { read mock.iam.Roles { name_regex = x } }
let calls = for x in src.list { child { item = x } }
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("the parser must retain all deferred body kinds");

    let resources = parsed.iter_all_resources().collect::<Vec<_>>();
    assert_eq!(
        resources.len(),
        2,
        "the direct resource and parser-side deferred resource body must be yielded; \
         read and module-call bodies must not be resources"
    );
    assert!(
        resources
            .iter()
            .all(|resource| resource.id().resource_type == "test.resource")
    );
    assert!(matches!(resources[0], ResourceRef::Resource(_)));
    let ResourceRef::Deferred { resource, deferred } = resources[1] else {
        panic!(
            "expected a parser-side deferred resource, got {:?}",
            resources[1]
        );
    };
    assert_eq!(resource.id().resource_type, "test.resource");
    assert_eq!(deferred.header, "for x in src.list");
    assert!(matches!(deferred.body(), DeferredForBody::Resource(_)));
    let ResourceContext::Deferred(context) = resources[1].context() else {
        panic!("expected parser-side deferred context");
    };
    assert_eq!(context.header, "for x in src.list");
}

#[test]
fn deferred_for_header_formats_multiline_iterable_without_comments() {
    let parsed = parse(
        r#"let src = mock.test.resource { name = "src" }
let resources = for x in (
  src.list
  // fall back while the provider value is absent
  ?? []
) { mock.test.resource { name = x } }
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("the multiline deferred iterable must parse");

    let [deferred] = parsed.parsed_deferred_for_expressions() else {
        panic!("expected one deferred loop")
    };
    assert_eq!(deferred.header, "for x in src.list ?? []");
}

#[test]
fn deferred_for_header_uses_authored_module_if_iterable_expression() {
    let parsed = parse(
        r#"arguments {
  flag: Bool
  enabled: list(String)
  disabled: list(String)
}
let names = if flag { enabled } else { disabled }
let resources = for name in names {
  mock.test.resource { name = name }
}
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a module-if iterable must remain a deferred for expression");

    let [deferred] = parsed.parsed_deferred_for_expressions() else {
        panic!("expected one deferred loop")
    };
    assert_eq!(deferred.header, "for name in names");
    assert!(!deferred.header.contains("unresolved module argument"));
}

#[test]
fn deferred_for_module_call_body_with_bare_unbound_iterable_records_finalization_error() {
    let parsed = parse(
        r#"let child = use { source = "./child" }
let mod_items = for x in items { child { item = x } }
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("body classification must retain the undefined iterable");

    let errors = check_identifier_scope(&parsed);
    assert!(matches!(
        errors.as_slice(),
        [ParseError::Leaf(ParseErrorLeaf::UndefinedDeferredIterable { name, .. })] if name == "items"
    ));
    let [deferred] = parsed.parsed_deferred_for_expressions() else {
        panic!("expected one deferred loop")
    };
    assert!(matches!(
        &deferred.iterable_state,
        ParsedDeferredForIterableState::UndefinedIdentifier { name } if name == "items"
    ));
    assert!(matches!(
        deferred.body(),
        DeferredForBody::ModuleCall(call) if call.module_name == "child"
    ));
}

#[test]
fn deferred_for_read_body_with_bare_unbound_iterable_records_finalization_error() {
    let parsed = parse(
        r#"let read_items = for x in items {
  read mock.iam.Roles { name_regex = x }
}
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("body classification must retain the undefined iterable");

    let errors = check_identifier_scope(&parsed);
    assert!(matches!(
        errors.as_slice(),
        [ParseError::Leaf(ParseErrorLeaf::UndefinedDeferredIterable { name, .. })] if name == "items"
    ));
    let [deferred] = parsed.parsed_deferred_for_expressions() else {
        panic!("expected one deferred loop")
    };
    assert!(matches!(
        &deferred.iterable_state,
        ParsedDeferredForIterableState::UndefinedIdentifier { name } if name == "items"
    ));
    assert!(matches!(
        deferred.body(),
        DeferredForBody::Read(data_source)
            if data_source.id.resource_type == "iam.Roles"
    ));
}

#[test]
fn deferred_for_resource_body_propagates_reserved_attribute_error() {
    let error = parse(
        r#"let src = mock.test.resource { name = "src" }
let items = for x in src.list {
  mock.test.resource {
    name = x
    "_invalid" = x
  }
}
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a genuine parser error in a deferred resource body must be preserved");

    let ParseError::DeferredForBodyTemplate {
        line,
        header,
        error,
        ..
    } = error
    else {
        panic!("expected deferred body template error")
    };
    assert_eq!(line, 2);
    assert_eq!(header, "for x in src.list");
    assert!(matches!(
        error.as_ref(),
        ParseError::Leaf(ParseErrorLeaf::ReservedResourceAttribute {
            attribute,
            line: 5,
            ..
        }) if attribute == "_invalid"
    ));
}

#[test]
fn exports_cross_file_binding_detection() {
    let exports_input = r#"
exports {
  vpc_id = vpc.vpc_id
}
"#;
    let main_input = r#"
provider awscc {
  region = awscc.Region.ap_northeast_1
}

let vpc = awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'
}
"#;
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("main.crn"), main_input).unwrap();
    std::fs::write(fixture.path().join("exports.crn"), exports_input).unwrap();
    let loaded = crate::config_loader::load_configuration(
        &crate::paths::ResolvedPath::new(fixture.path()).unwrap(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    let unused = crate::validation::check_unused_bindings(&loaded.authored_bindings);
    assert!(
        unused.is_empty(),
        "vpc should not be unused when referenced from exports in a separate file, got: {:?}",
        unused
    );
}

#[test]
fn coalesce_operator_returns_left_when_resolved() {
    let input = r#"
provider awscc {
  region = awscc.Region.ap_northeast_1
}

awscc.ec2.Vpc {
  cidr_block = '10.1.0.0/16' ?? '10.0.0.0/16'
}
"#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let cidr = parsed.resources[0].get_attr("cidr_block");
    crate::assert_differ_eq!(
        cidr,
        Some(&Value::Concrete(ConcreteValue::String(
            "10.1.0.0/16".into()
        ))),
        "?? should return left when it's resolved"
    );
}

#[test]
fn upstream_state_refs_emit_no_parser_warnings() {
    // Field validity against upstream `exports { }` is now checked
    // statically by the `upstream_exports` module. The parser itself
    // stays silent about upstream_state references — the old "validate
    // does not inspect" soft warning is gone.
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }
        let network = upstream_state {
            source = "../network"
        }

        for name, _ in orgs.accounts {
            awscc.ec2.Vpc {
                name = name
                cidr_block = '10.0.0.0/16'
            }
        }

        awscc.ec2.SecurityGroup {
            group_description = "Web SG"
            vpc_id = network.vpc_id
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let upstream_warnings: Vec<&ParseWarning> = parsed
        .warnings
        .iter()
        .filter(|w| w.message.contains("upstream_state"))
        .collect();
    assert!(
        upstream_warnings.is_empty(),
        "parser should emit no upstream_state warnings, got: {:?}",
        upstream_warnings
    );
    assert!(
        parsed
            .warnings
            .iter()
            .all(|w| !w.message.contains("known after apply")),
        "deferred for-iterable must no longer emit 'known after apply', got: {:?}",
        parsed.warnings
    );
}

#[test]
fn expand_deferred_for_with_remote_bindings() {
    // Parse a for-expression that references an upstream_state list.
    // Initially deferred (no remote values available at parse time).
    // Then expand with remote_bindings and verify concrete resources are created.
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }

        for account_id in orgs.accounts {
            awscc.sso.Assignment {
                instance_arn = 'arn:aws:sso:::instance/ssoins-12345'
                target_id = account_id
                target_type = 'AWS_ACCOUNT'
            }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.parsed_deferred_for_expressions().len(), 1);
    assert_eq!(parsed.resources.len(), 0, "no resources before expansion"); // allow: direct — fixture test inspection
    let mut parsed = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred template must contain no parser placeholders");

    // Simulate loading upstream_state with actual values
    let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let mut orgs_attrs = HashMap::new();
    orgs_attrs.insert(
        "accounts".to_string(),
        Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("111111111111".into())),
            Value::Concrete(ConcreteValue::String("222222222222".into())),
        ])),
    );
    remote_bindings.insert("orgs".to_string(), orgs_attrs);

    // Expand deferred for-expressions
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(
                &IterableBindings::from_upstream_only(resolve_remote_bindings(remote_bindings)),
                session,
            )
        },
    )
    .unwrap();

    // Deferred should be resolved
    assert_eq!(
        parsed.deferred_for_expressions().len(),
        0,
        "deferred should be empty after expansion"
    );
    // Warning should be removed
    assert!(
        parsed.warnings.is_empty(),
        "warning should be removed after expansion, got: {:?}",
        parsed.warnings
    );
    // Two concrete resources should be generated
    assert_eq!(
        parsed.resources.len(), // allow: direct — fixture test inspection
        2,
        "should have 2 expanded resources"
    );

    // Verify the expanded resources have substituted values
    let r0 = &parsed.resources[0];
    assert_eq!(r0.id.resource_type, "sso.Assignment");
    let target_id_0 = r0.get_attr("target_id");
    crate::assert_differ_eq!(
        target_id_0,
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::String(
            "111111111111".into()
        ))),
        "target_id should be substituted with actual account ID"
    );

    let r1 = &parsed.resources[1];
    let target_id_1 = r1.get_attr("target_id");
    crate::assert_differ_eq!(
        target_id_1,
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::String(
            "222222222222".into()
        ))),
    );
}

#[test]
fn expand_deferred_for_no_remote_data_stays_deferred() {
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }

        for account_id in orgs.accounts {
            awscc.sso.Assignment {
                target_id = account_id
            }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.parsed_deferred_for_expressions().len(), 1);
    let mut parsed = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred template must contain no parser placeholders");

    // Empty remote_bindings — upstream hasn't been applied yet
    let remote_bindings: HashMap<String, HashMap<String, ExpandedValue>> = HashMap::new();
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(
                &IterableBindings::from_upstream_only(
                    crate::upstream_exports::remote_bindings_for_test(remote_bindings),
                ),
                session,
            )
        },
    )
    .unwrap();

    // Should remain deferred
    assert_eq!(
        parsed.deferred_for_expressions().len(),
        1,
        "should stay deferred when remote data not available"
    );
    assert_eq!(parsed.resources.len(), 0); // allow: direct — fixture test inspection
}

#[test]
fn expand_deferred_for_map_binding_substitutes_key_and_value() {
    // Map binding `for k, v in orgs.accounts` should expand each entry with
    // both the key and value variables available.
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }

        for name, account_id in orgs.accounts {
            awscc.sso.Assignment {
                target_id = account_id
                target_name = name
            }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.parsed_deferred_for_expressions().len(), 1);
    let mut parsed = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred template must contain no parser placeholders");

    let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let mut accounts: IndexMap<String, Value> = IndexMap::new();
    accounts.insert(
        "prod".to_string(),
        Value::Concrete(ConcreteValue::String("111111111111".into())),
    );
    accounts.insert(
        "dev".to_string(),
        Value::Concrete(ConcreteValue::String("222222222222".into())),
    );
    let mut orgs_attrs = HashMap::new();
    orgs_attrs.insert(
        "accounts".to_string(),
        Value::Concrete(ConcreteValue::Map(accounts)),
    );
    remote_bindings.insert("orgs".to_string(), orgs_attrs);

    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(
                &IterableBindings::from_upstream_only(resolve_remote_bindings(remote_bindings)),
                session,
            )
        },
    )
    .unwrap();

    assert_eq!(parsed.deferred_for_expressions().len(), 0);
    assert_eq!(parsed.resources.len(), 2); // allow: direct — fixture test inspection

    // Verify both key and value are substituted.
    let mut by_name: HashMap<String, &ExpandedResource> = HashMap::new();
    for r in &parsed.resources {
        if let Some(ExpandedValue::Concrete(ExpandedConcreteValue::String(s))) =
            r.get_attr("target_name")
        {
            by_name.insert(s.expose_plaintext().to_owned(), r);
        }
    }
    let prod = by_name.get("prod").expect("prod entry");
    crate::assert_differ_eq!(
        prod.get_attr("target_id"),
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::String(
            "111111111111".into()
        )))
    );
    let dev = by_name.get("dev").expect("dev entry");
    crate::assert_differ_eq!(
        dev.get_attr("target_id"),
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::String(
            "222222222222".into()
        )))
    );
}

#[test]
fn expand_deferred_for_indexed_binding_substitutes_index_and_value() {
    // Indexed binding `for (i, x) in list` must substitute BOTH the index
    // and value variables. Prior to the fix both vars shared the same
    // placeholder, causing the index to receive the item value.
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }

        for (i, account_id) in orgs.accounts {
            awscc.sso.Assignment {
                target_id = account_id
                position = i
            }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.parsed_deferred_for_expressions().len(), 1);
    let mut parsed = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred template must contain no parser placeholders");

    let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let mut orgs_attrs = HashMap::new();
    orgs_attrs.insert(
        "accounts".to_string(),
        Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("111111111111".into())),
            Value::Concrete(ConcreteValue::String("222222222222".into())),
        ])),
    );
    remote_bindings.insert("orgs".to_string(), orgs_attrs);

    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(
                &IterableBindings::from_upstream_only(resolve_remote_bindings(remote_bindings)),
                session,
            )
        },
    )
    .unwrap();

    assert_eq!(parsed.resources.len(), 2); // allow: direct — fixture test inspection
    crate::assert_differ_eq!(
        parsed.resources[0].get_attr("target_id"),
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::String(
            "111111111111".into()
        )))
    );
    crate::assert_differ_eq!(
        parsed.resources[0].get_attr("position"),
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::Int(0))),
        "index should be 0, not the item value"
    );
    crate::assert_differ_eq!(
        parsed.resources[1].get_attr("target_id"),
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::String(
            "222222222222".into()
        )))
    );
    crate::assert_differ_eq!(
        parsed.resources[1].get_attr("position"),
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::Int(1)))
    );
}

#[test]
fn expand_deferred_for_children_depend_on_iterable_binding_for_all_binding_shapes() {
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }

        for account_id in orgs.accounts {
            awscc.sso.Assignment {
                target_id = account_id
            }
        }

        for (i, account_id) in orgs.accounts {
            awscc.sso.Assignment {
                target_id = account_id
                position = i
            }
        }

        for name, account_id in orgs.named_accounts {
            awscc.sso.Assignment {
                target_id = account_id
                target_name = name
            }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.parsed_deferred_for_expressions().len(), 3);
    let mut parsed = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred templates must contain no parser placeholders");

    let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let mut orgs_attrs = HashMap::new();
    orgs_attrs.insert(
        "accounts".to_string(),
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::String("111111111111".into()),
        )])),
    );
    let mut named_accounts: IndexMap<String, Value> = IndexMap::new();
    named_accounts.insert(
        "prod".to_string(),
        Value::Concrete(ConcreteValue::String("222222222222".into())),
    );
    orgs_attrs.insert(
        "named_accounts".to_string(),
        Value::Concrete(ConcreteValue::Map(named_accounts)),
    );
    remote_bindings.insert("orgs".to_string(), orgs_attrs);

    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(
                &IterableBindings::from_upstream_only(resolve_remote_bindings(remote_bindings)),
                session,
            )
        },
    )
    .unwrap();

    assert_eq!(parsed.deferred_for_expressions().len(), 0);
    assert_eq!(parsed.resources.len(), 3); // allow: direct — fixture test inspection
    for resource in &parsed.resources {
        assert!(
            resource
                .dependencies
                .value_bindings
                .iter()
                .any(|binding| binding.as_str() == "orgs"),
            "expanded deferred-for child {} should depend on iterable binding `orgs`, got {:?}",
            resource.id,
            resource.dependencies.value_bindings
        );
    }
}

/// Guards carina#3554 against a future refactor of
/// `get_resource_value_ref_dependencies` that drops the union with existing
/// `dependency_bindings`.
#[test]
fn expand_deferred_for_dependency_binding_survives_resolve() {
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }

        for account_id in orgs.accounts {
            awscc.sso.Assignment {
                target_id = account_id
                anchor_id = anchor.target_id
            }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.parsed_deferred_for_expressions().len(), 1);
    let mut parsed = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred template must contain no parser placeholders");

    let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let mut orgs_attrs = HashMap::new();
    orgs_attrs.insert(
        "accounts".to_string(),
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::String("111111111111".into()),
        )])),
    );
    remote_bindings.insert("orgs".to_string(), orgs_attrs);
    let mut anchor_attrs = HashMap::new();
    anchor_attrs.insert(
        "target_id".to_string(),
        Value::Concrete(ConcreteValue::String("anchor".into())),
    );
    remote_bindings.insert("anchor".to_string(), anchor_attrs);
    let remote_bindings = resolve_remote_bindings(remote_bindings);

    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(
                &IterableBindings::from_upstream_only(remote_bindings.clone()),
                session,
            )
        },
    )
    .unwrap();
    assert_eq!(parsed.deferred_for_expressions().len(), 0);
    assert_eq!(parsed.resources.len(), 1); // allow: direct — fixture test inspection

    let bindings = ResolvedBindings::pre_data_source_read_live(LivePreDataSourceReadInputs {
        managed: &parsed.resources,
        compositions: &parsed.compositions,
        data_sources: &parsed.data_sources,
        managed_current: &HashMap::new(),
        remote_bindings: &remote_bindings,
        wait_aliases: &[],
    });
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| resolve_refs_with_state_and_remote(&mut parsed.resources, &bindings, session),
    )
    .unwrap();

    let child = &parsed.resources[0];
    assert!(
        child
            .dependencies
            .value_bindings
            .iter()
            .any(|binding| binding.as_str() == "orgs"),
        "resolve_refs_with_state_and_remote must preserve deferred-for iterable dependency binding, got {:?}",
        child.dependencies.value_bindings
    );
}

#[test]
fn expand_deferred_for_substitutes_placeholder_inside_interpolation() {
    // The loop var may appear inside a string interpolation like "acct-${id}".
    // Placeholder substitution must recurse into Value::Deferred(DeferredValue::Interpolation) parts,
    // otherwise the rendered resource ships the raw placeholder string.
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }

        for account_id in orgs.accounts {
            awscc.sso.Assignment {
                target_id = account_id
                label = "acct-${account_id}"
            }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.parsed_deferred_for_expressions().len(), 1);
    let mut parsed = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred template must contain no parser placeholders");

    let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let mut orgs_attrs = HashMap::new();
    orgs_attrs.insert(
        "accounts".to_string(),
        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::String("111111111111".into()),
        )])),
    );
    remote_bindings.insert("orgs".to_string(), orgs_attrs);

    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(
                &IterableBindings::from_upstream_only(resolve_remote_bindings(remote_bindings)),
                session,
            )
        },
    )
    .unwrap();
    assert_eq!(parsed.resources.len(), 1); // allow: direct — fixture test inspection

    // label must have the placeholder substituted in the interpolation.
    let label = parsed.resources[0].get_attr("label");
    let rendered = match label {
        Some(ExpandedValue::Deferred(ExpandedDeferredValue::Interpolation(parts))) => {
            let mut s = String::new();
            for p in parts {
                match p {
                    ExpandedInterpolationPart::Literal(lit) => s.push_str(lit.expose_plaintext()),
                    ExpandedInterpolationPart::Expr(ExpandedValue::Concrete(
                        ExpandedConcreteValue::String(v),
                    )) => s.push_str(v.expose_plaintext()),
                    _ => s.push_str("<expr>"),
                }
            }
            s
        }
        Some(ExpandedValue::Concrete(ExpandedConcreteValue::String(s))) => {
            s.expose_plaintext().to_owned()
        }
        other => panic!("unexpected label shape: {:?}", other),
    };
    assert!(
        rendered.contains("111111111111"),
        "interpolation should contain substituted account id, got: {}",
        rendered
    );
}

#[test]
fn expand_deferred_for_simple_binding_with_map_iterable_warns() {
    // Simple binding but upstream resolves to a map — mismatch should warn
    // and leave deferred.
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }

        for account_id in orgs.accounts {
            awscc.sso.Assignment {
                target_id = account_id
            }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let mut parsed = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred template must contain no parser placeholders");

    let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let mut accounts: IndexMap<String, Value> = IndexMap::new();
    accounts.insert(
        "prod".to_string(),
        Value::Concrete(ConcreteValue::String("111111111111".into())),
    );
    let mut orgs_attrs = HashMap::new();
    orgs_attrs.insert(
        "accounts".to_string(),
        Value::Concrete(ConcreteValue::Map(accounts)),
    );
    remote_bindings.insert("orgs".to_string(), orgs_attrs);

    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(
                &IterableBindings::from_upstream_only(resolve_remote_bindings(remote_bindings)),
                session,
            )
        },
    )
    .unwrap();

    assert_eq!(
        parsed.resources.len(), // allow: direct — fixture test inspection
        0,
        "simple binding with map iterable should not silently expand"
    );
    assert_eq!(parsed.deferred_for_expressions().len(), 1);
    assert!(
        parsed
            .warnings
            .iter()
            .any(|w| w.message.contains("expected list")),
        "should warn about list vs map shape mismatch, got: {:?}",
        parsed.warnings
    );
}

#[test]
fn expand_deferred_for_map_binding_with_list_iterable_warns() {
    // Map binding but upstream resolves to a list — mismatch should produce
    // a warning and leave the for-expression deferred (do not silently expand).
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }

        for name, account_id in orgs.accounts {
            awscc.sso.Assignment {
                target_id = account_id
            }
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let mut parsed = parsed
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred template must contain no parser placeholders");

    let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let mut orgs_attrs = HashMap::new();
    orgs_attrs.insert(
        "accounts".to_string(),
        Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("111111111111".into())),
            Value::Concrete(ConcreteValue::String("222222222222".into())),
        ])),
    );
    remote_bindings.insert("orgs".to_string(), orgs_attrs);

    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(
                &IterableBindings::from_upstream_only(resolve_remote_bindings(remote_bindings)),
                session,
            )
        },
    )
    .unwrap();

    // Mismatch: should NOT expand silently with numeric indices
    assert_eq!(
        parsed.resources.len(), // allow: direct — fixture test inspection
        0,
        "map binding with list iterable should not silently expand"
    );
    assert_eq!(
        parsed.deferred_for_expressions().len(),
        1,
        "should remain deferred on shape mismatch"
    );
    assert!(
        parsed
            .warnings
            .iter()
            .any(|w| w.message.contains("expected map") || w.message.contains("shape")),
        "should warn about shape mismatch, got: {:?}",
        parsed.warnings
    );
    // The parse-time "not yet available" warning should be replaced by the
    // more specific shape-mismatch warning (not kept alongside).
    assert!(
        !parsed
            .warnings
            .iter()
            .any(|w| w.message.contains("not yet available")
                || w.message.contains("validate does not inspect")),
        "parse-time warning should be replaced, got: {:?}",
        parsed.warnings
    );
}

#[test]
fn parses_upstream_state_expr_with_source() {
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("parse should succeed");
    assert_eq!(parsed.upstream_states.len(), 1);
    let us = &parsed.upstream_states[0];
    assert_eq!(us.binding, "orgs");
    assert_eq!(us.source, std::path::PathBuf::from("../organizations"));
}

#[test]
fn upstream_state_source_decodes_double_quoted_escapes() {
    let input = r#"let orgs = upstream_state { source = "../x\"y" }"#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("parse should succeed");

    assert_eq!(
        parsed.upstream_states[0].source,
        std::path::PathBuf::from("../x\"y")
    );
}

#[test]
fn upstream_state_source_rejects_interpolation() {
    let input = r#"let orgs = upstream_state { source = "./a${x}" }"#;
    let error = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("interpolated source must be a parse error");
    let message = error.to_string();

    assert!(
        message.contains(
            "upstream_state 'orgs': 'source' must be a string literal without interpolation, got: \"./a${x}\""
        ),
        "unexpected error: {error}"
    );
}

#[test]
fn old_top_level_upstream_state_syntax_is_rejected() {
    // The pre-#1926 form `upstream_state "name" { ... }` was a top-level
    // statement; with the let-binding form it should no longer parse.
    let input = r#"
        upstream_state "orgs" {
            source = "../organizations"
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "old top-level upstream_state syntax must be rejected, got: {:?}",
        result.ok().map(|p| p.upstream_states)
    );
}

#[test]
fn remote_state_keyword_is_no_longer_recognized() {
    let input = r#"
        let orgs = remote_state { path = "./foo.json" }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("remote_state must be a parse error now");
    let msg = err.to_string();
    assert!(
        msg.contains("remote_state") && msg.contains("upstream_state"),
        "error should guide users to upstream_state, got: {msg}",
    );
}

#[test]
fn upstream_state_missing_source_is_error() {
    let input = r#"let orgs = upstream_state { }"#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("missing source must be a parse error");
    let msg = err.to_string();
    assert!(
        msg.contains("upstream_state") && msg.contains("source") && msg.contains("orgs"),
        "error should mention upstream_state, binding, and source: {msg}",
    );
}

#[test]
fn upstream_state_source_must_be_string() {
    let input = r#"let orgs = upstream_state { source = 42 }"#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("non-string source must be a parse error");
    let msg = err.to_string();
    assert!(
        msg.contains("upstream_state 'orgs': 'source' must be a string literal, got: 42")
            && !msg.contains("without interpolation"),
        "error should keep the generic non-string context: {msg}",
    );
}

#[test]
fn upstream_state_unknown_attribute_is_error() {
    let input = r#"
        let orgs = upstream_state {
            source = "../foo"
            backend = "s3"
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("unknown attribute must be a parse error");
    let msg = err.to_string();
    assert!(
        msg.contains("backend") && msg.contains("orgs"),
        "error should mention the unknown attribute and binding: {msg}",
    );
}

#[test]
fn upstream_state_duplicate_binding_is_error() {
    let input = r#"
        let orgs = upstream_state { source = "../a" }
        let orgs = upstream_state { source = "../b" }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("duplicate upstream_state binding must be a parse error");
    match &err {
        ParseError::Leaf(ParseErrorLeaf::DuplicateBinding { name, .. }) => {
            assert_eq!(name, "orgs");
        }
        other => panic!("Expected DuplicateBinding error, got: {other}"),
    }
}

// A dotted reference `orgs.accounts` is only valid when `orgs` is declared
// somewhere in scope (`let`, `upstream_state`, `read`, module import,
// function, or for/if structural binding). Referring to a name that isn't
// bound anywhere must be a hard error, not a deferred warning.

#[test]
fn undefined_identifier_in_for_iterable_is_error() {
    let input = r#"
        for name, account_id in orgs.accounts {
            aws.s3_bucket {
                name = name
            }
        }
    "#;
    // Iterable-binding validation runs in `check_identifier_scope`
    // on the merged directory-level `ParsedFile`, so that cross-file
    // `upstream_state` bindings in sibling files aren't rejected during
    // per-file parsing.
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("single-file parse must not reject cross-file iterables");
    let errs = check_identifier_scope(&parsed);
    assert_eq!(errs.len(), 1, "expected one error, got {errs:?}");
    match &errs[0] {
        ParseError::Leaf(ParseErrorLeaf::UndefinedIdentifier { name, .. }) => {
            assert_eq!(name, "orgs");
        }
        other => panic!("Expected UndefinedIdentifier, got: {other}"),
    }
}

#[test]
fn undefined_identifier_error_suggests_close_match() {
    // Regression for #2038. When a typo has a close edit-distance match
    // among the in-scope bindings, the error should name it so the user
    // doesn't have to guess which binding they meant.
    let input = r#"
        let orgs = upstream_state { source = "../a" }
        for _, id in org.accounts {
            aws.s3_bucket {
                name = id
            }
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("single-file parse must not reject cross-file iterables");
    let errs = check_identifier_scope(&parsed);
    assert_eq!(errs.len(), 1, "expected one error, got {errs:?}");
    let msg = errs[0].to_string();
    assert!(
        msg.contains("`org`"),
        "error should quote the unknown name, got: {msg}"
    );
    assert!(
        msg.contains("Did you mean `orgs`") || msg.contains("Did you mean 'orgs'"),
        "error should suggest the close match 'orgs', got: {msg}"
    );
}

#[test]
fn undefined_identifier_error_lists_in_scope_names_without_close_match() {
    // When nothing is close, fall back to listing the concrete in-scope
    // names so the reader learns what _is_ available. The abstract
    // "no let/upstream_state/..." kind enumeration alone is noise.
    let input = r#"
        let orgs = upstream_state { source = "../a" }
        let admins = upstream_state { source = "../b" }
        for _, id in xyzzy.accounts {
            aws.s3_bucket {
                name = id
            }
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("single-file parse must not reject cross-file iterables");
    let errs = check_identifier_scope(&parsed);
    assert_eq!(errs.len(), 1, "expected one error, got {errs:?}");
    let msg = errs[0].to_string();
    assert!(
        msg.contains("`xyzzy`"),
        "error should quote the unknown name, got: {msg}"
    );
    assert!(
        msg.contains("orgs") && msg.contains("admins"),
        "error should list in-scope names (orgs, admins), got: {msg}"
    );
    assert!(
        !msg.contains("Did you mean"),
        "no close match exists; there should be no 'Did you mean' line, got: {msg}"
    );
}

#[test]
fn bare_identifier_iterable_is_reported_as_undefined_not_string() {
    // Regression for #2101. When the iterable is a bare undeclared
    // identifier — `for ... in org { ... }` rather than the dotted
    // `org.accounts` — the parser previously reported
    // `iterable is string "org" (expected map)`, calling the identifier
    // a string and leaving the user with no did-you-mean.
    //
    // The parser records these as an explicitly undefined iterable so both
    // static scope validation and final module resolution read the same typed
    // error source.
    let input = r#"
        let orgs = upstream_state { source = "../a" }
        for _, id in org {
            aws.s3_bucket {
                name = id
            }
        }
    "#;
    let parsed = parse(input, &ProviderContext::new(crate::EnvironmentSnapshot::empty()))
        .expect("single-file parse must not reject bare-iterable identifiers; the cross-file check runs later");
    let errs = check_identifier_scope(&parsed);
    assert!(matches!(
        errs.as_slice(),
        [ParseError::Leaf(ParseErrorLeaf::UndefinedDeferredIterable { name, .. })] if name == "org"
    ));
    let err = crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            crate::module_resolver::resolve_modules_providerless(
                crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                session,
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect_err("finalization must reject the bare undefined iterable")
        },
    );
    let crate::module_resolver::ModuleError::Parse(parse_error) = err.root_cause() else {
        panic!("expected a typed parse error, got {err:?}");
    };
    let err = parse_error;
    let msg = err.to_string();
    assert!(
        matches!(
            err,
            ParseError::Leaf(ParseErrorLeaf::UndefinedDeferredIterable { .. })
        ),
        "expected UndefinedDeferredIterable, got: {err:?}"
    );
    assert!(
        msg.contains("`org`"),
        "error should quote the identifier, got: {msg}"
    );
    assert!(
        !msg.contains("\"org\""),
        "error must not render the identifier as a quoted string literal, got: {msg}"
    );
    assert!(
        msg.contains("Did you mean `orgs`") || msg.contains("Did you mean 'orgs'"),
        "error should suggest the close match 'orgs' via #2038 plumbing, got: {msg}"
    );
}

#[test]
fn for_iterable_string_selected_from_value_is_not_reinterpreted_as_identifier() {
    let error = parse(
        r#"
            let keys = ["src"]
            let resources = for key in keys[0] {
                mock.test.Thing { name = key }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a string value is not an iterable binding name");

    let message = error.to_string();
    assert!(
        message.contains("iterable is string") && message.contains("expected list"),
        "unexpected error: {message}"
    );
}

#[test]
fn for_iterable_string_selected_from_function_result_is_a_type_error() {
    let error = parse(
        r#"
            let resources = for part in split("-", "a-b")[0] {
                mock.test.Thing { name = part }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a selected string result cannot be iterated");

    let message = error.to_string();
    assert!(
        message.contains("iterable is string") && message.contains("expected list"),
        "unexpected error: {message}"
    );
}

#[test]
fn forward_reference_to_later_let_is_allowed() {
    // `foo.id` refers to `let foo = ...` declared after the first resource.
    // This is a legitimate forward reference parsed structurally as a ResourceRef.
    let input = r#"
        let bucket = aws.s3_bucket {
            name = foo.id
        }
        let foo = aws.s3_bucket {
            name = "foo-bucket"
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_ok(),
        "Forward reference to later `let` must still parse: {:?}",
        result.err()
    );
}

#[test]
fn backward_reference_to_resource_attr_is_allowed() {
    // `bucket.id` — `bucket` is defined; `id` is populated after apply.
    // This is the legitimate "known after apply" case.
    let input = r#"
        let bucket = aws.s3_bucket {
            name = "my-bucket"
        }
        aws.s3_bucket_policy {
            name = "policy"
            bucket_name = bucket.id
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_ok(),
        "Reference to declared binding's attribute must parse: {:?}",
        result.err()
    );
}

#[test]
fn for_discard_pattern_simple_parses() {
    // `for _ in xs` should parse — the loop variable is intentionally unused.
    let input = r#"
        for _ in [1, 2, 3] {
            awscc.ec2.Vpc {
                cidr_block = '10.0.0.0/16'
            }
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_ok(),
        "discard in simple for-binding must parse: {:?}",
        result.err()
    );
}

#[test]
fn for_discard_pattern_map_key_parses() {
    // `for _, v in m` — discard the map key, use only the value.
    let input = r#"
        let things = { a = 1, b = 2 }
        for _, value in things {
            awscc.ec2.Vpc {
                cidr_block = '10.0.0.0/16'
            }
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_ok(),
        "discard in map-form key position must parse: {:?}",
        result.err()
    );
}

#[test]
fn for_discard_pattern_map_value_parses() {
    let input = r#"
        let things = { a = 1, b = 2 }
        for key, _ in things {
            awscc.ec2.Vpc {
                cidr_block = '10.0.0.0/16'
            }
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_ok(),
        "discard in map-form value position must parse: {:?}",
        result.err()
    );
}

#[test]
fn for_discard_pattern_indexed_parses() {
    let input = r#"
        for (_, item) in [1, 2, 3] {
            awscc.ec2.Vpc {
                cidr_block = '10.0.0.0/16'
            }
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_ok(),
        "discard in indexed-form must parse: {:?}",
        result.err()
    );
}

#[test]
fn for_discard_pattern_cannot_be_referenced() {
    // Using `_` on the RHS should error — it's not a binding, it's a
    // discard marker. This mirrors `let _ = expr`.
    let input = r#"
        for _, v in { a = 1 } {
            awscc.ec2.Vpc {
                name = _
                cidr_block = '10.0.0.0/16'
            }
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "referencing a discard binding should error, got: {:?}",
        result
    );
}

#[test]
fn for_unused_binding_warns_simple() {
    // Simple-form loop variable never referenced inside the body — warn.
    let input = r#"
        for item in [1, 2, 3] {
            awscc.ec2.Vpc {
                cidr_block = '10.0.0.0/16'
            }
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let unused: Vec<_> = parsed
        .warnings
        .iter()
        .filter(|w| w.message.contains("unused") && w.message.contains("item"))
        .collect();
    assert_eq!(
        unused.len(),
        1,
        "expected one unused-for-binding warning, got: {:?}",
        parsed.warnings
    );
}

#[test]
fn for_used_binding_no_warning() {
    // Binding is referenced in body — no warning.
    let input = r#"
        for item in [1, 2, 3] {
            awscc.ec2.Vpc {
                name = item
                cidr_block = '10.0.0.0/16'
            }
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert!(
        !parsed
            .warnings
            .iter()
            .any(|w| w.message.contains("unused") && w.message.contains("item")),
        "expected no unused warning when binding is used, got: {:?}",
        parsed.warnings
    );
}

#[test]
fn for_unused_map_key_warns_only_key() {
    // Only the map key is unused — warn for key, not value.
    let input = r#"
        let things = { a = 1, b = 2 }
        for name, account_id in things {
            awscc.ec2.Vpc {
                cidr_block = account_id
            }
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let unused: Vec<_> = parsed
        .warnings
        .iter()
        .filter(|w| w.message.contains("unused"))
        .collect();
    assert_eq!(
        unused.len(),
        1,
        "expected one warning for unused key, got: {:?}",
        parsed.warnings
    );
    assert!(
        unused[0].message.contains("name"),
        "expected warning to mention 'name', got: {}",
        unused[0].message
    );
    assert!(
        !unused[0].message.contains("account_id"),
        "warning should not mention used binding, got: {}",
        unused[0].message
    );
}

#[test]
fn for_discard_binding_no_unused_warning() {
    // `_` discard should suppress the unused-warning check.
    let input = r#"
        let things = { a = 1, b = 2 }
        for _, account_id in things {
            awscc.ec2.Vpc {
                cidr_block = account_id
            }
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert!(
        !parsed.warnings.iter().any(|w| w.message.contains("unused")),
        "discard binding should suppress unused warning, got: {:?}",
        parsed.warnings
    );
}

#[test]
fn reference_to_upstream_state_binding_is_allowed() {
    // `orgs` IS declared via upstream_state. The field (`accounts`) may
    // not yet be loaded — that stays as a deferred warning, not an error.
    let input = r#"
        let orgs = upstream_state {
            source = "../organizations"
        }
        for name, account_id in orgs.accounts {
            aws.s3_bucket {
                name = name
            }
        }
    "#;
    let result = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_ok(),
        "Reference to upstream_state binding must parse: {:?}",
        result.err()
    );
}

/// Issue #2229 acceptance criterion 3: the "was this attribute written
/// as a quoted literal?" bit must survive an anonymous-resource rename.
/// Anonymous resources start with an empty name; the post-parse
/// identifier pass rewrites that name. A side-table keyed by
/// `ResourceId` would silently miss after the rename. Co-locating
/// the bit on the `Resource` (the same struct that carries the
/// attributes) makes it impossible to lose.
#[test]
fn quoted_literal_marker_survives_anonymous_resource_rename() {
    let input = r#"
        aws.sso_admin.principal_assignment {
            target_type = "AWS_ACCOUNT"
        }
    "#;
    let mut parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.resources.len(), 1); // allow: direct — fixture test inspection

    // Simulate the identity assignment that compute_anonymous_identifiers would
    // perform: the absent identity becomes a hash-based identifier.
    let resource = &mut parsed.resources[0]; // allow: direct — fixture test inspection
    assert!(matches!(
        resource.id.identity_state(),
        crate::resource::ResourceIdentityState::Pending(_)
    ));
    resource
        .id
        .set_identity(crate::resource::ResourceIdentity::new("hash123"));

    // The "was quoted" marker must still be reachable on the
    // resource — it co-locates with the attributes, not in a
    // side-table keyed by the (now-stale) ResourceId.
    assert!(
        resource.quoted_string_attrs.contains("target_type"),
        "quoted-literal attribute name must survive rename; got {:?}",
        resource.quoted_string_attrs
    );
}

/// Issue #2094 / #2229: distinguish quoted string literals from
/// bare identifiers and namespaced identifiers at the parser level,
/// so downstream enum diagnostics can report shape mismatches
/// ("got a string literal") vs. variant mismatches ("invalid enum
/// variant"). After #2229 the marker lives on the `Resource` that
/// owns the attributes (`Resource.quoted_string_attrs`); the
/// previous `string_literal_paths` side-table is gone.
#[test]
fn quoted_string_attrs_distinguish_quoted_from_bare_and_namespaced() {
    let input = r#"
        let a = aws.sso_admin.principal_assignment {
            target_type = "aaa"
        }

        let b = aws.sso_admin.principal_assignment {
            target_type = AWS_ACCOUNT
        }

        let c = aws.sso_admin.principal_assignment {
            target_type = awscc.sso.Assignment.TargetType.AWS_ACCOUNT
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    let quoted_of = |binding: &str| -> bool {
        parsed
            .resources
            .iter()
            .find(|r| r.binding.as_ref().map(|binding| binding.as_str()) == Some(binding))
            .map(|r| r.quoted_string_attrs.contains("target_type"))
            .unwrap_or(false)
    };

    // Quoted literal carries the marker.
    assert!(
        quoted_of("a"),
        "quoted literal `target_type = \"aaa\"` must be marked"
    );
    // Bare identifier and namespaced identifier do not.
    assert!(!quoted_of("b"), "bare identifier must NOT be marked");
    assert!(!quoted_of("c"), "namespaced identifier must NOT be marked");
}

#[test]
fn quoted_string_attrs_are_top_level_only() {
    // The quoted-bit currently scopes to the resource's top-level
    // attributes. Nested-block attributes (`rules { protocol = "tcp" }`)
    // and list / map elements are intentionally not recorded — no
    // current consumer needs them, and tracking them would re-introduce
    // the path-keyed shape that #2229 removed. This test pins that
    // contract so a future "let's also track nested" change is a
    // visible API decision rather than a silent broadening.
    let input = r#"
        let sg = aws.ec2.SecurityGroup {
            name = "sg-1"
            rules {
                protocol = "tcp"
            }
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let sg = parsed
        .resources
        .iter()
        .find(|r| r.binding.as_ref().map(|binding| binding.as_str()) == Some("sg"))
        .expect("sg resource present");
    assert!(sg.quoted_string_attrs.contains("name"));
    // `protocol` lives inside the `rules` block; only top-level
    // attribute names ("name", "rules") are tracked.
    assert!(!sg.quoted_string_attrs.contains("protocol"));
}

#[test]
fn quoted_string_attrs_skipped_for_interpolated_strings() {
    // An interpolated string is not a "plain" literal — users who write
    // "${x}" are constructing a value, not typing an enum by mistake.
    let input = r#"
        let x = "env"
        let r = aws.s3_bucket {
            name = "bucket-${x}"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let r = parsed
        .resources
        .iter()
        .find(|r| r.binding.as_ref().map(|binding| binding.as_str()) == Some("r"))
        .expect("r resource present");
    // Interpolations parse to `Value::Deferred(DeferredValue::Interpolation)`, not a plain
    // string, so they are never recorded in `quoted_string_attrs`.
    assert!(
        !r.quoted_string_attrs.contains("name"),
        "interpolated string must not be tagged as a quoted literal; got {:?}",
        r.quoted_string_attrs
    );
}

/// The payload of `Value::Concrete(ConcreteValue::Map)` must preserve the source order of the
/// keys the user wrote — top-level map literals included.
#[test]
fn value_map_preserves_insertion_order() {
    let input = r#"
        let m = {
            z_first = "1"
            a_second = "2"
            m_third = "3"
            b_fourth = "4"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let Some(Value::Concrete(ConcreteValue::Map(map))) =
        parsed.variables.get("m").map(|value| value.as_value())
    else {
        panic!("expected variables['m'] to be a Value::Concrete(ConcreteValue::Map)");
    };
    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec!["z_first", "a_second", "m_third", "b_fourth"],
        "Value::Concrete(ConcreteValue::Map) must preserve source key order; got {keys:?}"
    );
}

/// `ProviderConfig.default_tags` must preserve the source order in
/// which the user wrote tag keys. The map is extracted from a
/// `default_tags = { ... }` block, so the same `Value::Concrete(ConcreteValue::Map)`
/// guarantee applies.
#[test]
fn provider_config_default_tags_preserve_insertion_order() {
    let input = r#"
        provider test {
            source = "x/y"
            version = "0.1"
            region = "ap-northeast-1"
            default_tags = {
                z_team = "infra"
                a_env = "prod"
                m_owner = "ops"
            }
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let pc = parsed
        .providers
        .first()
        .expect("expected one provider config");
    let keys: Vec<_> = pc.default_tags.keys().collect();
    assert_eq!(
        keys,
        vec!["z_team", "a_env", "m_owner"],
        "ProviderConfig.default_tags must preserve source key order; got {keys:?}"
    );
}

/// `ProviderConfig.attributes` must preserve source order so that
/// anything re-rendering provider blocks (formatter, diagnostics)
/// sees a deterministic order.
#[test]
fn provider_config_attributes_preserve_insertion_order() {
    let input = r#"
        provider test {
            source = "x/y"
            version = "0.1"
            z_extra = "1"
            a_extra = "2"
            m_extra = "3"
            region = "ap-northeast-1"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let pc = parsed
        .providers
        .first()
        .expect("expected one provider config");
    let keys: Vec<_> = pc.attributes.keys().collect();
    // `source` and `version` are stripped from `attributes` (extracted
    // separately into ProviderConfig fields), so the surviving keys
    // are the user-authored order minus those two.
    assert_eq!(
        keys,
        vec!["z_extra", "a_extra", "m_extra", "region"],
        "ProviderConfig.attributes must preserve source key order; got {keys:?}"
    );
}

/// `ParsedFile.variables` must preserve the order in which top-level
/// `let` bindings were declared so that iteration matches source
/// order. Later bindings can reference earlier ones.
#[test]
fn parsed_file_variables_preserve_insertion_order() {
    let input = r#"
        let z_first = "1"
        let a_second = "2"
        let m_third = "3"
        let b_fourth = "4"
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let keys: Vec<&str> = parsed.variables.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec!["z_first", "a_second", "m_third", "b_fourth"],
        "ParsedFile.variables must preserve source order; got {keys:?}"
    );
}

/// A nested block's attributes must surface in source order on the
/// `Value::Concrete(ConcreteValue::Map)` payload, end-to-end through the parser.
#[test]
fn nested_block_value_map_preserves_insertion_order() {
    let input = r#"
        provider test {
            source = "x/y"
            version = "0.1"
            region = "ap-northeast-1"
        }
        let r = test.r.res {
            name = "x"
            nested {
                z_first = "1"
                a_second = "2"
                m_third = "3"
            }
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let resource = parsed
        .resources
        .first()
        .expect("expected one resource binding");
    let nested = resource
        .get_attr("nested")
        .expect("expected `nested` attribute");
    // Nested blocks are wrapped in a List<Map> by the parser.
    let Value::Concrete(ConcreteValue::List(blocks)) = nested else {
        panic!("expected nested blocks to be a List, got {nested:?}");
    };
    let block = blocks.first().expect("expected one nested block");
    let Value::Concrete(ConcreteValue::Map(map)) = block else {
        panic!("expected nested block to be a Value::Concrete(ConcreteValue::Map), got {block:?}");
    };
    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec!["z_first", "a_second", "m_third"],
        "nested block Value::Concrete(ConcreteValue::Map) must preserve source key order; got {keys:?}"
    );
}

#[test]
fn parsed_export_param_keeps_optional_type_expr() {
    let p: ParsedExportParam<ParserPlaceholder, RelativeBindingName> =
        ParsedExportParam::dummy("vpc_id".to_string(), None, None);
    assert!(p.static_type.is_none());
}

#[test]
fn parsed_file_is_file_of_parsed_export_param() {
    fn _coerce(p: ParsedFile) -> File<ParsedExportParam> {
        p
    }
    fn _back(f: File<ParsedExportParam>) -> ParsedFile {
        f
    }
}

#[test]
fn inferred_file_holds_inferred_export_param() {
    let one = InferredExportParam::for_test(
        "vpc_id",
        crate::static_type::ExportStaticType::Declared(TypeExpr::String),
        None,
    );
    let f: InferredFile = InferredFile {
        export_params: vec![one],
        ..Default::default()
    };
    assert_eq!(
        f.export_params[0].static_type,
        crate::static_type::ExportStaticType::Declared(known(TypeExpr::String))
    );
}

#[test]
fn parse_rejects_self_referential_let_binding() {
    let err = parse(
        "let X = X",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("single-file self-referential let must fail");
    let message = err.to_string();

    match err {
        ParseError::Leaf(ParseErrorLeaf::CyclicLetBinding { chain }) => {
            assert_eq!(
                chain
                    .iter()
                    .map(crate::resource::DiagnosticPath::to_dot_string)
                    .collect::<Vec<_>>(),
                vec!["X", "X"]
            );
        }
        other => panic!("expected CyclicLetBinding, got {other:?}"),
    }

    assert!(
        message.contains("a `let` binding cannot reference itself"),
        "self-reference error must explain the fix, got: {message}"
    );
}

#[test]
fn parse_directory_files_rejects_self_referential_let_binding() {
    let files = vec![(
        std::path::PathBuf::from("main.crn"),
        "let X = X".to_string(),
    )];

    let err = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("directory self-referential let must fail");

    match err {
        ParseError::Leaf(ParseErrorLeaf::CyclicLetBinding { chain }) => {
            assert_eq!(
                chain
                    .iter()
                    .map(crate::resource::DiagnosticPath::to_dot_string)
                    .collect::<Vec<_>>(),
                vec!["X", "X"]
            );
        }
        other => panic!("expected CyclicLetBinding, got {other:?}"),
    }
}

#[test]
fn parse_directory_files_resolves_two_hop_sibling_let_chain() {
    assert_directory_let_chain_resolves(2);
}

#[test]
fn parse_directory_files_resolves_three_hop_sibling_let_chain() {
    assert_directory_let_chain_resolves(3);
}

#[test]
fn parse_directory_files_resolves_five_hop_sibling_let_chain() {
    assert_directory_let_chain_resolves(5);
}

#[test]
fn parse_directory_files_resolves_long_linear_chain_before_iteration_cap() {
    assert_directory_let_chain_resolves(8);
}

#[test]
fn parse_directory_files_folds_coalesce_after_later_let_resolves() {
    let files = vec![
        (
            std::path::PathBuf::from("consumer.crn"),
            "let selected = candidate ?? 'fallback'".to_string(),
        ),
        (
            std::path::PathBuf::from("producer.crn"),
            "let candidate = 'resolved'".to_string(),
        ),
    ];

    let parsed = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("later sibling let should resolve through coalesce");
    let consumer = parsed
        .iter()
        .find(|(path, _)| path == &std::path::PathBuf::from("consumer.crn"))
        .expect("consumer file parsed");

    crate::assert_differ_eq!(
        consumer
            .1
            .parsed()
            .variables
            .get("selected")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("resolved".into()))),
    );
}

#[test]
fn parse_directory_files_resolves_sibling_let_in_coalesce_default() {
    let files = vec![
        (
            std::path::PathBuf::from("consumer.crn"),
            r#"
                let up = upstream_state { source = "../up" }
                let selected = up.optional ?? fallback
            "#
            .to_string(),
        ),
        (
            std::path::PathBuf::from("producer.crn"),
            "let fallback = 'resolved'".to_string(),
        ),
    ];

    let parsed = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("sibling let in a coalesce default should resolve at the directory fixed point");
    let consumer = parsed
        .iter()
        .find(|(path, _)| path == &std::path::PathBuf::from("consumer.crn"))
        .expect("consumer file parsed");
    let selected = consumer
        .1
        .parsed()
        .variables
        .get("selected")
        .map(|value| value.as_value());
    let Some(Value::Deferred(DeferredValue::Coalesce { value, default })) = selected else {
        panic!("unresolved left should retain coalesce, got {selected:?}")
    };
    assert!(matches!(
        value.as_ref(),
        Value::Deferred(DeferredValue::ResourceRef { .. })
    ));
    crate::assert_differ_eq!(
        default.as_ref(),
        &Value::Concrete(ConcreteValue::String("resolved".into())),
    );
}

fn assert_directory_let_chain_resolves(hops: usize) {
    let files = sibling_let_chain_files(hops);
    let final_name = chain_binding_name(hops);

    let parsed = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("sibling let chain must parse");
    let final_file = parsed
        .iter()
        .find(|(path, _)| path == &std::path::PathBuf::from(format!("{final_name}.crn")))
        .expect("final chain file parsed");

    crate::assert_differ_eq!(
        final_file
            .1
            .parsed()
            .variables
            .get(&final_name)
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("x".into())))
    );
}

fn sibling_let_chain_files(hops: usize) -> Vec<(std::path::PathBuf, String)> {
    let mut files = Vec::new();
    files.push((std::path::PathBuf::from("A.crn"), "let A = 'x'".to_string()));

    for index in 1..=hops {
        let name = chain_binding_name(index);
        let previous = chain_binding_name(index - 1);
        files.push((
            std::path::PathBuf::from(format!("{name}.crn")),
            format!("let {name} = {previous}"),
        ));
    }

    files
}

fn chain_binding_name(index: usize) -> String {
    let letter = b'A' + u8::try_from(index).expect("test chain index fits in ASCII");
    char::from(letter).to_string()
}

#[test]
fn parse_directory_files_rejects_cyclic_sibling_let_chain() {
    let files = vec![
        (std::path::PathBuf::from("a.crn"), "let A = B".to_string()),
        (std::path::PathBuf::from("b.crn"), "let B = A".to_string()),
    ];

    let err = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("cyclic sibling lets must fail");

    match err {
        ParseError::Leaf(ParseErrorLeaf::CyclicLetBinding { chain }) => {
            assert_eq!(
                chain
                    .iter()
                    .map(crate::resource::DiagnosticPath::to_dot_string)
                    .collect::<Vec<_>>(),
                vec!["A", "B", "A"]
            );
        }
        other => panic!("expected CyclicLetBinding, got {other:?}"),
    }
}

#[test]
fn parse_directory_files_rejects_resource_ref_let_cycle() {
    let files = vec![
        (
            std::path::PathBuf::from("a.crn"),
            "let A = B.attr".to_string(),
        ),
        (
            std::path::PathBuf::from("b.crn"),
            "let B = A.attr".to_string(),
        ),
    ];

    let err = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("ResourceRef let cycle must fail");

    match err {
        ParseError::Leaf(ParseErrorLeaf::CyclicLetBinding { chain }) => {
            assert_eq!(
                chain
                    .iter()
                    .map(crate::resource::DiagnosticPath::to_dot_string)
                    .collect::<Vec<_>>(),
                vec!["A", "B", "A"]
            );
        }
        other => panic!("expected CyclicLetBinding, got {other:?}"),
    }
}

#[test]
fn parse_directory_files_rejects_function_call_let_cycle() {
    let files = vec![
        (
            std::path::PathBuf::from("a.crn"),
            "let A = upper(B)".to_string(),
        ),
        (
            std::path::PathBuf::from("b.crn"),
            "let B = upper(A)".to_string(),
        ),
    ];

    let err = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("FunctionCall let cycle must fail");

    match err {
        ParseError::Leaf(ParseErrorLeaf::CyclicLetBinding { chain }) => {
            assert_eq!(
                chain
                    .iter()
                    .map(crate::resource::DiagnosticPath::to_dot_string)
                    .collect::<Vec<_>>(),
                vec!["A", "B", "A"]
            );
        }
        other => panic!("expected CyclicLetBinding, got {other:?}"),
    }
}

#[test]
fn parse_directory_files_preserves_cycle_through_unused_function_argument() {
    let files = vec![
        (
            std::path::PathBuf::from("a.crn"),
            "let A = ignore(B)".to_owned(),
        ),
        (std::path::PathBuf::from("b.crn"), "let B = A".to_owned()),
        (
            std::path::PathBuf::from("helpers.crn"),
            "fn ignore(value) { 'known' }".to_owned(),
        ),
    ];
    let error = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("an unused argument still owns its dependency");
    assert_eq!(
        error.to_string(),
        "Cyclic let binding detected: A -> B -> A"
    );
}

#[test]
fn parse_directory_files_rejects_interpolation_let_cycle() {
    let files = vec![
        (
            std::path::PathBuf::from("a.crn"),
            r#"let A = "prefix-${B}""#.to_string(),
        ),
        (
            std::path::PathBuf::from("b.crn"),
            r#"let B = "prefix-${A}""#.to_string(),
        ),
    ];

    let err = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("Interpolation let cycle must fail");

    match err {
        ParseError::Leaf(ParseErrorLeaf::CyclicLetBinding { chain }) => {
            assert_eq!(
                chain
                    .iter()
                    .map(crate::resource::DiagnosticPath::to_dot_string)
                    .collect::<Vec<_>>(),
                vec!["A", "B", "A"]
            );
        }
        other => panic!("expected CyclicLetBinding, got {other:?}"),
    }
}

#[test]
fn parse_directory_files_rejects_list_let_cycle() {
    let files = vec![
        (std::path::PathBuf::from("a.crn"), "let A = [B]".to_string()),
        (std::path::PathBuf::from("b.crn"), "let B = [A]".to_string()),
    ];

    let err = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("List let cycle must fail");

    match err {
        ParseError::Leaf(ParseErrorLeaf::CyclicLetBinding { chain }) => {
            assert_eq!(
                chain
                    .iter()
                    .map(crate::resource::DiagnosticPath::to_dot_string)
                    .collect::<Vec<_>>(),
                vec!["A", "B", "A"]
            );
        }
        other => panic!("expected CyclicLetBinding, got {other:?}"),
    }
}

#[test]
fn parse_directory_files_rejects_map_let_cycle() {
    let files = vec![
        (
            std::path::PathBuf::from("a.crn"),
            "let A = { key = B }".to_string(),
        ),
        (
            std::path::PathBuf::from("b.crn"),
            "let B = { key = A }".to_string(),
        ),
    ];

    let err = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("Map let cycle must fail");

    match err {
        ParseError::Leaf(ParseErrorLeaf::CyclicLetBinding { chain }) => {
            assert_eq!(
                chain
                    .iter()
                    .map(crate::resource::DiagnosticPath::to_dot_string)
                    .collect::<Vec<_>>(),
                vec!["A", "B", "A"]
            );
        }
        other => panic!("expected CyclicLetBinding, got {other:?}"),
    }
}

#[test]
fn parse_directory_files_does_not_treat_dotted_string_literal_as_let_reference() {
    let files = vec![
        (std::path::PathBuf::from("a.crn"), "let A = B".to_string()),
        (
            std::path::PathBuf::from("b.crn"),
            r#"let B = "A.something""#.to_string(),
        ),
    ];

    let parsed = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("quoted dotted strings must stay literal, not dependency edges");
    let a_file = parsed
        .iter()
        .find(|(path, _)| path == &std::path::PathBuf::from("a.crn"))
        .expect("a.crn parsed");

    crate::assert_differ_eq!(
        a_file
            .1
            .parsed()
            .variables
            .get("A")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String(
            "A.something".into()
        )))
    );
}

#[test]
fn parse_directory_files_preserves_sibling_resource_ref_rhs() {
    let files = vec![
        (
            std::path::PathBuf::from("resource.crn"),
            r#"
                let R = mock.compute.Instance {
                    name = 'web'
                }
            "#
            .to_string(),
        ),
        (
            std::path::PathBuf::from("bridge.crn"),
            "let B = R.arn".to_string(),
        ),
    ];

    let parsed = crate::config_loader::parse_directory_files(
        &files,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("resource-ref let must parse");
    let bridge_file = parsed
        .iter()
        .find(|(path, _)| path == &std::path::PathBuf::from("bridge.crn"))
        .expect("bridge.crn parsed");

    match bridge_file
        .1
        .parsed()
        .variables
        .get("B")
        .map(|value| value.as_value())
    {
        Some(Value::Deferred(DeferredValue::ResourceRef { path })) => {
            assert_eq!(path.binding(), "R");
            assert_eq!(path.attribute(), "arn");
            assert!(path.leading_field_path().is_empty());
            assert!(path.trailing_subscripts().is_empty());
        }
        other => panic!("expected B to stay ResourceRef(R.arn), got {other:?}"),
    }
}

#[test]
fn parse_directory_preserves_module_arg_dotted_string_literal() {
    use crate::config_loader::parse_directory;
    use crate::module_resolver::resolve_modules_providerless as resolve_modules;

    let tmp = tempfile::tempdir().unwrap();
    let module_dir = tmp.path().join("uc");
    std::fs::create_dir_all(&module_dir).unwrap();
    std::fs::write(
        module_dir.join("main.crn"),
        r#"
            arguments {
                domain_name: String
            }

            test.r.record {
                domain_name = domain_name
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            provider test {
                source = "x/y"
                version = "0.1"
            }

            let publish = use { source = "./uc" }
            let r = publish {
                domain_name = 'publish.example.com'
            }
        "#,
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("directory fixture must parse");
    let parsed = crate::validation::deferred_types::with_session_for_test(
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            resolve_modules(
                parsed,
                &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
                session,
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("module expansion must succeed")
        },
    )
    .into_expanded(
        &crate::schema::SchemaRegistry::new(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("module fixture contains no parser placeholders");
    let record = parsed
        .resources
        .iter()
        .find(|r| r.id.resource_type == "r.record")
        .expect("expanded module resource present");

    crate::assert_differ_eq!(
        record.attributes.get("domain_name"),
        Some(&ExpandedValue::Concrete(ExpandedConcreteValue::String(
            "publish.example.com".into()
        )))
    );
}

#[test]
fn parse_directory_preserves_direct_attr_dotted_string_literal() {
    use crate::config_loader::parse_directory;

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            provider test {
                source = "x/y"
                version = "0.1"
            }

            let publish = test.r.source {
                name = "publish"
            }

            test.r.target {
                x = "publish.example.com"
            }
        "#,
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("directory fixture must parse");
    let target = parsed
        .resources
        .iter()
        .find(|r| r.id.resource_type == "r.target")
        .expect("target resource present");

    crate::assert_differ_eq!(
        target.attributes.get("x"),
        Some(&Value::Concrete(ConcreteValue::String(
            "publish.example.com".into()
        )))
    );
}

#[test]
fn parse_directory_preserves_export_param_dotted_string_literal() {
    use crate::config_loader::parse_directory;

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            provider test {
                source = "x/y"
                version = "0.1"
            }

            let publish = test.r.source {
                name = "publish"
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("exports.crn"),
        r#"
            exports {
                domain = 'publish.example.com'
            }
        "#,
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("directory fixture must parse");
    let export = parsed
        .export_params
        .iter()
        .find(|export| export.name == "domain")
        .expect("domain export present");

    crate::assert_differ_eq!(
        export.value.as_ref().and_then(BoundaryExpression::value),
        Some(&Value::Concrete(ConcreteValue::String(
            "publish.example.com".into()
        )))
    );
}

#[test]
fn parse_preserves_data_source_attr_dotted_string_literal() {
    let input = r#"
        provider test {
            source = "x/y"
            version = "0.1"
        }

        let publish = test.r.source {
            name = "publish"
        }

        let lookup = read test.r.lookup {
            x = 'publish.example.com'
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("fixture must parse");
    let data_source = parsed
        .data_sources
        .iter()
        .find(|r| r.id.resource_type == "r.lookup")
        .expect("data source present");

    crate::assert_differ_eq!(
        data_source.attributes.get("x"),
        Some(&Value::Concrete(ConcreteValue::String(
            "publish.example.com".into()
        )))
    );
}

#[test]
fn parse_preserves_attribute_param_default_dotted_string_literal() {
    let input = r#"
        attributes {
            domain: String = "publish.example.com"
        }

        provider test {
            source = "x/y"
            version = "0.1"
        }

        let publish = test.r.source {
            name = "publish"
        }
    "#;

    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("fixture must parse");
    let attr = parsed
        .attribute_params
        .iter()
        .find(|attr| attr.name == "domain")
        .expect("domain attribute param present");

    crate::assert_differ_eq!(
        attr.value.as_ref().and_then(BoundaryExpression::value),
        Some(&Value::Concrete(ConcreteValue::String(
            "publish.example.com".into()
        )))
    );
}

// ================================================================
// #2435: upstream_state map subscript across sibling files
//
// In the real reproduction the `let X = upstream_state {...}` lives in
// one .crn file and the consuming `${X.field['key']}` lives in a sibling
// .crn — typical multi-file directory shape (CLAUDE.md "Directory-scoped,
// never single-file"). The single-file path was already covered by
// #2318's tests; the cross-file path was rejected at parse time with
// "cannot subscript ... not a known resource binding" because the
// per-file ParseContext did not yet know about the upstream binding.
// ================================================================

#[test]
fn parse_subscript_on_upstream_state_in_sibling_file() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("state.crn"),
        r#"
            let orgs = upstream_state { source = "../organizations" }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            provider test {
                source = "x/y"
                version = "0.1"
                region = "ap-northeast-1"
            }

            test.r.res {
                name = "x"
                account_id = orgs.accounts["registry_dev"]
            }
        "#,
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("cross-file upstream subscript must parse");
    let res = parsed
        .resources
        .iter()
        .find(|r| r.attributes.contains_key("account_id"))
        .expect("resource present");
    let v = res.attributes.get("account_id").unwrap();
    match v {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            assert_eq!(path.binding(), "orgs");
            assert_eq!(path.attribute(), "accounts");
            assert!(path.leading_field_path().is_empty());
            assert_eq!(
                path.trailing_subscripts(),
                [crate::resource::Subscript::Str {
                    key: "registry_dev".into()
                }]
            );
        }
        other => panic!("expected ResourceRef with map subscript, got {other:?}"),
    }
}

#[test]
fn parse_subscript_on_upstream_state_inside_string_interpolation_sibling_file() {
    // `"prefix${orgs.accounts['registry_dev']}suffix"` inside an
    // interpolation must lower the same as the bare attribute case.
    // Issue #2435 try-2 (subscript) needs to work both as a direct
    // attribute value and embedded in `${...}` so policy-document
    // strings like `"arn:aws:iam::${orgs.accounts['x']}:root"` resolve.
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("state.crn"),
        r#"
            let orgs = upstream_state { source = "../organizations" }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            provider test {
                source = "x/y"
                version = "0.1"
                region = "ap-northeast-1"
            }

            test.r.res {
                name = "x"
                arn = "arn:aws:iam::${orgs.accounts['registry_dev']}:root"
            }
        "#,
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("cross-file upstream subscript inside ${...} must parse");
    let res = parsed
        .resources
        .iter()
        .find(|r| r.attributes.contains_key("arn"))
        .expect("resource present");
    let v = res.attributes.get("arn").unwrap();
    match v {
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            // The middle Expr part should be the upstream ResourceRef
            // with a string subscript.
            let mut found_ref = false;
            for p in parts {
                if let InterpolationPart::Expr(Value::Deferred(DeferredValue::ResourceRef {
                    path,
                })) = p
                {
                    assert_eq!(path.binding(), "orgs");
                    assert_eq!(path.attribute(), "accounts");
                    assert_eq!(
                        path.trailing_subscripts(),
                        [crate::resource::Subscript::Str {
                            key: "registry_dev".into()
                        }]
                    );
                    found_ref = true;
                }
            }
            assert!(
                found_ref,
                "expected a ResourceRef expression part in the interpolation, got {parts:?}"
            );
        }
        other => panic!("expected Value::Deferred(DeferredValue::Interpolation), got {other:?}"),
    }
}

// ================================================================
// #2447: dot-notation upstream_state field access across sibling files
//
// Symmetric with the #2435 subscript fixes above: `${orgs.accounts.k}` must
// also lower to `Value::Deferred(DeferredValue::ResourceRef)` when the `let orgs = upstream_state{...}`
// declaration lives in a sibling .crn.
// ================================================================

#[test]
fn parse_dot_notation_on_upstream_state_in_sibling_file() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("state.crn"),
        r#"
            let orgs = upstream_state { source = "../organizations" }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            provider test {
                source = "x/y"
                version = "0.1"
                region = "ap-northeast-1"
            }

            test.r.res {
                name = "x"
                account_id = orgs.accounts.registry_dev
            }
        "#,
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("cross-file upstream dot-notation must parse");
    let res = parsed
        .resources
        .iter()
        .find(|r| r.attributes.contains_key("account_id"))
        .expect("resource present");
    let v = res.attributes.get("account_id").unwrap();
    match v {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            assert_eq!(path.binding(), "orgs");
            assert_eq!(path.attribute(), "accounts");
            assert_eq!(path.leading_field_path(), ["registry_dev".to_string()]);
            assert!(path.trailing_subscripts().is_empty());
        }
        other => panic!("expected ResourceRef with field_path, got {other:?}"),
    }
}

#[test]
fn parse_dot_notation_on_upstream_state_inside_string_interpolation_sibling_file() {
    // `"prefix${orgs.accounts.registry_dev}suffix"` must lower the field
    // access into a `Value::Deferred(DeferredValue::ResourceRef)` so the resolver can substitute
    // the actual map value at plan time. Without this fix the embedded
    // ${...} renders the literal substring `orgs.accounts.registry_dev`
    // into the output.
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("state.crn"),
        r#"
            let orgs = upstream_state { source = "../organizations" }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            provider test {
                source = "x/y"
                version = "0.1"
                region = "ap-northeast-1"
            }

            test.r.res {
                name = "x"
                arn = "arn:aws:iam::${orgs.accounts.registry_dev}:root"
            }
        "#,
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("cross-file upstream dot-notation inside ${...} must parse");
    let res = parsed
        .resources
        .iter()
        .find(|r| r.attributes.contains_key("arn"))
        .expect("resource present");
    let v = res.attributes.get("arn").unwrap();
    match v {
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            let mut found_ref = false;
            for p in parts {
                if let InterpolationPart::Expr(Value::Deferred(DeferredValue::ResourceRef {
                    path,
                })) = p
                {
                    assert_eq!(path.binding(), "orgs");
                    assert_eq!(path.attribute(), "accounts");
                    assert_eq!(path.leading_field_path(), ["registry_dev".to_string()]);
                    found_ref = true;
                }
            }
            assert!(
                found_ref,
                "expected a ResourceRef expression part in the interpolation, got {parts:?}"
            );
        }
        other => panic!("expected Value::Deferred(DeferredValue::Interpolation), got {other:?}"),
    }
}

// ================================================================
// #2444: eager user-fn eval errors on sibling-file fn with static args
// ================================================================

/// Build the multi-file fixture used by the #2444 sibling-fn tests.
/// Layout: `helpers.crn` defines `fn timestamp() { "2026-05-05" }`;
/// `main.crn` carries a `provider test` block plus a resource whose
/// `created_at` attribute is the `call_text` argument.
fn sibling_user_fn_fixture(call_text: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("helpers.crn"),
        r#"
            fn timestamp() {
                "2026-05-05"
            }
        "#,
    )
    .unwrap();
    let main = format!(
        r#"
            provider test {{
                source = "x/y"
                version = "0.1"
                region = "ap-northeast-1"
            }}

            test.r.res {{
                name = "x"
                created_at = {call_text}
            }}
        "#
    );
    std::fs::write(tmp.path().join("main.crn"), main).unwrap();
    tmp
}

#[test]
fn parse_directory_resolves_sibling_user_fn_with_static_args() {
    use crate::config_loader::parse_directory;
    let tmp = sibling_user_fn_fixture("timestamp()");

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("sibling-file user-fn with static args must parse");
    let res = parsed
        .resources
        .iter()
        .find(|r| r.attributes.contains_key("created_at"))
        .expect("resource present");
    let v = res.attributes.get("created_at").unwrap();
    match v {
        Value::Concrete(ConcreteValue::String(s)) if s == "2026-05-05" => {}
        Value::Deferred(DeferredValue::FunctionCall { name, .. }) if name == "timestamp" => {}
        other => panic!(
            "expected timestamp() to resolve to a String or be kept as FunctionCall, got {other:?}"
        ),
    }
}

#[test]
fn parse_directory_folds_coalesce_after_sibling_function_resolves() {
    use crate::config_loader::parse_directory;
    let tmp = sibling_user_fn_fixture("timestamp() ?? 'fallback'");

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("sibling-file function in coalesce must parse");
    let value = parsed
        .resources
        .iter()
        .find_map(|resource| resource.attributes.get("created_at"))
        .expect("created_at exists");

    crate::assert_differ_eq!(
        value,
        &Value::Concrete(ConcreteValue::String("2026-05-05".into())),
        "a concrete function result must win over the coalesce default",
    );
}

#[test]
fn parse_directory_resolves_sibling_function_in_coalesce_default() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("helpers.crn"),
        r#"
            fn fallback() {
                "resolved"
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            let up = upstream_state { source = "../up" }
            let selected = up.optional ?? fallback()
        "#,
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("sibling function in a coalesce default should resolve");
    let selected = parsed
        .variables
        .get("selected")
        .map(|value| value.as_value());
    let Some(Value::Deferred(DeferredValue::Coalesce { default, .. })) = selected else {
        panic!("unresolved left should retain coalesce, got {selected:?}")
    };
    crate::assert_differ_eq!(
        default.as_ref(),
        &Value::Concrete(ConcreteValue::String("resolved".into())),
    );
}

#[test]
fn parse_directory_truly_undefined_fn_with_static_args_still_errors() {
    use crate::config_loader::parse_directory;
    let tmp = sibling_user_fn_fixture("no_such_fn()");

    let result = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "directory parse must error when calling a fn that exists nowhere in the directory"
    );
    let err = result.unwrap_err();
    assert!(
        err.contains("no_such_fn"),
        "error should name the unknown function `no_such_fn`, got: {err}"
    );
}

/// Issue #2444's exact reproduction: top-level `let v = X()` where
/// `fn X(...)` lives in a sibling.
#[test]
fn parse_directory_resolves_sibling_user_fn_in_top_level_let() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("helpers.crn"),
        r#"
            fn timestamp() {
                "2026-05-05"
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            let v = timestamp()
        "#,
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("top-level `let` calling a sibling user-fn must parse");
    let v = parsed
        .variables
        .get("v")
        .map(|value| value.as_value())
        .expect("variable `v` should be present");
    assert!(
        matches!(v, Value::Concrete(ConcreteValue::String(s)) if s == "2026-05-05"),
        "expected `v` to resolve to the user-fn body, got: {v:?}"
    );
}

#[test]
fn parse_directory_truly_undefined_fn_in_top_level_let_still_errors() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("helpers.crn"),
        r#"
            fn timestamp() {
                "2026-05-05"
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            let v = no_such_fn()
        "#,
    )
    .unwrap();
    let result = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "top-level `let v = no_such_fn()` must error when no `fn no_such_fn` exists in the directory"
    );
    let err = result.unwrap_err();
    assert!(
        err.contains("no_such_fn"),
        "error should name the unknown function `no_such_fn`, got: {err}"
    );
}

/// Container shapes (List/Map/Interpolation) at the top-level `let`
/// position must also resolve sibling user-fn placeholders. Round 3
/// found the narrowed walk skipped containers entirely — adding
/// `resolve_function_calls_only` recurses through them.
#[test]
fn parse_directory_resolves_sibling_user_fn_in_let_list() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("helpers.crn"), "fn ts() { \"2026\" }\n").unwrap();
    std::fs::write(tmp.path().join("main.crn"), "let xs = [ts(), \"static\"]\n").unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("List containing sibling user-fn must parse");
    let v = parsed
        .variables
        .get("xs")
        .map(|value| value.as_value())
        .expect("xs present");
    match v {
        Value::Concrete(ConcreteValue::List(items)) => {
            assert_eq!(items.len(), 2);
            assert!(
                matches!(&items[0], Value::Concrete(ConcreteValue::String(s)) if s == "2026"),
                "first item should resolve to user-fn body, got: {:?}",
                items[0]
            );
        }
        other => panic!("expected Value::Concrete(ConcreteValue::List), got {other:?}"),
    }
}

#[test]
fn parse_directory_resolves_sibling_user_fn_in_let_map() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("helpers.crn"), "fn ts() { \"2026\" }\n").unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        "let m = { created_at = ts() }\n",
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("Map containing sibling user-fn must parse");
    let v = parsed
        .variables
        .get("m")
        .map(|value| value.as_value())
        .expect("m present");
    match v {
        Value::Concrete(ConcreteValue::Map(map)) => {
            let entry = map.get("created_at").expect("created_at key");
            assert!(
                matches!(entry, Value::Concrete(ConcreteValue::String(s)) if s == "2026"),
                "map value should resolve to user-fn body, got: {entry:?}"
            );
        }
        other => panic!("expected Value::Concrete(ConcreteValue::Map), got {other:?}"),
    }
}

#[test]
fn parse_directory_resolves_sibling_user_fn_in_let_interpolation() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("helpers.crn"), "fn ts() { \"2026\" }\n").unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        "let s = \"prefix-${ts()}-suffix\"\n",
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("Interpolation containing sibling user-fn must parse");
    let v = parsed
        .variables
        .get("s")
        .map(|value| value.as_value())
        .expect("s present");
    assert!(
        matches!(v, Value::Concrete(ConcreteValue::String(s)) if s == "prefix-2026-suffix"),
        "interpolation should canonicalize to the joined string, got: {v:?}"
    );
}

#[test]
fn parse_directory_truly_undefined_fn_in_let_list_still_errors() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("helpers.crn"), "fn ts() { \"2026\" }\n").unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        "let xs = [no_such_fn(), \"static\"]\n",
    )
    .unwrap();
    let result = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "List containing a truly-undefined fn must error"
    );
    let err = result.unwrap_err();
    assert!(
        err.contains("no_such_fn"),
        "error should name the unknown fn, got: {err}"
    );
}

// carina-rs/carina#2611: closed-set string types in `arguments`.
//
// `env: 'dev' | 'prod' = 'dev'` parses as a `TypeExpr::Union` of two
// `TypeExpr::StringLiteral` atoms; a default of `'dev'` matches the
// declared type; a default of `'dpv'` (typo) is rejected at parse
// time, not at plan time.

#[test]
fn arguments_param_accepts_string_literal_type() {
    let src = r#"
arguments {
  env: 'dev' = 'dev'
}
"#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.arguments.len(), 1);
    let arg = &parsed.arguments[0];
    assert_eq!(arg.name, "env");
    assert_eq!(
        arg.static_type,
        known(TypeExpr::StringLiteral("dev".to_string()))
    );
}

#[test]
fn arguments_param_accepts_union_of_string_literals() {
    let src = r#"
arguments {
  env: 'dev' | 'prod' = 'dev'
}
"#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.arguments.len(), 1);
    let arg = &parsed.arguments[0];
    assert_eq!(
        arg.static_type,
        known(TypeExpr::Union(vec![
            TypeExpr::StringLiteral("dev".to_string()),
            TypeExpr::StringLiteral("prod".to_string()),
        ]))
    );
}

#[test]
fn arguments_param_rejects_interpolated_string_literal_type() {
    let src = r#"
arguments {
  env: "${other}"
}
"#;

    let error = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("interpolation has no meaning in a string literal type");
    assert!(
        matches!(
            error,
            ParseError::Leaf(ParseErrorLeaf::InterpolationNotAllowedInLiteralString { .. })
        ),
        "unexpected error variant: {error:?}"
    );
    assert!(
        error.to_string().contains("interpolation is not allowed"),
        "unexpected error: {error}"
    );
}

#[test]
fn arguments_param_three_way_union_round_trips_through_display() {
    let src = r#"
arguments {
  region: 'tokyo' | 'osaka' | 'oregon' = 'tokyo'
}
"#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let arg = &parsed.arguments[0];
    assert_eq!(
        expect_known(&arg.static_type).to_string(),
        "'tokyo' | 'osaka' | 'oregon'"
    );
}

#[test]
fn arguments_param_string_literal_default_in_set_is_accepted() {
    let src = r#"
arguments {
  env: 'dev' | 'prod' = 'prod'
}
"#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let arg = &parsed.arguments[0];
    crate::assert_differ_eq!(
        (arg.default.as_ref().unwrap()).as_value(),
        &Value::Concrete(ConcreteValue::String("prod".into()))
    );
}

#[test]
fn arguments_param_list_of_union_parses() {
    let src = r#"
arguments {
  envs: list('dev' | 'prod') = ['dev', 'prod']
}
"#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let arg = &parsed.arguments[0];
    let inner = match expect_known(&arg.static_type) {
        TypeExpr::List(inner) => inner.as_ref(),
        other => panic!("expected list type, got {:?}", other),
    };
    assert_eq!(
        *inner,
        TypeExpr::Union(vec![
            TypeExpr::StringLiteral("dev".to_string()),
            TypeExpr::StringLiteral("prod".to_string()),
        ])
    );
}

#[test]
fn extract_directives_reads_depends_on_list() {
    let src = r#"
        let role = aws.iam.Role {
            role_name = "r"
            assume_role_policy_document = "{}"
        }
        let key = aws.kms.Key {
            description = "k"
        }
        let bucket = aws.s3.Bucket {
            bucket_name = "x"
            directives {
                depends_on = [role, key]
            }
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let bucket = parsed
        .resources
        .iter()
        .find(|r| r.id.identity_str().expect("resolved identity") == "bucket")
        .expect("bucket binding");
    assert_eq!(
        bucket.dependencies.depends_on.diagnostic_references(),
        vec!["role".to_string(), "key".to_string()]
    );
}

#[test]
fn extract_directives_reads_ignore_changes_attribute_paths() {
    let src = r#"
        let function = awscc.lambda.Function {
            code = { image_uri = "registry.example.test/image:tag" }
            tags = { Owner = "platform" }
            directives {
                ignore_changes = [code.image_uri, tags["Owner"]]
            }
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let function = parsed
        .resources
        .iter()
        .find(|resource| resource.id.identity_str() == Some("function"))
        .expect("function binding");
    let paths = function
        .directives
        .ignore_changes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();

    assert_eq!(paths, ["code.image_uri", "tags[\"Owner\"]"]);
}

#[test]
fn extract_directives_rejects_string_literal_ignore_changes_paths() {
    let src = r#"
        let function = awscc.lambda.Function {
            code = { image_uri = "registry.example.test/image:tag" }
            directives { ignore_changes = ["code.image_uri"] }
        }
    "#;
    let error = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("ignore_changes paths must not be string literals")
    .to_string();

    assert!(
        error.contains("bare attribute path") && error.contains("code.image_uri"),
        "unexpected error: {error}"
    );
}

#[test]
fn parser_resolve_unions_directives_depends_on_into_dependency_bindings() {
    let src = r#"
        let role = aws.iam.Role {
            role_name = "r"
            assume_role_policy_document = "{}"
        }
        let bucket = aws.s3.Bucket {
            bucket_name = "b"
            directives { depends_on = [role] }
        }
    "#;
    let parsed = parse_and_resolve(src).expect("parse_and_resolve should succeed");
    let bucket = parsed
        .resources
        .iter()
        .find(|r| r.id.identity_str().expect("resolved identity") == "bucket")
        .expect("bucket binding");
    let deps = crate::deps::get_resource_dependencies(bucket);
    assert!(
        deps.contains("role"),
        "get_resource_dependencies should include 'role' from directives.depends_on; got {:?}",
        deps
    );
}

#[test]
fn extract_directives_rejects_string_literal_in_depends_on() {
    let src = r#"
        let bucket = aws.s3.Bucket {
            bucket_name = "x"
            directives { depends_on = ["role"] }
        }
    "#;
    let result = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "expected parse error for string-literal element in depends_on"
    );
    let err = format!("{}", result.unwrap_err());
    assert!(
        err.contains("binding identifier"),
        "error should mention binding identifiers, got: {}",
        err
    );
}

#[test]
fn parse_duration_literal_minutes() {
    let parsed = parse_and_resolve("let t = 75min").expect("parse should succeed");
    let v = parsed
        .variables
        .get("t")
        .map(|value| value.as_value())
        .expect("t binding present");
    match v {
        Value::Concrete(ConcreteValue::Duration(d)) => {
            assert_eq!(*d, std::time::Duration::from_secs(75 * 60))
        }
        other => panic!("expected Value::Concrete(ConcreteValue::Duration), got {other:?}"),
    }
}

#[test]
fn parse_duration_literal_all_units() {
    use std::time::Duration;
    let cases: &[(&str, Duration)] = &[
        ("30s", Duration::from_secs(30)),
        ("30sec", Duration::from_secs(30)),
        ("30second", Duration::from_secs(30)),
        ("30seconds", Duration::from_secs(30)),
        ("5m", Duration::from_secs(5 * 60)),
        ("5min", Duration::from_secs(5 * 60)),
        ("5minute", Duration::from_secs(5 * 60)),
        ("5minutes", Duration::from_secs(5 * 60)),
        ("1h", Duration::from_secs(3600)),
        ("1hr", Duration::from_secs(3600)),
        ("1hour", Duration::from_secs(3600)),
        ("1hours", Duration::from_secs(3600)),
    ];
    for (src, expected) in cases {
        let input = format!("let t = {}", src);
        let parsed =
            parse_and_resolve(&input).unwrap_or_else(|e| panic!("parse failed for {src}: {e}"));
        let v = parsed
            .variables
            .get("t")
            .map(|value| value.as_value())
            .expect("t binding present");
        match v {
            Value::Concrete(ConcreteValue::Duration(d)) => assert_eq!(d, expected, "case {src}"),
            other => panic!(
                "case {src}: expected Value::Concrete(ConcreteValue::Duration), got {other:?}"
            ),
        }
    }
}

#[test]
fn parse_bare_number_still_parses_as_int() {
    // Regression: an integer literal without a unit suffix must still
    // be Value::Concrete(ConcreteValue::Int), not interpreted as a malformed duration.
    let parsed = parse_and_resolve("let n = 30").expect("parse should succeed");
    let v = parsed
        .variables
        .get("n")
        .map(|value| value.as_value())
        .expect("n binding present");
    match v {
        Value::Concrete(ConcreteValue::Int(30)) => {}
        other => panic!("expected Value::Concrete(ConcreteValue::Int(30)), got {other:?}"),
    }
}

#[test]
fn parse_duration_inside_list_and_map() {
    // Spec §"Position in the value grammar" says Duration can appear
    // wherever any other primitive value can. Confirm the literal
    // wires through `expression` for both `list` and `map` shapes,
    // not just top-level attribute position.
    let parsed = parse_and_resolve(
        r#"
            let xs = [30s, 1min, 1h]
            let m = { a = 5min, b = 30s }
        "#,
    )
    .expect("list/map of Duration must parse");
    match parsed.variables.get("xs").map(|value| value.as_value()) {
        Some(Value::Concrete(ConcreteValue::List(items))) => {
            let secs: Vec<u64> = items
                .iter()
                .map(|v| match v {
                    Value::Concrete(ConcreteValue::Duration(d)) => d.as_secs(),
                    other => panic!("list element was not Duration: {other:?}"),
                })
                .collect();
            assert_eq!(secs, vec![30, 60, 3600]);
        }
        other => panic!("expected list of Duration, got {other:?}"),
    }
    match parsed.variables.get("m").map(|value| value.as_value()) {
        Some(Value::Concrete(ConcreteValue::Map(map))) => {
            let a = map.get("a").expect("entry `a` present");
            let b = map.get("b").expect("entry `b` present");
            assert!(matches!(a, Value::Concrete(ConcreteValue::Duration(d)) if d.as_secs() == 300));
            assert!(matches!(b, Value::Concrete(ConcreteValue::Duration(d)) if d.as_secs() == 30));
        }
        other => panic!("expected map of Duration, got {other:?}"),
    }
}

#[test]
fn parse_duration_rejects_internal_whitespace() {
    // `30 min` must NOT parse as a duration. Either the parse fails,
    // or the value is something other than `Value::Concrete(ConcreteValue::Duration)` (most
    // likely `Value::Concrete(ConcreteValue::Int(30))` followed by a parse error from `min`).
    let result = parse_and_resolve("let t = 30 min");
    if let Ok(parsed) = result
        && let Some(v) = parsed.variables.get("t").map(|value| value.as_value())
    {
        assert!(
            !matches!(v, Value::Concrete(ConcreteValue::Duration(_))),
            "`30 min` must not parse as a Duration, got {v:?}"
        );
    }
}

/// Multi-file fixture per CLAUDE.md's "Directory-scoped, never single-file"
/// rule: a Duration value declared on one `.crn` file's resource must
/// flow through the directory-scoped parse pipeline (#2817's
/// `parse_directory_files`) intact, and a sibling file must be able to
/// reference it without the seeding pass mistyping the value. Both
/// shapes — the literal carrying through to a resource attribute, and
/// the cross-file binding reference — are covered.
#[test]
fn parse_duration_in_directory_scoped_fixture() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    // main.crn carries the Duration literal on a resource attribute —
    // exercises the parser's `Rule::duration_literal` arm via the
    // `expression` production used inside resource blocks.
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            provider test {
                source = "x/y"
                version = "0.1"
            }

            test.r.cert {
                name        = "cert"
                wait_time   = 75min
                zero_time   = 0s
            }
        "#,
    )
    .unwrap();
    // sibling.crn declares its own Duration value on a separate
    // resource, proving the duration-literal arm is reachable in every
    // file the directory pipeline merges (not just the first one).
    std::fs::write(
        tmp.path().join("sibling.crn"),
        r#"
            test.r.other {
                name      = "other"
                wait_time = 5min
            }
        "#,
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("multi-file fixture with a Duration must parse");
    let cert = parsed
        .resources
        .iter()
        .find(|r| r.attributes.contains_key("zero_time"))
        .expect("cert resource (with `zero_time`) present");
    match cert.attributes.get("wait_time") {
        Some(Value::Concrete(ConcreteValue::Duration(d))) => {
            assert_eq!(*d, std::time::Duration::from_secs(4500))
        }
        other => panic!("expected Value::Concrete(ConcreteValue::Duration(4500)), got {other:?}"),
    }
    match cert.attributes.get("zero_time") {
        Some(Value::Concrete(ConcreteValue::Duration(d))) => {
            assert_eq!(*d, std::time::Duration::ZERO)
        }
        other => panic!("expected Value::Concrete(ConcreteValue::Duration(0)), got {other:?}"),
    }
    // The sibling file's resource is identifiable by lacking the
    // `zero_time` attribute that only `cert` carries.
    let other = parsed
        .resources
        .iter()
        .find(|r| r.attributes.contains_key("wait_time") && !r.attributes.contains_key("zero_time"))
        .expect("sibling-file resource present");
    match other.attributes.get("wait_time") {
        Some(Value::Concrete(ConcreteValue::Duration(d))) => {
            assert_eq!(*d, std::time::Duration::from_secs(5 * 60))
        }
        other => panic!("expected Value::Concrete(ConcreteValue::Duration(300)), got {other:?}"),
    }
}

#[test]
fn extract_directives_accepts_empty_depends_on_list() {
    // `depends_on = []` is a legal no-op — the parser must accept it
    // and produce an empty Vec, not error or panic on the empty pair.
    let src = r#"
        let bucket = aws.s3.Bucket {
            bucket_name = "x"
            directives { depends_on = [] }
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let bucket = parsed
        .resources
        .iter()
        .find(|r| r.id.identity_str().expect("resolved identity") == "bucket")
        .expect("bucket binding");
    assert!(
        bucket.dependencies.depends_on.is_empty(),
        "empty depends_on list should produce an empty Vec, got {:?}",
        bucket.dependencies.depends_on
    );
}

#[test]
fn extract_directives_depends_on_in_for_loop_resource() {
    // `for` bodies are deferred resources — confirm `directives` flows
    // through expansion so each instance has the depends_on edge.
    let src = r#"
        provider test {
            source = 'x/y'
            version = '0.1'
            region = 'ap-northeast-1'
        }
        let role = test.r.res {
            name = "role"
        }
        let orgs = upstream_state {
            source = "../organizations"
        }
        for account_id in orgs.accounts {
            test.r.res {
                name = account_id
                directives { depends_on = [role] }
            }
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let deferred = parsed
        .parsed_deferred_for_expressions()
        .first()
        .expect("for expression present");
    let DeferredForBody::Resource(template) = deferred.body() else {
        panic!("deferred fixture body must be a resource")
    };
    assert_eq!(
        template.dependencies().depends_on.diagnostic_references(),
        vec!["role".to_string()],
        "for-body resource template should carry directives.depends_on"
    );
}

#[test]
fn extract_directives_rejects_string_literal_in_anonymous_resource_depends_on() {
    // Same shape as the let-binding case above, but via an anonymous
    // resource — confirms `check_directives_depends_on_elements` runs
    // for both code paths through `parse_block_contents_with_quoted`.
    let src = r#"
        aws.s3.Bucket {
            bucket_name = "x"
            directives { depends_on = ["role"] }
        }
    "#;
    let result = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "expected parse error for string-literal element in anonymous resource"
    );
    let err = format!("{}", result.unwrap_err());
    assert!(
        err.contains("binding identifier"),
        "error should mention binding identifiers, got: {}",
        err
    );
}

#[test]
fn parse_provider_expr_named_instance_in_let_binding() {
    let input = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }

        let us = provider aws {
            region = "us-east-1"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();

    // Two entries: the default kind+instance from the top-level block,
    // plus the `let us = ...` named instance.
    assert_eq!(
        parsed.providers.len(),
        2,
        "expected default + named instance"
    );

    let default = parsed
        .providers
        .iter()
        .find(|p| p.is_default())
        .expect("default instance from top-level block");
    assert_eq!(default.name, "aws");
    assert!(default.binding.is_none());
    assert_eq!(
        default.source.as_ref().map(ToString::to_string),
        Some("github.com/carina-rs/carina-provider-aws".to_string())
    );

    let named = parsed
        .providers
        .iter()
        .find(|p| !p.is_default())
        .expect("named instance from let binding");
    assert_eq!(named.name, "aws", "named instance carries the kind");
    assert_eq!(named.binding.as_deref(), Some("us"));
    // Named instances do NOT carry source/version/revision; those are kind-level.
    assert!(named.source.is_none());
    assert!(named.version.is_none());
    assert!(named.revision.is_none());
    // Instance attributes are present.
    match named
        .attributes
        .get("region")
        .map(|value| value.as_public().unwrap().as_value())
    {
        Some(Value::Concrete(ConcreteValue::String(s))) => assert_eq!(s, "us-east-1"),
        other => panic!("expected region string attribute, got {:?}", other),
    }
}

#[test]
fn parse_provider_expr_rejects_source_on_named_instance() {
    // `source` is a kind-level attribute; declaring it on a named
    // instance is an error.
    let input = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }

        let us = provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            region = "us-east-1"
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("source on named instance must be rejected");
    let msg = format!("{err}");
    assert!(
        msg.contains("source"),
        "error must mention the offending field, got: {msg}"
    );
}

#[test]
fn parse_provider_expr_rejects_version_on_named_instance() {
    let input = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }

        let us = provider aws {
            version = "0.2.0"
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("version on named instance must be rejected");
    let msg = format!("{err}");
    assert!(
        msg.contains("version"),
        "error must mention the offending field, got: {msg}"
    );
}

#[test]
fn parse_provider_expr_rejects_revision_on_named_instance() {
    let input = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }

        let us = provider aws {
            revision = "main"
        }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("revision on named instance must be rejected");
    let msg = format!("{err}");
    assert!(
        msg.contains("revision"),
        "error must mention the offending field, got: {msg}"
    );
}

#[test]
fn parse_top_level_provider_block_is_default_without_a_binding() {
    // The existing top-level `provider <kind> { ... }` shape continues to
    // parse as the default instance because it has no binding.
    let input = r#"
        provider mock {
            source = "github.com/carina-rs/carina-provider-mock"
            version = "0.1.0"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.providers.len(), 1);
    let p = &parsed.providers[0];
    assert_eq!(p.name, "mock");
    assert!(
        p.is_default(),
        "top-level provider block is the kind's default instance"
    );
}

#[test]
fn parse_provider_expr_multiple_named_instances() {
    let input = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
            region = "ap-northeast-1"
        }

        let tokyo = provider aws {
            region = "ap-northeast-1"
        }

        let virginia = provider aws {
            region = "us-east-1"
        }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.providers.len(), 3);
    let mut bindings: Vec<Option<&str>> = parsed
        .providers
        .iter()
        .map(|p| p.binding.as_deref())
        .collect();
    bindings.sort();
    assert_eq!(bindings, vec![None, Some("tokyo"), Some("virginia")]);
}

/// Directory-scoped: a named instance in one file must be visible
/// alongside the default instance in a sibling file (mirrors the
/// `carina-rs/infra` T6c layout where `providers.crn` registers the
/// kind and a separate file declares a per-region named instance).
#[test]
fn parse_provider_expr_named_instance_visible_across_files() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("providers.crn"),
        r#"
            provider aws {
                source  = "github.com/carina-rs/carina-provider-aws"
                version = "0.1.0"
                region  = "ap-northeast-1"
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            let us = provider aws {
                region = "us-east-1"
            }
        "#,
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("multi-file directory parse must succeed");

    assert_eq!(
        parsed.providers.len(),
        2,
        "expected default + named instance across sibling files"
    );
    let has_default = parsed
        .providers
        .iter()
        .any(|p| p.name == "aws" && p.is_default());
    let has_named = parsed
        .providers
        .iter()
        .any(|p| p.name == "aws" && p.binding.as_deref() == Some("us"));
    assert!(has_default, "default instance from providers.crn missing");
    assert!(has_named, "named instance from main.crn missing");
}

#[test]
fn parse_provider_expr_empty_body() {
    let input = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }
        let us = provider aws {}
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let named = parsed
        .providers
        .iter()
        .find(|p| p.binding.as_deref() == Some("us"))
        .expect("named instance with empty body must parse");
    assert!(
        named.attributes.is_empty(),
        "empty body yields no attributes"
    );
}

#[test]
fn parse_provider_expr_rejects_duplicate_binding() {
    let input = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }
        let us = provider aws { region = "us-east-1" }
        let us = provider aws { region = "eu-west-1" }
    "#;
    let err = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("duplicate let binding for a provider instance must be rejected");
    let msg = format!("{err}");
    assert!(
        msg.to_lowercase().contains("duplicate"),
        "error should flag duplicate binding, got: {msg}"
    );
}

#[test]
fn parse_provider_expr_with_discard_pattern() {
    // `let _ = provider aws { ... }` parses successfully — the discard
    // pattern is grammar-legal and the named instance is collected, but
    // it is unreferenceable from `directives { provider = ... }` because
    // `_` is not a valid binding name to refer to. Documents the current
    // behaviour; Phase 3 will surface the unused-instance warning.
    let input = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }
        let _ = provider aws { region = "us-east-1" }
    "#;
    let parsed = parse(
        input,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(parsed.providers.len(), 2);
}

#[test]
fn provider_config_named_instance_serde_round_trip() {
    use crate::parser::ast::ProviderConfig;
    let original: ProviderConfig<ParserPlaceholder, RelativeBindingName> = ProviderConfig {
        name: "aws".to_string(),
        attributes: {
            let mut m = IndexMap::new();
            m.insert(
                "region".to_string(),
                Value::Concrete(ConcreteValue::String("us-east-1".into())),
            );
            (m).try_into().unwrap()
        },
        default_tags: Default::default(),
        source: None,
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: Some("us".to_string()),
    };
    let json = serde_json::to_string(&original).expect("serialize");
    assert!(
        !json.contains("\"is_default\""),
        "the legacy duplicate field must not be serialized, got: {json}"
    );
    let decoded: ProviderConfig<ParserPlaceholder, RelativeBindingName> =
        serde_json::from_str(&json).expect("deserialize");
    assert_eq!(decoded.name, "aws");
    assert_eq!(decoded.binding.as_deref(), Some("us"));
    assert!(!decoded.is_default());
}

#[test]
fn provider_config_deserializes_legacy_plan_instance_shapes() {
    use crate::parser::ast::ProviderConfig;

    let named: ProviderConfig = serde_json::from_str(
        r#"{
            "name": "aws",
            "attributes": {},
            "binding": "east",
            "is_default": false
        }"#,
    )
    .expect("deserialize named provider from an existing plan");
    assert_eq!(named.binding.as_deref(), Some("east"));
    assert!(!named.is_default());

    let default: ProviderConfig = serde_json::from_str(
        r#"{
            "name": "aws",
            "attributes": {}
        }"#,
    )
    .expect("deserialize default provider from an existing plan");
    assert!(default.binding.is_none());
    assert!(default.is_default());
}

#[test]
fn provider_config_default_instance_serde_round_trip() {
    use crate::parser::ast::ProviderConfig;
    let original: ProviderConfig<ParserPlaceholder, RelativeBindingName> = ProviderConfig {
        name: "aws".to_string(),
        attributes: Default::default(),
        default_tags: Default::default(),
        source: Some("github.com/x/y".parse().unwrap()),
        version: None,
        revision: None,
        unresolved_attributes: Default::default(),
        binding: None,
    };
    let json = serde_json::to_string(&original).expect("serialize");
    // Defaults skipped from the JSON to keep state files small.
    assert!(
        !json.contains("\"binding\""),
        "binding: None should be skipped, got: {json}"
    );
    assert!(
        !json.contains("\"is_default\""),
        "the legacy duplicate field must not be serialized, got: {json}"
    );
    // Deserialising omitted fields must still produce the default-instance shape.
    let decoded: ProviderConfig<ParserPlaceholder, RelativeBindingName> =
        serde_json::from_str(&json).expect("deserialize");
    assert!(decoded.binding.is_none());
    assert!(decoded.is_default());
}

#[test]
fn extract_directives_reads_provider_binding() {
    let src = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
            region = "ap-northeast-1"
        }
        let us = provider aws {
            region = "us-east-1"
        }
        let bucket = aws.s3.Bucket {
            bucket_name = "x"
            directives {
                provider = us
            }
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let bucket = parsed
        .resources
        .iter()
        .find(|r| r.id.identity_str().expect("resolved identity") == "bucket")
        .expect("bucket binding");
    assert_eq!(
        bucket.directives.provider_instance.as_deref(),
        Some("us"),
        "directives.provider = us must land on Directives.provider_instance"
    );
}

#[test]
fn extract_directives_provider_default_is_none() {
    // Resources that omit `directives { provider = ... }` keep
    // `provider_instance = None`. Phase 3b's resolver maps `None` to
    // the kind's default instance.
    let src = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
            region = "ap-northeast-1"
        }
        let bucket = aws.s3.Bucket {
            bucket_name = "x"
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let bucket = parsed
        .resources
        .iter()
        .find(|r| r.id.identity_str().expect("resolved identity") == "bucket")
        .expect("bucket binding");
    assert!(bucket.directives.provider_instance.is_none());
}

#[test]
fn extract_directives_rejects_string_literal_in_provider() {
    let src = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }
        let bucket = aws.s3.Bucket {
            bucket_name = "x"
            directives { provider = "us" }
        }
    "#;
    let result = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    assert!(
        result.is_err(),
        "directives.provider must reject string-literal values"
    );
    let err = format!("{}", result.unwrap_err());
    assert!(
        err.contains("binding identifier"),
        "error should mention binding identifiers, got: {err}"
    );
}

#[test]
fn extract_directives_provider_visible_across_files() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("providers.crn"),
        r#"
            provider aws {
                source  = "github.com/carina-rs/carina-provider-aws"
                version = "0.1.0"
                region  = "ap-northeast-1"
            }

            let us = provider aws {
                region = "us-east-1"
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            let cert = aws.acm.Certificate {
                domain_name = "registry.carina-rs.dev"
                directives {
                    provider = us
                }
            }
        "#,
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("multi-file directory parse must succeed");
    let cert = parsed
        .resources
        .iter()
        .find(|r| r.id.identity_str().expect("resolved identity") == "cert")
        .expect("cert binding");
    assert_eq!(
        cert.directives.provider_instance.as_deref(),
        Some("us"),
        "directives.provider declared via sibling-file binding must resolve to the binding name"
    );
}

#[test]
fn extract_directives_reads_provider_in_anonymous_resource() {
    // Same code path as the depends_on counterpart
    // (`extract_directives_rejects_string_literal_in_anonymous_resource_depends_on`):
    // anonymous resources flow through `parse_block_contents_with_quoted`,
    // so the directives parser must surface `provider_instance` from
    // anonymous resources too — not just `let`-bound ones.
    let src = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }
        let us = provider aws { region = "us-east-1" }
        aws.s3.Bucket {
            bucket_name = "x"
            directives { provider = us }
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let bucket = parsed
        .resources
        .iter()
        .find(|r| r.id.provider == "aws" && r.id.resource_type == "s3.Bucket")
        .expect("anonymous bucket present");
    assert_eq!(
        bucket.directives.provider_instance.as_deref(),
        Some("us"),
        "anonymous-resource directives.provider must populate provider_instance"
    );
}

#[test]
fn check_provider_instance_routing_accepts_named_instance()
-> Result<(), crate::parser::AnalysisTreeError> {
    let src = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
            region = "ap-northeast-1"
        }
        let us = provider aws { region = "us-east-1" }
        aws.s3.Bucket {
            bucket_name = "x"
            directives { provider = us }
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let errs =
        crate::parser::check_provider_instance_routing(&AnalysisTree::try_from_file(&parsed)?);
    assert!(
        errs.is_empty(),
        "valid named-instance routing must not produce errors, got: {errs:?}"
    );
    Ok(())
}

#[test]
fn check_provider_instance_routing_accepts_default_when_none()
-> Result<(), crate::parser::AnalysisTreeError> {
    let src = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
            region = "ap-northeast-1"
        }
        aws.s3.Bucket {
            bucket_name = "x"
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let errs =
        crate::parser::check_provider_instance_routing(&AnalysisTree::try_from_file(&parsed)?);
    assert!(
        errs.is_empty(),
        "default-instance routing must not produce errors, got: {errs:?}"
    );
    Ok(())
}

#[test]
fn check_provider_instance_routing_rejects_unknown_binding()
-> Result<(), crate::parser::AnalysisTreeError> {
    let src = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }
        aws.s3.Bucket {
            bucket_name = "x"
            directives { provider = nope }
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let errs =
        crate::parser::check_provider_instance_routing(&AnalysisTree::try_from_file(&parsed)?);
    assert_eq!(
        errs.len(),
        1,
        "unknown binding must produce one error, got: {errs:?}"
    );
    let msg = format!("{}", errs[0]);
    assert!(
        msg.contains("nope") && msg.contains("provider instance"),
        "error should name the unknown binding, got: {msg}"
    );
    Ok(())
}

#[test]
fn check_provider_instance_routing_rejects_kind_mismatch()
-> Result<(), crate::parser::AnalysisTreeError> {
    let src = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
        }
        provider awscc {
            source = "github.com/carina-rs/carina-provider-awscc"
            version = "0.1.0"
        }
        let us = provider awscc { region = "us-east-1" }
        aws.s3.Bucket {
            bucket_name = "x"
            directives { provider = us }
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let errs =
        crate::parser::check_provider_instance_routing(&AnalysisTree::try_from_file(&parsed)?);
    assert_eq!(
        errs.len(),
        1,
        "kind mismatch must produce one error, got: {errs:?}"
    );
    let msg = format!("{}", errs[0]);
    assert!(
        msg.contains("us") && msg.contains("awscc") && msg.contains("aws"),
        "error should name the binding and both kinds, got: {msg}"
    );
    Ok(())
}

#[test]
fn check_provider_instance_routing_rejects_missing_default_instance()
-> Result<(), crate::parser::AnalysisTreeError> {
    // No top-level `provider aws { ... }` block — only a named
    // instance is declared. A resource that omits the directive
    // resolves to "the kind's default", which does not exist here,
    // so the resolver must point the user at either declaring a
    // top-level block or setting `directives { provider = ... }`.
    let src = r#"
        let tokyo = provider aws { region = "ap-northeast-1" }
        aws.s3.Bucket {
            bucket_name = "x"
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let errs =
        crate::parser::check_provider_instance_routing(&AnalysisTree::try_from_file(&parsed)?);
    assert_eq!(
        errs.len(),
        1,
        "missing default instance must produce one error, got: {errs:?}"
    );
    let msg = format!("{}", errs[0]);
    assert!(
        msg.contains("aws") && msg.contains("default"),
        "error should mention the kind and default-instance absence, got: {msg}"
    );
    Ok(())
}

#[test]
fn check_provider_instance_routing_multi_file_named_instance()
-> Result<(), crate::parser::AnalysisTreeError> {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("providers.crn"),
        r#"
            provider aws {
                source  = "github.com/carina-rs/carina-provider-aws"
                version = "0.1.0"
                region  = "ap-northeast-1"
            }
            let us = provider aws { region = "us-east-1" }
        "#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("main.crn"),
        r#"
            aws.acm.Certificate {
                domain_name = "registry.carina-rs.dev"
                directives { provider = us }
            }
        "#,
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("multi-file directory parse must succeed");
    let errs =
        crate::parser::check_provider_instance_routing(&AnalysisTree::try_from_file(&parsed)?);
    assert!(
        errs.is_empty(),
        "cross-file named-instance routing must validate cleanly, got: {errs:?}"
    );
    Ok(())
}

#[test]
fn parser_rejects_non_provider_handle_in_provider_directive() {
    // `provider = role` where `role` is a *resource* binding (not a
    // provider instance) is a typed parser error at the directive site.
    let src = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
            region = "ap-northeast-1"
        }
        let role = aws.iam.Role {
            role_name = "r"
            assume_role_policy_document = "{}"
        }
        aws.s3.Bucket {
            bucket_name = "x"
            directives { provider = role }
        }
    "#;
    let error = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a resource handle cannot route a provider directive");
    let msg = error.to_string();
    assert!(
        msg.contains("'role' is a resource, not a provider instance") && msg.contains("line 13"),
        "error should clarify that `role` is not a provider instance, got: {msg}"
    );
}

/// carina#3021 — multi-file shape with **namespaced enum identifiers**
/// (`aws.Region.us_east_1`) for `region`. This is the form real
/// configs use. Namespaced identifiers land in `EnumIdentifier`; provider
/// config preparation must resolve that typed value through the loaded schema
/// before validation, initialization, or region extraction. This test pins the
/// parser side of that boundary.
#[test]
fn parse_directory_named_instance_region_is_enum_identifier_namespaced() {
    use crate::config_loader::parse_directory;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("providers.crn"),
        r#"
            provider aws {
                source  = "github.com/carina-rs/carina-provider-aws"
                version = "0.1.0"
                region  = aws.Region.ap_northeast_1
            }
            let us = provider aws { region = aws.Region.us_east_1 }
        "#,
    )
    .unwrap();
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("multi-file directory parse must succeed");

    let us = parsed
        .providers
        .iter()
        .find(|p| p.binding.as_deref() == Some("us"))
        .expect("`us` named instance must exist in parsed.providers");
    // The parser stamps namespaced region literals as `EnumIdentifier` so the
    // host can resolve them with the provider config schema. It must not erase
    // that provenance into a string for downstream shape guessing.
    let region_text = match us
        .attributes
        .get("region")
        .map(|value| value.as_public().unwrap().as_value())
    {
        Some(Value::Concrete(ConcreteValue::EnumIdentifier(s))) => Some(s.as_str()),
        Some(Value::Concrete(ConcreteValue::String(s))) => Some(s.expose_plaintext()),
        _ => None,
    };
    assert_eq!(
        region_text,
        Some("aws.Region.us_east_1"),
        "named instance must carry its own region in either EnumIdentifier \
         or String form (got {:?}). carina#3021.",
        us.attributes
            .get("region")
            .map(|value| value.as_public().unwrap().as_value())
    );

    // The kind default uses the same typed parser representation.
    let default = parsed
        .providers
        .iter()
        .find(|p| p.is_default() && p.name == "aws")
        .expect("default instance must exist");
    let default_region_text = match default
        .attributes
        .get("region")
        .map(|value| value.as_public().unwrap().as_value())
    {
        Some(Value::Concrete(ConcreteValue::EnumIdentifier(s))) => Some(s.as_str()),
        Some(Value::Concrete(ConcreteValue::String(s))) => Some(s.expose_plaintext()),
        _ => None,
    };
    assert_eq!(
        default_region_text,
        Some("aws.Region.ap_northeast_1"),
        "kind default must also retain EnumIdentifier provenance for host schema resolution"
    );
}

#[test]
fn parser_propagates_directives_provider_instance_to_resource_id() {
    let src = r#"
        provider aws {
            source = "github.com/carina-rs/carina-provider-aws"
            version = "0.1.0"
            region = "ap-northeast-1"
        }
        let us = provider aws { region = "us-east-1" }
        let cert = aws.acm.Certificate {
            domain_name = "registry.carina-rs.dev"
            directives { provider = us }
        }
        aws.s3.Bucket {
            bucket_name = "x"
            directives { provider = us }
        }
        aws.s3.Bucket {
            bucket_name = "default-region"
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let cert = parsed
        .resources
        .iter()
        .find(|r| r.id.identity_str().expect("resolved identity") == "cert")
        .expect("cert binding");
    assert_eq!(
        cert.id.provider_instance.as_deref(),
        Some("us"),
        "let-bound resource must propagate `directives.provider` to ResourceId.provider_instance"
    );
    let anon_x = parsed
        .resources
        .iter()
        .find(|r| {
            matches!(
                r.attributes.get("bucket_name"),
                Some(Value::Concrete(ConcreteValue::String(s))) if s == "x"
            )
        })
        .expect("anonymous bucket with provider directive");
    assert_eq!(
        anon_x.id.provider_instance.as_deref(),
        Some("us"),
        "anonymous resource must propagate `directives.provider` to ResourceId.provider_instance"
    );
    let anon_default = parsed
        .resources
        .iter()
        .find(|r| {
            matches!(
                r.attributes.get("bucket_name"),
                Some(Value::Concrete(ConcreteValue::String(s))) if s == "default-region"
            )
        })
        .expect("anonymous bucket without directive");
    assert!(
        anon_default.id.provider_instance.is_none(),
        "resource without directive must keep ResourceId.provider_instance = None"
    );
}

#[test]
fn resource_id_provider_instance_round_trips_serde() {
    use crate::resource::ResourceId;
    let id = ResourceId::with_provider_identity("aws", "s3.Bucket", "x", Some("us".to_string()));
    let json = serde_json::to_string(&id).unwrap();
    assert!(
        json.contains("\"provider_instance\":\"us\""),
        "Some(binding) must serialize, got: {json}"
    );
    let back: ResourceId = serde_json::from_str(&json).unwrap();
    assert_eq!(back.provider_instance.as_deref(), Some("us"));
}

#[test]
fn resource_id_provider_instance_default_skipped_in_serde() {
    use crate::resource::ResourceId;
    let id = ResourceId::with_provider_identity("aws", "s3.Bucket", "x", None);
    let json = serde_json::to_string(&id).unwrap();
    assert!(
        !json.contains("provider_instance"),
        "None must be skipped to keep legacy state files clean, got: {json}"
    );
    // Deserialise legacy ResourceId JSON (no provider_instance field).
    let legacy = r#"{"provider":"aws","resource_type":"s3.Bucket","name":"x"}"#;
    let id: ResourceId = serde_json::from_str(legacy).unwrap();
    assert!(id.provider_instance.is_none());
}

#[test]
fn resource_id_provider_instance_makes_distinct_ids() {
    // Same kind/type/name but different instances must compare unequal
    // so HashMap<ResourceId, _> treats them as separate resources.
    use crate::resource::ResourceId;
    let tokyo = ResourceId::with_provider_identity("aws", "s3.Bucket", "x", None);
    let us = ResourceId::with_provider_identity("aws", "s3.Bucket", "x", Some("us".to_string()));
    assert_ne!(tokyo, us, "instances differ → ResourceId differs");
    use std::collections::HashMap;
    let mut map: HashMap<ResourceId, ()> = HashMap::new();
    map.insert(tokyo.clone(), ());
    map.insert(us.clone(), ());
    assert_eq!(map.len(), 2);
}

/// carina#3025: `<binding>.<field>[<idx>].<field>` must parse and reach
/// the AST. Prior to the fix, the grammar's `subscripted_id` rule
/// accepted only trailing `[idx]+` after the namespaced head and
/// refused any `.field` continuation; the parser produced a syntax
/// error at the first `.` after `[<idx>]`. The bug affects every
/// list-of-structs read pattern (e.g. ACM cert
/// `domain_validation_options[0].resource_record_name`) where the
/// user has to fall back to a `for` loop over a length-1 list.
#[test]
fn parse_chained_index_then_field_access() {
    let src = r#"
        let cert = aws.acm.Certificate {
            domain_name = "x"
        }
        aws.route53.RecordSet {
            name = cert.domain_validation_options[0].resource_record_name
        }
    "#;
    let parsed = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("`<binding>.<field>[<idx>].<field>` must parse — carina#3025");

    // The resource exists and its `name` attribute carries the
    // expected ordered segment chain.
    let rs = parsed
        .resources
        .iter()
        .find(|r| r.id.resource_type == "route53.RecordSet")
        .expect("RecordSet must be in parsed.resources");
    let name_value = rs.get_attr("name").expect("RecordSet.name");
    match name_value {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            use crate::resource::{PathSegment, Subscript};
            assert_eq!(path.binding(), "cert");
            assert_eq!(path.attribute(), "domain_validation_options");
            assert_eq!(
                path.segments(),
                &[
                    PathSegment::Subscript {
                        index: Subscript::Int { index: 0 }
                    },
                    PathSegment::Field {
                        name: "resource_record_name".to_string()
                    },
                ]
            );
        }
        other => panic!("expected ResourceRef, got: {other:?}"),
    }
}

#[test]
fn parse_multi_step_index_then_field_chain() {
    // `a.b[0].c[1].d` — out-of-scope per the spec but the segment
    // representation already supports it. Lock the shape down so future
    // grammar tweaks don't silently drop a leg.
    let src = r#"
        let orgs = upstream_state { source = "../organizations" }

        awscc.ec2.Subnet {
            name = "test"
            cidr_block = orgs.accounts[0].subnets[1].id
        }
    "#;
    let result = parse(
        src,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let subnet = result.resources.last().expect("subnet");
    let value = subnet.get_attr("cidr_block").expect("cidr_block");
    match value {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            use crate::resource::{PathSegment, Subscript};
            assert_eq!(path.binding(), "orgs");
            assert_eq!(path.attribute(), "accounts");
            assert_eq!(
                path.segments(),
                &[
                    PathSegment::Subscript {
                        index: Subscript::Int { index: 0 }
                    },
                    PathSegment::Field {
                        name: "subnets".to_string()
                    },
                    PathSegment::Subscript {
                        index: Subscript::Int { index: 1 }
                    },
                    PathSegment::Field {
                        name: "id".to_string()
                    },
                ]
            );
        }
        other => panic!("expected ResourceRef, got: {other:?}"),
    }
}

#[test]
fn access_path_serde_round_trips_mixed_segments() {
    // State files persist `AccessPath` as JSON. A path with mixed
    // segments (the chained-access shape) must round-trip structurally
    // so reloaded state preserves source-order semantics.
    use crate::resource::{AuthoredAccessPath, PathSegment, Subscript};
    let original = AuthoredAccessPath::with_segments(
        "cert",
        "domain_validation_options",
        vec![
            PathSegment::Subscript {
                index: Subscript::Int { index: 0 },
            },
            PathSegment::Field {
                name: "resource_record_name".to_string(),
            },
            PathSegment::Subscript {
                index: Subscript::Str {
                    key: "primary".into(),
                },
            },
        ],
    );
    let json = serde_json::to_string(&original).unwrap();
    let reloaded: AuthoredAccessPath = serde_json::from_str(&json).unwrap();
    assert_eq!(original, reloaded);
}

// =====================================================================
// carina#3885: postfix access applies to values, not only references.
// =====================================================================

#[test]
fn postfix_index_on_deferred_function_call_parses_as_access() {
    let parsed = parse(
        r#"
            let role = aws.iam.Role {
                role_name = "demo"
            }
            let selected = split("/", role.arn)[1]
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a function result must accept postfix indexing");

    match parsed
        .variables
        .get("selected")
        .map(|value| value.as_value())
    {
        Some(Value::Deferred(DeferredValue::Access(access))) => {
            assert_eq!(
                access.step(),
                &crate::resource::PathSegment::Subscript {
                    index: crate::resource::Subscript::Int { index: 1 },
                }
            );
            match access.base() {
                Value::Deferred(DeferredValue::FunctionCall { name, args, .. }) => {
                    assert_eq!(name, "split");
                    assert_eq!(args.len(), 2);
                    assert!(matches!(
                        args[1].walker_value(),
                        Value::Deferred(DeferredValue::ResourceRef { path })
                            if path.binding() == "role" && path.attribute() == "arn"
                    ));
                }
                other => panic!("expected split FunctionCall base, got {other:?}"),
            }
        }
        other => panic!("expected postfix Access, got {other:?}"),
    }
}

#[test]
fn postfix_index_on_static_function_result_evaluates_during_parse_resolution() {
    let parsed = parse_and_resolve(r#"let selected = split(":", "a:b:c")[1]"#)
        .expect("static split result must be indexed eagerly");

    crate::assert_differ_eq!(
        parsed
            .variables
            .get("selected")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("b".into())))
    );
}

#[test]
fn postfix_index_on_known_list_reports_out_of_range_during_parse() {
    let error = parse(
        r#"let selected = ["a", "b"][5]"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("known out-of-range list access must fail during parsing");

    assert!(
        error
            .to_string()
            .contains("index 5 out of range for list of length 2"),
        "unexpected error: {error}"
    );
}

#[test]
fn postfix_index_parses_on_parenthesized_pipe_results() {
    let parsed = parse(
        r#"
            let queue = aws.sqs.Queue {
                queue_name = "demo"
            }
            let x = queue.arn
            let from_pipe = (x |> split(":"))[1]
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("postfix access must parse after parenthesized pipes");
    assert!(matches!(
        parsed.variables.get("from_pipe").map(|value| value.as_value()),
        Some(Value::Deferred(DeferredValue::Access(access)))
            if matches!(access.step(), crate::resource::PathSegment::Subscript {
                index: crate::resource::Subscript::Int { index: 1 },
            }) && matches!(access.base(), Value::Deferred(DeferredValue::FunctionCall { name, .. }) if name == "split")
    ));
}

#[test]
fn postfix_index_on_let_bound_deferred_value_does_not_become_binding_name() {
    let parsed = parse(
        r#"
            let queue = aws.sqs.Queue {
                queue_name = "demo"
            }
            let parts = split(":", queue.arn)
            let selected = parts[5]
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("let-bound computed values must accept postfix indexing");

    assert!(matches!(
        parsed.variables.get("selected").map(|value| value.as_value()),
        Some(Value::Deferred(DeferredValue::Access(access)))
            if matches!(access.step(), crate::resource::PathSegment::Subscript {
                index: crate::resource::Subscript::Int { index: 5 },
            }) && matches!(access.base(), Value::Deferred(DeferredValue::FunctionCall { name, .. }) if name == "split")
    ));
    assert!(
        check_identifier_scope(&parsed).is_empty(),
        "parts[5] must not be diagnosed as an unknown binding"
    );
}

#[test]
fn postfix_index_on_let_bound_known_list_evaluates_immediately() {
    let parsed = parse(
        r#"
            let values = ["a", "b"]
            let selected = values[1]
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("known let-bound lists must be indexed eagerly");

    crate::assert_differ_eq!(
        parsed
            .variables
            .get("selected")
            .map(|value| value.as_value()),
        Some(&Value::Concrete(ConcreteValue::String("b".into())))
    );
}

#[test]
fn postfix_index_on_sibling_let_bound_computed_value_is_directory_scoped() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        r#"
            let queue = aws.sqs.Queue {
                queue_name = "demo"
            }
            let parts = split(":", queue.arn)
        "#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("exports.crn"),
        r#"
            exports {
                account_id: String = parts[5]
            }
        "#,
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("sibling let-bound computed value must be visible to postfix access");
    let value = parsed
        .export_params
        .iter()
        .find(|export| export.name == "account_id")
        .and_then(|export| export.value.as_ref())
        .and_then(BoundaryExpression::value)
        .expect("account_id export value");

    assert!(matches!(
        value,
        Value::Deferred(DeferredValue::Access(access))
            if matches!(access.step(), crate::resource::PathSegment::Subscript {
                index: crate::resource::Subscript::Int { index: 5 },
            }) && matches!(access.base(), Value::Deferred(DeferredValue::FunctionCall { name, .. }) if name == "split")
    ));
    assert!(
        check_identifier_scope(&parsed).is_empty(),
        "sibling parts[5] must not be diagnosed as an unknown binding"
    );
}

#[test]
fn postfix_grammar_keeps_for_expanded_resource_address_shape() {
    let parsed = parse(
        r#"
            let subnets = for (_, az) in ["ap-northeast-1a"] {
                awscc.ec2.Subnet {
                    availability_zone = az
                }
            }
            awscc.ec2.RouteTable {
                subnet_id = subnets[0].id
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("for-expanded resource addresses must retain legacy parsing");
    let value = parsed
        .resources
        .last()
        .and_then(|resource| resource.get_attr("subnet_id"))
        .expect("route table subnet_id");

    assert!(matches!(
        value,
        Value::Deferred(DeferredValue::ResourceRef { path })
            if path.binding() == "subnets[0]" && path.attribute() == "id"
    ));
}

fn assert_resource_reference_shape<P: crate::resource::PlaceholderKind>(
    value: &GenericValue<P, RelativeBindingName>,
    binding: &str,
    attribute: &str,
) {
    assert!(
        matches!(
            value,
            GenericValue::Deferred(GenericDeferredValue::ResourceRef { path })
                if path.binding() == binding && path.attribute() == attribute
        ),
        "expected ResourceRef({binding}.{attribute}), got {value:?}"
    );
}

fn resource_attribute(parsed: &ParsedFile, resource_type: &str, name: &str) -> Value {
    parsed
        .iter_all_resources()
        .find(|resource| resource.id().resource_type == resource_type)
        .unwrap_or_else(|| panic!("fixture must contain resource type {resource_type:?}"))
        .attributes()
        .get(name)
        .unwrap_or_else(|| panic!("resource {resource_type:?} must contain attribute {name:?}"))
        .clone()
}

#[test]
fn postfix_access_preserves_deferred_for_binding_as_resource_address() {
    let parsed = parse(
        r#"
            let orgs = upstream_state { source = "../organizations" }
            let roles = for (_, account) in orgs.accounts {
                mock.test.Thing { name = account.name }
            }
            mock.test.Consumer { name = roles[0].name }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a deferred structural for binding must remain a reference path");

    let value = resource_attribute(&parsed, "test.Consumer", "name");
    assert_resource_reference_shape(&value, "roles[0]", "name");
}

#[test]
fn postfix_access_preserves_statically_empty_for_binding_as_resource_address() {
    let parsed = parse(
        r#"
            let roles = for (_, account) in [] {
                mock.test.Thing { name = "unused" }
            }
            mock.test.Consumer { name = roles[0].name }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("an empty structural for binding must remain a reference path");

    let value = resource_attribute(&parsed, "test.Consumer", "name");
    assert_resource_reference_shape(&value, "roles[0]", "name");
}

#[test]
fn postfix_access_preserves_deferred_map_for_binding_as_resource_address() {
    let parsed = parse(
        r#"
            let orgs = upstream_state { source = "../organizations" }
            let roles = for key, account in orgs.accounts {
                mock.test.Thing { name = account.name }
            }
            mock.test.Consumer {
                direct  = roles["k"].name
                grouped = (roles)["k"].name
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a deferred map-for binding must remain a reference path");

    let direct = resource_attribute(&parsed, "test.Consumer", "direct");
    let grouped = resource_attribute(&parsed, "test.Consumer", "grouped");
    crate::assert_differ_eq!(grouped, direct);
    assert_resource_reference_shape(&direct, "roles.k", "name");
}

#[test]
fn postfix_access_preserves_module_call_binding_field_access() {
    let parsed = parse(
        r#"
            let child_module = use { source = "./child" }
            let child = child_module {}
            mock.test.Consumer {
                direct  = child.output
                grouped = (child).output
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("module-call output access must remain a reference path");

    let direct = resource_attribute(&parsed, "test.Consumer", "direct");
    let grouped = resource_attribute(&parsed, "test.Consumer", "grouped");
    crate::assert_differ_eq!(grouped, direct);
    assert_resource_reference_shape(&direct, "child", "output");
}

#[test]
fn postfix_access_preserves_indexed_resource_binding_address() {
    let parsed = parse(
        r#"
            let res = mock.test.Thing { name = "source" }
            mock.test.Consumer {
                direct  = res[0].name
                grouped = (res)[0].name
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("indexed resource addresses must remain reference paths");

    let direct = resource_attribute(&parsed, "test.Consumer", "direct");
    let grouped = resource_attribute(&parsed, "test.Consumer", "grouped");
    crate::assert_differ_eq!(grouped, direct);
    assert_resource_reference_shape(&direct, "res[0]", "name");
}

fn assert_bare_handle_error(source: &str, binding: &str, kind: &str) {
    let error = parse(
        source,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a bare structural handle must not lower into Value");
    let message = error.to_string();
    assert!(
        message.contains(&format!("'{binding}' is {kind}, not a value")),
        "unexpected error: {message}",
    );
    assert!(
        message.contains("at line "),
        "missing source line: {message}"
    );
    assert!(
        !message.contains("${"),
        "the removed string sentinel leaked into the diagnostic: {message}",
    );
}

#[test]
fn resolved_bare_value_stays_clean_and_records_parser_side_provenance() {
    let parsed = parse(
        r#"let authored_name = "runtime-value"
mock.test.Consumer { name = authored_name }"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a normal let binding resolves exactly as main evaluation does");
    let consumer = parsed
        .resources
        .iter()
        .find(|resource| resource.id.resource_type == "test.Consumer")
        .expect("consumer");
    crate::assert_differ_eq!(
        consumer.get_attr("name"),
        Some(&Value::Concrete(ConcreteValue::String(
            "runtime-value".into()
        ))),
        "authored-name provenance must not enter Value",
    );

    let uses = parsed.bare_binding_uses().uses().collect::<Vec<_>>();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].name, "authored_name");
    assert_eq!(uses[0].path.root_name(), "name");
    assert!(matches!(
        uses[0].binding,
        BareBindingKind::Value {
            declaration: crate::schema::BindingKind::Let
        }
    ));
    assert!(parsed.bare_binding_uses().pending_slots().next().is_none());
}

#[test]
fn repeated_bare_binding_records_share_the_bound_value_payload() {
    let parsed = parse(
        r#"let payload = { nested = ["one", "two", "three"] }
mock.test.Consumer {
  first = payload
  second = payload
}"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("record repeated value binding uses");
    let sources = parsed
        .bare_binding_uses()
        .records()
        .iter()
        .filter_map(|record| match &record.source {
            BareBindingSource::Value { value, .. } if record.authored.name == "payload" => {
                Some(value)
            }
            BareBindingSource::Value { .. } | BareBindingSource::Structural(_) => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(sources.len(), 2);
    assert!(
        std::sync::Arc::ptr_eq(sources[0], sources[1]),
        "each use should clone only the shared pointer, not the Value tree",
    );
}

#[test]
fn lexical_child_scope_ids_are_unique_across_sibling_files() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("first.crn"),
        r#"let first = mock.test.Consumer {
  let local_name = "first"
  name = local_name
}
"#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("second.crn"),
        r#"let second = mock.test.Consumer {
  let local_name = "second"
  name = local_name
}
"#,
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("parse sibling lexical scopes");
    let uses = parsed
        .bare_binding_uses()
        .uses()
        .filter(|use_site| use_site.name == "local_name")
        .collect::<Vec<_>>();
    assert_eq!(uses.len(), 2);
    assert_eq!(uses[0].scope.directory(), uses[1].scope.directory());
    assert_ne!(
        uses[0].scope, uses[1].scope,
        "child scopes in different source files must have distinct identities",
    );
}

fn assert_bare_handle_is_pending_for_typed_resource_value(source: &str, binding: &str) {
    let parsed = parse(
        source,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("typed resource values retain parser-side handle provenance");
    let consumer = parsed
        .resources
        .iter()
        .find(|resource| resource.id.resource_type == "test.Consumer")
        .expect("consumer resource");
    assert!(
        consumer.get_attr("name").is_none(),
        "a structural leaf must not manufacture a runtime Value: {:?}",
        consumer.attributes,
    );

    let use_site = parsed
        .bare_binding_uses()
        .uses()
        .find(|use_site| use_site.name == binding)
        .expect("recorded structural use");
    assert!(matches!(
        use_site.binding,
        BareBindingKind::Structural { .. }
    ));
    assert_eq!(use_site.path.root_name(), "name");
    assert!(matches!(
        &use_site.owner,
        BindingUseOwner::Resource(address) if address.resource_id() == &consumer.id
    ));
    assert!(
        parsed
            .bare_binding_uses()
            .pending_slots()
            .any(|slot| slot.owner == use_site.owner && slot.path.root_name() == "name"),
        "the omitted attribute must retain a typed pending slot",
    );
}

#[test]
fn bare_resource_handle_is_rejected_in_runtime_value_positions() {
    for source in [
        r#"let vpc = mock.test.Thing { name = "source" }
let values = [vpc, "ok"]"#,
        r#"let vpc = mock.test.Thing { name = "source" }
let values = { primary = vpc }"#,
        r#"let vpc = mock.test.Thing { name = "source" }
let rendered = "prefix-${vpc}""#,
        r#"let vpc = mock.test.Thing { name = "source" }
mock.test.Consumer { name = "prefix-${vpc}" }"#,
        r#"let vpc = mock.test.Thing { name = "source" }
mock.test.Consumer { name = upper(vpc) }"#,
    ] {
        assert_bare_handle_error(source, "vpc", "a resource");
    }
}

#[test]
fn boundary_blocks_preserve_bare_resource_handles_for_typed_validation() {
    let parsed = parse(
        r#"let vpc = mock.test.Thing { name = "source" }
attributes { output = vpc }
exports { exported = vpc }"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("boundary blocks retain structural handles until validation");

    assert_eq!(
        parsed.attribute_params[0]
            .value
            .as_ref()
            .and_then(crate::parser::BoundaryExpression::handle)
            .map(|handle| handle.diagnostic_name()),
        Some("vpc"),
    );
    assert_eq!(
        parsed.export_params[0]
            .value
            .as_ref()
            .and_then(crate::parser::BoundaryExpression::handle)
            .map(|handle| handle.diagnostic_name()),
        Some("vpc"),
    );
}

#[test]
fn bare_resource_handles_become_typed_pending_resource_slots() {
    assert_bare_handle_is_pending_for_typed_resource_value(
        r#"let vpc = mock.test.Thing { name = "source" }
mock.test.Consumer { name = vpc }"#,
        "vpc",
    );
}

#[test]
fn bare_resource_handle_in_module_collection_becomes_a_pending_argument_slot() {
    let parsed = parse(
        r#"let vpc = mock.test.Thing { name = "source" }
let child_module = use { source = "./child" }
let child = child_module { values = [vpc] }"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("module argument parsing defers structural diagnostics");
    let call = parsed.module_calls.first().expect("module call");
    assert!(
        call.arguments().all(|(name, _)| name != "values"),
        "the pending argument must not contain a placeholder Value",
    );
    let use_site = parsed
        .bare_binding_uses()
        .uses()
        .find(|use_site| use_site.name == "vpc")
        .expect("nested structural module-argument use");
    assert!(matches!(
        &use_site.owner,
        BindingUseOwner::ModuleArgument {
            call: owner,
            argument,
            value_span: _,
        }
            if owner == call.id() && argument == "values"
    ));
    assert!(matches!(
        use_site.path.segments(),
        [AttributePathSegment::Attribute(argument), AttributePathSegment::ListIndex(0)]
            if argument == "values"
    ));
    assert_eq!(parsed.bare_binding_uses().pending_slots().count(), 1);
}

#[test]
fn pending_nested_blocks_keep_authored_list_indices() {
    let parsed = parse(
        r#"
            let structural = mock.test.Source { name = "source" }
            let scalar = "second"
            mock.test.Consumer {
                item {
                    name = structural
                }
                item {
                    name = scalar
                }
                settings = {
                    item {
                        name = structural
                    }
                    item {
                        name = scalar
                    }
                }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("pending blocks must not disturb later authored paths");

    let scalar_paths = parsed
        .bare_binding_uses()
        .uses()
        .filter(|use_site| use_site.name == "scalar")
        .map(|use_site| use_site.path.segments().to_vec())
        .collect::<Vec<_>>();
    assert_eq!(scalar_paths.len(), 2);
    assert!(scalar_paths.iter().any(|segments| matches!(
        segments.as_slice(),
        [
            AttributePathSegment::Attribute(attribute),
            AttributePathSegment::ListIndex(1),
            AttributePathSegment::StructField(field),
        ] if attribute == "item" && field == "name"
    )));
    assert!(scalar_paths.iter().any(|segments| matches!(
        segments.as_slice(),
        [
            AttributePathSegment::Attribute(attribute),
            AttributePathSegment::StructField(block),
            AttributePathSegment::ListIndex(1),
            AttributePathSegment::StructField(field),
        ] if attribute == "settings" && block == "item" && field == "name"
    )));
}

#[test]
fn grouped_direct_module_resource_argument_keeps_the_handle_boundary() {
    let parsed = parse(
        r#"let vpc = mock.test.Thing { name = "source" }
let child_module = use { source = "./child" }
let child = child_module { parent = (vpc) }
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a grouped direct handle remains a direct module argument");
    let call = parsed.module_calls.first().expect("module call");
    let parent = call
        .arguments()
        .find_map(|(name, argument)| (name == "parent").then_some(argument))
        .expect("parent argument");
    assert!(parent.value().is_none());
    assert!(
        parent
            .bare_handle_error()
            .is_some_and(|message| message.contains("'vpc' is a resource"))
    );
    assert!(parsed.bare_binding_uses().pending_slots().next().is_none());
}

#[test]
fn for_expansion_remaps_module_argument_use_owners_to_each_expanded_call() {
    let parsed = parse(
        r#"let shared = "value"
let child_module = use { source = "./child" }
for item in ["one", "two"] {
  child_module { param = shared }
}
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("expand module calls in a for expression");
    assert_eq!(parsed.module_calls.len(), 2);
    let uses = parsed
        .bare_binding_uses()
        .uses()
        .filter(|use_site| use_site.name == "shared")
        .collect::<Vec<_>>();
    assert_eq!(uses.len(), 2);
    for call in &parsed.module_calls {
        assert!(
            uses.iter().any(|use_site| matches!(
                &use_site.owner,
                BindingUseOwner::ModuleArgument {
                    call: owner,
                    argument,
                    value_span: _,
                }
                    if owner == call.id() && argument == "param"
            )),
            "each expanded call must own its corresponding use: {:?}",
            call.id(),
        );
        assert!(matches!(call.id().expansion(), CallExpansion::Expanded(_)));
    }
}

#[test]
fn top_level_value_lowering_reports_the_authored_bare_handle_line() {
    let error = parse(
        "let vpc = mock.test.Thing { name = \"source\" }\n\n\nlet values = [vpc]\n",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a bare handle nested in a top-level value must be rejected");

    assert!(
        error.to_string().contains("at line 4"),
        "expected the authored value line, got {error}",
    );
}

#[test]
fn directory_function_resolution_reports_the_authored_call_line() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        "let prefix = \"value\"\n\nlet result = missing(prefix)\n",
    )
    .unwrap();

    let error = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("an unknown deferred function must fail after directory resolution");
    assert!(
        error.contains("at line 3"),
        "expected the authored function-call line, got {error}",
    );
}

#[test]
fn deferred_call_in_user_function_body_reports_the_body_line() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        "fn wrapper(): String {\n  missing()\n}\n\nlet result = wrapper()\n",
    )
    .unwrap();

    let error = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a deferred call in a function body must fail after directory resolution");
    assert!(
        error.contains("at line 2"),
        "expected the function-body expression line, got {error}",
    );
}

#[test]
fn every_structural_binding_kind_becomes_a_typed_pending_resource_slot() {
    let cases = [
        (
            r#"let items = for name in ["one"] { mock.test.Thing { name = name } }
mock.test.Consumer { name = items }"#,
            "items",
            "a for binding",
        ),
        (
            r#"let selected = if true { mock.test.Thing { name = "one" } }
mock.test.Consumer { name = selected }"#,
            "selected",
            "an if binding",
        ),
        (
            r#"let child_module = use { source = "./child" }
mock.test.Consumer { name = child_module }"#,
            "child_module",
            "a module import",
        ),
        (
            r#"let child_module = use { source = "./child" }
let child = child_module {}
mock.test.Consumer { name = child }"#,
            "child",
            "a module call",
        ),
        (
            r#"let source = mock.test.Thing { name = "source" }
let ready = wait source { until = source.ready == true }
mock.test.Consumer { name = ready }"#,
            "ready",
            "a wait binding",
        ),
        (
            r#"let orgs = upstream_state { source = "../organizations" }
mock.test.Consumer { name = orgs }"#,
            "orgs",
            "an upstream state",
        ),
        (
            r#"let secondary = provider mock {}
mock.test.Consumer { name = secondary }"#,
            "secondary",
            "a provider instance",
        ),
    ];

    for (source, binding, _kind) in cases {
        assert_bare_handle_is_pending_for_typed_resource_value(source, binding);
    }
}

#[test]
fn ref_typed_user_function_argument_accepts_a_structural_handle() {
    let mut context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    context
        .resource_types
        .insert(("mock".to_string(), "test.Thing".to_string()));
    let parsed = parse(
        r#"
            fn resource_name(resource: mock.test.Thing): String {
                resource.name
            }
            let vpc = mock.test.Thing { name = "source" }
            let name = resource_name(vpc)
        "#,
        &context,
    )
    .expect("Ref-typed parameters consume typed handles");

    assert_resource_reference_shape(
        parsed
            .variables
            .get("name")
            .map(|value| value.as_value())
            .expect("function result"),
        "vpc",
        "name",
    );
}

#[test]
fn ref_typed_user_function_argument_accepts_a_sibling_resource_handle() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        r#"
fn resource_name(resource: mock.test.Thing): String {
  resource.name
}
let name = resource_name(vpc)
"#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("resources.crn"),
        r#"let vpc = mock.test.Thing { name = "source" }
"#,
    )
    .unwrap();

    let mut context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    context
        .resource_types
        .insert(("mock".to_string(), "test.Thing".to_string()));
    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &context,
    )
    .expect("Ref-typed parameters accept resources declared in sibling files");

    assert_resource_reference_shape(
        parsed
            .variables
            .get("name")
            .map(|value| value.as_value())
            .expect("function result"),
        "vpc",
        "name",
    );
}

#[test]
fn ref_typed_user_function_pipe_accepts_a_structural_handle() {
    let mut context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    context
        .resource_types
        .insert(("mock".to_string(), "test.Thing".to_string()));
    let parsed = parse(
        r#"
            fn resource_name(resource: mock.test.Thing): String {
                resource.name
            }
            let vpc = mock.test.Thing { name = "source" }
            let name = vpc |> resource_name()
        "#,
        &context,
    )
    .expect("a pipe into a Ref-typed parameter consumes the typed handle");

    assert_resource_reference_shape(
        parsed
            .variables
            .get("name")
            .map(|value| value.as_value())
            .expect("function result"),
        "vpc",
        "name",
    );
}

#[test]
fn deferred_user_function_call_carries_a_ref_typed_handle() {
    let mut context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    context
        .resource_types
        .insert(("mock".to_string(), "test.Thing".to_string()));
    let parsed = parse(
        r#"
            fn tag(resource: mock.test.Thing, name: String): String {
                resource.identifier
            }
            let vpc = mock.test.Thing { name = "source" }
            let other = mock.test.Thing { name = "other" }
            let tagged = tag(vpc, other.arn)
        "#,
        &context,
    )
    .expect("a Ref handle must survive the deferred user-function call path");

    assert!(matches!(
        parsed.variables.get("tagged").map(|value| value.as_value()),
        Some(Value::Deferred(DeferredValue::ResolvedFunctionCall { function, args, .. }))
            if function.name == "tag"
                && matches!(args[0].walker_value(), Value::Deferred(DeferredValue::BindingRef { binding }) if binding == "vpc")
    ));
}

#[test]
fn deferred_user_function_pipe_carries_a_ref_typed_handle() {
    let mut context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    context
        .resource_types
        .insert(("mock".to_string(), "test.Thing".to_string()));
    let parsed = parse(
        r#"
            fn tag(resource: mock.test.Thing, name: String): String {
                resource.identifier
            }
            let vpc = mock.test.Thing { name = "source" }
            let other = mock.test.Thing { name = "other" }
            let tagged = other.arn |> tag(vpc)
        "#,
        &context,
    )
    .expect("a Ref handle must survive the deferred user-function pipe path");

    assert!(matches!(
        parsed.variables.get("tagged").map(|value| value.as_value()),
        Some(Value::Deferred(DeferredValue::ResolvedFunctionCall { function, args, .. }))
            if function.name == "tag"
                && matches!(args[0].walker_value(), Value::Deferred(DeferredValue::BindingRef { binding }) if binding == "vpc")
    ));
}

#[test]
fn non_ref_typed_user_function_argument_rejects_a_structural_handle() {
    assert_bare_handle_error(
        r#"
            fn identity(value: String): String { value }
            let vpc = mock.test.Thing { name = "source" }
            let name = identity(vpc)
        "#,
        "vpc",
        "a resource",
    );
}

#[test]
fn forward_structural_handle_is_pending_after_directory_kind_resolution() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        "mock.test.Consumer { name = zz }\n\
         let zz = mock.test.Thing { name = \"source\" }\n",
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a forward structural handle reaches typed validation");
    let consumer = parsed
        .resources
        .iter()
        .find(|resource| resource.id.resource_type == "test.Consumer")
        .expect("consumer");
    assert!(consumer.get_attr("name").is_none());
    assert!(parsed.bare_binding_uses().uses().any(|use_site| {
        use_site.name == "zz"
            && use_site.path.root_name() == "name"
            && matches!(use_site.binding, BareBindingKind::Structural { .. })
    }));
}

#[test]
fn sibling_structural_handle_is_pending_after_directory_kind_resolution() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        "mock.test.Consumer { name = sibling }\n",
    )
    .unwrap();
    std::fs::write(
        directory.path().join("sibling.crn"),
        "let sibling = mock.test.Thing { name = \"source\" }\n",
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a sibling structural handle reaches typed validation");
    let consumer = parsed
        .resources
        .iter()
        .find(|resource| resource.id.resource_type == "test.Consumer")
        .expect("consumer");
    assert!(consumer.get_attr("name").is_none());
    assert!(parsed.bare_binding_uses().uses().any(|use_site| {
        use_site.name == "sibling"
            && use_site.path.root_name() == "name"
            && matches!(use_site.binding, BareBindingKind::Structural { .. })
    }));
}

#[test]
fn integer_arithmetic_rejects_a_structural_handle_from_a_sibling_file_in_both_positions() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("sibling.crn"),
        "let b = mock.test.Thing { name = \"source\" }\n",
    )
    .unwrap();

    for expression in ["a + b", "b + a"] {
        std::fs::write(
            directory.path().join("main.crn"),
            format!("let a = 1\nlet n = {expression}\n"),
        )
        .unwrap();

        let error = parse_directory(
            &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("a resource handle cannot be an arithmetic operand");
        assert!(
            error.contains("'b' is a resource, not a value"),
            "expression {expression:?} produced an unexpected diagnostic: {error}"
        );
    }
}

#[test]
fn integer_arithmetic_retains_provisional_metadata_for_both_operands() {
    let parsed = parse_with_seeded_bindings(
        "let n = a + b\n",
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        &[BindingSeed::provisional("a"), BindingSeed::provisional("b")],
    )
    .expect("provisional operands remain pending until directory kind resolution");

    assert!(matches!(
        parsed
            .parser_binding_metadata
            .value_structural_handles_by_name("n"),
        Some(
            crate::eval_value::UnexpandedStructuralHandleMetadata::ExpressionOperands(operands),
        )
            if operands.len() == 2
    ));
}

#[test]
fn forward_value_binding_remains_a_value() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        "mock.test.Consumer { name = later }\n\
         let later = \"value\"\n",
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a forward value binding remains valid");
    crate::assert_differ_eq!(
        resource_attribute(&parsed, "test.Consumer", "name"),
        Value::Concrete(ConcreteValue::String("value".into())),
    );
}

#[test]
fn directives_consume_typed_handles_from_sibling_files() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("bindings.crn"),
        r#"let dependency = mock.test.Thing { name = "source" }
let us = provider mock {}
"#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        r#"let consumer = mock.test.Consumer {
  name = "consumer"
  directives {
    depends_on = [dependency]
    provider = us
  }
}
"#,
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("directives accept typed sibling handles");
    let consumer = parsed
        .resources
        .iter()
        .find(|resource| {
            resource.binding.as_ref().map(|binding| binding.as_str()) == Some("consumer")
        })
        .expect("consumer");
    assert_eq!(
        consumer.dependencies.depends_on.diagnostic_references(),
        vec!["dependency"]
    );
    assert_eq!(consumer.directives.provider_instance.as_deref(), Some("us"));
}

#[test]
fn depends_on_rejects_a_provider_handle() {
    let error = parse(
        r#"
let us = provider mock {}
let consumer = mock.test.Consumer {
  name = "consumer"
  directives { depends_on = [us] }
}
"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a provider instance is not a dependency target");

    let message = error.to_string();
    assert!(
        message.contains("provider instance"),
        "unexpected error: {message}"
    );
    assert!(
        message.contains("depends_on"),
        "unexpected error: {message}"
    );
    assert!(message.contains("line 5"), "unexpected error: {message}");
}

#[test]
fn dependency_boundaries_reject_a_string_module_argument_with_the_same_message() {
    for (boundary, source) in [
        (
            "directives.depends_on",
            r#"
arguments { dependency: String }
let consumer = mock.test.Consumer {
  name = "consumer"
  directives { depends_on = [dependency] }
}
"#,
        ),
        (
            "wait.depends_on",
            r#"
arguments { dependency: String }
let target = mock.test.Thing { name = "target" }
let ready = wait target {
  until = target.name == "ready"
  depends_on = [dependency]
}
"#,
        ),
    ] {
        let error = parse(
            source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("a value-typed module argument is not a dependency handle");
        assert!(
            error.to_string().contains(&format!(
                "{boundary}: expected a managed resource handle; got String"
            )),
            "unexpected {boundary} error: {error}",
        );
    }
}

#[test]
fn accessing_a_handle_nested_in_a_computed_list_rejects_the_bare_element() {
    let error = parse(
        r#"
            let q = mock.test.Thing { name = "q" }
            let r = mock.test.Thing { name = "r" }
            let consumer = mock.test.Consumer { name = [q, r][1].identifier }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a computed container cannot contain a bare structural handle");

    let message = error.to_string();
    assert!(
        message.contains("'q' is a resource, not a value"),
        "unexpected error: {message}"
    );
    assert!(
        !message.contains("to string"),
        "a parser-internal transport spelling leaked into the diagnostic: {message}"
    );
}

#[test]
fn postfix_access_reference_roots_are_canonical_reference_paths() {
    let parsed = parse(
        r#"
            let q = mock.test.Thing { name = "queue" }
            let roles = for (_, n) in [0] {
                mock.test.Thing { name = "role" }
            }
            let r0 = roles[0]
            let orgs = upstream_state { source = "../organizations" }
            let w = wait q { until = q.ready == true }

            mock.test.Consumer {
                role_direct      = roles[0].identifier
                role_alias       = r0.identifier
                role_grouped     = (roles[0]).identifier
                roles_grouped    = (roles)[0].identifier
                resource_direct  = q.identifier
                resource_grouped = (q).identifier
                upstream_direct  = orgs.ident
                upstream_grouped = (orgs).ident
                wait_direct      = w.ready
                wait_grouped     = (w).ready
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("parenthesized and aliased reference roots must parse canonically");

    crate::assert_differ_eq!(
        parsed.variables.get("r0").map(|value| value.as_value()),
        Some(&Value::Deferred(DeferredValue::BindingRef {
            binding: "roles[0]".into(),
        })),
        "an indexed address is a typed reference, not a lowered handle string",
    );

    let consumer = parsed
        .resources
        .iter()
        .find(|resource| resource.id.resource_type == "test.Consumer")
        .expect("consumer");
    let attr = |name: &str| consumer.get_attr(name).expect(name);

    crate::assert_differ_eq!(attr("role_alias"), attr("role_direct"));
    crate::assert_differ_eq!(attr("role_grouped"), attr("role_direct"));
    crate::assert_differ_eq!(attr("roles_grouped"), attr("role_direct"));
    crate::assert_differ_eq!(attr("resource_grouped"), attr("resource_direct"));
    crate::assert_differ_eq!(attr("upstream_grouped"), attr("upstream_direct"));
    crate::assert_differ_eq!(attr("wait_grouped"), attr("wait_direct"));

    for name in [
        "role_alias",
        "role_grouped",
        "roles_grouped",
        "resource_grouped",
        "upstream_grouped",
        "wait_grouped",
    ] {
        assert!(
            matches!(
                attr(name),
                Value::Deferred(DeferredValue::ResourceRef { .. })
            ),
            "{name} must be a canonical ResourceRef, got {:?}",
            attr(name)
        );
    }
}

#[test]
fn postfix_access_preserves_sibling_deferred_for_binding_as_resource_address() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        r#"
            let orgs = upstream_state { source = "../organizations" }
            let roles = for (_, account) in orgs.accounts {
                mock.test.Thing { name = account.name }
            }
            let r0 = roles[0]
        "#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("exports.crn"),
        r#"
            exports {
                role_name: String = roles[0].name
                role_grouped: String = (roles[0]).name
                role_alias: String = r0.name
            }
        "#,
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("sibling structural bindings must be typed as references");
    let value = |name: &str| {
        parsed
            .export_params
            .iter()
            .find(|export| export.name == name)
            .and_then(|export| export.value.as_ref())
            .and_then(BoundaryExpression::value)
            .unwrap()
    };
    crate::assert_differ_eq!(value("role_grouped"), value("role_name"));
    crate::assert_differ_eq!(value("role_alias"), value("role_name"));
    assert_resource_reference_shape(value("role_name"), "roles[0]", "name");
}

#[test]
fn postfix_access_error_after_resolution_reports_authored_line() {
    let error = parse_and_resolve(
        "let source = mock.test.Thing { name = \"a\" }\n\
         let parts = split(\":\", source.name)\n\
         let selected = parts[1]",
    )
    .expect_err("resolved out-of-range access must report its source line");

    assert!(
        error.to_string().contains("at line 3"),
        "expected authored line 3, got {error}"
    );
}

#[test]
fn postfix_access_on_partial_application_is_a_parse_error() {
    let error = parse(
        r#"
            let values = { k = { x = "value" } }
            let selected = lookup(values, "k")["x"]
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a partial application is not indexable data");

    assert!(
        error.to_string().contains("partial application"),
        "unexpected error: {error}"
    );
}

#[test]
fn structural_binding_alias_field_access_uses_the_canonical_resource() {
    let parsed = parse(
        r#"
            let x = mock.test.Thing { name = "source" }
            let y = x
            let consumer = mock.test.Consumer { name = y.identifier }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("postfix access through a structural alias remains valid");

    let value = resource_attribute(&parsed, "test.Consumer", "name");
    assert_resource_reference_shape(&value, "x", "identifier");
}

#[test]
fn sibling_structural_alias_field_access_uses_the_canonical_resource() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("resource.crn"),
        "let q = mock.test.Thing { name = \"source\" }\n",
    )
    .unwrap();
    std::fs::write(directory.path().join("alias.crn"), "let qa = q\n").unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        "let consumer = mock.test.Consumer { name = qa.name }\n",
    )
    .unwrap();

    let parsed = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("a sibling structural alias remains typed through the fixed point");
    let value = resource_attribute(&parsed, "test.Consumer", "name");
    crate::assert_differ_eq!(
        value,
        Value::Concrete(ConcreteValue::String("source".into())),
        "directory resolution should follow the alias to q.name",
    );
}

#[test]
fn for_iterable_computed_structural_handles_rejects_the_bare_element() {
    let error = parse(
        r#"
            let q = mock.test.Thing { name = "q" }
            let ss = for name in ["s"] {
                mock.test.Thing { name = name }
            }
            let copies = for o in [q, ss['s']] {
                mock.test.Consumer { name = o.identifier }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("computed collections cannot contain bare resource handles");

    let message = error.to_string();
    assert!(
        message.contains("'q' is a resource, not a value"),
        "unexpected error: {message}",
    );
    assert!(
        !message.contains("to string"),
        "the lowered handle transport leaked into the diagnostic: {message}",
    );
}

#[test]
fn sibling_computed_handles_keep_the_bare_handle_diagnostic() {
    use crate::config_loader::parse_directory;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("values.crn"),
        r#"
            let q = mock.test.Thing { name = "q" }
            let handles = [q]
        "#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("main.crn"),
        r#"
            let copies = for handle in handles {
                mock.test.Consumer { name = handle.identifier }
            }
        "#,
    )
    .unwrap();

    let error = parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("the sibling value cannot contain a bare resource handle");
    let message = error.to_string();
    assert!(
        message.contains("'q' is a resource, not a value"),
        "unexpected error: {message}",
    );
    assert!(
        !message.contains("to string"),
        "the directory fixed point discarded typed handle metadata: {message}",
    );
}

#[test]
fn invalid_secret_subscript_diagnostic_never_exposes_plaintext() {
    let error = parse(
        r#"
            let parts = ["a", "b"]
            let selected = parts[secret("hunter2")]
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a secret value is not a valid list subscript");

    let message = error.to_string();
    assert!(error.protected_failure().is_some());
    assert!(
        !message.contains("hunter2"),
        "secret subscript plaintext leaked: {message}",
    );
}

#[test]
fn secret_provider_version_rejects_secret_expressions() {
    for expression in [
        "secret('private-token')",
        "join('', [secret('private-token')])",
        "\"${secret('private-token')}\"",
    ] {
        let error = parse(
            &format!("fn version() {{ {expression} }}\nprovider mock {{ version = version() }}"),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(error.protected_failure().is_some());
        assert!(!message.contains("Invalid version constraint"), "{message}");
        assert!(!message.contains("private-token"), "{message}");
        assert!(!message.to_ascii_lowercase().contains("env"), "{message}");
    }
}

#[test]
fn secret_subscript_rejects_secret_expressions() {
    for expression in [
        "secret('private-token')",
        "join('', [secret('private-token')])",
        "\"${secret('private-token')}\"",
    ] {
        let error = parse(
            &format!("fn key() {{ {expression} }}\nlet value = missing[key()]"),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(error.protected_failure().is_some());
        assert!(
            !message.contains("unresolved binding containing"),
            "{message}"
        );
        assert!(!message.contains("private-token"), "{message}");
        assert!(!message.to_ascii_lowercase().contains("env"), "{message}");
    }
}

// carina#3136: field access on a struct/map-valued for-loop variable.
// The full behavior matrix that was ERR / unresolved before the fix
// must now resolve; the scalar guard and the bare-var path must not
// regress.
mod loop_var_field_access_matrix {
    use super::*;

    fn first_name(src: &str) -> Value {
        let p = parse(
            src,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        // Raw parser output cannot expose finalized deferred loops; the
        // concrete resource below proves this inline list expanded eagerly.
        p.resources
            .first()
            .expect("one resource")
            .get_attr("name")
            .expect("name attr")
            .clone()
    }

    #[test]
    fn one_level_field_on_indexed_binding_resolves() {
        // Was: parse error "'o' is not a resource…" (Site B).
        crate::assert_differ_eq!(
            first_name(r#"for (_, o) in [{ k = "v1" }] { aws.ec2.Subnet { name = o.k } }"#),
            Value::Concrete(ConcreteValue::String("v1".into()))
        );
    }

    #[test]
    fn two_level_field_resolves_the_registry_shape() {
        // Was: unresolved ResourceRef{binding:o,…} (Site A). This is
        // the carina#3132 real registry `opt.resource_record.name`.
        crate::assert_differ_eq!(
            first_name(
                r#"for (_, o) in [{ rr = { name = "n1" } }] { aws.ec2.Subnet { name = o.rr.name } }"#
            ),
            Value::Concrete(ConcreteValue::String("n1".into()))
        );
    }

    #[test]
    fn one_level_field_on_simple_binding_resolves() {
        crate::assert_differ_eq!(
            first_name(r#"for o in [{ k = "v9" }] { aws.ec2.Subnet { name = o.k } }"#),
            Value::Concrete(ConcreteValue::String("v9".into()))
        );
    }

    #[test]
    fn scalar_loop_var_field_access_still_errors() {
        // The Site B guard's correct domain: field access on a scalar
        // is meaningless and must keep erroring.
        let err = parse(
            r#"for s in ["x"] { aws.ec2.Subnet { name = s.foo } }"#,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        assert!(
            err.is_err(),
            "field access on a scalar loop var must still error; got {:?}",
            err
        );
    }

    #[test]
    fn bare_loop_var_still_resolves_no_regression() {
        crate::assert_differ_eq!(
            first_name(r#"for (_, az) in ["a", "b"] { aws.ec2.Subnet { name = az } }"#),
            Value::Concrete(ConcreteValue::String("a".into()))
        );
    }

    #[test]
    fn deferred_template_emits_postfix_access_then_substitutes() {
        // The deferred path: iterable is an unresolved upstream ref, so
        // the loop is deferred and the body's `o.k` is parsed to
        // `Access(Placeholder(LoopSlot::Value), .k)`. Then expand with a concrete
        // iterable and assert substitute_placeholder applies the step.
        let src = r#"
            let up = upstream_state { source = "../x" }
            for (_, o) in up.items {
                aws.ec2.Subnet { name = o.k }
            }
        "#;
        let p = parse(
            src,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        assert_eq!(
            p.parsed_deferred_for_expressions().len(),
            1,
            "loop deferred"
        );
        let mut p = cross_deferred_for_resolution_seam(p)
            .into_expanded(
                &crate::schema::SchemaRegistry::new(),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .expect("deferred template must contain no parser placeholders");
        // The template body must carry the deferred postfix operation, not a
        // resource ResourceRef (which would never resolve for a loop var) and
        // not a bare loop slot (which would lose the `.k`).
        let tmpl = p.deferred_for_expressions()[0].template_resource();
        assert!(
            matches!(
                tmpl.attributes().get("name"),
                Some(GenericValue::Deferred(GenericDeferredValue::Access(access)))
                    if matches!(
                        access.base(),
                        GenericValue::Deferred(GenericDeferredValue::Placeholder(
                            LoopSlot::Value
                        ))
                    ) && matches!(
                        access.step(),
                        crate::resource::PathSegment::Field { name } if name == "k"
                    )
            ),
            "deferred template must carry postfix Access; got {:?}",
            tmpl.attributes().get("name")
        );
        let mut items = IndexMap::new();
        items.insert(
            "k".to_string(),
            Value::Concrete(ConcreteValue::String("resolved".into())),
        );
        let mut up_attrs = HashMap::new();
        up_attrs.insert(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(items),
            )])),
        );
        let mut remote = HashMap::new();
        remote.insert("up".to_string(), up_attrs);
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                p.expand_deferred_for_expressions(
                    &IterableBindings::from_upstream_only(resolve_remote_bindings(remote)),
                    session,
                )
            },
        )
        .unwrap();

        assert_eq!(p.deferred_for_expressions().len(), 0, "loop expanded");
        crate::assert_differ_eq!(
            p.resources.first().expect("one resource").get_attr("name"),
            Some(&ExpandedValue::Concrete(ExpandedConcreteValue::String(
                "resolved".into()
            ))),
            "postfix Access must select from the resolved element"
        );
    }

    #[test]
    fn deferred_template_subscript_roots_are_typed_before_stage_conversion() {
        fn access_root(mut value: &Value) -> &Value {
            while let Value::Deferred(DeferredValue::Access(access)) = value {
                value = access.base();
            }
            value
        }

        fn loop_access_root(
            mut value: &GenericValue<LoopSlot, AbsoluteBindingAddress>,
        ) -> &GenericValue<LoopSlot, AbsoluteBindingAddress> {
            while let GenericValue::Deferred(GenericDeferredValue::Access(access)) = value {
                value = access.base();
            }
            value
        }

        let source = r#"
            let up = upstream_state { source = "../x" }
            let list_children = for (_, item) in up.list_items {
                mock.test.Thing { name = item[0].nested.value }
            }
            let map_children = for (_, item) in up.map_items {
                mock.test.Thing { name = item["k"].nested.value }
            }
        "#;
        let parsed = parse(
            source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse deferred loops");
        assert_eq!(parsed.parsed_deferred_for_expressions().len(), 2);

        for deferred in parsed.parsed_deferred_for_expressions() {
            let DeferredForBody::Resource(template_resource) = deferred.body() else {
                panic!("deferred fixture body must be a resource")
            };
            let name = template_resource
                .attributes()
                .get("name")
                .expect("template name");
            assert!(
                matches!(
                    access_root(name),
                    Value::Deferred(DeferredValue::Placeholder(_))
                ),
                "the parser-stage access root must already be a typed loop placeholder: {name:?}",
            );
        }

        let nested = |value: &str| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "nested".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "value".to_string(),
                    Value::Concrete(ConcreteValue::String(value.into())),
                )]))),
            )])))
        };
        let list_item = Value::Concrete(ConcreteValue::List(vec![nested("from-list")]));
        let map_item = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "k".to_string(),
            nested("from-map"),
        )])));
        let mut up = HashMap::new();
        up.insert(
            "list_items".to_string(),
            Value::Concrete(ConcreteValue::List(vec![list_item])),
        );
        up.insert(
            "map_items".to_string(),
            Value::Concrete(ConcreteValue::List(vec![map_item])),
        );
        let mut remote = HashMap::new();
        remote.insert("up".to_string(), up);

        let mut expanded = cross_deferred_for_resolution_seam(parsed)
            .into_expanded(
                &crate::schema::SchemaRegistry::new(),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .expect("cross expansion boundary");
        for deferred in expanded.deferred_for_expressions() {
            let root = loop_access_root(
                deferred
                    .template_resource()
                    .attributes()
                    .get("name")
                    .expect("expanded template name"),
            );
            assert!(matches!(
                root,
                GenericValue::Deferred(GenericDeferredValue::Placeholder(LoopSlot::Value))
            ));
        }
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                expanded.expand_deferred_for_expressions(
                    &IterableBindings::from_upstream_only(resolve_remote_bindings(remote)),
                    session,
                )
            },
        )
        .expect("subscripts and nested fields substitute");

        let resolved = |binding: &str| {
            expanded
                .resources
                .iter()
                .find(|resource| {
                    resource.binding.as_ref().map(|address| address.as_str()) == Some(binding)
                })
                .and_then(|resource| resource.get_attr("name"))
                .cloned()
        };
        crate::assert_differ_eq!(
            resolved("list_children[0]"),
            Some(ExpandedValue::Concrete(ExpandedConcreteValue::String(
                "from-list".into()
            )))
        );
        crate::assert_differ_eq!(
            resolved("map_children[0]"),
            Some(ExpandedValue::Concrete(ExpandedConcreteValue::String(
                "from-map".into()
            )))
        );
    }

    #[test]
    fn deferred_template_reports_missing_key_when_placeholder_becomes_concrete() {
        let src = r#"
            let up = upstream_state { source = "../x" }
            let children = for (_, item) in up.items {
                mock.test.Thing { name = item["missing"] }
            }
        "#;
        let parsed = parse(
            src,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse deferred loop");
        let mut parsed = cross_deferred_for_resolution_seam(parsed)
            .into_expanded(
                &crate::schema::SchemaRegistry::new(),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .expect("deferred template must contain no parser placeholders");
        let item = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "present".to_string(),
            Value::Concrete(ConcreteValue::String("value".into())),
        )])));
        let mut attrs = HashMap::new();
        attrs.insert(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(vec![item])),
        );
        let mut remote = HashMap::new();
        remote.insert("up".to_string(), attrs);

        let error = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                parsed.expand_deferred_for_expressions(
                    &IterableBindings::from_upstream_only(resolve_remote_bindings(remote)),
                    session,
                )
            },
        )
        .expect_err("known missing keys must fail during deferred-for expansion");
        assert!(
            error.to_string().contains("key 'missing' not found"),
            "unexpected expansion error: {error}"
        );
    }

    #[test]
    fn deferred_template_keeps_missing_local_iterable_element_access_deferred() {
        let src = r#"
            let q = mock.test.Source { name = "source" }
            let children = for (_, r) in q.rules {
                mock.test.Thing { name = r.missing }
            }
        "#;
        let parsed = cross_deferred_for_resolution_seam(
            parse(
                src,
                &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .expect("parse deferred loop"),
        );
        let mut parsed = parsed
            .into_expanded(
                &crate::schema::SchemaRegistry::new(),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .expect("deferred template must contain no parser placeholders");
        let item = ExpandedValue::Concrete(ExpandedConcreteValue::Map(IndexMap::from([(
            "present".to_string(),
            ExpandedValue::Concrete(ExpandedConcreteValue::String("value".into())),
        )])));
        let mut attrs = HashMap::new();
        attrs.insert(
            "rules".to_string(),
            ExpandedValue::Concrete(ExpandedConcreteValue::List(vec![item.clone()])),
        );
        let mut resolved = ResolvedBindings::default();
        resolved.set("q", attrs, crate::binding_index::BindingValueSource::Local);

        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                parsed
                    .expand_deferred_for_expressions(&resolved.project_iterable_bindings(), session)
            },
        )
        .expect("a miss in a local desired-side view remains deferred");

        let name = parsed
            .resources
            .iter()
            .find(|resource| {
                resource.binding.as_ref().map(|binding| binding.as_str()) == Some("children[0]")
            })
            .and_then(|resource| resource.get_attr("name"))
            .expect("expanded child name");
        assert!(matches!(
            name,
            ExpandedValue::Deferred(ExpandedDeferredValue::Access(access)) if matches!(
                access.base(),
                ExpandedValue::Concrete(ExpandedConcreteValue::Map(_))
            ) && matches!(
                access.step(),
                crate::resource::PathSegment::Field { name } if name == "missing"
            )
        ));
        assert_eq!(
            crate::value::format_value(name),
            "(known after iterable resolves: r.missing)",
            "a deferred local miss must retain the original loop-variable path in the plan",
        );
    }
}

#[test]
fn for_iterable_structural_binding_has_a_user_facing_description() {
    let error = parse(
        r#"
            let source = mock.test.resource { name = "source" }
            let subs = for item in source.rules {
                mock.test.Thing { name = item.action }
            }
            let copies = for sub in subs {
                mock.test.Thing { name = sub }
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("a for-result handle is not itself an iterable value");

    let message = error.to_string();
    assert!(
        message.contains("'subs' is a for binding, not a value"),
        "unexpected error: {message}"
    );
    assert!(
        !message.contains("BindingRef") && !message.contains("Deferred("),
        "Rust Debug output leaked into the diagnostic: {message}"
    );
}

#[test]
fn validation_subscripts_share_expression_string_decoding_and_index_checks() {
    let parsed = parse(
        r#"
            arguments { tags: map(String)
            require tags["line\nkey"] == "value", "missing tag"
            require tags[("KEY")] == "value", "missing parenthesized tag" }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("escaped validation subscript should parse");

    let ValidateExpr::Compare { lhs, .. } = &parsed.requires[0].condition else {
        panic!(
            "expected comparison, got {:?}",
            parsed.requires[0].condition
        );
    };
    let ValidateExpr::Access { path, .. } = lhs.as_ref() else {
        panic!("expected accessed argument, got {lhs:?}");
    };
    assert!(matches!(
        path.as_slice(),
        [crate::resource::PathSegment::Subscript {
            index: crate::resource::Subscript::Str { key },
        }] if key.expose_plaintext() == "line\nkey"
    ));

    let ValidateExpr::Compare { lhs, .. } = &parsed.requires[1].condition else {
        panic!(
            "expected comparison, got {:?}",
            parsed.requires[1].condition
        );
    };
    let ValidateExpr::Access { path, .. } = lhs.as_ref() else {
        panic!("expected accessed argument, got {lhs:?}");
    };
    assert!(matches!(
        path.as_slice(),
        [crate::resource::PathSegment::Subscript {
            index: crate::resource::Subscript::Str { key },
        }] if key.expose_plaintext() == "KEY"
    ));

    let error = parse(
        r#"
            arguments { tags: list(String)
            require tags[-1] == "value", "missing tag" }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("negative validation indexes must use the shared rejection");
    assert!(
        error
            .to_string()
            .contains("index access key must be non-negative"),
        "unexpected error: {error}"
    );
}

#[test]
fn deferred_user_calls_share_the_root_lexical_scope() {
    let parsed = parse(
        r#"
            arguments { input: String }
            fn suffix(value: String): String { "${value}-x" }
            attributes {
                first: String = suffix(input)
                second: String = suffix(input)
            }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("deferred calls should parse");

    let call_parts = |name: &str| {
        let value = parsed
            .attribute_params
            .iter()
            .find(|parameter| parameter.name == name)
            .and_then(|parameter| parameter.value.as_ref())
            .and_then(BoundaryExpression::value)
            .unwrap_or_else(|| panic!("missing attribute {name}"));
        let Value::Deferred(DeferredValue::ResolvedFunctionCall {
            function,
            functions,
            ..
        }) = value
        else {
            panic!("expected deferred user call for {name}, got {value:?}");
        };
        (function.as_ref(), functions.as_ref())
    };

    let (first_function, first_scope) = call_parts("first");
    let (second_function, second_scope) = call_parts("second");
    assert!(
        std::ptr::eq(first_function, second_function),
        "deferred calls must share one resolved function allocation",
    );
    assert!(
        std::ptr::eq(first_scope, second_scope),
        "deferred calls must share one lexical scope allocation",
    );
}
#[test]
fn wait_depends_on_accepts_bare_and_dotted_dependency_operands() {
    let parsed = parse("let ready = wait cert { until = cert.status == \"issued\" depends_on = [r, producer.validation_record] }\n", &ProviderContext::new(crate::EnvironmentSnapshot::empty())).unwrap();
    let operands = parsed.wait_bindings[0]
        .depends_on
        .iter()
        .map(|operand| operand.diagnostic_reference())
        .collect::<Vec<_>>();
    assert_eq!(operands, ["r", "producer.validation_record"]);
}

#[test]
fn directive_functions_preserve_the_authored_error_file() {
    let path = std::path::Path::new("modules/resource.crn");
    let mut parsed = super::parse_file(
        "let r = mock.test.resource { name = 'r' directives { force_delete = true } }",
        path,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    parsed.resources[0]
        .directives
        .force_delete
        .as_mut()
        .unwrap()
        .value = Value::Deferred(DeferredValue::FunctionCall {
        name: crate::builtins::BuiltinFunction::length,
        args: vec![crate::resource::FunctionArgument::from_value(
            crate::resource::PublicValue::admit(Value::Concrete(ConcreteValue::Bool(true)))
                .unwrap(),
        )],
        source_line: 1.into(),
    });
    let error = super::resolve_resource_refs(
        &mut parsed,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect_err("length(Bool) must fail");
    assert_eq!(error.source_file(), Some(path), "{error}");
}

#[test]
fn directive_functions_resolve_in_deferred_if_resource_and_read_bodies() {
    for read in ["", "read "] {
        let mut parsed = parse(&format!("arguments {{ flag: Bool }}\nlet choice = if flag {{ {read}mock.test.resource {{ name = 'r' directives {{ force_delete = true }} }} }} else {{ {read}mock.test.resource {{ name = 'other' directives {{ force_delete = true }} }} }}\n"), &ProviderContext::new(crate::EnvironmentSnapshot::empty())).unwrap();
        assert_eq!(parsed.deferred_module_ifs.len(), 1);
        for branch in parsed.deferred_module_ifs[0].branches_mut() {
            let directives = match branch {
                super::DeferredIfBody::Resource(resource) => &mut resource.directives,
                super::DeferredIfBody::DataSource(source) => &mut source.directives,
                super::DeferredIfBody::ModuleCall(_) => panic!("expected resource body"),
            };
            directives.force_delete.as_mut().unwrap().value =
                Value::Deferred(DeferredValue::FunctionCall {
                    name: crate::builtins::BuiltinFunction::lookup,
                    args: vec![
                        crate::resource::FunctionArgument::from_value(
                            crate::resource::PublicValue::admit(Value::Concrete(
                                ConcreteValue::Map(IndexMap::new()),
                            ))
                            .unwrap(),
                        ),
                        crate::resource::FunctionArgument::from_value(
                            crate::resource::PublicValue::admit(Value::Concrete(
                                ConcreteValue::String("missing".into()),
                            ))
                            .unwrap(),
                        ),
                        crate::resource::FunctionArgument::from_value(
                            crate::resource::PublicValue::admit(Value::Concrete(
                                ConcreteValue::Bool(true),
                            ))
                            .unwrap(),
                        ),
                    ],
                    source_line: 2.into(),
                });
        }
        super::resolve_resource_refs(
            &mut parsed,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        assert!(
            parsed
                .directive_resolution_errors(
                    super::ParserPlaceholderBoundary::ModuleDefinition,
                    &crate::schema::SchemaRegistry::new(),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
                )
                .unwrap()
                .is_empty(),
            "{:?}",
            parsed
                .directive_resolution_errors(
                    super::ParserPlaceholderBoundary::ModuleDefinition,
                    &crate::schema::SchemaRegistry::new(),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
                )
                .unwrap()
        );
    }
}

#[test]
fn module_iterable_loop_directives_wait_for_argument_substitution() {
    let parsed = parse("arguments { flags: list(Bool) }\nlet values = flags\nfor flag in values { mock.test.resource { name = 'r' directives { prevent_destroy = flag force_delete = flag create_before_destroy = flag } } }", &ProviderContext::new(crate::EnvironmentSnapshot::empty())).unwrap();
    assert!(
        parsed
            .directive_resolution_errors(
                super::ParserPlaceholderBoundary::ModuleDefinition,
                &crate::schema::SchemaRegistry::new(),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
            )
            .unwrap()
            .is_empty(),
        "{:?}",
        parsed
            .directive_resolution_errors(
                super::ParserPlaceholderBoundary::ModuleDefinition,
                &crate::schema::SchemaRegistry::new(),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
            )
            .unwrap()
    );
    assert!(
        parsed
            .directive_resolution_errors(
                super::ParserPlaceholderBoundary::ExpandedFile,
                &crate::schema::SchemaRegistry::new(),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
            )
            .unwrap()
            .is_empty()
    );
}
#[test]
fn round6_interpolated_attribute_keys_keep_authored_identity() {
    let keys = [r#""${secret('A')}""#, r#""${secret('B')}""#];
    let parsed = parse(
        r#"provider mock { "${secret('A')}" = 1 "${secret('B')}" = 2 }"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    assert_eq!(
        parsed.providers[0].attributes.keys().collect::<Vec<_>>(),
        keys
    );
    for (key, expected) in keys.iter().zip([1, 2]) {
        assert!(
            matches!(parsed.providers[0].attributes.get(*key).map(|value| value.as_public().unwrap().as_value()), Some(Value::Concrete(ConcreteValue::Int(value))) if *value == expected)
        );
    }
    let diagnostic_keys = &parsed.parser_binding_metadata.syntax().providers()[0].attributes;
    assert_eq!(
        diagnostic_keys
            .iter()
            .map(|attribute| &attribute.key)
            .collect::<HashSet<_>>()
            .len(),
        2
    );
    assert_eq!(
        diagnostic_keys
            .iter()
            .map(|attribute| attribute.key.to_string())
            .collect::<Vec<_>>(),
        ["\"${secret(<redacted>)}\"", "\"${secret(<redacted>)}\""]
    );
    let backend = parse(
        r#"backend local { "${secret('A')}" = 1 "${secret('B')}" = 2 }"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap()
    .backend
    .unwrap();
    assert_eq!(backend.attributes.len(), 2);
    assert!(keys.iter().all(|key| backend.attributes.contains_key(*key)));
    let error = parse(
        r#"let child = use { "${secret('CANARY')}" = 1 }"#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("secret(<redacted>)"));
    assert!(!error.to_string().contains("CANARY"));
}

mod for_value_keys_addresses {
    use super::*;

    fn bindings(source: &str) -> Vec<String> {
        parse(
            source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap()
        .resources
        .iter()
        .map(|r| r.binding.as_ref().unwrap().to_string())
        .collect()
    }

    #[test]
    fn for_value_keys_parse_plan_apply_agree() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let eager = bindings("let rs = for x in ['b', 'a-b'] { mock.test.resource { name = x } }");
        assert_eq!(eager, ["rs.b", "rs['a-b']"]);
        let parsed = parse("let up = upstream_state { source = '../up' }\nlet rs = for x in up.items { mock.test.resource { name = x } }", &context).unwrap();
        let expanded = cross_deferred_for_resolution_seam(parsed)
            .into_expanded(&crate::schema::SchemaRegistry::new(), &context)
            .unwrap();
        let iterable = ExpandedValue::Concrete(ExpandedConcreteValue::List(vec![
            ExpandedValue::Concrete(ExpandedConcreteValue::String("b".into())),
            ExpandedValue::Concrete(ExpandedConcreteValue::String("a-b".into())),
        ]));
        let bindings = crate::binding_index::ResolvedBindings::default();
        for stage in ["plan", "apply"] {
            let proof = if stage == "plan" {
                iterable
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::plan(
                        &bindings,
                    ))
                    .unwrap()
                    .into_classification()
            } else {
                iterable
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::apply(
                        &bindings,
                    ))
                    .unwrap()
                    .into_classification()
            };
            let crate::resource::knowledge::Classification::Known(known) = proof else {
                panic!("known list")
            };
            let iterable = crate::resource::knowledge::PlanIterable::from_known(known).unwrap();
            let children =
                crate::validation::deferred_types::with_session_for_test(&context, |session| {
                    expand_deferred_children_for_test(
                        &expanded.deferred_for_expressions()[0],
                        iterable,
                        crate::resource::AccessMissPolicy::Error,
                        session,
                    )
                })
                .unwrap();
            assert_eq!(
                children
                    .iter()
                    .map(|r| r.binding.as_ref().unwrap().to_string())
                    .collect::<Vec<_>>(),
                eager
            );
        }
    }

    #[test]
    fn address_set_is_permutation_invariant() {
        let mut a =
            bindings("let rs = for x in ['c', 'a', 'b'] { mock.test.resource { name = x } }");
        let mut b =
            bindings("let rs = for x in ['b', 'c', 'a'] { mock.test.resource { name = x } }");
        assert_eq!(a, ["rs.c", "rs.a", "rs.b"], "traversal stays in list order");
        a.sort();
        b.sort();
        assert_eq!(a, b);
    }

    #[test]
    fn for_value_keys_module_call() {
        let parsed = parse("let child = use { source = './child' }\nlet rs = for x in ['a', 'b-c'] { child { arg = x } }", &ProviderContext::new(crate::EnvironmentSnapshot::empty())).unwrap();
        assert_eq!(
            parsed
                .module_calls
                .iter()
                .map(|c| c.binding_name.as_ref().unwrap().to_string())
                .collect::<Vec<_>>(),
            ["rs.a", "rs['b-c']"]
        );
        assert_ne!(parsed.module_calls[0].id(), parsed.module_calls[1].id());
    }

    #[test]
    fn for_value_keys_read_body() {
        let parsed = parse(
            "let rs = for x in ['a', 'b-c'] { read mock.test.resource { name = x } }",
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        assert_eq!(
            parsed
                .data_sources
                .iter()
                .map(|r| r.binding.as_ref().unwrap().to_string())
                .collect::<Vec<_>>(),
            ["rs.a", "rs['b-c']"]
        );
    }

    #[test]
    fn for_value_keys_partial_list_is_deferred() {
        let parsed = parse("let producer = mock.test.resource { name = 'p' }\nlet rs = for x in [producer.identifier, 'lit'] { mock.test.resource { name = x } }", &ProviderContext::new(crate::EnvironmentSnapshot::empty())).unwrap();
        assert_eq!(parsed.resources.len(), 1); // allow: direct — fixture test inspection
        assert_eq!(parsed.parsed_deferred_for_expressions().len(), 1);
    }
}

mod for_value_keys_rejections {
    use super::*;

    fn expand_keys(value: &ExpandedValue) -> Result<Vec<String>, DeferredForExpansionError> {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = parse("let up = upstream_state { source = '../up' }\nlet rs = for x in up.items { mock.test.resource { name = 'constant' } }", &context).unwrap();
        let expanded = cross_deferred_for_resolution_seam(parsed)
            .into_expanded(&crate::schema::SchemaRegistry::new(), &context)
            .unwrap();
        let proof = value
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .unwrap()
            .into_classification();
        let crate::resource::knowledge::Classification::Known(known) = proof else {
            panic!("known collection")
        };
        let iterable = crate::resource::knowledge::PlanIterable::from_known(known).unwrap();
        crate::validation::deferred_types::with_session_for_test(&context, |session| {
            expand_deferred_children_for_test(
                &expanded.deferred_for_expressions()[0],
                iterable,
                crate::resource::AccessMissPolicy::Error,
                session,
            )
        })
        .map(|children| {
            children
                .iter()
                .map(|child| child.binding.as_ref().unwrap().to_string())
                .collect()
        })
    }

    #[test]
    fn for_value_keys_reject_static_types() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        for (ty, label) in [
            ("Bool", "Bool"),
            ("Int", "Int"),
            ("Float", "Float"),
            ("Duration", "Duration"),
            ("list(String)", "List"),
            ("map(String)", "Map"),
            ("struct { key: String }", "Struct"),
        ] {
            let source = format!(
                "arguments {{ items: list({ty}) }}\nlet rs = for x in items {{ mock.test.resource {{ name = 'constant' }} }}"
            );
            let parsed = parse(&source, &context).unwrap();
            let schemas = crate::schema::SchemaRegistry::new();
            let buffer = crate::config_loader::load_buffer_configuration(
                &parsed,
                &schemas,
                &context,
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            );
            let tree = crate::parser::AnalysisTree::try_from(buffer.parsed()).unwrap();
            let messages = crate::validation::validate_for_iterable_types(&tree, &context)
                .iter()
                .map(|finding| finding.detail().to_string())
                .collect::<Vec<_>>();
            let expected = format!(
                "Element type {label} cannot be a value key. Rewrite as strings or use `for (i, x) in ...`."
            );
            assert!(
                messages.iter().any(|message| message == &expected),
                "{ty}: {messages:?}"
            );
        }
    }

    #[test]
    fn for_value_keys_all_authored_iterable_types() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        for (element_type, values, label) in [
            ("Bool", "[]", "Bool"),
            ("String | Int", "['only-strings']", "Int"),
        ] {
            for deferred in [false, true] {
                let source = if deferred {
                    format!(
                        "arguments {{ items: list({element_type}) }}\nlet rs = for x in items {{ mock.test.resource {{ name = 'constant' }} }}"
                    )
                } else {
                    format!(
                        "fn typed_items(): list({element_type}) {{ {values} }}\nlet items = typed_items()\nlet rs = for x in items {{ mock.test.resource {{ name = 'constant' }} }}"
                    )
                };
                let parsed = parse(&source, &context).unwrap();
                let schemas = crate::schema::SchemaRegistry::new();
                let buffer = crate::config_loader::load_buffer_configuration(
                    &parsed,
                    &schemas,
                    &context,
                    crate::upstream_exports::UpstreamTypeSource::Unavailable,
                );
                let tree = crate::parser::AnalysisTree::try_from(buffer.parsed()).unwrap();
                let findings = crate::validation::validate_for_iterable_types(&tree, &context);
                let messages: Vec<_> = findings
                    .iter()
                    .map(|finding| finding.detail().to_string())
                    .collect();
                assert_eq!(
                    messages,
                    [format!(
                        "Element type {label} cannot be a value key. Rewrite as strings or use `for (i, x) in ...`."
                    )],
                    "deferred={deferred}"
                );
                let span = findings[0].location().span();
                assert_eq!(span.start_line(), if deferred { 2 } else { 3 });
            }
            for binding in ["for x", "for (_, x)"] {
                let source = format!(
                    "fn typed_items(): list({element_type}) {{ {values} }}\nlet items = typed_items()\n{binding} in items {{ mock.test.resource {{ name = 'constant' }} }}"
                );
                let parsed = parse(&source, &context).unwrap();
                let schemas = crate::schema::SchemaRegistry::new();
                let buffer = crate::config_loader::load_buffer_configuration(
                    &parsed,
                    &schemas,
                    &context,
                    crate::upstream_exports::UpstreamTypeSource::Unavailable,
                );
                let tree = crate::parser::AnalysisTree::try_from(buffer.parsed()).unwrap();
                assert!(
                    crate::validation::validate_for_iterable_types(&tree, &context).is_empty(),
                    "anonymous {binding}"
                );
            }
        }
    }

    #[test]
    fn for_value_keys_reject_literal_non_strings() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        for iterable in [
            "[1]",
            "[true]",
            "[1.25]",
            "[1h]",
            "[['a']]",
            "[{ key = 'a' }]",
            "[mock.Mode.example]",
        ] {
            let source = format!(
                "let rs = for x in {iterable} {{ mock.test.resource {{ name = 'constant' }} }}"
            );
            let error = parse(&source, &context).expect_err("only String elements can supply keys");
            assert!(
                error.element_diagnostic().is_some(),
                "key errors retain their declaration at construction"
            );
            assert_eq!(
                error.diagnostics(None, crate::parser::ParseDiagnosticStyle::Machine)[0].message(),
                "Element 1 must be a String. Rewrite as strings or use `for (i, x) in ...`.",
                "{iterable}"
            );
        }
    }

    #[test]
    fn for_value_keys_reject_protected_literal_member() {
        let error = parse("let rs = for x in ['a', secret('MEMBER_KEY_CANARY')] { mock.test.resource { name = x } }", &ProviderContext::new(crate::EnvironmentSnapshot::empty())).expect_err("all keys are admitted before any child");
        assert!(error.protected_failure().is_some());

        assert!(
            error.diagnostic_range().is_some(),
            "key errors retain their declaration at construction"
        );
        assert!(!format!("{error:?}").contains("MEMBER_KEY_CANARY"));
    }

    #[test]
    fn for_value_keys_reject_concrete_non_strings() {
        for item in [
            ExpandedConcreteValue::Bool(true),
            ExpandedConcreteValue::Int(7),
            ExpandedConcreteValue::Float(crate::FiniteF64::new(1.5).unwrap()),
            ExpandedConcreteValue::Duration(std::time::Duration::from_secs(10)),
            ExpandedConcreteValue::List(vec![]),
            ExpandedConcreteValue::Map(IndexMap::new()),
            ExpandedConcreteValue::enum_identifier("mock.Mode.example"),
            ExpandedConcreteValue::CanonicalEnum(
                crate::resource::CanonicalEnumValue::new_for_test(
                    TypeIdentity::new(Some("mock"), Vec::<String>::new(), "Mode"),
                    "example",
                ),
            ),
        ] {
            let error = expand_keys(&ExpandedValue::Concrete(ExpandedConcreteValue::List(vec![
                ExpandedValue::Concrete(item),
            ])))
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "Element 1 must be a String. Rewrite as strings or use `for (i, x) in ...`."
            );
        }
    }

    #[test]
    fn for_value_keys_reject_flagged_string() {
        let error = expand_keys(&ExpandedValue::Concrete(ExpandedConcreteValue::List(vec![
            ExpandedValue::Concrete(ExpandedConcreteValue::String(
                crate::resource::ValueString::diagnostic_sensitive("FLAGGED_KEY_CANARY"),
            )),
        ])))
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Protected values cannot be value keys. Use `for (i, x) in ...`."
        );
        assert!(!format!("{error:?}").contains("FLAGGED_KEY_CANARY"));
    }

    #[test]
    fn for_value_keys_whole_secret_rejected_before_apply() {
        let result = parse(
            "let rs = for x in secret(['WHOLE_KEY_CANARY']) { mock.test.resource { name = x } }",
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        let error = result
            .expect_err("whole protected iterable must fail before being retained as deferred");
        assert!(error.protected_failure().is_some());

        assert!(
            error.diagnostic_range().is_some(),
            "key errors retain their declaration at construction"
        );
        assert!(!format!("{error:?}").contains("WHOLE_KEY_CANARY"));
    }

    #[test]
    fn for_value_keys_string_list_admission() {
        let value = ExpandedValue::Concrete(ExpandedConcreteValue::StringList(vec![
            "b".into(),
            "a-b".into(),
        ]));
        assert_eq!(expand_keys(&value).unwrap(), ["rs.b", "rs['a-b']"]);
        let value = ExpandedValue::Concrete(ExpandedConcreteValue::StringList(vec![
            "a".into(),
            "a".into(),
        ]));
        assert_eq!(
            expand_keys(&value).unwrap_err().to_string(),
            "Elements 1 and 2 produce the same key. Use `for (i, x) in ...`."
        );
        let value = ExpandedValue::Concrete(ExpandedConcreteValue::StringList(vec![
            crate::resource::ValueString::diagnostic_sensitive("STRING_LIST_CANARY"),
        ]));
        let error = expand_keys(&value).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Protected values cannot be value keys. Use `for (i, x) in ...`."
        );
        assert!(!format!("{error:?}").contains("STRING_LIST_CANARY"));
    }
}

#[test]
fn for_value_keys_integer_subscript_diagnostic() {
    for iterable in ["['a']", "[]", "up.items"] {
        let source = format!(
            "let up = upstream_state {{ source = '../up' }}\nlet rs = for x in {iterable} {{ mock.test.Thing {{ name = x }} }}\nmock.test.Consumer {{ name = rs[0].name }}"
        );
        let error = parse(
            &source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("numeric access requires an indexed binding");
        assert_eq!(
            error.diagnostics(None, crate::parser::ParseDiagnosticStyle::Machine)[0].message(),
            "This loop is value-keyed; use a string subscript, or `for (i, x) in ...` for index addressing.",
            "{error}"
        );
        let span = error
            .diagnostic_range()
            .expect("the authored subscript has a span");
        let line = source.lines().last().unwrap();
        let start = line.find("[0]").unwrap() + 1;
        assert_eq!(
            (
                span.start_line,
                span.end_line,
                span.start_column,
                span.end_column
            ),
            (3, 3, start, start + 3),
            "the closing bracket belongs to the diagnostic: {error:?}",
        );
    }
}

#[test]
fn for_value_keys_bare_handle_hint() {
    for (pattern, iterable, example) in [
        ("x", "['a']", "rs['key'].<attribute>"),
        ("(i, x)", "['a']", "rs[0].<attribute>"),
        ("k, x", "({ a = 'a' })", "rs['key'].<attribute>"),
    ] {
        let source = format!(
            "let rs = for {pattern} in {iterable} {{ mock.test.Thing {{ name = x }} }}\nlet bad = length(rs)"
        );
        let error = parse(
            &source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("a loop is a structural handle");
        assert!(error.to_string().contains(example), "{error}");
    }
}

// The same fixtures feed the CLI and LSP directory tests.
#[allow(dead_code)]
#[path = "../../../carina-cli/tests/common/loop_dot_cases.rs"]
mod fn_body_loop_cases;

fn fn_body_dot_parse_paths(
    case: &fn_body_loop_cases::function_body::Case,
    check: impl FnMut(&ParsedFile, &str),
) {
    fn_body_dot_parse_spelling_paths(case, false, check);
}

fn fn_body_dot_parse_spelling_paths(
    case: &fn_body_loop_cases::function_body::Case,
    subscript: bool,
    mut check: impl FnMut(&ParsedFile, &str),
) {
    let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let directory = tempfile::tempdir().unwrap();
    case.write(directory.path(), subscript);
    let source = std::fs::read_to_string(directory.path().join("main.crn")).unwrap();
    check(&parse(&source, &config).unwrap(), "single-file");
    let parsed = crate::config_loader::parse_directory(
        &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
        &config,
    )
    .unwrap();
    check(&parsed, "directory");
}

#[test]
fn loop_dot_function_bodies_select_keyed_children() {
    let resource_name = |parsed: &ParsedFile| {
        parsed
            .resources
            .iter()
            .find(|r| r.binding.as_ref().is_some_and(|name| name.as_str() == "r"))
            .unwrap()
            .attributes["name"]
            .clone()
    };
    let mut failures = Vec::new();
    for row in ["1-1", "1-3", "1-6"] {
        for case in fn_body_loop_cases::function_body::cases(row) {
            let mut subscript_names = HashMap::new();
            if row != "1-6" {
                fn_body_dot_parse_spelling_paths(&case, true, |parsed, route| {
                    subscript_names.insert(route.to_owned(), resource_name(parsed));
                });
            }
            fn_body_dot_parse_paths(&case, |parsed, route| {
                let value = &parsed.user_functions["pick"].body.value;
                let Value::Deferred(DeferredValue::ResourceRef { path }) = value.as_value() else {
                    panic!(
                        "{}, {route}: expected selected child reference, got {value:?}",
                        case.label
                    );
                };
                if path.binding() != "children.a"
                    || path.attribute() != "name"
                    || !path.segments().is_empty()
                {
                    failures.push(format!("{}, {route}: binding {:?}, attribute {:?}, segments {:?}; expected children.a / name / []", case.label, path.binding(), path.attribute(), path.segments()));
                }
                if row != "1-6" {
                    crate::assert_differ_eq!(
                        resource_name(parsed),
                        subscript_names[route],
                        "{}, {route}: r.name must match the subscript spelling",
                        case.label
                    );
                }
            });
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn loop_dot_parameter_defaults_keep_main_unselected_references() {
    for case in fn_body_loop_cases::function_body::cases("2-1") {
        fn_body_dot_parse_paths(&case, |parsed, route| {
            let stored = parsed.user_functions["pick"].params[0]
                .default
                .as_ref()
                .unwrap();
            let resource = parsed
                .resources
                .iter()
                .find(|r| r.binding.as_ref().is_some_and(|name| name.as_str() == "r"))
                .unwrap();
            for value in [stored, &resource.attributes["name"]] {
                let Value::Deferred(DeferredValue::ResourceRef { path }) = value else {
                    panic!(
                        "{}, {route}: expected main's unselected default",
                        case.label
                    );
                };
                assert_eq!(path.binding(), "children", "{}, {route}", case.label);
                assert_eq!(path.attribute(), "a", "{}, {route}", case.label);
                assert_eq!(
                    path.segments(),
                    &[crate::resource::PathSegment::Field {
                        name: "name".into()
                    }],
                    "{}, {route}",
                    case.label
                );
            }
        });
    }
}

fn assert_fn_body_shadow_value(row: &str, expected: &str) {
    for case in fn_body_loop_cases::function_body::cases(row) {
        fn_body_dot_parse_paths(&case, |parsed, route| {
            let resource = parsed
                .resources
                .iter()
                .find(|r| r.binding.as_ref().is_some_and(|name| name.as_str() == "r"))
                .unwrap();
            crate::assert_differ_eq!(
                resource.attributes["name"],
                Value::Concrete(ConcreteValue::String(expected.into())),
                "{}, {route}",
                case.label
            );
        });
    }
}

#[test]
fn fn_body_dot_3_1_parameter_value_wins_in_single_file_and_directory() {
    assert_fn_body_shadow_value("3-1", "param");
}

#[test]
fn fn_body_dot_3_2_local_value_wins_in_single_file_and_directory() {
    assert_fn_body_shadow_value("3-2", "local");
}

#[test]
fn fn_body_dot_3_3_stored_default_stays_rooted_at_parameter() {
    for case in fn_body_loop_cases::function_body::cases("3-3") {
        fn_body_dot_parse_paths(&case, |parsed, route| {
            let value = parsed.user_functions["pick"].params[1]
                .default
                .as_ref()
                .unwrap();
            let Value::Deferred(DeferredValue::ResourceRef { path }) = value.as_value() else {
                panic!("{route}: expected parameter-rooted default, got {value:?}");
            };
            assert_eq!(path.binding(), "children", "{route}");
            assert_eq!(path.attribute(), "a", "{route}");
            assert_eq!(
                path.segments(),
                &[crate::resource::PathSegment::Field {
                    name: "name".into()
                }],
                "{route}"
            );
        });
    }
}

#[test]
fn loop_dot_non_loop_namespaced_references_keep_main_dependency_origins() {
    for expression in [
        "r.name",
        "r.tags['k']",
        "\"${r.name}\"",
        "r.name ?? 'fallback'",
    ] {
        let source = format!(
            "let r = mock.test.Source {{ name = 'source' tags = {{ k = 'tag' }} }}\nlet other = mock.test.Source {{ name = {expression} }}"
        );
        let parsed = parse(
            &source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let other = parsed
            .resources
            .iter()
            .find(|resource| {
                resource
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.as_str() == "other")
            })
            .unwrap();
        // Ordinary attribute references have reference origins. Bare-binding
        // origins belong to structural values, not namespaced attribute reads.
        assert!(
            other
                .dependencies
                .depends_on
                .binding_reference_origins()
                .is_empty(),
            "{expression}: {:?}",
            other.dependencies.depends_on.binding_reference_origins()
        );
        assert_eq!(
            other.dependencies.depends_on.reference_origins().len(),
            1,
            "{expression}"
        );
    }
}

#[test]
fn loop_dot_selects_the_key_before_the_resource_attribute() {
    for (pattern, iterable) in [("k, item", "({ name = 'x' })"), ("item", "['name']")] {
        for reader in ["children.name.name", "children['name'].name"] {
            let source = format!(
                "let children = for {pattern} in {iterable} {{ mock.test.Source {{ name = item }} }}\nlet other = mock.test.Source {{ name = {reader} }}"
            );
            let parsed = parse(
                &source,
                &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .unwrap();
            let other = parsed
                .resources
                .iter()
                .find(|resource| {
                    resource
                        .binding
                        .as_ref()
                        .is_some_and(|binding| binding.as_str() == "other")
                })
                .unwrap();
            let Value::Deferred(DeferredValue::ResourceRef { path }) = &other.attributes["name"]
            else {
                panic!("{reader}: expected a selected child reference");
            };
            assert_eq!(path.binding(), "children.name", "{reader}");
            assert_eq!(path.attribute(), "name", "{reader}");
            assert!(path.segments().is_empty(), "{reader}");
            assert!(
                path.reference_locations().is_some(),
                "{reader}: retain authored reference location"
            );
            let origins = other.dependencies.depends_on.reference_origins();
            assert_eq!(origins.len(), 1, "{reader}: dependency origin");
            let identity = origins[0].as_ref().identity();
            assert!(
                identity.binding_key().matches_name("children.name"),
                "{reader}"
            );
            assert_eq!(
                identity.source(),
                path.diagnostic_source_owned(),
                "{reader}: dependency location"
            );
        }
        for reader in ["children.name", "children['name']"] {
            let source = format!(
                "let children = for {pattern} in {iterable} {{ mock.test.Source {{ name = item }} }}\nlet other = mock.test.Source {{ name = {reader} }}"
            );
            let parsed = parse(
                &source,
                &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .unwrap();
            let other = parsed
                .resources
                .iter()
                .find(|resource| {
                    resource
                        .binding
                        .as_ref()
                        .is_some_and(|binding| binding.as_str() == "other")
                })
                .unwrap();
            let origins = other.dependencies.depends_on.binding_reference_origins();
            assert_eq!(origins.len(), 1, "{reader}: bare child dependency origin");
            assert_eq!(origins[0].detail().as_str(), "children.name", "{reader}");
            assert_eq!(
                origins[0].location().span().start_line(),
                2,
                "{reader}: bare child dependency location"
            );
        }
    }
}

#[test]
fn resource_slot_inventory_keeps_ready_pending_and_grouped_attributes() {
    use std::collections::BTreeSet;

    for (case, declaration, read) in [
        ("named", "let consumer = mock.test.Consumer", false),
        ("anonymous", "mock.test.Consumer", false),
        ("read", "let consumer = read mock.test.Consumer", true),
    ] {
        let source = format!(
            "let structural = mock.test.Source {{ name = 'source' }}\n\
             {declaration} {{\n\
               name = 'consumer'\n\
               settings {{ value = 'nested' }}\n\
               item {{ value = structural }}\n\
               item {{ value = 'ready' }}\n\
               comment = structural\n\
               directives {{ prevent_destroy = true }}\n\
             }}\n"
        );
        let parsed = parse(
            &source,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        let (actual, mut expected) = if read {
            let resource = parsed
                .data_sources
                .iter()
                .find(|resource| resource.id.resource_type == "test.Consumer")
                .expect("read consumer");
            assert!(resource.authored_slots.get("directives").is_ok(), "{case}");
            assert!(resource.attributes.get("comment").is_none(), "{case}");
            assert!(resource.attributes.get("item").is_none(), "{case}");
            (
                resource
                    .authored_slots
                    .iter()
                    .filter(|(_, slot)| slot.is_attribute_slot())
                    .map(|(name, _)| name.transport_identity().to_owned())
                    .collect::<BTreeSet<_>>(),
                resource.attributes.keys().cloned().collect::<BTreeSet<_>>(),
            )
        } else {
            let resource = parsed
                .resources
                .iter()
                .find(|resource| resource.id.resource_type == "test.Consumer")
                .expect("consumer");
            assert!(resource.authored_slots.get("directives").is_ok(), "{case}");
            assert!(resource.attributes.get("comment").is_none(), "{case}");
            assert!(resource.attributes.get("item").is_none(), "{case}");
            (
                resource
                    .authored_slots
                    .iter()
                    .filter(|(_, slot)| slot.is_attribute_slot())
                    .map(|(name, _)| name.transport_identity().to_owned())
                    .collect::<BTreeSet<_>>(),
                resource.attributes.keys().cloned().collect::<BTreeSet<_>>(),
            )
        };
        expected.extend(["comment".to_owned(), "item".to_owned()]);
        assert_eq!(
            actual, expected,
            "{case}: slots must cover materialized and pending attributes"
        );
        assert_eq!(
            actual,
            ["name", "settings", "item", "comment"]
                .map(str::to_owned)
                .into_iter()
                .collect(),
            "{case}"
        );
        assert!(!actual.contains("directives"), "{case}");
    }
}

#[test]
fn resource_directives_keep_their_admission_slot() {
    let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = parse(
        "let kept = mock.test.Resource { name = 'kept' directives { prevent_destroy = true } }",
        &context,
    )
    .unwrap();
    let slots = &parsed.resources[0].authored_slots;
    assert!(
        slots.get("directives").is_ok(),
        "metadata remains a conversion/admission input"
    );
    assert_eq!(slots.iter().count(), 2);
    assert_eq!(
        slots
            .iter()
            .filter(|(_, slot)| slot.is_attribute_slot())
            .map(|(name, _)| name.transport_identity())
            .collect::<Vec<_>>(),
        ["name"]
    );
    let schemas = crate::schema::SchemaRegistry::new();
    let syntax = crate::parser::retained::judge_expressions(
        &parsed,
        &schemas,
        &context,
        crate::upstream_exports::UpstreamTypeSource::Unavailable,
    );
    assert!(
        slots
            .get("directives")
            .unwrap()
            .source_judgement_in(&syntax)
            .is_ok(),
        "the directive judgement remains available"
    );
    let mut pending = parsed
        .parser_binding_metadata
        .syntax()
        .expressions()
        .roots()
        .iter()
        .collect::<Vec<_>>();
    let resource = loop {
        let node = pending.pop().expect("resource syntax is retained");
        if matches!(node.authored_kind(), retained::ExprKind::Resource { .. }) {
            break node;
        }
        pending.extend(node.authored_children());
    };
    assert_eq!(
        resource
            .authored_children()
            .iter()
            .filter_map(|child| match child.authored_kind() {
                retained::ExprKind::Sink { name } => Some(name.transport_identity()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["name", "directives"],
        "base authored-child inspection still includes directives",
    );
}

#[test]
fn authorized_attribute_pipes_keep_their_position_inside_parentheses() {
    for expression in [
        "true |> secret()",
        "(true |> secret())",
        "((true |> secret()))",
    ] {
        let parsed = parse(
            &format!("mock.test.resource {{ enabled = {expression} }}"),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        assert!(matches!(
            parsed.resources[0].attributes["enabled"],
            crate::resource::Value::Deferred(crate::resource::DeferredValue::Secret(_))
        ));
    }
}
