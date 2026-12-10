//! End-to-end validation regressions for carina#3712.
//!
//! A module-call binding expands into a composition whose statically known
//! attribute surface comes from the imported module's `attributes {}` block.
//! These fixtures keep the caller split across sibling `.crn` files so the
//! tests exercise the real directory-scoped load and validation boundary.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use carina_core::provider::{
    BoxFuture, NoopNormalizer, Provider, ProviderFactory, ProviderNormalizer, ProviderResult,
};
use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, StructField};
use tempfile::TempDir;

struct AwsccTestFactory;

impl ProviderFactory for AwsccTestFactory {
    fn name(&self) -> &str {
        "awscc"
    }

    fn display_name(&self) -> &str {
        "AWSCC (carina#3712 validation stub)"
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
        _type_name: &carina_core::schema::TypeIdentity,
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
        let schema_drafts: Vec<carina_core::schema::ResourceSchema> =
            vec![target_group_schema(), consumer_schema(), policy_schema()];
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

fn target_group_schema() -> ResourceSchema {
    let tags = AttributeType::struct_(
        "Tags",
        vec![StructField::optional("environment", AttributeType::string()).build()],
    );
    ResourceSchema::new("elbv2.TargetGroup")
        .attribute(
            AttributeSchema::required("name", AttributeType::string())
                .create_only()
                .build(),
        )
        .attribute(
            AttributeSchema::provider_populated("target_group_arn", AttributeType::string())
                .build(),
        )
        .attribute(AttributeSchema::provider_populated("tags", tags).build())
        .with_unique_name_attribute("name")
}

fn consumer_schema() -> ResourceSchema {
    ResourceSchema::new("test.Consumer")
        .attribute(
            AttributeSchema::required("name", AttributeType::string())
                .create_only()
                .build(),
        )
        .attribute(AttributeSchema::required("target_group_arn", AttributeType::string()).build())
        .with_unique_name_attribute("name")
}

fn policy_schema() -> ResourceSchema {
    let statement = AttributeType::struct_(
        "Statement",
        vec![
            StructField::optional(
                "principal",
                AttributeType::union(vec![AttributeType::string(), AttributeType::int()]),
            )
            .build(),
        ],
    );
    let policy_document = AttributeType::struct_(
        "PolicyDocument",
        vec![StructField::optional("statement", AttributeType::list(statement)).build()],
    );

    ResourceSchema::new("iam.Policy")
        .attribute(
            AttributeSchema::required("name", AttributeType::string())
                .create_only()
                .build(),
        )
        .attribute(AttributeSchema::provider_populated("policy_document", policy_document).build())
        .with_unique_name_attribute("name")
}

struct NoopProvider;

impl Provider for NoopProvider {
    fn name(&self) -> &str {
        "awscc"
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

fn factories() -> Vec<carina_cli::wiring::LoadedProviderFactory> {
    carina_cli::wiring::LoadedProviderFactory::for_test(vec![
        Box::new(AwsccTestFactory) as Box<dyn ProviderFactory>
    ])
}

fn canonical_message(diagnostic: &str) -> &str {
    diagnostic
        .split_once('\n')
        .map_or(diagnostic, |(_location, message)| message)
}

struct Fixture {
    _temp: TempDir,
    caller: PathBuf,
}

impl Fixture {
    fn direct(caller_files: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let module = temp.path().join("module");
        let caller = temp.path().join("caller");
        std::fs::create_dir(&module).expect("module directory");
        std::fs::create_dir(&caller).expect("caller directory");

        std::fs::write(
            module.join("attributes.crn"),
            "attributes {\n  target_group_arn = target_group.target_group_arn\n}\n",
        )
        .expect("module attributes");
        std::fs::write(
            module.join("resources.crn"),
            r#"let target_group = awscc.elbv2.TargetGroup {
  name = "module"
}
"#,
        )
        .expect("module resources");

        let consumer_module = temp.path().join("consumer_module");
        std::fs::create_dir(&consumer_module).expect("consumer module directory");
        std::fs::write(
            consumer_module.join("main.crn"),
            r#"arguments {
  arn: String
}

attributes {
  arn = arn
}
"#,
        )
        .expect("consumer module");

        write_provider(&caller);
        std::fs::write(
            caller.join("module_call.crn"),
            r#"let component = use { source = '../module' }

let instance = component { }
"#,
        )
        .expect("caller module call");
        for (name, source) in caller_files {
            std::fs::write(caller.join(name), source).expect("caller fixture file");
        }

        Self {
            _temp: temp,
            caller,
        }
    }

    fn validate(&self) -> Vec<String> {
        carina_cli::commands::validate::validate_with_factories(
            &carina_core::paths::ResolvedPath::new(&self.caller).unwrap(),
            factories(),
        )
    }
}

fn write_provider(dir: &Path) {
    std::fs::write(
        dir.join("providers.crn"),
        r#"provider awscc {
  region = "us-east-1"
}
"#,
    )
    .expect("provider fixture");
}

#[test]
fn unannotated_export_rejects_unknown_composition_attribute_once_with_suggestion() {
    let fixture = Fixture::direct(&[(
        "exports.crn",
        "exports {\n  x = instance.target_group_ar\n}\n",
    )]);

    let diags = fixture.validate();

    assert_eq!(
        diags.len(),
        1,
        "composition-backed Unknown inference must produce one existence diagnostic: {diags:#?}",
    );
    assert!(
        diags[0].contains("unknown attribute 'target_group_ar' on 'instance'"),
        "expected the missing composition attribute to be rejected: {diags:#?}",
    );
    assert!(
        diags[0].contains("Did you mean 'target_group_arn'?"),
        "expected a composition-attribute suggestion: {diags:#?}",
    );
}

#[test]
fn unannotated_export_accepts_declared_composition_attribute() {
    let fixture = Fixture::direct(&[(
        "exports.crn",
        "exports {\n  x = instance.target_group_arn\n}\n",
    )]);

    let diags = fixture.validate();

    assert!(
        diags.is_empty(),
        "declared composition attribute should pass: {diags:#?}"
    );
}

#[test]
fn managed_resource_rejects_unknown_composition_attribute() {
    let fixture = Fixture::direct(&[(
        "resources.crn",
        r#"let consumer = awscc.test.Consumer {
  name             = "caller"
  target_group_arn = instance.target_group_ar
}
"#,
    )]);

    let diags = fixture.validate();

    assert!(
        diags
            .iter()
            .any(|diag| diag.contains("unknown attribute 'target_group_ar' on 'instance'")),
        "expected the managed resource reference to be rejected: {diags:#?}",
    );
}

#[test]
fn managed_resource_accepts_declared_composition_attribute() {
    let fixture = Fixture::direct(&[(
        "resources.crn",
        r#"let consumer = awscc.test.Consumer {
  name             = "caller"
  target_group_arn = instance.target_group_arn
}
"#,
    )]);

    let diags = fixture.validate();

    assert!(
        diags.is_empty(),
        "declared composition attribute should pass: {diags:#?}"
    );
}

#[test]
fn module_call_argument_rejects_unknown_composition_attribute_once() {
    let fixture = Fixture::direct(&[(
        "zz_consumer_call.crn",
        r#"let consumer_component = use { source = '../consumer_module' }

let b = consumer_component {
  arn = instance.target_group_ar
}
"#,
    )]);

    let diags = fixture.validate();

    let call_diags: Vec<_> = diags
        .iter()
        .filter(|diag| diag.contains("module call 'b':"))
        .collect();
    assert_eq!(
        call_diags.len(),
        1,
        "the bad reference should be reported once at the call boundary: {diags:#?}",
    );
    assert_eq!(
        canonical_message(call_diags[0]),
        "module call 'b': unknown attribute 'target_group_ar' on 'instance' in reference instance.target_group_ar Did you mean 'target_group_arn'?",
    );
}

#[test]
fn module_call_argument_accepts_declared_composition_attribute() {
    let fixture = Fixture::direct(&[(
        "zz_consumer_call.crn",
        r#"let consumer_component = use { source = '../consumer_module' }

let b = consumer_component {
  arn = instance.target_group_arn
}
"#,
    )]);

    let diags = fixture.validate();

    assert!(
        diags.is_empty(),
        "declared composition attribute in a module-call argument should pass: {diags:#?}",
    );
}

#[test]
fn module_call_argument_rejects_unknown_schema_attribute() {
    let fixture = Fixture::direct(&[
        (
            "resources.crn",
            r#"let tg = awscc.elbv2.TargetGroup {
  name = "caller"
}
"#,
        ),
        (
            "zz_consumer_call.crn",
            r#"let consumer_component = use { source = '../consumer_module' }

let b = consumer_component {
  arn = tg.target_group_ar
}
"#,
        ),
    ]);

    let diags = fixture.validate();

    let call_diags: Vec<_> = diags
        .iter()
        .filter(|diag| diag.contains("module call 'b':"))
        .collect();
    assert_eq!(
        call_diags.len(),
        1,
        "the schema-backed typo should be reported once at the call boundary: {diags:#?}",
    );
    assert_eq!(
        canonical_message(call_diags[0]),
        "module call 'b': unknown attribute 'target_group_ar' on 'tg' in reference tg.target_group_ar Did you mean 'target_group_arn'?",
    );
}

#[test]
fn wait_rejects_composition_target_as_unsupported() {
    let fixture = Fixture::direct(&[(
        "wait.crn",
        r#"let ready = wait instance {
  until = instance.target_group_arn == "ready"
}
"#,
    )]);

    let diags = fixture.validate();

    assert!(
        diags.iter().any(|diag| {
            diag.contains("wait `ready`")
                && diag.contains("target binding `instance` is a composition")
                && diag.contains("not supported")
        }),
        "wait cannot poll a module-call composition and must fail during validation: {diags:#?}",
    );
}

#[test]
fn unannotated_export_bad_schema_attribute_reports_only_inference_diagnostic() {
    let fixture = Fixture::direct(&[
        (
            "resources.crn",
            r#"let tg = awscc.elbv2.TargetGroup {
  name = "caller"
}
"#,
        ),
        ("exports.crn", "exports {\n  x = tg.target_group_ar\n}\n"),
    ]);

    let diags = fixture.validate();

    assert_eq!(
        diags.len(),
        1,
        "schema-backed Unknown inference must not be duplicated by ref validation: {diags:#?}",
    );
    assert!(
        diags[0].contains("export 'x': type annotation required: unknown attribute"),
        "expected the inference diagnostic: {diags:#?}",
    );
    assert!(
        diags[0].contains("target_group_ar") && diags[0].contains("tg"),
        "inference diagnostic should identify the bad schema-backed reference: {diags:#?}",
    );
}

#[test]
fn unannotated_export_nested_schema_field_typo_reports_once() {
    let fixture = Fixture::direct(&[
        (
            "resources.crn",
            r#"let tg = awscc.elbv2.TargetGroup {
  name = "caller"
}
"#,
        ),
        ("exports.crn", "exports {\n  x = tg.tags.bad_field\n}\n"),
    ]);

    let diags = fixture.validate();

    assert_eq!(
        diags.len(),
        1,
        "retry inference should report the nested schema-field typo exactly once: {diags:#?}",
    );
    assert!(
        diags[0].contains("export 'x': type annotation required")
            && diags[0].contains("bad_field")
            && diags[0].contains("unknown attribute `tags.bad_field` on `tg`"),
        "the single diagnostic should identify the nested field typo: {diags:#?}",
    );
}

#[test]
fn duplicate_export_names_do_not_suppress_a_different_params_schema_typo() {
    let fixture = Fixture::direct(&[
        ("a_mixed.crn", "exports {\n  mixed = [\"text\", 1]\n}\n"),
        (
            "b_resource.crn",
            r#"let tg = awscc.elbv2.TargetGroup {
  name = "caller"
}
"#,
        ),
        ("c_typo.crn", "exports {\n  mixed = tg.target_group_ar\n}\n"),
    ]);

    let diags = fixture.validate();

    assert_eq!(
        diags.len(),
        3,
        "the duplicate declaration and both independent inference errors must be reported: {diags:#?}",
    );
    assert!(
        diags.iter().any(|diag| {
            diag.contains("duplicate export 'mixed'")
                && diag.contains("a_mixed.crn")
                && diag.contains("c_typo.crn")
        }),
        "expected the duplicate-export diagnostic with both source files: {diags:#?}",
    );
    assert!(
        diags
            .iter()
            .any(|diag| diag.contains("collection element types disagree")),
        "expected the heterogeneous-list inference diagnostic: {diags:#?}",
    );
    assert!(
        diags.iter().any(|diag| {
            diag.contains("unknown attribute")
                && diag.contains("target_group_ar")
                && diag.contains("tg")
        }),
        "expected the second export's schema-attribute typo: {diags:#?}",
    );
}

#[test]
fn unannotated_export_of_struct_with_nested_union_stays_compatibility_clean() {
    let fixture = Fixture::direct(&[
        (
            "resources.crn",
            r#"let policy = awscc.iam.Policy {
  name = "caller"
}
"#,
        ),
        (
            "exports.crn",
            "exports {\n  doc = policy.policy_document\n}\n",
        ),
    ]);

    let diags = fixture.validate();

    assert!(
        diags.is_empty(),
        "retry must not upgrade Unknown into a lossy inferred type that mismatches its source schema: {diags:#?}",
    );
}

#[test]
fn composition_attribute_typo_export_is_deduplicated_by_cli_shared_ref_validation() {
    let fixture = Fixture::direct(&[(
        "exports.crn",
        "exports {\n  x = instance.target_group_ar\n}\n",
    )]);
    let factories: Vec<Box<dyn ProviderFactory>> = vec![Box::new(AwsccTestFactory)];
    let loaded_providers = carina_core::provider::loaded_provider_snapshot_from_factories(
        Arc::new(factories),
        carina_core::schema::SchemaRegistry::new(),
        carina_core::EnvironmentSnapshot::empty(),
    );
    let provider_context = loaded_providers.provider_context();
    let schemas = loaded_providers.schemas();
    let parsed = carina_core::config_loader::parse_directory(
        &carina_core::paths::ResolvedPath::new(&fixture.caller).unwrap(),
        provider_context,
    )
    .expect("parse directory-scoped fixture");
    let parsed = carina_core::validation::deferred_types::with_session_for_test(
        provider_context,
        |session| {
            carina_core::module_resolver::resolve_modules_with_config(
                parsed,
                &carina_core::paths::ResolvedPath::new(carina_core::config_loader::get_base_dir(
                    &fixture.caller,
                ))
                .unwrap(),
                session,
                schemas.schemas(),
                carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .expect("expand module call")
        },
    );

    // Exercise the same post-expansion inference + ref-validation seam used by
    // CLI validation, where both stages can otherwise report this one typo.
    let analysis = carina_core::parser::AnalysisTree::try_from_file(&parsed).unwrap();
    let inferred_exports =
        carina_core::validation::inference::infer_export_params_with_loaded_provider_schemas(
            &analysis,
            schemas,
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        );
    let bindings = carina_core::binding_index::BindingIndex::from_parsed(
        &parsed,
        schemas.schemas(),
        &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    );
    let mut diagnostics = carina_core::validation::inference::attached_inference_failures(
        inferred_exports.checked_exports(),
    )
    .map(|failure| {
        carina_core::validation::inference::format_inference_error(failure.name, failure.error)
    })
    .collect::<Vec<_>>();
    if let Err(errors) = carina_core::validation::validate_export_param_ref_types_with_bindings(
        inferred_exports.parameters(),
        &bindings,
    ) {
        diagnostics.extend(errors.into_iter().map(|error| error.to_string()));
    }

    assert_eq!(
        diagnostics,
        vec![
            "export 'x': type annotation required: unknown attribute `target_group_ar` on `instance`"
        ],
        "attached inference and the CLI's shared ref validation must report the typo once",
    );
}

#[test]
fn nested_module_chain_accepts_outer_declared_attribute() {
    let temp = tempfile::tempdir().expect("tempdir");
    let inner = temp.path().join("inner");
    let outer = temp.path().join("outer");
    let caller = temp.path().join("caller");
    std::fs::create_dir(&inner).expect("inner directory");
    std::fs::create_dir(&outer).expect("outer directory");
    std::fs::create_dir(&caller).expect("caller directory");

    std::fs::write(
        inner.join("attributes.crn"),
        "attributes {\n  target_group_arn = target_group.target_group_arn\n}\n",
    )
    .expect("inner attributes");
    std::fs::write(
        inner.join("resources.crn"),
        r#"let target_group = awscc.elbv2.TargetGroup {
  name = "inner"
}
"#,
    )
    .expect("inner resources");

    std::fs::write(
        outer.join("module_call.crn"),
        r#"let inner_module = use { source = '../inner' }

let inner_instance = inner_module { }
"#,
    )
    .expect("outer module call");
    std::fs::write(
        outer.join("attributes.crn"),
        "attributes {\n  target_group_arn = inner_instance.target_group_arn\n}\n",
    )
    .expect("outer attributes");

    write_provider(&caller);
    std::fs::write(
        caller.join("module_call.crn"),
        r#"let outer_module = use { source = '../outer' }

let outer_instance = outer_module { }
"#,
    )
    .expect("caller module call");
    std::fs::write(
        caller.join("exports.crn"),
        "exports {\n  x = outer_instance.target_group_arn\n}\n",
    )
    .expect("caller exports");

    let diags = carina_cli::commands::validate::validate_with_factories(
        &carina_core::paths::ResolvedPath::new(&caller).unwrap(),
        factories(),
    );

    assert!(
        diags.is_empty(),
        "nested declared composition attribute should pass: {diags:#?}"
    );
}

#[test]
fn nested_module_attribute_rejects_unknown_inner_module_attribute() {
    let temp = tempfile::tempdir().expect("tempdir");
    let inner = temp.path().join("inner");
    let outer = temp.path().join("outer");
    let caller = temp.path().join("caller");
    std::fs::create_dir(&inner).expect("inner directory");
    std::fs::create_dir(&outer).expect("outer directory");
    std::fs::create_dir(&caller).expect("caller directory");

    std::fs::write(
        inner.join("attributes.crn"),
        "attributes {\n  target_group_arn = target_group.target_group_arn\n}\n",
    )
    .expect("inner attributes");
    std::fs::write(
        inner.join("resources.crn"),
        r#"let target_group = awscc.elbv2.TargetGroup {
  name = "inner"
}
"#,
    )
    .expect("inner resources");

    std::fs::write(
        outer.join("module_call.crn"),
        r#"let inner_module = use { source = '../inner' }

let inner_instance = inner_module { }
"#,
    )
    .expect("outer module call");
    std::fs::write(
        outer.join("attributes.crn"),
        "attributes {\n  target_group_arn = inner_instance.target_group_ar\n}\n",
    )
    .expect("outer attributes");

    write_provider(&caller);
    std::fs::write(
        caller.join("module_call.crn"),
        r#"let outer_module = use { source = '../outer' }

let outer_instance = outer_module { }
"#,
    )
    .expect("caller module call");

    let diags = carina_cli::commands::validate::validate_with_factories(
        &carina_core::paths::ResolvedPath::new(&caller).unwrap(),
        factories(),
    );

    assert_eq!(
        diags.len(),
        1,
        "one bad nested-module output reference should produce exactly one diagnostic: {diags:#?}",
    );
    assert!(
        diags[0].contains("attribute 'target_group_arn': unknown attribute 'target_group_ar'")
            && diags[0].contains("reference inner_instance.target_group_ar")
            && !diags[0].contains("outer_instance.inner_instance.target_group_ar")
            && diags[0].contains("Did you mean 'target_group_arn'?"),
        "diagnostic should preserve the authored inner output path: {diags:#?}",
    );
}
