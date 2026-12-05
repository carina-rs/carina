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
                        "regions",
                        AttributeType::union({
                            let region = AttributeType::enum_(
                                TypeIdentity::new(Some("aws"), Vec::<String>::new(), "Region"),
                                Some(vec!["east".into(), "west".into()]),
                                Vec::new(),
                                None,
                                None,
                            );
                            vec![region.clone(), AttributeType::list(region)]
                        }),
                    )
                    .build(),
                )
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
                ("label".into(), AttributeType::string()),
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
        assert!(line.contains("up."), "wrong owner: {line:?}: {found:#?}");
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
    let consumer = f.validate();
    assert!(
        consumer.iter().any(|d| d.contains("cannot be checked")
            && d.contains("upstream inference failed")
            && !d.contains("annotate")),
        "{consumer:#?}"
    );
    assert!(
        !consumer
            .join("\n")
            .contains("collection element types disagree")
    );
    assert!(
        f.lsp("sinks.crn")
            .iter()
            .any(|d| d.message.contains("upstream inference failed"))
    );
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
    ["up.x", "is inferred as", "reads it as a struct"]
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
        consumer.iter().any(|d| d.contains("cannot be checked")
            && d.contains("upstream inference failed")
            && !d.contains("annotate")),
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
        consumer.iter().any(|d| d.contains("cannot be checked")
            && d.contains("prohibited secret")
            && !d.contains("annotate")),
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
        ("String", "'text'"),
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
            let plain = Fixture::providers(&up, STR_SINK, AWS, MOCK);
            plain.rejects(&[
                "cannot be checked",
                "annotate the upstream export: `x: String = ...`",
            ]);
            write(
                &plain.up,
                "exports.crn",
                &format!("{VPC}exports {{ x: String = {expr} }}"),
            );
            plain.passes();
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
        f.rejects(&["cannot be checked"]);
        f.lsp_rejects(&["cannot be checked"]);
        assert!(!f.validate().join("\n").contains("annotate"));
        assert!(
            !f.lsp("sinks.crn")
                .iter()
                .any(|d| d.message.contains("annotate"))
        );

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
            .any(|d| d.contains("cannot be checked") && !d.contains("annotate")),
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
    assert!(
        f.validate()
            .iter()
            .any(|d| d.contains("cannot be checked") && d.contains("no metadata type projection")),
        "{:?}",
        f.validate()
    );
    assert!(
        f.lsp("sinks.crn")
            .iter()
            .any(|d| d.message.contains("cannot be checked"))
    );
    let integer = Fixture::new("exports { x = 'code-1' as mock.test.Code }", INT_SINK);
    eprintln!(
        "NoProjection consumer Int validate: {:#?}",
        integer.validate()
    );
    assert!(
        integer
            .validate()
            .iter()
            .any(|d| d.contains("cannot be checked") && !d.contains("annotate")),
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
    for (expr, sink, cli_detail, lsp_detail) in [
        (
            "5",
            "for item in up.x { mock.example.consumer { plain = item } }",
            "requires a list iterable",
            "is inferred as",
        ),
        (
            "['a']",
            "mock.example.consumer { plain = up.x['bad'] }",
            "integer subscript",
            "subscript",
        ),
        (
            "{ a = 'b' }",
            "mock.example.consumer { plain = up.x[0] }",
            "string subscript",
            "subscript",
        ),
        (
            "['a']",
            "mock.example.consumer { plain = up.x.foo }",
            "reads it as a struct",
            "struct",
        ),
    ] {
        let f = Fixture::new(&export(expr), sink);
        f.rejects(&["up.x", cli_detail]);
        f.lsp_rejects(&["up.x", lsp_detail]);
    }
}

#[test]
fn issue_4377_lsp_unchecked_string_and_other_sinks_are_errors() {
    let up = "let base = upstream_state { source = '../base' }\nexports { x = base.x }";
    review1_reexport("exports { x = 'text' }", STR_SINK).lsp_rejects(&[
        "up.x",
        "cannot be checked",
        "x: String",
    ]);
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
    configuration_fixture().lsp_mismatch(&["expected Int, got String", "up.x"]);
}
macro_rules! shape {
    ($cli:ident, $lsp:ident, $expr:expr, $sink:expr, $cli_detail:expr, $lsp_detail:expr) => {
        reject!($cli, export($expr), $sink, ["up.x", $cli_detail]);
        lsp_reject!($lsp, export($expr), $sink, ["up.x", $lsp_detail]);
    };
}
shape!(
    issue_4377_for_scalar_shape,
    issue_4377_lsp_for_scalar_shape,
    "5",
    "for item in up.x { mock.example.consumer { plain = item } }",
    "requires a list iterable",
    "is inferred as"
);
shape!(
    issue_4377_list_string_subscript_shape,
    issue_4377_lsp_list_string_subscript_shape,
    "['a']",
    "mock.example.consumer { plain = up.x['bad'] }",
    "integer subscript",
    "subscript"
);
shape!(
    issue_4377_map_integer_subscript_shape,
    issue_4377_lsp_map_integer_subscript_shape,
    "{ a = 'b' }",
    "mock.example.consumer { plain = up.x[0] }",
    "string subscript",
    "subscript"
);
shape!(
    issue_4377_list_field_shape,
    issue_4377_lsp_list_field_shape,
    "['a']",
    "mock.example.consumer { plain = up.x.foo }",
    "reads it as a struct",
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
            let f = reexport_fixture($ty, $value);
            f.rejects(&["up.x", "cannot be checked"]);
            let messages = f.validate().join("\n");
            if $ty == "mock.test.Code" {
                assert!(!messages.contains("annotate"), "{messages}");
            } else {
                assert!(messages.contains(&format!("x: {}", $ty)), "{messages}");
            }
        }
        #[test]
        fn $lsp() {
            let f = reexport_fixture($ty, $value);
            f.lsp_rejects(&["up.x", "cannot be checked"]);
            let messages = f
                .lsp("sinks.crn")
                .iter()
                .map(|d| d.message.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if $ty == "mock.test.Code" {
                assert!(!messages.contains("annotate"), "{messages}");
            } else {
                assert!(messages.contains(&format!("x: {}", $ty)), "{messages}");
            }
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
fn issue_4377_unchecked_plain_string_requires_mid_annotation() {
    let f = review1_reexport("exports { x = 'text' }", STR_SINK);
    let advice = "annotate the re-exporting export: `x: String = ...`";
    f.rejects(&["up.x", "cannot be checked", advice]);
    f.lsp_rejects(&["up.x", "cannot be checked", advice]);
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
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
    f.rejects(&["cannot be checked"]);
    f.lsp_rejects(&["cannot be checked"]);
    assert!(!f.validate().join("\n").contains("annotate"));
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
            .any(|d| d.contains("cannot be checked") && !d.contains("annotate")),
        "{consumer:#?}"
    );
    f.lsp_rejects(&["cannot be checked"]);
    assert!(
        !f.lsp("sinks.crn")
            .iter()
            .any(|d| d.message.contains("annotate"))
    );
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

fn review1_reexport(base: &str, sink: &str) -> Fixture {
    let f = Fixture::providers(
        "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
        sink,
        MOCK,
        MOCK,
    );
    write(&f.temp.path().join("base"), "exports.crn", base);
    f
}

macro_rules! review1_reexport_reject {
    ($name:ident, $base:expr, $sink:expr) => {
        #[test]
        fn $name() {
            let f = review1_reexport($base, $sink);
            f.rejects(&["up.x", "cannot be checked"]);
            f.lsp_rejects(&["up.x", "cannot be checked"]);
        }
    };
}
review1_reexport_reject!(
    issue_4377_review1_for_reexp_int,
    "exports { x = [1] }",
    "for v in up.x { mock.iam.Role { role_name = 's' max_session_duration = v } }"
);
review1_reexport_reject!(
    issue_4377_review1_for_map_reexp,
    "exports { x = { a = 1 } }",
    "for k, v in up.x { mock.iam.Role { role_name = k max_session_duration = v } }"
);
review1_reexport_reject!(
    issue_4377_review1_for_scalar_reexp,
    "exports { x = 5 }",
    "for v in up.x { mock.example.consumer { plain = 'k' } }"
);
review1_reexport_reject!(
    issue_4377_review1_join_reexp,
    "exports { x = 5 }",
    "mock.example.consumer { plain = join(',', up.x) }"
);
review1_reexport_reject!(
    issue_4377_review1_builtin_len,
    "exports { x = [1] }",
    "mock.iam.Role { role_name = 's' max_session_duration = length(up.x) }"
);

macro_rules! review1_derived_reject {
    ($name:ident, $sink:expr) => {
        #[test]
        fn $name() {
            let f = review1_reexport("exports { x = 5 }", $sink);
            f.rejects(&["up.x", "cannot be checked"]);
            let diagnostics = f.lsp("sinks.crn");
            assert_eq!(
                diagnostics
                    .iter()
                    .filter(
                        |d| d.message.contains("up.x") && d.message.contains("cannot be checked")
                    )
                    .count(),
                1,
                "{diagnostics:#?}"
            );
        }
    };
}
review1_derived_reject!(
    issue_4377_review1_derived_list_element,
    "for v in [up.x] { mock.iam.Role { role_name = 's' max_session_duration = v } }"
);
review1_derived_reject!(
    issue_4377_review1_derived_map_element,
    "let values = { a = up.x }\nfor k, v in values { mock.iam.Role { role_name = k max_session_duration = v } }"
);
review1_derived_reject!(
    issue_4377_review1_derived_subscript,
    "let values = [up.x]\nmock.iam.Role { role_name = 's' max_session_duration = values[0] }"
);

#[test]
fn issue_4377_review1_fwd_for() {
    let f = Fixture::providers(
        "let r = mock.example.consumer { plain = 'code-1' }\nexports { x = [r.plain] }",
        "for v in up.x { mock.test.coded { name = 'n' code = v } }",
        MOCK,
        MOCK,
    );
    f.rejects(&["up.x", "inferred type String", "code = v as mock.test.Code"]);
    f.lsp_rejects(&["up.x", "inferred type String", "code = v as mock.test.Code"]);
    write(
        &f.down,
        "sinks.crn",
        "for v in up.x { mock.test.coded { name = 'n' code = v as mock.test.Code } }",
    );
    f.passes();
}

#[test]
fn issue_4377_review1_mod_int_has_one_cause() {
    let f = review1_reexport(
        "exports { x = 5 }",
        "let m = use { source = '../module' }\nm { value = up.x }",
    );
    let module = f.temp.path().join("module");
    std::fs::create_dir(&module).unwrap();
    write(
        &module,
        "main.crn",
        "arguments { value: Int }\nmock.iam.Role { role_name = 's' max_session_duration = value }",
    );
    let messages = f.validate();
    assert_eq!(messages.len(), 1, "{messages:#?}");
    assert!(messages[0].contains("cannot be checked"), "{messages:#?}");
    assert_eq!(f.lsp("sinks.crn").len(), 1);
}

#[test]
fn issue_4377_review1_ufn_int_has_one_cause() {
    let f = review1_reexport(
        "exports { x = 5 }",
        "fn f(a: Int): Int { a }\nmock.iam.Role { role_name = 's' max_session_duration = f(up.x) }",
    );
    let messages = f.validate();
    assert_eq!(messages.len(), 1, "{messages:#?}");
    assert!(messages[0].contains("cannot be checked"), "{messages:#?}");
    assert_eq!(f.lsp("sinks.crn").len(), 1);
}

#[test]
fn issue_4377_review1_named_sink_has_no_false_core_advice() {
    for source in ["r.name", "r.vpc_id"] {
        let f = Fixture::providers(
            &source_resource(VPC, source),
            "exports { result: mock.test.Code = up.x }",
            AWS,
            MOCK,
        );
        f.rejects(&["cannot be checked"]);
        let messages = f.validate();
        assert!(!messages.join("\n").contains("annotate"), "{messages:#?}");
    }
    let f = reexport_fixture("'dev' | 'prod'", "'dev'");
    let messages = f.validate();
    assert!(
        messages.iter().any(|m| m.contains("cannot be checked")),
        "{messages:#?}"
    );
    assert!(!messages.join("\n").contains("annotate"), "{messages:#?}");
}

#[test]
fn issue_4377_review1_projection_has_no_false_partial_annotation() {
    let f = Fixture::providers(
        &source_resource(VPC, "r.projection"),
        "mock.iam.Role { role_name = 's' max_session_duration = up.x.value }",
        AWS,
        MOCK,
    );
    f.rejects(&["cannot be checked"]);
    let messages = f.validate();
    assert!(!messages.join("\n").contains("annotate"), "{messages:#?}");
}

#[test]
fn issue_4377_review1_empty_list_into_int_remains_pending() {
    let f = Fixture::providers("exports { x = [] }", INT_SINK, MOCK, MOCK);
    f.passes();
}

#[test]
fn issue_4377_review1_reexport_reason_is_rendered() {
    let f = review1_reexport("exports { x = 5 }", INT_SINK);
    f.rejects(&["re-export", "another upstream_state"]);
    f.lsp_rejects(&["re-export", "another upstream_state"]);
}

#[test]
fn issue_4377_review1_provider_reason_names_the_provider() {
    for expression in ["x = r.name", "x = r.vpc_id", "x: aws.ec2.Vpc.Id = r.vpc_id"] {
        let f = Fixture::providers(
            &format!("{VPC}exports {{ {expression} }}"),
            CODE_SINK,
            AWS,
            MOCK,
        );
        f.rejects(&["provider `aws`, which this configuration does not declare"]);
        f.lsp_rejects(&["provider `aws`, which this configuration does not declare"]);
    }
}

#[test]
fn issue_4377_review1_resource_prefix_is_not_doubled() {
    let f = review1_reexport(
        "exports { x = 5 }",
        "mock.example.consumer { plain = \"a-${up.x}\" }",
    );
    let messages = f.validate();
    assert!(!messages.is_empty());
    for message in messages {
        assert!(
            message.matches("mock.example.consumer.<pending>").count() <= 1,
            "{message}"
        );
    }
}

#[test]
fn issue_4377_review1_provider_local_references_keep_existing_scope() {
    for value in ["local_value", "r.plain"] {
        let mut f = Fixture::providers(
            "",
            &format!(
                "let r = mock.example.consumer {{ plain = 'wrong' }}\nlet local_value = r.plain\nprovider aws {{ count = {value} }}"
            ),
            BOTH,
            MOCK,
        );
        f.down_providers = BOTH.into();
        let messages = f.validate();
        assert!(messages.is_empty(), "{messages:#?}");
        assert!(f.lsp("sinks.crn").is_empty(), "{:#?}", f.lsp("sinks.crn"));
    }
}

#[test]
fn issue_4377_review1_provider_upstream_diagnostic_has_location() {
    let mut f = Fixture::providers(
        "exports { x = 'wrong' }",
        "provider aws { count = up.x }",
        BOTH,
        MOCK,
    );
    f.down_providers = BOTH.into();
    let messages = f.validate();
    assert_eq!(messages.len(), 1, "{messages:#?}");
    assert!(messages[0].contains("sinks.crn:1:"), "{messages:#?}");
}

#[test]
fn issue_4377_review1_string_boundaries_require_mid_annotation() {
    for sink in [
        STR_SINK,
        "mock.example.consumer { plain = upper(up.x) }",
        "mock.iam.Role { role_name = 's' max_session_duration = lookup({ a = 1 }, up.x, 0) }",
    ] {
        let f = review1_reexport("exports { x = 'a' }", sink);
        let advice = "annotate the re-exporting export: `x: String = ...`";
        f.rejects(&["cannot be checked", advice]);
        f.lsp_rejects(&["cannot be checked", advice]);
        write(
            &f.up,
            "exports.crn",
            "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
        );
        f.passes();
    }
}

#[test]
fn issue_4377_review1_nested_literal_conflict_has_no_false_annotation() {
    for (expression, target) in [
        ("[r.number, 1]", "list(String)"),
        ("{ a = r.number, b = 1 }", "map(String)"),
    ] {
        let f = Fixture::providers(
            &source_resource(VPC, expression),
            &format!("exports {{ result: {target} = up.x }}"),
            AWS,
            MOCK,
        );
        f.rejects(&["cannot be checked"]);
        let messages = f.validate().join("\n");
        assert!(!messages.contains("annotate"), "{messages}");
        f.lsp_rejects(&["cannot be checked"]);
        assert!(
            !f.lsp("sinks.crn")
                .iter()
                .any(|d| d.message.contains("annotate"))
        );
        write(
            &f.up,
            "exports.crn",
            &format!("{VPC}exports {{ x: {target} = {expression} }}"),
        );
        let producer = f.upstream();
        assert!(
            !producer.is_empty(),
            "the incompatible literal accepted {target}"
        );
    }
}

fn string_decision_interpolation(sink: &str) {
    for (base, annotation) in [
        ("exports { x = 'text' }", "String"),
        ("exports { x = 5 }", "Int"),
    ] {
        let f = review1_reexport(base, sink);
        let advice =
            "annotate the re-exporting export with its scalar type, e.g. `x: String = ...`";
        f.rejects(&["cannot be checked", advice]);
        f.lsp_rejects(&["cannot be checked", advice]);
        write(
            &f.up,
            "exports.crn",
            &format!(
                "let base = upstream_state {{ source = '../base' }}\nexports {{ x: {annotation} = base.x }}"
            ),
        );
        f.passes();
    }
}

#[test]
fn issue_4377_string_decision_interpolation_attribute() {
    string_decision_interpolation("mock.example.consumer { plain = \"a-${up.x}\" }");
}

#[test]
fn issue_4377_string_decision_interpolation_export() {
    string_decision_interpolation("exports { result = \"a-${up.x}\" }");
}

#[test]
fn issue_4377_string_decision_interpolation_let() {
    for sink in [
        "let value = \"a-${up.x}\"\nmock.example.consumer { plain = value }",
        "let value = \"a-${up.x}\"",
    ] {
        string_decision_interpolation(sink);
    }
}

#[test]
fn issue_4377_string_decision_module_string_boundary() {
    let f = review1_reexport(
        "exports { x = 'text' }",
        "let m = use { source = '../module' }\nm { value = up.x }",
    );
    let module = f.temp.path().join("module");
    std::fs::create_dir(&module).unwrap();
    write(
        &module,
        "main.crn",
        "arguments { value: String }\nmock.example.consumer { plain = \"a-${value}\" }",
    );
    let advice = "annotate the re-exporting export: `x: String = ...`";
    f.rejects(&["cannot be checked", advice]);
    f.lsp_rejects(&["cannot be checked", advice]);
    assert_eq!(f.validate().len(), 1);
    let lsp = f.lsp("sinks.crn");
    assert_eq!(lsp.len(), 1, "{lsp:#?}");
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_string_decision_function_string_boundary() {
    let f = review1_reexport(
        "exports { x = 'text' }",
        "fn f(value: String): String { \"a-${value}\" }\nmock.example.consumer { plain = f(up.x) }",
    );
    let advice = "annotate the re-exporting export: `x: String = ...`";
    f.rejects(&["cannot be checked", advice]);
    f.lsp_rejects(&["cannot be checked", advice]);
    assert_eq!(f.validate().len(), 1);
    let lsp = f.lsp("sinks.crn");
    assert_eq!(lsp.len(), 1, "{lsp:#?}");
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_string_decision_loop_string_sink() {
    let f = review1_reexport(
        "exports { x = 'text' }",
        "for v in [up.x] { mock.example.consumer { plain = v } }",
    );
    let advice = "annotate the re-exporting export: `x: String = ...`";
    f.rejects(&["cannot be checked", advice]);
    f.lsp_rejects(&["cannot be checked", advice]);
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_string_decision_provider_configuration() {
    for (value, annotation) in [("up.x", "String"), ("\"a-${up.x}\"", "String")] {
        let mut f = review1_reexport(
            "exports { x = 'text' }",
            &format!("provider aws {{ label = {value} }}"),
        );
        f.down_providers = BOTH.into();
        let advice = if value == "up.x" {
            format!("annotate the re-exporting export: `x: {annotation} = ...`")
        } else {
            "annotate the re-exporting export with its scalar type, e.g. `x: String = ...`".into()
        };
        f.rejects(&["cannot be checked", &advice]);
        f.lsp_rejects(&["cannot be checked", &advice]);
        write(
            &f.up,
            "exports.crn",
            &format!(
                "let base = upstream_state {{ source = '../base' }}\nexports {{ x: {annotation} = base.x }}"
            ),
        );
        f.passes();
    }
}

#[test]
fn issue_4377_string_decision_missing_provider_requires_core_annotation() {
    for definition in ["x = r.name", "x = r.vpc_id", "x: aws.ec2.Vpc.Id = r.vpc_id"] {
        let f = Fixture::providers(
            &format!("{VPC}exports {{ {definition} }}"),
            STR_SINK,
            AWS,
            MOCK,
        );
        let advice = "annotate the upstream export: `x: String = ...`";
        f.rejects(&["cannot be checked", "provider `aws`", advice]);
        f.lsp_rejects(&["cannot be checked", "provider `aws`", advice]);
        let expression = if definition.contains("r.name") {
            "r.name"
        } else {
            "r.vpc_id"
        };
        write(
            &f.up,
            "exports.crn",
            &format!("{VPC}exports {{ x: String = {expression} }}"),
        );
        f.passes();
    }
}

#[test]
fn issue_4377_string_decision_failed_inference_is_not_a_string() {
    let f = Fixture::new("exports { x = [true, 3] }", STR_SINK);
    assert!(!f.upstream().is_empty());
    let messages = f.validate();
    assert!(
        messages
            .iter()
            .any(|d| d.contains("cannot be checked") && d.contains("upstream inference failed")),
        "{messages:#?}"
    );
    assert!(
        f.lsp("sinks.crn")
            .iter()
            .any(|d| d.message.contains("cannot be checked"))
    );
}

#[test]
fn issue_4377_string_decision_lookup_requires_export_annotation() {
    let f = Fixture::new(
        "exports { x = lookup({ a = 'text' }, 'a', 'fallback') }",
        STR_SINK,
    );
    assert!(!f.upstream().is_empty());
    let messages = f.validate();
    assert!(
        messages
            .iter()
            .any(|d| d.contains("cannot be checked") && d.contains("upstream inference failed")),
        "{messages:#?}"
    );
    assert!(
        f.lsp("sinks.crn")
            .iter()
            .any(|d| d.message.contains("cannot be checked"))
    );
    write(
        &f.up,
        "exports.crn",
        "exports { x: String = lookup({ a = 'text' }, 'a', 'fallback') }",
    );
    f.passes();
}

#[test]
fn issue_4377_string_decision_known_string_and_scalar_controls() {
    for source in ["exports { x = 'text' }", "exports { x: String = 'text' }"] {
        Fixture::new(source, STR_SINK).passes();
        Fixture::new(source, "mock.example.consumer { plain = \"a-${up.x}\" }").passes();
    }
    for source in ["exports { x = 5 }", "exports { x: Int = 5 }"] {
        let f = Fixture::new(source, STR_SINK);
        f.rejects(&["expected String, got Int"]);
        f.lsp_mismatch(&["expected String, got Int"]);
        Fixture::new(source, "mock.example.consumer { plain = \"a-${up.x}\" }").passes();
    }
    for expression in ["r.name", "r.vpc_id"] {
        Fixture::new(&source_resource(VPC, expression), STR_SINK).passes();
    }
}

// Round 2: derived values keep their source; interpolation keeps lexical checks.
fn review2_mock(up: &str, down: &str) -> Fixture {
    Fixture::providers(up, down, MOCK, MOCK)
}
fn review2_diagnostic(f: &Fixture, parts: &[&str], severity: DiagnosticSeverity) {
    assert!(f.upstream().is_empty(), "producer: {:#?}", f.upstream());
    let cli = f.validate();
    assert_eq!(
        cli.iter()
            .filter(|d| parts
                .iter()
                .all(|p| d.to_lowercase().contains(&p.to_lowercase())))
            .count(),
        1,
        "CLI expected {parts:?}: {cli:#?}"
    );
    let lsp = f.lsp("sinks.crn");
    let found: Vec<_> = lsp
        .iter()
        .filter(|d| {
            parts
                .iter()
                .all(|p| d.message.to_lowercase().contains(&p.to_lowercase()))
        })
        .collect();
    assert_eq!(found.len(), 1, "LSP expected {parts:?}: {lsp:#?}");
    assert_eq!(found[0].severity, Some(severity), "{lsp:#?}");
    assert!(
        !cli.join("\n").contains("inference has not run"),
        "{cli:#?}"
    );
}
macro_rules! review2_missing_export {
    ($name:ident, $down:expr) => {
        #[test]
        fn $name() {
            let f = review2_mock("exports { x = 'text' }", $down);
            review2_diagnostic(
                &f,
                &["upstream_state `up` does not export `nope`"],
                if $down.starts_with("exports") {
                    DiagnosticSeverity::ERROR
                } else {
                    DiagnosticSeverity::WARNING
                },
            );
        }
    };
}
review2_missing_export!(
    issue_4377_review2_interpolation_missing_export_attribute,
    "mock.example.consumer { plain = \"p-${up.nope}\" }"
);
review2_missing_export!(
    issue_4377_review2_interpolation_missing_export_export,
    "exports { e = \"p-${up.nope}\" }"
);
review2_missing_export!(
    issue_4377_review2_interpolation_missing_export_map,
    "mock.example.consumer { nested = { a = \"p-${up.nope}\" } }"
);
review2_missing_export!(
    issue_4377_review2_interpolation_missing_export_function_argument,
    "fn f(x: String): String { x }\nmock.example.consumer { plain = f(\"p-${up.nope}\") }"
);
review2_missing_export!(
    issue_4377_review2_interpolation_missing_export_arithmetic,
    "let r = mock.iam.Role { role_name = 'r' max_session_duration = 1 }\nmock.example.consumer { plain = \"n-${r.max_session_duration + up.nope}\" }"
);
#[test]
fn issue_4377_review2_interpolation_missing_export_module_argument() {
    let f = review2_mock(
        "exports { x = 'text' }",
        "let m = use { source = '../module' }\nm { value = \"p-${up.nope}\" }",
    );
    let module = f.temp.path().join("module");
    std::fs::create_dir(&module).unwrap();
    write(
        &module,
        "main.crn",
        "arguments { value: String }\nmock.example.consumer { plain = value }",
    );
    review2_diagnostic(
        &f,
        &["upstream_state `up` does not export `nope`"],
        DiagnosticSeverity::ERROR,
    );
}
macro_rules! review2_missing_local {
    ($name:ident, $down:expr, $field:literal $(,$extra:literal)*) => {
        #[test]
        fn $name() {
            let f = review2_mock("exports { x = 'text' }", &format!("let r = mock.test.resource {{ name = 'r' }}\n{}", $down));
            review2_diagnostic(&f, &["unknown attribute", $field $(,$extra)*], if $down.starts_with("exports") || !$down.contains("\"${r.") {DiagnosticSeverity::ERROR} else {DiagnosticSeverity::WARNING});
        }
    };
}
review2_missing_local!(
    issue_4377_review2_interpolation_missing_resource_attribute,
    "mock.example.consumer { plain = \"x ${r.nope}\" }",
    "nope"
);
review2_missing_local!(
    issue_4377_review2_interpolation_missing_resource_map,
    "mock.example.consumer { nested = { a = \"x ${r.nope}\" } }",
    "nope"
);
review2_missing_local!(
    issue_4377_review2_interpolation_missing_resource_list,
    "mock.example.consumer { list = [\"x ${r.nope}\"] }",
    "nope"
);
review2_missing_local!(
    issue_4377_review2_interpolation_missing_resource_loop,
    "for (i, v) in [1] { mock.example.consumer { plain = \"x ${r.nope}\" } }",
    "nope"
);
review2_missing_local!(
    issue_4377_review2_interpolation_missing_resource_sole,
    "mock.example.consumer { plain = \"${r.nam}\" }",
    "nam",
    "Did you mean"
);
#[test]
fn issue_4377_review2_interpolation_missing_resource_secret() {
    let f = review2_mock(
        "exports {x='text'}",
        "let r = mock.test.resource { name = 'r' }\nmock.test.resource { name = 's' password = secret(\"x ${r.nope}\") }",
    );
    assert!(
        f.validate()
            .iter()
            .any(|d| d.contains("invalid value inside secret(...)")),
        "{:#?}",
        f.validate()
    );
    assert!(
        f.lsp("sinks.crn")
            .iter()
            .any(|d| d.message.contains("inside secret")),
        "{:#?}",
        f.lsp("sinks.crn")
    );
}
review2_missing_local!(
    issue_4377_review2_interpolation_missing_resource_export,
    "exports { e = \"x ${r.nope}\" }",
    "nope"
);
#[test]
fn issue_4377_review2_interpolation_multiple_invalid_accesses_match_main() {
    let f = review2_mock(
        "exports { x = 'text' }",
        "let r = mock.test.resource { name = 'r' }\nmock.example.consumer { plain = \"x ${r.lifecycle_configuration.zzz} ${r.rules[0].q}\" }",
    );
    review2_diagnostic(
        &f,
        &["unknown attribute `lifecycle_configuration.zzz` on `r`"],
        DiagnosticSeverity::ERROR,
    );
    assert_eq!(f.validate().len(), 1);
    assert_eq!(f.lsp("sinks.crn").len(), 1);
}

#[test]
fn issue_4377_review2_interpolation_multiple_missing_exports() {
    let f = review2_mock(
        "exports { x = 'text' }",
        "mock.example.consumer { plain = \"${up.nope}-${up.missing}\" }",
    );
    for field in ["nope", "missing"] {
        review2_diagnostic(
            &f,
            &[&format!("upstream_state `up` does not export `{field}`")],
            DiagnosticSeverity::WARNING,
        );
    }
    assert_eq!(f.validate().len(), 2, "{:#?}", f.validate());
}
macro_rules! review2_local_collection {
    ($name:ident,$down:expr) => {
        #[test]
        fn $name() {
            review2_mock("exports { x = 'text' }", $down).passes();
        }
    };
}
review2_local_collection!(
    issue_4377_review2_local_list_interpolation_matches_main,
    "let l = ['a','b']\nmock.example.consumer { plain = \"${l} a\" }"
);
review2_local_collection!(
    issue_4377_review2_local_map_interpolation_matches_main,
    "let m = { a = 'b' }\nmock.example.consumer { plain = \"x ${m}\" }"
);
review2_local_collection!(
    issue_4377_review2_resource_list_interpolation_matches_main,
    "let r = mock.example.consumer { list = ['a'] }\nmock.example.consumer { plain = \"x ${r.list}\" }"
);
review2_local_collection!(
    issue_4377_review2_function_list_interpolation_matches_main,
    "fn g(x: list(String)): String { \"a-${x}\" }\nmock.example.consumer { plain = g(['a']) }"
);
#[test]
fn issue_4377_review2_unresolved_parameter_type_is_reported_once() {
    let f = review2_mock(
        "exports { x = 'text' }",
        "fn g(x: mock.Unknown): String { \"${x}-${x}\" }\nmock.example.consumer { plain = g('a') }",
    );
    let cli = f.validate();
    assert_eq!(
        cli.iter().filter(|d| d.contains("mock.Unknown")).count(),
        1,
        "{cli:#?}"
    );
}
const REVIEW2_KNOWN: &str = "exports { ni = [1,2] mi = { a = 1 } n = 5 }";
macro_rules! review2_builtin {
    ($name:ident,$down:expr) => {
        #[test]
        fn $name() {
            let f = review2_mock(REVIEW2_KNOWN, $down);
            review2_diagnostic(
                &f,
                &["expected", "String", "Int"],
                DiagnosticSeverity::WARNING,
            );
            assert_eq!(f.validate().len(), 1, "{:#?}", f.validate());
        }
    };
}
review2_builtin!(
    issue_4377_review2_values_result_retains_inferred_type,
    "mock.example.consumer { list = values(up.mi) }"
);
review2_builtin!(
    issue_4377_review2_concat_result_retains_inferred_type,
    "mock.example.consumer { list = concat(up.ni, ['a']) }"
);
review2_builtin!(
    issue_4377_review2_lookup_result_retains_inferred_type,
    "mock.example.consumer { plain = lookup(up.mi, 'a', 0) }"
);
review2_builtin!(
    issue_4377_review2_min_result_retains_inferred_type,
    "mock.example.consumer { plain = min(up.n, 3) }"
);
#[test]
fn issue_4377_review2_unchecked_union_struct_has_one_cause() {
    let f = review1_reexport(
        "exports { x = 'text' }",
        "mock.test.resource { name = 'a' choice = { value = up.x } }",
    );
    let cli = f.validate();
    assert_eq!(cli.len(), 1, "{cli:#?}");
    review2_diagnostic(
        &f,
        &["cannot be checked", "re-exports"],
        DiagnosticSeverity::ERROR,
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}
#[test]
fn issue_4377_review2_inferred_union_struct_has_one_cause() {
    let f = review2_mock(
        "exports { x = 1 }",
        "mock.test.resource { name = 'a' choice = { value = up.x } }",
    );
    assert_eq!(f.validate().len(), 1, "{:#?}", f.validate());
    review2_diagnostic(
        &f,
        &["expected String, got Int"],
        DiagnosticSeverity::WARNING,
    );
}
#[test]
fn issue_4377_review2_unavailable_resource_schema_rejects_upstream() {
    let f = Fixture::providers(
        "let base = upstream_state { source = '../base' }\nexports { x = base.x }",
        "aws.s3.Bucket { bucket_name = up.x }",
        MOCK,
        MOCK,
    );
    review2_diagnostic(
        &f,
        &["cannot be checked", "no type schema for that sink"],
        DiagnosticSeverity::ERROR,
    );
}
#[test]
fn issue_4377_review2_secret_upstream_reason_and_remedy() {
    let f = review1_reexport(
        "exports { x = 'text' }",
        "mock.test.resource { name = 'a' password = secret(up.x) }",
    );
    review2_diagnostic(
        &f,
        &["cannot be checked", "re-exports", "x: String"],
        DiagnosticSeverity::ERROR,
    );
    assert!(
        !f.validate()
            .join("\n")
            .contains("invalid value inside secret")
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}
#[test]
fn issue_4377_review2_interpolation_scalar_annotation_remedy() {
    let f = review1_reexport(
        "exports { x = 'text' }",
        "mock.example.consumer { plain = \"a-${up.x}\" }",
    );
    review2_diagnostic(
        &f,
        &["cannot be checked", "x: String = ..."],
        DiagnosticSeverity::ERROR,
    );
    assert!(!f.validate().join("\n").contains("x: String | Int"));
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}
#[test]
fn issue_4377_review2_selected_map_annotation_remedy() {
    let f = review1_reexport(
        "exports { m = { a = 'text' } }",
        "mock.example.consumer { plain = up.m.a }",
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { m = base.m }",
    );
    review2_diagnostic(
        &f,
        &["cannot be checked", "m: map(String) = ..."],
        DiagnosticSeverity::ERROR,
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { m: map(String) = base.m }",
    );
    f.passes();
}
#[test]
fn issue_4377_review2_iterable_annotation_remedy() {
    let f = review1_reexport(
        "exports { l = ['text'] }",
        "for v in up.l { mock.example.consumer { plain = v } }",
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { l = base.l }",
    );
    review2_diagnostic(
        &f,
        &["cannot be checked", "l: list(String) = ..."],
        DiagnosticSeverity::ERROR,
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { l: list(String) = base.l }",
    );
    f.passes();
}
#[test]
fn issue_4377_review2_lookup_annotation_remedy() {
    let f = review1_reexport(
        "exports { m = { a = 'text' } }",
        "mock.example.consumer { plain = lookup(up.m, 'a', 'fallback') }",
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { m = base.m }",
    );
    review2_diagnostic(
        &f,
        &["cannot be checked", "m: map(String) = ..."],
        DiagnosticSeverity::ERROR,
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { m: map(String) = base.m }",
    );
    f.passes();
}
#[test]
fn issue_4377_review2_shape_diagnostics_keep_location_and_hint() {
    for (source, origin) in [
        ("exports { x: list(String) = ['a'] }", "declared"),
        ("exports { x = ['a'] }", "inferred"),
    ] {
        let f = review2_mock(
            source,
            "mock.example.consumer { plain = \"${up.x.foo}-${up.x.bar}\" }",
        );
        let cli = f.validate();
        let lsp = f.lsp("sinks.crn");
        assert_eq!(cli.len(), 2, "{cli:#?}");
        for field in ["foo", "bar"] {
            let parts = [
                format!("is {origin} as `list(String)`"),
                format!("`.{field}` reads it as a struct"),
                "iterate the list with `for x in up.x`".into(),
            ];
            assert_eq!(
                cli.iter()
                    .filter(|d| parts
                        .iter()
                        .all(|p| d.to_lowercase().contains(&p.to_lowercase()))
                        && d.contains("sinks.crn:1:"))
                    .count(),
                1,
                "{cli:#?}"
            );
            assert_eq!(
                lsp.iter()
                    .filter(|d| parts
                        .iter()
                        .all(|p| d.message.to_lowercase().contains(&p.to_lowercase())))
                    .count(),
                1,
                "{lsp:#?}"
            );
        }
    }
}

#[test]
fn issue_4377_review2_computable_map_result_and_annotation_control() {
    let f = review2_mock(
        "exports { rows = [{ a = 'text' }] }",
        "mock.example.consumer { list = map('.a', up.rows) }",
    );
    f.passes();
    write(
        &f.up,
        "exports.crn",
        "let rows = [{ a = 'text' }]\nexports { result: list(String) = map('.a', rows) }",
    );
    write(
        &f.down,
        "sinks.crn",
        "mock.example.consumer { list = up.result }",
    );
    f.passes();
}

#[test]
fn issue_4377_review2_direct_shape_diagnostic_keeps_location_and_hint() {
    for (source, origin) in [
        ("exports { x: list(String) = ['a'] }", "declared"),
        ("exports { x = ['a'] }", "inferred"),
    ] {
        let f = review2_mock(source, "mock.example.consumer { plain = up.x.foo }");
        let cli = f.validate();
        let lsp = f.lsp("sinks.crn");
        assert_eq!(cli.len(), 1, "{cli:#?}");
        assert_eq!(lsp.len(), 1, "{lsp:#?}");
        for part in [
            format!("is {origin} as `list(String)`"),
            "`.foo` reads it as a struct".into(),
            "iterate the list with `for x in up.x`".into(),
        ] {
            assert!(cli[0].contains(&part), "{cli:#?}");
            assert_eq!(
                lsp.iter().filter(|d| d.message.contains(&part)).count(),
                1,
                "{lsp:#?}"
            );
        }
        assert!(cli[0].contains("sinks.crn:1:"), "{cli:#?}");
    }
}

#[test]
fn issue_4377_review2_computed_collection_has_no_scalar_annotation_advice() {
    let f = review2_mock(
        "exports { rows = [{ a = 'text' }] }",
        "mock.iam.Role { role_name = 'a' max_session_duration = map('.a', up.rows) }",
    );
    review2_diagnostic(
        &f,
        &["expected Int", "got List<String>"],
        DiagnosticSeverity::WARNING,
    );
    for message in f
        .validate()
        .into_iter()
        .chain(f.lsp("sinks.crn").into_iter().map(|d| d.message))
    {
        assert!(!message.contains("result: Int"), "{message}");
    }
}

#[test]
fn issue_4377_review2_arithmetic_does_not_prove_unchecked_input() {
    let f = review1_reexport(
        "exports { x = 5 }",
        "mock.iam.Role { role_name = 'a' max_session_duration = up.x + 1 }",
    );
    review2_diagnostic(
        &f,
        &["cannot be checked", "re-exports"],
        DiagnosticSeverity::ERROR,
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: Int = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_review2_provider_builtin_result_keeps_upstream_type() {
    let mut f = Fixture::providers(
        "exports { n = 5 }",
        "provider aws { label = min(up.n, 3) }",
        BOTH,
        MOCK,
    );
    f.down_providers = BOTH.into();
    review2_diagnostic(
        &f,
        &["expected String, got Int"],
        DiagnosticSeverity::WARNING,
    );
}

#[test]
fn issue_4377_review2_builtin_results_prove_typed_function_arguments() {
    for (ty, expression) in [
        ("list(Int)", "values(up.mi)"),
        ("list(Int)", "concat(up.ni, [3])"),
        ("Int", "lookup(up.mi, 'a', 0)"),
        ("Int", "min(up.n, 3)"),
    ] {
        review2_mock(REVIEW2_KNOWN,&format!("fn f(v: {ty}): String {{ 'ok' }}\nmock.example.consumer {{ plain = f({expression}) }}")).passes();
    }
}

#[test]
fn issue_4377_review2_lookup_default_type_is_part_of_result() {
    let f = review2_mock(
        REVIEW2_KNOWN,
        "mock.iam.Role { role_name = 'a' max_session_duration = lookup(up.mi, 'missing', 'fallback') }",
    );
    review2_diagnostic(&f, &["expected Int", "String"], DiagnosticSeverity::WARNING);
    write(
        &f.down,
        "sinks.crn",
        "mock.iam.Role { role_name = 'a' max_session_duration = lookup(up.mi, 'missing', 0) }",
    );
    f.passes();
}

#[test]
fn issue_4377_review2_optional_missing_export_interpolation_keeps_main() {
    review2_mock(
        "exports { x = 'text' }",
        "mock.example.consumer { plain = \"p-${up.nope ?? 'fallback'}\" }",
    )
    .passes();
}

#[test]
fn issue_4377_review2_provider_secret_lookup_keeps_reason_and_masks_key() {
    let mut f = review1_reexport(
        "exports { x = { 'private-key-4377' = 'text' } }",
        "provider aws { label = secret(up.x['private-key-4377']) }",
    );
    f.down_providers = BOTH.into();
    f.rejects(&["cannot be checked", "re-exports"]);
    for message in f
        .validate()
        .into_iter()
        .chain(f.lsp("sinks.crn").into_iter().map(|d| d.message))
    {
        assert!(!message.contains("private-key-4377"), "{message}");
    }
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: map(String) = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_review2_lookup_resource_prefix_is_not_doubled() {
    let f = review2_mock(
        "exports { x = 'text' }",
        "mock.example.consumer { plain = \"p-${up.nope}\" }",
    );
    let messages = f.validate();
    assert!(!messages.is_empty());
    for message in messages {
        assert_eq!(
            message.matches("mock.example.consumer.<pending>").count(),
            1,
            "{message}"
        );
    }
}

#[test]
fn issue_4377_review2_interpolation_reference_failure_precedes_shape_as_on_main() {
    let f = review2_mock(
        "exports { x: list(String) = ['a'] }",
        "let r = mock.test.resource { name = 'r' }\nmock.example.consumer { plain = \"${up.x.foo}-${r.nope}\" }",
    );
    review2_diagnostic(
        &f,
        &["unknown attribute", "nope"],
        DiagnosticSeverity::ERROR,
    );
    assert_eq!(f.validate().len(), 1);
    let diagnostics = f.lsp("sinks.crn");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
}

#[test]
fn issue_4377_review2_provider_secret_missing_export_masks_lookup() {
    let mut f = review2_mock(
        "exports { x = 'text' }",
        "provider aws { label = secret(up.private_4377) }",
    );
    f.down_providers = BOTH.into();
    f.passes();
    for message in f
        .validate()
        .into_iter()
        .chain(f.lsp("sinks.crn").into_iter().map(|d| d.message))
    {
        assert!(!message.contains("private_4377"), "{message}");
    }
}

#[test]
fn issue_4377_review2_optional_lookup_does_not_hide_required_arithmetic_reference() {
    let f = review2_mock(
        "exports { x = 'text' }",
        "mock.example.consumer { plain = \"p-${up.nope + 1 ?? 5}\" }",
    );
    review2_diagnostic(
        &f,
        &["upstream_state `up` does not export `nope`"],
        DiagnosticSeverity::WARNING,
    );
}

#[test]
fn issue_4377_review2_single_reference_interpolation_keeps_export_identity_check() {
    for (value, ty, sink) in [
        (
            "code-1",
            "mock.test.Code",
            r#"mock.test.coded { name = 'sink' code = "${up.x}" }"#,
        ),
        (
            "vpc-1",
            "aws.ec2.Vpc.Id",
            r#"aws.ec2.SecurityGroup { name = 'sink' vpc_id = "${up.x}" }"#,
        ),
        (
            "code-1",
            "mock.test.Code",
            r#"fn f(v: mock.test.Code): String { 'ok' }
mock.example.consumer { plain = f("${up.x}") }"#,
        ),
        (
            "vpc-1",
            "aws.ec2.Vpc.Id",
            r#"fn f(v: aws.ec2.Vpc.Id): String { 'ok' }
mock.example.consumer { plain = f("${up.x}") }"#,
        ),
    ] {
        let f = Fixture::new(&format!("exports {{ x = '{value}' }}"), sink);
        review2_diagnostic(
            &f,
            &["inferred type String", "annotate", ty],
            DiagnosticSeverity::ERROR,
        );
        write(
            &f.up,
            "exports.crn",
            &format!("exports {{ x: {ty} = '{value}' }}"),
        );
        f.passes();
    }
}

#[test]
fn issue_4377_review2_untyped_function_parameter_checks_upstream_before_declared_return() {
    let f = review1_reexport(
        "exports { x = 'text' }",
        "fn f(a): Int { 1 }\nmock.iam.Role { role_name = 'sink' max_session_duration = f(up.x) }",
    );
    review2_diagnostic(
        &f,
        &["cannot be checked", "re-exports"],
        DiagnosticSeverity::ERROR,
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}

const INTERPOLATED_RULE_LITERAL: &str = r#"
mock.test.resource {
  name = 'sink'
  rules = [{
    action = 'allow'
    conditions = [{ value = "arn:mock:iam::${up.accounts.registry_dev}:root" }]
  }]
}
"#;
const INTERPOLATED_RULE_BLOCK: &str = r#"
mock.test.resource {
  name = 'sink'
  rule {
    action = 'allow'
    condition { value = "arn:mock:iam::${up.accounts.registry_dev}:root" }
  }
}
"#;
const DECLARED_INTERPOLATED_ACCOUNTS: &str =
    "exports { accounts: map(mock.test.Code) = { registry_dev = 'code-1' } }";
const INFERRED_INTERPOLATED_ACCOUNTS: &str = "exports { accounts = { registry_dev = 'code-1' } }";

#[test]
fn issue_4377_review2_derived_literal_declared_map_interpolation() {
    review2_mock(DECLARED_INTERPOLATED_ACCOUNTS, INTERPOLATED_RULE_LITERAL).passes();
}

#[test]
fn issue_4377_review2_derived_literal_inferred_map_interpolation() {
    review2_mock(INFERRED_INTERPOLATED_ACCOUNTS, INTERPOLATED_RULE_LITERAL).passes();
}

#[test]
fn issue_4377_review2_derived_block_declared_map_interpolation() {
    review2_mock(DECLARED_INTERPOLATED_ACCOUNTS, INTERPOLATED_RULE_BLOCK).passes();
}

#[test]
fn issue_4377_review2_derived_block_inferred_map_interpolation() {
    review2_mock(INFERRED_INTERPOLATED_ACCOUNTS, INTERPOLATED_RULE_BLOCK).passes();
}

#[test]
fn issue_4377_review2_derived_interpolation_lsp_parity() {
    for upstream in [
        DECLARED_INTERPOLATED_ACCOUNTS,
        INFERRED_INTERPOLATED_ACCOUNTS,
    ] {
        for sink in [INTERPOLATED_RULE_LITERAL, INTERPOLATED_RULE_BLOCK] {
            let f = review2_mock(upstream, sink);
            assert!(f.upstream().is_empty(), "{:#?}", f.upstream());
            let lsp = f.lsp("sinks.crn");
            assert!(
                lsp.is_empty(),
                "upstream: {upstream}\nsink: {sink}\n{lsp:#?}"
            );
            assert!(f.validate().is_empty(), "{:#?}", f.validate());
        }
    }
}

#[test]
fn issue_4377_review2_derived_interpolation_keeps_builtin_result_ancestry() {
    let f = review2_mock(
        INFERRED_INTERPOLATED_ACCOUNTS,
        r#"mock.example.consumer {
  list = values({ a = length("arn:mock:iam::${up.accounts.registry_dev}:root") })
}"#,
    );
    review2_diagnostic(&f, &["expected String", "Int"], DiagnosticSeverity::WARNING);
}

#[test]
fn issue_4377_review2_derived_block_direct_inferred_export() {
    review2_mock(
        "exports { x = 'text' }",
        "mock.test.resource { name = 'sink' rule { action = 'allow' condition { value = up.x } } }",
    )
    .passes();
}

#[test]
fn issue_4377_review2_derived_block_unchecked_export_annotation_remedy() {
    let f = review1_reexport(
        "exports { x = 'text' }",
        "mock.test.resource { name = 'sink' rule { action = 'allow' condition { value = up.x } } }",
    );
    review2_diagnostic(
        &f,
        &[
            "re-exports",
            "annotate the re-exporting export",
            "x: String = ...",
        ],
        DiagnosticSeverity::ERROR,
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_review2_derived_interpolation_provider_sink_checks_result_type() {
    let mut f = review2_mock(
        INFERRED_INTERPOLATED_ACCOUNTS,
        r#"provider aws { count = "arn:mock:iam::${up.accounts.registry_dev}:root" }"#,
    );
    f.down_providers = BOTH.into();
    review2_diagnostic(&f, &["expected Int", "String"], DiagnosticSeverity::WARNING);
}

#[test]
fn issue_4377_review2_derived_concat_record_arguments() {
    review2_mock(
        INFERRED_INTERPOLATED_ACCOUNTS,
        r#"mock.test.resource {
  name = 'sink'
  rules = concat([
    { action = "arn:mock:iam::${up.accounts.registry_dev}:root" conditions = [{ value = 'x' }] },
  ], [{ action = 'allow' }])
}"#,
    )
    .passes();
}

#[test]
fn issue_4377_review2_derived_concat_empty_argument() {
    review2_mock(
        DECLARED_INTERPOLATED_ACCOUNTS,
        r#"mock.test.resource {
  name = 'sink'
  rules = concat([
    { action = "arn:mock:iam::${up.accounts.registry_dev}:root" conditions = [{ value = 'x' }] },
  ], [])
}"#,
    )
    .passes();
}

#[test]
fn issue_4377_review2_derived_values_record_argument_type() {
    let f = review2_mock(
        "exports { n = 5 }",
        "mock.example.consumer { list = values({ a = up.n b = 'text' }) }",
    );
    review2_diagnostic(&f, &["expected String", "Int"], DiagnosticSeverity::WARNING);
}

#[test]
fn issue_4377_review2_derived_values_record_results() {
    review2_mock(
        INFERRED_INTERPOLATED_ACCOUNTS,
        r#"mock.test.resource {
  name = 'sink'
  rules = values({
    a = { action = "arn:mock:iam::${up.accounts.registry_dev}:root" conditions = [{ value = 'x' }] }
    b = { action = 'allow' }
  })
}"#,
    )
    .passes();
}

#[test]
fn issue_4377_review2_derived_flatten_record_results() {
    review2_mock(
        INFERRED_INTERPOLATED_ACCOUNTS,
        r#"mock.test.resource {
  name = 'sink'
  rules = flatten([
    [{ action = "arn:mock:iam::${up.accounts.registry_dev}:root" conditions = [{ value = 'x' }] }],
    [{ action = 'allow' }],
  ])
}"#,
    )
    .passes();
}

#[test]
fn issue_4377_review2_derived_lookup_record_results() {
    review2_mock(
        INFERRED_INTERPOLATED_ACCOUNTS,
        r#"mock.test.resource {
  name = 'sink'
  rules = [lookup({
    a = { action = "arn:mock:iam::${up.accounts.registry_dev}:root" }
  }, 'a', { action = 'allow' })]
}"#,
    )
    .passes();
}

#[test]
fn issue_4377_review2_derived_interpolation_list_union() {
    Fixture::providers(
        "exports { x = 'ast' }",
        r#"aws.ec2.Vpc {
  name = 'sink'
  regions = ["e${up.x}"]
}"#,
        MOCK,
        BOTH,
    )
    .passes();
}

#[test]
fn issue_4377_review2_derived_join_checks_unchecked_list_element() {
    let f = review1_reexport(
        "exports { x = 'text' }",
        "mock.example.consumer { plain = join(',', [up.x]) }",
    );
    review2_diagnostic(
        &f,
        &[
            "re-exports",
            "annotate the re-exporting export `x` with a core type that describes its value",
        ],
        DiagnosticSeverity::ERROR,
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_review2_derived_concat_keeps_main_data_last_order() {
    review2_mock(
        "exports { x = 'text' }",
        "fn take(v: Int): Int { v }\nmock.iam.Role { role_name = 'sink' max_session_duration = take(concat(['text'], [5])[0]) }",
    ).passes();
}

#[test]
fn issue_4377_review2_derived_result_from_secret_argument_masks_source() {
    let f = review2_mock(
        "exports { private_key_4377 = 'a' }",
        "mock.iam.Role { role_name = 'sink' max_session_duration = lookup({ a = 'text' }, secret(up.private_key_4377), 'fallback') }",
    );
    assert!(f.upstream().is_empty());
    let cli = f.validate();
    let lsp = f.lsp("sinks.crn");
    assert!(!cli.is_empty(), "missing CLI mismatch");
    assert!(!lsp.is_empty(), "missing LSP mismatch");
    for message in cli.into_iter().chain(lsp.into_iter().map(|d| d.message)) {
        assert!(!message.contains("private_key_4377"), "{message}");
    }
}

// Round 3: the main reference walk owns lookups; upstream policy owns types.
fn review3_one_error(f: &Fixture, parts: &[&str]) {
    assert!(f.upstream().is_empty(), "{:#?}", f.upstream());
    let cli = f.validate();
    assert_eq!(cli.len(), 1, "CLI: {cli:#?}");
    assert!(parts.iter().all(|part| cli[0].contains(part)), "{cli:#?}");
    let lsp = f.lsp("sinks.crn");
    assert_eq!(lsp.len(), 1, "LSP: {lsp:#?}");
    assert!(
        parts.iter().all(|part| lsp[0].message.contains(part)),
        "{lsp:#?}"
    );
}

macro_rules! review3_coalesce_reexport {
    ($test:ident, $sink:expr, $ty:literal, $value:literal) => {
        #[test]
        fn $test() {
            let f = review1_reexport(concat!("exports { x = ", $value, " }"), $sink);
            review3_one_error(&f, &["cannot be checked", "re-export", concat!("x: ", $ty)]);
            write(
                &f.up,
                "exports.crn",
                concat!(
                    "let base = upstream_state { source = '../base' }\nexports { x: ",
                    $ty,
                    " = base.x }"
                ),
            );
            f.passes();
        }
    };
}
review3_coalesce_reexport!(
    issue_4377_review3_coalesce_string,
    "let r = mock.test.resource { name = 'r' }\nmock.example.consumer { plain = r.name ?? up.x }",
    "String",
    "'text'"
);
review3_coalesce_reexport!(
    issue_4377_review3_coalesce_int,
    "let role = mock.iam.Role { role_name = 'r' max_session_duration = 5 }\nmock.iam.Role { role_name = 'sink' max_session_duration = role.max_session_duration ?? up.x }",
    "Int",
    "5"
);
review3_coalesce_reexport!(
    issue_4377_review3_coalesce_export,
    "let r = mock.test.resource { name = 'r' }\nexports { y: String = r.name ?? up.x }",
    "String",
    "'text'"
);
review3_coalesce_reexport!(
    issue_4377_review3_coalesce_name,
    "let r = mock.test.resource { name = 'r' }\nmock.test.resource { name = (r.name ?? up.x) }",
    "String",
    "'text'"
);

#[test]
fn issue_4377_review3_coalesce_module_argument() {
    let f = review1_reexport(
        "exports { x = 'text' }",
        "let r = mock.test.resource { name = 'r' }\nlet mod = use { source = './mod' }\nlet inst = mod { a = r.name ?? up.x }",
    );
    std::fs::create_dir(f.down.join("mod")).unwrap();
    write(
        &f.down.join("mod"),
        "main.crn",
        "arguments { a: String }\nmock.example.consumer { plain = a }",
    );
    review3_one_error(&f, &["cannot be checked", "re-export", "x: String"]);
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: String = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_review3_coalesce_known_right_mismatch() {
    let f = review2_mock(
        "exports { x = 5 }",
        "let r = mock.test.resource { name = 'r' }\nmock.example.consumer { plain = r.name ?? up.x }",
    );
    review3_one_error(&f, &["Int", "String"]);
}

#[test]
fn issue_4377_review3_coalesce_known_left_mismatch() {
    let f = review2_mock(
        "exports { s = 'text' }",
        "mock.iam.Role { role_name = 'sink' max_session_duration = up.s ?? 3 }",
    );
    review3_one_error(&f, &["Int", "String"]);
}

#[test]
fn issue_4377_review3_for_scalar_has_one_cause() {
    let f = review2_mock(
        "exports { x = 'text' }",
        "for item in up.x { mock.test.resource { name = item } }",
    );
    review3_one_error(&f, &["String"]);
}

#[test]
fn issue_4377_review3_for_coalesce_scalar_has_one_cause() {
    let f = review2_mock(
        "exports { s = 'text' }",
        "for v in (up.s ?? []) { mock.test.resource { name = v } }",
    );
    review3_one_error(&f, &["String"]);
}

#[test]
fn issue_4377_review3_function_body_types_cli_lsp() {
    for (function, sink) in [
        ("fn f(a) { a }", "plain = f(up.s)"),
        ("fn f(a) { a }", "plain = f(up.d)"),
        ("fn f(a) { [a, a] }", "list = f(up.s)"),
        ("fn f(a) { { k = a } }", "nested = f(up.s)"),
        ("fn f(a) { \"x-${a}\" }", "plain = f(up.s)"),
        ("fn f(a) { upper(a) }", "plain = f(up.s)"),
        ("fn f(a) { join('-', a) }", "plain = f(up.l)"),
        ("fn f(a) { a }", "plain = up.s |> f()"),
        ("fn f(a: String) { \"x-${a}\" }", "plain = f(up.s)"),
    ] {
        review2_mock(
            "exports { s = 'text' d: String = 'text' l = ['a', 'b'] }",
            &format!("{function}\nmock.example.consumer {{ {sink} }}"),
        )
        .passes();
    }
    review2_mock("exports { s = 'text' }", "fn tag(a) { { Name = a, Env = 'x' } }\nmock.test.resource { name = 'sink' tags = tag(up.s) }").passes();
}

#[test]
fn issue_4377_review3_map_selector_cli_lsp() {
    for call in ["map(\".name\", up.ll)", "up.ll |> map(\".name\")"] {
        review2_mock(
            "exports { ll = [{ name = 'a' n = 'x' }, { name = 'b' n = 'y' }] }",
            &format!("mock.example.consumer {{ list = {call} }}"),
        )
        .passes();
    }
}

#[test]
fn issue_4377_review3_indeterminate_results_defer_cli_lsp() {
    for sink in [
        "mock.example.consumer { list = up.e }",
        "mock.example.consumer { nested = up.em }",
        "for v in up.e { mock.test.resource { name = v } }",
        "mock.example.consumer { plain = join('-', up.e) }",
        "mock.example.consumer { list = concat(up.e, ['a']) }",
        "mock.example.consumer { list = (up.e ?? []) }",
        "mock.example.consumer { list = map(up.selector, up.ll) }",
    ] {
        review2_mock(
            "exports { e = [] em = {} selector = '.name' ll = [{ name = 'a' }] }",
            sink,
        )
        .passes();
    }
}

#[test]
fn issue_4377_review3_map_iteration_advice_remedy() {
    let f = Fixture::providers(
        "let base = upstream_state { source = '../base' }\nexports { m = base.m }",
        "for k, v in up.m { mock.test.resource { name = k computed = v } }",
        MOCK,
        MOCK,
    );
    write(
        &f.temp.path().join("base"),
        "exports.crn",
        "exports { m = { key = 'text' } }",
    );
    review3_one_error(&f, &["m: map(String)"]);
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { m: map(String) = base.m }",
    );
    f.passes();
}

#[test]
fn issue_4377_review3_max_int_advice_remedy() {
    let f = review1_reexport(
        "exports { x = 5 }",
        "mock.iam.Role { role_name = 'sink' max_session_duration = max(up.x, 3) }",
    );
    review3_one_error(&f, &["x: Int"]);
    assert!(!f.validate().join("\n").contains("Int | Float | Int"));
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: Int = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_review3_length_list_advice_remedy() {
    let f = Fixture::providers(
        "let base = upstream_state { source = '../base' }\nexports { l = base.l }",
        "mock.iam.Role { role_name = 'sink' max_session_duration = length(up.l) }",
        MOCK,
        MOCK,
    );
    write(
        &f.temp.path().join("base"),
        "exports.crn",
        "exports { l = ['text'] }",
    );
    review3_one_error(&f, &["annotate the re-exporting export"]);
    assert!(
        !f.validate().join("\n").contains("l: String"),
        "length must not prescribe String for a list"
    );
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { l: list(String) = base.l }",
    );
    f.passes();
}

#[test]
fn issue_4377_review3_max_numeric_union_is_not_duplicated() {
    let f = review2_mock(
        "exports { x: Int | Float = 5 }",
        "mock.iam.Role { role_name = 'sink' max_session_duration = max(up.x, 3) }",
    );
    let cli = f.validate();
    assert!(!cli.is_empty(), "missing numeric union mismatch");
    assert!(!cli.join("\n").contains("Int | Float | Int"), "{cli:#?}");
    let lsp = f.lsp("sinks.crn");
    assert!(!lsp.is_empty());
    assert!(
        lsp.iter().all(|d| !d.message.contains("Int | Float | Int")),
        "{lsp:#?}"
    );
    write(&f.up, "exports.crn", "exports { x: Int = 5 }");
    f.passes();
}

#[test]
fn issue_4377_review3_map_computable_result_is_checked() {
    for call in ["map(\".n\", up.ll)", "up.ll |> map(\".n\")"] {
        let f = review2_mock(
            "exports { ll = [{ n = 5 }, { n = 6 }] }",
            &format!("mock.example.consumer {{ list = {call} }}"),
        );
        review3_one_error(&f, &["Int", "String"]);
    }
}

#[test]
fn issue_4377_review3_outer_known_builtin_result_checks_after_pending_input() {
    let f = review2_mock(
        "exports { selector = '.a' rows = [{ a = 'text' }] }",
        "mock.example.consumer { plain = length(map(up.selector, up.rows)) }",
    );
    f.rejects(&["expected String", "got Int"]);
    f.lsp_mismatch(&["expected String", "got Int"]);
}

#[test]
fn issue_4377_review3_computed_reference_failure_is_not_an_upstream_type_finding() {
    let f = review2_mock(
        "exports { mi = { a = 1 } }",
        "mock.example.consumer { plain = values(up.mi).foo }",
    );
    let cli = f.validate();
    assert_eq!(cli.len(), 1, "{cli:#?}");
    assert!(cli[0].contains("cannot apply access .foo"), "{cli:#?}");
    assert!(!cli[0].contains("cannot be checked"), "{cli:#?}");
    let diagnostics = f.lsp("sinks.crn");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0].message.contains("cannot apply access .foo"),
        "{diagnostics:#?}"
    );
}

#[test]
fn issue_4377_review3_untyped_parameter_advice_accepts_the_body_input_type() {
    let f = review1_reexport(
        "exports { x = ['text'] }",
        "fn f(a) { join(',', a) }\nmock.example.consumer { plain = f(up.x) }",
    );
    let cli = f.validate();
    assert_eq!(cli.len(), 1, "{cli:#?}");
    assert!(cli[0].contains("cannot be checked"), "{cli:#?}");
    assert!(
        cli[0].contains(
            "annotate the re-exporting export `x` with a core type that describes its value"
        ),
        "{cli:#?}"
    );
    assert!(!cli[0].contains("x: String"), "{cli:#?}");
    write(
        &f.up,
        "exports.crn",
        "let base = upstream_state { source = '../base' }\nexports { x: list(String) = base.x }",
    );
    f.passes();
}

#[test]
fn issue_4377_review3_called_untyped_body_reference_uses_argument_type() {
    let f = review2_mock(
        "exports { s = 'text' }",
        "fn f(a) { a.foo }\nmock.example.consumer { plain = f(up.s) }",
    );
    let cli = f.validate();
    assert_eq!(cli.len(), 1, "{cli:#?}");
    assert!(cli[0].contains("is inferred as `String`"), "{cli:#?}");
    assert!(cli[0].contains("`.foo` reads it as a struct"), "{cli:#?}");
    assert!(!cli[0].contains("cannot be checked"), "{cli:#?}");
    let diagnostics = f.lsp("sinks.crn");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0]
            .message
            .contains("`.foo` reads it as a struct"),
        "{diagnostics:#?}"
    );
}
