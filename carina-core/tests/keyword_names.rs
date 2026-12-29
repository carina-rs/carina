use std::collections::BTreeSet;
use std::path::Path;

use carina_core::formatter::{self, FormatConfig};
use carina_core::identifier::{
    AnonymousIdentityConflictPolicy, AnonymousIdentityError,
    compute_anonymous_identifiers_with_provider_configs,
};
use carina_core::keywords::KEYWORDS;
use carina_core::parser::{
    ParseDiagnosticStyle, ParseError, ParsedFile, ProviderContext, parse_file,
};
use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry};
use carina_core::value::{
    canonicalize_provider_configs_with_schemas, canonicalize_resources_with_schemas,
};

// Each placeholder is an authored name, even in bodies that are never evaluated.
const NAMED_FRAGMENTS: &[(&str, &str)] = &[
    ("let string", "let @ = 'x'\n"),
    (
        "let resource",
        "let @ = mock.test.resource { name = 'r' }\n",
    ),
    (
        "let read",
        "let @ = read mock.iam.Roles { name_regex = 'x' }\n",
    ),
    ("let use", "let @ = use { source = './m' }\n"),
    (
        "let module call",
        "let m = use { source = './m' }\nlet @ = m {}\n",
    ),
    ("let provider", "let @ = provider mock {}\n"),
    (
        "let upstream state",
        "let @ = upstream_state { source = './up' }\n",
    ),
    (
        "let wait",
        "let r = mock.test.resource { name = 'r' }\nlet @ = wait r { until = r.name == 'x' }\n",
    ),
    (
        "let for",
        "let @ = for item in ['x'] { mock.test.resource { name = 'r' } }\n",
    ),
    (
        "let if",
        "let @ = if true { mock.test.resource { name = 'r' } }\n",
    ),
    (
        "resource local",
        "mock.test.resource {\n  let @ = 'x'\n  name = 'r'\n}\n",
    ),
    (
        "nested block local",
        "mock.test.resource {\n  config {\n    let @ = 'x'\n    value = 'r'\n  }\n}\n",
    ),
    (
        "for local",
        "for item in [] {\n  let @ = 'x'\n  mock.test.resource { name = 'r' }\n}\n",
    ),
    (
        "if local",
        "if false {\n  let @ = 'x'\n  mock.test.resource { name = 'r' }\n}\n",
    ),
    (
        "else local",
        "if true { mock.test.resource { name = 'r' } } else {\n  let @ = 'x'\n  mock.test.resource { name = 's' }\n}\n",
    ),
    (
        "value if local",
        "let v = if false {\n  let @ = 'x'\n  'a'\n} else { 'b' }\n",
    ),
    ("fn local", "fn f() {\n  let @ = 'x'\n  'r'\n}\n"),
    (
        "for simple",
        "for @ in [] { mock.test.resource { name = 'r' } }\n",
    ),
    (
        "for indexed first",
        "for (@, _) in [] { mock.test.resource { name = 'r' } }\n",
    ),
    (
        "for indexed second",
        "for (_, @) in [] { mock.test.resource { name = 'r' } }\n",
    ),
    (
        "for map first",
        "for @, _ in ({ a = 'x' }) { mock.test.resource { name = 'r' } }\n",
    ),
    (
        "for map second",
        "for _, @ in ({ a = 'x' }) { mock.test.resource { name = 'r' } }\n",
    ),
    (
        "for expression binding",
        "let v = for (_, @) in [] { mock.test.resource { name = 'r' } }\n",
    ),
    ("fn name", "fn @(a: String) { 'x' }\n"),
    ("fn parameter", "fn f(@: String) { 'x' }\n"),
    ("fn second untyped parameter", "fn f(a, @) { 'x' }\n"),
    (
        "fn default parameter",
        "fn f(a: String, @: String = 'x') { 'r' }\n",
    ),
    ("argument", "arguments {\n  @: String\n}\n"),
    ("argument default", "arguments {\n  @: String = 'x'\n}\n"),
    (
        "argument block",
        "arguments {\n  @: String { description = 'label' default = 'x' }\n}\n",
    ),
    ("attribute", "attributes {\n  @ = 'x'\n}\n"),
    ("typed attribute", "attributes {\n  @: String = 'x'\n}\n"),
    ("export", "exports {\n  @ = 'x'\n}\n"),
    ("typed export", "exports {\n  @: String = 'x'\n}\n"),
];

const KEPT_FRAGMENTS: &[(&str, &str)] = &[
    ("map key", "let m = { @ = 'x' }\n"),
    ("map nested block", "let m = { @ { value = 'x' } }\n"),
    ("quoted map key", "let m = { '@' = 'x' }\n"),
    ("map field read", "let m = { '@' = 'x' }\nlet v = m.@\n"),
    ("resource attribute key", "mock.test.resource { @ = 'x' }\n"),
    (
        "nested block name",
        "mock.test.resource { @ { value = 'x' } }\n",
    ),
    ("provider attribute", "provider mock { @ = 'x' }\n"),
    (
        "module call argument",
        "let m = use { source = './m' }\nm { @ = 'x' }\n",
    ),
    (
        "first struct field",
        "arguments { cfg: struct { @: String, other: String } }\n",
    ),
    (
        "second struct field",
        "arguments { cfg: struct { other: String, @: String } }\n",
    ),
    (
        "list struct field",
        "arguments { cfg: list(struct { @: String }) }\n",
    ),
    (
        "fn parameter struct field",
        "fn f(cfg: struct { @: String }) { 'x' }\n",
    ),
    (
        "nested struct field",
        "arguments { cfg: struct { inner: struct { @: String } } }\n",
    ),
];

const REFERENCED_FRAGMENTS: &[(&str, &str)] = &[
    (
        "wait target",
        "let r = mock.test.resource { name = 'r' }\nlet v = wait @ { until = r.name == 'x' }\n",
    ),
    ("provider kind", "provider @ {}\n"),
    ("provider expression kind", "let p = provider @ {}\n"),
    ("backend kind", "backend @ {}\n"),
];

fn reserved_words() -> impl Iterator<Item = &'static str> {
    KEYWORDS
        .iter()
        .map(|(word, _)| *word)
        .chain(["true", "false"])
}

fn expected_rules(message: &str) -> BTreeSet<&str> {
    assert!(!message.contains("declared_name"), "{message}");
    assert!(!message.contains("reserved"), "{message}");
    message
        .strip_prefix("expected ")
        .expect("ordinary syntax error")
        .split([',', ' '])
        .filter(|rule| !rule.is_empty() && *rule != "or")
        .collect()
}

fn parse(source: &str) -> Result<ParsedFile, ParseError> {
    parse_file(
        source,
        Path::new("keyword-names.crn"),
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
}

#[test]
fn unknown_provider_hints_only_suggest_declarable_names() {
    for (name, expected) in [
        (
            "validation",
            "directives.provider: `validation` is not a known provider instance.",
        ),
        (
            "regional",
            "directives.provider: `regional` is not a known provider instance. Declare it with `let regional = provider <kind> { ... }`.",
        ),
    ] {
        let source = format!(
            "provider mock {{}}\nmock.test.resource {{ name = 'r' directives {{ provider = {name} }} }}\n"
        );
        let parsed = parse(&source).unwrap();
        let tree = carina_core::parser::AnalysisTree::try_from_file(&parsed).unwrap();
        let findings = carina_core::parser::check_provider_instance_routing(&tree);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].detail().to_string(), expected);
    }
}

fn loop_binding_suggestion(source: &str, schemas: &SchemaRegistry) -> String {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("main.crn"), source).unwrap();
    std::fs::create_dir(root.path().join("val")).unwrap();
    std::fs::write(
        root.path().join("val/main.crn"),
        "arguments { n: String }\nlet leaf = mock.test.Leaf { name = n }\n",
    )
    .unwrap();
    let path = carina_core::paths::ResolvedPath::new(root.path()).unwrap();
    let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let mut expanded =
        carina_core::validation::deferred_types::with_session_for_test(&context, |session| {
            let parsed = carina_core::config_loader::parse_directory(&path, &context).unwrap();
            carina_core::module_resolver::resolve_modules_providerless(
                parsed,
                &path,
                session,
                carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .unwrap()
        })
        .into_expanded(schemas, &context)
        .unwrap();
    let providers =
        canonicalize_provider_configs_with_schemas(&expanded.providers, &|_| None).unwrap();
    let resources = canonicalize_resources_with_schemas(&mut expanded.resources, schemas).unwrap();
    let error = compute_anonymous_identifiers_with_provider_configs(
        resources,
        &providers,
        schemas,
        AnonymousIdentityConflictPolicy::RejectAttributeDerived,
        &|_| Vec::new(),
    )
    .expect_err("unbound duplicate loop identities must suggest a binding");
    assert!(matches!(error, AnonymousIdentityError::Loop(_)), "{error}");
    error.to_string()
}

fn check_loop_binding_suggestion(source: &str, schemas: &SchemaRegistry, expected: &str) {
    let rendered = loop_binding_suggestion(source, schemas);
    let (_, suggestion) = rendered
        .split_once("state addresses:\n\n")
        .expect("loop error includes a suggested rewrite");
    let (rewrite, moved) = suggestion
        .split_once("\n\nmoved {")
        .expect("loop rewrite includes state migrations");
    assert!(
        rewrite.starts_with(&format!("let {expected} = for (_, x)")),
        "{rendered}",
    );
    let destinations: Vec<_> = moved
        .lines()
        .filter_map(|line| line.trim().strip_prefix("to = "))
        .collect();
    assert!(!destinations.is_empty(), "{rendered}");
    for destination in destinations {
        let (_, address) = destination.split_once(' ').expect("typed moved target");
        assert!(
            address.starts_with(&format!("'{expected}[")),
            "moved targets must use the suggested binding: {rendered}",
        );
    }
    let loop_start = source.find("for x in").unwrap();
    let rewritten = format!("{}{rewrite}\n", &source[..loop_start]);
    parse(&rewritten)
        .unwrap_or_else(|error| panic!("suggested binding must parse: {error}\n{rewritten}"));
}

#[test]
fn module_loop_binding_suggestions_are_parseable() {
    for (alias, occupied, expected) in [
        ("Validation", "", "validation_2"),
        ("Validation", "let validation_2 = 'taken'\n", "validation_3"),
        ("Network", "", "network"),
        ("network", "", "network_2"),
    ] {
        let source = format!(
            "let {alias} = use {{ source = './val' }}\n{occupied}\
             for x in ['a', 'a'] {{ {alias} {{ n = 'same' }} }}\n"
        );
        check_loop_binding_suggestion(&source, &SchemaRegistry::new(), expected);
    }
}

#[test]
fn resource_loop_binding_suggestions_are_parseable() {
    for (resource_type, occupied, expected) in [
        ("Validation", "", "validation_2"),
        ("Validation", "let validation_2 = 'taken'\n", "validation_3"),
        ("Vpc", "", "vpc"),
        ("Vpc", "let vpc = 'taken'\n", "vpc_2"),
    ] {
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            ResourceSchema::new(format!("test.{resource_type}"))
                .attribute(
                    AttributeSchema::optional("name", AttributeType::string())
                        .create_only()
                        .build(),
                )
                .validate()
                .unwrap(),
        );
        let source = format!(
            "{occupied}for x in ['a', 'a'] {{ mock.test.{resource_type} {{ name = 'same' }} }}\n"
        );
        check_loop_binding_suggestion(&source, &schemas, expected);
    }
}

fn without_whitespace(source: &str) -> String {
    source.chars().filter(|c| !c.is_whitespace()).collect()
}

fn position(source: &str, offset: usize) -> (usize, usize) {
    let prefix = &source[..offset];
    (
        prefix.bytes().filter(|byte| *byte == b'\n').count() + 1,
        prefix.rsplit('\n').next().unwrap().chars().count() + 1,
    )
}

fn check_keyword_failure(
    source: &str,
    word: &str,
    offset: usize,
    case: &str,
    failures: &mut Vec<String>,
) {
    let message = format!("`{word}` is a keyword and cannot be used as a name");
    let (line, column) = position(source, offset);
    let expected_range = (line, column, line, column + word.len());
    match parse(source) {
        Ok(_) => failures.push(format!(
            "{case}/{word}: canonical parser accepted {source:?}"
        )),
        Err(error) => {
            let diagnostics = error.diagnostics(None, ParseDiagnosticStyle::Machine);
            let messages: Vec<_> = diagnostics.iter().map(|d| d.message()).collect();
            let range = error.diagnostic_range().map(|range| {
                (
                    range.start_line,
                    range.start_column,
                    range.end_line,
                    range.end_column,
                )
            });
            let diagnostic_ranges: Vec<_> = diagnostics
                .iter()
                .map(|d| {
                    d.range()
                        .map(|r| (r.start_line, r.start_column, r.end_line, r.end_column))
                })
                .collect();
            if messages != [message.as_str()]
                || range != Some(expected_range)
                || diagnostic_ranges != [Some(expected_range)]
            {
                failures.push(format!(
                    "{case}/{word}: canonical parser expected {message:?} at {expected_range:?}, got {messages:?} at {range:?}, diagnostic ranges {diagnostic_ranges:?}\n{source}"
                ));
            }
        }
    }
    match formatter::format(source, &FormatConfig::default()) {
        Ok(output) => failures.push(format!(
            "{case}/{word}: formatter accepted {source:?}, returned {output:?}"
        )),
        Err(error) => {
            // FormatParseError currently exposes only the start coordinates.
            if error.message != message || (error.line, error.column) != (line, column) {
                failures.push(format!(
                    "{case}/{word}: formatter expected {message:?} at {line}:{column}, got {error:?}\n{source}"
                ));
            }
        }
    }
}

fn check_no_keyword_error(source: &str, case: &str, failures: &mut Vec<String>) {
    if let Err(error) = parse(source)
        && error
            .diagnostics(None, ParseDiagnosticStyle::Machine)
            .iter()
            .any(|d| {
                d.message()
                    .contains("is a keyword and cannot be used as a name")
            })
    {
        failures.push(format!("{case}: unexpected keyword error: {error}"));
    }
}

fn check_preserved(source: &str, case: &str, failures: &mut Vec<String>) {
    check_no_keyword_error(source, case, failures);
    match formatter::format(source, &FormatConfig::default()) {
        Err(error) => failures.push(format!("{case}: formatter failed: {error}\n{source}")),
        Ok(output) => {
            if without_whitespace(&output) != without_whitespace(source) {
                failures.push(format!(
                    "{case}: formatter changed non-whitespace characters\nbefore: {source:?}\nafter: {output:?}"
                ));
            }
            match formatter::format(&output, &FormatConfig::default()) {
                Ok(second) if second == output => {}
                second => failures.push(format!(
                    "{case}: formatter is not idempotent: {output:?} -> {second:?}"
                )),
            }
            if parse(source).is_ok() != parse(&output).is_ok() {
                failures.push(format!(
                    "{case}: formatting changed canonical parser acceptance\nbefore: {source:?}\nafter: {output:?}"
                ));
            }
            check_no_keyword_error(&output, case, failures);
        }
    }
}

#[test]
fn keyword_names_are_rejected_at_every_authored_name() {
    let mut failures = Vec::new();
    for word in reserved_words() {
        for &(case, fragment) in NAMED_FRAGMENTS {
            let offset = fragment.find('@').unwrap();
            let source = fragment.replace('@', word);
            check_keyword_failure(&source, word, offset, case, &mut failures);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn ordinary_syntax_errors_preserve_expected_rule_sets() {
    type SyntaxErrorCase<'a> = (&'a str, Option<&'a str>, (usize, usize), &'a [&'a str]);

    // Canonical positions and rule sets are those on main. Formatter errors
    // must match a non-keyword-prefixed control, allowing for name length.
    // A missing parameter colon is accepted by the formatter's permissive
    // fn_params_content, so that case exercises only the canonical parser.
    let cases: &[SyntaxErrorCase<'_>] = &[
        (
            "let = 'x'",
            Some("let = 'x'"),
            (1, 5),
            &["discard_pattern", "identifier"],
        ),
        (
            "exports {\n  = 'x'\n}",
            Some("exports {\n  = 'x'\n}"),
            (2, 3),
            &["identifier"],
        ),
        (
            "arguments {\n  : String\n}",
            Some("arguments {\n  : String\n}"),
            (2, 3),
            &["require_keyword", "identifier"],
        ),
        (
            "fn (a) { a }",
            Some("fn (a) { a }"),
            (1, 4),
            &["identifier"],
        ),
        (
            "let index 'x'",
            Some("let zz 'x'"),
            (1, 5),
            &["discard_pattern"],
        ),
        ("fn format a", Some("fn zz a"), (1, 1), &["file"]),
        ("fn f(input String) { 'x' }", None, (1, 1), &["file"]),
        (
            "exports {\n  index 'x'\n}",
            Some("exports {\n  zz 'x'\n}"),
            (2, 3),
            &["exports_param", "module_call_arg"],
        ),
        (
            "attributes { input }",
            Some("attributes { zz }"),
            (1, 14),
            &["attributes_param", "module_call_arg"],
        ),
        (
            "arguments {\n input String\n}",
            Some("arguments {\n zz String\n}"),
            (2, 2),
            &["require_keyword", "arguments_param", "module_call_arg"],
        ),
        (
            "mock.test.resource {\n  let index 'x'\n}",
            Some("mock.test.resource {\n  let zz 'x'\n}"),
            (2, 3),
            &["block_content"],
        ),
        (
            "for item in [] {\n  let input 'x'\n}",
            Some("for item in [] {\n  let zz 'x'\n}"),
            (2, 3),
            &["for_body"],
        ),
        (
            "let in 'x'",
            Some("let zz 'x'"),
            (1, 5),
            &["discard_pattern"],
        ),
    ];

    for &(source, formatter_control, parser_position, parser_rules) in cases {
        let error = parse(source).unwrap_err();
        let diagnostics = error.diagnostics(None, ParseDiagnosticStyle::Machine);
        assert_eq!(diagnostics.len(), 1, "{source}: {error}");
        let range = error.diagnostic_range().expect("syntax error position");
        assert_eq!(
            (range.start_line, range.start_column),
            parser_position,
            "canonical parser: {source}"
        );
        assert_eq!(diagnostics[0].range(), Some(range), "{source}: {error}");
        let message = diagnostics[0]
            .message()
            .strip_prefix("Syntax error: ")
            .expect("ordinary parser syntax error");
        assert_eq!(
            expected_rules(message),
            parser_rules.iter().copied().collect(),
            "canonical parser: {source}"
        );

        if let Some(control) = formatter_control {
            let error = formatter::format(source, &FormatConfig::default()).unwrap_err();
            let control_error = formatter::format(control, &FormatConfig::default()).unwrap_err();
            for message in [&error.message, &control_error.message] {
                assert!(!message.contains("declared_name"), "{source}: {message}");
                assert!(!message.contains("reserved"), "{source}: {message}");
            }
            assert_eq!(
                (&error.message, error.line),
                (&control_error.message, control_error.line),
                "formatter: {source} versus {control}"
            );
        }
    }
}

#[test]
fn non_keyword_names_are_preserved_at_every_authored_name() {
    let mut failures = Vec::new();
    for word in [
        "zz", "letter", "format", "index", "input", "Let", "struct", "list", "map", "id",
    ] {
        for &(case, fragment) in NAMED_FRAGMENTS {
            let source = fragment.replace('@', word);
            // Only `fn map(...)` collides with a builtin. All other control
            // names must pass the canonical parser, including dead bodies.
            let builtin_collision = case == "fn name" && word == "map";
            match parse(&source) {
                Ok(_) if builtin_collision => failures.push(format!(
                    "{case}/{word}: canonical parser accepted a builtin function collision"
                )),
                Ok(_) => {}
                Err(error)
                    if builtin_collision
                        && error
                            .to_string()
                            .contains("function 'map' shadows a built-in function") => {}
                Err(error) => failures.push(format!(
                    "{case}/{word}: canonical parser rejected a control name: {error}\n{source}"
                )),
            }
            check_preserved(&source, &format!("{case}/{word}"), &mut failures);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn keyword_keys_blocks_and_struct_fields_are_preserved() {
    let mut failures = Vec::new();
    for word in reserved_words().chain(["struct", "list", "map", "id"]) {
        for &(case, fragment) in KEPT_FRAGMENTS {
            check_preserved(
                &fragment.replace('@', word),
                &format!("{case}/{word}"),
                &mut failures,
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn keyword_references_are_preserved_without_a_keyword_name_error() {
    let mut failures = Vec::new();
    for word in reserved_words() {
        for &(case, fragment) in REFERENCED_FRAGMENTS {
            check_preserved(
                &fragment.replace('@', word),
                &format!("{case}/{word}"),
                &mut failures,
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn keyword_name_ranges_use_authored_lines_after_a_heredoc() {
    let mut failures = Vec::new();
    for word in reserved_words() {
        let fragment = "let text = <<EOF\nfirst line\nsecond line\nEOF\nlet @ = 'x'\n";
        check_keyword_failure(
            &fragment.replace('@', word),
            word,
            fragment.find('@').unwrap(),
            "after heredoc",
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn keyword_name_errors_report_the_first_bad_name() {
    let mut failures = Vec::new();
    for word in reserved_words() {
        let fragment = "let @ = 'x'\nfn let() { 'y' }\n";
        check_keyword_failure(
            &fragment.replace('@', word),
            word,
            fragment.find('@').unwrap(),
            "first of two bad names",
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn earlier_file_syntax_errors_take_precedence_over_keyword_names() {
    let mut failures = Vec::new();
    for word in reserved_words() {
        let source = format!("let broken = ]\nlet {word} = 'x'\n");
        match parse(&source) {
            Ok(_) => failures.push(format!("canonical parser accepted {source:?}")),
            Err(error) => {
                let diagnostics = error.diagnostics(None, ParseDiagnosticStyle::Machine);
                if diagnostics.len() != 1
                    || !diagnostics[0].message().starts_with("Syntax error")
                    || error
                        .diagnostic_range()
                        .is_none_or(|range| range.start_line != 1)
                {
                    failures.push(format!(
                        "{word}: expected earlier syntax error, got {error:?}"
                    ));
                }
            }
        }
        match formatter::format(&source, &FormatConfig::default()) {
            Ok(_) => failures.push(format!("formatter accepted {source:?}")),
            Err(error) => {
                if error.line != 1
                    || error
                        .message
                        .contains("is a keyword and cannot be used as a name")
                {
                    failures.push(format!(
                        "{word}: expected earlier formatter syntax error, got {error:?}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
