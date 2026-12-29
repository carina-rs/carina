//! Main formatting logic
//!
//! This module owns the public API (`format`, `needs_format`), the
//! [`Formatter`] state struct, the top-level
//! [`Formatter::format_file`] / [`Formatter::format_node`] dispatch, and
//! shared low-level helpers (`write*`, `is_*`, `format_default`,
//! `normalize_string_quotes`).
//!
//! Per-rule methods live in `formatter::rules::*`. Each submodule there
//! contributes additional `impl Formatter` blocks for one DSL topic
//! (resources, providers, attributes, expressions, values, functions,
//! modules). Rust supports multiple `impl` blocks for the same type
//! across files, so the public API is bit-identical to the pre-split
//! layout.

use super::config::FormatConfig;
use super::cst::{Cst, CstChild, CstNode, NodeKind, Trivia};
use super::cst_builder::build_cst;
use super::parser::{self, FormatParseError};
use crate::parser::{encode_string_literal, unescape_string};

/// Format a .crn file using only its source text and formatting options.
pub fn format(source: &str, config: &FormatConfig) -> Result<String, FormatParseError> {
    let preprocess_result =
        crate::heredoc::preprocess_heredocs(source).map_err(|e| FormatParseError {
            message: e.to_string(),
            line: 0,
            column: 0,
        })?;
    let pairs = parser::parse_preprocessed(&preprocess_result)?;
    let cst = build_cst(preprocess_result.transformed_source(), pairs);
    let formatter = Formatter::new(config.clone());
    let formatted = formatter.format(&cst);
    Ok(crate::heredoc::restore_heredocs(
        &formatted,
        preprocess_result.original_heredocs(),
    ))
}

/// Check if a file needs formatting
pub fn needs_format(source: &str, config: &FormatConfig) -> Result<bool, FormatParseError> {
    let formatted = format(source, config)?;
    Ok(formatted != source)
}

pub(in crate::formatter) struct Formatter {
    pub(in crate::formatter) config: FormatConfig,
    pub(in crate::formatter) output: String,
    pub(in crate::formatter) current_indent: usize,
    /// Stack of currently-open nested-block names. Top-of-stack is the
    /// immediate enclosing block (e.g. `"directives"`). Pushed in
    /// `format_nested_block`, popped after the body is emitted. Drives
    /// context-sensitive normalisation like alphabetical sort of
    /// `directives.depends_on` (#2872).
    pub(in crate::formatter) block_stack: Vec<String>,
    /// Stack of currently-open attribute keys. Top-of-stack is the
    /// attribute whose value is currently being formatted. Used by
    /// `format_list` to detect "this list is the value of `depends_on`
    /// inside `directives`" without parent pointers in the CST.
    pub(in crate::formatter) attr_stack: Vec<String>,
}

impl Formatter {
    fn new(config: FormatConfig) -> Self {
        Self {
            config,
            output: String::new(),
            current_indent: 0,
            block_stack: Vec::new(),
            attr_stack: Vec::new(),
        }
    }

    fn format(mut self, cst: &Cst) -> String {
        self.format_file(&cst.root);
        self.output
    }

    fn format_file(&mut self, node: &CstNode) {
        let mut prev_was_block = false;
        let mut pending_comments: Vec<&Trivia> = Vec::new();
        let mut blank_line_count = 0;

        for child in &node.children {
            match child {
                CstChild::Trivia(trivia) => match trivia {
                    Trivia::LineComment(_) | Trivia::BlockComment(_) => {
                        pending_comments.push(trivia);
                        blank_line_count = 0;
                    }
                    Trivia::Newline => {
                        blank_line_count += 1;
                    }
                    Trivia::Whitespace(_) => {
                        // Normalize whitespace
                    }
                },
                CstChild::Node(child_node) => {
                    // Add blank lines between blocks
                    if prev_was_block {
                        self.write_newlines(self.config.blank_lines_between_blocks);
                    }

                    // Write pending comments before the block
                    if !pending_comments.is_empty() {
                        for comment in pending_comments.drain(..) {
                            self.write_trivia(comment);
                            self.write_newline();
                        }
                        // Add blank line after comments if there was one in the original
                        if blank_line_count > 1 {
                            self.write_newline();
                        }
                    }

                    self.format_node(child_node);
                    prev_was_block = true;
                    blank_line_count = 0;
                }
                CstChild::Token(_) => {}
            }
        }

        // Write any remaining comments at end of file
        for comment in pending_comments {
            self.write_trivia(comment);
            self.write_newline();
        }

        // Ensure file ends with exactly one newline (trim extra trailing newlines)
        let trimmed = self.output.trim_end();
        self.output = format!("{}\n", trimmed);
    }

    pub(in crate::formatter) fn format_node(&mut self, node: &CstNode) {
        match node.kind {
            NodeKind::UseExpr => self.format_use_expr(node),
            NodeKind::BackendBlock => self.format_backend_block(node),
            NodeKind::ProviderBlock => self.format_provider_block(node),
            NodeKind::ArgumentsBlock => self.format_arguments_block(node),
            NodeKind::AttributesBlock => self.format_attributes_block(node),
            NodeKind::ExportsBlock => self.format_attributes_block(node), // same format as attributes
            NodeKind::LetBinding => self.format_let_binding(node),
            NodeKind::LocalBinding => self.format_let_binding(node),
            NodeKind::ModuleCall => self.format_module_call(node),
            NodeKind::ImportStateBlock => self.format_state_block(node, "import"),
            NodeKind::RemovedBlock => self.format_state_block(node, "removed"),
            NodeKind::MovedBlock => self.format_state_block(node, "moved"),
            NodeKind::RequireStatement => self.format_require_statement(node),
            NodeKind::ImportToAttr
            | NodeKind::ImportIdAttr
            | NodeKind::RemovedFromAttr
            | NodeKind::MovedFromAttr
            | NodeKind::MovedToAttr => self.format_state_block_attr(node),
            NodeKind::ResourceAddress => self.format_resource_address(node),
            NodeKind::AnonymousResource => self.format_anonymous_resource(node),
            NodeKind::ResourceExpr => self.format_resource_expr(node),
            NodeKind::ReadResourceExpr => self.format_read_resource_expr(node),
            NodeKind::UpstreamStateExpr => self.format_upstream_state_expr(node),
            NodeKind::ProviderExpr => self.format_provider_expr(node),
            NodeKind::FnDef => self.format_fn_def(node),
            NodeKind::FnParam => self.format_default(node),
            NodeKind::ForExpr => self.format_for_expr(node),
            NodeKind::IfExpr => self.format_if_expr(node),
            NodeKind::ElseClause => self.format_else_clause(node),
            NodeKind::Attribute => self.format_attribute(node, 0),
            NodeKind::NestedBlock => self.format_nested_block(node),
            NodeKind::ArgumentsParam => self.format_arguments_param(node, 0),
            NodeKind::ArgumentsParamBlock => self.format_arguments_param_block(node),
            NodeKind::ArgumentsParamAttr => self.format_arguments_param_attr(node, 0),
            NodeKind::AttributesParam => self.format_attributes_param(node, 0),
            NodeKind::ExportsParam => self.format_attributes_param(node, 0), // same format as attributes
            NodeKind::PipeExpr => self.format_pipe_expr(node),
            NodeKind::ComposeExpr => self.format_compose_expr(node),
            NodeKind::ValidateExpr => self.format_validate_expr(node),
            NodeKind::PostfixExpr | NodeKind::Primary => self.format_default(node),
            NodeKind::FunctionCall => self.format_function_call(node),
            NodeKind::VariableRef => self.format_variable_ref(node),
            NodeKind::SubscriptedId => self.format_subscripted_id(node),
            NodeKind::WaitExpr => self.format_wait_expr(node),
            NodeKind::List => self.format_list(node),
            NodeKind::Map => self.format_map(node),
            NodeKind::MapEntry => self.format_map_entry(node),
            NodeKind::TypeExpr => self.format_type_expr(node),
            _ => self.format_default(node),
        }
    }

    fn normalize_string_quotes(s: &str) -> String {
        if !s.starts_with('"') {
            return s.to_string();
        }
        let inner = &s[1..s.len() - 1];
        // Preserve authored layout for raw newlines, tabs, and other controls.
        // `encode_string_literal` remains the independent source-safety gate.
        if inner.contains(char::is_control) || Self::contains_interpolation(inner) {
            return s.to_string();
        }

        encode_string_literal(&unescape_string(inner)).unwrap_or_else(|| s.to_string())
    }

    fn contains_interpolation(s: &str) -> bool {
        let mut chars = s.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    chars.next();
                }
                '$' if chars.peek() == Some(&'{') => return true,
                _ => {}
            }
        }
        false
    }

    pub(in crate::formatter) fn write_token(&mut self, text: &str) {
        if text.starts_with('"') {
            self.write(&Self::normalize_string_quotes(text));
        } else {
            self.write(text);
        }
    }

    pub(in crate::formatter) fn format_default(&mut self, node: &CstNode) {
        for child in &node.children {
            match child {
                CstChild::Token(token) => {
                    self.write_token(&token.text);
                }
                CstChild::Node(n) => {
                    self.format_node(n);
                }
                CstChild::Trivia(trivia) => self.format_expression_trivia(trivia),
            }
        }
    }

    // Helper methods

    pub(in crate::formatter) fn write(&mut self, s: &str) {
        self.output.push_str(s);
    }

    pub(in crate::formatter) fn write_indent(&mut self) {
        let indent = self.config.indent_string().repeat(self.current_indent);
        self.output.push_str(&indent);
    }

    pub(in crate::formatter) fn write_newline(&mut self) {
        self.output.push('\n');
    }

    pub(in crate::formatter) fn write_newlines(&mut self, count: usize) {
        for _ in 0..count {
            self.write_newline();
        }
    }

    pub(in crate::formatter) fn write_trivia(&mut self, trivia: &Trivia) {
        match trivia {
            Trivia::LineComment(s) | Trivia::BlockComment(s) => self.write(s),
            Trivia::Newline => self.write_newline(),
            Trivia::Whitespace(s) => self.write(s),
        }
    }

    /// Preserve comments embedded in an expression while leaving whitespace
    /// normalization to the surrounding expression formatter.
    pub(in crate::formatter) fn format_expression_trivia(&mut self, trivia: &Trivia) {
        match trivia {
            Trivia::Whitespace(_) | Trivia::Newline => {}
            Trivia::BlockComment(comment) => {
                self.ensure_inline_space();
                self.write(comment);
                self.ensure_inline_space();
            }
            Trivia::LineComment(comment) => {
                self.ensure_inline_space();
                self.write(comment);
                if !self.output.ends_with('\n') {
                    self.write_newline();
                }
                self.write_continuation_indent();
            }
        }
    }

    fn write_continuation_indent(&mut self) {
        let indent = self
            .config
            .indent_string()
            .repeat(self.current_indent.saturating_add(1));
        self.output.push_str(&indent);
    }

    pub(in crate::formatter) fn write_binary_operator(&mut self, operator: &str) {
        let line_start = self.output.rfind('\n').map_or(0, |index| index + 1);
        let line_has_content = self.output[line_start..]
            .chars()
            .any(|ch| !matches!(ch, ' ' | '\t'));

        if line_has_content {
            while matches!(self.output.as_bytes().last(), Some(b' ' | b'\t')) {
                self.output.pop();
            }
            self.write(" ");
        }
        self.write(operator);
        self.write(" ");
    }

    fn ensure_inline_space(&mut self) {
        let line_start = self.output.rfind('\n').map_or(0, |index| index + 1);
        let line_has_content = self.output[line_start..]
            .chars()
            .any(|ch| !matches!(ch, ' ' | '\t'));
        if line_has_content && !matches!(self.output.as_bytes().last(), Some(b' ' | b'\t')) {
            self.write(" ");
        }
    }

    pub(in crate::formatter) fn is_identifier(&self, s: &str) -> bool {
        let mut chars = s.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    }

    /// Check if a token is a valid key (identifier or quoted string).
    pub(in crate::formatter) fn is_key_token(&self, s: &str) -> bool {
        self.is_identifier(s) || self.is_quoted_string(s)
    }

    fn is_quoted_string(&self, s: &str) -> bool {
        (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
            || (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r6_conversion_type_named_as_is_not_an_operator() {
        let config = FormatConfig::default();
        let source = "let value = ('ok' as as)\n";
        let formatted = format(source, &config).unwrap();
        assert_eq!(formatted, source);
        assert_eq!(format(&formatted, &config).unwrap(), source);
    }

    #[test]
    fn test_format_provider_block() {
        let input = "provider aws {\nregion=aws.Region.ap_northeast_1\n}";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(result.contains("provider aws {"));
        assert!(result.contains("  region = aws.Region.ap_northeast_1"));
    }

    #[test]
    fn test_format_preserves_comments() {
        let input = "# Header comment\nprovider aws {}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(result.contains("# Header comment"));
    }

    #[test]
    fn test_format_normalizes_indentation() {
        let input = "aws.s3.Bucket {\n    name = \"test\"\n}";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(result.contains("  name = 'test'"));
    }

    #[test]
    fn test_format_struct_type_canonical_spacing() {
        let input = "attributes {\n  config: struct{a: Int,b: String} = { a = 1, b = 'x' }\n}\n";
        let result = format(input, &FormatConfig::default()).unwrap();
        assert!(
            result.contains("struct { a: Int, b: String }"),
            "expected canonical struct spacing, got:\n{result}"
        );
    }

    #[test]
    fn test_format_struct_type_empty() {
        let input = "attributes {\n  x: struct{} = {}\n}\n";
        let result = format(input, &FormatConfig::default()).unwrap();
        assert!(
            result.contains("struct {}"),
            "expected `struct {{}}`, got:\n{result}"
        );
    }

    #[test]
    fn test_format_struct_type_nested_in_list_and_map() {
        let input =
            "attributes {\n  xs: list(struct{a: Int}) = []\n  m: map(struct{b: String}) = {}\n}\n";
        let result = format(input, &FormatConfig::default()).unwrap();
        assert!(
            result.contains("list(struct { a: Int })"),
            "expected list(struct {{ a: Int }}), got:\n{result}"
        );
        assert!(
            result.contains("map(struct { b: String })"),
            "expected map(struct {{ b: String }}), got:\n{result}"
        );
    }

    #[test]
    fn test_format_struct_type_field_is_itself_struct() {
        let input =
            "attributes {\n  outer: struct{inner:struct{x: Int}} = { inner = { x = 1 } }\n}\n";
        let result = format(input, &FormatConfig::default()).unwrap();
        assert!(
            result.contains("struct { inner: struct { x: Int } }"),
            "expected nested struct spacing, got:\n{result}"
        );
    }

    #[test]
    fn test_format_aligns_attributes() {
        let input = "aws.s3.Bucket {\nname = \"test\"\nversioning = true\n}";
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        // Both "=" should be at the same column
        let lines: Vec<&str> = result.lines().collect();
        let name_eq_pos = lines.iter().find(|l| l.contains("name")).unwrap().find('=');
        let vers_eq_pos = lines
            .iter()
            .find(|l| l.contains("versioning"))
            .unwrap()
            .find('=');

        assert_eq!(name_eq_pos, vers_eq_pos);
    }

    #[test]
    fn test_format_idempotent() {
        let input = "provider aws {\n  region = aws.Region.ap_northeast_1\n}\n";
        let config = FormatConfig::default();

        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();

        assert_eq!(first, second, "Formatting should be idempotent");
    }

    #[test]
    fn test_format_let_binding() {
        let input = "let bucket=aws.s3.Bucket {\nname=\"test\"\n}";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(result.contains("let bucket = aws.s3.Bucket {"));
    }

    #[test]
    fn test_format_let_discard_binding() {
        let config = FormatConfig::default();
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        for (rhs, head) in [
            ("'x'", "'x'"),
            ("mock.test.resource { name = 'r' }", "mock.test.resource {"),
            (
                "read mock.iam.Roles { name_regex = 'x' }",
                "read mock.iam.Roles {",
            ),
            ("use { source = './net' }", "use {"),
            ("net { name = 'n' }", "net {"),
        ] {
            let input = format!("let   _={rhs}\n");
            let result = format(&input, &config).unwrap();
            assert!(
                result.starts_with(&format!("let _ = {head}")),
                "discard binding and RHS head must stay on the same line for {rhs}:\n{result}"
            );
            crate::parser::parse(&result, &context).unwrap_or_else(|error| {
                panic!("formatted discard binding must parse for {rhs}: {error}\n{result}")
            });
            assert_eq!(format(&result, &config).unwrap(), result, "RHS: {rhs}");
        }
    }

    // Regression: `if cond { ... }` must keep the condition `cond` on
    // the same line as `if`, even when a module-call-shaped node sits in
    // an expression position. An earlier draft of the #2504 fix added
    // `module_call` to `primary`, which made `cond { body }` parse as a
    // module call inside the if condition — mangling the formatted
    // output. The shipped fix scopes module-call to the let-binding RHS.
    #[test]
    fn issue_2504_if_cond_with_block_body_unaffected() {
        let input =
            "let g = if cond {\n  github { repo = 'a' }\n} else {\n  github { repo = 'b' }\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("if cond {"),
            "if condition must stay on the `if` line. Got:\n{}",
            result
        );
        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "format must be idempotent");
    }

    #[test]
    fn issue_2504_let_binding_with_module_call_rhs_renders_inline() {
        // `let X = module_call { ... }` must format with the module name
        // on the same line as the `=`, not on its own indented line.
        let input =
            "let github = use {\n  source = './m'\n}\n\nlet g = github {\n  repo = 'r'\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(
            result.contains("let g = github {"),
            "Module-call RHS should render inline with `let X = name {{`. Got:\n{}",
            result
        );
        // Idempotence
        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "format must be idempotent");
    }

    #[test]
    fn test_needs_format() {
        let config = FormatConfig::default();

        let formatted = "provider aws {\n  region = aws.Region.ap_northeast_1\n}\n";
        assert!(!needs_format(formatted, &config).unwrap());

        let unformatted = "provider aws {\nregion=aws.Region.ap_northeast_1\n}";
        assert!(needs_format(unformatted, &config).unwrap());
    }

    #[test]
    fn test_format_map() {
        let input = "awscc.ec2.Vpc {\ntags = {Environment=\"dev\"Project=\"test\"}\n}";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        // Map should be formatted with entries on separate lines
        assert!(result.contains("tags = {"), "missing 'tags = {{'");
        assert!(
            result.contains("Environment = 'dev'"),
            "missing Environment"
        );
        // With alignment, Project has extra spaces to align with Environment
        assert!(
            result.contains("Project") && result.contains("= 'test'"),
            "missing Project"
        );
        // Map entries should be on separate lines (not all on one line)
        let lines: Vec<&str> = result.lines().collect();
        assert!(
            lines.iter().any(|l| l.contains("Environment")),
            "Environment should be on its own line"
        );
        assert!(
            lines.iter().any(|l| l.contains("Project")),
            "Project should be on its own line"
        );
    }

    #[test]
    fn test_format_map_aligns_entries() {
        let input = "awscc.ec2.Vpc {\ntags = {Environment=\"dev\"\nProject=\"test\"}\n}";
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        // Map entries should be aligned
        let lines: Vec<&str> = result.lines().collect();
        let env_eq_pos = lines
            .iter()
            .find(|l| l.contains("Environment"))
            .unwrap()
            .find('=');
        let proj_eq_pos = lines
            .iter()
            .find(|l| l.contains("Project"))
            .unwrap()
            .find('=');

        assert_eq!(env_eq_pos, proj_eq_pos);
    }

    #[test]
    fn test_format_map_idempotent() {
        let input = "awscc.ec2.Vpc {\n  tags = {\n    Environment = \"dev\"\n    Project = \"test\"\n  }\n}\n";
        let config = FormatConfig::default();

        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();

        assert_eq!(first, second, "Map formatting should be idempotent");
    }

    #[test]
    fn test_format_preserves_blank_lines_between_attributes() {
        let input = "awscc.ec2.Vpc {\n  name = \"test\"\n  cidr = \"10.0.0.0/16\"\n\n  tags = {\n    Env = \"dev\"\n  }\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        // Should preserve blank line before tags
        assert!(result.contains("cidr"), "should have cidr");
        assert!(result.contains("tags"), "should have tags");

        // Check that there's a blank line between cidr and tags
        let lines: Vec<&str> = result.lines().collect();
        let cidr_line = lines.iter().position(|l| l.contains("cidr")).unwrap();
        let tags_line = lines.iter().position(|l| l.contains("tags")).unwrap();

        // There should be an empty line between them (difference should be > 1)
        assert!(
            tags_line - cidr_line > 1,
            "Expected blank line between cidr and tags, but cidr is at line {} and tags at line {}",
            cidr_line,
            tags_line
        );
    }

    #[test]
    fn test_format_blank_lines_idempotent() {
        let input = "awscc.ec2.Vpc {\n  name = \"test\"\n\n  tags = {\n    Env = \"dev\"\n  }\n}\n";
        let config = FormatConfig::default();

        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();

        assert_eq!(first, second, "Blank line formatting should be idempotent");
    }

    #[test]
    fn test_format_aligns_within_groups_separated_by_blank_lines() {
        // Attributes before blank line should be aligned together
        // Attributes after blank line should be aligned separately
        let input =
            "awscc.ec2.Vpc {\nenable_dns_hostnames = true\nname = \"test\"\n\ntags = {}\n}\n";
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        let lines: Vec<&str> = result.lines().collect();

        // Find the = positions for each attribute
        let dns_line = lines
            .iter()
            .find(|l| l.contains("enable_dns_hostnames"))
            .unwrap();
        let name_line = lines.iter().find(|l| l.contains("name")).unwrap();
        let tags_line = lines.iter().find(|l| l.contains("tags")).unwrap();

        let dns_eq_pos = dns_line.find('=').unwrap();
        let name_eq_pos = name_line.find('=').unwrap();
        let tags_eq_pos = tags_line.find('=').unwrap();

        // dns and name should be aligned (same group)
        assert_eq!(dns_eq_pos, name_eq_pos, "dns and name should be aligned");

        // tags should NOT be aligned with dns/name (different group)
        assert_ne!(
            tags_eq_pos, dns_eq_pos,
            "tags should not be aligned with dns/name"
        );

        // tags should have minimal padding (just "tags = ")
        assert!(
            tags_line.trim().starts_with("tags ="),
            "tags should have minimal padding"
        );
    }

    #[test]
    fn test_format_empty_anonymous_resource_block() {
        // Empty anonymous resource block should be formatted on a single line
        let input = "awscc.ec2.internet_gateway {\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert_eq!(
            result, "awscc.ec2.internet_gateway {}\n",
            "Empty anonymous resource block should be on a single line, got: {:?}",
            result
        );
    }

    #[test]
    fn test_format_empty_let_binding_resource_block() {
        // Empty let binding resource block should be formatted on a single line
        let input = "let igw = awscc.ec2.internet_gateway {\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert_eq!(
            result, "let igw = awscc.ec2.internet_gateway {}\n",
            "Empty let binding resource block should be on a single line, got: {:?}",
            result
        );
    }

    #[test]
    fn test_format_nonempty_block_remains_multiline() {
        // Non-empty blocks should remain multi-line
        let input = "awscc.ec2.Vpc {\n  cidr_block = \"10.0.0.0/16\"\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert_eq!(
            result, "awscc.ec2.Vpc {\n  cidr_block = '10.0.0.0/16'\n}\n",
            "Non-empty block should remain multi-line, got: {:?}",
            result
        );
    }

    #[test]
    fn test_format_empty_block_idempotent() {
        // Formatting an already-formatted empty block should be idempotent
        let input = "let igw = awscc.ec2.internet_gateway {}\n";
        let config = FormatConfig::default();

        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();

        assert_eq!(first, second, "Empty block formatting should be idempotent");
        assert_eq!(
            first, "let igw = awscc.ec2.internet_gateway {}\n",
            "Empty block should stay on a single line"
        );
    }

    #[test]
    fn test_format_nested_block() {
        let input = r#"awscc.ec2.SecurityGroup {
  vpc_id = "vpc-123"

  security_group_ingress {
    ip_protocol = "tcp"
    from_port   = 80
    to_port     = 80
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(result.contains("security_group_ingress {"));
        assert!(result.contains("    ip_protocol = 'tcp'"));
        assert!(result.contains("    from_port"));
        assert!(result.contains("    to_port"));

        // Idempotency
        let second = format(&result, &config).unwrap();
        assert_eq!(
            result, second,
            "Nested block formatting should be idempotent"
        );
    }

    #[test]
    fn test_format_nested_block_in_map() {
        let input = r#"awscc.iam.role {
  assume_role_policy_document = {
    version = "2012-10-17"
    statement {
      effect = "Allow"
      action = "sts:AssumeRole"
    }
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(result.contains("statement {"));
        assert!(result.contains("effect = 'Allow'"));

        // Idempotency
        let second = format(&result, &config).unwrap();
        assert_eq!(
            result, second,
            "Nested block in map formatting should be idempotent"
        );
    }

    #[test]
    fn plain_format_preserves_block_syntax_byte_for_byte() {
        let input =
            "awscc.ec2.ipam {\n  operating_region {\n    region_name = 'ap-northeast-1'\n  }\n}\n";
        let formatted = format(input, &FormatConfig::default()).unwrap();

        assert_eq!(formatted.as_bytes(), input.as_bytes());
    }

    #[test]
    fn plain_format_preserves_multi_item_list_of_maps_in_nested_map() {
        let input = r#"awscc.s3.bucket {
  lifecycle_configuration = {
    rules = [{ id = "a" status = "Enabled" }, { id = "b" status = "Enabled" }]
  }
}
"#;
        let config = FormatConfig::default();
        let formatted = format(input, &config).unwrap();

        let expected = r#"awscc.s3.bucket {
  lifecycle_configuration = {
    rules = [{
      id     = 'a'
      status = 'Enabled'
    }, {
      id     = 'b'
      status = 'Enabled'
    }]
  }
}
"#;
        assert!(formatted.contains("rules = ["), "{formatted}");
        assert!(!formatted.contains("rules {"), "{formatted}");
        assert!(
            !formatted.contains("lifecycle_configuration {"),
            "{formatted}"
        );
        assert_eq!(formatted, expected);
        assert_eq!(format(&formatted, &config).unwrap(), formatted);
    }

    #[test]
    fn plain_format_preserves_list_of_maps_with_nested_map_attribute() {
        let input = r#"awscc.s3.bucket {
  bucket_encryption = { server_side_encryption_configuration = [{ bucket_key_enabled = true, server_side_encryption_by_default = { sse_algorithm = "AES256" } }] }
}
"#;
        let config = FormatConfig::default();
        let formatted = format(input, &config).unwrap();

        let expected = r#"awscc.s3.bucket {
  bucket_encryption = {
    server_side_encryption_configuration = [{
      bucket_key_enabled                = true
      server_side_encryption_by_default = {
        sse_algorithm = 'AES256'
      }
    }]
  }
}
"#;
        assert!(
            formatted.contains("server_side_encryption_configuration = ["),
            "{formatted}"
        );
        assert!(formatted.contains("bucket_encryption = {"), "{formatted}");
        for attribute in [
            "bucket_encryption",
            "server_side_encryption_configuration",
            "server_side_encryption_by_default",
        ] {
            assert!(
                !formatted.contains(&format!("{attribute} {{")),
                "{formatted}"
            );
        }
        assert_eq!(formatted, expected);
        assert_eq!(format(&formatted, &config).unwrap(), formatted);
    }

    #[test]
    fn test_format_attributes_without_type() {
        let input = "attributes {\nsecurity_group = sg.id\n}";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(
            result.contains("security_group = sg.id"),
            "Expected 'security_group = sg.id' in:\n{}",
            result
        );
    }

    #[test]
    fn test_format_attributes_mixed_typed_and_untyped() {
        let input = "attributes {\nvpc_id: awscc.ec2.VpcId = vpc.vpc_id\nsecurity_group = sg.id\n}";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        // Typed form (may have alignment padding)
        assert!(
            result.contains("vpc_id") && result.contains("awscc.ec2.VpcId = vpc.vpc_id"),
            "Expected typed form in:\n{}",
            result
        );
        assert!(
            result.contains("security_group = sg.id"),
            "Expected untyped form in:\n{}",
            result
        );
    }

    // Regression for #2641: untyped `attributes {}` entries should align
    // their `=` columns the same way resource attribute lists already do.
    #[test]
    fn issue_2641_attributes_block_aligns_equals_for_untyped_entries() {
        let input = "attributes {\n  role_arn = role.arn\n  role_name = role.role_name\n}\n";
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        let lines: Vec<&str> = result.lines().collect();
        let arn_eq = lines
            .iter()
            .find(|l| l.contains("role_arn"))
            .unwrap()
            .find('=');
        let name_eq = lines
            .iter()
            .find(|l| l.contains("role_name"))
            .unwrap()
            .find('=');

        assert_eq!(
            arn_eq, name_eq,
            "`=` columns must line up in `attributes {{}}` block. Got:\n{}",
            result
        );

        // Idempotence
        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "format must be idempotent");
    }

    // Same alignment guarantee for `exports {}`, which shares the
    // formatter path with `attributes {}` (NodeKind::ExportsBlock /
    // ExportsParam).
    #[test]
    fn issue_2641_exports_block_aligns_equals_for_untyped_entries() {
        let input = "exports {\n  role_arn = role.arn\n  role_name = role.role_name\n}\n";
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        let lines: Vec<&str> = result.lines().collect();
        let arn_eq = lines
            .iter()
            .find(|l| l.contains("role_arn"))
            .unwrap()
            .find('=');
        let name_eq = lines
            .iter()
            .find(|l| l.contains("role_name"))
            .unwrap()
            .find('=');

        assert_eq!(
            arn_eq, name_eq,
            "`=` columns must line up in `exports {{}}` block. Got:\n{}",
            result
        );

        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "format must be idempotent");
    }

    // Degenerate shapes for the new alignment path: zero and one
    // untyped entries. The guard's `align_to > 0` and `key_len <
    // align_to` checks must skip padding so neither shape crashes or
    // grows phantom whitespace.
    #[test]
    fn issue_2641_attributes_block_degenerate_shapes() {
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };

        // Empty block
        let empty = format("attributes {\n}\n", &config).unwrap();
        assert_eq!(format(&empty, &config).unwrap(), empty);

        // Single entry — no peer to align to, padding must be skipped.
        let single = format("attributes {\n  only_one = thing.value\n}\n", &config).unwrap();
        assert!(
            single.contains("only_one = thing.value"),
            "single-entry block should not gain phantom padding. Got:\n{}",
            single
        );
        assert_eq!(format(&single, &config).unwrap(), single);
    }

    // Mixed typed/untyped block: the new `!wrote_colon` guard in
    // `format_attributes_param` only adds padding when no `:` was
    // emitted, so typed entries still align at `:` (existing behavior)
    // while untyped entries align at `=` against the same `align_to`
    // (the longest key in the whole block).
    #[test]
    fn issue_2641_attributes_block_mixed_typed_and_untyped() {
        let input = "attributes {\n  vpc_id: awscc.ec2.VpcId = vpc.vpc_id\n  security_group = sg.id\n  role_arn = role.arn\n}\n";
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        let lines: Vec<&str> = result.lines().collect();
        let sg_eq = lines
            .iter()
            .find(|l| l.contains("security_group"))
            .unwrap()
            .find('=');
        let role_eq = lines
            .iter()
            .find(|l| l.contains("role_arn"))
            .unwrap()
            .find('=');

        assert_eq!(
            sg_eq, role_eq,
            "untyped `=` columns must line up across mixed block. Got:\n{}",
            result
        );

        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "format must be idempotent");
    }

    #[test]
    fn test_format_index_access() {
        let input = "let x = items[0].name\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("items[0].name"),
            "Expected index access in:\n{}",
            result
        );
    }

    #[test]
    fn test_format_string_index_access() {
        let input = "let x = config[\"key\"].value\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("config['key'].value"),
            "Expected string index access in:\n{}",
            result
        );
    }

    #[test]
    fn test_format_chained_index_then_field_after_namespaced_id() {
        // carina#3030: chained `[idx].field` continuation after a
        // dotted resource ref must round-trip through `carina fmt`.
        // Pre-fix the formatter parser rejected this with
        // "expected ... close_brace, open_bracket, ..." at the `.`
        // that introduced the second field segment.
        let input = "aws.route53.RecordSet {\n  name = cert.domain_validation_options[0].resource_record_name\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("cert.domain_validation_options[0].resource_record_name"),
            "Chained access surface form must survive formatting, got:\n{}",
            result
        );
        // Idempotency: a second pass must produce the same output.
        let second = format(&result, &config).unwrap();
        assert_eq!(
            result, second,
            "format must be idempotent for chained access"
        );
    }

    #[test]
    fn test_format_for_expression() {
        let input = "let subnets = for (_, subnet) in subnets {\n  awscc.ec2.Subnet {\n    cidr_block = subnet.cidr\n  }\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("for (_, subnet) in subnets"),
            "Expected for expression in:\n{}",
            result
        );
        assert!(
            result.contains("awscc.ec2.Subnet"),
            "Expected resource in for body:\n{}",
            result
        );
    }

    #[test]
    fn test_format_read_resource_expr() {
        let input = "let vpc = read awscc.ec2.Vpc {\n  vpc_id = \"vpc-123\"\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("read awscc.ec2.Vpc"),
            "Expected read resource expr in:\n{}",
            result
        );
    }

    #[test]
    fn test_format_function_call_in_primary() {
        let input = "let x = concat(a, b)\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("concat(a, b)"),
            "Expected function call in:\n{}",
            result
        );
    }

    #[test]
    fn test_format_provider_call_uses_function_call_style() {
        let config = FormatConfig::default();
        for (source, expected) in [
            (
                "let value=secret(mock.kms.decrypt ( 'AQID','alias/k'))\n",
                "let value = secret(mock.kms.decrypt('AQID', 'alias/k'))\n",
            ),
            ("let value=Us.decrypt ()\n", "let value = Us.decrypt()\n"),
        ] {
            let formatted = format(source, &config).unwrap();
            assert_eq!(formatted, expected);
            assert_eq!(format(&formatted, &config).unwrap(), formatted);
        }
    }

    #[test]
    fn test_format_postfix_access_on_call_and_parenthesized_pipe_round_trips() {
        let input = "let direct = split('/', role.arn)[1]\n\
                     \n\
                     let piped = (direct |> split(':'))[1]\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert_eq!(result, input);
        assert_eq!(format(&result, &config).unwrap(), result);
    }

    #[test]
    fn format_coalesce_chain_uses_canonical_spacing() {
        let source = "let x = a.value??b.value  ??  'd'\n";
        let formatted = format(source, &FormatConfig::default()).expect("format coalesce chain");
        assert_eq!(formatted, "let x = a.value ?? b.value ?? 'd'\n");
    }

    #[test]
    fn postfix_field_access_round_trips_for_every_base_shape() {
        let input = "let call = lookup({ a = { b = 'z' } }, 'a').b\n\
                     let map = { a = 'z' }.a\n\
                     let list = [{ a = 'z' }].a\n\
                     let indexed = [{ a = 'z' }][0].a\n\
                     let paren = ({ a = 'z' }).a\n\
                     let chain = { a = { b = 'z' } }.a.b\n\
                     \n\
                     let generated = for (_, item) in [{ a = 'z' }] {\n\
                       mock.test.Thing { name = ({ a = item.a }).a }\n\
                     }\n";
        let config = FormatConfig::default();

        let result = format(input, &config).expect("postfix field access must format");

        let expected = "let call = lookup({\n\
                        \x20 a = {\n\
                        \x20   b = 'z'\n\
                        \x20 }\n\
                        }, 'a').b\n\
                        \n\
                        let map = {\n\
                        \x20 a = 'z'\n\
                        }.a\n\
                        \n\
                        let list = [{\n\
                        \x20 a = 'z'\n\
                        }].a\n\
                        \n\
                        let indexed = [{\n\
                        \x20 a = 'z'\n\
                        }][0].a\n\
                        \n\
                        let paren = ({\n\
                        \x20 a = 'z'\n\
                        }).a\n\
                        \n\
                        let chain = {\n\
                        \x20 a = {\n\
                        \x20   b = 'z'\n\
                        \x20 }\n\
                        }.a.b\n\
                        \n\
                        let generated = for (_, item) in [{\n\
                        \x20 a = 'z'\n\
                        }] {\n\
                        \x20 mock.test.Thing {\n\
                        \x20   name = ({\n\
                        \x20     a = item.a\n\
                        \x20   }).a\n\
                        \x20 }\n\
                        }\n";
        assert_eq!(result, expected);
        assert_eq!(format(&result, &config).unwrap(), result);
    }

    #[test]
    fn issue_1177_blank_lines_around_map_attributes() {
        // Map block attributes should have blank lines before and after,
        // and alignment should reset at blank line boundaries.
        let input = r#"awscc.ec2.Vpc {
  cidr_block = "10.0.0.0/16"
  tags = {
    Name        = "test"
    Environment = "dev"
  }
}
"#;
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        let expected = "awscc.ec2.Vpc {\n  cidr_block = '10.0.0.0/16'\n\n  tags = {\n    Name        = 'test'\n    Environment = 'dev'\n  }\n}\n";
        assert_eq!(result, expected, "Expected blank line before map attribute");
    }

    #[test]
    fn issue_1177_blank_lines_around_map_alignment_reset() {
        // Alignment should reset across blank line boundaries,
        // so `tags` should NOT be padded to match `cidr_block`.
        let input = r#"awscc.ec2.Vpc {
  cidr_block = "10.0.0.0/16"
  tags       = {
    Name = "test"
  }
  enable_dns = true
}
"#;
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        // tags should be in its own group (no padding)
        // enable_dns should be in its own group (no padding)
        let expected = "awscc.ec2.Vpc {\n  cidr_block = '10.0.0.0/16'\n\n  tags = {\n    Name = 'test'\n  }\n\n  enable_dns = true\n}\n";
        assert_eq!(
            result, expected,
            "Alignment should reset at blank line boundaries"
        );
    }

    #[test]
    fn issue_1177_map_first_attribute_no_leading_blank_line() {
        // If map attribute is the first attribute, no leading blank line
        let input = r#"awscc.ec2.Vpc {
  tags = {
    Name = "test"
  }
  cidr_block = "10.0.0.0/16"
}
"#;
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        let expected = "awscc.ec2.Vpc {\n  tags = {\n    Name = 'test'\n  }\n\n  cidr_block = '10.0.0.0/16'\n}\n";
        assert_eq!(
            result, expected,
            "No leading blank line when map is first attribute"
        );
    }

    #[test]
    fn issue_1177_map_last_attribute_no_trailing_blank_line() {
        // If map attribute is the last attribute, no trailing blank line
        let input = r#"awscc.ec2.Vpc {
  cidr_block = "10.0.0.0/16"
  tags = {
    Name = "test"
  }
}
"#;
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        let expected = "awscc.ec2.Vpc {\n  cidr_block = '10.0.0.0/16'\n\n  tags = {\n    Name = 'test'\n  }\n}\n";
        assert_eq!(
            result, expected,
            "No trailing blank line when map is last attribute"
        );
    }

    #[test]
    fn issue_1177_empty_map_no_blank_lines() {
        // Empty maps should NOT trigger blank line insertion
        let input = r#"awscc.ec2.Vpc {
  cidr_block = "10.0.0.0/16"
  tags       = {}
  enable_dns = true
}
"#;
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let result = format(input, &config).unwrap();

        let expected = "awscc.ec2.Vpc {\n  cidr_block = '10.0.0.0/16'\n  tags       = {}\n  enable_dns = true\n}\n";
        assert_eq!(result, expected, "Empty maps should not get blank lines");
    }

    #[test]
    fn issue_1177_idempotent() {
        // Formatting should be idempotent
        let input = r#"awscc.ec2.Vpc {
  cidr_block = "10.0.0.0/16"
  tags = {
    Name        = "test"
    Environment = "dev"
  }
  enable_dns = true
}
"#;
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();
        assert_eq!(first, second, "Formatting should be idempotent");
    }

    #[test]
    fn format_arguments_param_block_form() {
        let input = r#"arguments {
  vpc: awscc.ec2.Vpc {
    description = "The VPC to deploy into"
  }
  port: Int {
    description = "Web server port"
    default     = 8080
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        let expected = "arguments {\n  vpc: awscc.ec2.Vpc {\n    description = 'The VPC to deploy into'\n  }\n  port: Int {\n    description = 'Web server port'\n    default     = 8080\n  }\n}\n";
        assert_eq!(result, expected);
    }

    #[test]
    fn format_arguments_string_literal_union_adds_spaces() {
        let input = "arguments {\n  environment: 'dev'|'prod' = 'dev'\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        let expected = "arguments {\n  environment: 'dev' | 'prod' = 'dev'\n}\n";
        assert_eq!(result, expected);
    }

    #[test]
    fn format_arguments_string_literal_union_three_members() {
        let input = "arguments {\n  region: 'us-east-1'|'ap-northeast-1'|'eu-west-1' = 'ap-northeast-1'\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        let expected = "arguments {\n  region: 'us-east-1' | 'ap-northeast-1' | 'eu-west-1' = 'ap-northeast-1'\n}\n";
        assert_eq!(result, expected);
    }

    #[test]
    fn format_arguments_string_literal_union_idempotent() {
        let input = "arguments {\n  environment: 'dev' | 'prod' = 'dev'\n}\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();
        assert_eq!(first, input);
        assert_eq!(first, second);
    }

    #[test]
    fn format_arguments_single_string_literal_no_pipe() {
        // The grammar folds 0/1 atoms back to a plain TypeExpr, so a
        // single-literal annotation must not emit a stray ` | `.
        let input = "arguments {\n  environment: 'dev' = 'dev'\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(result, input);
    }

    #[test]
    fn format_arguments_string_literal_union_inside_list() {
        // The grammar permits `list('a' | 'b')`; the union arm must apply
        // recursively inside generic type constructors.
        let input = "arguments {\n  envs: list('dev'|'prod') = ['dev']\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        let expected = "arguments {\n  envs: list('dev' | 'prod') = ['dev']\n}\n";
        assert_eq!(result, expected);
    }

    #[test]
    fn format_arguments_mixed_simple_and_block_form() {
        let input = r#"arguments {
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
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        let expected = "arguments {\n  enable_https: Bool = true\n  vpc: awscc.ec2.Vpc {\n    description = 'The VPC to deploy into'\n  }\n  port: Int {\n    description = 'Web server port'\n    default     = 8080\n  }\n}\n";
        assert_eq!(result, expected);
    }

    #[test]
    fn format_arguments_block_form_idempotent() {
        let input = r#"arguments {
  vpc: awscc.ec2.Vpc {
    description = "The VPC"
  }
  port: Int {
    description = "Port"
    default     = 8080
  }
}
"#;
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();
        assert_eq!(first, second, "Formatting should be idempotent");
    }

    #[test]
    fn format_arguments_mixed_with_alignment() {
        let input = r#"arguments {
  short: Bool = true
  longer_name: String = "hello"
  vpc: awscc.ec2.Vpc {
    description = "The VPC"
  }
}
"#;
        let config = FormatConfig {
            align_attributes: true,
            ..Default::default()
        };
        let expected = "arguments {\n  short      : Bool = true\n  longer_name: String = 'hello'\n  vpc: awscc.ec2.Vpc {\n    description = 'The VPC'\n  }\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_arguments_block_form_with_validation_block() {
        let input = r#"arguments {
  port: Int {
    description = "Web server port"
    default     = 8080
    validation {
      condition     = port >= 1 && port <= 65535
      error_message = "Port must be between 1 and 65535"
    }
  }
}
"#;
        let expected = r#"arguments {
  port: Int {
    description = 'Web server port'
    default     = 8080
    validation {
      condition     = port >= 1 && port <= 65535
      error_message = 'Port must be between 1 and 65535'
    }
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
        assert_eq!(format(&result, &config).unwrap(), result);
    }

    #[test]
    fn format_validation_block_preserves_leading_and_trailing_comments() {
        let input = r#"arguments {
  port: Int {
    validation {
      // keep me
      condition     = port >= 1 && port <= 65535 // trailing
      error_message = "x"
    }
  }
}
"#;
        let expected = r#"arguments {
  port: Int {
    validation {
      // keep me
      condition     = port >= 1 && port <= 65535  // trailing
      error_message = 'x'
    }
  }
}
"#;
        let config = FormatConfig::default();

        let first = format(input, &config).unwrap();
        assert_eq!(first, expected);
        assert_eq!(format(&first, &config).unwrap(), first);
    }

    #[test]
    fn format_fn_def_simple() {
        let config = FormatConfig::default();
        let input = "fn greet(name) {\n  join(\" \", [\"hello\",name])\n}\n";
        let expected = "fn greet(name) {\n  join(' ', ['hello', name])\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_fn_def_with_default_param() {
        let config = FormatConfig::default();
        let input = "fn tag(env,suffix=\"default\") {\n  join(\"-\", [env, suffix])\n}\n";
        let expected = "fn tag(env, suffix = 'default') {\n  join('-', [env, suffix])\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_fn_def_with_local_let() {
        let config = FormatConfig::default();
        let input = "fn name(env,az) {\n  let prefix=join(\"-\",[env,\"subnet\"])\n  join(\"-\",[prefix,az])\n}\n";
        let expected = "fn name(env, az) {\n  let prefix = join('-', [env, 'subnet'])\n  join('-', [prefix, az])\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_fn_def_with_typed_params() {
        let config = FormatConfig::default();
        let input = "fn greet(name:String) {\n  name\n}\n";
        let expected = "fn greet(name: String) {\n  name\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_fn_def_with_typed_param_and_default() {
        let config = FormatConfig::default();
        let input =
            "fn tag(env:String,suffix:String=\"default\") {\n  join(\"-\", [env, suffix])\n}\n";
        let expected =
            "fn tag(env: String, suffix: String = 'default') {\n  join('-', [env, suffix])\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_fn_def_with_resource_type_param() {
        let config = FormatConfig::default();
        let input = "fn make(vpc:awscc.ec2.Vpc,cidr:String) {\n  vpc\n}\n";
        let expected = "fn make(vpc: awscc.ec2.Vpc, cidr: String) {\n  vpc\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_fn_def_mixed_typed_untyped() {
        let config = FormatConfig::default();
        let input = "fn tag(env,suffix:String) {\n  suffix\n}\n";
        let expected = "fn tag(env, suffix: String) {\n  suffix\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_fn_def_with_return_type() {
        let config = FormatConfig::default();
        let input = "fn greet(name:String):String {\n  name\n}\n";
        let expected = "fn greet(name: String): String {\n  name\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_fn_def_with_resource_return_type() {
        let config = FormatConfig::default();
        let input = "fn make():awscc.ec2.Vpc {\n  awscc.ec2.Vpc {\n    cidr_block = \"10.0.0.0/16\"\n  }\n}\n";
        let expected = "fn make(): awscc.ec2.Vpc {\n  awscc.ec2.Vpc {\n    cidr_block = '10.0.0.0/16'\n  }\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_fn_def_without_return_type_unchanged() {
        let config = FormatConfig::default();
        let input = "fn greet(name) {\n  name\n}\n";
        let expected = "fn greet(name) {\n  name\n}\n";
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn format_custom_schema_type_annotations() {
        let config = FormatConfig::default();

        // Custom type in arguments block — PascalCase per Strategy Y.
        let input = "arguments {\nvpc_cidr: Cidr\nserver_ip: Ipv4Address\n}\n";
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("vpc_cidr") && result.contains("Cidr"),
            "Expected 'vpc_cidr' and 'Cidr' in:\n{}",
            result
        );
        assert!(
            result.contains("server_ip") && result.contains("Ipv4Address"),
            "Expected 'server_ip' and 'Ipv4Address' in:\n{}",
            result
        );

        // Custom type in fn param
        let input = "fn f(addr: Arn) {\n  addr\n}\n";
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("addr: Arn"),
            "Expected 'addr: Arn' in:\n{}",
            result
        );
    }

    #[test]
    fn issue4398_arguments_require_format_round_trip() {
        let input = "arguments {\n// first\nrequire before==after, 'same'\n\nbefore:Int\n// guard\nrequire /* inside */ before==after, 'same'\nafter:Int\nrequire after==before, 'last'\n// end\n}\n";
        let config = FormatConfig::default();
        let formatted = format(input, &config).unwrap();
        assert!(
            formatted.contains("  require before == after, 'same'"),
            "{formatted}"
        );
        for comment in ["// first", "// guard", "/* inside */", "// end"] {
            assert!(formatted.contains(comment), "{formatted}");
        }
        assert!(formatted.contains("'same'\n\n"), "{formatted}");
        assert_eq!(format(&formatted, &config).unwrap(), formatted);
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let original = crate::parser::parse(input, &context).unwrap();
        let reparsed = crate::parser::parse(&formatted, &context).unwrap();
        assert_eq!(
            format!("{:?}", original.arguments),
            format!("{:?}", reparsed.arguments)
        );
        assert_eq!(original.requires.len(), reparsed.requires.len());
        for (a, b) in original.requires.iter().zip(&reparsed.requires) {
            crate::assert_differ_eq!(a.condition, b.condition);
            assert_eq!(a.error_message, b.error_message);
        }
        let names = "arguments { require:Int required:Int requirements:Int }";
        let formatted = format(names, &config).unwrap();
        assert_eq!(
            crate::parser::parse(&formatted, &context)
                .unwrap()
                .arguments
                .len(),
            3
        );
    }

    #[test]
    fn misplaced_require_format_error_uses_parser_position() {
        for (source, line, column) in [
            ("require n == 2, 'x'\n", 1, 1),
            ("arguments {}\n  require n == 2, 'x'\n", 2, 3),
            ("let n = 2\nrequire n == 2, 'x'\n", 2, 1),
            ("let text = <<EOF\nhello\nEOF\nrequire true, 'x'\n", 4, 1),
        ] {
            let error = format(source, &FormatConfig::default()).unwrap_err();
            assert_eq!(
                error.message,
                "`require` must be written inside an `arguments` block"
            );
            assert_eq!((error.line, error.column), (line, column));
        }
        for source in ["requirements {}", "required_x.y {}"] {
            format(source, &FormatConfig::default()).unwrap();
        }
        let error = format("require n == 2\n", &FormatConfig::default()).unwrap_err();
        assert!(error.message.starts_with("expected"), "{error}");
    }

    #[test]
    fn misplaced_require_with_other_syntax_error_keeps_formatter_position() {
        let error = format("require true, 'a'\nlet x = \n", &FormatConfig::default()).unwrap_err();
        assert_eq!((error.line, error.column), (3, 1));
        assert_eq!(
            error.message,
            "expected trivia, identifier, primary, or kw_use"
        );
    }

    #[test]
    fn issue4398_format_parenthesized_require_condition() {
        let source = "arguments { n: Int\n require(n == 3), 'x' }\n";
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let original = crate::parser::parse(source, &context).unwrap();
        let formatted = format(source, &FormatConfig::default()).unwrap();
        assert_eq!(
            formatted,
            "arguments {\n  n: Int\n  require (n == 3), 'x'\n}\n"
        );
        let parsed = crate::parser::parse(&formatted, &context).unwrap();
        crate::assert_differ_eq!(parsed.requires[0].condition, original.requires[0].condition);
        assert_eq!(
            format(&formatted, &FormatConfig::default()).unwrap(),
            formatted
        );
    }

    #[test]
    fn test_format_require_statement() {
        let input = r#"arguments {
  port: Int

require   port >= 1 && port <= 65535  , "port must be valid" }
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("require port >= 1 && port <= 65535, 'port must be valid'"),
            "Unexpected output:\n{}",
            result
        );

        let compact = format("arguments { require count>=1, \"p\" }\n", &config).unwrap();
        assert_eq!(compact, "arguments {\n  require count >= 1, 'p'\n}\n");
    }

    #[test]
    fn format_integer_arithmetic_spacing_parentheses_comments_and_idempotence() {
        let input = "let value=(1+2)*3-8/* outer /* nested */ comment *//2%3\n";
        let expected = "let value = (1 + 2) * 3 - 8 /* outer /* nested */ comment */ / 2 % 3\n";
        let config = FormatConfig::default();

        let first = format(input, &config).unwrap();
        assert_eq!(first, expected);
        assert_eq!(format(&first, &config).unwrap(), first);

        let line_comments = "let slash=6/ // divide\n2\nlet hash=8% # remainder\n3\n";
        let formatted = format(line_comments, &config).unwrap();
        assert!(formatted.contains("6 / // divide\n"), "{formatted}");
        assert!(formatted.contains("8 % # remainder\n"), "{formatted}");
        assert_eq!(format(&formatted, &config).unwrap(), formatted);
    }

    #[test]
    fn format_integer_arithmetic_line_comment_continuations_are_indented() {
        let input = r#"let c = (a // why
  + 1)
exports {
  x: Int = a // lead
    * 2
}
"#;
        let expected = r#"let c = (a // why
  + 1)

exports {
  x: Int = a // lead
    * 2
}
"#;
        let config = FormatConfig::default();

        let first = format(input, &config).unwrap();
        assert_eq!(first, expected);
        assert_eq!(format(&first, &config).unwrap(), first);
    }

    #[test]
    fn format_integer_arithmetic_in_require_and_argument_validation() {
        let input = r#"arguments {
  limit: Int {
    validation {
      condition=(limit+1)*2>=4
      error_message='invalid'
    }
  }

require limit/2%3==1,"invalid" }
"#;
        let config = FormatConfig::default();
        let formatted = format(input, &config).unwrap();

        assert!(
            formatted.contains("condition     = (limit + 1) * 2 >= 4"),
            "unexpected output:\n{formatted}"
        );
        assert!(
            formatted.contains("require limit / 2 % 3 == 1, 'invalid'"),
            "unexpected output:\n{formatted}"
        );
        assert_eq!(format(&formatted, &config).unwrap(), formatted);
    }

    #[test]
    fn format_heredoc_preserved() {
        let input = "aws.iam.Role {\n  name   = \"my-role\"\n  policy = <<EOT\n{\n  \"Version\": \"2012-10-17\"\n}\nEOT\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        // name should be normalized to single quotes
        assert!(
            result.contains("'my-role'"),
            "name should be normalized to single quotes. Got:\n{}",
            result
        );
        // Heredoc should be preserved in output
        assert!(
            result.contains("<<EOT"),
            "Heredoc marker should be preserved. Got:\n{}",
            result
        );
        assert!(
            result.contains("EOT\n"),
            "Closing marker should be preserved. Got:\n{}",
            result
        );
    }

    #[test]
    fn format_heredoc_idempotent() {
        // Formatting a file with heredoc should be idempotent (formatting twice gives same result)
        let input = "aws.iam.Role {\n  name   = \"my-role\"\n  policy = <<EOT\n{\n  \"Version\": \"2012-10-17\"\n}\nEOT\n}\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();
        assert_eq!(first, second, "Formatting should be idempotent");
    }

    #[test]
    fn test_format_normalizes_double_to_single_quotes() {
        let input = "aws.s3.Bucket {\n  name = \"my-bucket\"\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("name = 'my-bucket'"),
            "Double-quoted literal should be normalized to single quotes. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_preserves_double_quotes_for_interpolation() {
        let input = "aws.s3.Bucket {\n  name = \"vpc-${env}\"\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("name = \"vpc-${env}\""),
            "Interpolated string should keep double quotes. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_preserves_whitespace_inside_interpolation_and_is_idempotent() {
        let input = "let value = \"x-${join('-', ['a'])}\"\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();

        assert!(
            first.contains(r#""x-${join('-', ['a'])}""#),
            "formatter must preserve authored interpolation whitespace. Got:\n{first}"
        );
        assert_eq!(first, second, "formatting must be idempotent");
    }

    #[test]
    fn test_format_preserves_nested_double_quoted_string_inside_interpolation() {
        let input = "let value = \"${join(\"-\", ['a'])}\"\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();

        assert_eq!(first, input, "interpolation contents must remain verbatim");
        assert_eq!(second, first, "formatting must be idempotent");
    }

    #[test]
    fn test_format_preserves_quote_inside_interpolation_comment() {
        let input = "let value = \"${x /* \" */}\"\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();

        assert_eq!(first, input, "interpolation comments must remain verbatim");
        assert_eq!(second, first, "formatting must be idempotent");
    }

    #[test]
    fn test_format_preserves_multiline_interpolation_verbatim() {
        let input = "let value = \"prefix-${\n  join(\"-\", ['a'])\n}-suffix\"\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();

        assert_eq!(first, input, "multiline interpolation must remain verbatim");
        assert_eq!(second, first, "formatting must be idempotent");
    }

    #[test]
    fn test_format_preserves_single_quotes() {
        let input = "aws.s3.Bucket {\n  name = 'my-bucket'\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("name = 'my-bucket'"),
            "Single-quoted string should be preserved. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_normalizes_quotes_in_list() {
        let input = "aws.s3.Bucket {\n  tags = [\"a\", \"b\"]\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("'a'") && result.contains("'b'"),
            "Double-quoted literals in lists should be normalized. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_preserves_double_quotes_with_single_quote_char() {
        let input = "aws.s3.Bucket {\n  name = \"it's\"\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("name = \"it's\""),
            "String containing single quote should keep double quotes. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_decodes_escaped_double_quote_before_normalizing() {
        let input = "aws.s3.Bucket {\n  name = \"say \\\"hi\\\"\"\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(
            result.contains("name = 'say \"hi\"'"),
            "Escaped double quote should be decoded before normalization. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_preserves_escaped_interpolation_as_a_plain_string() {
        let input = "aws.s3.Bucket {\n  name = \"\\${literal}\"\n}\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();

        assert!(first.contains(r#"name = "\${literal}""#));
        assert_eq!(first, second, "Quote normalization should be idempotent");
    }

    #[test]
    fn test_format_preserves_raw_newline_in_double_quoted_string() {
        let input = "let message = \"first line\n    second line\"\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();

        assert_eq!(first, input);
        assert_eq!(second, first, "Formatting should be idempotent");
    }

    #[test]
    fn test_format_normalizes_use_source_quotes() {
        let input = "let m = use { source = \"./modules/web\" }\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("source = './modules/web'"),
            "`source` path should be normalized to single quotes. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_quote_normalization_idempotent() {
        let input = "aws.s3.Bucket {\n  name = \"my-bucket\"\n  tag  = \"vpc-${env}\"\n}\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();
        assert_eq!(first, second, "Quote normalization should be idempotent");
    }

    #[test]
    fn test_format_quoted_map_keys() {
        let input =
            "let m = {\n  'token.actions.githubusercontent.com:aud' = 'sts.amazonaws.com'\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("'token.actions.githubusercontent.com:aud'"),
            "Quoted map key should be preserved. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_quoted_attribute_key_in_block() {
        let input = "aws.iam.Role {\n  name = 'test'\n  'aws:condition' = 'value'\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("'aws:condition'"),
            "Quoted attribute key should be preserved. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_comment_stays_above_attribute() {
        let input = r#"let x = awscc.iam.oidc_provider {
  url            = 'https://example.com'
  client_id_list = ['sts.amazonaws.com']
  # AWS requires this field but does not validate it
  thumbprint_list = ['ffffffffffffffffffffffffffffffffffffffff']
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        // The comment should appear directly before thumbprint_list, not before url
        let lines: Vec<&str> = result.lines().collect();
        let comment_line = lines
            .iter()
            .position(|l| l.contains("# AWS requires"))
            .expect("Comment should exist in output");
        let thumbprint_line = lines
            .iter()
            .position(|l| l.contains("thumbprint_list"))
            .expect("thumbprint_list should exist in output");
        assert_eq!(
            comment_line + 1,
            thumbprint_line,
            "Comment should be directly above thumbprint_list. Got:\n{}",
            result
        );
    }

    /// Regression for #2117: the formatter grammar missed `upstream_state`
    /// entirely, so `let orgs = upstream_state { source = '..' }` couldn't
    /// be formatted.
    #[test]
    fn test_format_upstream_state_expr() {
        let input = "let orgs = upstream_state {\n    source = '../organizations'\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("upstream_state"),
            "upstream_state keyword must be preserved. Got:\n{}",
            result
        );
        assert!(
            result.contains("source = '../organizations'"),
            "source attribute must be preserved. Got:\n{}",
            result
        );
    }

    /// Regression for #2117: `for _, v in map { ... }` uses the discard
    /// pattern `_`, which the formatter's `for_*_binding` productions did
    /// not accept.
    #[test]
    fn test_format_for_binding_discard_pattern() {
        let input =
            "for _, account_id in orgs {\n  aws.s3.Bucket {\n    name = account_id\n  }\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("for _, account_id in orgs"),
            "discard pattern `_` must survive formatting. Got:\n{}",
            result
        );
    }

    /// `let <name> = provider <kind> { ... }` round-trips through the
    /// formatter without losing the keyword, kind, or body, and is
    /// idempotent on a second pass.
    #[test]
    fn test_format_provider_expr_named_instance() {
        let input = "let us = provider aws {\n    region = 'us-east-1'\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("let us = provider aws"),
            "named provider instance header must be preserved. Got:\n{}",
            result
        );
        assert!(
            result.contains("region = 'us-east-1'"),
            "body attribute must be preserved. Got:\n{}",
            result
        );
        // Idempotent.
        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "format must be idempotent");
    }

    /// Idempotence for both constructs above.
    #[test]
    fn test_format_upstream_state_and_for_discard_idempotent() {
        let input = "let orgs = upstream_state {\n  source = '../organizations'\n}\n\nfor _, account_id in orgs {\n  aws.s3.Bucket {\n    name = account_id\n  }\n}\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();
        assert_eq!(
            first, second,
            "Formatting must be idempotent.\nfirst:\n{}\nsecond:\n{}",
            first, second
        );
    }

    /// #2515: A `# ...` comment that immediately precedes a repeated block
    /// element (e.g. a second-or-later `statement {}` inside a `policy {}`)
    /// must be preserved by `carina fmt`. Earlier the printer attached the
    /// leading-comment trivia to the *previous* sibling's closing brace and
    /// dropped it on emit, silently deleting the comment.
    #[test]
    fn test_format_preserves_comment_before_repeated_block_sibling() {
        let input = r#"aws.s3.BucketPolicy {
  bucket = bucket.bucket_name

  policy = {
    statement {
      sid = 'First'
    }

    statement {
      sid = 'Second'
    }

    # Multi-line comment
    # explaining why this third statement exists
    statement {
      sid = 'Third'
    }
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("# Multi-line comment"),
            "leading comment line 1 dropped before repeated `statement` block, got:\n{result}"
        );
        assert!(
            result.contains("# explaining why this third statement exists"),
            "leading comment line 2 dropped before repeated `statement` block, got:\n{result}"
        );

        let second = format(&result, &config).unwrap();
        assert_eq!(
            result, second,
            "fmt with comments before a repeated block sibling must be idempotent"
        );
    }

    /// #2515 sibling case: comment before a `MapEntry` (key = value) inside
    /// a parent map is also preserved, not just before nested blocks.
    #[test]
    fn test_format_preserves_comment_before_map_entry_sibling() {
        let input = r#"aws.s3.BucketPolicy {
  bucket = bucket.bucket_name

  policy = {
    version = '2012-10-17'

    # leading comment for the second map entry
    id      = 'PolicyId'
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("# leading comment for the second map entry"),
            "leading comment dropped before MapEntry sibling, got:\n{result}"
        );
        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "must be idempotent");
    }

    /// #2515 sibling case: a map that contains *only* a comment (no
    /// MapEntry/NestedBlock children) must round-trip without losing the
    /// comment. Earlier the empty-items short-circuit emitted `{}` and
    /// silently dropped the comment.
    #[test]
    fn test_format_preserves_comment_only_map() {
        let input = r#"aws.s3.BucketPolicy {
  policy = {
    # placeholder — fill in once the upstream account ID is finalized
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        // Assert the indented multi-line shape, not just substring presence,
        // so that emitting `{ # comment }` on one line would also fail.
        assert!(
            result.contains(
                "policy = {\n    # placeholder — fill in once the upstream account ID is finalized\n  }"
            ),
            "comment-only map dropped its comment or collapsed onto one line, got:\n{result}"
        );
        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "must be idempotent");
    }

    /// #2515: a blank line between the last sibling and a trailing
    /// comment must round-trip — losing it silently flattens visual
    /// grouping.
    #[test]
    fn test_format_preserves_blank_line_before_trailing_comment() {
        let input = r#"aws.s3.BucketPolicy {
  policy = {
    statement {
      sid = 'Only'
    }

    # this comment is visually separated from the statement above
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("}\n\n    # this comment is visually separated"),
            "blank line between last item and trailing comment lost, got:\n{result}"
        );
        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "must be idempotent");
    }

    /// #2515: a comment after the last sibling but before the closing `}`
    /// (a trailing-block comment, e.g. an explanatory note about the
    /// section as a whole) must round-trip.
    #[test]
    fn test_format_preserves_trailing_comment_before_close() {
        let input = r#"aws.s3.BucketPolicy {
  policy = {
    statement {
      sid = 'Only'
    }
    # TODO: add a second statement covering ListBucket once the
    # downstream consumers are confirmed.
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("# TODO: add a second statement covering ListBucket once the"),
            "trailing comment before `}}` dropped, got:\n{result}"
        );
        assert!(
            result.contains("# downstream consumers are confirmed."),
            "second line of trailing comment dropped, got:\n{result}"
        );
        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "must be idempotent");
    }

    /// #2515 audit: comment before a nested-block sibling at the
    /// top level of a resource block (not inside a map). This path
    /// goes through `format_block_attributes`, not `format_map`,
    /// so it would catch a sibling regression in that handler.
    #[test]
    fn test_format_preserves_comment_before_resource_nested_block_sibling() {
        let input = r#"awscc.ec2.SecurityGroup {
  vpc_id = 'vpc-123'

  security_group_ingress {
    ip_protocol = 'tcp'
    from_port   = 80
    to_port     = 80
  }

  # SSH from the bastion-host VPC only — the wider 0.0.0.0/0 rule was
  # removed in #1234 after the audit findings.
  security_group_ingress {
    ip_protocol = 'tcp'
    from_port   = 22
    to_port     = 22
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert!(
            result.contains("# SSH from the bastion-host VPC only"),
            "comment before nested-block sibling at resource level dropped, got:\n{result}"
        );
        assert!(
            result.contains("# removed in #1234 after the audit findings."),
            "second line of comment block dropped, got:\n{result}"
        );
        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "must be idempotent");
    }

    /// #2515: blank line between map siblings must also survive (otherwise
    /// the visual grouping in the source is silently flattened).
    #[test]
    fn test_format_preserves_blank_line_between_map_siblings() {
        let input = r#"aws.s3.BucketPolicy {
  bucket = bucket.bucket_name

  policy = {
    statement {
      sid = 'First'
    }

    statement {
      sid = 'Second'
    }
  }
}
"#;
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        // Two consecutive `statement` blocks separated by a blank line in
        // the source must remain separated after fmt.
        assert!(
            result.contains("}\n\n    statement {"),
            "blank line between sibling `statement` blocks dropped, got:\n{result}"
        );
        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "must be idempotent");
    }

    fn assert_comment_format(input: &str, expected: &str) {
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(result, expected, "input:\n{input}");
        assert_eq!(format(&result, &config).unwrap(), result, "idempotency");
        assert!(result.lines().all(|line| line.trim_end() == line));
    }

    #[test]
    fn test_format_map_entry_trailing_comments() {
        for comment in ["# entry", "// entry", "/* entry */"] {
            for comma in ["", ","] {
                for position in 0..3 {
                    let mut input = String::from("let tags = {\n");
                    let mut expected = input.clone();
                    for (index, key) in ["a", "b", "c"].iter().enumerate() {
                        if index == position {
                            input.push_str(&format!("{key}='x'{comma} {comment}\n"));
                            expected.push_str(&format!("  {key} = 'x'  {comment}\n"));
                        } else {
                            input.push_str(&format!("{key}='x'\n"));
                            expected.push_str(&format!("  {key} = 'x'\n"));
                        }
                    }
                    input.push_str("}\n");
                    expected.push_str("}\n");
                    assert_comment_format(&input, &expected);
                }
            }
        }
    }

    #[test]
    fn test_format_map_multiple_trailing_comments() {
        for tail in [
            "/* first */ /* second */",
            "/* first */ # second",
            "/* first */ // second",
            ", /* first */ /* second */",
            ", /* first */ # second",
            ", /* first */ // second",
            "/* first */ /* second */,",
        ] {
            let input = format!("let tags = {{ a = 1 {tail}\nb = 2 }}\n");
            let second = if tail.contains('#') {
                "# second"
            } else if tail.contains("//") {
                "// second"
            } else {
                "/* second */"
            };
            let expected = format!("let tags = {{\n  a = 1  /* first */  {second}\n  b = 2\n}}\n");
            assert_comment_format(&input, &expected);
        }
    }

    #[test]
    fn test_format_map_trailing_and_leading_comment_separation() {
        assert_comment_format(
            "let tags = {\na = 1 # for a\n\n# for b\nb = 2 /* for b */\n\n# for c\n// also for c\nc = 3\n\n# map tail\n}\n",
            "let tags = {\n  a = 1  # for a\n\n  # for b\n  b = 2  /* for b */\n\n  # for c\n  // also for c\n  c = 3\n\n  # map tail\n}\n",
        );
        for (entry, expected_entry) in [
            ("a = 1, # a", "a = 1  # a"),
            ("statement {} # c", "statement {}  # c"),
        ] {
            assert_comment_format(
                &format!("let tags = {{\n{entry}\n\n}}\n"),
                &format!("let tags = {{\n  {expected_entry}\n}}\n"),
            );
        }
    }

    #[test]
    fn test_format_map_block_comment_after_comma_before_sibling() {
        assert_comment_format(
            "let tags = { a = 1, /* c */ b = 2 }\n",
            "let tags = {\n  a = 1\n  /* c */\n  b = 2\n}\n",
        );
        assert_comment_format(
            "let tags = { a = 1, /* for b\n*/ b = 2 }\n",
            "let tags = {\n  a = 1\n  /* for b\n*/\n  b = 2\n}\n",
        );
        assert_comment_format(
            "let tags = { a = 1 /* x\ny */ # z\nb = 2 }\n",
            "let tags = {\n  a = 1  /* x\ny */  # z\n  b = 2\n}\n",
        );
        for ending in ["\n}", " }"] {
            assert_comment_format(
                &format!("let tags = {{ a = 1, /* c */{ending}\n"),
                "let tags = {\n  a = 1  /* c */\n}\n",
            );
        }
    }

    #[test]
    fn test_format_map_nested_block_trailing_comments() {
        for (body, formatted_body) in [
            ("{ sid = 'First' }", "{\n    sid = 'First'\n  }"),
            ("{}", "{}"),
        ] {
            for sibling in [false, true] {
                let input = format!(
                    "let policy = {{ statement {body} # statement\n{} }}\n",
                    if sibling { "statement {}" } else { "" }
                );
                let expected = format!(
                    "let policy = {{\n  statement {formatted_body}  # statement\n{}}}\n",
                    if sibling { "  statement {}\n" } else { "" }
                );
                assert_comment_format(&input, &expected);
            }
        }
    }

    #[test]
    fn test_format_issue_2534_policy_comments() {
        assert_comment_format(
            "aws.s3.BucketPolicy {\nbucket = bucket.bucket_name\npolicy = {\nversion = '2012-10-17' # policy version\nstatement { sid = 'Read' } # read access\n\n# list access\nstatement { sid = 'List' } # list access\n}\n}\n",
            "aws.s3.BucketPolicy {\n  bucket = bucket.bucket_name\n\n  policy = {\n    version = '2012-10-17'  # policy version\n    statement {\n      sid = 'Read'\n    }  # read access\n\n    # list access\n    statement {\n      sid = 'List'\n    }  # list access\n  }\n}\n",
        );
    }

    #[test]
    fn test_format_map_entry_comment_slots() {
        for comment in ["# c", "// c", "/* c */"] {
            for position in 0..3 {
                let entry = match position {
                    0 => format!("a\n{comment}\n= 'x'"),
                    1 => format!("a =\n{comment}\n'x'"),
                    _ => format!("a = 'x' {comment}"),
                };
                let expected_entry = match (position, comment.starts_with("/*")) {
                    (0, true) => format!("a {comment} = 'x'"),
                    (0, false) => format!("a {comment}\n    = 'x'"),
                    (1, true) => format!("a = {comment} 'x'"),
                    (1, false) => format!("a = {comment}\n    'x'"),
                    _ => format!("a = 'x'  {comment}"),
                };
                assert_comment_format(
                    &format!("let tags = {{\n{entry}\nb = 'y'\n}}\n"),
                    &format!("let tags = {{\n  {expected_entry}\n  b = 'y'\n}}\n"),
                );
            }
        }
    }

    #[test]
    fn test_format_map_entry_all_comment_slots() {
        for (entry, expected_entry) in [
            (
                "id /* key */ = /* value */ 'PolicyId' /* id */",
                "id /* key */ = /* value */ 'PolicyId'  /* id */",
            ),
            (
                "id # key\n= # value\n'PolicyId' # id",
                "id # key\n    = # value\n    'PolicyId'  # id",
            ),
            (
                "id // key\n= // value\n'PolicyId' // id",
                "id // key\n    = // value\n    'PolicyId'  // id",
            ),
            (
                "id # key\n/* equals */ = // value\n/* literal */ 'PolicyId' # id",
                "id # key\n    /* equals */ = // value\n    /* literal */ 'PolicyId'  # id",
            ),
            (
                "id # key\n// more key\n= # value\n// more value\n'PolicyId'",
                "id # key\n    // more key\n    = # value\n    // more value\n    'PolicyId'",
            ),
        ] {
            assert_comment_format(
                &format!("let policy = {{\n{entry}\nnext = 'x'\n}}\n"),
                &format!("let policy = {{\n  {expected_entry}\n  next = 'x'\n}}\n"),
            );
        }
    }

    #[test]
    fn test_format_issue_2535_policy_comments() {
        assert_comment_format(
            "let policy = {\nversion\n# policy version\n= '2012-10-17'\nid = # explanation\n'PolicyId'\n}\n",
            "let policy = {\n  version # policy version\n    = '2012-10-17'\n  id      = # explanation\n    'PolicyId'\n}\n",
        );
    }

    #[test]
    fn test_format_attribute_comment_slots_and_alignment() {
        for (entry, expected_entry) in [
            (
                "name /* key */ = /* value */ 'x'\nid = /* id */ 'id'",
                "name /* key */ = /* value */ 'x'\n  id     = /* id */ 'id'",
            ),
            (
                "name # key\n= # value\n'x'\nid = # id\n'id'",
                "name # key\n    = # value\n    'x'\n  id     = # id\n    'id'",
            ),
            (
                "name // key\n= // value\n'x'\nid = // id\n'id'",
                "name // key\n    = // value\n    'x'\n  id     = // id\n    'id'",
            ),
            (
                "name\n# key\n= /* value */ 'x'\nid = 'id'",
                "name # key\n    = /* value */ 'x'\n  id     = 'id'",
            ),
        ] {
            assert_comment_format(
                &format!("aws.s3.Bucket {{\n{entry}\nlonger = 'long'\n}}\n"),
                &format!("aws.s3.Bucket {{\n  {expected_entry}\n  longer = 'long'\n}}\n"),
            );
        }
    }

    #[test]
    fn test_format_entry_comment_continuation_for_collection_values() {
        for (value, expected_value) in [
            ("{ Name = 'x' }", "{\n      Name = 'x'\n    }"),
            ("[\n'x',\n'y',\n]", "[\n      'x',\n      'y',\n    ]"),
        ] {
            for (key, expected_key) in [
                ("tags = # value\n", "tags = # value\n"),
                ("tags # key\n= // value\n", "tags # key\n    = // value\n"),
            ] {
                for head in ["let metadata =", "aws.s3.Bucket"] {
                    assert_comment_format(
                        &format!("{head} {{\n{key}{value}\n}}\n"),
                        &format!("{head} {{\n  {expected_key}    {expected_value}\n}}\n"),
                    );
                }
            }
        }
    }

    // carina-rs/carina#2586: fmt must preserve the user's list layout —
    // a multi-line list (with a newline between `[` and `]`) stays
    // multi-line, and a single-line list stays single-line. The
    // formatter only normalizes indentation and the comma-space
    // between elements; it never reflows for line width.

    #[test]
    fn test_format_preserves_multiline_list_layout() {
        let input = "\
aws.s3.Bucket {
  action = [
    's3:GetObject',
    's3:PutObject',
    's3:DeleteObject',
  ]
}
";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(
            result, input,
            "multi-line list must round-trip unchanged. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_preserves_singleline_list_layout() {
        let input = "aws.s3.Bucket {\n  action = ['s3:GetObject', 's3:PutObject']\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(
            result, input,
            "single-line list must stay single-line. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_does_not_collapse_long_multiline_list() {
        // Reproduces the carina#2586 bug: long multi-line lists were
        // being collapsed onto a single ~1100-character line. The
        // formatter must leave the multi-line shape alone.
        let input = "\
aws.s3.Bucket {
  action = [
    's3:CreateBucket',
    's3:DeleteBucket',
    's3:GetBucketAcl',
    's3:GetBucketCORS',
    's3:GetBucketLocation',
    's3:GetBucketLogging',
    's3:GetBucketObjectLockConfiguration',
    's3:GetBucketOwnershipControls',
    's3:GetBucketPolicy',
    's3:GetBucketPolicyStatus',
    's3:GetBucketPublicAccessBlock',
    's3:GetBucketRequestPayment',
    's3:GetBucketTagging',
    's3:GetBucketVersioning',
    's3:GetBucketWebsite',
  ]
}
";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(
            result, input,
            "long multi-line list must NOT be collapsed to a single line. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_normalizes_singleline_list_spacing() {
        // Single-line stays single-line, but commas without spaces
        // must be normalized to comma-space.
        let input = "aws.s3.Bucket {\n  action = ['a','b','c']\n}\n";
        let expected = "aws.s3.Bucket {\n  action = ['a', 'b', 'c']\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(
            result, expected,
            "single-line list spacing must normalize to ', '. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_normalizes_multiline_list_indentation() {
        // Multi-line stays multi-line, but mis-indented elements get
        // normalized to the correct indent level.
        let input = "\
aws.s3.Bucket {
  action = [
        's3:GetObject',
   's3:PutObject',
  ]
}
";
        let expected = "\
aws.s3.Bucket {
  action = [
    's3:GetObject',
    's3:PutObject',
  ]
}
";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(
            result, expected,
            "multi-line list indentation must normalize. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_multiline_list_is_idempotent() {
        let input = "\
aws.s3.Bucket {
  action = [
    's3:GetObject',
    's3:PutObject',
  ]
}
";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();
        assert_eq!(first, second, "multi-line list fmt must be idempotent");
    }

    // carina-rs/carina#2588: comments inside list literals must not
    // be silently dropped. Multi-line lists keep their comments
    // (leading-of-element or trailing-of-element); a single-line
    // list with a line comment is promoted to multi-line because a
    // line comment intrinsically ends the line.

    #[test]
    fn test_format_preserves_leading_line_comment_in_list() {
        let input = "\
aws.s3.Bucket {
  action = [
    # read ops
    's3:GetObject',
    's3:ListBucket',
  ]
}
";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(
            result, input,
            "leading line comment inside multi-line list must be preserved. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_preserves_trailing_line_comment_in_list() {
        // Per-element trailing comments stay on the same line as the
        // element they follow (terraform-style P-trailing).
        let input = "\
aws.s3.Bucket {
  action = [
    's3:GetObject', # read
    's3:PutObject', # write
  ]
}
";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(
            result, input,
            "trailing per-element line comments must stay attached. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_preserves_block_comment_in_list_singleline() {
        let input = "aws.s3.Bucket {\n  action = ['a', /* mid */ 'b']\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(
            result, input,
            "inline block comment in single-line list must be preserved. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_promotes_singleline_list_with_line_comment_to_multiline() {
        // A single-line list that contains a line comment cannot stay
        // single-line — the comment intrinsically runs to end of line.
        let input = "aws.s3.Bucket {\n  action = ['a', # post\n           'b']\n}\n";
        let expected = "\
aws.s3.Bucket {
  action = [
    'a', # post
    'b',
  ]
}
";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();
        assert_eq!(
            result, expected,
            "line comment in list must promote to multi-line. Got:\n{}",
            result
        );
    }

    #[test]
    fn test_format_list_comments_idempotent() {
        let input = "\
aws.s3.Bucket {
  action = [
    # read ops
    's3:GetObject', # one
    's3:ListBucket',
    # write ops
    's3:PutObject',
  ]
}
";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();
        assert_eq!(first, second, "list with comments fmt must be idempotent");
    }

    #[test]
    fn fmt_sorts_directives_depends_on_alphabetically() {
        let input = "let bucket = aws.s3.Bucket {\n  bucket_name = 'x'\n  directives {\n    depends_on = [zebra, apple, mango]\n  }\n}\n";
        let result = format(input, &FormatConfig::default()).unwrap();
        assert!(
            result.contains("depends_on = [apple, mango, zebra]"),
            "expected alphabetical order, got:\n{}",
            result
        );
    }

    #[test]
    fn fmt_preserves_explicit_prevent_destroy_false() {
        let input = "let account = mock.test.resource {\n  name = 'account'\n  directives { prevent_destroy = false }\n}\n";
        let formatted = format(input, &FormatConfig::default()).unwrap();

        assert!(
            formatted.contains("prevent_destroy = false"),
            "explicit opt-out must survive formatting:\n{formatted}"
        );
        assert_eq!(
            format(&formatted, &FormatConfig::default()).unwrap(),
            formatted
        );
    }

    #[test]
    fn fmt_does_not_sort_other_lists() {
        // Lists outside `directives.depends_on` must NOT be reordered.
        let input = "aws.s3.Bucket {\n  bucket_name = 'x'\n  policies = [zebra, apple, mango]\n}\n";
        let result = format(input, &FormatConfig::default()).unwrap();
        assert!(
            result.contains("[zebra, apple, mango]"),
            "non-depends_on list must keep source order, got:\n{}",
            result
        );
    }

    #[test]
    fn fmt_depends_on_sort_is_idempotent() {
        let input = "let bucket = aws.s3.Bucket {\n  bucket_name = 'x'\n  directives {\n    depends_on = [zebra, apple, mango]\n  }\n}\n";
        let config = FormatConfig::default();
        let first = format(input, &config).unwrap();
        let second = format(&first, &config).unwrap();
        assert_eq!(first, second, "depends_on sort must be idempotent");
    }

    // carina#3049 — `wait <target> { ... }` had no `format_node` arm, so
    // it fell through to `format_default`. That handler skips Trivia and
    // joins tokens with no whitespace, producing unparseable output like
    // `waitcert{until=...issueddepends_on=[...]timeout=75min}`.
    #[test]
    fn issue_3049_wait_block_is_idempotent_and_parseable() {
        let input = "let cert_issued = wait cert {\n  until      = cert.status == aws.acm.Certificate.Status.Issued\n  depends_on = [validation_record]\n  timeout    = 75min\n}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(
            result.contains("let cert_issued = wait cert {"),
            "header must preserve spaces between wait/target/brace, got:\n{}",
            result
        );
        assert!(
            result.contains("until"),
            "until attribute must be preserved, got:\n{}",
            result
        );
        assert!(
            result.contains("depends_on = [validation_record]"),
            "depends_on attribute must keep `=` and brackets, got:\n{}",
            result
        );
        assert!(
            result.contains("timeout"),
            "timeout attribute must be preserved, got:\n{}",
            result
        );
        // The corruption signature from the issue: collapsed identifiers.
        assert!(
            !result.contains("waitcert"),
            "wait/target must not be collapsed, got:\n{}",
            result
        );
        assert!(
            !result.contains("issueddepends_on"),
            "attribute boundary must not be collapsed, got:\n{}",
            result
        );

        let second = format(&result, &config).unwrap();
        assert_eq!(result, second, "wait-block formatting must be idempotent");
    }

    #[test]
    fn wait_depends_on_dotted_handle_round_trips_and_is_idempotent() {
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let config = FormatConfig::default();
        for dependencies in [
            "[r,producer.validation_record]",
            "[(producer.validation_record),r,]",
            "[\n# module output handle\nproducer.validation_record,\nr,\n]",
        ] {
            let source = format!(
                "let ready=wait cert{{until=cert.status==\"issued\" depends_on={dependencies}}}\n"
            );
            let original = crate::parser::parse(&source, &context)
                .expect("semantic parser accepts dotted handles");
            let formatted =
                format(&source, &config).expect("formatter accepts dotted dependency handles");
            assert!(
                formatted.contains("producer.validation_record"),
                "{formatted}"
            );
            if dependencies.contains('#') {
                assert!(formatted.contains("# module output handle"), "{formatted}");
            }
            let reparsed =
                crate::parser::parse(&formatted, &context).expect("formatted wait reparses");
            let original = &original.wait_bindings[0];
            let reparsed = &reparsed.wait_bindings[0];
            assert_eq!(original.binding, reparsed.binding);
            assert_eq!(original.target, reparsed.target);
            assert_eq!(
                (
                    &original.until_predicate.root,
                    &original.until_predicate.attribute_segments
                ),
                (
                    &reparsed.until_predicate.root,
                    &reparsed.until_predicate.attribute_segments
                )
            );
            assert_eq!(original.until_predicate.rhs, reparsed.until_predicate.rhs);
            assert_eq!(original.timeout_secs, reparsed.timeout_secs);
            assert_eq!(original.depends_on, reparsed.depends_on);
            assert_eq!(format(&formatted, &config).unwrap(), formatted);
        }
    }

    #[test]
    fn issue_3049_wait_block_collapses_unformatted_source() {
        // Unformatted single-line source must produce the canonical
        // multi-line shape, with proper spacing in the header and around
        // every `=`.
        let input = "let cert_issued=wait cert{until=cert.status == aws.acm.Certificate.Status.Issued\ndepends_on=[validation_record]\ntimeout=75min}\n";
        let config = FormatConfig::default();
        let result = format(input, &config).unwrap();

        assert!(
            result.contains("let cert_issued = wait cert {"),
            "header should be canonical, got:\n{}",
            result
        );
        assert!(
            result.contains("  until      = cert.status == aws.acm.Certificate.Status.Issued")
                || result.contains("  until = cert.status == aws.acm.Certificate.Status.Issued"),
            "until attribute should be indented and aligned, got:\n{}",
            result
        );
        assert!(
            result.contains("  depends_on = [validation_record]"),
            "depends_on attribute should be indented, got:\n{}",
            result
        );
        assert!(
            result.contains("  timeout") && result.contains("= 75min"),
            "timeout attribute should be indented, got:\n{}",
            result
        );
    }
}
