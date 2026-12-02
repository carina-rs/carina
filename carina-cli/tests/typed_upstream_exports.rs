//! #4377: validate and LSP consume the same upstream assignment contract.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use carina_core::provider::{BoxFuture, ProviderFactory, ProviderResult};
use carina_core::schema::{
    AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry, TypeIdentity,
    ValidatedConfigSchema, ValidatedProviderSchemaWitness, ValidatedResourceSchema,
};
use tower_lsp::lsp_types::DiagnosticSeverity;

struct AwsFixture;
impl ProviderFactory for AwsFixture {
    fn name(&self) -> &str {
        "aws"
    }
    fn display_name(&self) -> &str {
        "4377 schema fixture"
    }
    fn validate_config(
        &self,
        _: &carina_core::provider::CanonicalProviderConfigAttributes,
        _: &carina_core::provider::ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }
    fn validate_custom_type(
        &self,
        _: &TypeIdentity,
        _: &carina_core::provider::CanonicalCustomTypeValue,
        _: &carina_core::provider::ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }
    fn create_provider(
        &self,
        _: &carina_core::provider::ProviderSession,
        _: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ProviderInitialization>> {
        panic!("validate must never initialize a provider")
    }
    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        let id = |path, kind| {
            AttributeType::refined_string(
                Some(TypeIdentity::from_schema_type("aws", path, kind)),
                None,
                None,
                None,
            )
        };
        vec![
            ResourceSchema::new("ec2.Vpc")
                .attribute(AttributeSchema::required("name", AttributeType::string()).build())
                .attribute(
                    AttributeSchema::optional("tags", AttributeType::map(AttributeType::string()))
                        .build(),
                )
                .attribute(AttributeSchema::optional("number", AttributeType::int()).build())
                .attribute(AttributeSchema::optional("active", AttributeType::bool()).build())
                .attribute(AttributeSchema::optional("ratio", AttributeType::float()).build())
                .attribute(
                    AttributeSchema::optional(
                        "strings",
                        AttributeType::list(AttributeType::string()),
                    )
                    .build(),
                )
                .attribute(
                    AttributeSchema::optional(
                        "details",
                        AttributeType::struct_(
                            "Details",
                            vec![
                                carina_core::schema::StructField::required(
                                    "a",
                                    AttributeType::string(),
                                )
                                .build(),
                            ],
                        ),
                    )
                    .build(),
                )
                .attribute(
                    AttributeSchema::optional(
                        "projection",
                        AttributeType::struct_(
                            "Projection",
                            vec![
                                carina_core::schema::StructField::required(
                                    "value",
                                    AttributeType::int(),
                                )
                                .build(),
                                carina_core::schema::StructField::required(
                                    "id",
                                    id("ec2.Vpc", "Id"),
                                )
                                .build(),
                            ],
                        ),
                    )
                    .build(),
                )
                .attribute(
                    AttributeSchema::optional(
                        "cidr_block",
                        carina_core::schema::types::ipv4_cidr(),
                    )
                    .build(),
                )
                .attribute(
                    AttributeSchema::provider_populated("vpc_id", id("ec2.Vpc", "Id")).build(),
                ),
            ResourceSchema::new("ec2.Subnet")
                .attribute(AttributeSchema::required("name", AttributeType::string()).build())
                .attribute(
                    AttributeSchema::provider_populated("subnet_id", id("ec2.Subnet", "Id"))
                        .build(),
                ),
            ResourceSchema::new("ec2.SecurityGroup")
                .attribute(AttributeSchema::required("name", AttributeType::string()).build())
                .attribute(AttributeSchema::required("vpc_id", id("ec2.Vpc", "Id")).build()),
        ]
        .into_iter()
        .map(|schema| schema.validate().unwrap())
        .collect()
    }
    fn schema_witness(&self) -> ValidatedProviderSchemaWitness {
        ValidatedProviderSchemaWitness::new(
            self.schemas(),
            ValidatedConfigSchema::validate(BTreeMap::from([
                ("count".into(), AttributeType::int()),
                (
                    "region".into(),
                    AttributeType::enum_(
                        TypeIdentity::new(Some("aws"), Vec::<String>::new(), "Region"),
                        Some(vec!["east".into(), "west".into()]),
                        Vec::new(),
                        None,
                        None,
                    ),
                ),
            ]))
            .unwrap(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }
}

const BOTH: &str = "provider mock {}\nprovider aws {}\n";
const MOCK: &str = "provider mock {}\n";
const AWS: &str = "provider aws {}\n";
const VPC: &str = "let r = aws.ec2.Vpc { name = 'vpc' number = 5 cidr_block = '10.0.0.0/16' tags = { Name = 'code-1' } }\n";
const SUBNET: &str = "let r = aws.ec2.Subnet { name = 'subnet' }\n";
const CODE_SINK: &str = "mock.test.coded { name = 'sink' code = up.x }\n";
const ID_SINK: &str = "aws.ec2.SecurityGroup { name = 'sink' vpc_id = up.x }\n";
const STR_SINK: &str = "mock.example.consumer { plain = up.x }\n";
const INT_SINK: &str = "mock.iam.Role { role_name = 'sink' max_session_duration = up.x }\n";
const LIST_SINK: &str = "mock.example.consumer { list = up.x }\n";
const MAP_SINK: &str = "mock.example.consumer { nested = up.x }\n";

fn factories(providers: &str) -> Vec<Box<dyn ProviderFactory>> {
    let mut result: Vec<Box<dyn ProviderFactory>> = Vec::new();
    if providers.contains("provider mock") {
        result.push(Box::new(carina_provider_mock::ConfiguredBuiltinMock::new(
            Default::default(),
            carina_provider_mock::MockScope::memory(),
        )));
    }
    if providers.contains("provider aws") {
        result.push(Box::new(AwsFixture));
    }
    result
}

struct Fixture {
    temp: tempfile::TempDir,
    up: PathBuf,
    down: PathBuf,
    up_providers: String,
    down_providers: String,
}
impl Fixture {
    fn new(up: &str, down: &str) -> Self {
        Self::providers(up, down, BOTH, BOTH)
    }
    fn providers(up: &str, down: &str, up_providers: &str, down_providers: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let up_path = temp.path().join("up");
        let down_path = temp.path().join("down");
        for dir in [&up_path, &down_path] {
            std::fs::create_dir(dir).unwrap();
        }
        write(&up_path, "providers.crn", up_providers);
        write(&up_path, "exports.crn", up);
        write(&down_path, "providers.crn", down_providers);
        write(
            &down_path,
            "main.crn",
            "let up = upstream_state { source = '../up' }\n",
        );
        write(&down_path, "sinks.crn", down);
        let base = temp.path().join("base");
        std::fs::create_dir(&base).unwrap();
        write(&base, "exports.crn", "exports { x = 5 }\n");
        Self {
            temp,
            up: up_path,
            down: down_path,
            up_providers: up_providers.into(),
            down_providers: down_providers.into(),
        }
    }
    fn validate_at(&self, path: &Path, providers: &str) -> Vec<String> {
        carina_cli::commands::validate::validate_with_factories(
            &carina_core::paths::ResolvedPath::new(path).unwrap(),
            carina_cli::wiring::LoadedProviderFactory::for_test(factories(providers)),
        )
    }
    fn validate(&self) -> Vec<String> {
        self.validate_at(&self.down, &self.down_providers)
    }
    fn upstream(&self) -> Vec<String> {
        self.validate_at(&self.up, &self.up_providers)
    }
    fn lsp(&self, filename: &str) -> Vec<tower_lsp::lsp_types::Diagnostic> {
        let loaded = carina_core::provider::loaded_provider_snapshot_from_factories(
            Arc::new(factories(&self.down_providers)),
            SchemaRegistry::new(),
            carina_core::EnvironmentSnapshot::empty(),
        );
        let names = if self.down_providers.contains("provider aws") {
            vec!["mock".into(), "aws".into()]
        } else {
            vec!["mock".into()]
        };
        let context = Arc::new(loaded.provider_context().as_provider_context().clone());
        let engine = carina_lsp::diagnostics::DiagnosticEngine::new(Arc::new(loaded), names);
        let path = self.down.join(filename);
        let document = carina_lsp::document::Document::new_with_path(
            std::fs::read_to_string(&path).unwrap(),
            path.clone(),
            context,
        );
        engine
            .analyze(&document, Some(&path))
            .into_iter()
            .filter(|d| {
                matches!(
                    d.severity,
                    Some(DiagnosticSeverity::ERROR | DiagnosticSeverity::WARNING)
                ) && !d.message.contains("Unused let binding")
            })
            .collect()
    }
    fn passes(&self) {
        assert!(
            self.upstream().is_empty(),
            "upstream: {:#?}",
            self.upstream()
        );
        assert!(
            self.validate().is_empty(),
            "consumer: {:#?}",
            self.validate()
        );
        assert!(
            self.lsp("sinks.crn").is_empty(),
            "LSP: {:#?}",
            self.lsp("sinks.crn")
        );
        assert!(!self.up.join("carina.state.json").exists());
        assert!(!self.down.join("carina.state.json").exists());
    }
    fn rejects(&self, parts: &[&str]) {
        let upstream = self.upstream();
        assert!(
            upstream.is_empty(),
            "invalid upstream fixture: {upstream:#?}"
        );
        let diagnostics = self.validate();
        let found: Vec<_> = diagnostics
            .iter()
            .filter(|d| parts.iter().all(|p| d.contains(p)))
            .collect();
        assert_eq!(
            found.len(),
            1,
            "expected one diagnostic containing {parts:?}, got {diagnostics:#?}"
        );
    }
    fn lsp_rejects(&self, parts: &[&str]) {
        self.lsp_diagnostic(parts, DiagnosticSeverity::ERROR);
    }
    fn lsp_mismatch(&self, parts: &[&str]) {
        self.lsp_diagnostic(parts, DiagnosticSeverity::WARNING);
    }
    fn lsp_diagnostic(&self, parts: &[&str], severity: DiagnosticSeverity) {
        let upstream = self.upstream();
        assert!(
            upstream.is_empty(),
            "invalid upstream fixture: {upstream:#?}"
        );
        let diagnostics = self.lsp("sinks.crn");
        let found: Vec<_> = diagnostics
            .iter()
            .filter(|d| parts.iter().all(|p| d.message.contains(p)))
            .collect();
        assert_eq!(
            found.len(),
            1,
            "expected one LSP diagnostic containing {parts:?}, got {diagnostics:#?}"
        );
        assert_eq!(found[0].severity, Some(severity));
        assert!(
            self.lsp("main.crn")
                .iter()
                .all(|d| !parts.iter().all(|p| d.message.contains(p))),
            "sibling finding leaked to main"
        );
        let source = std::fs::read_to_string(self.down.join("sinks.crn")).unwrap();
        let line = source
            .lines()
            .nth(found[0].range.start.line as usize)
            .unwrap();
        assert!(line.contains("up.x"), "wrong owner: {line:?}: {found:#?}");
    }
}
fn write(dir: &Path, name: &str, source: &str) {
    std::fs::write(dir.join(name), source).unwrap();
}
fn export(expr: &str) -> String {
    format!("exports {{ x = {expr} }}\n")
}
fn source_resource(prefix: &str, expr: &str) -> String {
    format!("{prefix}{}", export(expr))
}

macro_rules! reject {
    ($name:ident, $up:expr, $down:expr, [$($part:expr),+]) => {
        #[test] fn $name() { Fixture::new(&$up, $down).rejects(&[$($part),+]); }
    };
}
macro_rules! pass {
    ($name:ident, $up:expr, $down:expr) => {
        #[test]
        fn $name() {
            Fixture::new(&$up, $down).passes();
        }
    };
}

reject!(
    issue_4377_r01_int_to_string,
    export("5"),
    STR_SINK,
    ["expected String, got Int", "up.x"]
);
reject!(
    issue_4377_r02_string_to_int,
    export("'k-1'"),
    INT_SINK,
    ["expected Int, got String", "up.x"]
);
pass!(issue_4377_r03_string_to_string, export("'k-1'"), STR_SINK);
reject!(
    issue_4377_r04_constructed_string_to_identity,
    export("'code-1'"),
    CODE_SINK,
    ["up.x", "annotate", "x: mock.test.Code"]
);
reject!(
    issue_4377_r04_interpolation_to_identity,
    export("\"code-${\"1\"}\""),
    CODE_SINK,
    ["up.x", "annotate", "x: mock.test.Code"]
);
reject!(
    issue_4377_r04_let_constructed_to_identity,
    "let value = 'code-1'\nexports { x = value }",
    CODE_SINK,
    ["up.x", "annotate", "x: mock.test.Code"]
);
pass!(issue_4377_r05_list_to_list, export("['a', 'b']"), LIST_SINK);
reject!(
    issue_4377_r06_list_to_string,
    export("['a', 'b']"),
    STR_SINK,
    ["expected String", "up.x"]
);
pass!(issue_4377_r07_map_to_map, export("{ a = 'b' }"), MAP_SINK);
reject!(
    issue_4377_r08_map_to_list,
    export("{ a = 'b' }"),
    LIST_SINK,
    ["expected List<String>", "up.x"]
);
reject!(
    issue_4377_r09_map_field_to_int,
    export("{ a = 'b' }"),
    "mock.iam.Role { role_name = 'sink' max_session_duration = up.x.a }",
    ["expected Int, got String", "up.x.a"]
);
#[test]
fn issue_4377_r10_mixed_map_failure_stays_4636() {
    let f = Fixture::new(&export("{ a = 'b', n = 1 }"), STR_SINK);
    assert!(
        f.upstream()
            .iter()
            .any(|d| d.contains("collection element types disagree")),
        "{:?}",
        f.upstream()
    );
    assert!(f.validate().is_empty(), "{:?}", f.validate());
}
pass!(
    issue_4377_r11_schema_string_to_string,
    source_resource("let r = mock.test.resource { name = 'code-1' }\n", "r.name"),
    STR_SINK
);
reject!(
    issue_4377_r12_schema_int_to_string,
    source_resource(
        "let r = mock.iam.Role { role_name = 'role' max_session_duration = 5 }\n",
        "r.max_session_duration"
    ),
    STR_SINK,
    ["expected String, got Int", "up.x"]
);
#[test]
fn issue_4377_r13_cidr_to_identity_plain_mismatch() {
    let f = Fixture::new(&source_resource(VPC, "r.cidr_block"), ID_SINK);
    f.rejects(&["expected aws.ec2.Vpc.Id, got Ipv4Cidr", "up.x"]);
    let diagnostics = f.validate().join("\n");
    assert!(
        !diagnostics.contains("annotate") && !diagnostics.contains(" as "),
        "{diagnostics}"
    );
    let wrong = Fixture::new(
        &format!("{VPC}exports {{ x: aws.ec2.Vpc.Id = r.cidr_block }}"),
        ID_SINK,
    );
    assert!(
        wrong
            .upstream()
            .iter()
            .any(|d| d.contains("expected aws.ec2.Vpc.Id, got Ipv4Cidr"))
    );
}
pass!(
    issue_4377_r14_matching_identity_without_state,
    source_resource(VPC, "r.vpc_id"),
    ID_SINK
);
#[test]
fn issue_4377_r15_different_identity_plain_mismatch() {
    let f = Fixture::new(&source_resource(SUBNET, "r.subnet_id"), ID_SINK);
    f.rejects(&["expected aws.ec2.Vpc.Id, got aws.ec2.Subnet.Id", "up.x"]);
    let diagnostics = f.validate().join("\n");
    assert!(
        !diagnostics.contains("annotate") && !diagnostics.contains(" as "),
        "{diagnostics}"
    );
}
pass!(
    issue_4377_r16_identity_to_string,
    source_resource(VPC, "r.vpc_id"),
    STR_SINK
);
#[test]
fn issue_4377_r17_reference_to_scalar() {
    let up = source_resource(
        "let r = mock.test.reference { name = 'r' key = 'key-1' }\n",
        "r.key",
    );
    Fixture::new(&up, STR_SINK).passes();
    Fixture::new(&up, INT_SINK).rejects(&["expected Int", "up.x"]);
}
reject!(
    issue_4377_r18_subscript_identity_mismatch,
    source_resource(SUBNET, "[r.subnet_id]"),
    "aws.ec2.SecurityGroup { name = 'sink' vpc_id = up.x[0] }",
    ["expected aws.ec2.Vpc.Id, got aws.ec2.Subnet.Id", "up.x[0]"]
);
reject!(
    issue_4377_r19_identity_list_to_scalar,
    source_resource(SUBNET, "[r.subnet_id]"),
    ID_SINK,
    ["expected aws.ec2.Vpc.Id", "up.x"]
);
reject!(
    issue_4377_r20_field_on_identity,
    source_resource(VPC, "r.vpc_id"),
    "aws.ec2.SecurityGroup { name = 'sink' vpc_id = up.x.foo }",
    ["up.x", "struct"]
);
reject!(
    issue_4377_r21_reexport_requires_mid_annotation,
    "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
    INT_SINK,
    ["up.x", "cannot be checked", "x: Int"]
);
reject!(
    issue_4377_r22_string_function_to_identity,
    export("upper('code-1')"),
    CODE_SINK,
    ["up.x", "annotate", "x: mock.test.Code"]
);
#[test]
fn issue_4377_r23_function_scalar_mismatches() {
    Fixture::new(&export("join(',', ['a','b'])"), INT_SINK)
        .rejects(&["expected Int, got String", "up.x"]);
    Fixture::new(&export("length(['a'])"), STR_SINK).rejects(&["expected String, got Int", "up.x"]);
}
reject!(
    issue_4377_r24_coalesce_to_int,
    source_resource(
        "let r = mock.test.resource { name = 'r' }\n",
        "r.computed ?? 'd'"
    ),
    INT_SINK,
    ["expected Int, got String", "up.x"]
);
#[test]
fn issue_4377_r25_invalid_upstream_coalesce() {
    let f = Fixture::new(&source_resource(VPC, "r.vpc_id ?? 'vpc-0'"), ID_SINK);
    assert!(!f.upstream().is_empty());
    let diagnostics = f.validate();
    assert_eq!(
        diagnostics
            .iter()
            .filter(|d| d.contains("failed to parse source") && d.contains("coalesce default type"))
            .count(),
        1,
        "{diagnostics:#?}"
    );
}
#[test]
fn issue_4377_r26_heterogeneous_failure_stays_4636() {
    let f = Fixture::new(&export("['a', 1]"), LIST_SINK);
    assert!(
        f.upstream()
            .iter()
            .any(|d| d.contains("collection element types disagree")),
        "{:?}",
        f.upstream()
    );
    let consumer = f.validate();
    assert!(
        consumer
            .iter()
            .any(|d| d.contains("cannot be checked") && d.contains("x: list(String)")),
        "{consumer:#?}"
    );
    assert!(
        !consumer
            .join("\n")
            .contains("collection element types disagree")
    );
}
reject!(
    issue_4377_r27_provider_populated_to_int,
    source_resource(
        "let r = mock.route53.HostedZone { name = 'zone' }\n",
        "r.id"
    ),
    INT_SINK,
    ["expected Int", "up.x"]
);
#[test]
fn issue_4377_r28_missing_state_mismatch() {
    let f = Fixture::new(&export("5"), STR_SINK);
    f.rejects(&["expected String, got Int", "up.x"]);
    assert!(!f.up.join("carina.state.json").exists());
    assert!(!f.down.join("carina.state.json").exists());
}
#[test]
fn issue_4377_r29_secret_export_stays_rejected_upstream() {
    let f = Fixture::new(&export("secret('4377-private-payload')"), INT_SINK);
    assert!(
        f.upstream()
            .iter()
            .any(|d| d.contains("cannot hold a secret value"))
    );
    assert!(!f.upstream().join("\n").contains("4377-private-payload"));
    let consumer = f.validate();
    assert!(
        consumer
            .iter()
            .any(|d| d.contains("cannot be checked") && d.contains("x: Int")),
        "{consumer:#?}"
    );
    assert!(!consumer.join("\n").contains("4377-private-payload"));
}
#[test]
fn issue_4377_r30_missing_provider_string_attribute() {
    Fixture::providers(&source_resource(VPC, "r.name"), CODE_SINK, AWS, MOCK).rejects(&[
        "up.x",
        "cannot be checked",
        "code = up.x as mock.test.Code",
    ]);
}
reject!(
    issue_4377_r31_declared_string_baseline,
    "exports { x: String = 'vpc-1' }",
    ID_SINK,
    ["expected aws.ec2.Vpc.Id, got String", "up.x"]
);
reject!(
    issue_4377_r32_declared_identity_baseline,
    format!("{SUBNET}exports {{ x: aws.ec2.Subnet.Id = r.subnet_id }}"),
    ID_SINK,
    ["expected aws.ec2.Vpc.Id, got aws.ec2.Subnet.Id", "up.x"]
);

#[test]
fn issue_4377_constructed_annotation_remedies() {
    for expr in ["'code-1'", "\"code-${\"1\"}\"", "lower('CODE-1')", "value"] {
        let f = Fixture::new(
            &format!("let value = 'code-1'\nexports {{ x = {expr} }}"),
            CODE_SINK,
        );
        let sentence = "annotate the upstream export: `x: mock.test.Code = ...`";
        f.rejects(&[sentence]);
        f.lsp_rejects(&[sentence]);
        write(
            &f.up,
            "exports.crn",
            &format!("let value = 'code-1'\nexports {{ x: mock.test.Code = {expr} }}"),
        );
        f.passes();
    }
}

#[test]
fn issue_4377_forwarded_string_advice_and_exact_as_remedy() {
    for (resource, expr) in [
        ("let r = mock.test.resource { name = 'code-1' }\n", "r.name"),
        (
            "let r = mock.test.resource { name = 'code-1' }\nlet alias = r.name\n",
            "alias",
        ),
        (VPC, "r.tags['Name']"),
    ] {
        let up = source_resource(resource, expr);
        let f = Fixture::new(&up, CODE_SINK);
        let sentence =
            "use an explicit conversion at the use site: `code = up.x as mock.test.Code`";
        f.rejects(&[sentence]);
        f.lsp_rejects(&[sentence]);
        write(
            &f.down,
            "sinks.crn",
            "mock.test.coded { name = 'sink' code = up.x as mock.test.Code }",
        );
        f.passes();
        let wrong = Fixture::new(
            &format!("{resource}exports {{ x: mock.test.Code = {expr} }}"),
            CODE_SINK,
        );
        assert!(
            wrong
                .upstream()
                .iter()
                .any(|d| d.contains("expected mock.test.Code, got String")),
            "{:?}",
            wrong.upstream()
        );
    }
}

#[test]
fn issue_4377_collection_annotation_preserves_export_shape() {
    for (expression, path, annotation) in [
        ("['code-1']", "up.x[0]", "list(mock.test.Code)"),
        ("{ a = 'code-1' }", "up.x.a", "map(mock.test.Code)"),
    ] {
        let sink = format!("mock.test.coded {{ name = 'sink' code = {path} }}");
        let f = Fixture::new(&export(expression), &sink);
        write(
            &f.up,
            "exports.crn",
            &format!("exports {{ x: {annotation} = {expression} }}"),
        );
        f.passes();
    }
}

#[test]
fn issue_4377_forwarded_collection_item_as_remedy() {
    let up = source_resource(
        "let r = mock.test.resource { name = 'code-1' }\n",
        "[r.name]",
    );
    let f = Fixture::new(&up, "mock.test.coded { name = 'sink' code = up.x[0] }");
    write(
        &f.down,
        "sinks.crn",
        "mock.test.coded { name = 'sink' code = up.x[0] as mock.test.Code }",
    );
    f.passes();
}

#[test]
fn issue_4377_reexport_sink_kinds_and_exact_core_annotation_remedies() {
    for (ty, value) in [
        ("Int", "5"),
        ("Float", "1.5"),
        ("Bool", "true"),
        ("list(String)", "['a']"),
        ("map(String)", "{ a = 'b' }"),
        ("struct { a: String }", "{ a = 'b' }"),
    ] {
        let f = Fixture::new(
            "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
            &format!("exports {{ result: {ty} = up.x }}"),
        );
        write(
            &f.temp.path().join("base"),
            "exports.crn",
            &format!("exports {{ x: {ty} = {value} }}"),
        );
        let sentence = format!("annotate the re-exporting export: `x: {ty} = ...`");
        f.rejects(&[&sentence]);
        f.lsp_rejects(&[&sentence]);
        write(
            &f.up,
            "exports.crn",
            &format!(
                "let base = upstream_state {{ source = '../base' }}\nexports {{ x: {ty} = base.x }}"
            ),
        );
        f.passes();
    }
    Fixture::new(
        "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
        STR_SINK,
    )
    .passes();
}

#[test]
fn issue_4377_reexport_identity_annotation_remedy() {
    let f = Fixture::new(
        "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
        CODE_SINK,
    );
    write(
        &f.temp.path().join("base"),
        "exports.crn",
        "provider mock {}\nexports { x: mock.test.Code = 'code-1' }",
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: mock.test.Code = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_r30_exact_as_remedies_string_and_identity_attributes() {
    for expr in ["r.name", "r.vpc_id"] {
        for declaration in ["x =", "x: aws.ec2.Vpc.Id ="] {
            if declaration.contains(':') && expr == "r.name" {
                continue;
            }
            let up = format!("{VPC}exports {{ {declaration} {expr} }}");
            let f = Fixture::providers(&up, CODE_SINK, AWS, MOCK);
            let sentence =
                "use an explicit conversion at the use site: `code = up.x as mock.test.Code`";
            f.rejects(&[sentence]);
            f.lsp_rejects(&[sentence]);
            write(
                &f.down,
                "sinks.crn",
                "mock.test.coded { name = 'sink' code = up.x as mock.test.Code }",
            );
            f.passes();
            Fixture::providers(&up, STR_SINK, AWS, MOCK).passes();
        }
    }
}

#[test]
fn issue_4377_r30_core_int_annotation_remedy() {
    let f = Fixture::providers(&source_resource(VPC, "r.number"), INT_SINK, AWS, MOCK);
    write(
        &f.up,
        "exports.crn",
        &format!("{VPC}exports {{ x: Int = r.number }}"),
    );
    f.passes();
    Fixture::providers(&source_resource(VPC, "r.number"), INT_SINK, AWS, BOTH).passes();
}

#[test]
fn issue_4377_upstream_provider_artifacts_and_lock_do_not_change_consumer_validation() {
    use carina_core::provider_source::{ProviderSource, RemoteSource};
    use carina_provider_resolver::{LockEntry, LockEntryKind, LockFile};

    for export in ["x = r.name", "x = r.vpc_id", "x: aws.ec2.Vpc.Id = r.vpc_id"] {
        let f = Fixture::providers(
            &format!("{VPC}exports {{ {export} }}"),
            INT_SINK,
            "provider aws { source = 'carina-rs/aws' version = '0.5.0' }",
            MOCK,
        );
        f.rejects(&["cannot be checked", "x: Int"]);
        let before = f.validate();
        let lsp_before = f.lsp("sinks.crn");
        let cli_output = || {
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_carina"))
                .args(["validate", "."])
                .current_dir(&f.down)
                .env("NO_COLOR", "1")
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("cannot be checked"),
                "{output:?}"
            );
            (output.status.code(), output.stdout, output.stderr)
        };
        let cli_before = cli_output();

        let ProviderSource::Remote(RemoteSource::Registry(source)) =
            "carina-rs/aws".parse().unwrap()
        else {
            panic!("registry source required");
        };
        let artifact = carina_provider_resolver::cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(&f.up).unwrap(),
            &source.source_key(),
            "0.5.0",
        );
        std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        // A valid component with no provider exports makes any accidental load observable.
        std::fs::write(&artifact, wat::parse_str("(component)").unwrap()).unwrap();
        let digest = carina_provider_resolver::sha256_file(
            &carina_core::paths::ResolvedPath::new(&artifact).unwrap(),
        )
        .unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::Version {
                source,
                version: "0.5.0".into(),
                constraint: Some("0.5.0".into()),
            },
            sha256: digest,
            registry: None,
        });
        let lock_path = f.up.join("carina-providers.lock");
        lock.save(&lock_path).unwrap();

        assert_eq!(f.validate(), before);
        assert_eq!(f.lsp("sinks.crn"), lsp_before);
        assert_eq!(cli_output(), cli_before);
        std::fs::remove_file(&artifact).unwrap();
        std::fs::remove_file(lock_path).unwrap();
        assert_eq!(f.validate(), before);
        assert_eq!(f.lsp("sinks.crn"), lsp_before);
        assert_eq!(cli_output(), cli_before);
    }
}

#[test]
fn issue_4377_r30_identity_to_int_errors_even_when_core_annotation_is_rejected() {
    let up = format!("{VPC}exports {{ x: aws.ec2.Vpc.Id = r.vpc_id }}");
    let f = Fixture::providers(&up, INT_SINK, AWS, MOCK);
    f.rejects(&["cannot be checked", "x: Int"]);
    f.lsp_rejects(&["cannot be checked", "x: Int"]);
    let inferred = Fixture::providers(&source_resource(VPC, "r.vpc_id"), INT_SINK, AWS, MOCK);
    inferred.rejects(&["cannot be checked", "x: Int"]);
    inferred.lsp_rejects(&["cannot be checked", "x: Int"]);
    let conversion = Fixture::providers(
        &up,
        "mock.iam.Role { role_name = 'sink' max_session_duration = up.x as Int }",
        AWS,
        MOCK,
    );
    assert!(
        conversion
            .validate()
            .iter()
            .any(|d| d.contains("conversion target must be a loaded named scalar type")),
        "{:?}",
        conversion.validate()
    );
    let with_provider = Fixture::providers(&up, INT_SINK, AWS, BOTH);
    with_provider.rejects(&["expected Int, got aws.ec2.Vpc.Id"]);
    let with_string = Fixture::providers(
        &format!("{VPC}exports {{ x: String = r.vpc_id }}"),
        INT_SINK,
        AWS,
        MOCK,
    );
    with_string.rejects(&["expected Int, got String"]);
    let invalid = Fixture::providers(
        &format!("{VPC}exports {{ x: Int = r.vpc_id }}"),
        INT_SINK,
        AWS,
        MOCK,
    );
    assert!(
        invalid
            .upstream()
            .iter()
            .any(|d| d.contains("expected Int, got aws.ec2.Vpc.Id")),
        "{:?}",
        invalid.upstream()
    );
    eprintln!("row 30 producer: {AWS}{up}");
    eprintln!("row 30 consumer: {MOCK}{INT_SINK}");
    eprintln!("consumer validate, declared: {:#?}", f.validate());
    eprintln!("consumer validate, inferred: {:#?}", inferred.validate());
    eprintln!("as Int: {:#?}", conversion.validate());
    eprintln!("add provider aws: {:#?}", with_provider.validate());
    eprintln!("annotate x: String: {:#?}", with_string.validate());
    eprintln!(
        "annotate x: Int, producer validate: {:#?}",
        invalid.upstream()
    );
}

#[test]
fn issue_4377_reference_target_uses_a_passing_core_annotation() {
    let f = Fixture::providers(
        "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
        "mock.test.reference { name = 'sink' key = up.x }",
        MOCK,
        MOCK,
    );
    write(
        &f.temp.path().join("base"),
        "exports.crn",
        "exports { x: String = 'key-1' }",
    );
    f.rejects(&["cannot be checked", "x: String"]);
    f.lsp_rejects(&["cannot be checked", "x: String"]);
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_reference_identity_is_not_a_supported_as_target() {
    let source = "let base = upstream_state { source = '../base' }\nexports { x = base.x }";
    let sink = "mock.test.reference { name = 'sink' key = up.x }";
    let f = Fixture::providers(source, sink, MOCK, MOCK);
    f.rejects(&["cannot be checked", "x: String"]);
    f.lsp_rejects(&["cannot be checked", "x: String"]);
    let consumer = f.validate();
    let converted = Fixture::providers(
        source,
        "mock.test.reference { name = 'sink' key = up.x as mock.keys.Key.Reference }",
        MOCK,
        MOCK,
    );
    let conversion = converted.validate();
    assert!(
        conversion
            .iter()
            .any(|error| error.contains("conversion target must be a loaded named scalar type")),
        "{conversion:#?}"
    );
    let integer = Fixture::providers(
        "let base = upstream_state { source = '../base' }\nexports { x: Int = base.x }",
        sink,
        MOCK,
        MOCK,
    );
    integer.rejects(&["got Int"]);
    let string = Fixture::providers(
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
        sink,
        MOCK,
        MOCK,
    );
    let string_errors = string.upstream();
    assert!(
        string_errors
            .iter()
            .any(|error| error.contains("expected String, got Int")),
        "{string_errors:#?}"
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: mock.keys.Key.Reference = base.x }",
    );
    let annotation = f.upstream();
    assert!(
        !annotation.is_empty(),
        "named annotation unexpectedly passed"
    );
    eprintln!("unregistered reference source: {MOCK}{source}");
    eprintln!("unregistered reference sink: {MOCK}{sink}");
    eprintln!("consumer validate before invalid remedies: {consumer:#?}");
    eprintln!("as mock.keys.Key.Reference: {conversion:#?}");
    eprintln!("annotate x: mock.keys.Key.Reference: {annotation:#?}");
    eprintln!("annotate x: Int, consumer: {:#?}", integer.validate());
    eprintln!("annotate x: String, producer: {string_errors:#?}");
}

#[test]
fn issue_4377_r30_export_boundary_errors_even_when_core_annotation_cannot_satisfy_sink() {
    let sink = "exports { result: mock.test.Code = up.x }";
    for expression in ["r.name", "r.vpc_id"] {
        let source = source_resource(VPC, expression);
        let f = Fixture::providers(&source, sink, AWS, MOCK);
        f.rejects(&["cannot be checked", "x: String"]);
        f.lsp_rejects(&["cannot be checked", "x: String"]);

        let annotated = Fixture::providers(
            &format!("{VPC}exports {{ x: mock.test.Code = {expression} }}"),
            sink,
            AWS,
            MOCK,
        );
        let annotation_errors = annotated.upstream();
        assert!(
            annotation_errors
                .iter()
                .any(|error| error.contains("unknown custom type 'mock.test.Code'")),
            "{annotation_errors:#?}"
        );
        let string = Fixture::providers(
            &format!("{VPC}exports {{ x: String = {expression} }}"),
            sink,
            AWS,
            MOCK,
        );
        string.rejects(&["expected mock.test.Code, got String"]);
        let converted = Fixture::providers(
            &source,
            "exports { result: mock.test.Code = up.x as mock.test.Code }",
            AWS,
            MOCK,
        );
        let conversion_errors = converted.validate();
        assert!(
            conversion_errors
                .iter()
                .any(|error| error.contains("conversion is not supported at this position")),
            "{conversion_errors:#?}"
        );
        let with_provider = Fixture::providers(&source, sink, AWS, BOTH);
        with_provider.rejects(&["expected mock.test.Code"]);
        eprintln!("row 30 boundary producer: {AWS}{source}");
        eprintln!("row 30 boundary consumer: {MOCK}{sink}");
        eprintln!("consumer validate: {:#?}", f.validate());
        eprintln!("annotate x: mock.test.Code, producer: {annotation_errors:#?}");
        eprintln!("annotate x: String, consumer: {:#?}", string.validate());
        eprintln!("conversion in exports: {conversion_errors:#?}");
        eprintln!(
            "add provider aws, consumer: {:#?}",
            with_provider.validate()
        );

        let reference = Fixture::providers(
            &source,
            "mock.test.reference { name = 'sink' key = up.x }",
            AWS,
            MOCK,
        );
        let sentence = "annotate the upstream export: `x: String = ...`";
        reference.rejects(&[sentence]);
        reference.lsp_rejects(&[sentence]);
        write(
            &reference.up,
            "exports.crn",
            &format!("{VPC}exports {{ x: String = {expression} }}"),
        );
        reference.passes();
    }
}

#[test]
fn issue_4377_value_dependent_lookup_already_fails_upstream() {
    let f = Fixture::new(
        &export("lookup({ a = 'code-1' }, 'a', 'code-0')"),
        CODE_SINK,
    );
    let diagnostics = f.upstream();
    eprintln!("unannotated lookup producer validate: {diagnostics:#?}");
    assert!(
        diagnostics
            .iter()
            .any(|d| d.contains("type annotation required")),
        "{diagnostics:#?}"
    );
    let consumer = f.validate();
    assert!(
        consumer
            .iter()
            .any(|d| d.contains("cannot be checked") && d.contains("x: String")),
        "{consumer:#?}"
    );
    let fixed = Fixture::new(
        "exports { x: mock.test.Code = lookup({ a = 'code-1' }, 'a', 'code-0') }",
        CODE_SINK,
    );
    fixed.passes();
}

#[test]
fn issue_4377_no_projection_conversion_export_measurement() {
    let f = Fixture::new("exports { x = 'code-1' as mock.test.Code }", STR_SINK);
    let upstream = f.upstream();
    eprintln!("NoProjection upstream validate: {upstream:#?}");
    eprintln!("NoProjection consumer validate: {:#?}", f.validate());
    assert!(
        upstream.iter().any(|d| d.contains("conversion")),
        "{upstream:#?}"
    );
    assert!(f.validate().is_empty(), "{:?}", f.validate());
    let integer = Fixture::new("exports { x = 'code-1' as mock.test.Code }", INT_SINK);
    eprintln!(
        "NoProjection consumer Int validate: {:#?}",
        integer.validate()
    );
    assert!(
        integer
            .validate()
            .iter()
            .any(|d| d.contains("cannot be checked") && d.contains("x: Int")),
        "{:?}",
        integer.validate()
    );
    assert!(
        integer
            .lsp("sinks.crn")
            .iter()
            .any(|d| d.message.contains("cannot be checked"))
    );
    let annotated = Fixture::new(
        "exports { x: mock.test.Code = 'code-1' as mock.test.Code }",
        CODE_SINK,
    );
    assert!(
        annotated
            .upstream()
            .iter()
            .any(|d| d.contains("conversion is not supported at this position")),
        "{:?}",
        annotated.upstream()
    );
}

#[test]
fn issue_4377_enum_sink_annotation_and_remedy() {
    let mut f = Fixture::providers(
        &export("'east'"),
        "provider aws { region = up.x }",
        BOTH,
        MOCK,
    );
    f.down_providers = BOTH.into();
    let sentence =
        "annotate the upstream export and use its enum value: `x: aws.Region = aws.Region.east`";
    f.rejects(&[sentence]);
    f.lsp_rejects(&[sentence]);
    write(
        &f.up,
        "exports.crn",
        "exports { x: aws.Region = aws.Region.east }",
    );
    f.passes();
}

#[test]
fn issue_4377_all_assignment_sinks_share_inferred_policy() {
    for sink in [
        STR_SINK,
        "provider aws { count = up.x }",
        "exports { result: String = up.x }",
        "attributes { result: String = up.x }",
        "let m = use { source = '../module' }\nlet instance = m { value = up.x }",
    ] {
        let up = if sink.contains("count") {
            export("'wrong'")
        } else {
            export("5")
        };
        let mut f = Fixture::providers(
            &up,
            sink,
            BOTH,
            if sink.contains("provider aws") {
                MOCK
            } else {
                BOTH
            },
        );
        f.down_providers = BOTH.into();
        let module = f.temp.path().join("module");
        std::fs::create_dir(&module).unwrap();
        write(&module, "arguments.crn", "arguments { value: String }");
        f.rejects(&["up.x", "expected", "got"]);
    }
}

#[test]
fn issue_4377_inferred_shape_gates() {
    for (expr, sink, detail) in [
        (
            "5",
            "for item in up.x { mock.example.consumer { plain = item } }",
            "is inferred as",
        ),
        (
            "['a']",
            "mock.example.consumer { plain = up.x['bad'] }",
            "subscript",
        ),
        (
            "{ a = 'b' }",
            "mock.example.consumer { plain = up.x[0] }",
            "subscript",
        ),
        (
            "['a']",
            "mock.example.consumer { plain = up.x.foo }",
            "struct",
        ),
    ] {
        let f = Fixture::new(&export(expr), sink);
        f.rejects(&["up.x", detail]);
        f.lsp_rejects(&["up.x", detail]);
    }
}

#[test]
fn issue_4377_lsp_unchecked_string_exception_and_errors() {
    let up = "let base = upstream_state { source = '../base' }\nexports { x = base.x }";
    Fixture::new(up, STR_SINK).passes();
    Fixture::new(up, INT_SINK).lsp_rejects(&["up.x", "cannot be checked", "x: Int"]);
    Fixture::providers(&source_resource(VPC, "r.name"), CODE_SINK, AWS, MOCK).lsp_rejects(&[
        "up.x",
        "cannot be checked",
        "code = up.x as mock.test.Code",
    ]);
}

macro_rules! lsp_mismatch {
    ($name:ident, $up:expr, $sink:expr, [$($part:expr),+]) => {
        #[test] fn $name() { Fixture::new(&$up, $sink).lsp_mismatch(&[$($part),+]); }
    };
}
macro_rules! lsp_reject {
    ($name:ident, $up:expr, $sink:expr, [$($part:expr),+]) => {
        #[test] fn $name() { Fixture::new(&$up, $sink).lsp_rejects(&[$($part),+]); }
    };
}
reject!(
    issue_4377_r23_length_to_string,
    export("length(['a'])"),
    STR_SINK,
    ["expected String, got Int", "up.x"]
);
reject!(
    issue_4377_r22_lower_to_identity,
    export("lower('CODE-1')"),
    CODE_SINK,
    ["annotate", "x: mock.test.Code"]
);
reject!(
    issue_4377_forwarded_attribute_requires_as,
    source_resource("let r = mock.test.resource { name = 'code-1' }\n", "r.name"),
    CODE_SINK,
    ["code = up.x as mock.test.Code"]
);
reject!(
    issue_4377_forwarded_alias_requires_as,
    source_resource(
        "let r = mock.test.resource { name = 'code-1' }\nlet alias = r.name\n",
        "alias"
    ),
    CODE_SINK,
    ["code = up.x as mock.test.Code"]
);
reject!(
    issue_4377_forwarded_map_item_requires_as,
    source_resource(VPC, "r.tags['Name']"),
    CODE_SINK,
    ["code = up.x as mock.test.Code"]
);
reject!(
    issue_4377_forwarded_list_item_requires_as,
    source_resource(
        "let r = mock.test.resource { name = 'code-1' }\n",
        "[r.name]"
    ),
    "mock.test.coded { name = 'sink' code = up.x[0] }",
    ["up.x[0] as mock.test.Code"]
);
reject!(
    issue_4377_constructed_list_item_requires_list_annotation,
    export("['code-1']"),
    "mock.test.coded { name = 'sink' code = up.x[0] }",
    ["annotate", "x: list(mock.test.Code)"]
);
reject!(
    issue_4377_constructed_map_item_requires_map_annotation,
    export("{ a = 'code-1' }"),
    "mock.test.coded { name = 'sink' code = up.x.a }",
    ["annotate", "x: map(mock.test.Code)"]
);
lsp_mismatch!(
    issue_4377_lsp_r01_int_to_string,
    export("5"),
    STR_SINK,
    ["expected String, got Int", "up.x"]
);
lsp_reject!(
    issue_4377_lsp_r04_constructed_string_to_identity,
    export("'code-1'"),
    CODE_SINK,
    ["annotate", "x: mock.test.Code"]
);
lsp_mismatch!(
    issue_4377_lsp_r09_field_to_int,
    export("{ a = 'b' }"),
    "mock.iam.Role { role_name = 'sink' max_session_duration = up.x.a }",
    ["expected Int, got String", "up.x.a"]
);
lsp_mismatch!(
    issue_4377_lsp_r13_attributes_identity_mismatch,
    source_resource(VPC, "r.cidr_block"),
    "attributes { result: aws.ec2.Vpc.Id = up.x }",
    ["expected aws.ec2.Vpc.Id, got Ipv4Cidr"]
);
lsp_reject!(
    issue_4377_lsp_r15_exports_identity_mismatch,
    source_resource(SUBNET, "r.subnet_id"),
    "exports { result: aws.ec2.Vpc.Id = up.x }",
    ["expected aws.ec2.Vpc.Id, got aws.ec2.Subnet.Id"]
);
lsp_mismatch!(
    issue_4377_lsp_r18_subscript_identity_mismatch,
    source_resource(SUBNET, "[r.subnet_id]"),
    "aws.ec2.SecurityGroup { name = 'sink' vpc_id = up.x[0] }",
    ["expected aws.ec2.Vpc.Id, got aws.ec2.Subnet.Id"]
);
lsp_reject!(
    issue_4377_lsp_r20_field_on_identity,
    source_resource(VPC, "r.vpc_id"),
    "aws.ec2.SecurityGroup { name = 'sink' vpc_id = up.x.foo }",
    ["up.x", "struct"]
);
lsp_mismatch!(
    issue_4377_lsp_r31_declared_string_baseline,
    "exports { x: String = 'code-1' }",
    CODE_SINK,
    ["expected mock.test.Code, got String"]
);
fn module_fixture(up: &str, ty: &str) -> Fixture {
    let f = Fixture::new(
        up,
        "let m = use { source = '../module' }\nlet instance = m { value = up.x }",
    );
    let module = f.temp.path().join("module");
    std::fs::create_dir(&module).unwrap();
    write(
        &module,
        "arguments.crn",
        &format!("arguments {{ value: {ty} }}"),
    );
    f
}
fn configuration_fixture() -> Fixture {
    let mut f = Fixture::providers(
        &export("'wrong'"),
        "provider aws { count = up.x }",
        BOTH,
        MOCK,
    );
    f.down_providers = BOTH.into();
    f
}
#[test]
fn issue_4377_module_argument_sink() {
    module_fixture(&export("5"), "String").rejects(&["expected String, got Int", "up.x"]);
}
#[test]
fn issue_4377_provider_configuration_sink() {
    configuration_fixture().rejects(&["expected Int, got String", "up.x"]);
}
reject!(
    issue_4377_annotated_attribute_sink,
    export("5"),
    "attributes { result: String = up.x }",
    ["expected String, got Int", "up.x"]
);
reject!(
    issue_4377_annotated_export_sink,
    export("5"),
    "exports { result: String = up.x }",
    ["expected String, got Int", "up.x"]
);
#[test]
fn issue_4377_lsp_module_argument_sink() {
    module_fixture(&export("'code-1'"), "mock.test.Code")
        .lsp_rejects(&["annotate", "x: mock.test.Code"]);
}
#[test]
fn issue_4377_lsp_provider_configuration_sink() {
    configuration_fixture().lsp_rejects(&["expected Int, got String", "up.x"]);
}
macro_rules! shape {
    ($cli:ident, $lsp:ident, $expr:expr, $sink:expr, $detail:expr) => {
        reject!($cli, export($expr), $sink, ["up.x", $detail]);
        lsp_reject!($lsp, export($expr), $sink, ["up.x", $detail]);
    };
}
shape!(
    issue_4377_for_scalar_shape,
    issue_4377_lsp_for_scalar_shape,
    "5",
    "for item in up.x { mock.example.consumer { plain = item } }",
    "is inferred as"
);
shape!(
    issue_4377_list_string_subscript_shape,
    issue_4377_lsp_list_string_subscript_shape,
    "['a']",
    "mock.example.consumer { plain = up.x['bad'] }",
    "subscript"
);
shape!(
    issue_4377_map_integer_subscript_shape,
    issue_4377_lsp_map_integer_subscript_shape,
    "{ a = 'b' }",
    "mock.example.consumer { plain = up.x[0] }",
    "subscript"
);
shape!(
    issue_4377_list_field_shape,
    issue_4377_lsp_list_field_shape,
    "['a']",
    "mock.example.consumer { plain = up.x.foo }",
    "struct"
);
fn reexport_fixture(ty: &str, value: &str) -> Fixture {
    let f = Fixture::new(
        "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
        &format!("exports {{ result: {ty} = up.x }}"),
    );
    write(
        &f.temp.path().join("base"),
        "exports.crn",
        &format!("exports {{ x: {ty} = {value} }}"),
    );
    f
}
macro_rules! unchecked {
    ($cli:ident, $lsp:ident, $ty:expr, $value:expr) => {
        #[test]
        fn $cli() {
            reexport_fixture($ty, $value).rejects(&[
                "up.x",
                "cannot be checked",
                &format!(
                    "x: {}",
                    if $ty == "mock.test.Code" {
                        "String"
                    } else {
                        $ty
                    }
                ),
            ]);
        }
        #[test]
        fn $lsp() {
            reexport_fixture($ty, $value).lsp_rejects(&[
                "up.x",
                "cannot be checked",
                &format!(
                    "x: {}",
                    if $ty == "mock.test.Code" {
                        "String"
                    } else {
                        $ty
                    }
                ),
            ]);
        }
    };
}
unchecked!(
    issue_4377_unchecked_int_sink,
    issue_4377_lsp_unchecked_int_sink,
    "Int",
    "5"
);
unchecked!(
    issue_4377_unchecked_float_sink,
    issue_4377_lsp_unchecked_float_sink,
    "Float",
    "1.5"
);
unchecked!(
    issue_4377_unchecked_bool_sink,
    issue_4377_lsp_unchecked_bool_sink,
    "Bool",
    "true"
);
unchecked!(
    issue_4377_unchecked_list_sink,
    issue_4377_lsp_unchecked_list_sink,
    "list(String)",
    "['a']"
);
unchecked!(
    issue_4377_unchecked_map_sink,
    issue_4377_lsp_unchecked_map_sink,
    "map(String)",
    "{ a = 'b' }"
);
unchecked!(
    issue_4377_unchecked_struct_sink,
    issue_4377_lsp_unchecked_struct_sink,
    "struct { a: String }",
    "{ a = 'b' }"
);
unchecked!(
    issue_4377_unchecked_identity_sink,
    issue_4377_lsp_unchecked_identity_sink,
    "mock.test.Code",
    "'code-1'"
);
#[test]
fn issue_4377_unchecked_plain_string_exception() {
    Fixture::new(
        "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
        STR_SINK,
    )
    .passes();
}
#[test]
fn issue_4377_r30_inferred_identity_to_named_sink() {
    Fixture::providers(&source_resource(VPC, "r.vpc_id"), CODE_SINK, AWS, MOCK)
        .rejects(&["cannot be checked", "code = up.x as mock.test.Code"]);
}
#[test]
fn issue_4377_r30_declared_identity_to_named_sink() {
    Fixture::providers(
        &format!("{VPC}exports {{ x: aws.ec2.Vpc.Id = r.vpc_id }}"),
        CODE_SINK,
        AWS,
        MOCK,
    )
    .rejects(&["cannot be checked", "code = up.x as mock.test.Code"]);
}
#[test]
fn issue_4377_r30_unknown_int_attribute_to_int_sink() {
    Fixture::providers(&source_resource(VPC, "r.number"), INT_SINK, AWS, MOCK)
        .rejects(&["cannot be checked", "x: Int"]);
}
#[test]
fn issue_4377_lsp_r30_missing_provider() {
    Fixture::providers(&source_resource(VPC, "r.name"), CODE_SINK, AWS, MOCK)
        .lsp_rejects(&["cannot be checked", "code = up.x as mock.test.Code"]);
}

#[test]
fn issue_4377_lsp_annotation_at_attributes_sink_is_an_error() {
    Fixture::new(
        &export("'code-1'"),
        "attributes { result: mock.test.Code = up.x }",
    )
    .lsp_rejects(&["up.x", "annotate", "x: mock.test.Code"]);
}

#[test]
fn issue_4377_lsp_unchecked_at_attributes_sink_is_an_error() {
    Fixture::new(
        "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
        "attributes { result: Int = up.x }",
    )
    .lsp_rejects(&["up.x", "cannot be checked", "x: Int"]);
}

#[test]
fn issue_4377_r30_core_sink_annotation_remedies_use_only_consumer_types() {
    for (expression, annotation) in [
        ("r.number", "Int"),
        ("r.active", "Bool"),
        ("r.ratio", "Float"),
        ("r.strings", "list(String)"),
        ("r.tags", "map(String)"),
        ("r.details", "struct { a: String }"),
    ] {
        let sink = format!("exports {{ result: {annotation} = up.x }}");
        let f = Fixture::providers(&source_resource(VPC, expression), &sink, AWS, MOCK);
        let sentence = format!("annotate the upstream export: `x: {annotation} = ...`");
        f.rejects(&[&sentence]);
        f.lsp_rejects(&[&sentence]);
        write(
            &f.up,
            "exports.crn",
            &format!("{VPC}exports {{ x: {annotation} = {expression} }}"),
        );
        f.passes();
    }
}

#[test]
fn issue_4377_reexport_of_unnameable_identity_advises_exact_consumer_conversion() {
    let f = Fixture::providers(
        "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
        CODE_SINK,
        AWS,
        MOCK,
    );
    write(
        &f.temp.path().join("base"),
        "exports.crn",
        &format!("provider aws {{}}\n{VPC}exports {{ x: aws.ec2.Vpc.Id = r.vpc_id }}"),
    );
    f.rejects(&["cannot be checked", "code = up.x as mock.test.Code"]);
    f.lsp_rejects(&["cannot be checked", "code = up.x as mock.test.Code"]);
    write(
        &f.down,
        "sinks.crn",
        "mock.test.coded { name = 'sink' code = up.x as mock.test.Code }",
    );
    f.passes();
}

#[test]
fn issue_4377_r30_projection_errors_even_when_core_annotation_is_rejected() {
    let f = Fixture::providers(
        &format!("{VPC}exports {{ x = r.projection }}"),
        "mock.iam.Role { role_name = 'sink' max_session_duration = up.x.value }",
        AWS,
        MOCK,
    );
    f.rejects(&["cannot be checked", "x: struct { value: Int }"]);
    f.lsp_rejects(&["cannot be checked", "x: struct { value: Int }"]);
    write(
        &f.up,
        "exports.crn",
        &format!("{VPC}exports {{ x: struct {{ value: Int }} = r.projection }}"),
    );
    let upstream = f.upstream();
    assert!(
        upstream
            .iter()
            .any(|d| d.contains("expected Struct(anonymous), got Struct(Projection)")),
        "{upstream:#?}"
    );
    eprintln!("projection annotation rejected upstream: {upstream:#?}");
    write(
        &f.up,
        "exports.crn",
        &format!("{VPC}exports {{ x: struct {{ value: Int }} = {{ value = r.number }} }}"),
    );
    f.passes();
}

#[test]
fn issue_4377_unchecked_collection_element_uses_the_assignment_policy() {
    let f = Fixture::providers(
        "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
        "fn take(value: Int): Int { value }\nfor item in up.x { mock.iam.Role { role_name = 'sink' max_session_duration = take(item) } }",
        MOCK,
        MOCK,
    );
    write(
        &f.temp.path().join("base"),
        "exports.crn",
        "exports { x: list(Int) = [5] }",
    );
    f.rejects(&["cannot be checked", "x: list(Int)"]);
    f.lsp_rejects(&["cannot be checked", "x: list(Int)"]);
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: list(Int) = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_unchecked_literal_union_annotation_is_not_a_passing_remedy() {
    let f = reexport_fixture("'dev' | 'prod'", "'dev'");
    assert!(f.upstream().is_empty());
    let consumer = f.validate();
    eprintln!("literal-union consumer validate: {consumer:#?}");
    assert!(
        consumer
            .iter()
            .any(|d| d.contains("cannot be checked") && d.contains("x: String")),
        "{consumer:#?}"
    );
    f.lsp_rejects(&["cannot be checked", "x: String"]);
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    assert!(f.upstream().is_empty());
    let core = f.validate();
    eprintln!("literal-union core String annotation, consumer: {core:#?}");
    assert!(
        core.iter().any(|d| d.contains("expected 'dev' | 'prod'")),
        "{core:#?}"
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: 'dev' | 'prod' = base.x }",
    );
    let annotated = f.upstream();
    eprintln!("literal-union annotated mid validate: {annotated:#?}");
    assert!(
        annotated.iter().any(
            |diagnostic| diagnostic.contains("expected 'dev' | 'prod', got resource reference")
        ),
        "{annotated:#?}"
    );
}

#[test]
fn issue_4377_reexport_inside_a_collection_requires_the_same_core_annotation() {
    let f = Fixture::providers(
        "let base = upstream_state { source = '../base' }\nexports { x = [base.x] }",
        "exports { result: list(Int) = up.x }",
        MOCK,
        MOCK,
    );
    f.rejects(&["cannot be checked", "x: list(Int)"]);
    f.lsp_rejects(&["cannot be checked", "x: list(Int)"]);
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: list(Int) = [base.x] }",
    );
    f.passes();
}
