//! State file structures for persisting infrastructure state

use std::borrow::Cow;

mod create_rows;
pub use create_rows::{
    CreateRowResources, DuplicateCreateResource, InFlightResource, UnknownCreateResource,
};

use carina_core::binding_index::SecretPreservingAttributes;
use carina_core::differ::{ComparisonContext, Orphan, ReferenceEquality};
use carina_core::effect::{MoveAuthority, ReleaseListKeysEffect};
use carina_core::executor::{
    AcceptedRequest, AcceptedRequestKind, CarriedMetadata, CreateProvenance,
};
use carina_core::explicit::{
    self, DesiredAuthoringBasis, ExplicitFieldsView, PriorStoredAuthoring, StoredExplicit,
};
use carina_core::live_readers::IdentifyingStrings;
pub use carina_core::name_override::NameOverride;
use carina_core::name_override::NameOverrideSource;
use carina_core::parser::StateBlockAddress;
use carina_core::plan::ReplacementPreviousAttributesForStateWriteback;
use carina_core::provider::{
    AppliedIdentifier, EmptyAppliedIdentifier, HostCreateObservation, HostIdentifiedCreate,
    InFlightPersistence, NestedWriteOnlyRecord, PersistedAttributes, PersistedAttributesError,
    RawSavedAttrs, Sent, SentAttributes, SentRecord, StateTransformMap, UnknownCreateOutcome,
    merge_previous_secret_hashes_into_provider_value, previous_hash,
    restrict_previous_secret_hashes_to_leaves,
};
pub use carina_core::resource::DeposedKey;
#[cfg(test)]
use carina_core::resource::Resource;
use carina_core::resource::knowledge::is_known_public;
use carina_core::resource::{
    AbsoluteBindingAddress, ConcreteValue, Current, DataSource, PartialReadMarker, PendingReRead,
    PersistedDirectives, ResolvedResource, ResolvedResourceId, ResourceId, ResourceIdentity,
    SnapshotState, SnapshotValue, State, StateDestroyDependencies, StateValueLeaf,
    UnavailableSecretError, Value,
};
use carina_core::schema::{
    CompiledResourceSchema as ResourceSchema, FieldName, LeafPath, SchemaKind, SchemaRegistry,
    schema_write_only_keys,
};
use carina_core::validation::admission::final_input::{FinalDesiredAttributes, FinalDesiredValues};
use carina_core::value::{
    PersistedExportValue, PersistedValue, SerializationError, contains_unredacted_secret,
    merge_secrets_into_observation_json, merge_secrets_into_provider_json,
    union_secret_shapes_after_resolution,
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::backend::{BackendError, InvalidResourceIdentityError, InvalidStateJsonError};
pub use carina_core::state_document::CurrentInstance;
use carina_core::state_document::{
    LoadedStateRows, StateDocumentDecodeError as StateFileDecodeError, StateRowId,
    decode_persisted_exports, validate_deposed_identities, validate_exports_version,
    validate_resource_identities,
};

#[cfg(any(test, feature = "test-utils"))]
fn persisted_attributes_from_test_json(
    attributes: impl IntoIterator<Item = (String, serde_json::Value)>,
) -> PersistedAttributes {
    PersistedAttributes::from_encoded(attributes)
        .expect("test state row contains valid persisted JSON")
}

/// Select persisted values that count as recorded write-only state.
///
/// Schema-backed paths infer the set from every schema write-only key present
/// in the persisted map, including rows written before metadata was reliable.
/// Orphan refresh additionally supplies the row's recorded list so it can
/// preserve values when the schema is unavailable or no longer marks a key
/// write-only.
fn recorded_write_only_keys(
    schema: Option<&ResourceSchema>,
    attributes: &PersistedAttributes,
    orphan_recorded: &[String],
) -> HashSet<String> {
    let mut keys = schema_write_only_keys(schema);
    keys.extend(orphan_recorded.iter().cloned());
    keys.retain(|key| attributes.contains_key(key));
    keys
}

// Release authority is private to the row serialization seam. Public row
// writers receive previous attributes and cannot choose a releasing policy.
enum PreviousSecretHashAuthority<'a> {
    None,
    AllPreviouslyHashedKeys(&'a PersistedAttributes),
    MatchingFinalDesiredValue {
        previous: &'a PersistedAttributes,
        desired: &'a FinalDesiredAttributes,
    },
    AcceptedWrite {
        previous: &'a PersistedAttributes,
        request: &'a AcceptedRequest,
        request_attributes: Cow<'a, IndexMap<String, Value>>,
        final_desired: Option<&'a FinalDesiredAttributes>,
    },
}

#[derive(Clone, Copy)]
struct DesiredValueComparison<'a> {
    schema: Option<&'a ResourceSchema>,
}

/// Whether desired provides a fully concrete public value for an attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesiredKey {
    Absent,
    KnownPublic,
    NotKnownPublic,
}

impl DesiredKey {
    fn from_attributes(attributes: &IndexMap<String, Value>, key: &str) -> Self {
        // Known proofs can contain protected Secret nodes; exclude those too.
        match attributes.get(key) {
            None => Self::Absent,
            Some(value) if is_known_public(value) => Self::KnownPublic,
            Some(_) => Self::NotKnownPublic,
        }
    }
}

/// Whether desired-secret masking has already protected the provider value.
#[derive(Clone, Copy)]
enum PreviousSecretHashInput<'a> {
    ProviderValue(Option<&'a PersistedValue>),
    DesiredSecretsMasked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviousSecretHashDecision<'a> {
    Release,
    Protect,
    ProtectLeaves(&'a [LeafPath]),
}

/// Provider values selected for a state row before secret protection.
///
/// Construction always strips every write-only key known from the schema (and
/// any state-row metadata supplied by the orphan path). Such a key can re-enter
/// only through the private accepted-request or persisted-generation overlay
/// methods below. Keeping this type private prevents downstream callers from
/// relabelling an arbitrary provider map as provenance-safe.
#[derive(Debug)]
struct SelectedStateAttributes {
    encoded: BTreeMap<String, PersistedValue>,
    write_only_keys: HashSet<String>,
    retained_write_only: HashSet<String>,
}

impl SelectedStateAttributes {
    fn write_only_keys(
        schema: Option<&ResourceSchema>,
        additionally_recorded: &[String],
    ) -> HashSet<String> {
        let mut keys = schema_write_only_keys(schema);
        keys.extend(additionally_recorded.iter().cloned());
        keys
    }

    fn from_provider_values_lossy<P: StateValueLeaf>(
        attributes: &BTreeMap<String, Value<P>>,
        schema: Option<&ResourceSchema>,
        additionally_recorded: &[String],
    ) -> Result<Self, SerializationError> {
        let write_only_keys = Self::write_only_keys(schema, additionally_recorded);
        let mut encoded = BTreeMap::new();
        for (key, value) in attributes {
            if write_only_keys.contains(key) {
                continue;
            }
            match PersistedValue::encode_provider_value(value, None) {
                Ok(value) => {
                    encoded.insert(key.clone(), value);
                }
                Err(error @ SerializationError::UnavailableSecret(_)) => return Err(error),
                Err(_) => {}
            }
        }
        Ok(Self {
            encoded,
            write_only_keys,
            retained_write_only: HashSet::new(),
        })
    }

    fn try_from_provider_values<P: StateValueLeaf>(
        attributes: &BTreeMap<String, Value<P>>,
        schema: Option<&ResourceSchema>,
        additionally_recorded: &[String],
        preferred_hashes: Option<&PersistedAttributes>,
        previous: Option<&PersistedAttributes>,
    ) -> Result<Self, SerializationError> {
        let write_only_keys = Self::write_only_keys(schema, additionally_recorded);
        let encoded = attributes
            .iter()
            .filter(|(key, _)| !write_only_keys.contains(*key))
            .map(|(key, value)| {
                PersistedValue::encode_provider_value(
                    value,
                    previous_hash(preferred_hashes, previous, key),
                )
                .map(|value| (key.clone(), value))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            encoded,
            write_only_keys,
            retained_write_only: HashSet::new(),
        })
    }

    fn from_persisted_generation(
        attributes: &PersistedAttributes,
        schema: Option<&ResourceSchema>,
        additionally_recorded: &[String],
    ) -> Self {
        let write_only_keys = Self::write_only_keys(schema, additionally_recorded);
        let encoded = attributes
            .keys()
            .filter_map(|key| {
                attributes
                    .encoded_value(key)
                    .cloned()
                    .map(|value| (key.clone(), value))
            })
            .collect::<BTreeMap<_, _>>();
        let retained_write_only = write_only_keys
            .iter()
            .filter(|key| encoded.contains_key(*key))
            .cloned()
            .collect();
        Self {
            encoded,
            write_only_keys,
            retained_write_only,
        }
    }

    fn insert_write_only(&mut self, key: String, value: PersistedValue) {
        self.write_only_keys.insert(key.clone());
        self.retained_write_only.insert(key.clone());
        self.encoded.insert(key, value);
    }

    fn carry_write_only(
        &mut self,
        previous: &PersistedAttributes,
        keys: impl IntoIterator<Item = String>,
    ) {
        for key in keys {
            if let Some(value) = previous.encoded_value(&key).cloned() {
                self.insert_write_only(key, value);
            }
        }
    }

    fn overlay_sent(&mut self, sent: &PersistedAttributes, sent_write_only: &HashSet<String>) {
        for key in sent.keys() {
            let Some(value) = sent.encoded_value(key).cloned() else {
                continue;
            };
            if sent_write_only.contains(key) {
                self.insert_write_only(key.clone(), value);
            } else if !self.write_only_keys.contains(key) {
                self.encoded.entry(key.clone()).or_insert(value);
            }
        }
    }

    fn authority_attributes<'a>(
        authority: &'a PreviousSecretHashAuthority<'_>,
    ) -> Option<&'a PersistedAttributes> {
        match authority {
            PreviousSecretHashAuthority::None => None,
            PreviousSecretHashAuthority::AllPreviouslyHashedKeys(attributes)
            | PreviousSecretHashAuthority::MatchingFinalDesiredValue {
                previous: attributes,
                ..
            }
            | PreviousSecretHashAuthority::AcceptedWrite {
                previous: attributes,
                ..
            } => Some(attributes),
        }
    }

    fn decide_previous_secret_hash<'a>(
        authority: &'a PreviousSecretHashAuthority<'_>,
        key: &str,
        input: PreviousSecretHashInput<'_>,
        comparison: Option<DesiredValueComparison<'_>>,
    ) -> PreviousSecretHashDecision<'a> {
        if let PreviousSecretHashAuthority::AcceptedWrite {
            request,
            request_attributes,
            ..
        } = authority
            && (matches!(input, PreviousSecretHashInput::DesiredSecretsMasked)
                || DesiredKey::from_attributes(request_attributes, key) == DesiredKey::KnownPublic)
        {
            match request.kind() {
                AcceptedRequestKind::Create(_) => return PreviousSecretHashDecision::Release,
                AcceptedRequestKind::Update { sent, removed: _ } => {
                    if let Some(sent) = sent.get(key) {
                        return if sent.grafted_leaves().is_empty() {
                            PreviousSecretHashDecision::Release
                        } else {
                            PreviousSecretHashDecision::ProtectLeaves(sent.grafted_leaves())
                        };
                    }
                }
            }
        }
        let provider_value = match input {
            PreviousSecretHashInput::ProviderValue(value) => value,
            // Only accepted public writes above can release previous leaf
            // hashes. Otherwise merge them into the already-masked value.
            PreviousSecretHashInput::DesiredSecretsMasked => {
                return if matches!(authority, PreviousSecretHashAuthority::None) {
                    PreviousSecretHashDecision::Release
                } else {
                    PreviousSecretHashDecision::Protect
                };
            }
        };
        let final_desired = match authority {
            PreviousSecretHashAuthority::None => return PreviousSecretHashDecision::Release,
            PreviousSecretHashAuthority::AllPreviouslyHashedKeys(_) => {
                return PreviousSecretHashDecision::Protect;
            }
            PreviousSecretHashAuthority::AcceptedWrite { final_desired, .. } => match final_desired
            {
                Some(desired) => *desired,
                None => return PreviousSecretHashDecision::Protect,
            },
            PreviousSecretHashAuthority::MatchingFinalDesiredValue { desired, .. } => *desired,
        };
        let desired_attributes = final_desired.attributes();
        if DesiredKey::from_attributes(desired_attributes, key) != DesiredKey::KnownPublic {
            return PreviousSecretHashDecision::Protect;
        }
        // Decode through the existing state projection. A retained hash has no
        // plaintext projection and cannot prove equality to a final public value.
        // Neither comparison operand nor projection error leaves this seam.
        let provider_plaintext = provider_value
            .and_then(PersistedValue::decode)
            .and_then(|value| value.to_value_at(key).ok());
        if provider_plaintext
            .as_ref()
            .zip(comparison)
            .is_some_and(|(provider, comparison)| {
                carina_core::differ::public_final_desired_matches_provider(
                    provider,
                    final_desired,
                    key,
                    comparison.schema,
                )
            })
        {
            PreviousSecretHashDecision::Release
        } else {
            PreviousSecretHashDecision::Protect
        }
    }

    fn protect_previous_secret_hashes(
        &mut self,
        authority: &PreviousSecretHashAuthority<'_>,
        protected_secret_keys: &mut HashSet<String>,
        comparison: Option<DesiredValueComparison<'_>>,
    ) -> Result<(), SerializationError> {
        let Some(previous) = Self::authority_attributes(authority) else {
            return Ok(());
        };
        let keys = previous.keys().cloned().collect::<Vec<_>>();
        for key in keys {
            if self.write_only_keys.contains(&key) && !self.retained_write_only.contains(&key) {
                continue;
            }
            let Some(previous_value) = previous.encoded_value(&key) else {
                continue;
            };
            let input = if protected_secret_keys.contains(&key) {
                PreviousSecretHashInput::DesiredSecretsMasked
            } else {
                PreviousSecretHashInput::ProviderValue(self.encoded.get(&key))
            };
            let previous_value =
                match Self::decide_previous_secret_hash(authority, &key, input, comparison) {
                    PreviousSecretHashDecision::Release => continue,
                    PreviousSecretHashDecision::Protect => Cow::Borrowed(previous_value),
                    PreviousSecretHashDecision::ProtectLeaves(leaves) => Cow::Owned(
                        restrict_previous_secret_hashes_to_leaves(previous_value, leaves)?,
                    ),
                };
            let Some(masked) = merge_previous_secret_hashes_into_provider_value(
                &previous_value,
                self.encoded.get(&key),
            )?
            else {
                continue;
            };
            self.encoded.insert(key.clone(), masked);
            protected_secret_keys.insert(key);
        }
        Ok(())
    }

    fn protect_for_resource<S>(
        mut self,
        resource: &ResolvedResource<S>,
        previous_hash_authority: PreviousSecretHashAuthority<'_>,
        preferred_hashes: Option<&PersistedAttributes>,
        strict_desired: bool,
        comparison: Option<DesiredValueComparison<'_>>,
    ) -> Result<Self, SerializationError> {
        let mut protected_secret_keys = HashSet::new();
        for (key, desired_value) in &resource.attributes {
            let is_write_only = self.write_only_keys.contains(key);
            let is_retained_write_only = is_write_only && self.retained_write_only.contains(key);
            if is_write_only && !is_retained_write_only {
                continue;
            }
            if !contains_unredacted_secret(desired_value) {
                continue;
            }
            let previous = previous_hash(
                preferred_hashes,
                Self::authority_attributes(&previous_hash_authority),
                key,
            );
            let masked = match self.encoded.get(key).cloned() {
                Some(selected_value) if is_retained_write_only => {
                    merge_secrets_into_observation_json(desired_value, &selected_value, previous)
                }
                Some(provider_value) => {
                    merge_secrets_into_provider_json(desired_value, &provider_value, previous)
                }
                None if is_write_only => continue,
                None => PersistedValue::encode_desired_value(desired_value, previous),
            };
            match masked {
                Ok(masked) => {
                    self.encoded.insert(key.clone(), masked);
                    protected_secret_keys.insert(key.clone());
                }
                Err(error)
                    if strict_desired
                        || matches!(&error, SerializationError::UnavailableSecret(_)) =>
                {
                    return Err(error);
                }
                Err(_) => {
                    self.encoded.remove(key);
                }
            }
        }
        self.protect_previous_secret_hashes(
            &previous_hash_authority,
            &mut protected_secret_keys,
            comparison,
        )?;
        Ok(self)
    }

    fn protect_observation<S>(
        mut self,
        resource: &ResolvedResource<S>,
        previous_attributes: Option<&PersistedAttributes>,
        final_desired: Option<&FinalDesiredAttributes>,
        preferred_hashes: Option<&PersistedAttributes>,
        comparison: Option<DesiredValueComparison<'_>>,
    ) -> Result<Self, SerializationError> {
        let mut protected_secret_keys = HashSet::new();
        for (key, desired_value) in &resource.attributes {
            if !contains_unredacted_secret(desired_value) {
                continue;
            }
            let Some(observed_or_sent_value) = self.encoded.get(key).cloned() else {
                continue;
            };
            let previous = previous_hash(preferred_hashes, previous_attributes, key);
            let masked = merge_secrets_into_observation_json(
                desired_value,
                &observed_or_sent_value,
                previous,
            )?;
            self.encoded.insert(key.clone(), masked);
            protected_secret_keys.insert(key.clone());
        }

        let present_keys = self.encoded.keys().cloned().collect::<HashSet<_>>();
        self.protect_previous_secret_hashes(
            &match (previous_attributes, final_desired) {
                (Some(previous), Some(desired)) => {
                    PreviousSecretHashAuthority::MatchingFinalDesiredValue { previous, desired }
                }
                (Some(previous), None) => {
                    PreviousSecretHashAuthority::AllPreviouslyHashedKeys(previous)
                }
                (None, _) => PreviousSecretHashAuthority::None,
            },
            &mut protected_secret_keys,
            comparison,
        )?;
        self.encoded.retain(|key, _| present_keys.contains(key));
        Ok(self)
    }

    fn protect_orphan(
        mut self,
        previous: &PersistedAttributes,
    ) -> Result<Self, SerializationError> {
        self.protect_previous_secret_hashes(
            &PreviousSecretHashAuthority::AllPreviouslyHashedKeys(previous),
            &mut HashSet::new(),
            None,
        )?;
        Ok(self)
    }

    fn finish(mut self) -> Result<(PersistedAttributes, Vec<String>), PersistedAttributesError> {
        self.retained_write_only
            .retain(|key| self.encoded.contains_key(key));
        let mut write_only_attributes = self.retained_write_only.into_iter().collect::<Vec<_>>();
        write_only_attributes.sort();
        let attributes = PersistedAttributes::from_persisted_values(self.encoded)?;
        Ok((attributes, write_only_attributes))
    }
}

/// A provider or desired value could not be encoded into persisted state.
#[derive(Debug, thiserror::Error)]
pub enum ResourceStateEncodingError {
    #[error(transparent)]
    DuplicateCreateResource(#[from] DuplicateCreateResource),
    #[error("create record '{id}' is absent from desired resources")]
    MissingCreateResource { id: Box<ResourceId> },
    #[error("could not project the complete state row")] // error-chain: caller-renders-sources
    StateRowProjection(#[from] serde_json::Error),
    #[error("could not decode state row projection")] // error-chain: caller-renders-sources
    StateDocumentProjection(#[source] Box<BackendError>),
    #[error(transparent)]
    Serialization(#[from] SerializationError),
    #[error(transparent)]
    PersistedAttributes(#[from] PersistedAttributesError),
    #[error(transparent)]
    UnavailableSecret(#[from] UnavailableSecretError),
    #[error("sent attributes are outside the desired resource: {attributes:?}")]
    InvalidSentAttributes { attributes: Vec<String> },
}

/// A complete state row could not supply its prefix reconciliation inputs.
#[derive(Debug, thiserror::Error)]
#[error("could not reconcile prefixes for resource {resource_id}")] // error-chain: caller-renders-sources
pub struct PrefixReconciliationError {
    pub resource_id: Box<ResourceId>,
    pub source: ResourceStateEncodingError,
}

/// Provenance for all desired-backed metadata while rebuilding a provider row.
///
/// Coupling write-only and authoring provenance makes invalid combinations
/// unrepresentable: an accepted request always establishes the desired
/// authoring record, while a carried refresh rebuilds current desired keys
/// against fresh stored values and retains live pending removals at any
/// authored depth from the prior record. Ambiguous list-element removals are
/// retained as whole-value comparisons rather than assigned to guessed
/// elements.
#[derive(Debug, Clone, Copy)]
pub enum RowBasis<'a> {
    /// A provider accepted this create or update request. Metadata carries the
    /// plan's move projection for any recorded value edges still in use.
    Applied(&'a AcceptedRequest, &'a CarriedMetadata),
    /// Import established the desired authoring record without sending values.
    Imported,
    /// No desired write completed; rebuild desired metadata while retaining
    /// live pending removals at any authored depth from known prior metadata.
    /// Ambiguous list-element removals remain whole-value comparisons.
    Carried(&'a CarriedMetadata),
    /// Fresh provider values can prove additions, but cannot retire old edges.
    Refreshed,
}

/// Producer generations from the state before a row write. Every desired row
/// writer must supply these, including writers that cannot retire old edges.
#[derive(Clone, Copy)]
pub struct DependencyTargetRows<'a> {
    state: &'a StateFile,
    schemas: &'a SchemaRegistry,
}

#[derive(Clone, Copy)]
struct RowRead<'a> {
    attributes: &'a BTreeMap<String, SnapshotValue>,
    observed: bool,
}

enum MetadataBasis<'a> {
    /// The desired values were sent to create a new object.
    FreshCreate,
    /// A previously recorded create may still hold its original input values.
    ResumedCreate(&'a CarriedMetadata),
    /// The update completed; ignored values were not part of that update.
    Updated(&'a CarriedMetadata),
    Imported,
    Carried(&'a CarriedMetadata),
    Refreshed(Option<&'a FinalDesiredAttributes>),
}

struct RowMetadata {
    directives: PersistedDirectives,
    dependency_bindings: StateDestroyDependencies,
    prefixes: BTreeMap<String, String>,
}

fn resolve_row_metadata<S>(
    basis: MetadataBasis<'_>,
    existing: Option<&ResourceState>,
    resource: &ResolvedResource<S>,
    read: RowRead<'_>,
    written: &ResourceState,
    schema: Option<&ResourceSchema>,
    targets: DependencyTargetRows<'_>,
) -> RowMetadata {
    let stored_attributes = read.attributes;
    // force_delete, create_before_destroy and prevent_destroy steer Carina's
    // own deletion, are not sent to a provider, and follow configuration at once.
    let mut directives = PersistedDirectives::desired_for(resource);
    let desired_dependencies = resource.state_value_destroy_dependencies();
    let Some(existing) = existing else {
        return RowMetadata {
            directives,
            dependency_bindings: desired_dependencies.clone(),
            prefixes: resource.prefixes.clone(),
        };
    };
    let retained_dependencies = |evidence: &CarriedMetadata, all_leaves: bool| {
        let values = written
            .persisted_attributes()
            .map(PersistedAttributes::to_values)
            .unwrap_or_default();
        let incomplete = !read.observed
            || !matches!(
                written.current,
                CurrentInstance::Applied { .. } | CurrentInstance::MissingIdentifier { .. }
            )
            || written.partial_read().is_some_and(|marker| {
                all_leaves
                    || resource
                        .ignore_changes()
                        .iter()
                        .any(|ignored| marker.missing_attributes().contains(ignored.attribute()))
            });
        let mut recorded = existing.dependency_bindings.clone();
        recorded.retain(|id| {
            let mapped = evidence
                .mapped_address(id.clone())
                .unwrap_or_else(|_| id.clone());
            if desired_dependencies.contains(&mapped) || incomplete {
                return true;
            }
            // Look up the recorded address, before projecting moves. A target's
            // replacement may have changed both its identifier and its values.
            let Some(target) = targets.state.find_resource_for_id(id.as_inner()) else {
                return true;
            };
            let target_schema = targets
                .schemas
                .get(
                    &target.provider,
                    &target.resource_type,
                    SchemaKind::Resource,
                )
                .map(|schema| schema.schema());
            let current_values = target
                .persisted_attributes()
                .map(PersistedAttributes::to_values)
                .unwrap_or_default();
            let generations = std::iter::once((
                target.identifier().map_or("", AppliedIdentifier::as_str),
                current_values,
                Some(target.nested_write_only()),
            ))
            .chain(target.deposed.iter().map(|generation| {
                (
                    generation.identifier.as_str(),
                    generation.persisted_attributes().to_values(),
                    None,
                )
            }));
            let mut readable = false;
            for (identifier, attributes, nested) in generations {
                let producer = IdentifyingStrings::from_attributes(
                    identifier,
                    &attributes,
                    nested,
                    target_schema,
                );
                readable |= !producer.is_empty();
                let holds = if all_leaves {
                    values
                        .values()
                        .any(|value| producer.is_held_in(value, &LeafPath::from_segments([])))
                } else {
                    resource.ignore_changes().iter().any(|ignored| {
                        values
                            .get(ignored.attribute())
                            .is_some_and(|value| producer.is_held_in(value, ignored.leaf()))
                    })
                };
                let holds_nested = written
                    .nested_write_only()
                    .iter()
                    .any(|(attribute, leaves)| {
                        leaves.iter().any(|(path, accepted)| {
                            let Some(accepted) = accepted.decode() else {
                                return false;
                            };
                            if all_leaves {
                                return producer
                                    .is_held_in(&accepted, &LeafPath::from_segments([]));
                            }
                            resource.ignore_changes().iter().any(|ignored| {
                                if attribute != ignored.attribute() {
                                    return false;
                                }
                                if path.segments().starts_with(ignored.leaf().segments()) {
                                    producer.is_held_in(&accepted, &LeafPath::from_segments([]))
                                } else {
                                    ignored
                                        .leaf()
                                        .segments()
                                        .strip_prefix(path.segments())
                                        .is_some_and(|relative| {
                                            producer.is_held_in(
                                                &accepted,
                                                &LeafPath::from_segments(relative.iter().cloned()),
                                            )
                                        })
                                }
                            })
                        })
                    });
                if holds || holds_nested {
                    return true;
                }
            }
            !readable
        });
        let mut dependencies = recorded
            .clone()
            .try_map_addresses(|id| evidence.mapped_address(id))
            .unwrap_or(recorded);
        dependencies.extend_projected(desired_dependencies);
        dependencies
    };
    match basis {
        MetadataBasis::FreshCreate | MetadataBasis::Imported => RowMetadata {
            directives,
            dependency_bindings: desired_dependencies.clone(),
            prefixes: resource.prefixes.clone(),
        },
        MetadataBasis::ResumedCreate(evidence) => RowMetadata {
            directives,
            dependency_bindings: retained_dependencies(evidence, true),
            prefixes: resource.prefixes.clone(),
        },
        MetadataBasis::Updated(evidence) => RowMetadata {
            directives,
            dependency_bindings: if resource.ignore_changes().is_empty() {
                desired_dependencies.clone()
            } else {
                retained_dependencies(evidence, false)
            },
            prefixes: resource.prefixes.clone(),
        },
        MetadataBasis::Carried(evidence) => {
            directives.depends_on = evidence
                .explicit_dependencies(&existing.directives.depends_on, &directives.depends_on);
            RowMetadata {
                directives,
                dependency_bindings: if evidence.is_unchanged()
                    && !resource.ignore_changes().is_empty()
                {
                    retained_dependencies(evidence, false)
                } else {
                    evidence.value_dependencies(&existing.dependency_bindings, desired_dependencies)
                },
                prefixes: evidence.prefixes(
                    &resource.prefixes,
                    &evidenced_prefixes(existing, &resource.prefixes, stored_attributes),
                ),
            }
        }
        MetadataBasis::Refreshed(final_desired) => {
            let mut dependency_bindings = existing.dependency_bindings.clone();
            dependency_bindings.backfill_kinds(desired_dependencies);
            let proven = final_desired.is_some_and(|final_desired| {
                resource.attributes.iter().all(|(key, value)| {
                    let mut references = carina_core::resource::contains_resource_ref(value);
                    value.visit_binding_refs(&mut |_| references = true);
                    if !references {
                        return true;
                    }
                    stored_attributes
                        .get(key)
                        .and_then(|value| value.to_value_at(key).ok())
                        .is_some_and(|provider| {
                            carina_core::differ::public_final_desired_matches_provider(
                                &provider,
                                final_desired,
                                key,
                                schema,
                            )
                        })
                })
            });
            if proven {
                dependency_bindings.extend_projected(desired_dependencies);
            }
            directives.depends_on = existing.directives.depends_on.clone();
            RowMetadata {
                directives,
                dependency_bindings,
                prefixes: evidenced_prefixes(existing, &resource.prefixes, stored_attributes),
            }
        }
    }
}

/// Keep recorded prefixes when equal to desired or without changed plain-string
/// evidence. Change means a different prior plain string, or an absent attribute
/// without a recorded prefix. Changed values prove a matching desired prefix;
/// otherwise retain only a recorded prefix they still match.
fn evidenced_prefixes(
    existing: &ResourceState,
    desired: &BTreeMap<String, String>,
    stored_attributes: &BTreeMap<String, SnapshotValue>,
) -> BTreeMap<String, String> {
    let previous_attributes = existing.persisted_attributes();
    let previous = previous_attributes
        .map(PersistedAttributes::plain_string_values)
        .unwrap_or_default();
    let mut prefixes = existing.prefixes.clone();
    for attribute in existing
        .prefixes
        .keys()
        .chain(desired.keys())
        .collect::<BTreeSet<_>>()
    {
        let recorded = existing.prefixes.get(attribute);
        let desired = desired.get(attribute);
        if recorded == desired {
            continue;
        }
        let Some(Value::Concrete(ConcreteValue::String(value))) = stored_attributes
            .get(attribute)
            .and_then(|value| value.to_value_at(attribute).ok())
        else {
            continue;
        };
        let value = value.into_plaintext();
        let changed = previous.get(attribute).is_some_and(|old| old != &value)
            || (recorded.is_none()
                && !previous_attributes
                    .is_some_and(|attributes| attributes.contains_key(attribute)));
        if !changed {
            continue;
        }
        if let Some(prefix) = desired.filter(|prefix| value.starts_with(prefix.as_str())) {
            prefixes.insert(attribute.clone(), prefix.clone());
        } else if !recorded.is_some_and(|prefix| value.starts_with(prefix)) {
            prefixes.remove(attribute);
        }
    }
    prefixes
}

/// Provenance of a row rebuilt from provider material. An observation never
/// carries an accepted request; only the provider branch has a RowBasis.
pub enum ResourceStateWrite<'a> {
    Provider {
        state: &'a SnapshotState,
        basis: RowBasis<'a>,
    },
    Observation(&'a HostIdentifiedCreate, &'a CarriedMetadata),
}

/// Published values retained until source-key selection and admission.
///
/// Construction validates the persisted namespace and structure. Only admission
/// decodes installed keys, so corrupt stale values cannot block downstreams.
/// Managed resource rows are not decoded or checked against the state version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedExports {
    values: HashMap<String, PersistedExportValue>,
}

#[derive(Deserialize)]
struct PublishedExportsEnvelope {
    exports_version: Option<u32>,
    #[serde(default)]
    exports: HashMap<String, serde_json::Value>,
}

impl PublishedExports {
    /// Current persisted exports encoding version.
    ///
    /// Bump this only when [`PersistedExportValue`]'s encoding changes.
    pub const CURRENT_VERSION: u32 = carina_core::state_document::CURRENT_EXPORTS_VERSION;

    /// Read exports without decoding resource rows or checking their state version.
    pub fn from_state_bytes(bytes: &[u8]) -> Result<Self, BackendError> {
        let envelope: PublishedExportsEnvelope =
            serde_json::from_slice(bytes).map_err(|error| {
                BackendError::InvalidState(format!(
                    "Failed to parse published exports envelope: {error}"
                ))
            })?;
        validate_exports_version(envelope.exports_version).map_err(map_state_file_decode_error)?;
        decode_persisted_exports(envelope.exports)
            .map(|values| Self { values })
            .map_err(map_state_file_decode_error)
    }

    pub fn values(&self) -> &HashMap<String, PersistedExportValue> {
        &self.values
    }
}

/// The main state file structure that persists to the backend
#[derive(Debug, Clone)]
pub struct StateFile {
    /// Monotonically increasing number for each state modification
    pub serial: u64,
    /// Unique identifier for this state lineage (prevents accidental overwrites)
    pub lineage: String,
    /// Version of Carina that last modified this state
    pub carina_version: String,
    /// All managed resources and their current state
    resources: Vec<ResourceState>,
    /// Published exports for remote_state consumers
    pub exports: HashMap<String, PersistedExportValue>,
    /// Loaded field order; typed values and lifecycle state remain authoritative.
    wire_order: Option<std::sync::Arc<carina_core::json_field_order::JsonFieldOrder>>,
    /// Immutable evidence produced by the original decode, before mutations
    /// of this working state. New, unwritten files have no backend evidence.
    loaded_observation: Option<ObservationStateAuthority>,
    loaded_rows: Option<LoadedStateRows>,
}

/// An immutable state document whose serial was advanced for a write.
/// Only [`StateFile::prepare_write`] and [`StateFile::prepare_write_after`]
/// can construct it. The document stays borrowed until the write completes.
///
/// ```compile_fail,E0451
/// use carina_state::{PreparedStateWrite, StateFile};
/// fn forge(state: &StateFile) -> PreparedStateWrite<'_> {
///     PreparedStateWrite { state }
/// }
/// ```
#[must_use]
pub struct PreparedStateWrite<'a> {
    state: &'a StateFile,
}

impl AsRef<StateFile> for PreparedStateWrite<'_> {
    fn as_ref(&self) -> &StateFile {
        self.state
    }
}

impl carina_core::executor::CreateRecordRows for PreparedStateWrite<'_> {
    fn create_record_rows(&self) -> impl Iterator<Item = (ResourceId, &CurrentInstance)> {
        carina_core::executor::CreateRecordRows::create_record_rows(self.state)
    }
}

impl carina_core::executor::CreateRecordRows for StateFile {
    fn create_record_rows(&self) -> impl Iterator<Item = (ResourceId, &CurrentInstance)> {
        self.resources()
            .iter()
            .map(|row| (row.id().into_inner(), row.current()))
    }
}

/// A present row has no matching complete-document evidence for its full ID.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cannot resolve a resource move for {id}: row was not read from a state document")]
pub struct StateRowNotLoaded {
    id: Box<ResolvedResourceId>,
}

impl StateRowNotLoaded {
    pub fn id(&self) -> &ResolvedResourceId {
        &self.id
    }
}

impl carina_core::value::BindingState for StateFile {
    fn observation_attributes(&self, id: &ResourceId) -> Option<&PersistedAttributes> {
        self.find_resource_for_id(id)
            .and_then(ResourceState::persisted_attributes)
    }
}

#[derive(Serialize)]
struct WritableStateFile<'a> {
    version: u32,
    exports_version: u32,
    serial: u64,
    lineage: &'a str,
    carina_version: &'a str,
    resources: &'a [ResourceState],
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    exports: &'a HashMap<String, PersistedExportValue>,
}

impl Serialize for StateFile {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let wire = WritableStateFile {
            version: Self::CURRENT_VERSION,
            exports_version: PublishedExports::CURRENT_VERSION,
            serial: self.serial,
            lineage: &self.lineage,
            carina_version: &self.carina_version,
            resources: &self.resources,
            exports: &self.exports,
        };
        match &self.wire_order {
            Some(order) => order.serialize(&wire, serializer),
            None => wire.serialize(serializer),
        }
    }
}

/// Classification used by import planning without weakening the general
/// "occupied state rows make import a no-op" rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportTargetDisposition {
    Vacant,
    ReplaceCreateOutcomeUnknown,
    Occupied,
}

/// Why an address could not produce the proof required by `state forget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotOutcomeUnknownKind {
    Missing,
    DifferentLifecycle,
}

/// Typed rejection from [`StateFile::find_outcome_unknown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotOutcomeUnknown {
    Missing { address: StateBlockAddress },
    DifferentLifecycle { address: StateBlockAddress },
}

impl NotOutcomeUnknown {
    pub fn kind(&self) -> NotOutcomeUnknownKind {
        match self {
            Self::Missing { .. } => NotOutcomeUnknownKind::Missing,
            Self::DifferentLifecycle { .. } => NotOutcomeUnknownKind::DifferentLifecycle,
        }
    }

    fn reason(&self) -> &'static str {
        match self {
            Self::Missing { .. } => "no state row exists at this address",
            Self::DifferentLifecycle { .. } => {
                "no state row at this address is a create whose outcome is unknown"
            }
        }
    }

    fn fmt_with_project_dir(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        project_dir: &std::path::Path,
    ) -> std::fmt::Result {
        let address = match self {
            Self::Missing { address } | Self::DifferentLifecycle { address } => address,
        };
        let reason = self.reason();
        let resource_type = address.display_type().to_string();
        let forget_command = carina_core::hint::ProjectCommand::new("state forget", project_dir)
            .with_argument(&resource_type)
            .with_argument(address.name_str());
        let identity = carina_core::parser::display_string_literal(address.name_str());
        write!(
            f,
            "{reason}; `{forget_command}` only accepts create-outcome-unknown rows; use `removed {{ from = {} {identity} }}` for ordinary state removal",
            address.display_type(),
        )
    }

    /// Render this rejection with the exact project-scoped command that was
    /// rejected.
    pub fn display_with_project_dir<'a>(
        &'a self,
        project_dir: &'a std::path::Path,
    ) -> impl std::fmt::Display + 'a {
        NotOutcomeUnknownDisplay {
            error: self,
            project_dir,
        }
    }
}

struct NotOutcomeUnknownDisplay<'a> {
    error: &'a NotOutcomeUnknown,
    project_dir: &'a std::path::Path,
}

impl std::fmt::Display for NotOutcomeUnknownDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt_with_project_dir(f, self.project_dir)
    }
}

impl std::fmt::Display for NotOutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for NotOutcomeUnknown {}

/// Exclusive proof that one row currently has an outcome-unknown create.
///
/// The mutable borrow prevents the state file from changing between lookup
/// and consumption, and the fields are private so callers cannot forge it.
#[derive(Debug)]
pub struct OutcomeUnknownRow<'a> {
    state: &'a mut StateFile,
    index: usize,
}

impl OutcomeUnknownRow<'_> {
    /// Borrow the exact protected row selected by the typed lookup.
    pub fn resource(&self) -> &ResourceState {
        &self.state.resources[self.index]
    }
}

/// Cached or refreshed orphan values ready for planner conversion.
///
/// Converting to planner input preserves malformed rows as existing states
/// without identifiers, so the differ emits
/// [`carina_core::plan::PlanErrorKind::MissingProviderIdentifier`].
#[derive(Debug, Clone, Default)]
pub struct LoadedOrphans {
    by_id: carina_core::differ::Orphans,
}

impl LoadedOrphans {
    pub fn insert(&mut self, key: ResolvedResourceId, orphan: Orphan) {
        self.by_id.insert(key, orphan);
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&ResourceId, &Orphan)> {
        self.by_id.iter()
    }

    /// Cross the final planning boundary after refresh classification has been
    /// consumed. Missing-identifier rows remain present and invalid in the
    /// returned provider state; they are not converted to `not_found`.
    pub fn into_plan_orphans(self) -> carina_core::differ::Orphans {
        self.by_id
    }
}

impl IntoIterator for LoadedOrphans {
    type Item = (ResourceId, Orphan);
    type IntoIter = <carina_core::differ::Orphans as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.by_id.into_iter()
    }
}

impl FromIterator<(ResolvedResourceId, Orphan)> for LoadedOrphans {
    fn from_iter<T: IntoIterator<Item = (ResolvedResourceId, Orphan)>>(iter: T) -> Self {
        Self {
            by_id: iter.into_iter().collect(),
        }
    }
}

fn map_state_file_decode_error(error: StateFileDecodeError) -> BackendError {
    match error {
        StateFileDecodeError::ExportsVersionTooNew { found, supported } => {
            BackendError::ExportsVersionTooNew { found, supported }
        }
        StateFileDecodeError::StateVersionTooOld { found, supported } => {
            BackendError::StateVersionTooOld { found, supported }
        }
        StateFileDecodeError::StateVersionTooNew { found, supported } => {
            BackendError::StateVersionTooNew { found, supported }
        }
        StateFileDecodeError::InvalidResourceIdentity {
            resource_index,
            provider,
            resource_type,
            identifier,
            source,
        } => InvalidResourceIdentityError::new(
            resource_index,
            provider,
            resource_type,
            identifier,
            source,
        )
        .into(),
        StateFileDecodeError::Json { json_path, source } => BackendError::InvalidStateJson(
            InvalidStateJsonError::new("Failed to parse state file".to_string(), json_path, source),
        ),
        StateFileDecodeError::Validation(message) => {
            BackendError::InvalidState(format!("Failed to parse state file: {message}"))
        }
    }
}

impl StateFile {
    /// Crate-private validated parse seam. `StateFile` intentionally has no
    /// public `Deserialize` impl: every external parse must go through the
    /// version gate ([`load_state`] or [`load_state_bytes`]), so
    /// consumers can read only current-version state files
    /// (carina#3731). Parsing here still validates duplicate identities on
    /// every parse (carina#2858).
    pub(crate) fn from_json_str(content: &str) -> Result<Self, StateFileDecodeError> {
        let (document, authority) =
            carina_core::value::ObservationState::read_state_file(content.as_bytes())?
                .into_document_and_authority();
        let loaded_rows = document.loaded_rows().clone();
        let resources = document
            .resources()
            .iter()
            .cloned()
            .map(ResourceState::from_decoded)
            .collect();
        Ok(Self {
            serial: document.serial,
            lineage: document.lineage,
            carina_version: document.carina_version,
            resources,
            exports: document.exports,
            wire_order: Some(document.wire_order),
            loaded_observation: Some(ObservationStateAuthority {
                state: std::sync::Arc::new(authority),
            }),
            loaded_rows: Some(loaded_rows),
        })
    }

    /// Current state format: tagged current instances, structural persisted values,
    /// independently versioned exports, and resolved managed-row dependencies.
    pub const CURRENT_VERSION: u32 = carina_core::state_document::CURRENT_STATE_VERSION;

    /// Create a new empty state file
    pub fn new() -> Self {
        Self {
            serial: 0,
            lineage: uuid::Uuid::new_v4().to_string(),
            carina_version: env!("CARGO_PKG_VERSION").to_string(),
            resources: Vec::new(),
            exports: HashMap::new(),
            wire_order: None,
            loaded_observation: None,
            loaded_rows: None,
        }
    }

    /// Create a new state file with a specific lineage (for initialization)
    pub fn with_lineage(lineage: String) -> Self {
        Self {
            serial: 0,
            lineage,
            wire_order: None,
            loaded_observation: None,
            loaded_rows: None,
            carina_version: env!("CARGO_PKG_VERSION").to_string(),
            resources: Vec::new(),
            exports: HashMap::new(),
        }
    }

    /// Increment serial and update carina version for a new state write
    pub fn increment_serial(&mut self) {
        self.serial += 1;
        self.carina_version = env!("CARGO_PKG_VERSION").to_string();
    }

    /// Advance the serial and borrow the resulting document for one write.
    pub fn prepare_write(&mut self) -> PreparedStateWrite<'_> {
        self.increment_serial();
        PreparedStateWrite { state: self }
    }

    /// Advance past a saver's reserved previous serial without moving this
    /// document's serial backwards.
    pub fn prepare_write_after(&mut self, previous_serial: u64) -> PreparedStateWrite<'_> {
        self.serial = self.serial.max(previous_serial);
        self.prepare_write()
    }

    pub(crate) fn validate_unique_identities(&self) -> Result<(), String> {
        validate_resource_identities(self.resources.iter().map(|row| {
            (
                row.identity_fields(),
                row.deposed.iter().map(DeposedInstance::identity_fields),
            )
        }))
    }

    /// Copy typed stored rows into core's immutable planning source.
    /// All fields have already crossed state decoding; projection is infallible.
    pub fn planning_rows(&self) -> carina_core::planning_state::PlanningStateRows {
        use carina_core::planning_state::{
            PlanningCurrentKind, PlanningDeposedRow, PlanningStateRow,
        };
        self.resources
            .iter()
            .map(|row| {
                PlanningStateRow::from_persisted(
                    ResolvedResourceId::with_provider_identity(
                        row.provider.clone(),
                        row.resource_type.clone(),
                        row.identity.clone(),
                        row.directives.provider_instance.clone(),
                    ),
                    row.identifier().cloned(),
                    match row.current() {
                        CurrentInstance::None => PlanningCurrentKind::None,
                        CurrentInstance::Applied { .. } => PlanningCurrentKind::Applied,
                        CurrentInstance::MissingIdentifier { .. } => {
                            PlanningCurrentKind::MissingIdentifier
                        }
                        CurrentInstance::CreateInFlight { .. } => {
                            PlanningCurrentKind::CreateInFlight
                        }
                        CurrentInstance::CreateOutcomeUnknown { .. } => {
                            PlanningCurrentKind::CreateOutcomeUnknown
                        }
                    },
                    row.binding.clone(),
                    row.directives.clone(),
                    row.dependency_bindings.clone(),
                    row.deposed
                        .iter()
                        .map(|old| {
                            PlanningDeposedRow::from_persisted(
                                old.key.clone(),
                                old.identifier.clone(),
                                old.provider_instance.clone(),
                                old.dependency_bindings.clone(),
                                old.persisted_attributes().to_values(),
                            )
                        })
                        .collect(),
                )
            })
            .collect()
    }

    /// Project authenticated observations without changing stored rows or serial.
    /// An exact row-key match, including provider instance, supplies the refreshed
    /// identifier. Otherwise the persisted identifier and instance remain in force.
    /// Historical-generation diagnostics always use the persisted identifier.
    /// The CLI authenticates the observation map.
    pub fn planning_rows_after_refresh(
        &self,
        current: &HashMap<ResourceId, Current>,
    ) -> carina_core::planning_state::PlanningStateRows {
        self.planning_rows().with_current_observations(current)
    }

    /// Remove records admitted by the configuration-plus-state transition.
    /// Reapply after reconstruction as metadata copies may originate in older rows.
    pub fn apply_name_override_cleanup(
        &mut self,
        cleanup: &carina_core::name_override::NameOverrideCleanup,
    ) {
        for row in &mut self.resources {
            let id = Self::id_for_resource_state(row);
            cleanup.remove_from(&id, &mut row.name_overrides);
        }
    }

    /// Borrow all managed resource rows.
    ///
    /// Mutation is intentionally routed through the identity-preserving state
    /// APIs rather than exposing the backing vector.
    pub fn resources(&self) -> &[ResourceState] {
        &self.resources
    }

    pub fn dependency_target_rows<'a>(
        &'a self,
        schemas: &'a SchemaRegistry,
    ) -> DependencyTargetRows<'a> {
        DependencyTargetRows {
            state: self,
            schemas,
        }
    }

    /// Map carried rows and every historical generation through completed moves.
    /// Already rewritten current metadata has crossed the projection seam.
    pub fn map_unwritten_value_dependencies(
        &mut self,
        rewritten: &BTreeSet<ResolvedResourceId>,
        moves: &BTreeMap<ResolvedResourceId, ResolvedResourceId>,
    ) {
        let project = |edges: &StateDestroyDependencies| {
            edges
                .clone()
                .try_map_addresses(|id| {
                    Ok::<_, carina_core::resource::NotAManagedRow>(
                        moves.get(&id).cloned().unwrap_or(id),
                    )
                })
                .unwrap_or_else(|_| edges.clone())
        };
        for row in &mut self.resources {
            if !rewritten.contains(&row.id()) {
                row.dependency_bindings = project(&row.dependency_bindings);
            }
            for generation in &mut row.deposed {
                generation.dependency_bindings = project(&generation.dependency_bindings);
            }
        }
    }

    fn dependency_addresses(&self) -> BTreeSet<ResolvedResourceId> {
        let mut addresses = BTreeSet::new();
        for row in &self.resources {
            addresses.insert(row.id());
            for generation in &row.deposed {
                addresses.insert(ResolvedResourceId::with_provider_identity(
                    row.provider.clone(),
                    row.resource_type.clone(),
                    row.identity.clone(),
                    generation.provider_instance.clone(),
                ));
            }
        }
        addresses
    }

    /// Retire value edges only after all row removals and recovery are settled.
    /// A deposed-only address is still present. Desired edges are kept even if
    /// their target has not been written yet (for example, after a failed create).
    /// Pre-existing dangling edges have no removal evidence and are preserved.
    pub fn prune_absent_value_dependencies(
        &mut self,
        prior: &StateFile,
        desired: &BTreeMap<ResolvedResourceId, StateDestroyDependencies>,
    ) {
        let present = self.dependency_addresses();
        let retired: BTreeSet<_> = prior
            .dependency_addresses()
            .difference(&present)
            .cloned()
            .collect();
        for row in &mut self.resources {
            let desired = desired.get(&row.id());
            let keep = |id: &ResolvedResourceId| {
                !retired.contains(id) || desired.is_some_and(|edges| edges.contains(id))
            };
            row.dependency_bindings.retain(keep);
            for generation in &mut row.deposed {
                generation.dependency_bindings.retain(keep);
            }
        }
    }

    /// Insert already-encoded export JSON in cross-crate tests while still
    /// enforcing the current persisted-value invariant.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn insert_export_json_for_test(
        &mut self,
        name: impl Into<String>,
        value: serde_json::Value,
    ) {
        self.exports.insert(
            name.into(),
            serde_json::from_value(value).expect("test export uses valid persisted JSON"),
        );
    }

    #[cfg(test)]
    pub(crate) fn from_unchecked_resources_for_test(resources: Vec<ResourceState>) -> Self {
        let mut state = Self::new();
        state.resources = resources;
        state
    }

    /// Find a resource by provider, type, and identity
    pub fn find_resource(
        &self,
        provider: &str,
        resource_type: &str,
        identity: &str,
    ) -> Option<&ResourceState> {
        self.resources.iter().find(|r| {
            r.provider == provider
                && r.resource_type == resource_type
                && r.identity.as_str() == identity
        })
    }

    /// Replace only the persisted directives on the exactly routed row
    /// identified by `id`. No other row field is reconstructed or rewritten.
    pub fn update_resource_directives(
        &mut self,
        id: &ResolvedResourceId,
        directives: PersistedDirectives,
    ) -> bool {
        let Some(row) = self.resources.iter_mut().find(|row| {
            row.provider == id.provider
                && row.resource_type == id.resource_type
                && row.identity.as_str() == id.identity_str()
                && row.directives.provider_instance == id.provider_instance
        }) else {
            return false;
        };
        row.update_directives(directives);
        true
    }

    /// Find the persisted row identified by a routing-agnostic state-block
    /// address. Matching delegates to the same typed rule used by planning.
    pub fn find_resource_by_state_block_address(
        &self,
        address: &StateBlockAddress,
    ) -> Option<&ResourceState> {
        self.resources.iter().find(|row| {
            let resource_id = Self::id_for_resource_state(row);
            address.matches_resource_id(&resource_id)
        })
    }

    /// Classify an import target using its complete provider route.
    pub fn import_target_disposition_for_id(&self, id: &ResourceId) -> ImportTargetDisposition {
        let Some(row) = self.find_resource_for_id(id) else {
            return ImportTargetDisposition::Vacant;
        };
        match row.current() {
            CurrentInstance::CreateOutcomeUnknown { .. } => {
                ImportTargetDisposition::ReplaceCreateOutcomeUnknown
            }
            CurrentInstance::None
            | CurrentInstance::Applied { .. }
            | CurrentInstance::CreateInFlight { .. }
            | CurrentInstance::MissingIdentifier { .. } => ImportTargetDisposition::Occupied,
        }
    }

    /// Borrow the state file through a proof that `address` currently names
    /// an outcome-unknown create. No other lifecycle can mint this handle.
    ///
    /// State loading and mutation enforce one row per
    /// `(provider, resource_type, identity)` tuple. Provider routing is row
    /// metadata rather than another persisted identity axis, so this
    /// routing-agnostic address can match at most one row.
    pub fn find_outcome_unknown(
        &mut self,
        address: &StateBlockAddress,
    ) -> Result<OutcomeUnknownRow<'_>, NotOutcomeUnknown> {
        let Some(index) = self.resources.iter().position(|row| {
            let resource_id = Self::id_for_resource_state(row);
            address.matches_resource_id(&resource_id)
        }) else {
            return Err(NotOutcomeUnknown::Missing {
                address: address.clone(),
            });
        };
        if matches!(
            self.resources[index].current(),
            CurrentInstance::CreateOutcomeUnknown { .. }
        ) {
            Ok(OutcomeUnknownRow { state: self, index })
        } else {
            Err(NotOutcomeUnknown::DifferentLifecycle {
                address: address.clone(),
            })
        }
    }

    /// Consume the only typed authorization for forgetting an unknown create.
    /// Deposed generations remain tracked through `remove_resource`.
    pub fn forget(row: OutcomeUnknownRow<'_>) -> ResourceState {
        let OutcomeUnknownRow { state, index } = row;
        state.remove_resource_at(index)
    }

    /// Find the persisted row addressed by a full resource ID, including its
    /// provider-instance routing dimension.
    pub fn find_resource_for_id(&self, id: &ResourceId) -> Option<&ResourceState> {
        let identity = id.identity_str()?;
        self.resources.iter().find(|row| {
            row.provider == id.provider
                && row.resource_type == id.resource_type
                && row.identity.as_str() == identity
                && row.directives.provider_instance == id.provider_instance
        })
    }

    /// Borrow decode evidence only for a currently present row with the same
    /// provider, resource type, identity, and provider instance.
    pub fn loaded_row_id(&self, id: &ResourceId) -> Result<Option<&StateRowId>, StateRowNotLoaded> {
        let Some(row) = self.find_resource_for_id(id) else {
            return Ok(None);
        };
        self.loaded_rows
            .as_ref()
            .and_then(|rows| rows.get(id))
            .map(Some)
            .ok_or_else(|| StateRowNotLoaded {
                id: Box::new(row.id()),
            })
    }

    /// Select complete rows by the desired resources' full provider routes.
    /// Snapshot overlays are indexed by their own full IDs inside the view.
    pub fn prefix_reconciliation<'a>(
        &self,
        resources: impl IntoIterator<Item = &'a carina_core::resource::Resource>,
        current: impl IntoIterator<Item = &'a SnapshotState>,
    ) -> Result<carina_core::identifier::PrefixReconciliation, PrefixReconciliationError> {
        let mut documents = Vec::new();
        for row in resources
            .into_iter()
            .filter(|resource| !resource.prefixes.is_empty())
            .filter_map(|resource| self.find_resource_for_id(&resource.id))
        {
            let project = || -> Result<_, ResourceStateEncodingError> {
                let wire = WritableStateFile {
                    version: Self::CURRENT_VERSION,
                    exports_version: PublishedExports::CURRENT_VERSION,
                    serial: self.serial,
                    lineage: &self.lineage,
                    carina_version: &self.carina_version,
                    resources: std::slice::from_ref(row),
                    exports: &HashMap::new(),
                };
                let bytes = serde_json::to_vec(&wire)?;
                carina_core::value::ObservationState::read_state_file(&bytes)
                    .map(|state| state.into_document())
                    .map_err(map_state_file_decode_error)
                    .map_err(|error| {
                        ResourceStateEncodingError::StateDocumentProjection(Box::new(error))
                    })
            };
            let document = project().map_err(|source| PrefixReconciliationError {
                resource_id: Box::new(row.id().into_inner()),
                source,
            })?;
            documents.push(document);
        }
        Ok(
            carina_core::identifier::PrefixReconciliation::from_state_documents(
                &documents, current,
            ),
        )
    }

    /// Find all resources matching a provider and resource type
    pub fn resources_by_type(&self, provider: &str, resource_type: &str) -> Vec<&ResourceState> {
        self.resources
            .iter()
            .filter(|r| r.provider == provider && r.resource_type == resource_type)
            .collect()
    }

    /// Add or update a resource in the state.
    ///
    /// Existing deposed generations are carried through this single row-write
    /// seam so callers cannot accidentally drop still-live old instances.
    /// Incoming deposed entries win on `(identifier, provider_instance)`, and
    /// any entry matching the current identifier is removed so the live current
    /// instance cannot also be scheduled as deposed.
    pub fn upsert_resource(&mut self, mut resource: ResourceState) -> Result<(), BackendError> {
        validate_deposed_identities(
            resource.identity_fields(),
            resource
                .deposed
                .iter()
                .map(DeposedInstance::identity_fields),
        )
        .map_err(BackendError::InvalidState)?;
        if let Some(pos) = self.resources.iter().position(|existing| {
            existing.provider == resource.provider
                && existing.resource_type == resource.resource_type
                && existing.identity == resource.identity
        }) {
            let existing_deposed = self.resources[pos].deposed.clone();
            merge_deposed_generations(&mut resource, existing_deposed)
                .map_err(BackendError::InvalidState)?;
            remove_current_identifier_from_deposed(&mut resource);
            self.resources[pos] = resource;
        } else {
            remove_current_identifier_from_deposed(&mut resource);
            self.resources.push(resource);
        }
        Ok(())
    }

    pub fn restore_resource_row(&mut self, prior: &Self, id: &ResourceId) {
        let Some(identity) = id.identity_str() else {
            return;
        };
        let previous = prior
            .find_resource(&id.provider, &id.resource_type, identity)
            .cloned();
        let position = self.resources.iter().position(|row| {
            row.provider == id.provider
                && row.resource_type == id.resource_type
                && row.identity.as_str() == identity
        });
        match (position, previous) {
            (Some(position), Some(row)) => self.resources[position] = row,
            (Some(position), None) => {
                self.resources.remove(position);
            }
            (None, Some(row)) => self.resources.push(row),
            (None, None) => {}
        }
    }

    /// Retain a completed update's identifier without changing any other row data.
    /// Non-applied current instances and other provider routes cannot be changed.
    pub fn update_applied_identifier(
        &mut self,
        id: &ResolvedResourceId,
        identifier: AppliedIdentifier,
    ) -> bool {
        let Some(row) = self.resources.iter_mut().find(|row| row.id() == *id) else {
            return false;
        };
        let CurrentInstance::Applied {
            identifier: current,
            ..
        } = &mut row.current
        else {
            return false;
        };
        *current = identifier;
        true
    }

    pub fn record_failed_create<S>(
        &mut self,
        resource: &ResolvedResource<S>,
        record: &UnknownCreateOutcome,
        existing: Option<&ResourceState>,
        targets: DependencyTargetRows<'_>,
        old: impl IntoIterator<Item = DeposedInstance>,
    ) {
        let mut row = ResourceState::from_failed_create_record(record, existing);
        let metadata = resolve_row_metadata(
            MetadataBasis::FreshCreate,
            existing,
            resource,
            RowRead {
                attributes: &BTreeMap::new(),
                observed: false,
            },
            &row,
            None,
            targets,
        );
        row.update_directives(metadata.directives);
        row.binding = resource.binding.clone();
        row.dependency_bindings = metadata.dependency_bindings;
        for mut old in old {
            if let Some(position) = row.deposed.iter().position(|generation| {
                generation.identifier == old.identifier
                    && generation.provider_instance == old.provider_instance
            }) {
                old.key = row.deposed[position].key.clone();
                row.deposed[position] = old;
            } else {
                while row
                    .deposed
                    .iter()
                    .any(|generation| generation.key == old.key)
                {
                    old.key = DeposedKey::new_unique();
                }
                row.deposed.push(old);
            }
        }
        if let Some(position) = self.resources.iter().position(|existing| {
            existing.provider == row.provider
                && existing.resource_type == row.resource_type
                && existing.identity == row.identity
        }) {
            self.resources[position] = row;
        } else {
            self.resources.push(row);
        }
    }

    /// Add or refresh one deposed generation through the row-write seam.
    ///
    /// Existing entries are matched on both their system-assigned key and
    /// `(identifier, provider_instance)`. The final write uses
    /// [`Self::upsert_resource`] so both deposed uniqueness axes and the
    /// invariant that a current identifier cannot also be deposed are applied
    /// uniformly.
    pub fn upsert_deposed_generation(
        &mut self,
        provider: &str,
        resource_type: &str,
        identity: &ResourceIdentity,
        row_provider_instance: Option<String>,
        instance: DeposedInstance,
    ) -> Result<(), BackendError> {
        let mut row = self
            .find_resource(provider, resource_type, identity.as_str())
            .cloned()
            .unwrap_or_else(|| {
                ResourceState::for_id(&ResolvedResourceId::with_provider_identity(
                    provider,
                    resource_type,
                    identity.clone(),
                    row_provider_instance,
                ))
            });

        let key_position = row
            .deposed
            .iter()
            .position(|entry| entry.key == instance.key);
        let identity_position = row.deposed.iter().position(|entry| {
            entry.identifier == instance.identifier
                && entry.provider_instance == instance.provider_instance
        });
        let replace_position = match (key_position, identity_position) {
            (Some(key_pos), Some(identity_pos)) if key_pos != identity_pos => {
                return Err(BackendError::InvalidState(format!(
                    "cannot upsert deposed generation key {:?} with identity \
                     (identifier={:?}, provider_instance={:?}) for resource \
                     (provider={provider:?}, resource_type={resource_type:?}, \
                    identity={:?}): the key and identity match different \
                     existing generations",
                    instance.key,
                    instance.identifier,
                    instance.provider_instance,
                    identity.as_str(),
                )));
            }
            (Some(position), _) | (_, Some(position)) => Some(position),
            (None, None) => None,
        };
        if let Some(position) = replace_position {
            row.deposed[position] = instance;
        } else {
            row.deposed.push(instance);
        }
        self.upsert_resource(row)
    }

    /// Remove one deposed generation after that exact generation's Delete
    /// succeeded. If the row was an exact deposed-only shell and this removes
    /// its last generation, the now-empty shell is dropped. A malformed
    /// current instance without an identifier is retained for typed error
    /// classification.
    pub fn remove_deposed_generation(
        &mut self,
        provider: &str,
        resource_type: &str,
        identity: &str,
        key: &DeposedKey,
    ) -> Option<DeposedInstance> {
        let row_pos = self.resources.iter().position(|r| {
            r.provider == provider
                && r.resource_type == resource_type
                && r.identity.as_str() == identity
        })?;
        let deposed_pos = self.resources[row_pos]
            .deposed
            .iter()
            .position(|entry| &entry.key == key)?;
        let was_deposed_only_shell = self.resources[row_pos].is_deposed_only_shell();
        let removed = self.resources[row_pos].deposed.remove(deposed_pos);
        if was_deposed_only_shell && self.resources[row_pos].deposed.is_empty() {
            self.resources.remove(row_pos);
        }
        Some(removed)
    }

    /// Build a map of resource IDs to the typed directives persisted in state.
    pub fn build_directives(&self) -> HashMap<ResourceId, PersistedDirectives> {
        let mut directives_map = HashMap::new();
        for rs in &self.resources {
            let id = Self::id_for_resource_state(rs);
            directives_map.insert(id, rs.directives.clone());
        }
        directives_map
    }

    fn id_for_resource_state(rs: &ResourceState) -> ResourceId {
        rs.id().into_inner()
    }

    /// Build a map of saved attributes, converting JSON values to DSL values.
    pub fn build_saved_attrs(&self) -> RawSavedAttrs {
        let mut attributes = HashMap::new();
        let mut nested_write_only = HashMap::new();
        for rs in &self.resources {
            let id = Self::id_for_resource_state(rs);
            if let Some(persisted) = rs.persisted_attributes() {
                attributes.insert(id.clone(), persisted.clone());
                nested_write_only.insert(id, rs.nested_write_only().clone());
            }
        }
        RawSavedAttrs::from_persisted(attributes, nested_write_only)
    }

    /// Remove historical rows that correspond to typed `read` declarations.
    ///
    /// Releases before #3181 could persist data-source results in the managed
    /// resource table. Match both the complete typed address supplied by the
    /// parser and the legacy row shape. An identifier-bearing row is managed
    /// state even when a new data source now occupies the same address.
    pub fn remove_legacy_data_source_rows<S, D>(
        &mut self,
        data_sources: &[DataSource<
            S,
            carina_core::resource::NoPlaceholder,
            AbsoluteBindingAddress,
            D,
        >],
    ) -> usize {
        self.remove_legacy_data_source_rows_by_ids(data_sources.iter().map(|source| &source.id))
    }

    /// Remove legacy identifier-less rows using addresses recorded in state or
    /// a saved plan. Historical definition values never become desired input.
    pub fn remove_legacy_data_source_rows_by_ids<'a>(
        &mut self,
        data_source_ids: impl IntoIterator<Item = &'a ResourceId>,
    ) -> usize {
        let data_source_ids: HashSet<_> = data_source_ids.into_iter().collect();
        let original_len = self.resources.len();
        self.resources.retain(|row| {
            matches!(
                row.current(),
                CurrentInstance::Applied { .. }
                    | CurrentInstance::CreateInFlight { .. }
                    | CurrentInstance::CreateOutcomeUnknown { .. }
            ) || !data_source_ids.contains(&Self::id_for_resource_state(row))
        });
        original_len - self.resources.len()
    }

    /// Restore partial-read markers from the state file onto refreshed states.
    pub fn restore_partial_read_markers(&self, states: &mut StateTransformMap) {
        self.restore_partial_read_markers_in(states.iter_mut());
    }

    fn restore_partial_read_markers_in<'a, P: StateValueLeaf + 'a>(
        &self,
        states: impl Iterator<Item = (&'a ResourceId, &'a mut State<P>)>,
    ) {
        for (id, current) in states {
            if !current.exists {
                current.partial_read = None;
                continue;
            }
            let marker = id
                .identity_str()
                .and_then(|identity| self.find_resource(&id.provider, &id.resource_type, identity))
                .and_then(ResourceState::partial_read)
                .cloned();
            if let Some(marker) = marker {
                let (pending, mut missing_attributes) = marker.into_parts();
                missing_attributes.retain(|attr| !current.attributes.contains_key(attr));
                current.partial_read = PartialReadMarker::new(pending, missing_attributes);
            }
        }
    }

    /// Fill provider-omitted write-only values from the persisted current row.
    ///
    /// Every schema write-only key present in the row's persisted attributes
    /// is eligible; legacy metadata is not required. A value returned by the
    /// provider wins: persisted state is the authoritative last-sent fallback,
    /// not a replacement for a newer provider observation.
    /// This is called at the single managed provider-read boundary shared by
    /// planning and saved-plan drift checking.
    pub fn restore_recorded_write_only_attributes_in_state(
        &self,
        current: &mut SnapshotState,
        schemas: &SchemaRegistry,
    ) {
        if !current.exists {
            return;
        }
        let id = &current.id;
        let Some(identity) = id.identity_str() else {
            return;
        };
        let Some(row) = self.find_resource(&id.provider, &id.resource_type, identity) else {
            return;
        };
        let Some(attributes) = row.persisted_attributes() else {
            return;
        };
        let Some(schema) = schemas.get(&id.provider, &id.resource_type, SchemaKind::Resource)
        else {
            return;
        };
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: distinct missing write-only keys preserve existing-value precedence
        for key in recorded_write_only_keys(Some(schema.as_schema()), attributes, &[]) {
            if let std::collections::btree_map::Entry::Vacant(entry) =
                current.attributes.entry(key.clone())
                && let Some(value) = attributes.get(&key)
            {
                entry.insert(value);
            }
        }
    }

    /// Build each resource's comparison view from its authored tree and pending
    /// removals. The shared view gives diffing and display the same whole-list
    /// retry semantics without putting pending paths back in `explicit`.
    pub fn build_explicit(&self) -> HashMap<ResourceId, ExplicitFieldsView> {
        let mut result = HashMap::new();
        for rs in &self.resources {
            if !rs.stored_explicit.is_empty() {
                let id = Self::id_for_resource_state(rs);
                result.insert(id, rs.explicit_view());
            }
        }
        result
    }

    /// Load the current-instance state for a managed resource.
    ///
    /// Missing and empty identifiers in [`CurrentInstance::MissingIdentifier`]
    /// are returned as the typed [`Current::MissingIdentifier`] condition.
    /// [`CurrentInstance::None`] always means that the current instance is
    /// absent; address metadata and deposed generations do not reclassify it.
    /// Data sources never enter `StateFile::resources`; their provider results
    /// are transient and therefore are not a second identifier-less row kind.
    pub fn build_state_for_resource(&self, id: &ResourceId) -> Current {
        let rs = id
            .identity_str()
            .and_then(|identity| self.find_resource(&id.provider, &id.resource_type, identity));
        let Some(rs) = rs else {
            return Current::absent(id.clone());
        };
        match rs.current() {
            CurrentInstance::None => Current::absent(id.clone()),
            CurrentInstance::Applied {
                identifier,
                attributes,
                partial_read,
                ..
            } => Current::from_snapshot(SnapshotState {
                id: id.clone(),
                identifier: Some(identifier.as_str().to_string()),
                attributes: attributes.to_values(),
                exists: true,
                dependency_bindings: rs.dependency_bindings.clone().into(),
                partial_read: partial_read.clone(),
            }),
            CurrentInstance::CreateInFlight { pending } => {
                Current::create_in_flight(pending.clone())
            }
            CurrentInstance::CreateOutcomeUnknown { unknown } => {
                Current::create_outcome_unknown(unknown.clone())
            }
            CurrentInstance::MissingIdentifier {
                attributes,
                write_only_attributes: _write_only_attributes,
                nested_write_only: _nested_write_only,
                partial_read,
            } => Current::from_snapshot(SnapshotState {
                id: id.clone(),
                identifier: None,
                attributes: attributes.to_values(),
                exists: true,
                dependency_bindings: rs.dependency_bindings.clone().into(),
                partial_read: partial_read.clone(),
            }),
        }
    }

    /// Project a row whose private address and create record move together.
    pub(crate) fn orphan_row(&self, row: &ResourceState) -> (ResolvedResourceId, Current) {
        let id = row.id();
        let current = carina_core::state_document::current_from_state_row(
            &id,
            row.current(),
            &row.dependency_bindings,
        );
        (id, current)
    }

    /// Build cached planner orphans with host-owned binding/directive metadata.
    /// Provider refresh inputs are minted by `PreparedRows` before this split.
    pub fn build_orphans(
        &self,
        desired_ids: &std::collections::HashSet<ResourceId>,
    ) -> LoadedOrphans {
        let mut loaded = LoadedOrphans::default();
        for rs in &self.resources {
            let (id, current) = self.orphan_row(rs);
            if desired_ids.contains(id.as_inner()) {
                continue;
            }
            let mut orphan = match current {
                Current::Absent(_state) => continue,
                Current::Present(present) => {
                    Orphan::present(present, rs.binding.clone(), rs.directives.clone())
                }
                Current::CreateInFlight(pending) => {
                    Orphan::create_in_flight(pending, rs.binding.clone(), rs.directives.clone())
                }
                Current::CreateOutcomeUnknown(unknown) => Orphan::create_outcome_unknown(
                    unknown,
                    rs.binding.clone(),
                    rs.directives.clone(),
                ),
                Current::MissingIdentifier(state) => {
                    Orphan::missing_identifier(state, rs.binding.clone(), rs.directives.clone())
                }
            };
            orphan.set_dependency_bindings(rs.dependency_bindings.clone());
            loaded.insert(id, orphan);
        }
        loaded
    }

    /// Rewrite every map-key address in the state to its canonical
    /// shape (#1903). State files written by older Carina builds may
    /// store `binding["key"]`; new emissions use `binding.key` (or
    /// `binding['key']` for non-identifier-safe keys). Running this on
    /// load lets old state resolve against new desired-state addresses
    /// without a `moved` block.
    fn canonicalize_addresses(&mut self) -> Result<(), BackendError> {
        use carina_core::utils::canonicalize_map_key_address;

        fn canonicalize_binding(
            binding: AbsoluteBindingAddress,
        ) -> Result<AbsoluteBindingAddress, BackendError> {
            let canonical = carina_core::utils::canonicalize_map_key_address(binding.as_str());
            serde_json::from_value(serde_json::Value::String(canonical))
                .map_err(|error| BackendError::invalid_canonical_binding(binding, error))
        }

        for r in &mut self.resources {
            let identity =
                ResourceIdentity::try_from(canonicalize_map_key_address(r.identity.as_str()))
                    .map_err(|error| BackendError::InvalidStateIdentity {
                        context: format!(
                            "cannot canonicalize identity {:?} for {}.{}",
                            r.identity.as_str(),
                            r.provider,
                            r.resource_type
                        ),
                        error,
                    })?;
            let mut id = r.id().into_inner();
            id = ResourceId::with_provider_identity(
                id.provider,
                id.resource_type,
                identity,
                id.provider_instance,
            );
            r.current.canonicalize_address();
            r.bind_to_id(&ResolvedResourceId::new(id));
            if let Some(binding) = r.binding.take() {
                r.binding = Some(canonicalize_binding(binding)?);
            }
            r.dependency_bindings = canonicalize_resolved_dependencies(
                std::mem::take(&mut r.dependency_bindings),
                "current resource",
            )?;
            r.directives.depends_on = std::mem::take(&mut r.directives.depends_on)
                .try_map_addresses(|dependency| {
                    canonicalize_resolved_dependency(dependency, "current directives")
                })?;
            for generation in &mut r.deposed {
                generation.dependency_bindings = canonicalize_resolved_dependencies(
                    std::mem::take(&mut generation.dependency_bindings),
                    "deposed generation",
                )?;
            }
        }
        Ok(())
    }

    /// Remove a resource's current instance from the state.
    ///
    /// Rows with deposed generations are retained so those still-live
    /// instances remain recorded until their own Deletes succeed.
    pub fn remove_resource(
        &mut self,
        provider: &str,
        resource_type: &str,
        identity: &str,
    ) -> Option<ResourceState> {
        let pos = self.resources.iter().position(|r| {
            r.provider == provider
                && r.resource_type == resource_type
                && r.identity.as_str() == identity
        })?;
        Some(self.remove_resource_at(pos))
    }

    fn remove_resource_at(&mut self, pos: usize) -> ResourceState {
        if self.resources[pos].deposed.is_empty() {
            self.resources.remove(pos)
        } else {
            let removed = self.resources[pos].clone();
            let deposed = std::mem::take(&mut self.resources[pos].deposed);
            self.resources[pos] = ResourceState::for_id(&removed.id());
            self.resources[pos].deposed = deposed;
            removed
        }
    }

    /// Remove the entire persisted row, including deposed generations.
    ///
    /// This is reserved for address moves after the complete row has already
    /// been written at its destination. Ordinary current-instance cleanup must
    /// use [`Self::remove_resource`] so historical generations stay tracked.
    pub fn remove_resource_row(
        &mut self,
        provider: &str,
        resource_type: &str,
        identity: &str,
    ) -> Option<ResourceState> {
        let pos = self.resources.iter().position(|resource| {
            resource.provider == provider
                && resource.resource_type == resource_type
                && resource.identity.as_str() == identity
        })?;
        Some(self.resources.remove(pos))
    }

    /// Complete one validated address move after all writes and successful
    /// deposed-generation Deletes for the apply have been recorded.
    ///
    /// The destination's current instance and address metadata win. Every
    /// still-live deposed generation remaining at the source is merged into
    /// that destination before the source row is removed. If no destination
    /// row was written (for example, a resumed create ended), a deposed-only
    /// destination shell retains all source metadata and uses the destination's
    /// address and provider route, with no current instance. [`MoveAuthority`]
    /// couples whole-row cleanup to the move edge. The removed source row is returned.
    pub fn complete_resource_move(
        &mut self,
        authority: MoveAuthority<'_>,
    ) -> Result<Option<ResourceState>, BackendError> {
        let from = authority.from();
        let to = authority.to();
        let Some(from_identity) = from.identity() else {
            return Ok(None);
        };
        let Some(to_identity) = to.identity() else {
            return Ok(None);
        };
        let Some(source) = self
            .find_resource(&from.provider, &from.resource_type, from_identity.as_str())
            .cloned()
        else {
            return Ok(None);
        };

        // Build the complete result on a clone so a conflicting historical
        // generation cannot leave the caller with a half-applied move.
        let mut next = self.clone();
        next.remove_resource_row(&from.provider, &from.resource_type, from_identity.as_str());

        if !source.deposed.is_empty() {
            let mut destination = next
                .find_resource(&to.provider, &to.resource_type, to_identity.as_str())
                .cloned()
                .unwrap_or_else(|| {
                    let ResourceState {
                        resource_type: _, // The destination supplies the address.
                        identity: _,      // The destination supplies the address.
                        provider: _,      // The destination supplies the address.
                        current: _,       // A deposed-only shell has no current instance.
                        deposed: _,       // Merged below with destination generations.
                        protected,
                        directives,
                        prefixes,
                        name_overrides,
                        stored_explicit,
                        binding,
                        dependency_bindings,
                    } = &source;
                    let mut directives = directives.clone();
                    directives.provider_instance = to.provider_instance.clone();
                    ResourceState {
                        resource_type: to.resource_type.clone(),
                        identity: to_identity.clone(),
                        provider: to.provider.clone(),
                        current: CurrentInstance::None,
                        deposed: Vec::new(),
                        protected: *protected,
                        directives,
                        prefixes: prefixes.clone(),
                        name_overrides: name_overrides.clone(),
                        stored_explicit: stored_explicit.clone(),
                        binding: binding.clone(),
                        dependency_bindings: dependency_bindings.clone(),
                    }
                });
            merge_deposed_generations(&mut destination, source.deposed.clone())
                .map_err(BackendError::InvalidState)?;
            remove_current_identifier_from_deposed(&mut destination);
            next.upsert_resource(destination)?;
        }

        *self = next;
        Ok(Some(source))
    }

    /// Apply a keyed partial-update release to one persisted row.
    ///
    /// The effect capability can only be minted from
    /// `Effect::ReleaseListKeys`, and `key_field` can only be obtained from a
    /// validated schema declaration. This API mutates authoring metadata only;
    /// it never changes the provider-observed attribute value.
    pub fn release_list_keys(
        &mut self,
        release: ReleaseListKeysEffect<'_>,
        key_field: &FieldName,
    ) -> Result<(), BackendError> {
        let id = release.id();
        let Some(position) = self.resources.iter().position(|row| {
            row.provider == id.provider
                && row.resource_type == id.resource_type
                && row.identity.as_str() == id.identity_str()
                && row.directives.provider_instance == id.provider_instance
        }) else {
            return Err(BackendError::InvalidState(format!(
                "cannot release keyed list entries for {id}: resource row is missing"
            )));
        };

        let attribute = release.attribute();
        let row = &self.resources[position];
        let view = row.explicit_view();
        let Some(has_attribute) = view.has_root_child(attribute) else {
            return Err(BackendError::InvalidState(format!(
                "cannot release keyed list entries for {id}.{attribute}: root authoring record is not a struct"
            )));
        };
        // Desired-backed writeback may already have released the whole
        // attribute. The provider's retained values do not restore authoring.
        if !has_attribute {
            return Ok(());
        }
        let stored = row
            .persisted_attributes()
            .and_then(|attributes| attributes.get(attribute))
            .ok_or_else(|| {
                BackendError::InvalidState(format!(
                    "cannot release keyed list entries for {id}.{attribute}: stored list is missing"
                ))
            })?;
        let Value::Concrete(ConcreteValue::List(stored_elements)) = stored else {
            return Err(BackendError::InvalidState(format!(
                "cannot release keyed list entries for {id}.{attribute}: stored value is not a list"
            )));
        };

        let mut authoring_record = row.stored_explicit.clone();
        authoring_record
            .release_list_keys(release, key_field, &stored_elements)
            .map_err(BackendError::InvalidState)?;
        self.resources[position].set_stored_explicit(authoring_record);
        Ok(())
    }

    /// Clear only the current instance after a provider verdict says a
    /// recorded create ended without a resource.
    ///
    /// If deposed generations remain, retain every address-level field
    /// byte-for-byte. Those generations still belong to this address, and a
    /// later writeback must not lose routing, dependency, or name-override
    /// metadata merely because the replacement create ended. With no
    /// deposed generations there is no remaining row to retain.
    pub fn clear_current_instance_preserving_address_metadata(
        &mut self,
        provider: &str,
        resource_type: &str,
        identity: &str,
    ) -> Option<ResourceState> {
        let pos = self.resources.iter().position(|resource| {
            resource.provider == provider
                && resource.resource_type == resource_type
                && resource.identity.as_str() == identity
        })?;
        if self.resources[pos].deposed.is_empty() {
            return Some(self.resources.remove(pos));
        }

        let previous = self.resources[pos].clone();
        self.resources[pos].current = CurrentInstance::None;
        Some(previous)
    }
}

fn canonicalize_resolved_dependencies(
    dependencies: StateDestroyDependencies,
    context: &str,
) -> Result<StateDestroyDependencies, BackendError> {
    dependencies
        .try_map_addresses(|dependency| canonicalize_resolved_dependency(dependency, context))
}

fn canonicalize_resolved_dependency(
    dependency: ResolvedResourceId,
    context: &str,
) -> Result<ResolvedResourceId, BackendError> {
    let mut id = dependency.into_inner();
    let canonical = carina_core::utils::canonicalize_map_key_address(
        id.identity_str()
            .expect("resolved dependency identity is always present"),
    );
    let identity = ResourceIdentity::try_from(canonical).map_err(|error| {
        BackendError::InvalidStateIdentity {
            context: format!("cannot canonicalize dependency for {context}"),
            error,
        }
    })?;
    id.set_identity(identity);
    Ok(ResolvedResourceId::new(id))
}

impl Default for StateFile {
    fn default() -> Self {
        Self::new()
    }
}

fn merge_deposed_generations(
    resource: &mut ResourceState,
    existing_deposed: Vec<DeposedInstance>,
) -> Result<(), String> {
    for existing in existing_deposed {
        let same_instance_is_incoming = resource.deposed.iter().any(|incoming| {
            incoming.identifier == existing.identifier
                && incoming.provider_instance == existing.provider_instance
        });
        if same_instance_is_incoming {
            continue;
        }
        if let Some(incoming) = resource
            .deposed
            .iter()
            .find(|incoming| incoming.key == existing.key)
        {
            return Err(format!(
                "deposed generation key {:?} identifies both \
                 (identifier={:?}, provider_instance={:?}) and \
                 (identifier={:?}, provider_instance={:?}) in resource \
                 (provider={:?}, resource_type={:?}, identity={:?})",
                existing.key,
                incoming.identifier,
                incoming.provider_instance,
                existing.identifier,
                existing.provider_instance,
                resource.provider,
                resource.resource_type,
                resource.identity
            ));
        }
        resource.deposed.push(existing);
    }
    Ok(())
}

fn remove_current_identifier_from_deposed(resource: &mut ResourceState) {
    if let Some(identifier) = resource
        .identifier()
        .map(AppliedIdentifier::as_str)
        .map(str::to_owned)
    {
        let provider_instance = resource.directives.provider_instance.clone();
        resource.deposed.retain(|deposed| {
            deposed.identifier != identifier || deposed.provider_instance != provider_instance
        });
    }
}

impl NameOverrideSource for StateFile {
    fn name_overrides_for(
        &self,
        resource_id: &ResourceId,
    ) -> Option<&HashMap<String, NameOverride>> {
        self.resources
            .iter()
            .find(|resource| Self::id_for_resource_state(resource) == *resource_id)
            .and_then(|resource| {
                if resource.name_overrides.is_empty() {
                    None
                } else {
                    Some(&resource.name_overrides)
                }
            })
    }
}

/// Load exactly the current state format and canonicalize its addresses.
pub fn load_state(content: &str) -> Result<StateFile, BackendError> {
    let mut state = StateFile::from_json_str(content).map_err(map_state_file_decode_error)?;
    state.canonicalize_addresses()?;
    state
        .validate_unique_identities()
        .map_err(BackendError::InvalidState)?;
    Ok(state)
}

/// Load a current state document from backend bytes.
pub fn load_state_bytes(bytes: &[u8]) -> Result<StateFile, BackendError> {
    let content = std::str::from_utf8(bytes).map_err(|error| {
        BackendError::InvalidState(format!("State file is not valid UTF-8: {error}"))
    })?;
    load_state(content)
}

/// Pre-replacement instance that still needs a successful Delete.
///
/// Persisted attributes cannot be read as ordinary JSON values. Callers must
/// use [`DeposedInstance::persisted_attributes`] so structural secret tags
/// retain their typed meaning.
///
/// ```compile_fail
/// use carina_state::state::DeposedInstance;
///
/// let instance: Option<DeposedInstance> = None;
/// let _raw = &instance.unwrap().attributes;
/// ```
#[derive(Debug, Clone, Serialize)]
pub struct DeposedInstance {
    /// System-assigned unique key for this generation.
    pub key: DeposedKey,
    /// Provider-side identifier of the still-live old instance.
    pub identifier: String,
    /// Provider instance routing used when this generation was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance: Option<String>,
    /// Last known attributes of the old instance.
    attributes: PersistedAttributes,
    /// Binding dependencies inherited from the old row.
    pub dependency_bindings: StateDestroyDependencies,
}

/// Attributes admitted to a deposed generation by a state-owned writeback
/// path.
///
/// The wrapper does not claim that its entire map was loaded from state. Its
/// narrow guarantee is that a key classified as write-only by the schema used
/// to construct it can enter only from a persisted current or deposed
/// generation. No-previous paths may retain arbitrary ordinary or
/// schema-unknown provider/history attributes after stripping known
/// write-only keys. The private inner map prevents callers from relabelling
/// arbitrary known write-only values as carried state.
///
/// ```compile_fail
/// use carina_core::provider::PersistedAttributes;
/// use carina_state::DeposedAttributes;
///
/// let arbitrary = PersistedAttributes::default();
/// let _previous = DeposedAttributes(arbitrary);
/// ```
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeposedAttributes(PersistedAttributes);

impl DeposedAttributes {
    pub fn as_persisted(&self) -> &PersistedAttributes {
        &self.0
    }
}

impl DeposedInstance {
    fn identity_fields(&self) -> carina_core::state_document::DeposedIdentity<'_> {
        (
            &self.key,
            &self.identifier,
            self.provider_instance.as_deref(),
        )
    }

    /// Construct a deposed generation from the opaque output of the state
    /// writeback encoder.
    pub fn from_persisted_attributes(
        key: DeposedKey,
        identifier: String,
        provider_instance: Option<String>,
        attributes: DeposedAttributes,
        dependency_bindings: StateDestroyDependencies,
    ) -> Self {
        Self {
            key,
            identifier,
            provider_instance,
            attributes: attributes.0,
            dependency_bindings,
        }
    }

    /// Construct a deposed generation from raw state JSON in tests.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn from_persisted_json(
        key: DeposedKey,
        identifier: String,
        provider_instance: Option<String>,
        attributes: impl IntoIterator<Item = (String, serde_json::Value)>,
        dependency_bindings: StateDestroyDependencies,
    ) -> Self {
        Self::from_persisted_attributes(
            key,
            identifier,
            provider_instance,
            DeposedAttributes(persisted_attributes_from_test_json(attributes)),
            dependency_bindings,
        )
    }

    /// Borrow this generation's attributes through the persisted decode seam.
    pub fn persisted_attributes(&self) -> &PersistedAttributes {
        &self.attributes
    }

    /// Rebuild this generation from a provider read while carrying write-only
    /// values only from this persisted generation. Provider echoes never
    /// become provenance for a deposed row.
    pub fn refreshed_attributes_for_resource_and_schema<S, P: StateValueLeaf>(
        &self,
        resource: &ResolvedResource<S>,
        schema: Option<&ResourceSchema>,
        fresh_attributes: &BTreeMap<String, Value<P>>,
    ) -> Result<DeposedAttributes, ResourceStateEncodingError> {
        let carried_write_only = recorded_write_only_keys(schema, &self.attributes, &[]);
        let mut selected =
            SelectedStateAttributes::from_provider_values_lossy(fresh_attributes, schema, &[])?;
        selected.carry_write_only(&self.attributes, carried_write_only);
        let selected = selected.protect_for_resource(
            resource,
            PreviousSecretHashAuthority::AllPreviouslyHashedKeys(&self.attributes),
            None,
            false,
            None,
        )?;
        let (selected, _write_only_attributes) = selected.finish()?;
        Ok(DeposedAttributes(selected))
    }

    pub fn with_refreshed_attributes(mut self, attributes: DeposedAttributes) -> Self {
        self.attributes = attributes.0;
        self
    }
}

/// State of a single managed resource.
///
/// Persisted attributes cannot be read as ordinary JSON values. Callers must
/// use [`ResourceState::persisted_attributes`] so structural secret tags retain
/// their typed meaning.
///
/// ```compile_fail
/// use carina_state::state::ResourceState;
///
/// let state = ResourceState::new("mock.test.resource", "example", "mock");
/// let _raw = &state.attributes;
/// ```
///
/// Authoring records must be read together through [`ResourceState::explicit_view`].
///
/// ```compile_fail,E0616
/// use carina_state::state::ResourceState;
/// let state = ResourceState::new("mock.test.resource", "example", "mock");
/// let _ = &state.stored_explicit.explicit;
/// ```
///
/// ```compile_fail,E0616
/// use carina_state::state::ResourceState;
/// let state = ResourceState::new("mock.test.resource", "example", "mock");
/// let _ = &state.stored_explicit.pending_removals;
/// ```
/// Prefix provenance is read-only outside the state writer.
///
/// ```compile_fail,E0616
/// use carina_state::ResourceState;
/// fn read(row: &ResourceState) { let _ = &row.prefixes; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_state::ResourceState;
/// fn replace(row: &mut ResourceState) { row.prefixes = Default::default(); }
/// ```
/// Address and routing fields are read-only outside the state owner.
///
/// ```compile_fail,E0616
/// use carina_state::ResourceState;
/// fn read(row: &mut ResourceState) { let _ = &row.provider; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_state::ResourceState;
/// fn replace(row: &mut ResourceState) { row.provider = Default::default(); }
/// ```
///
/// ```compile_fail,E0616
/// use carina_state::ResourceState;
/// fn read(row: &mut ResourceState) { let _ = &row.resource_type; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_state::ResourceState;
/// fn replace(row: &mut ResourceState) { row.resource_type = Default::default(); }
/// ```
///
/// ```compile_fail,E0616
/// use carina_state::ResourceState;
/// fn read(row: &mut ResourceState) { let _ = &row.identity; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_state::ResourceState;
/// fn replace(row: &mut ResourceState) { row.identity = "other".into(); }
/// ```
///
/// ```compile_fail,E0616
/// use carina_state::ResourceState;
/// fn read(row: &mut ResourceState) { let _ = &row.directives; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_state::ResourceState;
/// fn replace(row: &mut ResourceState) { row.directives = Default::default(); }
/// ```
///
#[derive(Debug, Clone, Serialize)]
pub struct ResourceState {
    /// Resource type (e.g., "s3.Bucket", "ec2.Vpc")
    resource_type: String,
    /// Resource identity (from the DSL resource address identity)
    #[serde(alias = "name")]
    identity: ResourceIdentity,
    /// Provider name (e.g., "aws")
    provider: String,
    /// The current resource instance, if any.
    current: CurrentInstance,
    /// Old replacement generations that still need a successful Delete.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deposed: Vec<DeposedInstance>,
    /// Legacy flag carried forward for state-file compatibility.
    /// Carina no longer sets it, and destroy does not honour it.
    #[serde(default)]
    pub protected: bool,
    /// Carina-side directives persisted from the DSL `directives` block.
    #[serde(default)]
    directives: PersistedDirectives,
    /// Attribute prefixes used to generate names (e.g., {"bucket_name": "my-app-"})
    #[serde(default)]
    prefixes: std::collections::BTreeMap<String, String>,
    /// Compatibility records left by automatic naming in earlier versions.
    /// Retained until configuration admission authorizes their cleanup.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub name_overrides: HashMap<String, NameOverride>,
    /// Authored fields and pending removals are always installed together.
    /// Flattening preserves the v22 `explicit` and `pending_removals` fields.
    #[serde(flatten)]
    stored_explicit: StoredExplicit,
    /// The binding name for this resource (from `let` bindings in DSL).
    /// Stored so orphan Delete effects can have tree structure.
    #[serde(default)]
    pub binding: Option<AbsoluteBindingAddress>,
    /// Complete resource addresses this resource depends on (via value refs).
    /// Stored so orphan Delete effects can have tree structure.
    ///
    /// Set semantics are provided by
    /// [`carina_core::resource::ResolvedDependencies`].
    #[serde(default)]
    pub dependency_bindings: StateDestroyDependencies,
}

/// Owned resource row proven not to contain a create continuation.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug)]
pub struct WritableResourceState(ResourceState);

/// An attempted writable projection that retained a protected non-writable
/// lifecycle row.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug)]
pub enum NonWritableResourceState {
    CreateInFlight(Box<ResourceState>),
    CreateOutcomeUnknown(Box<ResourceState>),
}

#[cfg(any(test, feature = "test-utils"))]
impl NonWritableResourceState {
    pub fn into_inner(self) -> ResourceState {
        match self {
            Self::CreateInFlight(row) | Self::CreateOutcomeUnknown(row) => *row,
        }
    }
}

/// Borrowed resource row proven not to contain a create continuation.
pub struct RefreshableResourceState<'a>(&'a ResourceState);

impl<'de> Deserialize<'de> for ResourceState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        carina_core::state_document::DecodedResourceState::deserialize(deserializer)
            .map(Self::from_decoded)
    }
}
impl ResourceState {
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

    /// Read the complete address owned by this row.
    pub fn id(&self) -> ResolvedResourceId {
        ResolvedResourceId::with_provider_identity(
            self.provider.clone(),
            self.resource_type.clone(),
            self.identity.clone(),
            self.directives.provider_instance.clone(),
        )
    }

    /// Update lifecycle directives without changing the row's provider route.
    pub fn update_directives(&mut self, mut directives: PersistedDirectives) {
        directives.provider_instance = self.directives.provider_instance.clone();
        self.directives = directives;
    }

    /// Bind row metadata without re-addressing a protected create record.
    /// Create records always supply their own complete address.
    fn bind_to_id(&mut self, to: &ResolvedResourceId) {
        let id = match &self.current {
            CurrentInstance::CreateInFlight { pending } => {
                ResolvedResourceId::new(pending.id().clone())
            }
            CurrentInstance::CreateOutcomeUnknown { unknown } => {
                ResolvedResourceId::new(unknown.id().clone())
            }
            CurrentInstance::None
            | CurrentInstance::Applied { .. }
            | CurrentInstance::MissingIdentifier { .. } => to.clone(),
        };
        self.provider = id.provider.clone();
        self.resource_type = id.resource_type.clone();
        self.identity = id.identity().clone();
        self.directives.provider_instance = id.provider_instance.clone();
    }

    /// Construct an empty row at a complete, resolved address.
    pub fn for_id(id: &ResolvedResourceId) -> Self {
        let mut row = Self::new(&id.resource_type, id.identity().clone(), &id.provider);
        row.bind_to_id(id);
        row
    }

    /// Route fixture metadata without re-addressing a protected create record.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn with_provider_instance_for_test(mut self, provider_instance: Option<String>) -> Self {
        let id = ResolvedResourceId::with_provider_identity(
            self.provider.clone(),
            self.resource_type.clone(),
            self.identity.clone(),
            provider_instance,
        );
        self.bind_to_id(&id);
        self
    }

    /// Move a fixture row whose create record matches the complete source ID.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn moved(
        mut self,
        authority: &MoveAuthority<'_>,
    ) -> Result<Self, carina_core::differ::CurrentMoveRoutingMismatch> {
        let id = self.current.rebind_for_move(authority)?;
        self.bind_to_id(&id);
        Ok(self)
    }

    pub fn prefixes(&self) -> &BTreeMap<String, String> {
        &self.prefixes
    }

    /// Read authored fields and pending removals as one comparison view.
    pub fn explicit_view(&self) -> ExplicitFieldsView {
        self.stored_explicit.view()
    }

    /// Install both records produced by the authoring writer.
    fn set_stored_explicit(&mut self, authoring: StoredExplicit) {
        self.stored_explicit = authoring;
    }

    /// Clone both persisted authoring records together in tests.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn stored_explicit_for_test(&self) -> StoredExplicit {
        self.stored_explicit.clone()
    }

    /// Install fixture authoring records without exposing a production writer.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn set_stored_explicit_for_test(&mut self, authoring: StoredExplicit) {
        self.set_stored_explicit(authoring);
    }

    fn identity_fields(&self) -> carina_core::state_document::StateRowIdentity<'_> {
        (&self.provider, &self.resource_type, &self.identity)
    }

    fn from_decoded(row: carina_core::state_document::DecodedResourceState) -> Self {
        Self {
            current: row.current().clone(),
            prefixes: row.prefixes().clone(),
            resource_type: row.resource_type().to_owned(),
            identity: row.identity().clone(),
            provider: row.provider().to_owned(),
            protected: row.protected,
            directives: row.directives().clone(),
            name_overrides: row.name_overrides,
            stored_explicit: row.stored_explicit,
            binding: row.binding,
            dependency_bindings: row.dependency_bindings,
            deposed: row
                .deposed
                .into_iter()
                .map(|old| DeposedInstance {
                    key: old.key,
                    identifier: old.identifier,
                    provider_instance: old.provider_instance,
                    attributes: old.attributes,
                    dependency_bindings: old.dependency_bindings,
                })
                .collect(),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl WritableResourceState {
    #[doc(hidden)]
    pub fn with_prefixes_for_test(mut self, prefixes: BTreeMap<String, String>) -> ResourceState {
        self.0.prefixes = prefixes;
        self.0
    }
    #[doc(hidden)]
    pub fn with_attributes_from_state<P: StateValueLeaf>(
        mut self,
        state: &State<P>,
    ) -> Result<ResourceState, ResourceStateEncodingError> {
        let previous = self.0.persisted_attributes().cloned().unwrap_or_default();
        let encoded: BTreeMap<_, _> = state
            .attributes
            .iter()
            .filter_map(|(key, value)| {
                PersistedValue::encode_provider_value(value, previous.encoded_value(key))
                    .ok()
                    .map(|value| (key.clone(), value))
            })
            .collect();
        let attributes = PersistedAttributes::from_persisted_values(encoded)?;
        self.0.current = match state
            .identifier
            .as_deref()
            .and_then(|identifier| AppliedIdentifier::new(identifier).ok())
        {
            Some(identifier) => CurrentInstance::Applied {
                identifier,
                attributes,
                write_only_attributes: Vec::new(),
                nested_write_only: NestedWriteOnlyRecord::default(),
                partial_read: state.partial_read.clone(),
            },
            None => CurrentInstance::MissingIdentifier {
                attributes,
                write_only_attributes: Vec::new(),
                nested_write_only: NestedWriteOnlyRecord::default(),
                partial_read: state.partial_read.clone(),
            },
        };
        Ok(self.0)
    }
}

impl RefreshableResourceState<'_> {
    /// Replace the provider-observed portion of an orphan row while retaining
    /// every host-owned field from the existing state entry.
    pub fn refreshed_from_provider_state<P: StateValueLeaf>(
        self,
        state: &State<P>,
        schema: Option<&ResourceSchema>,
    ) -> Result<ResourceState, ResourceStateEncodingError> {
        let source = self.0;
        let mut refreshed = source.clone();
        let previous = source.persisted_attributes().cloned().unwrap_or_default();
        let write_only_keys =
            recorded_write_only_keys(schema, &previous, source.write_only_attributes());
        let mut selected = SelectedStateAttributes::try_from_provider_values(
            &state.attributes,
            schema,
            source.write_only_attributes(),
            None,
            Some(&previous),
        )?;
        selected.carry_write_only(&previous, write_only_keys);
        let (attributes, write_only_attributes) = selected.protect_orphan(&previous)?.finish()?;
        refreshed.current = match state
            .identifier
            .as_deref()
            .and_then(|identifier| AppliedIdentifier::new(identifier).ok())
        {
            Some(identifier) => CurrentInstance::Applied {
                identifier,
                attributes,
                write_only_attributes,
                nested_write_only: source.nested_write_only().clone(),
                partial_read: state.partial_read.clone(),
            },
            None => CurrentInstance::MissingIdentifier {
                attributes,
                write_only_attributes,
                nested_write_only: source.nested_write_only().clone(),
                partial_read: state.partial_read.clone(),
            },
        };
        // An orphan has no desired resource from which to rebuild authoring
        // metadata. Preserve the prior record, conservatively discarding only
        // stored-index alignment that a provider refresh may have invalidated.
        refreshed.stored_explicit.demote_list_elements_to_union();
        Ok(refreshed)
    }
}

/// Rebuild the desired resource used by state encoding from the apply-time
/// resolved shape. That shape is authoritative for deferred authored nodes,
/// while explicit authored `Secret` markers at concrete positions are unioned
/// into it. If neither shape can be projected, only that unprojectable child
/// fails closed; its container and siblings retain their own shapes.
fn resource_with_secret_shape_union<S: Clone>(
    resource: &ResolvedResource<S>,
    applied: &SecretPreservingAttributes,
) -> Result<ResolvedResource<S>, UnavailableSecretError> {
    let mut resolved = resource.as_inner().clone();
    resolved.attributes = applied
        .values()
        .iter()
        .map(|(key, value)| {
            let value = value.to_value_at(format!("{}.{key}", resource.id))?;
            let protected = resource.attributes.get(key).map_or_else(
                || value.clone(),
                |authored_shape| union_secret_shapes_after_resolution(&value, authored_shape),
            );
            Ok((key.clone(), protected))
        })
        .collect::<Result<_, UnavailableSecretError>>()?;
    Ok(ResolvedResource::new(resolved))
}

impl ResourceState {
    /// Borrow the typed current-instance payload.
    pub fn current(&self) -> &CurrentInstance {
        &self.current
    }

    /// Borrow persisted resource attributes when this row has an attribute-
    /// bearing current instance. In-flight and deposed-only rows deliberately
    /// return `None` rather than presenting a continuation envelope as state.
    pub fn persisted_attributes(&self) -> Option<&PersistedAttributes> {
        match &self.current {
            CurrentInstance::Applied { attributes, .. }
            | CurrentInstance::MissingIdentifier { attributes, .. } => Some(attributes),
            CurrentInstance::None
            | CurrentInstance::CreateInFlight { .. }
            | CurrentInstance::CreateOutcomeUnknown { .. } => None,
        }
    }

    pub fn identifier(&self) -> Option<&AppliedIdentifier> {
        match &self.current {
            CurrentInstance::Applied { identifier, .. } => Some(identifier),
            CurrentInstance::None
            | CurrentInstance::CreateInFlight { .. }
            | CurrentInstance::CreateOutcomeUnknown { .. }
            | CurrentInstance::MissingIdentifier { .. } => None,
        }
    }

    pub fn write_only_attributes(&self) -> &[String] {
        match &self.current {
            CurrentInstance::Applied {
                write_only_attributes,
                ..
            }
            | CurrentInstance::MissingIdentifier {
                write_only_attributes,
                ..
            } => write_only_attributes,
            CurrentInstance::None
            | CurrentInstance::CreateInFlight { .. }
            | CurrentInstance::CreateOutcomeUnknown { .. } => &[],
        }
    }

    /// Borrow accepted desired values for nested write-only leaves.
    pub fn nested_write_only(&self) -> &NestedWriteOnlyRecord {
        match &self.current {
            CurrentInstance::Applied {
                nested_write_only, ..
            }
            | CurrentInstance::MissingIdentifier {
                nested_write_only, ..
            } => nested_write_only,
            CurrentInstance::None
            | CurrentInstance::CreateInFlight { .. }
            | CurrentInstance::CreateOutcomeUnknown { .. } => {
                static EMPTY: NestedWriteOnlyRecord = NestedWriteOnlyRecord::new();
                &EMPTY
            }
        }
    }

    pub fn partial_read(&self) -> Option<&PartialReadMarker> {
        match &self.current {
            CurrentInstance::Applied { partial_read, .. }
            | CurrentInstance::MissingIdentifier { partial_read, .. } => partial_read.as_ref(),
            CurrentInstance::None
            | CurrentInstance::CreateInFlight { .. }
            | CurrentInstance::CreateOutcomeUnknown { .. } => None,
        }
    }

    /// Whether this row contains a current instance in addition to any
    /// historical deposed generations.
    ///
    /// Address-level metadata and deposed generations do not change the typed
    /// current-instance state.
    pub fn has_current_instance(&self) -> bool {
        !matches!(self.current, CurrentInstance::None)
    }

    /// Whether this row is the minimal shell produced solely to retain
    /// deposed generations. This controls removal of an empty shell only; it
    /// must not be used to classify [`CurrentInstance::None`] while loading.
    /// Pending removals are intentionally ignored because a row with no
    /// current object has nothing left to remove.
    fn is_deposed_only_shell(&self) -> bool {
        matches!(self.current, CurrentInstance::None)
            && !self.deposed.is_empty()
            && !self.protected
            && !self.directives.force_delete
            && !self.directives.create_before_destroy
            && !self.directives.explicitly_prevents_destroy()
            && self.directives.depends_on.is_empty()
            && self.prefixes.is_empty()
            && self.name_overrides.is_empty()
            && self.stored_explicit.has_default_authoring()
            && self.binding.is_none()
            && self.dependency_bindings.is_empty()
    }

    /// Set one raw persisted attribute in tests.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn set_persisted_attribute(&mut self, key: impl Into<String>, value: serde_json::Value) {
        let key = key.into();
        let upgraded = persisted_attributes_from_test_json(HashMap::from([(key.clone(), value)]));
        match &mut self.current {
            CurrentInstance::Applied { attributes, .. }
            | CurrentInstance::MissingIdentifier { attributes, .. } => attributes.extend(upgraded),
            CurrentInstance::None => {
                self.current = CurrentInstance::MissingIdentifier {
                    attributes: upgraded,
                    write_only_attributes: Vec::new(),
                    nested_write_only: NestedWriteOnlyRecord::default(),
                    partial_read: None,
                };
            }
            CurrentInstance::CreateInFlight { .. } => {
                panic!("cannot add resource attributes to an in-flight row")
            }
            CurrentInstance::CreateOutcomeUnknown { .. } => {
                panic!("cannot add resource attributes to an outcome-unknown row")
            }
        }
    }

    /// Replace current-instance write-only metadata in fixtures.
    #[cfg(test)]
    pub(crate) fn set_write_only_attributes_for_test(&mut self, value: Vec<String>) {
        match &mut self.current {
            CurrentInstance::Applied {
                write_only_attributes,
                ..
            }
            | CurrentInstance::MissingIdentifier {
                write_only_attributes,
                ..
            } => *write_only_attributes = value,
            CurrentInstance::None
            | CurrentInstance::CreateInFlight { .. }
            | CurrentInstance::CreateOutcomeUnknown { .. } => {
                panic!("test fixture has no attribute-bearing current instance")
            }
        }
    }

    /// Replace current-instance partial-read metadata in fixtures.
    #[cfg(test)]
    pub(crate) fn set_partial_read_for_test(&mut self, value: Option<PartialReadMarker>) {
        match &mut self.current {
            CurrentInstance::Applied { partial_read, .. }
            | CurrentInstance::MissingIdentifier { partial_read, .. } => *partial_read = value,
            CurrentInstance::None
            | CurrentInstance::CreateInFlight { .. }
            | CurrentInstance::CreateOutcomeUnknown { .. } => {
                panic!("test fixture has no attribute-bearing current instance")
            }
        }
    }

    /// Render the sorted attribute map for `carina state show` without
    /// exposing the encoded values to value-layer callers.
    pub fn format_attributes_for_state_show(&self) -> String {
        let sorted: std::collections::BTreeMap<String, serde_json::Value> = self
            .persisted_attributes()
            .map(PersistedAttributes::to_decoded_json)
            .unwrap_or_default()
            .into_iter()
            .collect();
        serde_json::to_string_pretty(&sorted).expect("state JSON values are serializable")
    }

    /// Render one stored attribute for `carina state show`.
    pub fn format_attribute_for_state_show(&self, key: &str, json_output: bool) -> Option<String> {
        self.persisted_attributes()?
            .decoded_json_value(key)
            .map(|value| {
                if json_output {
                    serde_json::to_string_pretty(&value)
                        .expect("state JSON values are serializable")
                } else {
                    match &value {
                        serde_json::Value::String(value) => value.clone(),
                        serde_json::Value::Bool(value) => value.to_string(),
                        serde_json::Value::Number(value) => value.to_string(),
                        serde_json::Value::Null => "null".to_string(),
                        other => serde_json::to_string_pretty(other)
                            .expect("state JSON values are serializable"),
                    }
                }
            })
    }

    /// Render current and deposed generations for `carina state show`.
    pub fn format_generations_for_state_show(&self) -> String {
        fn sorted_attributes(attributes: &PersistedAttributes) -> serde_json::Value {
            let sorted: std::collections::BTreeMap<String, serde_json::Value> =
                attributes.to_decoded_json().into_iter().collect();
            serde_json::to_value(sorted).expect("state JSON values are serializable")
        }

        let current = match &self.current {
            CurrentInstance::None => serde_json::Value::Null,
            CurrentInstance::Applied {
                identifier,
                attributes,
                ..
            } => serde_json::json!({
                "status": "applied",
                "identifier": identifier.as_str(),
                "attributes": sorted_attributes(attributes),
            }),
            CurrentInstance::CreateInFlight { pending } => serde_json::json!({
                "status": "create_in_flight",
                "started_at": pending.started_at().as_str(),
            }),
            CurrentInstance::CreateOutcomeUnknown { unknown } => serde_json::json!({
                "status": "create_outcome_unknown",
                "started_at": unknown.started_at().as_str(),
            }),
            CurrentInstance::MissingIdentifier {
                attributes,
                write_only_attributes: _write_only_attributes,
                nested_write_only: _nested_write_only,
                partial_read: _partial_read,
            } => serde_json::json!({
                "status": "missing_identifier",
                "identifier": serde_json::Value::Null,
                "attributes": sorted_attributes(attributes),
            }),
        };
        let deposed: Vec<_> = self
            .deposed
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "key": entry.key.as_str(),
                    "identifier": entry.identifier,
                    "marker": format!("(deposed {} {})", entry.key.as_str(), entry.identifier),
                    "provider_instance": entry.provider_instance,
                    "attributes": sorted_attributes(&entry.attributes),
                })
            })
            .collect();
        serde_json::to_string_pretty(&serde_json::json!({
            "current": current,
            "deposed": deposed,
        }))
        .expect("state JSON values are serializable")
    }

    /// Create a new resource state
    pub fn new(
        resource_type: impl Into<String>,
        identity: impl Into<ResourceIdentity>,
        provider: impl Into<String>,
    ) -> Self {
        let resource_type = resource_type.into();
        let identity = identity.into();
        let provider = provider.into();
        Self {
            resource_type,
            identity,
            provider,
            current: CurrentInstance::None,
            deposed: Vec::new(),
            protected: false,
            directives: PersistedDirectives::default(),
            prefixes: Default::default(),
            name_overrides: HashMap::new(),
            stored_explicit: StoredExplicit::for_new_row(),
            binding: None,
            dependency_bindings: StateDestroyDependencies::default(),
        }
    }

    /// Construct a completed current instance from a validated identifier.
    pub fn applied(
        resource_type: impl Into<String>,
        identity: impl Into<ResourceIdentity>,
        provider: impl Into<String>,
        identifier: AppliedIdentifier,
    ) -> Self {
        let mut row = Self::new(resource_type, identity, provider);
        row.current = CurrentInstance::Applied {
            identifier,
            attributes: PersistedAttributes::default(),
            write_only_attributes: Vec::new(),
            nested_write_only: NestedWriteOnlyRecord::default(),
            partial_read: None,
        };
        row
    }

    /// Validate an identifier and construct a completed current instance.
    pub fn try_applied(
        resource_type: impl Into<String>,
        identity: impl Into<ResourceIdentity>,
        provider: impl Into<String>,
        identifier: impl Into<String>,
    ) -> Result<Self, EmptyAppliedIdentifier> {
        Ok(Self::applied(
            resource_type,
            identity,
            provider,
            AppliedIdentifier::new(identifier)?,
        ))
    }

    /// Set the identifier (AWS internal ID like vpc-xxx).
    ///
    /// Applied rows are constructed directly; an arbitrary row cannot be
    /// converted to applied state and thereby overwrite an in-flight create.
    ///
    /// ```compile_fail
    /// use carina_state::ResourceState;
    ///
    /// fn overwrite(row: ResourceState) -> ResourceState {
    ///     row.with_identifier("provider-id")
    /// }
    /// ```
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn into_writable(self) -> Result<WritableResourceState, NonWritableResourceState> {
        match self.current {
            CurrentInstance::CreateInFlight { .. } => {
                Err(NonWritableResourceState::CreateInFlight(Box::new(self)))
            }
            CurrentInstance::CreateOutcomeUnknown { .. } => Err(
                NonWritableResourceState::CreateOutcomeUnknown(Box::new(self)),
            ),
            CurrentInstance::None
            | CurrentInstance::Applied { .. }
            | CurrentInstance::MissingIdentifier { .. } => Ok(WritableResourceState(self)),
        }
    }

    pub fn refreshable(&self) -> Option<RefreshableResourceState<'_>> {
        match self.current {
            CurrentInstance::CreateInFlight { .. }
            | CurrentInstance::CreateOutcomeUnknown { .. } => None,
            CurrentInstance::None
            | CurrentInstance::Applied { .. }
            | CurrentInstance::MissingIdentifier { .. } => Some(RefreshableResourceState(self)),
        }
    }

    /// Set a raw persisted attribute in tests.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn with_attribute(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.set_persisted_attribute(key, value);
        self
    }

    /// Populate attributes from a provider-returned State.
    ///
    /// ```compile_fail
    /// use carina_core::resource::State;
    /// use carina_state::ResourceState;
    ///
    /// fn overwrite(row: ResourceState, state: &State) {
    ///     let _ = row.with_attributes_from_state(state);
    /// }
    /// ```
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn from_provider_state<P: StateValueLeaf>(
        resource_type: impl Into<String>,
        identity: impl Into<ResourceIdentity>,
        provider: impl Into<String>,
        state: &State<P>,
    ) -> Result<Self, ResourceStateEncodingError> {
        WritableResourceState(Self::new(resource_type, identity, provider))
            .with_attributes_from_state(state)
    }

    /// Mark this resource as protected
    pub fn with_protected(mut self, protected: bool) -> Self {
        self.protected = protected;
        self
    }

    /// Encode a provider/history fallback that has no persisted generation to
    /// carry from. All schema write-only values are excluded.
    pub fn deposed_attributes_without_previous<S, P: StateValueLeaf>(
        resource: &ResolvedResource<S>,
        schema: Option<&ResourceSchema>,
        attributes: &BTreeMap<String, Value<P>>,
        previous_attributes: Option<&PersistedAttributes>,
    ) -> Result<DeposedAttributes, ResourceStateEncodingError> {
        let previous_hash_authority = previous_attributes
            .map(PreviousSecretHashAuthority::AllPreviouslyHashedKeys)
            .unwrap_or(PreviousSecretHashAuthority::None);
        let selected =
            SelectedStateAttributes::from_provider_values_lossy(attributes, schema, &[])?
                .protect_for_resource(resource, previous_hash_authority, None, false, None)?;
        let (selected, _write_only_attributes) = selected.finish()?;
        Ok(DeposedAttributes(selected))
    }

    /// Encode plan-time replacement history when no persisted generation
    /// exists. Provider-read write-only values are deliberately excluded.
    pub fn deposed_attributes_from_replacement_history<S>(
        resource: &ResolvedResource<S>,
        schema: Option<&ResourceSchema>,
        previous: ReplacementPreviousAttributesForStateWriteback<'_>,
        previous_attributes: Option<&PersistedAttributes>,
    ) -> Result<DeposedAttributes, ResourceStateEncodingError> {
        let previous_hash_authority = previous_attributes
            .map(PreviousSecretHashAuthority::AllPreviouslyHashedKeys)
            .unwrap_or(PreviousSecretHashAuthority::None);
        let selected = SelectedStateAttributes::from_provider_values_lossy(
            previous.provider_attributes(),
            schema,
            &[],
        )?
        .protect_for_resource(resource, previous_hash_authority, None, false, None)?;
        let (selected, _write_only_attributes) = selected.finish()?;
        Ok(DeposedAttributes(selected))
    }

    /// Carry values from this persisted current generation into a deposed
    /// generation. The receiver is the type-level source of provenance.
    pub fn deposed_attributes_from_current_generation<S>(
        &self,
        resource: &ResolvedResource<S>,
        schema: Option<&ResourceSchema>,
    ) -> Result<DeposedAttributes, ResourceStateEncodingError> {
        let previous = self.persisted_attributes().cloned().unwrap_or_default();
        let selected = SelectedStateAttributes::from_persisted_generation(&previous, schema, &[])
            .protect_for_resource(
            resource,
            PreviousSecretHashAuthority::AllPreviouslyHashedKeys(&previous),
            None,
            false,
            None,
        )?;
        let (selected, _write_only_attributes) = selected.finish()?;
        Ok(DeposedAttributes(selected))
    }

    fn selected_sent_attributes<S>(
        resource: &ResolvedResource<S>,
        request_attributes: &SentAttributes,
        sent: &Sent,
        existing: Option<&ResourceState>,
        preferred_hashes: Option<&PersistedAttributes>,
    ) -> Result<PersistedAttributes, ResourceStateEncodingError> {
        let request_keys = request_attributes.as_set();
        if !sent.is_valid_for(request_keys) {
            let attributes = match sent {
                Sent::AllRequestAttributes => Vec::new(),
                Sent::Only(attributes) => attributes
                    .difference(request_keys)
                    .cloned()
                    .collect::<Vec<_>>(),
            };
            return Err(ResourceStateEncodingError::InvalidSentAttributes { attributes });
        }
        let selected = sent.names(request_keys);
        let previous = existing.and_then(ResourceState::persisted_attributes);
        let mut encoded = HashMap::with_capacity(selected.len());
        for key in selected {
            let Some(value) = resource.attributes.get(key) else {
                return Err(ResourceStateEncodingError::InvalidSentAttributes {
                    attributes: vec![key.clone()],
                });
            };
            let previous_value = previous_hash(preferred_hashes, previous, key);
            encoded.insert(
                key.clone(),
                PersistedValue::encode_desired_value(value, previous_value)?,
            );
        }
        Ok(PersistedAttributes::from_persisted_values(encoded)?)
    }

    fn sent_write_only_keys(
        schema: Option<&ResourceSchema>,
        attributes: &PersistedAttributes,
    ) -> HashSet<String> {
        recorded_write_only_keys(schema, attributes, &[])
    }

    #[allow(clippy::too_many_arguments)]
    fn populate_desired_metadata<S, R: ReferenceEquality>(
        &mut self,
        resource: &ResolvedResource<S>,
        existing: Option<&ResourceState>,
        read: RowRead<'_>,
        schema: Option<&ResourceSchema>,
        authoring_basis: DesiredAuthoringBasis<'_>,
        metadata_basis: MetadataBasis<'_>,
        comparison: &ComparisonContext<'_, R>,
        targets: DependencyTargetRows<'_>,
    ) {
        let stored_attributes = read.attributes;
        if let Some(existing) = existing {
            self.protected = existing.protected;
            self.name_overrides = existing.name_overrides.clone();
        }
        self.bind_to_id(&resource.resolved_id());
        let RowMetadata {
            directives,
            dependency_bindings,
            prefixes,
        } = resolve_row_metadata(
            metadata_basis,
            existing,
            resource,
            read,
            self,
            schema,
            targets,
        );
        self.update_directives(directives);
        self.dependency_bindings = dependency_bindings;
        self.prefixes = prefixes;
        let prior_stored_attributes = existing.map(|existing| {
            existing
                .persisted_attributes()
                .map(PersistedAttributes::to_values)
                .unwrap_or_default()
        });
        let prior_stored_authoring =
            existing
                .zip(prior_stored_attributes.as_ref())
                .map(|(existing, attributes)| PriorStoredAuthoring {
                    attributes,
                    stored_explicit: &existing.stored_explicit,
                });
        let authoring = explicit::build_from_resource_for_stored_values(
            resource,
            prior_stored_authoring,
            stored_attributes,
            authoring_basis,
            schema,
            comparison,
        );
        self.set_stored_explicit(authoring);
        self.binding = resource.binding.clone();
    }

    /// Build an applied row for a create whose provider reported an identifier
    /// but whose finishing step failed or completed with partial read-back. The
    /// typed observation says whether the resource was found. Values are
    /// selected strictly as observed, then sent, then absent. Desired state
    /// controls masking but cannot introduce an unsent value. The create
    /// establishes the current desired resource as the authoring baseline.
    #[allow(clippy::too_many_arguments)]
    pub fn from_observation<S: Clone, R: ReferenceEquality>(
        resource: &ResolvedResource<S>,
        identified: &HostIdentifiedCreate,
        existing: Option<&ResourceState>,
        targets: DependencyTargetRows<'_>,
        schema: Option<&ResourceSchema>,
        preferred_hashes: Option<&PersistedAttributes>,
        metadata: &CarriedMetadata,
        comparison: &ComparisonContext<'_, R>,
    ) -> Result<Self, ResourceStateEncodingError> {
        Self::from_observation_with_final_desired(
            resource,
            identified,
            existing,
            targets,
            schema,
            None,
            preferred_hashes,
            metadata,
            comparison,
        )
    }

    /// Common row-write entry for consumers that hold optional final desired
    /// evidence. The source preserves accepted-write versus observation authority.
    #[allow(clippy::too_many_arguments)]
    pub fn from_write_with_final_desired<S: Clone, R: ReferenceEquality>(
        resource: &ResolvedResource<S>,
        source: ResourceStateWrite<'_>,
        existing: Option<&ResourceState>,
        targets: DependencyTargetRows<'_>,
        schema: Option<&ResourceSchema>,
        final_desired: Option<&FinalDesiredValues>,
        preferred_hashes: Option<&PersistedAttributes>,
        comparison: &ComparisonContext<'_, R>,
    ) -> Result<Self, ResourceStateEncodingError> {
        match source {
            ResourceStateWrite::Provider { state, basis } => {
                Self::from_provider_state_with_final_desired(
                    resource,
                    state,
                    existing,
                    targets,
                    schema,
                    basis,
                    final_desired,
                    preferred_hashes,
                    comparison,
                )
            }
            ResourceStateWrite::Observation(observed, metadata) => {
                Self::from_observation_with_final_desired(
                    resource,
                    observed,
                    existing,
                    targets,
                    schema,
                    final_desired,
                    preferred_hashes,
                    metadata,
                    comparison,
                )
            }
        }
    }

    /// Observations have no accepted-request authority. Only final plan
    /// inputs can prove that a public desired value equals the observed value.
    #[allow(clippy::too_many_arguments)]
    pub fn from_observation_with_final_desired<S: Clone, R: ReferenceEquality>(
        resource: &ResolvedResource<S>,
        identified: &HostIdentifiedCreate,
        existing: Option<&ResourceState>,
        targets: DependencyTargetRows<'_>,
        schema: Option<&ResourceSchema>,
        final_desired: Option<&FinalDesiredValues>,
        preferred_hashes: Option<&PersistedAttributes>,
        metadata: &CarriedMetadata,
        comparison: &ComparisonContext<'_, R>,
    ) -> Result<Self, ResourceStateEncodingError> {
        let applied_desired =
            resource_with_secret_shape_union(resource, identified.resolved_desired_attributes())?;
        let writeback_resource = &applied_desired;
        let sent_desired = identified.sent_desired_attributes();
        let previous = existing.and_then(ResourceState::persisted_attributes);
        let no_observed_values = BTreeMap::new();
        let (observed_values, pending_reread) = match identified.observation() {
            HostCreateObservation::Observed(state) => (state.attributes(), None),
            HostCreateObservation::Unobserved(
                carina_core::provider::HostUnobservedReason::NotFound,
            ) => (&no_observed_values, Some(PendingReRead::not_found())),
            HostCreateObservation::Unobserved(
                carina_core::provider::HostUnobservedReason::ReadFailed(error),
            ) => (
                &no_observed_values,
                Some(PendingReRead::read_failed(error.to_string())),
            ),
        };
        let mut selected = SelectedStateAttributes::try_from_provider_values(
            observed_values,
            schema,
            &[],
            preferred_hashes,
            previous,
        )?;

        let (sent_values, sent_write_only) = match identified.sent() {
            SentRecord::Request(sent) => {
                let sent_values = Self::selected_sent_attributes(
                    writeback_resource,
                    identified.writeback().sent_attributes(),
                    sent,
                    existing,
                    preferred_hashes,
                )?;
                let write_only = Self::sent_write_only_keys(schema, &sent_values);
                (sent_values, write_only)
            }
            SentRecord::Persisted(envelope) => {
                let mut sent_values = envelope.write_only().clone();
                sent_values.extend(envelope.secrets().clone());
                let write_only = envelope.write_only().keys().cloned().collect();
                (sent_values, write_only)
            }
        };
        let sent_keys_for_nested_write_only = sent_values.keys().cloned().collect::<Vec<_>>();
        selected.overlay_sent(&sent_values, &sent_write_only);
        let selected = selected.protect_observation(
            writeback_resource,
            previous,
            final_desired.and_then(|values| values.get(&resource.id)),
            preferred_hashes,
            Some(DesiredValueComparison { schema }),
        )?;
        let (attributes, write_only_attributes) = selected.finish()?;
        let partial_read = identified
            .partial_read_diagnostic()
            .and_then(|diagnostic| {
                PartialReadMarker::new(
                    PendingReRead::incomplete(diagnostic.raw_reason().to_owned()),
                    diagnostic
                        .missing_attributes()
                        .iter()
                        .map(|name| name.as_str().to_owned())
                        .collect(),
                )
            })
            .or_else(|| {
                pending_reread.and_then(|pending| {
                    let missing_attributes = writeback_resource
                        .attributes
                        .keys()
                        .chain(
                            schema
                                .into_iter()
                                .flat_map(|schema| schema.attributes().keys()),
                        )
                        .filter(|key| !attributes.contains_key(key))
                        .cloned()
                        .collect::<BTreeSet<_>>();
                    PartialReadMarker::new(pending, missing_attributes)
                })
            });
        let stored_attributes = attributes.to_values();
        let mut nested_write_only = NestedWriteOnlyRecord::default();
        if let Some(schema) = schema {
            nested_write_only.record_sent(
                schema,
                sent_keys_for_nested_write_only.iter().map(String::as_str),
                &writeback_resource.attributes,
                existing.map(ResourceState::nested_write_only),
            )?;
        }

        let mut row = Self::new(
            &resource.id.resource_type,
            resource.identity().clone(),
            resource.id.provider.clone(),
        );
        row.current = CurrentInstance::Applied {
            identifier: identified.identifier().clone(),
            attributes,
            write_only_attributes,
            nested_write_only,
            partial_read,
        };
        let authoring_basis = sent_desired
            .map(DesiredAuthoringBasis::Sent)
            .unwrap_or(DesiredAuthoringBasis::CarriedRead);
        row.populate_desired_metadata(
            resource,
            existing,
            RowRead {
                attributes: &stored_attributes,
                observed: matches!(identified.observation(), HostCreateObservation::Observed(_)),
            },
            schema,
            authoring_basis,
            match identified.writeback().provenance() {
                CreateProvenance::Fresh(_) => MetadataBasis::FreshCreate,
                CreateProvenance::Resumed => MetadataBasis::ResumedCreate(metadata),
            },
            comparison,
            targets,
        );
        Ok(row)
    }

    /// Build the mutually exclusive continuation row. A persisted re-pend
    /// keeps the prior envelope, timestamp, and host metadata, including a
    /// known authoring record. A legacy `Unrecorded` authoring record is seeded
    /// from desired keys. A freshly sent create encodes sent write-only and
    /// secret values and establishes the current desired authoring baseline.
    /// Resumed value dependencies are resolved against both recorded and
    /// desired metadata even when the rest of the prior row is carried.
    /// The desired resource and record cannot be supplied separately:
    ///
    /// ```compile_fail,E0061
    /// use carina_core::{differ::{ComparisonContext, ReferenceEquality}, provider::InFlightCreate, resource::ResolvedResource};
    /// use carina_state::ResourceState;
    /// fn bypass<R: ReferenceEquality>(resource: &ResolvedResource, record: &InFlightCreate, comparison: &ComparisonContext<'_, R>) {
    ///     let _ = ResourceState::from_in_flight(resource, record, None, None, None, comparison);
    /// }
    /// ```
    pub fn from_in_flight<S: Clone, R: ReferenceEquality>(
        paired: InFlightResource<'_, S>,
        existing: Option<&ResourceState>,
        targets: DependencyTargetRows<'_>,
        schema: Option<&ResourceSchema>,
        preferred_hashes: Option<&PersistedAttributes>,
        metadata: &CarriedMetadata,
        comparison: &ComparisonContext<'_, R>,
    ) -> Result<Self, ResourceStateEncodingError> {
        let InFlightResource {
            id,
            resource,
            record: pending,
        } = paired;
        let applied_desired = match pending.persistence() {
            InFlightPersistence::Fresh(fresh) => Some(resource_with_secret_shape_union(
                resource,
                fresh.resolved_desired_attributes(),
            )?),
            InFlightPersistence::Persisted => None,
        };
        let writeback_resource = applied_desired.as_ref().unwrap_or(resource);
        let (persisted, sent_desired) = match pending.persistence() {
            InFlightPersistence::Persisted => {
                if let Some(existing) = existing {
                    let mut row = existing.clone();
                    // A re-pend keeps the loaded values and authoring record,
                    // but a `moved` block deliberately changes the address
                    // that owns them. Write the cloned metadata under the
                    // desired/pending address so Move cleanup cannot delete
                    // the continuation we just preserved.
                    row.current = CurrentInstance::CreateInFlight {
                        pending: pending.clone(),
                    };
                    row.bind_to_id(&id);
                    row.dependency_bindings = resolve_row_metadata(
                        MetadataBasis::ResumedCreate(metadata),
                        Some(existing),
                        resource,
                        RowRead {
                            attributes: &BTreeMap::new(),
                            observed: false,
                        },
                        &row,
                        schema,
                        targets,
                    )
                    .dependency_bindings;
                    row.prefixes = pending.prefixes().clone();
                    // A persisted continuation has no fresh provider
                    // attributes with which to reconcile completed versus
                    // pending removals, so preserve every known prior field.
                    // Only a legacy unknown record can be safely seeded from
                    // the desired resource.
                    row.stored_explicit
                        .seed_unrecorded_from_read_resource_for_stored_values(
                            resource,
                            &BTreeMap::<String, SnapshotValue>::new(),
                            schema,
                            comparison,
                        );
                    return Ok(row);
                }
                (pending.clone(), None)
            }
            InFlightPersistence::Fresh(fresh) => {
                let selected = Self::selected_sent_attributes(
                    writeback_resource,
                    fresh.writeback().sent_attributes(),
                    fresh.sent(),
                    existing,
                    preferred_hashes,
                )?;
                let mut write_only = selected.clone();
                let sent_write_only = Self::sent_write_only_keys(schema, &selected);
                write_only.retain_keys(|key| sent_write_only.contains(key));
                let mut secrets = selected;
                secrets.retain_keys(|key| {
                    writeback_resource
                        .attributes
                        .get(key)
                        .is_some_and(carina_core::value::contains_secret)
                });
                (
                    fresh.persist(write_only, secrets),
                    Some(fresh.sent_desired_attributes()),
                )
            }
        };

        let mut row = Self::new(
            &pending.id().resource_type,
            id.identity().clone(),
            pending.id().provider.clone(),
        );
        row.current = CurrentInstance::CreateInFlight { pending: persisted };
        let authoring_basis = sent_desired
            .map(DesiredAuthoringBasis::Sent)
            .unwrap_or(DesiredAuthoringBasis::CarriedRead);
        row.populate_desired_metadata(
            resource,
            existing,
            RowRead {
                attributes: &BTreeMap::new(),
                observed: false,
            },
            schema,
            authoring_basis,
            match pending.persistence() {
                InFlightPersistence::Fresh(fresh) => match fresh.writeback().provenance() {
                    CreateProvenance::Fresh(_) => MetadataBasis::FreshCreate,
                    CreateProvenance::Resumed => MetadataBasis::ResumedCreate(metadata),
                },
                InFlightPersistence::Persisted => MetadataBasis::ResumedCreate(metadata),
            },
            comparison,
            targets,
        );
        row.bind_to_id(&id);
        row.prefixes = pending.prefixes().clone();
        Ok(row)
    }

    /// Build the token-less protected row for a create whose cloud outcome is
    /// unknown. Existing host metadata and deposed generations are retained.
    ///
    /// ```compile_fail,E0061
    /// use carina_core::{differ::{ComparisonContext, ReferenceEquality}, provider::UnknownCreateOutcome, resource::ResolvedResource};
    /// use carina_state::ResourceState;
    /// fn bypass<R: ReferenceEquality>(resource: &ResolvedResource, record: &UnknownCreateOutcome, comparison: &ComparisonContext<'_, R>) {
    ///     let _ = ResourceState::from_unknown_create_outcome(resource, record, None, None, comparison);
    /// }
    /// ```
    pub fn from_unknown_create_outcome<S, R: ReferenceEquality>(
        paired: UnknownCreateResource<'_, S>,
        existing: Option<&ResourceState>,
        targets: DependencyTargetRows<'_>,
        schema: Option<&ResourceSchema>,
        comparison: &ComparisonContext<'_, R>,
    ) -> Self {
        let UnknownCreateResource {
            id,
            resource,
            record: unknown,
        } = paired;
        let mut row = existing.cloned().unwrap_or_else(|| {
            Self::new(
                &unknown.id().resource_type,
                id.identity().clone(),
                unknown.id().provider.clone(),
            )
        });
        row.current = CurrentInstance::CreateOutcomeUnknown {
            unknown: unknown.clone(),
        };
        row.bind_to_id(&id);
        row.populate_desired_metadata(
            resource,
            existing,
            RowRead {
                attributes: &BTreeMap::new(),
                observed: false,
            },
            schema,
            DesiredAuthoringBasis::DesiredRead,
            MetadataBasis::FreshCreate,
            comparison,
            targets,
        );
        row.bind_to_id(&id);
        row.prefixes = unknown.prefixes().clone();
        row
    }

    fn from_failed_create_record(
        record: &UnknownCreateOutcome,
        existing: Option<&ResourceState>,
    ) -> Self {
        let id = ResolvedResourceId::new(record.id().clone());
        let mut row = existing.cloned().unwrap_or_else(|| Self::for_id(&id));
        row.current = CurrentInstance::CreateOutcomeUnknown {
            unknown: record.clone(),
        };
        row.bind_to_id(&id);
        row.prefixes = record.prefixes().clone();
        row
    }

    /// Build a `ResourceState` from a desired resource, provider-returned
    /// state, optional previous row state, and optional schema.
    ///
    /// Provider attributes are serialized into state JSON, desired secret
    /// values are masked before storage, and previously-stored secret hashes
    /// protect any key not released by an accepted sent public value or by
    /// known-public desired/provider equality. `row_basis` couples
    /// write-only and authoring provenance so a successful request cannot
    /// retain a stale authoring record. When `existing` is provided,
    /// protected/name override metadata and existing deposed generations are
    /// preserved by the row-write path.
    ///
    /// Returns an error if any provider attribute value cannot be converted to JSON.
    #[allow(clippy::too_many_arguments)]
    pub fn from_provider_state_for_resource_and_schema<
        S: Clone,
        R: ReferenceEquality,
        P: StateValueLeaf,
    >(
        resource: &ResolvedResource<S>,
        state: &State<P>,
        existing: Option<&ResourceState>,
        targets: DependencyTargetRows<'_>,
        schema: Option<&ResourceSchema>,
        row_basis: RowBasis<'_>,
        preferred_hashes: Option<&PersistedAttributes>,
        comparison: &ComparisonContext<'_, R>,
    ) -> Result<Self, ResourceStateEncodingError> {
        Self::from_provider_state_with_final_desired(
            resource,
            state,
            existing,
            targets,
            schema,
            row_basis,
            None,
            preferred_hashes,
            comparison,
        )
    }

    /// A carried/imported row can release only against the final desired side
    /// produced by plan preparation. Without that witness it protects every
    /// previous hash. Applied rows retain their accepted-request authority.
    #[allow(clippy::too_many_arguments)]
    pub fn from_provider_state_with_final_desired<
        S: Clone,
        R: ReferenceEquality,
        P: StateValueLeaf,
    >(
        resource: &ResolvedResource<S>,
        state: &State<P>,
        existing: Option<&ResourceState>,
        targets: DependencyTargetRows<'_>,
        schema: Option<&ResourceSchema>,
        row_basis: RowBasis<'_>,
        final_desired: Option<&FinalDesiredValues>,
        preferred_hashes: Option<&PersistedAttributes>,
        comparison: &ComparisonContext<'_, R>,
    ) -> Result<Self, ResourceStateEncodingError> {
        // The resource carried by a saved plan still contains deferred expressions.
        // Once an operation has run, secret protection must follow the provider-ready
        // desired values that were actually accepted, or a secret selected by a
        // coalesce/function/interpolation can be persisted as provider plaintext.
        let applied_desired = match row_basis {
            RowBasis::Applied(request, _) => Some(resource_with_secret_shape_union(
                resource,
                request.resolved_desired_attributes(),
            )?),
            RowBasis::Imported | RowBasis::Carried(_) | RowBasis::Refreshed => None,
        };
        let writeback_resource = applied_desired.as_ref().unwrap_or(resource);
        let mut rs = Self::new(
            &resource.id.resource_type,
            resource.identity().clone(),
            resource.id.provider.clone(),
        );
        let previous = existing.and_then(ResourceState::persisted_attributes);
        let schema_write_only: BTreeSet<_> = schema_write_only_keys(schema).into_iter().collect();
        let carried_write_only = previous
            .map(|attributes| recorded_write_only_keys(schema, attributes, &[]))
            .unwrap_or_default();
        let mut accepted = BTreeSet::new();
        match row_basis {
            RowBasis::Applied(request, _) => match request.kind() {
                AcceptedRequestKind::Create(_) => {
                    accepted.extend(
                        request
                            .sent_attributes()
                            .as_set()
                            .intersection(&schema_write_only)
                            .cloned(),
                    );
                }
                AcceptedRequestKind::Update { sent, .. } => {
                    accepted.extend(
                        sent.keys()
                            .filter(|key| {
                                writeback_resource.attributes.contains_key(*key)
                                    && schema_write_only.contains(*key)
                            })
                            .cloned(),
                    );
                }
            },
            RowBasis::Imported | RowBasis::Carried(_) | RowBasis::Refreshed => {}
        }
        let desired_fallback = Sent::only(
            accepted
                .iter()
                .filter(|key| !state.attributes.contains_key(*key))
                .cloned(),
        );
        let desired_fallback = match row_basis {
            RowBasis::Applied(request, _) => Self::selected_sent_attributes(
                writeback_resource,
                request.sent_attributes(),
                &desired_fallback,
                existing,
                preferred_hashes,
            )?,
            RowBasis::Imported | RowBasis::Carried(_) | RowBasis::Refreshed => {
                PersistedAttributes::default()
            }
        };

        let mut selected = SelectedStateAttributes::try_from_provider_values(
            &state.attributes,
            schema,
            &[],
            preferred_hashes,
            previous,
        )?;
        for key in &schema_write_only {
            let value = if accepted.contains(key) {
                match state.attributes.get(key) {
                    Some(value) => Some(PersistedValue::encode_provider_value(
                        value,
                        previous_hash(preferred_hashes, previous, key),
                    )?),
                    None => desired_fallback.encoded_value(key).cloned(),
                }
            } else {
                let carries_previous = match row_basis {
                    RowBasis::Imported | RowBasis::Carried(_) | RowBasis::Refreshed => true,
                    RowBasis::Applied(request, _) => match request.kind() {
                        AcceptedRequestKind::Create(_) => false,
                        AcceptedRequestKind::Update { removed, .. } => !removed.contains(key),
                    },
                };
                (carries_previous && carried_write_only.contains(key))
                    .then(|| previous.and_then(|attributes| attributes.encoded_value(key)))
                    .flatten()
                    .cloned()
            };
            if let Some(value) = value {
                selected.insert_write_only(key.clone(), value);
            }
        }

        let previous_hash_authority = match (previous, row_basis) {
            (Some(previous), RowBasis::Applied(request, _)) => {
                // Rule 1 reads only the accepted request projection and sent set.
                // Rule 2 uses the final plan witness, including for unsent keys.
                let request_attributes = Cow::Owned(
                    request
                        .resolved_desired_attributes()
                        .values()
                        .iter()
                        .map(|(key, value)| {
                            value.to_value_at(key).map(|value| (key.clone(), value))
                        })
                        .collect::<Result<IndexMap<_, _>, _>>()
                        .map_err(SerializationError::UnavailableSecret)?,
                );
                PreviousSecretHashAuthority::AcceptedWrite {
                    previous,
                    request,
                    request_attributes,
                    final_desired: final_desired.and_then(|values| values.get(&resource.id)),
                }
            }
            (Some(previous), RowBasis::Carried(_) | RowBasis::Refreshed | RowBasis::Imported) => {
                match final_desired.and_then(|values| values.get(&resource.id)) {
                    Some(desired) => {
                        PreviousSecretHashAuthority::MatchingFinalDesiredValue { previous, desired }
                    }
                    None => PreviousSecretHashAuthority::AllPreviouslyHashedKeys(previous),
                }
            }
            (None, _) => PreviousSecretHashAuthority::None,
        };
        let selected = selected.protect_for_resource(
            writeback_resource,
            previous_hash_authority,
            preferred_hashes,
            true,
            Some(DesiredValueComparison { schema }),
        )?;
        let (attributes, write_only_attributes) = selected.finish()?;
        let previous_nested_write_only = existing
            .map(ResourceState::nested_write_only)
            .cloned()
            .unwrap_or_default();
        let (mut nested_write_only, keys_to_record) = match row_basis {
            RowBasis::Applied(request, _) => match request.kind() {
                AcceptedRequestKind::Create(_) => (
                    NestedWriteOnlyRecord::default(),
                    request
                        .sent_attributes()
                        .as_set()
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                ),
                AcceptedRequestKind::Update { sent, removed } => {
                    let mut record = previous_nested_write_only.clone();
                    for key in removed {
                        record.remove_attribute(key);
                    }
                    (record, sent.keys().map(String::as_str).collect::<Vec<_>>())
                }
            },
            RowBasis::Imported => (NestedWriteOnlyRecord::default(), Vec::new()),
            RowBasis::Carried(_) | RowBasis::Refreshed => {
                (previous_nested_write_only.clone(), Vec::new())
            }
        };
        if let Some(schema) = schema {
            nested_write_only.record_sent(
                schema,
                keys_to_record,
                &writeback_resource.attributes,
                Some(&previous_nested_write_only),
            )?;
        }
        rs.current = match state
            .identifier
            .as_deref()
            .and_then(|identifier| AppliedIdentifier::new(identifier).ok())
        {
            Some(identifier) => CurrentInstance::Applied {
                identifier,
                attributes,
                write_only_attributes,
                nested_write_only,
                partial_read: state.partial_read.clone(),
            },
            None => CurrentInstance::MissingIdentifier {
                attributes,
                write_only_attributes,
                nested_write_only,
                partial_read: state.partial_read.clone(),
            },
        };
        let authoring_basis = match row_basis {
            RowBasis::Applied(request, _) => {
                DesiredAuthoringBasis::Sent(request.sent_desired_attributes())
            }
            RowBasis::Imported => DesiredAuthoringBasis::DesiredRead,
            RowBasis::Carried(_) | RowBasis::Refreshed => DesiredAuthoringBasis::CarriedRead,
        };
        let metadata_basis = match row_basis {
            RowBasis::Applied(request, evidence) => match request.kind() {
                AcceptedRequestKind::Create(CreateProvenance::Fresh(_)) => {
                    MetadataBasis::FreshCreate
                }
                AcceptedRequestKind::Create(CreateProvenance::Resumed) => {
                    MetadataBasis::ResumedCreate(evidence)
                }
                AcceptedRequestKind::Update { .. } => MetadataBasis::Updated(evidence),
            },
            RowBasis::Imported => MetadataBasis::Imported,
            RowBasis::Carried(evidence) => MetadataBasis::Carried(evidence),
            RowBasis::Refreshed => {
                MetadataBasis::Refreshed(final_desired.and_then(|values| values.get(&resource.id)))
            }
        };
        rs.populate_desired_metadata(
            resource,
            existing,
            RowRead {
                attributes: &state.to_snapshot().attributes,
                observed: true,
            },
            schema,
            authoring_basis,
            metadata_basis,
            comparison,
            targets,
        );
        Ok(rs)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod provider_instance_prefix_tests;

/// State-load wrapper retaining immutable core authority, including a
/// backend-confirmed absence. Its fields and raw constructors are private.
///
/// ```compile_fail,E0599
/// use carina_state::ObservationStateAuthority;
/// let forged = ObservationStateAuthority::default();
/// ```
/// ```compile_fail,E0308
/// use carina_state::ObservedStateFile;
/// let omitted: ObservedStateFile = None;
/// ```
#[derive(Debug, Clone)]
pub struct ObservationStateAuthority {
    state: std::sync::Arc<carina_core::value::ObservationState>,
}
impl ObservationStateAuthority {
    /// Share the immutable authority captured by the backend load.
    pub fn observation_state(&self) -> std::sync::Arc<carina_core::value::ObservationState> {
        std::sync::Arc::clone(&self.state)
    }

    pub async fn load(
        backend: &dyn crate::backend::StateBackend,
    ) -> crate::backend::BackendResult<(Option<StateFile>, Self)> {
        let loaded = backend.read_state().await?;
        Self::from_backend_load(loaded)
    }
    pub fn for_provisionable_storage(
        _storage: &crate::backends::S3BootstrapInfo,
    ) -> crate::backend::BackendResult<Self> {
        Self::from_backend_load(None).map(|(_, authority)| authority)
    }
    fn from_backend_load(
        loaded: Option<StateFile>,
    ) -> crate::backend::BackendResult<(Option<StateFile>, Self)> {
        let authority = match loaded.as_ref() {
            Some(state) => match &state.loaded_observation {
                Some(authority) => authority.clone(),
                #[cfg(any(test, feature = "test-utils"))]
                None => {
                    let content = serde_json::to_string(state)
                        .map_err(StateFileDecodeError::json_at_root)
                        .map_err(map_state_file_decode_error)?;
                    return Self::from_backend_load(Some(load_state(&content)?));
                }
                #[cfg(not(any(test, feature = "test-utils")))]
                None => {
                    return Err(BackendError::InvalidState(
                        "cannot load observation authority from state file".into(),
                    ));
                }
            },
            None => {
                let bytes = format!(
                    "{{\"version\":{},\"exports_version\":{},\"serial\":0,\"lineage\":\"absent\",\"carina_version\":\"absent\",\"resources\":[],\"exports\":{{}}}}",
                    StateFile::CURRENT_VERSION,
                    PublishedExports::CURRENT_VERSION,
                );
                Self {
                    state: std::sync::Arc::new(
                        carina_core::value::ObservationState::read_state_file(bytes.as_bytes())
                            .map_err(map_state_file_decode_error)?,
                    ),
                }
            }
        };
        Ok((loaded, authority))
    }
    /// Pair the immutable load snapshot with mutable working state. This does
    /// not assert that `file` still equals the document originally loaded.
    pub fn bind(self, file: Option<StateFile>) -> ObservedStateFile {
        ObservedStateFile {
            file,
            authority: self,
        }
    }
    pub fn protect<S: Clone, V: carina_core::resource::PlanValueKind>(
        &self,
        inputs: carina_core::value::ObservationInputs<'_, S, V>,
    ) -> Result<carina_core::value::ProtectedObservations, SerializationError> {
        self.state.protect(inputs)
    }
}
/// Mutable working state paired with immutable observation evidence from a
/// backend load. The working file may be updated or replaced after
/// loading; this wrapper does not authenticate its contents against that snapshot.
#[derive(Debug, Clone)]
pub struct ObservedStateFile {
    file: Option<StateFile>,
    authority: ObservationStateAuthority,
}
impl ObservedStateFile {
    pub fn authority(&self) -> &ObservationStateAuthority {
        &self.authority
    }
    pub fn into_file(self) -> Option<StateFile> {
        self.file
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(file: Option<StateFile>) -> Self {
        let file = file.map(|state| {
            load_state(&serde_json::to_string(&state).expect("fixture state encodes"))
                .expect("fixture state decodes")
        });
        let (file, authority) = ObservationStateAuthority::from_backend_load(file)
            .expect("fixture state has valid observation authority");
        Self { file, authority }
    }
}
impl std::ops::Deref for ObservedStateFile {
    type Target = Option<StateFile>;
    fn deref(&self) -> &Self::Target {
        &self.file
    }
}
impl std::ops::DerefMut for ObservedStateFile {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.file
    }
}
