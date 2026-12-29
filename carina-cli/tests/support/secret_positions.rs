//! Shared directory fixtures for the #4589 position and reference case table.

use std::path::{Path, PathBuf};

use super::{SecretPositionKind, SecretUseCode};

pub const SECRET_TOKEN: &str = "PXold9";
pub const TYPE_LAYER_MESSAGE: &str =
    "secret-reference: a protected value cannot be used in a public expression";

#[derive(Clone, Copy, Debug)]
pub enum ValidateExpectation {
    Accept,
    Judgement(SecretUseCode),
    TypedJudgement(SecretUseCode),
    TypeLayer {
        also_judged: Option<SecretUseCode>,
    },
    #[allow(dead_code)] // Reserved for rejection messages from other validation layers.
    Other(&'static str),
}

impl ValidateExpectation {
    #[allow(dead_code)] // The core consumer checks codes without rendering messages.
    pub fn message(self) -> &'static str {
        match self {
            Self::Accept => panic!("accepting rows have no rejection message"),
            Self::Judgement(code) | Self::TypedJudgement(code) => code.message(),
            Self::TypeLayer { also_judged } => {
                also_judged.map_or(TYPE_LAYER_MESSAGE, SecretUseCode::message)
            }
            Self::Other(message) => message,
        }
    }
}

pub struct Fixture {
    directory: tempfile::TempDir,
    pub files: Vec<PathBuf>,
    expected: ValidateExpectation,
    pub expected_position_kind: Option<SecretPositionKind>,
    #[allow(dead_code)] // The core syntax-only consumer checks judgement codes.
    pub expected_code: Option<&'static str>,
    pub additional_position_path: Option<&'static str>,
    pub position_count: usize,
    list_path: Option<&'static str>,
    #[allow(dead_code)] // CLI and LSP consumers check the published coordinates.
    pub finding_location: Option<(&'static str, usize, usize)>,
    #[allow(dead_code)] // Only the CLI consumer runs plans.
    pub reject_at_plan: bool,
    #[allow(dead_code)] // Only the LSP consumer checks undefined child diagnostics.
    pub lsp_undefined_child: Option<&'static str>,
}

impl Fixture {
    pub fn new(main: impl AsRef<str>) -> Self {
        Self {
            directory: tempfile::tempdir().unwrap(),
            files: Vec::new(),
            expected: ValidateExpectation::Accept,
            expected_position_kind: None,
            expected_code: None,
            additional_position_path: None,
            position_count: 1,
            list_path: None,
            finding_location: None,
            reject_at_plan: false,
            lsp_undefined_child: None,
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

    pub fn for_child(iterable: &str, attributes: &str, declarations: &str, export: &str) -> Self {
        Self::new(format!(
            "let src = mock.test.deferred_source {{ name = \"s1\" }}\n\
             let rs = for (_, v) in {iterable} {{\n\
               mock.test.resource {{\n\
                 name = v\n\
                 {attributes}\n\
               }}\n\
             }}\n{declarations}"
        ))
        .file("exports.crn", &format!("exports {{\n  {export}\n}}\n"))
    }

    pub fn lsp_undefined_child(mut self, name: &'static str) -> Self {
        self.lsp_undefined_child = Some(name);
        self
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

    pub fn judgement(mut self, code: SecretUseCode) -> Self {
        self.expected = ValidateExpectation::Judgement(code);
        self.expected_code = Some(code.code());
        self
    }

    pub fn configuration_attribute(mut self) -> Self {
        self.expected_position_kind = Some(SecretPositionKind::ConfigurationAttribute);
        self
    }

    pub fn list_element(mut self, path: &'static str) -> Self {
        self.expected_position_kind = Some(SecretPositionKind::ListElement);
        self.list_path = Some(path);
        self
    }

    pub fn positions(mut self, count: usize) -> Self {
        self.position_count = count;
        self
    }

    pub fn also_list_element(mut self, path: &'static str) -> Self {
        self.additional_position_path = Some(path);
        self
    }

    pub fn collection_payload(mut self) -> Self {
        self.expected_position_kind = Some(SecretPositionKind::CollectionPayload);
        self
    }

    #[allow(dead_code)] // The core syntax-only consumer checks judgement codes.
    pub fn expected_message(&self) -> String {
        if let Some(path) = self.list_path {
            return format!(
                "secret() cannot be used inside a list element ('{path}'): a provider can return list elements in a different order, and the value could then be shown. Use secret() on an attribute, map value or struct field outside a list; inside a list only write-only fields accept it."
            );
        }
        self.expected_position_kind
            .map_or_else(|| self.expected.message(), SecretPositionKind::message)
            .to_string()
    }

    pub fn typed_judgement(mut self, code: SecretUseCode) -> Self {
        self.expected = ValidateExpectation::TypedJudgement(code);
        self.expected_code = Some(code.code());
        self
    }

    pub fn at(mut self, file: &'static str, line: usize, column: usize) -> Self {
        self.finding_location = Some((file, line, column));
        self
    }

    pub fn type_layer(mut self) -> Self {
        self.expected = ValidateExpectation::TypeLayer { also_judged: None };
        self
    }

    pub fn also_judged(mut self, code: SecretUseCode) -> Self {
        let ValidateExpectation::TypeLayer { also_judged } = &mut self.expected else {
            panic!("also_judged requires a type-layer rejection");
        };
        *also_judged = Some(code);
        self
    }

    #[allow(dead_code)] // The core consumer checks syntax rather than validation layers.
    pub fn expectation(&self, accepts: bool) -> ValidateExpectation {
        assert_eq!(
            matches!(self.expected, ValidateExpectation::Accept),
            accepts,
            "rejecting rows must declare a rejection layer; accepting rows must not"
        );
        self.expected
    }

    pub fn rejected_at_plan(mut self) -> Self {
        self.reject_at_plan = true;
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
            )
            .judgement(SecretUseCode::SecretReference)
            .also_list_element("rules.action")
        );
        $case!(
            ref_block_alias_ancestor,
            false,
            Fixture::new(
                source(r#"rule { action = secret("PXold9") }"#)
                    + &resource("rules = src.rules")
            )
            .judgement(SecretUseCode::SecretReference)
            .also_list_element("rules.action")
        );
        $case!(
            ref_nested_block_alias_leaf,
            false,
            Fixture::new(
                source(r#"lifecycle_configuration = { transition { storage_class = secret("PXold9") } }"#)
                    + &resource("comment = src.lifecycle_configuration.transitions[0].storage_class")
            )
            .judgement(SecretUseCode::SecretReference)
            .also_list_element("lifecycle_configuration.transitions.storage_class")
        );
        $case!(
            ref_nested_block_alias_ancestor,
            false,
            Fixture::new(
                source(r#"lifecycle_configuration = { transition { storage_class = secret("PXold9") } }"#)
                    + &resource("lifecycle_configuration = { transitions = src.lifecycle_configuration.transitions }")
            )
            .judgement(SecretUseCode::SecretReference)
            .also_list_element("lifecycle_configuration.transitions.storage_class")
        );
        $case!(
            q1_ancestor_assignment,
            false,
            Fixture::new(
                source(r#"tags = { k = secret("PXold9") pub = "pubA" }"#)
                    + &resource("tags = src.tags")
            )
            .type_layer()
            .also_judged(SecretUseCode::SecretReference)
        );
        $case!(
            q1_ancestor_keys,
            false,
            Fixture::new(
                source(r#"tags = { k = secret("PXold9") pub = "pubA" }"#)
                    + &resource("items = keys(src.tags)")
            )
            .type_layer()
            .also_judged(SecretUseCode::SecretReference)
        );
        $case!(
            q1_ancestor_values,
            false,
            Fixture::new(
                source(r#"tags = { k = secret("PXold9") pub = "pubA" }"#)
                    + &resource("items = values(src.tags)")
            )
            .type_layer()
            .also_judged(SecretUseCode::SecretReference)
        );
        $case!(
            q1_ancestor_iteration,
            false,
            Fixture::new(
                source(r#"tags = { k = secret("PXold9") pub = "pubA" }"#)
                    + "for k, v in src.tags { mock.test.resource { name = k comment = v } }"
            )
            .judgement(SecretUseCode::SecretReference)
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
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 3, 11)
        );
        $case!(
            q3_known_map_alias,
            false,
            Fixture::new(
                "let pw = { k = \"PXold9\" }\n".to_string() + &resource("tags = secret(pw)")
            )
            .typed_judgement(SecretUseCode::SecretPosition)
            .collection_payload()
        );
        $case!(
            q3_known_list_alias,
            false,
            Fixture::new("let pw = [\"PXold9\"]\n".to_string() + &resource("items = secret(pw)"))
            .typed_judgement(SecretUseCode::SecretPosition)
            .collection_payload()
        );
        $case!(
            q3_known_list_function,
            false,
            Fixture::new(
                "fn pw(): list(String) { [\"PXold9\"] }\n".to_string()
                    + &resource("items = secret(pw())")
            )
            .typed_judgement(SecretUseCode::SecretPosition)
            .collection_payload()
        );
        $case!(
            q3_known_list_builtin,
            false,
            Fixture::resource(r#"items = secret(split(",", "PXold9"))"#)
            .typed_judgement(SecretUseCode::SecretPosition)
            .collection_payload()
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
            .typed_judgement(SecretUseCode::SecretPosition)
            .collection_payload()
        );
        $case!(
            q4_list_literal_field,
            false,
            Fixture::resource(r#"rules = [{ action = secret("PXold9") }]"#)
            .judgement(SecretUseCode::SecretPosition)
            .list_element("rules.action")
            .at("main.crn", 3, 21)
        );
        $case!(
            q4_list_element,
            false,
            Fixture::resource(r#"items = [secret("PXold9")]"#)
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 3, 10)
        );
        $case!(
            ref_public_attr_of_list_field_secret,
            false,
            Fixture::new(
                source(r#"rules = [{ action = secret("PXold9") }]"#)
                    + &resource("comment = src.name")
            )
            .judgement(SecretUseCode::SecretPosition)
            .list_element("rules.action")
            .at("main.crn", 3, 21)
        );
        $case!(
            ref_secret_leaf_of_list_field_secret,
            false,
            Fixture::new(
                source(r#"rules = [{ action = secret("PXold9") }]"#)
                    + &resource("comment = src.rules[0].action")
            )
            .judgement(SecretUseCode::SecretReference)
            .also_list_element("rules.action")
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
            false,
            Fixture::resource(r#"  rules = [{ action = "pubA" }, { action = secret("PXold9") }]"#)
            .judgement(SecretUseCode::SecretPosition)
            .list_element("rules.action")
            .at("main.crn", 3, 44)
        );
        $case!(
            list_nested,
            false,
            Fixture::resource(r#"  rules = [{ conditions = [{ value = secret("PXold9") }] }]"#)
            .judgement(SecretUseCode::SecretPosition)
            .list_element("rules.conditions.value")
            .at("main.crn", 3, 38)
        );
        $case!(
            list_duplicates,
            false,
            Fixture::resource(r#"  rules = [{ action = secret("PXold9") }, { action = secret("PXold9") }]"#)
            .judgement(SecretUseCode::SecretPosition)
            .list_element("rules.action")
            .at("main.crn", 3, 23)
            .positions(2)
        );
        $case!(
            list_block,
            false,
            Fixture::resource(r#"  rule { action = secret("PXold9") }"#)
            .judgement(SecretUseCode::SecretPosition)
            .list_element("rules.action")
            .at("main.crn", 3, 19)
        );
        $case!(
            list_nested_block,
            false,
            Fixture::resource(r#"  rule { condition { value = secret("PXold9") } }"#)
            .judgement(SecretUseCode::SecretPosition)
            .list_element("rules.conditions.value")
            .at("main.crn", 3, 30)
        );
        $case!(
            list_alias_block,
            false,
            Fixture::resource(r#"  lifecycle_configuration = { transition { storage_class = secret("PXold9") } }"#)
            .judgement(SecretUseCode::SecretPosition)
            .list_element("lifecycle_configuration.transitions.storage_class")
            .at("main.crn", 3, 60)
        );
        $case!(
            struct_then_list,
            false,
            Fixture::resource(r#"  lifecycle_configuration = { transitions = [{ storage_class = secret("PXold9") }] }"#)
            .judgement(SecretUseCode::SecretPosition)
            .list_element("lifecycle_configuration.transitions.storage_class")
            .at("main.crn", 3, 64)
        );
        $case!(
            list_write_only_member,
            true,
            Fixture::resource(r#"  actions = [{ order = 1 type = "oidc" oidc = { issuer = "i" client_secret = secret("PXold9") } }]"#)
        );
        $case!(
            list_without_secrets,
            true,
            Fixture::resource(r#"  rules = [{ action = "a" }, { action = "a" }]"#)
        );
        $case!(
            list_inside_for,
            false,
            Fixture::new(r#"for k in ["a"] {
mock.test.resource { name = "dst" rules = [{ action = secret("PXold9") }] }
}
"#)
            .judgement(SecretUseCode::SecretPosition)
            .list_element("rules.action")
            .at("main.crn", 2, 55)
        );
        $case!(
            list_inside_if,
            false,
            Fixture::new(r#"if true {
mock.test.resource { name = "dst" rules = [{ action = secret("PXold9") }] }
}
"#)
            .judgement(SecretUseCode::SecretPosition)
            .list_element("rules.action")
            .at("main.crn", 2, 55)
        );
        $case!(
            list_inside_module,
            false,
            Fixture::new("let m = use { source = './m' }\nlet i = m { n = 'dst' }\n")
            .file("m/arguments.crn", "arguments { n: String }\n")
            .file("m/main.crn", &resource(r#"  rules = [{ action = secret("PXold9") }]"#))
            .judgement(SecretUseCode::SecretPosition)
            .list_element("rules.action")
            .at("m/main.crn", 3, 23)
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
            module_for_bound_secret_output,
            false,
            Fixture::new(
                "let m = use { source = \"./m\" }\nlet i = m { n = \"a\" }\n".to_string()
                    + &resource("comment = i.pw")
            )
            .file(
                "m/main.crn",
                r#"arguments { n: String }
let children = for k in ["a"] { mock.test.resource { name = n password = secret("PXold9") } }
attributes { pw: String = children["a"].password }
"#
            )
            .judgement(SecretUseCode::SecretReference)
        );
        // carina#4617: bound module resource outputs pass validate but fail plan.
        $case!(
            gap_4617_module_if_bound_secret_output,
            true,
            Fixture::new(
                "let m = use { source = \"./m\" }\nlet i = m { n = \"a\" }\n".to_string()
                    + &resource("comment = i.pw")
            )
            .file(
                "m/main.crn",
                r#"arguments { n: String }
let child = if true { mock.test.resource { name = n password = secret("PXold9") } } else { mock.test.resource { name = n password = "p" } }
attributes { pw: String = child.password }
"#
            )
            .rejected_at_plan()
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
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 3, 40)
        );
        $case!(
            nested_secret,
            false,
            Fixture::resource(r#"  comment = secret(secret("PXold9"))"#)
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 3, 20)
        );
        $case!(
            f_whole_map,
            false,
            Fixture::resource(r#"  tags = secret({ k = "PXold9"  pub = "pubA" })"#)
            .judgement(SecretUseCode::SecretPosition)
            .collection_payload()
        );
        $case!(
            g_whole_list,
            false,
            Fixture::resource(r#"  domain_validation_options = secret(["pubA", "PXold9"])"#)
            .judgement(SecretUseCode::SecretPosition)
            .collection_payload()
        );
        $case!(
            provider_configuration_attribute,
            false,
            Fixture::resource("").file(
                "providers.crn",
                "provider mock { reference_table = secret(\"PXold9\") }\n"
            )
            .judgement(SecretUseCode::SecretPosition)
            .configuration_attribute()
            .at("providers.crn", 1, 35)
        );
        $case!(
            backend_local_configuration_attribute,
            false,
            Fixture::resource("").file(
                "backend.crn",
                "backend local { path = secret(\"PXold9\") }\n"
            )
            .judgement(SecretUseCode::SecretPosition)
            .configuration_attribute()
            .at("backend.crn", 1, 24)
        );
        $case!(
            backend_github_configuration_attribute,
            false,
            Fixture::resource("").file(
                "backend.crn",
                "backend github { repository = secret(\"PXold9\") branch = \"b\" path = \"s.json\" }\n"
            )
            .judgement(SecretUseCode::SecretPosition)
            .configuration_attribute()
            .at("backend.crn", 1, 31)
        );
        $case!(
            h_default_tags,
            false,
            Fixture::resource(r#"  tags = { pub = "pubA" }"#).file(
                "providers.crn",
                "provider mock {\n  default_tags = { SecretTag = secret(\"PXold9\") }\n}\n"
            )
            .judgement(SecretUseCode::SecretPosition)
            .configuration_attribute()
            .at("providers.crn", 2, 32)
        );
        $case!(
            h_default_tags_no_tags,
            false,
            Fixture::resource("").file(
                "providers.crn",
                "provider mock {\n  default_tags = { SecretTag = secret(\"PXold9\") }\n}\n"
            )
            .judgement(SecretUseCode::SecretPosition)
            .configuration_attribute()
            .at("providers.crn", 2, 32)
        );
        $case!(
            let_rhs,
            false,
            Fixture::new("let pw = secret(\"PXold9\")\n".to_string() + &resource("  comment = pw"))
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 1, 10)
        );
        $case!(
            let_sibling_file,
            false,
            Fixture::resource("  comment = pw").file("locals.crn", "let pw = secret(\"PXold9\")\n")
            .judgement(SecretUseCode::SecretPosition)
            .at("locals.crn", 1, 10)
        );
        $case!(
            let_chain,
            false,
            Fixture::new(
                "let pw = secret(\"PXold9\")\nlet pw2 = pw\n".to_string()
                    + &resource("  comment = pw2")
            )
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 1, 10)
        );
        $case!(
            let_unused,
            false,
            Fixture::new(
                "let pw = secret(\"PXold9\")\n".to_string() + &resource(r#"  comment = "x""#)
            )
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 1, 10)
        );
        $case!(
            module_arg,
            false,
            Fixture::new(
                "let m = use { source = \"./m\" }\nlet inst = m { pw = secret(\"PXold9\") }\n"
            )
            .file("m/arguments.crn", "arguments {\n  pw: String\n}\n")
            .file("m/resources.crn", &resource("  comment = pw"))
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 2, 21)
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
            .judgement(SecretUseCode::SecretPosition)
            .at("m/attributes.crn", 2, 17)
        );
        $case!(
            interpolation,
            false,
            Fixture::resource(r#"  comment = "pre-${secret("PXold9")}""#)
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 3, 20)
        );
        $case!(
            builtin_arg,
            false,
            Fixture::resource(r#"  comment = upper(secret("PXold9"))"#)
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 3, 19)
        );
        $case!(
            builtin_list_arg,
            false,
            Fixture::resource(r#"  comment = join("-", ["a", secret("PXold9")])"#)
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 3, 29)
        );
        $case!(
            coalesce_operand,
            false,
            Fixture::resource(r#"  comment = secret("PXold9") ?? "x""#)
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 3, 13)
        );
        $case!(
            user_fn_arg,
            false,
            Fixture::new(
                "fn wrap(x: String): String {\n  \"w-${x}\"\n}\n".to_string()
                    + &resource(r#"  comment = wrap(secret("PXold9"))"#)
            )
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 6, 18)
        );
        $case!(
            user_fn_body,
            false,
            Fixture::new(
                "fn prot(x: String): String {\n  secret(x)\n}\n".to_string()
                    + &resource(r#"  comment = prot("PXold9")"#)
            )
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 2, 3)
        );
        $case!(
            exports_direct,
            false,
            Fixture::new(
                resource(r#"  comment = "x""#) + "exports {\n  e: String = secret(\"PXold9\")\n}\n"
            )
            .judgement(SecretUseCode::SecretPosition)
            .at("main.crn", 6, 15)
        );
        $case!(
            ref_secret_attr,
            false,
            Fixture::new(
                source(r#"  comment = secret("PXold9")"#) + &resource("  comment = src.comment")
            )
            .type_layer()
            .also_judged(SecretUseCode::SecretReference)
        );
        $case!(
            ref_secret_map_leaf,
            false,
            Fixture::new(
                source(r#"  tags = { k = secret("PXold9")  pub = "pubA" }"#)
                    + &resource(r#"  comment = src.tags["k"]"#)
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            ref_secret_attr_wrapped,
            false,
            Fixture::new(
                source(r#"  comment = secret("PXold9")"#)
                    + &resource("  comment = secret(src.comment)")
            )
            .type_layer()
            .also_judged(SecretUseCode::SecretReference)
        );
        $case!(
            ref_exports_secret_attr,
            false,
            Fixture::new(
                source(r#"  comment = secret("PXold9")"#)
                    + &resource(r#"  comment = "x""#)
                    + "exports {\n  e: String = src.comment\n}\n"
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            fn_reads_secret_attr,
            false,
            Fixture::new(
                source(r#"  comment = secret("PXold9")"#)
                    + "fn pick(r: mock.test.resource): String {\n  r.comment\n}\n"
                    + &resource("  comment = pick(src)")
            )
            .type_layer()
            .also_judged(SecretUseCode::SecretReference)
        );
        $case!(
            ref_root_if_bound_secret_attr,
            false,
            Fixture::new(
                r#"let src = if true { mock.test.resource { name = "s" comment = secret("PXold9") } } else { mock.test.resource { name = "t" comment = "x" } }
mock.test.resource { name = "dst" comment = src.comment }
"#
            )
            .type_layer()
        );
        $case!(
            ref_root_for_bound_secret_attr,
            false,
            Fixture::new(
                r#"let children = for k in ["a"] { mock.test.resource { name = k password = secret("PXold9") } }
mock.test.resource { name = "dst" comment = children["a"].password }
"#
            )
            .type_layer()
            .also_judged(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_secret_attr,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "",
                "x: String = rs[0].comment"
            )
            .judgement(SecretUseCode::SecretReference)
            .at("exports.crn", 2, 15)
        );
        $case!(
            for_child_interpolated_secret_attr,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "",
                r#"x: String = "p-${rs[0].comment}""#
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_coalesced_secret_attr,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "",
                r#"x: String = rs[0].comment ?? "none""#
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_builtin_secret_attr,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "",
                "x: String = upper(rs[0].comment)"
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_secret_attr_in_list,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "",
                "x: list(String) = [rs[0].comment]"
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_alias_secret_attr,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "let c = rs[0]\n",
                "x: String = c.comment"
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_function_secret_attr,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "fn f(r: mock.test.resource): String { r.comment }\n",
                "x: String = f(rs[0])"
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_unused_function,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "fn unused(): String { rs[0].comment }\n",
                r#"x: String = "x""#
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_unused_let,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "let q = rs[0].comment\n",
                r#"x: String = "x""#
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_unselected_if,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "let q = if false { rs[0].comment } else { \"x\" }\n",
                "x: String = q"
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_unselected_coalesce,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "",
                r#"x: String = "x" ?? rs[0].comment"#
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_secret_map_leaf,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"tags = { k = secret("PXold9") p = "public" }"#,
                "",
                "x: String = rs[0].tags.k"
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_public_entry_through_map_alias,
            false,
            Fixture::for_child(
                "src.generated_strings",
                r#"tags = { k = secret("PXold9") p = "public" }"#,
                "let e = rs[0].tags\n",
                "x: String = e.p"
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            known_for_child_public_entry_through_map_alias,
            false,
            Fixture::for_child(
                r#"["a", "b"]"#,
                r#"tags = { k = secret("PXold9") p = "public" }"#,
                "let e = rs[0].tags\n",
                "x: String = e.p"
            )
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            known_for_child_public_entry_through_map_function,
            false,
            Fixture::for_child(
                r#"["a", "b"]"#,
                r#"tags = { k = secret("PXold9") p = "public" }"#,
                // The LSP cannot resolve sibling-file functions with map arguments.
                "fn f(m: map(String)): String { m.p }\nexports {\n  x: String = f(rs[0].tags)\n}\n",
                ""
            )
            .file("exports.crn", "")
            .judgement(SecretUseCode::SecretReference)
        );
        $case!(
            for_child_public_attr,
            true,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "",
                "x: String = rs[0].name"
            )
            .lsp_undefined_child("rs[0]")
        );
        $case!(
            for_child_public_map_leaf,
            true,
            Fixture::for_child(
                "src.generated_strings",
                r#"tags = { k = secret("PXold9") p = "public" }"#,
                "",
                "x: String = rs[0].tags.p"
            )
            .lsp_undefined_child("rs[0]")
        );
        $case!(
            for_child_alias_public_attr,
            true,
            Fixture::for_child(
                "src.generated_strings",
                r#"comment = secret("PXold9")"#,
                "let c = rs[0]\n",
                "x: String = c.name"
            )
            .lsp_undefined_child("rs[0]")
        );
    };
}

pub(crate) use secret_position_cases;
