//! Directory fixtures shared by validate, plan and LSP regressions for carina#4759.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const OLD_DECRYPT_MESSAGE: &str = "decrypt() is no longer a built-in function. Use the provider's function through the instance whose credentials should be used, for example secret(<provider>.kms.decrypt(ciphertext)).";
pub const RESERVED_DECRYPT_MESSAGE: &str = "function name 'decrypt' is reserved: decrypt() is no longer a built-in function; choose another name";
pub const POSITION_MESSAGE: &str =
    "secret() is allowed only as a complete attribute value or a value inside a map literal.";
pub const COLLECTION_MESSAGE: &str = "secret() payload cannot be a map or list.";
pub const CONFIGURATION_MESSAGE: &str =
    "secret() cannot be used in provider or backend configuration.";
pub const REFERENCE_MESSAGE: &str = "Cannot read an attribute or leaf containing secret(); move the public part into a let and use it from there.";
pub const UNWRAPPED_MESSAGE: &str =
    "mock.kms.decrypt() returns a secret value; write it as secret(mock.kms.decrypt(...))";
pub const COMBINED_MESSAGE: &str = "secret() must contain mock.kms.decrypt(...) as its whole value; the decrypted value cannot be combined with other expressions. Encrypt the complete value instead.";
pub const LATE_ARGUMENT_MESSAGE: &str = "mock.kms.decrypt(): arguments must be known at plan time; src.identifier is known only after apply";
pub const DATA_ARGUMENT_MESSAGE: &str = "mock.kms.decrypt(): arguments must be known at plan time; roles.names[0] is not known at validate";
pub const UPSTREAM_ARGUMENT_MESSAGE: &str = "mock.kms.decrypt(): arguments must be known at plan time; up.ciphertext is not known at validate";
pub const MODULE_ARGUMENT_MESSAGE: &str = "mock.kms.decrypt(): arguments must be known at plan time; v is a module argument, which is not known at validate";
pub const CONVERSION_ARGUMENT_MESSAGE: &str = "conversion is not supported at this position";
pub const COLLISION_MESSAGE: &str =
    "mock is both a let binding and a provider instance; rename the let binding";
pub const ANONYMOUS_FUNCTION_COLLISION_PREFIX: &str = "Anonymous resource identifier collision: 'mock.test.resource' and 'mock.test.resource' produce the same identifier '";

pub fn assert_anonymous_function_collision(message: &str) {
    let identifier = message
        .strip_prefix(ANONYMOUS_FUNCTION_COLLISION_PREFIX)
        .and_then(|rest| rest.strip_suffix("'. Use `let` bindings to give them distinct names."))
        .expect("the existing collision diagnostic must explain the let-name repair");
    let suffix = identifier.strip_prefix("mock_test_resource_").unwrap();
    assert_eq!(suffix.len(), 8, "{message}");
    assert!(
        suffix.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{message}"
    );
    for protected in ["C1", "C2", "PF4759_PRIVATE_RETURN"] {
        assert!(!message.contains(protected), "{message}");
    }
    eprintln!("Measured anonymous identity diagnostic: {message}");
}

#[derive(Clone, Copy, Debug)]
pub enum Availability {
    Installed,
    Missing,
}

impl Availability {
    pub fn rewrite(self, source: &str) -> String {
        match self {
            Self::Installed => source.to_owned(),
            // Match the explicit, unavailable provider used by other CLI tests.
            // Never run init for this fixture: validate must work without a plugin.
            Self::Missing => source
                .replace("mock", "absent")
                .replace("awscc", "absent")
                // Keep destination/source schemas available. Only the provider
                // whose function is called is missing; resource knowledge and
                // attribute-position checks must still exercise the real mock.
                .replace("absent.test.resource {", "mock.test.resource {")
                .replace("absent.iam.Roles {", "mock.iam.Roles {"),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Expected {
    Accept,
    AnonymousFunctionCollision,
    Message(String),
    SingleMessage(String),
    SyntaxError,
    MissingResourceSchema(String),
}

pub struct Fixture {
    directory: tempfile::TempDir,
    pub files: BTreeMap<PathBuf, String>,
    pub availability: Availability,
    pub expected: Expected,
    pub anchor: Option<(&'static str, &'static str)>,
    pub no_function_provider: bool,
}

impl Fixture {
    pub fn new(availability: Availability, main: impl AsRef<str>) -> Self {
        Self {
            directory: tempfile::tempdir().unwrap(),
            files: BTreeMap::new(),
            availability,
            expected: Expected::Accept,
            anchor: None,
            no_function_provider: false,
        }
        .file(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        )
        .file("providers.crn", "provider mock {}\n")
        .file("main.crn", main.as_ref())
    }

    pub fn resource(availability: Availability, body: &str) -> Self {
        Self::new(availability, resource(body))
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    pub fn file(mut self, relative: &str, source: &str) -> Self {
        let mut source = self.availability.rewrite(source);
        if matches!(self.availability, Availability::Missing) && relative == "providers.crn" {
            source = source
                .split_inclusive('\n')
                .map(|line| match line.strip_prefix("provider absent {") {
                    Some(body) => format!(
                        "provider absent {{\n  source = 'github.com/example/carina-provider-absent'\n  version = '=1.0.0'\n{body}"
                    ),
                    None => line.to_owned(),
                })
                .collect();
            source.insert_str(0, "provider mock {}\n");
        }
        let path = self.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &source).unwrap();
        self.files.insert(path, source);
        self
    }

    pub fn reject(mut self, message: &str) -> Self {
        self.expected = Expected::Message(self.availability.rewrite(message));
        self
    }

    pub fn reject_when_schema_available(self, message: &str) -> Self {
        match self.availability {
            Availability::Installed => self.reject(message),
            Availability::Missing => self,
        }
    }

    pub fn reject_resource_when_schema_available(mut self, message: &str, instance: &str) -> Self {
        match self.availability {
            Availability::Installed => {
                self.expected = Expected::SingleMessage(message.into());
                self
            }
            Availability::Missing => {
                self.expected =
                    Expected::MissingResourceSchema(self.availability.rewrite(instance));
                self
            }
        }
    }

    pub fn syntax_error(mut self) -> Self {
        self.expected = Expected::SyntaxError;
        self
    }

    pub fn at(mut self, relative: &'static str, token: &'static str) -> Self {
        self.anchor = Some((relative, token));
        self
    }

    pub fn expected_start(&self) -> Option<(PathBuf, usize, usize)> {
        let (relative, token) = self.anchor?;
        let path = self.path().join(relative);
        let source = &self.files[&path];
        let token = self.availability.rewrite(token);
        let offset = source.find(&token).expect("authored diagnostic anchor");
        let before = &source[..offset];
        let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
        let column = before.rsplit('\n').next().unwrap().chars().count() + 1;
        Some((path, line, column))
    }
}

pub fn no_function_provider(availability: Availability) -> Fixture {
    let mut fixture =
        Fixture::resource(availability, "comment = secret(awscc.kms.decrypt('AQID'))").file(
            "providers.crn",
            match availability {
                Availability::Installed => {
                    "provider mock {}\nprovider mock_http { source = 'file://no-functions.wasm' }\nlet awscc = provider mock_http {}\n"
                }
                Availability::Missing => "provider awscc {}\n",
            },
        );
    fixture.no_function_provider = true;
    fixture.reject_when_schema_available("provider awscc declares no function kms.decrypt")
}

pub fn module_declaration_fixture(availability: Availability, source: &str) -> Fixture {
    Fixture::new(
        availability,
        "let m = use { source = './m' }\nlet child = m {}\n",
    )
    .file("m/main.crn", source)
    .file(
        "m/attributes.crn",
        "attributes { label: String = 'child' }\n",
    )
}

macro_rules! provider_module_declaration_cases {
    ($case:ident) => {
        $case!(round2_module_row42_undeclared_name, |a| module_declaration_fixture(a, &resource("comment = secret(mock.kms.decryptt('AQID'))"))
            .reject_when_schema_available("provider mock declares no function kms.decryptt (did you mean kms.decrypt?)")
            .at("m/main.crn", "mock.kms.decryptt("));
        $case!(round2_module_row44_zero_arguments, |a| module_declaration_fixture(a, &resource("comment = secret(mock.kms.decrypt())"))
            .reject_when_schema_available("mock.kms.decrypt() expects 1 to 2 arguments, got 0")
            .at("m/main.crn", "mock.kms.decrypt("));
        $case!(round2_module_row45_argument_type, |a| module_declaration_fixture(a, &resource("comment = secret(mock.kms.decrypt(1))"))
            .reject_when_schema_available("mock.kms.decrypt(): argument ciphertext expects String, got Int")
            .at("m/main.crn", "mock.kms.decrypt("));
        $case!(round2_module_row46_resource_name, |a| module_declaration_fixture(a, &resource("comment = secret(mock.test.resource('AQID'))"))
            .reject_when_schema_available("mock.test.resource is a resource type, not a function; write it as mock.test.resource { ... }")
            .at("m/main.crn", "mock.test.resource("));
        $case!(round2_module_row47_function_as_resource, |a| module_declaration_fixture(a, "let dst = mock.kms.decrypt { name = 'dst' }\n")
            .reject_resource_when_schema_available("mock.kms.decrypt is a function, not a resource type; write it as secret(mock.kms.decrypt(...)) in an attribute value", "mock")
            .at("m/main.crn", "mock.kms.decrypt {"));
    };
}
pub(crate) use provider_module_declaration_cases;

macro_rules! provider_declaration_cases {
    ($case:ident) => {
        $case!(row09_provider_declares_no_functions, no_function_provider);
        $case!(row42_undeclared_name, |a| Fixture::resource(a, "comment = secret(mock.kms.decryptt('AQID'))")
            .reject_when_schema_available("provider mock declares no function kms.decryptt (did you mean kms.decrypt?)")
            .at("main.crn", "mock.kms.decryptt("));
        $case!(row44_zero_arguments, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt())")
            .reject_when_schema_available("mock.kms.decrypt() expects 1 to 2 arguments, got 0")
            .at("main.crn", "mock.kms.decrypt("));
        $case!(row45_argument_type, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(1))")
            .reject_when_schema_available("mock.kms.decrypt(): argument ciphertext expects String, got Int")
            .at("main.crn", "mock.kms.decrypt("));
        $case!(row46_resource_name, |a| Fixture::resource(a, "comment = secret(mock.test.resource('AQID'))")
            .reject_when_schema_available("mock.test.resource is a resource type, not a function; write it as mock.test.resource { ... }")
            .at("main.crn", "mock.test.resource("));
        $case!(row47_function_as_resource, |a| Fixture::new(a, "let dst = mock.kms.decrypt { name = 'dst' }\n")
            .reject_resource_when_schema_available("mock.kms.decrypt is a function, not a resource type; write it as secret(mock.kms.decrypt(...)) in an attribute value", "mock")
            .at("main.crn", "mock.kms.decrypt {"));
        $case!(row42_alias_undeclared_name, |a| Fixture::resource(a, "comment = secret(us.kms.decryptt('AQID'))")
            .file("aliases.crn", "let us = provider mock {}\n")
            .reject_when_schema_available("provider us declares no function kms.decryptt (did you mean kms.decrypt?)"));
        $case!(row44_alias_zero_arguments, |a| Fixture::resource(a, "comment = secret(us.kms.decrypt())")
            .file("aliases.crn", "let us = provider mock {}\n")
            .reject_when_schema_available("us.kms.decrypt() expects 1 to 2 arguments, got 0"));
        $case!(row45_alias_argument_type, |a| Fixture::resource(a, "comment = secret(us.kms.decrypt(1))")
            .file("aliases.crn", "let us = provider mock {}\n")
            .reject_when_schema_available("us.kms.decrypt(): argument ciphertext expects String, got Int"));
        $case!(row46_alias_resource_name, |a| Fixture::resource(a, "comment = secret(us.test.resource('AQID'))")
            .file("aliases.crn", "let us = provider mock {}\n")
            .reject_when_schema_available("us.test.resource is a resource type, not a function; write it as us.test.resource { ... }"));
        $case!(row47_alias_function_as_resource, |a| Fixture::new(a, "let dst = us.kms.decrypt { name = 'dst' }\n")
            .file("aliases.crn", "let us = provider mock {}\n")
            .reject_resource_when_schema_available("us.kms.decrypt is a function, not a resource type; write it as secret(us.kms.decrypt(...)) in an attribute value", "us"));
        $case!(declaration_too_many_arguments, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt('AQID', 'alias/k', 'extra'))")
            .reject_when_schema_available("mock.kms.decrypt() expects 1 to 2 arguments, got 3"));
        $case!(declaration_optional_argument_type, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt('AQID', 1))")
            .reject_when_schema_available("mock.kms.decrypt(): argument key_id expects String, got Int"));
    };
}

pub(crate) use provider_declaration_cases;

pub fn resource(body: &str) -> String {
    // A named resource does not require an unavailable schema to derive its ID.
    format!("let dst = mock.test.resource {{\n  name = 'dst'\n  {body}\n}}\n")
}

pub fn with_source(body: &str) -> String {
    "let src = mock.test.resource { name = 'src' }\n".to_owned() + &resource(body)
}

pub fn module_argument(availability: Availability, expression: &str) -> Fixture {
    Fixture::new(
        availability,
        format!("let m = use {{ source = './m' }}\nlet child = m {{ v = {expression} }}\n"),
    )
    .file("m/arguments.crn", "arguments { v: String }\n")
    .file("m/main.crn", "let dst = mock.test.resource { name = v }\n")
}

pub fn upstream_argument(availability: Availability) -> Fixture {
    Fixture::new(
        availability,
        "let up = upstream_state { source = './up' }\n".to_owned()
            + &resource("comment = secret(mock.kms.decrypt(up.ciphertext))"),
    )
    .file(
        "up/backend.crn",
        "backend local { path = 'carina.state.json' }\n",
    )
    .file("up/providers.crn", "provider mock {}\n")
    .file("up/main.crn", "let ciphertext = 'AQID'\n")
    .file(
        "up/exports.crn",
        "exports { ciphertext: String = ciphertext }\n",
    )
    .reject(UPSTREAM_ARGUMENT_MESSAGE)
}

// Each consumer creates individually named tests, each with an installed mock
// and an unavailable plugin. Names carry the issue table's row numbers.
macro_rules! provider_function_cases {
    ($case:ident) => {
        provider_declaration_cases!($case);
        $case!(row01_attribute, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt('AQID'))"));
        $case!(row02_map_value, |a| Fixture::resource(a, "tags = { k = secret(mock.kms.decrypt('AQID')) }"));
        $case!(row03_alias_in_sibling_file, |a| Fixture::resource(a, "comment = secret(us.kms.decrypt('AQID'))")
            .file("aliases.crn", "let us = provider mock {}\n"));
        $case!(row04_two_arguments, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt('AQID', 'alias/k'))"));
        $case!(row05_one_word_function, |a| Fixture::resource(a, "comment = secret(mock.decrypt('AQID'))"));
        $case!(row06_literal_let_argument, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(p))")
            .file("locals.crn", "let p = 'AQID'\n"));
        $case!(row07_environment_argument, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(env('CARINA_4759_CIPHERTEXT')))"));
        $case!(row08_interpolated_argument, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(\"${p}ID\"))")
            .file("locals.crn", "let p = 'AQ'\n"));

        $case!(row10_old_attribute, |a| Fixture::resource(a, "comment = decrypt('AQID')")
            .reject(OLD_DECRYPT_MESSAGE).at("main.crn", "decrypt("));
        $case!(row11_old_map_value, |a| Fixture::resource(a, "tags = { k = decrypt('AQID') }").reject(OLD_DECRYPT_MESSAGE));
        $case!(row12_old_pipe, |a| Fixture::resource(a, "comment = 'AQID' |> decrypt()").reject(OLD_DECRYPT_MESSAGE));
        $case!(row13_old_inside_secret, |a| Fixture::resource(a, "comment = secret(decrypt('AQID'))").reject(OLD_DECRYPT_MESSAGE));
        $case!(row14_old_let, |a| Fixture::new(a, "let unused = decrypt('AQID')\n").reject(OLD_DECRYPT_MESSAGE));
        $case!(row15_old_interpolation, |a| Fixture::resource(a, "comment = \"a-${decrypt('AQID')}\"").reject(OLD_DECRYPT_MESSAGE));
        $case!(row16_old_export, |a| Fixture::new(a, "")
            .file("exports.crn", "exports { e: String = decrypt('AQID') }\n").reject(OLD_DECRYPT_MESSAGE));
        $case!(row17_old_module_argument, |a| module_argument(a, "decrypt('AQID')").reject(OLD_DECRYPT_MESSAGE));
        $case!(row18_old_user_function_body, |a| Fixture::new(a, "fn f(c: String): String { decrypt(c) }\n").reject(OLD_DECRYPT_MESSAGE));
        $case!(row19_old_provider_configuration, |a| Fixture::new(a, "")
            .file("providers.crn", "provider mock { default_tags = { T = decrypt('AQID') } }\n").reject(OLD_DECRYPT_MESSAGE));
        $case!(row20_old_resource_argument, |a| Fixture::new(a, with_source("comment = decrypt(src.identifier)")).reject(OLD_DECRYPT_MESSAGE));
        $case!(row21_old_three_arguments, |a| Fixture::resource(a, "comment = decrypt('AQID', 'alias/k', 'x')").reject(OLD_DECRYPT_MESSAGE));
        $case!(row22_reserved_function_name, |a| Fixture::new(a, "fn decrypt(c: String): String { c }\n").reject(RESERVED_DECRYPT_MESSAGE));

        $case!(row23_unwrapped_attribute, |a| Fixture::resource(a, "comment = mock.kms.decrypt('AQID')")
            .reject(UNWRAPPED_MESSAGE).at("main.crn", "mock.kms.decrypt("));
        $case!(row24_unwrapped_map_value, |a| Fixture::resource(a, "tags = { k = mock.kms.decrypt('AQID') }").reject(UNWRAPPED_MESSAGE));
        $case!(row25_unwrapped_let, |a| Fixture::new(a, "let unused = mock.kms.decrypt('AQID')\n").reject(UNWRAPPED_MESSAGE));
        $case!(row26_secret_let, |a| Fixture::new(a, "let unused = secret(mock.kms.decrypt('AQID'))\n")
            .reject(POSITION_MESSAGE).at("main.crn", "secret("));
        $case!(row27_secret_export, |a| Fixture::new(a, "")
            .file("exports.crn", "exports { e: String = secret(mock.kms.decrypt('AQID')) }\n").reject(POSITION_MESSAGE));
        $case!(row28_secret_module_argument, |a| module_argument(a, "secret(mock.kms.decrypt('AQID'))").reject(POSITION_MESSAGE));
        $case!(row29_unwrapped_interpolation, |a| Fixture::resource(a, "comment = \"a-${mock.kms.decrypt('AQID')}\"").reject(UNWRAPPED_MESSAGE));
        $case!(row30_secret_function_body, |a| Fixture::new(a, "fn f(c: String): String { secret(mock.kms.decrypt(c)) }\n").reject(POSITION_MESSAGE));
        $case!(row31_secret_provider_configuration, |a| Fixture::new(a, "")
            .file("providers.crn", "provider mock { default_tags = { T = secret(mock.kms.decrypt('AQID')) } }\n")
            .reject(CONFIGURATION_MESSAGE).at("providers.crn", "secret("));
        $case!(row32_combined_interpolation, |a| Fixture::resource(a, "comment = secret(\"a-${mock.kms.decrypt('AQID')}\")").reject(COMBINED_MESSAGE));
        $case!(row33_combined_builtin, |a| Fixture::resource(a, "comment = secret(upper(mock.kms.decrypt('AQID')))").reject(COMBINED_MESSAGE));
        $case!(row34_combined_coalesce, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt('AQID') ?? 'x')").reject(COMBINED_MESSAGE));
        $case!(row35_combined_conditional, |a| Fixture::resource(a, "comment = secret(if true { mock.kms.decrypt('AQID') } else { 'x' })").reject(COMBINED_MESSAGE));
        $case!(row36_provider_pipe_syntax, |a| Fixture::resource(a, "comment = secret('AQID' |> mock.kms.decrypt())").syntax_error());
        $case!(row37_nested_provider_call, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(mock.kms.decrypt('AQID')))").reject(UNWRAPPED_MESSAGE));
        $case!(row38_secret_in_arguments, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(secret('AQID')))").reject(POSITION_MESSAGE));
        $case!(row39_resource_argument, |a| Fixture::new(a, with_source("comment = secret(mock.kms.decrypt(src.identifier))")).reject(LATE_ARGUMENT_MESSAGE));
        $case!(row40_resource_argument_through_let, |a| Fixture::new(a, with_source("comment = secret(mock.kms.decrypt(p))"))
            .file("locals.crn", "let p = src.identifier\n").reject(LATE_ARGUMENT_MESSAGE));
        $case!(row41_data_source_argument, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(roles.names[0]))")
            .file("data.crn", "let roles = read mock.iam.Roles { name_regex = 'x' }\n").reject(DATA_ARGUMENT_MESSAGE));
        $case!(row41_upstream_export_argument, upstream_argument);

        $case!(review_for_resource_argument, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(rs[0].identifier))")
            .file("locals.crn", "let rs = for i in [1, 2] { mock.test.resource { name = \"r-${i}\" } }\n")
            .reject("mock.kms.decrypt(): arguments must be known at plan time; rs[0].identifier is known only after apply"));
        $case!(review_for_resource_alias_argument, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(alias[0].identifier))")
            .file("locals.crn", "let rs = for i in [1, 2] { mock.test.resource { name = \"r-${i}\" } }\nlet alias = rs\n")
            .reject("mock.kms.decrypt(): arguments must be known at plan time; alias[0].identifier is known only after apply"));
        $case!(review_if_resource_argument, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(r.identifier))")
            .file("locals.crn", "let c = true\nlet r = if c { mock.test.resource { name = 'yes' } } else { mock.test.resource { name = 'no' } }\n")
            .reject("mock.kms.decrypt(): arguments must be known at plan time; r.identifier is known only after apply"));
        $case!(review_module_output_argument, |a| Fixture::new(a,
            "let m = use { source = './m' }\nlet child = m {}\n".to_owned() + &resource("comment = secret(mock.kms.decrypt(child.arn))"))
            .file("m/main.crn", "let dst = mock.test.resource { name = 'child' }\n")
            .file("m/attributes.crn", "attributes { arn: String = dst.identifier }\n")
            .reject("mock.kms.decrypt(): arguments must be known at plan time; child.arn is not known at validate"));
        $case!(review_module_parameter_argument, |a| Fixture::new(a,
            "let m = use { source = './m' }\nlet child = m { v = 'AQID' }\n")
            .file("m/arguments.crn", "arguments { v: String }\n")
            .file("m/main.crn", "let dst = mock.test.resource { name = 'child' comment = secret(mock.kms.decrypt(v)) }\n")
            .reject(MODULE_ARGUMENT_MESSAGE));
        $case!(review_deferred_loop_slot_argument, |a| Fixture::new(a,
            "let src = mock.test.resource { name = 'src' }\nlet rs = for x in src.names { mock.test.resource { name = 'dst' comment = secret(mock.kms.decrypt(x)) } }\n")
            .reject("mock.kms.decrypt(): arguments must be known at plan time; x is not known at validate"));
        $case!(review_function_parameter_argument, |a| Fixture::new(a,
            "fn build(p: String) { mock.test.resource { name = 'fn' comment = secret(mock.kms.decrypt(p)) } }\n")
            .reject("mock.kms.decrypt(): arguments must be known at plan time; p is not known at validate"));
        $case!(review_resource_condition_argument, |a| Fixture::new(a, with_source(
            "comment = secret(mock.kms.decrypt(if src.identifier { 'AQID' } else { 'other' }))"))
            .reject(LATE_ARGUMENT_MESSAGE));
        $case!(review_pure_user_function_argument, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(ciphertext('aqid')))")
            .file("functions.crn", "fn ciphertext(c: String): String { upper(c) }\n"));
        $case!(review2_builtin_resource_argument, |a| Fixture::new(a, with_source(
            "comment = secret(mock.kms.decrypt(upper(src.identifier)))"))
            .reject(LATE_ARGUMENT_MESSAGE));
        $case!(review2_user_function_resource_capture, |a| Fixture::new(a, with_source(
            "comment = secret(mock.kms.decrypt(ciphertext('AQID')))"))
            .file("functions.crn", "fn ciphertext(c: String): String { src.identifier }\n")
            .reject(LATE_ARGUMENT_MESSAGE));
        $case!(review2_user_function_data_capture, |a| Fixture::resource(a,
            "comment = secret(mock.kms.decrypt(ciphertext('AQID')))")
            .file("data.crn", "let roles = read mock.iam.Roles { name_regex = 'x' }\n")
            .file("functions.crn", "fn ciphertext(c: String): String { roles.names[0] }\n")
            .reject(DATA_ARGUMENT_MESSAGE));
        $case!(review2_user_function_upstream_capture, |a| upstream_argument(a)
            .file("main.crn", &("let up = upstream_state { source = './up' }\n".to_owned()
                + &resource("comment = secret(mock.kms.decrypt(ciphertext('AQID')))")))
            .file("functions.crn", "fn ciphertext(c: String): String { up.ciphertext }\n"));
        $case!(review2_module_parameter_resource_caller, |a| Fixture::new(a,
            "let src = mock.test.resource { name = 'src' }\nlet m = use { source = './m' }\nlet child = m { v = src.identifier }\n")
            .file("m/arguments.crn", "arguments { v: String }\n")
            .file("m/main.crn", "let dst = mock.test.resource { name = 'child' comment = secret(mock.kms.decrypt(v)) }\n")
            .reject(MODULE_ARGUMENT_MESSAGE));
        $case!(review_static_conditional_argument, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(if true { 'AQID' } else { 'other' }))"));
        $case!(review_pure_user_default_argument, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(ciphertext()))")
            .file("functions.crn", "fn ciphertext(c: String = 'aqid'): String { upper(c) }\n"));
        $case!(row61_conversion_argument_is_computed, |a| Fixture::resource(a,
            "comment = secret(mock.kms.decrypt(('AQID') as mock.Name))")
            .reject(CONVERSION_ARGUMENT_MESSAGE));
        $case!(row61_conversion_of_known_alias_is_computed, |a| Fixture::resource(a,
            "comment = secret(mock.kms.decrypt(p as mock.Name))")
            .file("locals.crn", "let p = 'AQID'\n")
            .reject(CONVERSION_ARGUMENT_MESSAGE));
        $case!(row61b_conversion_of_resource_argument, |a| Fixture::new(a, with_source(
            "comment = secret(mock.kms.decrypt(src.identifier as mock.Name))"))
            .reject(LATE_ARGUMENT_MESSAGE));
        $case!(row61b_conversion_of_module_argument, |a| Fixture::new(a,
            "let m = use { source = './m' }\nlet child = m { v = 'AQID' }\n")
            .file("m/arguments.crn", "arguments { v: String }\n")
            .file("m/main.crn", "let dst = mock.test.resource { name = 'child' comment = secret(mock.kms.decrypt(v as mock.Name)) }\n")
            .reject(MODULE_ARGUMENT_MESSAGE));
        $case!(row61b_conversion_of_data_source_argument, |a| Fixture::resource(a,
            "comment = secret(mock.kms.decrypt(roles.names[0] as mock.Name))")
            .file("data.crn", "let roles = read mock.iam.Roles { name_regex = 'x' }\n")
            .reject(DATA_ARGUMENT_MESSAGE));
        $case!(row61b_conversion_of_upstream_argument, |a| upstream_argument(a)
            .file("main.crn", &("let up = upstream_state { source = './up' }\n".to_owned()
                + &resource("comment = secret(mock.kms.decrypt(up.ciphertext as mock.Name))"))));
        $case!(row61b_conversion_of_loop_slot_argument, |a| Fixture::new(a,
            "let src = mock.test.resource { name = 'src' }\nlet rs = for x in src.names { mock.test.resource { name = 'dst' comment = secret(mock.kms.decrypt(x as mock.Name)) } }\n")
            .reject("mock.kms.decrypt(): arguments must be known at plan time; x is not known at validate"));
        $case!(row61b_conversion_of_function_parameter, |a| Fixture::new(a,
            "fn build(p: String) { mock.test.resource { name = 'fn' comment = secret(mock.kms.decrypt(p as mock.Name)) } }\n")
            .reject("mock.kms.decrypt(): arguments must be known at plan time; p is not known at validate"));
        $case!(row62_anonymous_function_identity_is_available_without_a_call, |a| Fixture::new(a,
            "mock.test.resource { name = secret(mock.kms.decrypt('C1')) }\n"));
        $case!(row62b_anonymous_function_ciphertexts_collide, |a| {
            let mut fixture = Fixture::new(a,
                "mock.test.resource { name = secret(mock.kms.decrypt('C1')) }\n")
                .file("second.crn", "mock.test.resource { name = secret(mock.kms.decrypt('C2')) }\n");
            fixture.expected = Expected::AnonymousFunctionCollision;
            fixture
        });
        $case!(row62c_named_function_ciphertexts_are_distinct, |a| Fixture::new(a,
            "let a = mock.test.resource { name = secret(mock.kms.decrypt('C1')) }\n")
            .file("second.crn", "let b = mock.test.resource { name = secret(mock.kms.decrypt('C2')) }\n"));
        $case!(review_provider_call_piped_into_secret, |a| Fixture::resource(a, "comment = mock.kms.decrypt('AQID') |> secret()")
            .reject(UNWRAPPED_MESSAGE));
        $case!(review_parenthesized_provider_payload, |a| Fixture::resource(a, "comment = secret((mock.kms.decrypt('AQID')))")
            .reject(COMBINED_MESSAGE));
        $case!(review_require_provider_call, |a| Fixture::new(a,
            "arguments { require mock.kms.decrypt('AQID') == 'ready', 'guard' }\n")
            .reject(UNWRAPPED_MESSAGE));
        $case!(review_validation_provider_call, |a| Fixture::new(a,
            "arguments { v: String { validation { condition = mock.kms.decrypt('AQID') == 'ready' error_message = 'guard' } } }\n")
            .reject(UNWRAPPED_MESSAGE));
        $case!(review_wait_provider_call, |a| Fixture::new(a,
            "let src = mock.test.resource { name = 'src' }\nlet ready = wait src { until = mock.kms.decrypt('AQID') == 'ready' }\n")
            .reject(UNWRAPPED_MESSAGE));

        $case!(row43_four_segments_syntax, |a| Fixture::resource(a, "comment = secret(mock.a.kms.decrypt('AQID'))").syntax_error());
        $case!(row48_plain_let_instance, |a| Fixture::resource(a, "comment = secret(p.kms.decrypt('AQID'))")
            .file("locals.crn", "let p = 'x'\n")
            .reject("p is not a provider instance; provider functions are called as <instance>.<function>(...)"));
        $case!(row49_missing_instance, |a| Fixture::resource(a, "comment = secret(foo.kms.decrypt('AQID'))")
            .reject("foo is not a provider instance; provider functions are called as <instance>.<function>(...)"));
        $case!(row50_let_instance_collision, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt('AQID'))")
            .file("locals.crn", "let mock = 'x'\n").reject(COLLISION_MESSAGE));
        $case!(row50_collision_without_call_is_allowed, |a| Fixture::resource(a, "comment = 'ordinary'")
            .file("locals.crn", "let mock = 'x'\n"));
        $case!(row51_space_before_parenthesis, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt ('AQID'))"));
        $case!(row52_enum_call_syntax, |a| Fixture::resource(a, "comment = secret(mock.test.Resource.Kind.a('AQID'))").syntax_error());

        $case!(pure_builtin_arguments, |a| Fixture::resource(a, "comment = secret(mock.kms.decrypt(upper(p), \"alias/${lower('K')}\"))")
            .file("locals.crn", "let p = 'aqid'\n"));
        $case!(uppercase_function_segments, |a| Fixture::resource(a, "comment = secret(mock.kms.Key('AQID'))")
            .reject_when_schema_available("provider mock declares no function kms.Key"));
        $case!(authored_alias_in_unwrapped_message, |a| Fixture::resource(a, "comment = us.kms.decrypt('AQID')")
            .file("aliases.crn", "let us = provider mock {}\n")
            .reject("us.kms.decrypt() returns a secret value; write it as secret(us.kms.decrypt(...))"));
        $case!(authored_alias_in_combined_message, |a| Fixture::resource(a, "comment = secret(upper(us.decrypt('AQID')))")
            .file("aliases.crn", "let us = provider mock {}\n")
            .reject("secret() must contain us.decrypt(...) as its whole value; the decrypted value cannot be combined with other expressions. Encrypt the complete value instead."));
        $case!(secret_backend_configuration, |a| Fixture::new(a, "")
            .file("backend.crn", "backend local { path = secret(mock.kms.decrypt('AQID')) }\n").reject(CONFIGURATION_MESSAGE));
        $case!(secret_map_payload, |a| Fixture::resource(a, "tags = secret({ k = 'v' })").reject(COLLECTION_MESSAGE));
        $case!(secret_list_payload, |a| Fixture::resource(a, "items = secret(['v'])").reject(COLLECTION_MESSAGE));
        $case!(secret_reference_message, |a| Fixture::new(a,
            "let src = mock.test.resource { name = 'src' comment = secret('v') }\n".to_owned()
                + &resource("comment = src.comment")).reject(REFERENCE_MESSAGE));
        $case!(old_backend_configuration, |a| Fixture::new(a, "")
            .file("backend.crn", "backend local { path = decrypt('AQID') }\n").reject(OLD_DECRYPT_MESSAGE));
        $case!(old_no_arguments, |a| Fixture::resource(a, "comment = decrypt()").reject(OLD_DECRYPT_MESSAGE));
        $case!(old_non_string_argument, |a| Fixture::resource(a, "comment = decrypt(1)").reject(OLD_DECRYPT_MESSAGE));
        $case!(old_collection_argument, |a| Fixture::resource(a, "comment = decrypt({ k = 'v' })").reject(OLD_DECRYPT_MESSAGE));
        $case!(old_nested_secret_argument, |a| Fixture::resource(a, "comment = decrypt(secret('AQID'))").reject(OLD_DECRYPT_MESSAGE));
    };
}

pub(crate) use provider_function_cases;
