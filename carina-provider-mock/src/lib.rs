pub mod references;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use carina_core::parser::ProviderLoadingConfig;
use carina_core::provider::{
    AppliedIdentifier, AppliedState, BoxFuture, CreateAttempt, CreateFailure, CreateOutcome,
    CreateRequest, Observation, PartialReadDiagnostic, PatchOp, PendingToken, Provider,
    ProviderError, ProviderNormalizer, ProviderResult, ReadOutcome, ReadRequest,
    Resume as CoreResume, ResumeCreateRequest, ResumeFailure, ResumeOutcome, SavedAttrs, Sent,
    StateTransformMap, UpdateOutcome, UpdateRequest,
};
#[cfg(test)]
use carina_core::provider::{
    HostCreateFailureKind as CreateFailureKind, HostCreateOutcomeKind as CreateOutcomeKind,
    InFlightCreate, InFlightPersistence, ResumeFailureKind, ResumeOutcomeKind,
};
use carina_core::resource::{
    ConcreteValue, Resource, ResourceId, SnapshotValue, State, StateValueLeaf, Value,
};
use carina_core::schema::{
    AttributeSchema, AttributeType, ResourceSchema, StructField, ValidatedConfigSchema,
    ValidatedProviderSchemaWitness, ValidatedResourceSchema,
};
use carina_core::value::PersistedValue;
use serde::{Deserialize, Serialize};

mod behavior;
mod scope;
pub use behavior::*;
pub use scope::MockScope;

pub const BUILTIN_PROVIDER_NAME: &str = "mock";
pub const VALUE_KINDS_DEFAULT: &str = "schema-default";
const WRITE_ONLY_PASSWORD_ATTRIBUTE: &str = "password";
const WRITE_ONLY_CREATE_SECRET_ATTRIBUTE: &str = "create_secret";
const WRITE_ONLY_PINNED_SECRET_ATTRIBUTE: &str = "pinned_secret";
const NESTED_WRITE_ONLY_ATTRIBUTE: &str = "oidc_config";
const NESTED_WRITE_ONLY_FIELD: &str = "client_secret";
const LIST_WRITE_ONLY_ATTRIBUTE: &str = "actions";
const SERVER_ADDED_LIST_RESOURCE_TYPE: &str = "test.server_added_list";
const KEYED_PARTIAL_UPDATE_RESOURCE_TYPE: &str = "test.keyed_partial_update_list";
const SERVER_ADDED_LIST_ATTRIBUTE: &str = "target_group_attributes";
const SERVER_ADDED_LIST_DEFAULTS: &[(&str, &str)] = &[
    ("stickiness.type", "lb_cookie"),
    ("load_balancing.algorithm.type", "round_robin"),
];

const MOCK_STATE_VERSION: u32 = 3;

/// The output fixture models a provider returning one protected scalar beside
/// an ordinary provider-populated result. Keep this policy in the mock read
/// boundary so the provider-less fixture harness uses the same observation.
pub fn protect_data_source_outputs(
    id: &ResourceId,
    mut attributes: BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    if id.resource_type == "test.PlanOutputs"
        && let Some(token) = attributes.get_mut("token")
    {
        *token = Value::Deferred(carina_core::resource::DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(token.clone()),
        ));
    }
    attributes
}

type MockAttributes = HashMap<String, PersistedValue>;
type RawMockAttributes = HashMap<String, serde_json::Value>;

#[derive(Clone, Default)]
struct MockStates {
    states: HashMap<AppliedIdentifier, MockAttributes>,
    // Address-selected data-source responses are test controls, not objects.
    data_sources: HashMap<String, MockAttributes>,
}

enum MockReadTarget<'a> {
    Managed(&'a AppliedIdentifier),
    DataSource,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodedMockStateFile {
    version: u32,
    states: HashMap<AppliedIdentifier, RawMockAttributes>,
    #[serde(default)]
    data_sources: HashMap<String, RawMockAttributes>,
}

#[derive(Serialize)]
struct MockStateFileRef<'a> {
    version: u32,
    states: &'a HashMap<AppliedIdentifier, MockAttributes>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    data_sources: &'a HashMap<String, MockAttributes>,
}

#[derive(Debug)]
struct MockStateValueDecodeError {
    store_key: String,
    attribute_key: String,
    source: serde_json::Error,
}

impl std::fmt::Display for MockStateValueDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "mock state store key {:?} attribute {:?} is not valid persisted JSON",
            self.store_key, self.attribute_key
        )
    }
}

impl std::error::Error for MockStateValueDecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Return whether Carina selects its built-in mock provider.
///
/// This is the single selection rule shared by provider routing and schema
/// registration. The built-in implementation is selected either for the
/// legacy no-provider fallback, or for an explicit source-less default
/// `provider mock {}` whose provider factory was not loaded. A sourced mock
/// always belongs to the plugin path, including when that plugin failed to
/// load.
pub fn uses_builtin_provider<'a>(
    provider_configs: impl IntoIterator<Item = &'a ProviderLoadingConfig>,
    provider_is_loaded: impl FnOnce(&str) -> bool,
) -> bool {
    let mut provider_configs = provider_configs.into_iter().peekable();
    if provider_configs.peek().is_none() {
        return true;
    }

    provider_configs.any(|config| {
        config.is_default() && config.name() == BUILTIN_PROVIDER_NAME && config.source().is_none()
    }) && !provider_is_loaded(BUILTIN_PROVIDER_NAME)
}

/// Schemas exposed by Carina's built-in `provider mock {}` implementation.
pub fn builtin_schemas() -> Vec<ValidatedResourceSchema> {
    let schemas = vec![
        pattern_mode_schema(),
        input_rule_schema(),
        desired_input_rule_schema(),
        estimated_input_rule_schema(),
        input_rule_schema_for("test.creation_conflicting").with_conflicting_replacement(),
        ResourceSchema::new("test.resource")
            .attribute(AttributeSchema::optional("computed", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional(
                    "domain_validation_options",
                    AttributeType::list(AttributeType::string()),
                )
                .build(),
            )
            .attribute(
                AttributeSchema::required("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional("tags", AttributeType::map(AttributeType::string()))
                    .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    "rules",
                    AttributeType::list(AttributeType::struct_(
                        "Rule",
                        vec![
                            StructField::optional("action", AttributeType::string()).build(),
                            StructField::optional(
                                "conditions",
                                AttributeType::list(AttributeType::struct_(
                                    "Condition",
                                    vec![
                                        StructField::optional("value", AttributeType::string())
                                            .build(),
                                    ],
                                )),
                            )
                            .with_block_name("condition")
                            .build(),
                        ],
                    )),
                )
                .with_block_name("rule")
                .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    "lifecycle_configuration",
                    AttributeType::struct_(
                        "LifecycleConfiguration",
                        vec![
                            StructField::optional(
                                "transitions",
                                AttributeType::list(AttributeType::struct_(
                                    "Transition",
                                    vec![
                                        StructField::optional(
                                            "storage_class",
                                            AttributeType::string(),
                                        )
                                        .build(),
                                    ],
                                )),
                            )
                            .with_block_name("transition")
                            .build(),
                            StructField::optional(
                                "transition",
                                AttributeType::struct_(
                                    "Transition",
                                    vec![
                                        StructField::optional(
                                            "storage_class",
                                            AttributeType::string(),
                                        )
                                        .build(),
                                    ],
                                ),
                            )
                            .build(),
                        ],
                    ),
                )
                .build(),
            )
            .attribute(
                AttributeSchema::provider_populated("identifier", AttributeType::string()).build(),
            )
            .attribute(AttributeSchema::optional("comment", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional(
                    NESTED_WRITE_ONLY_ATTRIBUTE,
                    AttributeType::struct_(
                        "OidcConfig",
                        vec![
                            StructField::required("issuer", AttributeType::string()).build(),
                            StructField::required(NESTED_WRITE_ONLY_FIELD, AttributeType::string())
                                .write_only()
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    LIST_WRITE_ONLY_ATTRIBUTE,
                    AttributeType::list(AttributeType::struct_(
                        "Action",
                        vec![
                            StructField::required("order", AttributeType::int()).build(),
                            StructField::required("type", AttributeType::string()).build(),
                            StructField::optional("target", AttributeType::string()).build(),
                            StructField::optional(
                                "forward_config",
                                AttributeType::struct_(
                                    "ActionForwardConfig",
                                    vec![
                                        StructField::required(
                                            "stickiness_enabled",
                                            AttributeType::bool(),
                                        )
                                        .build(),
                                        StructField::required("weight", AttributeType::int())
                                            .build(),
                                    ],
                                ),
                            )
                            .build(),
                            StructField::optional(
                                "oidc",
                                AttributeType::struct_(
                                    "ActionOidcConfig",
                                    vec![
                                        StructField::required("issuer", AttributeType::string())
                                            .build(),
                                        StructField::optional(
                                            NESTED_WRITE_ONLY_FIELD,
                                            AttributeType::string(),
                                        )
                                        .write_only()
                                        .build(),
                                        StructField::optional("scope", AttributeType::string())
                                            .build(),
                                    ],
                                ),
                            )
                            .build(),
                        ],
                    )),
                )
                .build(),
            )
            .attribute(
                AttributeSchema::optional(WRITE_ONLY_PASSWORD_ATTRIBUTE, AttributeType::string())
                    .write_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    WRITE_ONLY_CREATE_SECRET_ATTRIBUTE,
                    AttributeType::string(),
                )
                .create_only()
                .write_only()
                .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    WRITE_ONLY_PINNED_SECRET_ATTRIBUTE,
                    AttributeType::string(),
                )
                .non_removable()
                .write_only()
                .build(),
            )
            .attribute(
                AttributeSchema::optional("replacement_key", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional("non_removable_value", AttributeType::string())
                    .non_removable()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    "choice",
                    AttributeType::union(vec![
                        AttributeType::struct_(
                            "StringChoice",
                            vec![StructField::required("value", AttributeType::string()).build()],
                        ),
                        AttributeType::struct_(
                            "IntegerChoice",
                            vec![StructField::required("number", AttributeType::int()).build()],
                        ),
                    ]),
                )
                .build(),
            )
            .attribute(AttributeSchema::optional("web_acl_arn", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("parent", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("parent_name", AttributeType::string()).build())
            .with_unique_name_attribute("name"),
        ResourceSchema::new("test.default_prevent_destroy")
            .attribute(
                AttributeSchema::required("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .with_unique_name_attribute("name")
            .default_prevent_destroy(),
        ResourceSchema::new(SERVER_ADDED_LIST_RESOURCE_TYPE)
            .attribute(
                AttributeSchema::required("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(AttributeSchema::optional("description", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional(
                    SERVER_ADDED_LIST_ATTRIBUTE,
                    AttributeType::list(AttributeType::struct_(
                        "ServerAddedAttribute",
                        vec![
                            StructField::required("key", AttributeType::string()).build(),
                            StructField::required("value", AttributeType::string()).build(),
                        ],
                    )),
                )
                .with_block_name("target_group_attribute")
                .build(),
            )
            .with_unique_name_attribute("name"),
        ResourceSchema::new(KEYED_PARTIAL_UPDATE_RESOURCE_TYPE)
            .attribute(
                AttributeSchema::required("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(AttributeSchema::optional("description", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional(
                    SERVER_ADDED_LIST_ATTRIBUTE,
                    AttributeType::list(AttributeType::struct_(
                        "KeyedPartialUpdateAttribute",
                        vec![
                            StructField::required("key", AttributeType::string()).build(),
                            StructField::required("value", AttributeType::string()).build(),
                        ],
                    )),
                )
                .with_block_name("target_group_attribute")
                .keyed_partial_update("key")
                .build(),
            )
            .with_unique_name_attribute("name"),
        ResourceSchema::new("test.deferred_source")
            .attribute(
                AttributeSchema::required("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    "replacement_options",
                    AttributeType::map(AttributeType::string()),
                )
                .create_only()
                .build(),
            )
            .attribute(
                AttributeSchema::provider_populated(
                    "generated_strings",
                    AttributeType::list(AttributeType::string()),
                )
                .build(),
            )
            .attribute(
                AttributeSchema::provider_populated(
                    "generated_rules",
                    AttributeType::list(AttributeType::struct_(
                        "GeneratedRule",
                        vec![StructField::optional("action", AttributeType::string()).build()],
                    )),
                )
                .build(),
            )
            .with_unique_name_attribute("name"),
    ]
    .into_iter()
    .chain(anonymous_identity_schemas().into_iter().map(|schema| {
        if schema.resource_type() == "budgets.Budget" {
            schema.attribute(
                AttributeSchema::optional("cost_filters", AttributeType::string()).build(),
            )
        } else {
            schema
        }
    }))
    .chain([
        ResourceSchema::new("compute.Instance")
            .attribute(
                AttributeSchema::optional("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional("cluster_name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(AttributeSchema::provider_populated("arn", AttributeType::string()).build()),
        ResourceSchema::new("example.thing")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build()),
        ResourceSchema::new("example.consumer")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("plain", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("ref_only", AttributeType::string()).build())
            .attribute(AttributeSchema::optional("prefix", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional("nested", AttributeType::map(AttributeType::string()))
                    .build(),
            )
            .attribute(
                AttributeSchema::optional("list", AttributeType::list(AttributeType::string()))
                    .build(),
            ),
        ResourceSchema::new("iam.Role")
            .attribute(
                AttributeSchema::optional("role_name", AttributeType::string())
                    .create_only()
                    .identity()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional("path", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional("max_session_duration", AttributeType::int())
                    .create_only()
                    .build(),
            )
            .attribute(AttributeSchema::optional("description", AttributeType::string()).build())
            .with_unique_name_attribute("role_name"),
        ResourceSchema::new("logs.LogGroup")
            .attribute(
                AttributeSchema::optional("log_group_name", AttributeType::string())
                    .create_only()
                    .identity()
                    .build(),
            )
            .with_unique_name_attribute("log_group_name"),
        ResourceSchema::new("iam.Roles").attribute(
            AttributeSchema::optional("names", AttributeType::list(AttributeType::string()))
                .build(),
        ),
        ResourceSchema::new("iam.Roles")
            .attribute(AttributeSchema::optional("name_regex", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional("names", AttributeType::list(AttributeType::string()))
                    .build(),
            )
            .as_data_source(),
        ResourceSchema::new("test.PlanOutputs")
            .attribute(AttributeSchema::optional("name_regex", AttributeType::string()).build())
            .attribute(
                AttributeSchema::provider_populated("public_result", AttributeType::string())
                    .build(),
            )
            .attribute(
                AttributeSchema::provider_populated("token", AttributeType::string()).build(),
            )
            .as_data_source(),
        ResourceSchema::new("test.Thing")
            .attribute(AttributeSchema::required("name", AttributeType::string()).build())
            .with_unique_name_attribute("name"),
    ]);

    schemas
        .map(|schema| {
            schema
                .validate()
                .expect("built-in mock resource schema must be valid")
        })
        .chain(std::iter::once(references::resource_schema()))
        .collect()
}

/// Portable export-value fixture exposed by the WASM mock for older CLIs.
pub fn value_kinds_schema() -> ResourceSchema {
    ResourceSchema::new("test.value_kinds")
        .attribute(
            AttributeSchema::required("name", AttributeType::string())
                .create_only()
                .build(),
        )
        .attribute(AttributeSchema::optional("count", AttributeType::int()).build())
        .attribute(AttributeSchema::optional("enabled", AttributeType::bool()).build())
        .attribute(AttributeSchema::optional("ratio", AttributeType::float()).build())
        .attribute(
            AttributeSchema::optional(
                "mode",
                AttributeType::enum_with_base(
                    carina_core::schema::TypeIdentity::new(
                        Some("mock"),
                        ["test", "value_kinds"],
                        "Mode",
                    ),
                    AttributeType::refined_string(
                        None,
                        Some(carina_core::schema::PatternSpec::new(
                            "read-(only|write)",
                            carina_core::schema::PatternMatch::Full,
                        )),
                        None,
                        None,
                    ),
                    None,
                    Vec::new(),
                    None,
                    Some(carina_core::schema::DslTransform::HyphenToUnderscore),
                ),
            )
            .build(),
        )
        .attribute(
            AttributeSchema::optional("defaulted", AttributeType::string())
                .with_default(Value::Concrete(ConcreteValue::String(
                    VALUE_KINDS_DEFAULT.into(),
                )))
                .build(),
        )
        .attribute(AttributeSchema::optional("normalized", AttributeType::string()).build())
        .with_unique_name_attribute("name")
}

/// Both modes deliberately share the same unanchored source for transport/e2e tests.
pub fn pattern_mode_schema() -> ResourceSchema {
    use carina_core::schema::{PatternMatch, PatternReason, PatternSpec};
    ResourceSchema::new("test.pattern_modes")
        .attribute(
            AttributeSchema::optional(
                "full",
                AttributeType::refined_string(
                    None,
                    Some(PatternSpec::new("abc", PatternMatch::Full)),
                    None,
                    None,
                ),
            )
            .build(),
        )
        .attribute(
            AttributeSchema::optional(
                "substring",
                AttributeType::refined_string(
                    None,
                    Some(PatternSpec::new(
                        "abc",
                        PatternMatch::Substring {
                            reason: PatternReason::new(
                                "Fixture exercises deliberate substring validation",
                            )
                            .unwrap(),
                        },
                    )),
                    None,
                    None,
                ),
            )
            .build(),
        )
}

/// Portable creation-declaration fixture shared by native and WASM schemas.
pub fn input_rule_schema() -> ResourceSchema {
    input_rule_schema_for("test.creation_constrained").with_coexisting_replacement()
}

/// Refined output declarations for static admission of unresolved templates.
pub fn estimated_input_rule_schema() -> ResourceSchema {
    ResourceSchema::new("test.estimated_input")
        .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
        .attribute(
            AttributeSchema::optional("generation", AttributeType::int())
                .create_only()
                .build(),
        )
        .attribute(
            AttributeSchema::provider_populated(
                "short_part",
                AttributeType::refined_string(
                    None,
                    Some(carina_core::schema::PatternSpec::new(
                        "^[a-z]+$",
                        carina_core::schema::PatternMatch::Full,
                    )),
                    Some((Some(3), Some(5))),
                    None,
                ),
            )
            .build(),
        )
        .attribute(
            AttributeSchema::provider_populated(
                "long_part",
                AttributeType::refined_string(
                    None,
                    Some(carina_core::schema::PatternSpec::new(
                        "^[a-z]+$",
                        carina_core::schema::PatternMatch::Full,
                    )),
                    Some((Some(20), Some(30))),
                    None,
                ),
            )
            .build(),
        )
        .input_rule(carina_core::schema::InputRule::value(
            carina_core::schema::InputRuleScope::CreateOnly,
            carina_core::schema::InputPath::new("name").unwrap(),
            carina_core::schema::InputRuleCode::new("mock.name.length").unwrap(),
            carina_core::schema::InputPredicate::Length {
                min: Some(3),
                max: Some(16),
            },
        ))
}

fn input_rule_schema_for(resource_type: &str) -> ResourceSchema {
    ResourceSchema::new(resource_type)
        .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
        .attribute(
            AttributeSchema::optional("generation", AttributeType::int())
                .create_only()
                .build(),
        )
        .attribute(AttributeSchema::optional("comment", AttributeType::string()).build())
        .input_rule(carina_core::schema::InputRule::value(
            carina_core::schema::InputRuleScope::CreateOnly,
            carina_core::schema::InputPath::new("name").unwrap(),
            carina_core::schema::InputRuleCode::new("mock.name.not_ipv4").unwrap(),
            carina_core::schema::InputPredicate::NotIpv4,
        ))
}

/// Desired-only reserved tag-key fixture, shared by native and WASM paths.
pub fn desired_input_rule_schema() -> ResourceSchema {
    input_rule_schema_for("test.input_constrained")
        .with_coexisting_replacement()
        .attribute(
            AttributeSchema::optional("tags", AttributeType::map(AttributeType::string())).build(),
        )
        .input_rule(carina_core::schema::InputRule::new(
            carina_core::schema::InputRuleScope::EveryWrite,
            carina_core::schema::InputRuleTarget::MapKeys(
                carina_core::schema::InputPath::new("tags").unwrap(),
            ),
            carina_core::schema::InputRuleCode::new("mock.tags.reserved_prefix").unwrap(),
            carina_core::schema::InputPredicate::ForbiddenPrefix {
                prefix: carina_core::schema::NonEmptyString::new("aws:").unwrap(),
                ignore_ascii_case: true,
            },
        ))
}

/// Portable unique-list fixture shared by native diagnostics and the WASM mock.
pub fn unique_list_schema() -> ResourceSchema {
    use carina_core::schema::{ListElements, TypeIdentity};

    let claim_keys = AttributeType::refined_list(
        AttributeType::enum_(
            TypeIdentity::new(Some("mock"), ["actions", "OidcSubject"], "ClaimKey"),
            Some(vec!["repo".into(), "context".into()]),
            Vec::new(),
            None,
            None,
        ),
        true,
        Some((Some(1), None)),
        ListElements::Unique,
    );
    ResourceSchema::new("actions.OidcSubject")
        .attribute(AttributeSchema::required("claim_keys", claim_keys.clone()).build())
        .attribute(
            AttributeSchema::optional(
                "claim_keys_or_number",
                AttributeType::union(vec![claim_keys, AttributeType::int()]),
            )
            .build(),
        )
}

/// Identity schemas shared by the built-in and process mock providers.
pub fn anonymous_identity_schemas() -> Vec<ResourceSchema> {
    vec![
        ResourceSchema::new("test.nested_identity")
            .attribute(
                AttributeSchema::required(
                    "identity",
                    AttributeType::struct_(
                        "NestedIdentity",
                        vec![
                            StructField::required("key", AttributeType::string())
                                .create_only()
                                .identity()
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .attribute(AttributeSchema::optional("description", AttributeType::string()).build()),
        ResourceSchema::new("test.unique_identity")
            .attribute(
                AttributeSchema::required("name", AttributeType::string())
                    .create_only()
                    .identity()
                    .build(),
            )
            .attribute(
                AttributeSchema::required("replacement_key", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(AttributeSchema::optional("description", AttributeType::string()).build())
            .with_unique_name_attribute("name"),
        ResourceSchema::new("budgets.Budget")
            .attribute(
                AttributeSchema::required(
                    "budget",
                    AttributeType::struct_(
                        "BudgetData",
                        vec![
                            StructField::optional("budget_name", AttributeType::string())
                                .create_only()
                                .identity()
                                .build(),
                            StructField::required("budget_type", AttributeType::string()).build(),
                            StructField::required("time_unit", AttributeType::string()).build(),
                        ],
                    ),
                )
                .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    "notifications_with_subscribers",
                    AttributeType::list(AttributeType::struct_(
                        "NotificationWithSubscribers",
                        vec![
                            StructField::required("notification_type", AttributeType::string())
                                .build(),
                            StructField::required("threshold", AttributeType::float()).build(),
                        ],
                    )),
                )
                .create_only()
                .build(),
            ),
        ResourceSchema::new("route53.HostedZone")
            .attribute(
                AttributeSchema::required("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(AttributeSchema::provider_populated("id", AttributeType::string()).build()),
        ResourceSchema::new("route53.RecordSet")
            .attribute(
                AttributeSchema::required("hosted_zone_id", AttributeType::string())
                    .create_only()
                    .identity()
                    .build(),
            )
            .attribute(
                AttributeSchema::required("name", AttributeType::string())
                    .create_only()
                    .identity()
                    .build(),
            )
            .attribute(
                AttributeSchema::required("type", AttributeType::string())
                    .create_only()
                    .identity()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    "resource_records",
                    AttributeType::list(AttributeType::string()),
                )
                .create_only()
                .build(),
            ),
    ]
}

/// Values generated by the mock provider after a resource is created.
pub fn generated_attribute(
    resource_type: &str,
    identity: Option<&str>,
    name: Option<&str>,
) -> Option<(&'static str, String)> {
    match resource_type {
        "test.resource" => name
            .or(identity)
            .map(|identity| ("identifier", format!("{identity}-id"))),
        "route53.HostedZone" => identity.map(|identity| ("id", format!("{identity}-id"))),
        "test.value_kinds" => Some(("defaulted", VALUE_KINDS_DEFAULT.to_owned())),
        _ => None,
    }
}

/// Aggregate schema witness exposed by Carina's built-in mock provider.
pub fn builtin_schema_witness() -> ValidatedProviderSchemaWitness {
    ValidatedProviderSchemaWitness::new_with_functions(
        builtin_schemas(),
        ValidatedConfigSchema::default(),
        Vec::new(),
        function_declarations(),
    )
    .expect("built-in mock schemas form a valid provider-wide witness")
}

pub struct MockProvider {
    function_instance: String,
    behavior: MockBehavior,
    scope: MockScope,
    telemetry: Arc<scope::UpdateTelemetry>,
    failed_updates: Mutex<HashSet<ResourceId>>,
}

/// One invocation owns the storage scope and update telemetry shared by all aliases.
#[derive(Clone)]
pub struct ConfiguredBuiltinMock {
    behavior: MockBehavior,
    scope: MockScope,
    telemetry: Arc<scope::UpdateTelemetry>,
}

impl ConfiguredBuiltinMock {
    pub fn new(behavior: MockBehavior, scope: MockScope) -> Self {
        let telemetry = Arc::new(scope::UpdateTelemetry::new(&behavior.observations));
        Self {
            behavior,
            scope,
            telemetry,
        }
    }
    /// Seal the built-in provider until it enters `ProviderBoundary`.
    pub fn create_provider(&self) -> carina_core::provider::UnboundProvider {
        carina_core::provider::UnboundProvider::new(Box::new(self.unbound_provider()))
    }

    fn unbound_provider(&self) -> MockProvider {
        MockProvider {
            function_instance: "mock".into(),
            behavior: self.behavior.clone(),
            scope: self.scope.clone(),
            telemetry: self.telemetry.clone(),
            failed_updates: Mutex::new(HashSet::new()),
        }
    }
    pub fn create_normalizer(&self) -> MockNormalizer {
        MockNormalizer {
            observations: self.behavior.observations.clone(),
        }
    }
}

impl carina_core::provider::ProviderFactory for ConfiguredBuiltinMock {
    fn name(&self) -> &str {
        BUILTIN_PROVIDER_NAME
    }
    fn display_name(&self) -> &str {
        "Mock provider"
    }
    fn validate_config(
        &self,
        _: &carina_core::provider::CanonicalProviderConfigAttributes,
        _session: &carina_core::provider::ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }
    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        builtin_schemas()
    }
    fn schema_witness(&self) -> ValidatedProviderSchemaWitness {
        builtin_schema_witness()
    }
    fn create_provider(
        &self,
        session: &carina_core::provider::ProviderSession,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
        let mut provider = self.unbound_provider();
        provider.function_instance = session.binding().unwrap_or("mock").to_owned();
        Box::pin(async move {
            Ok(carina_core::provider::UnboundProvider::new(
                Box::new(provider) as Box<dyn carina_core::provider::Provider>,
            ))
        })
    }
}

/// Normalization has no store and cannot initialize provider telemetry or CRUD.
#[derive(Clone)]
pub struct MockNormalizer {
    observations: MockObservations,
}

// The explicit normalizer-only pipeline retains its observation hooks. Ordinary
// built-in provider routing has always used the default no-op normalizer.
impl carina_core::provider::ProviderFactory for MockNormalizer {
    fn name(&self) -> &str {
        BUILTIN_PROVIDER_NAME
    }
    fn display_name(&self) -> &str {
        "Mock normalizer"
    }
    fn validate_config(
        &self,
        _: &carina_core::provider::CanonicalProviderConfigAttributes,
        _: &carina_core::provider::ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }
    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        builtin_schemas()
    }
    fn schema_witness(&self) -> ValidatedProviderSchemaWitness {
        builtin_schema_witness()
    }
    fn create_provider(
        &self,
        _: &carina_core::provider::ProviderSession,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
        Box::pin(async {
            Err(ProviderError::internal(
                "normalizer-only factory cannot create providers",
            ))
        })
    }
    fn create_normalizer(
        &self,
        _: &carina_core::provider::ProviderSession,
    ) -> BoxFuture<'_, ProviderResult<Box<dyn ProviderNormalizer>>> {
        let normalizer = self.clone();
        Box::pin(async move { Ok(Box::new(normalizer) as Box<dyn ProviderNormalizer>) })
    }
}

struct ReadOutcomeGuard {
    path: Option<PathBuf>,
    completed: bool,
}

impl ReadOutcomeGuard {
    fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            completed: false,
        }
    }

    fn complete(&mut self) {
        self.completed = true;
        if let Some(path) = &self.path {
            let _ = fs::write(path, "completed\n");
        }
    }
}

impl Drop for ReadOutcomeGuard {
    fn drop(&mut self) {
        if !self.completed
            && let Some(path) = &self.path
        {
            let _ = fs::write(path, "abandoned\n");
        }
    }
}

impl scope::ScopeLock<'_> {
    fn load_states_for_operation(&self) -> ProviderResult<MockStates> {
        self.load()
            .map_err(|error| ProviderError::internal_caused_by("Failed to load mock state", error))
    }
}

impl MockProvider {
    fn resolve_reference_requests(
        &self,
        requests: Vec<carina_plugin_sdk::types::ReferenceRequest>,
    ) -> ProviderResult<
        Vec<
            Result<
                carina_plugin_sdk::types::ReferenceOutcome,
                carina_plugin_sdk::types::ReferenceError,
            >,
        >,
    > {
        let table = match &self.behavior.reference_table {
            Some(table) => serde_json::from_str(table).map_err(|error| {
                ProviderError::invalid_input_caused_by("Invalid mock reference table", error)
            })?,
            None => references::ReferenceTable::new(),
        };
        Ok(references::resolve_authoring(&table, requests))
    }

    fn canonicalize_mock_reference_write<P: StateValueLeaf, M>(
        &self,
        id: &ResourceId,
        attributes: &mut M,
    ) -> ProviderResult<()>
    where
        M: Extend<(String, Value<P>)>,
        for<'a> &'a M: IntoIterator<Item = (&'a String, &'a Value<P>)>,
    {
        if id.resource_type != "test.reference" || self.behavior.reference_echo_alias {
            return Ok(());
        }
        for name in ["key", "fixed_key"] {
            let Some(Value::Concrete(ConcreteValue::String(raw))) = (&*attributes)
                .into_iter()
                .find_map(|(key, value)| (key == name).then_some(value))
            else {
                continue;
            };
            let request = carina_plugin_sdk::types::ReferenceRequest {
                ty: carina_plugin_sdk::types::TypeIdentity {
                    provider: "mock".into(),
                    segments: vec!["keys".into(), "Key".into()],
                    kind: "Reference".into(),
                },
                value: raw.expose_plaintext().into(),
            };
            let mut results = self.resolve_reference_requests(vec![request])?;
            if let Some(Ok(carina_plugin_sdk::types::ReferenceOutcome::Resolved(value))) =
                results.pop()
            {
                attributes.extend(std::iter::once((
                    name.into(),
                    Value::Concrete(ConcreteValue::String(value.into())),
                )));
            }
        }
        Ok(())
    }

    fn decode_state_file(content: &str) -> io::Result<MockStates> {
        let file: EncodedMockStateFile = serde_json::from_str(content)
            .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
        if file.version != MOCK_STATE_VERSION {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "unsupported mock state version {}; expected {MOCK_STATE_VERSION}",
                    file.version
                ),
            ));
        }
        fn decode_attributes(
            store_key: &str,
            attributes: RawMockAttributes,
        ) -> io::Result<MockAttributes> {
            attributes
                .into_iter()
                .map(|(attribute_key, value)| {
                    let value = serde_json::from_value(value).map_err(|source| {
                        io::Error::new(
                            ErrorKind::InvalidData,
                            MockStateValueDecodeError {
                                store_key: store_key.to_owned(),
                                attribute_key: attribute_key.clone(),
                                source,
                            },
                        )
                    })?;
                    Ok((attribute_key, value))
                })
                .collect()
        }
        let states = file
            .states
            .into_iter()
            .map(|(identifier, attributes)| {
                let attributes = decode_attributes(identifier.as_str(), attributes)?;
                Ok((identifier, attributes))
            })
            .collect::<io::Result<_>>()?;
        let data_sources = file
            .data_sources
            .into_iter()
            .map(|(address, attributes)| {
                let attributes = decode_attributes(&address, attributes)?;
                Ok((address, attributes))
            })
            .collect::<io::Result<_>>()?;
        Ok(MockStates {
            states,
            data_sources,
        })
    }

    fn lock_state_file(&self) -> ProviderResult<scope::ScopeLock<'_>> {
        self.scope
            .lock()
            .map_err(|error| ProviderError::internal_caused_by("Failed to lock mock state", error))
    }

    fn resource_address(id: &ResourceId) -> Option<String> {
        id.identity_str()
            .map(|identity| format!("{}.{}", id.resource_type, identity))
    }

    fn resolved_resource_address(id: &ResourceId) -> ProviderResult<String> {
        Self::resource_address(id).ok_or_else(|| {
            ProviderError::invalid_input(format!(
                "mock provider operation requires a resolved resource identity for {id}"
            ))
        })
    }

    fn partial_create_config_for(&self, id: &ResourceId) -> Option<&PartialResult> {
        let config = self.behavior.partial_create.as_ref()?;
        Self::partial_config_matches(config, id).then_some(config)
    }

    fn partial_update_config_for(&self, id: &ResourceId) -> Option<&PartialResult> {
        let config = self.behavior.partial_update.as_ref()?;
        Self::partial_config_matches(config, id).then_some(config)
    }

    fn partial_config_matches(config: &PartialResult, id: &ResourceId) -> bool {
        config.selector.matches(id)
    }

    fn append_delete_log(path: PathBuf, key: &str) -> Result<(), std::io::Error> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(format!("{key}\n").as_bytes())
    }

    fn append_op_log(path: PathBuf, op: &str, key: &str) -> Result<(), std::io::Error> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(format!("{op} {key}\n").as_bytes())
    }

    fn append_op_log_if_configured(&self, op: &str, id: &ResourceId) -> ProviderResult<()> {
        if let Some(path) = self.behavior.observations.operation_log.clone() {
            let key = Self::resolved_resource_address(id)?;
            Self::append_op_log(path, op, &key).map_err(|e| {
                ProviderError::internal_caused_by("Failed to append operation log", e)
            })?;
        }
        Ok(())
    }

    fn append_update_request_if_configured(&self, request: &UpdateRequest) -> ProviderResult<()> {
        let Some(path) = self.behavior.observations.update_request_log.clone() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                ProviderError::internal_caused_by("Failed to create update request log", error)
            })?;
        }
        let ops = request
            .patch()
            .ops
            .iter()
            .map(|op| {
                let (operation, key, value) = match op {
                    PatchOp::Add { key, value } => ("add", key, Some(value)),
                    PatchOp::Replace { key, value } => ("replace", key, Some(value)),
                    PatchOp::Reassert { key, value } => ("reassert", key, Some(value)),
                    PatchOp::Remove { key } => ("remove", key, None),
                };
                let value = value
                    .map(|value| PersistedValue::encode_provider_value(value, None))
                    .transpose()
                    .map_err(|error| {
                        ProviderError::internal(format!(
                            "Failed to encode mock update request: {error}"
                        ))
                    })?;
                Ok(serde_json::json!({
                    "op": operation,
                    "key": key,
                    "value": value,
                }))
            })
            .collect::<ProviderResult<Vec<_>>>()?;
        let line = serde_json::to_string(&serde_json::json!({ "ops": ops })).map_err(|error| {
            ProviderError::internal_caused_by("Failed to serialize update request log", error)
        })?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| {
                ProviderError::internal_caused_by("Failed to open update request log", error)
            })?;
        file.write_all(format!("{line}\n").as_bytes())
            .map_err(|error| {
                ProviderError::internal_caused_by("Failed to append update request log", error)
            })
    }

    fn create_fail_error_for(&self, id: &ResourceId) -> Option<ProviderError> {
        let target = self.behavior.create_fail_for.as_ref()?;
        let key = Self::resource_address(id)?;
        (target == &key).then(|| {
            ProviderError::internal(format!(
                "CARINA_MOCK_CREATE_FAIL_FOR requested create failure for {key}"
            ))
        })
    }

    fn update_fail_error_for(&self, id: &ResourceId) -> Option<ProviderError> {
        let target = self.behavior.update_fail_for.as_ref()?;
        let key = Self::resource_address(id)?;
        (target.matches(id)).then(|| {
            ProviderError::internal(format!(
                "CARINA_MOCK_UPDATE_FAIL_FOR requested update failure for {key}"
            ))
        })
    }

    fn delete_fail_error_for(&self, id: &ResourceId, identifier: &str) -> Option<ProviderError> {
        let target = self.behavior.delete_fail_for.as_ref()?;
        let key = Self::resource_address(id)?;
        if !target.matches(id) {
            return None;
        }
        if let Some(target_identifier) = &self.behavior.delete_fail_identifier
            && target_identifier != identifier
        {
            return None;
        }
        Some(
            ProviderError::internal(format!(
                "CARINA_MOCK_DELETE_FAIL_FOR requested delete failure for {key} ({identifier})"
            ))
            .with_retryability(self.behavior.delete_retryability),
        )
    }

    fn delete_timeout_error_for(&self, id: &ResourceId) -> Option<ProviderError> {
        let target = self.behavior.delete_timeout_for.as_ref()?;
        let key = Self::resource_address(id)?;
        (target.matches(id)).then(|| {
            ProviderError::timeout(format!(
                "Operation timed out: CARINA_MOCK_DELETE_TIMEOUT_FOR matched {key}"
            ))
        })
    }

    fn populate_generated_attribute_json(
        id: &ResourceId,
        attrs: &mut HashMap<String, PersistedValue>,
    ) {
        let name =
            attrs
                .get("name")
                .and_then(PersistedValue::decode)
                .and_then(|value| match value {
                    Value::Concrete(ConcreteValue::String(value)) => Some(value.into_plaintext()),
                    _ => None,
                });
        if let Some((attribute, value)) =
            generated_attribute(&id.resource_type, id.identity_str(), name.as_deref())
        {
            attrs.entry(attribute.to_string()).or_insert_with(|| {
                PersistedValue::encode_provider_value::<carina_core::resource::NoPlaceholder>(
                    &Value::Concrete(ConcreteValue::String(value.clone().into())),
                    None,
                )
                .expect("mock generated attribute is persistable")
            });
        }
    }

    fn populate_generated_attribute_value(id: &ResourceId, attrs: &mut HashMap<String, Value>) {
        let name = attrs
            .get("name")
            .and_then(|value| match value {
                Value::Concrete(ConcreteValue::String(name)) => Some(name.expose_plaintext()),
                _ => None,
            })
            .map(str::to_string);
        if let Some((attribute, value)) =
            generated_attribute(&id.resource_type, id.identity_str(), name.as_deref())
        {
            attrs
                .entry(attribute.to_string())
                .or_insert_with(|| Value::Concrete(ConcreteValue::String(value.clone().into())));
        }
    }

    fn strip_unobservable_nested_write_only<P: StateValueLeaf>(nested: Option<&mut Value<P>>) {
        let Some(Value::Concrete(ConcreteValue::Map(config))) = nested else {
            return;
        };
        config.shift_remove(NESTED_WRITE_ONLY_FIELD);
    }

    fn observe_actions<P: StateValueLeaf>(actions: Option<&mut Value<P>>) {
        let Some(Value::Concrete(ConcreteValue::List(actions))) = actions else {
            return;
        };
        for action in actions {
            let Value::Concrete(ConcreteValue::Map(fields)) = action else {
                continue;
            };
            Self::strip_unobservable_nested_write_only(fields.get_mut("oidc"));
            if let Some(Value::Concrete(ConcreteValue::Map(oidc))) = fields.get_mut("oidc") {
                oidc.entry("scope".to_string())
                    .or_insert_with(|| Value::Concrete(ConcreteValue::String("openid".into())));
            }
        }
    }

    fn reverse_actions_read<P: StateValueLeaf>(actions: Option<&mut Value<P>>) {
        let Some(Value::Concrete(ConcreteValue::List(actions))) = actions else {
            return;
        };
        actions.reverse();
        for action in actions {
            let Value::Concrete(ConcreteValue::Map(fields)) = action else {
                continue;
            };
            if !matches!(
                fields.get("type"),
                Some(Value::Concrete(ConcreteValue::String(kind)))
                    if kind.expose_plaintext() == "forward"
            ) {
                continue;
            }
            fields
                .entry("forward_config".to_string())
                .or_insert_with(|| {
                    Value::Concrete(ConcreteValue::Map(
                        [
                            (
                                "stickiness_enabled".to_string(),
                                Value::Concrete(ConcreteValue::Bool(false)),
                            ),
                            ("weight".to_string(), Value::Concrete(ConcreteValue::Int(1))),
                        ]
                        .into_iter()
                        .collect(),
                    ))
                });
        }
    }

    fn add_server_list_defaults<P: StateValueLeaf, M>(id: &ResourceId, attributes: &mut M)
    where
        M: Extend<(String, Value<P>)>,
        for<'a> &'a M: IntoIterator<Item = (&'a String, &'a Value<P>)>,
    {
        if id.resource_type != SERVER_ADDED_LIST_RESOURCE_TYPE
            && id.resource_type != KEYED_PARTIAL_UPDATE_RESOURCE_TYPE
        {
            return;
        }

        let mut list = (&*attributes)
            .into_iter()
            .find_map(|(key, value)| (key == SERVER_ADDED_LIST_ATTRIBUTE).then_some(value))
            .cloned()
            .unwrap_or_else(|| Value::Concrete(ConcreteValue::List(Vec::new())));
        let Value::Concrete(ConcreteValue::List(items)) = &mut list else {
            return;
        };

        for (default_key, default_value) in SERVER_ADDED_LIST_DEFAULTS {
            let already_present = items.iter().any(|item| {
                let Value::Concrete(ConcreteValue::Map(fields)) = item else {
                    return false;
                };
                matches!(
                    fields.get("key"),
                    Some(Value::Concrete(ConcreteValue::String(key)))
                        if key.expose_plaintext() == *default_key
                )
            });
            if already_present {
                continue;
            }

            items.push(Value::Concrete(ConcreteValue::Map(
                [
                    (
                        "key".to_string(),
                        Value::Concrete(ConcreteValue::String((*default_key).into())),
                    ),
                    (
                        "value".to_string(),
                        Value::Concrete(ConcreteValue::String((*default_value).into())),
                    ),
                ]
                .into_iter()
                .collect(),
            )));
        }
        attributes.extend(std::iter::once((
            SERVER_ADDED_LIST_ATTRIBUTE.to_string(),
            list,
        )));
    }

    fn add_server_list_update_out_of_band_element(
        &self,
        id: &ResourceId,
        attributes: &mut BTreeMap<String, SnapshotValue>,
    ) {
        if id.resource_type != SERVER_ADDED_LIST_RESOURCE_TYPE {
            return;
        }
        let Some(ServerListMutation { key, value }) = &self.behavior.server_list_mutation else {
            return;
        };
        let Some(Value::Concrete(ConcreteValue::List(items))) =
            attributes.get_mut(SERVER_ADDED_LIST_ATTRIBUTE)
        else {
            return;
        };
        items.push(Value::Concrete(ConcreteValue::Map(
            [
                (
                    "key".to_string(),
                    Value::Concrete(ConcreteValue::String(key.clone().into())),
                ),
                (
                    "value".to_string(),
                    Value::Concrete(ConcreteValue::String(value.clone().into())),
                ),
            ]
            .into_iter()
            .collect(),
        )));
    }

    fn merge_keyed_partial_update_list(
        id: &ResourceId,
        attributes: &mut BTreeMap<String, SnapshotValue>,
        key: &str,
        value: &Value,
    ) -> bool {
        if id.resource_type != KEYED_PARTIAL_UPDATE_RESOURCE_TYPE
            || key != SERVER_ADDED_LIST_ATTRIBUTE
        {
            return false;
        }
        let Value::Concrete(ConcreteValue::List(sent)) = value else {
            return false;
        };
        let current = attributes
            .entry(key.to_string())
            .or_insert_with(|| Value::Concrete(ConcreteValue::List(Vec::new())));
        let Value::Concrete(ConcreteValue::List(current)) = current else {
            return false;
        };
        for sent_element in sent {
            let sent_key = match sent_element {
                Value::Concrete(ConcreteValue::Map(fields)) => match fields.get("key") {
                    Some(Value::Concrete(ConcreteValue::String(key))) => {
                        Some(key.expose_plaintext())
                    }
                    _ => None,
                },
                _ => None,
            };
            let Some(sent_key) = sent_key else {
                continue;
            };
            if let Some(existing) = current.iter_mut().find(|element| {
                matches!(
                    element,
                    Value::Concrete(ConcreteValue::Map(fields))
                        if matches!(
                            fields.get("key"),
                            Some(Value::Concrete(ConcreteValue::String(key)))
                                if key.expose_plaintext() == sent_key
                        )
                )
            }) {
                *existing = sent_element.to_snapshot();
            } else {
                current.push(sent_element.to_snapshot());
            }
        }
        true
    }

    fn signal_ready(path: &Option<PathBuf>) -> ProviderResult<()> {
        let Some(path) = path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                ProviderError::internal_caused_by("Failed to create mock readiness directory", err)
            })?;
        }
        fs::write(path, "ready\n").map_err(|err| {
            ProviderError::internal_caused_by("Failed to write mock readiness file", err)
        })
    }

    async fn create_resource<S, D>(
        &self,
        id: ResourceId,
        resource: Resource<
            S,
            carina_core::resource::NoPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
            D,
        >,
        attempt: CreateAttempt,
    ) -> Result<CreateOutcome, CreateFailure> {
        let mode = &self.behavior.create_mode;
        if let Some(err) = self.create_fail_error_for(&id) {
            return Err(attempt.not_created(err));
        }
        let sent = self.behavior.create_sent.sent();
        let fail_after_create = match mode {
            CreateMode::Success => false,
            CreateMode::IdentifierReported => true,
            CreateMode::NotCreated => {
                return Err(attempt.not_created(ProviderError::api_error(
                    "builtin mock returned a not-created create verdict",
                )));
            }
            CreateMode::Pending | CreateMode::MalformedPending => {
                let token = if *mode == CreateMode::MalformedPending {
                    "not-a-decodable-mock-token"
                } else {
                    "builtin-mock-pending"
                };
                let pending = attempt.pending(PendingToken::new(token), sent, 1);
                return Err(pending.preserve(ProviderError::timeout(
                    "builtin mock create remains in progress",
                )));
            }
        };

        let generated_strings = if id.resource_type == "test.deferred_source" {
            match self
                .behavior
                .generated_strings
                .as_deref()
                .map(serde_json::from_str::<Vec<String>>)
                .transpose()
            {
                Ok(value) => value,
                Err(_) => {
                    return Err(attempt.not_created(ProviderError::invalid_input(
                        "mock generated_strings control must be a JSON String list",
                    )));
                }
            }
        } else {
            None
        };

        if let Err(error) = self.wait_for_create_release(&id).await {
            return Err(attempt.not_created(error));
        }

        let state_guard = match self.lock_state_file() {
            Ok(guard) => guard,
            Err(error) => return Err(attempt.not_created(error)),
        };
        let mut states = match state_guard.load_states_for_operation() {
            Ok(states) => states,
            Err(error) => return Err(attempt.not_created(error)),
        };
        let identifier = Self::mint_identifier();

        let mut persisted_values = resource.resolved_attributes();
        if let Some(suffix) = &self.behavior.identifier_suffix
            && id.resource_type == "test.resource"
        {
            let name = persisted_values
                .get("name")
                .and_then(|value| match value {
                    Value::Concrete(ConcreteValue::String(name)) => Some(name.expose_plaintext()),
                    _ => None,
                })
                .or_else(|| id.identity_str());
            if let Some(name) = name {
                let identifier =
                    Value::Concrete(ConcreteValue::String(format!("{name}-{suffix}-id").into()));
                persisted_values.insert("identifier".to_owned(), identifier);
            }
        }
        if let Some(strings) = generated_strings {
            persisted_values.insert(
                "generated_strings".into(),
                Value::Concrete(ConcreteValue::List(
                    strings
                        .into_iter()
                        .map(|value| Value::Concrete(ConcreteValue::String(value.into())))
                        .collect(),
                )),
            );
        }
        if let Err(error) = self.canonicalize_mock_reference_write(&id, &mut persisted_values) {
            return Err(attempt.not_created(error));
        }
        Self::add_server_list_defaults(&id, &mut persisted_values);
        let attrs = persisted_values
            .iter()
            .map(|(k, v)| PersistedValue::encode_provider_value(v, None).map(|jv| (k.clone(), jv)))
            .collect::<Result<_, _>>()
            .map_err(|e| ProviderError::internal(format!("Failed to convert value: {}", e)));
        let mut attrs = match attrs {
            Ok(attrs) => attrs,
            Err(error) => return Err(attempt.not_created(error)),
        };
        Self::populate_generated_attribute_json(&id, &mut attrs);

        let partial_create = self.partial_create_config_for(&id);
        if let Some(config) = partial_create {
            for attr in &config.missing_attributes {
                attrs.remove(attr);
            }
        }

        states.states.insert(identifier.clone(), attrs);
        if let Err(error) = state_guard
            .save(&states)
            .map_err(|e| ProviderError::internal_caused_by("Failed to save state", e))
        {
            return Err(attempt.not_created(error));
        }

        let mut state_attrs = persisted_values;
        Self::populate_generated_attribute_value(&id, &mut state_attrs);
        Self::strip_unobservable_nested_write_only(
            state_attrs.get_mut(NESTED_WRITE_ONLY_ATTRIBUTE),
        );
        Self::observe_actions(state_attrs.get_mut(LIST_WRITE_ONLY_ATTRIBUTE));
        if let Some(config) = partial_create {
            for attr in &config.missing_attributes {
                state_attrs.remove(attr);
            }
        }
        let observed_state =
            AppliedState::from_identifier(id.clone(), identifier.clone(), state_attrs.clone());
        let issued = attempt.issued(identifier, sent);
        if let Err(error) = self.append_op_log_if_configured("create", &id) {
            return Err(issued.identifier_reported(
                Observation::Read(ReadOutcome::found(observed_state)),
                error,
            ));
        }
        if fail_after_create {
            return Err(issued.identifier_reported(
                Observation::Read(ReadOutcome::found(observed_state)),
                ProviderError::api_error("builtin mock failed after creating the resource"),
            ));
        }
        if let Some(config) = partial_create {
            let outcome = match carina_core::provider::NonEmptyMissingAttributes::try_from(
                config.missing_attributes.clone(),
            )
            .ok()
            {
                Some(missing) => issued.partial(
                    state_attrs,
                    PartialReadDiagnostic::new(
                        carina_core::provider_text::ProviderDiagnostic::message(
                            "mock partial create".into(),
                        ),
                        missing,
                    ),
                ),
                None => issued.succeeded(state_attrs),
            };
            return Ok(outcome);
        }

        Ok(issued.succeeded(state_attrs))
    }

    fn mint_identifier() -> AppliedIdentifier {
        AppliedIdentifier::new(uuid::Uuid::new_v4().to_string())
            .expect("a UUID is a non-empty provider identifier")
    }

    async fn wait_for_create_release(&self, id: &ResourceId) -> ProviderResult<()> {
        if let Some(delay) = self
            .behavior
            .create_delay
            .as_ref()
            .and_then(|delay| delay.for_resource(id))
        {
            Self::signal_ready(&self.behavior.observations.create_ready)?;
            if let Some(release) = &self.behavior.create_release {
                while !release.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            } else {
                tokio::time::sleep(delay).await;
            }
        }
        Ok(())
    }

    fn capture_create_entry(&self) -> ProviderResult<()> {
        if let Some(snapshot) = &self.behavior.observations.create_entry_snapshot {
            let copied = match std::fs::copy(&snapshot.state_path, &snapshot.snapshot_path) {
                Ok(_) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::write(&snapshot.snapshot_path, b"null\n")
                }
                Err(error) => Err(error),
            };
            copied.map_err(|error| {
                ProviderError::internal_caused_by("failed to capture create-entry state", error)
            })?;
        }
        Ok(())
    }

    fn persist_resumed_resource<S, D>(
        &self,
        id: &ResourceId,
        identifier: &AppliedIdentifier,
        resource: &Resource<
            S,
            carina_core::resource::NoPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
            D,
        >,
    ) -> ProviderResult<HashMap<String, Value>> {
        let state_guard = self.lock_state_file()?;
        let mut states = state_guard.load_states_for_operation()?;
        if states.states.contains_key(identifier) {
            return Err(ProviderError::internal(format!(
                "builtin mock resumed-create identifier {:?} is already held by an object",
                identifier.as_str()
            )));
        }
        let mut persisted_values = resource.resolved_attributes();
        Self::add_server_list_defaults(id, &mut persisted_values);
        let mut persisted = persisted_values
            .iter()
            .map(|(key, value)| {
                PersistedValue::encode_provider_value(value, None).map(|value| (key.clone(), value))
            })
            .collect::<Result<HashMap<_, _>, _>>()
            .map_err(|error| {
                ProviderError::internal_caused_by(
                    "Failed to encode builtin mock resumed-create state",
                    error,
                )
            })?;
        Self::populate_generated_attribute_json(id, &mut persisted);
        states.states.insert(identifier.clone(), persisted);
        state_guard.save(&states).map_err(|error| {
            ProviderError::internal_caused_by(
                "Failed to save builtin mock resumed-create state",
                error,
            )
        })?;

        let mut attributes = persisted_values;
        Self::populate_generated_attribute_value(id, &mut attributes);
        Self::strip_unobservable_nested_write_only(attributes.get_mut(NESTED_WRITE_ONLY_ATTRIBUTE));
        Self::observe_actions(attributes.get_mut(LIST_WRITE_ONLY_ATTRIBUTE));
        Ok(attributes)
    }
}

fn append_update_patch_log(
    path: &Option<PathBuf>,
    id: &ResourceId,
    ops: &[PatchOp],
) -> ProviderResult<()> {
    let Some(path) = path else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            ProviderError::internal_caused_by(
                "Failed to create mock update patch log directory",
                error,
            )
        })?;
    }
    let operations = ops
        .iter()
        .map(|op| match op {
            PatchOp::Add { key, .. } => serde_json::json!({ "op": "add", "key": key }),
            PatchOp::Replace { key, .. } => {
                serde_json::json!({ "op": "replace", "key": key })
            }
            PatchOp::Reassert { key, .. } => {
                serde_json::json!({ "op": "reassert", "key": key })
            }
            PatchOp::Remove { key } => serde_json::json!({ "op": "remove", "key": key }),
        })
        .collect::<Vec<_>>();
    let line = serde_json::to_string(&serde_json::json!({
        "resource": id.to_string(),
        "operations": operations,
    }))
    .map_err(|error| {
        ProviderError::internal_caused_by("Failed to encode mock update patch log", error)
    })?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| {
            ProviderError::internal_caused_by("Failed to open mock update patch log", error)
        })?;
    file.write_all(format!("{line}\n").as_bytes())
        .map_err(|error| {
            ProviderError::internal_caused_by("Failed to append mock update patch log", error)
        })
}

impl MockProvider {
    async fn read_attributes(
        &self,
        id: &ResourceId,
        target: MockReadTarget<'_>,
    ) -> ProviderResult<Option<BTreeMap<String, SnapshotValue>>> {
        self.append_op_log_if_configured("read", id)?;
        let mut read_outcome = None;
        if let Some(delay) = self
            .behavior
            .read_delay
            .as_ref()
            .and_then(|delay| delay.for_resource(id))
        {
            read_outcome = Some(ReadOutcomeGuard::new(
                self.behavior.observations.read_outcome.clone(),
            ));
            Self::signal_ready(&self.behavior.observations.read_ready)?;
            tokio::time::sleep(delay).await;
        }

        let state_guard = self.lock_state_file()?;
        let states = state_guard.load_states_for_operation()?;
        let stored = match target {
            MockReadTarget::Managed(identifier) => states.states.get(identifier),
            MockReadTarget::DataSource => {
                Self::resource_address(id).and_then(|address| states.data_sources.get(&address))
            }
        };
        let attributes = stored.map(|attrs| {
            let mut attributes: BTreeMap<_, _> = attrs
                .iter()
                .filter(|(key, _value)| {
                    ![
                        WRITE_ONLY_PASSWORD_ATTRIBUTE,
                        WRITE_ONLY_CREATE_SECRET_ATTRIBUTE,
                        WRITE_ONLY_PINNED_SECRET_ATTRIBUTE,
                    ]
                    .contains(&key.as_str())
                })
                .filter_map(|(key, value)| value.decode().map(|value| (key.clone(), value)))
                .collect();
            Self::strip_unobservable_nested_write_only(
                attributes.get_mut(NESTED_WRITE_ONLY_ATTRIBUTE),
            );
            Self::observe_actions(attributes.get_mut(LIST_WRITE_ONLY_ATTRIBUTE));
            if self.behavior.reverse_actions_on_read {
                Self::reverse_actions_read(attributes.get_mut(LIST_WRITE_ONLY_ATTRIBUTE));
            }
            attributes
        });
        if let Some(read_outcome) = &mut read_outcome {
            read_outcome.complete();
        }
        Ok(attributes)
    }
}

impl MockNormalizer {
    fn append_normalizer_log_if_configured(&self, op: &str, id: &ResourceId) -> ProviderResult<()> {
        if let Some(path) = self.observations.operation_log.clone() {
            let key = MockProvider::resource_address(id).unwrap_or_else(|| id.to_string());
            MockProvider::append_op_log(path, op, &key).map_err(|error| {
                ProviderError::internal_caused_by("Failed to append operation log", error)
            })?;
        }
        Ok(())
    }
}

impl ProviderNormalizer for MockNormalizer {
    fn normalize_desired<'a>(
        &'a self,
        resources: &'a mut [carina_core::resource::ProviderResource],
    ) -> BoxFuture<'a, ProviderResult<()>> {
        Box::pin(async move {
            for resource in resources
                .iter()
                .filter(|resource| resource.id.provider == BUILTIN_PROVIDER_NAME)
            {
                self.append_normalizer_log_if_configured("normalize_desired", &resource.id)?;
            }
            Ok(())
        })
    }

    fn normalize_state<'a>(
        &'a self,
        current_states: &'a mut StateTransformMap,
    ) -> BoxFuture<'a, ProviderResult<()>> {
        Box::pin(async move {
            for (id, _state) in current_states
                .iter()
                .filter(|(id, _state)| id.provider == BUILTIN_PROVIDER_NAME)
            {
                self.append_normalizer_log_if_configured("normalize_state", id)?;
            }
            Ok(())
        })
    }

    fn hydrate_read_state<'a>(
        &'a self,
        current_states: &'a mut StateTransformMap,
        _saved_attrs: &'a SavedAttrs,
    ) -> BoxFuture<'a, ProviderResult<()>> {
        Box::pin(async move {
            for (id, _state) in current_states
                .iter()
                .filter(|(id, _state)| id.provider == BUILTIN_PROVIDER_NAME)
            {
                self.append_normalizer_log_if_configured("hydrate_read_state", id)?;
            }
            Ok(())
        })
    }
}

impl Provider for MockProvider {
    fn call_function(
        &self,
        request: carina_core::provider::ProviderFunctionRequest<'_>,
    ) -> ProviderResult<carina_core::resource::ProviderFunctionOutput> {
        let name = request.name();
        let args = request.arguments();
        if let Some(path) = &self.behavior.observations.operation_log {
            Self::append_op_log(
                path.clone(),
                "call_function",
                &format!("{}.{}", self.function_instance, name),
            )
            .map_err(|error| {
                ProviderError::internal_caused_by("Failed to append operation log", error)
            })?;
        }
        if self.behavior.function_fail || self.behavior.function_fail_for.as_deref() == Some(name) {
            return Err(ProviderError::internal("intentional mock function failure"));
        }
        let value = if let Some(json) = &self.behavior.function_result_json {
            let value: carina_plugin_sdk::types::Value =
                serde_json::from_str(json).map_err(|_| {
                    ProviderError::invalid_input("invalid mock function result control")
                })?;
            carina_core::protocol_convert::protocol_to_core_value(&value)
                .map_err(|_| ProviderError::invalid_input("invalid mock function result control"))?
        } else {
            let carina_core::resource::Value::Concrete(
                carina_core::resource::ConcreteValue::String(ciphertext),
            ) = &args[0]
            else {
                unreachable!("admitted function arguments")
            };
            carina_core::resource::Value::Concrete(carina_core::resource::ConcreteValue::String(
                format!("mock-decrypted:{}", ciphertext.expose_plaintext()).into(),
            ))
        };
        Ok(carina_core::resource::ProviderFunctionOutput::new(value))
    }
    fn name(&self) -> &str {
        "mock"
    }

    fn resolve_references<'a>(
        &'a self,
        requests: &'a [carina_core::references::ReferenceRequest],
    ) -> BoxFuture<
        'a,
        ProviderResult<
            Vec<
                Result<
                    carina_core::references::ReferenceOutcome,
                    carina_core::references::ReferenceError,
                >,
            >,
        >,
    > {
        Box::pin(async move {
            use carina_core::references::{ReferenceError, ReferenceOutcome};
            use carina_plugin_sdk::types::{
                ReferenceError as WireError, TypeIdentity as WireIdentity,
            };
            let requests = requests
                .iter()
                .map(|request| carina_plugin_sdk::types::ReferenceRequest {
                    ty: WireIdentity {
                        provider: request.ty.provider.clone().unwrap_or_default(),
                        segments: request.ty.segments.clone(),
                        kind: request.ty.kind.clone(),
                    },
                    value: request.value.clone(),
                })
                .collect();
            Ok(self
                .resolve_reference_requests(requests)?
                .into_iter()
                .map(|result| match result {
                    Ok(carina_plugin_sdk::types::ReferenceOutcome::Resolved(value)) => {
                        ReferenceOutcome::from_guest(value)
                    }
                    Ok(carina_plugin_sdk::types::ReferenceOutcome::NotFound(error)) => {
                        Ok(ReferenceOutcome::NotFound(*error))
                    }
                    Err(WireError::AccessDenied(error)) => {
                        Err(ReferenceError::AccessDenied((*error).into()))
                    }
                    Err(WireError::InvalidReference(error)) => {
                        Err(ReferenceError::InvalidReference((*error).into()))
                    }
                })
                .collect())
        })
    }

    fn read(
        &self,
        id: &ResourceId,
        identifier: &AppliedIdentifier,
        _request: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        let id = id.clone();
        let identifier = identifier.clone();
        Box::pin(async move {
            let recovery_answer = if let Some(answer) = self.behavior.recovery_read_answer {
                let failed_updates = self.failed_updates.lock().map_err(|_| {
                    ProviderError::internal("mock failed-update tracking lock poisoned")
                })?;
                failed_updates.contains(&id).then_some(answer)
            } else {
                None
            };
            if let Some(answer) = recovery_answer {
                return match answer {
                    RecoveryReadAnswer::Absent => Ok(ReadOutcome::not_found(id)),
                    RecoveryReadAnswer::NotFoundError => Err(ProviderError::not_found(format!(
                        "CARINA_MOCK_RECOVERY_READ_ANSWER requested not found for {id}"
                    ))),
                    RecoveryReadAnswer::Failure => Err(ProviderError::api_error(format!(
                        "CARINA_MOCK_RECOVERY_READ_ANSWER requested read failure for {id}"
                    ))),
                };
            }
            if self
                .behavior
                .read_fail_for
                .as_ref()
                .is_some_and(|selector| selector.matches(&id))
            {
                return Err(ProviderError::api_error(format!(
                    "CARINA_MOCK_READ_FAIL_FOR requested read failure for {id}"
                )));
            }
            if self
                .behavior
                .read_not_found_error_for
                .as_ref()
                .is_some_and(|selector| selector.matches(&id))
            {
                return Err(ProviderError::not_found(format!(
                    "CARINA_MOCK_READ_NOT_FOUND_ERROR_FOR requested not found for {id}"
                )));
            }
            let outcome = if let Some(attributes) = self
                .read_attributes(&id, MockReadTarget::Managed(&identifier))
                .await?
            {
                ReadOutcome::found(AppliedState::from_snapshot_parts(
                    id, identifier, attributes,
                ))
            } else {
                ReadOutcome::not_found(id)
            };
            Ok(outcome)
        })
    }

    /// A seeded `names_by_name_regex` map selects `names` by the actual input.
    /// Unmatched inputs keep the seeded `names`; the control map is not returned.
    /// `names_from_name_regex: true` returns the exact input in a one-element
    /// `names` list. This fixture control is removed from the read outputs.
    /// With `require_existing_match: true`, `name_regex` must exactly equal a
    /// currently persisted managed object's `identifier`, `comment`, or
    /// `replacement_key` string (no regex matching). Otherwise the read returns
    /// NotFound. This models a lookup that fails for a new value until an
    /// upstream create/update publishes it. Data-source seeds are not searched,
    /// and the flag is never returned as an output.
    fn read_data_source(
        &self,
        resource: &carina_core::provider::ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<State>> {
        let id = resource.id.clone();
        let name_regex = resource
            .as_data_source()
            .get_attr("name_regex")
            .and_then(|value| match value {
                Value::Concrete(ConcreteValue::String(value)) => {
                    Some(value.expose_plaintext().to_owned())
                }
                _ => None,
            });
        Box::pin(async move {
            Ok(
                match self
                    .read_attributes(&id, MockReadTarget::DataSource)
                    .await?
                {
                    Some(mut attributes) => {
                        if matches!(
                            attributes.remove("require_existing_match"),
                            Some(Value::Concrete(ConcreteValue::Bool(true)))
                        ) {
                            let state_guard = self.lock_state_file()?;
                            let states = state_guard.load_states_for_operation()?;
                            let found = name_regex.as_deref().is_some_and(|input| {
                                states.states.values().any(|attrs| {
                                    ["identifier", "comment", "replacement_key"]
                                        .iter()
                                        .any(|key| {
                                            matches!(
                                                attrs.get(*key).and_then(PersistedValue::decode),
                                                Some(Value::Concrete(ConcreteValue::String(value)))
                                                    if value.expose_plaintext() == input
                                            )
                                        })
                                })
                            });
                            if !found {
                                return Err(ProviderError::not_found(
                                    "mock data-source name_regex has no existing managed value match",
                                ));
                            }
                        }
                        if let Some(Value::Concrete(ConcreteValue::Map(names_by_name_regex))) =
                            attributes.remove("names_by_name_regex")
                            && let Some(names) = name_regex
                                .as_deref()
                                .and_then(|input| names_by_name_regex.get(input))
                        {
                            attributes.insert("names".to_owned(), names.clone());
                        }
                        if matches!(
                            attributes.remove("names_from_name_regex"),
                            Some(Value::Concrete(ConcreteValue::Bool(true)))
                        ) && let Some(input) = &name_regex
                        {
                            attributes.insert(
                                "names".to_owned(),
                                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                                    ConcreteValue::String(input.clone().into()),
                                )])),
                            );
                        }
                        let attributes = attributes
                            .into_iter()
                            .map(|(name, value)| {
                                value
                                    .to_value_at(format!("{id}.{name}"))
                                    .map(|value| (name, value))
                            })
                            .collect::<Result<BTreeMap<_, _>, _>>()
                            .map_err(|source| {
                                ProviderError::internal_caused_by(
                                    "mock data-source output contains an unavailable secret",
                                    source,
                                )
                            })?;
                        State::existing(id.clone(), protect_data_source_outputs(&id, attributes))
                    }
                    None => State::not_found(id),
                },
            )
        })
    }

    fn create(
        &self,
        id: &ResourceId,
        request: CreateRequest,
        attempt: CreateAttempt,
    ) -> BoxFuture<'_, Result<CreateOutcome, CreateFailure>> {
        if let Err(error) = self.capture_create_entry() {
            return Box::pin(async move { Err(attempt.not_created(error)) });
        }
        let id = id.clone();
        Box::pin(async move {
            let resource = request.resource().as_resource().clone();
            self.create_resource(id, resource, attempt).await
        })
    }

    fn resume_create(
        &self,
        request: ResumeCreateRequest,
    ) -> BoxFuture<'_, Result<ResumeOutcome, ResumeFailure>> {
        Box::pin(async move {
            let id = request.id().clone();
            let mode = &self.behavior.resume_mode;
            match mode {
                ResumeMode::NoResource => {
                    let (resume, create_request) = request.into_parts();
                    drop(create_request);
                    return Err(resume.no_resource(ProviderError::not_found(
                        "builtin mock reports that the recorded create ended",
                    )));
                }
                ResumeMode::NotCreated => {
                    let (resume, create_request) = request.into_parts();
                    drop(create_request);
                    return Err(resume.not_created(ProviderError::api_error(
                        "builtin mock lost the resume response",
                    )));
                }
                ResumeMode::Unchanged | ResumeMode::MalformedPending => {
                    let (resume, create_request) = request.into_parts();
                    drop(create_request);
                    return Err(resume.preserve(ProviderError::internal(
                        "builtin mock cannot determine the recorded create outcome",
                    )));
                }
                ResumeMode::Pending => {
                    let (resume, create_request) = request.into_parts();
                    drop(create_request);
                    let next_token = PendingToken::new("builtin-mock-repending");
                    let resume = match resume {
                        CoreResume::Unissued(attempt) => attempt.repend(next_token),
                        CoreResume::Issued(resumed) => resumed.repend(next_token),
                    };
                    return Err(resume.preserve(ProviderError::timeout(
                        "builtin mock create remains in progress",
                    )));
                }
                ResumeMode::Resumed
                | ResumeMode::Resend
                | ResumeMode::IdentifierReportedReadFailed => {}
                ResumeMode::Unsupported(unsupported) => {
                    let (resume, create_request) = request.into_parts();
                    drop(create_request);
                    return Err(resume.preserve(ProviderError::invalid_input(format!(
                        "unsupported CARINA_MOCK_RESUME_MODE {unsupported:?}"
                    ))));
                }
            }

            let (resume, create_request) = request.into_parts();
            let resource = create_request.resource().as_resource().clone();

            if *mode == ResumeMode::Resend {
                let attempt = match resume {
                    CoreResume::Unissued(attempt) => attempt.resend(),
                    CoreResume::Issued(resumed) => {
                        return Err(resumed.preserve(ProviderError::invalid_input(
                            "builtin mock cannot resend a create with a known identifier",
                        )));
                    }
                };
                if let Err(error) = self.wait_for_create_release(&id).await {
                    return Err(attempt.preserve(error));
                }
                let identifier = Self::mint_identifier();
                let attributes = match self.persist_resumed_resource(&id, &identifier, &resource) {
                    Ok(attributes) => attributes,
                    Err(error) => return Err(attempt.preserve(error)),
                };
                return Ok(attempt
                    .issued(identifier, Sent::AllRequestAttributes)
                    .succeeded(attributes));
            }

            let resumed = match resume {
                CoreResume::Unissued(attempt) => attempt.issued(Self::mint_identifier()),
                CoreResume::Issued(resumed) => resumed,
            };
            let identifier = resumed.identifier().clone();
            let attributes = match self.persist_resumed_resource(&id, &identifier, &resource) {
                Ok(attributes) => attributes,
                Err(error) => return Err(resumed.preserve(error)),
            };
            if *mode == ResumeMode::IdentifierReportedReadFailed {
                return Err(resumed.identifier_reported(
                    Observation::ReadFailed(ProviderError::api_error(
                        "builtin mock post-apply read failed",
                    )),
                    ProviderError::api_error(
                        "builtin mock resume finished after creating the resource",
                    ),
                ));
            }
            let observed_state = AppliedState::from_identifier(id, identifier, attributes);
            Ok(resumed.completed(observed_state))
        })
    }

    fn update(
        &self,
        id: &ResourceId,
        identifier: &AppliedIdentifier,
        request: UpdateRequest,
        _attempt: carina_core::provider::UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<UpdateOutcome>> {
        let id = id.clone();
        let identifier = identifier.clone();
        Box::pin(async move {
            let key = Self::resolved_resource_address(&id)?;
            let _active = self
                .telemetry
                .enter_update(key.clone(), &self.behavior.observations);
            if self.behavior.observations.update_trace.is_some() {
                // This test hook is coupled to the executor's continuous-refill loop:
                // it dispatches every currently ready future that fits before polling
                // any of them. Yield once so that dispatch batch records all starts
                // before any finish. Trace tests reconstruct causal waves from that
                // ordering; an await before this write or during dispatch must revisit
                // those assertions. The executor itself is not wave-based.
                tokio::task::yield_now().await;
            }
            if let Some(delay) = self.behavior.update_delay {
                tokio::time::sleep(delay).await;
            }
            if let Some(error) = self.update_fail_error_for(&id) {
                if self.behavior.recovery_read_answer.is_some() {
                    self.failed_updates
                        .lock()
                        .map_err(|_| {
                            ProviderError::internal("mock failed-update tracking lock poisoned")
                        })?
                        .insert(id.clone());
                }
                return Err(error);
            }
            self.append_update_request_if_configured(&request)?;
            let state_guard = self.lock_state_file()?;
            let mut states = state_guard.load_states_for_operation()?;
            let stored = states.states.get(&identifier).ok_or_else(|| {
                ProviderError::not_found(format!(
                    "builtin mock object with identifier {:?} was not found",
                    identifier.as_str()
                ))
            })?;
            append_update_patch_log(
                &self.behavior.observations.update_patch_log,
                &id,
                &request.patch().ops,
            )?;

            // Apply only the requested operations to the provider's current
            // value. In particular, a read may omit write-only leaves that
            // still exist in the backend and must survive an unrelated patch.
            let mut attributes = stored
                .iter()
                .filter_map(|(key, value)| value.decode().map(|value| (key.clone(), value)))
                .collect();
            for op in &request.patch().ops {
                match op {
                    PatchOp::Add { key, value }
                    | PatchOp::Replace { key, value }
                    | PatchOp::Reassert { key, value } => {
                        if !Self::merge_keyed_partial_update_list(&id, &mut attributes, key, value)
                        {
                            attributes.insert(key.clone(), value.to_snapshot());
                        }
                    }
                    PatchOp::Remove { key } => {
                        attributes.remove(key);
                    }
                }
            }
            // This test hook models a service-side addition after saved-plan
            // drift verification but before the update response is read back.
            self.add_server_list_update_out_of_band_element(&id, &mut attributes);
            self.canonicalize_mock_reference_write(&id, &mut attributes)?;
            Self::add_server_list_defaults(&id, &mut attributes);

            let partial_update = self.partial_update_config_for(&id);
            let mut attrs: HashMap<String, PersistedValue> = attributes
                .iter()
                .map(|(k, v)| {
                    PersistedValue::encode_provider_value(v, None).map(|jv| (k.clone(), jv))
                })
                .collect::<Result<_, _>>()
                .map_err(|e| ProviderError::internal(format!("Failed to convert value: {}", e)))?;
            if let Some(config) = partial_update {
                for attr in &config.missing_attributes {
                    attrs.remove(attr);
                }
            }

            let applied_identifier = self
                .behavior
                .update_result_identifier
                .as_ref()
                .map(|identifier| AppliedIdentifier::new(identifier.clone()))
                .transpose()
                .map_err(|source| {
                    ProviderError::internal_caused_by(
                        "mock update result identifier must not be empty",
                        source,
                    )
                })?
                .unwrap_or_else(|| identifier.clone());
            if applied_identifier != identifier && states.states.contains_key(&applied_identifier) {
                return Err(ProviderError::internal(format!(
                    "builtin mock update result identifier {:?} is already held by another object",
                    applied_identifier.as_str()
                )));
            }
            states.states.remove(&identifier);
            states.states.insert(applied_identifier.clone(), attrs);
            state_guard
                .save(&states)
                .map_err(|e| ProviderError::internal_caused_by("Failed to save state", e))?;

            Self::strip_unobservable_nested_write_only(
                attributes.get_mut(NESTED_WRITE_ONLY_ATTRIBUTE),
            );
            Self::observe_actions(attributes.get_mut(LIST_WRITE_ONLY_ATTRIBUTE));

            if let Some(config) = partial_update {
                for attr in &config.missing_attributes {
                    attributes.remove(attr);
                }
            }
            self.append_op_log_if_configured("update", &id)?;
            let state = AppliedState::from_snapshot_parts(id, applied_identifier, attributes);
            if let Some(config) = partial_update {
                return Ok(UpdateOutcome::partial_success(
                    state,
                    carina_core::provider_text::ProviderDiagnostic::message(
                        "mock partial update".into(),
                    ),
                    (config.missing_attributes.clone())
                        .try_into()
                        .expect("nonempty partial attributes"),
                ));
            }

            Ok(UpdateOutcome::success(state))
        })
    }

    fn delete(
        &self,
        attempt: carina_core::provider::DeleteAttempt,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        let id = attempt.id().clone();
        let identifier = attempt.identifier().clone();
        Box::pin(async move {
            let _attempt = attempt;
            let key = Self::resolved_resource_address(&id)?;
            if let Some(err) = self.delete_fail_error_for(&id, identifier.as_str()) {
                return Err(err);
            }
            if let Some(err) = self.delete_timeout_error_for(&id) {
                return Err(err);
            }

            if let Some(delay) = self
                .behavior
                .delete_delay
                .as_ref()
                .and_then(|delay| delay.for_resource(&id))
            {
                Self::signal_ready(&self.behavior.observations.delete_ready)?;
                if let Some(release) = &self.behavior.delete_release {
                    // Readiness/release files order tests without a finite sleep.
                    while !release.exists() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                } else {
                    tokio::time::sleep(delay).await;
                }
            }

            if let Some(path) = self.behavior.observations.delete_log.clone() {
                Self::append_delete_log(path, &key).map_err(|e| {
                    ProviderError::internal_caused_by("Failed to append delete log", e)
                })?;
            }

            let state_guard = self.lock_state_file()?;
            let mut states = state_guard.load_states_for_operation()?;

            states.states.remove(&identifier);
            state_guard
                .save(&states)
                .map_err(|e| ProviderError::internal_caused_by("Failed to save state", e))?;

            self.append_op_log_if_configured("delete", &id)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_text_fixtures::*;
    use carina_core::resource::NoPlaceholder;
    use std::time::Duration;

    #[test]
    fn builtin_native_configuration_declaration_is_empty() {
        assert!(builtin_schema_witness().config().parts().is_empty());
    }

    #[test]
    fn builtin_schemas_are_all_valid() {
        let schemas = builtin_schemas();
        assert!(!schemas.is_empty());
        assert!(
            schemas
                .iter()
                .any(|schema| schema.as_schema().resource_type() == "test.deferred_source")
        );
        let witness = builtin_schema_witness();
        assert_eq!(witness.resources().len(), schemas.len());
    }

    #[test]
    fn builtin_mock_identity_schemas_include_nested_budget_and_full_record_set_key() {
        use carina_core::schema::IdentityPathSegment;

        let schemas = builtin_schemas();
        let identity_paths = |resource_type: &str| {
            schemas
                .iter()
                .find(|schema| schema.as_schema().resource_type() == resource_type)
                .unwrap_or_else(|| panic!("missing built-in mock schema {resource_type}"))
                .identity_paths()
                .iter()
                .map(|path| path.segments().to_vec())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            identity_paths("test.nested_identity"),
            vec![vec![
                IdentityPathSegment::Attribute("identity".to_string()),
                IdentityPathSegment::StructField("key".to_string()),
            ]]
        );
        assert_eq!(
            identity_paths("budgets.Budget"),
            vec![vec![
                IdentityPathSegment::Attribute("budget".to_string()),
                IdentityPathSegment::StructField("budget_name".to_string()),
            ]]
        );
        assert_eq!(
            identity_paths("route53.RecordSet"),
            vec![
                vec![IdentityPathSegment::Attribute("hosted_zone_id".to_string())],
                vec![IdentityPathSegment::Attribute("name".to_string())],
                vec![IdentityPathSegment::Attribute("type".to_string())],
            ]
        );
    }

    fn string_value(value: impl Into<String>) -> Value {
        let value: String = value.into();
        Value::Concrete(ConcreteValue::String(value.clone().into()))
    }

    fn fixture_schemas() -> carina_core::schema::SchemaRegistry {
        let mut schemas = carina_core::schema::SchemaRegistry::new();
        for schema in builtin_schemas() {
            schemas.insert("", schema.clone());
            schemas.insert("mock", schema);
        }
        schemas
    }

    fn mock_boundary(provider: &MockProvider) -> carina_core::provider::ProviderBoundary<'static> {
        crate::provider_text_fixtures::boundary(Box::new(
            ConfiguredBuiltinMock {
                behavior: provider.behavior.clone(),
                scope: provider.scope.clone(),
                telemetry: provider.telemetry.clone(),
            }
            .unbound_provider(),
        ))
    }

    fn created_identifier(outcome: carina_core::provider::HostCreateOutcome) -> AppliedIdentifier {
        match outcome.into_kind() {
            CreateOutcomeKind::Success { state } => state.identifier().clone(),
            CreateOutcomeKind::PartialSuccess { state, diagnostic } => {
                panic!("expected complete create, got {state:?}: {diagnostic:?}")
            }
        }
    }

    fn assert_minted_identifier(identifier: &AppliedIdentifier) {
        let uuid = uuid::Uuid::parse_str(identifier.as_str()).expect("mock must mint a UUID");
        assert_eq!(uuid.get_version_num(), 4);
    }

    #[tokio::test]
    async fn identifier_suffix_changes_only_new_test_resource_outputs() {
        let scope = MockScope::memory();
        let original =
            ConfiguredBuiltinMock::new(MockBehavior::default(), scope.clone()).unbound_provider();
        let resource = Resource::with_provider("mock", "test.resource", "r", None)
            .with_attribute("name", string_value("a"));
        let old = created_identifier(
            dispatch_mock_create(&original, resource.clone())
                .await
                .unwrap(),
        );
        let environment = carina_core::EnvironmentSnapshot::new([(
            "CARINA_MOCK_IDENTIFIER_SUFFIX".to_owned(),
            "v2".into(),
        )]);
        let behavior = decode_controls(&environment).unwrap().behavior;
        assert_eq!(behavior.create_mode, CreateMode::Success);
        assert_eq!(behavior.identifier_suffix.as_deref(), Some("v2"));
        let replacement = ConfiguredBuiltinMock::new(behavior, scope).unbound_provider();
        let id = &resource.id;
        let old_state =
            carina_core::managed_read::read_provider_once_for_test(&replacement, id, &old)
                .await
                .unwrap()
                .into_state();
        carina_core::assert_differ_eq!(
            old_state.attributes["identifier"],
            string_value("a-id").to_snapshot()
        );

        let new = created_identifier(
            dispatch_mock_create(&replacement, resource.clone())
                .await
                .unwrap(),
        );
        let new_state = carina_core::managed_read::read_provider_once_for_test(&original, id, &new)
            .await
            .unwrap()
            .into_state();
        carina_core::assert_differ_eq!(
            new_state.attributes["identifier"],
            string_value("a-v2-id").to_snapshot(),
            "even a reader without the control must observe the persisted create output"
        );
        let zone = Resource::with_provider("mock", "route53.HostedZone", "zone", None)
            .with_attribute("name", string_value("example.test"));
        let zone_identifier = created_identifier(
            dispatch_mock_create(&replacement, zone.clone())
                .await
                .unwrap(),
        );
        let zone_state = carina_core::managed_read::read_provider_once_for_test(
            &replacement,
            &zone.id,
            &zone_identifier,
        )
        .await
        .unwrap()
        .into_state();
        carina_core::assert_differ_eq!(
            zone_state.attributes["id"],
            string_value("zone-id").to_snapshot()
        );
    }

    #[test]
    fn completed_read_output_fixture_protects_only_its_declared_scalar() {
        let source: carina_core::resource::DataSource =
            carina_core::resource::DataSource::with_provider("mock", "test.PlanOutputs", "q", None);
        let attributes = protect_data_source_outputs(
            &source.id,
            BTreeMap::from([
                ("public_result".to_string(), string_value("visible-output")),
                (
                    "token".to_string(),
                    string_value("read-output-4667-plaintext"),
                ),
            ]),
        );
        carina_core::assert_differ_eq!(attributes["public_result"], string_value("visible-output"));
        assert!(matches!(
            attributes["token"],
            Value::Deferred(carina_core::resource::DeferredValue::Secret(_))
        ));
        assert!(!format!("{attributes:?}").contains("read-output-4667-plaintext"));
        let error = serde_json::to_string(&attributes)
            .expect_err("unclassified secrets fail closed at serde boundaries");
        assert!(!error.to_string().contains("read-output-4667-plaintext"));
    }

    #[tokio::test]
    async fn data_source_names_by_name_regex_uses_the_supplied_input() {
        let temp = tempfile::tempdir().unwrap();
        let state_file = temp.path().join("mock-state.json");
        fs::write(
            &state_file,
            serde_json::json!({
                "version": 3,
                "states": {},
                "data_sources": {
                    "iam.Roles.q": {
                        "names": ["fallback"],
                        "names_by_name_regex": {
                            "a-id": ["old"],
                            "a-v2-id": ["new"]
                        }
                    },
                    "iam.Roles.static": {"names": ["unchanged"]},
                    "iam.Roles.dynamic": {"names_from_name_regex": true}
                }
            })
            .to_string(),
        )
        .unwrap();
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::file(state_file).unwrap(),
        )
        .unbound_provider();
        for (identity, input, expected) in [
            ("q", "a-id", "old"),
            ("q", "a-v2-id", "new"),
            ("q", "unmatched", "fallback"),
            ("static", "a-v2-id", "unchanged"),
            ("dynamic", "a-first-name", "a-first-name"),
            ("dynamic", "a-second-name", "a-second-name"),
        ] {
            let source = carina_core::resource::DataSource::with_provider(
                "mock",
                "iam.Roles",
                identity,
                None,
            )
            .with_attribute("name_regex", string_value(input));
            let bindings = carina_core::binding_index::ResolvedBindings::default();
            let gate = carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
            let schemas = fixture_schemas();
            let ready = carina_core::validation::deferred_types::with_session_for_test(
                &carina_core::parser::LoadedProviderContext::empty_for_test(),
                |type_checks| {
                    let context = carina_core::executor::ProviderPreparationContext::for_test(
                        &bindings,
                        &gate,
                        &[],
                        &carina_core::provider::NoopNormalizer,
                        &schemas,
                        type_checks,
                    );
                    carina_core::executor::prepare_provider_ready_data_source(source, &context)
                        .expect("prepare mock data source")
                },
            );
            let result = provider.read_data_source(&ready).await.unwrap();
            carina_core::assert_differ_eq!(
                result.attributes["names"],
                Value::Concrete(ConcreteValue::List(vec![string_value(expected)])),
                "{identity} with name_regex={input}"
            );
            assert!(!result.attributes.contains_key("names_by_name_regex"));
            assert!(!result.attributes.contains_key("names_from_name_regex"));
        }
    }

    #[tokio::test]
    async fn data_source_require_existing_match_tracks_current_managed_values() {
        fn ready(
            identity: &'static str,
            input: &str,
        ) -> carina_core::provider::ProviderReadyDataSource {
            let source = carina_core::resource::DataSource::with_provider(
                "mock",
                "iam.Roles",
                identity,
                None,
            )
            .with_attribute("name_regex", string_value(input));
            let bindings = carina_core::binding_index::ResolvedBindings::default();
            let gate = carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
            let schemas = fixture_schemas();
            carina_core::validation::deferred_types::with_session_for_test(
                &carina_core::parser::LoadedProviderContext::empty_for_test(),
                |type_checks| {
                    let context = carina_core::executor::ProviderPreparationContext::for_test(
                        &bindings,
                        &gate,
                        &[],
                        &carina_core::provider::NoopNormalizer,
                        &schemas,
                        type_checks,
                    );
                    carina_core::executor::prepare_provider_ready_data_source(source, &context)
                        .unwrap()
                },
            )
        }

        let temp = tempfile::tempdir().unwrap();
        let state_file = temp.path().join("mock-state.json");
        fs::write(
            &state_file,
            serde_json::json!({
                "version": 3,
                "states": {},
                "data_sources": {
                    "iam.Roles.q": {
                        "names": ["fallback"],
                        "require_existing_match": true,
                        "names_by_name_regex": {"2": ["new"]},
                        "comment": "2"
                    },
                    "iam.Roles.permissive": {"names": ["unchanged"]}
                }
            })
            .to_string(),
        )
        .unwrap();
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::file(state_file).unwrap(),
        )
        .unbound_provider();
        // Neither an absent object nor another data-source output is a match.
        assert!(
            provider
                .read_data_source(&ready("q", "a-id"))
                .await
                .is_err()
        );
        assert!(provider.read_data_source(&ready("q", "2")).await.is_err());
        assert!(
            provider
                .read_data_source(&ready("permissive", "missing"))
                .await
                .is_ok()
        );

        let resource = Resource::with_provider("mock", "test.resource", "r", None)
            .with_attribute("name", string_value("a"))
            .with_attribute("comment", string_value("1"))
            .with_attribute("replacement_key", string_value("k1"));
        let identifier = created_identifier(
            dispatch_mock_create(&provider, resource.clone())
                .await
                .unwrap(),
        );
        for input in ["a-id", "1", "k1"] {
            let result = provider.read_data_source(&ready("q", input)).await.unwrap();
            assert!(!result.attributes.contains_key("require_existing_match"));
            assert!(!result.attributes.contains_key("names_by_name_regex"));
        }
        assert!(provider.read_data_source(&ready("q", "2")).await.is_err());
        // Exact equality is intentional, despite the input's name.
        assert!(
            provider
                .read_data_source(&ready("q", "^a-id$"))
                .await
                .is_err()
        );
        let before = carina_core::managed_read::read_provider_once_for_test(
            &provider,
            &resource.id,
            &identifier,
        )
        .await
        .unwrap()
        .into_state();
        dispatch_mock_update(
            &provider,
            identifier,
            before,
            resource.with_attribute("comment", string_value("2")),
        )
        .await
        .unwrap();
        let result = provider.read_data_source(&ready("q", "2")).await.unwrap();
        carina_core::assert_differ_eq!(
            result.attributes["names"],
            Value::Concrete(ConcreteValue::List(vec![string_value("new")]))
        );
        assert!(provider.read_data_source(&ready("q", "1")).await.is_err());
    }

    async fn dispatch_mock_create(
        provider: &MockProvider,
        resource: Resource,
    ) -> Result<carina_core::provider::HostCreateOutcome, carina_core::provider::HostCreateFailure>
    {
        let id = resource.id.clone();
        let bindings = carina_core::binding_index::ResolvedBindings::default();
        let module_gate = carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
        let mut schemas = fixture_schemas();
        carina_core::test_utils::complete_fixture_schema(
            &mut schemas,
            &resource.id,
            carina_core::schema::SchemaKind::Resource,
            &resource.attributes,
        );
        let provider_types = carina_core::test_utils::loaded_fixture_snapshot(schemas.clone());
        carina_core::validation::deferred_types::with_session_for_test_async(
            provider_types.provider_context(),
            async |type_checks| {
                let preparation = carina_core::executor::ProviderPreparationContext::for_test(
                    &bindings,
                    &module_gate,
                    &[],
                    &carina_core::provider::NoopNormalizer,
                    &schemas,
                    type_checks,
                );
                let request =
                    carina_core::executor::prepare_create_request(resource, &preparation).await;
                let request = request.expect("mock test resource should pass create preparation");
                let factory = ConfiguredBuiltinMock {
                    behavior: provider.behavior.clone(),
                    scope: provider.scope.clone(),
                    telemetry: provider.telemetry.clone(),
                };
                let mut file = carina_core::parser::ExpandedFile::<()>::default();
                let mut desired = Resource::from_id(id.clone());
                desired.attributes = request.resource().as_resource().attributes.clone();
                file.resources.push(desired);
                let session = carina_core::validation::ResolvedFile::for_test(file)
                    .provider_plan()
                    .test_session(&id.provider, id.provider_instance.as_deref(), None);
                let boundary = carina_core::provider::ProviderBoundary::initialize_for_test(
                    &factory, &session,
                )
                .await
                .unwrap();
                assert_eq!(request.resource().id, id);
                let prepared = carina_core::replacement::create_permit_with_schemas_for_test(
                    request, &schemas,
                );
                let (create, _cancellation) =
                    carina_core::test_utils::prepared_write::dispatch_create_outcome(
                        boundary.provider(),
                        prepared,
                    );
                create.await
            },
        )
        .await
    }

    #[tokio::test]
    #[should_panic(expected = "fixture plan admission")]
    async fn round3_mock_create_fixture_rejects_declared_input_rule_violation() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::file(tmp.path().join("mock-state.json")).unwrap(),
        )
        .unbound_provider();
        let resource =
            Resource::with_provider("mock", "test.creation_constrained", "invalid", None)
                .with_attribute("name", string_value("192.168.1.1"));
        dispatch_mock_create(&provider, resource).await.unwrap();
    }

    fn persist_pending_for_resume(pending: &InFlightCreate) -> InFlightCreate {
        let InFlightPersistence::Fresh(fresh) = pending.persistence() else {
            panic!("builtin create fixture starts as a fresh pending record")
        };
        let id = pending.id();
        let identity = id
            .identity()
            .cloned()
            .expect("resume fixture identity is resolved");
        let mut row = serde_json::to_value(carina_state::ResourceState::new(
            &id.resource_type,
            identity,
            &id.provider,
        ))
        .expect("fixture row serializes");
        row["current"] = serde_json::json!({
            "kind": "create_in_flight",
            "envelope": {
                "token": fresh.token(),
                "identifier": fresh.identifier(),
                "write_only": {},
                "secrets": {},
            },
            "started_at": pending.started_at(),
        });
        let mut document =
            serde_json::to_value(carina_state::StateFile::new()).expect("fixture state serializes");
        document["resources"] = serde_json::json!([row]);
        let loaded = carina_state::state::load_state(&document.to_string())
            .expect("current fixture passes the public state loader");
        match loaded.build_state_for_resource(id) {
            carina_core::resource::Current::CreateInFlight(pending) => pending,
            carina_core::resource::Current::Absent(state) => {
                panic!("resume fixture loaded as absent: {state:?}")
            }
            carina_core::resource::Current::Present(state) => {
                panic!("resume fixture loaded as present: {state:?}")
            }
            carina_core::resource::Current::MissingIdentifier(state) => {
                panic!("resume fixture loaded without an identifier: {state:?}")
            }
            carina_core::resource::Current::CreateOutcomeUnknown(unknown) => {
                panic!("resume fixture loaded as outcome unknown: {unknown:?}")
            }
        }
    }

    #[test]
    fn delete_failure_retryability_is_authored_independently_of_marker_text() {
        use carina_core::provider_text::Retryability;
        let id = ResourceId::with_identity("test.resource", "DependencyViolation_Rate exceeded");
        for retryability in [
            Retryability::Unclassified,
            Retryability::Transient,
            Retryability::DependencyBlocked,
        ] {
            let provider = ConfiguredBuiltinMock::new(
                MockBehavior {
                    delete_fail_for: Some(behavior::ResourceSelector::Any),
                    delete_retryability: retryability,
                    ..MockBehavior::default()
                },
                MockScope::memory(),
            )
            .unbound_provider();
            let error = provider.delete_fail_error_for(&id, "id").unwrap();
            assert_eq!(error.retryability(), retryability);
            assert_eq!(
                error.is_transient(),
                retryability == Retryability::Transient
            );
            assert_eq!(
                error.is_delete_dependency(),
                retryability == Retryability::DependencyBlocked
            );
        }
    }

    #[test]
    fn threaded_mock_instances_keep_behavior_and_logs_separate() {
        let tmp = tempfile::tempdir().unwrap();
        let a_log = tmp.path().join("a.log");
        let b_log = tmp.path().join("b.log");
        let a = ConfiguredBuiltinMock::new(
            MockBehavior {
                create_mode: CreateMode::IdentifierReported,
                observations: MockObservations {
                    operation_log: Some(a_log.clone()),
                    ..MockObservations::default()
                },
                ..MockBehavior::default()
            },
            MockScope::file(tmp.path().join("a.json")).unwrap(),
        )
        .unbound_provider();
        let b = ConfiguredBuiltinMock::new(
            MockBehavior {
                observations: MockObservations {
                    operation_log: Some(b_log.clone()),
                    ..MockObservations::default()
                },
                ..MockBehavior::default()
            },
            MockScope::file(tmp.path().join("b.json")).unwrap(),
        )
        .unbound_provider();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let worker = |provider: MockProvider, barrier: std::sync::Arc<std::sync::Barrier>| {
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap();
                barrier.wait();
                let resource = Resource::with_provider("mock", "test.resource", "same", None)
                    .with_attribute("name", string_value("same"));
                runtime
                    .block_on(dispatch_mock_create(&provider, resource))
                    .map(CreateOutcome::into_kind)
                    .map_err(|error| Box::new(CreateFailure::into_kind(error)))
            })
        };
        let a = worker(a, barrier.clone());
        let b = worker(b, barrier);
        let a = a.join().unwrap();
        let b = b.join().unwrap();
        assert!(
            matches!(
                a,
                Err(ref error)
                    if matches!(
                        **error,
                        CreateFailureKind::IdentifierReported {
                            identified: _,
                            error: _
                        }
                    )
            ),
            "instance A must retain its identifier-reported verdict, got {a:?}"
        );
        assert!(
            matches!(b, Ok(CreateOutcomeKind::Success { state: _ })),
            "instance B must retain its success verdict, got {b:?}"
        );
        assert_eq!(
            fs::read_to_string(a_log).unwrap(),
            "create test.resource.same\n"
        );
        assert_eq!(
            fs::read_to_string(b_log).unwrap(),
            "create test.resource.same\n"
        );
        assert!(tmp.path().join("a.json").exists());
        assert!(tmp.path().join("b.json").exists());
    }

    #[test]
    fn file_scope_preserves_concurrent_transactions() {
        let tmp = tempfile::tempdir().unwrap();
        let shared_path = tmp.path().join("shared.json");
        let shared_scope = MockScope::file(shared_path.clone()).unwrap();
        let shared_mock = ConfiguredBuiltinMock::new(MockBehavior::default(), shared_scope);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        std::thread::scope(|threads| {
            for worker in 0..2 {
                let configured = shared_mock.clone();
                let barrier = barrier.clone();
                threads.spawn(move || {
                    let provider = configured.unbound_provider();
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build()
                        .unwrap();
                    barrier.wait();
                    for item in 0..8 {
                        let identity = carina_core::resource::ResourceIdentity::try_from(format!(
                            "worker-{worker}-{item}"
                        ))
                        .unwrap();
                        let resource =
                            Resource::with_provider("mock", "test.resource", identity, None)
                                .with_attribute("name", string_value("transaction"));
                        runtime
                            .block_on(dispatch_mock_create(&provider, resource))
                            .unwrap();
                    }
                });
            }
        });
        let states =
            MockProvider::decode_state_file(&fs::read_to_string(shared_path).unwrap()).unwrap();
        assert_eq!(
            states.states.len(),
            16,
            "file transactions must not lose another provider's writes"
        );

        assert!(!tmp.path().join("shared.json.lock").exists());
    }

    #[tokio::test]
    async fn created_objects_at_the_same_address_keep_independent_provider_identifiers() {
        let provider = ConfiguredBuiltinMock::new(MockBehavior::default(), MockScope::memory())
            .unbound_provider();
        let resource = Resource::with_provider("mock", "test.resource", "same", None)
            .with_attribute("name", string_value("same"))
            .with_attribute("comment", string_value("first"));
        let first = created_identifier(
            dispatch_mock_create(&provider, resource.clone())
                .await
                .unwrap(),
        );
        let second = created_identifier(
            dispatch_mock_create(
                &provider,
                resource.with_attribute("comment", string_value("second")),
            )
            .await
            .unwrap(),
        );
        assert_minted_identifier(&first);
        assert_minted_identifier(&second);
        assert_ne!(first, second);
        let moved = ResourceId::with_provider_identity("mock", "test.resource", "moved", None);
        let observed =
            carina_core::managed_read::read_provider_once_for_test(&provider, &moved, &first)
                .await
                .unwrap()
                .into_state();
        carina_core::assert_differ_eq!(
            observed.attributes["comment"],
            string_value("first").to_snapshot()
        );
        let absent = carina_core::managed_read::read_provider_once_for_test(
            &provider,
            &moved,
            &MockProvider::mint_identifier(),
        )
        .await
        .unwrap()
        .into_state();
        assert!(!absent.exists);
        carina_core::executor::dispatch_delete(
            &mock_boundary(&provider),
            carina_core::executor::delete_permit_for_test(
                moved.clone(),
                first.clone(),
                Default::default(),
            ),
            &carina_core::schema::SchemaRegistry::new(),
        )
        .await
        .unwrap();
        assert!(
            !carina_core::managed_read::read_provider_once_for_test(&provider, &moved, &first)
                .await
                .unwrap()
                .into_state()
                .exists
        );
        let observed =
            carina_core::managed_read::read_provider_once_for_test(&provider, &moved, &second)
                .await
                .unwrap()
                .into_state();
        carina_core::assert_differ_eq!(
            observed.attributes["comment"],
            string_value("second").to_snapshot()
        );
    }

    async fn dispatch_mock_update(
        provider: &MockProvider,
        identifier: AppliedIdentifier,
        from: State<carina_core::resource::SnapshotLeaf>,
        resource: Resource,
    ) -> Result<carina_core::provider::HostUpdateOutcome, carina_core::provider::HostError> {
        let bindings = carina_core::binding_index::ResolvedBindings::default();
        let module_gate = carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
        let schemas = fixture_schemas();
        let provider_types = carina_core::test_utils::loaded_fixture_snapshot(schemas.clone());
        carina_core::validation::deferred_types::with_session_for_test_async(
            provider_types.provider_context(),
            async |type_checks| {
                let preparation = carina_core::executor::ProviderPreparationContext::for_test(
                    &bindings,
                    &module_gate,
                    &[],
                    &carina_core::provider::NoopNormalizer,
                    &schemas,
                    type_checks,
                );
                let request = carina_core::executor::prepare_update_request(
                    resource,
                    from,
                    &["comment".to_string()],
                    &preparation,
                )
                .await
                .expect("mock update fixture passes preparation");
                let permit = carina_core::replacement::update_permit_with_schemas_for_test(
                    identifier, request, &schemas,
                );
                carina_core::executor::dispatch_update(&mock_boundary(provider), permit).await
            },
        )
        .await
    }

    #[tokio::test]
    async fn update_missing_identifier_returns_not_found_without_creating_object() {
        let tmp = tempfile::tempdir().unwrap();
        let patch_log = tmp.path().join("update-patches.jsonl");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                observations: MockObservations {
                    update_patch_log: Some(patch_log.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
            MockScope::memory(),
        )
        .unbound_provider();
        let identifier = AppliedIdentifier::new("never-created").unwrap();
        let resource = Resource::with_provider("mock", "test.resource", "missing", None)
            .with_attribute("name", string_value("missing"))
            .with_attribute("comment", string_value("before"));
        let from =
            State::<NoPlaceholder>::existing(resource.id.clone(), resource.resolved_attributes())
                .with_identifier(identifier.as_str())
                .to_snapshot();

        let error = dispatch_mock_update(
            &provider,
            identifier.clone(),
            from,
            resource
                .clone()
                .with_attribute("comment", string_value("after")),
        )
        .await
        .expect_err("updating an identifier never created must return NotFound");

        assert_eq!(
            error.kind(),
            carina_core::provider::ProviderErrorKind::NotFound
        );
        assert!(!patch_log.exists(), "missing objects must not log patches");
        assert!(
            provider
                .lock_state_file()
                .unwrap()
                .load()
                .unwrap()
                .states
                .is_empty()
        );
        assert!(
            !carina_core::managed_read::read_provider_once_for_test(
                &provider,
                &resource.id,
                &identifier
            )
            .await
            .unwrap()
            .into_state()
            .exists
        );
    }

    #[tokio::test]
    async fn update_result_identifier_collision_preserves_both_objects() {
        let scope = MockScope::memory();
        let provider =
            ConfiguredBuiltinMock::new(MockBehavior::default(), scope.clone()).unbound_provider();
        let resource = Resource::with_provider("mock", "test.resource", "same", None)
            .with_attribute("name", string_value("same"))
            .with_attribute("comment", string_value("first"));
        let first = created_identifier(
            dispatch_mock_create(&provider, resource.clone())
                .await
                .unwrap(),
        );
        let second = created_identifier(
            dispatch_mock_create(
                &provider,
                resource
                    .clone()
                    .with_attribute("comment", string_value("second")),
            )
            .await
            .unwrap(),
        );
        let before = provider.lock_state_file().unwrap().load().unwrap().states;
        let from =
            carina_core::managed_read::read_provider_once_for_test(&provider, &resource.id, &first)
                .await
                .unwrap()
                .into_state();
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                update_result_identifier: Some(second.as_str().to_owned()),
                ..MockBehavior::default()
            },
            scope,
        )
        .unbound_provider();

        let error = dispatch_mock_update(
            &provider,
            first,
            from,
            resource.with_attribute("comment", string_value("updated")),
        )
        .await
        .expect_err("update must reject another object's identifier");

        assert_eq!(
            error.kind(),
            carina_core::provider::ProviderErrorKind::Internal
        );
        assert_eq!(
            provider.lock_state_file().unwrap().load().unwrap().states,
            before
        );
    }

    #[tokio::test]
    async fn issued_resume_identifier_collision_preserves_existing_object() {
        let provider = ConfiguredBuiltinMock::new(MockBehavior::default(), MockScope::memory())
            .unbound_provider();
        let existing = Resource::with_provider("mock", "test.resource", "existing", None)
            .with_attribute("name", string_value("existing"));
        let identifier =
            created_identifier(dispatch_mock_create(&provider, existing).await.unwrap());
        let before = provider.lock_state_file().unwrap().load().unwrap().states;
        let resource = Resource::with_provider("mock", "test.resource", "resuming", None)
            .with_attribute("name", string_value("resuming"));
        let pending = create_attempt_for_test(resource.id.clone())
            .issued(identifier.clone(), Sent::AllRequestAttributes)
            .pending(PendingToken::new("builtin-mock-pending"), 1)
            .persist(Default::default(), Default::default());
        let bindings = carina_core::binding_index::ResolvedBindings::default();
        let module_gate = carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
        let schemas = fixture_schemas();
        let provider_types = carina_core::test_utils::loaded_fixture_snapshot(schemas.clone());
        let request = carina_core::validation::deferred_types::with_session_for_test_async(
            provider_types.provider_context(),
            async |type_checks| {
                let preparation = carina_core::executor::ProviderPreparationContext::for_test(
                    &bindings,
                    &module_gate,
                    &[],
                    &carina_core::provider::NoopNormalizer,
                    &schemas,
                    type_checks,
                );
                let request = carina_core::executor::prepare_create_request(resource, &preparation)
                    .await
                    .expect("resume fixture passes create preparation");
                ResumeCreateRequest::for_test(pending.clone(), request).unwrap()
            },
        )
        .await;

        let error = provider
            .resume_create(request)
            .await
            .expect_err("issued resume must reject another object's identifier");

        let ResumeFailureKind::InFlight {
            pending: preserved,
            error,
        } = error.into_kind()
        else {
            panic!("a rejected issued resume must preserve its continuation");
        };
        assert_eq!(
            error.kind(),
            carina_core::provider::ProviderErrorKind::Internal
        );
        assert_eq!(preserved, pending.clone().into_provider_record_for_test());
        assert_eq!(
            provider.lock_state_file().unwrap().load().unwrap().states,
            before
        );
    }

    #[test]
    fn normalizer_construction_does_not_initialize_storage_or_telemetry() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store.json");
        let maximum = tmp.path().join("max");
        let trace = tmp.path().join("trace");
        let configured = ConfiguredBuiltinMock::new(
            MockBehavior {
                observations: MockObservations {
                    max_active: Some(maximum.clone()),
                    update_trace: Some(trace.clone()),
                    ..MockObservations::default()
                },
                ..MockBehavior::default()
            },
            MockScope::file(store.clone()).unwrap(),
        );
        fs::write(&maximum, "already observed").unwrap();
        fs::write(&trace, "existing trace").unwrap();
        let _normalizer = configured.create_normalizer();
        assert!(!store.exists());
        assert_eq!(fs::read_to_string(maximum).unwrap(), "already observed");
        assert_eq!(fs::read_to_string(trace).unwrap(), "existing trace");
        assert!(MockScope::file(std::path::PathBuf::from("relative.json")).is_err());
    }

    #[test]
    fn builtin_mock_exercises_every_create_and_resume_verdict_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::file(tmp.path().join("mock-state.json")).unwrap(),
        )
        .unbound_provider();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();

        for (mode, expected) in [
            ("not_created", "not_created"),
            ("identifier_reported", "identifier_reported"),
            ("pending", "in_flight"),
            ("malformed_pending", "in_flight"),
        ] {
            let provider = ConfiguredBuiltinMock::new(
                decode_controls(&carina_core::EnvironmentSnapshot::new([(
                    "CARINA_MOCK_CREATE_MODE".to_owned(),
                    mode.into(),
                )]))
                .unwrap()
                .behavior,
                provider.scope.clone(),
            )
            .unbound_provider();
            let identity = format!("create-{mode}");
            let resource = Resource::with_provider(
                "mock",
                "test.resource",
                carina_core::resource::ResourceIdentity::try_from(identity)
                    .expect("fixture identity is non-empty"),
                None,
            )
            .with_attribute("name", string_value(mode));
            let result = runtime
                .block_on(dispatch_mock_create(&provider, resource))
                .map(CreateOutcome::into_kind)
                .map_err(CreateFailure::into_kind);
            match (expected, result) {
                ("not_created", Err(CreateFailureKind::NoResource(error))) => drop(error),
                (
                    "identifier_reported",
                    Err(CreateFailureKind::IdentifierReported { identified, error }),
                ) => {
                    assert_minted_identifier(identified.identifier());
                    drop(error);
                }
                ("in_flight", Err(CreateFailureKind::InFlight { pending, error })) => {
                    assert_eq!(
                        pending.token().expose_for_provider_call(),
                        if mode == "malformed_pending" {
                            "not-a-decodable-mock-token"
                        } else {
                            "builtin-mock-pending"
                        }
                    );
                    drop(error);
                }
                (expected, Ok(CreateOutcomeKind::Success { state })) => {
                    panic!("expected {expected}, got success {state:?}")
                }
                (expected, Ok(CreateOutcomeKind::PartialSuccess { state, diagnostic })) => {
                    panic!("expected {expected}, got partial {state:?}: {diagnostic:?}")
                }
                (expected, Err(CreateFailureKind::NoResource(error))) => {
                    panic!("expected {expected}, got not_created {error:?}")
                }
                (expected, Err(CreateFailureKind::IdentifierReported { identified, error })) => {
                    panic!("expected {expected}, got identifier-reported {identified:?}: {error:?}")
                }
                (expected, Err(CreateFailureKind::InFlight { pending, error })) => {
                    panic!("expected {expected}, got in flight {pending:?}: {error:?}")
                }
                (expected, Err(CreateFailureKind::OutcomeUnknown { unknown, error })) => {
                    panic!(
                        "expected {expected}, got outcome unknown for {}: {error:?}",
                        unknown.id()
                    )
                }
            }
        }

        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                create_mode: CreateMode::Pending,
                ..MockBehavior::default()
            },
            provider.scope.clone(),
        )
        .unbound_provider();
        let id = ResourceId::with_provider_identity("mock", "test.resource", "resume-modes", None);
        let resource = Resource::with_provider("mock", "test.resource", "resume-modes", None)
            .with_attribute("name", string_value("resume-modes"));
        let pending = match runtime
            .block_on(dispatch_mock_create(&provider, resource.clone()))
            .map(CreateOutcome::into_kind)
            .map_err(CreateFailure::into_kind)
        {
            Err(CreateFailureKind::InFlight { pending, error }) => {
                drop(error);
                persist_pending_for_resume(&pending)
            }
            Ok(CreateOutcomeKind::Success { state }) => panic!("expected pending, got {state:?}"),
            Ok(CreateOutcomeKind::PartialSuccess { state, diagnostic }) => {
                panic!("expected pending, got {state:?}: {diagnostic:?}")
            }
            Err(CreateFailureKind::NoResource(error)) => panic!("expected pending, got {error:?}"),
            Err(CreateFailureKind::IdentifierReported { identified, error }) => {
                panic!("expected pending, got {identified:?}: {error:?}")
            }
            Err(CreateFailureKind::OutcomeUnknown { unknown, error }) => {
                panic!(
                    "expected pending, got outcome unknown for {}: {error:?}",
                    unknown.id()
                )
            }
        };

        for (mode, expected) in [
            ("resumed", "resumed"),
            ("no_resource", "no_resource"),
            ("unchanged", "in_flight"),
            ("pending", "in_flight"),
            ("malformed_pending", "in_flight"),
            ("resend", "resent"),
        ] {
            let provider = ConfiguredBuiltinMock::new(
                decode_controls(&carina_core::EnvironmentSnapshot::new([(
                    "CARINA_MOCK_RESUME_MODE".to_owned(),
                    mode.into(),
                )]))
                .unwrap()
                .behavior,
                provider.scope.clone(),
            )
            .unbound_provider();
            let request = runtime.block_on(async {
                let bindings = carina_core::binding_index::ResolvedBindings::default();
                let module_gate =
                    carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
                let schemas = carina_core::test_utils::preparation_schemas_with_attributes(
                    &resource.id,
                    carina_core::schema::SchemaKind::Resource,
                    &resource.attributes,
                );
                let provider_types = carina_core::provider::loaded_provider_snapshot_from_factories(
                    std::sync::Arc::new(Vec::new()),
                    schemas.clone(),
                    carina_core::EnvironmentSnapshot::empty(),
                );
                carina_core::validation::deferred_types::with_session_for_test_async(
                    provider_types.provider_context(),
                    async |type_checks| {
                        let preparation =
                            carina_core::executor::ProviderPreparationContext::for_test(
                                &bindings,
                                &module_gate,
                                &[],
                                &carina_core::provider::NoopNormalizer,
                                &schemas,
                                type_checks,
                            );
                        let create_request = carina_core::executor::prepare_create_request(
                            resource.clone(),
                            &preparation,
                        )
                        .await;
                        let create_request =
                            create_request.expect("resume fixture passes create preparation");
                        ResumeCreateRequest::for_test(pending.clone(), create_request)
                            .expect("resume fixture route matches")
                    },
                )
                .await
            });
            let result = runtime
                .block_on(provider.resume_create(request))
                .map(ResumeOutcome::into_kind)
                .map_err(ResumeFailure::into_kind);
            match (expected, result) {
                ("resumed", Ok(ResumeOutcomeKind::Resumed(created))) => {
                    assert_minted_identifier(created.identifier());
                    assert!(
                        provider
                            .lock_state_file()
                            .unwrap()
                            .load()
                            .unwrap()
                            .states
                            .contains_key(created.identifier())
                    );
                }
                ("resent", Ok(ResumeOutcomeKind::Resent(outcome))) => {
                    match outcome.into_host_for_test().into_kind() {
                        CreateOutcomeKind::Success { state } => {
                            assert_minted_identifier(state.identifier());
                            assert!(
                                provider
                                    .lock_state_file()
                                    .unwrap()
                                    .load()
                                    .unwrap()
                                    .states
                                    .contains_key(state.identifier())
                            );
                        }
                        CreateOutcomeKind::PartialSuccess { state, diagnostic } => {
                            panic!("unexpected partial resend {state:?}: {diagnostic:?}")
                        }
                    }
                }
                ("no_resource", Err(ResumeFailureKind::NoResource(error))) => drop(error),
                ("in_flight", Err(ResumeFailureKind::InFlight { pending, error })) => {
                    assert_eq!(pending.id(), &id);
                    drop(error);
                }
                (expected, Ok(ResumeOutcomeKind::Resumed(created))) => {
                    panic!("expected {expected}, got resumed {created:?}")
                }
                (expected, Ok(ResumeOutcomeKind::PartialSuccess(outcome))) => {
                    panic!("expected {expected}, got partial {outcome:?}")
                }
                (expected, Ok(ResumeOutcomeKind::Resent(outcome))) => {
                    panic!("expected {expected}, got resent {outcome:?}")
                }
                (expected, Err(ResumeFailureKind::NoResource(error))) => {
                    panic!("expected {expected}, got no-resource {error:?}")
                }
                (expected, Err(ResumeFailureKind::IdentifierReported { identified, error })) => {
                    panic!("expected {expected}, got identifier-reported {identified:?}: {error:?}")
                }
                (expected, Err(ResumeFailureKind::InFlight { pending, error })) => {
                    panic!("expected {expected}, got in flight {pending:?}: {error:?}")
                }
            }
        }
    }

    fn valid_legacy_marker_shaped_string(plaintext: &str) -> String {
        let secret = Value::Deferred(carina_core::resource::DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(string_value(plaintext)),
        ));
        let encoded = PersistedValue::encode_provider_value(&secret, None)
            .expect("test secret must be persistable");
        let encoded = serde_json::to_value(encoded).expect("serialize persisted test secret");
        format!(
            "_secret:{}",
            encoded
                .as_object()
                .and_then(|tag| tag.get(carina_core::value::PERSISTED_SECRET_KEY))
                .and_then(serde_json::Value::as_str)
                .expect("structural test secret carries a digest")
        )
    }

    fn mock_provider_config() -> carina_core::parser::ExpandedProviderConfig {
        carina_core::parser::parse_file(
            "provider mock {}\n",
            std::path::Path::new("mock_provider_config.crn"),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .unwrap()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("mock provider fixture must not retain parser placeholders")
        .providers
        .into_iter()
        .next()
        .unwrap()
    }

    #[test]
    fn builtin_provider_selection_is_shared_by_implicit_and_explicit_mock_paths() {
        assert!(uses_builtin_provider(&[], |_| {
            panic!("the implicit fallback does not depend on loaded factories")
        }));

        let source_less = mock_provider_config();
        assert!(uses_builtin_provider(
            [&source_less.loading_projection()],
            |_| false
        ));
        assert!(!uses_builtin_provider(
            [&source_less.loading_projection()],
            |_| true
        ));

        let mut sourced = source_less.clone();
        sourced.source = Some("file:///missing/mock.wasm".parse().unwrap());
        assert!(!uses_builtin_provider(
            [&sourced.loading_projection()],
            |_| false
        ));

        let mut named = source_less.clone();
        named.binding = Some("secondary".to_string());
        assert!(
            !uses_builtin_provider(
                [&sourced.loading_projection(), &named.loading_projection()],
                |_| false
            ),
            "a named instance's absent source must not override its sourced kind default",
        );
    }

    // Pin the byte-level shape so MockProvider's state file matches
    // the trailing-newline convention used by carina.state.json
    // (#2721) and carina-backend.lock (#2583).
    #[test]
    fn state_file_ends_with_trailing_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("mock-state.json");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::file(state_file.clone()).unwrap(),
        )
        .unbound_provider();
        let mut states = MockStates::default();
        let mut entry = HashMap::new();
        entry.insert(
            "k".to_string(),
            serde_json::from_value(serde_json::json!("v")).unwrap(),
        );
        states
            .states
            .insert(AppliedIdentifier::new("bucket-provider-id").unwrap(), entry);
        provider.lock_state_file().unwrap().save(&states).unwrap();
        let bytes = fs::read(&state_file).unwrap();
        assert_eq!(
            bytes.last().copied(),
            Some(b'\n'),
            "MockProvider state file must end with a trailing newline; got {:?}",
            bytes.last().map(|b| *b as char),
        );
    }

    #[test]
    fn stale_address_keyed_state_formats_are_rejected() {
        let objects = serde_json::json!({
            "test.resource.legacy": {"name": "legacy"}
        });
        let unversioned = MockProvider::decode_state_file(&objects.to_string())
            .err()
            .expect("unversioned address-keyed files must fail");
        assert_eq!(unversioned.kind(), ErrorKind::InvalidData);
        assert!(
            unversioned
                .to_string()
                .contains("unknown field `test.resource.legacy`"),
            "{unversioned}"
        );
        for version in [1, 2] {
            let content = serde_json::json!({"version": version, "states": objects});
            let error = MockProvider::decode_state_file(&content.to_string())
                .err()
                .expect("old address-keyed versions must fail");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(
                error.to_string(),
                format!("unsupported mock state version {version}; expected 3")
            );
        }
    }

    #[test]
    fn fresh_v3_state_round_trip_keeps_marker_shaped_plaintext_plain() {
        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("mock-state.json");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::file(state_file.clone()).unwrap(),
        )
        .unbound_provider();
        let marker = valid_legacy_marker_shaped_string("mock-v3-collision");
        let plain = string_value(marker.clone());
        let id = ResourceId::with_provider_identity("mock", "test.resource", "collision", None);
        let resource = Resource::with_provider("mock", "test.resource", "collision", None)
            .with_attribute("name", string_value("collision"))
            .with_attribute("comment", plain.clone())
            .with_attribute(
                "tags",
                Value::Concrete(ConcreteValue::Map(
                    [("nested".to_string(), plain.clone())]
                        .into_iter()
                        .collect(),
                )),
            );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        let identifier = runtime
            .block_on(dispatch_mock_create(&provider, resource))
            .map(created_identifier)
            .expect("create should save mock v3 state");
        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(raw["version"], 3);
        assert_eq!(raw["states"][identifier.as_str()]["comment"], marker);
        assert_eq!(raw["states"][identifier.as_str()]["tags"]["nested"], marker);

        let state = runtime
            .block_on(carina_core::managed_read::read_provider_once_for_test(
                &provider,
                &id,
                &identifier,
            ))
            .expect("fresh mock v3 state should reload")
            .into_state();
        carina_core::assert_differ_eq!(state.attributes.get("comment"), Some(&plain.to_snapshot()));
        assert!(matches!(
            state.attributes.get("tags"),
            Some(Value::Concrete(ConcreteValue::Map(values)))
                if carina_core::resource::DifferEq::differ_eq(&(values.get("nested")), &(Some(&plain.to_snapshot())))
        ));
    }

    #[tokio::test]
    async fn data_source_read_with_unresolved_identity_returns_not_found() {
        let provider = ConfiguredBuiltinMock::new(MockBehavior::default(), MockScope::memory())
            .unbound_provider();
        let id = ResourceId::pending_with_provider("mock", "test.resource", None);

        assert!(
            provider
                .read_attributes(&id, MockReadTarget::DataSource)
                .await
                .expect("an unresolved data-source identity must be treated as not found")
                .is_none()
        );
    }

    #[test]
    fn read_omits_top_level_write_only_attributes() {
        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("mock-state.json");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::file(state_file).unwrap(),
        )
        .unbound_provider();
        let id = ResourceId::with_provider_identity("mock", "test.resource", "hidden", None);
        let resource = Resource::with_provider("mock", "test.resource", "hidden", None)
            .with_attribute("name", string_value("hidden"))
            .with_attribute("password", string_value("not-returned"))
            .with_attribute("create_secret", string_value("not-returned"))
            .with_attribute("pinned_secret", string_value("not-returned"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        let identifier = runtime
            .block_on(dispatch_mock_create(&provider, resource))
            .map(created_identifier)
            .expect("create should persist the write-only request value");
        let state = runtime
            .block_on(carina_core::managed_read::read_provider_once_for_test(
                &provider,
                &id,
                &identifier,
            ))
            .expect("read should succeed")
            .into_state();

        assert!(state.exists, "read must find the created object");
        for key in [
            WRITE_ONLY_PASSWORD_ATTRIBUTE,
            WRITE_ONLY_CREATE_SECRET_ATTRIBUTE,
            WRITE_ONLY_PINNED_SECRET_ATTRIBUTE,
        ] {
            assert!(
                !state.attributes.contains_key(key),
                "provider reads must omit write-only attribute {key}"
            );
        }
    }

    #[test]
    fn corrupt_or_invalid_state_file_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("mock-state.json");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::file(state_file.clone()).unwrap(),
        )
        .unbound_provider();
        let id = ResourceId::with_provider_identity("mock", "test.resource", "broken", None);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        for (content, terminal_detail) in [
            ("{".to_string(), "EOF while parsing an object"),
            (
                serde_json::json!({
                    "version": 3,
                    "states": {
                        "broken-id": {
                            "payload": {"$unknown": true}
                        }
                    }
                })
                .to_string(),
                "mock state store key \"broken-id\" attribute \"payload\" is not valid persisted JSON",
            ),
            (
                serde_json::json!({
                    "version": 3,
                    "states": {},
                    "data_sources": {
                        "test.resource.broken": {
                            "payload": {"$unknown": true}
                        }
                    }
                })
                .to_string(),
                "mock state store key \"test.resource.broken\" attribute \"payload\" is not valid persisted JSON",
            ),
        ] {
            fs::write(&state_file, content).unwrap();
            let error = runtime
                .block_on(carina_core::managed_read::read_provider_once_for_test(
                    &provider,
                    &id,
                    &AppliedIdentifier::new("mock-id").unwrap(),
                ))
                .expect_err("corrupt mock state must not look like an empty store");
            let rendered = error.to_string();
            assert!(
                rendered.contains("Failed to load mock state")
                    && rendered.contains(terminal_detail),
                "unexpected error: {error}"
            );
            assert_eq!(rendered.matches(terminal_detail).count(), 1, "{rendered}");
        }
    }

    #[test]
    fn versioned_state_file_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("mock-state.json");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::file(state_file.clone()).unwrap(),
        )
        .unbound_provider();
        let id = ResourceId::with_provider_identity("mock", "test.resource", "versioned", None);
        let payload = Value::Concrete(ConcreteValue::Map(
            [("$x".to_string(), string_value("kept"))]
                .into_iter()
                .collect(),
        ));
        let resource = Resource::with_provider("mock", "test.resource", "versioned", None)
            .with_attribute("name", string_value("versioned"))
            .with_attribute("payload", payload.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        let identifier = runtime
            .block_on(dispatch_mock_create(&provider, resource))
            .map(created_identifier)
            .expect("create should save versioned mock state");
        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(raw.get("version"), Some(&serde_json::json!(3)));
        assert!(raw.get("states").is_some());

        let state = runtime
            .block_on(carina_core::managed_read::read_provider_once_for_test(
                &provider,
                &id,
                &identifier,
            ))
            .expect("new mock state should reload")
            .into_state();
        carina_core::assert_differ_eq!(
            state.attributes.get("payload"),
            Some(&payload.to_snapshot())
        );
    }

    #[test]
    fn canonical_enum_survives_create_then_read() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior::default(),
            MockScope::file(tmp.path().join("mock-state.json")).unwrap(),
        )
        .unbound_provider();
        let id = ResourceId::with_provider_identity("mock", "test.resource", "enum", None);
        let canonical: carina_core::value::PersistedValue =
            serde_json::from_value(serde_json::json!({
                "$enum": {
                    "identity": {
                        "provider": "mock",
                        "segments": ["test", "resource"],
                        "kind": "Mode"
                    },
                    "api_value": "active"
                }
            }))
            .expect("canonical enum fixture is valid");
        let canonical = canonical
            .decode()
            .expect("canonical enum fixture is non-null");
        let resource = Resource::with_provider("mock", "test.resource", "enum", None)
            .with_attribute("name", string_value("enum"))
            .with_attribute(
                "mode",
                canonical
                    .to_value_at("mock.test.resource.enum.mode")
                    .expect("ordinary enum fixture is available as an authored value"),
            );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();

        let read = runtime.block_on(async {
            let identifier = created_identifier(
                dispatch_mock_create(&provider, resource)
                    .await
                    .expect("create succeeds"),
            );
            carina_core::managed_read::read_provider_once_for_test(&provider, &id, &identifier)
                .await
                .expect("read succeeds")
                .into_state()
        });

        carina_core::assert_differ_eq!(read.attributes.get("mode"), Some(&canonical));
    }

    #[test]
    fn append_delete_log_records_resource_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let log_path = tmp.path().join("delete.log");
        let first = ResourceId::with_provider_identity("mock", "test.resource", "first", None);
        let second = ResourceId::with_provider_identity("mock", "test.resource", "second", None);

        MockProvider::append_delete_log(
            log_path.clone(),
            &MockProvider::resolved_resource_address(&first).unwrap(),
        )
        .unwrap();
        MockProvider::append_delete_log(
            log_path.clone(),
            &MockProvider::resolved_resource_address(&second).unwrap(),
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(log_path).unwrap(),
            "test.resource.first\ntest.resource.second\n"
        );
    }

    #[test]
    fn op_log_records_successful_create_update_delete_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("mock-state.json");
        let log_path = tmp.path().join("op.log");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                observations: MockObservations {
                    operation_log: Some(log_path.clone()),
                    ..MockObservations::default()
                },
                ..MockBehavior::default()
            },
            MockScope::file(state_file).unwrap(),
        )
        .unbound_provider();
        let id = ResourceId::with_provider_identity("mock", "test.resource", "web-acl-new", None);
        let resource = Resource::with_provider("mock", "test.resource", "web-acl-new", None)
            .with_attribute("name", string_value("web-acl-new"))
            .with_attribute("comment", string_value("v1"));
        let update_resource = resource
            .clone()
            .with_attribute("comment", string_value("v2"));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let identifier = created_identifier(
                dispatch_mock_create(&provider, resource)
                    .await
                    .expect("create should succeed"),
            );

            let mut from_attrs = HashMap::new();
            from_attrs.insert("name".to_string(), string_value("web-acl-new"));
            from_attrs.insert("comment".to_string(), string_value("v1"));
            let from =
                State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), from_attrs)
                    .with_identifier(identifier.as_str());
            let bindings = carina_core::binding_index::ResolvedBindings::default();
            let module_gate =
                carina_core::executor::ModuleConstraintGate::from_live_compositions(&[]);
            let schemas = fixture_schemas();
            let provider_types = carina_core::provider::loaded_provider_snapshot_from_factories(
                std::sync::Arc::new(Vec::new()),
                schemas.clone(),
                carina_core::EnvironmentSnapshot::empty(),
            );
            carina_core::validation::deferred_types::with_session_for_test_async(
                provider_types.provider_context(),
                async |type_checks| {
                    let preparation = carina_core::executor::ProviderPreparationContext::for_test(
                        &bindings,
                        &module_gate,
                        &[],
                        &carina_core::provider::NoopNormalizer,
                        &schemas,
                        type_checks,
                    );
                    let request = carina_core::executor::prepare_update_request(
                        update_resource,
                        from.to_snapshot(),
                        &["comment".to_string()],
                        &preparation,
                    )
                    .await;
                    let request = request.expect("update request should pass checked preparation");
                    let prepared = carina_core::replacement::update_permit_with_schemas_for_test(
                        identifier.clone(),
                        request,
                        &schemas,
                    );
                    carina_core::executor::dispatch_update(&mock_boundary(&provider), prepared)
                        .await
                        .expect("update should succeed");

                    carina_core::executor::dispatch_delete(
                        &mock_boundary(&provider),
                        carina_core::executor::delete_permit_for_test(
                            id.clone(),
                            identifier.clone(),
                            Default::default(),
                        ),
                        &carina_core::schema::SchemaRegistry::new(),
                    )
                    .await
                    .expect("delete should succeed");
                },
            )
            .await
        });

        assert_eq!(
            fs::read_to_string(log_path).unwrap(),
            "create test.resource.web-acl-new\n\
             update test.resource.web-acl-new\n\
             delete test.resource.web-acl-new\n"
        );
    }

    #[test]
    fn op_log_records_provider_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("mock-state.json");
        let log_path = tmp.path().join("op.log");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                observations: MockObservations {
                    operation_log: Some(log_path.clone()),
                    ..MockObservations::default()
                },
                ..MockBehavior::default()
            },
            MockScope::file(state_file).unwrap(),
        )
        .unbound_provider();
        let id = ResourceId::with_provider_identity("mock", "test.resource", "read-me", None);
        let resource = Resource::with_provider("mock", "test.resource", "read-me", None)
            .with_attribute("name", string_value("read-me"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let identifier = created_identifier(
                dispatch_mock_create(&provider, resource)
                    .await
                    .expect("create should succeed"),
            );
            fs::write(&log_path, "").expect("clear create log");
            carina_core::managed_read::read_provider_once_for_test(&provider, &id, &identifier)
                .await
                .expect("read should succeed");
        });

        assert_eq!(
            fs::read_to_string(log_path).unwrap(),
            "read test.resource.read-me\n"
        );
    }

    #[test]
    fn op_log_records_normalizer_calls() {
        use carina_core::provider::ProviderNormalizer;

        let tmp = tempfile::tempdir().unwrap();
        let log_path = tmp.path().join("op.log");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                observations: MockObservations {
                    operation_log: Some(log_path.clone()),
                    ..MockObservations::default()
                },
                ..MockBehavior::default()
            },
            MockScope::file(tmp.path().join("mock-state.json")).unwrap(),
        )
        .unbound_provider();
        let mut resources =
            vec![Resource::with_provider("mock", "test.resource", "normalize-me", None).into()];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime
            .block_on(
                MockNormalizer {
                    observations: provider.behavior.observations.clone(),
                }
                .normalize_desired(&mut resources),
            )
            .expect("normalizer should succeed");

        assert_eq!(
            fs::read_to_string(log_path).unwrap(),
            "normalize_desired test.resource.normalize-me\n"
        );
    }

    #[test]
    fn create_fail_for_returns_error_without_op_log_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("mock-state.json");
        let log_path = tmp.path().join("op.log");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                observations: MockObservations {
                    operation_log: Some(log_path.clone()),
                    ..MockObservations::default()
                },
                create_fail_for: Some("test.resource.blocked".to_owned()),
                ..MockBehavior::default()
            },
            MockScope::file(state_file).unwrap(),
        )
        .unbound_provider();
        let resource = Resource::with_provider("mock", "test.resource", "blocked", None)
            .with_attribute("name", string_value("blocked"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();

        let err = runtime
            .block_on(dispatch_mock_create(&provider, resource))
            .expect_err("create should fail when CARINA_MOCK_CREATE_FAIL_FOR matches");
        assert_eq!(err.to_string(), "create failed and left no resource");
        let message = std::error::Error::source(&err)
            .expect("classified create failure retains the provider error")
            .to_string();
        assert!(
            message.contains("CARINA_MOCK_CREATE_FAIL_FOR")
                && message.contains("test.resource.blocked"),
            "create failure source should mention env var and resource key, got: {message}"
        );

        let log = fs::read_to_string(log_path).unwrap_or_default();
        assert!(
            !log.lines()
                .any(|line| line == "create test.resource.blocked"),
            "failed create must not emit CARINA_MOCK_OP_LOG entry, got: {log:?}"
        );
    }

    #[tokio::test]
    async fn read_fail_for_returns_provider_error_even_when_object_is_missing() {
        for selector in ["*", "test.resource.r", "mock.test.resource.r"] {
            let controls = carina_core::EnvironmentSnapshot::new([(
                "CARINA_MOCK_READ_FAIL_FOR".to_owned(),
                selector.into(),
            )]);
            let provider = ConfiguredBuiltinMock::new(
                decode_controls(&controls).unwrap().behavior,
                MockScope::memory(),
            )
            .unbound_provider();
            let id = ResourceId::with_provider_identity("mock", "test.resource", "r", None);
            let identifier = AppliedIdentifier::new("missing-id").unwrap();
            assert!(matches!(
                carina_core::managed_read::read_provider_once_for_test(&provider, &id, &identifier)
                    .await,
                Err(carina_core::provider::HostError::ApiError(_))
            ));
            if selector != "*" {
                let other =
                    ResourceId::with_provider_identity("mock", "test.resource", "other", None);
                assert!(
                    carina_core::managed_read::read_provider_once_for_test(
                        &provider,
                        &other,
                        &identifier
                    )
                    .await
                    .unwrap()
                    .is_absent()
                );
            }
        }
    }

    #[tokio::test]
    async fn read_not_found_error_for_returns_typed_provider_error_in_process() {
        for selector in ["*", "test.resource.r", "mock.test.resource.r"] {
            let provider = std::sync::Arc::new(
                ConfiguredBuiltinMock::new(
                    MockBehavior {
                        read_not_found_error_for: Some(ResourceSelector::parse(selector)),
                        ..MockBehavior::default()
                    },
                    MockScope::memory(),
                )
                .unbound_provider(),
            );
            let id = ResourceId::with_provider_identity("mock", "test.resource", "r", None);
            let identifier = AppliedIdentifier::new("missing-id").unwrap();
            let error =
                carina_core::managed_read::read_provider_once_for_test(&provider, &id, &identifier)
                    .await
                    .unwrap()
                    .into_present(|| panic!("the injected NotFound error must preserve its source"))
                    .unwrap_err();
            assert!(matches!(
                error,
                carina_core::provider::HostError::NotFound(_)
            ));
            let boundary = carina_core::test_utils::provider_text::boundary(Box::new(
                std::sync::Arc::clone(&provider),
            ));
            let host_error =
                carina_core::managed_read::read_managed_resource_once(&boundary, &id, &identifier)
                    .await
                    .unwrap()
                    .into_present(|| panic!("the injected NotFound error must preserve its source"))
                    .unwrap_err();
            assert!(matches!(
                host_error,
                carina_core::provider::HostError::NotFound(_)
            ));
            assert!(
                host_error
                    .to_string()
                    .contains("CARINA_MOCK_READ_NOT_FOUND_ERROR_FOR")
            );
            if selector != "*" {
                let other =
                    ResourceId::with_provider_identity("mock", "test.resource", "other", None);
                assert!(
                    carina_core::managed_read::read_provider_once_for_test(
                        &provider,
                        &other,
                        &identifier
                    )
                    .await
                    .unwrap()
                    .is_absent()
                );
            }
        }
    }

    #[test]
    fn create_release_handshake_keeps_create_pending_until_released() {
        let tmp = tempfile::tempdir().unwrap();
        let ready = tmp.path().join("create-ready");
        let release = tmp.path().join("create-release");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                create_delay: Some(SelectedDelay {
                    address: "test.resource.slow".to_owned(),
                    duration: Duration::from_millis(25),
                }),
                create_release: Some(release.clone()),
                observations: MockObservations {
                    create_ready: Some(ready.clone()),
                    ..MockObservations::default()
                },
                ..MockBehavior::default()
            },
            MockScope::file(tmp.path().join("mock-state.json")).unwrap(),
        )
        .unbound_provider();
        let resource = Resource::with_provider("mock", "test.resource", "slow", None)
            .with_attribute("name", string_value("slow"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();

        let (initially_pending, ready_seen, still_pending, released, outcome) =
            runtime.block_on(async {
                let create = dispatch_mock_create(&provider, resource);
                tokio::pin!(create);
                let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                let first = create.as_mut().poll(&mut context);
                let initially_pending = first.is_pending();
                let ready_seen = ready.exists();
                tokio::time::advance(Duration::from_secs(60)).await;
                let after_wait = if initially_pending {
                    create.as_mut().poll(&mut context)
                } else {
                    first
                };
                let still_pending = after_wait.is_pending();
                let released = fs::write(&release, b"");
                let outcome = match after_wait {
                    std::task::Poll::Ready(result) => Some(result),
                    std::task::Poll::Pending if released.is_ok() => Some(create.await),
                    std::task::Poll::Pending => None,
                };
                (
                    initially_pending,
                    ready_seen,
                    still_pending,
                    released,
                    outcome,
                )
            });

        assert!(initially_pending);
        assert!(ready_seen, "the mock must report when its create is parked");
        assert!(still_pending, "elapsed time must not release the create");
        released.unwrap();
        outcome.unwrap().unwrap();
    }

    #[test]
    fn create_delay_delays_matching_resource_create() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                create_delay: Some(SelectedDelay {
                    address: "test.resource.slow".to_owned(),
                    duration: Duration::from_millis(25),
                }),
                ..MockBehavior::default()
            },
            MockScope::file(tmp.path().join("mock-state.json")).unwrap(),
        )
        .unbound_provider();
        let resource = Resource::with_provider("mock", "test.resource", "slow", None)
            .with_attribute("name", string_value("slow"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();

        let (outcome, elapsed) = runtime.block_on(async {
            let started = tokio::time::Instant::now();
            let outcome = dispatch_mock_create(&provider, resource).await;
            (outcome, started.elapsed())
        });

        outcome.unwrap();
        assert_eq!(elapsed, Duration::from_millis(25));
    }

    #[test]
    fn delete_release_handshake_keeps_delete_pending_until_released() {
        let tmp = tempfile::tempdir().unwrap();
        let ready = tmp.path().join("delete-ready");
        let release = tmp.path().join("delete-release");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                delete_delay: Some(SelectedDelay {
                    address: "test.resource.slow".to_owned(),
                    duration: Duration::from_millis(25),
                }),
                delete_release: Some(release.clone()),
                observations: MockObservations {
                    delete_ready: Some(ready.clone()),
                    ..MockObservations::default()
                },
                ..MockBehavior::default()
            },
            MockScope::file(tmp.path().join("mock-state.json")).unwrap(),
        )
        .unbound_provider();
        let id = ResourceId::with_provider_identity("mock", "test.resource", "slow", None);
        let identifier = AppliedIdentifier::new("mock-id").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();

        let (initially_pending, ready_seen, still_pending, released, outcome) =
            runtime.block_on(async {
                let schemas = carina_core::schema::SchemaRegistry::new();
                let provider_boundary = mock_boundary(&provider);
                let delete = carina_core::executor::dispatch_delete(
                    &provider_boundary,
                    carina_core::executor::delete_permit_for_test(
                        id.clone(),
                        identifier.clone(),
                        Default::default(),
                    ),
                    &schemas,
                );
                tokio::pin!(delete);
                let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                let first = delete.as_mut().poll(&mut context);
                let initially_pending = first.is_pending();
                let ready_seen = ready.exists();
                tokio::time::advance(Duration::from_secs(60)).await;
                let after_wait = if initially_pending {
                    delete.as_mut().poll(&mut context)
                } else {
                    first
                };
                let still_pending = after_wait.is_pending();
                let released = fs::write(&release, b"");
                let outcome = match after_wait {
                    std::task::Poll::Ready(result) => Some(result),
                    std::task::Poll::Pending if released.is_ok() => Some(delete.await),
                    std::task::Poll::Pending => None,
                };
                (
                    initially_pending,
                    ready_seen,
                    still_pending,
                    released,
                    outcome,
                )
            });

        assert!(initially_pending);
        assert!(ready_seen, "the mock must report when its delete is parked");
        assert!(still_pending, "elapsed time must not release the delete");
        released.unwrap();
        outcome.unwrap().unwrap();
    }

    #[test]
    fn delete_delay_delays_matching_resource_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("mock-state.json");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                delete_delay: Some(SelectedDelay {
                    address: "test.resource.slow".to_owned(),
                    duration: Duration::from_millis(25),
                }),
                ..MockBehavior::default()
            },
            MockScope::file(state_file).unwrap(),
        )
        .unbound_provider();
        let id = ResourceId::with_provider_identity("mock", "test.resource", "slow", None);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();

        let identifier =
            AppliedIdentifier::new("mock-id").expect("the mock identifier is non-empty");
        let (outcome, elapsed) = runtime.block_on(async {
            let started = tokio::time::Instant::now();
            let outcome = carina_core::executor::dispatch_delete(
                &mock_boundary(&provider),
                carina_core::executor::delete_permit_for_test(
                    id.clone(),
                    identifier.clone(),
                    Default::default(),
                ),
                &carina_core::schema::SchemaRegistry::new(),
            )
            .await;
            (outcome, tokio::time::Instant::now() - started)
        });

        outcome.unwrap();
        assert_eq!(elapsed, Duration::from_millis(25));
    }
    #[tokio::test]
    async fn for_value_keys_generated_strings_schema_and_controls() {
        let schemas = builtin_schemas();
        let schema = schemas
            .iter()
            .find(|schema| schema.as_schema().resource_type() == "test.deferred_source")
            .unwrap();
        assert!(
            schema.effective_attribute("generated_strings").is_some(),
            "apply-time String-list source must be provider-populated"
        );
        let environment = carina_core::EnvironmentSnapshot::new([(
            "CARINA_MOCK_GENERATED_STRINGS".to_string(),
            "[\"a\",\"b\"]".into(),
        )]);
        let controls = crate::behavior::decode_controls(&environment).unwrap();
        let provider =
            ConfiguredBuiltinMock::new(controls.behavior, MockScope::memory()).unbound_provider();
        let resource = Resource::with_provider("mock", "test.deferred_source", "source", None)
            .with_attribute("name", string_value("producer"));
        let id = resource.id.clone();
        let identifier =
            created_identifier(dispatch_mock_create(&provider, resource).await.unwrap());
        let state =
            carina_core::managed_read::read_provider_once_for_test(&provider, &id, &identifier)
                .await
                .unwrap()
                .into_state();
        let expected: carina_core::resource::SnapshotValue =
            Value::Concrete(ConcreteValue::List(vec![
                Value::Concrete(ConcreteValue::String("a".into())),
                Value::Concrete(ConcreteValue::String("b".into())),
            ]));
        carina_core::assert_differ_eq!(state.attributes["generated_strings"], expected);
    }
}

#[cfg(test)]
#[path = "../../carina-core/tests/support/provider_text.rs"]
mod provider_text_fixtures;

/// Shared native/WASM mock function declarations.
pub fn function_declarations() -> Vec<carina_core::schema::FunctionDeclaration> {
    use carina_core::schema::{AttributeType, FunctionDeclaration, FunctionParameter};
    ["kms.decrypt", "decrypt"]
        .into_iter()
        .map(|name| {
            FunctionDeclaration::new(name, AttributeType::string())
                .parameter(FunctionParameter::required(
                    "ciphertext",
                    AttributeType::string(),
                ))
                .parameter(FunctionParameter::optional(
                    "key_id",
                    AttributeType::string(),
                ))
        })
        .collect()
}
