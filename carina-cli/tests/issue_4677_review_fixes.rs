//! Review round 1: pending prefix admission must agree across command/editor entries.
use carina_cli::{
    fixture_plan::build_plan_from_fixture_path_using, test_support::TestCommandRuntime,
    wiring::LoadedProviderFactory,
};
use carina_core::{
    provider::{BoxFuture, ProviderFactory, ProviderInitialization, ProviderResult},
    schema::{
        AttributeSchema, AttributeType, InputPath, InputPredicate, InputRule, InputRuleCode,
        InputRuleScope, PatternMatch, PatternSpec, ResourceSchema, SchemaRegistry,
        ValidatedProviderSchemaWitness, ValidatedResourceSchema,
    },
};
use std::{fs, sync::Arc};

struct PrefixFactory;
impl ProviderFactory for PrefixFactory {
    fn name(&self) -> &str {
        "prefixcheck"
    }
    fn display_name(&self) -> &str {
        "Prefix admission fixture"
    }
    fn validate_config(
        &self,
        _: &carina_core::provider::CanonicalProviderConfigAttributes,
        _: &carina_core::provider::ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }
    fn create_provider(
        &self,
        _: &carina_core::provider::ProviderSession,
        _: carina_core::provider::InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<ProviderInitialization>> {
        Box::pin(async { unreachable!("schema-only admission fixture") })
    }
    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        vec![
            ResourceSchema::new("Length").attribute(
                AttributeSchema::required(
                    "name",
                    AttributeType::refined_string(None, None, Some((None, Some(32))), None),
                )
                .create_only()
                .build(),
            ),
            ResourceSchema::new("Pattern").attribute(
                AttributeSchema::required(
                    "name",
                    AttributeType::refined_string(
                        None,
                        Some(PatternSpec::new("[a-z0-9-]+", PatternMatch::Full)),
                        None,
                        None,
                    ),
                )
                .create_only()
                .build(),
            ),
            ResourceSchema::new("Rule")
                .attribute(
                    AttributeSchema::required("name", AttributeType::string())
                        .create_only()
                        .build(),
                )
                .input_rule(InputRule::value(
                    InputRuleScope::EveryWrite,
                    InputPath::new("name").unwrap(),
                    InputRuleCode::new("prefix.name.length").unwrap(),
                    InputPredicate::Length {
                        min: None,
                        max: Some(32),
                    },
                )),
        ]
        .into_iter()
        .map(|schema| schema.with_coexisting_replacement().validate().unwrap())
        .collect()
    }
    fn schema_witness(&self) -> ValidatedProviderSchemaWitness {
        ValidatedProviderSchemaWitness::new(
            self.schemas(),
            Default::default(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }
}
fn factories() -> Vec<Box<dyn ProviderFactory>> {
    vec![Box::new(PrefixFactory)]
}
fn fixture(kind: &str, prefix: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("providers.crn"),
        "provider prefixcheck {}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("backend.crn"),
        "backend local { path = 'carina.state.json' }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("main.crn"),
        format!("prefixcheck.{kind} {{ name_prefix = '{prefix}' }}\n"),
    )
    .unwrap();
    dir
}
fn cases() -> [(String, String, &'static str); 3] {
    [
        ("Length".into(), "a".repeat(30), "length 38"),
        ("Pattern".into(), "INVALID-".into(), "pattern"),
        ("Rule".into(), "a".repeat(30), "prefix.name.length"),
    ]
}
#[test]
fn fix1_pending_prefix_validate_checks_declaration_and_input_rules() {
    for (kind, prefix, expected) in cases() {
        let dir = fixture(&kind, &prefix);
        let errors = carina_cli::commands::validate::validate_with_factories(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            LoadedProviderFactory::for_test(factories()),
        );
        println!("{kind} validate: {}", errors.join("\n"));
        assert!(
            errors.iter().any(|error| error.contains(expected)),
            "{kind}: {errors:#?}"
        );
    }
    let dir = fixture("Length", &"a".repeat(24));
    assert!(
        carina_cli::commands::validate::validate_with_factories(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            LoadedProviderFactory::for_test(factories())
        )
        .is_empty()
    );
}
#[test]
fn fix1_pending_prefix_plan_checks_declaration_and_input_rules() {
    for (kind, prefix, expected) in cases() {
        let dir = fixture(&kind, &prefix);
        let result =
            build_plan_from_fixture_path_using(&TestCommandRuntime::new(), dir.path(), |_| {
                LoadedProviderFactory::for_test(factories())
            });
        let errors = match result {
            Ok(fixture) => fixture
                .plan
                .errors()
                .iter()
                .map(|error| error.display_with_project_dir(dir.path()).to_string())
                .collect::<Vec<_>>()
                .join("\n"),
            Err(error) => error.to_string(),
        };
        println!("{kind} plan: {errors}");
        assert!(errors.contains(expected), "{kind}: {errors}");
    }
}
#[test]
fn fix1_pending_prefix_lsp_checks_declaration_and_input_rules() {
    let loaded = carina_core::provider::loaded_provider_snapshot_from_factories(
        Arc::new(factories()),
        SchemaRegistry::new(),
        carina_core::EnvironmentSnapshot::empty(),
    );
    let engine = carina_lsp::diagnostics::DiagnosticEngine::new(
        Arc::new(loaded),
        vec!["prefixcheck".into()],
    );
    for (kind, prefix, expected) in cases() {
        let dir = fixture(&kind, &prefix);
        let path = dir.path().join("main.crn");
        let doc = carina_lsp::document::Document::new_with_path(
            fs::read_to_string(&path).unwrap(),
            path.clone(),
            Arc::new(carina_core::parser::ProviderContext::new(
                carina_core::EnvironmentSnapshot::empty(),
            )),
        );
        let diagnostics = engine.analyze(&doc, Some(&path));
        assert!(
            diagnostics.iter().any(|diagnostic| diagnostic.severity
                == Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR)
                && diagnostic.message.contains(expected)),
            "{kind}: {diagnostics:#?}"
        );
    }
}
