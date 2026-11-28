//! Shared directory fixtures for the #4589 position and reference case table.

use std::path::{Path, PathBuf};

pub const SECRET_TOKEN: &str = "PXold9";

pub struct Fixture {
    directory: tempfile::TempDir,
    pub files: Vec<PathBuf>,
    pub expected_code: Option<&'static str>,
}

impl Fixture {
    pub fn new(main: impl AsRef<str>) -> Self {
        Self {
            directory: tempfile::tempdir().unwrap(),
            files: Vec::new(),
            expected_code: None,
        }
        .file(
            "backend.crn",
            "backend local { path = \"carina.state.json\" }\n",
        )
        .file("providers.crn", "provider mock {}\n")
        .file("main.crn", main.as_ref())
    }

    pub fn resource(body: &str) -> Self {
        Self::new(resource(body))
    }

    pub fn file(mut self, name: &str, text: &str) -> Self {
        let path = self.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        if !self.files.contains(&path) {
            self.files.push(path);
        }
        self
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    pub fn secret_reference(mut self) -> Self {
        self.expected_code = Some("secret-reference");
        self
    }
}

pub fn resource(body: &str) -> String {
    format!("mock.test.resource {{\n  name = \"dst\"\n{body}\n}}\n")
}

pub fn source(body: &str) -> String {
    format!("let src = mock.test.resource {{\n  name = \"src\"\n{body}\n}}\n")
}

// Each consumer supplies a macro that turns a row into an individual test.
// Keep authored expressions here identical for CLI and LSP.
macro_rules! secret_position_cases {
    ($case:ident) => {
        $case!(
            ref_block_alias_leaf,
            false,
            Fixture::new(
                source(r#"rule { action = secret("PXold9") }"#)
                    + &resource("comment = src.rules[0].action")
            ).secret_reference()
        );
        $case!(
            ref_block_alias_ancestor,
            false,
            Fixture::new(
                source(r#"rule { action = secret("PXold9") }"#)
                    + &resource("rules = src.rules")
            ).secret_reference()
        );
        $case!(
            ref_nested_block_alias_leaf,
            false,
            Fixture::new(
                source(r#"lifecycle_configuration = { transition { storage_class = secret("PXold9") } }"#)
                    + &resource("comment = src.lifecycle_configuration.transitions[0].storage_class")
            ).secret_reference()
        );
        $case!(
            ref_nested_block_alias_ancestor,
            false,
            Fixture::new(
                source(r#"lifecycle_configuration = { transition { storage_class = secret("PXold9") } }"#)
                    + &resource("lifecycle_configuration = { transitions = src.lifecycle_configuration.transitions }")
            ).secret_reference()
        );
        $case!(
            q1_ancestor_assignment,
            false,
            Fixture::new(
                source(r#"tags = { k = secret("PXold9") pub = "pubA" }"#)
                    + &resource("tags = src.tags")
            )
        );
        $case!(
            q1_ancestor_keys,
            false,
            Fixture::new(
                source(r#"tags = { k = secret("PXold9") pub = "pubA" }"#)
                    + &resource("items = keys(src.tags)")
            )
        );
        $case!(
            q1_ancestor_values,
            false,
            Fixture::new(
                source(r#"tags = { k = secret("PXold9") pub = "pubA" }"#)
                    + &resource("items = values(src.tags)")
            )
        );
        $case!(
            q1_ancestor_iteration,
            false,
            Fixture::new(
                source(r#"tags = { k = secret("PXold9") pub = "pubA" }"#)
                    + "for k, v in src.tags { mock.test.resource { name = k comment = v } }"
            )
        );
        $case!(
            q1_public_ancestor,
            true,
            Fixture::new(source(r#"tags = { pub = "pubA" }"#) + &resource("tags = src.tags"))
        );
        $case!(
            q2_pipe_at_attribute,
            true,
            Fixture::resource(r#"comment = "PXold9" |> secret()"#)
        );
        $case!(
            q2_pipe_into_function,
            false,
            Fixture::resource(r#"comment = "PXold9" |> secret() |> upper()"#)
        );
        $case!(
            q3_known_map_alias,
            false,
            Fixture::new(
                "let pw = { k = \"PXold9\" }\n".to_string() + &resource("tags = secret(pw)")
            )
        );
        $case!(
            q3_known_list_alias,
            false,
            Fixture::new("let pw = [\"PXold9\"]\n".to_string() + &resource("items = secret(pw)"))
        );
        $case!(
            q3_known_list_function,
            false,
            Fixture::new(
                "fn pw(): list(String) { [\"PXold9\"] }\n".to_string()
                    + &resource("items = secret(pw())")
            )
        );
        $case!(
            q3_known_list_builtin,
            false,
            Fixture::resource(r#"items = secret(split(",", "PXold9"))"#)
        );
        $case!(
            q3_known_map_module_output,
            false,
            Fixture::new(
                "let m = use { source = \"./m\" }\nlet inst = m {}\n".to_string()
                    + &resource("tags = secret(inst.out)")
            )
            .file(
                "m/main.crn",
                "attributes { out: map(String) = { k = \"PXold9\" } }\n"
            )
        );
        $case!(
            q4_list_literal_field,
            true,
            Fixture::resource(r#"rules = [{ action = secret("PXold9") }]"#)
        );
        $case!(
            q4_list_element,
            false,
            Fixture::resource(r#"items = [secret("PXold9")]"#)
        );
        $case!(
            ref_public_attr_of_list_field_secret,
            true,
            Fixture::new(
                source(r#"rules = [{ action = secret("PXold9") }]"#)
                    + &resource("comment = src.name")
            )
        );
        $case!(
            ref_secret_leaf_of_list_field_secret,
            false,
            Fixture::new(
                source(r#"rules = [{ action = secret("PXold9") }]"#)
                    + &resource("comment = src.rules[0].action")
            ).secret_reference()
        );
        $case!(
            a_attr,
            true,
            Fixture::resource(r#"  comment = secret("PXold9")"#)
        );
        $case!(
            b_map_leaf,
            true,
            Fixture::resource(r#"  tags = { k = secret("PXold9")  pub = "pubA" }"#)
        );
        $case!(
            c_struct_field,
            true,
            Fixture::resource(
                r#"  lifecycle_configuration = {
    transition = { storage_class = secret("PXold9") }
    transitions = [{ storage_class = "pubA" }]
  }"#
            )
        );
        $case!(
            d_list_struct_field,
            true,
            Fixture::resource(r#"  rules = [{ action = "pubA" }, { action = secret("PXold9") }]"#)
        );
        $case!(
            w_write_only,
            true,
            Fixture::resource(
                r#"  password = secret("PXold9")
  oidc_config = { issuer = "i"  client_secret = secret("PXold9") }"#
            )
        );
        $case!(
            a_wrap_public_ref,
            true,
            Fixture::new(source("") + &resource("  comment = secret(src.identifier)"))
        );
        $case!(
            a_expr_inside_secret,
            true,
            Fixture::new(
                "let pw = \"PXold9\"\n".to_string()
                    + &resource(r#"  comment = secret("pre-${upper(pw)}")"#)
            )
        );
        $case!(
            module_arg_plain_then_secret_inside,
            true,
            Fixture::new(
                "let m = use { source = \"./m\" }\nlet inst = m { pw = \"ciphertext-AQIC\" }\n"
            )
            .file("m/arguments.crn", "arguments {\n  pw: String\n}\n")
            .file("m/resources.crn", &resource("  comment = secret(pw)"))
        );
        $case!(
            ref_public_leaf_of_secret_map,
            true,
            Fixture::new(
                source(r#"  tags = { k = secret("PXold9")  pub = "pubA" }"#)
                    + &resource(r#"  comment = src.tags["pub"]"#)
            )
        );
        $case!(
            ref_public_attr_of_secret_resource,
            true,
            Fixture::new(
                source(r#"  comment = secret("PXold9")"#) + &resource("  comment = src.name")
            )
        );
        $case!(
            fn_reads_public_attr,
            true,
            Fixture::new(
                source(r#"  comment = secret("PXold9")"#)
                    + "fn pick(r: mock.test.resource): String {\n  r.name\n}\n"
                    + &resource("  comment = pick(src)")
            )
        );

        $case!(
            e_list_element,
            false,
            Fixture::resource(r#"  domain_validation_options = ["pubA", secret("PXold9")]"#)
        );
        $case!(
            nested_secret,
            false,
            Fixture::resource(r#"  comment = secret(secret("PXold9"))"#)
        );
        $case!(
            f_whole_map,
            false,
            Fixture::resource(r#"  tags = secret({ k = "PXold9"  pub = "pubA" })"#)
        );
        $case!(
            g_whole_list,
            false,
            Fixture::resource(r#"  domain_validation_options = secret(["pubA", "PXold9"])"#)
        );
        $case!(
            h_default_tags,
            false,
            Fixture::resource(r#"  tags = { pub = "pubA" }"#).file(
                "providers.crn",
                "provider mock {\n  default_tags = { SecretTag = secret(\"PXold9\") }\n}\n"
            )
        );
        $case!(
            h_default_tags_no_tags,
            false,
            Fixture::resource("").file(
                "providers.crn",
                "provider mock {\n  default_tags = { SecretTag = secret(\"PXold9\") }\n}\n"
            )
        );
        $case!(
            let_rhs,
            false,
            Fixture::new("let pw = secret(\"PXold9\")\n".to_string() + &resource("  comment = pw"))
        );
        $case!(
            let_sibling_file,
            false,
            Fixture::resource("  comment = pw").file("locals.crn", "let pw = secret(\"PXold9\")\n")
        );
        $case!(
            let_chain,
            false,
            Fixture::new(
                "let pw = secret(\"PXold9\")\nlet pw2 = pw\n".to_string()
                    + &resource("  comment = pw2")
            )
        );
        $case!(
            let_unused,
            false,
            Fixture::new(
                "let pw = secret(\"PXold9\")\n".to_string() + &resource(r#"  comment = "x""#)
            )
        );
        $case!(
            module_arg,
            false,
            Fixture::new(
                "let m = use { source = \"./m\" }\nlet inst = m { pw = secret(\"PXold9\") }\n"
            )
            .file("m/arguments.crn", "arguments {\n  pw: String\n}\n")
            .file("m/resources.crn", &resource("  comment = pw"))
        );
        $case!(
            module_attributes_out,
            false,
            Fixture::new(
                "let m = use { source = \"./m\" }\nlet inst = m { pw = \"plain\" }\n".to_string()
                    + &resource("  comment = inst.out")
            )
            .file("m/arguments.crn", "arguments {\n  pw: String\n}\n")
            .file(
                "m/attributes.crn",
                "attributes {\n  out: String = secret(pw)\n}\n"
            )
            .file(
                "m/resources.crn",
                "mock.test.resource {\n  name = \"inner\"\n  comment = \"x\"\n}\n"
            )
        );
        $case!(
            interpolation,
            false,
            Fixture::resource(r#"  comment = "pre-${secret("PXold9")}""#)
        );
        $case!(
            builtin_arg,
            false,
            Fixture::resource(r#"  comment = upper(secret("PXold9"))"#)
        );
        $case!(
            builtin_list_arg,
            false,
            Fixture::resource(r#"  comment = join("-", ["a", secret("PXold9")])"#)
        );
        $case!(
            coalesce_operand,
            false,
            Fixture::resource(r#"  comment = secret("PXold9") ?? "x""#)
        );
        $case!(
            user_fn_arg,
            false,
            Fixture::new(
                "fn wrap(x: String): String {\n  \"w-${x}\"\n}\n".to_string()
                    + &resource(r#"  comment = wrap(secret("PXold9"))"#)
            )
        );
        $case!(
            user_fn_body,
            false,
            Fixture::new(
                "fn prot(x: String): String {\n  secret(x)\n}\n".to_string()
                    + &resource(r#"  comment = prot("PXold9")"#)
            )
        );
        $case!(
            exports_direct,
            false,
            Fixture::new(
                resource(r#"  comment = "x""#) + "exports {\n  e: String = secret(\"PXold9\")\n}\n"
            )
        );
        $case!(
            ref_secret_attr,
            false,
            Fixture::new(
                source(r#"  comment = secret("PXold9")"#) + &resource("  comment = src.comment")
            )
        );
        $case!(
            ref_secret_map_leaf,
            false,
            Fixture::new(
                source(r#"  tags = { k = secret("PXold9")  pub = "pubA" }"#)
                    + &resource(r#"  comment = src.tags["k"]"#)
            )
        );
        $case!(
            ref_secret_attr_wrapped,
            false,
            Fixture::new(
                source(r#"  comment = secret("PXold9")"#)
                    + &resource("  comment = secret(src.comment)")
            )
        );
        $case!(
            ref_exports_secret_attr,
            false,
            Fixture::new(
                source(r#"  comment = secret("PXold9")"#)
                    + &resource(r#"  comment = "x""#)
                    + "exports {\n  e: String = src.comment\n}\n"
            )
        );
        $case!(
            fn_reads_secret_attr,
            false,
            Fixture::new(
                source(r#"  comment = secret("PXold9")"#)
                    + "fn pick(r: mock.test.resource): String {\n  r.comment\n}\n"
                    + &resource("  comment = pick(src)")
            )
        );
    };
}

pub(crate) use secret_position_cases;
