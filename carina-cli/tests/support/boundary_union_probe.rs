//! A union with conversion-bearing siblings makes the committed probe observable.
use carina_core::{provider::*, schema::*};

pub struct UnionProbeFactory;

impl ProviderFactory for UnionProbeFactory {
    fn name(&self) -> &str {
        "mock"
    }
    fn display_name(&self) -> &str {
        "Union probe fixture"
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
        let name = || {
            AttributeType::refined_string(
                Some(TypeIdentity::from_dotted("mock.Name")),
                None,
                None,
                None,
            )
        };
        vec![
            ResourceSchema::new("Source")
                .attribute(
                    AttributeSchema::provider_populated("output", AttributeType::string()).build(),
                )
                .validate()
                .unwrap(),
            ResourceSchema::new("Probe")
                .attribute(
                    AttributeSchema::optional(
                        "choice",
                        AttributeType::union(vec![name(), AttributeType::string()]),
                    )
                    .build(),
                )
                .attribute(
                    AttributeSchema::optional(
                        "config",
                        AttributeType::union(vec![
                            AttributeType::struct_(
                                "Refined",
                                vec![
                                    StructField::required("e", name()).build(),
                                    StructField::required("n", name()).build(),
                                ],
                            ),
                            AttributeType::struct_(
                                "Plain",
                                vec![
                                    StructField::required("e", AttributeType::string()).build(),
                                    // This later member must not replace the first member's conversion verdict.
                                    StructField::required(
                                        "n",
                                        AttributeType::string_member(
                                            StringIdentityLayer::new(
                                                Some(TypeIdentity::from_dotted("mock.Name")),
                                                None,
                                                None,
                                                None,
                                            ),
                                            StringMemberConstraints::new(
                                                Some(PatternSpec::new(
                                                    "different",
                                                    PatternMatch::Full,
                                                )),
                                                None,
                                            ),
                                        ),
                                    )
                                    .build(),
                                ],
                            ),
                        ]),
                    )
                    .build(),
                )
                .validate()
                .unwrap(),
        ]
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

// Two interpolation parts exercise deferred construction; a lone reference keeps declared-source admission.
pub const SOURCE: &str = "provider mock {}\nlet p = mock.Source {}\nmock.Probe { choice = \"${''}${p.output}\" config = { e = \"${''}${p.output}\", n = 'ok' as mock.Name } }\nexports { value: mock.Name | String = \"${''}${p.output}\" }\n";
