use carina_core::provider::*;
use carina_core::schema::{ValidatedProviderSchemaWitness, ValidatedResourceSchema};

pub struct NativeConfigErrorFactory(pub ProviderError);

impl ProviderFactory for NativeConfigErrorFactory {
    fn name(&self) -> &str {
        "mock"
    }
    fn display_name(&self) -> &str {
        "native configuration error fixture"
    }

    fn validate_config(
        &self,
        _: &CanonicalProviderConfigAttributes,
        _: &ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Err(self.0.clone())
    }
    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        Vec::new()
    }
    fn schema_witness(&self) -> ValidatedProviderSchemaWitness {
        ValidatedProviderSchemaWitness::new(
            self.schemas(),
            carina_core::schema::ValidatedConfigSchema::validate(std::collections::BTreeMap::from(
                [
                    ("token".into(), carina_core::schema::AttributeType::string()),
                    (
                        "__mock_validate_config_cause__".into(),
                        carina_core::schema::AttributeType::string(),
                    ),
                    (
                        "__mock_validate_config_captured_cause__".into(),
                        carina_core::schema::AttributeType::string(),
                    ),
                ],
            ))
            .unwrap(),
            Vec::new(),
        )
        .unwrap()
    }
    fn create_provider(
        &self,
        _: &ProviderSession,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
        unreachable!("failed configuration must not initialize a provider")
    }
}
