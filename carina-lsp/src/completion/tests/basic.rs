use super::*;
use tower_lsp::lsp_types::InsertTextFormat;

#[test]
#[ignore = "requires provider schemas"]
fn top_level_completion_replaces_prefix() {
    let provider = test_provider();
    let doc = create_document("aws.s");
    // Cursor at end of "aws.s" (line 0, col 5)
    let position = Position {
        line: 0,
        character: 5,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Find the aws.s3.Bucket completion
    let s3_completion = completions
        .iter()
        .find(|c| c.label == "aws.s3.Bucket")
        .expect("Should have aws.s3.Bucket completion");

    // Verify it uses text_edit, not insert_text
    assert!(
        s3_completion.text_edit.is_some(),
        "Should use text_edit for resource type completion"
    );

    // Verify the text_edit range starts at column 0 (beginning of "aws.s")
    if let Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(edit)) = &s3_completion.text_edit {
        assert_eq!(
            edit.range.start.character, 0,
            "Should replace from start of prefix"
        );
        assert_eq!(edit.range.end.character, 5, "Should replace up to cursor");
        assert!(
            edit.new_text.starts_with("aws.s3.Bucket"),
            "new_text should start with aws.s3.Bucket"
        );
    } else {
        panic!("Expected CompletionTextEdit::Edit");
    }
}

#[test]
#[ignore = "requires provider schemas"]
fn top_level_completion_with_leading_whitespace() {
    let provider = test_provider();
    let doc = create_document("    aws.e");
    // Cursor at end of "    aws.e" (line 0, col 9)
    let position = Position {
        line: 0,
        character: 9,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Find the aws.ec2.Vpc completion
    let vpc_completion = completions
        .iter()
        .find(|c| c.label == "aws.ec2.Vpc")
        .expect("Should have aws.ec2.Vpc completion");

    if let Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(edit)) = &vpc_completion.text_edit {
        // Should replace from column 4 (after whitespace) to cursor at 9
        assert_eq!(
            edit.range.start.character, 4,
            "Should replace from after whitespace"
        );
        assert_eq!(edit.range.end.character, 9, "Should replace up to cursor");
    } else {
        panic!("Expected CompletionTextEdit::Edit");
    }
}

#[test]
#[ignore = "requires provider schemas"]
fn top_level_completion_at_line_start() {
    let provider = test_provider();
    let doc = create_document("a");
    // Cursor at end of "a" (line 0, col 1)
    let position = Position {
        line: 0,
        character: 1,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Find the aws.ec2.Vpc completion (should still be offered)
    let vpc_completion = completions.iter().find(|c| c.label == "aws.ec2.Vpc");
    assert!(
        vpc_completion.is_some(),
        "Should offer aws.ec2.Vpc completion"
    );

    if let Some(c) = vpc_completion
        && let Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(edit)) = &c.text_edit
    {
        assert_eq!(
            edit.range.start.character, 0,
            "Should replace from line start"
        );
        assert_eq!(edit.range.end.character, 1, "Should replace up to cursor");
    }
}

#[test]
fn module_parameter_completion_with_directory_module() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();

    // Create a temporary directory structure
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    // Create module directory
    let module_dir = base_path.join("modules").join("web_tier");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");

    // Create main.crn with argument parameters
    let module_content = r#"
arguments {
vpc: aws.ec2.Vpc
cidr_blocks: list(Cidr)
enable_https: Bool = true
}

let web_sg = aws.ec2.SecurityGroup {
name = "web-sg"
}
"#;
    fs::write(module_dir.join("main.crn"), module_content).expect("Failed to write module file");

    // Create main file that imports the module
    let main_content = r#"let web_tier = use { source = "./modules/web_tier" }

web_tier {

}"#;
    let doc = create_document(main_content);

    // Cursor inside the module call block (line 3, after whitespace)
    let position = Position {
        line: 3,
        character: 4,
    };

    let completions = provider.complete_for_test(&doc, position, Some(base_path));

    // Should have module parameter completions
    assert!(!completions.is_empty(), "Should have completions");

    // Check for specific parameters
    let vpc_completion = completions.iter().find(|c| c.label == "vpc");
    assert!(
        vpc_completion.is_some(),
        "Should have vpc parameter completion"
    );
    if let Some(c) = vpc_completion {
        assert!(
            c.detail.as_ref().is_some_and(|d| d.contains("required")),
            "vpc should be marked as required"
        );
    }

    let cidr_completion = completions.iter().find(|c| c.label == "cidr_blocks");
    assert!(
        cidr_completion.is_some(),
        "Should have cidr_blocks parameter completion"
    );

    let https_completion = completions.iter().find(|c| c.label == "enable_https");
    assert!(
        https_completion.is_some(),
        "Should have enable_https parameter completion"
    );
    if let Some(c) = https_completion {
        assert!(
            !c.detail.as_ref().is_some_and(|d| d.contains("required")),
            "enable_https should NOT be marked as required (has default)"
        );
    }
}

#[test]
fn module_handle_output_dot_completion_uses_local_and_forwarded_resource_types() {
    use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema};

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        ResourceSchema::new("compute.Instance")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("arn", AttributeType::string()).build())
            .validate()
            .expect("instance schema fixture"),
    );
    schemas.insert(
        "mock",
        ResourceSchema::new("test.Consumer")
            .attribute(AttributeSchema::optional("direct", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("forwarded", AttributeType::string()).build())
            .validate()
            .expect("consumer schema fixture"),
    );
    let provider =
        CompletionProvider::new(Arc::new(schemas), vec!["mock".to_string()], vec![], vec![]);

    let fixture = tempfile::tempdir().expect("module handle completion fixture");
    let local = fixture.path().join("local");
    let relay = fixture.path().join("relay");
    std::fs::create_dir(&local).expect("create local module");
    std::fs::create_dir(&relay).expect("create relay module");
    std::fs::write(
        local.join("resources.crn"),
        "let instance = mock.compute.Instance { name = \"local\" }\n",
    )
    .expect("write local resource");
    std::fs::write(
        local.join("attributes.crn"),
        "attributes {\n  r = instance\n}\n",
    )
    .expect("write local handle output");
    std::fs::write(
        relay.join("arguments.crn"),
        "arguments {\n  x: mock.compute.Instance\n}\n",
    )
    .expect("write relay argument");
    std::fs::write(relay.join("attributes.crn"), "attributes {\n  r = x\n}\n")
        .expect("write forwarded handle output");

    let source = r#"let local_module = use { source = "./local" }
let relay_module = use { source = "./relay" }
let local = local_module {}
let source = mock.compute.Instance { name = "source" }
let relay = relay_module { x = source }

mock.test.Consumer {
  direct = local.r.
  forwarded = relay.r.
}
"#;
    std::fs::write(fixture.path().join("main.crn"), source).expect("write root fixture");
    let document = create_document(source);

    for (line, prefix, expected_prefix) in [
        (7, "  direct = local.r.", "local.r"),
        (8, "  forwarded = relay.r.", "relay.r"),
    ] {
        let completions = provider.complete_for_test(
            &document,
            Position::new(line, prefix.chars().count() as u32),
            Some(fixture.path()),
        );
        let labels = completions
            .iter()
            .map(|completion| completion.label.as_str())
            .collect::<Vec<_>>();
        for attribute in ["name", "arn"] {
            let label = format!("{expected_prefix}.{attribute}");
            assert!(
                labels.contains(&label.as_str()),
                "expected {label} after {prefix:?}, got: {labels:?}",
            );
        }
    }
}

#[test]
fn module_parameter_completion_for_let_binding_module_call() {
    // Regression test for #2423: inside `let <name> = <module> { <CURSOR> }`,
    // completion must surface the module's parameters (from `exports.crn` /
    // `arguments { ... }`). Previously the context walker excluded *all*
    // lines starting with `let `, so the named-binding form of a module
    // call was misclassified and the LSP returned an empty array. VS Code
    // then fell back to word-based suggestions.
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();

    // Multi-file directory fixture per CLAUDE.md "Directory-scoped, never
    // single-file" rule. Module lives in a sibling directory.
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    let module_dir = base_path.join("modules").join("github-oidc");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");

    let module_arguments = r#"
arguments {
role_name: String
policy_name: String
repository: String
}
"#;
    fs::write(module_dir.join("exports.crn"), module_arguments)
        .expect("Failed to write module exports");

    // Main file uses the let-binding form: `let bootstrap = github { ... }`.
    let main_content = r#"let github = use { source = "./modules/github-oidc" }

let bootstrap = github {
  gi
}
"#;
    let doc = create_document(main_content);

    // Cursor at end of `  gi` on line 3.
    let position = Position {
        line: 3,
        character: 4,
    };

    let completions = provider.complete_for_test(&doc, position, Some(base_path));

    assert!(
        !completions.is_empty(),
        "Should have module parameter completions for `let X = module {{ ... }}` form, \
         got empty (regression of #2423)"
    );

    let role_name = completions.iter().find(|c| c.label == "role_name");
    assert!(
        role_name.is_some(),
        "Should have role_name parameter completion. Got: {:?}",
        completions.iter().map(|c| &c.label).collect::<Vec<_>>()
    );

    let policy_name = completions.iter().find(|c| c.label == "policy_name");
    assert!(
        policy_name.is_some(),
        "Should have policy_name parameter completion"
    );
}

#[test]
fn module_parameter_completion_for_multiline_use_block() {
    // Regression test for the second bug uncovered by #2423: the real
    // `carina-rs/infra` tree writes `let <name> = use { ... }` across
    // multiple lines, with the `source = '...'` on its own line:
    //
    //   let github = use {
    //     source = '../../../modules/github-oidc'
    //   }
    //
    // `find_module_import_path` previously scanned line-by-line and only
    // recognized the single-line form, so it returned `None` here and the
    // user saw zero completions. The fix must scan across the body of the
    // `use` block. This fixture mirrors the production module's
    // `arguments { ... }` shape, including default values and dotted/list
    // types.
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();

    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    let module_dir = base_path.join("modules").join("github-oidc");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");

    // Match the real-infra module shape (multi-arg, default value, list type).
    let module_main = r#"arguments {
  github_repo        : String
  role_name          : String
  managed_policy_arns: list(IamPolicyArn) = []
  subject_patterns   : list(String)       = ["repo:${github_repo}:*"]
}
"#;
    fs::write(module_dir.join("main.crn"), module_main).expect("Failed to write module main.crn");

    // Main file uses the multi-line `use { ... }` form, exactly as the
    // real infra writes it.
    let main_content = r#"let github = use {
  source = './modules/github-oidc'
}

let bootstrap = github {
  gi
}
"#;
    let doc = create_document(main_content);

    // Cursor at end of `  gi` on line 5 (0-indexed).
    let position = Position {
        line: 5,
        character: 4,
    };

    let completions = provider.complete_for_test(&doc, position, Some(base_path));

    assert!(
        !completions.is_empty(),
        "Should have module parameter completions for multi-line `use {{ ... }}` block; \
         got empty (the real-infra reproduction of #2423). \
         Hint: `find_module_import_path` is line-by-line and won't find `source` on its own line."
    );

    let github_repo = completions.iter().find(|c| c.label == "github_repo");
    assert!(
        github_repo.is_some(),
        "Should have github_repo parameter completion. Got: {:?}",
        completions.iter().map(|c| &c.label).collect::<Vec<_>>()
    );

    let role_name = completions.iter().find(|c| c.label == "role_name");
    assert!(
        role_name.is_some(),
        "Should have role_name parameter completion"
    );

    let subject_patterns = completions.iter().find(|c| c.label == "subject_patterns");
    assert!(
        subject_patterns.is_some(),
        "Should have subject_patterns parameter completion (default value with list type)"
    );
}

#[test]
#[ignore = "requires provider schemas"]
fn instance_tenancy_completion_for_aws_vpc() {
    let provider = test_provider();
    let doc = create_document(
        r#"aws.ec2.Vpc {
name = "my-vpc"
instance_tenancy =
}"#,
    );
    // Cursor after "instance_tenancy = " (line 2, col 23)
    let position = Position {
        line: 2,
        character: 23,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Should have namespaced instance_tenancy completions
    let default_completion = completions
        .iter()
        .find(|c| c.label == "aws.ec2.Vpc.InstanceTenancy.default");
    assert!(
        default_completion.is_some(),
        "Should have 'aws.ec2.Vpc.InstanceTenancy.default' completion"
    );

    let dedicated_completion = completions
        .iter()
        .find(|c| c.label == "aws.ec2.Vpc.InstanceTenancy.dedicated");
    assert!(
        dedicated_completion.is_some(),
        "Should have 'aws.ec2.Vpc.InstanceTenancy.dedicated' completion"
    );
}

// Note: instance_tenancy_completion_for_awscc_vpc test was removed
// because generated schemas use AttributeType::String for instance_tenancy
// instead of the custom InstanceTenancy type that provides completions.

#[test]
#[ignore = "requires provider schemas"]
fn enum_completion_for_aws_s3_bucket_versioning_status() {
    let provider = test_provider();
    let doc = create_document(
        r#"aws.s3.Bucket {
versioning_status =
}"#,
    );
    let position = Position {
        line: 1,
        character: 24,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    assert!(
        completions
            .iter()
            .any(|c| c.label == "aws.s3.Bucket.VersioningStatus.Enabled"),
        "Should complete namespaced enum values from Enum schema metadata"
    );
    assert!(
        completions
            .iter()
            .any(|c| c.label == "aws.s3.Bucket.VersioningStatus.Suspended"),
        "Should include all enum variants"
    );
}

#[test]
#[ignore = "requires provider schemas"]
fn enum_completion_for_awscc_ipam_pool_address_family() {
    let provider = test_provider();
    let doc = create_document(
        r#"awscc.ec2.ipam_pool {
address_family =
}"#,
    );
    let position = Position {
        line: 1,
        character: 21,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    assert!(
        completions
            .iter()
            .any(|c| c.label == "awscc.ec2.ipam_pool.AddressFamily.IPv4"),
        "Should complete awscc enum values from Enum schema metadata"
    );
    assert!(
        completions
            .iter()
            .any(|c| c.label == "awscc.ec2.ipam_pool.AddressFamily.IPv6"),
        "Should include all enum variants"
    );
}

#[test]
#[ignore = "requires provider schemas"]
fn versioning_status_completion_for_s3_bucket() {
    let provider = test_provider();
    let doc = create_document(
        r#"aws.s3.Bucket {
name = "my-bucket"

}"#,
    );
    // Cursor inside s3_bucket block (line 2)
    let position = Position {
        line: 2,
        character: 4,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Should have versioning_status as attribute completion
    let versioning_completion = completions.iter().find(|c| c.label == "versioning_status");
    assert!(
        versioning_completion.is_some(),
        "Should have 'versioning_status' attribute completion"
    );
}

#[test]
#[ignore = "requires provider schemas"]
fn struct_field_completion_inside_nested_block() {
    let provider = test_provider();
    let doc = create_document(
        r#"awscc.ec2.SecurityGroup {
group_description = "test"
security_group_ingress {

}
}"#,
    );
    // Cursor inside the nested block (line 3)
    let position = Position {
        line: 3,
        character: 8,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Should have struct field completions
    let ip_protocol = completions.iter().find(|c| c.label == "ip_protocol");
    assert!(
        ip_protocol.is_some(),
        "Should have ip_protocol field completion"
    );

    let from_port = completions.iter().find(|c| c.label == "from_port");
    assert!(
        from_port.is_some(),
        "Should have from_port field completion"
    );

    let to_port = completions.iter().find(|c| c.label == "to_port");
    assert!(to_port.is_some(), "Should have to_port field completion");

    // ip_protocol should be marked as required
    if let Some(c) = ip_protocol {
        assert!(
            c.detail.as_ref().is_some_and(|d| d.contains("required")),
            "ip_protocol should be marked as required"
        );
    }

    // Should NOT have top-level resource attributes like group_description
    let group_desc = completions.iter().find(|c| c.label == "group_description");
    assert!(
        group_desc.is_none(),
        "Should not have resource-level attributes inside struct block"
    );
}

#[test]
fn nested_struct_field_completion_excludes_read_only_fields() {
    let provider = test_provider_with_nested_structs();
    let doc = create_document(
        r#"let r = test.nested.resource {
outer {
    inner {

    }
}
}"#,
    );
    let position = Position {
        line: 3,
        character: 8,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels = completions
        .iter()
        .map(|completion| completion.label.as_str())
        .collect::<Vec<_>>();

    assert_eq!(labels, vec!["leaf_field", "leaf_bool"]);
}

#[test]
fn nested_read_only_field_value_position_has_no_completions() {
    let provider = test_provider_with_nested_structs();
    let doc = create_document(
        r#"let r = test.nested.resource {
outer {
    inner {
        provider_leaf =
    }
}
}"#,
    );
    let position = Position {
        line: 3,
        character: 23,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels = completions
        .iter()
        .map(|completion| completion.label.as_str())
        .collect::<Vec<_>>();

    assert_eq!(labels, Vec::<&str>::new());
}

#[test]
fn shared_definition_fields_are_offered_only_on_the_writable_reference_path() {
    let provider = test_provider_with_shared_definition_paths();

    let writable = provider.struct_field_completions(
        &managed_selector("test.shared.resource"),
        &["tags".to_string()],
    );
    assert_eq!(
        writable
            .iter()
            .map(|completion| completion.label.as_str())
            .collect::<Vec<_>>(),
        vec!["key"]
    );

    let read_only = provider.struct_field_completions(
        &managed_selector("test.shared.resource"),
        &["effective_tags".to_string()],
    );
    assert!(
        read_only.is_empty(),
        "a provider-populated path must not offer its declared-required field"
    );
}

#[test]
#[ignore = "requires provider schemas"]
fn struct_field_value_completion_for_bool() {
    // Requires the real `awscc.ec2.flow_log` schema so the destination_options
    // struct resolves; previously this test passed only because the
    // fallback path returned `true`/`false` to every unresolved attribute
    // (the exact pollution #1974 fixed).
    let provider = test_provider();
    // flow_log's destination_options has Bool fields
    let doc = create_document(
        r#"let flow_log = awscc.ec2.flow_log {
destination_options {
    hive_compatible_partitions =
}
}"#,
    );
    // Cursor after "hive_compatible_partitions = " (line 2)
    let position = Position {
        line: 2,
        character: 37,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    let true_completion = completions.iter().find(|c| c.label == "true");
    assert!(
        true_completion.is_some(),
        "Should have 'true' completion for Bool struct field"
    );

    let false_completion = completions.iter().find(|c| c.label == "false");
    assert!(
        false_completion.is_some(),
        "Should have 'false' completion for Bool struct field"
    );
}

#[test]
#[ignore = "requires provider schemas"]
fn struct_field_completion_inside_second_repeated_block() {
    let provider = test_provider();
    let doc = create_document(
        r#"awscc.ec2.SecurityGroup {
group_description = "test"
security_group_ingress {
    ip_protocol = "tcp"
    from_port = 80
    to_port = 80
    cidr_ip = "0.0.0.0/0"
}
security_group_ingress {

}
}"#,
    );
    // Cursor inside the second nested block (line 9)
    let position = Position {
        line: 9,
        character: 8,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Should have struct field completions in the second block too
    let ip_protocol = completions.iter().find(|c| c.label == "ip_protocol");
    assert!(
        ip_protocol.is_some(),
        "Should have ip_protocol field completion in second repeated block"
    );

    let from_port = completions.iter().find(|c| c.label == "from_port");
    assert!(
        from_port.is_some(),
        "Should have from_port field completion in second repeated block"
    );
}

#[test]
#[ignore = "requires provider schemas"]
fn context_detection_returns_struct_context() {
    let provider = test_provider();
    let text = r#"awscc.ec2.SecurityGroup {
group_description = "test"
security_group_ingress {

}
}"#;
    // Cursor inside nested block
    let context = provider.get_completion_context(
        text,
        Position {
            line: 3,
            character: 8,
        },
    );
    assert!(
        matches!(
            context,
            CompletionContext::InsideStructBlock {
                ref selector,
                ref attr_path,
            } if selector == &managed_selector("awscc.ec2.SecurityGroup") && attr_path == &["security_group_ingress".to_string()]
        ),
        "Should detect InsideStructBlock context, got: {:?}",
        context
    );
}

#[test]
fn context_detection_type_position_in_arguments() {
    let provider = test_provider();
    let text = "arguments {\nvpc: aws.";
    let context = provider.get_completion_context(
        text,
        Position {
            line: 1,
            character: 9, // cursor after "vpc: aws."
        },
    );
    assert!(
        matches!(context, CompletionContext::InTypePosition),
        "Should detect InTypePosition for type annotation after colon, got: {:?}",
        context
    );
}

#[test]
#[ignore = "requires provider schemas"]
fn type_completion_uses_text_edit_to_replace_from_colon() {
    let provider = test_provider();
    // User has typed "vpc: aws." inside arguments block
    let doc = create_document("arguments {\nvpc: aws.");
    let position = Position {
        line: 1,
        character: 9, // cursor after "vpc: aws."
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Find any ref type completion (e.g., aws.s3.Bucket)
    let s3_completion = completions
        .iter()
        .find(|c| c.label == "aws.s3.Bucket")
        .expect("Should have aws.s3.Bucket type completion");

    // Must use text_edit (not insert_text) to avoid duplication with dotted identifiers
    assert!(
        s3_completion.text_edit.is_some(),
        "Type completion should use text_edit to handle dotted identifiers correctly"
    );

    // The text_edit range should start right after "vpc: " (column 5) and end at cursor (column 9)
    if let Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(edit)) = &s3_completion.text_edit {
        assert_eq!(
            edit.range.start.character, 5,
            "Should replace from right after colon and space"
        );
        assert_eq!(
            edit.range.end.character, 9,
            "Should replace up to cursor position"
        );
        assert_eq!(
            edit.new_text, "aws.s3.Bucket",
            "Insert text should be the resource type"
        );
    } else {
        panic!("Expected CompletionTextEdit::Edit");
    }
}

#[test]
#[ignore = "requires provider schemas"]
fn type_completion_with_empty_type() {
    let provider = test_provider();
    // User has typed "vpc: " inside arguments block
    let doc = create_document("arguments {\nvpc: ");
    let position = Position {
        line: 1,
        character: 5, // cursor right after "vpc: "
    };

    let completions = provider.complete_for_test(&doc, position, None);

    let s3_completion = completions
        .iter()
        .find(|c| c.label == "aws.s3.Bucket")
        .expect("Should have aws.s3.Bucket type completion");

    if let Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(edit)) = &s3_completion.text_edit {
        assert_eq!(
            edit.range.start.character, 5,
            "Should replace from right after colon and space"
        );
        assert_eq!(
            edit.range.end.character, 5,
            "Should replace up to cursor position"
        );
        assert_eq!(
            edit.new_text, "aws.s3.Bucket",
            "Insert text should be the resource type"
        );
    } else {
        panic!("Expected CompletionTextEdit::Edit");
    }
}

#[test]
fn provider_block_completion_suggests_region() {
    let provider = test_provider();
    let doc = create_document(
        r#"provider awscc {
    r
}"#,
    );
    // Cursor after "r" inside provider block (line 1, col 5)
    let position = Position {
        line: 1,
        character: 5,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Should have "region" as a completion
    let region_completion = completions.iter().find(|c| c.label == "region");
    assert!(
        region_completion.is_some(),
        "Should have 'region' attribute completion inside provider block. Got: {:?}",
        completions.iter().map(|c| &c.label).collect::<Vec<_>>()
    );
}

#[test]
fn provider_source_completion_advertises_registry_and_github_forms() {
    let provider = test_provider();
    let doc = create_document(
        r#"provider awscc {
    s
}"#,
    );
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 1,
            character: 5,
        },
        None,
    );
    let source = completions
        .iter()
        .find(|completion| completion.label == "source")
        .expect("provider block must offer the source attribute");

    assert_eq!(
        source.detail.as_deref(),
        Some("Provider source (e.g., carina-rs/<name>; alternatively github.com/owner/repo)")
    );
}

fn display_hint_provider() -> CompletionProvider {
    let regions = [
        ("acme.Location.us_central1", "Iowa"),
        ("acme.geography.Area.eu_west1", "Belgium"),
        ("acme2.Location.ca_central1", "Montreal"),
        ("aws.Region.ap_northeast_1", "Asia Pacific (Tokyo)"),
        ("awscc.Region.ap_northeast_1", "Asia Pacific (Tokyo)"),
    ]
    .into_iter()
    .map(|(value, description)| CompletionValue {
        value: value.into(),
        description: description.into(),
    })
    .collect();
    CompletionProvider::new(
        Arc::new(SchemaRegistry::new()),
        ["acme", "acme2", "aws", "awscc"].map(String::from).to_vec(),
        regions,
        vec![],
    )
}

#[test]
fn issue4765_region_completions_follow_provider_data() {
    let provider = display_hint_provider();
    for (name, expected) in [
        (
            "acme",
            vec!["acme.Location.us_central1", "acme.geography.Area.eu_west1"],
        ),
        ("aws", vec!["aws.Region.ap_northeast_1"]),
        ("awscc", vec!["awscc.Region.ap_northeast_1"]),
    ] {
        let source = format!("provider {name} {{\n  region = ");
        let position = crate::position::byte_offset_to_position(&source, source.len()).unwrap();
        let items = provider.complete_for_test(&create_document(&source), position, None);
        let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, expected, "provider {name}");
    }
}

#[test]
fn issue4765_region_context_uses_supplied_markers() {
    let provider = display_hint_provider();
    for (marker, name) in [
        ("acme.Location", "acme"),
        ("acme.Location.", "acme"),
        ("acme.Location.us_", "acme"),
        ("acme.geography.Area.", "acme"),
        ("aws.Region.", "aws"),
        ("awscc.Region", "awscc"),
    ] {
        let source = format!("let location = {marker}");
        let position = crate::position::byte_offset_to_position(&source, source.len()).unwrap();
        let context = provider.get_completion_context(&source, position);
        assert!(
            matches!(&context, CompletionContext::AfterProviderRegion { provider_name, .. } if provider_name == name),
            "{source}: {context:?}"
        );
    }
    let source = "let location = acme.Region.";
    assert!(
        !matches!(
            provider.get_completion_context(source, Position::new(0, source.len() as u32)),
            CompletionContext::AfterProviderRegion { .. }
        ),
        "a marker absent from the supplied values must not trigger region completion"
    );
}

#[test]
fn issue4765_region_context_ignores_single_segment_namespaces() {
    let mut provider = display_hint_provider();
    provider.region_completions_data.push(CompletionValue {
        value: "acme.us_central1".into(),
        description: "Iowa".into(),
    });
    for source in [
        "let location = acme",
        "let location = acme.",
        "let resource = acme.service.Type",
        "arguments {\n  resource: acme.service.Type",
        "let resource = acme.service.Type {",
    ] {
        let position = crate::position::byte_offset_to_position(source, source.len()).unwrap();
        let context = provider.get_completion_context(source, position);
        assert!(
            !matches!(context, CompletionContext::AfterProviderRegion { .. }),
            "{source}: {context:?}"
        );
    }
}

#[test]
fn issue4765_region_completions_filter_typed_marker() {
    let provider = display_hint_provider();
    for (marker, expected, description) in [
        ("acme.Location", "acme.Location.us_central1", "Iowa"),
        ("acme.Location.", "acme.Location.us_central1", "Iowa"),
        ("acme.Location.us_", "acme.Location.us_central1", "Iowa"),
        (
            "acme.geography.Area.",
            "acme.geography.Area.eu_west1",
            "Belgium",
        ),
        (
            "aws.Region.",
            "aws.Region.ap_northeast_1",
            "Asia Pacific (Tokyo)",
        ),
        (
            "awscc.Region",
            "awscc.Region.ap_northeast_1",
            "Asia Pacific (Tokyo)",
        ),
    ] {
        let source = format!("let location = {marker}");
        let position = crate::position::byte_offset_to_position(&source, source.len()).unwrap();
        let items = provider.complete_for_test(&create_document(&source), position, None);
        let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, [expected], "{source}");
        assert_eq!(items[0].insert_text.as_deref(), Some(expected));
        assert_eq!(items[0].detail.as_deref(), Some(description));
        assert_eq!(items[0].kind, Some(CompletionItemKind::ENUM_MEMBER));
    }
}

#[test]
fn issue4765_availability_zones_use_provider_and_last_segment() {
    let provider = display_hint_provider();
    let identity =
        carina_core::schema::TypeIdentity::new(Some("acme"), ["AvailabilityZone"], "ZoneName");
    let items = provider.availability_zone_completions(&identity);
    assert_eq!(items.len(), 8, "{items:?}");
    for (code, name) in [("us_central1", "Iowa"), ("eu_west1", "Belgium")] {
        for letter in ['a', 'b', 'c', 'd'] {
            let label = format!("acme.AvailabilityZone.ZoneName.{code}{letter}");
            let item = find_completion(&items, &label);
            assert_eq!(item.insert_text.as_deref(), Some(label.as_str()));
            assert_eq!(
                item.detail.as_deref(),
                Some(format!("{name} Zone {letter}").as_str())
            );
        }
    }
}

#[test]
fn issue4765_availability_zones_without_provider_are_empty() {
    let provider = display_hint_provider();
    let identity =
        carina_core::schema::TypeIdentity::new(None::<&str>, ["AvailabilityZone"], "ZoneName");
    let items = provider.availability_zone_completions(&identity);
    assert!(items.is_empty(), "{items:?}");
}

#[test]
#[ignore = "requires provider schemas"]
fn provider_block_region_value_completion() {
    let provider = test_provider();
    let doc = create_document(
        r#"provider awscc {
    region =
}"#,
    );
    // Cursor after "region = " (line 1, col 12)
    let position = Position {
        line: 1,
        character: 12,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Should have region value completions (like awscc.Region.ap_northeast_1)
    let has_region_value = completions
        .iter()
        .any(|c| c.label.contains("Region.ap_northeast_1"));
    assert!(
        has_region_value,
        "Should have region value completions after 'region = '. Got: {:?}",
        completions.iter().map(|c| &c.label).collect::<Vec<_>>()
    );
}

#[test]
fn context_detection_inside_provider_block() {
    let provider = test_provider();
    let text = r#"provider awscc {
    r
}"#;
    let context = provider.get_completion_context(
        text,
        Position {
            line: 1,
            character: 5,
        },
    );
    assert!(
        matches!(context, CompletionContext::InsideProviderBlock { ref provider_name } if provider_name == "awscc"),
        "Should detect InsideProviderBlock context, got: {:?}",
        context
    );
}

#[test]
#[ignore = "requires provider schemas"]
fn provider_block_region_completions_use_matching_namespace() {
    let provider = test_provider();

    // Inside "provider awscc { region = }", completions should only contain awscc.Region.*
    let doc = create_document(
        r#"provider awscc {
    region =
}"#,
    );
    let position = Position {
        line: 1,
        character: 12,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Should have awscc.Region completions
    let has_awscc_region = completions
        .iter()
        .any(|c| c.label.starts_with("awscc.Region."));
    assert!(
        has_awscc_region,
        "Inside 'provider awscc', should have awscc.Region.* completions. Got: {:?}",
        completions.iter().map(|c| &c.label).collect::<Vec<_>>()
    );

    // Should NOT have aws.Region completions
    let has_aws_region = completions
        .iter()
        .any(|c| c.label.starts_with("aws.Region."));
    assert!(
        !has_aws_region,
        "Inside 'provider awscc', should NOT have aws.Region.* completions. Got: {:?}",
        completions.iter().map(|c| &c.label).collect::<Vec<_>>()
    );
}

#[test]
#[ignore = "requires provider schemas"]
fn provider_block_region_completions_use_aws_namespace() {
    let provider = test_provider();

    // Inside "provider aws { region = }", completions should only contain aws.Region.*
    let doc = create_document(
        r#"provider aws {
    region =
}"#,
    );
    let position = Position {
        line: 1,
        character: 12,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    // Should have aws.Region completions
    let has_aws_region = completions
        .iter()
        .any(|c| c.label.starts_with("aws.Region."));
    assert!(
        has_aws_region,
        "Inside 'provider aws', should have aws.Region.* completions. Got: {:?}",
        completions.iter().map(|c| &c.label).collect::<Vec<_>>()
    );

    // Should NOT have awscc.Region completions
    let has_awscc_region = completions
        .iter()
        .any(|c| c.label.starts_with("awscc.Region."));
    assert!(
        !has_awscc_region,
        "Inside 'provider aws', should NOT have awscc.Region.* completions. Got: {:?}",
        completions.iter().map(|c| &c.label).collect::<Vec<_>>()
    );
}

#[test]
fn type_completion_includes_basic_types() {
    let provider = test_provider();
    let doc = create_document("arguments {\nvpc: ");
    let position = Position {
        line: 1,
        character: 5,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    for basic_type in &["String", "Int", "Bool", "Float"] {
        assert!(
            labels.contains(basic_type),
            "Type completions should include '{}'. Got: {:?}",
            basic_type,
            labels
        );
    }

    // Basic types should have TYPE_PARAMETER kind
    let string_completion = completions
        .iter()
        .find(|c| c.label == "String")
        .expect("Should have 'String' completion");
    assert_eq!(
        string_completion.kind,
        Some(CompletionItemKind::TYPE_PARAMETER)
    );

    // Built-in custom types should always appear (no provider needed)
    #[allow(clippy::iter_over_hash_type)]
    // commutative: completion membership assertions are independent per builtin
    for identity in carina_core::schema::builtin_type_registry().keys() {
        let builtin_custom = &identity.kind;
        assert!(
            labels.contains(&builtin_custom.as_str()),
            "Type completions should include built-in custom type '{}'. Got: {:?}",
            builtin_custom,
            labels
        );
    }
}

#[test]
fn completion_at_type_position_proposes_pascal_case_primitives() {
    let provider = test_provider();
    let doc = create_document("arguments {\nx: ");
    let position = Position {
        line: 1,
        character: 3,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(labels.contains(&"String"), "got: {:?}", labels);
    assert!(labels.contains(&"Int"), "got: {:?}", labels);
    assert!(labels.contains(&"Bool"), "got: {:?}", labels);
    assert!(labels.contains(&"Float"), "got: {:?}", labels);
    assert!(
        !labels.contains(&"string"),
        "lowercase 'string' should no longer appear, got: {:?}",
        labels
    );
}

#[test]
fn type_completion_includes_generic_constructors() {
    let provider = test_provider();
    let doc = create_document("arguments {\nitems: ");
    let position = Position {
        line: 1,
        character: 7,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"list("),
        "Type completions should include 'list('. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"map("),
        "Type completions should include 'map('. Got: {:?}",
        labels
    );
}

#[test]
fn type_completion_includes_custom_types() {
    let provider = test_provider_with_custom_types();
    let doc = create_document("arguments {\naddr: ");
    let position = Position {
        line: 1,
        character: 6,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    // Custom types from provider validators should appear
    assert!(
        labels.contains(&"Arn"),
        "Type completions should include 'Arn'. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"IamPolicyArn"),
        "Type completions should include 'IamPolicyArn'. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"AvailabilityZone"),
        "Type completions should include 'AvailabilityZone'. Got: {:?}",
        labels
    );
}

#[test]
fn type_completion_custom_types_inside_list() {
    let provider = test_provider_with_custom_types();
    let doc = create_document("arguments {\npolicies: list(");
    let position = Position {
        line: 1,
        character: 15,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"IamPolicyArn"),
        "Custom types should appear inside list(). Got: {:?}",
        labels
    );
}

#[test]
fn context_detection_type_position_in_fn_parameter() {
    let provider = test_provider();
    let text = "fn greet(name: ";
    let context = provider.get_completion_context(
        text,
        Position {
            line: 0,
            character: 15,
        },
    );
    assert!(
        matches!(context, CompletionContext::InTypePosition),
        "Should detect InTypePosition for fn parameter type annotation, got: {:?}",
        context
    );
}

#[test]
fn context_detection_type_position_in_fn_return_type() {
    let provider = test_provider();
    let text = "fn greet(name: String): ";
    let context = provider.get_completion_context(
        text,
        Position {
            line: 0,
            character: 24,
        },
    );
    assert!(
        matches!(context, CompletionContext::InTypePosition),
        "Should detect InTypePosition for fn return type annotation, got: {:?}",
        context
    );
}

#[test]
fn context_detection_not_type_position_inside_fn_body() {
    let provider = test_provider();
    let text = "fn greet(name: String) {\n  let x = ";
    let context = provider.get_completion_context(
        text,
        Position {
            line: 1,
            character: 10,
        },
    );
    assert!(
        !matches!(context, CompletionContext::InTypePosition),
        "Should NOT detect InTypePosition inside fn body, got: {:?}",
        context
    );
}

#[test]
fn context_detection_type_position_in_attributes() {
    let provider = test_provider();
    let text = "attributes {\noutput: ";
    let context = provider.get_completion_context(
        text,
        Position {
            line: 1,
            character: 8,
        },
    );
    assert!(
        matches!(context, CompletionContext::InTypePosition),
        "Should detect InTypePosition for attributes block type annotation, got: {:?}",
        context
    );
}

#[test]
fn enum_completion_derives_namespace_from_resource_type() {
    // When a Enum has name but no namespace (WASM provider case),
    // completions derive the namespace from the resource type and emit
    // fully-qualified identifiers.
    let provider = test_provider_with_nameless_enum();
    let doc = create_document(
        r#"awscc.s3.Bucket {
versioning_status =
}"#,
    );
    let position = Position {
        line: 1,
        character: 24,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"awscc.s3.Bucket.VersioningStatus.Enabled"),
        "expected fully-qualified enum identifier; got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"awscc.s3.Bucket.VersioningStatus.Suspended"),
        "expected all enum variants in fully-qualified form; got: {:?}",
        labels
    );
    assert!(
        !labels.contains(&"Enabled") && !labels.contains(&"Suspended"),
        "bare tail tokens must not be offered for namespaced enums; got: {:?}",
        labels
    );
    // Should NOT have quoted string format.
    assert!(
        !completions
            .iter()
            .any(|c| c.label == "\"Enabled\"" || c.label == "'Enabled'"),
        "Should not show quoted string format"
    );
}

#[test]
fn enum_completion_in_struct_derives_namespace() {
    // Enum inside a struct field also resolves via the resource type
    // and emits the fully-qualified form.
    let provider = test_provider_with_nameless_enum();
    let doc = create_document(
        r#"awscc.s3.Bucket {
versioning_configuration {
    status =
}
}"#,
    );
    let position = Position {
        line: 2,
        character: 14,
    };

    let completions = provider.complete_for_test(&doc, position, None);

    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"awscc.s3.Bucket.VersioningStatus.Enabled"),
        "expected fully-qualified enum identifier inside struct; got: {:?}",
        labels
    );
    assert!(
        !labels.contains(&"Enabled"),
        "bare tail token must not be offered inside struct; got: {:?}",
        labels
    );
}

#[test]
fn type_completion_inside_list_shows_basic_types() {
    let provider = test_provider();
    let doc = create_document("arguments {\nitems: list(s");
    let position = Position {
        line: 1,
        character: 13,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"String"),
        "Type completions inside list() should include 'String'. Got: {:?}",
        labels
    );
    assert!(
        !labels.contains(&"list("),
        "Type completions inside list() should NOT include 'list('. Got: {:?}",
        labels
    );
}

#[test]
fn type_completion_inside_map_shows_basic_types() {
    let provider = test_provider();
    let doc = create_document("arguments {\ndata: map(");
    let position = Position {
        line: 1,
        character: 11,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"String"),
        "Type completions inside map() should include 'String'. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"Int"),
        "Type completions inside map() should include 'Int'. Got: {:?}",
        labels
    );
}

#[test]
fn module_binding_completion_at_top_level() {
    let provider = test_provider();
    let doc = create_document("let github = use { source = './modules/github-oidc' }\n\ng");
    let position = Position {
        line: 2,
        character: 1,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"github"),
        "Top-level completions should include module binding 'github'. Got: {:?}",
        labels
    );

    let github_completion = completions.iter().find(|c| c.label == "github").unwrap();
    assert_eq!(github_completion.kind, Some(CompletionItemKind::MODULE));
}

#[test]
fn module_call_scaffolding_includes_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    let module_dir = tmp.path().join("modules").join("web");
    std::fs::create_dir_all(&module_dir).unwrap();
    std::fs::write(
        module_dir.join("main.crn"),
        "arguments {\n  name: String\n  port: Int\n}\n",
    )
    .unwrap();

    let provider = test_provider();
    let doc = create_document("let web = use { source = './modules/web' }\n\nw");
    let position = Position {
        line: 2,
        character: 1,
    };

    let completions = provider.complete_for_test(&doc, position, Some(tmp.path()));
    let web_completion = completions
        .iter()
        .find(|c| c.label == "web")
        .expect("Should have 'web' completion");

    let snippet = web_completion.insert_text.as_deref().unwrap();
    assert!(
        snippet.contains("name") && snippet.contains("port"),
        "Scaffold should include all arguments. Got:\n{}",
        snippet
    );
}

#[test]
fn unknown_attribute_fallback_has_no_type_pollution() {
    // When value completion cannot resolve the attribute's type (the
    // attribute isn't in the schema), the fallback must not inject
    // concrete values of arbitrary types. `true`/`false` belong to Bool;
    // `aws.Region.*` belong to Region. Built-in functions are no longer
    // emitted at the bare value position either (#2643) — their return
    // types are too coarse to honor a Custom-typed receiver, and a
    // popup full of builtins crowded out the in-scope reference
    // candidates that the user was actually after.
    use carina_core::schema::{AttributeSchema, AttributeType, CompletionValue, ResourceSchema};
    use std::sync::Arc;

    let schema = ResourceSchema::new("foo.bar")
        .attribute(AttributeSchema::optional("known_attr", AttributeType::string()).build());
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "test",
        schema.validate().expect("schema fixture must be valid"),
    );
    let regions = vec![CompletionValue {
        value: "aws.Region.ap_northeast_1".to_string(),
        description: "Tokyo".into(),
    }];
    let provider = CompletionProvider::new(
        Arc::new(schemas),
        vec!["test".to_string(), "aws".to_string()],
        regions,
        vec![],
    );
    // Cursor after `nonexistent_attr = ` — `nonexistent_attr` has no schema.
    let doc = create_document("test.foo.bar {\n  nonexistent_attr = \n}\n");
    let position = Position {
        line: 1,
        character: 22,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        !labels.contains(&"true") && !labels.contains(&"false"),
        "Bool values must not leak into unknown-attribute fallback. Got: {:?}",
        labels
    );
    assert!(
        !labels.iter().any(|l| l.starts_with("aws.Region.")),
        "Region values must not leak into unknown-attribute fallback. Got: {:?}",
        labels
    );
    // Built-ins are intentionally suppressed at the bare value
    // position (#2643). The pre-existing precedents in `971f1b78`
    // (struct attrs hide builtins) and `45f9d0b6` (post-`binding.`
    // hides builtins) extend here.
    assert!(
        !labels.contains(&"join"),
        "Built-in functions should not appear at bare value position (#2643). Got: {:?}",
        labels
    );
}

#[test]
fn enum_completion_inside_for_loop_body() {
    // Regression for #1974: inside a `for` body, the enclosing resource_type
    // must still be detected so Enum completions fire. Previously the
    // for's opening `{` tripped the context detector into brace_depth >= 1
    // before the resource block's `{`, and `extract_resource_type` was only
    // consulted at brace_depth == 0 — so the resource schema was missed,
    // falling through to `generic_value_completions` (regions, true/false).
    let provider = test_provider_with_enum_and_regions();
    let doc = create_document(
        r#"let items = [1, 2]
for item in items {
  awscc.s3.Bucket {
    versioning_status =
  }
}
"#,
    );
    // Cursor after `    versioning_status = ` on line 3 (0-indexed)
    let position = Position {
        line: 3,
        character: 25,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"awscc.s3.Bucket.VersioningStatus.Enabled"),
        "Enum 'Enabled' must still be offered (fully-qualified) inside a for body. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"awscc.s3.Bucket.VersioningStatus.Suspended"),
        "Enum 'Suspended' must still be offered (fully-qualified) inside a for body. Got: {:?}",
        labels
    );
    assert!(
        !labels.iter().any(|l| l.starts_with("aws.Region.")),
        "Region values must not pollute Enum completions inside for body. Got: {:?}",
        labels
    );
    assert!(
        !labels.contains(&"true") && !labels.contains(&"false"),
        "Boolean values must not pollute Enum completions. Got: {:?}",
        labels
    );
}

#[test]
fn resource_attribute_completion_inside_let_for_expression() {
    let schema = ResourceSchema::new("s3.Bucket")
        .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
        .attribute(AttributeSchema::optional("force_destroy", AttributeType::bool()).build());
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "aws",
        schema.validate().expect("schema fixture must be valid"),
    );
    let provider =
        CompletionProvider::new(Arc::new(schemas), vec!["aws".to_string()], vec![], vec![]);
    let text = "let xs = for v in vs {\n  aws.s3.Bucket {\n    ";
    let completions = provider.complete_for_test(&create_document(text), Position::new(2, 4), None);
    let labels: Vec<&str> = completions.iter().map(|item| item.label.as_str()).collect();

    assert!(labels.contains(&"name"), "{labels:?}");
    assert!(labels.contains(&"force_destroy"), "{labels:?}");
}

#[test]
fn enum_completion_inside_nested_for_loop_body() {
    // Two stacked `for` bodies still have to see through to the resource
    // type inside. Regression safety net for the for_body_depth tracker.
    let provider = test_provider_with_enum_and_regions();
    let doc = create_document(
        r#"for a in [1] {
  for b in [2] {
    awscc.s3.Bucket {
      versioning_status =
    }
  }
}
"#,
    );
    // Cursor on line 3 after `      versioning_status = `
    let position = Position {
        line: 3,
        character: 27,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"awscc.s3.Bucket.VersioningStatus.Enabled"),
        "Enum candidate (fully-qualified) must reach nested for body. Got: {:?}",
        labels
    );
    assert!(
        !labels.iter().any(|l| l.starts_with("aws.Region.")),
        "No region pollution in nested for body. Got: {:?}",
        labels
    );
}

#[test]
fn for_loop_binding_suggested_in_body_value_position() {
    let provider = test_provider_single_attr();
    let doc =
        create_document("for name, account_id in items {\n  test.foo.bar {\n    attr = \n  }\n}\n");
    // Cursor after `    attr = ` on line 2 (0-indexed)
    let position = Position {
        line: 2,
        character: 11,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"name"),
        "map-form for binding 'name' should be suggested in body. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"account_id"),
        "map-form for binding 'account_id' should be suggested in body. Got: {:?}",
        labels
    );
}

#[test]
fn for_loop_binding_not_suggested_outside_body() {
    let provider = test_provider_single_attr();
    let doc = create_document(
        "for item in items {\n  test.foo.bar {\n    attr = x\n  }\n}\ntest.foo.bar {\n  attr = \n}\n",
    );
    // Cursor on line 6 after `  attr = ` — outside the for body
    let position = Position {
        line: 6,
        character: 9,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        !labels.contains(&"item"),
        "for-loop binding should not leak outside its body. Got: {:?}",
        labels
    );
}

#[test]
fn for_loop_discard_not_suggested() {
    let provider = test_provider_single_attr();
    let doc =
        create_document("for _, account_id in items {\n  test.foo.bar {\n    attr = \n  }\n}\n");
    let position = Position {
        line: 2,
        character: 11,
    };

    let completions = provider.complete_for_test(&doc, position, None);
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        !labels.contains(&"_"),
        "'_' discard marker must not be suggested. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"account_id"),
        "named binding alongside discard should still be suggested. Got: {:?}",
        labels
    );
}

#[test]
fn import_path_completion_lists_directories_only() {
    // Modules are directory-scoped (issue #1997). Stray `.crn` files next to
    // module directories must NOT be suggested as import targets — the
    // resolver would reject them with NotADirectory.
    let tmp = tempfile::tempdir().unwrap();
    let modules_dir = tmp.path().join("modules");
    std::fs::create_dir_all(&modules_dir).unwrap();
    std::fs::write(
        modules_dir.join("web.crn"),
        "arguments {\n  name: String\n}\n",
    )
    .unwrap();
    std::fs::create_dir_all(modules_dir.join("shared")).unwrap();

    let provider = test_provider();
    let source = "let web = use { source = './modules/";
    let doc = create_document(source);
    let position = Position {
        line: 0,
        character: source.chars().count() as u32,
    };

    let completions = provider.complete_for_test(&doc, position, Some(tmp.path()));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"shared/"),
        "Should suggest 'shared/' directory. Got: {:?}",
        labels
    );
    assert!(
        !labels.contains(&"web"),
        "Must NOT suggest 'web' for a standalone .crn file. Got: {:?}",
        labels
    );
}

/// Regression for #2196.
///
/// When the user starts typing a path with just `.`, we used to return zero
/// completions because `.` was treated as a filename prefix and the hidden
/// filter at the top of `import_path_completions` rejected every matching
/// entry (`.`, `..`, `.something`). The fix offers `./` and `../` as
/// navigation anchors so the user can start walking the tree.
#[test]
fn import_path_completion_offers_dot_anchors_for_partial_dot() {
    let tmp = tempfile::tempdir().unwrap();
    // Leaf dir with no sibling module dirs — mirrors infra/aws/management/github-oidc/.
    let leaf = tmp.path().join("leaf");
    std::fs::create_dir_all(&leaf).unwrap();

    let provider = test_provider();
    let source = "let web = use { source = '.";
    let doc = create_document(source);
    let position = Position {
        line: 0,
        character: source.chars().count() as u32,
    };

    let completions = provider.complete_for_test(&doc, position, Some(&leaf));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"./"),
        "Should offer './' anchor for partial '.'. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"../"),
        "Should offer '../' anchor for partial '.'. Got: {:?}",
        labels
    );
}

/// Regression for #2196.
///
/// Empty partial (`source = '|'`) must still give the user an entry point
/// when the current directory has no module subdirs. The anchors `./` and
/// `../` are that entry point.
#[test]
fn import_path_completion_offers_dot_anchors_for_empty_partial() {
    let tmp = tempfile::tempdir().unwrap();
    let leaf = tmp.path().join("leaf");
    std::fs::create_dir_all(&leaf).unwrap();

    let provider = test_provider();
    let source = "let web = use { source = '";
    let doc = create_document(source);
    let position = Position {
        line: 0,
        character: source.chars().count() as u32,
    };

    let completions = provider.complete_for_test(&doc, position, Some(&leaf));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"./"),
        "Should offer './' anchor for empty partial. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"../"),
        "Should offer '../' anchor for empty partial. Got: {:?}",
        labels
    );
}

/// Regression for #2196.
///
/// Partial `..` is the user starting to type `../`. Same anchor behavior as
/// `.` — must not get eaten by the hidden-file filter.
#[test]
fn import_path_completion_offers_dot_anchors_for_partial_double_dot() {
    let tmp = tempfile::tempdir().unwrap();
    let leaf = tmp.path().join("leaf");
    std::fs::create_dir_all(&leaf).unwrap();

    let provider = test_provider();
    let source = "let web = use { source = '..";
    let doc = create_document(source);
    let position = Position {
        line: 0,
        character: source.chars().count() as u32,
    };

    let completions = provider.complete_for_test(&doc, position, Some(&leaf));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"../"),
        "Should offer '../' anchor for partial '..'. Got: {:?}",
        labels
    );
}

/// Regression for #2196.
///
/// Once the user has committed to a direction (`../`), the anchors should
/// NOT keep showing up — the user wants the contents of the parent dir,
/// not more navigation markers.
#[test]
fn import_path_completion_does_not_offer_anchors_after_slash() {
    let tmp = tempfile::tempdir().unwrap();
    // Structure:
    //   tmp/leaf/           (base_path — no siblings of its own)
    //   tmp/sibling_a/
    //   tmp/sibling_b/
    let leaf = tmp.path().join("leaf");
    std::fs::create_dir_all(&leaf).unwrap();
    std::fs::create_dir_all(tmp.path().join("sibling_a")).unwrap();
    std::fs::create_dir_all(tmp.path().join("sibling_b")).unwrap();

    let provider = test_provider();
    let source = "let web = use { source = '../";
    let doc = create_document(source);
    let position = Position {
        line: 0,
        character: source.chars().count() as u32,
    };

    let completions = provider.complete_for_test(&doc, position, Some(&leaf));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"sibling_a/"),
        "Should list sibling_a/ from parent dir. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"sibling_b/"),
        "Should list sibling_b/ from parent dir. Got: {:?}",
        labels
    );
    assert!(
        !labels.contains(&"./"),
        "Should NOT offer './' anchor when partial already ends with '/'. Got: {:?}",
        labels
    );
    assert!(
        !labels.contains(&"../"),
        "Should NOT offer '../' anchor when partial already ends with '/'. Got: {:?}",
        labels
    );
}

/// Regression guard for #2196: at `'../` the completion must list entries
/// of the parent directory, not be empty. Mirrors the real
/// `infra/aws/management/github-oidc/main.crn` case where the user needs
/// to walk out of the leaf dir to reach `modules/`.
#[test]
fn use_source_path_completion_lists_parent_at_double_dot_slash() {
    let tmp = tempfile::tempdir().unwrap();
    // Structure:
    //   tmp/leaf/             <- base_path (opened .crn lives here)
    //   tmp/sibling_alpha/
    //   tmp/sibling_beta/
    let leaf = tmp.path().join("leaf");
    std::fs::create_dir_all(&leaf).unwrap();
    std::fs::create_dir_all(tmp.path().join("sibling_alpha")).unwrap();
    std::fs::create_dir_all(tmp.path().join("sibling_beta")).unwrap();

    let provider = test_provider();
    // Multi-line mid-typing shape — exactly what the editor sends.
    let source = "let x = use {\n  source = '../";
    let doc = create_document(source);
    let last_line = source.lines().next_back().unwrap_or("");
    let position = Position {
        line: 1,
        character: last_line.chars().count() as u32,
    };

    let completions = provider.complete_for_test(&doc, position, Some(&leaf));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"sibling_alpha/"),
        "Should list 'sibling_alpha/' from parent at '../'. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"sibling_beta/"),
        "Should list 'sibling_beta/' from parent at '../'. Got: {:?}",
        labels
    );
}

/// Regression guard for #2196: path completion inside `use { source = '...' }`
/// must work when `use {` and the `source` attribute are on separate lines.
/// This is the real shape users type in practice; the single-line form was
/// covered by `import_path_completion_lists_directories_only` but the
/// multi-line shape broke after the `import` → `use` rename (#2186).
#[test]
fn use_source_path_completion_works_multiline() {
    let tmp = tempfile::tempdir().unwrap();
    let modules_dir = tmp.path().join("modules");
    std::fs::create_dir_all(modules_dir.join("network")).unwrap();
    std::fs::create_dir_all(modules_dir.join("shared")).unwrap();

    let provider = test_provider();
    // Realistic multi-line shape — `use {` on line 0, `source = '...` on line 1.
    let source = "let net = use {\n  source = './modules/";
    let doc = create_document(source);
    let last_line = source.lines().next_back().unwrap_or("");
    let position = Position {
        line: 1,
        character: last_line.chars().count() as u32,
    };

    let completions = provider.complete_for_test(&doc, position, Some(tmp.path()));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"network/"),
        "Should suggest 'network/' directory under './modules/'. Got: {:?}",
        labels
    );
    assert!(
        labels.contains(&"shared/"),
        "Should suggest 'shared/' directory under './modules/'. Got: {:?}",
        labels
    );
}

/// Regression guard for #2196: same multi-line shape, but with the `}` on a
/// trailing line already present in the buffer (as it would be in a real
/// editor that auto-closes the brace). `get_completion_context` must stop
/// walking at the cursor line; trailing `}` after that must not affect
/// `in_use_block` state.
#[test]
fn use_source_path_completion_works_multiline_with_trailing_brace() {
    let tmp = tempfile::tempdir().unwrap();
    let modules_dir = tmp.path().join("modules");
    std::fs::create_dir_all(modules_dir.join("network")).unwrap();

    let provider = test_provider();
    let source = "let net = use {\n  source = './modules/\n}";
    let doc = create_document(source);
    // Cursor sits at the end of line 1 (the `source = '...` line), BEFORE
    // the trailing brace on line 2.
    let second_line = source.lines().nth(1).unwrap_or("");
    let position = Position {
        line: 1,
        character: second_line.chars().count() as u32,
    };

    let completions = provider.complete_for_test(&doc, position, Some(tmp.path()));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"network/"),
        "Should suggest 'network/' directory even when buffer has a trailing `}}`. Got: {:?}",
        labels
    );
}

/// Build the multi-file fixture used by the #2446 sibling-use
/// completion tests. Layout:
///
///   <tmp>/modules/github-oidc/main.crn   — `arguments { <args> }`
///   <tmp>/consumer/imports.crn           — `let github = use { source = '../modules/github-oidc' }`
///   <tmp>/consumer/main.crn              — `<main_text>`
///
/// Returns `(tempdir, consumer_dir_path)`.
fn sibling_use_module_fixture(
    args_block: &str,
    main_text: &str,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let module_dir = base.join("modules").join("github-oidc");
    std::fs::create_dir_all(&module_dir).unwrap();
    std::fs::write(
        module_dir.join("main.crn"),
        format!("arguments {{\n{args_block}\n}}\n"),
    )
    .unwrap();
    let consumer = base.join("consumer");
    std::fs::create_dir(&consumer).unwrap();
    std::fs::write(
        consumer.join("imports.crn"),
        "let github = use {\n  source = '../modules/github-oidc'\n}\n",
    )
    .unwrap();
    std::fs::write(consumer.join("main.crn"), main_text).unwrap();
    (tmp, consumer)
}

/// Issue #2446: when `let X = use { source = '...' }` lives in a sibling
/// `.crn` file, completion inside `X { ... }` in `main.crn` must offer
/// the module's `arguments {}` parameters. Same class as PR #2120 / PR
/// #2118: per-file blind spot in an LSP feature that should be
/// directory-scoped.
#[test]
fn module_parameter_completion_with_sibling_use_decl() {
    let main_text = "github {\n  \n}\n";
    let (_tmp, consumer) =
        sibling_use_module_fixture("  github_repo: String\n  role_name  : String", main_text);

    let provider = test_provider();
    let doc = create_document(main_text);
    // Cursor on the empty body line at column 2.
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 1,
            character: 2,
        },
        Some(consumer.as_path()),
    );

    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"github_repo"),
        "expected `github_repo` parameter completion when `let X = use {{...}}` lives in a sibling `.crn`, got: {labels:?}"
    );
    assert!(
        labels.contains(&"role_name"),
        "expected `role_name` parameter completion, got: {labels:?}"
    );
}

/// Discard binding (`let _ = use {...}`) must not surface a `_ { ... }`
/// snippet completion. Pre-existing guard at `top_level.rs` skips
/// `binding == "_"`; this test pins that guard against regression now
/// that the snippet loop walks merged-directory text (#2446).
#[test]
fn top_level_module_call_completion_skips_discard_binding() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let module_dir = base.join("modules").join("noop");
    std::fs::create_dir_all(&module_dir).unwrap();
    std::fs::write(module_dir.join("main.crn"), "arguments {\n  x: String\n}\n").unwrap();
    let consumer = base.join("consumer");
    std::fs::create_dir(&consumer).unwrap();
    std::fs::write(
        consumer.join("imports.crn"),
        "let _ = use {\n  source = '../modules/noop'\n}\n",
    )
    .unwrap();
    let main_text = "";
    std::fs::write(consumer.join("main.crn"), main_text).unwrap();

    let provider = test_provider();
    let doc = create_document(main_text);
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 0,
            character: 0,
        },
        Some(consumer.as_path()),
    );

    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        !labels.contains(&"_"),
        "discard binding `_` must not surface a module-call completion, got: {labels:?}"
    );
}

/// Issue #2446 (top-level form): the `module call` snippet completion
/// must also surface bindings whose `let X = use {...}` lives in a
/// sibling `.crn`. Without this, typing at the top of `main.crn` does
/// not offer the `X { ... }` scaffold.
#[test]
fn top_level_module_call_completion_with_sibling_use_decl() {
    // Empty buffer (top-level position). The user is about to type a
    // module-call binding name; completion must include `github` from
    // the sibling `imports.crn`.
    let main_text = "";
    let (_tmp, consumer) = sibling_use_module_fixture("  github_repo: String", main_text);

    let provider = test_provider();
    let doc = create_document(main_text);
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 0,
            character: 0,
        },
        Some(consumer.as_path()),
    );

    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"github"),
        "expected `github` module-call completion from sibling `let X = use {{...}}`, got: {labels:?}"
    );
}

/// Issue #2621: value-position completion inside a module call must
/// surface candidates derived from the called module's `arguments {}`
/// declaration. For closed-set string types (`'dev' | 'prod'`,
/// introduced in #2611), the candidates are the literal members.
#[test]
fn module_call_value_completion_string_literal_union() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    let module_dir = base_path.join("usecases").join("registry-deploy");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");
    let module_main = r#"arguments {
  environment: 'dev' | 'prod'
}
"#;
    fs::write(module_dir.join("main.crn"), module_main).expect("Failed to write module");

    // Consumer: `let rd = registry_deploy { environment = <CURSOR> }`.
    let main_content = r#"let registry_deploy = use {
  source = './usecases/registry-deploy'
}

let rd = registry_deploy {
  environment =
}
"#;
    let doc = create_document(main_content);

    // Cursor sits one past the `= ` on line 5 (0-indexed).
    let position = Position {
        line: 5,
        character: 16,
    };
    let completions = provider.complete_for_test(&doc, position, Some(base_path));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"'dev'"),
        "expected 'dev' literal candidate after `environment = `, got: {labels:?}"
    );
    assert!(
        labels.contains(&"'prod'"),
        "expected 'prod' literal candidate after `environment = `, got: {labels:?}"
    );
}

/// Issue #2621: a module-call argument with `arguments {}` declared in
/// `main.crn` (not `exports.crn`) must still expose its parameter names
/// for completion. Mirrors the `usecases/<name>/main.crn` shape from
/// the issue body.
#[test]
fn module_call_arg_name_completion_arguments_in_main_crn() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    let module_dir = base_path.join("usecases").join("registry-deploy");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");
    let module_main = r#"arguments {
  oidc_provider_arn: IamOidcProviderArn
  environment      : 'dev' | 'prod'
}
"#;
    fs::write(module_dir.join("main.crn"), module_main).expect("Failed to write module");

    let main_content = r#"let registry_deploy = use {
  source = './usecases/registry-deploy'
}

let rd = registry_deploy {
  o
}
"#;
    let doc = create_document(main_content);

    let position = Position {
        line: 5,
        character: 3,
    };
    let completions = provider.complete_for_test(&doc, position, Some(base_path));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"oidc_provider_arn"),
        "expected `oidc_provider_arn` arg-name completion, got: {labels:?}"
    );
    assert!(
        labels.contains(&"environment"),
        "expected `environment` arg-name completion, got: {labels:?}"
    );
}

/// Issue #2621: value-position completion must work when the
/// `let X = use { ... }` declaration lives in a sibling `.crn`, not the
/// edited buffer. This is the real-infra shape (#2446-style cross-file
/// resolution).
#[test]
fn module_call_value_completion_with_sibling_use_decl() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    let module_dir = base_path.join("usecases").join("registry-deploy");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");
    fs::write(
        module_dir.join("main.crn"),
        "arguments {\n  environment: 'dev' | 'prod'\n}\n",
    )
    .expect("Failed to write module");

    // `let X = use { ... }` in a sibling file; consumer in the buffer.
    fs::write(
        base_path.join("imports.crn"),
        "let registry_deploy = use {\n  source = './usecases/registry-deploy'\n}\n",
    )
    .expect("Failed to write imports");

    let main_content = "let rd = registry_deploy {\n  environment =\n}\n";
    let doc = create_document(main_content);
    let position = Position {
        line: 1,
        character: 16,
    };
    let completions = provider.complete_for_test(&doc, position, Some(base_path));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"'dev'"),
        "expected 'dev' literal candidate (sibling-`use` shape), got: {labels:?}"
    );
}

#[test]
fn module_call_provider_enum_completion_uses_owner_declaration_and_filters_structural_binding() {
    let provider = test_provider_with_enum_shadow_schema();
    let fixture = tempfile::tempdir().expect("module enum completion fixture");
    let module = fixture.path().join("modules/inner");
    std::fs::create_dir_all(&module).expect("create module directory");
    std::fs::write(
        module.join("arguments.crn"),
        "arguments {\n  event_type: awscc.cloudfront.Distribution.EventType\n}\n",
    )
    .expect("write module signature");
    std::fs::write(
        fixture.path().join("bindings.crn"),
        "let viewer_request = awscc.test.Source { name = \"shadow\" }\n",
    )
    .expect("write sibling binding");
    let main = r#"let inner = use { source = "./modules/inner" }

inner {
  event_type =
}
"#;
    std::fs::write(fixture.path().join("main.crn"), main).expect("write module call");
    let doc = create_enum_shadow_document(main);
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 3,
            character: "  event_type =".chars().count() as u32,
        },
        Some(fixture.path()),
    );
    let labels = completions
        .iter()
        .map(|completion| completion.label.as_str())
        .collect::<Vec<_>>();

    assert!(
        labels.contains(&"awscc.cloudfront.Distribution.EventType.viewer_request"),
        "provider SchemaType completion must use the owner-indexed enum declaration: {labels:#?}",
    );
    assert!(
        !labels.contains(&"viewer_request"),
        "a structural binding must not be presented as a provider-enum value: {labels:#?}",
    );
}

/// Issue #2621: a specific ARN-family semantic type
/// (e.g. `IamOidcProviderArn`) must NOT surface the generic
/// `arn:partition:service:region:account:resource` snippet — its
/// shape is too loose to satisfy the type's constraints, and a
/// properly-typed binding ref (offered separately via the
/// `<binding>.<field>` path) is the right candidate.
#[test]
fn module_call_value_completion_specific_arn_type_skips_generic_snippet() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    let module_dir = base_path.join("usecases").join("registry-deploy");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");
    fs::write(
        module_dir.join("main.crn"),
        "arguments {\n  oidc_provider_arn: IamOidcProviderArn\n}\n",
    )
    .expect("Failed to write module");

    let main_content = r#"let registry_deploy = use {
  source = './usecases/registry-deploy'
}

let rd = registry_deploy {
  oidc_provider_arn =
}
"#;
    let doc = create_document(main_content);
    let position = Position {
        line: 5,
        character: 22,
    };
    let completions = provider.complete_for_test(&doc, position, Some(base_path));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        !labels
            .iter()
            .any(|l| l.starts_with("'arn:") && l.contains("partition")),
        "specific ARN types must not surface the generic ARN-snippet template, \
         got: {labels:?}"
    );
}

/// Issue #2621: `arguments` typed `Bool` should offer `true` / `false`
/// at the value position. Validates the generic dispatch works for
/// non-ARN, non-literal types too.
#[test]
fn module_call_value_completion_bool_offers_true_false() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    let module_dir = base_path.join("modules").join("toggle");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");
    fs::write(
        module_dir.join("main.crn"),
        "arguments {\n  enabled: Bool\n}\n",
    )
    .expect("Failed to write module");

    let main_content = r#"let toggle = use {
  source = './modules/toggle'
}

let t = toggle {
  enabled =
}
"#;
    let doc = create_document(main_content);
    let position = Position {
        line: 5,
        character: 12,
    };
    let completions = provider.complete_for_test(&doc, position, Some(base_path));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"true"),
        "expected `true` candidate for Bool arg, got: {labels:?}"
    );
    assert!(
        labels.contains(&"false"),
        "expected `false` candidate for Bool arg, got: {labels:?}"
    );
}

/// Issue #2621: at the value position of a module-call argument the
/// LSP must offer `<upstream_binding>.<exported_name>` candidates for
/// every in-scope `upstream_state` binding whose published export's
/// declared `TypeExpr` is compatible with the cursor's target type.
/// Mirrors the real `infra/registry/dev/registry-deploy/` shape from
/// the issue body: `let bootstrap = upstream_state {...}` lives in
/// `backend.crn`, the consumer's module call lives in `main.crn`.
#[test]
fn module_call_value_completion_offers_upstream_state_export_ref() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    // Upstream project (`../bootstrap`): publishes `oidc_provider_arn`.
    let upstream_dir = base_path.join("registry").join("dev").join("bootstrap");
    fs::create_dir_all(&upstream_dir).expect("Failed to create upstream dir");
    fs::write(
        upstream_dir.join("main.crn"),
        "arguments {\n  oidc_provider_arn: IamOidcProviderArn\n}\n\nexports {\n  oidc_provider_arn: IamOidcProviderArn = oidc_provider_arn\n}\n",
    )
    .expect("Failed to write upstream main.crn");

    // Consumer module: receives `IamOidcProviderArn` argument.
    let module_dir = base_path.join("usecases").join("registry-deploy");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");
    fs::write(
        module_dir.join("main.crn"),
        "arguments {\n  oidc_provider_arn: IamOidcProviderArn\n}\n",
    )
    .expect("Failed to write module");

    // Caller: `let bootstrap = upstream_state {...}` in backend.crn,
    // module call in main.crn.
    let consumer_dir = base_path
        .join("registry")
        .join("dev")
        .join("registry-deploy");
    fs::create_dir_all(&consumer_dir).expect("Failed to create consumer dir");
    fs::write(
        consumer_dir.join("backend.crn"),
        "let bootstrap = upstream_state {\n  source = '../bootstrap'\n}\n",
    )
    .expect("Failed to write backend.crn");
    let main_content = r#"let registry_deploy = use {
  source = '../../../usecases/registry-deploy'
}

let rd = registry_deploy {
  oidc_provider_arn =
}
"#;
    fs::write(consumer_dir.join("main.crn"), main_content).expect("Failed to write main.crn");

    let doc = create_document(main_content);
    let position = Position {
        line: 5,
        character: 22,
    };
    let completions = provider.complete_for_test(&doc, position, Some(consumer_dir.as_path()));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"bootstrap.oidc_provider_arn"),
        "expected `bootstrap.oidc_provider_arn` upstream-state ref, got: {labels:?}"
    );
}

/// Issue #2621: at the value position of a module-call argument the
/// LSP must offer `<binding>.<exported_name>` candidates for any
/// in-scope module-call binding whose `exports {}` declared a type
/// assignable to the cursor's target type. This is the issue body's
/// `bootstrap.oidc_provider_arn` shape, the common case for a
/// `usecase` consumed by a downstream component.
#[test]
fn module_call_value_completion_offers_module_binding_export_ref() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    // Producer module: bootstrap exports an `oidc_provider_arn` of
    // type `IamOidcProviderArn`.
    let bootstrap_dir = base_path.join("usecases").join("bootstrap");
    fs::create_dir_all(&bootstrap_dir).expect("Failed to create bootstrap dir");
    // Bootstrap publishes the OIDC provider ARN. The export needs an
    // assignable value at parse time (#2360 inference); a synthetic
    // resource binding that "produces" the right type is the cheapest
    // way to keep this fixture self-contained.
    fs::write(
        bootstrap_dir.join("main.crn"),
        "arguments {\n  oidc_provider_arn: IamOidcProviderArn\n}\n\nexports {\n  oidc_provider_arn: IamOidcProviderArn = oidc_provider_arn\n}\n",
    )
    .expect("Failed to write bootstrap exports");

    // Consumer module: receives an `IamOidcProviderArn` argument.
    let deploy_dir = base_path.join("usecases").join("registry-deploy");
    fs::create_dir_all(&deploy_dir).expect("Failed to create deploy dir");
    fs::write(
        deploy_dir.join("main.crn"),
        "arguments {\n  oidc_provider_arn: IamOidcProviderArn\n}\n",
    )
    .expect("Failed to write deploy module");

    // Caller: instantiates both, with the cursor at the value position
    // for the deploy's `oidc_provider_arn` argument.
    let main_content = r#"let bootstrap = use {
  source = './usecases/bootstrap'
}

let registry_deploy = use {
  source = './usecases/registry-deploy'
}

let bs = bootstrap {
}

let rd = registry_deploy {
  oidc_provider_arn =
}
"#;
    let doc = create_document(main_content);
    let position = Position {
        line: 12,
        character: 22,
    };
    let completions = provider.complete_for_test(&doc, position, Some(base_path));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"bs.oidc_provider_arn"),
        "expected `bs.oidc_provider_arn` binding-ref candidate, got: {labels:?}"
    );
}

/// Issue #2621: a `String`-typed module-call argument routes through
/// the shared value-completion entry point, so type-relevant built-in
/// functions (`concat`, `join`, `lower`, `upper`, …) are offered even
/// though `String` carries no specific values of its own.
#[test]
fn module_call_value_completion_string_offers_string_builtins() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    let module_dir = base_path.join("modules").join("notes");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");
    fs::write(
        module_dir.join("main.crn"),
        "arguments {\n  note: String\n}\n",
    )
    .expect("Failed to write module");

    let main_content = r#"let notes = use {
  source = './modules/notes'
}

let n = notes {
  note =
}
"#;
    let doc = create_document(main_content);
    let position = Position {
        line: 5,
        character: 9,
    };
    let completions = provider.complete_for_test(&doc, position, Some(base_path));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    for expected in &["join", "lower", "upper", "trim"] {
        assert!(
            labels.contains(expected),
            "expected `{expected}` builtin candidate for String arg, got: {labels:?}"
        );
    }
}

/// Issue #2621: negative paths must fall silent. A typo'd module name,
/// typo'd argument name, or argument with a non-enumerable type
/// produces no candidates instead of dumping built-in functions like
/// `cidr_subnet`.
#[test]
fn module_call_value_completion_silent_on_unresolvable() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider();
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let base_path = temp_dir.path();

    let module_dir = base_path.join("usecases").join("registry-deploy");
    fs::create_dir_all(&module_dir).expect("Failed to create module dir");
    fs::write(
        module_dir.join("main.crn"),
        "arguments {\n  environment: 'dev' | 'prod'\n  freeform: String\n}\n",
    )
    .expect("Failed to write module");

    // (a) Typo'd arg name `enviromnet` → no candidates.
    let main_typo_arg = r#"let registry_deploy = use {
  source = './usecases/registry-deploy'
}

let rd = registry_deploy {
  enviromnet =
}
"#;
    let doc = create_document(main_typo_arg);
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 5,
            character: 15,
        },
        Some(base_path),
    );
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        !labels
            .iter()
            .any(|l| l.starts_with("cidr_") || *l == "concat"),
        "typo'd arg should fall silent, not dump built-ins; got: {labels:?}"
    );

    // (b) `String`-typed arg → no specific values, but type-relevant
    // built-in functions (e.g. `join`, `lower`, `upper`, `trim`) are
    // surfaced via the shared value-completion entry point.
    let main_string_arg = r#"let registry_deploy = use {
  source = './usecases/registry-deploy'
}

let rd = registry_deploy {
  freeform =
}
"#;
    let doc = create_document(main_string_arg);
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 5,
            character: 13,
        },
        Some(base_path),
    );
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"join"),
        "String-typed arg should offer string-returning built-ins like `join`, got: {labels:?}"
    );
}

#[test]
fn directives_block_completion_includes_all_six_keys() {
    let provider = test_provider_single_attr();
    let doc = create_document("test.foo.bar {\n  attr = \"x\"\n  directives {\n    \n  }\n}\n");
    // Cursor inside directives block, line 3, char 4
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 3,
            character: 4,
        },
        None,
    );
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    let expected = [
        (
            "create_before_destroy",
            "Create the replacement before destroying the old resource",
            "create_before_destroy = ",
            None,
        ),
        (
            "depends_on",
            "Explicit ordering edges to sibling let bindings",
            "depends_on = [$0]",
            Some(InsertTextFormat::SNIPPET),
        ),
        (
            "force_delete",
            "Force-delete the resource (e.g., non-empty S3 buckets)",
            "force_delete = ",
            None,
        ),
        (
            "ignore_changes",
            "Preserve externally managed attribute paths on update",
            "ignore_changes = [$0]",
            Some(InsertTextFormat::SNIPPET),
        ),
        (
            "prevent_destroy",
            "Block any plan that would destroy this resource",
            "prevent_destroy = ",
            None,
        ),
        (
            "provider",
            "Route this resource to a named provider instance \
             (`let <name> = provider <kind> { ... }`)",
            "provider = ",
            None,
        ),
    ];
    assert_eq!(labels, expected.map(|(label, ..)| label));
    assert_eq!(
        completions.len(),
        carina_core::resource::ResourceDirective::ALL.len()
    );
    for (item, (_, detail, insert, format)) in completions.iter().zip(expected) {
        assert_eq!(item.kind, Some(CompletionItemKind::PROPERTY));
        assert_eq!(item.detail.as_deref(), Some(detail));
        assert_eq!(item.insert_text.as_deref(), Some(insert));
        assert_eq!(item.insert_text_format, format);
        let command = item.command.as_ref().unwrap();
        assert_eq!(command.title, "Trigger Suggest");
        assert_eq!(command.command, "editor.action.triggerSuggest");
        assert!(command.arguments.is_none());
    }
}

#[test]
fn directive_value_completions_decode_quoted_keys() {
    let provider = test_provider_single_attr();
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("providers.crn"),
        "let alternate = provider test {}\n",
    )
    .unwrap();
    for (key, value, expected) in [
        ("depends_on", "[]", "role"),
        ("ignore_changes", "[]", "attr"),
        ("provider", "", "alternate"),
    ] {
        let mut baseline = None;
        for quote in ["", "'", "\""] {
            let source = format!(
                "let alternate = provider test {{}}\nlet role = test.foo.bar {{ attr = 'r' }}\nlet bucket = test.foo.bar {{\n  directives {{\n    {quote}{key}{quote} = {value}\n  }}\n}}\n"
            );
            let column = 4 + quote.len() * 2 + key.len() + 3 + usize::from(value == "[]");
            let context = provider.get_completion_context(&source, Position::new(4, column as u32));
            let expected_context = match key {
                "depends_on" => {
                    matches!(context, CompletionContext::InsideDirectivesDependsOnList { current_binding: Some(ref binding) } if binding == "bucket")
                }
                "ignore_changes" => matches!(
                    context,
                    CompletionContext::InsideDirectivesIgnoreChangesList { .. }
                ),
                "provider" => matches!(context, CompletionContext::InsideDirectivesProviderValue),
                _ => unreachable!(),
            };
            assert!(expected_context, "{quote}{key}{quote}: {context:?}");
            let completions = provider.complete_for_test(
                &create_document(&source),
                Position::new(4, column as u32),
                Some(directory.path()),
            );
            let labels: Vec<_> = completions.iter().map(|item| item.label.clone()).collect();
            assert!(
                labels.iter().any(|label| label == expected),
                "{quote}{key}{quote}: {labels:?}"
            );
            if let Some(baseline) = &baseline {
                assert_eq!(&labels, baseline, "{quote}{key}{quote}");
            } else {
                baseline = Some(labels);
            }
        }
    }
}

#[test]
fn directive_completions_require_a_direct_child_of_the_directives_block() {
    let provider = test_provider_single_attr();
    let doc = create_document("test.foo.bar {\n  directives {\n    foo {\n      \n    }\n  }\n}\n");
    let completions = provider.complete_for_test(&doc, Position::new(3, 6), None);
    for (key, _) in carina_core::resource::ResourceDirective::ALL {
        assert!(
            !completions.iter().any(|item| item.label == *key),
            "nested block offered directive {key}: {completions:?}"
        );
    }
}

#[test]
fn directives_ignore_changes_completion_offers_writable_attribute_paths() {
    let provider = test_provider_with_nested_structs();
    let doc = create_document(
        "test.nested.resource {\n  outer = { inner = { leaf_field = \"x\" } }\n  directives {\n    ignore_changes = []\n  }\n}\n",
    );
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 3,
            character: 22,
        },
        None,
    );
    let labels: Vec<&str> = completions.iter().map(|item| item.label.as_str()).collect();

    for path in [
        "outer",
        "outer.inner",
        "outer.inner.leaf_field",
        "outer.inner.leaf_bool",
    ] {
        assert!(labels.contains(&path), "missing `{path}` from {labels:?}");
    }
    assert!(
        !labels.contains(&"outer.inner.provider_leaf"),
        "provider-populated paths must not be offered: {labels:?}"
    );
}

#[test]
fn directives_depends_on_completion_lists_resource_bindings() {
    let provider = test_provider_single_attr();
    let doc = create_document(
        "let role = test.foo.bar {\n  attr = \"r\"\n}\nlet bucket = test.foo.bar {\n  attr = \"x\"\n  directives {\n    depends_on = []\n  }\n}\n",
    );
    // Cursor between `[` and `]` on line 6, char 18
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 6,
            character: 18,
        },
        None,
    );
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        labels.contains(&"role"),
        "depends_on list completion missing `role`; got {labels:?}"
    );
    // self-reference suppression
    assert!(
        !labels.contains(&"bucket"),
        "depends_on list completion must not include enclosing binding `bucket`; got {labels:?}"
    );
}

#[test]
fn directives_depends_on_completion_excludes_already_listed_names() {
    let provider = test_provider_single_attr();
    let doc = create_document(
        "let role = test.foo.bar {\n  attr = \"r\"\n}\nlet kms = test.foo.bar {\n  attr = \"k\"\n}\nlet bucket = test.foo.bar {\n  attr = \"x\"\n  directives {\n    depends_on = [role, ]\n  }\n}\n",
    );
    // Cursor right after the comma+space inside the list
    let completions = provider.complete_for_test(
        &doc,
        Position {
            line: 9,
            character: 24,
        },
        None,
    );
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
    assert!(
        !labels.contains(&"role"),
        "already-listed `role` must not be re-suggested; got {labels:?}"
    );
    assert!(
        labels.contains(&"kms"),
        "kms binding should still be suggested; got {labels:?}"
    );
}

/// carina#2191 Phase 5: `directives { provider = | }` value-position
/// completion must surface every named provider instance declared in
/// the directory. Bindings in sibling `.crn` files count
/// ([[feedback_directory_scoped_features]]) — the test puts the named
/// instance in `providers.crn` while the cursor sits in `main.crn`.
#[test]
fn directives_provider_value_completion_lists_named_instances() {
    use std::fs;
    use tempfile::tempdir;

    let provider = test_provider_single_attr();
    let temp_dir = tempdir().expect("failed to create tempdir");
    let base_path = temp_dir.path();

    // Default instance + two named instances declared in a sibling
    // file. The parser accepts arbitrary provider kinds at this stage;
    // schema-level kind validation happens later in the pipeline.
    let providers_crn = "provider test {\n  region = \"x\"\n}\n";
    let named_instances_crn = "let us = provider test {\n  region = \"u\"\n}\nlet tokyo = provider test {\n  region = \"t\"\n}\n";
    fs::write(base_path.join("providers.crn"), providers_crn).expect("write providers.crn");
    fs::write(base_path.join("instances.crn"), named_instances_crn).expect("write instances.crn");

    // main.crn on disk has a complete `directives` block so the
    // directory parse succeeds; the buffer passed to the LSP layer
    // (`main_content`, below) holds the in-progress edit with the
    // cursor right after `provider = ` and no value yet.
    fs::write(
        base_path.join("main.crn"),
        "test.foo.bar {\n  attr = \"r\"\n}\n",
    )
    .expect("write main.crn");

    let main_content = "test.foo.bar {\n  attr = \"r\"\n  directives {\n    provider = \n  }\n}\n";

    // Sanity: verify the directory parse sees both named instances.
    // If this assertion ever fires the LSP completion can't possibly
    // see them either — that's the path we're actually trying to test.
    let parsed = carina_core::config_loader::parse_directory(
        &carina_core::paths::ResolvedPath::new(base_path).unwrap(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("parse_directory should accept the fixture");
    let parsed_bindings: Vec<&str> = parsed
        .providers
        .iter()
        .filter_map(|p| p.binding.as_deref())
        .collect();
    assert!(
        parsed_bindings.contains(&"us") && parsed_bindings.contains(&"tokyo"),
        "parser should see both named instances in sibling files; got {parsed_bindings:?}"
    );

    let doc = create_document(main_content);

    // Cursor right after `provider = ` on line 3 (so `prefix.contains('=')`
    // is true and `extract_attr_name` resolves to `provider`).
    let position = Position {
        line: 3,
        character: 15,
    };
    let completions = provider.complete_for_test(&doc, position, Some(base_path));
    let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();

    assert!(
        labels.contains(&"us"),
        "named instance `us` must surface as a value candidate; got {labels:?}"
    );
    assert!(
        labels.contains(&"tokyo"),
        "named instance `tokyo` must surface as a value candidate; got {labels:?}"
    );
}
