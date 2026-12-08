//! carina#4670: preserve enum identity across nested module arguments.

use super::*;
use carina_core::resource::CanonicalEnumValue;
use carina_core::schema::{DslTransform, TypeIdentity};

const ZONE_TYPE: &str = "aws.AvailabilityZone.ZoneName";
const IDENTIFIER: &str = "aws.AvailabilityZone.ZoneName.ap_northeast_1a";
const STRING: &str = "'ap-northeast-1a'";
const MODULE_FILES: [&str; 3] = ["main.crn", "outer/main.crn", "inner/main.crn"];

fn schemas() -> SchemaRegistry {
    // Match the host-side AWS schema: an open enum with a structural identity
    // and API/DSL transform. Guest custom validators are separate from schemas.
    let zone = AttributeType::enum_(
        TypeIdentity::from_schema_type("aws", "AvailabilityZone", "ZoneName"),
        None,
        vec![],
        None,
        Some(DslTransform::HyphenToUnderscore),
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "aws",
        ResourceSchema::new("ec2.Subnet")
            .attribute(AttributeSchema::required("vpc_id", AttributeType::string()).build())
            .attribute(AttributeSchema::required("cidr_block", AttributeType::string()).build())
            .attribute(AttributeSchema::required("availability_zone", zone).build())
            .validate()
            .expect("open availability-zone schema"),
    );
    schemas
}

fn fixture(actual: &str, argument_type: &str) -> TempDir {
    module_fixture(
        actual,
        argument_type,
        "aws.ec2.Subnet {\n  vpc_id = 'vpc-0123456789abcdef0'\n  cidr_block = '10.0.1.0/24'\n  availability_zone = az\n}\n",
    )
}

fn module_fixture(actual: &str, argument_type: &str, inner_resource: &str) -> TempDir {
    let fixture = tempfile::tempdir().expect("nested enum fixture");
    for directory in ["outer", "inner"] {
        std::fs::create_dir(fixture.path().join(directory)).unwrap();
    }
    for (path, source) in [
        ("providers.crn", "provider aws {}\n".to_string()),
        (
            "main.crn",
            format!("let outer = use {{ source = './outer' }}\nouter {{ az = {actual} }}\n"),
        ),
        (
            "outer/arguments.crn",
            format!("arguments {{ az: {argument_type} }}\n"),
        ),
        (
            "outer/main.crn",
            "let inner = use { source = '../inner' }\ninner { az = az }\n".to_string(),
        ),
        (
            "inner/arguments.crn",
            format!("arguments {{ az: {argument_type} }}\n"),
        ),
        ("inner/main.crn", inner_resource.to_string()),
    ] {
        std::fs::write(fixture.path().join(path), source).unwrap();
    }
    fixture
}

fn assert_valid_forwarding(actual: &str) {
    let fixture = fixture(actual, ZONE_TYPE);
    assert_valid_fixture(&fixture, schemas(), actual);
}

fn assert_valid_fixture(fixture: &TempDir, schemas: SchemaRegistry, actual: &str) {
    let cli = cli_diagnostics(factories_for(&schemas), fixture);
    let engine = engine_with_schemas(schemas);
    let lsp = MODULE_FILES.map(|file| (file, lsp_diagnostics(&engine, fixture, file)));
    assert!(
        cli.is_empty()
            && lsp.iter().all(|(_, diagnostics)| diagnostics
                .iter()
                .all(|diagnostic| diagnostic.severity != Some(DiagnosticSeverity::ERROR))),
        "nested enum forwarding must validate for {actual}; CLI={cli:#?}; LSP={lsp:#?}",
    );
    assert!(
        lsp.iter().all(|(_, diagnostics)| diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("was interpreted as"))),
        "valid forwarding must not offer enum-shadow hints: {lsp:#?}"
    );
}

#[test]
fn nested_enum_identifier_forwarding_validates_in_cli_and_lsp() {
    assert_valid_forwarding(IDENTIFIER);
}

#[tokio::test]
async fn nested_enum_identifier_forwarding_plans_with_mock_provider() {
    let fixture = fixture(IDENTIFIER, ZONE_TYPE);
    let runtime = carina_cli::test_support::TestCommandRuntime::new();
    carina_state::BackendLock::local_default()
        .save(&carina_core::paths::ResolvedPath::new(fixture.path()).unwrap())
        .expect("initialize local fixture backend");
    let changes = carina_cli::test_support::run_plan_with_factories(
        &runtime,
        fixture.path(),
        carina_cli::wiring::LoadedProviderFactory::for_test(factories_for(&schemas())),
    )
    .await
    .expect("nested enum identifier must plan with an injected provider");
    assert!(changes, "the inner subnet must produce a create effect");
}

#[test]
fn nested_enum_identifier_forwarding_to_a_different_argument_name_validates() {
    let fixture = fixture(IDENTIFIER, ZONE_TYPE);
    for (path, source) in [
        (
            "outer/main.crn",
            "let inner = use { source = '../inner' }\ninner { dom = az }\n".to_string(),
        ),
        (
            "inner/arguments.crn",
            format!("arguments {{ dom: {ZONE_TYPE} }}\n"),
        ),
        (
            "inner/main.crn",
            "aws.ec2.Subnet {\n  vpc_id = 'vpc-0123456789abcdef0'\n  cidr_block = '10.0.1.0/24'\n  availability_zone = dom\n}\n".to_string(),
        ),
    ] {
        std::fs::write(fixture.path().join(path), source).unwrap();
    }
    assert_valid_fixture(&fixture, schemas(), IDENTIFIER);
}

#[test]
fn nested_enum_string_forwarding_validates_in_cli_and_lsp() {
    assert_valid_forwarding(STRING);
}

#[test]
fn nested_closed_enum_forwarding_validates_with_a_member_named_argument() {
    let tenancy = AttributeType::enum_(
        TypeIdentity::from_schema_type("aws", "ec2.Vpc", "InstanceTenancy"),
        Some(vec!["default".to_string(), "dedicated".to_string()]),
        vec![],
        None,
        None,
    );
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "aws",
        ResourceSchema::new("ec2.Vpc")
            .attribute(AttributeSchema::required("cidr_block", AttributeType::string()).build())
            .attribute(AttributeSchema::required("instance_tenancy", tenancy).build())
            .validate()
            .expect("closed instance-tenancy schema"),
    );
    let actual = "aws.ec2.Vpc.InstanceTenancy.default";
    let fixture = module_fixture(
        actual,
        "aws.ec2.Vpc.InstanceTenancy",
        "aws.ec2.Vpc {\n  cidr_block = '10.0.0.0/16'\n  instance_tenancy = az\n}\n",
    );
    assert_valid_fixture(&fixture, schemas.clone(), actual);

    // A parameter named after a member remains a binding when forwarded.
    for (path, source) in [
        (
            "main.crn",
            format!("let outer = use {{ source = './outer' }}\nouter {{ default = {actual} }}\n"),
        ),
        (
            "outer/arguments.crn",
            "arguments { default: aws.ec2.Vpc.InstanceTenancy }\n".to_string(),
        ),
        (
            "outer/main.crn",
            "let inner = use { source = '../inner' }\ninner { default = default }\n".to_string(),
        ),
        (
            "inner/arguments.crn",
            "arguments { default: aws.ec2.Vpc.InstanceTenancy }\n".to_string(),
        ),
        (
            "inner/main.crn",
            "aws.ec2.Vpc {\n  cidr_block = '10.0.0.0/16'\n  instance_tenancy = default\n}\n"
                .to_string(),
        ),
    ] {
        std::fs::write(fixture.path().join(path), source).unwrap();
    }
    assert_valid_fixture(&fixture, schemas, actual);
}

#[test]
fn enum_argument_into_string_argument_keeps_both_original_mismatches() {
    let fixture = module_fixture(
        IDENTIFIER,
        ZONE_TYPE,
        "aws.ec2.Vpc {\n  cidr_block = '10.0.0.0/16'\n  tags = { Name = az, Interp = \"zone-${az}\" }\n}\n",
    );
    std::fs::write(
        fixture.path().join("inner/arguments.crn"),
        "arguments { az: String }\n",
    )
    .unwrap();
    let mut schemas = schemas();
    schemas.insert(
        "aws",
        ResourceSchema::new("ec2.Vpc")
            .attribute(AttributeSchema::required("cidr_block", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional("tags", AttributeType::map(AttributeType::string()))
                    .build(),
            )
            .validate()
            .unwrap(),
    );
    let cli = cli_diagnostics(factories_for(&schemas), &fixture);
    let located = message_multiset(cli.iter().map(|message| {
        message
            .strip_prefix(&format!("{}/", fixture.path().display()))
            .unwrap_or(message)
    }));
    let mismatch = "Type mismatch: expected String, got EnumIdentifier";
    assert_eq!(
        located,
        BTreeMap::from([
            (format!("outer/main.crn at line 2\n{mismatch}"), 1),
            (format!("inner/main.crn at line 3\n{mismatch}"), 1),
        ]),
        "an enum source must not gain a canonical String validation view: {cli:#?}",
    );
    let engine = engine_with_schemas(schemas);
    // Pre-existing LSP behavior filters module-call findings owned by another file.
    let lsp = MODULE_FILES.map(|file| (file, lsp_diagnostics(&engine, &fixture, file)));
    assert!(
        lsp.iter().all(|(_, diagnostics)| diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("was interpreted as"))),
        "String sinks must not offer enum-shadow hints: {lsp:#?}",
    );
    let inner_errors: Vec<_> = lsp[2]
        .1
        .iter()
        .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
        .map(|diagnostic| (diagnostic.range.start.line, diagnostic.message.as_str()))
        .collect();
    // Standalone inner analysis has no caller value; the base LSP path also reports no error.
    assert!(
        inner_errors.is_empty(),
        "inner/main.crn must retain its empty standalone error set: {inner_errors:#?}",
    );
}

#[test]
fn nested_enum_forwarding_to_a_different_enum_identity_keeps_mismatches() {
    let fixture = module_fixture(
        IDENTIFIER,
        ZONE_TYPE,
        "aws.ec2.Vpc {\n  cidr_block = '10.0.0.0/16'\n  instance_tenancy = az\n}\n",
    );
    std::fs::write(
        fixture.path().join("inner/arguments.crn"),
        "arguments { az: aws.ec2.Vpc.InstanceTenancy }\n",
    )
    .unwrap();
    let mut schemas = schemas();
    schemas.insert(
        "aws",
        ResourceSchema::new("ec2.Vpc")
            .attribute(AttributeSchema::required("cidr_block", AttributeType::string()).build())
            .attribute(
                AttributeSchema::required(
                    "instance_tenancy",
                    AttributeType::enum_(
                        TypeIdentity::from_schema_type("aws", "ec2.Vpc", "InstanceTenancy"),
                        Some(vec!["default".to_string(), "dedicated".to_string()]),
                        vec![],
                        None,
                        None,
                    ),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    let cli = cli_diagnostics(factories_for(&schemas), &fixture);
    let located = message_multiset(cli.iter().map(|message| {
        message
            .strip_prefix(&format!("{}/", fixture.path().display()))
            .unwrap_or(message)
    }));
    let mismatch = "module call 'inner (anonymous call)': argument 'az': cannot assign aws.AvailabilityZone.ZoneName to 'az': expected aws.ec2.Vpc.InstanceTenancy, got aws.AvailabilityZone.ZoneName (from az)";
    assert_eq!(
        located,
        BTreeMap::from([(format!("outer/main.crn at line 2\n{mismatch}"), 1)]),
        "different enum identities must retain the module-argument mismatch: {cli:#?}",
    );
    let engine = engine_with_schemas(schemas);
    let lsp = MODULE_FILES.map(|file| (file, lsp_diagnostics(&engine, &fixture, file)));
    assert!(
        cli.iter()
            .all(|message| !message.contains("was interpreted as"))
            && lsp.iter().all(|(_, diagnostics)| diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.message.contains("was interpreted as"))),
        "different enum identities must not offer enum-shadow hints: CLI={cli:#?}; LSP={lsp:#?}",
    );
}

#[test]
fn nested_closed_enum_dsl_alias_forwarding_reaches_canonical_inner_slot() {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "aws",
        ResourceSchema::new("ec2.FlowLog")
            .attribute(
                AttributeSchema::required(
                    "resource_type",
                    AttributeType::enum_(
                        TypeIdentity::from_schema_type("aws", "ec2.FlowLog", "ResourceType"),
                        Some(vec!["VPC".to_string()]),
                        vec![("VPC".to_string(), "vpc".to_string())],
                        None,
                        None,
                    ),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    let actual = "aws.ec2.FlowLog.ResourceType.vpc";
    let fixture = module_fixture(
        actual,
        "aws.ec2.FlowLog.ResourceType",
        "aws.ec2.FlowLog {\n  resource_type = az\n}\n",
    );
    assert_valid_fixture(&fixture, schemas.clone(), actual);
    let file = cli_validated_file(factories_for(&schemas), &fixture);
    let flow_log = file
        .iter_top_level_resources()
        .find(|resource| resource.id().resource_type == "ec2.FlowLog")
        .expect("expanded inner flow log");
    let attributes = flow_log.attributes();
    let Some(Value::Concrete(ConcreteValue::CanonicalEnum(canonical))) =
        attributes.get("resource_type")
    else {
        panic!("inner resource_type must be canonical: {attributes:?}");
    };
    assert_eq!(canonical.api_value(), "VPC");
    assert_eq!(
        canonical.identity(),
        &TypeIdentity::from_schema_type("aws", "ec2.FlowLog", "ResourceType"),
    );
}

fn inner_zone(actual: &str) -> CanonicalEnumValue {
    let fixture = fixture(actual, ZONE_TYPE);
    let file = cli_validated_file(factories_for(&schemas()), &fixture);
    let subnet = file
        .iter_top_level_resources()
        .find(|resource| resource.id().resource_type == "ec2.Subnet")
        .expect("expanded inner subnet");
    match subnet.attributes().get("availability_zone") {
        Some(Value::Concrete(ConcreteValue::CanonicalEnum(zone))) => zone.clone(),
        other => panic!("inner availability_zone must be canonical for {actual}: {other:?}"),
    }
}

#[test]
fn nested_enum_spellings_reach_the_same_canonical_inner_slot() {
    let identifier = inner_zone(IDENTIFIER);
    let string = inner_zone(STRING);
    assert_eq!(identifier, string);
    assert_eq!(identifier.api_value(), "ap-northeast-1a");
    assert_eq!(
        identifier.identity(),
        &TypeIdentity::from_schema_type("aws", "AvailabilityZone", "ZoneName"),
    );
}

#[test]
fn string_argument_into_open_enum_reports_type_mismatch_in_cli_and_lsp() {
    let fixture = fixture(STRING, "String");
    let schemas = schemas();
    let cli = cli_diagnostics(factories_for(&schemas), &fixture);
    let engine = engine_with_schemas(schemas);
    let lsp = MODULE_FILES.map(|file| (file, lsp_diagnostics(&engine, &fixture, file)));
    let inner = &lsp[2].1;
    let is_mismatch =
        |message: &str| message.contains("expected aws.AvailabilityZone.ZoneName, got String");
    assert!(
        cli.iter().any(|message| is_mismatch(message))
            && inner
                .iter()
                .any(|diagnostic| is_mismatch(&diagnostic.message))
            && cli
                .iter()
                .all(|message| !message.contains("was interpreted as"))
            && lsp.iter().all(|(_, diagnostics)| diagnostics
                .iter()
                .all(|diagnostic| { !diagnostic.message.contains("was interpreted as") })),
        "a String argument must retain its type mismatch; CLI={cli:#?}; LSP={lsp:#?}",
    );
}

fn assert_open_enum_let_keeps_original_error(name: &str) {
    let binding = format!("let {name} = 42\n");
    let resource = format!(
        "aws.ec2.Subnet {{\n  vpc_id = 'vpc-0123456789abcdef0'\n  cidr_block = '10.0.1.0/24'\n  availability_zone = {name}\n}}\n"
    );
    let fixture = write_fixture(&[
        ("providers.crn", "provider aws {}\n"),
        ("bindings.crn", &binding),
        ("main.crn", &resource),
    ]);
    let schemas = schemas();
    let cli = cli_diagnostics(factories_for(&schemas), &fixture);
    let lsp = lsp_diagnostics(&engine_with_schemas(schemas), &fixture, "main.crn");
    let lsp_errors = message_multiset(
        lsp.iter()
            .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
            .map(|diagnostic| diagnostic.message.as_str()),
    );
    let expected = BTreeMap::from([("Type mismatch: expected ZoneName, got Int".to_string(), 1)]);
    assert_eq!(cli_located_message_multiset(&cli), expected, "CLI={cli:#?}");
    assert_eq!(lsp_errors, expected, "LSP={lsp:#?}");
    assert!(
        cli.iter()
            .all(|message| !message.contains("was interpreted as"))
    );
    assert!(
        lsp.iter()
            .all(|diagnostic| !diagnostic.message.contains("was interpreted as"))
    );
}

#[test]
fn open_enum_nonmember_let_keeps_original_error_in_cli_and_lsp() {
    assert_open_enum_let_keeps_original_error("az");
}

#[test]
fn open_enum_plausible_member_let_keeps_original_error_in_cli_and_lsp() {
    assert_open_enum_let_keeps_original_error("ap_northeast_1a");
}
