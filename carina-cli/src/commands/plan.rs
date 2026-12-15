mod backend_config;
#[cfg(test)]
mod ordering_tests;
pub use backend_config::SavedBackendConfig;

use carina_core::resource::{PersistedDestroyDependencies, ResolvedResourceId};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Deref;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use crate::output_style::Colorize;
use serde::{Deserialize, Serialize};

#[cfg(test)]
use carina_core::config_loader::load_configuration_with_config;
use carina_core::data_source_value::DataSourceValue;
use carina_core::detail_rows::HistoricalDisplayAttributes;
use carina_core::differ::rebind_current_for_move;
#[cfg(any(test, feature = "test-utils"))]
use carina_core::effect::Effect;
use carina_core::effect::{EffectGeneration, UnresolvedSavedEffect};
#[cfg(test)]
use carina_core::parser::ProviderConfig;
use carina_core::parser::{
    ExpandedBackendConfig as BackendConfig, ProviderContext, ResolvedProviderConfigs,
    SavedProviderConfigs, UpstreamState,
};
use carina_core::paths::ResolvedPath;
use carina_core::paths::{CanonicalPath, PersistedPath};
use carina_core::plan::{Plan, SnapshotPlan, UnresolvedSavedPlan};
use carina_core::provider::{ProviderInstanceKey, ProviderRouter, ReferenceScope};
use carina_core::provider_source::ProviderSource;
#[cfg(test)]
use carina_core::resource::DeferredValue;
#[cfg(any(test, feature = "test-utils"))]
use carina_core::resource::StateValueLeaf;
use carina_core::resource::{
    AbsoluteBindingAddress, CompositionSourceIdentityResolver, ConcreteValue, Current,
    ModuleSource, NoPlaceholder, PlanValueKind, Resource, ResourceId, SavedComposition,
    SavedDataSource, SavedModuleSource, SavedResource, SnapshotLeaf, SnapshotState, SnapshotValue,
    State, Value,
};

#[cfg(test)]
fn absolute_binding(name: &str) -> AbsoluteBindingAddress {
    carina_core::resource::absolute_binding_address_for_test(name)
}

#[cfg(test)]
fn root_resource_ref(binding: &str, attribute: &str) -> Value {
    Value::resource_ref(binding, attribute, Vec::new()).resolve_root_for_test()
}
#[cfg(test)]
use carina_core::config_loader::load_configuration_for_bootstrap;
use carina_core::schema::SchemaKind;
use carina_core::upstream_exports::AdmittedRemoteBindings;
#[cfg(test)]
use carina_core::value::PersistedValue;
use carina_core::value::{
    PersistedExportValue, redact_secrets_in_resource,
    redact_secrets_in_resource_reusing_persisted_hashes,
    redact_secrets_in_resource_using_evaluated,
};
use carina_state::{ResolvedReadBackend, S3BootstrapInfo, StateFile, StorageReadinessStatus};

use super::{BackendLockRequirement, ReadBackendWarningPolicy, resolve_backend_for_read};
use crate::DetailLevel;
use crate::commands::shared::progress::ProgressSink;
pub use crate::commands::shared::state_writeback::PersistedDirectiveChange;
use crate::commands::shared::state_writeback::persisted_directive_changes;
use crate::display::format_persisted_directive_changes;
use crate::error::{AppError, LockedStateReloadError, PlanFileJsonError};
#[cfg(test)]
use crate::plan_image::PlanImageError;
#[cfg(test)]
use crate::plan_image::{
    ImageTheme, InlineImageProtocol, PlanImageTarget, Theme, resolve_plan_image_options,
};

use crate::plan_image::{
    InlineImageRequest, PlanImageInput, RenderedInlineImage, ResolvedPlanImageTarget,
    StateMetadata, render_plan_outputs, write_inline_image, write_plan_image,
};
use crate::plan_summary::PlanChangeSummary;
use crate::wiring::{
    LoadedProviderArtifact, ProviderLoad, ValidatedConfig, WiringContext,
    create_plan_from_parsed_with_upstream_with_ctx, provider_factory_source,
};
use carina_core::hint::ProjectCommand;

fn deserialize_persisted_destroy_dependency_vec<'de, D>(
    deserializer: D,
) -> Result<Vec<PersistedDestroyDependencies>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<BTreeSet<ResolvedResourceId>>::deserialize(deserializer)?
        .into_iter()
        .map(PersistedDestroyDependencies::decode_persisted)
        .collect::<Result<Vec<_>, _>>()
        .map_err(serde::de::Error::custom)
}

fn schema_kind_label(kind: SchemaKind) -> &'static str {
    match kind {
        SchemaKind::Resource => "managed",
        SchemaKind::DataSource => "data source",
    }
}

/// Presence and, when present, semantic identity of one referenced schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeSchemaFingerprint {
    Present(String),
    Absent,
}

/// One schema in a provider fingerprint, retained so apply can identify a
/// changed or vanished type without persisting the full provider schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSchemaTypeFingerprint {
    pub kind: SchemaKind,
    pub resource_type: String,
    pub fingerprint: TypeSchemaFingerprint,
}

/// Fingerprint of exactly the provider schemas referenced by one saved plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSchemaFingerprint {
    pub schemas: Vec<PlanSchemaTypeFingerprint>,
}

/// Provider schema snapshot persisted in a saved plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSchemaFingerprints {
    pub providers: BTreeMap<String, ProviderSchemaFingerprint>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PlanSchemaReference {
    provider: String,
    kind: SchemaKind,
    resource_type: String,
}

/// Immutable inventory of schema types referenced by a decoded saved plan.
///
/// Saved-plan apply captures this before the locked-state reload consumes
/// [`PlanFileContents::current_states`], then carries it to schema verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanSchemaReferences(BTreeSet<PlanSchemaReference>);

/// Structured comparison failure consumed by the saved-plan apply typestate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanSchemaFingerprintMismatch {
    pub(crate) providers: BTreeMap<String, Vec<String>>,
}

/// Saved, typed phase-2 outcome for one configured data source.
///
/// The address is stored alongside the outcome so saved-plan loading can
/// validate that the set is exactly the plan's configured data-source set
/// before constructing [`carina_core::data_source_value::DataSourceValues`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedDataSourceValue {
    pub id: ResourceId,
    pub value: carina_core::data_source_value::DataSourceValue,
}

pub type PlanProviderArtifacts = BTreeMap<String, RecordedProviderArtifact>;

pub type PlanProviderScopes = BTreeMap<ProviderInstanceKey, ReferenceScope>;

/// One initialized provider instance and the scope returned by that exact
/// instance. The wire uses a sorted list because JSON object keys cannot
/// faithfully encode the structured provider route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedProviderScope {
    pub instance: ProviderInstanceKey,
    pub scope: ReferenceScope,
}

/// The first deterministic difference between saved and initialized provider
/// instance scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderScopeMismatch {
    pub(crate) instance: ProviderInstanceKey,
    pub(crate) recorded: ReferenceScope,
    pub(crate) initialized: Option<ReferenceScope>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordedProviderScopes(PlanProviderScopes);

impl RecordedProviderScopes {
    #[cfg(test)]
    pub(crate) fn from_router(provider: &ProviderRouter) -> Self {
        Self(provider.provider_scopes())
    }

    fn from_router_for_instances(
        provider: &ProviderRouter,
        instances: &BTreeSet<ProviderInstanceKey>,
    ) -> Self {
        let mut scopes = provider.provider_scopes();
        scopes.retain(|instance, _scope| instances.contains(instance));
        Self(scopes)
    }

    pub(crate) fn verify(
        &self,
        provider: &ProviderRouter,
    ) -> Result<(), Box<ProviderScopeMismatch>> {
        let initialized = provider.provider_scopes();
        for instance in self.0.keys() {
            let recorded = self
                .0
                .get(instance)
                .expect("an iterated recorded provider scope must exist");
            let current = initialized.get(instance);
            if Some(recorded) != current {
                return Err(Box::new(ProviderScopeMismatch {
                    instance: instance.clone(),
                    recorded: recorded.clone(),
                    initialized: current.cloned(),
                }));
            }
        }
        Ok(())
    }

    fn into_wire(self) -> Vec<RecordedProviderScope> {
        self.0
            .into_iter()
            .map(|(instance, scope)| RecordedProviderScope { instance, scope })
            .collect()
    }

    fn try_from_wire(records: Vec<RecordedProviderScope>) -> Result<Self, ProviderEvidenceError> {
        let mut scopes = BTreeMap::new();
        for RecordedProviderScope { instance, scope } in records {
            if scopes.insert(instance.clone(), scope).is_some() {
                return Err(ProviderEvidenceError::DuplicateProviderScope { instance });
            }
        }
        Ok(Self(scopes))
    }
}

/// Provider artifact identity persisted in a saved plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordedProviderArtifact {
    BuiltIn,
    Wasm {
        sha256: String,
        origin: RecordedArtifactOrigin,
    },
}

/// Provider artifact implementation selected by a saved provider configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderArtifactKind {
    BuiltIn,
    Wasm,
}

impl std::fmt::Display for ProviderArtifactKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::BuiltIn => "built-in",
            Self::Wasm => "wasm",
        })
    }
}

/// Resolver origin persisted for one WASM provider artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordedArtifactOrigin {
    Locked {
        source: String,
        version: RecordedLockedArtifactVersion,
    },
    File,
}

impl std::fmt::Display for RecordedArtifactOrigin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Locked { source, version: _ } => {
                write!(formatter, "locked source `{source}`")
            }
            Self::File => formatter.write_str("file"),
        }
    }
}

/// Artifact origin required by a saved provider configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectedRecordedArtifactOrigin {
    File,
    Locked { source: String },
}

impl ExpectedRecordedArtifactOrigin {
    fn from_source(source: &ProviderSource) -> Self {
        match source {
            ProviderSource::File(_source) => Self::File,
            ProviderSource::Remote(remote) => Self::Locked {
                source: remote.source_key().to_string(),
            },
        }
    }

    fn matches(&self, recorded: &RecordedArtifactOrigin) -> bool {
        match (self, recorded) {
            (Self::File, RecordedArtifactOrigin::File) => true,
            (Self::File, RecordedArtifactOrigin::Locked { .. }) => false,
            (Self::Locked { .. }, RecordedArtifactOrigin::File) => false,
            (
                Self::Locked {
                    source: expected_source,
                },
                RecordedArtifactOrigin::Locked {
                    source: recorded_source,
                    version: _version,
                },
            ) => expected_source == recorded_source,
        }
    }
}

impl std::fmt::Display for ExpectedRecordedArtifactOrigin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File => formatter.write_str("file"),
            Self::Locked { source } => write!(formatter, "locked source `{source}`"),
        }
    }
}

/// Lock-resolved version facts persisted for one provider artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordedLockedArtifactVersion {
    Version { version: String },
    Revision { resolved_sha: String },
    RegistryRevision { revision: String, version: String },
}

impl From<&LoadedProviderArtifact> for RecordedProviderArtifact {
    fn from(artifact: &LoadedProviderArtifact) -> Self {
        match artifact {
            LoadedProviderArtifact::BuiltIn => Self::BuiltIn,
            LoadedProviderArtifact::Wasm(identity) => {
                let origin = match identity.origin() {
                    carina_provider_resolver::LoadedArtifactOrigin::Locked { source, version } => {
                        let version = match version {
                            carina_provider_resolver::LockedArtifactVersion::Version {
                                version,
                            } => RecordedLockedArtifactVersion::Version {
                                version: version.clone(),
                            },
                            carina_provider_resolver::LockedArtifactVersion::Revision {
                                resolved_sha,
                            } => RecordedLockedArtifactVersion::Revision {
                                resolved_sha: resolved_sha.clone(),
                            },
                            carina_provider_resolver::LockedArtifactVersion::RegistryRevision {
                                revision,
                                version,
                            } => RecordedLockedArtifactVersion::RegistryRevision {
                                revision: revision.clone(),
                                version: version.clone(),
                            },
                        };
                        RecordedArtifactOrigin::Locked {
                            source: source.to_string(),
                            version,
                        }
                    }
                    carina_provider_resolver::LoadedArtifactOrigin::File => {
                        RecordedArtifactOrigin::File
                    }
                };
                Self::Wasm {
                    sha256: identity.sha256().to_string(),
                    origin,
                }
            }
        }
    }
}

impl RecordedProviderArtifact {
    pub(crate) fn summary(&self) -> String {
        match self {
            Self::BuiltIn => "built-in".to_string(),
            Self::Wasm { sha256, origin } => {
                let suffix = match origin {
                    RecordedArtifactOrigin::File => "file".to_string(),
                    RecordedArtifactOrigin::Locked { source, version } => match version {
                        RecordedLockedArtifactVersion::Version { version } => {
                            format!("source {source}, version {version}")
                        }
                        RecordedLockedArtifactVersion::Revision { resolved_sha } => {
                            format!("source {source}, resolved revision {resolved_sha}")
                        }
                        RecordedLockedArtifactVersion::RegistryRevision { revision, version } => {
                            format!(
                                "source {source}, registry revision {revision}, version {version}"
                            )
                        }
                    },
                };
                format!("wasm sha256 {sha256} ({suffix})")
            }
        }
    }
}

pub(crate) fn recorded_provider_artifacts(ctx: &WiringContext) -> PlanProviderArtifacts {
    ctx.provider_artifacts()
        .iter()
        .map(|(provider, artifact)| (provider.clone(), RecordedProviderArtifact::from(artifact)))
        .collect()
}

#[cfg(test)]
mod recorded_provider_artifact_tests {
    use super::{RecordedArtifactOrigin, RecordedProviderArtifact};

    #[test]
    fn wasm_summary_includes_the_full_sha256() {
        let sha256 = "a".repeat(64);
        let artifact = RecordedProviderArtifact::Wasm {
            sha256: sha256.clone(),
            origin: RecordedArtifactOrigin::File,
        };

        assert_eq!(artifact.summary(), format!("wasm sha256 {sha256} (file)"));
    }
}

#[cfg(test)]
mod provider_scope_evidence_tests {
    use super::*;
    use carina_core::provider::{ProviderInstanceKey, ProviderRouter, ReferenceScope};

    fn provider_config(binding: &str) -> carina_core::parser::ExpandedProviderConfig {
        ProviderConfig {
            name: "test".to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: Some(binding.to_string()),
        }
    }

    fn available(region: &str) -> ReferenceScope {
        ReferenceScope::available("aws", region, "123456789012").expect("fixture scope is valid")
    }

    fn router(scopes: [(&str, ReferenceScope); 2]) -> ProviderRouter {
        let mut router = ProviderRouter::new();
        for (binding, scope) in scopes {
            router.add_provider_instance(
                ProviderInstanceKey::new("test", Some(binding.to_string())),
                crate::provider_text_fixtures::initialized_with_scope(
                    Box::new(
                        carina_provider_mock::ConfiguredBuiltinMock::new(
                            carina_provider_mock::MockBehavior::default(),
                            carina_provider_mock::MockScope::memory(),
                        )
                        .create_provider(),
                    ),
                    scope,
                ),
            );
        }
        router
    }

    fn empty_contents(provider_configs: SavedProviderConfigs) -> PlanFileContents {
        PlanFileContents {
            version: PlanFile::CURRENT_VERSION,
            carina_version: "test".to_string(),
            timestamp: "2026-10-30T00:00:00Z".to_string(),
            source_path: carina_core::paths::PersistedPath::new("test.crn").unwrap(),
            source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
            state_lineage: None,
            state_serial: None,
            provider_configs,
            backend_config: SavedBackendConfig::default(),
            plan: SnapshotPlan::default(),
            sorted_resources: Vec::new(),
            sorted_value_destroy_dependencies: Vec::new(),
            sorted_explicit_destroy_dependencies: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: Vec::new(),
            data_source_origins: Vec::new(),
            data_source_values: Vec::new(),
            current_states: Vec::new(),
            upstream_snapshot: Default::default(),
            upstream_sources: Vec::new(),
            wait_bindings: Vec::new(),
        }
    }

    #[test]
    fn current_saved_plan_round_trips_provider_scopes_and_integer_arithmetic() {
        let mut default_config = provider_config("unused");
        default_config.binding = None;
        default_config.source = Some("file:///test-provider.wasm".parse().unwrap());
        let configs = vec![
            default_config,
            provider_config("east"),
            provider_config("west"),
        ];
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers = configs.clone();
        let resolved = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .expect("provider configs resolve");
        let wiring = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            (),
            vec![Box::new(
                crate::provider_upstream_test_support::ProviderConfigCaptureFactory {
                    received_role_arn: std::sync::Arc::new(std::sync::Mutex::new(None)),
                },
            )],
            &configs,
        );
        let mut provider = router([
            ("east", available("ap-northeast-1")),
            ("west", available("us-west-2")),
        ]);
        provider.add_provider_instance(
            ProviderInstanceKey::new("test", None),
            crate::provider_text_fixtures::initialized_with_scope(
                Box::new(
                    carina_provider_mock::ConfiguredBuiltinMock::new(
                        carina_provider_mock::MockBehavior::default(),
                        carina_provider_mock::MockScope::memory(),
                    )
                    .create_provider(),
                ),
                available("ap-northeast-1"),
            ),
        );

        let mut contents = empty_contents(SavedProviderConfigs::from(&resolved));
        let arithmetic = carina_core::integer_arithmetic::evaluate_integer_values(
            root_resource_ref("source", "seconds"),
            carina_core::integer_arithmetic::IntegerOp::Divide,
            Value::Concrete(ConcreteValue::Int(60)),
            carina_core::integer_arithmetic::IntegerOperatorSpan::synthetic(),
        )
        .expect("typed deferred arithmetic is valid");
        let Value::Deferred(DeferredValue::IntegerArithmetic(expression)) = arithmetic else {
            panic!("resource arithmetic must remain deferred");
        };
        let runtime_unknown = expression
            .evaluate_with_operands(
                Value::Deferred(DeferredValue::Unknown(
                    carina_core::resource::ApplyTimeUnknown::PendingReRead(
                        carina_core::resource::PendingReRead::not_found(),
                    ),
                )),
                Value::Concrete(ConcreteValue::Int(60)),
            )
            .expect("the validated Int slot admits a pending managed-resource reread");
        let snapshot_expression =
            Value::Deferred(DeferredValue::IntegerArithmetic(expression.clone())).to_snapshot();
        let Value::Deferred(DeferredValue::IntegerArithmetic(snapshot_expression)) =
            snapshot_expression
        else {
            panic!("snapshot preserves the deferred arithmetic slot");
        };
        let runtime_redacted = Value::Deferred(DeferredValue::IntegerArithmetic(
            snapshot_expression
                .rebuild(
                    SnapshotValue::redacted(
                        carina_core::resource::RedactedSecretHash::from_encoded_digest(&format!(
                            "argon2-legacy:73616c74:{}",
                            "ab".repeat(32)
                        ))
                        .expect("fixture digest is valid"),
                    ),
                    Value::Concrete(ConcreteValue::Int(60)),
                )
                .expect("a snapshot slot retains historical secret evidence"),
        ));
        contents.upstream_snapshot.insert(
            "upstream".to_string(),
            std::collections::BTreeMap::from([
                ("minutes".to_string(), runtime_unknown.to_snapshot()),
                ("secret_minutes".to_string(), runtime_redacted),
            ]),
        );
        let plan = contents
            .record_for_test_with_provider(&wiring, &provider, Vec::new())
            .expect("provider scopes form valid evidence");
        let json = serde_json::to_value(&plan).expect("saved plan serializes");
        assert_eq!(
            json["version"],
            serde_json::json!(PlanFile::CURRENT_VERSION)
        );
        let scopes = json["provider_scopes"].as_array().unwrap();
        assert_eq!(scopes.len(), 3);
        assert_eq!(
            scopes[0]["instance"]["provider_instance"],
            serde_json::Value::Null
        );
        assert_eq!(
            scopes[1]["instance"]["provider_instance"],
            serde_json::json!("east")
        );
        assert_eq!(
            scopes[2]["instance"]["provider_instance"],
            serde_json::json!("west")
        );

        let decoded: PlanFile = serde_json::from_value(json).expect("saved plan round-trips");
        assert_eq!(decoded.provider_scopes(), &provider.provider_scopes());
        assert_eq!(
            carina_core::value::format_value(&decoded.upstream_snapshot["upstream"]["minutes"]),
            "(unknown until next refresh: resource was not found during read after apply) / 60",
        );
        assert!(matches!(
            &decoded.upstream_snapshot["upstream"]["secret_minutes"],
            Value::Deferred(DeferredValue::IntegerArithmetic(_))
        ));
    }

    #[test]
    fn named_instance_scope_mismatch_identifies_the_changed_region() {
        let recorded = RecordedProviderScopes::from_router(&router([
            ("east", available("ap-northeast-1")),
            ("west", available("us-west-2")),
        ]));
        let initialized = router([
            ("east", available("ap-northeast-1")),
            ("west", available("eu-west-1")),
        ]);

        let mismatch = recorded
            .verify(&initialized)
            .expect_err("one named instance changed scope");
        assert_eq!(mismatch.instance.provider(), "test");
        assert_eq!(mismatch.instance.provider_instance(), Some("west"));
        assert_eq!(mismatch.recorded, available("us-west-2"));
        assert_eq!(mismatch.initialized, Some(available("eu-west-1")));
    }

    #[test]
    fn apply_scope_verification_ignores_initialized_instances_unused_by_the_plan() {
        let recorded = RecordedProviderScopes(BTreeMap::new());
        let initialized = router([
            ("east", available("ap-northeast-1")),
            ("west", available("us-west-2")),
        ]);

        recorded
            .verify(&initialized)
            .expect("unrecorded provider instances are unrelated to the saved plan");
    }
}

/// Contents of a saved plan before provider evidence has been recorded.
///
/// This type is intentionally not a saved-plan wire type. Constructing these
/// public fields does not produce a writable [`PlanFile`]; callers must consume
/// the contents through [`PlanFileContents::record`] with the validated-config
/// owner so the referenced schemas and loaded provider artifacts are captured
/// from the exact context that planned those resources.
///
/// ```compile_fail,E0451
/// use carina_cli::commands::plan::PlanFile;
///
/// fn rebuild(plan: PlanFile) -> PlanFile {
///     PlanFile { ..plan }
/// }
/// ```
///
/// ```compile_fail,E0277
/// use carina_cli::commands::plan::PlanFileContents;
///
/// fn serialize_unrecorded(contents: &PlanFileContents) {
///     let _ = serde_json::to_string(contents);
/// }
/// ```
///
/// Raw contents cannot record a production plan without input admission.
///
/// ```compile_fail,E0599
/// use carina_cli::commands::plan::PlanFileContents;
/// fn record_raw(contents: PlanFileContents) { let _ = contents.record(); }
/// ```
#[derive(Debug, Clone)]
pub struct PlanFileContents<S = ModuleSource, P = SnapshotPlan<S>, V: PlanValueKind = SnapshotLeaf>
{
    /// Plan file format version.
    ///
    /// `PlanFileHeader` in `commands/apply/mod.rs` relies on this field and
    /// `timestamp` to recognize saved plans before decoding format-specific
    /// fields. Their serialized names must remain stable across plan formats;
    /// the version must also remain a `u32` (guarded by a test).
    /// Current plans retain resolved dependencies, typed secrets and lifecycle
    /// values, source identity, and provider/schema evidence. Every other
    /// version is rejected before payload decoding and must be regenerated.
    pub version: u32,
    /// Carina version that created this plan
    pub carina_version: String,
    /// ISO 8601 timestamp.
    ///
    /// Its presence is the plan-only discriminator used by `PlanFileHeader`;
    /// keep its serialized name stable across plan formats.
    pub timestamp: String,
    /// Absolute source locator retaining the user's symlink spelling.
    /// Used for apply-time filesystem access and recovery guidance, never as
    /// a file-identity key.
    ///
    /// `PlanFileHeader` decodes this field on a best-effort basis to render
    /// replan guidance when the format has a string value for it.
    pub source_path: PersistedPath,
    /// Canonical source identity captured at plan time; apply rejects retargeting.
    pub source_identity: CanonicalPath,
    /// State lineage for drift detection
    pub state_lineage: Option<String>,
    /// State serial for drift detection
    pub state_serial: Option<u64>,
    /// Provider configurations
    pub provider_configs: SavedProviderConfigs<V>,
    /// Backend configuration
    pub backend_config: SavedBackendConfig,
    /// The plan (effects)
    pub plan: P,
    /// Dependency-resolved resources sorted by dependencies and keyed with
    /// their paired resolved IDs (for post-apply state saving).
    pub sorted_resources: Vec<Resource<S, V, carina_core::resource::AbsoluteBindingAddress, ()>>,
    /// Graph-projected managed-row value edges paired by index with
    /// `sorted_resources`. Saved-plan apply reattaches these opaque values
    /// before state writeback so waits and data sources never leak into state.
    pub sorted_value_destroy_dependencies: Vec<PersistedDestroyDependencies>,
    /// Graph-projected managed-row explicit edges paired by index with
    /// `sorted_resources`.
    pub sorted_explicit_destroy_dependencies: Vec<PersistedDestroyDependencies>,
    /// Apply-time value sources retaining ResourceRef expressions except for
    /// consumed prefix companions, stored in the same order as `sorted_resources`.
    ///
    /// The saved-plan apply path zips this snapshot with `sorted_resources`
    /// and keys by the sorted resource ID for graph membership and apply-time
    /// reference re-resolution. Dependency edges and attribute reads are already
    /// serialized on the plan effects from the uncarried authored snapshots.
    pub unresolved_resources:
        Vec<Resource<S, V, carina_core::resource::AbsoluteBindingAddress, ()>>,
    /// Virtual resources (module-call attribute containers) emitted
    /// by module expansion at plan time (carina#3248). Persisted so
    /// the saved-plan apply path builds the same `ResolvedBindings`
    /// view as the live-apply path: an attribute referencing
    /// `<module_instance>.<attr>` chains through the composition's
    /// attribute map to the managed sibling literal that backs it.
    ///
    /// Pre-carina#3248 saved plans (version `3`) did not persist
    /// compositions and apply-from-plan passed `&[]` into the executor —
    /// any composition-rooted ref would survive resolution as a
    /// `ResourceRef` and fail-fast at the executor's
    /// `assert_known_attribute` check, or produce a spurious diff if
    /// it reached the differ (carina#3246).
    ///
    /// Empty when the configuration declares no module calls /
    /// `attributes { ... }` blocks.
    /// Every entry carries a required normalized call-ID path; the field is
    /// mandatory so apply never falls back to resource or binding names.
    pub compositions: Vec<SavedComposition<V>>,
    /// Data sources (`let x = read aws.iam.user { ... }`) emitted by
    /// module expansion at plan time (carina#3248). Persisted so the
    /// saved-plan apply path can re-create the same unified
    /// `ResolvedBindings` view as the live-apply path: a managed
    /// attribute referencing `<read_binding>.<attr>` resolves through
    /// the data source's attribute map.
    ///
    /// Pre-carina#3248 saved plans did not persist data sources
    /// separately (the field was missing); a managed→data-source ref
    /// would have left a `ResourceRef` unresolved at apply time. The
    /// typed-split (#3181) moved data sources out of
    /// `sorted_resources`, so persisting them explicitly is the only
    /// way to keep the saved-plan apply path consistent with the
    /// live-apply path.
    ///
    /// Empty when the configuration declares no `read`-bound
    /// bindings.
    pub data_sources: Vec<
        carina_core::resource::DataSource<S, V, carina_core::resource::AbsoluteBindingAddress, ()>,
    >,
    /// Authored, pre-normalization counterparts of `data_sources`, paired by
    /// index and rewritten to the resolved IDs above. Apply uses these to
    /// derive which input attributes became known at runtime without
    /// rechecking canonicalized literals as authored values.
    pub data_source_origins: Vec<
        carina_core::resource::DataSource<S, V, carina_core::resource::AbsoluteBindingAddress, ()>,
    >,
    /// One plan-time phase-2 outcome for every entry in `data_sources`.
    ///
    /// Format 25 persists this total collection so saved-plan apply never
    /// reclassifies deferred reads from an incomplete dependency view.
    pub data_source_values: Vec<SavedDataSourceValue>,
    /// Managed current states (for binding construction and state saving).
    /// Data-source read state lives only in `data_source_values`.
    pub current_states: Vec<CurrentStateEntry>,
    /// `upstream_state` bindings as resolved at plan time (#2303).
    ///
    /// Persisted so `apply --plan` can verify the upstream values have
    /// not drifted between plan and apply. If any binding here disagrees
    /// with the freshly-loaded upstream view at apply time, the apply
    /// fails with a structured error rather than silently mixing
    /// plan-time and apply-time values during cascade re-resolution.
    ///
    /// Empty when the configuration declares no `upstream_state` blocks.
    pub upstream_snapshot: BTreeMap<String, BTreeMap<String, Value<V>>>,
    /// `upstream_state` block sources (binding name → directory) as
    /// declared in the original `.crn` config (#2303). Persisted so
    /// `apply --plan` can re-load each upstream and compare against
    /// `upstream_snapshot`.
    pub upstream_sources: Vec<UpstreamSource>,
    /// `wait` binding → target binding pairs as declared in the
    /// original `.crn` config (carina#3085). Persisted so `apply
    /// --plan`'s cascade re-resolution can rebuild the wait
    /// passthrough aliases (`<wait-binding>.<attr>` →
    /// `<target>.<attr>`) without the parser `WaitBinding` (which is
    /// not `Serialize` — same constraint that motivated
    /// [`UpstreamSource`]). Only the `(binding, target)` pair is
    /// persisted: the `until` predicate / timeout / `depends_on` are
    /// effect-layer concerns already encoded in the serialized `plan`'s
    /// `Effect::Wait`, not needed to rebuild the value-layer alias.
    /// Empty when the configuration declares no `wait` bindings.
    pub wait_bindings: Vec<PlanWaitBinding>,
}

pub(crate) type UnresolvedPlanFileContents =
    PlanFileContents<SavedModuleSource, UnresolvedSavedPlan>;
pub(crate) type SavedPlanResource = Resource<
    SavedModuleSource,
    carina_core::resource::NoPlaceholder,
    carina_core::resource::AbsoluteBindingAddress,
    (),
>;

impl<P, Q> From<PlanFileContents<ModuleSource, P>> for PlanFileContents<SavedModuleSource, Q>
where
    P: Into<Q>,
{
    fn from(contents: PlanFileContents<ModuleSource, P>) -> Self {
        let PlanFileContents {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config,
            plan,
            sorted_resources,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
        } = contents;
        Self {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config,
            plan: plan.into(),
            sorted_resources: sorted_resources
                .into_iter()
                .map(
                    Resource::<
                        SavedModuleSource,
                        SnapshotLeaf,
                        carina_core::resource::AbsoluteBindingAddress,
                        (),
                    >::from,
                )
                .collect(),
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources: unresolved_resources
                .into_iter()
                .map(Resource::from)
                .collect(),
            compositions,
            data_sources: data_sources
                .into_iter()
                .map(carina_core::resource::DataSource::from)
                .collect(),
            data_source_origins: data_source_origins
                .into_iter()
                .map(carina_core::resource::DataSource::from)
                .collect(),
            data_source_values,
            current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl From<PlanFileContents<SavedModuleSource>> for UnresolvedPlanFileContents {
    fn from(contents: PlanFileContents<SavedModuleSource>) -> Self {
        let wire_plan = contents.plan.clone().into();
        Self::with_wire_plan(contents, wire_plan)
    }
}

impl UnresolvedPlanFileContents {
    #[cfg(any(test, feature = "test-utils"))]
    fn with_wire_plan(
        contents: PlanFileContents<SavedModuleSource>,
        wire_plan: UnresolvedSavedPlan,
    ) -> Self {
        let PlanFileContents {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config,
            plan: _,
            sorted_resources,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
        } = contents;
        Self {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config,
            plan: wire_plan,
            sorted_resources,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
        }
    }
}

/// Provider evidence captured atomically from the wiring context used to plan.
///
/// The fields are private so production code cannot assemble stale, partial,
/// or empty sentinel evidence independently from the plan contents.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderEvidence {
    /// Canonical fingerprints of exactly the managed and data-source schemas
    /// this plan used. This field is mandatory since plan format 23.
    schema_fingerprints: PlanSchemaFingerprints,
    /// Exact provider-kind artifacts loaded while this plan was computed.
    /// This field is mandatory since plan format 26.
    provider_artifacts: PlanProviderArtifacts,
    /// Exact scope of every initialized provider instance used by planning.
    provider_scopes: RecordedProviderScopes,
}

/// Saved plan file for `plan --out` / `apply <plan-file>`.
///
/// This is a typestate boundary: an in-memory `PlanFile` always contains
/// provider evidence recorded from the planning [`WiringContext`], or evidence
/// that passed the same validation while decoding. Decode requires the schema
/// inventory to match every referenced type exactly and the provider-artifact
/// keys to match the providers implied by the saved provider configurations.
///
/// Format 37 requires relative diagnostic files (or null) and line numbers
/// on every deferred-for template.
///
/// Format 36 adds typed deferred-for templates, stage-specific placeholder
/// types, and template attributes stored only on `template_resource`.
///
/// Format 35 stores the tri-state `prevent_destroy` directive so an explicit
/// `false` remains distinct from an unspecified value, and records the exact
/// state-only directive change set approved at plan time.
///
/// Format 34 adds typed deferred integer arithmetic expressions.
///
/// Format 33 adds typed keyed-list release effects.
///
/// Format 32 records provider-instance reference-scope evidence and the
/// create-outcome-unknown marker for provider protocol v13.
///
/// Format 31 persists authored `ignore_changes` paths for schema-time
/// re-resolution. Format 30 was never emitted; provider protocol v13 uses
/// format 32. Format 29 persists anonymous-loop provenance, typed deferred-loop
/// targets, and Move origins. Provider evidence is validated both when
/// recording and when decoding a saved plan.
///
/// A recorded plan cannot reload state under the apply lock. Compile the
/// probe in the library's module context so crate visibility cannot mask the
/// distinction between recorded and decoded plans.
///
/// ```compile_fail,E0599
/// # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"));
/// # fn main() {}
/// fn recorded_cannot_reload(plan: commands::plan::PlanFile) {
///     let _ = plan.reload_in_flight_from_locked_state(None);
/// }
/// ```
#[derive(Debug, Clone)]
pub struct PlanFile {
    contents: UnresolvedPlanFileContents,
    evidence: ProviderEvidence,
    persisted_directive_changes: Vec<PersistedDirectiveChange>,
    wire_order: Option<carina_core::json_field_order::JsonFieldOrder>,
}

/// A saved document whose complete provider configuration decoded before the
/// apply lock was acquired. Recording alone cannot construct this type.
#[derive(Debug, Clone)]
pub(crate) struct DecodedPlanFile {
    plan_file: PlanFile,
    provider_configuration: carina_core::provider_text::SavedProviderConfiguration,
}

impl Deref for DecodedPlanFile {
    type Target = PlanFile;

    fn deref(&self) -> &Self::Target {
        &self.plan_file
    }
}

impl Serialize for DecodedPlanFile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.plan_file.serialize(serializer)
    }
}

impl Serialize for PlanFile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = PlanFileWire::from(self.clone());
        match &self.wire_order {
            Some(order) => order.serialize(&wire, serializer),
            None => wire.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for PlanFile {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let document = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
        Self::decode_json(document.get().as_bytes())
            .map(|decoded| decoded.plan_file)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PlanFileDecodeError {
    #[error(transparent)]
    Json(#[from] PlanFileJsonError),
    #[error(transparent)]
    ProviderEvidence(Box<ProviderEvidenceError>),
}

impl PlanFile {
    /// Finish structural decoding, including the end of input, before checking
    /// semantic evidence. Keep semantic failures out of the serde error channel.
    pub(crate) fn decode_json(bytes: &[u8]) -> Result<DecodedPlanFile, PlanFileDecodeError> {
        let mut deserializer = serde_json::Deserializer::from_slice(bytes);
        let wire: PlanFileWire = serde_path_to_error::deserialize(&mut deserializer)
            .map_err(PlanFileJsonError::from_path_error)?;
        deserializer.end().map_err(PlanFileJsonError::at_root)?;
        let mut inputs = serde_json::Deserializer::from_slice(bytes);
        let provider_configuration = serde_path_to_error::deserialize(&mut inputs)
            .map_err(PlanFileJsonError::from_path_error)?;
        let mut plan = Self::try_from(wire)
            .map_err(|error| PlanFileDecodeError::ProviderEvidence(Box::new(error)))?;
        plan.wire_order = Some(
            carina_core::json_field_order::JsonFieldOrder::from_json_slice(bytes)
                .map_err(PlanFileJsonError::at_root)?,
        );
        Ok(DecodedPlanFile {
            plan_file: plan,
            provider_configuration,
        })
    }
}

/// Private current-format wire representation.
///
/// Requires directive changes, provider evidence, and the source locator and
/// identity captured at plan time. Dependent sets are non-empty and ordered
/// by system-assigned resource/deferred effect identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlanFileWire {
    version: u32,
    carina_version: String,
    timestamp: String,
    source_path: PersistedPath,
    source_identity: CanonicalPath,
    state_lineage: Option<String>,
    state_serial: Option<u64>,
    provider_configs: SavedProviderConfigs,
    backend_config: Option<BackendConfig>,
    plan: UnresolvedSavedPlan,
    sorted_resources: Vec<
        Resource<
            SavedModuleSource,
            SnapshotLeaf,
            carina_core::resource::AbsoluteBindingAddress,
            (),
        >,
    >,
    #[serde(deserialize_with = "deserialize_persisted_destroy_dependency_vec")]
    sorted_value_destroy_dependencies: Vec<PersistedDestroyDependencies>,
    #[serde(deserialize_with = "deserialize_persisted_destroy_dependency_vec")]
    sorted_explicit_destroy_dependencies: Vec<PersistedDestroyDependencies>,
    unresolved_resources:
        Vec<Resource<SavedModuleSource, SnapshotLeaf, AbsoluteBindingAddress, ()>>,
    compositions: Vec<SavedComposition>,
    #[serde(default)]
    data_sources: Vec<
        carina_core::resource::DataSource<
            SavedModuleSource,
            SnapshotLeaf,
            AbsoluteBindingAddress,
            (),
        >,
    >,
    #[serde(default)]
    data_source_origins: Vec<
        carina_core::resource::DataSource<
            SavedModuleSource,
            SnapshotLeaf,
            AbsoluteBindingAddress,
            (),
        >,
    >,
    data_source_values: Vec<SavedDataSourceValue>,
    current_states: Vec<CurrentStateEntry>,
    upstream_snapshot: BTreeMap<String, BTreeMap<String, SnapshotValue>>,
    upstream_sources: Vec<UpstreamSource>,
    #[serde(default)]
    wait_bindings: Vec<PlanWaitBinding>,
    persisted_directive_changes: Vec<PersistedDirectiveChange>,
    schema_fingerprints: PlanSchemaFingerprints,
    provider_artifacts: PlanProviderArtifacts,
    provider_scopes: Vec<RecordedProviderScope>,
}

/// A saved plan's provider evidence is incomplete or inconsistent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvidenceError {
    EmptySchemaInventory {
        provider: String,
    },
    DuplicateSchemaFingerprint {
        provider: String,
        kind: SchemaKind,
        resource_type: String,
    },
    MissingSchemaFingerprint {
        provider: String,
        kind: SchemaKind,
        resource_type: String,
    },
    UnexpectedSchemaFingerprint {
        provider: String,
        kind: SchemaKind,
        resource_type: String,
    },
    MissingProviderArtifact {
        provider: String,
    },
    UnexpectedProviderArtifact {
        provider: String,
    },
    UnexpectedProviderArtifactKind {
        provider: String,
        expected: ProviderArtifactKind,
        recorded: ProviderArtifactKind,
    },
    UnexpectedProviderArtifactOrigin {
        provider: String,
        expected: ExpectedRecordedArtifactOrigin,
        recorded: RecordedArtifactOrigin,
    },
    DuplicateProviderScope {
        instance: ProviderInstanceKey,
    },
    ProviderScopeMismatch {
        instance: ProviderInstanceKey,
        recorded: Option<()>,
        initialized: Option<()>,
    },
}

impl std::fmt::Display for ProviderEvidenceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid saved-plan provider evidence: ")?;
        match self {
            Self::EmptySchemaInventory { provider } => write!(
                formatter,
                "schema_fingerprints provider `{provider}` has an empty schemas list"
            ),
            Self::DuplicateSchemaFingerprint {
                provider,
                kind,
                resource_type,
            } => write!(
                formatter,
                "duplicate schema fingerprint for provider `{provider}`, {} type `{resource_type}`",
                schema_kind_label(*kind)
            ),
            Self::MissingSchemaFingerprint {
                provider,
                kind,
                resource_type,
            } => write!(
                formatter,
                "schema_fingerprints is missing provider `{provider}`, {} type `{resource_type}`",
                schema_kind_label(*kind)
            ),
            Self::UnexpectedSchemaFingerprint {
                provider,
                kind,
                resource_type,
            } => write!(
                formatter,
                "schema_fingerprints contains unreferenced provider `{provider}`, {} type `{resource_type}`",
                schema_kind_label(*kind)
            ),
            Self::MissingProviderArtifact { provider } => write!(
                formatter,
                "provider_artifacts is missing expected provider `{provider}`"
            ),
            Self::UnexpectedProviderArtifact { provider } => write!(
                formatter,
                "provider_artifacts contains unexpected provider `{provider}`"
            ),
            Self::UnexpectedProviderArtifactKind {
                provider,
                expected,
                recorded,
            } => write!(
                formatter,
                "provider_artifacts records provider `{provider}` as {recorded}, expected {expected}"
            ),
            Self::UnexpectedProviderArtifactOrigin {
                provider,
                expected,
                recorded,
            } => write!(
                formatter,
                "provider_artifacts records provider `{provider}` with origin {recorded}, expected {expected}"
            ),
            Self::DuplicateProviderScope { instance } => write!(
                formatter,
                "provider_scopes contains duplicate instance `{}`",
                display_provider_instance(instance)
            ),
            Self::ProviderScopeMismatch {
                instance,
                recorded,
                initialized,
            } => write!(
                formatter,
                "provider_scopes differs for instance `{}`: recorded {}, initialized {}",
                display_provider_instance(instance),
                display_scope_presence(*recorded),
                display_scope_presence(*initialized)
            ),
        }
    }
}

fn display_scope_presence(scope: Option<()>) -> &'static str {
    match scope {
        Some(()) => "present",
        None => "missing",
    }
}

fn display_provider_instance(instance: &ProviderInstanceKey) -> String {
    match instance.provider_instance() {
        Some(binding) => format!("{}.{binding}", instance.provider()),
        None => format!("{} (default)", instance.provider()),
    }
}

impl std::error::Error for ProviderEvidenceError {}

/// Provider artifact kinds determined by the saved provider configuration.
///
/// Factory-backed providers use the same source-presence rule as
/// [`provider_factory_source`]. Source-less named instances therefore do
/// not add an artifact. The built-in mock occupies the same `mock` key as a
/// plugin factory and is also selected for the providerless fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpectedProviderArtifact {
    BuiltIn,
    Wasm {
        origin: ExpectedRecordedArtifactOrigin,
    },
}

fn expected_provider_artifacts(
    provider_configs: &SavedProviderConfigs,
) -> BTreeMap<String, ExpectedProviderArtifact> {
    let configs = provider_configs
        .as_provider_configs()
        .iter()
        .map(carina_core::parser::ProviderConfig::loading_projection)
        .collect::<Vec<_>>();
    let mut expected = configs
        .iter()
        .filter_map(|config| {
            provider_factory_source(config).map(|source| {
                (
                    config.name().to_owned(),
                    ExpectedProviderArtifact::Wasm {
                        origin: ExpectedRecordedArtifactOrigin::from_source(source),
                    },
                )
            })
        })
        .collect::<BTreeMap<_, _>>();
    let uses_builtin_mock =
        carina_provider_mock::uses_builtin_provider(&configs, |provider_name| {
            matches!(
                expected.get(provider_name),
                Some(ExpectedProviderArtifact::Wasm { .. })
            )
        });
    if uses_builtin_mock {
        expected.insert(
            carina_provider_mock::BUILTIN_PROVIDER_NAME.to_string(),
            ExpectedProviderArtifact::BuiltIn,
        );
    }
    expected
}

impl ProviderEvidence {
    fn capture(
        references: &PlanSchemaReferences,
        provider_configs: &SavedProviderConfigs,
        ctx: &WiringContext,
        provider: &ProviderRouter,
        expected_instances: &BTreeSet<ProviderInstanceKey>,
    ) -> Result<Self, ProviderEvidenceError> {
        Self::new(
            PlanSchemaFingerprints::capture(references, ctx.schemas()),
            recorded_provider_artifacts(ctx),
            RecordedProviderScopes::from_router_for_instances(provider, expected_instances),
            references,
            provider_configs,
            expected_instances,
        )
    }

    fn new(
        schema_fingerprints: PlanSchemaFingerprints,
        provider_artifacts: PlanProviderArtifacts,
        provider_scopes: RecordedProviderScopes,
        references: &PlanSchemaReferences,
        provider_configs: &SavedProviderConfigs,
        expected_instances: &BTreeSet<ProviderInstanceKey>,
    ) -> Result<Self, ProviderEvidenceError> {
        let evidence = Self {
            schema_fingerprints,
            provider_artifacts,
            provider_scopes,
        };
        evidence.validate(references, provider_configs, expected_instances)?;
        Ok(evidence)
    }

    fn validate(
        &self,
        references: &PlanSchemaReferences,
        provider_configs: &SavedProviderConfigs,
        expected_instances: &BTreeSet<ProviderInstanceKey>,
    ) -> Result<(), ProviderEvidenceError> {
        let mut recorded = BTreeSet::new();
        for (provider, fingerprint) in &self.schema_fingerprints.providers {
            if fingerprint.schemas.is_empty() {
                return Err(ProviderEvidenceError::EmptySchemaInventory {
                    provider: provider.clone(),
                });
            }
            for schema in &fingerprint.schemas {
                let reference = PlanSchemaReference {
                    provider: provider.clone(),
                    kind: schema.kind,
                    resource_type: schema.resource_type.clone(),
                };
                if !recorded.insert(reference) {
                    return Err(ProviderEvidenceError::DuplicateSchemaFingerprint {
                        provider: provider.clone(),
                        kind: schema.kind,
                        resource_type: schema.resource_type.clone(),
                    });
                }
            }
        }

        if let Some(missing) = references.0.difference(&recorded).next() {
            return Err(ProviderEvidenceError::MissingSchemaFingerprint {
                provider: missing.provider.clone(),
                kind: missing.kind,
                resource_type: missing.resource_type.clone(),
            });
        }
        if let Some(extra) = recorded.difference(&references.0).next() {
            return Err(ProviderEvidenceError::UnexpectedSchemaFingerprint {
                provider: extra.provider.clone(),
                kind: extra.kind,
                resource_type: extra.resource_type.clone(),
            });
        }

        let expected_artifacts = expected_provider_artifacts(provider_configs);
        let recorded_artifacts = self
            .provider_artifacts
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        let expected_names = expected_artifacts.keys().cloned().collect::<BTreeSet<_>>();
        if let Some(provider) = expected_names.difference(&recorded_artifacts).next() {
            return Err(ProviderEvidenceError::MissingProviderArtifact {
                provider: provider.clone(),
            });
        }
        if let Some(provider) = recorded_artifacts.difference(&expected_names).next() {
            return Err(ProviderEvidenceError::UnexpectedProviderArtifact {
                provider: provider.clone(),
            });
        }
        for (provider, expected) in expected_artifacts {
            let recorded = &self.provider_artifacts[&provider];
            match (expected, recorded) {
                (ExpectedProviderArtifact::BuiltIn, RecordedProviderArtifact::BuiltIn) => {}
                (ExpectedProviderArtifact::BuiltIn, RecordedProviderArtifact::Wasm { .. }) => {
                    return Err(ProviderEvidenceError::UnexpectedProviderArtifactKind {
                        provider,
                        expected: ProviderArtifactKind::BuiltIn,
                        recorded: ProviderArtifactKind::Wasm,
                    });
                }
                (
                    ExpectedProviderArtifact::Wasm { origin: _origin },
                    RecordedProviderArtifact::BuiltIn,
                ) => {
                    return Err(ProviderEvidenceError::UnexpectedProviderArtifactKind {
                        provider,
                        expected: ProviderArtifactKind::Wasm,
                        recorded: ProviderArtifactKind::BuiltIn,
                    });
                }
                (
                    ExpectedProviderArtifact::Wasm {
                        origin: expected_origin,
                    },
                    RecordedProviderArtifact::Wasm {
                        sha256: _sha256,
                        origin: recorded_origin,
                    },
                ) => {
                    if !expected_origin.matches(recorded_origin) {
                        return Err(ProviderEvidenceError::UnexpectedProviderArtifactOrigin {
                            provider,
                            expected: expected_origin,
                            recorded: recorded_origin.clone(),
                        });
                    }
                }
            }
        }
        let instances = expected_instances
            .iter()
            .chain(self.provider_scopes.0.keys())
            .cloned()
            .collect::<BTreeSet<_>>();
        for instance in instances {
            let recorded = self.provider_scopes.0.contains_key(&instance).then_some(());
            let initialized = expected_instances.contains(&instance).then_some(());
            if recorded != initialized {
                return Err(ProviderEvidenceError::ProviderScopeMismatch {
                    instance,
                    recorded,
                    initialized,
                });
            }
        }
        Ok(())
    }
}

impl From<PlanFile> for PlanFileWire {
    fn from(plan_file: PlanFile) -> Self {
        let PlanFile {
            contents,
            evidence,
            persisted_directive_changes,
            wire_order: _,
        } = plan_file;
        let PlanFileContents {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config,
            plan,
            sorted_resources,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
        } = contents;
        let ProviderEvidence {
            schema_fingerprints,
            provider_artifacts,
            provider_scopes,
        } = evidence;
        Self {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config: backend_config.into_wire(),
            plan,
            sorted_resources,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
            persisted_directive_changes,
            schema_fingerprints,
            provider_artifacts,
            provider_scopes: provider_scopes.into_wire(),
        }
    }
}

impl TryFrom<PlanFileWire> for PlanFile {
    type Error = ProviderEvidenceError;

    fn try_from(wire: PlanFileWire) -> Result<Self, Self::Error> {
        let PlanFileWire {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config,
            plan,
            sorted_resources,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
            persisted_directive_changes,
            schema_fingerprints,
            provider_artifacts,
            provider_scopes,
        } = wire;
        let contents = PlanFileContents {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config: backend_config.into(),
            plan,
            sorted_resources,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
        };
        let references = contents.referenced_schema_types();
        let available_providers = provider_artifacts.keys().cloned().collect();
        let expected_instances = contents.expected_provider_instances(&available_providers);
        let evidence = ProviderEvidence::new(
            schema_fingerprints,
            provider_artifacts,
            RecordedProviderScopes::try_from_wire(provider_scopes)?,
            &references,
            &contents.provider_configs,
            &expected_instances,
        )?;
        Ok(Self {
            contents,
            evidence,
            persisted_directive_changes,
            wire_order: None,
        })
    }
}

impl Deref for PlanFile {
    type Target = UnresolvedPlanFileContents;

    fn deref(&self) -> &Self::Target {
        &self.contents
    }
}

/// An immutable saved-plan snapshot constructed only from input admission.
/// Raw `PlanFileContents` remains a transport/fixture type and cannot record a
/// production plan. No mutable or deserialization seam exposes this owner.
struct CheckedPlanFileContents {
    contents: UnresolvedPlanFileContents,
}

impl CheckedPlanFileContents {
    fn record<E>(
        self,
        validated: &ValidatedConfig<crate::wiring::ExpandedPlanContext<E>>,
        persisted_directive_changes: Vec<PersistedDirectiveChange>,
    ) -> Result<PlanFile, ProviderEvidenceError> {
        self.contents.record_checked_with_context(
            validated.context(),
            &validated.resources().provider,
            persisted_directive_changes,
        )
    }
}

impl PlanFileContents {
    /// Record hand-built plan contents in unit and integration fixtures.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn record_for_test<R>(
        self,
        validated: &ValidatedConfig<R>,
        persisted_directive_changes: Vec<PersistedDirectiveChange>,
    ) -> Result<PlanFile, ProviderEvidenceError> {
        let available_providers = validated
            .context()
            .provider_artifacts()
            .keys()
            .cloned()
            .collect();
        let provider =
            test_provider_router(&self.expected_provider_instances(&available_providers));
        self.record_with_context(validated.context(), &provider, persisted_directive_changes)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn record_for_test_with_provider<R>(
        self,
        validated: &ValidatedConfig<R>,
        provider: &ProviderRouter,
        persisted_directive_changes: Vec<PersistedDirectiveChange>,
    ) -> Result<PlanFile, ProviderEvidenceError> {
        self.record_with_context(validated.context(), provider, persisted_directive_changes)
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn record_with_context(
        self,
        ctx: &WiringContext,
        provider: &ProviderRouter,
        persisted_directive_changes: Vec<PersistedDirectiveChange>,
    ) -> Result<PlanFile, ProviderEvidenceError> {
        let saved: PlanFileContents<SavedModuleSource> = self.into();
        UnresolvedPlanFileContents::from(saved).record_checked_with_context(
            ctx,
            provider,
            persisted_directive_changes,
        )
    }
}

impl UnresolvedPlanFileContents {
    fn record_checked_with_context(
        self,
        ctx: &WiringContext,
        provider: &ProviderRouter,
        persisted_directive_changes: Vec<PersistedDirectiveChange>,
    ) -> Result<PlanFile, ProviderEvidenceError> {
        let references = self.referenced_schema_types();
        let available_providers = ctx.provider_artifacts().keys().cloned().collect();
        let expected_instances = self.expected_provider_instances(&available_providers);
        let evidence = ProviderEvidence::capture(
            &references,
            &self.provider_configs,
            ctx,
            provider,
            &expected_instances,
        )?;
        Ok(PlanFile {
            contents: self,
            evidence,
            persisted_directive_changes,
            wire_order: None,
        })
    }
}

#[cfg(test)]
impl UnresolvedPlanFileContents {
    fn record_for_test<R>(
        self,
        validated: &ValidatedConfig<R>,
        persisted_directive_changes: Vec<PersistedDirectiveChange>,
    ) -> Result<PlanFile, ProviderEvidenceError> {
        let references = self.referenced_schema_types();
        let available_providers = validated
            .context()
            .provider_artifacts()
            .keys()
            .cloned()
            .collect();
        let expected_instances = self.expected_provider_instances(&available_providers);
        let provider = test_provider_router(&expected_instances);
        let evidence = ProviderEvidence::capture(
            &references,
            &self.provider_configs,
            validated.context(),
            &provider,
            &expected_instances,
        )?;
        Ok(PlanFile {
            contents: self,
            evidence,
            persisted_directive_changes,
            wire_order: None,
        })
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl<S, V: PlanValueKind> PlanFileContents<S, Plan<S, V>, V> {
    fn expected_provider_instances(
        &self,
        available_providers: &BTreeSet<String>,
    ) -> BTreeSet<ProviderInstanceKey> {
        fn insert(instances: &mut BTreeSet<ProviderInstanceKey>, id: &ResourceId) {
            instances.insert(ProviderInstanceKey::from(id));
        }

        let mut instances = self
            .provider_configs
            .as_provider_configs()
            .iter()
            .map(|config| ProviderInstanceKey::from(&config.loading_projection()))
            .collect::<BTreeSet<_>>();
        for effect in self.plan.effects() {
            for id in effect
                .deferred_child_ops()
                .iter()
                .flat_map(|operation| operation.resource_ids())
            {
                insert(&mut instances, id);
            }
            match effect {
                Effect::Read { resource } => insert(&mut instances, &resource.id),
                Effect::Create(resource) => insert(&mut instances, &resource.id),
                Effect::ResumeCreate { resource, .. } => {
                    insert(&mut instances, &resource.id);
                }
                Effect::Update { from, to, .. } => {
                    insert(&mut instances, &from.id);
                    insert(&mut instances, &to.id);
                }
                Effect::Delete { id, .. }
                | Effect::Import { id, .. }
                | Effect::Remove { id }
                | Effect::ReleaseListKeys { id, .. } => insert(&mut instances, id),
                Effect::DeferredCreate(payload) => {
                    insert(&mut instances, payload.id());
                    insert(&mut instances, payload.template.template_resource_id());
                }
                Effect::Move { from, to, .. } => {
                    insert(&mut instances, from);
                    insert(&mut instances, to);
                }
                Effect::Wait { target_id, .. } => {
                    insert(&mut instances, target_id.id().as_inner());
                }
                Effect::DeferredReplace(payload) => {
                    insert(&mut instances, payload.template.template_resource_id());
                    for delete in &payload.deletes {
                        insert(&mut instances, &delete.id);
                    }
                }
            }
        }
        for resource in self
            .sorted_resources
            .iter()
            .chain(&self.unresolved_resources)
        {
            insert(&mut instances, &resource.id);
        }
        for data_source in self.data_sources.iter().chain(&self.data_source_origins) {
            insert(&mut instances, &data_source.id);
        }
        for saved in &self.data_source_values {
            insert(&mut instances, &saved.id);
        }
        for current in &self.current_states {
            let CurrentStateEntry::Managed {
                id,
                current: _current,
            } = current;
            insert(&mut instances, id);
        }
        if instances.is_empty() {
            instances.insert(ProviderInstanceKey::new(
                carina_provider_mock::BUILTIN_PROVIDER_NAME,
                None,
            ));
        }
        instances.retain(|instance| available_providers.contains(instance.provider()));
        instances
    }
}

#[cfg(any(test, feature = "test-utils"))]
fn test_provider_router(instances: &BTreeSet<ProviderInstanceKey>) -> ProviderRouter {
    let mut provider = ProviderRouter::new();
    for instance in instances {
        provider.add_provider_instance(
            instance.clone(),
            crate::provider_text_fixtures::initialized_with_scope(
                Box::new(
                    carina_provider_mock::ConfiguredBuiltinMock::new(
                        carina_provider_mock::MockBehavior::default(),
                        carina_provider_mock::MockScope::memory(),
                    )
                    .create_provider(),
                ),
                carina_core::provider::ReferenceScope::Unavailable,
            ),
        );
    }
    provider
}

impl UnresolvedPlanFileContents {
    pub(crate) fn referenced_schema_types(&self) -> PlanSchemaReferences {
        fn insert(
            references: &mut BTreeSet<PlanSchemaReference>,
            id: &ResourceId,
            kind: SchemaKind,
        ) {
            references.insert(PlanSchemaReference {
                provider: id.provider.clone(),
                kind,
                resource_type: id.resource_type.clone(),
            });
        }

        let mut references = BTreeSet::new();
        for effect in self.plan.effects() {
            for id in effect
                .deferred_child_ops()
                .iter()
                .flat_map(|operation| operation.resource_ids())
            {
                insert(&mut references, id, SchemaKind::Resource);
            }
            match effect {
                UnresolvedSavedEffect::Read { resource } => {
                    insert(&mut references, &resource.id, SchemaKind::DataSource);
                }
                UnresolvedSavedEffect::Create(resource)
                | UnresolvedSavedEffect::ResumeCreate { resource, .. } => {
                    insert(&mut references, resource.id(), SchemaKind::Resource);
                }
                UnresolvedSavedEffect::Update { from, to, .. } => {
                    insert(&mut references, &from.id, SchemaKind::Resource);
                    insert(&mut references, to.id(), SchemaKind::Resource);
                }
                UnresolvedSavedEffect::Delete { id, .. }
                | UnresolvedSavedEffect::Import { id, .. }
                | UnresolvedSavedEffect::Remove { id }
                | UnresolvedSavedEffect::ReleaseListKeys { id, .. } => {
                    insert(&mut references, id, SchemaKind::Resource);
                }
                UnresolvedSavedEffect::DeferredCreate(payload) => {
                    insert(
                        &mut references,
                        payload.template.template_resource_id(),
                        SchemaKind::Resource,
                    );
                }
                UnresolvedSavedEffect::Move { from, to, .. } => {
                    insert(&mut references, from, SchemaKind::Resource);
                    insert(&mut references, to, SchemaKind::Resource);
                }
                UnresolvedSavedEffect::Wait { target_id, .. } => {
                    insert(
                        &mut references,
                        target_id.id().as_inner(),
                        SchemaKind::Resource,
                    );
                }
                UnresolvedSavedEffect::DeferredReplace(payload) => {
                    insert(
                        &mut references,
                        payload.template.template_resource_id(),
                        SchemaKind::Resource,
                    );
                    for delete in &payload.deletes {
                        insert(&mut references, &delete.id, SchemaKind::Resource);
                    }
                }
            }
        }

        for resource in &self.sorted_resources {
            insert(&mut references, &resource.id, SchemaKind::Resource);
        }
        for resource in &self.unresolved_resources {
            insert(&mut references, &resource.id, SchemaKind::Resource);
        }
        for data_source in self.data_sources.iter().chain(&self.data_source_origins) {
            insert(&mut references, &data_source.id, SchemaKind::DataSource);
        }
        for saved in &self.data_source_values {
            insert(&mut references, &saved.id, SchemaKind::DataSource);
        }
        for current in &self.current_states {
            let CurrentStateEntry::Managed { id, .. } = current;
            insert(&mut references, id, SchemaKind::Resource);
        }
        PlanSchemaReferences(references)
    }

    fn expected_provider_instances(
        &self,
        available_providers: &BTreeSet<String>,
    ) -> BTreeSet<ProviderInstanceKey> {
        fn insert(instances: &mut BTreeSet<ProviderInstanceKey>, id: &ResourceId) {
            instances.insert(ProviderInstanceKey::from(id));
        }

        let mut instances = self
            .provider_configs
            .as_provider_configs()
            .iter()
            .map(|config| ProviderInstanceKey::from(&config.loading_projection()))
            .collect::<BTreeSet<_>>();
        for effect in self.plan.effects() {
            for id in effect
                .deferred_child_ops()
                .iter()
                .flat_map(|operation| operation.resource_ids())
            {
                insert(&mut instances, id);
            }
            match effect {
                UnresolvedSavedEffect::Read { resource } => insert(&mut instances, &resource.id),
                UnresolvedSavedEffect::Create(resource)
                | UnresolvedSavedEffect::ResumeCreate { resource, .. } => {
                    insert(&mut instances, resource.id())
                }
                UnresolvedSavedEffect::Update { from, to, .. } => {
                    insert(&mut instances, &from.id);
                    insert(&mut instances, to.id());
                }
                UnresolvedSavedEffect::Delete { id, .. }
                | UnresolvedSavedEffect::Import { id, .. }
                | UnresolvedSavedEffect::Remove { id }
                | UnresolvedSavedEffect::ReleaseListKeys { id, .. } => insert(&mut instances, id),
                UnresolvedSavedEffect::DeferredCreate(payload) => {
                    insert(&mut instances, payload.id());
                    insert(&mut instances, payload.template.template_resource_id());
                }
                UnresolvedSavedEffect::Move { from, to, .. } => {
                    insert(&mut instances, from);
                    insert(&mut instances, to);
                }
                UnresolvedSavedEffect::Wait { target_id, .. } => {
                    insert(&mut instances, target_id.id().as_inner());
                }
                UnresolvedSavedEffect::DeferredReplace(payload) => {
                    insert(&mut instances, payload.template.template_resource_id());
                    for delete in &payload.deletes {
                        insert(&mut instances, &delete.id);
                    }
                }
            }
        }
        for resource in self
            .sorted_resources
            .iter()
            .chain(&self.unresolved_resources)
        {
            insert(&mut instances, &resource.id);
        }
        for data_source in self.data_sources.iter().chain(&self.data_source_origins) {
            insert(&mut instances, &data_source.id);
        }
        for saved in &self.data_source_values {
            insert(&mut instances, &saved.id);
        }
        for current in &self.current_states {
            let CurrentStateEntry::Managed { id, .. } = current;
            insert(&mut instances, id);
        }
        if instances.is_empty() {
            instances.insert(ProviderInstanceKey::new(
                carina_provider_mock::BUILTIN_PROVIDER_NAME,
                None,
            ));
        }
        instances.retain(|instance| available_providers.contains(instance.provider()));
        instances
    }
}

impl PlanFile {
    pub const CURRENT_VERSION: u32 = 54;

    #[cfg(test)]
    pub(crate) fn decode_for_test(self) -> DecodedPlanFile {
        Self::decode_json(&serde_json::to_vec(&self).expect("serialize saved plan fixture"))
            .expect("decode saved plan fixture before locked reload")
    }

    #[cfg(test)]
    pub(crate) fn into_contents(self) -> UnresolvedPlanFileContents {
        self.contents
    }

    pub fn schema_fingerprints(&self) -> &PlanSchemaFingerprints {
        &self.evidence.schema_fingerprints
    }

    pub fn provider_artifacts(&self) -> &PlanProviderArtifacts {
        &self.evidence.provider_artifacts
    }

    pub fn provider_scopes(&self) -> &PlanProviderScopes {
        &self.evidence.provider_scopes.0
    }
}

impl DecodedPlanFile {
    /// Reload state-owned create continuations after the saved-plan apply has
    /// acquired its state lock. The plan contains only an address and marker;
    /// any status change in either direction invalidates it unless the row is
    /// being removed without resuming its create.
    pub(crate) fn reload_in_flight_from_locked_state(
        self,
        state_file: Option<&StateFile>,
    ) -> Result<UnresolvedReloadedPlanFile, LockedStateReloadError> {
        let DecodedPlanFile {
            provider_configuration,
            plan_file:
                PlanFile {
                    mut contents,
                    evidence,
                    persisted_directive_changes,
                    wire_order: _,
                },
        } = self;
        let moved_origins = MovedOrigins::from_unresolved_plan(&contents.plan);
        let planned_removals: HashSet<_> = contents
            .plan
            .effects()
            .iter()
            .filter_map(|effect| match effect {
                UnresolvedSavedEffect::Remove { id } => Some(id.as_inner().clone()),
                _ => None,
            })
            .collect();
        let planned_in_flight_origins: HashSet<_> = contents
            .current_states
            .iter()
            .filter_map(|entry| match entry {
                CurrentStateEntry::Managed { id, current } if current.planned_in_flight() => {
                    Some(moved_origins.origin_for(id).clone())
                }
                CurrentStateEntry::Managed {
                    id: _id,
                    current: _,
                } => None,
            })
            .collect();
        let planned_unknown_origins: HashMap<_, _> = contents
            .current_states
            .iter()
            .filter_map(|entry| match entry {
                CurrentStateEntry::Managed { id, current } => current
                    .planned_outcome_unknown_started_at()
                    .map(|started_at| (moved_origins.origin_for(id).clone(), started_at.clone())),
            })
            .collect();

        if let Some(state_file) = state_file {
            for row in state_file.resources() {
                let locked_id = ResourceId::with_provider_identity(
                    row.provider.clone(),
                    row.resource_type.clone(),
                    row.identity.clone(),
                    row.directives.provider_instance.clone(),
                );
                // Removed rows have no saved refresh snapshot or continuation
                // marker. Their recorded state-only effect needs neither.
                if planned_removals.contains(&locked_id) {
                    continue;
                }
                let row_in_flight = match row.current() {
                    carina_state::CurrentInstance::CreateInFlight { pending: _pending } => true,
                    carina_state::CurrentInstance::CreateOutcomeUnknown { unknown } => {
                        if planned_unknown_origins.get(&locked_id) != Some(unknown.started_at()) {
                            return Err(carina_core::plan::PlanError::create_outcome_unknown(
                                locked_id,
                            )
                            .into());
                        }
                        false
                    }
                    carina_state::CurrentInstance::None => false,
                    carina_state::CurrentInstance::Applied {
                        identifier: _identifier,
                        attributes: _attributes,
                        write_only_attributes: _write_only_attributes,
                        nested_write_only: _nested_write_only,
                        partial_read: _partial_read,
                    } => false,
                    carina_state::CurrentInstance::MissingIdentifier {
                        attributes: _attributes,
                        write_only_attributes: _write_only_attributes,
                        nested_write_only: _nested_write_only,
                        partial_read: _partial_read,
                    } => false,
                };
                if !row_in_flight {
                    continue;
                }
                if !planned_in_flight_origins.contains(&locked_id) {
                    return Err(LockedStateReloadError::Config(format!(
                        "saved plan is stale for {locked_id}: create-in-flight status changed from false to true; create a new plan before applying"
                    )));
                }
            }
        }

        let mut current_states = Vec::with_capacity(contents.current_states.len());
        for entry in std::mem::take(&mut contents.current_states) {
            match entry {
                CurrentStateEntry::Managed { id, current } => {
                    let persisted_id = moved_origins.origin_for(&id);
                    let mut locked_current = state_file
                        .map(|state| state.build_state_for_resource(persisted_id))
                        .unwrap_or_else(|| Current::absent(id.clone()));
                    if persisted_id != &id {
                        let authority = contents
                            .plan
                            .move_authority(persisted_id, &id)
                            .ok_or_else(|| {
                                LockedStateReloadError::Config(format!(
                                    "saved plan has no move edge from {persisted_id} to {id}"
                                ))
                            })?;
                        locked_current = rebind_current_for_move(locked_current, &authority)
                            .map_err(|error| LockedStateReloadError::Config(error.to_string()))?;
                    }
                    let current = match (current.into_reload_kind(), locked_current) {
                        (
                            ReloadSavedManagedCurrent::CreateInFlightMarker,
                            locked @ Current::CreateInFlight(_),
                        ) => Box::new(locked),
                        (ReloadSavedManagedCurrent::CreateInFlightMarker, _locked) => {
                            return Err(LockedStateReloadError::Config(format!(
                                "saved plan is stale for {id}: create-in-flight status changed from true to false; create a new plan before applying"
                            )));
                        }
                        (
                            ReloadSavedManagedCurrent::CreateOutcomeUnknownMarker {
                                started_at: planned_started_at,
                            },
                            Current::CreateOutcomeUnknown(unknown),
                        ) if &planned_started_at == unknown.started_at() => {
                            Box::new(Current::CreateOutcomeUnknown(unknown))
                        }
                        (ReloadSavedManagedCurrent::CreateOutcomeUnknownMarker { .. }, _locked) => {
                            return Err(LockedStateReloadError::Config(format!(
                                "saved plan is stale for {id}: create-outcome-unknown status or timestamp changed; create a new plan before applying"
                            )));
                        }
                        (
                            ReloadSavedManagedCurrent::Snapshot(_saved),
                            Current::CreateInFlight(_pending),
                        ) => {
                            return Err(LockedStateReloadError::Config(format!(
                                "saved plan is stale for {id}: create-in-flight status changed from false to true; create a new plan before applying"
                            )));
                        }
                        (
                            ReloadSavedManagedCurrent::Snapshot(_saved),
                            Current::CreateOutcomeUnknown(unknown),
                        ) => {
                            return Err(carina_core::plan::PlanError::create_outcome_unknown(
                                unknown.id().clone(),
                            )
                            .into());
                        }
                        (ReloadSavedManagedCurrent::Snapshot(saved), _locked) => saved,
                    };
                    current_states.push(ReloadedCurrentStateEntry::Managed { id, current });
                }
            }
        }
        Ok(UnresolvedReloadedPlanFile {
            provider_configuration,
            contents,
            evidence,
            current_states,
            persisted_directive_changes,
        })
    }
}

impl PlanFile {
    /// Whether any typed, value-bearing plan field still contains a secret
    /// placeholder.
    pub(crate) fn contains_redacted_secret_placeholders(&self) -> bool {
        use carina_core::resource::{DataSource, SavedComposition};

        fn resource_contains<S, D>(
            resource: &Resource<S, SnapshotLeaf, carina_core::resource::AbsoluteBindingAddress, D>,
        ) -> bool {
            resource
                .attributes
                .values()
                .any(carina_core::value::contains_redacted_secret)
        }

        fn data_source_contains<S, D>(
            data_source: &DataSource<
                S,
                SnapshotLeaf,
                carina_core::resource::AbsoluteBindingAddress,
                D,
            >,
        ) -> bool {
            let DataSource {
                id: _id,
                attributes,
                directives: _directives,
                binding: _binding,
                dependencies: _dependencies,
                module_source: _module_source,
                quoted_string_attrs: _quoted_string_attrs,
                authored_slots: _authored_slots,
                declaration: _declaration,
            } = data_source;
            attributes
                .values()
                .any(carina_core::value::contains_redacted_secret)
        }

        fn state_contains(state: &SnapshotState) -> bool {
            let State {
                id: _id,
                identifier: _identifier,
                attributes,
                exists: _exists,
                dependency_bindings: _dependency_bindings,
                partial_read: _partial_read,
            } = state;
            attributes
                .values()
                .any(carina_core::value::contains_redacted_secret)
        }

        fn current_state_contains(entry: &CurrentStateEntry) -> bool {
            let CurrentStateEntry::Managed { id: _id, current } = entry;
            current.contains_redacted_secret(state_contains)
        }

        fn data_source_value_contains(saved: &SavedDataSourceValue) -> bool {
            match &saved.value {
                DataSourceValue::Read(state) => state_contains(state),
                DataSourceValue::DeferredToApply(_) | DataSourceValue::BlockedByPlanError => false,
            }
        }

        let PlanFileContents {
            version: _version,
            carina_version: _carina_version,
            timestamp: _timestamp,
            source_path: _source_path,
            source_identity: _source_identity,
            state_lineage: _state_lineage,
            state_serial: _state_serial,
            provider_configs,
            backend_config,
            plan,
            sorted_resources,
            sorted_value_destroy_dependencies: _,
            sorted_explicit_destroy_dependencies: _,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states,
            upstream_snapshot,
            upstream_sources: _upstream_sources,
            wait_bindings: _wait_bindings,
        } = &self.contents;

        provider_configs.contains_redacted_secret()
            || backend_config.candidate().is_some_and(|backend| {
                backend
                    .attributes
                    .values()
                    .any(|value| carina_core::value::contains_redacted_secret(value.as_value()))
            })
            || plan.contains_redacted_secret_placeholders()
            || sorted_resources.iter().any(resource_contains)
            || unresolved_resources.iter().any(resource_contains)
            || compositions
                .iter()
                .any(SavedComposition::contains_redacted_secret_placeholder)
            || data_sources.iter().any(data_source_contains)
            || data_source_origins.iter().any(data_source_contains)
            || data_source_values.iter().any(data_source_value_contains)
            || current_states.iter().any(current_state_contains)
            || upstream_snapshot.values().any(|attributes| {
                attributes
                    .values()
                    .any(carina_core::value::contains_redacted_secret)
            })
    }

    /// Managed ownership includes rows that a retained deferred template can
    /// materialize during apply, before they exist in `sorted_resources`.
    /// Keep this predicate shared by projection and classification validation.
    pub(crate) fn is_managed_row(&self, id: &ResolvedResourceId) -> bool {
        if !PersistedDestroyDependencies::is_managed_row_address(id) {
            return false;
        }
        if self
            .sorted_resources
            .iter()
            .any(|resource| &resource.id == id.as_inner())
        {
            return true;
        }
        for effect in self.plan.effects() {
            let template = match effect {
                UnresolvedSavedEffect::DeferredCreate(payload) => &payload.template,
                UnresolvedSavedEffect::DeferredReplace(payload) => &payload.template,
                UnresolvedSavedEffect::Read { .. }
                | UnresolvedSavedEffect::Create(_)
                | UnresolvedSavedEffect::ResumeCreate { .. }
                | UnresolvedSavedEffect::Update { .. }
                | UnresolvedSavedEffect::Delete { .. }
                | UnresolvedSavedEffect::Import { .. }
                | UnresolvedSavedEffect::Remove { .. }
                | UnresolvedSavedEffect::Move { .. }
                | UnresolvedSavedEffect::ReleaseListKeys { .. }
                | UnresolvedSavedEffect::Wait { .. } => continue,
            };
            if template.contains_managed_member(id) {
                return true;
            }
        }
        false
    }

    pub(crate) fn validate_resource_identities(&self) -> Result<(), String> {
        fn require_identity(id: &ResourceId, location: &str) -> Result<(), String> {
            if id.identity_str().is_none() {
                return Err(format!(
                    "Invalid saved plan: {location} has a pending resource identity"
                ));
            }
            Ok(())
        }

        for (index, resource) in self.sorted_resources.iter().enumerate() {
            require_identity(&resource.id, &format!("sorted_resources[{index}]"))?;
        }
        if self.sorted_value_destroy_dependencies.len() != self.sorted_resources.len()
            || self.sorted_explicit_destroy_dependencies.len() != self.sorted_resources.len()
        {
            return Err(format!(
                "Invalid saved plan: destroy-dependency projection counts must match {} sorted resources",
                self.sorted_resources.len()
            ));
        }
        for (kind, projections) in [
            (
                "sorted_value_destroy_dependencies",
                &self.sorted_value_destroy_dependencies,
            ),
            (
                "sorted_explicit_destroy_dependencies",
                &self.sorted_explicit_destroy_dependencies,
            ),
        ] {
            for (index, dependencies) in projections.iter().enumerate() {
                for dependency in dependencies.iter() {
                    if !self.is_managed_row(dependency) {
                        return Err(format!(
                            "Invalid saved plan: {kind}[{index}] contains non-managed dependency `{dependency}`"
                        ));
                    }
                }
            }
        }
        for (index, resource) in self.unresolved_resources.iter().enumerate() {
            require_identity(&resource.id, &format!("unresolved_resources[{index}]"))?;
        }
        for (index, composition) in self.compositions.iter().enumerate() {
            require_identity(&composition.id, &format!("compositions[{index}]"))?;
        }
        for (index, data_source) in self.data_sources.iter().enumerate() {
            require_identity(&data_source.id, &format!("data_sources[{index}]"))?;
        }
        for (index, data_source) in self.data_source_origins.iter().enumerate() {
            require_identity(&data_source.id, &format!("data_source_origins[{index}]"))?;
        }
        let configured_data_source_ids = self
            .data_sources
            .iter()
            .map(|data_source| &data_source.id)
            .collect::<HashSet<_>>();
        if configured_data_source_ids.len() != self.data_sources.len() {
            return Err(
                "Invalid saved plan: data_sources contains a duplicate address".to_string(),
            );
        }
        let mut outcome_ids = HashSet::with_capacity(self.data_source_values.len());
        let mut has_blocked_outcome = false;
        for (index, saved) in self.data_source_values.iter().enumerate() {
            require_identity(&saved.id, &format!("data_source_values[{index}].id"))?;
            if !outcome_ids.insert(&saved.id) {
                return Err(format!(
                    "Invalid saved plan: data_source_values contains duplicate outcomes for `{}`",
                    saved.id
                ));
            }
            if !configured_data_source_ids.contains(&saved.id) {
                return Err(format!(
                    "Invalid saved plan: data_source_values contains an outcome for unknown data source `{}`",
                    saved.id
                ));
            }
            match &saved.value {
                DataSourceValue::Read(state) => {
                    require_identity(
                        &state.id,
                        &format!("data_source_values[{index}].value.state.id"),
                    )?;
                    if state.id != saved.id {
                        return Err(format!(
                            "Invalid saved plan: data_source_values[{index}] address `{}` does not match nested state address `{}`",
                            saved.id, state.id
                        ));
                    }
                }
                DataSourceValue::DeferredToApply(_) => {}
                DataSourceValue::BlockedByPlanError => has_blocked_outcome = true,
            }
        }
        if has_blocked_outcome && !self.plan.has_errors() {
            return Err(
                "Invalid saved plan: data_source_values contains blocked_by_plan_error but the plan has no plan errors"
                    .to_string(),
            );
        }
        if let Some(missing) = configured_data_source_ids
            .iter()
            .find(|id| !outcome_ids.contains(*id))
        {
            return Err(format!(
                "Invalid saved plan: data_source_values has no outcome for data source `{missing}`"
            ));
        }
        for (index, entry) in self.current_states.iter().enumerate() {
            require_identity(entry.id(), &format!("current_states[{index}].id"))?;
            let CurrentStateEntry::Managed { id: _id, current } = entry;
            if let Some(nested_id) = current.nested_id() {
                require_identity(nested_id, &format!("current_states[{index}].state.id"))?;
            }
        }

        for (index, effect) in self.plan.effects().iter().enumerate() {
            let location = format!("plan.effects[{index}]");
            for (child_index, operation) in effect.deferred_child_ops().iter().enumerate() {
                for id in operation.resource_ids() {
                    require_identity(id, &format!("{location}.takeovers[{child_index}]"))?;
                }
            }
            match effect {
                UnresolvedSavedEffect::Read { resource } => {
                    require_identity(&resource.id, &location)?
                }
                UnresolvedSavedEffect::Create(resource)
                | UnresolvedSavedEffect::ResumeCreate { resource, .. } => {
                    require_identity(resource.id(), &location)?
                }
                UnresolvedSavedEffect::Update { from, to, .. } => {
                    require_identity(&from.id, &format!("{location}.from"))?;
                    require_identity(to.id(), &format!("{location}.to"))?;
                }
                UnresolvedSavedEffect::Delete { id, .. }
                | UnresolvedSavedEffect::Import { id, .. }
                | UnresolvedSavedEffect::Remove { id }
                | UnresolvedSavedEffect::ReleaseListKeys { id, .. } => {
                    require_identity(id, &location)?
                }
                UnresolvedSavedEffect::Wait {
                    id,
                    target_id,
                    until: _until,
                    until_surface: _until_surface,
                    timeout: _timeout,
                    interval: _interval,
                    explicit_dependencies: _explicit_dependencies,
                } => {
                    let target = target_id.id().as_inner();
                    require_identity(target, &location)?;
                    if !self
                        .sorted_resources
                        .iter()
                        .any(|resource| &resource.id == target)
                    {
                        return Err(format!(
                            "Invalid saved plan: wait `{}` targets `{target}`, which is not a managed resource in this plan",
                            id.identity_str()
                        ));
                    }
                }
                UnresolvedSavedEffect::Move { from, to, .. } => {
                    require_identity(from, &format!("{location}.from"))?;
                    require_identity(to, &format!("{location}.to"))?;
                }
                UnresolvedSavedEffect::DeferredCreate(_) => {}
                UnresolvedSavedEffect::DeferredReplace(payload) => {
                    for (delete_index, delete) in payload.deletes.iter().enumerate() {
                        require_identity(
                            &delete.id,
                            &format!("{location}.deletes[{delete_index}]"),
                        )?;
                    }
                }
            }
        }
        for (index, (id, _key)) in self.plan.abandoned_deposed_generations().enumerate() {
            require_identity(
                id.as_inner(),
                &format!("plan.abandoned_deposed[{index}].id"),
            )?;
        }

        Ok(())
    }

    pub(crate) fn validate_replace_display(&self) -> Result<(), String> {
        let effects = self.plan.effects();
        let mut seen_replace_indices = HashSet::new();
        for (metadata_idx, replacement) in self.plan.replacement_intents().enumerate() {
            let create = effects.get(replacement.create_idx).ok_or_else(|| {
                format!(
                    "Invalid saved plan replacement metadata: replace_display[{metadata_idx}].create_idx {} is out of bounds for {} effects",
                    replacement.create_idx,
                    effects.len()
                )
            })?;
            if !matches!(create, UnresolvedSavedEffect::Create(_)) {
                return Err(format!(
                    "Invalid saved plan replacement metadata: replace_display[{metadata_idx}].create_idx {} points at {}, expected Create",
                    replacement.create_idx,
                    create.kind()
                ));
            }
            if !seen_replace_indices.insert(replacement.create_idx) {
                return Err(format!(
                    "Invalid saved plan replacement metadata: replace_display[{metadata_idx}].create_idx {} duplicates or overlaps another replacement metadata entry",
                    replacement.create_idx
                ));
            }

            let delete = effects.get(replacement.delete_idx).ok_or_else(|| {
                format!(
                    "Invalid saved plan replacement metadata: replace_display[{metadata_idx}].delete_idx {} is out of bounds for {} effects",
                    replacement.delete_idx,
                    effects.len()
                )
            })?;
            match delete {
                UnresolvedSavedEffect::Delete {
                    generation: EffectGeneration::Current,
                    ..
                } => {}
                UnresolvedSavedEffect::Delete { generation, .. } => {
                    return Err(format!(
                        "Invalid saved plan replacement metadata: replace_display[{metadata_idx}].delete_idx {} points at Delete({generation:?}), expected Current Delete",
                        replacement.delete_idx
                    ));
                }
                UnresolvedSavedEffect::Read { .. }
                | UnresolvedSavedEffect::Create(_)
                | UnresolvedSavedEffect::ResumeCreate { .. }
                | UnresolvedSavedEffect::Update { .. }
                | UnresolvedSavedEffect::Import { .. }
                | UnresolvedSavedEffect::Remove { .. }
                | UnresolvedSavedEffect::Move { .. }
                | UnresolvedSavedEffect::ReleaseListKeys { .. }
                | UnresolvedSavedEffect::Wait { .. }
                | UnresolvedSavedEffect::DeferredCreate(_)
                | UnresolvedSavedEffect::DeferredReplace(_) => {
                    return Err(format!(
                        "Invalid saved plan replacement metadata: replace_display[{metadata_idx}].delete_idx {} points at {}, expected Delete",
                        replacement.delete_idx,
                        delete.kind()
                    ));
                }
            }
            if create.resource_id() != delete.resource_id() {
                return Err(format!(
                    "Invalid saved plan replacement metadata: replace_display[{metadata_idx}] cross-wires create_idx {} ({}) with delete_idx {} ({}), expected both halves to address the same resource",
                    replacement.create_idx,
                    create.resource_id(),
                    replacement.delete_idx,
                    delete.resource_id()
                ));
            }
            if !seen_replace_indices.insert(replacement.delete_idx) {
                return Err(format!(
                    "Invalid saved plan replacement metadata: replace_display[{metadata_idx}].delete_idx {} duplicates or overlaps another replacement metadata entry",
                    replacement.delete_idx
                ));
            }
        }

        Ok(())
    }
}

impl PlanSchemaFingerprints {
    fn capture(
        references: &PlanSchemaReferences,
        registry: &carina_core::schema::SchemaRegistry,
    ) -> Self {
        let mut grouped = BTreeMap::<String, Vec<PlanSchemaTypeFingerprint>>::new();

        for reference in &references.0 {
            let fingerprint = registry
                .get(
                    &reference.provider,
                    &reference.resource_type,
                    reference.kind,
                )
                .map_or(TypeSchemaFingerprint::Absent, |schema| {
                    TypeSchemaFingerprint::Present(schema.semantic_fingerprint())
                });
            grouped.entry(reference.provider.clone()).or_default().push(
                PlanSchemaTypeFingerprint {
                    kind: reference.kind,
                    resource_type: reference.resource_type.clone(),
                    fingerprint,
                },
            );
        }

        let providers = grouped
            .into_iter()
            .map(|(provider, mut schemas)| {
                schemas.sort_by(|left, right| {
                    (left.kind, left.resource_type.as_str())
                        .cmp(&(right.kind, right.resource_type.as_str()))
                });
                (provider, ProviderSchemaFingerprint { schemas })
            })
            .collect();
        Self { providers }
    }

    fn verify(
        &self,
        references: &PlanSchemaReferences,
        registry: &carina_core::schema::SchemaRegistry,
    ) -> Result<(), PlanSchemaFingerprintMismatch> {
        let mut expected_by_provider = BTreeMap::<String, Vec<PlanSchemaReference>>::new();
        for reference in &references.0 {
            expected_by_provider
                .entry(reference.provider.clone())
                .or_default()
                .push(reference.clone());
        }

        let providers = expected_by_provider
            .keys()
            .chain(self.providers.keys())
            .cloned()
            .collect::<BTreeSet<_>>();
        let mut mismatches = BTreeMap::new();
        for provider in providers {
            let expected = expected_by_provider
                .get(&provider)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let saved = self.providers.get(&provider);
            let mut changed_types = Vec::new();
            let mut saved_by_type = BTreeMap::new();
            if let Some(saved) = saved {
                for schema in &saved.schemas {
                    let key = (schema.kind, schema.resource_type.as_str());
                    if saved_by_type.insert(key, schema).is_some() {
                        changed_types.push(format!(
                            "{} `{}` (duplicate fingerprint entry)",
                            schema_kind_label(schema.kind),
                            schema.resource_type,
                        ));
                    }
                }
            }

            let expected_keys = expected
                .iter()
                .map(|reference| (reference.kind, reference.resource_type.as_str()))
                .collect::<BTreeSet<_>>();
            for reference in expected {
                let key = (reference.kind, reference.resource_type.as_str());
                let Some(recorded) = saved_by_type.get(&key) else {
                    changed_types.push(format!(
                        "{} `{}` (not recorded)",
                        schema_kind_label(reference.kind),
                        reference.resource_type,
                    ));
                    continue;
                };
                let current = registry.get(
                    &reference.provider,
                    &reference.resource_type,
                    reference.kind,
                );
                match (&recorded.fingerprint, current) {
                    (TypeSchemaFingerprint::Absent, None) => {}
                    (TypeSchemaFingerprint::Absent, Some(_)) => changed_types.push(format!(
                        "{} `{}` (schema is now present)",
                        schema_kind_label(reference.kind),
                        reference.resource_type,
                    )),
                    (TypeSchemaFingerprint::Present(_), None) => changed_types.push(format!(
                        "{} `{}` (missing)",
                        schema_kind_label(reference.kind),
                        reference.resource_type,
                    )),
                    (TypeSchemaFingerprint::Present(recorded), Some(current))
                        if current.semantic_fingerprint() != *recorded =>
                    {
                        changed_types.push(format!(
                            "{} `{}` (changed)",
                            schema_kind_label(reference.kind),
                            reference.resource_type,
                        ));
                    }
                    (TypeSchemaFingerprint::Present(_), Some(_)) => {}
                }
            }

            for schema in saved_by_type.values() {
                if !expected_keys.contains(&(schema.kind, schema.resource_type.as_str())) {
                    changed_types.push(format!(
                        "{} `{}` (not referenced by plan)",
                        schema_kind_label(schema.kind),
                        schema.resource_type,
                    ));
                }
            }

            if !changed_types.is_empty() {
                changed_types.sort();
                changed_types.dedup();
                mismatches.insert(provider, changed_types);
            }
        }
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(PlanSchemaFingerprintMismatch {
                providers: mismatches,
            })
        }
    }
}

#[cfg(test)]
mod schema_fingerprint_tests {
    use super::*;
    use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry};

    fn reference(provider: &str, resource_type: &str) -> PlanSchemaReference {
        PlanSchemaReference {
            provider: provider.to_string(),
            kind: SchemaKind::Resource,
            resource_type: resource_type.to_string(),
        }
    }

    fn schema(resource_type: &str, attribute: &str) -> ResourceSchema {
        ResourceSchema::new(resource_type)
            .attribute(AttributeSchema::optional(attribute, AttributeType::string()).build())
    }

    fn saved_provider_configs(
        configs: Vec<carina_core::parser::ExpandedProviderConfig>,
    ) -> SavedProviderConfigs {
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers = configs;
        let resolved = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .expect("test provider configs must resolve");
        SavedProviderConfigs::from(&resolved)
    }

    fn provider_config(
        name: &str,
        binding: Option<&str>,
    ) -> carina_core::parser::ExpandedProviderConfig {
        ProviderConfig {
            name: name.to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: binding.map(ToString::to_string),
        }
    }

    #[test]
    fn providerless_artifact_inventory_is_the_builtin_mock() {
        assert_eq!(
            expected_provider_artifacts(&saved_provider_configs(Vec::new())),
            BTreeMap::from([("mock".to_string(), ExpectedProviderArtifact::BuiltIn)])
        );
    }

    #[test]
    fn configured_provider_aliases_share_one_artifact_key() {
        let mut default = provider_config("aws", None);
        default.source = Some("file:///aws.wasm".parse().unwrap());
        let configs = saved_provider_configs(vec![default, provider_config("aws", Some("us"))]);
        assert_eq!(
            expected_provider_artifacts(&configs),
            BTreeMap::from([(
                "aws".to_string(),
                ExpectedProviderArtifact::Wasm {
                    origin: ExpectedRecordedArtifactOrigin::File,
                },
            )])
        );
    }

    #[test]
    fn named_instance_without_a_default_does_not_expect_an_artifact() {
        let configs = saved_provider_configs(vec![provider_config("aws", Some("secondary"))]);

        assert!(expected_provider_artifacts(&configs).is_empty());
    }

    #[test]
    fn capture_accepts_a_referenced_type_without_a_loaded_schema() {
        let references =
            PlanSchemaReferences(BTreeSet::from([reference("retired", "example.Gone")]));
        let saved = PlanSchemaFingerprints::capture(&references, &SchemaRegistry::new());
        assert_eq!(
            saved.providers["retired"].schemas[0].fingerprint,
            TypeSchemaFingerprint::Absent,
            "state-only effects must persist an absent schema"
        );
    }

    #[test]
    fn verify_rejects_absent_to_present_schema_transition() {
        let references =
            PlanSchemaReferences(BTreeSet::from([reference("provider", "example.Gone")]));
        let saved = PlanSchemaFingerprints::capture(&references, &SchemaRegistry::new());
        let mut current = SchemaRegistry::new();
        current.insert(
            "provider",
            schema("example.Gone", "name")
                .validate()
                .expect("test schema must be valid"),
        );

        let mismatch = saved
            .verify(&references, &current)
            .expect_err("schema presence changes must invalidate the plan");
        assert_eq!(
            mismatch.providers["provider"],
            vec!["managed `example.Gone` (schema is now present)"]
        );
    }

    #[test]
    fn verify_reports_mismatches_from_every_provider() {
        let references = PlanSchemaReferences(BTreeSet::from([
            reference("alpha", "example.One"),
            reference("beta", "example.Two"),
        ]));
        let mut planned = SchemaRegistry::new();
        planned.insert(
            "alpha",
            schema("example.One", "old")
                .validate()
                .expect("test schema must be valid"),
        );
        planned.insert(
            "beta",
            schema("example.Two", "old")
                .validate()
                .expect("test schema must be valid"),
        );
        let saved = PlanSchemaFingerprints::capture(&references, &planned);

        let mut current = SchemaRegistry::new();
        current.insert(
            "alpha",
            schema("example.One", "new")
                .validate()
                .expect("test schema must be valid"),
        );
        current.insert(
            "beta",
            schema("example.Two", "new")
                .validate()
                .expect("test schema must be valid"),
        );
        let mismatch = saved
            .verify(&references, &current)
            .expect_err("both providers changed");
        assert_eq!(
            mismatch
                .providers
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );
    }
}

pub(crate) fn collect_historical_display_attributes<S: Clone>(
    plan: &Plan<S>,
    managed_current: &HashMap<ResourceId, Current>,
    state_file: &carina_state::ObservedStateFile,
) -> Result<HistoricalDisplayAttributes, carina_core::value::SerializationError> {
    collect_historical_display_attributes_with_reads(
        plan,
        managed_current,
        state_file,
        &carina_core::data_source_value::DataSourceValues::<S>::empty(),
    )
}

pub(crate) fn collect_historical_display_attributes_with_reads<S: Clone, D: Clone>(
    plan: &Plan<S>,
    managed_current: &HashMap<ResourceId, Current>,
    state_file: &carina_state::ObservedStateFile,
    reads: &carina_core::data_source_value::DataSourceValues<S, D>,
) -> Result<HistoricalDisplayAttributes, carina_core::value::SerializationError> {
    let mut deleted = HashMap::new();
    for effect in plan.effects() {
        for key in effect.deleted_resource_attribute_keys() {
            if let carina_core::effect::EffectGeneration::Deposed(deposed_key) = key.generation()
                && let Some(attrs) = state_file.as_ref().and_then(|sf| {
                    deposed_attributes_for_display(sf, key.id(), key.identifier(), deposed_key)
                })
            {
                deleted.insert(
                    key.clone(),
                    SnapshotState::existing(key.id().clone(), attrs.to_values()),
                );
            }
        }
    }
    let observations =
        state_file
            .authority()
            .protect(carina_core::value::ObservationInputs::Plan {
                plan,
                current: managed_current,
                deleted: &deleted,
                reads: reads.observed_reads(),
            })?;
    HistoricalDisplayAttributes::from_observations(plan, &observations)
}

/// Resolves a plan address to the state row that owns its persisted history.
///
/// The mapping cannot be supplied independently of a plan: move effects are
/// the sole authority for historical state-row ownership during planning,
/// saved-plan verification, and writeback.
pub(crate) struct MovedOrigins {
    by_destination: HashMap<ResourceId, ResourceId>,
}

impl MovedOrigins {
    pub(crate) fn from_plan<S, V: PlanValueKind>(plan: &Plan<S, V>) -> Self {
        let by_destination = plan
            .move_authorities()
            .map(|movement| (movement.to().clone(), movement.from().clone()))
            .collect();
        Self { by_destination }
    }

    fn from_unresolved_plan(plan: &UnresolvedSavedPlan) -> Self {
        let by_destination = plan
            .effects()
            .iter()
            .flat_map(UnresolvedSavedEffect::move_authorities)
            .map(|movement| (movement.to().clone(), movement.from().clone()))
            .collect();
        Self { by_destination }
    }

    pub(crate) fn origin_for<'a>(&'a self, id: &'a ResourceId) -> &'a ResourceId {
        self.by_destination.get(id).unwrap_or(id)
    }

    pub(crate) fn find_persisted_row<'a>(
        &self,
        state_file: &'a StateFile,
        id: &ResourceId,
    ) -> Option<&'a carina_state::ResourceState> {
        state_file.find_resource_for_id(self.origin_for(id))
    }

    /// Resolve the row by state address while deliberately retaining its
    /// stored provider-instance routing. Replacement writeback uses this when
    /// a create changes provider instances and the old instance must be
    /// deposed through its original route.
    pub(crate) fn find_persisted_row_at_address<'a>(
        &self,
        state_file: &'a StateFile,
        id: &ResourceId,
    ) -> Option<&'a carina_state::ResourceState> {
        let origin = self.origin_for(id);
        state_file.find_resource(
            &origin.provider,
            &origin.resource_type,
            origin.identity_str()?,
        )
    }
}

type PersistedResourceLookup<'a> =
    HashMap<(&'a str, &'a str, &'a str, Option<&'a str>), &'a carina_state::ResourceState>;

fn persisted_resource_for_plan_address<'a>(
    persisted_resources: Option<&PersistedResourceLookup<'a>>,
    moved_origins: &MovedOrigins,
    id: &ResourceId,
) -> Option<&'a carina_state::ResourceState> {
    let persisted_id = moved_origins.origin_for(id);
    let identity = persisted_id.identity_str()?;
    persisted_resources?
        .get(&(
            persisted_id.provider.as_str(),
            persisted_id.resource_type.as_str(),
            identity,
            persisted_id.provider_instance.as_deref(),
        ))
        .copied()
}

fn deposed_attributes_for_display(
    state_file: &StateFile,
    id: &ResourceId,
    identifier: &str,
    key: &carina_state::DeposedKey,
) -> Option<carina_core::provider::PersistedAttributes> {
    let row = state_file.find_resource_for_id(id)?;
    let deposed = row.deposed.iter().find(|deposed| {
        deposed.key == *key
            && deposed.identifier == identifier
            && deposed.provider_instance == id.provider_instance
    })?;
    Some(deposed.persisted_attributes().clone())
}

#[cfg(test)]
mod historical_display_tests {
    use super::*;
    use carina_core::resource::{DeferredValue, ResolvedResource};
    use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry};

    fn resolved(resource: Resource) -> ResolvedResource {
        ResolvedResource::collect_resolved([resource])
            .expect("fixture identity resolves")
            .remove(0)
    }

    struct CountingReferences {
        inner: carina_provider_mock::MockProvider,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl carina_core::provider::Provider for CountingReferences {
        fn name(&self) -> &str {
            "mock"
        }
        fn resolve_references<'a>(
            &'a self,
            requests: &'a [carina_core::references::ReferenceRequest],
        ) -> carina_core::provider::BoxFuture<
            'a,
            carina_core::provider::ProviderResult<
                Vec<
                    Result<
                        carina_core::references::ReferenceOutcome,
                        carina_core::references::ReferenceError,
                    >,
                >,
            >,
        > {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.resolve_references(requests)
        }
        fn read(
            &self,
            _: &ResourceId,
            _: &carina_core::provider::AppliedIdentifier,
            _: carina_core::provider::ReadRequest,
        ) -> carina_core::provider::BoxFuture<
            '_,
            carina_core::provider::ProviderResult<carina_core::provider::ReadOutcome>,
        > {
            unreachable!()
        }
        fn read_data_source(
            &self,
            _: &carina_core::provider::ProviderReadyDataSource,
        ) -> carina_core::provider::BoxFuture<'_, carina_core::provider::ProviderResult<State>>
        {
            unreachable!()
        }
        fn create(
            &self,
            _: &ResourceId,
            _: carina_core::provider::CreateRequest,
            _: carina_core::provider::CreateAttempt,
        ) -> carina_core::provider::BoxFuture<
            '_,
            Result<carina_core::provider::CreateOutcome, carina_core::provider::CreateFailure>,
        > {
            unreachable!()
        }
        fn resume_create(
            &self,
            _: carina_core::provider::ResumeCreateRequest,
        ) -> carina_core::provider::BoxFuture<
            '_,
            Result<carina_core::provider::ResumeOutcome, carina_core::provider::ResumeFailure>,
        > {
            unreachable!()
        }
        fn update(
            &self,
            _: &ResourceId,
            _: &carina_core::provider::AppliedIdentifier,
            _: carina_core::provider::UpdateRequest,
            _attempt: carina_core::provider::UpdateAttempt,
        ) -> carina_core::provider::BoxFuture<
            '_,
            carina_core::provider::ProviderResult<carina_core::provider::UpdateOutcome>,
        > {
            unreachable!()
        }
        fn delete(
            &self,
            _attempt: carina_core::provider::DeleteAttempt,
        ) -> carina_core::provider::BoxFuture<'_, carina_core::provider::ProviderResult<()>>
        {
            unreachable!()
        }
        fn required_permissions(
            &self,
            _: &ResourceId,
            _: carina_core::effect::PlanOp,
        ) -> carina_core::provider::ProviderResult<Vec<String>> {
            Ok(Vec::new())
        }
    }

    struct HistoricalOperandFixture {
        plan: Plan,
        schemas: SchemaRegistry,
        provider: ProviderRouter,
        managed: HashMap<ResourceId, Current>,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl HistoricalOperandFixture {
        fn new() -> Self {
            let string = |raw: &str| Value::Concrete(ConcreteValue::String(raw.into()));
            let mut schemas = SchemaRegistry::new();
            schemas.insert(
                "mock",
                ResourceSchema::new("test.reference")
                    .attribute(
                        AttributeSchema::optional("name", AttributeType::string())
                            .create_only()
                            .build(),
                    )
                    .attribute(
                        AttributeSchema::optional(
                            "key",
                            AttributeType::reference(
                                carina_provider_mock::references::identity(),
                                None,
                                None,
                            ),
                        )
                        .build(),
                    )
                    .validate()
                    .unwrap(),
            );
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let runtime = crate::test_support::TestCommandRuntime::with_mock(
                carina_provider_mock::MockBehavior::default().with_reference_table(
                    serde_json::from_value(serde_json::json!({
                        "alias/shared": {"Ok": {"Resolved": "key/shared"}},
                        "alias/historical": {"Err": {"AccessDenied": {
                            "kind": "api_error", "retryability": "unclassified", "message": "historical row lookup denied"
                        }}}
                    }))
                    .unwrap(),
                ),
                carina_provider_mock::MockScope::memory(),
            );
            let mut provider = ProviderRouter::new();
            provider.add_provider(
                "mock".into(),
                crate::provider_text_fixtures::initialized_with_scope(
                    Box::new(CountingReferences {
                        calls: calls.clone(),
                        inner: runtime.builtin_mock().unwrap().create_provider(),
                    }),
                    carina_core::provider::ReferenceScope::Unavailable,
                ),
            );
            let target = Resource::with_provider("mock", "test.reference", "example", None)
                .with_attribute("name", string("new"))
                .with_attribute("key", string("alias/shared"));
            let id = target.id.clone();
            let planning = State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([
                    ("name".into(), string("old")),
                    ("key".into(), string("alias/shared")),
                ]),
            )
            .with_identifier("reference-123");
            let current = carina_core::resource::into_plan_input_current_map(
                HashMap::from([(id.clone(), Current::from_state(planning))]),
                &schemas,
                std::slice::from_ref(&target),
            );
            let desired = ResolvedResource::collect_resolved_with_schemas(
                [target.into_value_snapshot()],
                &schemas,
            )
            .unwrap();
            let plan = carina_core::differ::create_plan(
                &desired,
                &[],
                &provider,
                carina_core::differ::PlanPriorStates::new(
                    &current,
                    &carina_core::differ::Orphans::new(),
                ),
                &HashMap::new(),
                &schemas,
                &crate::empty_lifted_saved_attrs(),
                &HashMap::new(),
                &[],
                &carina_core::references::prepare_empty_for_tests(),
            )
            .unwrap();
            assert_eq!(plan.replace_display_info().count(), 1);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            // The historical display operand differs from the planning snapshot,
            // as in the moved replacement regression above. Only rendering can
            // compare this pair; the differ compared identical raw references.
            let historical = State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([
                    ("name".into(), string("old")),
                    ("key".into(), string("alias/historical")),
                ]),
            )
            .with_identifier("reference-123");
            Self {
                plan,
                schemas,
                provider,
                managed: HashMap::from([(id, Current::from_state(historical))]),
                calls,
            }
        }

        async fn prepare(
            &self,
            plan: Plan,
            request: crate::wiring::RowRequest,
        ) -> Result<crate::wiring::PlanOutcome, AppError> {
            crate::wiring::prepare_plan_outcome(
                crate::test_support::creation_fixture::finalize(plan),
                carina_core::references::prepare_empty_for_tests(),
                &mut carina_core::references::ReferencePreparation::default(),
                request,
                &self.managed,
                &carina_core::data_source_value::DataSourceValues::empty(),
                &carina_state::ObservedStateFile::for_test(None),
                &self.schemas,
                &carina_core::input_rules::InputTypeContext::empty(),
                &HashMap::new(),
                &self.provider,
            )
            .await
        }
    }

    #[tokio::test]
    async fn json_and_no_detail_requests_skip_historical_only_reference_calls() {
        let fixture = HistoricalOperandFixture::new();
        for request in [
            plan_row_request(DetailLevel::Full, false, true),
            plan_row_request(DetailLevel::None, false, false),
            crate::wiring::RowRequest::None, // Artifact-only planning.
        ] {
            let outcome = fixture
                .prepare(fixture.plan.clone(), request)
                .await
                .unwrap();
            assert!(matches!(
                outcome,
                crate::wiring::PlanOutcome::Planned(crate::wiring::PlannedPlan::Unrendered { .. })
            ));
            assert_eq!(fixture.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
        let error = fixture
            .prepare(
                fixture.plan.clone(),
                plan_row_request(DetailLevel::Full, false, false),
            )
            .await
            .expect_err("text display must consult the historical-only operand");
        assert!(
            error.to_string().contains("historical row lookup denied"),
            "{error}"
        );
        assert_eq!(fixture.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(matches!(
            plan_row_request(DetailLevel::None, true, false),
            crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full)
        ));
    }

    #[tokio::test]
    async fn plan_errors_are_rendered_before_a_failing_historical_row_lookup() {
        let fixture = HistoricalOperandFixture::new();
        let mut plan = fixture.plan.clone();
        let expected = carina_core::plan::PlanError::new(
            plan.effects()[0].resource_id().clone(),
            carina_core::plan::PlanErrorKind::MissingProviderIdentifier,
        );
        plan.add_error(expected.clone());
        let outcome = fixture
            .prepare(plan, plan_row_request(DetailLevel::Full, false, false))
            .await
            .unwrap();
        let crate::wiring::PlanOutcome::Diagnostics(diagnostics) = outcome else {
            panic!("plan errors must select the diagnostics-only outcome");
        };
        assert_eq!(diagnostics.errors(), &[expected]);
        assert_eq!(
            diagnostics
                .render_and_abort(crate::output_style::ColorMode::Plain, Path::new("."))
                .to_string(),
            "plan failed with 1 error(s)"
        );
        assert_eq!(fixture.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let error = fixture
            .prepare(
                fixture.plan.clone(),
                plan_row_request(DetailLevel::Full, false, false),
            )
            .await
            .expect_err("the same plan without diagnostics must attempt row preparation");
        assert!(
            error.to_string().contains("historical row lookup denied"),
            "{error}"
        );
        assert_eq!(fixture.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn moved_replacement_renders_the_persisted_display_view_instead_of_planning_history() {
        use carina_core::provider::RawSavedAttrs;
        use carina_core::references::ReferencePreparation;
        use carina_core::resource::{ResolvedResourceId, into_plan_input_current_map};

        let string = |raw: &str| Value::Concrete(ConcreteValue::String(raw.into()));
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            ResourceSchema::new("test.reference")
                .attribute(
                    AttributeSchema::optional(
                        "key",
                        AttributeType::reference(
                            carina_provider_mock::references::identity(),
                            None,
                            None,
                        ),
                    )
                    .create_only()
                    .build(),
                )
                .validate()
                .unwrap(),
        );
        let runtime = crate::test_support::TestCommandRuntime::with_mock(
            carina_provider_mock::MockBehavior::default().with_reference_table(
                serde_json::from_value(serde_json::json!({
                    "alias/new": {"Ok": {"Resolved": "key/new"}},
                    "key/planning": {"Ok": {"Resolved": "key/planning"}},
                    "key/display": {"Ok": {"Resolved": "key/display"}}
                }))
                .unwrap(),
            ),
            carina_provider_mock::MockScope::memory(),
        );
        let mut provider = ProviderRouter::new();
        provider.add_provider(
            "mock".into(),
            crate::provider_text_fixtures::initialized_with_scope(
                Box::new(runtime.builtin_mock().unwrap().create_provider()),
                carina_core::provider::ReferenceScope::Unavailable,
            ),
        );
        let target = Resource::with_provider("mock", "test.reference", "new", None)
            .with_attribute("key", string("alias/new"));
        let id = target.id.clone();
        let origin = ResourceId::with_provider_identity("mock", "test.reference", "old", None);
        let planning = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([("key".into(), string("key/planning"))]),
        )
        .with_identifier("reference-123");
        let refreshed = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([("key".into(), string("key/display"))]),
        )
        .with_identifier("reference-123");
        let current = into_plan_input_current_map(
            HashMap::from([(id.clone(), Current::from_state(planning))]),
            &schemas,
            std::slice::from_ref(&target),
        );
        let desired = ResolvedResource::collect_resolved_with_schemas(
            [target.into_value_snapshot()],
            &schemas,
        )
        .unwrap();
        let saved = RawSavedAttrs::from_decoded_values_for_test(HashMap::from([(
            id.clone(),
            BTreeMap::from([("key".into(), string("key/planning").to_snapshot())]),
        )]))
        .lift(&schemas);
        let mut preparation = ReferencePreparation::default();
        let references = preparation
            .prepare(&desired, &current, &schemas, &saved, &provider)
            .await
            .unwrap();
        let mut plan = carina_core::differ::create_plan(
            &desired,
            &[],
            &provider,
            carina_core::differ::PlanPriorStates::new(
                &current,
                &carina_core::differ::Orphans::new(),
            ),
            &HashMap::new(),
            &schemas,
            &saved,
            &HashMap::new(),
            &[],
            &references,
        )
        .unwrap();
        plan.add(Effect::Move {
            from: ResolvedResourceId::new(origin),
            to: ResolvedResourceId::new(id.clone()),
            origin: None,
        });
        let mut persisted = StateFile::new();
        persisted
            .upsert_resource(
                carina_state::ResourceState::try_applied(
                    "test.reference",
                    "old",
                    "mock",
                    "reference-123",
                )
                .unwrap()
                .with_attribute("key", serde_json::json!("key/display")),
            )
            .unwrap();
        let historical = collect_historical_display_attributes(
            &plan,
            &HashMap::from([(id.clone(), Current::from_state(refreshed))]),
            &carina_state::ObservedStateFile::for_test((Some(&persisted)).cloned()),
        )
        .expect("fixture historical identities are valid");
        // Neither frontend may compare again: this router has no provider.
        let no_provider = ProviderRouter::new();
        let summary = crate::plan_summary::PlanChangeSummary::new(
            &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
            &[],
            &crate::plan_summary::resolved_deferred_for_for_test([]),
            &[],
        );
        for detail in [crate::DetailLevel::Full, crate::DetailLevel::Explicit] {
            let display = preparation
                .display(
                    &crate::test_support::classify_fixture_plan(&plan, Some(&schemas)),
                    &references,
                    historical.clone(),
                    detail.to_core(),
                    &schemas,
                    &HashMap::new(),
                    &provider,
                )
                .await
                .unwrap();
            let output = crate::display::format_prepared_plan(
                runtime.color_mode(),
                &display.value,
                &summary,
                Some(&schemas),
                &HashMap::from([(
                    id.clone(),
                    ResourceId::with_provider_identity("mock", "test.reference", "old", None),
                )]),
                None,
                None,
                &no_provider,
            )
            .expect("CLI display must record the exact historical operands it renders");
            assert!(output.contains("key/display"), "{output}");
            assert!(!output.contains("key/planning"), "{output}");
            if detail == crate::DetailLevel::Full {
                carina_tui::App::from_display(
                    display.value.view(summary.other_changes()),
                    &schemas,
                    None,
                    &no_provider,
                )
                .expect("TUI must also reuse the final clean-pass rows");
            }
        }
    }

    #[test]
    fn production_historical_display_combines_desired_and_persisted_secret_shapes() {
        const PLAINTEXT: &str = "hunter2";
        let id = ResourceId::with_identity("mock.test.resource", "masked-update");
        let from = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "comment".to_string(),
                Value::Concrete(ConcreteValue::String(PLAINTEXT.into())),
            )]),
        )
        .with_identifier("masked-update");
        let to = resolved(
            Resource::new("mock.test.resource", "masked-update").with_attribute(
                "comment",
                Value::Deferred(DeferredValue::Secret(
                    carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                        ConcreteValue::String("rotated".into()),
                    )),
                )),
            ),
        );

        let mut plan = Plan::new();
        plan.add(Effect::Update {
            identifier: crate::fixture_applied_identifier("masked-update"),
            from: Box::new(from.clone().to_snapshot()),
            to,
            changed_attributes: vec!["comment".to_string()],
        });
        let current_states = HashMap::from([(id.clone(), Current::from_state(from))]);

        // Exercise the same collector and row builder used by CLI and TUI
        // production paths. There is deliberately no persisted state shape:
        // the desired Secret shape must still mask the provider plaintext.
        let historical = collect_historical_display_attributes(
            &plan,
            &current_states,
            &carina_state::ObservedStateFile::for_test(None),
        )
        .expect("fixture historical identities are valid");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "",
            ResourceSchema::new("mock.test.resource")
                .attribute(AttributeSchema::optional("comment", AttributeType::string()).build())
                .validate()
                .expect("display fixture schema must be valid"),
        );
        let (schemas, provider) =
            carina_core::provider::comparison_fixture_for_test(&schemas, std::iter::once(&id));
        let app = carina_tui::App::new(
            &crate::test_support::classify_fixture_plan(&plan, Some(&schemas)),
            &schemas,
            &historical,
            None,
            &provider,
            carina_core::detail_rows::DetailComparisons::Planning(
                &carina_core::references::prepare_empty_for_tests(),
            ),
            carina_core::detail_rows::OtherChanges::Present,
        )
        .expect("detail-row fixture must have an initialized provider route");
        let rendered = format!("{:?}", app.nodes[0].detail_rows);

        assert!(
            !rendered.contains(PLAINTEXT),
            "detail rows leaked: {rendered}"
        );
        assert!(
            rendered.contains("(secret)"),
            "detail rows were not masked: {rendered}"
        );
    }
}

/// Serializable `(binding, target)` pair for a `wait` declaration —
/// the value-layer half of a wait binding (carina#3085). The parser
/// `carina_core::parser::WaitBinding` is not `Serialize`/`Deserialize`
/// (pulling serde into `carina-core::parser::ast` has wider blast
/// radius than warranted), so the plan file persists this minimal
/// projection, mirroring [`UpstreamSource`]'s rationale. Converted to
/// `carina_core::binding_index::WaitAliasSpec` at apply-from-plan time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanWaitBinding {
    pub binding: carina_core::resource::AbsoluteBindingAddress,
    pub target: carina_core::resource::AbsoluteBindingAddress,
}

/// Serializable representation of an `upstream_state` declaration's
/// source directory — needed because `parser::ast::UpstreamState` is
/// not `Serialize`/`Deserialize` and pulling a `serde` derive into
/// `carina-core::parser::ast` would have wider blast radius than this
/// PR wants. Constructed once at plan time and consumed at
/// apply-from-plan time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamSource {
    pub binding: carina_core::resource::AbsoluteBindingAddress,
    pub source: std::path::PathBuf,
}

/// Typed saved-plan snapshot with an explicit ownership tag.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CurrentStateEntry {
    Managed {
        id: ResourceId,
        #[serde(with = "managed_current_serde")]
        current: SavedManagedCurrent,
    },
}

/// Current-state snapshots after every create-in-flight marker has been
/// reconciled with the locked state file. Only this type exposes a managed
/// [`Current`].
#[derive(Debug, Clone)]
pub(crate) enum ReloadedCurrentStateEntry {
    Managed {
        id: ResourceId,
        current: Box<Current>,
    },
}

#[cfg(test)]
impl ReloadedCurrentStateEntry {
    pub(crate) fn managed<P: StateValueLeaf>(id: ResourceId, state: State<P>) -> Self {
        Self::Managed {
            id,
            current: Box::new(Current::from_snapshot(state.to_snapshot())),
        }
    }

    pub(crate) fn managed_current(id: ResourceId, current: Current) -> Self {
        Self::Managed {
            id,
            current: Box::new(current),
        }
    }
}

/// A decoded saved plan that has crossed the locked-state reload boundary.
///
/// The embedded [`PlanFileContents::current_states`] has been consumed and is never
/// exposed through this type. Runtime current states live only in the sibling
/// `current_states` field below. Contents and provider evidence are stored as
/// siblings so apply-time mutation cannot make an in-memory [`PlanFile`]
/// inconsistent with its evidence.
#[derive(Debug)]
pub(crate) struct UnresolvedReloadedPlanFile {
    provider_configuration: carina_core::provider_text::SavedProviderConfiguration,
    contents: UnresolvedPlanFileContents,
    evidence: ProviderEvidence,
    current_states: Vec<ReloadedCurrentStateEntry>,
    persisted_directive_changes: Vec<PersistedDirectiveChange>,
}

#[derive(Debug, Clone)]
pub(crate) struct ReloadedPlanFile<
    V: PlanValueKind = NoPlaceholder,
    P = carina_core::saved_replay::SavedPlanReplay<V>,
> {
    provider_configuration: carina_core::provider_text::SavedProviderConfiguration<
        V,
        carina_core::provider_text::SavedInputsResolved,
    >,
    refresh_rows: carina_state::RefreshRows,
    data_source_refresh_rows: carina_state::RefreshRows,
    contents: PlanFileContents<SavedModuleSource, P, V>,
    evidence: ProviderEvidence,
    current_states: Vec<ReloadedCurrentStateEntry>,
    persisted_directive_changes: Vec<PersistedDirectiveChange>,
}

impl UnresolvedReloadedPlanFile {
    pub(crate) fn provider_configs(&self) -> &SavedProviderConfigs {
        &self.contents.provider_configs
    }

    pub(crate) fn verify_schema_fingerprints(
        &self,
        references: &PlanSchemaReferences,
        schemas: &carina_core::schema::SchemaRegistry,
    ) -> Result<(), PlanSchemaFingerprintMismatch> {
        self.evidence
            .schema_fingerprints
            .verify(references, schemas)
    }

    pub(crate) fn provider_artifacts(&self) -> &PlanProviderArtifacts {
        &self.evidence.provider_artifacts
    }

    #[cfg(test)]
    pub(crate) fn current_states(&self) -> &[ReloadedCurrentStateEntry] {
        &self.current_states
    }

    pub(crate) fn resolve_with_schemas(
        self,
        schemas: &carina_core::schema::SchemaRegistry,
    ) -> Result<ReloadedPlanFile<SnapshotLeaf>, carina_core::resource::ResolvedResourceError> {
        let Self {
            provider_configuration,
            contents,
            evidence,
            current_states,
            persisted_directive_changes,
        } = self;
        let provider_configuration = provider_configuration.resolve_with_schemas(schemas)?;
        let PlanFileContents {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config,
            plan,
            sorted_resources,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states: saved_current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
        } = contents;
        let resolve_resources = |resources: Vec<
            Resource<
                SavedModuleSource,
                SnapshotLeaf,
                carina_core::resource::AbsoluteBindingAddress,
                (),
            >,
        >| {
            resources
                .into_iter()
                .map(|resource| {
                    carina_core::resource::ResolvedResource::resolve_with_schemas(resource, schemas)
                        .map(carina_core::resource::ResolvedResource::into_inner)
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let contents = PlanFileContents {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config,
            plan: plan.resolve_for_replay(schemas)?,
            sorted_resources: resolve_resources(sorted_resources)?,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states: saved_current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
        };
        let origins = MovedOrigins::from_plan(&contents.plan);
        // A move source can share an address with a data source. Keep their
        // refresh inputs separate and apply removed claims only to managed rows.
        let managed_snapshots = current_states
            .iter()
            .map(|entry| {
                let ReloadedCurrentStateEntry::Managed { id, current } = entry;
                let origin = origins.origin_for(id);
                let key = ResolvedResourceId::try_new(origin.clone()).ok_or_else(|| {
                    carina_core::resource::ResolvedResourceError::PendingIdentity(
                        carina_core::resource::PendingResourceIdentityError::new(origin.clone()),
                    )
                })?;
                Ok((key, *current.clone()))
            })
            .collect::<Result<Vec<_>, carina_core::resource::ResolvedResourceError>>()?;
        let refresh_rows = carina_state::PreparedRows::from_snapshots(
            managed_snapshots,
            &carina_state::ResolvedRemovedClaims::from_effects(contents.plan.effects()),
        )
        .refreshable;
        let data_source_snapshots = contents
            .data_source_values
            .iter()
            .filter_map(|saved| {
                let DataSourceValue::Read(state) = &saved.value else {
                    return None;
                };
                Some(
                    ResolvedResourceId::try_new(saved.id.clone())
                        .map(|key| (key, Current::from_snapshot(*state.clone())))
                        .ok_or_else(|| {
                            carina_core::resource::ResolvedResourceError::PendingIdentity(
                                carina_core::resource::PendingResourceIdentityError::new(
                                    saved.id.clone(),
                                ),
                            )
                        }),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let data_source_refresh_rows = carina_state::PreparedRows::from_snapshots(
            data_source_snapshots,
            &carina_state::ResolvedRemovedClaims::resolve(&[], None),
        )
        .refreshable;
        Ok(ReloadedPlanFile {
            provider_configuration,
            refresh_rows,
            data_source_refresh_rows,
            contents,
            evidence,
            current_states,
            persisted_directive_changes,
        })
    }
}

impl<P> ReloadedPlanFile<NoPlaceholder, P> {
    pub(crate) fn provider_plan(&self) -> carina_core::provider::ProviderPlan {
        self.provider_configuration.provider_plan()
    }
}
impl<P> ReloadedPlanFile<SnapshotLeaf, P> {
    pub(crate) fn rehydrate_provider_configuration(
        &self,
        resources: &HashMap<ResourceId, Resource>,
        data_sources: &HashMap<ResourceId, carina_core::resource::DataSource>,
    ) -> Result<
        carina_core::provider_text::SavedProviderConfiguration<
            NoPlaceholder,
            carina_core::provider_text::SavedInputsResolved,
        >,
        carina_core::value::SecretRehydrationSiteError,
    > {
        self.provider_configuration
            .rehydrate(resources, data_sources)
    }
}
impl<V: PlanValueKind, P> ReloadedPlanFile<V, P> {
    pub(crate) fn try_map_plan<Q, E>(
        self,
        transform: impl FnOnce(P) -> Result<Q, E>,
    ) -> Result<ReloadedPlanFile<V, Q>, E> {
        let Self {
            provider_configuration,
            refresh_rows,
            data_source_refresh_rows,
            contents,
            evidence,
            current_states,
            persisted_directive_changes,
        } = self;
        let PlanFileContents {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            provider_configs,
            backend_config,
            plan,
            sorted_resources,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            unresolved_resources,
            compositions,
            data_sources,
            data_source_origins,
            data_source_values,
            current_states: saved_current_states,
            upstream_snapshot,
            upstream_sources,
            wait_bindings,
        } = contents;
        Ok(ReloadedPlanFile {
            provider_configuration,
            refresh_rows,
            data_source_refresh_rows,
            evidence,
            current_states,
            persisted_directive_changes,
            contents: PlanFileContents {
                version,
                carina_version,
                timestamp,
                source_path,
                source_identity,
                state_lineage,
                state_serial,
                provider_configs,
                backend_config,
                plan: transform(plan)?,
                sorted_resources,
                sorted_value_destroy_dependencies,
                sorted_explicit_destroy_dependencies,
                unresolved_resources,
                compositions,
                data_sources,
                data_source_origins,
                data_source_values,
                current_states: saved_current_states,
                upstream_snapshot,
                upstream_sources,
                wait_bindings,
            },
        })
    }

    pub(crate) fn refresh_rows(&self) -> &carina_state::RefreshRows {
        &self.refresh_rows
    }

    pub(crate) fn data_source_refresh_rows(&self) -> &carina_state::RefreshRows {
        &self.data_source_refresh_rows
    }

    pub(crate) fn persisted_directive_changes(&self) -> &[PersistedDirectiveChange] {
        &self.persisted_directive_changes
    }

    pub(crate) fn provider_scopes(&self) -> &RecordedProviderScopes {
        &self.evidence.provider_scopes
    }

    pub(crate) fn provider_configs(&self) -> &SavedProviderConfigs<V> {
        &self.contents.provider_configs
    }

    pub(crate) fn plan(&self) -> &P {
        &self.contents.plan
    }

    pub(crate) fn plan_mut(&mut self) -> &mut P {
        &mut self.contents.plan
    }

    pub(crate) fn sorted_resources(
        &self,
    ) -> &[Resource<SavedModuleSource, V, carina_core::resource::AbsoluteBindingAddress, ()>] {
        &self.contents.sorted_resources
    }

    pub(crate) fn sorted_value_destroy_dependencies(&self) -> &[PersistedDestroyDependencies] {
        &self.contents.sorted_value_destroy_dependencies
    }

    pub(crate) fn sorted_explicit_destroy_dependencies(&self) -> &[PersistedDestroyDependencies] {
        &self.contents.sorted_explicit_destroy_dependencies
    }

    pub(crate) fn unresolved_resources(
        &self,
    ) -> &[Resource<SavedModuleSource, V, AbsoluteBindingAddress, ()>] {
        &self.contents.unresolved_resources
    }

    pub(crate) fn compositions(&self) -> &[SavedComposition<V>] {
        &self.contents.compositions
    }

    pub(crate) fn data_sources(
        &self,
    ) -> &[carina_core::resource::DataSource<SavedModuleSource, V, AbsoluteBindingAddress, ()>]
    {
        &self.contents.data_sources
    }

    pub(crate) fn data_source_origins(
        &self,
    ) -> &[carina_core::resource::DataSource<SavedModuleSource, V, AbsoluteBindingAddress, ()>]
    {
        &self.contents.data_source_origins
    }

    pub(crate) fn data_source_values(&self) -> &[SavedDataSourceValue] {
        &self.contents.data_source_values
    }

    pub(crate) fn data_source_values_mut(&mut self) -> &mut [SavedDataSourceValue] {
        &mut self.contents.data_source_values
    }

    pub(crate) fn upstream_snapshot(&self) -> &BTreeMap<String, BTreeMap<String, Value<V>>> {
        &self.contents.upstream_snapshot
    }

    pub(crate) fn upstream_sources(&self) -> &[UpstreamSource] {
        &self.contents.upstream_sources
    }

    pub(crate) fn wait_bindings(&self) -> &[PlanWaitBinding] {
        &self.contents.wait_bindings
    }

    pub(crate) fn current_states(&self) -> &[ReloadedCurrentStateEntry] {
        &self.current_states
    }

    pub(crate) fn current_states_mut(&mut self) -> &mut [ReloadedCurrentStateEntry] {
        &mut self.current_states
    }
}

pub(crate) struct LivePlanFileValues {
    pub(crate) provider_configuration: carina_core::provider_text::SavedProviderConfiguration<
        NoPlaceholder,
        carina_core::provider_text::SavedInputsResolved,
    >,
    pub(crate) plan: carina_core::saved_replay::SavedPlanReplay,
    pub(crate) unresolved_resources: Vec<SavedResource>,
    pub(crate) compositions: Vec<SavedComposition<NoPlaceholder>>,
    pub(crate) data_source_origins: Vec<SavedDataSource>,
    pub(crate) provider_configs: SavedProviderConfigs<NoPlaceholder>,
    pub(crate) upstream_snapshot: BTreeMap<String, BTreeMap<String, Value>>,
}

impl ReloadedPlanFile<SnapshotLeaf> {
    pub(crate) fn into_live(self, values: LivePlanFileValues) -> ReloadedPlanFile {
        // Desired values are live, but historical names may still be redacted.
        // Final admission after historical verification prepares replacements.
        let Self {
            provider_configuration: _,
            refresh_rows,
            data_source_refresh_rows,
            contents,
            evidence,
            current_states,
            persisted_directive_changes,
        } = self;
        let PlanFileContents {
            version,
            carina_version,
            timestamp,
            source_path,
            source_identity,
            state_lineage,
            state_serial,
            backend_config,
            sorted_value_destroy_dependencies,
            sorted_explicit_destroy_dependencies,
            data_source_values,
            current_states: saved_current_states,
            upstream_sources,
            wait_bindings,
            provider_configs: _,
            plan: _,
            sorted_resources: _,
            unresolved_resources: _,
            compositions: _,
            data_sources: _,
            data_source_origins: _,
            upstream_snapshot: _,
        } = contents;
        let observation_plan = values
            .provider_configuration
            .bind_observation_plan(values.plan);
        ReloadedPlanFile {
            provider_configuration: values.provider_configuration.clone(),
            refresh_rows,
            data_source_refresh_rows,
            evidence,
            current_states,
            persisted_directive_changes,
            contents: PlanFileContents {
                version,
                carina_version,
                timestamp,
                source_path,
                source_identity,
                state_lineage,
                state_serial,
                backend_config,
                sorted_value_destroy_dependencies,
                sorted_explicit_destroy_dependencies,
                data_source_values,
                current_states: saved_current_states,
                upstream_sources,
                wait_bindings,
                plan: observation_plan,
                sorted_resources: values.provider_configuration.resources().to_vec(),
                unresolved_resources: values.unresolved_resources,
                compositions: values.compositions,
                data_sources: values.provider_configuration.data_sources().to_vec(),
                data_source_origins: values.data_source_origins,
                provider_configs: values.provider_configs,
                upstream_snapshot: values.upstream_snapshot,
            },
        }
    }

    pub(crate) fn into_live_without_secrets(
        self,
    ) -> Result<ReloadedPlanFile, carina_core::value::SecretRehydrationSiteError> {
        let parsed = carina_core::parser::ExpandedInferredFile::default();
        let provider_configuration = self
            .provider_configuration
            .rehydrate(&HashMap::new(), &HashMap::new())?;
        let values = LivePlanFileValues {
            provider_configuration,
            plan: self.plan().rehydrate_desired(
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                parsed.deferred_for_expressions(),
            )?,
            unresolved_resources: self
                .unresolved_resources()
                .iter()
                .map(Resource::to_value_resource)
                .collect::<Result<_, _>>()?,
            compositions: self
                .compositions()
                .iter()
                .map(|saved| {
                    carina_core::value::rehydrate_saved_composition_with_candidate(saved, None)
                })
                .collect::<Result<_, _>>()?,
            data_source_origins: self
                .data_source_origins()
                .iter()
                .map(carina_core::resource::DataSource::to_value_data_source)
                .collect::<Result<_, _>>()?,
            provider_configs: self
                .provider_configs()
                .rehydrate_secrets(self.provider_configs())?,
            upstream_snapshot: self
                .upstream_snapshot()
                .iter()
                .map(|(binding, attrs)| {
                    let attrs = attrs
                        .iter()
                        .map(|(key, value)| {
                            value
                                .to_value_at(format!("upstream_state {binding}.{key}"))
                                .map(|value| (key.clone(), value))
                        })
                        .collect::<Result<_, _>>()?;
                    Ok((binding.clone(), attrs))
                })
                .collect::<Result<_, carina_core::resource::UnavailableSecretError>>()?,
        };
        Ok(self.into_live(values))
    }
}

/// Opaque managed current-state snapshot stored in a saved plan. It never
/// exposes a [`Current`]: the consuming locked-state reload is the only
/// conversion into runtime current state.
#[derive(Debug, Clone)]
pub struct SavedManagedCurrent(SavedManagedCurrentKind);

#[derive(Debug, Clone)]
enum SavedManagedCurrentKind {
    Absent(Box<SnapshotState>),
    Present(Box<SnapshotState>),
    MissingIdentifier(Box<SnapshotState>),
    CreateInFlightMarker,
    CreateOutcomeUnknownMarker {
        started_at: carina_core::provider::Timestamp,
    },
}

enum ReloadSavedManagedCurrent {
    Snapshot(Box<Current>),
    CreateInFlightMarker,
    CreateOutcomeUnknownMarker {
        started_at: carina_core::provider::Timestamp,
    },
}

impl SavedManagedCurrent {
    pub(crate) fn from_current(current: Current) -> Self {
        let saved = match current {
            Current::Absent(state) => {
                SavedManagedCurrentKind::Absent(Box::new(state.state().clone()))
            }
            Current::Present(present) => {
                let mut state = present.state().clone();
                state.identifier = Some(present.identifier().as_str().to_owned());
                SavedManagedCurrentKind::Present(Box::new(state))
            }
            Current::CreateInFlight(_pending) => SavedManagedCurrentKind::CreateInFlightMarker,
            Current::CreateOutcomeUnknown(unknown) => {
                SavedManagedCurrentKind::CreateOutcomeUnknownMarker {
                    started_at: unknown.started_at().clone(),
                }
            }
            Current::MissingIdentifier(state) => {
                SavedManagedCurrentKind::MissingIdentifier(Box::new(state.state().clone()))
            }
        };
        Self(saved)
    }

    fn planned_in_flight(&self) -> bool {
        matches!(self.0, SavedManagedCurrentKind::CreateInFlightMarker)
    }

    fn planned_outcome_unknown_started_at(&self) -> Option<&carina_core::provider::Timestamp> {
        match &self.0 {
            SavedManagedCurrentKind::CreateOutcomeUnknownMarker { started_at } => Some(started_at),
            SavedManagedCurrentKind::Absent(_)
            | SavedManagedCurrentKind::Present(_)
            | SavedManagedCurrentKind::MissingIdentifier(_)
            | SavedManagedCurrentKind::CreateInFlightMarker => None,
        }
    }

    fn into_reload_kind(self) -> ReloadSavedManagedCurrent {
        match self.0 {
            SavedManagedCurrentKind::Absent(state)
            | SavedManagedCurrentKind::Present(state)
            | SavedManagedCurrentKind::MissingIdentifier(state) => {
                ReloadSavedManagedCurrent::Snapshot(Box::new(Current::from_snapshot(*state)))
            }
            SavedManagedCurrentKind::CreateInFlightMarker => {
                ReloadSavedManagedCurrent::CreateInFlightMarker
            }
            SavedManagedCurrentKind::CreateOutcomeUnknownMarker { started_at } => {
                ReloadSavedManagedCurrent::CreateOutcomeUnknownMarker { started_at }
            }
        }
    }

    fn contains_redacted_secret(
        &self,
        state_contains: impl FnOnce(&SnapshotState) -> bool,
    ) -> bool {
        match &self.0 {
            SavedManagedCurrentKind::Absent(state)
            | SavedManagedCurrentKind::Present(state)
            | SavedManagedCurrentKind::MissingIdentifier(state) => state_contains(state),
            SavedManagedCurrentKind::CreateInFlightMarker => false,
            SavedManagedCurrentKind::CreateOutcomeUnknownMarker { .. } => false,
        }
    }

    fn nested_id(&self) -> Option<&ResourceId> {
        match &self.0 {
            SavedManagedCurrentKind::Absent(state)
            | SavedManagedCurrentKind::Present(state)
            | SavedManagedCurrentKind::MissingIdentifier(state) => Some(&state.id),
            SavedManagedCurrentKind::CreateInFlightMarker => None,
            SavedManagedCurrentKind::CreateOutcomeUnknownMarker { .. } => None,
        }
    }

    #[cfg(test)]
    fn create_in_flight_marker() -> Self {
        Self(SavedManagedCurrentKind::CreateInFlightMarker)
    }
}

mod managed_current_serde {
    use super::{SavedManagedCurrent, SavedManagedCurrentKind};
    use carina_core::resource::{Current, SnapshotState};
    use serde::de::Error as _;
    use serde::ser::SerializeStruct as _;
    use serde::{Deserialize, Deserializer, Serializer};

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<SnapshotState>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at: Option<carina_core::provider::Timestamp>,
    }

    pub fn serialize<S>(current: &SavedManagedCurrent, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut wire = serializer.serialize_struct("Current", 3)?;
        match &current.0 {
            SavedManagedCurrentKind::CreateInFlightMarker => {
                wire.serialize_field("status", "create_in_flight")?;
            }
            SavedManagedCurrentKind::CreateOutcomeUnknownMarker { started_at } => {
                wire.serialize_field("status", "create_outcome_unknown")?;
                wire.serialize_field("started_at", started_at)?;
            }
            SavedManagedCurrentKind::Absent(state) => {
                wire.serialize_field("status", "absent")?;
                wire.serialize_field("state", state)?;
            }
            SavedManagedCurrentKind::Present(state) => {
                wire.serialize_field("status", "present")?;
                wire.serialize_field("state", state)?;
            }
            SavedManagedCurrentKind::MissingIdentifier(state) => {
                wire.serialize_field("status", "missing_identifier")?;
                wire.serialize_field("state", state)?;
            }
        }
        wire.end()
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<SavedManagedCurrent, D::Error>
    where
        D: Deserializer<'de>,
    {
        let Wire {
            status,
            state,
            started_at,
        } = Wire::deserialize(deserializer)?;
        if status == "create_in_flight" {
            if state.is_some() || started_at.is_some() {
                return Err(D::Error::custom(
                    "create-in-flight saved-plan markers must not contain state, a timestamp, or a provider token",
                ));
            }
            return Ok(SavedManagedCurrent(
                SavedManagedCurrentKind::CreateInFlightMarker,
            ));
        }
        if status == "create_outcome_unknown" {
            if state.is_some() {
                return Err(D::Error::custom(
                    "create-outcome-unknown saved-plan markers must not contain state or a provider token",
                ));
            }
            let started_at = started_at.ok_or_else(|| {
                D::Error::custom(
                    "create-outcome-unknown saved-plan markers require a started_at timestamp",
                )
            })?;
            return Ok(SavedManagedCurrent(
                SavedManagedCurrentKind::CreateOutcomeUnknownMarker { started_at },
            ));
        }
        if started_at.is_some() {
            return Err(D::Error::custom(format!(
                "managed current-state tag {status:?} must not contain started_at"
            )));
        }
        let state = state.ok_or_else(|| {
            D::Error::custom(format!(
                "managed current-state tag {status:?} requires a state payload"
            ))
        })?;
        let current = Current::from_snapshot(state);
        let classified_status = match &current {
            Current::Absent(_state) => "absent",
            Current::Present(_present) => "present",
            Current::CreateInFlight(_pending) => {
                return Err(D::Error::custom(
                    "saved-plan state payload cannot construct an in-flight create",
                ));
            }
            Current::CreateOutcomeUnknown(_unknown) => {
                return Err(D::Error::custom(
                    "saved-plan state payload cannot construct an outcome-unknown create",
                ));
            }
            Current::MissingIdentifier(_state) => "missing_identifier",
        };
        if status != classified_status {
            return Err(D::Error::custom(format!(
                "managed current-state tag {status:?} does not match classified state {classified_status:?}"
            )));
        }
        Ok(SavedManagedCurrent::from_current(current))
    }
}

#[cfg(test)]
mod managed_current_serde_tests {
    use super::SavedBackendConfig;
    use super::{
        CurrentStateEntry, PlanFile, PlanFileContents, ReloadSavedManagedCurrent,
        ReloadedCurrentStateEntry, SavedManagedCurrent, SavedManagedCurrentKind,
    };
    use carina_core::effect::UnresolvedSavedEffect;
    use carina_core::provider::{AppliedIdentifier, ProviderError, Sent, UnknownCreateOutcome};
    use carina_core::resource::{
        Current, ResolvedResource, Resource, ResourceId, State, fixture_present_current,
    };
    use carina_state::{ResourceState, StateFile};

    fn resolved(resource: Resource) -> ResolvedResource {
        ResolvedResource::collect_resolved([resource])
            .expect("fixture identity resolves")
            .remove(0)
    }

    fn reload_error_text(
        error: &crate::error::LockedStateReloadError,
        project_dir: &std::path::Path,
    ) -> String {
        error.display_with_project_dir(project_dir).to_string()
    }

    fn plan_file_with_current(id: ResourceId, current: SavedManagedCurrent) -> PlanFile {
        PlanFileContents {
            version: PlanFile::CURRENT_VERSION,
            carina_version: "test".to_string(),
            timestamp: "2026-10-23T08:00:00Z".to_string(),
            source_path: carina_core::paths::PersistedPath::new("test.crn").unwrap(),
            source_identity: carina_core::paths::CanonicalPath::new(".").unwrap(),
            state_lineage: None,
            state_serial: None,
            provider_configs: serde_json::from_value(serde_json::json!([]))
                .expect("empty saved provider configs"),
            backend_config: SavedBackendConfig::default(),
            plan: (carina_core::plan::Plan::new()).to_snapshot(),
            sorted_resources: Vec::new(),
            sorted_value_destroy_dependencies: Vec::new(),
            sorted_explicit_destroy_dependencies: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: Vec::new(),
            data_source_origins: Vec::new(),
            data_source_values: Vec::new(),
            current_states: vec![CurrentStateEntry::Managed { id, current }],
            upstream_snapshot: Default::default(),
            upstream_sources: Vec::new(),
            wait_bindings: Vec::new(),
        }
        .record_for_test(
            &crate::wiring::ValidatedConfig::from_factories_for_test(
                &crate::test_support::TestCommandRuntime::new(),
                (),
                Vec::new(),
                &[],
            ),
            Vec::new(),
        )
        .expect("test plan provider evidence must be valid")
    }

    fn unknown_outcome(id: ResourceId) -> UnknownCreateOutcome {
        crate::fixture_unknown_create_outcome(&id, ProviderError::api_error("guest trapped"))
    }

    #[test]
    fn saved_plan_unknown_marker_round_trips_and_rejects_status_changes() {
        let resource = resolved(Resource::with_provider(
            "mock",
            "test.Resource",
            "unknown",
            None,
        ));
        let id = resource.id.clone();
        let unknown = unknown_outcome(id.clone());
        let entry = CurrentStateEntry::Managed {
            id: id.clone(),
            current: SavedManagedCurrent::from_current(Current::create_outcome_unknown(
                unknown.clone(),
            )),
        };
        let encoded = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            encoded["current"]["status"],
            serde_json::json!("create_outcome_unknown")
        );
        assert_eq!(
            encoded["current"]["started_at"],
            serde_json::json!(unknown.started_at().as_str())
        );
        assert!(encoded["current"].get("state").is_none());

        let row = ResourceState::from_unknown_create_outcome(
            &resource,
            &unknown,
            None,
            None,
            &carina_core::differ::exact_comparison_context_for_tests(),
        );
        let mut locked = StateFile::new();
        locked.upsert_resource(row).unwrap();

        let exact = plan_file_with_current(
            id.clone(),
            SavedManagedCurrent::from_current(Current::create_outcome_unknown(unknown.clone())),
        )
        .decode_for_test()
        .reload_in_flight_from_locked_state(Some(&locked))
        .expect("an unchanged outcome-unknown marker must reload under the lock");
        let ReloadedCurrentStateEntry::Managed {
            id: exact_id,
            current: exact_current,
        } = exact
            .current_states()
            .first()
            .expect("reloaded outcome-unknown current state");
        assert_eq!(exact_id, &id);
        assert!(matches!(
            exact_current.as_ref(),
            Current::CreateOutcomeUnknown(reloaded) if reloaded == &unknown
        ));

        let appeared = plan_file_with_current(
            id.clone(),
            SavedManagedCurrent::from_current(Current::absent(id.clone())),
        )
        .decode_for_test()
        .reload_in_flight_from_locked_state(Some(&locked))
        .expect_err("an unknown row appearing after planning must invalidate the plan");
        let appeared = reload_error_text(&appeared, std::path::Path::new("infra/production"));
        assert!(appeared.contains("the create may have reached the cloud"));
        assert!(
            appeared.contains("carina state forget mock.test.Resource unknown infra/production")
        );

        let disappeared = plan_file_with_current(
            id,
            SavedManagedCurrent::from_current(Current::create_outcome_unknown(unknown)),
        )
        .decode_for_test()
        .reload_in_flight_from_locked_state(None)
        .expect_err("an unknown row disappearing after planning must invalidate the plan");
        assert!(
            reload_error_text(&disappeared, std::path::Path::new("."))
                .contains("status or timestamp changed")
        );
    }

    #[test]
    fn present_round_trip_uses_typed_identifier_when_raw_identifier_differs() {
        let id = ResourceId::with_provider_identity("aws", "s3.Bucket", "logs", None);
        let raw = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            std::collections::BTreeMap::new(),
        )
        .with_identifier("raw-provider-identifier");
        let typed = AppliedIdentifier::new("typed-provider-identifier")
            .expect("fixture identifier is non-empty");
        let entry = CurrentStateEntry::Managed {
            id: id.clone(),
            current: SavedManagedCurrent::from_current(fixture_present_current(raw, typed)),
        };

        let encoded = serde_json::to_value(entry).expect("managed current serializes");
        assert_eq!(
            encoded["current"]["state"]["identifier"],
            serde_json::json!("typed-provider-identifier"),
            "the typed Present identifier must be authoritative on disk",
        );

        let decoded: CurrentStateEntry =
            serde_json::from_value(encoded).expect("managed current round-trips");
        match decoded {
            CurrentStateEntry::Managed {
                id: decoded_id,
                current,
            } => {
                assert_eq!(decoded_id, id);
                let ReloadSavedManagedCurrent::Snapshot(current) = current.into_reload_kind()
                else {
                    panic!("Present serialized as an in-flight marker")
                };
                match *current {
                    Current::Present(present) => {
                        assert_eq!(present.identifier().as_str(), "typed-provider-identifier");
                        assert_eq!(
                            present.state().identifier.as_deref(),
                            Some("typed-provider-identifier"),
                        );
                    }
                    Current::Absent(state) => {
                        panic!("Present serialized as Absent: {state:?}")
                    }
                    Current::CreateInFlight(pending) => {
                        panic!("Present serialized as in flight: {pending:?}")
                    }
                    Current::CreateOutcomeUnknown(unknown) => {
                        panic!("Present serialized as outcome unknown: {unknown:?}")
                    }
                    Current::MissingIdentifier(state) => {
                        panic!("Present serialized without an identifier: {state:?}")
                    }
                }
            }
        }
    }

    #[test]
    fn saved_plan_rejects_in_flight_status_change_in_both_directions() {
        let resource = resolved(Resource::with_provider(
            "mock",
            "test.Resource",
            "pending",
            None,
        ));
        let id = resource.id.clone();
        let pending = crate::fixture_in_flight_create(
            &id,
            "state-owned-token",
            None,
            Sent::AllRequestAttributes,
        );
        let row = ResourceState::from_in_flight(
            &resource,
            &pending,
            None,
            None,
            None,
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("in-flight fixture must encode");
        let mut locked_in_flight = StateFile::new();
        locked_in_flight
            .upsert_resource(row)
            .expect("state fixture must be valid");

        let planned_absent = plan_file_with_current(
            id.clone(),
            SavedManagedCurrent::from_current(Current::absent(id.clone())),
        );
        let became_in_flight = planned_absent
            .decode_for_test()
            .reload_in_flight_from_locked_state(Some(&locked_in_flight))
            .expect_err("absent to in-flight must invalidate the saved plan");
        let became_in_flight = reload_error_text(&became_in_flight, std::path::Path::new("."));
        assert!(
            became_in_flight.contains("false to true"),
            "{became_in_flight}"
        );

        let planned_in_flight =
            plan_file_with_current(id, SavedManagedCurrent::create_in_flight_marker());
        let ended = planned_in_flight
            .decode_for_test()
            .reload_in_flight_from_locked_state(None)
            .expect_err("in-flight to absent must invalidate the saved plan");
        let ended = reload_error_text(&ended, std::path::Path::new("."));
        assert!(ended.contains("true to false"), "{ended}");
    }

    #[test]
    fn saved_plan_rejects_new_in_flight_address_missing_from_snapshot() {
        let planned_id =
            ResourceId::with_provider_identity("mock", "test.Resource", "planned", None);
        let unexpected_resource = resolved(Resource::with_provider(
            "mock",
            "test.Resource",
            "unexpected",
            None,
        ));
        let unexpected_id = unexpected_resource.id.clone();
        let pending = crate::fixture_in_flight_create(
            &unexpected_id,
            "state-owned-token",
            None,
            Sent::AllRequestAttributes,
        );
        let row = ResourceState::from_in_flight(
            &unexpected_resource,
            &pending,
            None,
            None,
            None,
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("in-flight fixture must encode");
        let mut locked = StateFile::new();
        locked
            .upsert_resource(row)
            .expect("state fixture must be valid");
        let plan = plan_file_with_current(
            planned_id.clone(),
            SavedManagedCurrent::from_current(Current::absent(planned_id)),
        );

        let error = plan
            .decode_for_test()
            .reload_in_flight_from_locked_state(Some(&locked))
            .expect_err("a new in-flight address must invalidate the saved plan");
        let error = reload_error_text(&error, std::path::Path::new("."));
        assert!(error.contains(&unexpected_id.to_string()), "{error}");
        assert!(error.contains("false to true"), "{error}");
    }

    #[test]
    fn saved_plan_reloads_moved_in_flight_row_from_its_source_address() {
        use carina_core::resource::ResolvedResourceId;

        let source = ResourceId::with_provider_identity("mock", "test.Resource", "source", None);
        let destination =
            ResourceId::with_provider_identity("mock", "test.Resource", "destination", None);
        let source_resource = resolved(Resource::from_id(source.clone()));
        let pending = crate::fixture_in_flight_create(
            &source,
            "state-owned-token",
            None,
            Sent::AllRequestAttributes,
        );
        let row = ResourceState::from_in_flight(
            &source_resource,
            &pending,
            None,
            None,
            None,
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("in-flight fixture must encode");
        let mut locked = StateFile::new();
        locked
            .upsert_resource(row)
            .expect("state fixture must be valid");
        let mut contents = plan_file_with_current(
            destination.clone(),
            SavedManagedCurrent::create_in_flight_marker(),
        )
        .into_contents();
        contents.plan.add_for_test(UnresolvedSavedEffect::Move {
            from: ResolvedResourceId::new(source),
            to: ResolvedResourceId::new(destination.clone()),
            origin: None,
        });
        let plan = contents
            .record_for_test(
                &crate::wiring::ValidatedConfig::from_factories_for_test(
                    &crate::test_support::TestCommandRuntime::new(),
                    (),
                    Vec::new(),
                    &[],
                ),
                Vec::new(),
            )
            .expect("test plan provider evidence must be valid");

        let plan = plan
            .decode_for_test()
            .reload_in_flight_from_locked_state(Some(&locked))
            .expect("a moved continuation must reload from its source row");
        let ReloadedCurrentStateEntry::Managed { id, current } = plan
            .current_states()
            .first()
            .expect("moved continuation current state");
        assert_eq!(id, &destination);
        let Current::CreateInFlight(pending) = current.as_ref() else {
            panic!("moved marker must reload the state-owned continuation");
        };
        assert_eq!(pending.id(), &destination);
        assert_eq!(
            pending.token().expose_for_provider_call(),
            "state-owned-token"
        );
    }

    #[test]
    fn saved_plan_reloads_moved_outcome_unknown_row_from_its_source_address() {
        use carina_core::resource::ResolvedResourceId;

        let source = ResourceId::with_provider_identity("mock", "test.Resource", "source", None);
        let destination =
            ResourceId::with_provider_identity("mock", "test.Resource", "destination", None);
        let source_resource = resolved(Resource::from_id(source.clone()));
        let unknown = unknown_outcome(source.clone());
        let started_at = unknown.started_at().clone();
        let row = ResourceState::from_unknown_create_outcome(
            &source_resource,
            &unknown,
            None,
            None,
            &carina_core::differ::exact_comparison_context_for_tests(),
        );
        let mut locked = StateFile::new();
        locked
            .upsert_resource(row)
            .expect("outcome-unknown state fixture must be valid");
        let mut contents = plan_file_with_current(
            destination.clone(),
            SavedManagedCurrent(SavedManagedCurrentKind::CreateOutcomeUnknownMarker {
                started_at: started_at.clone(),
            }),
        )
        .into_contents();
        contents.plan.add_for_test(UnresolvedSavedEffect::Move {
            from: ResolvedResourceId::new(source),
            to: ResolvedResourceId::new(destination.clone()),
            origin: None,
        });
        let plan = contents
            .record_for_test(
                &crate::wiring::ValidatedConfig::from_factories_for_test(
                    &crate::test_support::TestCommandRuntime::new(),
                    (),
                    Vec::new(),
                    &[],
                ),
                Vec::new(),
            )
            .expect("test plan provider evidence must be valid");

        let reloaded = plan
            .decode_for_test()
            .reload_in_flight_from_locked_state(Some(&locked))
            .expect("a moved outcome-unknown marker must reload from its source row");
        let ReloadedCurrentStateEntry::Managed { id, current } = reloaded
            .current_states()
            .first()
            .expect("moved outcome-unknown current state");
        assert_eq!(id, &destination);
        let Current::CreateOutcomeUnknown(unknown) = current.as_ref() else {
            panic!("moved marker must reload the state-owned unknown outcome")
        };
        assert_eq!(unknown.id(), &destination);
        assert_eq!(unknown.started_at(), &started_at);
    }
}

impl CurrentStateEntry {
    #[cfg(any(test, feature = "test-utils"))]
    pub fn managed<P: StateValueLeaf>(id: ResourceId, state: State<P>) -> Self {
        Self::Managed {
            id,
            current: SavedManagedCurrent::from_current(Current::from_snapshot(state.to_snapshot())),
        }
    }

    pub fn id(&self) -> &ResourceId {
        match self {
            Self::Managed {
                id,
                current: _current,
            } => id,
        }
    }
}

#[derive(Debug)]
pub(crate) enum PlanSaveError {
    Serialization(carina_core::value::SerializationError),
    CompositionSourceIdentity(carina_core::resource::CompositionSourceIdentityError),
    ProviderEvidence(ProviderEvidenceError),
}

impl From<carina_core::value::SerializationError> for PlanSaveError {
    fn from(error: carina_core::value::SerializationError) -> Self {
        Self::Serialization(error)
    }
}

impl From<ProviderEvidenceError> for PlanSaveError {
    fn from(error: ProviderEvidenceError) -> Self {
        Self::ProviderEvidence(error)
    }
}

impl From<carina_core::resource::CompositionSourceIdentityError> for PlanSaveError {
    fn from(error: carina_core::resource::CompositionSourceIdentityError) -> Self {
        Self::CompositionSourceIdentity(error)
    }
}

impl std::fmt::Display for PlanSaveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Serialization(error) => error.fmt(formatter),
            Self::CompositionSourceIdentity(error) => error.fmt(formatter),
            Self::ProviderEvidence(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for PlanSaveError {}

fn build_plan_file<E>(
    path: &ResolvedPath,
    provider_configs: &ResolvedProviderConfigs,
    backend_config: SavedBackendConfig,
    state_file: &Option<StateFile>,
    directive_changes: Vec<PersistedDirectiveChange>,
    validated_plan: &ValidatedConfig<crate::wiring::ExpandedPlanContext<E>>,
    checked: &carina_core::input_rules::InputCheckedPlan,
) -> Result<PlanFile, PlanSaveError> {
    let ctx = validated_plan.resources();
    let parsed = ctx.parsed();
    build_plan_file_contents(
        path,
        parsed,
        provider_configs,
        backend_config,
        state_file,
        ctx,
        checked,
    )?
    .record(validated_plan, directive_changes)
    .map_err(PlanSaveError::from)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_plan_file_from_parts<E, R>(
    path: &ResolvedPath,
    parsed: &carina_core::parser::ExpandedFile<E>,
    provider_configs: &ResolvedProviderConfigs,
    backend_config: SavedBackendConfig,
    state_file: &Option<StateFile>,
    ctx: &crate::wiring::PlanContext,
    validated_config: &ValidatedConfig<R>,
) -> Result<PlanFile, PlanSaveError> {
    let directive_changes = persisted_directive_changes(
        state_file.as_ref(),
        &ctx.sorted_resources,
        ctx.plan.as_plan(),
    );
    build_plan_file_contents(
        path,
        parsed,
        provider_configs,
        backend_config,
        state_file,
        ctx,
        match &ctx.plan {
            crate::wiring::PlanOutcome::Planned(plan) => plan.checked(),
            crate::wiring::PlanOutcome::Diagnostics(_) => panic!("cannot save a diagnostic plan"),
        },
    )?
    .contents
    .record_for_test(validated_config, directive_changes)
    .map_err(PlanSaveError::from)
}

#[allow(clippy::too_many_arguments)]
fn build_plan_file_contents<E>(
    path: &ResolvedPath,
    parsed: &carina_core::parser::ExpandedFile<E>,
    provider_configs: &ResolvedProviderConfigs,
    backend_config: SavedBackendConfig,
    state_file: &Option<StateFile>,
    ctx: &crate::wiring::PlanContext,
    checked: &carina_core::input_rules::InputCheckedPlan,
) -> Result<CheckedPlanFileContents, PlanSaveError> {
    assert_eq!(
        ctx.data_sources.len(),
        parsed.data_sources.len(),
        "plan data sources must stay paired with their authored origins"
    );
    assert_eq!(
        ctx.unresolved_resources.len(),
        ctx.sorted_resources.len(),
        "plan resources must stay paired with their authored origins"
    );
    let source = path.clone();
    let source_path = source.persisted_path().clone();
    let source_identity = source.identity();
    let mut composition_source_identities = CompositionSourceIdentityResolver::new(&source)?;

    let provider_configs = SavedProviderConfigs::from(provider_configs).redact_secrets()?;
    for (binding, attributes) in &ctx.upstream_snapshot {
        for (key, value) in attributes.iter() {
            // Export validation rejects secret-valued exports before an
            // upstream state snapshot can be produced. Keep this guard for
            // malformed/tampered in-memory input.
            carina_core::value::reject_secret_in_saved_plan_field(
                value,
                format!("upstream_state {binding}.{key}"),
            )?;
        }
    }
    let upstream_snapshot = ctx
        .upstream_snapshot
        .iter()
        .map(|(binding, attributes)| {
            (
                binding.clone(),
                attributes
                    .iter()
                    .map(|(key, value)| (key.clone(), value.to_snapshot()))
                    .collect(),
            )
        })
        .collect();
    let persisted_resources = state_file.as_ref().map(|state_file| {
        state_file
            .resources()
            .iter()
            .map(|resource| {
                (
                    (
                        resource.provider.as_str(),
                        resource.resource_type.as_str(),
                        resource.identity.as_str(),
                        resource.directives.provider_instance.as_deref(),
                    ),
                    resource,
                )
            })
            .collect::<PersistedResourceLookup<'_>>()
    });
    let moved_origins = MovedOrigins::from_plan(ctx.plan.as_plan());
    let observations = ctx.protected_observations()?;
    let protected_managed_states = observations.managed();
    let redacted_managed_states = protected_managed_states
        .iter()
        .map(|(id, observation)| observation.snapshot().map(|state| (id.clone(), state)))
        .collect::<Result<HashMap<_, _>, _>>()?;
    let redacted_managed_current = ctx
        .managed_current
        .iter()
        .map(|(id, current)| {
            let mut current = current.clone();
            if let Some(state) = redacted_managed_states.get(id)
                && let Some(attributes) = current.attributes_mut()
            {
                *attributes = state.attributes.clone();
            }
            (id.clone(), current)
        })
        .collect::<HashMap<_, _>>();
    let redacted_data_source_states = observations
        .reads()
        .iter()
        .map(|(id, observation)| observation.snapshot().map(|state| (id.clone(), state)))
        .collect::<Result<HashMap<_, _>, carina_core::value::SerializationError>>()?;
    let redacted_sorted_resources = ctx
        .sorted_resources
        .iter()
        .map(|resource| {
            let persisted = persisted_resource_for_plan_address(
                persisted_resources.as_ref(),
                &moved_origins,
                &resource.id,
            );
            match persisted {
                Some(persisted) => match persisted.persisted_attributes() {
                    Some(attributes) => {
                        redact_secrets_in_resource_reusing_persisted_hashes(resource, attributes)
                    }
                    None => redact_secrets_in_resource(resource),
                },
                None => redact_secrets_in_resource(resource),
            }
        })
        .collect::<Result<Vec<_>, carina_core::value::SerializationError>>()?;
    let redacted_desired_resources: HashMap<
        ResourceId,
        Resource<ModuleSource, SnapshotLeaf, carina_core::resource::AbsoluteBindingAddress, ()>,
    > = redacted_sorted_resources
        .iter()
        .map(|resource| (resource.id.clone(), resource.clone()))
        .collect();

    let recorded = checked.record_snapshot(&redacted_desired_resources, &observations)?;
    let wire_plan = recorded.into_wire();

    let contents = PlanFileContents::<ModuleSource, UnresolvedSavedPlan> {
        version: PlanFile::CURRENT_VERSION,
        carina_version: env!("CARGO_PKG_VERSION").to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        source_path,
        source_identity,
        state_lineage: state_file.as_ref().map(|s| s.lineage.clone()),
        state_serial: state_file.as_ref().map(|s| s.serial),
        provider_configs,
        backend_config,
        plan: wire_plan,
        sorted_resources: redacted_sorted_resources,
        sorted_value_destroy_dependencies: ctx
            .sorted_resources
            .iter()
            .map(|resource| resource.persisted_value_destroy_dependencies().clone())
            .collect(),
        sorted_explicit_destroy_dependencies: ctx
            .sorted_resources
            .iter()
            .map(|resource| resource.persisted_explicit_destroy_dependencies().clone())
            .collect(),
        unresolved_resources: ctx
            .unresolved_resources
            .iter()
            .zip(&ctx.sorted_resources)
            .map(|(source, evaluated)| {
                redact_secrets_in_resource_using_evaluated(source.as_resource(), evaluated)
            })
            .collect::<Result<Vec<_>, _>>()?,
        compositions: ctx
            .compositions
            .iter()
            .map(|composition| {
                carina_core::value::redact_secrets_in_live_composition(composition)?
                    .into_saved_with_resolver(&mut composition_source_identities)
                    .map_err(PlanSaveError::from)
            })
            .collect::<Result<Vec<_>, PlanSaveError>>()?,
        data_sources: ctx
            .data_sources
            .iter()
            .map(|data_source| {
                carina_core::value::redact_secrets_in_data_source(data_source)
                    .map(|snapshot| snapshot.into_value_snapshot())
            })
            .collect::<Result<Vec<_>, _>>()?,
        data_source_origins: ctx
            .data_sources
            .iter()
            .zip(&parsed.data_sources)
            .map(|(resolved, authored)| {
                let mut authored = authored.clone();
                authored.id = resolved.id.clone();
                carina_core::value::redact_secrets_in_data_source_using_evaluated(
                    &authored, resolved,
                )
                .map(|snapshot| snapshot.into_value_snapshot())
            })
            .collect::<Result<Vec<_>, _>>()?,
        data_source_values: ctx
            .data_source_values
            .iter()
            .map(|(data_source, value)| SavedDataSourceValue {
                id: data_source.id.clone(),
                value: match value {
                    DataSourceValue::Read(_) => {
                        DataSourceValue::read(redacted_data_source_states[&data_source.id].clone())
                    }
                    DataSourceValue::DeferredToApply(unresolved) => {
                        DataSourceValue::deferred_to_apply(unresolved.clone())
                    }
                    DataSourceValue::BlockedByPlanError => DataSourceValue::blocked_by_plan_error(),
                },
            })
            .collect(),
        current_states: {
            let mut current_states = ctx
                .managed_current
                .keys()
                .map(|id| CurrentStateEntry::Managed {
                    id: id.clone(),
                    current: SavedManagedCurrent::from_current(
                        redacted_managed_current[id].clone(),
                    ),
                })
                .collect::<Vec<_>>();
            current_states.sort_by(|left, right| {
                let left = left.id();
                let right = right.id();
                (
                    left.provider.as_str(),
                    left.resource_type.as_str(),
                    left.identity_str(),
                    left.provider_instance.as_deref(),
                )
                    .cmp(&(
                        right.provider.as_str(),
                        right.resource_type.as_str(),
                        right.identity_str(),
                        right.provider_instance.as_deref(),
                    ))
            });
            current_states
        },
        upstream_snapshot,
        upstream_sources: parsed
            .upstream_states
            .iter()
            .map(|us| UpstreamSource {
                binding: us.binding.clone(),
                source: us.source.clone(),
            })
            .collect(),
        wait_bindings: parsed
            .wait_bindings
            .iter()
            .map(|wb| PlanWaitBinding {
                binding: wb.binding.clone(),
                target: wb.target.clone(),
            })
            .collect(),
    };
    Ok(CheckedPlanFileContents {
        contents: contents.into(),
    })
}

/// Preserve typed plan-save failures at the CLI boundary.
fn map_plan_save_error(error: PlanSaveError) -> AppError {
    match error {
        PlanSaveError::Serialization(error) => AppError::from(error),
        PlanSaveError::CompositionSourceIdentity(error) => AppError::from(error),
        PlanSaveError::ProviderEvidence(error) => {
            AppError::Config(format!("Cannot save plan: {error}"))
        }
    }
}

/// A point-in-time fingerprint of the state file captured immediately
/// after `plan` first reads state (T0). `plan` takes no state lock
/// (issue #3111: a lock on a read-only operation is overkill and would
/// serialize concurrent `plan`s), so a concurrent `apply`/`destroy`
/// can mutate state between this snapshot and when the plan is
/// displayed. Comparing this snapshot against a re-read at T1 lets
/// `plan` warn that its output may be stale (TOCTOU drift detection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StateSnapshot {
    /// `StateFile::serial` — monotonically increasing per state write.
    serial: u64,
    /// `StateFile::lineage` — changes only if the state was recreated
    /// from scratch (e.g. a destroy + fresh apply, or `state` surgery).
    lineage: String,
}

impl StateSnapshot {
    /// Capture the snapshot from the state read at T0. `None` when no
    /// state exists yet (first-ever plan): there is nothing a
    /// concurrent writer could make stale, so drift detection is moot.
    pub(crate) fn capture(state: Option<&StateFile>) -> Option<Self> {
        state.map(|s| Self {
            serial: s.serial,
            lineage: s.lineage.clone(),
        })
    }
}

/// How the state changed between the T0 snapshot and the T1 re-read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StateDrift {
    /// Same lineage, higher serial: a concurrent `apply`/`destroy`
    /// wrote state while this `plan` was computing its diff.
    SerialAdvanced { from: u64, to: u64 },
    /// Lineage changed: the state was recreated entirely (destroy +
    /// fresh apply, or `carina state` surgery) under this `plan`.
    LineageChanged { from: String, to: String },
    /// State existed at T0 but is gone at T1 (deleted concurrently).
    StateRemoved,
}

impl StateDrift {
    /// User-facing warning line explaining the plan may be stale.
    pub(crate) fn warning(&self, project_dir: &Path) -> String {
        let detail = match self {
            StateDrift::SerialAdvanced { from, to } => {
                format!("state serial advanced {from} -> {to}")
            }
            StateDrift::LineageChanged { from, to } => {
                format!("state lineage changed {from} -> {to}")
            }
            StateDrift::StateRemoved => "state was removed".to_string(),
        };
        format!(
            "Warning: state changed during plan ({detail}); a concurrent \
             apply/destroy ran while this plan was being computed. The \
             plan output may be stale — re-run `{}`.",
            ProjectCommand::new("plan", project_dir)
        )
    }
}

/// Compare the T0 snapshot against the state re-read at T1 (just
/// before plan display) and classify any drift.
///
/// `before` is `None` only when no state existed at T0, in which case
/// nothing could have gone stale — return `None`. A lineage change is
/// reported in preference to a serial change because it is the
/// stronger signal (the entire state was replaced).
pub(crate) fn detect_state_drift(
    before: Option<&StateSnapshot>,
    after: Option<&StateFile>,
) -> Option<StateDrift> {
    let before = before?;
    match after {
        None => Some(StateDrift::StateRemoved),
        Some(after) => {
            if after.lineage != before.lineage {
                Some(StateDrift::LineageChanged {
                    from: before.lineage.clone(),
                    to: after.lineage.clone(),
                })
            } else if after.serial != before.serial {
                Some(StateDrift::SerialAdvanced {
                    from: before.serial,
                    to: after.serial,
                })
            } else {
                None
            }
        }
    }
}

fn plan_s3_storage_bootstrap(
    storage: S3BootstrapInfo,
    has_bucket_resource: bool,
    use_locked_backend: bool,
) -> Result<Option<S3BootstrapInfo>, AppError> {
    if use_locked_backend {
        return Err(AppError::Config(
            "Locked backend recorded in carina-backend.lock no longer exists. \
             Restore the old state backend or revert backend.crn to match the lock before \
             planning this migration."
                .to_string(),
        ));
    }
    if has_bucket_resource {
        return Ok(None);
    }
    storage
        .check_auto_create()
        .map_err(|disabled| AppError::Config(disabled.to_string()))?;
    Ok(Some(storage))
}

/// Gate plan's state read on readiness before resolving operation providers.
async fn load_plan_storage(
    readiness: StorageReadinessStatus,
    read_state: impl std::future::Future<
        Output = carina_state::BackendResult<(
            Option<carina_state::StateFile>,
            carina_state::ObservationStateAuthority,
        )>,
    >,
    resources: &[Resource],
    use_locked_backend: bool,
) -> Result<(carina_state::ObservedStateFile, Option<S3BootstrapInfo>), AppError> {
    let (state_file, state_bucket_bootstrap) = match readiness {
        StorageReadinessStatus::Ready => {
            let (loaded, authority) = read_state.await.map_err(AppError::Backend)?;
            (authority.bind(loaded), None)
        }
        StorageReadinessStatus::Provisionable(storage) => {
            let bucket_name = storage.settings().bucket();
            let backend_resource_type = storage.resource_type();
            #[rustfmt::skip]
            let has_bucket_resource = resources.iter().any(|r| { // allow: direct — plan-time reconciliation
                r.id.resource_type == backend_resource_type
                    && r.attributes
                        .get("bucket")
                        .is_some_and(|v| matches!(v, Value::Concrete(ConcreteValue::String(s)) if s.expose_plaintext() == bucket_name))
            });
            let authority =
                carina_state::ObservationStateAuthority::for_provisionable_storage(&storage)?;
            let bootstrap =
                plan_s3_storage_bootstrap(storage, has_bucket_resource, use_locked_backend)?;
            (authority.bind(None), bootstrap)
        }
        StorageReadinessStatus::Unavailable(unavailable) => {
            return Err(AppError::Backend(unavailable.into_error()));
        }
    };

    Ok((state_file, state_bucket_bootstrap))
}

#[cfg(test)]
mod storage_readiness_tests {
    use super::*;
    use carina_state::StateBackend;

    #[tokio::test]
    async fn storage_readiness_unavailable_stops_plan_before_state_read() {
        for migration_pending in [false, true] {
            let message = "state storage requires an external repair";
            let backend = crate::test_support::UnavailableStorageBackend::new(message);

            // run_plan_using resolves its opaque read capability itself. This
            // is the command's readiness match, before any operation provider
            // resolution; the read future panics if it is polled.
            let error = load_plan_storage(
                backend.storage_readiness().await.unwrap().into_status(),
                carina_state::ObservationStateAuthority::load(&backend),
                &[],
                migration_pending,
            )
            .await
            .expect_err("confirmed unavailability must abort plan");

            let AppError::Backend(carina_state::BackendError::Configuration(original)) = error
            else {
                panic!("unavailability must preserve the backend configuration error")
            };
            assert_eq!(original, message);
        }
    }

    async fn missing_storage(auto_create: bool) -> S3BootstrapInfo {
        let (backend, _) = crate::test_support::missing_s3_backend(auto_create).await;
        match backend.storage_readiness().await.unwrap().into_status() {
            StorageReadinessStatus::Ready => panic!("fixture bucket must be missing"),
            StorageReadinessStatus::Provisionable(storage) => storage,
            StorageReadinessStatus::Unavailable(error) => {
                panic!("S3 storage must be provisionable: {error}")
            }
        }
    }

    #[tokio::test]
    async fn storage_readiness_bootstrap_plan_preserves_auto_create_policy() {
        for auto_create in [true, false] {
            let storage = missing_storage(auto_create).await;
            assert!(
                plan_s3_storage_bootstrap(storage.clone(), true, false)
                    .unwrap()
                    .is_none(),
                "a declared bucket bootstraps even when auto-create is disabled"
            );
            let result = plan_s3_storage_bootstrap(storage, false, false);
            if auto_create {
                assert_eq!(result.unwrap().unwrap().settings().bucket(), "state-bucket");
            } else {
                let error = result.unwrap_err();
                let AppError::Config(message) = error else {
                    panic!("disabled auto-create must retain its configuration error")
                };
                assert_eq!(
                    message,
                    "Backend bucket 'state-bucket' not found and auto_create is disabled"
                );
            }
        }
    }

    #[tokio::test]
    async fn storage_readiness_auto_create_environment_diagnostic_and_precedence() {
        let context = ProviderContext::new(carina_core::EnvironmentSnapshot::new([(
            "STATE_BUCKET".into(),
            "private-bucket-name".into(),
        )]));
        let mut parsed = carina_core::parser::parse_file(
            "backend s3 { bucket = env('STATE_BUCKET') key = 'state.json' auto_create = false }",
            Path::new("backend.crn"),
            &context,
        )
        .unwrap();
        carina_core::parser::resolve_resource_refs_with_config(&mut parsed, &context).unwrap();
        let config =
            carina_state::BackendConfig::try_from(parsed.backend.as_ref().unwrap()).unwrap();
        let (backend, requests) =
            crate::test_support::missing_s3_backend_with_settings(config.as_s3().unwrap()).await;
        let StorageReadinessStatus::Provisionable(storage) =
            backend.storage_readiness().await.unwrap().into_status()
        else {
            panic!("fixture bucket must be missing")
        };

        let policy_error = plan_s3_storage_bootstrap(storage.clone(), false, false).unwrap_err();
        assert!(matches!(&policy_error, AppError::Config(_)));
        assert_eq!(
            policy_error.to_string(),
            "Backend bucket 'private-bucket-name' not found and auto_create is disabled"
        );
        assert!(
            plan_s3_storage_bootstrap(storage.clone(), true, false)
                .unwrap()
                .is_none()
        );
        for has_bucket_resource in [true, false] {
            let error =
                plan_s3_storage_bootstrap(storage.clone(), has_bucket_resource, true).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Locked backend recorded in carina-backend.lock no longer exists. \
                 Restore the old state backend or revert backend.crn to match the lock before \
                 planning this migration."
            );
        }
        assert_eq!(
            requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| request.method.as_str())
                .collect::<Vec<_>>(),
            ["HEAD"]
        );
    }

    #[tokio::test]
    async fn storage_readiness_missing_locked_backend_keeps_migration_error() {
        for auto_create in [true, false] {
            for has_bucket_resource in [true, false] {
                let error = plan_s3_storage_bootstrap(
                    missing_storage(auto_create).await,
                    has_bucket_resource,
                    true,
                )
                .unwrap_err();
                let AppError::Config(message) = error else {
                    panic!("missing locked storage must retain its configuration error")
                };
                assert_eq!(
                    message,
                    "Locked backend recorded in carina-backend.lock no longer exists. \
                     Restore the old state backend or revert backend.crn to match the lock before \
                     planning this migration."
                );
            }
        }
    }
}

/// Test-only rendezvous between `plan`'s T0 state read and its T1
/// re-read. Production builds never set the env var, so this is a
/// no-op (one failed `getenv`); when set by the drift e2e test it is a
/// file handshake — not a sleep — so the test can place a concurrent
/// writer *deterministically* in the T0..T1 window (a fixed sleep
/// would race the binary's own startup cost and flake). The binary
/// signals "T0 captured" by creating `<dir>/t0_done`, then blocks
/// until the test creates `<dir>/proceed`. The wait is bounded so a
/// broken test cannot hang the binary forever. It has no effect on
/// the concurrency contract.
async fn drift_detection_test_barrier(runtime: &crate::runtime::CommandRuntime) {
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);
    // Matches the test side's t0_done tolerance. Generous because the
    // repo runs process-per-test under heavily parallel nextest, where
    // the test thread can be starved between observing t0_done and
    // creating proceed; a tight bound here would flake. Unbounded is
    // unnecessary (a runaway test is already capped by nextest's slow
    // timeout) and this is test-only anyway, so it cannot hang prod.
    const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

    let Some(dir) = &runtime.hooks().plan_drift_handshake_dir else {
        return;
    };
    let _ = std::fs::write(dir.join("t0_done"), b"");
    let proceed = dir.join("proceed");
    let deadline = tokio::time::Instant::now() + MAX_WAIT;
    while !proceed.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn plan_row_request(detail: DetailLevel, tui: bool, json: bool) -> crate::wiring::RowRequest {
    if json || (!tui && detail == DetailLevel::None) {
        crate::wiring::RowRequest::None
    } else {
        crate::wiring::RowRequest::Render(if tui {
            carina_core::detail_rows::DetailLevel::Full
        } else {
            detail.to_core()
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_plan(
    runtime: &crate::runtime::CommandRuntime,
    path: &Path,
    out: Option<&Path>,
    image: Option<&ResolvedPlanImageTarget>,
    inline_image: Option<InlineImageRequest>,
    detail: DetailLevel,
    tui: bool,
    refresh: bool,
    json: bool,
    check_iam: bool,
    strict_iam: bool,
    provider_context: &ProviderContext,
) -> Result<bool, AppError> {
    run_plan_using(
        runtime,
        path,
        out,
        image,
        inline_image,
        detail,
        tui,
        refresh,
        json,
        check_iam,
        strict_iam,
        provider_context,
        |runtime, providers, directory| {
            ProviderLoad::load_loading(
                runtime,
                providers,
                directory,
                &mut crate::commands::human_provider_notices(runtime.color_mode()),
            )
        },
    )
    .await
}

/// The output request retains resolved provider configurations alongside
/// formatting and file destinations through both save branches.
enum PlanOutput<'a, C = ResolvedProviderConfigs> {
    Preview,
    Saveable {
        provider_configs: C,
        json: bool,
        file: Option<(&'a Path, ResolvedPath)>,
    },
}

/// The full plan command body, with only provider loading supplied by the caller.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_plan_using(
    runtime: &crate::runtime::CommandRuntime,
    path: &Path,
    out: Option<&Path>,
    image: Option<&ResolvedPlanImageTarget>,
    inline_image: Option<InlineImageRequest>,
    detail: DetailLevel,
    tui: bool,
    refresh: bool,
    json: bool,
    check_iam: bool,
    strict_iam: bool,
    provider_context: &ProviderContext,
    load_providers: impl FnOnce(
        &crate::runtime::CommandRuntime,
        &[carina_core::parser::ProviderLoadingConfig],
        &ResolvedPath,
    ) -> Result<ProviderLoad, AppError>,
) -> Result<bool, AppError> {
    let color_mode = runtime.color_mode();
    let progress_sink = if json || tui {
        ProgressSink::MachineStdout
    } else {
        ProgressSink::Human
    };
    let project = ResolvedPath::new(path).map_err(|error| AppError::Config(error.to_string()))?;
    let pinned_out = out
        .map(|path| ResolvedPath::new(path).map(|pinned| (path, pinned)))
        .transpose()
        .map_err(|error| AppError::Config(format!("Failed to locate plan file: {error}")))?;
    let output_request = match (json, pinned_out) {
        (false, None) => PlanOutput::Preview,
        (json, file) => PlanOutput::Saveable {
            provider_configs: (),
            json,
            file,
        },
    };
    let (providers, loaded) = ProviderLoad::load_configuration_using(
        runtime,
        &project,
        provider_context,
        load_providers,
    )?;
    let duplicate_declarations = loaded.duplicate_declarations;
    let parsed = loaded.parsed;

    let base_dir = &project;
    let mut validated_config = providers.validate_config_pair(
        parsed,
        loaded.unresolved_parsed,
        base_dir,
        false,
        &duplicate_declarations,
    )?;
    let parsed = validated_config.resources().parsed();

    let plan_backend = resolve_backend_for_read(
        color_mode,
        base_dir,
        path,
        parsed.backend.as_ref(),
        BackendLockRequirement::RequirePresent,
        ReadBackendWarningPolicy::CommandBoundary { project_dir: path },
    )
    .await?;
    let use_locked_backend = plan_backend.migration_pending();
    let plan_file_backend_config = SavedBackendConfig::from_read_backend(&plan_backend);
    let drift_note = use_locked_backend.then(|| {
        format!(
            "Backend migration pending: plan read state from the OLD backend recorded in \
             carina-backend.lock. Run `{}` before apply.",
            ProjectCommand::new("init --migrate-state", path)
        )
    });

    // Check for backend configuration and load state
    // Use local backend by default if no backend is configured
    let (mut state_file, state_bucket_bootstrap) = load_plan_storage(
        plan_backend
            .storage_readiness()
            .await
            .map_err(AppError::Backend)?,
        plan_backend.read_state_with_observations(),
        &parsed.resources,
        use_locked_backend,
    )
    .await?;

    // T0 fingerprint; see `StateSnapshot` for the TOCTOU rationale.
    let state_snapshot_t0 = StateSnapshot::capture(state_file.as_ref());
    if let Some(state) = state_file.as_mut() {
        state.remove_legacy_data_source_rows(&parsed.data_sources);
    }

    // Show bootstrap plan if needed
    if let Some(storage) = state_bucket_bootstrap {
        let backend_provider = storage.provider_name();
        let backend_resource_type = storage.resource_type();
        let state_bucket_name = storage.settings().bucket();
        progress_sink.line("Bootstrap Plan:".cyan(color_mode).bold(color_mode));
        progress_sink.line(format!(
            "  {} {} (state bucket)",
            "+".green(color_mode),
            format!(
                "{}.{}.{}",
                backend_provider, backend_resource_type, state_bucket_name
            )
            .green(color_mode)
        ));
        progress_sink.line(format!(
            "  {} Resource definition will be added to .crn file",
            "→".cyan(color_mode)
        ));
        progress_sink.blank_line();
    }

    let crate::wiring::StateBlockResolution {
        claims: state_block_claims,
        targets: resolved_state_block_targets,
    } = validated_config.reconcile_identities_with_state(&state_file);
    let catalog = validated_config
        .context()
        .provider_context()
        .with_runtime(provider_context);
    let provider_inputs = load_and_resolve_provider_configs(
        validated_config.context().runtime(),
        validated_config.resources().parsed(),
        base_dir,
        &catalog,
        validated_config.context().schemas(),
        validated_config.context().credential_catalog(),
    )
    .await?;
    let output: PlanOutput<'_> = match output_request {
        PlanOutput::Saveable { json, file, .. } => PlanOutput::Saveable {
            provider_configs: provider_inputs.configs().clone(),
            json,
            file,
        },
        PlanOutput::Preview => PlanOutput::Preview,
    };
    if !refresh {
        eprintln!(
            "{}",
            "Warning: using cached managed-resource state (--refresh=false). Data sources are still read, but the plan may not reflect actual managed infrastructure.".yellow(color_mode)
        );
    }

    // carina#3132: deferred-for expansion runs inside
    // `create_plan_from_parsed_with_upstream_with_ctx` (post-refresh), which also
    // prints post-expansion warnings and returns the still-unresolved
    // loops via `ctx.residual_deferred_for`.
    let validated_plan = create_plan_from_parsed_with_upstream_with_ctx(
        validated_config,
        provider_inputs.configs(),
        &state_file,
        refresh,
        progress_sink,
        provider_inputs.remote_bindings(),
        &state_block_claims,
        &resolved_state_block_targets,
        plan_row_request(detail, tui, json),
    )
    .await?;
    let ctx_wiring = validated_plan.context();
    let ctx = validated_plan.resources();

    let parsed = ctx.parsed();
    // TOCTOU drift detection (#3111). `plan` took no state lock, so a
    // concurrent apply/destroy may have written state while the diff
    // above was being computed. Re-read state now and compare against
    // the T0 fingerprint; warn (do not fail) if it moved — the plan is
    // a prediction, and apply re-locks + recomputes before mutating.
    //
    // Skipped entirely when no state existed at T0 (first-ever plan, or
    // a bootstrap run that will create the backend): there is no
    // baseline, so nothing could have gone stale and even a re-read
    // *failure* is not worth a "may be stale" warning.
    if let Some(snapshot_t0) = state_snapshot_t0.as_ref() {
        drift_detection_test_barrier(runtime).await;
        match plan_backend.read_state().await {
            Ok(state_t1) => {
                if let Some(drift) = detect_state_drift(Some(snapshot_t0), state_t1.as_ref()) {
                    eprintln!("{}", drift.warning(path).yellow(color_mode));
                }
            }
            // A failed re-read is not fatal: the plan already computed
            // against the T0 snapshot. Surface it so the user knows
            // drift could not be checked, but let the plan print.
            Err(e) => {
                eprintln!(
                    "{}",
                    format!(
                        "Warning: could not re-read state to check for \
                         concurrent changes ({e}); plan output may be stale."
                    )
                    .yellow(color_mode)
                );
            }
        }
    }

    let planned = match &ctx.plan {
        crate::wiring::PlanOutcome::Planned(planned) => planned,
        crate::wiring::PlanOutcome::Diagnostics(diagnostics) => {
            return Err(diagnostics.render_and_abort(color_mode, path));
        }
    };

    let iam_preflight_result = if check_iam {
        let result = crate::commands::iam_preflight::run_iam_preflight(
            ctx.plan.as_plan(),
            &ctx.provider,
            ctx_wiring.schemas(),
            strict_iam,
        )
        .await?;
        Some(result)
    } else {
        None
    };
    let iam_strict_failed = strict_iam
        && iam_preflight_result
            .as_ref()
            .is_some_and(crate::commands::iam_preflight::should_fail_strict);

    // Resolve exports against the same pre-apply binding view used for their
    // display and reject secrets that were hidden behind references during
    // the earlier syntax-level validation pass.
    let export_wait_aliases: Vec<carina_core::binding_index::WaitAliasSpec> = parsed
        .wait_bindings
        .iter()
        .map(carina_core::binding_index::WaitAliasSpec::from)
        .collect();
    let resources_for_exports: Vec<
        Resource<
            ModuleSource,
            carina_core::resource::NoPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
            (),
        >,
    > = ctx
        .sorted_resources
        .iter()
        .map(|resource| resource.as_inner().clone())
        .collect();
    let checked_exports = check_exports_pre_apply(CheckExportsPreApplyInput {
        export_params: &parsed.export_params,
        resources: &resources_for_exports,
        compositions: &parsed.compositions,
        managed_current: &ctx.managed_current,
        data_source_values: &ctx.data_source_values,
        remote_bindings: provider_inputs.remote_bindings(),
        state_file: state_file.as_ref(),
        plan: ctx.plan.as_plan(),
        schemas: ctx_wiring.schemas(),
        wait_aliases: &export_wait_aliases,
        provider_context: ctx_wiring.provider_context(),
    })
    .map_err(AppError::Validation)?;
    let current_exports = state_file
        .as_ref()
        .map(|state| state.exports.clone())
        .unwrap_or_default();
    let export_changes = compute_export_diffs(&checked_exports, &current_exports);
    let directive_changes = persisted_directive_changes(
        state_file.as_ref(),
        &ctx.sorted_resources,
        ctx.plan.as_plan(),
    );
    let summary = PlanChangeSummary::new(
        planned.classified(),
        &export_changes,
        &ctx.residual_deferred_for,
        &directive_changes,
    );
    // Preserve the CLI contract from before plan-image summaries existed:
    // detailed exit code 2 means a managed-resource mutation, not merely
    // displayable work such as reads, waits, exports, or deferred loops.
    let has_changes = ctx.plan.mutation_count() > 0;
    let moved_hints = crate::moved_hint::detect_moved_block_hints(
        ctx.plan.as_plan(),
        &ctx.managed_current,
        ctx_wiring.schemas(),
        &ctx.provider,
    )?;

    let json_plan_file = if let PlanOutput::Saveable {
        provider_configs,
        json: true,
        ..
    } = &output
    {
        if let Some(note) = drift_note.as_ref() {
            eprintln!("{}", note.yellow(color_mode));
        }
        // `build_plan_file` propagates serialization and provider-evidence
        // failures so the user sees an actionable plan-save diagnostic
        // instead of a panic backtrace.
        let plan_file = build_plan_file(
            &project,
            provider_configs,
            plan_file_backend_config.clone(),
            &state_file,
            directive_changes.clone(),
            &validated_plan,
            planned.checked(),
        )
        .map_err(map_plan_save_error)?;
        let json_str = serde_json::to_string_pretty(&plan_file)
            .map_err(|e| format!("Failed to serialize plan: {}", e))?;
        println!("{}", json_str);
        // JSON stdout is the versioned saved-plan document and now carries the
        // exact directive change set as machine-readable current-format data. Keep
        // the human-readable rendering on stderr as well.
        if !directive_changes.is_empty() {
            eprint!(
                "{}",
                format_persisted_directive_changes(color_mode, &directive_changes)
            );
        }
        eprint!("{}", ctx.name_override_cleanup);
        moved_hints.eprint(color_mode);
        if let Some(result) = iam_preflight_result.as_ref() {
            crate::commands::iam_preflight::emit_warnings(color_mode, result);
        }
        Some(plan_file)
    } else {
        match planned {
            crate::wiring::PlannedPlan::Rendered { display, .. } if tui => {
                carina_tui::run(
                    display.view(summary.other_changes()),
                    ctx_wiring.schemas(),
                    Some(&ctx.prev_explicit),
                    &ctx.provider,
                )?;
            }
            crate::wiring::PlannedPlan::Rendered { .. }
            | crate::wiring::PlannedPlan::Unrendered { .. } => {
                crate::display::print_planned_plan(
                    color_mode,
                    planned,
                    &summary,
                    Some(ctx_wiring.schemas()),
                    &ctx.moved_origins,
                    Some(&ctx.prev_explicit),
                    Some(&ctx.expansion_trace),
                    &ctx.provider,
                )?;
            }
        }
        if tui {
            eprint!("{}", ctx.name_override_cleanup);
        } else {
            print!("{}", ctx.name_override_cleanup);
        }
        if let Some(note) = drift_note.as_ref().filter(|_| !tui) {
            println!();
            println!("{}", note.yellow(color_mode));
        }
        if tui && !directive_changes.is_empty() {
            eprint!(
                "{}",
                format_persisted_directive_changes(color_mode, &directive_changes)
            );
        }
        moved_hints.eprint(color_mode);
        if let Some(result) = iam_preflight_result.as_ref() {
            if tui {
                crate::commands::iam_preflight::emit_warnings(color_mode, result);
            } else {
                crate::commands::iam_preflight::print_warnings(color_mode, result);
            }
        }
        None
    };

    if iam_strict_failed {
        eprintln!(
            "{}",
            "Error: IAM preflight check failed in strict mode"
                .red(color_mode)
                .bold(color_mode)
        );
        return Err(AppError::Validation(
            "IAM preflight check failed in strict mode".to_string(),
        ));
    }

    let plan_output = if let PlanOutput::Saveable {
        provider_configs,
        file: Some((authored, pinned)),
        ..
    } = &output
    {
        let plan_file = match json_plan_file {
            Some(plan_file) => plan_file,
            None => build_plan_file(
                &project,
                provider_configs,
                plan_file_backend_config.clone(),
                &state_file,
                directive_changes.clone(),
                &validated_plan,
                planned.checked(),
            )
            .map_err(map_plan_save_error)?,
        };
        let json_out = carina_core::utils::pretty_with_newline(&plan_file)
            .map_err(|e| format!("Failed to serialize plan: {}", e))?;
        Some((pinned, json_out, *authored))
    } else {
        None
    };

    let state = state_file.as_ref().map(|state| StateMetadata {
        lineage: &state.lineage,
        serial: state.serial,
    });
    let rendered_inline_image = write_plan_artifacts(
        plan_output
            .as_ref()
            .map(|(path, contents, _)| (*path, contents.as_str())),
        (image.is_some() || inline_image.is_some()).then_some(PlanImageArtifactRequest {
            file: image,
            inline: inline_image,
            input: PlanImageInput {
                scheduled: &planned.classified().schedule(&ctx.managed_current),
                desired_resources: &ctx.sorted_resources,
                unresolved_resources: &ctx.unresolved_resources,
                compositions: &ctx.compositions,
                expansion_trace: Some(&ctx.expansion_trace),
                state,
                summary: &summary,
            },
        }),
    )?;

    if let Some((_, _, out_path)) = plan_output {
        progress_sink.blank_line();
        progress_sink.line(
            format!("Plan saved to {}", out_path.display())
                .green(color_mode)
                .bold(color_mode),
        );
        progress_sink.line(
            format!(
                "To apply this plan, run: `{}`",
                ProjectCommand::new("apply", out_path)
            )
            .cyan(color_mode),
        );
    }

    if let Some(image_target) = image {
        eprintln!("Plan image written to {}", image_target.path().display());
    }

    if let Some(rendered_inline_image) = rendered_inline_image {
        // End command-wide cursor hiding before the image so the guard's
        // restore sequence cannot become trailing stdout after the protocol
        // bytes. The later guard/exit restores are claim-once no-ops.
        runtime.cursor().restore();
        write_inline_image(rendered_inline_image, std::io::stdout().lock())?;
    }

    Ok(has_changes)
}

struct PlanImageArtifactRequest<'a> {
    file: Option<&'a ResolvedPlanImageTarget>,
    inline: Option<InlineImageRequest>,
    input: PlanImageInput<'a>,
}

/// Render all requested images before touching either destination, then write
/// the saved plan followed by the file image. The returned terminal image is
/// already protocol-encoded, but is emitted by `run_plan` only after status
/// messages so its escape bytes remain the final command output.
fn write_plan_artifacts(
    out: Option<(&ResolvedPath, &str)>,
    images: Option<PlanImageArtifactRequest<'_>>,
) -> Result<Option<RenderedInlineImage>, AppError> {
    let (rendered_image, rendered_inline_image) = match images {
        Some(images) => render_plan_outputs(images.file, images.inline, images.input)?,
        None => (None, None),
    };

    if let Some((out_path, contents)) = out {
        out_path
            .atomic_replace(contents.as_bytes())
            .map_err(|error| AppError::Config(format!("Failed to write plan file: {error}")))?;
    }

    if let Some(rendered_image) = rendered_image {
        write_plan_image(rendered_image)?;
    }

    Ok(rendered_inline_image)
}

/// Identity and provider-input preparation for apply and saved-plan
/// secret verification. Display planning uses the same loading contract.
pub(crate) struct PreparedPlanIdentityData {
    pub(crate) state_blocks: crate::wiring::StateBlockResolution,
    pub(crate) provider_inputs: ResolvedProviderInputs,
}

pub(crate) async fn prepare_plan_identity_and_provider_inputs(
    validated_config: &mut ValidatedConfig,
    state_file: &mut Option<StateFile>,
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
) -> Result<PreparedPlanIdentityData, AppError> {
    let state_blocks = validated_config.reconcile_identities_with_state(state_file);

    let provider_inputs = load_and_resolve_provider_configs(
        validated_config.context().runtime(),
        validated_config.resources().parsed(),
        base_dir,
        &validated_config
            .context()
            .provider_context()
            .with_runtime(provider_context),
        validated_config.context().schemas(),
        validated_config.context().credential_catalog(),
    )
    .await?;

    Ok(PreparedPlanIdentityData {
        state_blocks,
        provider_inputs,
    })
}

/// Complete input needed to check exports and resolve their display-only
/// values against the pre-apply binding view.
///
/// Every field is mandatory so plan and apply cannot accidentally omit a
/// binding layer or the provider-aware builtin context.
pub(crate) struct CheckExportsPreApplyInput<'a, D = ()> {
    pub export_params: &'a [carina_core::parser::ExpandedInferredExportParam],
    pub resources: &'a [Resource<
        ModuleSource,
        carina_core::resource::NoPlaceholder,
        carina_core::resource::AbsoluteBindingAddress,
        D,
    >],
    pub compositions: &'a [carina_core::resource::LiveComposition],
    pub managed_current: &'a HashMap<ResourceId, Current>,
    pub data_source_values: &'a carina_core::data_source_value::DataSourceValues,
    pub remote_bindings: &'a LoadedUpstreamBindings,
    /// Persisted secret shapes that classify provider-returned plaintext before
    /// it enters export resolution.
    pub state_file: Option<&'a StateFile>,
    /// The plan is the only authority for resolving destination addresses back
    /// to the persisted rows that own their historical secret shapes.
    pub plan: &'a Plan,
    pub schemas: &'a carina_core::schema::SchemaRegistry,
    pub wait_aliases: &'a [carina_core::binding_index::WaitAliasSpec],
    pub provider_context: &'a carina_core::parser::LoadedProviderContext,
}

/// Check export expressions against the pre-apply binding view while retaining
/// their original unresolved form for a later post-apply resolution.
pub(crate) fn check_exports_pre_apply<D>(
    input: CheckExportsPreApplyInput<'_, D>,
) -> Result<
    carina_core::validation::ExportsCheckedPreApply<
        carina_core::parser::ExpandedInferredExportParam,
    >,
    String,
> {
    crate::wiring::settle_type_checks(
        carina_core::validation::deferred_types::TypeCheckSession::run(
            input.provider_context,
            |session| {
                // carina#3248: build the unified pre-apply bindings view so an
                // export referencing `<module_instance>.<attr>` chains through the
                // composition to the managed sibling literal (carina#3246).
                let bindings =
                    carina_core::binding_index::ResolvedBindings::pre_apply_live_from_state(
                        carina_core::binding_index::LivePreApplyStateInputs {
                            managed: input.resources,
                            compositions: input.compositions,
                            managed_current: input.managed_current,
                            data_source_values: input.data_source_values,
                            remote_bindings: input.remote_bindings.as_admitted(),
                            wait_aliases: input.wait_aliases,
                        },
                        input.plan,
                        input.schemas,
                        input
                            .state_file
                            .map(|file| file as &dyn carina_core::value::BindingState),
                    );

                carina_core::validation::check_export_values_pre_apply(
                    input.export_params,
                    &bindings,
                    session,
                    carina_core::parser::retained::ProjectedPhase::plan_context(
                        &carina_core::resource::knowledge::KnowledgeContext::plan(&bindings),
                    ),
                )
            },
        ),
        |message| message,
    )
}

/// Represents a change to an export value between current state and desired.
#[derive(Clone)]
pub enum ExportChange {
    Added {
        name: String,
        type_expr: Option<carina_core::parser::TypeExpr>,
        new_value: carina_core::value::RenderedValue,
    },
    Modified {
        name: String,
        type_expr: Option<carina_core::parser::TypeExpr>,
        old_json: PersistedExportValue,
        new_value: carina_core::value::RenderedValue,
    },
    Removed {
        name: String,
        old_json: PersistedExportValue,
    },
}

impl ExportChange {
    pub fn name(&self) -> &str {
        match self {
            ExportChange::Added { name, .. }
            | ExportChange::Modified { name, .. }
            | ExportChange::Removed { name, .. } => name,
        }
    }
}

/// Compute the set of export changes by comparing desired (resolved) exports
/// against current state-recorded exports.
///
/// `checked_exports` exposes display-only values resolved against current
/// resource states. `current_exports` is the typed persisted-value map from
/// `StateFile.exports`.
pub fn compute_export_diffs(
    checked_exports: &carina_core::validation::ExportsCheckedPreApply<
        carina_core::parser::ExpandedInferredExportParam,
    >,
    current_exports: &HashMap<String, PersistedExportValue>,
) -> Vec<ExportChange> {
    let mut changes = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (param, rendered) in checked_exports
        .display_values()
        .iter()
        .zip(checked_exports.rendered_display_values())
    {
        seen.insert(param.name.clone());
        let Some(ref value) = param.value else {
            continue;
        };
        let type_expr = param.static_type.known().cloned();
        // Plan display tolerates `Value::Deferred(DeferredValue::Unknown)` in the export rhs
        // (the deferred-for body will resolve it later). Map both the
        // skip variants and the Unknown error to `None`; the diff
        // surfaces as a "value not yet known" change without a JSON.
        let new_json = PersistedExportValue::encode(value).ok();
        match (current_exports.get(&param.name), new_json) {
            (None, _) => changes.push(ExportChange::Added {
                name: param.name.clone(),
                type_expr: type_expr.clone(),
                new_value: rendered
                    .clone()
                    .expect("present export has a rendered value"),
            }),
            (Some(old), Some(new)) if old == &new => {
                // unchanged — skip
            }
            (Some(old), _) => changes.push(ExportChange::Modified {
                name: param.name.clone(),
                type_expr,
                old_json: old.clone(),
                new_value: rendered
                    .clone()
                    .expect("present export has a rendered value"),
            }),
        }
    }

    // Removed: exports in state but not in desired params
    #[allow(clippy::iter_over_hash_type)]
    // sorted immediately after: export changes are sorted by unique export name
    for (name, old) in current_exports {
        if !seen.contains(name) {
            changes.push(ExportChange::Removed {
                name: name.clone(),
                old_json: old.clone(),
            });
        }
    }

    changes.sort_by(|a, b| a.name().cmp(b.name()));
    changes
}

/// Seed a cycle guard with the caller's own base directory so that a chain
/// ending back at the root is detected as a cycle.
pub(crate) fn seed_cycle_guard(base_dir: &ResolvedPath) -> HashSet<CanonicalPath> {
    HashSet::from([base_dir.identity()])
}

/// Provider configs and upstream values from one admitted snapshot. The config
/// parameter keeps read/delete results distinct from desired-input results.
pub(crate) struct ResolvedProviderInputs<C = ResolvedProviderConfigs> {
    configs: C,
    remote_bindings: LoadedUpstreamBindings,
    preread: crate::wiring::PreparedProviderSecrets,
}

/// Upstream bindings produced by the shared loader, including an empty result
/// when no upstreams are needed. Wiring cannot substitute an unfilled map.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedUpstreamBindings(AdmittedRemoteBindings);

impl LoadedUpstreamBindings {
    pub(crate) fn as_admitted(&self) -> &AdmittedRemoteBindings {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn for_test(bindings: AdmittedRemoteBindings) -> Self {
        Self(bindings)
    }
}

pub(crate) type ReadOnlyProviderInputs =
    ResolvedProviderInputs<carina_core::parser::ReadOnlyProviderConfigs>;

impl<C> ResolvedProviderInputs<C> {
    pub(crate) fn configs(&self) -> &C {
        &self.configs
    }
    pub(crate) fn remote_bindings(&self) -> &LoadedUpstreamBindings {
        &self.remote_bindings
    }

    pub(crate) fn preread(&self) -> &crate::wiring::PreparedProviderSecrets {
        &self.preread
    }

    pub(crate) fn into_parts(self) -> (C, LoadedUpstreamBindings) {
        (self.configs, self.remote_bindings)
    }
}

fn provider_config_resolution_error(
    error: carina_core::parser::ProviderConfigResolutionError,
) -> AppError {
    error.into()
}

/// Desired commands load all upstreams and receive configurations carrying tags.
pub(crate) async fn load_and_resolve_provider_configs<
    E: carina_core::parser::ExportParamLike<
            carina_core::resource::NoPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
        > + Clone,
>(
    runtime: &crate::runtime::CommandRuntime,
    parsed: &carina_core::parser::ExpandedFile<E>,
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
    schemas: &carina_core::schema::SchemaRegistry,
    credential_catalog: &crate::wiring::RuntimeCredentialCatalog,
) -> Result<ResolvedProviderInputs, AppError> {
    let preread = crate::wiring::pre_read_declared_provider_secrets(
        credential_catalog,
        parsed,
        provider_context,
        runtime.environment(),
        base_dir,
    )?;
    crate::wiring::settle_type_checks(
        carina_core::validation::deferred_types::TypeCheckSession::run_async(
            provider_context,
            async |session| {
                let remote_bindings = load_selected_upstream_states_with_authored_payloads(
                    runtime,
                    &parsed.upstream_states,
                    base_dir,
                    provider_context,
                    &mut seed_cycle_guard(base_dir),
                    schemas,
                    None,
                    &parsed
                        .resources
                        .iter()
                        .flat_map(|resource| resource.attributes.values().cloned())
                        .chain(
                            parsed
                                .data_sources
                                .iter()
                                .flat_map(|source| source.attributes.values().cloned()),
                        )
                        .collect::<Vec<_>>(),
                )
                .await?;
                let configs = ResolvedProviderConfigs::resolve_with_remote(
                    parsed,
                    remote_bindings.as_admitted(),
                    session,
                    preread.as_preread(),
                )
                .map_err(provider_config_resolution_error)?;
                carina_core::resolver::resolve_loaded_inputs(
                    parsed,
                    remote_bindings.as_admitted(),
                    session,
                )
                .map_err(AppError::ValueResolution)?;
                Ok(ResolvedProviderInputs {
                    configs,
                    remote_bindings,
                    preread,
                })
            },
        )
        .await,
        AppError::Validation,
    )
}

/// Read/delete commands load only construction-attribute upstreams. This entry
/// cannot return desired configurations.
pub(crate) async fn load_and_resolve_read_only_provider_configs<E>(
    runtime: &crate::runtime::CommandRuntime,
    parsed: &carina_core::parser::ExpandedFile<E>,
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
    schemas: &carina_core::schema::SchemaRegistry,
    credential_catalog: &crate::wiring::RuntimeCredentialCatalog,
) -> Result<ReadOnlyProviderInputs, AppError> {
    load_and_resolve_read_only_provider_inputs(
        runtime,
        parsed,
        base_dir,
        provider_context,
        schemas,
        credential_catalog,
        &[],
    )
    .await
}

/// Refresh also reads exports and data-source inputs. Their missing upstreams
/// remain unknown, while construction-time provider dependencies stay strict.
pub(crate) async fn load_and_resolve_refresh_provider_configs<
    E: carina_core::parser::ExportParamLike<NoPlaceholder, AbsoluteBindingAddress>,
>(
    runtime: &crate::runtime::CommandRuntime,
    parsed: &carina_core::parser::ExpandedFile<E>,
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
    schemas: &carina_core::schema::SchemaRegistry,
    credential_catalog: &crate::wiring::RuntimeCredentialCatalog,
) -> Result<ReadOnlyProviderInputs, AppError> {
    let refresh_values = parsed
        .export_params
        .iter()
        .filter_map(|export| export.value())
        .chain(
            parsed
                .data_sources
                .iter()
                .flat_map(|source| source.attributes.values()),
        )
        .cloned()
        .collect::<Vec<_>>();
    load_and_resolve_read_only_provider_inputs(
        runtime,
        parsed,
        base_dir,
        provider_context,
        schemas,
        credential_catalog,
        &refresh_values,
    )
    .await
}

async fn load_and_resolve_read_only_provider_inputs<E>(
    runtime: &crate::runtime::CommandRuntime,
    parsed: &carina_core::parser::ExpandedFile<E>,
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
    schemas: &carina_core::schema::SchemaRegistry,
    credential_catalog: &crate::wiring::RuntimeCredentialCatalog,
    refresh_values: &[Value],
) -> Result<ReadOnlyProviderInputs, AppError> {
    let preread = crate::wiring::pre_read_declared_provider_secrets(
        credential_catalog,
        parsed,
        provider_context,
        runtime.environment(),
        base_dir,
    )?;
    crate::wiring::settle_type_checks(
        carina_core::validation::deferred_types::TypeCheckSession::run_async(
            provider_context,
            async |session| {
                let remote_bindings = load_provider_referenced_upstream_states(
                    runtime,
                    parsed,
                    base_dir,
                    provider_context,
                    &mut seed_cycle_guard(base_dir),
                    schemas,
                    refresh_values,
                )
                .await?;
                let configs = carina_core::parser::ReadOnlyProviderConfigs::resolve_with_remote(
                    parsed,
                    remote_bindings.as_admitted(),
                    session,
                    preread.as_preread(),
                )
                .map_err(provider_config_resolution_error)?;
                Ok(ResolvedProviderInputs {
                    configs,
                    remote_bindings,
                    preread,
                })
            },
        )
        .await,
        AppError::Validation,
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProviderAttributeRequirement {
    provider: String,
    attribute: carina_core::parser::AttributeKey,
    diagnostic_path: Option<carina_core::resource::DiagnosticPath>,
}

#[derive(Clone, Debug)]
struct ProviderReferencedUpstream {
    upstream: UpstreamState<AbsoluteBindingAddress>,
    required_by: ProviderAttributeRequirement,
    keys: SelectedUpstreamKeys,
}

type SelectedUpstreamKeys = Option<HashSet<carina_core::resource::DependencyKey<String>>>;
type UpstreamValueReference = (
    carina_core::resource::DependencyKey<AbsoluteBindingAddress>,
    Option<carina_core::resource::DependencyKey<String>>,
);

async fn load_provider_referenced_upstream_states<E>(
    runtime: &crate::runtime::CommandRuntime,
    parsed: &carina_core::parser::ExpandedFile<E>,
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
    cycle_guard: &mut HashSet<CanonicalPath>,
    schemas: &carina_core::schema::SchemaRegistry,
    refresh_values: &[Value],
) -> Result<LoadedUpstreamBindings, AppError> {
    let mut remote_bindings = AdmittedRemoteBindings::new();
    let mut referenced = upstream_keys_referenced_by_values(parsed, refresh_values);
    let providers = provider_referenced_upstream_states(parsed);
    for provider in &providers {
        referenced
            .entry(provider.upstream.binding.clone())
            .and_modify(|keys| merge_selected_upstream_keys(keys, &provider.keys))
            .or_insert_with(|| provider.keys.clone());
    }
    for upstream in &parsed.upstream_states {
        let Some(keys) = referenced.get(&upstream.binding) else {
            continue;
        };
        let required_by = providers
            .iter()
            .find(|provider| provider.upstream.binding == upstream.binding)
            .map(|provider| &provider.required_by);
        let loaded = load_selected_upstream_states_with_authored_payloads(
            runtime,
            std::slice::from_ref(upstream),
            base_dir,
            provider_context,
            cycle_guard,
            schemas,
            keys.as_ref(),
            refresh_values,
        )
        .await;
        let loaded = match loaded {
            Ok(loaded) => loaded,
            Err(crate::error::UpstreamLoadFailure::MissingState { .. })
                if required_by.is_none() =>
            {
                continue;
            }
            Err(error) => {
                let error = AppError::from(error);
                let Some(required_by) = required_by else {
                    return Err(error);
                };
                return Err(AppError::ProviderReferencedUpstream {
                    provider: required_by.provider.clone(),
                    attribute: required_by.attribute.clone(),
                    error: Box::new(
                        if required_by
                            .diagnostic_path
                            .as_ref()
                            .is_some_and(carina_core::resource::DiagnosticPath::is_secret)
                        {
                            AppError::Config(carina_core::resource::INSIDE_SECRET_MESSAGE.into())
                        } else {
                            error
                        },
                    ),
                });
            }
        };
        remote_bindings.extend(loaded.0);
    }
    Ok(LoadedUpstreamBindings(remote_bindings))
}

fn merge_selected_upstream_keys(
    keys: &mut SelectedUpstreamKeys,
    additional: &SelectedUpstreamKeys,
) {
    match (keys, additional) {
        (keys, None) => *keys = None,
        (Some(keys), Some(additional)) => keys.extend(additional.iter().cloned()),
        (None, Some(_)) => {}
    }
}

/// Follow only fields reachable from export expressions and data-source
/// inputs. Unrelated managed inputs and provider default tags are not roots.
fn upstream_keys_referenced_by_values<E>(
    parsed: &carina_core::parser::ExpandedFile<E>,
    values: &[Value],
) -> BTreeMap<AbsoluteBindingAddress, SelectedUpstreamKeys> {
    fn enqueue(value: &Value, pending: &mut VecDeque<UpstreamValueReference>) {
        value.visit_resource_refs_for_diagnostics(&mut |reference, _| {
            let identity = reference.identity();
            pending.push_back((identity.binding_key(), Some(identity.attribute_key())));
        });
        value.visit_binding_refs_for_diagnostics(&mut |reference| {
            pending.push_back((reference.identity(), None));
        });
    }

    let mut pending = VecDeque::new();
    for value in values {
        enqueue(value, &mut pending);
    }
    let mut visited = HashSet::new();
    let mut referenced = BTreeMap::new();
    while let Some((binding, attribute)) = pending.pop_front() {
        if !visited.insert((binding.clone(), attribute.clone())) {
            continue;
        }
        if let Some(upstream) = parsed
            .upstream_states
            .iter()
            .find(|upstream| binding.matches(&upstream.binding))
        {
            let keys = attribute.map(|key| HashSet::from([key]));
            referenced
                .entry(upstream.binding.clone())
                .and_modify(|previous| merge_selected_upstream_keys(previous, &keys))
                .or_insert(keys);
            continue;
        }
        let Some(resource) = parsed.iter_top_level_resources().find(|resource| {
            resource
                .binding_address()
                .is_some_and(|key| binding.matches(key))
        }) else {
            continue;
        };
        let attributes = match resource {
            carina_core::parser::TopLevelResourceRef::Resource(resource) => {
                std::borrow::Cow::Borrowed(&resource.attributes)
            }
            carina_core::parser::TopLevelResourceRef::DataSource(source) => {
                std::borrow::Cow::Borrowed(&source.attributes)
            }
            carina_core::parser::TopLevelResourceRef::LiveComposition(composition) => {
                std::borrow::Cow::Owned(
                    composition
                        .signature
                        .attributes
                        .iter()
                        .filter_map(|(name, attribute)| {
                            attribute.value().map(|value| (name.clone(), value))
                        })
                        .collect(),
                )
            }
        };
        if let Some(attribute) = attribute {
            if let Some(value) = attribute.lookup_indexmap(&attributes) {
                enqueue(value, &mut pending);
            }
        } else {
            for value in attributes.values() {
                enqueue(value, &mut pending);
            }
        }
    }
    referenced
}

/// Find the upstream bindings needed to resolve construction-time provider
/// attributes, including dependencies reached through local resource attrs.
///
/// The provider resolver recursively substitutes `provider -> resource -> …`
/// references. Mirror that traversal here so provider-only commands fetch the
/// same upstream values without loading unrelated state. `(binding, attr)` is
/// the visited key: this keeps the walk field-sensitive and terminates local
/// reference cycles.
fn provider_referenced_upstream_states<E>(
    parsed: &carina_core::parser::ExpandedFile<E>,
) -> Vec<ProviderReferencedUpstream> {
    type ProviderReference = (
        carina_core::resource::DependencyKey<AbsoluteBindingAddress>,
        Option<carina_core::resource::DependencyKey<String>>,
        ProviderAttributeRequirement,
    );
    fn enqueue_value(
        value: &Value,
        required_by: &ProviderAttributeRequirement,
        pending: &mut VecDeque<ProviderReference>,
    ) {
        let scoped_requirement = |path: carina_core::resource::DiagnosticPath| {
            let mut requirement = required_by.clone();
            requirement.diagnostic_path = Some(
                if requirement
                    .diagnostic_path
                    .as_ref()
                    .is_some_and(carina_core::resource::DiagnosticPath::is_secret)
                {
                    carina_core::resource::DiagnosticScope::Secret.path(None)
                } else {
                    path
                },
            );
            requirement
        };
        value.visit_resource_refs_for_diagnostics(&mut |reference, _| {
            let identity = reference.identity();
            pending.push_back((
                identity.binding_key(),
                Some(identity.attribute_key()),
                scoped_requirement(reference.diagnostic_path()),
            ));
        });
        value.visit_binding_refs_for_diagnostics(&mut |reference| {
            pending.push_back((
                reference.identity(),
                None,
                scoped_requirement(reference.diagnostic_path()),
            ));
        });
    }

    let upstream_bindings: HashSet<&AbsoluteBindingAddress> = parsed
        .upstream_states
        .iter()
        .map(|upstream| &upstream.binding)
        .collect();
    let mut pending = VecDeque::new();
    for provider in &parsed.providers {
        for (attribute, value) in provider
            .attributes
            .iter()
            .map(|(key, value)| (key.clone(), value))
        {
            let carina_core::parser::ProviderConfigValue::Resolved(value) = value else {
                continue;
            };
            enqueue_value(
                value,
                &ProviderAttributeRequirement {
                    provider: provider.name.clone(),
                    attribute: attribute.clone(),
                    diagnostic_path: None,
                },
                &mut pending,
            );
        }
    }

    let mut visited = HashSet::new();
    let mut referenced_upstreams = HashMap::new();
    while let Some((binding, attribute, required_by)) = pending.pop_front() {
        if !visited.insert((
            binding.clone(),
            attribute.clone(),
            required_by
                .diagnostic_path
                .as_ref()
                .is_some_and(carina_core::resource::DiagnosticPath::is_secret),
        )) {
            continue;
        }
        if upstream_bindings.iter().any(|key| binding.matches(key)) {
            referenced_upstreams
                .entry(binding)
                .and_modify(
                    |previous: &mut (
                        ProviderAttributeRequirement,
                        Option<HashSet<carina_core::resource::DependencyKey<String>>>,
                    )| {
                        if required_by
                            .diagnostic_path
                            .as_ref()
                            .is_some_and(carina_core::resource::DiagnosticPath::is_secret)
                        {
                            previous.0.diagnostic_path =
                                Some(carina_core::resource::DiagnosticScope::Secret.path(None));
                        }
                        match (&mut previous.1, &attribute) {
                            (_, None) => previous.1 = None,
                            (Some(keys), Some(attribute)) => {
                                keys.insert(attribute.clone());
                            }
                            (None, Some(_)) => {}
                        }
                    },
                )
                .or_insert_with(|| (required_by, attribute.map(|key| HashSet::from([key]))));
            continue;
        }

        let Some(resource) = parsed.iter_top_level_resources().find(|resource| {
            resource
                .binding_address()
                .is_some_and(|key| binding.matches(key))
        }) else {
            continue;
        };
        let attributes = match resource {
            carina_core::parser::TopLevelResourceRef::Resource(resource) => {
                std::borrow::Cow::Borrowed(&resource.attributes)
            }
            carina_core::parser::TopLevelResourceRef::LiveComposition(composition) => {
                std::borrow::Cow::Owned(
                    composition
                        .signature
                        .attributes
                        .iter()
                        .filter_map(|(name, attribute)| {
                            attribute.value().map(|value| (name.clone(), value))
                        })
                        .collect(),
                )
            }
            carina_core::parser::TopLevelResourceRef::DataSource(data_source) => {
                std::borrow::Cow::Borrowed(&data_source.attributes)
            }
        };
        if let Some(attribute) = attribute {
            if let Some(value) = attribute.lookup_indexmap(&attributes) {
                enqueue_value(value, &required_by, &mut pending);
            }
        } else {
            for value in attributes.values() {
                enqueue_value(value, &required_by, &mut pending);
            }
        }
    }

    parsed
        .upstream_states
        .iter()
        .filter_map(|upstream| {
            referenced_upstreams
                .get(&carina_core::resource::DependencyKey::new(
                    upstream.binding.clone(),
                ))
                .cloned()
                .map(|(required_by, keys)| ProviderReferencedUpstream {
                    upstream: upstream.clone(),
                    required_by,
                    keys,
                })
        })
        .collect()
}

/// Resolve and read each upstream's published exports by parsing its source
/// directory, deriving its backend, and pulling the state through that backend.
///
/// `cycle_guard` holds canonicalized absolute paths of directories currently
/// being resolved. An upstream whose source canonicalizes to a path already in
/// the guard is a cycle (A → B → A) and produces an error naming the path.
///
/// A missing state is a typed failure. Desired commands retain it as a load
/// error; refresh can omit that upstream without masking other failures.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn load_selected_upstream_states<B: carina_core::resource::BindingAddress>(
    runtime: &crate::runtime::CommandRuntime,
    upstream_states: &[UpstreamState<B>],
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
    cycle_guard: &mut HashSet<CanonicalPath>,
    schemas: &carina_core::schema::SchemaRegistry,
    selected_keys: Option<&HashSet<carina_core::resource::DependencyKey<String>>>,
) -> Result<LoadedUpstreamBindings, crate::error::UpstreamLoadFailure> {
    load_selected_upstream_states_with_authored_payloads(
        runtime,
        upstream_states,
        base_dir,
        provider_context,
        cycle_guard,
        schemas,
        selected_keys,
        &[],
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn load_selected_upstream_states_with_authored_payloads<
    B: carina_core::resource::BindingAddress,
>(
    runtime: &crate::runtime::CommandRuntime,
    upstream_states: &[UpstreamState<B>],
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
    cycle_guard: &mut HashSet<CanonicalPath>,
    schemas: &carina_core::schema::SchemaRegistry,
    selected_keys: Option<&HashSet<carina_core::resource::DependencyKey<String>>>,
    authored: &[Value],
) -> Result<LoadedUpstreamBindings, crate::error::UpstreamLoadFailure> {
    let mut result = AdmittedRemoteBindings::new();

    for us in upstream_states {
        let identity = carina_core::upstream_exports::UpstreamSourceIdentity::resolve(us, base_dir)
            .and_then(|identity| {
                identity.source().metadata()?;
                Ok(identity)
            })
            .map_err(|e| {
                AppError::Config(format!(
                    "upstream_state '{}': cannot resolve source '{}': {}",
                    us.binding,
                    us.source.display(),
                    e
                ))
            })?;
        let source_abs = identity.source();

        let source_identity = source_abs.identity();
        if !cycle_guard.insert(source_identity.clone()) {
            return Err(AppError::Config(format!(
                "upstream_state '{}': cycle detected at {}",
                us.binding,
                source_abs.display()
            ))
            .into());
        }

        let backend_result =
            build_upstream_backend(runtime, &identity, provider_context, cycle_guard, schemas)
                .await;
        cycle_guard.remove(&source_identity);
        let (backend, metadata) = backend_result?;

        let published_exports = backend.read_published_exports().await.map_err(|error| {
            AppError::Backend(carina_state::BackendError::UpstreamExportRead(Box::new(
                carina_state::backend::UpstreamExportReadError {
                    binding: us.binding.to_string(),
                    error,
                },
            )))
        })?;
        match published_exports {
            Some(exports) => {
                let exports = crate::wiring::settle_upstream_admission(
                    carina_core::validation::deferred_types::TypeCheckSession::run(
                        provider_context,
                        |session| {
                            metadata.decode_and_admit_with_authored_payloads(
                                exports
                                    .values()
                                    .iter()
                                    .filter(|(key, _)| {
                                        selected_keys.is_none_or(|keys| {
                                            keys.iter().any(|selected| selected.matches(key))
                                        })
                                    })
                                    .map(|(key, value)| (key.clone(), value)),
                                session,
                                authored,
                            )
                        },
                    ),
                )?;
                result.insert(metadata.binding().to_owned(), exports);
            }
            None => {
                return Err(crate::error::UpstreamLoadFailure::MissingState {
                    binding: us.binding.to_string(),
                    source: Box::new(source_abs.clone()),
                });
            }
        }
    }

    Ok(LoadedUpstreamBindings(result))
}

/// A saved snapshot must retain every planned key and still pass admission.
/// Check this before state writes, binding installation or apply confirmation.
pub(crate) fn admit_saved_upstream_snapshot(
    runtime: &crate::runtime::CommandRuntime,
    sources: &[UpstreamSource],
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
    schemas: &carina_core::schema::SchemaRegistry,
    values: &BTreeMap<String, BTreeMap<String, Value>>,
    apply_target: crate::commands::apply::ApplyTarget<'_>,
) -> Result<LoadedUpstreamBindings, AppError> {
    let mut admitted = AdmittedRemoteBindings::new();
    for source in sources {
        let binding = source.binding.to_string();
        let Some(values) = values.get(&binding) else {
            continue;
        };
        let identity = carina_core::upstream_exports::UpstreamSourceIdentity::resolve(
            &carina_core::parser::ExpandedUpstreamState {
                binding: source.binding.clone(),
                source: source.source.clone(),
            },
            base_dir,
        )
        .map_err(|error| AppError::UpstreamSourceResolution {
            binding: binding.clone(),
            source_path: source.source.clone(),
            error,
        })?;
        let metadata = runtime.upstream_source(&identity, provider_context, schemas)?;
        let exports = crate::wiring::settle_upstream_admission(
            carina_core::validation::deferred_types::TypeCheckSession::run(
                provider_context,
                |session| metadata.admit_snapshot(values.clone(), session),
            ),
        )
        .and_then(|exports| {
            if exports.len() != values.len() {
                Err(crate::error::UpstreamLoadFailure::DroppedSavedKeys)
            } else {
                Ok(exports)
            }
        })
        .map_err(|error| {
            crate::commands::apply::classify_upstream_snapshot_error(&binding, apply_target, error)
        })?;
        admitted.insert(binding, exports);
    }
    Ok(LoadedUpstreamBindings(admitted))
}

/// Fixture-only loader retaining the fixture source and admission policy.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn load_fixture_upstream_states(
    upstream_states: &[UpstreamState<AbsoluteBindingAddress>],
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
) -> Result<LoadedUpstreamBindings, AppError> {
    let mut remote_bindings = AdmittedRemoteBindings::new();
    for us in upstream_states {
        let dir = base_dir.join(&us.source).unwrap();
        let state_path = dir
            .join(carina_state::LocalBackend::DEFAULT_STATE_FILE)
            .unwrap();
        let exports = state_path
            .read()
            .ok()
            .map(|bytes| carina_state::PublishedExports::from_state_bytes(&bytes))
            .transpose()?
            .ok_or_else(|| {
                AppError::Config(format!(
                    "upstream_state '{}': no state found at {}",
                    us.binding,
                    dir.display()
                ))
            })?;
        let bindings = carina_core::validation::deferred_types::with_session_for_test(
            provider_context,
            |session| {
                carina_core::upstream_exports::ResolvedUpstreamSource::for_test(
                    us.binding.as_str(),
                    None,
                )
                .decode_and_admit(
                    exports
                        .values()
                        .iter()
                        .map(|(key, value)| (key.clone(), value)),
                    session,
                )
                .map_err(|error| AppError::UpstreamExportAdmission(Box::new(error)))
            },
        )?;
        remote_bindings.insert(us.binding.to_string(), bindings);
    }
    Ok(LoadedUpstreamBindings(remote_bindings))
}

#[cfg(test)]
pub(crate) async fn load_upstream_states<B: carina_core::resource::BindingAddress>(
    runtime: &crate::runtime::CommandRuntime,
    upstream_states: &[UpstreamState<B>],
    base_dir: &ResolvedPath,
    provider_context: &ProviderContext,
    cycle_guard: &mut HashSet<CanonicalPath>,
) -> Result<AdmittedRemoteBindings, AppError> {
    load_selected_upstream_states(
        runtime,
        upstream_states,
        base_dir,
        provider_context,
        cycle_guard,
        &carina_core::schema::SchemaRegistry::new(),
        None,
    )
    .await
    .map(|loaded| loaded.0)
    .map_err(AppError::from)
}

/// Resolve an upstream's backend: parse its `.crn`, walk its own upstream
/// chain (cycle detection only — never state I/O — see
/// carina-rs/carina#2608), then build the backend honoring local-path
/// anchoring.
async fn build_upstream_backend(
    runtime: &crate::runtime::CommandRuntime,
    identity: &carina_core::upstream_exports::UpstreamSourceIdentity,
    provider_context: &ProviderContext,
    cycle_guard: &mut HashSet<CanonicalPath>,
    schemas: &carina_core::schema::SchemaRegistry,
) -> Result<
    (
        ResolvedReadBackend,
        std::sync::Arc<carina_core::upstream_exports::ResolvedUpstreamSource>,
    ),
    AppError,
> {
    let color_mode = runtime.color_mode();
    let loaded = runtime.upstream_source(identity, provider_context, schemas)?;
    let source_abs = loaded.source();

    // Walk the upstream's own `upstream_state` chain so cycles longer
    // than one hop still surface — but do NOT fetch their state from
    // S3 (or any other backend). The downstream only needs this
    // upstream's own exports; pulling B's transitive upstreams forces
    // A's runtime credentials to cover state buckets B happens to use
    // internally, puncturing the encapsulation that `exports.crn` is
    // supposed to provide (carina-rs/carina#2608).
    Box::pin(walk_upstream_cycles_only(
        loaded.upstream_states(),
        source_abs,
        &carina_core::upstream_exports::UpstreamBootstrapContext::from_runtime(provider_context),
        cycle_guard,
    ))
    .await?;

    // Anchor local-backend state paths and the backend lock at the upstream's
    // source directory. A pending migration in the upstream must read the old
    // locked backend just like a top-level read command.
    let backend = resolve_backend_for_read(
        color_mode,
        source_abs,
        &source_abs.source_label(),
        loaded.backend(),
        BackendLockRequirement::AllowMissing,
        ReadBackendWarningPolicy::UpstreamSource {
            source_dir: source_abs,
            runtime,
        },
    )
    .await
    .map_err(|error| error.with_upstream_state_source(&source_abs.source_label()))?;
    Ok((backend, loaded))
}

/// Walk an upstream's transitive `upstream_state` chain *without*
/// performing any state I/O. Detects cycles (as `load_upstream_states`
/// did) but never fetches a state file from a backend — the downstream
/// only needs this upstream's own `exports`, which arrives through the
/// upstream's *own* state file fetched directly by
/// [`load_upstream_states`]. See carina-rs/carina#2608 for the
/// authorization-leak problem the I/O-free walk fixes.
///
/// Returns `Ok(())` on success; the caller does not consume any
/// bindings — there are none.
async fn walk_upstream_cycles_only<B: carina_core::resource::BindingAddress>(
    upstream_states: &[UpstreamState<B>],
    base_dir: &ResolvedPath,
    bootstrap: &carina_core::upstream_exports::UpstreamBootstrapContext,
    cycle_guard: &mut HashSet<CanonicalPath>,
) -> Result<(), AppError> {
    for us in upstream_states {
        let source_abs = base_dir
            .join_display(&base_dir.persisted_path().display().join(&us.source))
            .and_then(|source| {
                source.metadata()?;
                Ok(source)
            })
            .map_err(|e| {
                AppError::Config(format!(
                    "upstream_state '{}': cannot resolve source '{}': {}",
                    us.binding,
                    us.source.display(),
                    e
                ))
            })?;

        let source_identity = source_abs.identity();
        if !cycle_guard.insert(source_identity.clone()) {
            return Err(AppError::Config(format!(
                "upstream_state '{}': cycle detected at {}",
                us.binding,
                source_abs.display()
            )));
        }

        // Parse the upstream so we can see its own `upstream_state`
        // blocks. We deliberately do NOT touch its backend.
        let loaded = bootstrap
            .load_metadata(&source_abs)
            .map_err(|e| AppError::Config(format!("upstream_state '{}': {}", us.binding, e)));

        let result = match loaded {
            Ok(loaded) => {
                Box::pin(walk_upstream_cycles_only(
                    &loaded.parsed.upstream_states,
                    &source_abs,
                    bootstrap,
                    cycle_guard,
                ))
                .await
            }
            Err(e) => Err(e),
        };

        cycle_guard.remove(&source_identity);
        result?;
    }
    Ok(())
}

#[cfg(test)]
fn resolve_file_for_test<E>(
    parsed: carina_core::parser::ExpandedFile<E>,
    _base_dir: &Path,
) -> carina_core::parser::ExpandedFile<E> {
    parsed
}

#[cfg(test)]
mod load_upstream_states_tests {
    use super::*;
    use carina_core::parser::{ProviderConfiguration, ProviderConfigurations};
    #[cfg(test)]
    use std::fs;

    #[tokio::test]
    async fn round4_loader_defers_unknown_types_without_changing_static_discovery() {
        for (main, declaration) in [
            (
                "fn upstream_only(value: Foo): Foo { value }\nlet unrelated = upstream_only('upstream-only')\nlet seed = 7\n",
                "count: Int = seed",
            ),
            ("let seed = 7\n", "count: Foo = seed"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let upstream = root.path().join("upstream");
            let downstream = root.path().join("downstream");
            fs::create_dir(&upstream).unwrap();
            fs::create_dir(&downstream).unwrap();
            write_upstream_admission_source(&upstream, declaration);
            fs::write(upstream.join("main.crn"), main).unwrap();
            fs::write(downstream.join("main.crn"), "provider mock {}\nlet orgs = upstream_state { source = '../upstream' }\nexports { selected: Int = orgs.count }\n").unwrap();
            write_state(&upstream, &[("count", serde_json::json!(73))]);
            let runtime = crate::test_support::TestCommandRuntime::new();
            let ambient = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
            let base = ResolvedPath::new(&downstream).unwrap();
            let parsed = load_configuration_with_config(
                &base,
                &ambient,
                &carina_core::schema::SchemaRegistry::new(),
            )
            .unwrap()
            .parsed
            .into_parsed();
            let wiring = crate::wiring::WiringContext::new_for_test_with_provider_phase(
                &runtime,
                vec![Box::new(EnumMetadataFactory)],
                &parsed.providers,
            );
            let context = wiring.provider_context().with_runtime(&ambient);
            assert!(context.custom_types_loaded());
            let parsed = parsed.into_expanded(wiring.schemas(), &context).unwrap();
            let loaded = load_selected_upstream_states(
                &runtime,
                &parsed.upstream_states,
                &base,
                &context,
                &mut seed_cycle_guard(&base),
                wiring.schemas(),
                None,
            )
            .await
            .map(|loaded| loaded.0)
            .map_err(AppError::from)
            .expect("plan and live-apply loaders must use bootstrap parsing");
            assert_eq!(
                loaded["orgs"]["count"],
                Value::Concrete(ConcreteValue::Int(73))
            );

            let snapshot = std::collections::BTreeMap::from([(
                "orgs".into(),
                BTreeMap::from([("count".into(), Value::Concrete(ConcreteValue::Int(73)))]),
            )]);
            let saved = admit_saved_upstream_snapshot(
                &runtime,
                &[UpstreamSource {
                    binding: absolute_binding("orgs"),
                    source: "../upstream".into(),
                }],
                &base,
                &context,
                wiring.schemas(),
                &snapshot,
                crate::commands::apply::ApplyTarget::Project(&downstream),
            )
            .expect("saved-apply admission must also use bootstrap parsing");
            assert_eq!(saved.as_admitted(), &loaded);

            let managed_current = HashMap::new();
            let data_source_values =
                carina_core::data_source_value::DataSourceValues::from_data_sources(
                    &parsed.data_sources,
                    |_| {
                        carina_core::data_source_value::DataSourceValue::deferred_to_apply(
                            Vec::new(),
                        )
                    },
                );
            let check_consumer = |remote_bindings: &AdmittedRemoteBindings| {
                let bindings = carina_core::binding_index::ResolvedBindings::pre_apply_live(
                    carina_core::binding_index::LivePreApplyInputs {
                        managed: &parsed.resources,
                        compositions: &parsed.compositions,
                        managed_current: &managed_current,
                        data_source_values: &data_source_values,
                        remote_bindings,
                        wait_aliases: &[],
                    },
                );
                carina_core::validation::deferred_types::with_session_for_test(
                    &context,
                    |session| {
                        carina_core::validation::check_export_values_pre_apply(
                            &parsed.export_params,
                            &bindings,
                            session,
                            carina_core::parser::retained::ProjectedPhase::plan_context(
                                &carina_core::resource::knowledge::KnowledgeContext::plan(
                                    &bindings,
                                ),
                            ),
                        )
                    },
                )
            };
            assert!(check_consumer(&loaded).is_ok());
            if declaration == "count: Foo = seed" {
                write_state(&upstream, &[("count", serde_json::json!("wrong kind"))]);
                let loaded = load_selected_upstream_states(
                    &runtime,
                    &parsed.upstream_states,
                    &base,
                    &context,
                    &mut seed_cycle_guard(&base),
                    wiring.schemas(),
                    None,
                )
                .await
                .map(|loaded| loaded.0)
                .map_err(AppError::from)
                .unwrap();
                assert_eq!(
                    loaded["orgs"]["count"],
                    Value::Concrete(ConcreteValue::String("wrong kind".into()))
                );
                let error =
                    check_consumer(&loaded).expect_err("consumer must check the actual value");
                assert!(
                    error.contains("selected") && error.contains("expected Int, got string"),
                    "{error}"
                );
                assert!(!error.contains("upstream export 'orgs.count'"), "{error}");
            }
            assert!(!downstream.join("carina.state.json").exists());
        }
    }

    #[tokio::test]
    async fn review_1_stale_nested_null_is_never_decoded() {
        let dir = tempfile::tempdir().unwrap();
        write_upstream_admission_source(dir.path(), "count: Int = seed");
        write_state(
            dir.path(),
            &[
                ("count", serde_json::json!(42)),
                ("retired", serde_json::json!(["legacy", null])),
            ],
        );
        let loaded = load_upstream_admission_fixture(dir.path()).await.unwrap();
        assert_eq!(loaded["orgs"].len(), 1);
        assert_eq!(
            loaded["orgs"]["count"],
            Value::Concrete(ConcreteValue::Int(42))
        );
    }

    #[tokio::test]
    async fn review_3_unavailable_source_surface_installs_all_supplied_exports() {
        for (main, declarations) in [
            (
                "let seed = 7\nlet missing = use { source = './missing-module' }\nlet instance = missing {}\n",
                "count: Int = seed",
            ),
            (
                "let seed = 7\nlet thing = mock.test.resource { name = 'upstream' }\n",
                "count: Int = seed\nhandle = thing",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_upstream_admission_source(dir.path(), declarations);
            fs::write(dir.path().join("main.crn"), main).unwrap();
            write_state(
                dir.path(),
                &[
                    ("count", serde_json::json!("unchecked value")),
                    ("legacy", serde_json::json!(true)),
                ],
            );
            let loaded = load_upstream_admission_fixture(dir.path())
                .await
                .expect("unavailable source declarations leave values for consumer checks");
            assert_eq!(loaded["orgs"].len(), 2);
            assert_eq!(
                loaded["orgs"]["count"],
                Value::Concrete(ConcreteValue::String("unchecked value".into()))
            );
        }
    }

    #[tokio::test]
    async fn review_8_source_metadata_is_reused_but_state_is_read_fresh() {
        let dir = tempfile::tempdir().unwrap();
        write_upstream_admission_source(dir.path(), "count: Int = seed");
        write_state(dir.path(), &[("count", serde_json::json!(42))]);
        let runtime = crate::test_support::TestCommandRuntime::new();
        let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let schemas = carina_core::schema::SchemaRegistry::new();
        let sources = [UpstreamState {
            binding: absolute_binding("orgs"),
            source: dir.path().to_path_buf(),
        }];
        let base = ResolvedPath::new(dir.path().parent().unwrap()).unwrap();
        let first = load_selected_upstream_states(
            &runtime,
            &sources,
            &base,
            &context,
            &mut HashSet::new(),
            &schemas,
            None,
        )
        .await
        .map(|loaded| loaded.0)
        .map_err(AppError::from)
        .unwrap();
        assert_eq!(
            first["orgs"]["count"],
            Value::Concrete(ConcreteValue::Int(42))
        );
        fs::write(dir.path().join("exports.crn"), "not valid source syntax").unwrap();
        write_state(dir.path(), &[("count", serde_json::json!(43))]);
        let fresh_state = load_selected_upstream_states(
            &runtime,
            &sources,
            &base,
            &context,
            &mut HashSet::new(),
            &schemas,
            None,
        )
        .await
        .map(|loaded| loaded.0)
        .map_err(AppError::from)
        .expect("one command must reuse its captured source metadata");
        assert_eq!(
            fresh_state["orgs"]["count"],
            Value::Concrete(ConcreteValue::Int(43))
        );
        assert!(
            load_selected_upstream_states(
                &crate::test_support::TestCommandRuntime::new(),
                &sources,
                &base,
                &context,
                &mut HashSet::new(),
                &schemas,
                None,
            )
            .await
            .map(|loaded| loaded.0)
            .map_err(AppError::from)
            .is_err(),
            "a new command must parse source again"
        );
    }

    #[tokio::test]
    async fn review_4_provider_scope_admits_only_referenced_export_keys() {
        let (_temp, downstream, parsed) =
            crate::provider_upstream_test_support::provider_upstream_fixture();
        let upstream = downstream.parent().unwrap().join("upstream");
        fs::write(upstream.join("exports.crn"), "exports { role_arn: String = 'authored'\nregion: String = 'authored'\npoisoned: list(String) = []\nunrelated: Int = 1 }\n").unwrap();
        write_state(
            &upstream,
            &[
                (
                    "role_arn",
                    serde_json::json!("arn:aws:iam::123456789012:role/upstream"),
                ),
                ("region", serde_json::json!("region-value")),
                ("poisoned", serde_json::json!([null])),
                ("unrelated", serde_json::json!("invalid Int")),
            ],
        );
        let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let schemas = carina_core::schema::SchemaRegistry::new();
        let mut parsed = parsed.into_expanded(&schemas, &context).unwrap();
        parsed.providers[0].attributes.insert(
            "region",
            carina_core::resource::PublicValue::admit(root_resource_ref("mgmt", "region"))
                .unwrap()
                .into(),
        );

        let loaded = load_and_resolve_read_only_provider_configs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &ResolvedPath::new(&downstream).unwrap(),
            &context,
            &schemas,
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        .expect("unrelated invalid exports must not block provider-only commands");
        assert_eq!(loaded.remote_bindings().as_admitted()["mgmt"].len(), 2);
        assert!(loaded.remote_bindings().as_admitted()["mgmt"].contains_key("region"));
        assert!(!loaded.remote_bindings().as_admitted()["mgmt"].contains_key("unrelated"));
    }

    #[tokio::test]
    async fn issue_4304_3a_review2_read_only_and_desired_provider_inputs_are_distinct() {
        let temp = tempfile::tempdir().unwrap();
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers.push(ProviderConfig {
            name: "test".into(),
            attributes: Default::default(),
            default_tags: [(
                "Owner",
                Value::Concrete(ConcreteValue::String("carina".into())),
            )]
            .into_iter()
            .map(|(key, value)| {
                (
                    key,
                    carina_core::resource::PublicValue::admit(value).unwrap(),
                )
            })
            .collect(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        });
        let parsed = resolve_file_for_test(parsed, temp.path());
        let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let schemas = carina_core::schema::SchemaRegistry::new();
        let base = ResolvedPath::new(temp.path()).unwrap();
        let desired = load_and_resolve_provider_configs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &base,
            &context,
            &schemas,
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        .unwrap();
        let read_only = load_and_resolve_read_only_provider_configs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &base,
            &context,
            &schemas,
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        .unwrap();
        assert_ne!(
            std::any::type_name_of_val(desired.configs()),
            std::any::type_name_of_val(read_only.configs()),
            "read/delete configs must not authorize desired inputs",
        );
        assert!(
            desired.configs().as_provider_configs()[0]
                .default_tags
                .contains_key("Owner")
        );
    }

    struct EnumMetadataFactory;
    impl carina_core::provider::ProviderFactory for EnumMetadataFactory {
        fn name(&self) -> &str {
            "mock"
        }
        fn display_name(&self) -> &str {
            "mock enum metadata"
        }

        fn validate_config(
            &self,
            _: &carina_core::provider::CanonicalProviderConfigAttributes,
            _: &carina_core::provider::ProviderValidationInputs,
        ) -> carina_core::provider::ProviderResult<()> {
            Ok(())
        }
        fn create_provider(
            &self,
            _: &carina_core::provider::ProviderSession,
            _: carina_core::provider::InitializeOutcomeMint,
        ) -> carina_core::provider::BoxFuture<
            '_,
            carina_core::provider::ProviderResult<carina_core::provider::ProviderInitialization>,
        > {
            unreachable!(
                "upstream admission uses installed metadata without provider initialization"
            )
        }
        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            vec![
                carina_provider_mock::unique_list_schema()
                    .validate()
                    .unwrap(),
                carina_core::schema::ResourceSchema::new("test.Upstream")
                    .attribute(
                        carina_core::schema::AttributeSchema::provider_populated(
                            "count",
                            carina_core::schema::AttributeType::int(),
                        )
                        .build(),
                    )
                    .validate()
                    .unwrap(),
            ]
        }
        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                Default::default(),
                Default::default(),
                Vec::new(),
            )
            .unwrap()
        }
    }

    #[tokio::test]
    async fn round2_5_cached_source_keeps_each_binding_identity() {
        let dir = tempfile::tempdir().unwrap();
        write_upstream_admission_source(dir.path(), "count: Int = seed");
        write_state(dir.path(), &[("count", serde_json::json!(42))]);
        let runtime = crate::test_support::TestCommandRuntime::new();
        let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let upstreams = ["orgs", "again"].map(|name| UpstreamState {
            binding: absolute_binding(name),
            source: dir.path().to_path_buf(),
        });
        let loaded = load_upstream_states(
            &runtime,
            &upstreams,
            &ResolvedPath::new(dir.path().parent().unwrap()).unwrap(),
            &context,
            &mut HashSet::new(),
        )
        .await
        .unwrap();
        assert_eq!(loaded.len(), 2);
        for binding in ["orgs", "again"] {
            assert_eq!(
                loaded[binding]["count"],
                Value::Concrete(ConcreteValue::Int(42))
            );
        }
    }

    #[tokio::test]
    async fn round1_7_empty_schema_load_cannot_poison_loaded_admission() {
        let dir = tempfile::tempdir().unwrap();
        write_upstream_admission_source(dir.path(), "claim = producer.count");
        fs::write(
            dir.path().join("main.crn"),
            "provider mock {}\nlet producer = mock.test.Upstream {}\n",
        )
        .unwrap();
        write_state(
            dir.path(),
            &[("claim", serde_json::json!("unchecked during bootstrap"))],
        );
        let runtime = crate::test_support::TestCommandRuntime::new();
        let empty = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let providers =
            carina_core::parser::parse_file("provider mock {}", Path::new("providers.crn"), &empty)
                .unwrap()
                .providers;
        let wiring = crate::wiring::WiringContext::new_for_test_with_provider_phase(
            &runtime,
            vec![Box::new(EnumMetadataFactory)],
            &providers,
        );
        let context = wiring.provider_context().with_runtime(&empty);
        let source = [UpstreamState {
            binding: absolute_binding("orgs"),
            source: dir.path().to_path_buf(),
        }];
        let base = ResolvedPath::new(dir.path().parent().unwrap()).unwrap();
        for warm_context in [&empty, &*context] {
            let runtime = crate::test_support::TestCommandRuntime::new();
            load_selected_upstream_states(
                &runtime,
                &source,
                &base,
                warm_context,
                &mut HashSet::new(),
                &carina_core::schema::SchemaRegistry::new(),
                None,
            )
            .await
            .map(|loaded| loaded.0)
            .map_err(AppError::from)
            .unwrap();
            let error = load_selected_upstream_states(
                &runtime,
                &source,
                &base,
                &context,
                &mut HashSet::new(),
                wiring.schemas(),
                None,
            )
            .await
            .map(|loaded| loaded.0)
            .map_err(AppError::from)
            .expect_err("unloaded metadata must not bypass a subsequent loaded source-type check");
            assert!(
                matches!(error, AppError::UpstreamExportAdmission(_)),
                "{error:?}"
            );
        }
    }

    #[test]
    fn round1_6_saved_source_join_keeps_io_error_and_is_not_drift() {
        let root = tempfile::tempdir().unwrap();
        let runtime = crate::test_support::TestCommandRuntime::new();
        let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let error = admit_saved_upstream_snapshot(
            &runtime,
            &[UpstreamSource {
                binding: absolute_binding("orgs"),
                source: "bad\0source".into(),
            }],
            &ResolvedPath::new(root.path()).unwrap(),
            &context,
            &carina_core::schema::SchemaRegistry::new(),
            &std::collections::BTreeMap::from([("orgs".into(), std::collections::BTreeMap::new())]),
            crate::commands::apply::ApplyTarget::Project(root.path()),
        )
        .unwrap_err();
        let message = crate::error::format_error_with_source_chain(&error);
        assert!(!message.contains("drifted"), "{message}");
        assert_eq!(error.to_string(), message);
        assert!(std::error::Error::source(&error).is_none());
        let AppError::UpstreamSourceResolution {
            error: io_error, ..
        } = &error
        else {
            panic!("source resolution must retain its typed I/O error: {error:?}");
        };
        assert!(message.ends_with(&io_error.to_string()), "{error:?}");
    }

    #[tokio::test]
    async fn review_10_production_loader_keeps_named_enum_validation_cause() {
        let dir = tempfile::tempdir().unwrap();
        write_upstream_admission_source(
            dir.path(),
            "claim: mock.actions.OidcSubject.ClaimKey = mock.actions.OidcSubject.ClaimKey.repo",
        );
        let runtime = crate::test_support::TestCommandRuntime::new();
        let empty = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let providers =
            carina_core::parser::parse_file("provider mock {}", Path::new("providers.crn"), &empty)
                .unwrap()
                .providers;
        let wiring = crate::wiring::WiringContext::new_for_test_with_provider_phase(
            &runtime,
            vec![Box::new(EnumMetadataFactory)],
            &providers,
        );
        assert!(wiring.schemas().has_managed("mock", "actions.OidcSubject"));
        let context = wiring.provider_context().with_runtime(&empty);
        let value = |api_value: &str| serde_json::json!({"$enum": {"identity": {"provider": "mock", "segments": ["actions", "OidcSubject"], "kind": "ClaimKey"}, "api_value": api_value}});
        let source = [UpstreamState {
            binding: absolute_binding("orgs"),
            source: dir.path().to_path_buf(),
        }];
        let base = ResolvedPath::new(dir.path().parent().unwrap()).unwrap();
        write_state(dir.path(), &[("claim", value("repo"))]);
        let valid = load_selected_upstream_states(
            &runtime,
            &source,
            &base,
            &context,
            &mut HashSet::new(),
            wiring.schemas(),
            None,
        )
        .await
        .map(|loaded| loaded.0)
        .map_err(AppError::from)
        .unwrap();
        assert!(valid["orgs"].contains_key("claim"));
        write_state(dir.path(), &[("claim", value("retired"))]);
        let error = load_selected_upstream_states(
            &runtime,
            &source,
            &base,
            &context,
            &mut HashSet::new(),
            wiring.schemas(),
            None,
        )
        .await
        .map(|loaded| loaded.0)
        .map_err(AppError::from)
        .unwrap_err();
        assert!(error.to_string().contains("orgs.claim"), "{error}");
        assert!(
            std::error::Error::source(&error).is_some(),
            "the production schema-backed validation error must retain its typed cause: {error:?}"
        );
    }

    #[tokio::test]
    async fn r5_cycle_discovery_defers_upstream_values_and_backend() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("upstream")).unwrap();
        fs::write(
            directory.path().join("main.crn"),
            "let upstream = upstream_state { source = './upstream' }\n",
        )
        .unwrap();
        fs::write(directory.path().join("upstream/main.crn"), "let token = env('R5_UPSTREAM_TOKEN')\nbackend local { path = env('R5_UNUSED_BACKEND') }\n").unwrap();
        let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let base = ResolvedPath::new(directory.path()).unwrap();
        let root = load_configuration_for_bootstrap(
            &base,
            &context,
            &carina_core::schema::SchemaRegistry::new(),
        )
        .unwrap();
        walk_upstream_cycles_only(
            &root.parsed.upstream_states,
            &base,
            &carina_core::upstream_exports::UpstreamBootstrapContext::from_runtime(&context),
            &mut HashSet::new(),
        )
        .await
        .unwrap();
    }

    fn write_state(dir: &Path, exports: &[(&str, serde_json::Value)]) {
        let mut state = StateFile::new();
        for (k, v) in exports {
            state.insert_export_json_for_test(*k, v.clone());
        }
        fs::write(
            dir.join(carina_state::LocalBackend::DEFAULT_STATE_FILE),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn provider_resolution_preserves_complete_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers.push(ProviderConfig {
            name: "test".to_string(),
            attributes: (indexmap::IndexMap::<String, _>::from([(
                "region".to_string(),
                Value::Deferred(DeferredValue::FunctionCall {
                    name: carina_core::builtins::BuiltinFunction::upper,
                    args: Vec::new(),
                    source_line: 0.into(),
                }),
            )]))
            .try_into()
            .unwrap(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        });
        let parsed = resolve_file_for_test(parsed, dir.path());

        let error = match load_and_resolve_provider_configs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        {
            Ok(_) => panic!("invalid provider function call must fail resolution"),
            Err(error) => error,
        };

        assert!(
            matches!(&error, AppError::ProviderAttributeResolution(_)),
            "ParseError must remain typed in AppError: {error:?}"
        );
        let rendered = error.to_string();
        assert_eq!(
            rendered
                .matches("upper() expects 1 argument (string), got 0")
                .count(),
            1,
            "{rendered}"
        );
        assert!(std::error::Error::source(&error).is_none());
    }

    #[tokio::test]
    async fn provider_resolution_preserves_complete_invariant_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers.push(ProviderConfig {
            name: "test".to_string(),
            attributes: (indexmap::IndexMap::<String, _>::from([(
                "region".to_string(),
                root_resource_ref("missing", "region"),
            )]))
            .try_into()
            .unwrap(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        });
        let parsed = resolve_file_for_test(parsed, dir.path());

        let error = match load_and_resolve_provider_configs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        {
            Ok(_) => panic!("unresolved provider config must fail the resolved invariant"),
            Err(error) => error,
        };

        assert!(matches!(&error, AppError::ProviderConfigInvariant(_)));
        let rendered = error.to_string();
        assert_eq!(rendered.matches("missing.region").count(), 1, "{rendered}");
        assert!(std::error::Error::source(&error).is_none());
    }

    #[tokio::test]
    async fn provider_reference_scope_ignores_default_tag_upstream_values() {
        let temp = tempfile::tempdir().unwrap();
        let referenced = temp.path().join("referenced");
        let unrelated = temp.path().join("unrelated");
        fs::create_dir_all(&referenced).unwrap();
        fs::create_dir_all(&unrelated).unwrap();
        for directory in [&referenced, &unrelated] {
            fs::write(
                directory.join("main.crn"),
                r#"backend local { path = "carina.state.json" }"#,
            )
            .unwrap();
        }
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers.push(ProviderConfig {
            name: "test".to_string(),
            attributes: Default::default(),
            default_tags: (indexmap::IndexMap::<String, _>::from([(
                "Owner".to_string(),
                root_resource_ref("mgmt", "owner"),
            )]))
            .try_into()
            .unwrap(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        });
        parsed.upstream_states.extend([
            UpstreamState {
                binding: absolute_binding("mgmt"),
                source: referenced,
            },
            UpstreamState {
                binding: absolute_binding("unrelated"),
                source: unrelated,
            },
        ]);
        let parsed = resolve_file_for_test(parsed, temp.path());

        let inputs = load_and_resolve_read_only_provider_configs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &carina_core::paths::ResolvedPath::new(temp.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        .expect("read/delete provider construction must not load tag-only upstreams");
        assert!(!inputs.configs().configurations().is_empty());
    }

    #[tokio::test]
    async fn provider_reference_scope_follows_resource_refs_to_upstream_state() {
        let (_temp, downstream, parsed) =
            crate::provider_upstream_test_support::provider_upstream_fixture();
        let mut parsed = parsed
            .into_expanded(
                &carina_core::schema::SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .expect("provider upstream fixture has no parser placeholders");
        parsed.providers[0].attributes.insert(
            "role_arn".to_string(),
            carina_core::resource::PublicValue::admit(root_resource_ref("bridge", "role_arn"))
                .unwrap()
                .into(),
        );
        let mut bridge: Resource = Resource::with_provider("test", "thing", "bridge", None);
        bridge.binding = Some(absolute_binding("bridge"));
        bridge.set_attr(
            "role_arn".to_string(),
            root_resource_ref("relay", "role_arn"),
        );
        let mut relay: Resource = Resource::with_provider("test", "thing", "relay", None);
        relay.binding = Some(absolute_binding("relay"));
        relay.set_attr(
            "role_arn".to_string(),
            root_resource_ref("mgmt", "role_arn"),
        );
        parsed.resources.push(bridge); // allow: direct — fixture test inspection
        parsed.resources.push(relay); // allow: direct — fixture test inspection
        let parsed = resolve_file_for_test(parsed, &downstream);

        let inputs = load_and_resolve_read_only_provider_configs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        .expect("provider scope must load upstreams reached through resource attributes");

        assert_eq!(
            inputs.configs().configurations()[0]
                .attributes()
                .get("role_arn")
                .map(|value| value.as_value()),
            Some(&Value::Concrete(ConcreteValue::String(
                "arn:aws:iam::123456789012:role/upstream".into()
            )))
        );
    }

    #[test]
    fn provider_reference_scope_resource_walk_is_cycle_safe() {
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers.push(ProviderConfig {
            name: "test".to_string(),
            attributes: (indexmap::IndexMap::<String, _>::from([(
                "value".to_string(),
                root_resource_ref("a", "value"),
            )]))
            .try_into()
            .unwrap(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        });
        for (binding, target) in [("a", "b"), ("b", "a")] {
            let mut resource: Resource = Resource::with_provider("test", "thing", binding, None);
            resource.binding = Some(absolute_binding(binding));
            resource.set_attr("value".to_string(), root_resource_ref(target, "value"));
            parsed.resources.push(resource); // allow: direct — fixture test inspection
        }
        let parsed = resolve_file_for_test(parsed, Path::new("."));

        assert!(provider_referenced_upstream_states(&parsed).is_empty());
    }

    #[tokio::test]
    async fn load_upstream_states_reads_exports_from_source_backend() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("exports.crn"),
            "exports { account_id: String = 'fixture' }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("main.crn"),
            r#"backend local { path = "carina.state.json" }"#,
        )
        .unwrap();
        write_state(dir.path(), &[("account_id", serde_json::json!("123"))]);

        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("orgs"),
            source: dir.path().to_path_buf(),
        }];

        let base_dir = dir.path().parent().unwrap();
        let result = load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &upstream_states,
            &carina_core::paths::ResolvedPath::new(base_dir).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut HashSet::new(),
        )
        .await
        .unwrap();

        assert_eq!(
            result["orgs"]["account_id"],
            Value::Concrete(ConcreteValue::String("123".into()))
        );
    }

    #[tokio::test]
    async fn upstream_export_violating_declared_int_type_is_rejected() {
        assert_upstream_export_rejected(
            "count: Int = seed",
            "count",
            serde_json::json!(7),
            serde_json::json!("stale-string"),
            &["count"],
        )
        .await;
    }

    #[tokio::test]
    async fn upstream_export_violating_declared_list_element_type_is_rejected() {
        assert_upstream_export_rejected(
            "labels: list(String) = ['alpha', 'omega']",
            "labels",
            serde_json::json!(["alpha", "omega"]),
            serde_json::json!(["alpha", false]),
            &["labels"],
        )
        .await;
    }

    #[tokio::test]
    async fn upstream_top_level_null_export_stays_absent() {
        let dir = tempfile::tempdir().unwrap();
        write_upstream_admission_source(dir.path(), "count: Int = seed");
        write_state(dir.path(), &[("count", serde_json::Value::Null)]);

        let bindings = load_upstream_admission_fixture(dir.path())
            .await
            .expect("a top-level null export means absence, not corruption");
        let exports = bindings
            .get("orgs")
            .expect("an existing upstream snapshot must remain loaded");
        assert!(
            exports.is_empty(),
            "a top-level null export must stay absent, got: {exports:?}",
        );
    }

    #[tokio::test]
    async fn upstream_stale_undeclared_export_key_is_omitted_without_error() {
        // pending decision (iii): stale undeclared upstream export keys
        let dir = tempfile::tempdir().unwrap();
        write_upstream_admission_source(
            dir.path(),
            "count: Int = seed\nretired: String = 'once-declared'",
        );
        write_state(
            dir.path(),
            &[
                ("count", serde_json::json!(42)),
                ("retired", serde_json::json!("persisted-retired-value")),
            ],
        );
        let bindings = load_upstream_admission_fixture(dir.path())
            .await
            .expect("both declared exports must load before removing a declaration");
        assert_eq!(bindings["orgs"].len(), 2);
        assert_eq!(
            bindings["orgs"]["retired"],
            Value::Concrete(ConcreteValue::String("persisted-retired-value".into())),
        );

        // Leave the persisted snapshot intact while removing its source declaration.
        fs::write(
            dir.path().join("exports.crn"),
            "exports { count: Int = seed }\n",
        )
        .unwrap();
        let bindings = load_upstream_admission_fixture(dir.path())
            .await
            .expect("a stale undeclared upstream export key must not be an error");
        assert_eq!(
            bindings["orgs"]["count"],
            Value::Concrete(ConcreteValue::Int(42))
        );
        assert!(
            !bindings["orgs"].contains_key("retired"),
            "stale undeclared upstream export 'orgs.retired' must be omitted without error; installed {:?}",
            bindings["orgs"],
        );
    }

    #[tokio::test]
    async fn upstream_export_with_nested_list_null_is_rejected_without_compacting() {
        assert_upstream_export_rejected(
            "labels: list(String) = ['alpha', 'omega']",
            "labels",
            serde_json::json!(["alpha", "omega"]),
            serde_json::json!(["alpha", null, "omega"]),
            &["labels", "[1]"],
        )
        .await;
    }

    #[tokio::test]
    async fn upstream_export_with_nested_map_null_is_rejected_without_dropping_key() {
        assert_upstream_export_rejected(
            "labels: map(String) = { primary = 'alpha' }",
            "labels",
            serde_json::json!({"primary": "alpha"}),
            serde_json::json!({"primary": null}),
            &["labels", "primary"],
        )
        .await;
    }

    #[tokio::test]
    async fn upstream_export_with_null_required_struct_member_is_rejected() {
        assert_upstream_export_rejected(
            "account: struct { id: String, active: Bool } = { id = 'account-id' active = true }",
            "account",
            serde_json::json!({"id": "account-id", "active": true}),
            serde_json::json!({"id": null, "active": true}),
            &["account", "id"],
        )
        .await;
    }

    #[tokio::test]
    async fn upstream_export_missing_required_struct_member_is_rejected() {
        assert_upstream_export_rejected(
            "account: struct { id: String, active: Bool } = { id = 'account-id' active = true }",
            "account",
            serde_json::json!({"id": "account-id", "active": true}),
            serde_json::json!({"active": true}),
            &["account", "id"],
        )
        .await;
    }

    fn write_upstream_admission_source(dir: &Path, declarations: &str) {
        fs::write(dir.join("main.crn"), "let seed = 7\n").unwrap();
        fs::write(
            dir.join("exports.crn"),
            format!("exports {{\n{declarations}\n}}\n"),
        )
        .unwrap();
        fs::write(
            dir.join("backend.crn"),
            "backend local { path = 'carina.state.json' }\n",
        )
        .unwrap();
    }

    async fn load_upstream_admission_fixture(
        dir: &Path,
    ) -> Result<AdmittedRemoteBindings, AppError> {
        load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &[UpstreamState {
                binding: absolute_binding("orgs"),
                source: dir.to_path_buf(),
            }],
            &ResolvedPath::new(dir.parent().unwrap()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut HashSet::new(),
        )
        .await
    }

    async fn assert_upstream_export_rejected(
        declarations: &str,
        key: &str,
        valid: serde_json::Value,
        invalid: serde_json::Value,
        error_path: &[&str],
    ) {
        let dir = tempfile::tempdir().unwrap();
        write_upstream_admission_source(dir.path(), declarations);

        // Prove the same declaration, backend and persisted envelope load
        // successfully before replacing only the export value.
        write_state(dir.path(), &[(key, valid.clone())]);
        let bindings = load_upstream_admission_fixture(dir.path())
            .await
            .expect("valid control must load before corrupting the export");
        assert_eq!(bindings["orgs"].len(), 1);
        assert_eq!(
            PersistedExportValue::encode(&bindings["orgs"][key])
                .unwrap()
                .decoded_json(),
            valid,
        );

        write_state(dir.path(), &[(key, invalid)]);
        let error = load_upstream_admission_fixture(dir.path())
            .await
            .expect_err(
                "present invalid upstream export must fail before remote binding installation",
            );
        let message = crate::error::format_error_with_source_chain(&error);
        for fragment in std::iter::once("orgs").chain(error_path.iter().copied()) {
            assert!(
                message.contains(fragment),
                "must name the upstream binding and export path {error_path:?}: {message}",
            );
        }
    }

    #[tokio::test]
    async fn upstream_exports_matching_builtin_declarations_load_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        write_upstream_admission_source(
            dir.path(),
            "count: Int = seed\n\
             enabled: Bool = true\n\
             labels: list(String) = ['authored']\n\
             tags: map(String) = { authored = 'value' }\n\
             account: struct { id: String, active: Bool } = { id = 'authored' active = true }",
        );
        // Persisted values deliberately differ from source expressions:
        // admission must check membership, not recompute the exports.
        let exports = [
            ("count", serde_json::json!(42)),
            ("enabled", serde_json::json!(false)),
            ("labels", serde_json::json!(["persisted", "other"])),
            ("tags", serde_json::json!({"persisted": "tag"})),
            (
                "account",
                serde_json::json!({"id": "persisted", "active": false}),
            ),
        ];
        write_state(dir.path(), &exports);
        let bindings = load_upstream_admission_fixture(dir.path())
            .await
            .expect("valid built-in export types must load");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings["orgs"].len(), exports.len());
        for (key, expected) in &exports {
            assert_eq!(
                &PersistedExportValue::encode(&bindings["orgs"][*key])
                    .unwrap()
                    .decoded_json(),
                expected,
                "orgs.{key} must retain its persisted value",
            );
        }
    }

    #[tokio::test]
    async fn load_upstream_states_preserves_finite_float_bits() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("exports.crn"),
            "exports { ratio: Float = 0.0 }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("main.crn"),
            r#"backend local { path = "carina.state.json" }"#,
        )
        .unwrap();
        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("orgs"),
            source: dir.path().to_path_buf(),
        }];
        for raw in [-0.0, 0.0, f64::MAX] {
            write_state(
                dir.path(),
                &[("ratio", serde_json::to_value(crate::finite(raw)).unwrap())],
            );
            let bindings = load_upstream_states(
                &crate::test_support::TestCommandRuntime::new(),
                &upstream_states,
                &ResolvedPath::new(dir.path().parent().unwrap()).unwrap(),
                &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
                &mut HashSet::new(),
            )
            .await
            .unwrap();
            let Value::Concrete(ConcreteValue::Float(value)) = bindings["orgs"]["ratio"] else {
                panic!("expected float")
            };
            assert_eq!(value.get().to_bits(), raw.to_bits());
        }
    }

    #[tokio::test]
    async fn load_upstream_states_rejects_float_overflow_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("main.crn"),
            r#"backend local { path = "carina.state.json" }"#,
        )
        .unwrap();
        write_state(dir.path(), &[("ratio", serde_json::json!("RAW_FLOAT"))]);
        let state_path = dir
            .path()
            .join(carina_state::LocalBackend::DEFAULT_STATE_FILE);
        let template = fs::read_to_string(&state_path).unwrap();
        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("orgs"),
            source: dir.path().to_path_buf(),
        }];
        for raw in ["1e999", "-1e999", "[1e999]", r#"{"nested":-1e999}"#] {
            let bytes = template.replace("\"RAW_FLOAT\"", raw).into_bytes();
            fs::write(&state_path, &bytes).unwrap();
            let error = load_upstream_states(
                &crate::test_support::TestCommandRuntime::new(),
                &upstream_states,
                &ResolvedPath::new(dir.path().parent().unwrap()).unwrap(),
                &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
                &mut HashSet::new(),
            )
            .await
            .unwrap_err();
            assert!(matches!(error, AppError::Backend(_)), "{error}");
            assert_eq!(fs::read(&state_path).unwrap(), bytes);
        }
    }

    #[tokio::test]
    async fn load_upstream_states_uses_locked_backend_while_migration_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("exports.crn"),
            "exports { account_id: String = 'fixture' }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("main.crn"),
            r#"backend local { path = "new.state.json" }"#,
        )
        .unwrap();

        let mut state = StateFile::new();
        state.insert_export_json_for_test("account_id", serde_json::json!("from-old-backend"));
        fs::write(
            dir.path().join("old.state.json"),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();

        let old_backend = carina_core::parser::parse_file(
            r#"backend local { path = "old.state.json" }"#,
            std::path::Path::new("backend.crn"),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .unwrap()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("backend lock fixture has no parser placeholders")
        .backend
        .unwrap();
        carina_state::BackendLock::for_config(Some(&old_backend))
            .unwrap()
            .save(&carina_core::paths::ResolvedPath::new(dir.path()).unwrap())
            .unwrap();

        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("orgs"),
            source: dir.path().to_path_buf(),
        }];
        let result = load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &upstream_states,
            &carina_core::paths::ResolvedPath::new(dir.path().parent().unwrap()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut HashSet::new(),
        )
        .await
        .unwrap();

        assert_eq!(
            result["orgs"]["account_id"],
            Value::Concrete(ConcreteValue::String("from-old-backend".into()))
        );
    }

    #[tokio::test]
    async fn load_upstream_states_reads_supported_exports_from_future_state() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("exports.crn"),
            "exports { account_id: String = 'fixture' }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("backend.crn"),
            r#"backend local { path = "carina.state.json" }"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("main.crn"),
            "// The upstream fixture is intentionally split across files.\n",
        )
        .unwrap();
        let state = serde_json::json!({
            "version": StateFile::CURRENT_VERSION + 1,
            "exports_version": carina_state::PublishedExports::CURRENT_VERSION,
            "serial": 1,
            "lineage": "future-upstream",
            "carina_version": "future",
            "resources": [{ "future_resource_shape": true }],
            "exports": { "account_id": "123456789012" }
        });
        fs::write(
            dir.path()
                .join(carina_state::LocalBackend::DEFAULT_STATE_FILE),
            state.to_string(),
        )
        .unwrap();

        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("orgs"),
            source: dir.path().to_path_buf(),
        }];
        let result = load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &upstream_states,
            &carina_core::paths::ResolvedPath::new(dir.path().parent().unwrap()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut HashSet::new(),
        )
        .await
        .expect("exports-only upstream read must ignore the future resource schema");

        assert_eq!(
            result["orgs"]["account_id"],
            Value::Concrete(ConcreteValue::String("123456789012".into()))
        );
    }

    #[tokio::test]
    async fn load_upstream_states_errors_on_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(
            dir_a.join("main.crn"),
            r#"let b = upstream_state { source = "../b" }"#,
        )
        .unwrap();
        fs::write(
            dir_b.join("main.crn"),
            r#"let a = upstream_state { source = "../a" }"#,
        )
        .unwrap();

        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("b"),
            source: PathBuf::from("../b"),
        }];

        let mut guard = HashSet::new();
        guard.insert(CanonicalPath::new(&dir_a).unwrap());

        let err = load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &upstream_states,
            &carina_core::paths::ResolvedPath::new(&dir_a).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut guard,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("cycle"), "got: {}", err);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn upstream_cycle_guards_preserve_symlink_diagnostics() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        let link = temp.path().join("link");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let upstreams = [UpstreamState {
            binding: absolute_binding("self"),
            source: link.clone(),
        }];
        let mut guard = seed_cycle_guard(&carina_core::paths::ResolvedPath::new(&real).unwrap());
        let error = load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &upstreams,
            &carina_core::paths::ResolvedPath::new(temp.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut guard,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("cycle detected"), "{error}");
        assert!(error.contains(&link.display().to_string()), "{error}");
        assert!(!error.contains(&real.display().to_string()), "{error}");
        assert_eq!(guard.len(), 1);

        let error = walk_upstream_cycles_only(
            &upstreams,
            &carina_core::paths::ResolvedPath::new(temp.path()).unwrap(),
            &carina_core::upstream_exports::UpstreamBootstrapContext::from_runtime(
                &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            ),
            &mut guard,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("cycle detected"), "{error}");
        assert!(error.contains(&link.display().to_string()), "{error}");
        assert!(!error.contains(&real.display().to_string()), "{error}");
        assert_eq!(guard.len(), 1);
    }

    #[tokio::test]
    async fn load_upstream_states_errors_when_source_missing() {
        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("orgs"),
            source: PathBuf::from("/nonexistent/carina/upstream/path"),
        }];
        let err = load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &upstream_states,
            &carina_core::paths::ResolvedPath::new(Path::new("/")).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut HashSet::new(),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("orgs"),
            "error should name the binding: {}",
            err
        );
    }

    /// A parseable upstream without state fails with the shared load error.
    #[tokio::test]
    async fn load_upstream_states_strict_errors_when_state_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("main.crn"),
            r#"backend local { path = "carina.state.json" }"#,
        )
        .unwrap();
        // Intentionally do NOT write carina.state.json.

        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("orgs"),
            source: dir.path().to_path_buf(),
        }];
        let base_dir = dir.path().parent().unwrap();
        let err = load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &upstream_states,
            &carina_core::paths::ResolvedPath::new(base_dir).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut HashSet::new(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("no state found at"),
            "expected `no state found at`, got: {}",
            msg
        );
        assert!(
            msg.contains("orgs"),
            "error should name the binding: {}",
            msg
        );
    }

    /// Missing snapshots must fail before an omitted binding can reach resolution.
    #[tokio::test]
    async fn load_upstream_states_missing_snapshot_cannot_omit_binding() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("main.crn"),
            r#"backend local { path = "carina.state.json" }"#,
        )
        .unwrap();

        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("orgs"),
            source: dir.path().to_path_buf(),
        }];
        let base_dir = dir.path().parent().unwrap();
        let error = load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &upstream_states,
            &carina_core::paths::ResolvedPath::new(base_dir).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut HashSet::new(),
        )
        .await
        .expect_err("missing state must fail before returning bindings");
        assert!(
            error
                .to_string()
                .contains("upstream_state 'orgs': no state found at"),
            "{error}"
        );
    }

    /// carina-rs/carina#2608: when component A reads B's
    /// `upstream_state`, carina must NOT walk into B's own
    /// transitive upstreams' state files. If it does, A's runtime
    /// credentials need read access to state objects A never
    /// references — puncturing the encapsulation that
    /// `exports.crn` is supposed to provide.
    ///
    /// The fixture: A reads B; B internally reads C. A's
    /// `load_upstream_states` should fetch B's state file (which
    /// has its `exports` already serialized), but must NEVER touch
    /// C's state file. We assert the latter by deliberately giving
    /// C a state file at a path that would parse but with sentinel
    /// `exports`, then by *not* asserting anything about C — and by
    /// covering the related path (cycle detection still walks the
    /// chain) with the existing `cycle_detected_*` tests.
    ///
    /// Direct repro of the authorization-leak shape: we delete C's
    /// state file. A pre-fix run loads C and crashes with
    /// `no state found at <C>` under Strict policy; a post-fix
    /// run does not visit C at all.
    #[tokio::test]
    async fn load_upstream_states_does_not_fetch_transitive_upstream_state() {
        let root = tempfile::tempdir().unwrap();
        let a_dir = root.path().join("a");
        let b_dir = root.path().join("b");
        let c_dir = root.path().join("c");
        fs::create_dir_all(&a_dir).unwrap();
        fs::create_dir_all(&b_dir).unwrap();
        fs::create_dir_all(&c_dir).unwrap();

        // C declares a backend; we deliberately do NOT write a
        // state file. Loading C's state would fail with
        // `BackendError` under Strict policy — the post-fix path
        // must skip this entirely.
        fs::write(
            c_dir.join("main.crn"),
            r#"backend local { path = "carina.state.json" }"#,
        )
        .unwrap();

        // B reads C as an upstream and has its own backend with
        // exports serialized into its state file.
        fs::write(
            b_dir.join("main.crn"),
            format!(
                r#"backend local {{ path = "carina.state.json" }}
let internal = upstream_state {{ source = '{}' }}"#,
                c_dir.display()
            ),
        )
        .unwrap();
        fs::write(
            b_dir.join("exports.crn"),
            "exports { oidc_provider_arn: String = 'fixture' }\n",
        )
        .unwrap();
        write_state(
            &b_dir,
            &[("oidc_provider_arn", serde_json::json!("arn:..."))],
        );

        // A reads B.
        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("bootstrap"),
            source: b_dir.clone(),
        }];

        let result = load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &upstream_states,
            &carina_core::paths::ResolvedPath::new(&a_dir).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut HashSet::new(),
        )
        .await;

        // The successful return is the assertion: C had no state
        // file, but the loader must not have tried to read it. If
        // the pre-fix transitive-fetch behavior were still active,
        // this would fail with "no state found at <c>".
        let bindings = result.expect(
            "loader must succeed without visiting C; carina-rs/carina#2608 \
             regression if this becomes `no state found at <c>`",
        );
        assert_eq!(
            bindings["bootstrap"]["oidc_provider_arn"],
            Value::Concrete(ConcreteValue::String("arn:...".into())),
            "B's exports must come through unchanged"
        );
    }

    /// Regression guard: cycles longer than one hop are still
    /// detected even though we no longer fetch transitive state.
    /// A → B → A must error, not stack-overflow or deadlock.
    #[tokio::test]
    async fn load_upstream_states_detects_two_hop_cycle_without_fetching_state() {
        let root = tempfile::tempdir().unwrap();
        let a_dir = root.path().join("a");
        let b_dir = root.path().join("b");
        fs::create_dir_all(&a_dir).unwrap();
        fs::create_dir_all(&b_dir).unwrap();

        // A declares an upstream pointing at B; B declares an
        // upstream pointing back at A — a cycle.
        fs::write(
            a_dir.join("main.crn"),
            format!(
                r#"backend local {{ path = "carina.state.json" }}
let back = upstream_state {{ source = '{}' }}"#,
                b_dir.display()
            ),
        )
        .unwrap();
        fs::write(
            b_dir.join("main.crn"),
            format!(
                r#"backend local {{ path = "carina.state.json" }}
let back = upstream_state {{ source = '{}' }}"#,
                a_dir.display()
            ),
        )
        .unwrap();

        // Pretend a "downstream" reads A; the loader must catch the
        // A → B → A cycle.
        let upstream_states = vec![UpstreamState {
            binding: absolute_binding("a"),
            source: a_dir.clone(),
        }];

        let mut guard = HashSet::new();
        // Seed the guard so A → B → A detection still triggers
        // when the downstream itself is the seed; mirrors how the
        // CLI seeds with the project root before recursing.
        guard.insert(CanonicalPath::new(root.path()).unwrap());

        let err = load_upstream_states(
            &crate::test_support::TestCommandRuntime::new(),
            &upstream_states,
            &carina_core::paths::ResolvedPath::new(root.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut guard,
        )
        .await
        .expect_err("two-hop cycle must error");
        let msg = err.to_string();
        assert!(
            msg.contains("cycle detected"),
            "cycle detection must still fire post-#2608 fix, got: {msg}"
        );
    }
}

#[cfg(test)]
mod run_plan_upstream_state_tests {
    use super::*;
    #[cfg(test)]
    use std::fs;

    #[tokio::test]
    async fn run_plan_resolves_upstream_state_exports() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        fs::write(
            dir_a.join("main.crn"),
            r#"backend local { path = "carina.state.json" }
exports { region: String = "ap-northeast-1" }"#,
        )
        .unwrap();

        let mut state_a = StateFile::new();
        state_a.insert_export_json_for_test("region", serde_json::json!("ap-northeast-1"));
        fs::write(
            dir_a.join("carina.state.json"),
            serde_json::to_string(&state_a).unwrap(),
        )
        .unwrap();

        fs::write(
            dir_b.join("main.crn"),
            r#"
                let a = upstream_state { source = "../a" }
                exports { region = a.region }
            "#,
        )
        .unwrap();

        crate::commands::ensure_backend_lock(
            &carina_core::paths::ResolvedPath::new(&dir_b).unwrap(),
            None::<&carina_core::parser::ExpandedBackendConfig>,
        )
        .unwrap();

        let has_changes = run_plan(
            &runtime,
            &dir_b,
            None,
            None,
            None,
            DetailLevel::None,
            false,
            false,
            true,
            false,
            false,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .await
        .expect("run_plan should succeed");
        assert!(
            !has_changes,
            "an exports-only plan must preserve main's zero detailed exit code"
        );

        // `run_plan` returns only `has_changes`; reload the downstream via
        // the same loader path to verify the upstream binding value is
        // reachable to downstream references.
        let parsed = carina_core::config_loader::load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(&dir_b).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
        )
        .expect("load config")
        .parsed
        .into_parsed()
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("exports-only fixture has no parser placeholders");
        let mut guard = seed_cycle_guard(&carina_core::paths::ResolvedPath::new(&dir_b).unwrap());
        let bindings = load_upstream_states(
            &runtime,
            &parsed.upstream_states,
            &carina_core::paths::ResolvedPath::new(&dir_b).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &mut guard,
        )
        .await
        .expect("upstream bindings");
        assert_eq!(
            bindings["a"]["region"],
            Value::Concrete(ConcreteValue::String("ap-northeast-1".into()))
        );

        let managed_current = HashMap::new();
        let data_source_values =
            carina_core::data_source_value::DataSourceValues::from_data_sources(
                &parsed.data_sources,
                |_| carina_core::data_source_value::DataSourceValue::deferred_to_apply(Vec::new()),
            );
        let export_bindings = carina_core::binding_index::ResolvedBindings::pre_apply_live(
            carina_core::binding_index::LivePreApplyInputs {
                managed: &parsed.resources,
                compositions: &parsed.compositions,
                managed_current: &managed_current,
                data_source_values: &data_source_values,
                remote_bindings: &bindings,
                wait_aliases: &[],
            },
        );
        let checked_exports = carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                carina_core::validation::check_export_values_pre_apply(
                    &parsed.export_params,
                    &export_bindings,
                    session,
                    carina_core::parser::retained::ProjectedPhase::plan_context(
                        &carina_core::resource::knowledge::KnowledgeContext::plan(&export_bindings),
                    ),
                )
            },
        )
        .expect("downstream export resolves from upstream state");
        let export_changes = compute_export_diffs(&checked_exports, &HashMap::new());
        assert_eq!(export_changes.len(), 1, "fixture must be exports-only");
        assert_eq!(export_changes[0].name(), "region");
    }

    #[tokio::test]
    async fn run_plain_plan_rejects_missing_upstream_referenced_only_by_default_tags() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let missing = tmp.path().join("missing");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&missing).unwrap();
        fs::write(
            missing.join("main.crn"),
            r#"backend local { path = "carina.state.json" }"#,
        )
        .unwrap();
        fs::write(
            project.join("main.crn"),
            r#"
                let mgmt = upstream_state { source = "../missing" }
                provider mock { default_tags = { Owner = mgmt.owner } }
                mock.test.resource { name = "tagged" }
            "#,
        )
        .unwrap();
        crate::commands::ensure_backend_lock(
            &carina_core::paths::ResolvedPath::new(&project).unwrap(),
            None::<&carina_core::parser::ExpandedBackendConfig>,
        )
        .unwrap();

        let error = run_plan(
            &runtime,
            &project,
            None,
            None,
            None,
            DetailLevel::None,
            false,
            false,
            false,
            false,
            false,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .await
        .expect_err("plain plan must fail at load before omitting a default tag");
        let message = crate::error::format_error_with_source_chain(&error);
        assert!(
            message.contains("upstream_state 'mgmt': no state found at"),
            "{message}"
        );
        assert!(!project.join("carina.state.json").exists());
    }
}

#[cfg(test)]
mod run_plan_out_tests {
    use super::*;
    use carina_core::parser::{CompareOp, ValidateExpr};
    use carina_core::provider::ProviderRouter;
    use carina_core::resource::{
        AccessPath, DataSource, DeferredValue, LiveComposition, LiveCompositionArgument,
        LiveCompositionSignature, PendingModuleConstraint, ResolvedResource, ResourceId, Value,
    };
    #[cfg(test)]
    use std::fs;

    fn resolved_image_target(path: PathBuf, theme: ImageTheme) -> ResolvedPlanImageTarget {
        let target = PlanImageTarget::try_from(path).unwrap();
        resolve_plan_image_options(Some(&target), false, Some(theme), |_| None, false)
            .unwrap()
            .file()
            .expect("file image requested")
            .clone()
    }

    fn saved_composition_argument(value: Value) -> LiveCompositionArgument {
        LiveCompositionArgument::from_value(
            carina_core::resource::PublicValue::admit(value).unwrap(),
            carina_core::validation::resolve_consumer_static_type_for_signature(
                &carina_core::parser::TypeExpr::String,
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            ),
            carina_core::parser::ArgumentOrigin::Defaulted,
        )
    }

    fn resource_with_secret(identity: &str, plaintext: &str) -> Resource {
        Resource::with_provider(
            "mock",
            "test.resource",
            carina_core::resource::ResourceIdentity::try_from(identity.to_string()).unwrap(),
            None,
        )
        .with_attribute(
            "comment",
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String(plaintext.to_string().into()),
                )),
            )),
        )
    }

    #[tokio::test]
    async fn run_plan_loads_provider_wiring_once() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(
            dir.join("main.crn"),
            r#"exports { region: String = "ap-northeast-1" }"#,
        )
        .unwrap();
        crate::commands::ensure_backend_lock(
            &carina_core::paths::ResolvedPath::new(dir).unwrap(),
            None::<&carina_core::parser::ExpandedBackendConfig>,
        )
        .unwrap();

        let loads_before = runtime.provider_load_count();
        run_plan(
            &runtime,
            dir,
            None,
            None,
            None,
            DetailLevel::None,
            false,
            false,
            true,
            false,
            false,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .await
        .expect("plan should succeed");

        assert_eq!(
            runtime.provider_load_count() - loads_before,
            1,
            "one command must construct exactly one provider load"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_plan_out_surfaces_file_provider_load_error() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let source_path = dir.join("broken-provider.wasm");
        let installed_path =
            dir.join(".carina/providers/file/broken-provider/broken-provider.wasm");
        fs::create_dir_all(installed_path.parent().unwrap()).unwrap();
        fs::write(&source_path, b"not a wasm component").unwrap();
        fs::write(&installed_path, b"not a wasm component").unwrap();
        fs::write(
            dir.join("main.crn"),
            format!(
                "provider broken {{\n  source = 'file://{}'\n}}\n",
                source_path.display()
            ),
        )
        .unwrap();

        let error = run_plan(
            &runtime,
            dir,
            Some(&dir.join("plan.json")),
            None,
            None,
            DetailLevel::None,
            false,
            false,
            true,
            false,
            false,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .await
        .expect_err("an invalid file provider must fail planning")
        .to_string();

        assert!(
            error.contains("failed to read provider component"),
            "the provider load diagnostic must survive planning: {error}"
        );
        assert!(
            !error.contains("provider_artifacts is missing expected provider"),
            "provider evidence must not replace the load failure: {error}"
        );
    }

    #[test]
    fn saved_plan_effects_share_sorted_resource_secret_placeholders() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.crn");
        fs::write(&path, "provider mock {}\n").unwrap();

        let mut created = resource_with_secret("created", "CREATE_SECRET").with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("created-existing".into())),
        );
        created.prefixes.insert("name".into(), "created-".into());
        let mut created_effect = resource_with_secret("created", "CREATE_SECRET").with_attribute(
            "name",
            serde_json::from_value(serde_json::json!({
                "Unknown": {"PendingPrefixName": {"prefix": "created-"}}
            }))
            .expect("valid saved prefix intent"),
        );
        created_effect.prefixes = created.prefixes.clone();
        let updated = resource_with_secret("updated", "UPDATE_SECRET").with_attribute(
            "web_acl_arn",
            Value::Concrete(ConcreteValue::String("resolved-at-plan-time".into())),
        );
        let updated_effect = resource_with_secret("updated", "UPDATE_SECRET").with_attribute(
            "web_acl_arn",
            Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::new("producer", "identifier").resolve_root_for_test(),
            }),
        );
        let persisted_update_marker = PersistedValue::encode_provider_value(
            updated.attributes.get("comment").expect("updated secret"),
            None,
        )
        .expect("persisted update marker");
        let mut state_file = StateFile::new();
        state_file
            .upsert_resource(
                carina_state::ResourceState::try_applied(
                    "test.resource",
                    "updated",
                    "mock",
                    "updated-id",
                )
                .expect("fixture identifier is non-empty")
                .with_attribute("comment", persisted_update_marker.as_json().clone()),
            )
            .expect("persisted update row");
        let mut plan = Plan::new();
        plan.add(Effect::Create(
            carina_core::resource::ResolvedResource::new((created_effect).into_value_snapshot()),
        ));
        plan.add(Effect::Update {
            identifier: crate::fixture_applied_identifier("updated-id"),
            from: Box::new(
                (State::<carina_core::resource::NoPlaceholder>::existing(
                    updated.id.clone(),
                    HashMap::new(),
                )
                .with_identifier("updated-id"))
                .to_snapshot(),
            ),
            to: carina_core::resource::ResolvedResource::new(
                (updated_effect).into_value_snapshot(),
            ),
            changed_attributes: vec!["comment".to_string(), "web_acl_arn".to_string()],
        });
        let parsed = carina_core::parser::ExpandedParsedFile::default();
        let ctx = crate::wiring::PlanContext {
            name_override_cleanup: Default::default(),
            plan: crate::wiring::PlanOutcome::Planned(crate::wiring::PlannedPlan::Unrendered {
                plan: Box::new(
                    crate::test_support::creation_fixture::checked_with_derived_schemas(plan),
                )
                .into(),
                references: carina_core::references::prepare_empty_for_tests(),
            }),
            provider: ProviderRouter::new(),
            sorted_resources: ResolvedResource::collect_resolved([
                created.clone(),
                updated.clone(),
            ])
            .unwrap(),
            unresolved_resources: [created, updated]
                .into_iter()
                .map(|resource| {
                    carina_core::executor::UnresolvedResource::paired(&resource, resource.clone())
                })
                .collect(),
            compositions: Vec::new(),
            data_sources: Vec::new(),
            managed_current: HashMap::new(),
            data_source_values: carina_core::data_source_value::DataSourceValues::empty(),
            moved_origins: HashMap::new(),
            upstream_snapshot: Default::default(),
            prev_explicit: HashMap::new(),
            residual_deferred_for: parsed.deferred_for_expressions().empty_like(),
            observation_authority: crate::test_support::observation_authority_for_test(Some(
                &state_file,
            )),
            expansion_trace: carina_core::resource::ExpansionTrace::new(),
        };
        let provider_configs = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .unwrap();

        let saved = build_plan_file_from_parts(
            &carina_core::paths::ResolvedPath::new(&path).unwrap(),
            &parsed,
            &provider_configs,
            SavedBackendConfig::default(),
            &Some(state_file),
            &ctx,
            &ValidatedConfig::from_factories_for_test(
                &crate::test_support::TestCommandRuntime::new(),
                (),
                Vec::new(),
                &[],
            ),
        )
        .expect("saved plan should serialize");
        let UnresolvedSavedEffect::Create(created_effect) = &saved.plan.effects()[0] else {
            panic!("expected create effect")
        };
        let UnresolvedSavedEffect::Update {
            to: updated_effect, ..
        } = &saved.plan.effects()[1]
        else {
            panic!("expected update effect")
        };
        assert_eq!(
            created_effect.as_resource().attributes["comment"],
            saved.sorted_resources[0].attributes["comment"],
            "create effect and sorted resource must share one digest",
        );
        assert_eq!(
            serde_json::to_value(&created_effect.as_resource().attributes["name"]).unwrap(),
            serde_json::json!({"Unknown": {"PendingPrefixName": {"prefix": "created-"}}}),
            "saved-plan redaction must retain the pending create name",
        );
        assert_eq!(
            saved.sorted_resources[0].attributes["name"],
            Value::Concrete(ConcreteValue::String("created-existing".into())),
            "the guide retains the fixed name preceding create-first rotation",
        );
        assert_eq!(
            updated_effect.as_resource().attributes["comment"],
            saved.sorted_resources[1].attributes["comment"],
            "update effect and sorted resource must share one digest",
        );
        assert!(
            matches!(
                updated_effect.as_resource().attributes.get("web_acl_arn"),
                Some(Value::Deferred(DeferredValue::ResourceRef { .. }))
            ),
            "saved-plan redaction must retain unresolved cascade-consumer references",
        );
        assert_eq!(
            saved.sorted_resources[1].attributes["comment"],
            persisted_update_marker
                .decode()
                .expect("lift persisted update marker"),
            "both saved-plan copies must use the matching persisted digest",
        );
    }

    #[tokio::test]
    async fn provider_attributes_observe_reconciled_prefixed_resource_names() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(
            dir.join("main.crn"),
            r#"
                provider mock { source = 'file://in-process-test.wasm' target = bucket.name }
                let bucket = mock.test.resource { name_prefix = "pref-" }
            "#,
        )
        .unwrap();

        let mut state = StateFile::new();
        let mut bucket = carina_state::ResourceState::try_applied(
            "test.resource",
            "bucket",
            "mock",
            "pref-existing",
        )
        .expect("fixture identifier is non-empty");
        bucket.set_persisted_attribute("name".to_string(), serde_json::json!("pref-existing"));
        bucket
            .prefixes
            .insert("name".to_string(), "pref-".to_string());
        state.upsert_resource(bucket).unwrap();
        fs::write(
            dir.join("carina.state.json"),
            carina_core::utils::pretty_with_newline(&state).unwrap(),
        )
        .unwrap();
        crate::commands::ensure_backend_lock(
            &carina_core::paths::ResolvedPath::new(dir).unwrap(),
            None::<&carina_core::parser::ExpandedBackendConfig>,
        )
        .unwrap();

        let plan_path = dir.join("plan.json");
        run_plan_using(
            &runtime,
            dir,
            Some(&plan_path),
            None,
            None,
            DetailLevel::None,
            false,
            false,
            true,
            false,
            false,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |runtime, providers, _| {
                Ok(crate::wiring::ProviderLoad::for_test_loading(
                    runtime,
                    crate::wiring::LoadedProviderFactory::for_test(vec![Box::new(
                        crate::test_support::ConfigurableMockFactory::with_string_setting("target"),
                    )]),
                    providers,
                ))
            },
        )
        .await
        .expect("plan should resolve provider attributes after name reconciliation");

        let saved: PlanFile = serde_json::from_slice(&fs::read(plan_path).unwrap()).unwrap();
        assert_eq!(
            saved.provider_configs.as_provider_configs()[0]
                .attributes
                .get("target")
                .map(|value| value.as_public().unwrap().as_value()),
            Some(&Value::Concrete(ConcreteValue::String(
                "pref-existing".into()
            )))
        );
    }

    // Pin the byte-level shape so plan files written by `plan --out`
    // match the trailing-newline convention used by carina-backend.lock,
    // carina.state.json, and carina-providers.lock (#2583).
    #[tokio::test]
    async fn run_plan_out_file_ends_with_trailing_newline() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(
            dir.join("main.crn"),
            r#"exports { region: String = "ap-northeast-1" }"#,
        )
        .unwrap();

        crate::commands::ensure_backend_lock(
            &carina_core::paths::ResolvedPath::new(dir).unwrap(),
            None::<&carina_core::parser::ExpandedBackendConfig>,
        )
        .unwrap();

        let plan_path = dir.join("plan.json");
        run_plan(
            &runtime,
            dir,
            Some(&plan_path),
            None,
            None,
            DetailLevel::None,
            false,
            false,
            true,
            false,
            false,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .await
        .expect("run_plan should succeed");

        let bytes = fs::read(&plan_path).expect("plan file written");
        assert_eq!(
            bytes.last().copied(),
            Some(b'\n'),
            "plan --out file must end with a trailing newline; got {:?}",
            bytes.last().map(|b| *b as char),
        );
    }

    #[tokio::test]
    async fn run_plan_does_not_write_image_when_out_file_fails() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(
            dir.join("main.crn"),
            r#"exports { region: String = "ap-northeast-1" }"#,
        )
        .unwrap();
        crate::commands::ensure_backend_lock(
            &carina_core::paths::ResolvedPath::new(dir).unwrap(),
            None::<&carina_core::parser::ExpandedBackendConfig>,
        )
        .unwrap();

        let image_path = dir.join("plan.svg");
        let image = resolved_image_target(image_path.clone(), ImageTheme::Light);
        let missing_parent_out = dir.join("missing/plan.json");
        let result = run_plan(
            &runtime,
            dir,
            Some(&missing_parent_out),
            Some(&image),
            None,
            DetailLevel::None,
            false,
            false,
            true,
            false,
            false,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .await;

        assert!(result.is_err(), "the invalid --out destination must fail");
        assert!(
            !image_path.exists(),
            "a failed plan command must not leave a fresh image"
        );
    }

    #[test]
    fn png_render_failure_writes_neither_out_nor_image() {
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("plan.json");
        let image_path = tmp.path().join("plan.png");
        let image_target = resolved_image_target(image_path.clone(), ImageTheme::Light);

        let mut plan = Plan::new();
        for index in 0..300 {
            let identity =
                carina_core::resource::ResourceIdentity::try_from(format!("resource_{index:04}"))
                    .unwrap();
            plan.add(Effect::Create(ResolvedResource::new(
                (Resource::new("test.Resource", identity)).into_value_snapshot(),
            )));
        }
        let deferred = crate::plan_summary::resolved_deferred_for_for_test([]);
        let summary = PlanChangeSummary::new(
            &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
            &[],
            &deferred,
            &[],
        );
        let desired_resources = Vec::new();
        let unresolved_resources = Vec::new();
        let compositions = Vec::new();
        let expansion_trace = carina_core::resource::ExpansionTrace::new();

        let result = write_plan_artifacts(
            Some((
                &carina_core::paths::ResolvedPath::new(&out_path).unwrap(),
                "{}\n",
            )),
            Some(PlanImageArtifactRequest {
                file: Some(&image_target),
                inline: None,
                input: PlanImageInput {
                    scheduled: &crate::test_support::classify_fixture_plan(&plan, None)
                        .schedule(&Default::default()),
                    desired_resources: &desired_resources,
                    unresolved_resources: &unresolved_resources,
                    compositions: &compositions,
                    expansion_trace: Some(&expansion_trace),
                    state: None,
                    summary: &summary,
                },
            }),
        );

        assert!(
            matches!(
                result,
                Err(AppError::PlanImage(PlanImageError::PngPixelBudget { .. }))
            ),
            "oversized PNG rendering must fail before either artifact is written"
        );
        assert!(!out_path.exists(), "render failure must not write --out");
        assert!(
            !image_path.exists(),
            "render failure must not write --image"
        );
    }

    #[test]
    fn inline_png_render_failure_writes_and_emits_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("plan.json");
        let image_path = tmp.path().join("plan.svg");
        let image_target = resolved_image_target(image_path.clone(), ImageTheme::Light);

        let mut plan = Plan::new();
        for index in 0..300 {
            let identity =
                carina_core::resource::ResourceIdentity::try_from(format!("resource_{index:04}"))
                    .unwrap();
            plan.add(Effect::Create(ResolvedResource::new(
                (Resource::new("test.Resource", identity)).into_value_snapshot(),
            )));
        }
        let deferred = crate::plan_summary::resolved_deferred_for_for_test([]);
        let summary = PlanChangeSummary::new(
            &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
            &[],
            &deferred,
            &[],
        );
        let desired_resources = Vec::new();
        let unresolved_resources = Vec::new();
        let compositions = Vec::new();
        let expansion_trace = carina_core::resource::ExpansionTrace::new();

        let mut inline_output = Vec::new();
        let result: Result<(), AppError> = (|| {
            let rendered_inline_image = write_plan_artifacts(
                Some((
                    &carina_core::paths::ResolvedPath::new(&out_path).unwrap(),
                    "{}\n",
                )),
                Some(PlanImageArtifactRequest {
                    file: Some(&image_target),
                    inline: Some(InlineImageRequest {
                        protocol: InlineImageProtocol::Kitty,
                        terminal: None,
                        theme: Theme::Light,
                    }),
                    input: PlanImageInput {
                        scheduled: &crate::test_support::classify_fixture_plan(&plan, None)
                            .schedule(&Default::default()),
                        desired_resources: &desired_resources,
                        unresolved_resources: &unresolved_resources,
                        compositions: &compositions,
                        expansion_trace: Some(&expansion_trace),
                        state: None,
                        summary: &summary,
                    },
                }),
            )?;
            if let Some(rendered_inline_image) = rendered_inline_image {
                write_inline_image(rendered_inline_image, &mut inline_output)?;
            }
            Ok(())
        })();

        assert!(
            matches!(
                result,
                Err(AppError::PlanImage(PlanImageError::PngPixelBudget { .. }))
            ),
            "oversized inline PNG rendering must fail before any artifact is written"
        );
        assert!(!out_path.exists(), "render failure must not write --out");
        assert!(
            !image_path.exists(),
            "inline render failure must not write --image"
        );
        assert!(
            inline_output.is_empty(),
            "inline render failure must not emit terminal escape bytes"
        );
    }

    #[test]
    fn saved_plan_file_persists_deferred_data_source_inputs_from_plan_context() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.crn");
        fs::write(&path, "provider mock {}\n").unwrap();

        let mut parsed_data_source: DataSource =
            DataSource::with_provider("mock", "iam.Roles", "roles", None);
        parsed_data_source.binding = Some(absolute_binding("roles"));
        parsed_data_source.set_attr(
            "name_regex".to_string(),
            Value::Concrete(carina_core::resource::ConcreteValue::String(
                "^target$".into(),
            )),
        );

        let mut deferred_data_source: DataSource =
            DataSource::with_provider("mock", "iam.Roles", "roles", None);
        deferred_data_source.binding = Some(absolute_binding("roles"));
        deferred_data_source.set_attr(
            "name_regex".to_string(),
            Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::new("target_role", "role_name").resolve_root_for_test(),
            }),
        );
        let data_source_values =
            carina_core::data_source_value::DataSourceValues::from_data_sources(
                std::slice::from_ref(&deferred_data_source),
                |_| carina_core::data_source_value::DataSourceValue::deferred_to_apply(Vec::new()),
            );

        let mut parsed = carina_core::parser::ExpandedParsedFile::default();
        parsed.data_sources = vec![parsed_data_source];
        let parsed = resolve_file_for_test(parsed, tmp.path());
        let ctx = crate::wiring::PlanContext {
            name_override_cleanup: Default::default(),
            plan: crate::wiring::PlanOutcome::Planned(crate::wiring::PlannedPlan::Unrendered {
                plan: Box::new(crate::test_support::creation_fixture::checked(
                    Plan::new(),
                    &carina_core::schema::SchemaRegistry::new(),
                ))
                .into(),
                references: carina_core::references::prepare_empty_for_tests(),
            }),
            provider: ProviderRouter::new(),
            sorted_resources: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: vec![deferred_data_source],
            managed_current: HashMap::new(),
            data_source_values,
            moved_origins: HashMap::new(),
            upstream_snapshot: Default::default(),
            prev_explicit: HashMap::new(),
            residual_deferred_for: parsed.deferred_for_expressions().empty_like(),
            observation_authority: crate::test_support::observation_authority_for_test(None),
            expansion_trace: carina_core::resource::ExpansionTrace::new(),
        };

        let provider_configs = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .unwrap();
        let plan_file = build_plan_file_from_parts(
            &carina_core::paths::ResolvedPath::new(&path).unwrap(),
            &parsed,
            &provider_configs,
            SavedBackendConfig::default(),
            &None,
            &ctx,
            &ValidatedConfig::from_factories_for_test(
                &crate::test_support::TestCommandRuntime::new(),
                (),
                Vec::new(),
                &[],
            ),
        )
        .expect("saved plan should serialize");

        let saved = plan_file.data_sources[0]
            .get_attr("name_regex")
            .expect("saved data source attr");
        assert!(
            matches!(saved, Value::Deferred(DeferredValue::ResourceRef { .. })),
            "saved plans must preserve deferred data-source refs for apply --plan, got {saved:?}"
        );
        assert_eq!(
            plan_file.data_source_origins[0].get_attr("name_regex"),
            Some(&Value::Concrete(
                carina_core::resource::ConcreteValue::String("^target$".into())
            )),
            "saved plans must separately preserve the authored pre-normalization input"
        );
    }

    #[test]
    fn saved_plan_data_source_read_secret_input_does_not_taint_ordinary_attributes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.crn");
        fs::write(&path, "provider mock {}\n").unwrap();

        let mut parsed_data_source: DataSource =
            DataSource::with_provider("mock", "iam.Roles", "roles", None);
        parsed_data_source.binding = Some(absolute_binding("roles"));
        parsed_data_source.set_attr(
            "name_regex".to_string(),
            Value::Concrete(carina_core::resource::ConcreteValue::String(
                "^target$".into(),
            )),
        );

        // R6 PIN on the previous behavior; RED on the initial observation owner.
        parsed_data_source.set_attr(
            "name_regex",
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("authored-private".into()),
                )),
            )),
        );
        let deferred_data_source = parsed_data_source.clone();
        let observed = carina_core::resource::SnapshotState::existing(
            deferred_data_source.id.clone(),
            HashMap::from([(
                "name_regex".into(),
                Value::Concrete(ConcreteValue::String("ordinary-read-result".into())),
            )]),
        );
        let data_source_values =
            carina_core::data_source_value::DataSourceValues::from_data_sources(
                std::slice::from_ref(&deferred_data_source),
                |_| carina_core::data_source_value::DataSourceValue::read(observed.clone()),
            );

        let mut parsed = carina_core::parser::ExpandedParsedFile::default();
        parsed.data_sources = vec![parsed_data_source];
        let parsed = resolve_file_for_test(parsed, tmp.path());
        let ctx = crate::wiring::PlanContext {
            name_override_cleanup: Default::default(),
            plan: crate::wiring::PlanOutcome::Planned(crate::wiring::PlannedPlan::Unrendered {
                plan: Box::new(crate::test_support::creation_fixture::checked(
                    Plan::new(),
                    &carina_core::schema::SchemaRegistry::new(),
                ))
                .into(),
                references: carina_core::references::prepare_empty_for_tests(),
            }),
            provider: ProviderRouter::new(),
            sorted_resources: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: vec![deferred_data_source],
            managed_current: HashMap::new(),
            data_source_values,
            moved_origins: HashMap::new(),
            upstream_snapshot: Default::default(),
            prev_explicit: HashMap::new(),
            residual_deferred_for: parsed.deferred_for_expressions().empty_like(),
            observation_authority: crate::test_support::observation_authority_for_test(None),
            expansion_trace: carina_core::resource::ExpansionTrace::new(),
        };

        let provider_configs = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .unwrap();
        let plan_file = build_plan_file_from_parts(
            &carina_core::paths::ResolvedPath::new(&path).unwrap(),
            &parsed,
            &provider_configs,
            SavedBackendConfig::default(),
            &None,
            &ctx,
            &ValidatedConfig::from_factories_for_test(
                &crate::test_support::TestCommandRuntime::new(),
                (),
                Vec::new(),
                &[],
            ),
        )
        .expect("saved plan should serialize");

        let carina_core::data_source_value::DataSourceValue::Read(read) =
            &plan_file.data_source_values[0].value
        else {
            panic!("expected read")
        };
        assert_eq!(
            read.as_ref(),
            &observed,
            "data-source read attributes stay ordinary regardless of input secrecy"
        );
        let json = serde_json::to_string(&plan_file).unwrap();
        assert!(json.contains("ordinary-read-result"));
        assert!(!json.contains("authored-private"));
    }

    // S1: execution evidence must remain opaque even when an output consumer uses Debug.
    #[test]
    fn planned_output_debug_does_not_expose_raw_update_history() {
        let desired = Resource::with_provider("mock", "test.resource", "item", None)
            .with_attribute(
                "comment",
                Value::Deferred(DeferredValue::Secret(
                    carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                        ConcreteValue::String("authored-debug-private".into()),
                    )),
                )),
            );
        let from = carina_core::resource::SnapshotState::existing(
            desired.id.clone(),
            HashMap::from([(
                "comment".into(),
                Value::Concrete(ConcreteValue::String("observed-debug-private".into())),
            )]),
        )
        .with_identifier("item-id");
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            from: Box::new(from),
            identifier: carina_core::provider::AppliedIdentifier::new("item-id").unwrap(),
            to: ResolvedResource::new(desired.into_value_snapshot()),
            changed_attributes: vec!["comment".into()],
        });
        let planned = crate::wiring::PlannedPlan::Unrendered {
            plan: Box::new(
                crate::test_support::creation_fixture::checked_with_derived_schemas(plan),
            )
            .into(),
            references: carina_core::references::prepare_empty_for_tests(),
        };
        let debug = format!("{planned:?}");
        assert!(
            !debug.contains("observed-debug-private"),
            "output Debug exposed raw history: {debug}"
        );
    }

    // Legitimate moves use the same rekey transition as production before output.
    #[test]
    fn saved_plan_moved_observation_uses_destination_secret_authority() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.crn");
        fs::write(&path, "provider mock {}\n").unwrap();
        let desired = Resource::with_provider("mock", "test.resource", "new", None).with_attribute(
            "comment",
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("authored-private".into()),
                )),
            )),
        );
        let origin = ResourceId::with_provider_identity("mock", "test.resource", "old", None);
        let observed = State::existing(
            origin.clone(),
            HashMap::from([(
                "comment".into(),
                Value::Concrete(ConcreteValue::String("observed-private".into())),
            )]),
        )
        .with_identifier("item-id");
        let mut plan = Plan::new();
        plan.add(Effect::Move {
            from: carina_core::resource::ResolvedResourceId::new(origin.clone()),
            to: carina_core::resource::ResolvedResourceId::new(desired.id.clone()),
            origin: None,
        });
        let mut moved_current = HashMap::from([(origin.clone(), Current::from_state(observed))]);
        carina_core::differ::rekey_current_for_move(
            &mut moved_current,
            &plan.move_authority(&origin, &desired.id).unwrap(),
        )
        .unwrap();
        plan.retain_observation_desired_for_test([(&desired.id, &desired.attributes)]);
        let parsed = carina_core::parser::ExpandedParsedFile::default();
        let ctx = crate::wiring::PlanContext {
            name_override_cleanup: Default::default(),
            plan: crate::wiring::PlanOutcome::Planned(crate::wiring::PlannedPlan::Unrendered {
                plan: Box::new(
                    crate::test_support::creation_fixture::checked_with_derived_schemas(plan),
                )
                .into(),
                references: carina_core::references::prepare_empty_for_tests(),
            }),
            provider: ProviderRouter::new(),
            sorted_resources: ResolvedResource::collect_resolved([desired.clone()]).unwrap(),
            unresolved_resources: vec![carina_core::executor::UnresolvedResource::paired(
                &desired,
                desired.clone(),
            )],
            compositions: Vec::new(),
            data_sources: Vec::new(),
            managed_current: moved_current,
            data_source_values: carina_core::data_source_value::DataSourceValues::empty(),
            moved_origins: HashMap::new(),
            upstream_snapshot: Default::default(),
            prev_explicit: HashMap::new(),
            residual_deferred_for: parsed.deferred_for_expressions().empty_like(),
            observation_authority: crate::test_support::observation_authority_for_test(None),
            expansion_trace: carina_core::resource::ExpansionTrace::new(),
        };
        let provider_configs = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .unwrap();
        let saved = build_plan_file_from_parts(
            &carina_core::paths::ResolvedPath::new(&path).unwrap(),
            &parsed,
            &provider_configs,
            SavedBackendConfig::default(),
            &None,
            &ctx,
            &ValidatedConfig::from_factories_for_test(
                &crate::test_support::TestCommandRuntime::new(),
                (),
                Vec::new(),
                &[],
            ),
        )
        .expect("a moved observation must project at its destination without panicking");
        let json = serde_json::to_string(&saved).unwrap();
        assert!(!json.contains("observed-private") && !json.contains("authored-private"));
        let CurrentStateEntry::Managed { id, .. } = &saved.current_states[0];
        assert_eq!(id, &desired.id);
        let encoded = serde_json::to_value(&saved).unwrap();
        assert_eq!(
            encoded["current_states"][0]["current"]["state"]["id"],
            serde_json::to_value(&desired.id).unwrap()
        );
    }

    #[test]
    fn saved_plan_rejects_origin_id_at_destination_instead_of_rewriting_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.crn");
        fs::write(&path, "provider mock {}\n").unwrap();
        let desired = Resource::with_provider("mock", "test.resource", "new", None).with_attribute(
            "comment",
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("authored-private".into()),
                )),
            )),
        );
        let origin = ResourceId::with_provider_identity("mock", "test.resource", "old", None);
        let observed = State::existing(
            origin.clone(),
            HashMap::from([(
                "comment".into(),
                Value::Concrete(ConcreteValue::String("observed-private".into())),
            )]),
        )
        .with_identifier("item-id");
        let mut plan = Plan::new();
        plan.add(Effect::Move {
            from: carina_core::resource::ResolvedResourceId::new(origin),
            to: carina_core::resource::ResolvedResourceId::new(desired.id.clone()),
            origin: None,
        });
        let parsed = carina_core::parser::ExpandedParsedFile::default();
        let ctx = crate::wiring::PlanContext {
            name_override_cleanup: Default::default(),
            plan: crate::wiring::PlanOutcome::Planned(crate::wiring::PlannedPlan::Unrendered {
                plan: Box::new(
                    crate::test_support::creation_fixture::checked_with_derived_schemas(plan),
                )
                .into(),
                references: carina_core::references::prepare_empty_for_tests(),
            }),
            provider: ProviderRouter::new(),
            sorted_resources: ResolvedResource::collect_resolved([desired.clone()]).unwrap(),
            unresolved_resources: vec![carina_core::executor::UnresolvedResource::paired(
                &desired,
                desired.clone(),
            )],
            compositions: Vec::new(),
            data_sources: Vec::new(),
            managed_current: HashMap::from([(desired.id.clone(), Current::from_state(observed))]),
            data_source_values: carina_core::data_source_value::DataSourceValues::empty(),
            moved_origins: HashMap::new(),
            upstream_snapshot: Default::default(),
            prev_explicit: HashMap::new(),
            residual_deferred_for: parsed.deferred_for_expressions().empty_like(),
            observation_authority: crate::test_support::observation_authority_for_test(None),
            expansion_trace: carina_core::resource::ExpansionTrace::new(),
        };
        let provider_configs = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .unwrap();
        let saved = build_plan_file_from_parts(
            &carina_core::paths::ResolvedPath::new(&path).unwrap(),
            &parsed,
            &provider_configs,
            SavedBackendConfig::default(),
            &None,
            &ctx,
            &ValidatedConfig::from_factories_for_test(
                &crate::test_support::TestCommandRuntime::new(),
                (),
                Vec::new(),
                &[],
            ),
        );
        assert!(
            saved.is_err(),
            "malformed moved current must return a typed identity error"
        );
    }

    #[test]
    fn saved_plan_file_persists_prepared_pending_module_constraints() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.crn");
        fs::write(&path, "provider mock {}\n").unwrap();

        let mut arguments = indexmap::IndexMap::new();
        arguments.insert(
            "name".to_string(),
            saved_composition_argument(root_resource_ref("producer", "name")),
        );
        let prepared: LiveComposition = LiveComposition {
            id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual", "checked",
            )),
            signature: LiveCompositionSignature {
                arguments,
                attributes: indexmap::IndexMap::new(),
                pending_constraints: vec![PendingModuleConstraint::argument_validation(
                    "name",
                    0,
                    ValidateExpr::Compare {
                        lhs: Box::new(ValidateExpr::Var("name".to_string())),
                        op: CompareOp::Ne,
                        rhs: Box::new(ValidateExpr::String(
                            serde_json::from_value(serde_json::json!("'bad'")).unwrap(),
                        )),
                    },
                    "name must not be bad".to_string(),
                )],
            },
            binding: Some(absolute_binding("checked")),
            dependency_bindings: Default::default(),
            module_name: "checked_module".to_string(),
            instance: "root.checked".to_string(),
            call_path: crate::test_composition_call_path(),
            quoted_string_attrs: Default::default(),
            declaration: Default::default(),
        };
        let parsed = carina_core::parser::ExpandedParsedFile::default();
        let ctx = crate::wiring::PlanContext {
            name_override_cleanup: Default::default(),
            plan: crate::wiring::PlanOutcome::Planned(crate::wiring::PlannedPlan::Unrendered {
                plan: Box::new(crate::test_support::creation_fixture::checked(
                    Plan::new(),
                    &carina_core::schema::SchemaRegistry::new(),
                ))
                .into(),
                references: carina_core::references::prepare_empty_for_tests(),
            }),
            provider: ProviderRouter::new(),
            sorted_resources: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: vec![prepared],
            data_sources: Vec::new(),
            managed_current: HashMap::new(),
            data_source_values: carina_core::data_source_value::DataSourceValues::empty(),
            moved_origins: HashMap::new(),
            upstream_snapshot: Default::default(),
            prev_explicit: HashMap::new(),
            residual_deferred_for: parsed.deferred_for_expressions().empty_like(),
            observation_authority: crate::test_support::observation_authority_for_test(None),
            expansion_trace: carina_core::resource::ExpansionTrace::new(),
        };

        let provider_configs = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .unwrap();
        let plan_file = build_plan_file_from_parts(
            &carina_core::paths::ResolvedPath::new(&path).unwrap(),
            &parsed,
            &provider_configs,
            SavedBackendConfig::default(),
            &None,
            &ctx,
            &ValidatedConfig::from_factories_for_test(
                &crate::test_support::TestCommandRuntime::new(),
                (),
                Vec::new(),
                &[],
            ),
        )
        .expect("saved plan should serialize prepared compositions");

        assert_eq!(plan_file.compositions.len(), 1);
        assert_eq!(
            plan_file.compositions[0]
                .signature
                .pending_constraints
                .len(),
            1,
            "the prepared pending constraint must survive into the plan file"
        );
    }

    #[test]
    fn saved_plan_upstream_secret_error_names_binding_and_key() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.crn");
        fs::write(&path, "provider mock {}\n").unwrap();
        let parsed = carina_core::parser::ExpandedParsedFile::default();
        let secret = Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                carina_core::resource::ConcreteValue::String("upstream-secret".into()),
            )),
        ));
        let ctx = crate::wiring::PlanContext {
            name_override_cleanup: Default::default(),
            plan: crate::wiring::PlanOutcome::Planned(crate::wiring::PlannedPlan::Unrendered {
                plan: Box::new(crate::test_support::creation_fixture::checked(
                    Plan::new(),
                    &carina_core::schema::SchemaRegistry::new(),
                ))
                .into(),
                references: carina_core::references::prepare_empty_for_tests(),
            }),
            provider: ProviderRouter::new(),
            sorted_resources: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: Vec::new(),
            managed_current: HashMap::new(),
            data_source_values: carina_core::data_source_value::DataSourceValues::empty(),
            moved_origins: HashMap::new(),
            upstream_snapshot: carina_core::upstream_exports::remote_bindings_for_test(
                HashMap::from([(
                    "network".to_string(),
                    HashMap::from([("password".to_string(), secret)]),
                )]),
            ),
            prev_explicit: HashMap::new(),
            residual_deferred_for: parsed.deferred_for_expressions().empty_like(),
            observation_authority: crate::test_support::observation_authority_for_test(None),
            expansion_trace: carina_core::resource::ExpansionTrace::new(),
        };
        let provider_configs = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .unwrap();

        let error = build_plan_file_from_parts(
            &carina_core::paths::ResolvedPath::new(&path).unwrap(),
            &parsed,
            &provider_configs,
            SavedBackendConfig::default(),
            &None,
            &ctx,
            &ValidatedConfig::from_factories_for_test(
                &crate::test_support::TestCommandRuntime::new(),
                (),
                Vec::new(),
                &[],
            ),
        )
        .expect_err("a secret-bearing upstream snapshot must be rejected")
        .to_string();
        assert!(
            error.contains("upstream_state network.password"),
            "saved-plan error lost the upstream field location: {error}",
        );
    }

    #[test]
    fn build_plan_file_reports_provider_evidence_failure_without_panicking() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.crn");
        fs::write(&path, "provider aws {}\n").expect("write source configuration");
        let configured = ProviderConfig {
            name: "aws".to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: Some("file:///missing/aws.wasm".parse().unwrap()),
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        };
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers = vec![configured.clone()];
        let parsed = resolve_file_for_test(parsed, tmp.path());
        let provider_configs = carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::parser::resolve_provider_attributes_with_remote(
                    &parsed,
                    &std::collections::BTreeMap::new(),
                    session,
                    &carina_core::parser::PreReadProviderSecrets::new([]),
                )
            },
        )
        .unwrap();
        let ctx = crate::wiring::PlanContext {
            name_override_cleanup: Default::default(),
            plan: crate::wiring::PlanOutcome::Planned(crate::wiring::PlannedPlan::Unrendered {
                plan: Box::new(crate::test_support::creation_fixture::checked(
                    Plan::new(),
                    &carina_core::schema::SchemaRegistry::new(),
                ))
                .into(),
                references: carina_core::references::prepare_empty_for_tests(),
            }),
            provider: ProviderRouter::new(),
            sorted_resources: Vec::new(),
            unresolved_resources: Vec::new(),
            compositions: Vec::new(),
            data_sources: Vec::new(),
            managed_current: HashMap::new(),
            data_source_values: carina_core::data_source_value::DataSourceValues::empty(),
            moved_origins: HashMap::new(),
            upstream_snapshot: Default::default(),
            prev_explicit: HashMap::new(),
            residual_deferred_for: parsed.deferred_for_expressions().empty_like(),
            observation_authority: crate::test_support::observation_authority_for_test(None),
            expansion_trace: carina_core::resource::ExpansionTrace::new(),
        };
        let wiring = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            (),
            Vec::new(),
            &[configured],
        );

        let error = build_plan_file_from_parts(
            &carina_core::paths::ResolvedPath::new(&path).unwrap(),
            &parsed,
            &provider_configs,
            SavedBackendConfig::default(),
            &None,
            &ctx,
            &wiring,
        )
        .expect_err("a configured provider without an artifact must fail plan saving");
        assert!(matches!(
            &error,
            PlanSaveError::ProviderEvidence(
                ProviderEvidenceError::MissingProviderArtifact { provider }
            ) if provider == "aws"
        ));
        assert_eq!(
            map_plan_save_error(error).to_string(),
            "Cannot save plan: invalid saved-plan provider evidence: provider_artifacts is missing expected provider `aws`"
        );
    }

    #[test]
    fn composition_identity_plan_save_error_stays_typed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("missing-source-root");
        let identity_error = CompositionSourceIdentityResolver::new(
            &carina_core::paths::ResolvedPath::new(&missing).unwrap(),
        )
        .expect_err("missing source root must fail canonicalization");

        let error = map_plan_save_error(PlanSaveError::CompositionSourceIdentity(identity_error));
        let AppError::CompositionSourceIdentity(identity_error) = error else {
            panic!("plan save flattened the composition identity error: {error:?}");
        };
        assert!(
            std::error::Error::source(&identity_error)
                .is_some_and(|source| source.downcast_ref::<std::io::Error>().is_some()),
            "plan save dropped the composition identity io source: {identity_error:?}",
        );
    }
}

#[cfg(test)]
mod export_diff_tests {
    use super::*;
    use carina_core::parser::ExpandedInferredExportParam as InferredExportParam;
    use carina_core::resource::DeferredValue;

    fn persisted(value: serde_json::Value) -> PersistedExportValue {
        serde_json::from_value(value).expect("test value is valid persisted JSON")
    }

    fn param(name: &str, value: Value) -> InferredExportParam {
        InferredExportParam::for_test(
            name,
            carina_core::static_type::ExportStaticType::Inferred(
                carina_core::static_type::StaticType::Unchecked(
                    carina_core::static_type::InferredUncheckedReason::NotInferable(
                        carina_core::static_type::NotInferableReason::SchemaUnavailable {
                            binding: "test fixture".to_string(),
                        },
                    ),
                ),
            ),
            Some(value),
        )
    }

    fn checked(
        params: Vec<InferredExportParam>,
    ) -> carina_core::validation::ExportsCheckedPreApply<InferredExportParam> {
        carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                carina_core::validation::check_export_values_pre_apply(
                    &params,
                    &carina_core::binding_index::ResolvedBindings::default(),
                    session,
                    carina_core::parser::retained::ProjectedPhase::plan_context::<
                        carina_core::resource::NoPlaceholder,
                        carina_core::resource::AbsoluteBindingAddress,
                    >(
                        &carina_core::resource::knowledge::KnowledgeContext::plan(
                            &carina_core::binding_index::ResolvedBindings::default(),
                        ),
                    ),
                )
            },
        )
        .expect("test exports must pass the secret boundary")
    }

    #[test]
    fn compute_export_diffs_added_when_state_empty() {
        let params = checked(vec![param(
            "count",
            Value::Concrete(ConcreteValue::Int(42)),
        )]);
        let current = HashMap::new();
        let changes = compute_export_diffs(&params, &current);
        assert_eq!(changes.len(), 1);
        assert!(matches!(changes[0], ExportChange::Added { .. }));
    }

    #[test]
    fn compute_export_diffs_modified_when_value_differs() {
        let params = checked(vec![param(
            "count",
            Value::Concrete(ConcreteValue::Int(42)),
        )]);
        let mut current = HashMap::new();
        current.insert("count".to_string(), persisted(serde_json::json!(7)));
        let changes = compute_export_diffs(&params, &current);
        assert_eq!(changes.len(), 1);
        assert!(matches!(changes[0], ExportChange::Modified { .. }));
    }

    #[test]
    fn compute_export_diffs_unchanged_when_value_matches() {
        let params = checked(vec![param(
            "count",
            Value::Concrete(ConcreteValue::Int(42)),
        )]);
        let mut current = HashMap::new();
        current.insert("count".to_string(), persisted(serde_json::json!(42)));
        let changes = compute_export_diffs(&params, &current);
        assert!(changes.is_empty());
    }

    #[test]
    fn compute_export_diffs_removed_when_param_missing() {
        let params = checked(Vec::new());
        let mut current = HashMap::new();
        current.insert("stale".to_string(), persisted(serde_json::json!("old")));
        let changes = compute_export_diffs(&params, &current);
        assert_eq!(changes.len(), 1);
        assert!(matches!(changes[0], ExportChange::Removed { .. }));
    }

    #[test]
    fn compute_export_diffs_mixed_sorted_by_name() {
        let params = checked(vec![
            param("added", Value::Concrete(ConcreteValue::Int(1))),
            param("modified", Value::Concrete(ConcreteValue::Int(2))),
        ]);
        let mut current = HashMap::new();
        current.insert("modified".to_string(), persisted(serde_json::json!(99)));
        current.insert("removed".to_string(), persisted(serde_json::json!("old")));
        let changes = compute_export_diffs(&params, &current);
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0].name(), "added");
        assert_eq!(changes[1].name(), "modified");
        assert_eq!(changes[2].name(), "removed");
    }

    #[test]
    fn resolve_export_value_preserves_dotted_string_literal() {
        let resource = <Resource>::with_provider("test", "r.Vpc", "vpc", None)
            .with_absolute_binding(absolute_binding("vpc"))
            .with_attribute(
                "vpc_id",
                Value::Concrete(ConcreteValue::String("vpc-123".into())),
            );
        let bindings = carina_core::binding_index::ResolvedBindings::pre_apply_live(
            carina_core::binding_index::LivePreApplyInputs {
                managed: &[resource],
                compositions: &[],
                managed_current: &HashMap::new(),
                data_source_values: &carina_core::data_source_value::DataSourceValues::empty(),
                remote_bindings: &Default::default(),
                wait_aliases: &[],
            },
        );
        let value = Value::Concrete(ConcreteValue::String("vpc.vpc_id".into()));

        let params = vec![param("literal", value.clone())];
        let resolved = carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                carina_core::validation::check_export_values_pre_apply(
                    &params,
                    &bindings,
                    session,
                    carina_core::parser::retained::ProjectedPhase::plan_context(
                        &carina_core::resource::knowledge::KnowledgeContext::plan(&bindings),
                    ),
                )
            },
        )
        .expect("plain dotted string is a valid export");
        assert_eq!(
            resolved.display_values()[0]
                .value
                .as_ref()
                .map(|value| value.as_value()),
            Some(&value)
        );
    }

    #[test]
    fn secret_binding_read_is_rejected_before_export_installation() {
        let resource = <Resource>::with_provider("test", "r.Vpc", "vpc", None)
            .with_absolute_binding(absolute_binding("vpc"))
            .with_attribute(
                "password",
                Value::Deferred(DeferredValue::Secret(
                    carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                        ConcreteValue::String("topsecretXYZ".into()),
                    )),
                )),
            );
        let bindings = carina_core::binding_index::ResolvedBindings::pre_apply_live(
            carina_core::binding_index::LivePreApplyInputs {
                managed: &[resource],
                compositions: &[],
                managed_current: &HashMap::new(),
                data_source_values: &carina_core::data_source_value::DataSourceValues::empty(),
                remote_bindings: &Default::default(),
                wait_aliases: &[],
            },
        );
        let params = vec![param("password", root_resource_ref("vpc", "password"))];
        let error = carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                carina_core::validation::check_export_values_pre_apply(
                    &params,
                    &bindings,
                    session,
                    carina_core::parser::retained::ProjectedPhase::plan_context(
                        &carina_core::resource::knowledge::KnowledgeContext::plan(&bindings),
                    ),
                )
            },
        )
        .expect_err("resolved secret reference must be rejected before display");
        assert!(error.contains(&carina_core::resource::SecretInPublicPosition.to_string()));
        assert!(!error.contains("topsecretXYZ"));
    }
}

#[cfg(test)]
mod plan_serialization_error_tests {
    //! RFC #2371 stage 4: serialization-boundary errors are now produced
    //! by `PersistedValue::encode_provider_value` / `redact_secrets_in_*`
    //! directly, surfaced through `build_plan_file`'s typed plan-save error.
    //! Verify the actionable wording and that every effect shape
    //! (top-level attributes, nested List/Map, Replace cascade) propagates
    //! the error.
    use carina_core::resource::{ApplyTimeUnknown, ConcreteValue, DeferredValue, Resource, Value};
    use carina_core::value::{PersistedValue, SerializationError, redact_secrets_in_resource};

    fn apply_time_unknown() -> Value {
        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            carina_core::resource::PendingReRead::not_found(),
        )))
    }

    #[test]
    fn secret_origin_4275_unknown_secret_keeps_reread_reason() {
        use carina_core::resource::InsideSecret;
        let error = PersistedValue::encode_provider_value(&apply_time_unknown(), None)
            .unwrap_err()
            .inside_secret();
        assert!(
            matches!(&error, SerializationError::UnknownNotAllowed { reason, .. }
            if matches!(reason.as_ref(), ApplyTimeUnknown::PendingReRead(_))),
            "{error:?}"
        );
        let error = super::map_plan_save_error(error.into());
        assert!(matches!(error, crate::error::AppError::Serialization(
            SerializationError::UnknownNotAllowed { reason, .. }
        ) if matches!(reason.as_ref(), ApplyTimeUnknown::PendingReRead(pending)
            if pending == &carina_core::resource::PendingReRead::not_found())));
    }

    #[test]
    fn plan_save_serialization_preserves_unavailable_secret_at_cli_boundary() {
        use crate::error::AppError;
        use carina_core::effect::Effect;
        use carina_core::plan::Plan;
        use carina_core::resource::SnapshotValue;
        use carina_core::resource::{ResolvedResource, SnapshotState};
        use carina_core::value::redact_secrets_in_value;
        use std::collections::HashMap;

        let secret = Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("private-token".into()),
            )),
        ));
        let historical = SnapshotValue::Concrete(carina_core::resource::ConcreteValue::Map(
            indexmap::IndexMap::from([("token".into(), redact_secrets_in_value(&secret).unwrap())]),
        ));
        let whole_secret = Value::Deferred(DeferredValue::Secret(
            carina_core::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::Map(indexmap::IndexMap::from([("token".into(), secret)])),
            )),
        ));
        for flag in [None, Some("--out"), Some("--json")] {
            let desired = ResolvedResource::new(
                Resource::with_provider("mock", "test.resource", "whole", None)
                    .with_attribute("payload", whole_secret.clone())
                    .into_value_snapshot(),
            );
            let state = SnapshotState::existing(
                desired.id.clone(),
                HashMap::from([("payload".into(), historical.clone())]),
            );
            let mut plan = Plan::new();
            plan.add(Effect::Update {
                from: Box::new(state),
                to: desired.clone(),
                identifier: crate::fixture_applied_identifier("whole"),
                changed_attributes: vec!["payload".into()],
            });
            let observations = crate::test_support::observation_authority_for_test(None)
                .protect(carina_core::value::ObservationInputs::Display {
                    deleted: &std::collections::HashMap::new(),
                    plan: &plan,
                    current: &HashMap::new(),
                })
                .unwrap();
            let error = observations
                .update_from(&desired.id)
                .unwrap()
                .snapshot()
                .expect_err("whole-container redaction cannot recover a nested historical hash");
            let expected = match &error {
                SerializationError::UnavailableSecret(error) => error.clone(),
                other => panic!("expected typed unavailable-secret error, got {other:?}"),
            };
            assert_eq!(expected.path(), "(secret)");
            for rendered in [error.to_string(), format!("{error:?}")] {
                assert!(!rendered.contains("token"), "{rendered}");
            }
            let error = match flag {
                Some(_) => super::map_plan_save_error(error.into()),
                None => AppError::from(error),
            };
            assert!(
                matches!(
                    &error,
                    AppError::Serialization(SerializationError::UnavailableSecret(actual))
                        if actual == &expected
                ),
                "CLI flattened the serialization failure: {error:?}"
            );
            assert_eq!(error.to_string(), expected.to_string());
        }
    }

    #[test]
    fn value_to_json_errors_on_top_level_unknown() {
        let err = PersistedValue::encode_provider_value(&apply_time_unknown(), None).unwrap_err();
        match err {
            SerializationError::UnknownNotAllowed {
                reason,
                context: _context,
            } => {
                let ApplyTimeUnknown::PendingReRead(pending) = *reason else {
                    panic!("expected PendingReRead");
                };
                assert_eq!(pending, carina_core::resource::PendingReRead::not_found());
            }
            other => panic!("expected UnknownNotAllowed/PendingReRead, got: {other:?}"),
        }
    }

    #[test]
    fn value_to_json_errors_on_unknown_inside_list_or_map() {
        let list_val = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("a".into())),
            apply_time_unknown(),
        ]));
        assert!(matches!(
            PersistedValue::encode_provider_value(&list_val, None).unwrap_err(),
            SerializationError::UnknownNotAllowed { .. }
        ));

        let mut m: indexmap::IndexMap<String, Value> = indexmap::IndexMap::new();
        m.insert("Name".into(), apply_time_unknown());
        assert!(matches!(
            PersistedValue::encode_provider_value(&Value::Concrete(ConcreteValue::Map(m)), None,)
                .unwrap_err(),
            SerializationError::UnknownNotAllowed { .. }
        ));
    }

    #[test]
    fn redact_secrets_in_resource_errors_on_unknown_attribute() {
        let mut r = Resource::new("test.resource", "name");
        r.attributes.insert("vpc_id".into(), apply_time_unknown());
        let err = redact_secrets_in_resource(&r).unwrap_err();
        assert!(matches!(err, SerializationError::UnknownNotAllowed { .. }));
    }
}

#[cfg(test)]
mod state_drift_tests {
    use super::*;

    fn state(serial: u64, lineage: &str) -> StateFile {
        let mut s = StateFile::new();
        s.serial = serial;
        s.lineage = lineage.to_string();
        s
    }

    #[test]
    fn no_state_at_t0_means_no_drift() {
        let before = StateSnapshot::capture(None);
        let after = state(5, "abc");
        assert_eq!(detect_state_drift(before.as_ref(), Some(&after)), None);
    }

    #[test]
    fn unchanged_serial_and_lineage_is_no_drift() {
        let s = state(7, "abc");
        let before = StateSnapshot::capture(Some(&s));
        assert_eq!(detect_state_drift(before.as_ref(), Some(&s)), None);
    }

    #[test]
    fn advanced_serial_same_lineage_is_serial_drift() {
        let t0 = state(7, "abc");
        let before = StateSnapshot::capture(Some(&t0));
        let t1 = state(8, "abc");
        assert_eq!(
            detect_state_drift(before.as_ref(), Some(&t1)),
            Some(StateDrift::SerialAdvanced { from: 7, to: 8 })
        );
    }

    #[test]
    fn changed_lineage_is_lineage_drift_even_if_serial_lower() {
        let t0 = state(9, "old-lineage");
        let before = StateSnapshot::capture(Some(&t0));
        // Fresh state after destroy+apply: new lineage, serial reset.
        let t1 = state(0, "new-lineage");
        assert_eq!(
            detect_state_drift(before.as_ref(), Some(&t1)),
            Some(StateDrift::LineageChanged {
                from: "old-lineage".to_string(),
                to: "new-lineage".to_string(),
            })
        );
    }

    #[test]
    fn state_removed_between_t0_and_t1_is_removed_drift() {
        let t0 = state(3, "abc");
        let before = StateSnapshot::capture(Some(&t0));
        assert_eq!(
            detect_state_drift(before.as_ref(), None),
            Some(StateDrift::StateRemoved)
        );
    }

    #[test]
    fn warning_message_names_the_drift_kind() {
        assert!(
            StateDrift::SerialAdvanced { from: 1, to: 2 }
                .warning(Path::new("."))
                .contains("serial advanced 1 -> 2")
        );
        assert!(
            StateDrift::LineageChanged {
                from: "a".into(),
                to: "b".into()
            }
            .warning(Path::new("."))
            .contains("lineage changed a -> b")
        );
        assert!(
            StateDrift::StateRemoved
                .warning(Path::new("."))
                .contains("state was removed")
        );
        // Every variant must steer the user to re-run plan.
        assert!(
            StateDrift::StateRemoved
                .warning(Path::new("."))
                .contains("re-run `carina plan`")
        );
    }
}
