//! Public formatting API and syntax dispatch. Layout and comment emission are
//! owned by the shared block writer and Writer respectively.

use super::config::FormatConfig;
use super::cst::{Cst, CstChild, CstNode, NodeKind, Token};
use super::cst_builder::build_cst;
use super::parser::{self, FormatParseError};
use super::writer::Writer;

/// Format a .crn file using only its source text and formatting options.
pub fn format(source: &str, config: &FormatConfig) -> Result<String, FormatParseError> {
    let preprocessed =
        crate::heredoc::preprocess_heredocs(source).map_err(|e| FormatParseError {
            message: e.to_string(),
            line: 0,
            column: 0,
        })?;
    let pairs = parser::parse_preprocessed(&preprocessed)?;
    let Cst { root, writer } = build_cst(&preprocessed, pairs, config);
    let mut formatter = Formatter {
        config: config.clone(),
        writer,
        block_stack: Vec::new(),
        attr_stack: Vec::new(),
        after_let_start: None,
    };
    formatter.format_file(&root);
    Ok(formatter.writer.finish())
}

/// Check if a file needs formatting.
pub fn needs_format(source: &str, config: &FormatConfig) -> Result<bool, FormatParseError> {
    Ok(format(source, config)? != source)
}

pub(super) struct Formatter<'a> {
    pub(super) config: FormatConfig,
    pub(super) writer: Writer<'a>,
    /// Enclosing nested-block names identify context such as `directives`.
    pub(super) block_stack: Vec<String>,
    /// The current attribute key, together with block_stack, limits sorting to
    /// directives.depends_on; ordinary list values keep their source order.
    pub(super) attr_stack: Vec<String>,
    /// Start of an item after a local let. A singleton list needs its comma:
    /// `[1]` would be read as an index of the let value on the preceding line.
    pub(super) after_let_start: Option<usize>,
}

impl Formatter<'_> {
    fn format_file(&mut self, node: &CstNode) {
        let mut from = 0;
        let mut previous = false;
        for child in &node.children {
            self.writer.file_gap(
                from,
                child.start(),
                previous,
                true,
                self.config.blank_lines_between_blocks,
            );
            self.format_child(child);
            from = child.end();
            previous = true;
        }
        self.writer
            .file_gap(from, node.span.end, previous, false, 0);
    }

    pub(super) fn token(&mut self, token: &Token) {
        self.writer.token(token);
    }

    pub(super) fn format_child(&mut self, child: &CstChild) {
        match child {
            CstChild::Node(node) => self.format_node(node),
            CstChild::Token(token) => self.token(token),
        }
    }

    pub(super) fn format_node(&mut self, node: &CstNode) {
        match node.kind {
            NodeKind::UseExpr
            | NodeKind::BackendBlock
            | NodeKind::ProviderBlock
            | NodeKind::ArgumentsBlock
            | NodeKind::AttributesBlock
            | NodeKind::ExportsBlock
            | NodeKind::ArgumentsParamBlock
            | NodeKind::ModuleCall
            | NodeKind::AnonymousResource
            | NodeKind::ResourceExpr
            | NodeKind::ReadResourceExpr
            | NodeKind::UpstreamStateExpr
            | NodeKind::ProviderExpr
            | NodeKind::WaitExpr
            | NodeKind::ImportStateBlock
            | NodeKind::RemovedBlock
            | NodeKind::MovedBlock
            | NodeKind::FnDef
            | NodeKind::ForExpr
            | NodeKind::IfExpr
            | NodeKind::ElseClause
            | NodeKind::NestedBlock
            | NodeKind::Map => self.format_block_node(node),
            NodeKind::LetBinding
            | NodeKind::LocalBinding
            | NodeKind::Attribute
            | NodeKind::MapEntry
            | NodeKind::ArgumentsParam
            | NodeKind::AttributesParam
            | NodeKind::ExportsParam
            | NodeKind::ValidationBlockAttr
            | NodeKind::FnParam
            | NodeKind::StructField
            | NodeKind::ImportToAttr
            | NodeKind::ImportIdAttr
            | NodeKind::RemovedFromAttr
            | NodeKind::MovedFromAttr
            | NodeKind::MovedToAttr
            | NodeKind::WaitUntilAttr
            | NodeKind::WaitTimeoutAttr
            | NodeKind::WaitDependsOnAttr => self.format_entry(node, 0),
            NodeKind::ArgumentsParamAttr if Self::has_braces(node) => self.format_block_node(node),
            NodeKind::ArgumentsParamAttr => self.format_entry(node, 0),
            NodeKind::TypeExpr => self.format_type_expr(node),
            NodeKind::List => self.format_list(node),
            NodeKind::PipeExpr | NodeKind::ComposeExpr | NodeKind::ValidateExpr => {
                self.format_operators(node)
            }
            NodeKind::RequireStatement => self.format_require(node),
            NodeKind::ResourceAddress => {
                for (i, child) in node.children.iter().enumerate() {
                    if i > 0 {
                        self.writer.space();
                    }
                    self.format_child(child);
                }
            }
            NodeKind::FunctionCall | NodeKind::ForBinding => self.format_separated(&node.children),
            _ => self.format_default(node),
        }
    }

    pub(super) fn format_default(&mut self, node: &CstNode) {
        for child in &node.children {
            self.format_child(child);
        }
    }

    pub(super) fn format_separated(&mut self, children: &[CstChild]) {
        for child in children {
            self.format_child(child);
            if matches!(child, CstChild::Token(token) if token.text == ",") {
                self.writer.space();
            }
        }
    }

    pub(super) fn has_braces(node: &CstNode) -> bool {
        node.children
            .iter()
            .any(|child| matches!(child, CstChild::Token(token) if token.text == "{"))
    }

    pub(super) fn is_identifier(text: &str) -> bool {
        let mut chars = text.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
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
        let names = "arguments { requirement:Int required:Int requirements:Int }";
        let formatted = format(names, &config).unwrap();
        assert_eq!(
            crate::parser::parse(&formatted, &context)
                .unwrap()
                .arguments
                .len(),
            3
        );
        let error = format("arguments { require: Int }", &config).unwrap_err();
        assert_eq!(
            error.message,
            "`require` is a keyword and cannot be used as a name"
        );
        assert_eq!((error.line, error.column), (1, 13));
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
        assert!(
            error.message.starts_with("Syntax error: expected"),
            "{error}"
        );
    }

    #[test]
    fn misplaced_require_with_other_syntax_error_keeps_its_own_position() {
        let source = "require true, 'a'\nlet x = \n";
        let error = format(source, &FormatConfig::default()).unwrap_err();
        assert_eq!((error.line, error.column), (3, 1));
        let canonical_error = crate::parser::preprocess_file(source)
            .and_then(|file| file.parse().map(|_| ()))
            .expect_err("the canonical parser must reject the regression fixture");
        let message = canonical_error
            .diagnostics(None, crate::parser::ParseDiagnosticStyle::Machine)
            .into_iter()
            .next()
            .expect("one syntax diagnostic")
            .message()
            .to_owned();
        assert_eq!(error.message, message);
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
        assert!(formatted.contains("6 /  // divide\n"), "{formatted}");
        assert!(formatted.contains("8 %  # remainder\n"), "{formatted}");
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
        let expected = r#"let c = (a  // why
  + 1)

exports {
  x: Int = a  // lead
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

    fn canonical_string_texts(source: &str) -> Result<Vec<String>, crate::parser::ParseError> {
        use crate::parser::expressions::string_literal::unescape_single_quoted;
        use crate::parser::{Rule, preprocess_file, unescape_string};

        let file = preprocess_file(source)?;
        Ok(file
            .parse()?
            .flatten()
            .filter(|pair| pair.as_rule() == Rule::string)
            .map(|pair| {
                let text = pair.as_str();
                let inner = &text[1..text.len() - 1];
                if text.starts_with('\'') {
                    unescape_single_quoted(inner)
                } else {
                    unescape_string(inner)
                }
            })
            .collect())
    }

    fn canonical_string_interpolations(
        source: &str,
    ) -> Result<Vec<bool>, crate::parser::ParseError> {
        use crate::parser::{Rule, preprocess_file};

        let file = preprocess_file(source)?;
        Ok(file
            .parse()?
            .flatten()
            .filter(|pair| pair.as_rule() == Rule::string)
            .map(|pair| {
                pair.into_inner()
                    .flatten()
                    .any(|part| part.as_rule() == Rule::interpolation)
            })
            .collect())
    }

    #[test]
    fn format_heredoc_issue_regressions() {
        for (case, source, expected) in [
            (
                "4945 list",
                "let xs=[<<EOT\nline1\nline2\nEOT\n,'b']\n",
                "let xs = [\n  <<EOT\nline1\nline2\nEOT\n  ,\n  'b',\n]\n",
            ),
            (
                "4945 call",
                "let r=mock.test.resource{name=upper(<<EOT\nline1\nline2\nEOT\n)}\n",
                "let r = mock.test.resource {\n  name = upper(<<EOT\nline1\nline2\nEOT\n  )\n}\n",
            ),
            (
                "4956 one-line body",
                "let body=<<EOT\nbody text\nEOT\n",
                "let body = <<EOT\nbody text\nEOT\n",
            ),
            (
                "comment before call comma",
                "let r=mock.test.resource{name=concat(<<EOT\nline # body  \nEOT\n# first\n# second\n,'b')}\n",
                "let r = mock.test.resource {\n  name = concat(<<EOT\nline # body  \nEOT\n  # first\n  # second\n  , 'b')\n}\n",
            ),
            (
                "block comment before operator",
                "let value=<<EOT\nline # body  \nEOT\n/* next */ + 1\n",
                "let value = <<EOT\nline # body  \nEOT\n/* next */\n+ 1\n",
            ),
            (
                "whitespace after closing marker",
                "let value=<<-EOT\n  body  \n  EOT \t\n",
                "let value = <<-EOT\n  body  \n  EOT\n",
            ),
            (
                "heredoc inside a multi-line string interpolation",
                "let x = \"a ${upper(\n<<E\nb\nc\nE\n)} z\"\n",
                "let x = \"a ${upper(\n<<E\nb\nc\nE\n)} z\"\n",
            ),
            (
                "heredoc-looking text inside a multi-line single-quoted string",
                "let x = 'a\n<<E\nb\nE\n'\n",
                "let x = 'a\n<<E\nb\nE\n'\n",
            ),
            (
                "heredoc after a block comment with an apostrophe",
                "let x = /* it's */\n<<E\none\ntwo\nE\n",
                "let x = /* it's */ \"one\\ntwo\"\n",
            ),
            (
                "heredoc after a block comment with a double quote",
                "let x = /* say \" */\n<<E\none\ntwo\nE\n",
                "let x = /* say \" */ \"one\\ntwo\"\n",
            ),
            (
                "heredoc after a block comment with a URL",
                "let x = /* see http://a.b */\n<<E\none\ntwo\nE\n",
                "let x = /* see http://a.b */ \"one\\ntwo\"\n",
            ),
            (
                "heredoc after a block comment in the entry head",
                "let r = mock.test.resource {\n  name /* #1 */ =\n<<E\none\ntwo\nE\n}\n",
                "let r = mock.test.resource {\n  name /* #1 */ = \"one\\ntwo\"\n}\n",
            ),
            (
                "heredoc after a multi-line string argument",
                "let x = replace('a\nb',\n<<E\none\ntwo\nE\n, 'c')\n",
                "let x = replace('a\nb', \"one\\ntwo\", 'c')\n",
            ),
            (
                "heredoc after a multi-line string map key",
                "let x = { 'k\nk' =\n<<E\none\ntwo\nE\n}\n",
                "let x = {\n  'k\nk' = \"one\\ntwo\"\n}\n",
            ),
            (
                "second heredoc after a block comment in a call",
                "let x = replace(<<E\none\ntwo\nE\n, /* it's */ 'c',\n<<E\nthree\nfour\nE\n)\n",
                "let x = replace(<<E\none\ntwo\nE\n, /* it's */ 'c', \"three\\nfour\")\n",
            ),
            // In this multi-line list, the marker's following newline is a
            // direct gap, so the buffered element starts its own line.
            (
                "buffered list heredoc after a multi-line string argument",
                "let v = f('a\nb', [\n<<E\none\ntwo\nE\n])\n",
                "let v = f('a\nb', [\n  <<E\none\ntwo\nE\n  ,\n])\n",
            ),
            (
                "list heredoc after an earlier item's apostrophe comment, one-line body",
                "let x = join(',', [/* it's */ 'p', upper(\n<<E\nbody\nE\n)])\n",
                "let x = join(',', [/* it's */ 'p', upper('body')])\n",
            ),
            (
                "list heredoc after an earlier item's apostrophe comment, two-line body",
                "let x = join(',', [/* it's */ 'p', upper(\n<<E\none\ntwo\nE\n)])\n",
                "let x = join(',', [/* it's */ 'p', upper(\"one\\ntwo\")])\n",
            ),
            (
                "list heredoc after an earlier multi-line string item, one-line body",
                "let x = join('-', ['a\nb', upper(\n<<E\none\nE\n)])\n",
                "let x = join('-', ['a\nb', upper('one')])\n",
            ),
            (
                "list heredoc after an earlier multi-line string item, two-line body",
                "let x = join('-', ['a\nb', upper(\n<<E\none\ntwo\nE\n)])\n",
                "let x = join('-', ['a\nb', upper(\"one\\ntwo\")])\n",
            ),
            (
                "list heredoc after a multi-line string before the list, one-line body",
                "let x = join('a\nb', [upper(\n<<E\none\nE\n)])\n",
                "let x = join('a\nb', [upper('one')])\n",
            ),
            (
                "list heredoc after a multi-line string before the list, two-line body",
                "let x = join('a\nb', [upper(\n<<E\none\ntwo\nE\n)])\n",
                "let x = join('a\nb', [upper(\"one\\ntwo\")])\n",
            ),
            (
                "list heredoc after a URL comment before the list, one-line body",
                "let x = /* see http://a.b */ [upper(\n<<E\none\nE\n)]\n",
                "let x = /* see http://a.b */ [upper('one')]\n",
            ),
            (
                "list heredoc after a URL comment before the list, two-line body",
                "let x = /* see http://a.b */ [upper(\n<<E\none\ntwo\nE\n)]\n",
                "let x = /* see http://a.b */ [upper(\"one\\ntwo\")]\n",
            ),
            (
                "list heredoc after an apostrophe comment before the list, one-line body",
                "let x = /* it's */\n[upper(\n<<E\none\nE\n)]\n",
                "let x = /* it's */ [upper('one')]\n",
            ),
            (
                "list heredoc after an apostrophe comment before the list, two-line body",
                "let x = /* it's */\n[upper(\n<<E\none\ntwo\nE\n)]\n",
                "let x = /* it's */ [upper(\"one\\ntwo\")]\n",
            ),
            (
                "nested list heredoc after an inner item's apostrophe comment, one-line body",
                "let x = [[/* it's */ 'p', upper(\n<<E\none\nE\n)]]\n",
                "let x = [[/* it's */ 'p', upper('one')]]\n",
            ),
            (
                "nested list heredoc after an inner item's apostrophe comment, two-line body",
                "let x = [[/* it's */ 'p', upper(\n<<E\none\ntwo\nE\n)]]\n",
                "let x = [[/* it's */ 'p', upper(\"one\\ntwo\")]]\n",
            ),
            (
                "nested list heredoc after an outer item's apostrophe comment, one-line body",
                "let x = [/* it's */ ['p', upper(\n<<E\none\nE\n)]]\n",
                "let x = [/* it's */ ['p', upper('one')]]\n",
            ),
            (
                "nested list heredoc after an outer item's apostrophe comment, two-line body",
                "let x = [/* it's */ ['p', upper(\n<<E\none\ntwo\nE\n)]]\n",
                "let x = [/* it's */ ['p', upper(\"one\\ntwo\")]]\n",
            ),
            (
                "direct heredoc operand after a multi-line string item, one-line body",
                "let x = [f('a\nb', 'one'),\n<<E\none\nE\n* 2]\n",
                "let x = [\n  f('a\nb', 'one'),\n  <<E\none\nE\n  * 2,\n]\n",
            ),
            (
                "direct heredoc operand after a multi-line string item, two-line body",
                "let x = [f('a\nb', 'one'),\n<<E\none\ntwo\nE\n* 2]\n",
                "let x = [\n  f('a\nb', 'one'),\n  <<E\none\ntwo\nE\n  * 2,\n]\n",
            ),
            (
                "map heredoc preserves the enclosing list layout",
                "let x = [{ key = <<E\none\ntwo\nE\n}]\n",
                "let x = [{\n  key = <<E\none\ntwo\nE\n}]\n",
            ),
            (
                "heredoc after a block comment with balanced quotes",
                "let x = /* 'paired' */\n<<E\none\ntwo\nE\n",
                "let x = /* 'paired' */ <<E\none\ntwo\nE\n",
            ),
            (
                "list heredoc operand after an apostrophe comment before the list",
                "let x = /* it's */\n[<<E\none\nE\n ?? 'b']\n",
                "let x = /* it's */ ['one' ?? 'b']\n",
            ),
            (
                "list heredoc operand after an earlier item's apostrophe comment in a call",
                "let x = [f(1, /* it's */\n2), <<E\none\nE\n ?? 'b']\n",
                "let x = [f(1, /* it's */ 2), 'one' ?? 'b']\n",
            ),
            (
                "sorted inline list with the comment item last",
                "mock.test.resource {\n directives {\n depends_on = [upper(\n<<E\none\nE\n), /* it's */ a]\n }\n}\n",
                "mock.test.resource {\n  directives {\n    depends_on = [/* it's */ a, upper('one')]\n  }\n}\n",
            ),
            (
                "sorted inline list with the comment item first",
                "mock.test.resource {\n directives {\n depends_on = [/* it's */ a, upper(\n<<E\none\nE\n)]\n }\n}\n",
                "mock.test.resource {\n  directives {\n    depends_on = [/* it's */ a, upper('one')]\n  }\n}\n",
            ),
        ] {
            let config = FormatConfig::default();
            let actual = format(source, &config).unwrap_or_else(|e| panic!("{case}: {e}"));
            assert_eq!(actual, expected, "{case}");
            assert_eq!(format(&actual, &config).unwrap(), actual, "{case}");
            assert_eq!(
                canonical_string_texts(&actual).unwrap(),
                canonical_string_texts(source).unwrap(),
                "{case}"
            );
            assert_eq!(
                canonical_string_interpolations(&actual).unwrap(),
                canonical_string_interpolations(source).unwrap(),
                "{case}: string interpolation changed"
            );
        }
    }

    #[test]
    fn format_heredoc_positions_and_kinds() {
        // The last column says whether the authored heredoc must be kept.
        let positions = [
            (
                "attribute value",
                "let r=mock.test.resource{name=",
                "\n}\n",
                true,
            ),
            ("let value", "let value=", "\n", true),
            ("map value", "let value={key=", "\n}\n", true),
            ("only list element", "let value=[", "\n]\n", true),
            ("first list element", "let value=[", "\n,'b']\n", true),
            ("last list element", "let value=['a',", "\n]\n", true),
            ("nested list", "let value=[[", "\n]]\n", true),
            (
                "first call argument",
                "let value=concat(",
                "\n,'b')\n",
                true,
            ),
            ("last call argument", "let value=concat('a',", "\n)\n", true),
            ("only call argument", "let value=upper(", "\n)\n", true),
            ("call argument in list", "let value=[upper(", "\n)]\n", true),
            ("before ??", "let value=", "\n?? 'fallback'\n", true),
            ("before |>", "let value=", "\n|> upper()\n", true),
            ("before +", "let value=", "\n+ 1\n", true),
            ("before -", "let value=", "\n- 1\n", true),
            ("before *", "let value=", "\n* 2\n", true),
            ("before /", "let value=", "\n/ 2\n", true),
            ("before %", "let value=", "\n% 2\n", true),
            ("parenthesised", "let value=(", "\n)\n", true),
            ("postfix index", "let value=(", "\n)[0]\n", true),
            ("postfix field", "let value=(", "\n).field\n", true),
            ("function result", "fn message(){", "\n}\n", true),
            (
                "if result",
                "let value=if true{",
                "\n}else{'fallback'}\n",
                true,
            ),
            (
                "fn parameter default",
                "fn message(value: String=",
                "\n){value}\n",
                true,
            ),
            (
                "arguments default",
                "arguments{value: String=",
                "\n}\n",
                true,
            ),
            (
                "arguments block default",
                "arguments{value: String{default=",
                "\n}}\n",
                true,
            ),
            ("exports value", "exports{value=", "\n}\n", true),
            ("require message", "arguments{require true,", "\n}\n", true),
            (
                "own-line comment before comma",
                "let value=[",
                "\n# before comma\n,'b']\n",
                true,
            ),
            ("comma then comment", "let value=[", "\n, # c\n'b']\n", true),
            ("after a line comment", "let value= # why\n", "\n", true),
            (
                "list item after a line-comment item",
                "let value=['a', # why\n",
                "\n]\n",
                true,
            ),
            (
                "call argument in a sorted multi-line list with the comment item last",
                "mock.test.resource{directives{depends_on=[\nupper(\n",
                "\n), /* it's */ a]\n}}\n",
                true,
            ),
            (
                "call argument in a sorted multi-line list with the comment item first",
                "mock.test.resource{directives{depends_on=[\n/* it's */ a, upper(\n",
                "\n)]\n}}\n",
                true,
            ),
            (
                "map value inside a sorted inline list",
                "mock.test.resource{directives{depends_on=[{key=",
                "\n}, /* it's */ a]\n}}\n",
                true,
            ),
            (
                "inside an interpolation of a multi-line double-quoted string",
                "let value=\"a ${upper(\n",
                "\n)} z\"\n",
                true,
            ),
            (
                "inside a multi-line single-quoted string",
                "let value='a\n",
                "\n'\n",
                true,
            ),
            (
                "after a block comment with an apostrophe",
                "let value=/* it's */\n",
                "\n",
                false,
            ),
            (
                "after a block comment with a double quote",
                "let value=/* say \" */\n",
                "\n",
                false,
            ),
            (
                "after a block comment with a hash",
                "let value=/* #1 */\n",
                "\n",
                false,
            ),
            (
                "after a block comment with slashes",
                "let value=/* see http://a.b */\n",
                "\n",
                false,
            ),
            (
                "after a block comment in the entry head",
                "let r=mock.test.resource{name /* #1 */=\n",
                "\n}\n",
                false,
            ),
            (
                "after a multi-line string argument",
                "let value=replace('a\nb',\n",
                "\n,'c')\n",
                false,
            ),
            (
                "after a multi-line string map key",
                "let value={'k\nk'=\n",
                "\n}\n",
                false,
            ),
            (
                "buffered list after a multi-line string argument",
                "let value=f('a\nb',[\n",
                "\n])\n",
                true,
            ),
            (
                "single-line list after an earlier item's apostrophe comment",
                "let value=[/* it's */ 'p',upper(\n",
                "\n)]\n",
                false,
            ),
            (
                "single-line list after an earlier multi-line string item",
                "let value=['a\nb',upper(\n",
                "\n)]\n",
                false,
            ),
            (
                "single-line list after a multi-line string before the list",
                "let value=f('a\nb',[upper(\n",
                "\n)])\n",
                false,
            ),
            (
                "single-line list after an apostrophe comment before the list",
                "let value=/* it's */\n[upper(\n",
                "\n)]\n",
                false,
            ),
            (
                "single-line list after a URL comment before the list",
                "let value=/* see http://a.b */\n[upper(\n",
                "\n)]\n",
                false,
            ),
            (
                "nested list after an inner item's apostrophe comment",
                "let value=[[/* it's */ 'p', upper(\n",
                "\n)]]\n",
                false,
            ),
            (
                "nested list after an outer item's apostrophe comment",
                "let value=[/* it's */ ['p', upper(\n",
                "\n)]]\n",
                false,
            ),
            (
                "list operand after an apostrophe comment before the list",
                "let value=/* it's */\n[",
                "\n ?? 'b']\n",
                false,
            ),
            (
                "list operand after an earlier item's apostrophe comment in a call",
                "let value=[f(1, /* it's */\n2), ",
                "\n ?? 'b']\n",
                false,
            ),
            (
                "call argument in a sorted inline list with the comment item last",
                "mock.test.resource{directives{depends_on=[upper(\n",
                "\n), /* it's */ a]\n}}\n",
                false,
            ),
            (
                "call argument in a sorted inline list with the comment item first",
                "mock.test.resource{directives{depends_on=[/* it's */ a, upper(\n",
                "\n)]\n}}\n",
                false,
            ),
            (
                "only call argument in a sorted inline list",
                "mock.test.resource{directives{depends_on=[upper(\n",
                "\n)]\n}}\n",
                false,
            ),
        ];
        let kinds = [
            ("<<EOT", ""),
            ("<<-EOT", "  "),
            ("<<'EOT'", ""),
            ("<<-'EOT'", "  "),
        ];
        let bodies = [
            ("one line", "body text\n"),
            ("two lines", "line1\nline2\n"),
            ("empty", ""),
            ("hash", "# body\nline # literal\n"),
            ("trailing spaces", "line1  \nline2 \t\n"),
            ("quotes", "'single' and \"double\"\n"),
            ("backslashes", "path\\to\\\\file\n"),
            ("interpolation", "${name}\n"),
            ("backslash before interpolation", "\\${name}\n"),
            ("blank lines", "\nline\n \t\n"),
            ("trailing blank lines", "line\n\n\n"),
        ];
        let mut accepted = Vec::new();
        let mut rejected = Vec::new();
        for (position, prefix, suffix, keep_heredoc) in positions {
            for (opener, indent) in kinds {
                for (body_name, body) in bodies {
                    let body: String = body
                        .split_inclusive('\n')
                        .map(|line| format!("{indent}{line}"))
                        .collect();
                    let authored = format!("{opener}\n{body}{indent}EOT");
                    let source = format!("{prefix}{authored}{suffix}");
                    let case = format!("{position}, {opener}, {body_name}");
                    // Line-scoped preprocessing also collapses heredoc-looking
                    // text inside single-quoted strings. Some placeholders then
                    // contain escapes or quotes that this grammar cannot admit.
                    let expected_rejection = match (position, body_name) {
                        (
                            "inside a multi-line single-quoted string",
                            "two lines"
                            | "hash"
                            | "trailing spaces"
                            | "blank lines"
                            | "trailing blank lines",
                        ) => Some("the placeholder introduces a disallowed \\n escape"),
                        ("inside a multi-line single-quoted string", "quotes") => {
                            Some("the placeholder's apostrophes terminate the enclosing string")
                        }
                        (
                            "inside a multi-line single-quoted string",
                            "interpolation" | "backslash before interpolation",
                        ) if matches!(opener, "<<'EOT'" | "<<-'EOT'") => {
                            Some("the literal placeholder introduces a disallowed \\$ escape")
                        }
                        _ => None,
                    };
                    match canonical_string_texts(&source) {
                        Ok(values) => {
                            assert!(
                                expected_rejection.is_none(),
                                "{case}: canonical parser now accepts this case; remove its expected rejection"
                            );
                            accepted.push((case, source, authored, values, keep_heredoc));
                        }
                        Err(error) => {
                            let reason = expected_rejection.unwrap_or_else(|| {
                                panic!("{case}: unexpected canonical parser rejection: {error}")
                            });
                            rejected.push(format!("{case}: {reason}: {error}"));
                        }
                    }
                }
            }
        }
        assert_eq!(
            rejected.len(),
            28,
            "expected only the documented single-quoted string rejections:\n{}",
            rejected.join("\n")
        );
        for (case, source, authored, before, keep_heredoc) in accepted {
            let config = FormatConfig::default();
            let actual = format(&source, &config).unwrap_or_else(|e| panic!("{case}: {e}"));
            let after = canonical_string_texts(&actual)
                .unwrap_or_else(|e| panic!("{case}: output must parse:\n{actual}\n{e}"));
            // Compare the entire decoded values, including trailing newlines
            // and spaces. The newline before the marker is not in the value.
            assert_eq!(after, before, "{case}: string values changed\n{actual}");
            assert_eq!(
                canonical_string_interpolations(&actual).unwrap(),
                canonical_string_interpolations(&source).unwrap(),
                "{case}: string interpolation changed\n{actual}"
            );
            assert_eq!(format(&actual, &config).unwrap(), actual, "{case}");
            let preprocessed = crate::heredoc::preprocess_heredocs(&actual).unwrap();
            assert_eq!(
                preprocessed.heredoc_count(),
                usize::from(keep_heredoc),
                "{case}: unexpected heredoc/string form\n{actual}"
            );
            if keep_heredoc {
                assert!(
                    actual.contains(&authored),
                    "{case}: authored heredoc changed\n{actual}"
                );
            }
            assert!(
                preprocessed
                    .transformed_source()
                    .lines()
                    .all(|line| !line.ends_with([' ', '\t'])),
                "{case}: trailing layout whitespace\n{actual}"
            );
        }
    }

    #[test]
    fn format_heredoc_and_equal_string_keep_their_forms() {
        for (heredoc, ordinary) in [
            ("<<EOT\nbody text\nEOT", "'body text'"),
            ("<<EOT\nline1\nline2\nEOT", "\"line1\\nline2\""),
        ] {
            for heredoc_first in [false, true] {
                let (first, second) = if heredoc_first {
                    (heredoc, ordinary)
                } else {
                    (ordinary, heredoc)
                };
                let expected = format!("let first = {first}\n\nlet second = {second}\n");
                let config = FormatConfig::default();
                let actual = format(&expected, &config).unwrap();
                assert_eq!(actual, expected);
                assert_eq!(format(&actual, &config).unwrap(), actual);
                let values = canonical_string_texts(&actual).unwrap();
                assert_eq!(values.len(), 2);
                assert_eq!(values[0], values[1]);
            }
        }
    }

    #[test]
    fn format_heredoc_opener_in_block_comment_is_verbatim() {
        let comment = "/* example <<-'EOT'\n  # 'body' ${name}  \n  EOT\n*/";
        let source = format!("{comment}\nlet value=\"body\"\n");
        let expected = format!("{comment}\nlet value = 'body'\n");
        let config = FormatConfig::default();
        let actual = format(&source, &config).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(format(&actual, &config).unwrap(), actual);
        assert_eq!(
            canonical_string_texts(&actual).unwrap(),
            canonical_string_texts(&source).unwrap()
        );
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
                    (0, false) => format!("a  {comment}\n    = 'x'"),
                    (1, true) => format!("a = {comment} 'x'"),
                    (1, false) => format!("a =  {comment}\n    'x'"),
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
                "id            # key\n    =           # value\n    'PolicyId'  # id",
            ),
            (
                "id // key\n= // value\n'PolicyId' // id",
                "id            // key\n    =           // value\n    'PolicyId'  // id",
            ),
            (
                "id # key\n/* equals */ = // value\n/* literal */ 'PolicyId' # id",
                "id                          # key\n    /* equals */ =            // value\n    /* literal */ 'PolicyId'  # id",
            ),
            (
                "id # key\n// more key\n= # value\n// more value\n'PolicyId'",
                "id  # key\n    // more key\n    =  # value\n    // more value\n    'PolicyId'",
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
            "let policy = {\n  version  # policy version\n    = '2012-10-17'\n  id      =  # explanation\n    'PolicyId'\n}\n",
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
                "name  # key\n    =   # value\n    'x'\n  id     =  # id\n    'id'",
            ),
            (
                "name // key\n= // value\n'x'\nid = // id\n'id'",
                "name  // key\n    =   // value\n    'x'\n  id     =  // id\n    'id'",
            ),
            (
                "name\n# key\n= /* value */ 'x'\nid = 'id'",
                "name  # key\n    = /* value */ 'x'\n  id     = 'id'",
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
                ("tags = # value\n", "tags =  # value\n"),
                (
                    "tags # key\n= // value\n",
                    "tags  # key\n    =   // value\n",
                ),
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
        let expected = "aws.s3.Bucket {\n  action = [\n    's3:GetObject',  # read\n    's3:PutObject',  # write\n  ]\n}\n";
        assert_eq!(
            result, expected,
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
    'a',  # post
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
