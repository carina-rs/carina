//! The shared state-document decoder used by state loading and observation authority.
use crate::explicit::{ExplicitFields, PendingPaths, PendingRemovals, StoredExplicit};
use crate::name_override::NameOverride;
use crate::provider::{
    AppliedIdentifier, InFlightCreate, NestedWriteOnlyRecord, PersistedAttributes,
    StateRowInFlightCreate, StateRowUnknownCreateOutcome, UnknownCreateOutcome,
};
use crate::resource::{
    AbsoluteBindingAddress, Current, DeposedKey, PartialReadMarker, PersistedDirectives,
    ResolvedResourceId, ResourceIdentity, ResourceIdentityError, SnapshotState,
    StateDestroyDependencies,
};
use crate::value::PersistedExportValue;
use serde::de::IntoDeserializer;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// State format for this release. Do not bump this constant again within the release.
pub const CURRENT_STATE_VERSION: u32 = 23;
const MIN_READABLE_STATE_VERSION: u32 = 21;
pub const CURRENT_EXPORTS_VERSION: u32 = 1;

/// A backend's receipt that the requested state document was written.
/// Backends return this only after completing a write, never for a stale skip.
#[derive(Debug)]
pub struct StateWritten;

/// A complete resource ID read from a complete state document.
///
/// Decoding JSON is deliberate evidence of a row, not authentication of its
/// bytes or backend origin. Single-row deserialization does not mint a token.
/// Addresses use the same canonical map-key spelling as state loading.
///
/// Loose IDs cannot become row tokens:
///
/// ```compile_fail,E0277
/// use carina_core::{resource::ResolvedResourceId, state_document::StateRowId};
/// fn forge(id: ResolvedResourceId) -> StateRowId { id.into() }
/// ```
///
/// ```compile_fail,E0451
/// use carina_core::{resource::ResolvedResourceId, state_document::StateRowId};
/// fn forge(id: ResolvedResourceId) -> StateRowId { StateRowId { id } }
/// ```
///
/// Tokens have no wire representation:
///
/// ```compile_fail,E0277
/// use carina_core::state_document::StateRowId;
/// fn decode() { let _ = serde_json::from_str::<StateRowId>("{}"); }
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::state_document::StateRowId;
/// fn encode(row: &StateRowId) { let _ = serde_json::to_string(row); }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateRowId {
    id: ResolvedResourceId,
}

impl StateRowId {
    pub fn id(&self) -> &ResolvedResourceId {
        &self.id
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn for_test(id: ResolvedResourceId) -> Self {
        Self { id }
    }
}

/// Private construction ties continuation provenance to complete-document decoding.
#[derive(Debug, Clone)]
pub(crate) struct LoadedCreateRow {
    row: StateRowId,
}
impl LoadedCreateRow {
    pub(crate) fn row(&self) -> &StateRowId {
        &self.row
    }
    /// Preserve decode evidence only along the move that names this exact row.
    pub(crate) fn rebind_for_move(
        &self,
        authority: &crate::effect::MoveAuthority<'_>,
    ) -> Result<Self, crate::differ::CurrentMoveRoutingMismatch> {
        if self.row.id().as_inner() != authority.from() {
            return Err(crate::differ::CurrentMoveRoutingMismatch::new(
                self.row.id().as_inner(),
                authority.from(),
            ));
        }
        Ok(Self {
            row: StateRowId {
                id: ResolvedResourceId::new(authority.to().clone()),
            },
        })
    }

    /// Normalize only this row's own address, preserving its provider route.
    pub(crate) fn canonicalize_address(&self) -> Self {
        let id = self.row.id();
        Self {
            row: StateRowId {
                id: ResolvedResourceId::with_provider_identity(
                    id.provider.clone(),
                    id.resource_type.clone(),
                    ResourceIdentity::new(crate::utils::canonicalize_map_key_address(
                        id.identity().as_str(),
                    )),
                    id.provider_instance.clone(),
                ),
            },
        }
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn for_test(row: StateRowId) -> Self {
        Self { row }
    }
}

/// Immutable row evidence minted only by the complete state-document decoder.
/// This collection is never serialized.
///
/// ```compile_fail,E0277
/// use carina_core::state_document::{LoadedStateRows, StateRowId};
/// fn forge(rows: Vec<StateRowId>) -> LoadedStateRows { rows.into() }
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::state_document::LoadedStateRows;
/// fn encode(rows: &LoadedStateRows) { let _ = serde_json::to_string(rows); }
/// ```
#[derive(Debug, Clone)]
pub struct LoadedStateRows(Vec<StateRowId>);

impl LoadedStateRows {
    pub fn get(&self, id: &crate::resource::ResourceId) -> Option<&StateRowId> {
        self.0.iter().find(|row| row.id().as_inner() == id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &StateRowId> {
        self.0.iter()
    }
}

/// Check the state body version before exports-version validation or row decoding.
fn validate_state_header(bytes: &[u8]) -> Result<u32, StateDocumentDecodeError> {
    #[derive(Deserialize)]
    struct StateHeader {
        version: u32,
        exports_version: Option<u32>,
    }
    let header: StateHeader =
        serde_json::from_slice(bytes).map_err(StateDocumentDecodeError::json_at_root)?;
    if header.version < MIN_READABLE_STATE_VERSION {
        return Err(StateDocumentDecodeError::StateVersionTooOld {
            found: header.version,
            supported: MIN_READABLE_STATE_VERSION,
        });
    }
    if header.version > CURRENT_STATE_VERSION {
        return Err(StateDocumentDecodeError::StateVersionTooNew {
            found: header.version,
            supported: CURRENT_STATE_VERSION,
        });
    }
    validate_exports_version(header.exports_version)?;
    Ok(header.version)
}

/// A complete, typed document. Observation authority can only be minted by
/// decoding bytes, never by passing caller-built parts back to the owner.
#[derive(Debug, Clone)]
pub struct DecodedStateDocument {
    pub serial: u64,
    pub lineage: String,
    pub carina_version: String,
    pub(crate) resources: Vec<DecodedResourceState>,
    pub exports: HashMap<String, PersistedExportValue>,
    pub wire_order: std::sync::Arc<crate::json_field_order::JsonFieldOrder>,
    loaded_rows: LoadedStateRows,
}

impl DecodedStateDocument {
    /// Rows minted by the complete document decoder.
    pub fn resources(&self) -> &[DecodedResourceState] {
        &self.resources
    }

    pub fn loaded_rows(&self) -> &LoadedStateRows {
        &self.loaded_rows
    }
}

#[derive(Deserialize)]
struct UncheckedStateFile {
    serial: u64,
    lineage: String,
    carina_version: String,
    resources: Vec<serde_json::Value>,
    #[serde(default)]
    exports: HashMap<String, serde_json::Value>,
}

struct ErrorSourceChain<'a>(&'a (dyn std::error::Error + 'static));

impl std::fmt::Display for ErrorSourceChain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(error) = source {
            write!(f, ": {error}")?;
            source = error.source();
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum StateDocumentDecodeError {
    Json {
        json_path: String,
        source: serde_json::Error,
    },
    ExportsVersionTooNew {
        found: u32,
        supported: u32,
    },
    StateVersionTooOld {
        found: u32,
        supported: u32,
    },
    StateVersionTooNew {
        found: u32,
        supported: u32,
    },
    InvalidResourceIdentity {
        resource_index: usize,
        provider: String,
        resource_type: String,
        identifier: Option<String>,
        source: ResourceIdentityError,
    },
    Validation(String),
}

impl StateDocumentDecodeError {
    pub fn json_at_root(source: serde_json::Error) -> Self {
        Self::Json {
            json_path: "<root>".to_string(),
            source,
        }
    }

    pub fn json_at_path(path: &serde_path_to_error::Path, source: serde_json::Error) -> Self {
        let path = path.to_string();
        Self::Json {
            json_path: if path == "." {
                "<root>".to_string()
            } else {
                path
            },
            source,
        }
    }

    pub fn json_in_resource(
        index: usize,
        path: &serde_path_to_error::Path,
        source: serde_json::Error,
    ) -> Self {
        let path = path.to_string();
        let json_path = if path == "." {
            format!("resources[{index}]")
        } else if path.starts_with('[') {
            format!("resources[{index}]{path}")
        } else {
            format!("resources[{index}].{path}")
        };
        Self::Json { json_path, source }
    }
}

pub fn validate_exports_version(
    exports_version: Option<u32>,
) -> Result<(), StateDocumentDecodeError> {
    match exports_version {
        Some(found) if found > CURRENT_EXPORTS_VERSION => {
            Err(StateDocumentDecodeError::ExportsVersionTooNew {
                found,
                supported: CURRENT_EXPORTS_VERSION,
            })
        }
        Some(found) if found < CURRENT_EXPORTS_VERSION => {
            Err(StateDocumentDecodeError::Validation(format!(
                "exports version {found} is older than supported version {}; no exports migration exists",
                CURRENT_EXPORTS_VERSION
            )))
        }
        Some(_) => Ok(()),
        None => Err(StateDocumentDecodeError::Validation(
            "missing required top-level exports_version".to_string(),
        )),
    }
}

/// Validate persisted JSON without applying remote-binding value semantics.
pub fn decode_persisted_exports(
    exports: HashMap<String, serde_json::Value>,
) -> Result<HashMap<String, PersistedExportValue>, StateDocumentDecodeError> {
    exports
        .into_iter()
        .map(|(name, value)| {
            serde_json::from_value(value)
                .map(|value| (name.clone(), value))
                .map_err(|error| {
                    StateDocumentDecodeError::Validation(format!(
                        "persisted export {name:?} is not valid persisted JSON: {error}"
                    ))
                })
        })
        .collect()
}

/// The mutually exclusive state of a row's current resource instance.
///
/// The tagged shape is the persistence invariant: an applied
/// identifier and provider continuation token cannot be represented together.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CurrentInstance {
    /// The row retains only deposed generations.
    None,
    /// A completed resource instance.
    Applied {
        identifier: AppliedIdentifier,
        attributes: PersistedAttributes,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        write_only_attributes: Vec<String>,
        nested_write_only: NestedWriteOnlyRecord,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_read: Option<PartialReadMarker>,
    },
    /// A create operation accepted by the provider but not yet ended.
    CreateInFlight {
        #[serde(flatten)]
        pending: InFlightCreate,
    },
    /// A create recorded before sending, with no identifier or resumable
    /// continuation. It may never have been sent, or may have reached the cloud.
    CreateOutcomeUnknown {
        #[serde(flatten)]
        unknown: UnknownCreateOutcome,
    },
    /// A legacy current instance whose provider identifier is absent.
    MissingIdentifier {
        attributes: PersistedAttributes,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        write_only_attributes: Vec<String>,
        nested_write_only: NestedWriteOnlyRecord,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_read: Option<PartialReadMarker>,
    },
}

impl CurrentInstance {
    /// Move a fixture current payload and return the address it actually owns.
    /// A create record must match the complete source ID and stays unchanged
    /// on mismatch. Every payload takes the authority's complete destination ID.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::{resource::ResolvedResourceId, state_document::CurrentInstance};
    /// fn bypass(mut current: CurrentInstance, other: &ResolvedResourceId) {
    ///     current.rebind_for_move(other);
    /// }
    /// ```
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn rebind_for_move(
        &mut self,
        authority: &crate::effect::MoveAuthority<'_>,
    ) -> Result<ResolvedResourceId, crate::differ::CurrentMoveRoutingMismatch> {
        match self {
            Self::CreateInFlight { pending } => {
                pending.rebind_for_move(authority)?;
                Ok(ResolvedResourceId::new(pending.id().clone()))
            }
            Self::CreateOutcomeUnknown { unknown } => {
                unknown.rebind_for_move(authority)?;
                Ok(ResolvedResourceId::new(unknown.id().clone()))
            }
            Self::None | Self::Applied { .. } | Self::MissingIdentifier { .. } => {
                Ok(ResolvedResourceId::new(authority.to().clone()))
            }
        }
    }

    /// Normalize a create record's own map-key address without accepting a
    /// replacement address or changing its issuing provider instance.
    ///
    /// ```compile_fail,E0061
    /// use carina_core::{resource::ResolvedResourceId, state_document::CurrentInstance};
    /// fn readdress(mut current: CurrentInstance, other: &ResolvedResourceId) {
    ///     current.canonicalize_address(other);
    /// }
    /// ```
    pub fn canonicalize_address(&mut self) {
        match self {
            Self::CreateInFlight { pending } => pending.canonicalize_address(),
            Self::CreateOutcomeUnknown { unknown } => unknown.canonicalize_address(),
            Self::None | Self::Applied { .. } | Self::MissingIdentifier { .. } => {}
        }
    }
}

/// Project stored current values. Create records retain their own address;
/// the supplied row address is used only for non-create snapshots.
pub fn current_from_state_row(
    id: &ResolvedResourceId,
    stored: &CurrentInstance,
    dependency_bindings: &StateDestroyDependencies,
) -> Current {
    let (identifier, attributes, partial_read) = match stored {
        CurrentInstance::None => return Current::absent(id.as_inner().clone()),
        CurrentInstance::Applied {
            identifier,
            attributes,
            partial_read,
            ..
        } => (
            Some(identifier.as_str().to_string()),
            attributes,
            partial_read,
        ),
        CurrentInstance::CreateInFlight { pending } => {
            return Current::create_in_flight(pending.clone());
        }
        CurrentInstance::CreateOutcomeUnknown { unknown } => {
            return Current::create_outcome_unknown(unknown.clone());
        }
        CurrentInstance::MissingIdentifier {
            attributes,
            partial_read,
            ..
        } => (None, attributes, partial_read),
    };
    Current::from_snapshot(SnapshotState {
        id: id.as_inner().clone(),
        identifier,
        attributes: attributes.to_values(),
        exists: true,
        dependency_bindings: dependency_bindings.clone().into(),
        partial_read: partial_read.clone(),
    })
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum EncodedCurrentInstance {
    None,
    Applied {
        identifier: AppliedIdentifier,
        attributes: BTreeMap<String, serde_json::Value>,
        #[serde(default)]
        write_only_attributes: Vec<String>,
        nested_write_only: NestedWriteOnlyRecord,
        #[serde(default)]
        partial_read: Option<PartialReadMarker>,
    },
    CreateInFlight {
        envelope: serde_json::Value,
        started_at: serde_json::Value,
    },
    CreateOutcomeUnknown {
        started_at: serde_json::Value,
        #[serde(default = "crate::provider::issued_names_not_recorded")]
        issued_names: crate::provider::IssuedNames,
    },
    MissingIdentifier {
        attributes: BTreeMap<String, serde_json::Value>,
        #[serde(default)]
        write_only_attributes: Vec<String>,
        nested_write_only: NestedWriteOnlyRecord,
        #[serde(default)]
        partial_read: Option<PartialReadMarker>,
    },
}

/// A complete decoded resource row. Prefixes and the current instance cannot
/// be substituted independently before building a prefix reconciliation view.
///
/// ```compile_fail,E0616
/// use carina_core::state_document::DecodedResourceState;
/// fn substitute_prefixes(row: &mut DecodedResourceState) {
///     row.prefixes = Default::default();
/// }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::state_document::{CurrentInstance, DecodedResourceState};
/// fn substitute_current(row: &mut DecodedResourceState, current: CurrentInstance) {
///     row.current = current;
/// }
/// ```
/// The row address is immutable outside its owner.
///
/// ```compile_fail,E0616
/// use carina_core::state_document::DecodedResourceState;
/// fn read(row: &mut DecodedResourceState) { let _ = &row.provider; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::state_document::DecodedResourceState;
/// fn replace(row: &mut DecodedResourceState) { row.provider = Default::default(); }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::state_document::DecodedResourceState;
/// fn read(row: &mut DecodedResourceState) { let _ = &row.resource_type; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::state_document::DecodedResourceState;
/// fn replace(row: &mut DecodedResourceState) { row.resource_type = Default::default(); }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::state_document::DecodedResourceState;
/// fn read(row: &mut DecodedResourceState) { let _ = &row.identity; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::state_document::DecodedResourceState;
/// fn replace(row: &mut DecodedResourceState) { row.identity = "other".into(); }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::state_document::DecodedResourceState;
/// fn read(row: &mut DecodedResourceState) { let _ = &row.directives; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::state_document::DecodedResourceState;
/// fn replace(row: &mut DecodedResourceState) { row.directives = Default::default(); }
/// ```
///
#[derive(Debug, Clone)]
pub struct DecodedResourceState {
    /// Resource type (e.g., "s3.Bucket", "ec2.Vpc")
    resource_type: String,
    /// Resource identity (from the DSL resource address identity)
    identity: ResourceIdentity,
    /// Provider name (e.g., "aws")
    provider: String,
    /// The current resource instance, if any.
    current: CurrentInstance,
    /// Old replacement generations that still need a successful Delete.
    pub deposed: Vec<DecodedDeposedInstance>,
    /// Legacy flag carried forward for state-file compatibility.
    /// Carina no longer sets it, and destroy does not honour it.
    pub protected: bool,
    /// Carina-side directives persisted from the DSL `directives` block.
    directives: PersistedDirectives,
    /// Attribute prefixes used to generate names (e.g., {"bucket_name": "my-app-"})
    prefixes: std::collections::BTreeMap<String, String>,
    /// Compatibility records left by automatic naming in earlier versions.
    /// Retained until configuration admission authorizes their cleanup.
    pub name_overrides: HashMap<String, NameOverride>,
    /// Authored fields and unconfirmed removals decoded as one record.
    pub stored_explicit: StoredExplicit,
    /// The binding name for this resource (from `let` bindings in DSL).
    /// Stored so orphan Delete effects can have tree structure.
    pub binding: Option<AbsoluteBindingAddress>,
    /// Complete resource addresses this resource depends on (via value refs).
    /// Stored so orphan Delete effects can have tree structure.
    ///
    /// Set semantics are provided by
    /// [`crate::resource::ResolvedDependencies`].
    pub dependency_bindings: StateDestroyDependencies,
}

impl DecodedResourceState {
    pub fn provider(&self) -> &str {
        &self.provider
    }
    pub fn resource_type(&self) -> &str {
        &self.resource_type
    }
    pub fn identity(&self) -> &ResourceIdentity {
        &self.identity
    }
    pub fn directives(&self) -> &PersistedDirectives {
        &self.directives
    }
    pub fn provider_instance(&self) -> Option<&str> {
        self.directives.provider_instance.as_deref()
    }

    /// The complete address decoded together with this row's current instance.
    pub fn id(&self) -> ResolvedResourceId {
        ResolvedResourceId::with_provider_identity(
            self.provider.clone(),
            self.resource_type.clone(),
            self.identity.clone(),
            self.directives.provider_instance.clone(),
        )
    }

    /// Borrow the current instance decoded together with this row's prefixes.
    pub fn current(&self) -> &CurrentInstance {
        &self.current
    }

    /// Borrow the prefixes decoded together with this row's current instance.
    pub fn prefixes(&self) -> &BTreeMap<String, String> {
        &self.prefixes
    }

    /// Read prefixes, persisted values, and issued names from this complete row.
    /// Refreshed values and their pending re-read marker take precedence over
    /// persisted values; the overlay cannot replace prefixes or issued names.
    pub(crate) fn prefix_state_info(
        &self,
        current: Option<&crate::resource::SnapshotState>,
    ) -> Option<crate::identifier::PrefixStateInfo> {
        crate::identifier::PrefixStateInfo::from_state_row(self, current)
    }
}

#[derive(Debug, Clone)]
pub struct DecodedDeposedInstance {
    pub key: DeposedKey,
    pub identifier: String,
    pub provider_instance: Option<String>,
    pub attributes: PersistedAttributes,
    pub dependency_bindings: StateDestroyDependencies,
}

#[derive(Deserialize)]
struct EncodedDeposedInstance {
    key: DeposedKey,
    identifier: String,
    #[serde(default)]
    provider_instance: Option<String>,
    attributes: BTreeMap<String, serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "crate::resource::deserialize_state_destroy_dependencies"
    )]
    dependency_bindings: StateDestroyDependencies,
}

#[derive(Deserialize)]
struct EncodedResourceState {
    resource_type: String,
    #[serde(alias = "name")]
    identity: ResourceIdentity,
    provider: String,
    current: EncodedCurrentInstance,
    #[serde(default)]
    deposed: Vec<EncodedDeposedInstance>,
    #[serde(default)]
    protected: bool,
    #[serde(default)]
    directives: PersistedDirectives,
    #[serde(default)]
    prefixes: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    name_overrides: HashMap<String, NameOverride>,
    #[serde(default)]
    explicit: ExplicitFields,
    #[serde(default)]
    pending_removals: Option<PendingRemovals>,
    #[serde(default)]
    binding: Option<AbsoluteBindingAddress>,
    #[serde(
        default,
        deserialize_with = "crate::resource::deserialize_state_destroy_dependencies"
    )]
    dependency_bindings: StateDestroyDependencies,
}

impl<'de> Deserialize<'de> for DecodedResourceState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let row = serde_json::Value::deserialize(deserializer)?;
        let encoded: EncodedResourceState =
            serde_path_to_error::deserialize(row.clone().into_deserializer())
                .map_err(serde::de::Error::custom)?;
        let current = match encoded.current {
            EncodedCurrentInstance::None => CurrentInstance::None,
            EncodedCurrentInstance::Applied {
                identifier,
                attributes,
                write_only_attributes,
                nested_write_only,
                partial_read,
            } => CurrentInstance::Applied {
                identifier,
                attributes: PersistedAttributes::from_state_row(
                    attributes,
                    &write_only_attributes,
                    &nested_write_only,
                )
                .map_err(|error| serde::de::Error::custom(ErrorSourceChain(&error)))?,
                write_only_attributes,
                nested_write_only,
                partial_read,
            },
            EncodedCurrentInstance::CreateInFlight {
                envelope: _envelope,
                started_at: _started_at,
            } => {
                let pending = serde_json::from_value::<StateRowInFlightCreate>(row)
                    .map_err(serde::de::Error::custom)?
                    .into_inner();
                CurrentInstance::CreateInFlight { pending }
            }
            EncodedCurrentInstance::CreateOutcomeUnknown {
                started_at: _started_at,
                issued_names: _issued_names,
            } => {
                let unknown = serde_json::from_value::<StateRowUnknownCreateOutcome>(row)
                    .map_err(serde::de::Error::custom)?
                    .into_inner();
                CurrentInstance::CreateOutcomeUnknown { unknown }
            }
            EncodedCurrentInstance::MissingIdentifier {
                attributes,
                write_only_attributes,
                nested_write_only,
                partial_read,
            } => CurrentInstance::MissingIdentifier {
                attributes: PersistedAttributes::from_state_row(
                    attributes,
                    &write_only_attributes,
                    &nested_write_only,
                )
                .map_err(|error| serde::de::Error::custom(ErrorSourceChain(&error)))?,
                write_only_attributes,
                nested_write_only,
                partial_read,
            },
        };
        let deposed = encoded
            .deposed
            .into_iter()
            .map(|instance| {
                Ok(DecodedDeposedInstance {
                    key: instance.key,
                    identifier: instance.identifier,
                    provider_instance: instance.provider_instance,
                    attributes: PersistedAttributes::from_state_row(
                        instance.attributes,
                        &[],
                        &NestedWriteOnlyRecord::new(),
                    )
                    .map_err(|error| serde::de::Error::custom(ErrorSourceChain(&error)))?,
                    dependency_bindings: instance.dependency_bindings,
                })
            })
            .collect::<Result<Vec<_>, D::Error>>()?;
        let dependency_bindings = encoded.dependency_bindings;
        Ok(Self {
            resource_type: encoded.resource_type,
            identity: encoded.identity,
            provider: encoded.provider,
            current,
            deposed,
            protected: encoded.protected,
            directives: encoded.directives,
            prefixes: encoded.prefixes,
            name_overrides: encoded.name_overrides,
            stored_explicit: StoredExplicit::from_decoded_records(
                encoded.explicit,
                encoded.pending_removals,
            ),
            binding: encoded.binding,
            dependency_bindings,
        })
    }
}

/// Borrowed identity fields shared by decoded and mutable state rows.
pub type StateRowIdentity<'a> = (&'a str, &'a str, &'a ResourceIdentity);
/// Generation key and provider identity, without copying persisted attributes.
pub type DeposedIdentity<'a> = (&'a DeposedKey, &'a str, Option<&'a str>);

pub fn validate_resource_identities<'a, D>(
    resources: impl IntoIterator<Item = (StateRowIdentity<'a>, D)>,
) -> Result<(), String>
where
    D: IntoIterator<Item = DeposedIdentity<'a>>,
{
    let mut resource_identities = HashSet::new();
    for ((provider, resource_type, identity), deposed) in resources {
        if !resource_identities.insert((provider, resource_type, identity.as_str())) {
            return Err(format!(
                "duplicate resource identity (provider={:?}, resource_type={:?}, identity={:?})",
                provider, resource_type, identity
            ));
        }
        validate_deposed_identities((provider, resource_type, identity), deposed)?;
    }
    Ok(())
}

pub fn validate_deposed_identities<'a>(
    (provider, resource_type, identity): StateRowIdentity<'_>,
    deposed: impl IntoIterator<Item = DeposedIdentity<'a>>,
) -> Result<(), String> {
    let mut keys = HashSet::new();
    let mut instance_identities = HashSet::new();
    for (key, identifier, provider_instance) in deposed {
        if !keys.insert(key.as_str()) {
            return Err(format!(
                "duplicate deposed generation key {:?} in resource \
                 (provider={:?}, resource_type={:?}, identity={:?})",
                key, provider, resource_type, identity
            ));
        }
        if !instance_identities.insert((identifier, provider_instance)) {
            return Err(format!(
                "duplicate deposed generation identity \
                 (identifier={:?}, provider_instance={:?}) in resource \
                 (provider={:?}, resource_type={:?}, identity={:?})",
                identifier, provider_instance, provider, resource_type, identity
            ));
        }
    }
    Ok(())
}

/// The only supported historical authoring encoding. Keeping this enum private
/// ensures v22 rows cannot accidentally decode the removed whole-value variant.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum V21ExplicitFields {
    Leaf,
    Struct { children: HashMap<String, Self> },
    List { element: Box<Self> },
    ListElements { elements: Vec<Self> },
    WholeValue { pending: PendingPaths },
    Unrecorded,
}

impl V21ExplicitFields {
    fn convert(
        self,
        prefix: &mut Vec<String>,
        pending: &mut BTreeSet<Vec<String>>,
    ) -> ExplicitFields {
        match self {
            Self::Leaf => ExplicitFields::Leaf,
            Self::Unrecorded => ExplicitFields::Unrecorded,
            Self::Struct { children } => ExplicitFields::Struct {
                children: children
                    .into_iter()
                    .map(|(key, child)| {
                        prefix.push(key.clone());
                        let child = child.convert(prefix, pending);
                        prefix.pop();
                        (key, child)
                    })
                    .collect(),
            },
            Self::List { element } => ExplicitFields::List {
                element: Box::new(element.convert(prefix, pending)),
            },
            Self::ListElements { elements } => ExplicitFields::ListElements {
                elements: elements
                    .into_iter()
                    .map(|element| element.convert(prefix, pending))
                    .collect(),
            },
            Self::WholeValue { pending: paths } => {
                for path in paths.iter() {
                    let mut full_path = prefix.clone();
                    full_path.extend_from_slice(path);
                    pending.insert(full_path);
                }
                ExplicitFields::Leaf
            }
        }
    }
}

fn convert_v21_row(
    value: &mut serde_json::Value,
    index: usize,
) -> Result<(), StateDocumentDecodeError> {
    let Some(explicit) = value.get("explicit").cloned() else {
        return Ok(());
    };
    let legacy: V21ExplicitFields = serde_path_to_error::deserialize(explicit.into_deserializer())
        .map_err(|error| {
            let path = format!("resources[{index}].explicit.{}", error.path());
            StateDocumentDecodeError::Json {
                json_path: path,
                source: error.into_inner(),
            }
        })?;
    let mut pending = BTreeSet::new();
    let explicit = legacy.convert(&mut Vec::new(), &mut pending);
    value["explicit"] =
        serde_json::to_value(explicit).map_err(StateDocumentDecodeError::json_at_root)?;
    if let Some(existing) = value.get("pending_removals") {
        let existing: Option<PendingRemovals> = serde_json::from_value(existing.clone())
            .map_err(StateDocumentDecodeError::json_at_root)?;
        if let Some(existing) = existing {
            pending.extend(existing.iter().map(<[String]>::to_vec));
        }
    }
    if let Some(pending) = PendingRemovals::try_new(pending) {
        value["pending_removals"] =
            serde_json::to_value(pending).map_err(StateDocumentDecodeError::json_at_root)?;
    }
    Ok(())
}

/// Legacy rows have no provenance, even if an unknown field happened to use
/// the v23 spelling. Migration always records the conservative kind.
fn convert_legacy_dependency_kinds(row: &mut serde_json::Value) {
    fn convert(dependencies: Option<&mut serde_json::Value>) {
        if let Some(serde_json::Value::Array(entries)) = dependencies {
            for entry in entries {
                if let Some(entry) = entry.as_object_mut() {
                    entry.insert("kind".into(), serde_json::json!("NotRecorded"));
                }
            }
        }
    }
    convert(row.get_mut("dependency_bindings"));
    if let Some(serde_json::Value::Array(deposed)) = row.get_mut("deposed") {
        for instance in deposed {
            convert(instance.get_mut("dependency_bindings"));
        }
    }
}

/// Upgrade each row through every intervening state format before typed decoding.
///
/// Every v23 addition must decode a missing value to an explicit not-recorded
/// variant, never to a value that claims something was recorded; the version is
/// bumped once per release.
fn upgrade_row(
    from_version: u32,
    row: &mut serde_json::Value,
    index: usize,
) -> Result<(), StateDocumentDecodeError> {
    for version in from_version..CURRENT_STATE_VERSION {
        match version {
            21 => convert_v21_row(row, index)?,
            22 => {
                // v22 -> v23: missing create_in_flight envelope.issued_names
                // and create_outcome_unknown issued_names both decode as
                // IssuedNames::NotRecorded, so no JSON rewrite is needed.
                // Legacy dependency entries carry no trustworthy provenance.
                convert_legacy_dependency_kinds(row);
                // Add later v23 additions to this step without another bump.
            }
            _ => unreachable!("state header admitted an unsupported upgrade source"),
        }
    }
    Ok(())
}

pub(crate) fn decode_state_document(
    bytes: &[u8],
) -> Result<DecodedStateDocument, StateDocumentDecodeError> {
    let content = std::str::from_utf8(bytes).map_err(|error| {
        StateDocumentDecodeError::Validation(format!("State file is not valid UTF-8: {error}"))
    })?;
    let version = validate_state_header(content.as_bytes())?;
    let mut deserializer = serde_json::Deserializer::from_str(content);
    let mut path = serde_path_to_error::Track::new();
    let mut wire_order = crate::json_field_order::JsonFieldOrder::default();
    let unchecked: UncheckedStateFile = wire_order
        .deserialize(serde_path_to_error::Deserializer::new(
            &mut deserializer,
            &mut path,
        ))
        .map_err(|error| StateDocumentDecodeError::json_at_path(&path.path(), error))?;
    deserializer
        .end()
        .map_err(StateDocumentDecodeError::json_at_root)?;
    let mut resources = unchecked
        .resources
        .into_iter()
        .enumerate()
        .map(|(index, mut value)| {
            upgrade_row(version, &mut value, index)?;
            let identity = value
                .get("identity")
                .or_else(|| value.get("name"))
                .and_then(serde_json::Value::as_str);
            if let Some(identity) = identity
                && let Err(source) = ResourceIdentity::try_from(identity.to_owned())
            {
                let provider = value
                    .get("provider")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<missing>")
                    .to_owned();
                let resource_type = value
                    .get("resource_type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<missing>")
                    .to_owned();
                let identifier = value
                    .get("current")
                    .and_then(|current| current.get("identifier"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                return Err(StateDocumentDecodeError::InvalidResourceIdentity {
                    resource_index: index,
                    provider,
                    resource_type,
                    identifier,
                    source,
                });
            }
            let _: EncodedResourceState = serde_path_to_error::deserialize(
                value.clone().into_deserializer(),
            )
            .map_err(|error| {
                let path = error.path().clone();
                StateDocumentDecodeError::json_in_resource(index, &path, error.into_inner())
            })?;
            serde_path_to_error::deserialize(value.into_deserializer()).map_err(|error| {
                let path = error.path().clone();
                StateDocumentDecodeError::json_in_resource(index, &path, error.into_inner())
            })
        })
        .collect::<Result<Vec<DecodedResourceState>, StateDocumentDecodeError>>()?;
    let exports = decode_persisted_exports(unchecked.exports)?;
    validate_resource_identities(resources.iter().map(|row| {
        (
            (
                row.provider.as_str(),
                row.resource_type.as_str(),
                &row.identity,
            ),
            row.deposed.iter().map(|old| {
                (
                    &old.key,
                    old.identifier.as_str(),
                    old.provider_instance.as_deref(),
                )
            }),
        )
    }))
    .map_err(StateDocumentDecodeError::Validation)?;
    let loaded_rows = resources
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let identity = ResourceIdentity::try_from(crate::utils::canonicalize_map_key_address(
                row.identity().as_str(),
            ))
            .map_err(|source| StateDocumentDecodeError::InvalidResourceIdentity {
                resource_index: index,
                provider: row.provider().to_owned(),
                resource_type: row.resource_type().to_owned(),
                identifier: None,
                source,
            })?;
            Ok(StateRowId {
                id: ResolvedResourceId::with_provider_identity(
                    row.provider(),
                    row.resource_type(),
                    identity,
                    row.directives().provider_instance.clone(),
                ),
            })
        })
        .collect::<Result<Vec<_>, StateDocumentDecodeError>>()?;
    for (resource, row) in resources.iter_mut().zip(&loaded_rows) {
        if let CurrentInstance::CreateInFlight { pending } = &mut resource.current {
            pending.attach_loaded_row(LoadedCreateRow { row: row.clone() });
        }
    }
    Ok(DecodedStateDocument {
        wire_order: std::sync::Arc::new(wire_order),
        serial: unchecked.serial,
        lineage: unchecked.lineage,
        carina_version: unchecked.carina_version,
        resources,
        exports,
        loaded_rows: LoadedStateRows(loaded_rows),
    })
}

#[cfg(test)]
#[path = "state_document_list_secret_tests.rs"]
mod list_secret_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issued_names_current_projection_keeps_record_address() {
        for kind in ["create_in_flight", "create_outcome_unknown"] {
            let mut current =
                serde_json::json!({"kind": kind, "started_at": "2026-10-23T08:00:00Z"});
            if kind == "create_in_flight" {
                current["envelope"] = serde_json::json!({"token": "pending", "write_only": {}, "secrets": {},
                    "issued_names": {"name": "issued-second"}});
            } else {
                current["issued_names"] = serde_json::json!({"name": "issued-second"});
            }
            let row: DecodedResourceState = serde_json::from_value(serde_json::json!({
                "provider": "mock", "resource_type": "test.resource", "identity": "owner",
                "directives": {"provider_instance": "second"},
                "prefixes": {"name": "issued-"}, "current": current,
            }))
            .unwrap();
            let unrelated = ResolvedResourceId::with_provider_identity(
                "other",
                "other.Resource",
                "unrelated",
                Some("wrong".into()),
            );
            let projected =
                current_from_state_row(&unrelated, row.current(), &row.dependency_bindings);
            assert_eq!(projected.id(), row.id().as_inner());
            let names = match projected {
                Current::CreateInFlight(pending) => pending.issued_names().clone(),
                Current::CreateOutcomeUnknown(unknown) => unknown.issued_names().clone(),
                _ => panic!("create lifecycle must be retained"),
            };
            assert_eq!(
                serde_json::to_value(names).unwrap(),
                serde_json::json!({"name": "issued-second"})
            );
        }
    }

    #[test]
    fn v24_is_rejected_before_exports_and_row_decoding() {
        let error =
            decode_state_document(br#"{"version":24,"resources":[{"invalid":true}]}"#).unwrap_err();
        assert!(matches!(
            error,
            StateDocumentDecodeError::StateVersionTooNew {
                found: 24,
                supported: 23
            }
        ));
    }

    #[test]
    fn v23_additions_decode_v22_as_not_recorded() {
        let fixture = include_bytes!("../tests/fixtures/state_document/v22_pending_prefix.json");
        let document = decode_state_document(fixture).expect("v22 remains readable");
        let current = serde_json::to_value(&document.resources[0].current).unwrap();
        let CurrentInstance::CreateInFlight { pending } = &document.resources[0].current else {
            panic!("fixture must contain a pending create");
        };
        let unknown_current = serde_json::to_value(&document.resources[1].current).unwrap();
        let CurrentInstance::CreateOutcomeUnknown { unknown } = &document.resources[1].current
        else {
            panic!("fixture must contain an outcome-unknown create");
        };
        let dependency =
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "dependency", None);

        // List every v23 addition here. Missing data must never claim a record.
        let v23_additions = [
            (
                "create_in_flight.envelope.issued_names",
                matches!(
                    pending.issued_names(),
                    crate::provider::IssuedNames::NotRecorded
                ),
            ),
            (
                "create_outcome_unknown.issued_names",
                matches!(
                    unknown.issued_names(),
                    crate::provider::IssuedNames::NotRecorded
                ),
            ),
            (
                "dependency_bindings[].kind",
                document.resources[0].dependency_bindings.kind(&dependency)
                    == Some(crate::resource::StateDependencyKind::NotRecorded),
            ),
            (
                "deposed[].dependency_bindings[].kind",
                document.resources[0].deposed[0]
                    .dependency_bindings
                    .kind(&dependency)
                    == Some(crate::resource::StateDependencyKind::NotRecorded),
            ),
        ];
        for (addition, not_recorded) in v23_additions {
            assert!(
                not_recorded,
                "{addition} must remain not recorded: {current:#}"
            );
        }
        assert!(current["envelope"].get("issued_names").is_none());
        assert!(unknown_current.get("issued_names").is_none());

        let mut reencoded: serde_json::Value = serde_json::from_slice(fixture).unwrap();
        reencoded["version"] = serde_json::json!(CURRENT_STATE_VERSION);
        reencoded["resources"][0]["current"] = current;
        reencoded["resources"][1]["current"] = unknown_current;
        assert_eq!(reencoded["version"], 23);
        let reloaded = decode_state_document(&serde_json::to_vec(&reencoded).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&reloaded.resources[0].current).unwrap(),
            reencoded["resources"][0]["current"]
        );
        assert_eq!(
            serde_json::to_value(&reloaded.resources[1].current).unwrap(),
            reencoded["resources"][1]["current"]
        );
    }

    #[test]
    fn v23_main_without_dependency_kinds_preserves_issued_names() {
        // Captured from main 8e374c8d7 using the mock provider, including a
        // create paused with CARINA_MOCK_CREATE_MODE=pending.
        let fixture = include_bytes!("../tests/fixtures/state_document/v23_main_8e374c8d7.json");
        let original: serde_json::Value = serde_json::from_slice(fixture).unwrap();
        let document = decode_state_document(fixture).expect("earlier v23 writers remain readable");
        let mut dependency_count = 0;
        for row in &document.resources {
            for dependency in row.dependency_bindings.iter() {
                assert_eq!(
                    row.dependency_bindings.kind(dependency),
                    Some(crate::resource::StateDependencyKind::NotRecorded)
                );
                dependency_count += 1;
            }
            let encoded = serde_json::to_value(&row.dependency_bindings).unwrap();
            assert!(
                encoded
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|entry| entry["kind"] == "NotRecorded")
            );
        }
        assert_eq!(
            dependency_count, 3,
            "fixture must exercise kind-less entries"
        );
        let pending_row = document
            .resources
            .iter()
            .find(|row| row.identity().as_str() == "pending")
            .unwrap();
        let original_row = original["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == "pending")
            .unwrap();
        let CurrentInstance::CreateInFlight { pending } = pending_row.current() else {
            panic!("fixture must contain an in-flight create");
        };
        assert_eq!(
            serde_json::to_value(pending.issued_names()).unwrap(),
            original_row["current"]["envelope"]["issued_names"]
        );
        assert_eq!(
            serde_json::to_value(pending_row.current()).unwrap(),
            original_row["current"]
        );
    }

    #[test]
    fn v23_recorded_issued_names_round_trip() {
        let mut fixture: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../tests/fixtures/state_document/v22_pending_prefix.json"
        ))
        .unwrap();
        fixture["version"] = serde_json::json!(23);
        let secret_name = "secret-prefix-issued12";
        let hash = crate::resource::RedactedSecretHash::generate(secret_name.as_bytes());
        for names in [
            serde_json::json!({}),
            serde_json::json!({"name": "a-issued12"}),
            serde_json::json!({"name": {"$secret": hash.encoded_digest()}}),
        ] {
            fixture["resources"][0]["current"]["envelope"]["issued_names"] = names.clone();
            fixture["resources"][1]["current"]["issued_names"] = names;
            let document = decode_state_document(&serde_json::to_vec(&fixture).unwrap())
                .expect("v23 issued names load");
            let CurrentInstance::CreateInFlight { pending } = &document.resources[0].current else {
                panic!("fixture must contain a pending create");
            };
            assert!(matches!(
                pending.issued_names(),
                crate::provider::IssuedNames::Recorded(_)
            ));
            let CurrentInstance::CreateOutcomeUnknown { unknown } = &document.resources[1].current
            else {
                panic!("fixture must contain an outcome-unknown create");
            };
            assert!(matches!(
                unknown.issued_names(),
                crate::provider::IssuedNames::Recorded(_)
            ));
            let current = serde_json::to_value(&document.resources[0].current).unwrap();
            assert_eq!(current, fixture["resources"][0]["current"]);
            assert!(!current.to_string().contains(secret_name));
            let unknown_current = serde_json::to_value(&document.resources[1].current).unwrap();
            assert_eq!(unknown_current, fixture["resources"][1]["current"]);
            assert!(!unknown_current.to_string().contains(secret_name));
        }
    }

    #[test]
    fn v21_pending_paths_preserve_empty_map_keys() {
        let mut row = serde_json::json!({
            "explicit": {
                "kind": "whole-value",
                "pending": [["labels", ""], ["tags"]]
            }
        });
        convert_v21_row(&mut row, 0).unwrap();
        assert_eq!(row["explicit"], serde_json::json!({"kind": "leaf"}));
        assert_eq!(
            row["pending_removals"],
            serde_json::json!([["labels", ""], ["tags"]])
        );
    }

    #[test]
    fn v21_pending_paths_reject_empty_sets_and_empty_paths() {
        for pending in [
            serde_json::json!([]),
            serde_json::json!([[]]),
            serde_json::json!([["labels", ""], []]),
        ] {
            let mut row = serde_json::json!({
                "explicit": {"kind": "whole-value", "pending": pending}
            });
            let error = convert_v21_row(&mut row, 0).unwrap_err();
            let StateDocumentDecodeError::Json { source, .. } = error else {
                panic!("expected invalid pending paths to fail JSON decoding: {error:?}");
            };
            assert!(
                source
                    .to_string()
                    .contains("pending paths must be a non-empty set of non-empty field paths"),
                "{source}"
            );
        }
    }

    #[test]
    fn current_rows_reject_the_removed_whole_value_encoding() {
        let row = serde_json::json!({
            "resource_type": "listener.Listener", "identity": "listener", "provider": "mock",
            "current": {"kind": "none"},
            "explicit": {"kind": "whole-value", "pending": [["description"]]}
        });
        assert!(serde_json::from_value::<DecodedResourceState>(row).is_err());
    }
}
