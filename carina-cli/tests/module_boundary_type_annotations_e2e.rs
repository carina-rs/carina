//! End-to-end regressions for carina#3798.
//!
//! Every fixture is directory-scoped and splits providers from resources so
//! module-boundary type checking exercises the production loader and module
//! expansion paths.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use carina_core::provider::{
    BoxFuture, NoopNormalizer, Provider, ProviderFactory, ProviderNormalizer, ProviderResult,
};
use carina_core::schema::{
    AttributeSchema, AttributeType, ResourceSchema, StructField, TypeIdentity,
};
use tempfile::TempDir;

struct AwsTestFactory;

impl ProviderFactory for AwsTestFactory {
    fn name(&self) -> &str {
        "aws"
    }

    fn display_name(&self) -> &str {
        "AWS (carina#3798 validation stub)"
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn validate_custom_type(
        &self,
        _type_name: &TypeIdentity,
        _value: &carina_core::provider::CanonicalCustomTypeValue,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ProviderInitialization>> {
        Box::pin(async {
            Ok(carina_core::provider::InitializeOutcome::unavailable()
                .with_provider(Box::new(NoopProvider)))
        })
    }

    fn create_normalizer(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<Box<dyn ProviderNormalizer>>> {
        Box::pin(async { Ok(Box::new(NoopNormalizer) as Box<dyn ProviderNormalizer>) })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            carina_core::schema::ValidatedConfigSchema::validate(std::collections::BTreeMap::from(
                [(
                    "region".into(),
                    carina_core::schema::AttributeType::string(),
                )],
            ))
            .unwrap(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
            vec![
                vpc_schema(),
                subnet_schema(),
                security_group_schema(),
                log_group_schema(),
                hosted_zone_schema(),
                domain_lookup_schema(),
                nested_domain_consumer_schema(),
            ]
        };
        schema_drafts
            .into_iter()
            .map(|schema| {
                schema
                    .validate()
                    .expect("factory test schema must be valid")
            })
            .collect()
    }
}

struct NoopProvider;

impl Provider for NoopProvider {
    fn name(&self) -> &str {
        "aws"
    }

    fn read(
        &self,
        id: &carina_core::resource::ResourceId,
        _identifier: &carina_core::provider::AppliedIdentifier,
        _request: carina_core::provider::ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ReadOutcome>> {
        let id = id.clone();
        Box::pin(async move { Ok(carina_core::provider::ReadOutcome::not_found(id)) })
    }

    fn read_data_source(
        &self,
        resource: &carina_core::provider::ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<carina_core::resource::State>> {
        let id = resource.id.clone();
        Box::pin(async move {
            Ok(carina_core::resource::State::<
                carina_core::resource::NoPlaceholder,
            >::existing(id, HashMap::new()))
        })
    }

    fn create(
        &self,
        _id: &carina_core::resource::ResourceId,
        _request: carina_core::provider::CreateRequest,
        attempt: carina_core::provider::CreateAttempt,
    ) -> BoxFuture<
        '_,
        Result<carina_core::provider::CreateOutcome, carina_core::provider::CreateFailure>,
    > {
        Box::pin(async move {
            Ok(attempt
                .issued(
                    carina_core::provider::AppliedIdentifier::new("mock-id")
                        .expect("fixture identifier is non-empty"),
                    carina_core::provider::Sent::AllRequestAttributes,
                )
                .succeeded(HashMap::new()))
        })
    }

    fn resume_create(
        &self,
        _request: carina_core::provider::ResumeCreateRequest,
    ) -> BoxFuture<
        '_,
        Result<carina_core::provider::ResumeOutcome, carina_core::provider::ResumeFailure>,
    > {
        Box::pin(async { panic!("validation fixture never resumes a create") })
    }

    fn update(
        &self,
        id: &carina_core::resource::ResourceId,
        identifier: &carina_core::provider::AppliedIdentifier,
        _request: carina_core::provider::UpdateRequest,
        _attempt: carina_core::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UpdateOutcome>> {
        let id = id.clone();
        let identifier = identifier.to_string();
        Box::pin(async move {
            Ok(carina_core::provider::UpdateOutcome::success(
                carina_core::provider::AppliedState::new(id, identifier, HashMap::new())
                    .expect("provider input identifier is non-empty"),
            ))
        })
    }

    fn delete(
        &self,
        _attempt: carina_core::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn required_permissions(
        &self,
        _id: &carina_core::resource::ResourceId,
        _op: carina_core::effect::PlanOp,
    ) -> ProviderResult<Vec<String>> {
        Ok(Vec::new())
    }
}

fn identity(path: &str, kind: &str) -> AttributeType {
    AttributeType::refined_string(
        Some(TypeIdentity::from_schema_type("aws", path, kind)),
        None,
        None,
        None,
    )
}

fn vpc_schema() -> ResourceSchema {
    ResourceSchema::new("ec2.Vpc")
        .attribute(AttributeSchema::required("name", AttributeType::string()).build())
        .attribute(AttributeSchema::provider_populated("vpc_id", identity("ec2.Vpc", "Id")).build())
        .with_unique_name_attribute("name")
}

fn subnet_schema() -> ResourceSchema {
    ResourceSchema::new("ec2.Subnet")
        .attribute(AttributeSchema::required("name", AttributeType::string()).build())
        .attribute(
            AttributeSchema::provider_populated("subnet_id", identity("ec2.Subnet", "Id")).build(),
        )
        .with_unique_name_attribute("name")
}

fn security_group_schema() -> ResourceSchema {
    ResourceSchema::new("ec2.SecurityGroup")
        .attribute(AttributeSchema::required("name", AttributeType::string()).build())
        .attribute(AttributeSchema::required("vpc_id", identity("ec2.Vpc", "Id")).build())
        .attribute(
            AttributeSchema::provider_populated("group_id", identity("ec2.SecurityGroup", "Id"))
                .build(),
        )
        .attribute(
            AttributeSchema::provider_populated(
                "group_ids",
                AttributeType::list(identity("ec2.SecurityGroup", "Id")),
            )
            .build(),
        )
        .with_unique_name_attribute("name")
}

fn log_group_schema() -> ResourceSchema {
    ResourceSchema::new("logs.LogGroup")
        .attribute(AttributeSchema::required("name", AttributeType::string()).build())
        .attribute(
            AttributeSchema::provider_populated("arn", identity("logs.LogGroup", "Arn")).build(),
        )
        .with_unique_name_attribute("name")
}

fn hosted_zone_schema() -> ResourceSchema {
    let domain_name = AttributeType::refined_string(None, None, Some((None, Some(1024))), None);
    ResourceSchema::new("route53.HostedZone")
        .attribute(AttributeSchema::required("name", domain_name).build())
        .with_unique_name_attribute("name")
}

fn domain_lookup_schema() -> ResourceSchema {
    ResourceSchema::new("test.DomainLookup")
        .attribute(AttributeSchema::required("query", AttributeType::string()).build())
        .attribute(
            AttributeSchema::provider_populated("domain_name", AttributeType::string()).build(),
        )
        .as_data_source()
}

fn nested_domain_consumer_schema() -> ResourceSchema {
    let constrained_domain = AttributeType::refined_string(
        None,
        Some(carina_core::schema::PatternSpec::new(
            r"^[A-Za-z0-9.-]+$".to_string(),
            carina_core::schema::PatternMatch::Full,
        )),
        Some((Some(1), Some(1024))),
        None,
    );
    let endpoint = AttributeType::struct_(
        "Endpoint",
        vec![StructField::optional("domain_name", constrained_domain).build()],
    );
    ResourceSchema::new("test.NestedDomainConsumer")
        .attribute(AttributeSchema::required("name", AttributeType::string()).build())
        .attribute(AttributeSchema::required("endpoint", endpoint).build())
        .with_unique_name_attribute("name")
}

fn factories() -> Vec<carina_cli::wiring::LoadedProviderFactory> {
    carina_cli::wiring::LoadedProviderFactory::for_test(vec![
        Box::new(AwsTestFactory) as Box<dyn ProviderFactory>
    ])
}

struct SharedRoleArnFactory {
    name: &'static str,
    accepted: &'static str,
}

impl ProviderFactory for SharedRoleArnFactory {
    fn name(&self) -> &str {
        self.name
    }

    fn display_name(&self) -> &str {
        self.name
    }

    fn validate_config(
        &self,
        _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn validate_custom_type(
        &self,
        identity: &TypeIdentity,
        value: &carina_core::provider::CanonicalCustomTypeValue,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        assert_eq!(
            identity,
            &TypeIdentity::new(Some("aws"), ["iam", "Role"], "Arn")
        );
        (value.as_str() == self.accepted)
            .then_some(())
            .ok_or_else(|| {
                carina_core::provider::ProviderError::invalid_input(format!(
                    "{} rejects `{}`",
                    self.name,
                    value.as_str()
                ))
            })
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ProviderInitialization>> {
        Box::pin(async {
            Ok(carina_core::provider::InitializeOutcome::unavailable()
                .with_provider(Box::new(NoopProvider)))
        })
    }

    fn create_normalizer(
        &self,
        _config: &carina_core::provider::ProviderSession,
        _: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<Box<dyn ProviderNormalizer>>> {
        Box::pin(async { Ok(Box::new(NoopNormalizer) as Box<dyn ProviderNormalizer>) })
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            carina_core::schema::ValidatedConfigSchema::validate(std::collections::BTreeMap::from(
                [(
                    "region".into(),
                    carina_core::schema::AttributeType::string(),
                )],
            ))
            .unwrap(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        vec![
            ResourceSchema::new("iam.Role")
                .attribute(
                    AttributeSchema::optional(
                        "arn",
                        AttributeType::refined_string(
                            Some(TypeIdentity::new(Some("aws"), ["iam", "Role"], "Arn")),
                            None,
                            None,
                            None,
                        ),
                    )
                    .build(),
                )
                .validate()
                .expect("shared Role ARN schema must validate"),
        ]
    }
}

fn shared_role_arn_factories(
    awscc_accepted: &'static str,
) -> Vec<carina_cli::wiring::LoadedProviderFactory> {
    carina_cli::wiring::LoadedProviderFactory::for_test(vec![
        Box::new(SharedRoleArnFactory {
            name: "aws",
            accepted: "arn:accepted",
        }),
        Box::new(SharedRoleArnFactory {
            name: "awscc",
            accepted: awscc_accepted,
        }),
    ])
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn module(module_files: &[(&str, &str)], root_files: &[(&str, &str)]) -> Self {
        Self::module_with_upstream(module_files, root_files, &[])
    }

    fn module_with_upstream(
        module_files: &[(&str, &str)],
        root_files: &[(&str, &str)],
        upstream_files: &[(&str, &str)],
    ) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let module = temp.path().join("web_tier");
        let root = temp.path().join("root");
        std::fs::create_dir(&module).expect("module directory");
        std::fs::create_dir(&root).expect("root directory");
        for (name, source) in module_files {
            std::fs::write(module.join(name), source).expect("module fixture file");
        }
        write_provider(&root);
        for (name, source) in root_files {
            std::fs::write(root.join(name), source).expect("root fixture file");
        }
        if !upstream_files.is_empty() {
            let upstream = temp.path().join("upstream");
            std::fs::create_dir(&upstream).expect("upstream directory");
            for (name, source) in upstream_files {
                std::fs::write(upstream.join(name), source).expect("upstream fixture file");
            }
        }
        Self { _temp: temp, root }
    }

    fn validate(&self) -> Vec<String> {
        carina_cli::commands::validate::validate_with_factories(
            &carina_core::paths::ResolvedPath::new(&self.root).unwrap(),
            factories(),
        )
    }
}

fn write_provider(dir: &Path) {
    std::fs::write(
        dir.join("providers.crn"),
        r#"provider aws {
  region = "ap-northeast-1"
}
"#,
    )
    .expect("provider fixture");
}

const MODULE_SECURITY_GROUP: &str = r#"let web_sg = aws.ec2.SecurityGroup {
  name   = "web"
  vpc_id = vpc_id
}
"#;

fn shared_role_arn_directory() -> (TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let module = temp.path().join("identity_center");
    let root = temp.path().join("root");
    std::fs::create_dir(&module).expect("module directory");
    std::fs::create_dir(&root).expect("root directory");
    std::fs::write(
        module.join("arguments.crn"),
        "arguments {\n  role_arns: list(aws.iam.Role.Arn)\n}\n",
    )
    .expect("module arguments");
    std::fs::write(
        module.join("attributes.crn"),
        "attributes {\n  admin_access_role_arns: list(aws.iam.Role.Arn) = role_arns\n}\n",
    )
    .expect("module attributes");
    std::fs::write(
        root.join("providers.crn"),
        "provider aws {}\n\nprovider awscc {}\n",
    )
    .expect("root providers");
    std::fs::write(
        root.join("main.crn"),
        r#"let identity_center = use { source = '../identity_center' }
let admin = identity_center { role_arns = ["arn:accepted"] }
"#,
    )
    .expect("root module call");
    std::fs::write(
        root.join("exports.crn"),
        "exports {\n  admin_access_role_arns: list(aws.iam.Role.Arn) = admin.admin_access_role_arns\n}\n",
    )
    .expect("root exports");
    (temp, root)
}

#[test]
fn shared_semantic_identity_annotation_is_conjunctive_across_module_signature_owners() {
    let (_temp, root) = shared_role_arn_directory();
    let accepted = carina_cli::commands::validate::validate_with_factories(
        &carina_core::paths::ResolvedPath::new(&root).unwrap(),
        shared_role_arn_factories("arn:accepted"),
    );
    assert!(
        accepted.is_empty(),
        "the multi-file module export must resolve without ambiguity or Unknown: {accepted:#?}"
    );

    let rejected = carina_cli::commands::validate::validate_with_factories(
        &carina_core::paths::ResolvedPath::new(&root).unwrap(),
        shared_role_arn_factories("arn:other"),
    );
    assert!(
        rejected.iter().any(|error| error.contains("awscc rejects")),
        "a verdict from only one owner must reject the annotation: {rejected:#?}"
    );
}

fn issue_module(argument_type: &str, attribute_declaration: &str) -> [(&'static str, String); 3] {
    [
        (
            "arguments.crn",
            format!("arguments {{\n  vpc_id: {argument_type}\n}}\n"),
        ),
        (
            "attributes.crn",
            format!(
                "attributes {{\n  security_group_id{attribute_declaration} = web_sg.group_id\n}}\n"
            ),
        ),
        ("resources.crn", MODULE_SECURITY_GROUP.to_string()),
    ]
}

fn borrowed<'a>(files: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    files
        .iter()
        .map(|(name, source)| (*name, source.as_str()))
        .collect()
}

fn root_with_two_calls() -> &'static str {
    r#"let web_tier = use { source = '../web_tier' }

let main_vpc = aws.ec2.Vpc {
  name = "main"
}

let web = web_tier {
  vpc_id = main_vpc.vpc_id
}

let web2 = web_tier {
  vpc_id = web.security_group_id
}
"#
}

#[test]
fn module_output_dedup_keeps_each_distinct_error_once_across_three_instances() {
    let fixture = Fixture::module(
        &[
            ("arguments.crn", "arguments {\n  n: String\n}\n"),
            (
                "attributes.crn",
                r#"attributes {
  both: list(Bool) = [src.group_id, src.nonexistent_attr]
}
"#,
            ),
            (
                "resources.crn",
                r#"let src = aws.ec2.SecurityGroup {
  name   = n
  vpc_id = "vpc-fixed"
}
"#,
            ),
        ],
        &[(
            "main.crn",
            r#"let bad_module = use { source = '../web_tier' }

let one = bad_module { n = "one" }
let two = bad_module { n = "two" }
let three = bad_module { n = "three" }
"#,
        )],
    );

    let diagnostics = fixture.validate();
    let declaration_errors: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.contains("attribute 'both'"))
        .collect();

    assert_eq!(
        declaration_errors.len(),
        2,
        "both authored failures must survive, with instance copies deduplicated: {diagnostics:#?}",
    );
    assert_eq!(
        declaration_errors
            .iter()
            .filter(|diagnostic| diagnostic.contains("type mismatch"))
            .count(),
        1,
        "the mismatch must be reported once: {diagnostics:#?}",
    );
    assert_eq!(
        declaration_errors
            .iter()
            .filter(|diagnostic| diagnostic.contains("unknown attribute 'nonexistent_attr'"))
            .count(),
        1,
        "the unknown attribute must be reported once: {diagnostics:#?}",
    );
}

#[test]
fn module_output_dedup_keeps_two_same_kind_reference_positions() {
    let fixture = Fixture::module(
        &[
            ("arguments.crn", "arguments {\n  n: String\n}\n"),
            (
                "attributes.crn",
                r#"attributes {
  y: list(Bool) = [p.group_id, q.group_id]
}
"#,
            ),
            (
                "resources.crn",
                r#"let p = aws.ec2.SecurityGroup {
  name   = n
  vpc_id = "vpc-fixed"
}

let q = aws.ec2.SecurityGroup {
  name   = "q"
  vpc_id = "vpc-fixed"
}
"#,
            ),
        ],
        &[(
            "main.crn",
            r#"let bad_module = use { source = '../web_tier' }

let one = bad_module { n = "one" }
let two = bad_module { n = "two" }
"#,
        )],
    );

    let diagnostics = fixture.validate();
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.contains("attribute 'y': type mismatch")
                && diagnostic.contains("expected Bool")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
        })
        .collect();

    assert_eq!(
        mismatches.len(),
        2,
        "both authored references with the same error kind must survive instance dedup: {diagnostics:#?}",
    );
    assert!(mismatches.iter().any(|error| error.contains("p.group_id")));
    assert!(mismatches.iter().any(|error| error.contains("q.group_id")));
}

#[test]
fn module_call_dedup_keeps_two_same_kind_reference_positions() {
    let fixture = Fixture::module(
        &[
            (
                "arguments.crn",
                "arguments {\n  vpc_ids: list(aws.ec2.Vpc.Id)\n}\n",
            ),
            (
                "attributes.crn",
                r#"attributes {
  sg: aws.ec2.SecurityGroup.Id = s.group_id
}
"#,
            ),
            (
                "resources.crn",
                r#"let s = aws.ec2.SecurityGroup {
  name   = "module"
  vpc_id = "vpc-fixed"
}
"#,
            ),
        ],
        &[(
            "main.crn",
            r#"let m = use { source = '../web_tier' }

let v = aws.ec2.Vpc { name = "v" }
let a = m { vpc_ids = [v.vpc_id] }
let c = m { vpc_ids = [v.vpc_id] }
let b = m { vpc_ids = [a.sg, c.sg] }
"#,
        )],
    );

    let diagnostics = fixture.validate();
    let rendered = diagnostics.join("\n");

    assert_eq!(
        rendered
            .matches("module call 'b': argument 'vpc_ids'")
            .count(),
        2,
        "both argument references with the same error kind must survive dedup: {diagnostics:#?}",
    );
    assert!(rendered.contains("expected aws.ec2.Vpc.Id"));
    assert!(rendered.contains("got aws.ec2.SecurityGroup.Id"));
    assert!(rendered.contains("a.sg"));
    assert!(rendered.contains("c.sg"));
}

#[test]
fn module_attribute_checks_bare_string_argument_as_typed_source() {
    let fixture = Fixture::module(
        &[
            ("arguments.crn", "arguments {\n  vpc_id: String\n}\n"),
            (
                "attributes.crn",
                "attributes {\n  x: aws.ec2.Vpc.Id = vpc_id\n}\n",
            ),
        ],
        &[(
            "main.crn",
            r#"let m = use { source = '../web_tier' }
let v = aws.ec2.Vpc { name = "v" }
let instance = m { vpc_id = v.vpc_id }
"#,
        )],
    );

    let diagnostics = fixture.validate();
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.contains("attribute 'x': type mismatch"))
        .collect();
    assert_eq!(mismatches.len(), 1, "{diagnostics:#?}");
    assert!(mismatches[0].contains("expected aws.ec2.Vpc.Id"));
    assert!(mismatches[0].contains("got String"));
    assert!(mismatches[0].contains("from vpc_id"));
}

#[test]
fn module_resource_checks_bare_string_argument_as_typed_source() {
    let fixture = Fixture::module(
        &[
            ("arguments.crn", "arguments {\n  vpc_id: String\n}\n"),
            (
                "resources.crn",
                r#"let s = aws.ec2.SecurityGroup {
  name   = "module"
  vpc_id = vpc_id
}
"#,
            ),
        ],
        &[(
            "main.crn",
            r#"let m = use { source = '../web_tier' }
let v = aws.ec2.Vpc { name = "v" }
let instance = m { vpc_id = v.vpc_id }
"#,
        )],
    );

    let diagnostics = fixture.validate();
    // Issue #3798 case (c): rule 10 remains strict when the sink carries the
    // aws.ec2.Vpc.Id identity; the module argument has no identity evidence.
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.contains("cannot assign String to 'vpc_id'")
                && diagnostic.contains("from vpc_id")
        })
        .collect();
    assert_eq!(mismatches.len(), 1, "{diagnostics:#?}");
    assert!(mismatches[0].contains("../web_tier"));
}

#[test]
fn module_string_argument_flows_to_awscc_like_identityless_length_sink() {
    let fixture = Fixture::module(
        &[
            ("arguments.crn", "arguments {\n  domain_name: String\n}\n"),
            (
                "resources.crn",
                r#"let zone = aws.route53.HostedZone {
  name = domain_name
}
"#,
            ),
        ],
        &[(
            "main.crn",
            r#"let hosted_zone = use { source = '../web_tier' }

let zone = hosted_zone {
  domain_name = "example.com"
}
"#,
        )],
    );

    let diagnostics = fixture.validate();
    assert!(
        diagnostics.is_empty(),
        "plain module String should reach HostedZone.name's identity-less ..=1024 constraint: {diagnostics:#?}",
    );
}

#[test]
fn declared_string_output_accepts_forwarded_log_group_arn_at_identityless_sink() {
    let fixture = Fixture::module(
        &[
            ("attributes.crn", "attributes {\n  x: String = lg.arn\n}\n"),
            (
                "resources.crn",
                r#"let lg = aws.logs.LogGroup {
  name = "module"
}
"#,
            ),
        ],
        &[(
            "main.crn",
            r#"let component = use { source = '../web_tier' }
let m = component { }

let zone = aws.route53.HostedZone {
  name = m.x
}
"#,
        )],
    );

    let diagnostics = fixture.validate();
    assert!(
        diagnostics.is_empty(),
        "forwarded Arn evidence may flow into an identity-less String sink; length is checked when the value is known (#4230): {diagnostics:#?}",
    );
}

#[test]
fn declared_string_output_accepts_forwarded_plain_string_evidence() {
    let fixture = Fixture::module(
        &[
            (
                "attributes.crn",
                "attributes {\n  x: String = lookup.domain_name\n}\n",
            ),
            (
                "resources.crn",
                r#"let lookup = read aws.test.DomainLookup {
  query = "example.com"
}
"#,
            ),
        ],
        &[(
            "main.crn",
            r#"let component = use { source = '../web_tier' }
let m = component { }

let zone = aws.route53.HostedZone {
  name = m.x
}
"#,
        )],
    );

    let diagnostics = fixture.validate();
    assert!(
        diagnostics.is_empty(),
        "rule 10 must still accept declared and forwarded plain String evidence: {diagnostics:#?}",
    );
}

#[test]
fn nested_declared_string_outputs_accept_forwarded_arn_at_identityless_sink() {
    let temp = tempfile::tempdir().expect("tempdir");
    let inner = temp.path().join("inner");
    let outer = temp.path().join("outer");
    let root = temp.path().join("root");
    std::fs::create_dir(&inner).expect("inner directory");
    std::fs::create_dir(&outer).expect("outer directory");
    std::fs::create_dir(&root).expect("root directory");

    std::fs::write(
        inner.join("attributes.crn"),
        "attributes {\n  x: String = lg.arn\n}\n",
    )
    .expect("inner attributes");
    std::fs::write(
        inner.join("resources.crn"),
        r#"let lg = aws.logs.LogGroup {
  name = "inner"
}
"#,
    )
    .expect("inner resources");

    std::fs::write(
        outer.join("module.crn"),
        r#"let inner_component = use { source = '../inner' }
let inner_instance = inner_component { }
"#,
    )
    .expect("outer module call");
    std::fs::write(
        outer.join("attributes.crn"),
        "attributes {\n  x: String = inner_instance.x\n}\n",
    )
    .expect("outer attributes");

    write_provider(&root);
    std::fs::write(
        root.join("main.crn"),
        r#"let outer_component = use { source = '../outer' }
let outer_instance = outer_component { }

let zone = aws.route53.HostedZone {
  name = outer_instance.x
}
"#,
    )
    .expect("root resources");

    let diagnostics = carina_cli::commands::validate::validate_with_factories(
        &carina_core::paths::ResolvedPath::new(&root).unwrap(),
        factories(),
    );
    assert!(
        diagnostics.is_empty(),
        "forwarded Arn evidence across both String boundaries may flow into an identity-less sink (#4230): {diagnostics:#?}",
    );
}

#[test]
fn data_source_string_attribute_flows_to_nested_identityless_refinement() {
    let fixture = Fixture::module(
        &[],
        &[(
            "main.crn",
            r#"let lookup = read aws.test.DomainLookup {
  query = "example.com"
}

let consumer = aws.test.NestedDomainConsumer {
  name = "consumer"
  endpoint = {
    domain_name = lookup.domain_name
  }
}
"#,
        )],
    );

    let diagnostics = fixture.validate();
    assert!(
        diagnostics.is_empty(),
        "a data-source String should recurse into a nested pattern+length sink: {diagnostics:#?}",
    );
}

#[test]
fn module_attribute_checks_struct_argument_field_as_typed_source() {
    let fixture = Fixture::module(
        &[
            (
                "arguments.crn",
                "arguments {\n  cfg: struct { vpc: aws.ec2.SecurityGroup.Id }\n}\n",
            ),
            (
                "attributes.crn",
                "attributes {\n  x: aws.ec2.Vpc.Id = cfg.vpc\n}\n",
            ),
        ],
        &[(
            "main.crn",
            r#"let m = use { source = '../web_tier' }
let v = aws.ec2.Vpc { name = "v" }
let sg = aws.ec2.SecurityGroup {
  name   = "sg"
  vpc_id = v.vpc_id
}
let instance = m { cfg = { vpc = sg.group_id } }
"#,
        )],
    );

    let diagnostics = fixture.validate();
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.contains("attribute 'x': type mismatch"))
        .collect();
    assert_eq!(mismatches.len(), 1, "{diagnostics:#?}");
    assert!(mismatches[0].contains("expected aws.ec2.Vpc.Id"));
    assert!(mismatches[0].contains("got aws.ec2.SecurityGroup.Id"));
    assert!(mismatches[0].contains("from cfg.vpc"));
}

#[test]
fn unannotated_forwarded_output_keeps_module_argument_type_after_expansion() {
    let fixture = Fixture::module(
        &[
            ("arguments.crn", "arguments {\n  value: String\n}\n"),
            ("attributes.crn", "attributes {\n  forwarded = value\n}\n"),
        ],
        &[(
            "main.crn",
            r#"let m = use { source = '../web_tier' }
let v = aws.ec2.Vpc { name = "v" }
let instance = m { value = v.vpc_id }
let consumer = aws.ec2.SecurityGroup {
  name   = "consumer"
  vpc_id = instance.forwarded
}
"#,
        )],
    );

    let diagnostics = fixture.validate();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("aws.ec2.SecurityGroup.consumer")
                && diagnostic.contains("cannot assign String to 'vpc_id'")
                && diagnostic.contains("from instance.forwarded")
        }),
        "the output must retain the module argument's declared String type: {diagnostics:#?}",
    );
}

#[test]
fn forwarded_argument_typo_is_reported_only_at_call_boundary() {
    let fixture = Fixture::module(
        &[
            (
                "arguments.crn",
                "arguments {\n  vpc_id: aws.ec2.Vpc.Id\n}\n",
            ),
            ("attributes.crn", "attributes {\n  x = vpc_id\n}\n"),
        ],
        &[(
            "main.crn",
            r#"let m = use { source = '../web_tier' }
let v = aws.ec2.Vpc { name = "v" }
let a = m { vpc_id = v.vpc_id }
let b = m { vpc_id = a.nope }
"#,
        )],
    );

    let diagnostics = fixture.validate();
    let typo_diagnostics: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.contains("unknown attribute 'nope'"))
        .collect();
    assert_eq!(typo_diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(typo_diagnostics[0].contains("module call 'b'"));
    assert!(!typo_diagnostics[0].contains("attribute 'x'"));
}

#[test]
fn upstream_identity_is_checked_at_module_call_boundary() {
    let fixture = Fixture::module_with_upstream(
        &[(
            "arguments.crn",
            "arguments {\n  vpc_id: aws.ec2.Vpc.Id\n}\n",
        )],
        &[(
            "main.crn",
            r#"let m = use { source = '../web_tier' }
let up = upstream_state { source = '../upstream' }
let bad = m { vpc_id = up.sg }
let good = m { vpc_id = up.vpc }
"#,
        )],
        &[(
            "exports.crn",
            r#"exports {
  sg: aws.ec2.SecurityGroup.Id = "sg-123"
  vpc: aws.ec2.Vpc.Id = "vpc-123"
}
"#,
        )],
    );

    let diagnostics = fixture.validate();
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.contains("module call 'bad': argument 'vpc_id'"))
        .collect();
    assert_eq!(mismatches.len(), 1, "{diagnostics:#?}");
    assert!(mismatches[0].contains("expected aws.ec2.Vpc.Id"));
    assert!(mismatches[0].contains("got aws.ec2.SecurityGroup.Id"));
    assert!(mismatches[0].contains("from up.sg"));
}

#[test]
fn upstream_security_group_id_is_rejected_by_resource_vpc_id_sink() {
    let fixture = Fixture::module_with_upstream(
        &[],
        &[(
            "main.crn",
            r#"let up = upstream_state { source = '../upstream' }
let bad = aws.ec2.SecurityGroup {
  name   = "bad"
  vpc_id = up.sg
}
"#,
        )],
        &[(
            "exports.crn",
            "exports {\n  sg: aws.ec2.SecurityGroup.Id = \"sg-123\"\n}\n",
        )],
    );

    let diagnostics = fixture.validate();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("aws.ec2.SecurityGroup.bad")
                && diagnostic.contains("expected aws.ec2.Vpc.Id")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
                && diagnostic.contains("from up.sg")
        }),
        "SecurityGroup.Id must not flow into a Vpc.Id resource sink: {diagnostics:#?}",
    );
}

#[test]
fn inferred_upstream_export_is_checked_at_resource_consumer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let up = temp.path().join("up");
    let down = temp.path().join("down");
    for dir in [&up, &down] {
        std::fs::create_dir(dir).unwrap();
        std::fs::write(dir.join("providers.crn"), "provider mock {}\n").unwrap();
    }
    std::fs::write(
        up.join("backend.crn"),
        "backend local { path = 'carina.state.json' }\n",
    )
    .unwrap();
    std::fs::write(
        down.join("upstream.crn"),
        "let up = upstream_state { source = '../up' }\n",
    )
    .unwrap();
    std::fs::write(
        down.join("main.crn"),
        "mock.example.consumer { plain = up.x }\n",
    )
    .unwrap();

    for exports in ["exports { x: Int = 5 }\n", "exports { x = 5 }\n"] {
        std::fs::write(up.join("exports.crn"), exports).unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(&down)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .args(["validate", "."])
            .output()
            .expect("run carina validate");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{exports}validate unexpectedly succeeded\nstdout:\n{stdout}\nstderr:\n{stderr}",
        );
        assert!(
            stderr.contains("cannot assign Int to 'plain': expected String, got Int (from up.x)"),
            "{exports}{stderr}",
        );
    }
}

#[test]
fn unannotated_upstream_export_is_checked_at_module_call_boundary() {
    let fixture = Fixture::module_with_upstream(
        &[(
            "arguments.crn",
            "arguments {\n  vpc_id: aws.ec2.Vpc.Id\n}\n",
        )],
        &[(
            "main.crn",
            r#"let m = use { source = '../web_tier' }
let up = upstream_state { source = '../upstream' }
let instance = m { vpc_id = up.opaque }
"#,
        )],
        &[("exports.crn", "exports {\n  opaque = \"not-a-vpc-id\"\n}\n")],
    );

    let diagnostics = fixture.validate();
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.contains("module call 'instance': argument 'vpc_id'"))
        .collect();
    assert_eq!(mismatches.len(), 1, "{diagnostics:#?}");
    assert!(mismatches[0].contains("expected aws.ec2.Vpc.Id"));
    assert!(mismatches[0].contains("got String"));
    assert!(mismatches[0].contains("from up.opaque"));
}

#[test]
fn upstream_identity_is_checked_in_attribute_and_export_declarations() {
    let attribute_fixture = Fixture::module_with_upstream(
        &[],
        &[(
            "main.crn",
            r#"let up = upstream_state { source = '../upstream' }
attributes {
  attr: aws.ec2.Vpc.Id = up.sg
}
"#,
        )],
        &[(
            "exports.crn",
            "exports {\n  sg: aws.ec2.SecurityGroup.Id = \"sg-123\"\n}\n",
        )],
    );

    let diagnostics = attribute_fixture.validate();
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.contains("attribute 'attr': type mismatch"))
            .count(),
        1,
        "{diagnostics:#?}",
    );

    let export_fixture = Fixture::module_with_upstream(
        &[],
        &[(
            "main.crn",
            r#"let up = upstream_state { source = '../upstream' }
exports {
  exported: aws.ec2.Vpc.Id = up.sg
}
"#,
        )],
        &[(
            "exports.crn",
            "exports {\n  sg: aws.ec2.SecurityGroup.Id = \"sg-123\"\n}\n",
        )],
    );
    let diagnostics = export_fixture.validate();
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.contains("export 'exported': type mismatch"))
            .count(),
        1,
        "{diagnostics:#?}",
    );
}

#[test]
fn missing_upstream_export_in_module_argument_is_reported_once() {
    let fixture = Fixture::module_with_upstream(
        &[(
            "arguments.crn",
            "arguments {\n  vpc_id: aws.ec2.Vpc.Id\n}\n",
        )],
        &[(
            "main.crn",
            r#"let m = use { source = '../web_tier' }
let up = upstream_state { source = '../upstream' }
let bad = m { vpc_id = up.nope }
"#,
        )],
        &[(
            "exports.crn",
            "exports {\n  vpc: aws.ec2.Vpc.Id = \"vpc-123\"\n}\n",
        )],
    );

    let diagnostics = fixture.validate();
    let missing: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.contains("does not export `nope`"))
        .collect();
    assert_eq!(missing.len(), 1, "{diagnostics:#?}");
}

#[test]
fn missing_field_in_typed_upstream_struct_is_reported_once() {
    let fixture = Fixture::module_with_upstream(
        &[],
        &[(
            "main.crn",
            r#"let up = upstream_state { source = '../upstream' }
let bad = aws.ec2.SecurityGroup {
  name = up.account.nope
}
"#,
        )],
        &[(
            "exports.crn",
            r#"exports {
  account: struct { id: String } = { id = "account-123" }
}
"#,
        )],
    );

    let diagnostics = fixture.validate();
    let missing: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.contains("nope"))
        .collect();
    assert_eq!(missing.len(), 1, "{diagnostics:#?}");
}

#[test]
fn schema_typed_module_argument_rejects_composition_attribute_at_call_boundary() {
    let module = issue_module("aws.ec2.Vpc.Id", ": aws.ec2.SecurityGroup.Id");
    let module = borrowed(&module);
    let fixture = Fixture::module(&module, &[("main.crn", root_with_two_calls())]);

    let diagnostics = fixture.validate();
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.contains("module call 'web2': argument 'vpc_id'")
                && diagnostic.contains("expected aws.ec2.Vpc.Id")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
                && diagnostic.contains("from web.security_group_id")
        })
        .collect();

    assert_eq!(
        mismatches.len(),
        1,
        "the root call boundary must report its identity mismatch exactly once: {diagnostics:#?}",
    );
}

#[test]
fn unannotated_composition_argument_is_inferred_at_root_call_boundary_once() {
    let module = issue_module("aws.ec2.Vpc.Id", "");
    let module = borrowed(&module);
    let fixture = Fixture::module(&module, &[("main.crn", root_with_two_calls())]);

    let diagnostics = fixture.validate();
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.contains("module call 'web2': argument 'vpc_id'")
                && diagnostic.contains("expected aws.ec2.Vpc.Id")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
                && diagnostic.contains("from web.security_group_id")
        })
        .collect();

    assert_eq!(
        mismatches.len(),
        1,
        "the post-expansion root call check must infer the output and report it once: {diagnostics:#?}",
    );
    assert_eq!(
        diagnostics.len(),
        1,
        "the call-boundary diagnostic must not be duplicated inside the module body: {diagnostics:#?}",
    );
}

#[test]
fn unannotated_composition_subscript_argument_is_reported_only_at_call_boundary() {
    let root = root_with_two_calls().replace("web.security_group_id", "web.security_group_ids[0]");
    let fixture = Fixture::module(
        &[
            ("arguments.crn", "arguments { vpc_id: aws.ec2.Vpc.Id }\n"),
            (
                "attributes.crn",
                "attributes { security_group_ids = web_sg.group_ids }\n",
            ),
            ("resources.crn", MODULE_SECURITY_GROUP),
        ],
        &[("main.crn", &root)],
    );

    let diagnostics = fixture.validate();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let diagnostic = &diagnostics[0];
    assert!(
        diagnostic.contains("module call 'web2': argument 'vpc_id'"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("expected aws.ec2.Vpc.Id"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("got aws.ec2.SecurityGroup.Id"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("from web.security_group_ids[0]"),
        "{diagnostic}"
    );
}

#[test]
fn expanded_call_boundary_finding_keeps_unrelated_root_resource_ref_error() {
    let module = issue_module("aws.ec2.Vpc.Id", "");
    let module = borrowed(&module);
    let fixture = Fixture::module(
        &module,
        &[
            ("main.crn", root_with_two_calls()),
            (
                "unrelated.crn",
                r#"let root_source = aws.ec2.SecurityGroup {
  name = "root-source"
  vpc_id = main_vpc.vpc_id
}

let unrelated = aws.ec2.SecurityGroup {
  name = "unrelated"
  vpc_id = root_source.group_id
}
"#,
            ),
        ],
    );

    let diagnostics = fixture.validate();
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.contains("module call 'web2': argument 'vpc_id'")
                    && diagnostic.contains("expected aws.ec2.Vpc.Id")
                    && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
                    && diagnostic.contains("from web.security_group_id")
            })
            .count(),
        1,
        "the expanded call boundary must report its finding: {diagnostics:#?}",
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("aws.ec2.SecurityGroup.unrelated")
                && diagnostic.contains("expected aws.ec2.Vpc.Id")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
                && diagnostic.contains("from root_source.group_id")
        }),
        "a call-boundary finding must not suppress an unrelated root reference error: {diagnostics:#?}",
    );
    assert_eq!(
        diagnostics.len(),
        2,
        "each independent error must be reported once, without a module-body duplicate: {diagnostics:#?}",
    );
}

#[test]
fn anonymous_module_call_argument_mismatch_is_rejected_at_call_boundary() {
    let fixture = Fixture::module(
        &[
            (
                "arguments.crn",
                "arguments {\n  vpc_id: aws.ec2.Vpc.Id\n}\n",
            ),
            ("resources.crn", MODULE_SECURITY_GROUP),
        ],
        &[(
            "main.crn",
            r#"let web_tier = use { source = '../web_tier' }

let main_vpc = aws.ec2.Vpc {
  name = "main"
}

let wrong = aws.ec2.SecurityGroup {
  name   = "wrong"
  vpc_id = main_vpc.vpc_id
}

web_tier {
  vpc_id = wrong.group_id
}
"#,
        )],
    );

    let diagnostics = fixture.validate();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("module call 'web_tier (anonymous call)'")
                && diagnostic.contains("argument 'vpc_id'")
                && diagnostic.contains("expected aws.ec2.Vpc.Id")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
                && diagnostic.contains("from wrong.group_id")
        }),
        "the anonymous composition must retain and validate its typed call boundary: {diagnostics:#?}",
    );
}

#[test]
fn schema_typed_list_argument_checks_each_nested_reference() {
    let fixture = Fixture::module(
        &[(
            "arguments.crn",
            "arguments {\n  subnet_ids: list(aws.ec2.Subnet.Id)\n}\n",
        )],
        &[(
            "main.crn",
            r#"let consumer = use { source = '../web_tier' }

let main_vpc = aws.ec2.Vpc {
  name = "main"
}

let a = aws.ec2.Subnet {
  name = "a"
}

let web = aws.ec2.SecurityGroup {
  name   = "web"
  vpc_id = main_vpc.vpc_id
}

let instance = consumer {
  subnet_ids = [a.subnet_id, web.group_id]
}
"#,
        )],
    );

    let diagnostics = fixture.validate();

    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("module call 'instance': argument 'subnet_ids'")
                && diagnostic.contains("expected aws.ec2.Subnet.Id")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
                && diagnostic.contains("from web.group_id")
        }),
        "each list element must be checked against the element sink: {diagnostics:#?}",
    );
}

#[test]
fn ref_typed_module_argument_rejects_typed_identity_values() {
    let fixture = Fixture::module(
        &[("arguments.crn", "arguments {\n  vpc_id: aws.ec2.Vpc\n}\n")],
        &[(
            "main.crn",
            r#"let web_tier = use { source = '../web_tier' }

let main_vpc = aws.ec2.Vpc {
  name = "main"
}

let wrong = aws.ec2.SecurityGroup {
  name   = "wrong"
  vpc_id = main_vpc.vpc_id
}

let matching_identity = web_tier {
  vpc_id = main_vpc.vpc_id
}

let different_identity = web_tier {
  vpc_id = wrong.group_id
}
"#,
        )],
    );

    let diagnostics = fixture.validate();

    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("argument 'vpc_id': expected resource handle aws.ec2.Vpc")
                && diagnostic.contains("got aws.ec2.Vpc.Id")
        }),
        "a matching identity value is still not a resource handle: {diagnostics:#?}",
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("argument 'vpc_id': expected resource handle aws.ec2.Vpc")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
        }),
        "a different identity value must retain its named type: {diagnostics:#?}",
    );
}

fn assert_plain_resource_consumer_rejected(attribute_declaration: &str) {
    let module = issue_module("aws.ec2.Vpc.Id", attribute_declaration);
    let module = borrowed(&module);
    let fixture = Fixture::module(
        &module,
        &[(
            "main.crn",
            r#"let web_tier = use { source = '../web_tier' }

let main_vpc = aws.ec2.Vpc {
  name = "main"
}

let web = web_tier {
  vpc_id = main_vpc.vpc_id
}

let consumer = aws.ec2.SecurityGroup {
  name   = "consumer"
  vpc_id = web.security_group_id
}
"#,
        )],
    );

    let diagnostics = fixture.validate();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("aws.ec2.SecurityGroup.consumer")
                && diagnostic.contains("cannot assign")
                && diagnostic.contains("to 'vpc_id'")
                && diagnostic.contains("from web.security_group_id")
        }),
        "expected composition consumer mismatch for {attribute_declaration:?}, got: {diagnostics:#?}",
    );
}

#[test]
fn unannotated_composition_attribute_is_inferred_for_resource_consumer() {
    assert_plain_resource_consumer_rejected("");
}

#[test]
fn string_annotated_composition_attribute_is_too_wide_for_identity_sink() {
    assert_plain_resource_consumer_rejected(": String");
}

#[test]
fn declared_string_output_overrides_forwarded_vpc_id_inference_after_expansion() {
    let diagnostics = vpc_output_fixture(": String").validate();

    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("aws.ec2.SecurityGroup.consumer")
                && diagnostic.contains("cannot assign String to 'vpc_id'")
                && diagnostic.contains("expected aws.ec2.Vpc.Id")
                && diagnostic.contains("from web.vpc_id")
        }),
        "the expanded composition must carry the declared String type instead of the forwarded Vpc.Id inference: {diagnostics:#?}",
    );
}

#[test]
fn security_group_id_annotated_composition_attribute_rejects_vpc_id_sink() {
    assert_plain_resource_consumer_rejected(": aws.ec2.SecurityGroup.Id");
}

#[test]
fn attribute_declaration_rejects_security_group_id_as_vpc_id() {
    let module = issue_module("aws.ec2.Vpc.Id", ": aws.ec2.Vpc.Id");
    let module = borrowed(&module);
    let fixture = Fixture::module(&module, &[("main.crn", root_with_two_calls())]);

    let diagnostics = fixture.validate();

    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.contains("attribute 'security_group_id': type mismatch")
                && diagnostic.contains("expected aws.ec2.Vpc.Id")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
        })
        .collect();
    assert_eq!(
        mismatches.len(),
        1,
        "one authored output declaration should report once regardless of call count: {diagnostics:#?}",
    );
    assert!(
        mismatches[0].contains("../web_tier:")
            && mismatches[0].contains("from web_sg.group_id")
            && !mismatches[0].contains("from web.web_sg.group_id"),
        "the declaration diagnostic should identify its module and authored source path: {diagnostics:#?}",
    );
}

fn vpc_output_fixture(attribute_declaration: &str) -> Fixture {
    Fixture::module(
        &[
            (
                "attributes.crn",
                &format!(
                    "attributes {{\n  vpc_id{attribute_declaration} = module_vpc.vpc_id\n}}\n"
                ),
            ),
            (
                "resources.crn",
                r#"let module_vpc = aws.ec2.Vpc {
  name = "module"
}
"#,
            ),
        ],
        &[(
            "main.crn",
            r#"let vpc_module = use { source = '../web_tier' }

let web = vpc_module { }

let consumer = aws.ec2.SecurityGroup {
  name   = "consumer"
  vpc_id = web.vpc_id
}
"#,
        )],
    )
}

#[test]
fn matching_schema_typed_composition_attribute_passes() {
    let diagnostics = vpc_output_fixture(": aws.ec2.Vpc.Id").validate();
    assert!(
        diagnostics.is_empty(),
        "expected valid identity flow: {diagnostics:#?}"
    );
}

#[test]
fn unannotated_vpc_id_forward_is_inferred_and_passes() {
    let diagnostics = vpc_output_fixture("").validate();
    assert!(
        diagnostics.is_empty(),
        "expected valid inferred flow: {diagnostics:#?}"
    );
}

#[test]
fn ref_annotated_composition_attribute_rejects_forwarded_identity_value() {
    let diagnostics = vpc_output_fixture(": aws.ec2.Vpc").validate();
    assert!(
        diagnostics.iter().any(|diagnostic| diagnostic.contains(
            "attribute 'vpc_id': expected resource handle aws.ec2.Vpc; got aws.ec2.Vpc.Id"
        )),
        "a resource identity value must not satisfy a handle annotation: {diagnostics:#?}",
    );
}

#[test]
fn nested_composition_forward_chain_preserves_inferred_identity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let inner = temp.path().join("inner");
    let outer = temp.path().join("outer");
    let root = temp.path().join("root");
    std::fs::create_dir(&inner).expect("inner directory");
    std::fs::create_dir(&outer).expect("outer directory");
    std::fs::create_dir(&root).expect("root directory");

    std::fs::write(
        inner.join("main.crn"),
        r#"attributes {
  vpc_id = inner_vpc.vpc_id
}

let inner_vpc = aws.ec2.Vpc {
  name = "inner"
}
"#,
    )
    .expect("inner module");
    std::fs::write(
        outer.join("main.crn"),
        r#"let inner_module = use { source = '../inner' }

let inner_instance = inner_module { }

attributes {
  vpc_id = inner_instance.vpc_id
}
"#,
    )
    .expect("outer module");
    write_provider(&root);
    std::fs::write(
        root.join("main.crn"),
        r#"let outer_module = use { source = '../outer' }

let outer_instance = outer_module { }

let consumer = aws.ec2.SecurityGroup {
  name   = "consumer"
  vpc_id = outer_instance.vpc_id
}
"#,
    )
    .expect("root module");
    let fixture = Fixture { _temp: temp, root };

    let diagnostics = fixture.validate();
    assert!(
        diagnostics.is_empty(),
        "expected nested composition inference to preserve Vpc.Id: {diagnostics:#?}",
    );
}

fn nested_module_call_fixture(attribute_declaration: &str) -> Fixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let web_tier = temp.path().join("web_tier");
    let needs_vpc = temp.path().join("needs_vpc");
    let outer = temp.path().join("outer");
    let root = temp.path().join("root");
    for directory in [&web_tier, &needs_vpc, &outer, &root] {
        std::fs::create_dir(directory).expect("fixture directory");
    }

    std::fs::write(
        web_tier.join("main.crn"),
        format!(
            r#"arguments {{
  vpc_id: aws.ec2.Vpc.Id
}}

let web_sg = aws.ec2.SecurityGroup {{
  name   = "web"
  vpc_id = vpc_id
}}

attributes {{
  sg_id{attribute_declaration} = web_sg.group_id
}}
"#
        ),
    )
    .expect("web_tier module");
    std::fs::write(
        needs_vpc.join("main.crn"),
        "arguments {\n  vpc_id: aws.ec2.Vpc.Id\n}\n",
    )
    .expect("needs_vpc module");
    std::fs::write(
        outer.join("main.crn"),
        r#"arguments {
  vpc_id: aws.ec2.Vpc.Id
}

let web_tier = use { source = '../web_tier' }
let needs_vpc = use { source = '../needs_vpc' }

let a = web_tier {
  vpc_id = vpc_id
}

let b = needs_vpc {
  vpc_id = a.sg_id
}
"#,
    )
    .expect("outer module");
    write_provider(&root);
    std::fs::write(
        root.join("main.crn"),
        r#"let outer = use { source = '../outer' }

let main_vpc = aws.ec2.Vpc {
  name = "main"
}

let instance = outer {
  vpc_id = main_vpc.vpc_id
}
"#,
    )
    .expect("root module");
    Fixture { _temp: temp, root }
}

fn assert_nested_module_call_mismatch(attribute_declaration: &str) {
    let fixture = nested_module_call_fixture(attribute_declaration);

    let diagnostics = fixture.validate();
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| {
            (diagnostic.contains("module call 'b': argument 'vpc_id'")
                && diagnostic.contains("from a.sg_id")
                || diagnostic.contains("module call 'instance.b': argument 'vpc_id'")
                    && diagnostic.contains("from instance.a.sg_id"))
                && diagnostic.contains("expected aws.ec2.Vpc.Id")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
        })
        .collect();

    assert_eq!(
        mismatches.len(),
        1,
        "every nested call boundary must be checked exactly once: {diagnostics:#?}",
    );
}

#[test]
fn nested_module_call_checks_declared_output_type_at_its_call_boundary() {
    assert_nested_module_call_mismatch(": aws.ec2.SecurityGroup.Id");
}

#[test]
fn nested_module_call_infers_unannotated_output_type_at_its_call_boundary() {
    assert_nested_module_call_mismatch("");
}

#[test]
fn depth_three_module_call_infers_unannotated_output_type_at_its_call_boundary() {
    let temp = tempfile::tempdir().expect("tempdir");
    let web_tier = temp.path().join("web_tier");
    let needs_vpc = temp.path().join("needs_vpc");
    let middle = temp.path().join("middle");
    let outer = temp.path().join("outer");
    let root = temp.path().join("root");
    for directory in [&web_tier, &needs_vpc, &middle, &outer, &root] {
        std::fs::create_dir(directory).expect("fixture directory");
    }

    std::fs::write(
        web_tier.join("main.crn"),
        r#"arguments {
  vpc_id: aws.ec2.Vpc.Id
}

let web_sg = aws.ec2.SecurityGroup {
  name   = "web"
  vpc_id = vpc_id
}

attributes {
  sg_id = web_sg.group_id
}
"#,
    )
    .expect("web_tier module");
    std::fs::write(
        needs_vpc.join("main.crn"),
        "arguments {\n  vpc_id: aws.ec2.Vpc.Id\n}\n",
    )
    .expect("needs_vpc module");
    std::fs::write(
        middle.join("main.crn"),
        r#"arguments {
  vpc_id: aws.ec2.Vpc.Id
}

let web_tier = use { source = '../web_tier' }
let needs_vpc = use { source = '../needs_vpc' }

let a = web_tier {
  vpc_id = vpc_id
}

let b = needs_vpc {
  vpc_id = a.sg_id
}
"#,
    )
    .expect("middle module");
    std::fs::write(
        outer.join("main.crn"),
        r#"arguments {
  vpc_id: aws.ec2.Vpc.Id
}

let middle = use { source = '../middle' }
let m = middle {
  vpc_id = vpc_id
}
"#,
    )
    .expect("outer module");
    write_provider(&root);
    std::fs::write(
        root.join("main.crn"),
        r#"let outer = use { source = '../outer' }

let main_vpc = aws.ec2.Vpc {
  name = "main"
}

let instance = outer {
  vpc_id = main_vpc.vpc_id
}
"#,
    )
    .expect("root module");
    let fixture = Fixture { _temp: temp, root };

    let diagnostics = fixture.validate();
    let mismatches: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.contains("module call 'instance.m.b': argument 'vpc_id'")
                && diagnostic.contains("expected aws.ec2.Vpc.Id")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
                && diagnostic.contains("from instance.m.a.sg_id")
        })
        .collect();

    assert_eq!(
        mismatches.len(),
        1,
        "depth-three call boundaries must be checked exactly once: {diagnostics:#?}",
    );
}

#[test]
fn schema_typed_export_rejects_wrong_identity_source() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("root");
    std::fs::create_dir(&root).expect("root directory");
    write_provider(&root);
    std::fs::write(
        root.join("main.crn"),
        r#"let vpc = aws.ec2.Vpc {
  name = "main"
}

let sg = aws.ec2.SecurityGroup {
  name   = "sg"
  vpc_id = vpc.vpc_id
}
"#,
    )
    .expect("root resources");
    std::fs::write(
        root.join("exports.crn"),
        r#"exports {
  bad: aws.ec2.Vpc.Id = sg.group_id
}
"#,
    )
    .expect("root exports");
    let fixture = Fixture { _temp: temp, root };

    let diagnostics = fixture.validate();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("export 'bad': type mismatch")
                && diagnostic.contains("expected aws.ec2.Vpc.Id")
                && diagnostic.contains("got aws.ec2.SecurityGroup.Id")
        }),
        "expected export identity mismatch, got: {diagnostics:#?}",
    );
}
