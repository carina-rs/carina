//! Schema-only lossy projections through real directory validation.
use carina_core::{provider::*, schema::*};

pub struct LossyExportFactory;

impl ProviderFactory for LossyExportFactory {
    fn name(&self) -> &str {
        "mock"
    }
    fn display_name(&self) -> &str {
        "Lossy export fixture"
    }
    fn validate_config(
        &self,
        _: &CanonicalProviderConfigAttributes,
        _: &ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }
    fn create_provider(
        &self,
        _: &ProviderSession,
        _: InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<ProviderInitialization>> {
        panic!("schema-only validation")
    }
    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        let mut schemas = carina_provider_mock::builtin_schemas();
        let wrapper = AttributeType::struct_(
            "Wrapper",
            vec![
                StructField::required(
                    "principal",
                    AttributeType::union(vec![
                        AttributeType::struct_(
                            "ServicePrincipal",
                            vec![StructField::required("service", AttributeType::string()).build()],
                        ),
                        AttributeType::string(),
                    ]),
                )
                .build(),
                StructField::required(
                    "some_union_field",
                    AttributeType::union(vec![AttributeType::int(), AttributeType::string()]),
                )
                .build(),
            ],
        );
        schemas.push(
            ResourceSchema::new("LossySource")
                .attribute(
                    AttributeSchema::provider_populated("count", AttributeType::int()).build(),
                )
                .attribute(
                    AttributeSchema::optional("exact_string", AttributeType::string()).build(),
                )
                .attribute(
                    AttributeSchema::optional(
                        "tenancy",
                        AttributeType::enum_(
                            TypeIdentity::new(Some("mock"), ["LossySource"], "Tenancy"),
                            Some(vec!["default".into(), "dedicated".into()]),
                            vec![],
                            None,
                            None,
                        ),
                    )
                    .build(),
                )
                .attribute(
                    AttributeSchema::optional(
                        "zone",
                        AttributeType::enum_(
                            TypeIdentity::new(Some("mock"), ["LossySource"], "AvailabilityZone"),
                            None,
                            vec![],
                            Some(std::sync::Arc::new(|_| Ok(()))),
                            None,
                        ),
                    )
                    .build(),
                )
                .attribute(AttributeSchema::provider_populated("wrapper", wrapper).build())
                .validate()
                .unwrap(),
        );
        schemas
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
