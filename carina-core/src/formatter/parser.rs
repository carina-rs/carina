//! Pest parser for the formatter grammar

use pest::Parser;
use pest_derive::Parser;

#[derive(Parser)]
#[grammar = "parser/names.pest"]
#[grammar = "formatter/carina_fmt.pest"]
struct CarinaFmtParser;

/// Error type for format parsing
#[derive(Debug)]
pub struct FormatParseError {
    pub message: String,
    pub line: usize,
    pub column: usize,
}

impl std::fmt::Display for FormatParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Parse error at {}:{}: {}",
            self.line, self.column, self.message
        )
    }
}

impl std::error::Error for FormatParseError {}

impl FormatParseError {
    fn from_syntax(err: pest::error::Error<Rule>, source: &str) -> Self {
        let end = match err.location {
            pest::error::InputLocation::Pos(byte) => byte,
            pest::error::InputLocation::Span((_, end)) => end,
        };
        assert!(
            end <= source.len(),
            "formatter admission requires the complete source"
        );
        let (line, column) = match err.line_col {
            pest::error::LineColLocation::Pos((l, c)) => (l, c),
            pest::error::LineColLocation::Span((l, c), _) => (l, c),
        };
        FormatParseError {
            message: err.variant.message().to_string(),
            line,
            column,
        }
    }
}

/// Parse source code for formatting
#[cfg(test)]
pub fn parse(source: &str) -> Result<pest::iterators::Pairs<'_, Rule>, FormatParseError> {
    parse_rule(Rule::file, source, None)
}

// The private derived parser is used only here. Reserved names are rejected
// from declared_name pairs before the tree reaches the CST or comment writer.
fn parse_rule<'a>(
    rule: Rule,
    source: &'a str,
    positions: Option<&crate::heredoc::PreprocessResult>,
) -> Result<pest::iterators::Pairs<'a, Rule>, FormatParseError> {
    let pairs = CarinaFmtParser::parse(rule, source)
        .map_err(|error| FormatParseError::from_syntax(error, source))?;
    if let Some((name, keyword)) = pairs
        .clone()
        .flatten()
        .filter(|pair| pair.as_rule() == Rule::declared_name)
        .find_map(|pair| {
            crate::keywords::ReservedName::parse(pair.as_str()).map(|keyword| (pair, keyword))
        })
    {
        let (line, column) = positions.map_or_else(
            || name.as_span().start_pos().line_col(),
            |positions| {
                let position = positions.original_position(name.as_span().start());
                (position.line(), position.column())
            },
        );
        return Err(FormatParseError {
            message: keyword.name_error_message(),
            line,
            column,
        });
    }
    Ok(pairs)
}

#[cfg(test)]
pub(super) fn parse_rule_for_test(
    rule: Rule,
    source: &str,
) -> Result<pest::iterators::Pairs<'_, Rule>, FormatParseError> {
    parse_rule(rule, source, None)
}

/// Reject every canonical syntax error before formatting.
/// Consult the authored source so heredoc preprocessing cannot shift its position.
pub(super) fn parse_preprocessed(
    source: &crate::heredoc::PreprocessResult,
) -> Result<pest::iterators::Pairs<'_, Rule>, FormatParseError> {
    let syntax = crate::parser::preprocess_file(source.authored_source())
        .and_then(|file| file.parse().map(|_| ()));
    if let Err(error) = syntax {
        let range = error.diagnostic_range().expect("syntax error range");
        return Err(FormatParseError {
            message: error
                .diagnostics(None, crate::parser::ParseDiagnosticStyle::Machine)
                .into_iter()
                .next()
                .expect("one syntax diagnostic")
                .message()
                .to_owned(),
            line: range.start_line,
            column: range.start_column,
        });
    }
    parse_rule(Rule::file, source.transformed_source(), Some(source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formatter::{FormatConfig, format};

    #[test]
    fn format_rejects_canonical_syntax_errors() {
        for (case, source) in [
            ("missing colon", "fn f(input String) { 'x' }"),
            ("missing comma", "fn f(a b) { a }"),
            ("duplicate comma", "fn f(a,,b) { a }"),
            ("trailing comma", "fn f(a,) { a }"),
            (
                "after heredoc",
                "let text = <<EOF\nfirst\nsecond\nEOF\nfn f(input String) { 'x' }\n",
            ),
            ("protected file", "fn f(input String) { secret('CANARY') }"),
            ("empty function body", "fn f() {}"),
            ("empty if body", "if true {}"),
            ("empty for body", "for x in xs {}"),
            (
                "for body with only a let binding",
                "for x in xs { let a = x }",
            ),
            ("if body with only a let binding", "if true { let a = 1 }"),
            (
                "function body with only a let binding",
                "fn f() { let a = 1 }",
            ),
        ] {
            let error = format(source, &FormatConfig::default()).expect_err(case);
            let preprocessed = crate::heredoc::preprocess_heredocs(source).unwrap();
            parse(preprocessed.transformed_source())
                .expect("the formatter grammar must accept the regression fixture");
            let canonical_error = crate::parser::preprocess_file(source)
                .and_then(|file| file.parse().map(|_| ()))
                .expect_err("the canonical parser must reject the regression fixture");
            let range = canonical_error.diagnostic_range().unwrap();
            let message = canonical_error
                .diagnostics(None, crate::parser::ParseDiagnosticStyle::Machine)
                .into_iter()
                .next()
                .unwrap()
                .message()
                .to_owned();

            assert_eq!(error.message, message, "{case}");
            assert_eq!(
                (error.line, error.column),
                (range.start_line, range.start_column),
                "{case}"
            );
            if case == "after heredoc" {
                assert_eq!(error.line, 5, "{case}");
            }
            assert!(!error.message.contains("CANARY"), "{case}: {error}");
        }
    }

    #[test]
    fn format_accepts_corrected_typed_parameter_and_is_idempotent() {
        let source = "fn f(input: String) { 'x' }";
        crate::parser::preprocess_file(source)
            .and_then(|file| file.parse().map(|_| ()))
            .expect("the corrected parameter must parse");
        let config = FormatConfig::default();
        let formatted = format(source, &config).unwrap();
        assert_eq!(formatted, "fn f(input: String) {\n  'x'\n}\n");
        assert_eq!(format(&formatted, &config).unwrap(), formatted);
    }

    #[test]
    fn formatter_admission_rejects_reserved_names_without_the_semantic_parser() {
        for word in crate::keywords::KEYWORDS
            .iter()
            .map(|(word, _)| *word)
            .chain(["true", "false"])
        {
            for (rule, source, column) in [
                (Rule::declared_name, word.to_owned(), 1),
                (Rule::fn_param, format!("{word}: String"), 1),
                (Rule::file, format!("let {word} = 'x'\n"), 5),
            ] {
                let error = parse_rule_for_test(rule, &source).unwrap_err();
                assert_eq!(
                    error.message,
                    crate::keywords::ReservedName::parse(word)
                        .unwrap()
                        .name_error_message(),
                );
                assert_eq!((error.line, error.column), (1, column));
            }
        }
    }

    #[test]
    fn formatter_pest_errors_have_no_source_free_conversion() {
        trait AmbiguousIfFrom<A> {
            fn check() {}
        }
        impl<T> AmbiguousIfFrom<()> for T {}
        struct ViaFrom;
        impl<T: From<pest::error::Error<Rule>>> AmbiguousIfFrom<ViaFrom> for T {}
        let _ = <FormatParseError as AmbiguousIfFrom<_>>::check;
    }

    #[test]
    fn test_parse_simple_provider() {
        let input = "provider aws {\n    region = aws.Region.ap_northeast_1\n}\n";
        let result = parse(input);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_with_comment() {
        let input = "# Header comment\nprovider aws {}\n";
        let result = parse(input);
        assert!(result.is_ok());
    }

    // Issue #904: The formatter grammar (carina_fmt.pest) is missing several
    // constructs that the main parser grammar (carina.pest) supports.
    // This causes `carina fmt --recursive` to fail on ~38 out of ~100 .crn files.

    #[test]
    fn issue_904_nested_block_in_resource_body() {
        // The formatter grammar's block_content only allows trivia | attribute,
        // but the main grammar also allows nested_block (identifier ~ "{" ~ ... ~ "}").
        // This affects files that use nested block syntax for List<Struct> fields
        // like security_group_ingress, directives, etc.
        let input = r#"awscc.ec2.SecurityGroup {
  vpc_id = "vpc-123"

  security_group_ingress {
    ip_protocol = "tcp"
    from_port   = 80
    to_port     = 80
  }
}
"#;

        let result = parse(input);
        assert!(
            result.is_ok(),
            "Nested block in resource body should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_904_nested_block_in_map_value() {
        // The formatter grammar's map_content only allows trivia | map_entry,
        // but the main grammar also allows nested_block inside maps.
        // This affects files like IAM role policies where `statement { ... }`
        // appears inside `assume_role_policy_document = { ... }`.
        let input = r#"awscc.iam.role {
  role_name_prefix = "test-"

  assume_role_policy_document = {
    version = "2012-10-17"
    statement {
      effect = "Allow"
      action = "sts:AssumeRole"
    }
  }
}
"#;

        let result = parse(input);
        assert!(
            result.is_ok(),
            "Nested block inside map value should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_904_directives_block_in_anonymous_resource() {
        // directives { ... } is a nested block inside a resource body.
        // Without nested_block support in block_content, this fails.
        let input = r#"awscc.s3.Bucket {
  bucket_name_prefix = "test-"

  directives {
    force_delete = true
  }
}
"#;

        let result = parse(input);
        assert!(
            result.is_ok(),
            "directives block in anonymous resource should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_904_namespaced_id_with_digit_segment() {
        // The formatter grammar's namespaced_id only allows identifier segments,
        // but the main grammar allows digit-only segments (ASCII_DIGIT+).
        // This affects VPN Gateway resources that use `Type.ipsec.1`.
        let input = r#"awscc.ec2.vpn_gateway {
  type = awscc.ec2.vpn_gateway.Type.ipsec.1
}
"#;

        let result = parse(input);
        assert!(
            result.is_ok(),
            "Namespaced ID with digit segment (ipsec.1) should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_904_multiple_nested_blocks_same_name() {
        // Multiple nested blocks with the same name (e.g., repeated ingress rules)
        // should be parsed as a list of blocks.
        let input = r#"awscc.ec2.SecurityGroup {
  group_description = "test"

  security_group_ingress {
    ip_protocol = "tcp"
    from_port   = 80
    to_port     = 80
  }

  security_group_ingress {
    ip_protocol = "tcp"
    from_port   = 443
    to_port     = 443
  }
}
"#;

        let result = parse(input);
        assert!(
            result.is_ok(),
            "Multiple nested blocks with same name should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_1175_index_access_syntax() {
        // Index access like a[0].b or a["key"].b should parse
        let input = r#"let x = items[0].name
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "Index access syntax should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_1175_string_index_access() {
        let input = r#"let x = config["key"].value
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "String index access should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_1175_for_expression() {
        // for expressions should parse
        let input = r#"let subnets = for (_, subnet) in subnets {
  awscc.ec2.Subnet {
    vpc_id = vpc.vpc_id
    cidr_block = subnet.cidr
  }
}
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "For expression should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_1175_for_indexed_binding() {
        let input = r#"let items = for (i, x) in list {
  awscc.ec2.Subnet {
    name = x
  }
}
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "For expression with indexed binding should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_1175_for_map_binding() {
        let input = r#"let items = for k, v in tags {
  awscc.ec2.Subnet {
    name = k
  }
}
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "For expression with map binding should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_1175_read_resource_expr() {
        let input = r#"let vpc = read awscc.ec2.Vpc {
  vpc_id = "vpc-123"
}
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "Read resource expression should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_1175_function_call_in_primary() {
        // function_call should be usable in primary position (not just in pipe)
        let input = r#"let x = concat(a, b)
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "Function call in primary position should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_3885_postfix_access_on_call_and_parenthesized_pipe() {
        let input = "let direct = split('/', role.arn)[1]\n\
                     let piped = (direct |> split(':'))[1]\n";
        let result = parse(input);
        assert!(
            result.is_ok(),
            "postfix access expressions should parse in the formatter, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_1175_chained_field_access() {
        // Multiple chained field accesses: a.b.c
        let input = r#"let x = vpc.details.id
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "Chained field access should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_3030_chained_index_then_field_after_namespaced_id() {
        // The formatter's grammar used to accept `binding.attr[idx]` but
        // reject `binding.attr[idx].field` — the same chained
        // index-then-field shape that #3026/#3027 enabled in the main
        // parser. Without this fix the pre-commit `carina fmt` hook
        // blocks anyone using the now-legal form (carina#3030).
        let input = r#"aws.route53.RecordSet {
  name = cert.domain_validation_options[0].resource_record_name
}
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "Chained index-then-field after namespaced_id should parse (carina#3030), got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_3030_multi_step_index_field_chain_after_namespaced_id() {
        // `binding.attr[i].sub[j].leaf` — multi-step chain after a
        // namespaced_id. Lock the shape down so future grammar tweaks
        // don't silently regress.
        let input = r#"let x = orgs.accounts[0].subnets[1].id
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "Multi-step chained access after namespaced_id should parse, got: {}",
            result.unwrap_err()
        );
    }

    #[test]
    fn issue_2504_let_binding_with_module_call_rhs() {
        // `let X = module_call { ... }` is accepted by the main parser
        // but rejected by the formatter parser. See carina-rs/carina#2504.
        let input = r#"let github = use {
  source = '../../../modules/github-oidc'
}

let github_actions_carina = github {
  github_repo         = 'carina-rs/infra'
  role_name           = 'github-actions-carina'
  managed_policy_arns = ['arn:aws:iam::aws:policy/AdministratorAccess']
}
"#;
        let result = parse(input);
        assert!(
            result.is_ok(),
            "let binding with module call RHS should parse, got: {}",
            result.unwrap_err()
        );
    }
}
